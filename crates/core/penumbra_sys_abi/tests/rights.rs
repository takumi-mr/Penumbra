//! Capability の権限と縮小委譲（ADR-0055）の純粋テスト（Miri 検査対象）。

use penumbra_sys_abi::{AbiError, CapHandle, CapRights};

/// 4 つの権限のすべての組み合わせ。
fn every_rights() -> Vec<CapRights> {
    (0u8..16)
        .map(|bits| CapRights {
            read: bits & 1 != 0,
            write: bits & 2 != 0,
            execute: bits & 4 != 0,
            grant: bits & 8 != 0,
        })
        .collect()
}

#[test]
fn attenuation_only_ever_narrows() {
    for held in every_rights() {
        for requested in every_rights() {
            let subset = (!requested.read || held.read)
                && (!requested.write || held.write)
                && (!requested.execute || held.execute)
                && (!requested.grant || held.grant);
            assert_eq!(held.contains(requested), subset, "{held:?} ⊇ {requested:?}");
            match held.attenuate(requested) {
                Some(narrowed) => {
                    assert!(subset);
                    assert_eq!(narrowed, requested);
                    assert!(held.contains(narrowed));
                }
                None => assert!(!subset, "{held:?} must allow {requested:?}"),
            }
        }
    }
}

#[test]
fn named_rights_are_consistent() {
    assert!(CapRights::ALL.contains(CapRights::READ_WRITE_GRANT));
    assert!(CapRights::READ_WRITE_GRANT.contains(CapRights::READ));
    const { assert!(!CapRights::READ_WRITE_GRANT.execute) };
    assert_eq!(CapRights::default(), CapRights::NONE);
    assert_eq!(CapRights::NONE.attenuate(CapRights::READ), None);
    assert_eq!(
        CapRights::READ.attenuate(CapRights::NONE),
        Some(CapRights::NONE)
    );
}

#[test]
fn handles_and_errors_display_plainly() {
    assert_eq!(format!("{:?}", CapHandle(7)), "CapHandle(7)");
    assert_eq!(
        AbiError::BufferTooSmall {
            bytes: 10,
            handles: 2
        }
        .to_string(),
        "buffer too small: the message needs 10 bytes and 2 handles"
    );
    assert_eq!(
        AbiError::NotSupported.to_string(),
        "not supported by this backend"
    );
}
