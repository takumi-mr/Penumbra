//! SRK でソルトした HMAC 認可セッション（TPM 2.0 Library、Part 1 の 11・19・21 章）。
//!
//! - PIN そのものは送らず、PIN を混ぜた鍵の HMAC でコマンドを認可する。
//! - ソルトは SRK への ECDH で共有するので、通信を傍受しても PIN を総当たりできない。
//! - 鍵の作成で渡す PIN は、同じセッションの XOR パラメータ暗号化で隠す。
//! - 応答の HMAC を確かめ、セッション鍵を知らない相手の応答を受け付けない。

use super::wire::{ALG_SHA256, ALG_XOR, Writer};
use hmac::{Hmac, Mac};
use p256::elliptic_curve::sec1::ToSec1Point as _;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const SE_HMAC: u8 = 0x00;
pub(super) const ATTR_DECRYPT: u8 = 0x20;

pub(super) fn random32() -> Result<[u8; 32], String> {
    let mut out = [0u8; 32];
    getrandom::getrandom(&mut out).map_err(|e| format!("OS random source: {e}"))?;
    Ok(out)
}

fn hmac256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

pub(super) fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// `KDFa`（SP 800-108 のカウンタモード、HMAC-SHA-256）で `len` バイトを導出する。
fn kdfa(
    key: &[u8],
    label: &str,
    context_u: &[u8],
    context_v: &[u8],
    len: usize,
) -> Zeroizing<Vec<u8>> {
    let bits = u32::try_from(len * 8).expect("short keys only");
    let mut out = Zeroizing::new(Vec::with_capacity(len + 32));
    let mut counter = 0u32;
    while out.len() < len {
        counter += 1;
        out.extend_from_slice(&hmac256(
            key,
            &[
                &counter.to_be_bytes(),
                label.as_bytes(),
                &[0],
                context_u,
                context_v,
                &bits.to_be_bytes(),
            ],
        ));
    }
    out.truncate(len);
    out
}

/// SRK の公開点に対する ECDH のソルト。戻り値は（TPM へ送る一時公開点、ソルト）。
pub(super) fn ecdh_salt(srk_point: &[u8; 65]) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>), String> {
    let srk = p256::PublicKey::from_sec1_bytes(srk_point)
        .map_err(|_| "the storage key is not a P-256 point".to_string())?;
    let ephemeral = loop {
        // 0 や曲線の位数以上のスカラー（確率 ~2^-32）は引き直す
        if let Ok(key) = p256::SecretKey::from_slice(Zeroizing::new(random32()?).as_slice()) {
            break key;
        }
    };
    let shared = p256::ecdh::diffie_hellman(ephemeral.to_nonzero_scalar(), srk.as_affine());
    let point = ephemeral.public_key().to_sec1_point(false);
    let bytes = point.as_bytes();
    let (x, y) = bytes[1..].split_at(32);
    // KDFe（SP 800-56A）。出力は 1 ブロック
    let salt = Zeroizing::new(sha256(&[
        &1u32.to_be_bytes(),
        shared.raw_secret_bytes(),
        b"SECRET\0",
        x,
        &srk_point[1..33],
    ]));
    Ok((Writer::default().tpm2b(x).tpm2b(y).0, salt))
}

/// `TPM2_StartAuthSession` の引数（nonceCaller 以降）。
pub(super) fn start_parameters(nonce_caller: &[u8; 32], encrypted_salt: &[u8]) -> Vec<u8> {
    Writer::default()
        .tpm2b(nonce_caller)
        .tpm2b(encrypted_salt)
        .u8(SE_HMAC)
        .u16(ALG_XOR)
        .u16(ALG_SHA256)
        .u16(ALG_SHA256)
        .0
}

/// 1 回だけ使う認可セッション（`continueSession` を立てないので、成功すると TPM が閉じる）。
pub(super) struct Session {
    pub(super) handle: u32,
    nonce_caller: [u8; 32],
    nonce_tpm: Vec<u8>,
    /// セッション鍵に認可値をつないだもの（HMAC とパラメータ暗号化の鍵）。
    value: Zeroizing<Vec<u8>>,
    attributes: u8,
}

impl Session {
    pub(super) fn new(
        handle: u32,
        salt: &[u8; 32],
        nonce_caller: [u8; 32],
        nonce_tpm: &[u8],
        auth_value: &[u8],
        attributes: u8,
    ) -> Self {
        let mut value = kdfa(salt, "ATH", nonce_tpm, &nonce_caller, 32);
        value.extend_from_slice(auth_value);
        Self {
            handle,
            nonce_caller,
            nonce_tpm: nonce_tpm.to_vec(),
            value,
            attributes,
        }
    }

    /// 先頭の引数（`TPM2B`）の中身を暗号化する。`decrypt` 属性のセッションで使う。
    pub(super) fn encrypt_first_parameter(&self, parameters: &mut [u8]) -> Result<(), String> {
        let short = || "no parameter to encrypt".to_string();
        let (size, rest) = parameters.split_at_mut_checked(2).ok_or_else(short)?;
        let len = usize::from(u16::from_be_bytes([size[0], size[1]]));
        let data = rest.get_mut(..len).ok_or_else(short)?;
        let mask = kdfa(&self.value, "XOR", &self.nonce_caller, &self.nonce_tpm, len);
        for (byte, mask) in data.iter_mut().zip(mask.iter()) {
            *byte ^= mask;
        }
        Ok(())
    }

    /// コマンドの認可領域。`parameters` は暗号化した後のもの。
    pub(super) fn authorization(&self, code: u32, name: &[u8], parameters: &[u8]) -> Vec<u8> {
        let command_hash = sha256(&[&code.to_be_bytes(), name, parameters]);
        let mac = hmac256(
            &self.value,
            &[
                &command_hash,
                &self.nonce_caller,
                &self.nonce_tpm,
                &[self.attributes],
            ],
        );
        Writer::default()
            .u32(self.handle)
            .tpm2b(&self.nonce_caller)
            .u8(self.attributes)
            .tpm2b(&mac)
            .0
    }

    /// 成功した応答の認可領域を確かめる。
    pub(super) fn verify_response(
        &self,
        code: u32,
        parameters: &[u8],
        nonce_tpm: &[u8],
        attributes: u8,
        mac: &[u8],
    ) -> bool {
        let response_hash = sha256(&[&0u32.to_be_bytes(), &code.to_be_bytes(), parameters]);
        let mut expected =
            Hmac::<Sha256>::new_from_slice(&self.value).expect("HMAC takes keys of any length");
        for part in [
            &response_hash[..],
            nonce_tpm,
            &self.nonce_caller,
            &[attributes],
        ] {
            expected.update(part);
        }
        expected.verify_slice(mac).is_ok()
    }
}
