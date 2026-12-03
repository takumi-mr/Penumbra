//! エッジ主導の Main 複製（ADR-0044）。
//!
//! Main を変更できるのはプライマリ（エッジ）だけで、プライマリは Main の変更を
//! HLC 付きの順序付きログ（`ReplicationDelta`）として配信する。レプリカ（クラウド）は
//! 同じ純粋遷移を同じ順に適用して同じ Main を再現する（ADR-0004 の決定論性）。
//! Effect はプライマリでのみ実行され、その結果がログで届く。

use crate::core_types::{HlcTimestamp, Revision, StateDomain};
use crate::history::CommitMeta;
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
    /// 現在の作業状態をコミットとして封印した（`feat/vfs-history`、ADR-0081）。
    /// レプリカは同じ `meta` で `D::seal_commit` を呼び、同じ履歴を再現する。
    Commit { meta: CommitMeta },
    /// 過去のコミットを復元する新しいコミットを作った（履歴は書き換えない）。
    /// レプリカは `D::restore_commit` で同じ復元を再現する。
    Restore { target_id: String, meta: CommitMeta },
    /// ブランチの承認・却下を判定台帳へ追記した（ADR-0089）。
    /// レプリカは同じ `entry` で `D::record_decision` を呼ぶ。
    Decision { entry: crate::ledger::DecisionEntry },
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
            Self::Commit { meta } => Self::Commit { meta: meta.clone() },
            Self::Restore { target_id, meta } => Self::Restore {
                target_id: target_id.clone(),
                meta: meta.clone(),
            },
            Self::Decision { entry } => Self::Decision {
                entry: entry.clone(),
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
            Self::Commit { meta } => f.debug_struct("Commit").field("meta", meta).finish(),
            Self::Restore { target_id, meta } => f
                .debug_struct("Restore")
                .field("target_id", target_id)
                .field("meta", meta)
                .finish(),
            Self::Decision { entry } => f.debug_struct("Decision").field("entry", entry).finish(),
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
    /// 状態の Merkle ルート（`feat/merkle-hlc-sync`、ADR-0062）。
    /// `D::merkle_leaves` の既定実装を含む全ドメインが必ず計算できるため常に付けるが、
    /// 古い形式との相互運用のために欠落を許す。
    #[serde(default)]
    pub merkle_root: Option<[u8; 32]>,
}

impl<D: StateDomain> Clone for ReplicaSnapshot<D> {
    fn clone(&self) -> Self {
        Self {
            revision: self.revision,
            hlc: self.hlc,
            state: self.state.clone(),
            state_digest: self.state_digest,
            merkle_root: self.merkle_root,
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

/// スナップショットに添えて送る、状態のシリアライズ形式に含まれないデータの 1 件（ADR-0051）。
#[derive(Clone, PartialEq, Eq)]
pub struct BulkEntry {
    /// ドメインが決めるキー（VFS では内容ハッシュ）。
    pub key: String,
    pub data: Vec<u8>,
}

impl fmt::Debug for BulkEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BulkEntry")
            .field("key", &self.key)
            .field("bytes", &self.data.len())
            .finish()
    }
}

/// スナップショットで複製するときに、状態のシリアライズ形式から外したデータ（大きな内容など）を
/// 別に運ぶためのドメインの契約（ADR-0051）。
///
/// 状態のシリアライズ形式は MCP の読み取りビューやダイジェストにも使うため、大きな内容を含めない
/// ドメインがある（VFS の blob）。そのデータはスナップショットに `BulkEntry` として添え、
/// レプリカ側で `restore_bulk` が検証しながら状態へ戻す。複製ログは Action と Effect の結果を
/// 再適用するので、この契約はスナップショットにだけ関わる。
///
/// 既定の実装は「添えるデータなし」で、シリアライズ形式が状態のすべてを含むドメインはそのまま使える。
pub trait ReplicaBulk: StateDomain {
    /// スナップショットに添えるデータ。
    fn bulk_entries(_state: &Self::State) -> Vec<BulkEntry> {
        Vec::new()
    }

    /// デシリアライズしたスナップショットの状態に `entries` を戻し、完全な状態を返す。
    /// 改ざんや欠落を検出したら `Err` を返す（レプリカはそのスナップショットを適用しない）。
    ///
    /// # Errors
    /// `entries` が不正、または状態が参照するデータが欠けている場合。
    fn restore_bulk(state: Self::State, entries: Vec<BulkEntry>) -> Result<Self::State, String> {
        if entries.is_empty() {
            Ok(state)
        } else {
            Err(format!(
                "domain '{}' does not accept bulk entries",
                Self::domain_name()
            ))
        }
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
