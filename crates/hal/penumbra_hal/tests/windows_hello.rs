//! Windows Hello の署名器を、同じ行プロトコルを話す代役のスクリプトで確かめる（ADR-0100）。
//! 実機の確認は `examples/windows_hello_check.rs`。

#![cfg(unix)]

use penumbra_capability::attestation::{
    ApprovalChallenge, ApprovalSigner, DeviceKind, DeviceRegistry, SignerError,
};
use penumbra_hal::windows_hello::{WindowsHelloHelper, WindowsHelloSigner};
use std::path::Path;
use std::time::Duration;
use uuid::Uuid;

const PATIENT: Duration = Duration::from_secs(30);

fn helper(mode: &str, timeout: Duration) -> WindowsHelloHelper {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = manifest.join("tests/fixtures/fake-windows-hello.sh");
    let fixtures = manifest.join("../../core/penumbra_capability/tests/fixtures");
    WindowsHelloHelper::spawn_program(
        Path::new("/bin/sh"),
        [script.as_os_str(), mode.as_ref(), fixtures.as_os_str()],
        timeout,
    )
    .expect("spawn the stand-in")
}

fn open(mode: &str) -> Result<WindowsHelloSigner, SignerError> {
    WindowsHelloSigner::open(helper(mode, PATIENT), "PenumbraTest")
}

/// `penumbra_capability` の RSA フィクスチャが署名している challenge。
fn challenge() -> ApprovalChallenge {
    ApprovalChallenge {
        branch_id: Uuid::from_u128(10),
        effect_id: Uuid::from_u128(20),
        base_revision: 1,
        approver_user_id: "alice".to_string(),
        nonce: Uuid::from_u128(30),
        summary: "Publish release".to_string(),
        payload_digest: [7; 32],
    }
}

fn unavailable(result: Result<WindowsHelloSigner, SignerError>) -> String {
    match result {
        Err(SignerError::Unavailable(reason)) => reason,
        other => panic!("expected an unavailable signer, got {other:?}"),
    }
}

#[test]
#[cfg_attr(miri, ignore = "spawns a helper process")]
fn a_signature_from_the_helper_verifies_against_the_enrolled_key() {
    for mode in ["ok", "noisy"] {
        let signer = open(mode).expect("open");
        assert_eq!(signer.kind(), DeviceKind::WindowsHello);
        let mut devices = DeviceRegistry::new();
        devices.register_signer("alice", &signer).expect("register");
        // 同じヘルパーで繰り返し署名できる
        for _ in 0..2 {
            let attestation = signer.sign(&challenge()).expect("sign");
            devices.verify(&challenge(), &attestation).expect("verify");
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "spawns a helper process")]
fn a_cancelled_prompt_is_reported_as_denied() {
    let signer = open("deny-sign").expect("open");
    assert_eq!(
        signer.sign(&challenge()),
        Err(SignerError::UserVerificationDenied)
    );
}

#[test]
#[cfg_attr(miri, ignore = "spawns a helper process")]
fn a_different_key_in_a_signing_reply_is_not_used() {
    let signer = open("replaced").expect("open");
    assert!(matches!(
        signer.sign(&challenge()),
        Err(SignerError::Unavailable(_))
    ));
}

#[test]
#[cfg_attr(miri, ignore = "spawns a helper process")]
fn bad_replies_make_the_signer_unavailable() {
    assert!(unavailable(open("unsupported")).contains("not set up"));
    assert!(unavailable(open("weak")).contains("public key"));
    assert!(unavailable(open("garbage")).contains("unreadable"));
    assert!(unavailable(open("exit")).contains("helper"));
}

#[test]
#[cfg_attr(miri, ignore = "spawns a helper process")]
fn a_silent_helper_times_out_and_is_not_reused() {
    let mut silent = helper("silent", Duration::from_millis(200));
    let first = silent.delete_key("PenumbraTest");
    assert!(
        matches!(&first, Err(SignerError::Unavailable(r)) if r.contains("in time")),
        "{first:?}"
    );
    let second = silent.delete_key("PenumbraTest");
    assert!(
        matches!(&second, Err(SignerError::Unavailable(r)) if r.contains("closed")),
        "{second:?}"
    );
}

#[test]
#[cfg_attr(miri, ignore = "spawns a helper process")]
fn key_names_that_could_change_the_request_are_refused() {
    for name in ["", "two words", "a\nsign b", &"x".repeat(65)] {
        let result = WindowsHelloSigner::open(helper("ok", PATIENT), name);
        assert!(unavailable(result).contains("invalid key name"), "{name:?}");
    }
    helper("ok", PATIENT)
        .delete_key("PenumbraTest")
        .expect("delete");
}
