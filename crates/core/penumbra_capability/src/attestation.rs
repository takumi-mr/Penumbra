//! 不可逆操作の承認に対するハードウェア署名（ADR-0041）。
//!
//! `Irreversible` な Effect を Main へコミットするには、承認者本人に登録された署名デバイス
//! （TPM / Secure Enclave / Windows Hello。開発時はソフトウェア鍵）で `ApprovalChallenge` に
//! 署名した `ApprovalAttestation` が必要になる。署名方式は、TPM と Secure Enclave が対応する
//! ECDSA P-256（SHA-256）と、Windows Hello の RSASSA-PKCS1-v1_5（SHA-256、ADR-0100）。
//! どちらで検証するかは**登録した公開鍵**が決め、署名の側からは選べない。
//!
//! このモジュールは純粋な検証ロジックと、署名デバイスの抽象（`ApprovalSigner`）だけを持つ。
//! デバイスの実装（ハードウェアへのアクセス）は `penumbra_hal` に閉じ込める。

use p256::ecdsa::signature::{Signer as _, Verifier as _};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use rsa::PublicKey as RsaPublicKey;
use rsa::pkcs1v15;
use rsa::pkcs8::{DecodePublicKey as _, EncodePublicKey as _};
use rsa::traits::PublicKeyParts as _;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use uuid::Uuid;

/// 署名対象バイト列の先頭に置くドメイン分離タグ。
const CHALLENGE_DOMAIN: &[u8] = b"penumbra/approval-attestation/v1";

/// 受け付ける RSA の法のビット数。下限は安全性のため、上限は検証の負荷を抑えるため。
const RSA_MODULUS_BITS: std::ops::RangeInclusive<u32> = 2048..=4096;

/// 署名デバイスの識別子（公開鍵の正規形の SHA-256 先頭 16 バイト）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(pub [u8; 16]);

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({self})")
    }
}

/// 署名デバイスの種類。登録時に宣言し、監査ログに残す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    /// メモリ上のソフトウェア鍵。本人確認（生体認証）を伴わない開発・テスト専用。
    Software,
    /// TPM 2.0 に保存された鍵。
    Tpm,
    /// Apple Secure Enclave に保存された鍵。
    SecureEnclave,
    /// Windows Hello の鍵。鍵が TPM にあるかどうかは確かめていない（ADR-0100）。
    WindowsHello,
}

impl DeviceKind {
    /// 署名のたびにハードウェアが本人確認（生体認証・PIN）を要求する種類か。
    #[must_use]
    pub fn is_hardware_backed(self) -> bool {
        !matches!(self, Self::Software)
    }
}

/// 検証済みのデバイス公開鍵（ECDSA P-256 か RSA）。
#[derive(Clone)]
pub struct DevicePublicKey {
    /// 正規形（P-256 は SEC1 非圧縮形式、RSA は `SubjectPublicKeyInfo` の DER）。
    encoded: Vec<u8>,
    verifier: Verifier,
}

#[derive(Clone)]
enum Verifier {
    P256(VerifyingKey),
    Rsa(pkcs1v15::VerifyingKey<rsa::sha2::Sha256>),
}

impl DevicePublicKey {
    /// SEC1 形式（圧縮・非圧縮）の P-256 公開鍵を読み込む。
    ///
    /// # Errors
    /// 曲線上の有効な点でなければ `AttestationError::InvalidPublicKey`。
    pub fn from_sec1_bytes(bytes: &[u8]) -> Result<Self, AttestationError> {
        VerifyingKey::from_sec1_bytes(bytes)
            .map(Self::p256)
            .map_err(|_| AttestationError::InvalidPublicKey)
    }

    /// `SubjectPublicKeyInfo`（DER）形式の RSA 公開鍵を読み込む。
    ///
    /// # Errors
    /// RSA の公開鍵として読めないか、法が 2048〜4096 ビットでなければ
    /// `AttestationError::InvalidPublicKey`。
    pub fn from_rsa_spki_der(der: &[u8]) -> Result<Self, AttestationError> {
        let key = RsaPublicKey::from_public_key_der(der)
            .map_err(|_| AttestationError::InvalidPublicKey)?;
        if !RSA_MODULUS_BITS.contains(&key.n().bit_width()) {
            return Err(AttestationError::InvalidPublicKey);
        }
        let encoded = key
            .to_public_key_der()
            .map_err(|_| AttestationError::InvalidPublicKey)?
            .into_vec();
        Ok(Self {
            encoded,
            verifier: Verifier::Rsa(pkcs1v15::VerifyingKey::new(key)),
        })
    }

    fn p256(key: VerifyingKey) -> Self {
        Self {
            encoded: key.to_sec1_point(false).as_bytes().to_vec(),
            verifier: Verifier::P256(key),
        }
    }

    /// 正規形のバイト列。P-256 は SEC1 非圧縮形式（65 バイト）、RSA は `SubjectPublicKeyInfo`
    /// の DER。
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.encoded
    }

    /// 公開鍵から導出したデバイス ID。
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        let digest = Sha256::digest(&self.encoded);
        let mut id = [0u8; 16];
        id.copy_from_slice(&digest[..16]);
        DeviceId(id)
    }

    fn verify(&self, message: &[u8], signature: &[u8]) -> bool {
        match &self.verifier {
            Verifier::P256(key) => {
                Signature::from_slice(signature).is_ok_and(|sig| key.verify(message, &sig).is_ok())
            }
            Verifier::Rsa(key) => pkcs1v15::Signature::try_from(signature)
                .is_ok_and(|sig| key.verify(message, &sig).is_ok()),
        }
    }
}

impl PartialEq for DevicePublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.encoded == other.encoded
    }
}

impl Eq for DevicePublicKey {}

impl fmt::Debug for DevicePublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DevicePublicKey({})", self.device_id())
    }
}

/// 承認者が署名する内容。ストアが承認待ちブランチから組み立てる。
///
/// 署名は「誰が・どのブランチの・どの Effect を・どの Main の上で・何を実行するか」に束縛される。
/// 自動リベースで `base_revision` や差分が変われば、以前の署名は無効になる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalChallenge {
    pub branch_id: Uuid,
    pub effect_id: Uuid,
    pub base_revision: u64,
    pub approver_user_id: String,
    /// ブランチごとにストアが発行する使い捨て値。
    pub nonce: Uuid,
    /// 人間に提示する Effect の要約。
    pub summary: String,
    /// 実行される Effect と Main への差分のハッシュ（`payload_digest` で計算）。
    pub payload_digest: [u8; 32],
}

impl ApprovalChallenge {
    /// Effect と差分のシリアライズ表現から `payload_digest` を計算する。
    /// 各部分は長さ付きで連結するため、境界をずらした衝突は起きない。
    #[must_use]
    pub fn payload_digest(parts: &[&[u8]]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        for part in parts {
            hasher.update((part.len() as u64).to_be_bytes());
            hasher.update(part);
        }
        hasher.finalize().into()
    }

    /// 署名対象の正規化バイト列（ドメイン分離タグ＋長さ付きフィールド）。
    #[must_use]
    pub fn signing_bytes(&self) -> Vec<u8> {
        fn field(out: &mut Vec<u8>, bytes: &[u8]) {
            out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
            out.extend_from_slice(bytes);
        }
        let mut out = Vec::with_capacity(160 + self.approver_user_id.len() + self.summary.len());
        field(&mut out, CHALLENGE_DOMAIN);
        field(&mut out, self.branch_id.as_bytes());
        field(&mut out, self.effect_id.as_bytes());
        field(&mut out, &self.base_revision.to_be_bytes());
        field(&mut out, self.approver_user_id.as_bytes());
        field(&mut out, self.nonce.as_bytes());
        field(&mut out, self.summary.as_bytes());
        field(&mut out, &self.payload_digest);
        out
    }
}

/// `ApprovalChallenge` に対する署名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalAttestation {
    pub device_id: DeviceId,
    /// SHA-256 の署名。形式は署名デバイスの鍵で決まる: P-256 は r ‖ s の固定長 64 バイト、
    /// RSA は RSASSA-PKCS1-v1_5（法と同じ長さ）。
    pub signature: Vec<u8>,
}

impl ApprovalAttestation {
    /// DER 形式（ASN.1、X9.62）の ECDSA P-256 署名から作る。ハードウェアの署名 API
    /// （Secure Enclave など）はこの形式で返す。
    ///
    /// # Errors
    /// DER として読めないか、r・s が範囲外なら `AttestationError::InvalidSignature`。
    pub fn from_der_signature(device_id: DeviceId, der: &[u8]) -> Result<Self, AttestationError> {
        let signature = Signature::from_der(der).map_err(|_| AttestationError::InvalidSignature)?;
        Ok(Self {
            device_id,
            signature: signature.to_bytes().to_vec(),
        })
    }
}

/// 登録済みの署名デバイス。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRegistration {
    pub device_id: DeviceId,
    pub owner_user_id: String,
    pub kind: DeviceKind,
    pub public_key: DevicePublicKey,
}

/// ユーザーごとの署名デバイス登録簿。起動時に構成し、ストアへ渡す。
#[derive(Debug, Clone, Default)]
pub struct DeviceRegistry {
    devices: BTreeMap<DeviceId, DeviceRegistration>,
}

impl DeviceRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// デバイスを `owner_user_id` の署名デバイスとして登録する。
    ///
    /// # Errors
    /// 同じ公開鍵が別ユーザーに登録済みなら `AttestationError::DeviceAlreadyRegistered`。
    pub fn register(
        &mut self,
        owner_user_id: impl Into<String>,
        kind: DeviceKind,
        public_key: DevicePublicKey,
    ) -> Result<DeviceId, AttestationError> {
        let device_id = public_key.device_id();
        let owner_user_id = owner_user_id.into();
        if let Some(existing) = self.devices.get(&device_id) {
            if existing.owner_user_id != owner_user_id {
                return Err(AttestationError::DeviceAlreadyRegistered { device_id });
            }
        }
        self.devices.insert(
            device_id,
            DeviceRegistration {
                device_id,
                owner_user_id,
                kind,
                public_key,
            },
        );
        Ok(device_id)
    }

    /// `ApprovalSigner` の公開鍵と種類をそのまま登録する。
    ///
    /// # Errors
    /// `register` と同じ。
    pub fn register_signer(
        &mut self,
        owner_user_id: impl Into<String>,
        signer: &dyn ApprovalSigner,
    ) -> Result<DeviceId, AttestationError> {
        self.register(owner_user_id, signer.kind(), signer.public_key())
    }

    #[must_use]
    pub fn get(&self, device_id: &DeviceId) -> Option<&DeviceRegistration> {
        self.devices.get(device_id)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.devices.len()
    }

    /// 署名を検証し、署名したデバイスの登録情報を返す。
    ///
    /// # Errors
    /// - 未登録のデバイス（`UnknownDevice`）
    /// - デバイスの所有者が承認者と異なる（`DeviceOwnerMismatch`）
    /// - 署名が challenge と一致しない（`InvalidSignature`）
    pub fn verify(
        &self,
        challenge: &ApprovalChallenge,
        attestation: &ApprovalAttestation,
    ) -> Result<&DeviceRegistration, AttestationError> {
        let device = self
            .devices
            .get(&attestation.device_id)
            .ok_or(AttestationError::UnknownDevice(attestation.device_id))?;
        if device.owner_user_id != challenge.approver_user_id {
            return Err(AttestationError::DeviceOwnerMismatch {
                device_id: device.device_id,
                owner: device.owner_user_id.clone(),
                approver: challenge.approver_user_id.clone(),
            });
        }
        if !device
            .public_key
            .verify(&challenge.signing_bytes(), &attestation.signature)
        {
            return Err(AttestationError::InvalidSignature);
        }
        Ok(device)
    }
}

/// 承認署名デバイスの抽象。実装は `penumbra_hal` に置く。
///
/// ハードウェア実装の `sign` は本人確認（生体認証・PIN）の完了までブロックしうる。
pub trait ApprovalSigner: Send + Sync + fmt::Debug {
    fn kind(&self) -> DeviceKind;

    fn public_key(&self) -> DevicePublicKey;

    fn device_id(&self) -> DeviceId {
        self.public_key().device_id()
    }

    /// `challenge` に署名する。
    ///
    /// # Errors
    /// デバイスが利用できない、または本人確認が拒否・中断された場合。
    fn sign(&self, challenge: &ApprovalChallenge) -> Result<ApprovalAttestation, SignerError>;
}

/// 秘密鍵をメモリに持つ P-256 署名器。`penumbra_hal` のソフトウェア署名器と
/// テストが共有する。鍵の生成（乱数）は呼び出し側の責務。
#[derive(Clone)]
pub struct InMemoryP256Key(SigningKey);

impl InMemoryP256Key {
    /// 32 バイトのスカラーから鍵を作る。
    ///
    /// # Errors
    /// スカラーが 0 または曲線の位数以上なら `AttestationError::InvalidPrivateKey`。
    pub fn from_scalar_bytes(bytes: &[u8; 32]) -> Result<Self, AttestationError> {
        SigningKey::from_slice(bytes)
            .map(Self)
            .map_err(|_| AttestationError::InvalidPrivateKey)
    }

    #[must_use]
    pub fn public_key(&self) -> DevicePublicKey {
        DevicePublicKey::p256(*self.0.verifying_key())
    }

    /// `challenge` に署名する（本人確認なし）。
    #[must_use]
    pub fn sign(&self, challenge: &ApprovalChallenge) -> ApprovalAttestation {
        let signature: Signature = self.0.sign(&challenge.signing_bytes());
        ApprovalAttestation {
            device_id: self.public_key().device_id(),
            signature: signature.to_bytes().to_vec(),
        }
    }
}

impl fmt::Debug for InMemoryP256Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 秘密鍵は出力しない
        write!(f, "InMemoryP256Key({})", self.public_key().device_id())
    }
}

/// 署名検証・登録の失敗。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttestationError {
    #[error("invalid device public key")]
    InvalidPublicKey,
    #[error("invalid P-256 private key")]
    InvalidPrivateKey,
    #[error("device {device_id} is already registered to another user")]
    DeviceAlreadyRegistered { device_id: DeviceId },
    #[error("device {0} is not registered")]
    UnknownDevice(DeviceId),
    #[error("device {device_id} belongs to '{owner}', not to approver '{approver}'")]
    DeviceOwnerMismatch {
        device_id: DeviceId,
        owner: String,
        approver: String,
    },
    #[error("signature does not match the approval challenge")]
    InvalidSignature,
}

/// 署名デバイス側の失敗。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignerError {
    #[error("signing device unavailable: {0}")]
    Unavailable(String),
    #[error("user verification was denied or cancelled")]
    UserVerificationDenied,
}
