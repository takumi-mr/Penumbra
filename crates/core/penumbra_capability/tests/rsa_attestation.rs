//! Windows Hello の RSA 鍵による承認署名の検証（ADR-0100）。
//!
//! `fixtures/` の公開鍵と署名は、使い捨ての鍵で openssl が作ったもの（秘密鍵は残していない）。
//! 署名の対象は `challenge()` の `signing_bytes()`。

use penumbra_capability::attestation::{
    ApprovalAttestation, ApprovalChallenge, AttestationError, DeviceKind, DevicePublicKey,
    DeviceRegistry, InMemoryP256Key,
};
use uuid::Uuid;

const PUBLIC_2048: &[u8] = include_bytes!("fixtures/rsa2048-public.der");
const SIGNATURE_2048: &[u8] = include_bytes!("fixtures/rsa2048-signature.bin");
const PUBLIC_1024: &[u8] = include_bytes!("fixtures/rsa1024-public.der");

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

fn enrolled() -> (DeviceRegistry, ApprovalAttestation) {
    let key = DevicePublicKey::from_rsa_spki_der(PUBLIC_2048).expect("public key");
    let mut registry = DeviceRegistry::new();
    let device_id = registry
        .register("alice", DeviceKind::WindowsHello, key)
        .expect("register");
    let attestation = ApprovalAttestation {
        device_id,
        signature: SIGNATURE_2048.to_vec(),
    };
    (registry, attestation)
}

#[test]
#[cfg_attr(miri, ignore = "RSA arithmetic is too slow under Miri")]
fn an_rsa_signature_from_the_enrolled_key_is_accepted() {
    let (registry, attestation) = enrolled();
    let device = registry.verify(&challenge(), &attestation).expect("verify");
    assert_eq!(device.kind, DeviceKind::WindowsHello);
    assert_eq!(device.public_key.as_bytes(), PUBLIC_2048);
}

#[test]
#[cfg_attr(miri, ignore = "RSA arithmetic is too slow under Miri")]
fn a_changed_challenge_or_signature_is_rejected() {
    let (registry, attestation) = enrolled();
    let other = ApprovalChallenge {
        base_revision: 2,
        ..challenge()
    };
    assert_eq!(
        registry.verify(&other, &attestation),
        Err(AttestationError::InvalidSignature)
    );

    let mut flipped = SIGNATURE_2048.to_vec();
    flipped[100] ^= 1;
    for signature in [
        flipped,
        SIGNATURE_2048[1..].to_vec(),
        vec![0; 64],
        Vec::new(),
    ] {
        let bad = ApprovalAttestation {
            signature,
            ..attestation.clone()
        };
        assert_eq!(
            registry.verify(&challenge(), &bad),
            Err(AttestationError::InvalidSignature)
        );
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "key derivation and RSA parsing are too slow under Miri"
)]
fn the_enrolled_key_decides_the_algorithm() {
    // A valid RSA signature presented for a P-256 device does not verify.
    let p256 = InMemoryP256Key::from_scalar_bytes(&[1; 32]).expect("scalar");
    let (mut registry, rsa) = enrolled();
    let device_id = registry
        .register("alice", DeviceKind::Software, p256.public_key())
        .expect("register");
    assert_eq!(
        registry.verify(
            &challenge(),
            &ApprovalAttestation {
                device_id,
                signature: rsa.signature.clone(),
            }
        ),
        Err(AttestationError::InvalidSignature)
    );
    // And the other way round.
    assert_eq!(
        registry.verify(
            &challenge(),
            &ApprovalAttestation {
                device_id: rsa.device_id,
                signature: p256.sign(&challenge()).signature,
            }
        ),
        Err(AttestationError::InvalidSignature)
    );
}

#[test]
#[cfg_attr(miri, ignore = "RSA parsing is too slow under Miri")]
fn weak_or_malformed_rsa_keys_are_rejected() {
    let p256 = InMemoryP256Key::from_scalar_bytes(&[1; 32]).expect("scalar");
    for bad in [
        PUBLIC_1024,
        &PUBLIC_2048[..PUBLIC_2048.len() - 1],
        p256.public_key().as_bytes(),
        &[],
    ] {
        assert_eq!(
            DevicePublicKey::from_rsa_spki_der(bad),
            Err(AttestationError::InvalidPublicKey)
        );
    }
    assert_eq!(
        DevicePublicKey::from_sec1_bytes(PUBLIC_2048),
        Err(AttestationError::InvalidPublicKey)
    );
}
