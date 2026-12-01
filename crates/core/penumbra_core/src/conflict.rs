//! HLC ベースの分散競合解決（`feat/merkle-hlc-sync`、ADR-0062）。
//!
//! エッジ（プライマリ）とクラウドが切断中に別々の Action を溜め込んだ場合、再接続後に
//! どちらの書き込みを Main に受け入れるかを決めなければならない。このモジュールは
//! その判定だけを純粋関数として提供する。実行はストアの通常の適用経路
//! （guard・Capability・自動リベース）に任せる。
//!
//! 規則（決定論的 Last-Writer-Wins）：
//!
//! 1. リモート側（まだ Main に適用されていない側）の `Irreversible` な操作は
//!    一切自動適用せず、人間の承認へエスカレートする（不変条件 4）。
//! 2. 同一リソースについて、共通祖先以降にローカル（プライマリで既に適用済み）の
//!    より新しい HLC の操作があれば、リモート側は「敗北（superseded）」として
//!    適用しない。
//! 3. リモート同士で同一リソースに触る操作は、HLC の新しい方だけが残る。
//! 4. 残った操作は HLC 全順序（物理時刻、論理時刻、ノードID）で並べて適用する。

use crate::core_types::{HlcTimestamp, StateDomain};
use crate::runtime_model::{DispatchOutcome, Origin, StoreError};
use penumbra_capability::SideEffectLevel;
use serde::{Deserialize, Serialize};
use std::fmt;

/// HLC の全順序キー（物理時刻、論理時刻、ノードID）。ノードID まで含めることで
/// 同一物理時刻の同時書き込みどうしにも決定論的な順序が付く。
pub fn hlc_order_key(hlc: &HlcTimestamp) -> (u64, u32, u32) {
    (hlc.physical_ms, hlc.logical, hlc.node_id)
}

/// [`Origin`] の表示ラベル（競合報告用）。
pub fn origin_label(origin: &Origin) -> String {
    match origin {
        Origin::Human { user_id } => format!("human:{user_id}"),
        Origin::System => "system".to_string(),
        Origin::Agent { agent_id, .. } => format!("agent:{agent_id}"),
    }
}

/// 共通祖先以降にプライマリへ適用済みの操作 1 件の要約（リソースと HLC だけが必要）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalStamp {
    pub resource: String,
    pub hlc: HlcTimestamp,
    pub origin_label: String,
}

impl LocalStamp {
    pub fn order_key(&self) -> (u64, u32, u32) {
        hlc_order_key(&self.hlc)
    }
}

/// リモートから届いた、まだ Main へ適用していない HLC 付き Action。
pub struct StampedAction<D: StateDomain> {
    pub hlc: HlcTimestamp,
    pub origin: Origin,
    pub action: D::Action,
}

impl<D: StateDomain> Clone for StampedAction<D> {
    fn clone(&self) -> Self {
        Self {
            hlc: self.hlc,
            origin: self.origin.clone(),
            action: self.action.clone(),
        }
    }
}

impl<D: StateDomain> fmt::Debug for StampedAction<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StampedAction")
            .field("hlc", &self.hlc)
            .field("origin", &self.origin)
            .field("action", &self.action)
            .finish()
    }
}

impl<D: StateDomain> StampedAction<D> {
    pub fn order_key(&self) -> (u64, u32, u32) {
        hlc_order_key(&self.hlc)
    }

    fn resource(&self) -> String {
        D::action_meta(&self.action).resource
    }
}

/// 競合 1 件の勝者・敗者の要約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictSide {
    pub origin_label: String,
    pub hlc: HlcTimestamp,
}

/// 同一リソースへの同時書き込みが Last-Writer-Wins で解決された記録。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictReport {
    pub resource: String,
    pub winner: ConflictSide,
    pub loser: ConflictSide,
}

/// [`resolve_concurrent`] の判定結果。
pub struct RemoteAdmission<D: StateDomain> {
    /// 適用してよい操作（HLC 順）。
    pub admitted: Vec<StampedAction<D>>,
    /// 同一リソースで新しい書き込みに上書きされた（適用しない）操作の記録。
    pub superseded: Vec<ConflictReport>,
    /// 人間の承認が必要な `Irreversible` 操作（適用しない）。
    pub escalated: Vec<StampedAction<D>>,
}

impl<D: StateDomain> fmt::Debug for RemoteAdmission<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteAdmission")
            .field("admitted", &self.admitted.len())
            .field("superseded", &self.superseded)
            .field("escalated", &self.escalated.len())
            .finish()
    }
}

/// 共通祖先以降のローカル適用済み操作と、リモートの未適用操作群を突き合わせて
/// 適用可否を決める（純粋・決定論的）。
pub fn resolve_concurrent<D: StateDomain>(
    local: &[LocalStamp],
    remote: Vec<StampedAction<D>>,
) -> RemoteAdmission<D> {
    let mut remote = remote;
    remote.sort_by_key(StampedAction::order_key);

    let mut admitted: Vec<StampedAction<D>> = Vec::new();
    let mut superseded: Vec<ConflictReport> = Vec::new();
    let mut escalated: Vec<StampedAction<D>> = Vec::new();

    for action in remote {
        let meta = D::action_meta(&action.action);
        // 規則 1：不可逆操作は自動適用しない（人間の承認へ）
        if meta.side_effect == SideEffectLevel::Irreversible {
            escalated.push(action);
            continue;
        }
        let resource = meta.resource;
        let loser_side = || ConflictSide {
            origin_label: origin_label(&action.origin),
            hlc: action.hlc,
        };

        // 規則 2：ローカルに新しい HLC の同リソース操作がある → リモートは敗北
        if let Some(winner) = local
            .iter()
            .filter(|l| l.resource == resource && l.order_key() > action.order_key())
            .max_by_key(|l| l.order_key())
        {
            superseded.push(ConflictReport {
                resource: resource.clone(),
                winner: ConflictSide {
                    origin_label: winner.origin_label.clone(),
                    hlc: winner.hlc,
                },
                loser: loser_side(),
            });
            continue;
        }

        // 規則 3：既に受理したリモート操作と同一リソース → 先の方を上書き
        if let Some(pos) = admitted.iter().position(|b| b.resource() == resource) {
            let loser = admitted.remove(pos);
            superseded.push(ConflictReport {
                resource,
                winner: loser_side(),
                loser: ConflictSide {
                    origin_label: origin_label(&loser.origin),
                    hlc: loser.hlc,
                },
            });
        }

        admitted.push(action);
    }

    RemoteAdmission {
        admitted,
        superseded,
        escalated,
    }
}

/// ストアでのリモート操作群のマージ結果（`StoreHandle::merge_remote_actions` の戻り値）。
pub struct MergeReport<D: StateDomain> {
    /// 適用を試みた各操作の結果（guard 違反・Capability 拒否を含む）。
    pub applied: Vec<Result<DispatchOutcome<D>, StoreError>>,
    /// 上書きされた操作の記録。
    pub superseded: Vec<ConflictReport>,
    /// 人間の承認が必要な `Irreversible` 操作。
    pub escalated: Vec<StampedAction<D>>,
}

impl<D: StateDomain> fmt::Debug for MergeReport<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MergeReport")
            .field("applied", &self.applied.len())
            .field("superseded", &self.superseded)
            .field("escalated", &self.escalated.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_types::ActionMeta;

    // 最小のテスト用ドメイン（StateDomain を手で満たす）
    struct TestDomain;

    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
    enum TestAction {
        Write { key: String, value: String },
        IrreversibleWrite { key: String },
    }

    impl StateDomain for TestDomain {
        type State = ();
        type Computed = ();
        type Action = TestAction;
        type Effect = ();
        type EffectResult = ();

        fn domain_name() -> &'static str {
            "test"
        }
        fn initial_state() -> Self::State {}
        fn compute((): &Self::State) -> Self::Computed {}
        fn action_meta(action: &Self::Action) -> ActionMeta {
            ActionMeta {
                name: "write".into(),
                resource: format!(
                    "/res/{}",
                    match action {
                        TestAction::Write { key, .. } | TestAction::IrreversibleWrite { key } =>
                            key,
                    }
                ),
                side_effect: match action {
                    TestAction::Write { .. } => SideEffectLevel::Reversible,
                    TestAction::IrreversibleWrite { .. } => SideEffectLevel::Irreversible,
                },
                cost: 0,
                risk_score: 0,
                summary: String::new(),
                external_destination: None,
                monetary_amount: None,
            }
        }
        fn check_guard((): &(), (): &(), _: &Self::Action) -> Result<(), String> {
            Ok(())
        }
        fn transition(
            (): &Self::State,
            _: &Self::Action,
        ) -> crate::core_types::TransitionOutput<Self> {
            crate::core_types::TransitionOutput {
                new_state: (),
                pending_effect: None,
                read_result: None,
            }
        }
        fn apply_effect_result((): &Self::State, (): Self::EffectResult) -> Self::State {}
        fn diff_states((): &Self::State, (): &Self::State) -> crate::core_types::StateDiff {
            crate::core_types::StateDiff::default()
        }
        fn project_mcp_tools(
            (): &Self::State,
            (): &Self::Computed,
        ) -> Vec<crate::core_types::McpToolSpec> {
            Vec::new()
        }
        fn project_view(
            (): &Self::State,
            (): &Self::Computed,
            _: Option<(&Self::State, &Self::Computed)>,
            _: bool,
        ) -> crate::core_types::ViewNodeIr {
            crate::core_types::ViewNodeIr {
                id: "test".into(),
                kind: "root".into(),
                label: "test".into(),
                enabled: true,
                layer_tag: 0,
                diff_badge: None,
                children: Vec::new(),
            }
        }
        fn parse_mcp_call(_: &str, _: serde_json::Value) -> Result<Self::Action, String> {
            Err("not used in these tests".into())
        }
    }

    fn stamp(hlc: HlcTimestamp, action: TestAction) -> StampedAction<TestDomain> {
        StampedAction {
            hlc,
            origin: Origin::System,
            action,
        }
    }

    fn local(res: &str, hlc: HlcTimestamp) -> LocalStamp {
        LocalStamp {
            resource: format!("/res/{res}"),
            hlc,
            origin_label: "human:alice".into(),
        }
    }

    fn write(key: &str, value: &str) -> TestAction {
        TestAction::Write {
            key: key.into(),
            value: value.into(),
        }
    }

    fn hlc(phys: u64, logical: u32, node: u32) -> HlcTimestamp {
        HlcTimestamp {
            physical_ms: phys,
            logical,
            node_id: node,
        }
    }

    #[test]
    fn no_local_no_conflict_admits_all_in_hlc_order() {
        let remote = vec![
            stamp(hlc(10, 0, 2), write("a", "late")),
            stamp(hlc(5, 0, 2), write("b", "early")),
        ];
        let out = resolve_concurrent::<TestDomain>(&[], remote);
        assert_eq!(out.superseded.len(), 0);
        assert_eq!(out.escalated.len(), 0);
        let keys: Vec<&str> = out
            .admitted
            .iter()
            .map(|a| match &a.action {
                TestAction::Write { key, .. } => key.as_str(),
                TestAction::IrreversibleWrite { .. } => "irr",
            })
            .collect();
        assert_eq!(keys, ["b", "a"]);
    }

    #[test]
    fn local_later_hlc_supersedes_remote() {
        let local = vec![local("a", hlc(20, 0, 1))];
        let remote = vec![stamp(hlc(10, 0, 2), write("a", "remote-old"))];
        let out = resolve_concurrent::<TestDomain>(&local, remote);
        assert_eq!(out.admitted.len(), 0);
        assert_eq!(out.escalated.len(), 0);
        assert_eq!(out.superseded.len(), 1);
        assert_eq!(out.superseded[0].resource, "/res/a");
        assert_eq!(out.superseded[0].winner.hlc, hlc(20, 0, 1));
        assert_eq!(out.superseded[0].loser.hlc, hlc(10, 0, 2));
    }

    #[test]
    fn remote_later_than_local_is_admitted() {
        let local = vec![local("a", hlc(5, 0, 1))];
        let remote = vec![stamp(hlc(10, 0, 2), write("a", "remote-new"))];
        let out = resolve_concurrent::<TestDomain>(&local, remote);
        assert_eq!(out.admitted.len(), 1);
        assert_eq!(out.superseded.len(), 0);
    }

    #[test]
    fn remote_remote_same_resource_keeps_latest() {
        let remote = vec![
            stamp(hlc(10, 0, 2), write("a", "early")),
            stamp(hlc(12, 0, 2), write("a", "late")),
        ];
        let out = resolve_concurrent::<TestDomain>(&[], remote);
        assert_eq!(out.admitted.len(), 1);
        assert_eq!(out.superseded.len(), 1);
        assert_eq!(out.superseded[0].winner.hlc, hlc(12, 0, 2));
    }

    #[test]
    fn irreversible_remote_is_escalated_even_when_superseded() {
        let local = vec![local("a", hlc(20, 0, 1))];
        let remote = vec![stamp(
            hlc(10, 0, 2),
            TestAction::IrreversibleWrite { key: "a".into() },
        )];
        let out = resolve_concurrent::<TestDomain>(&local, remote);
        assert_eq!(out.admitted.len(), 0);
        assert_eq!(out.superseded.len(), 0);
        assert_eq!(out.escalated.len(), 1);
    }

    #[test]
    fn different_resources_do_not_conflict() {
        let local = vec![local("a", hlc(20, 0, 1))];
        let remote = vec![stamp(hlc(10, 0, 2), write("b", "other"))];
        let out = resolve_concurrent::<TestDomain>(&local, remote);
        assert_eq!(out.admitted.len(), 1);
        assert_eq!(out.superseded.len(), 0);
    }

    #[test]
    fn equal_physical_resolved_by_node_id() {
        let remote = vec![
            stamp(hlc(10, 0, 3), write("a", "n3")),
            stamp(hlc(10, 0, 2), write("a", "n2")),
        ];
        let out = resolve_concurrent::<TestDomain>(&[], remote);
        assert_eq!(out.admitted.len(), 1);
        assert_eq!(out.superseded.len(), 1);
        // ノード 3 の方が新しい（全順序の末尾）
        assert_eq!(out.superseded[0].winner.hlc, hlc(10, 0, 3));
        assert_eq!(out.superseded[0].loser.hlc, hlc(10, 0, 2));
    }
}
