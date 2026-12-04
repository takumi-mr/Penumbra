//! TPM 2.0 のコマンドと応答のバイト列（TCG TPM 2.0 Library、Part 2・3）。整数はビッグエンディアン。

pub(super) const ST_NO_SESSIONS: u16 = 0x8001;
pub(super) const ST_SESSIONS: u16 = 0x8002;
pub(super) const ST_HASHCHECK: u16 = 0x8024;

pub(super) const CC_CREATE_PRIMARY: u32 = 0x0131;
pub(super) const CC_CREATE: u32 = 0x0153;
pub(super) const CC_LOAD: u32 = 0x0157;
pub(super) const CC_SIGN: u32 = 0x015D;
pub(super) const CC_FLUSH_CONTEXT: u32 = 0x0165;
pub(super) const CC_START_AUTH_SESSION: u32 = 0x0176;

pub(super) const RH_OWNER: u32 = 0x4000_0001;
pub(super) const RH_NULL: u32 = 0x4000_0007;
pub(super) const RS_PW: u32 = 0x4000_0009;

pub(super) const ALG_AES: u16 = 0x0006;
pub(super) const ALG_XOR: u16 = 0x000A;
pub(super) const ALG_SHA256: u16 = 0x000B;
pub(super) const ALG_NULL: u16 = 0x0010;
pub(super) const ALG_ECDSA: u16 = 0x0018;
pub(super) const ALG_ECC: u16 = 0x0023;
pub(super) const ALG_CFB: u16 = 0x0043;
pub(super) const ECC_NIST_P256: u16 = 0x0003;

/// 親鍵（TCG の ECC P-256 ストレージ鍵の標準テンプレートの属性）:
/// fixedTPM・fixedParent・sensitiveDataOrigin・userWithAuth・noDA・restricted・decrypt。
const STORAGE_ATTRIBUTES: u32 = 0x0003_0472;
/// 署名鍵: fixedTPM・fixedParent・sensitiveDataOrigin・userWithAuth・sign。
/// noDA を立てないので、PIN の誤りは TPM の辞書攻撃防御で数えられる。
const SIGNING_ATTRIBUTES: u32 = 0x0004_0072;

/// 組み立て中のバイト列。
#[derive(Default)]
pub(super) struct Writer(pub(super) Vec<u8>);

impl Writer {
    pub(super) fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }

    pub(super) fn u16(self, v: u16) -> Self {
        self.bytes(&v.to_be_bytes())
    }

    pub(super) fn u32(self, v: u32) -> Self {
        self.bytes(&v.to_be_bytes())
    }

    pub(super) fn bytes(mut self, v: &[u8]) -> Self {
        self.0.extend_from_slice(v);
        self
    }

    /// 長さ（u16）付きのバイト列（`TPM2B`）。呼び出し側が渡すのは数百バイトまで。
    pub(super) fn tpm2b(self, v: &[u8]) -> Self {
        let len = u16::try_from(v.len()).expect("TPM2B values built here are short");
        self.u16(len).bytes(v)
    }
}

/// 応答の読み取り。足りなければ `None`。
pub(super) struct Reader<'a>(pub(super) &'a [u8]);

impl<'a> Reader<'a> {
    pub(super) fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }

    pub(super) fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    pub(super) fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }

    pub(super) fn u32(&mut self) -> Option<u32> {
        self.bytes(4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(super) fn tpm2b(&mut self) -> Option<&'a [u8]> {
        let len = self.u16()?;
        self.bytes(usize::from(len))
    }
}

/// 親鍵の `TPMT_PUBLIC` のうち、公開点（unique）より前の部分。
pub(super) fn storage_template() -> Vec<u8> {
    Writer::default()
        .u16(ALG_ECC)
        .u16(ALG_SHA256)
        .u32(STORAGE_ATTRIBUTES)
        .tpm2b(&[])
        .u16(ALG_AES)
        .u16(128)
        .u16(ALG_CFB)
        .u16(ALG_NULL)
        .u16(ECC_NIST_P256)
        .u16(ALG_NULL)
        .0
}

/// 署名鍵の `TPMT_PUBLIC` のうち、公開点より前の部分。
pub(super) fn signing_template() -> Vec<u8> {
    Writer::default()
        .u16(ALG_ECC)
        .u16(ALG_SHA256)
        .u32(SIGNING_ATTRIBUTES)
        .tpm2b(&[])
        .u16(ALG_NULL)
        .u16(ALG_ECDSA)
        .u16(ALG_SHA256)
        .u16(ECC_NIST_P256)
        .u16(ALG_NULL)
        .0
}

/// 公開点が空の `TPMT_PUBLIC`（鍵の生成に渡す形）。
pub(super) fn with_empty_point(template: Vec<u8>) -> Vec<u8> {
    Writer(template).tpm2b(&[]).tpm2b(&[]).0
}

/// `TPMT_PUBLIC` が `template` どおりの鍵であることを確かめ、SEC1 非圧縮形式の公開点を返す。
pub(super) fn public_point(public: &[u8], template: &[u8]) -> Option<[u8; 65]> {
    let mut unique = Reader(public.strip_prefix(template)?);
    let x = unique.tpm2b()?;
    let y = unique.tpm2b()?;
    if !unique.0.is_empty() {
        return None;
    }
    let mut point = [0u8; 65];
    point[0] = 0x04;
    point[1..33].copy_from_slice(&fixed32(x)?);
    point[33..].copy_from_slice(&fixed32(y)?);
    Some(point)
}

/// 先頭の 0 が省かれた整数を 32 バイトにそろえる。
pub(super) fn fixed32(v: &[u8]) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    let start = out.len().checked_sub(v.len())?;
    out[start..].copy_from_slice(v);
    Some(out)
}
