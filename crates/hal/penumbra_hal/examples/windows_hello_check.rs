//! Windows Hello の署名器を実機で確かめる。Windows か WSL で、画面にログインした状態で実行する。
//!
//! ```text
//! cargo run -p penumbra_hal --no-default-features --example windows_hello_check
//! cargo run -p penumbra_hal --no-default-features --example windows_hello_check -- --delete-approval-key
//! ```
//!
//! 引数なしでは、確認用の鍵を作り（本人確認）、2 回署名して（それぞれ本人確認）承認の検証まで
//! 通し、確認用の鍵を削除する。`--delete-approval-key` は `penumbrad` の承認鍵を削除する。

use penumbra_capability::attestation::{ApprovalChallenge, ApprovalSigner, DeviceRegistry};
use penumbra_hal::windows_hello::{APPROVAL_KEY_NAME, WindowsHelloHelper, WindowsHelloSigner};
use uuid::Uuid;

const CHECK_KEY_NAME: &str = "PenumbraCheck";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().any(|a| a == "--delete-approval-key") {
        WindowsHelloHelper::spawn()?.delete_key(APPROVAL_KEY_NAME)?;
        println!("deleted the key '{APPROVAL_KEY_NAME}'");
        return Ok(());
    }

    println!("opening the key '{CHECK_KEY_NAME}' (confirm if Windows asks) ...");
    let signer = WindowsHelloSigner::open(WindowsHelloHelper::spawn()?, CHECK_KEY_NAME)?;
    println!("opened: device {}", signer.device_id());
    let checked = sign_twice(&signer);
    drop(signer);
    WindowsHelloHelper::spawn()?.delete_key(CHECK_KEY_NAME)?;
    println!("deleted the key '{CHECK_KEY_NAME}'");
    checked
}

fn sign_twice(signer: &WindowsHelloSigner) -> Result<(), Box<dyn std::error::Error>> {
    let mut devices = DeviceRegistry::new();
    devices.register_signer("human", signer)?;
    for attempt in 1..=2_u128 {
        let challenge = ApprovalChallenge {
            branch_id: Uuid::from_u128(1),
            effect_id: Uuid::from_u128(2),
            base_revision: 0,
            approver_user_id: "human".to_string(),
            nonce: Uuid::from_u128(attempt),
            summary: "Windows Hello check".to_string(),
            payload_digest: ApprovalChallenge::payload_digest(&[b"check"]),
        };
        println!("signature {attempt} of 2: confirm in the Windows Hello prompt ...");
        let attestation = signer.sign(&challenge)?;
        devices.verify(&challenge, &attestation)?;
        println!("OK: signature {attempt} verifies against the registered key");
    }
    Ok(())
}
