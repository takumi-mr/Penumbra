//! エッジ主導の Main 複製（ADR-0044）。
//!
//! Main を変更できるのはプライマリ（エッジ）だけで、プライマリは Main の変更を
//! HLC 付きの順序付きログ（`ReplicationDelta`）として配信する。レプリカ（クラウド）は
//! 同じ純粋遷移を同じ順に適用して同じ Main を再現する（ADR-0004 の決定論性）。
//! Effect はプライマリでのみ実行され、その結果がログで届く。

use crate::core_types::{HlcTimestamp, Revision, StateDomain};
use crate::runtime_model::{BranchId, EffectId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fmt;

/// ストアの役割。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum StoreRole {
    /// Main を変更し、変更を複製ログとして配信する（エッジ）。
    #[default]
    Primary,
    /// 複製ログの適用だけを受け付ける読み取り専用の複製（クラウド）。
    /// 人間・AI の操作と承認はすべて拒否し、Effect も実行しない。
    Replica,
}

/// 1 回の Main 変更の内容。適用するとプライマリと同じ遷移を再現できる。
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "",
    deserialize = "D::Action: DeserializeOwned, D::EffectResult: DeserializeOwned"
))]
pub enum MainChange<D: StateDomain> {
    /// 人間（またはシステム）の Action を Main へ直接適用した。
    Action { origin: String, action: D::Action },
    /// 承認された `ShadowBranch` を Main へマージした。`actions` を順に適用すると
    /// ブランチの最終状態になる（保留中の Effect の起点 Action を含む）。
    BranchMerged {
        branch_id: BranchId,
        approver: String,
        actions: Vec<D::Action>,
    },
    /// プライマリで完了した Effect の結果を Main へ反映した。
    EffectApplied {
        effect_id: EffectId,
        result: D::EffectResult,
    },
}

impl<D: StateDomain> Clone for MainChange<D> {
    fn clone(&self) -> Self {
        match self {
            Self::Action { origin, action } => Self::Action {
                origin: origin.clone(),
                action: action.clone(),
            },
            Self::BranchMerged {
                branch_id,
                approver,
                actions,
            } => Self::BranchMerged {
                branch_id: *branch_id,
                approver: approver.clone(),
                actions: actions.clone(),
            },
            Self::EffectApplied { effect_id, result } => Self::EffectApplied {
                effect_id: *effect_id,
                result: result.clone(),
            },
        }
    }
}

impl<D: StateDomain> fmt::Debug for MainChange<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Action { origin, action } => f
                .debug_struct("Action")
                .field("origin", origin)
                .field("action", action)
                .finish(),
            Self::BranchMerged {
                branch_id,
                approver,
                actions,
            } => f
                .debug_struct("BranchMerged")
                .field("branch_id", branch_id)
                .field("approver", approver)
                .field("actions", actions)
                .finish(),
            Self::EffectApplied { effect_id, result } => f
                .debug_struct("EffectApplied")
                .field("effect_id", effect_id)
                .field("result", result)
                .finish(),
        }
    }
}

/// 複製ログの 1 エントリ（`ActionDelta`）。
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "",
    deserialize = "D::Action: DeserializeOwned, D::EffectResult: DeserializeOwned"
))]
pub struct ReplicationDelta<D: StateDomain> {
    /// 適用前に期待される Main のリビジョン。
    pub prev_revision: Revision,
    /// 適用後の Main のリビジョン（`prev_revision.next()`）。
    pub revision: Revision,
    /// プライマリでの変更時刻（HLC）。レプリカは自身の HLC にマージする。
    pub hlc: HlcTimestamp,
    pub change: MainChange<D>,
    /// 適用後の Main 状態のダイジェスト。レプリカは適用結果と照合し、食い違えば適用しない。
    /// プライマリに複製の購読者がいないときは計算を省くため `None`。
    pub state_digest: Option<[u8; 32]>,
}

impl<D: StateDomain> Clone for ReplicationDelta<D> {
    fn clone(&self) -> Self {
        Self {
            prev_revision: self.prev_revision,
            revision: self.revision,
            hlc: self.hlc,
            change: self.change.clone(),
            state_digest: self.state_digest,
        }
    }
}

impl<D: StateDomain> fmt::Debug for ReplicationDelta<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplicationDelta")
            .field("prev_revision", &self.prev_revision)
            .field("revision", &self.revision)
            .field("hlc", &self.hlc)
            .field("change", &self.change)
            .field("has_digest", &self.state_digest.is_some())
            .finish()
    }
}

/// レプリカの初期化・再同期に使う Main 全体のスナップショット。
#[derive(Serialize, Deserialize)]
#[serde(bound(serialize = "", deserialize = "D::State: DeserializeOwned"))]
pub struct ReplicaSnapshot<D: StateDomain> {
    pub revision: Revision,
    pub hlc: HlcTimestamp,
    pub state: D::State,
    pub state_digest: [u8; 32],
}

impl<D: StateDomain> Clone for ReplicaSnapshot<D> {
    fn clone(&self) -> Self {
        Self {
            revision: self.revision,
            hlc: self.hlc,
            state: self.state.clone(),
            state_digest: self.state_digest,
        }
    }
}

impl<D: StateDomain> fmt::Debug for ReplicaSnapshot<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplicaSnapshot")
            .field("revision", &self.revision)
            .field("hlc", &self.hlc)
            .finish_non_exhaustive()
    }
}

/// レプリカへの複製ログ適用の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplicaApply {
    /// 適用して Main が進んだ。
    Applied { revision: Revision },
    /// 既に適用済み（スナップショットとログの重複など）のため無視した。
    AlreadyApplied { revision: Revision },
}
