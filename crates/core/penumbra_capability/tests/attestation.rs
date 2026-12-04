//! 承認署名の検証（ADR-0041）。決定的な鍵のみを使う純粋テスト。
//! 楕円曲線演算を含むテストは Miri では数分かかるため ignore し、通常の `cargo test` で検証する。

use penumbra_capability::attestation::{
    ApprovalAttestation, ApprovalChallenge, AttestationError, DeviceKind, DevicePublicKey,
    DeviceRegistry, InMemoryP256Key,
};
use uuid::Uuid;

fn key(seed: u8) -> InMemoryP256Key {
    InMemoryP256Key::from_scalar_bytes(&[seed; 32]).expect("valid scalar")
}

fn challenge(approver: &str) -> ApprovalChallenge {
    ApprovalChallenge {
        branch_id: Uuid::from_u128(1),
        effect_id: Uuid::from_u128(2),
        base_revision: 7,
        approver_user_id: approver.to_string(),
        nonce: Uuid::from_u128(3),
        summary: "Publish release v1.0.0".to_string(),
        payload_digest: ApprovalChallenge::payload_digest(&[b"effect", b"diff"]),
    }
}

fn registry_with(owner: &str, key: &InMemoryP256Key) -> DeviceRegistry {
    let mut registry = DeviceRegistry::new();
    registry
        .register(owner, DeviceKind::Software, key.public_key())
        .expect("register");
    registry
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn valid_signature_from_owner_device_is_accepted() {
    let alice = key(1);
    let registry = registry_with("alice", &alice);
    let c = challenge("alice");

    let device = registry.verify(&c, &alice.sign(&c)).expect("verify");
    assert_eq!(device.owner_user_id, "alice");
    assert_eq!(device.device_id, alice.public_key().device_id());
    assert_eq!(device.kind, DeviceKind::Software);
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn signature_is_bound_to_every_challenge_field() {
    let alice = key(1);
    let registry = registry_with("alice", &alice);
    let signed = challenge("alice");
    let attestation = alice.sign(&signed);

    let tampered: Vec<(&str, ApprovalChallenge)> = vec![
        (
            "branch_id",
            ApprovalChallenge {
                branch_id: Uuid::from_u128(9),
                ..signed.clone()
            },
        ),
        (
            "effect_id",
            ApprovalChallenge {
                effect_id: Uuid::from_u128(9),
                ..signed.clone()
            },
        ),
        (
            "base_revision",
            ApprovalChallenge {
                base_revision: 8,
                ..signed.clone()
            },
        ),
        (
            "nonce",
            ApprovalChallenge {
                nonce: Uuid::from_u128(9),
                ..signed.clone()
            },
        ),
        (
            "summary",
            ApprovalChallenge {
                summary: "Publish v6.6.6".into(),
                ..signed.clone()
            },
        ),
        (
            "payload_digest",
            ApprovalChallenge {
                payload_digest: ApprovalChallenge::payload_digest(&[b"effect", b"other"]),
                ..signed.clone()
            },
        ),
    ];
    for (field, c) in tampered {
        assert_eq!(
            registry.verify(&c, &attestation).expect_err(field),
            AttestationError::InvalidSignature,
            "changing {field} must invalidate the signature"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn device_of_another_user_is_rejected() {
    let alice = key(1);
    let registry = registry_with("alice", &alice);
    // mallory が alice のデバイスで「mallory として」承認しようとする
    let c = challenge("mallory");
    let err = registry
        .verify(&c, &alice.sign(&c))
        .expect_err("owner mismatch");
    assert!(
        matches!(err, AttestationError::DeviceOwnerMismatch { ref owner, ref approver, .. }
        if owner == "alice" && approver == "mallory")
    );
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn unregistered_device_is_rejected() {
    let registry = registry_with("alice", &key(1));
    let rogue = key(2);
    let c = challenge("alice");
    let err = registry
        .verify(&c, &rogue.sign(&c))
        .expect_err("unknown device");
    assert_eq!(
        err,
        AttestationError::UnknownDevice(rogue.public_key().device_id())
    );
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn signature_from_other_key_under_registered_device_id_is_rejected() {
    let alice = key(1);
    let registry = registry_with("alice", &alice);
    let c = challenge("alice");
    // 登録済みデバイス ID を名乗りつつ別の鍵で署名
    let forged = ApprovalAttestation {
        device_id: alice.public_key().device_id(),
        signature: key(2).sign(&c).signature,
    };
    assert_eq!(
        registry.verify(&c, &forged).expect_err("forged"),
        AttestationError::InvalidSignature
    );
    let garbage = ApprovalAttestation {
        signature: vec![0xff; 64],
        ..forged
    };
    assert_eq!(
        registry.verify(&c, &garbage).expect_err("garbage"),
        AttestationError::InvalidSignature
    );
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn device_cannot_be_registered_to_two_users() {
    let shared = key(1);
    let mut registry = registry_with("alice", &shared);
    // 同じ所有者での再登録は冪等
    registry
        .register("alice", DeviceKind::Software, shared.public_key())
        .expect("idempotent");
    assert_eq!(registry.len(), 1);

    let err = registry
        .register("bob", DeviceKind::Software, shared.public_key())
        .expect_err("second owner");
    assert!(matches!(
        err,
        AttestationError::DeviceAlreadyRegistered { .. }
    ));
    assert_eq!(
        registry
            .get(&shared.public_key().device_id())
            .map(|d| d.owner_user_id.as_str()),
        Some("alice")
    );
}

#[test]
#[cfg_attr(miri, ignore = "P-256 scalar multiplication takes minutes under Miri")]
fn public_key_round_trips_and_invalid_keys_are_rejected() {
    let pk = key(1).public_key();
    let bytes = pk.as_bytes();
    assert_eq!(bytes.len(), 65);
    assert_eq!(DevicePublicKey::from_sec1_bytes(bytes).expect("parse"), pk);

    assert_eq!(
        DevicePublicKey::from_sec1_bytes(&[4; 65]).expect_err("not on curve"),
        AttestationError::InvalidPublicKey
    );
    assert_eq!(
        InMemoryP256Key::from_scalar_bytes(&[0; 32]).expect_err("zero scalar"),
        AttestationError::InvalidPrivateKey
    );
    assert_eq!(
        InMemoryP256Key::from_scalar_bytes(&[0xff; 32]).expect_err("scalar >= n"),
        AttestationError::InvalidPrivateKey
    );
}

#[test]
fn payload_digest_is_length_delimited() {
    // 境界をずらしただけの入力は別のダイジェストになる
    assert_ne!(
        ApprovalChallenge::payload_digest(&[b"ab", b"c"]),
        ApprovalChallenge::payload_digest(&[b"a", b"bc"])
    );
}

#[test]
fn hardware_backed_kinds() {
    assert!(!DeviceKind::Software.is_hardware_backed());
    assert!(DeviceKind::Tpm.is_hardware_backed());
    assert!(DeviceKind::SecureEnclave.is_hardware_backed());
    assert!(DeviceKind::WindowsHello.is_hardware_backed());
}

#[test]
#[cfg_attr(miri, ignore = "ECDSA is too slow under Miri")]
fn a_der_signature_converts_to_the_fixed_form_and_verifies() {
    use p256::ecdsa::Signature;
    use penumbra_capability::attestation::{
        ApprovalAttestation, ApprovalChallenge, AttestationError, DeviceKind, DeviceRegistry,
        InMemoryP256Key,
    };
    use uuid::Uuid;

    let key = InMemoryP256Key::from_scalar_bytes(&[7; 32]).unwrap();
    let mut devices = DeviceRegistry::new();
    let id = devices
        .register("human", DeviceKind::SecureEnclave, key.public_key())
        .unwrap();
    let challenge = ApprovalChallenge {
        branch_id: Uuid::from_u128(1),
        effect_id: Uuid::from_u128(2),
        base_revision: 3,
        approver_user_id: "human".to_string(),
        nonce: Uuid::from_u128(4),
        summary: "publish".to_string(),
        payload_digest: [5; 32],
    };
    let fixed = key.sign(&challenge);
    let signature = Signature::from_slice(&fixed.signature).unwrap();

    let converted =
        ApprovalAttestation::from_der_signature(id, signature.to_der().as_bytes()).unwrap();
    assert_eq!(converted, fixed);
    devices.verify(&challenge, &converted).unwrap();

    // Hardware does not promise a low `s`: the negated `s` is also a valid signature.
    let (r, s) = signature.split_scalars();
    let negated = Signature::from_scalars(r, -*s).unwrap();
    let converted =
        ApprovalAttestation::from_der_signature(id, negated.to_der().as_bytes()).unwrap();
    assert_ne!(converted.signature, fixed.signature);
    devices.verify(&challenge, &converted).unwrap();

    // Not DER: the fixed form, a truncated encoding, and nothing.
    let der = signature.to_der();
    let bytes = der.as_bytes();
    for bad in [&fixed.signature[..], &bytes[..bytes.len() - 1], &[]] {
        assert_eq!(
            ApprovalAttestation::from_der_signature(id, bad),
            Err(AttestationError::InvalidSignature)
        );
    }
}
