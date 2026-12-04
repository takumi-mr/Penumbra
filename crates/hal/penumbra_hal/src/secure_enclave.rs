//! Apple Secure Enclave の鍵で承認に署名する（macOS、ADR-0096）。
//!
//! 秘密鍵は Secure Enclave の中で作られ、取り出せない。署名のたびに、システムが利用者の
//! 本人確認（Touch ID かログインパスワード）を求める。鍵はキーチェーンに**保存しない**ため、
//! プロセスが終わると失われ、起動のたびに作り直して登録する。
//!
//! 本人確認の画面は、Mac にログインしている画面（GUI セッション）にだけ出せる。SSH などの
//! 画面のないセッションからの署名は失敗する。

use penumbra_capability::attestation::{
    ApprovalAttestation, ApprovalChallenge, ApprovalSigner, DeviceKind, DevicePublicKey,
    SignerError,
};
use security_framework::access_control::{ProtectionMode, SecAccessControl};
use security_framework::key::{Algorithm, GenerateKeyOptions, KeyType, SecKey, Token};
use security_framework_sys::access_control::{
    kSecAccessControlPrivateKeyUsage, kSecAccessControlUserPresence,
};
use std::fmt;

/// 利用者が本人確認を取り消した（`errSecUserCanceled`）。
const ERR_USER_CANCELED: isize = -128;
/// 本人確認に失敗した（`errSecAuthFailed`）。
const ERR_AUTH_FAILED: isize = -25293;
/// 利用者が本人確認の画面を閉じた（`LAErrorUserCancel`）。
const LA_ERROR_USER_CANCEL: isize = -2;

/// Secure Enclave の P-256 鍵による承認署名器。
pub struct SecureEnclaveSigner {
    key: SecKey,
    public_key: DevicePublicKey,
}

impl SecureEnclaveSigner {
    /// Secure Enclave の中に新しい鍵を作る。鍵はプロセスの終了とともに失われる。
    /// 鍵を作るだけでは本人確認は求めない。
    ///
    /// # Errors
    /// Secure Enclave がない Mac、またはシステムが鍵の作成を拒んだ場合。
    pub fn generate() -> Result<Self, SignerError> {
        let access = SecAccessControl::create_with_protection(
            Some(ProtectionMode::AccessibleWhenUnlockedThisDeviceOnly),
            kSecAccessControlPrivateKeyUsage | kSecAccessControlUserPresence,
        )
        .map_err(|e| SignerError::Unavailable(format!("access control: {e}")))?;
        let mut options = GenerateKeyOptions::default();
        options
            .set_key_type(KeyType::ec_sec_prime_random())
            .set_size_in_bits(256)
            .set_token(Token::SecureEnclave)
            .set_access_control(access)
            .set_label("Penumbra approval key");
        // `set_location` を呼ばないので、鍵はキーチェーンに保存されない
        let key = SecKey::new(&options)
            .map_err(|e| SignerError::Unavailable(format!("Secure Enclave key: {e}")))?;
        let point = key
            .public_key()
            .and_then(|k| k.external_representation())
            .ok_or_else(|| {
                SignerError::Unavailable("Secure Enclave public key is not readable".to_string())
            })?;
        let public_key = DevicePublicKey::from_sec1_bytes(&point)
            .map_err(|e| SignerError::Unavailable(e.to_string()))?;
        Ok(Self { key, public_key })
    }
}

impl fmt::Debug for SecureEnclaveSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecureEnclaveSigner({})", self.public_key.device_id())
    }
}

impl ApprovalSigner for SecureEnclaveSigner {
    fn kind(&self) -> DeviceKind {
        DeviceKind::SecureEnclave
    }

    fn public_key(&self) -> DevicePublicKey {
        self.public_key.clone()
    }

    /// 本人確認が終わるまで呼び出し元のスレッドを止める。
    fn sign(&self, challenge: &ApprovalChallenge) -> Result<ApprovalAttestation, SignerError> {
        let der = self
            .key
            .create_signature(
                Algorithm::ECDSASignatureMessageX962SHA256,
                &challenge.signing_bytes(),
            )
            .map_err(|e| match e.code() {
                ERR_USER_CANCELED | ERR_AUTH_FAILED | LA_ERROR_USER_CANCEL => {
                    SignerError::UserVerificationDenied
                }
                code => SignerError::Unavailable(format!("Secure Enclave signing ({code}): {e}")),
            })?;
        ApprovalAttestation::from_der_signature(self.public_key.device_id(), &der)
            .map_err(|e| SignerError::Unavailable(e.to_string()))
    }
}
