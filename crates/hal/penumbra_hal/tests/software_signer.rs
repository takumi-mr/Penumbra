//! `SoftwareSigner` が `DeviceRegistry` の検証を通る署名を作ること（ADR-0041）。

use penumbra_capability::attestation::{
    ApprovalChallenge, ApprovalSigner, AttestationError, DeviceKind, DeviceRegistry,
};
use penumbra_hal::signer::SoftwareSigner;
use uuid::Uuid;

fn challenge(approver: &str) -> ApprovalChallenge {
    ApprovalChallenge {
        branch_id: Uuid::from_u128(10),
        effect_id: Uuid::from_u128(20),
        base_revision: 1,
        approver_user_id: approver.to_string(),
        nonce: Uuid::from_u128(30),
        summary: "Publish release".to_string(),
        payload_digest: [7; 32],
    }
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn generated_signer_produces_verifiable_attestations() {
    let signer = SoftwareSigner::generate().expect("generate");
    assert_eq!(signer.kind(), DeviceKind::Software);

    let mut registry = DeviceRegistry::new();
    let device_id = registry
        .register_signer("alice", &signer)
        .expect("register");
    assert_eq!(device_id, signer.device_id());

    let c = challenge("alice");
    let attestation = signer.sign(&c).expect("sign");
    assert_eq!(attestation.device_id, device_id);
    let device = registry.verify(&c, &attestation).expect("verify");
    assert!(!device.kind.is_hardware_backed());
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn generated_keys_are_distinct_and_not_interchangeable() {
    let a = SoftwareSigner::generate().expect("generate a");
    let b = SoftwareSigner::generate().expect("generate b");
    assert_ne!(a.device_id(), b.device_id());

    let mut registry = DeviceRegistry::new();
    registry.register_signer("alice", &a).expect("register");
    let c = challenge("alice");
    let err = registry
        .verify(&c, &b.sign(&c).expect("sign"))
        .expect_err("b is not registered");
    assert_eq!(err, AttestationError::UnknownDevice(b.device_id()));
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn debug_output_does_not_leak_the_private_key() {
    let scalar = [0x11; 32];
    let signer = SoftwareSigner::from_scalar_bytes(&scalar).expect("signer");
    let debug = format!("{signer:?}");
    assert!(!debug.contains("1111111111"), "{debug}");
    assert!(debug.contains("InMemoryP256Key"), "{debug}");
}
