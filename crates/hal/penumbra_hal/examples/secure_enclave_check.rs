//! Secure Enclave の署名器を実機で確かめる。Mac のログイン画面のターミナルで実行する。
//!
//! ```text
//! cargo run -p penumbra_hal --no-default-features --example secure_enclave_check
//! cargo run -p penumbra_hal --no-default-features --example secure_enclave_check -- --create-only
//! ```
//!
//! 引数なしでは、鍵を作り、本人確認（Touch ID かパスワード）を経て署名し、承認の検証まで通す。
//! `--create-only` は鍵を作るだけで、本人確認を求めない（SSH からも試せる）。

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use penumbra_capability::attestation::{ApprovalChallenge, ApprovalSigner, DeviceRegistry};
    use penumbra_hal::secure_enclave::SecureEnclaveSigner;
    use uuid::Uuid;

    let signer = SecureEnclaveSigner::generate()?;
    println!(
        "created a Secure Enclave key: device {}",
        signer.device_id()
    );
    if std::env::args().any(|a| a == "--create-only") {
        return Ok(());
    }

    let mut devices = DeviceRegistry::new();
    devices.register_signer("human", &signer)?;
    let challenge = ApprovalChallenge {
        branch_id: Uuid::from_u128(1),
        effect_id: Uuid::from_u128(2),
        base_revision: 0,
        approver_user_id: "human".to_string(),
        nonce: Uuid::from_u128(3),
        summary: "Secure Enclave check".to_string(),
        payload_digest: ApprovalChallenge::payload_digest(&[b"check"]),
    };
    println!("confirm with Touch ID (or your password) ...");
    let attestation = signer.sign(&challenge)?;
    devices.verify(&challenge, &attestation)?;
    println!("OK: the signature verifies against the registered device");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("secure_enclave_check runs on macOS only");
}
