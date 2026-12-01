//! 保存できるノードの身元とフィンガープリントの文字列形式（ADR-0053）のテスト。

use penumbra_sync::{Fingerprint, NodeIdentity};

#[test]
#[cfg_attr(miri, ignore = "key generation uses ring")]
fn an_identity_survives_a_round_trip_through_bytes() {
    let identity = NodeIdentity::generate().expect("generate");
    let bytes = identity.to_bytes();
    assert!(bytes.starts_with(b"PNID\x01"));
    let restored = NodeIdentity::from_bytes(&bytes).expect("restore");
    assert_eq!(restored.fingerprint(), identity.fingerprint());
    assert_eq!(restored.certificate_der(), identity.certificate_der());
}

#[test]
#[cfg_attr(miri, ignore = "key generation uses ring")]
fn malformed_or_mismatched_identities_are_rejected() {
    let a = NodeIdentity::generate().expect("a").to_bytes();
    let b = NodeIdentity::generate().expect("b").to_bytes();

    assert!(NodeIdentity::from_bytes(b"").is_err());
    assert!(NodeIdentity::from_bytes(b"XXXX\x01rest").is_err());
    assert!(NodeIdentity::from_bytes(&a[..10]).is_err());

    // a の証明書に b の秘密鍵を組み合わせたものは使えない
    let cert_len = u32::from_be_bytes(a[5..9].try_into().expect("len")) as usize;
    let b_cert_len = u32::from_be_bytes(b[5..9].try_into().expect("len")) as usize;
    let mut mixed = a[..9 + cert_len].to_vec();
    mixed.extend_from_slice(&b[9 + b_cert_len..]);
    assert!(NodeIdentity::from_bytes(&mixed).is_err());
}

#[test]
fn fingerprints_parse_from_their_display_form() {
    let fp = Fingerprint([0xab; 32]);
    let text = fp.to_string();
    assert_eq!(text.len(), 64);
    assert_eq!(text.parse::<Fingerprint>(), Ok(fp));
    assert_eq!(text.to_uppercase().parse::<Fingerprint>(), Ok(fp));

    let colons: String = text
        .as_bytes()
        .chunks(2)
        .map(|c| std::str::from_utf8(c).expect("ascii"))
        .collect::<Vec<_>>()
        .join(":");
    assert_eq!(colons.parse::<Fingerprint>(), Ok(fp));

    assert!("abcd".parse::<Fingerprint>().is_err());
    assert!("zz".repeat(32).parse::<Fingerprint>().is_err());
    assert!("é".repeat(32).parse::<Fingerprint>().is_err());
}
