//! `ReplicaBulk` の既定の実装（ADR-0051）の純粋テスト（Miri 検査対象）。
//! 状態のシリアライズ形式がすべてを含むドメインは、データを添えず、添えられたら拒否する。

use penumbra_core::core_types::StateDomain;
use penumbra_core::replication::{BulkEntry, ReplicaBulk};
use penumbra_demo::WorkspaceDomain;

#[test]
fn the_default_sends_nothing_and_refuses_unexpected_entries() {
    let state = WorkspaceDomain::initial_state();
    assert_eq!(WorkspaceDomain::bulk_entries(&state).len(), 0);
    assert!(WorkspaceDomain::restore_bulk(state.clone(), Vec::new()).is_ok());

    let err = WorkspaceDomain::restore_bulk(
        state,
        vec![BulkEntry {
            key: "x".to_string(),
            data: vec![1],
        }],
    )
    .expect_err("unexpected entries");
    assert!(err.contains("does not accept bulk entries"), "{err}");
}
