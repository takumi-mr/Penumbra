//! VFS の複製スナップショット（ADR-0051）の純粋テスト（Miri 検査対象）。
//! 状態の JSON は blob を含まないので、`ReplicaBulk` で blob を添えて戻せること、
//! 改ざん・欠落したデータを拒否することを確かめる。

use penumbra_core::core_types::StateDomain;
use penumbra_core::replication::{BulkEntry, ReplicaBulk};
use penumbra_vfs::{VfsAction, VfsDomain, VfsState, content_hash};

fn write(state: &VfsState, path: &str, content: &str) -> VfsState {
    let action = VfsAction::WriteFile {
        path: path.to_string(),
        content: content.to_string(),
        // 既存ファイルの上書きには現在の内容ハッシュが要る
        base_hash: state.files.get(path).cloned(),
    };
    VfsDomain::check_guard(state, &VfsDomain::compute(state), &action).expect("guard");
    VfsDomain::transition(state, &action).new_state
}

fn sample() -> VfsState {
    let state = write(&VfsDomain::initial_state(), "src/a.txt", "alpha\n");
    let state = write(&state, "src/b.txt", "beta\n");
    // 上書きで古い内容の blob も残る（GC するまで）
    write(&state, "src/a.txt", "alpha 2\n")
}

/// エッジがスナップショットを作り、レプリカがそれを戻すまでの往復。
fn round_trip(state: &VfsState) -> (VfsState, Vec<BulkEntry>) {
    let json = serde_json::to_vec(state).expect("serialize");
    let without_blobs: VfsState = serde_json::from_slice(&json).expect("deserialize");
    (without_blobs, VfsDomain::bulk_entries(state))
}

#[test]
fn the_state_json_omits_blobs_and_the_bulk_entries_restore_them() {
    let state = sample();
    let (without_blobs, entries) = round_trip(&state);
    assert_eq!(without_blobs.blobs.len(), 0);
    assert_eq!(without_blobs.files, state.files);
    assert_eq!(entries.len(), 3);

    let restored = VfsDomain::restore_bulk(without_blobs, entries).expect("restore");
    assert_eq!(restored, state);
    assert_eq!(restored.content("src/a.txt"), Some("alpha 2\n"));
    assert_eq!(restored.content("src/b.txt"), Some("beta\n"));
}

#[test]
fn an_empty_vfs_needs_no_bulk_data() {
    let state = VfsDomain::initial_state();
    let (without_blobs, entries) = round_trip(&state);
    assert_eq!(entries.len(), 0);
    assert_eq!(
        VfsDomain::restore_bulk(without_blobs, entries).expect("restore"),
        state
    );
}

#[test]
fn a_blob_whose_content_does_not_match_its_hash_is_rejected() {
    let state = sample();
    let (without_blobs, mut entries) = round_trip(&state);
    entries[0].data = b"tampered\n".to_vec();
    let err = VfsDomain::restore_bulk(without_blobs, entries).expect_err("tampered");
    assert!(err.contains("does not match its content hash"), "{err}");
}

#[test]
fn a_missing_blob_is_rejected() {
    let state = sample();
    let (without_blobs, mut entries) = round_trip(&state);
    let needed = content_hash("beta\n");
    entries.retain(|e| e.key != needed);
    let err = VfsDomain::restore_bulk(without_blobs, entries).expect_err("missing");
    assert!(err.contains("missing blob"), "{err}");
}

#[test]
fn a_non_utf8_blob_is_rejected() {
    let state = sample();
    let (without_blobs, mut entries) = round_trip(&state);
    entries.push(BulkEntry {
        key: "ff".to_string(),
        data: vec![0xff, 0xfe],
    });
    let err = VfsDomain::restore_bulk(without_blobs, entries).expect_err("non-utf8");
    assert!(err.contains("not UTF-8"), "{err}");
}
