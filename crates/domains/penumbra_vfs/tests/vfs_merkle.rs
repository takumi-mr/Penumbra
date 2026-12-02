//! VFS の Merkle 葉投影と、スナップショットの Merkle ルート検証
//! （`feat/merkle-hlc-sync`、ADR-0062）のテスト。
//!
//! blob は状態のシリアライズから外れているため `state_digest` には現れない。
//! Merkle ルートは blob も含めて検証する。このテストでは blob を改ざんした
//! スナップショットが Merkle 検証だけで拒否されることを確かめる。
//!
//! 純粋な部分（Merkle 葉の差分）は Miri 対象。ストアを使う部分は tokio ランタイムを
//! 必要とするため Miri 非対象。

use penumbra_core::core_types::StateDomain;
use penumbra_core::merkle::MerkleIndex;
use penumbra_core::replication::StoreRole;
use penumbra_store::{OsCoreStore, StoreConfig};
use std::sync::Arc;

fn state_with(files: &[(&str, &str)]) -> penumbra_vfs::VfsState {
    let mut state = penumbra_vfs::VfsDomain::initial_state();
    for (path, content) in files {
        let out = penumbra_vfs::VfsDomain::transition(
            &state,
            &penumbra_vfs::VfsAction::WriteFile {
                path: (*path).to_string(),
                content: (*content).to_string(),
                base_hash: None,
            },
        );
        state = out.new_state;
    }
    state
}

#[test]
fn merkle_diff_reports_only_changed_files() {
    let a = state_with(&[("a.txt", "1"), ("b.txt", "2")]);
    let b = state_with(&[("a.txt", "1"), ("b.txt", "changed")]);

    let ia = MerkleIndex::build(penumbra_vfs::VfsDomain::merkle_leaves(&a));
    let ib = MerkleIndex::build(penumbra_vfs::VfsDomain::merkle_leaves(&b));
    assert_ne!(ia.root(), ib.root());

    let diff = ia.diff(&ib);
    let mut changed_keys: Vec<String> = diff.changed.iter().map(|l| l.key.clone()).collect();
    changed_keys.sort_unstable();
    // b.txt の内容が変わったので、パスの葉・ルートツリーの葉・新しい blob の葉・新しい
    // ルートのツリーノードの葉が増え（ADR-0081: ツリーノードも履歴のため葉に載る）、
    // 古い blob の葉（b.txt から参照されなくなった）は取り除かれる
    let new_blob = format!("vfs:blob:{}", penumbra_vfs::content_hash("changed"));
    let old_blob = format!("vfs:blob:{}", penumbra_vfs::content_hash("2"));
    let new_tree = format!("vfs:tree:{}", b.root_tree);
    let mut expected = vec![
        new_blob,
        "vfs:file:b.txt".to_string(),
        "vfs:root_tree".to_string(),
        new_tree,
    ];
    expected.sort_unstable();
    assert_eq!(changed_keys, expected);
    let old_tree = format!("vfs:tree:{}", a.root_tree);
    let mut removed = diff.removed.clone();
    removed.sort_unstable();
    let mut expected_removed = vec![old_blob, old_tree];
    expected_removed.sort_unstable();
    assert_eq!(removed, expected_removed);
}

#[test]
fn merkle_covers_blob_contents_that_the_digest_skips() {
    let a = state_with(&[("a.txt", "original")]);
    // 同じ内容ハッシュのキーのまま中身だけ差し替えた（改ざんの模倣）
    let mut tampered = a.clone();
    let hash = a.files.get("a.txt").expect("hash").clone();
    tampered
        .blobs
        .insert(hash, penumbra_vfs::Blob::new("tampered"));

    // シリアライズダイジェスト（state_digest と同じ計算）は変わらない
    let da = serde_json::to_vec(&a).expect("serialize");
    let dt = serde_json::to_vec(&tampered).expect("serialize");
    assert_eq!(da, dt, "blobs are skipped by serialization");

    // Merkle ルートは変わる（blob の内容が葉に含まれる）
    let ia = MerkleIndex::build(penumbra_vfs::VfsDomain::merkle_leaves(&a));
    let it = MerkleIndex::build(penumbra_vfs::VfsDomain::merkle_leaves(&tampered));
    assert_ne!(ia.root(), it.root());
}

#[test]
fn missing_blob_changes_the_root() {
    let a = state_with(&[("a.txt", "original")]);
    let mut missing = a.clone();
    missing.blobs.clear();

    let ia = MerkleIndex::build(penumbra_vfs::VfsDomain::merkle_leaves(&a));
    let im = MerkleIndex::build(penumbra_vfs::VfsDomain::merkle_leaves(&missing));
    assert_ne!(ia.root(), im.root());
}

/// tokio を使うため Miri 非対象。
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
#[tokio::test]
async fn snapshot_with_tampered_blob_is_rejected_by_merkle_root() {
    let auth = Arc::new(penumbra_capability::CapabilityAuthority::new_ephemeral(
        "edge",
        penumbra_hal::env::system(),
    ));
    let (primary, _) = OsCoreStore::<penumbra_vfs::VfsDomain>::spawn_with_config(
        auth,
        1,
        64,
        StoreConfig::default(),
    );
    let replica_auth = Arc::new(penumbra_capability::CapabilityAuthority::new_ephemeral(
        "cloud",
        penumbra_hal::env::system(),
    ));
    let (replica, _) = OsCoreStore::<penumbra_vfs::VfsDomain>::spawn_with_config(
        replica_auth,
        2,
        64,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    );

    primary
        .dispatch_human(
            "alice",
            penumbra_vfs::VfsAction::WriteFile {
                path: "a.txt".to_string(),
                content: "original".to_string(),
                base_hash: None,
            },
        )
        .await
        .expect("write");

    // 改ざん前のスナップショットはそのまま受け入れられる
    let clean = primary.replication_snapshot();
    replica.reset_replica(clean.clone()).await.expect("reset");

    // blob の中身だけ差し替えたスナップショット（state_digest は同じまま通る）
    let mut tampered = clean.clone();
    let hash = clean.state.files.get("a.txt").expect("hash").clone();
    tampered
        .state
        .blobs
        .insert(hash, penumbra_vfs::Blob::new("tampered"));
    // ダイジェストはシリアライズから計算するため改ざんを反映しない（blob が外れている）
    // → Merkle ルートだけが改ざんを検出する
    let err = replica
        .reset_replica(tampered)
        .await
        .expect_err("tampered blob must be rejected");
    assert!(
        matches!(
            err,
            penumbra_core::runtime_model::StoreError::ReplicationDiverged { .. }
        ),
        "{err:?}"
    );
}

/// tokio を使うため Miri 非対象。
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
#[tokio::test]
async fn primary_and_replica_merkle_roots_converge_after_backlog() {
    let auth = Arc::new(penumbra_capability::CapabilityAuthority::new_ephemeral(
        "edge",
        penumbra_hal::env::system(),
    ));
    let (primary, _) = OsCoreStore::<penumbra_vfs::VfsDomain>::spawn_with_config(
        auth,
        1,
        64,
        StoreConfig::default(),
    );
    let replica_auth = Arc::new(penumbra_capability::CapabilityAuthority::new_ephemeral(
        "cloud",
        penumbra_hal::env::system(),
    ));
    let (replica, _) = OsCoreStore::<penumbra_vfs::VfsDomain>::spawn_with_config(
        replica_auth,
        2,
        64,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    );

    primary
        .dispatch_human(
            "alice",
            penumbra_vfs::VfsAction::WriteFile {
                path: "a.txt".to_string(),
                content: "hello".to_string(),
                base_hash: None,
            },
        )
        .await
        .expect("write");

    // 複製ログを適用しても blob は伝わらない（ADR-0051：blob はスナップショット添付）。
    // したがって Main の遷移だけでは Merkle ルートは一致しないのが正しい挙動で、
    // ここではスナップショットで初期化したレプリカとプライマリの一致を確認する。
    let snapshot = primary.replication_snapshot();
    replica.reset_replica(snapshot).await.expect("reset");
    let p = primary.merkle_index();
    let r = replica.merkle_index();
    assert_eq!(p.root(), r.root());
}
