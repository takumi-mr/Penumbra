//! 承認署名デバイス（ADR-0041）。

use penumbra_capability::attestation::{
    ApprovalAttestation, ApprovalChallenge, ApprovalSigner, DeviceKind, DevicePublicKey,
    InMemoryP256Key, SignerError,
};

/// メモリ上に秘密鍵を持つソフトウェア署名器。
///
/// **本人確認（生体認証・PIN）を行わない**ため、`DeviceKind::Software` として登録される。
/// 同じプロセスのコードなら誰でも署名できるので、開発・テスト以外で使ってはならない。
/// `penumbrad` では `--dev-attestation` を明示したときだけ生成する。
#[derive(Debug)]
pub struct SoftwareSigner {
    key: InMemoryP256Key,
}

impl SoftwareSigner {
    /// OS の乱数源から新しい鍵を生成する。鍵はプロセス終了とともに失われる。
    ///
    /// # Errors
    /// OS の乱数源が利用できない場合。
    pub fn generate() -> Result<Self, SignerError> {
        loop {
            let mut scalar = [0u8; 32];
            getrandom::getrandom(&mut scalar)
                .map_err(|e| SignerError::Unavailable(format!("OS random source: {e}")))?;
            // 0 や曲線の位数以上のスカラー（確率 ~2^-32）は引き直す
            if let Ok(key) = InMemoryP256Key::from_scalar_bytes(&scalar) {
                return Ok(Self { key });
            }
        }
    }

    /// 決定的な鍵から作る（テスト用）。
    ///
    /// # Errors
    /// スカラーが P-256 の秘密鍵として不正な場合。
    pub fn from_scalar_bytes(bytes: &[u8; 32]) -> Result<Self, SignerError> {
        InMemoryP256Key::from_scalar_bytes(bytes)
            .map(|key| Self { key })
            .map_err(|e| SignerError::Unavailable(e.to_string()))
    }
}

impl ApprovalSigner for SoftwareSigner {
    fn kind(&self) -> DeviceKind {
        DeviceKind::Software
    }

    fn public_key(&self) -> DevicePublicKey {
        self.key.public_key()
    }

    fn sign(&self, challenge: &ApprovalChallenge) -> Result<ApprovalAttestation, SignerError> {
        Ok(self.key.sign(challenge))
    }
}
