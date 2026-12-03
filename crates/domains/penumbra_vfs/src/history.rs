//! VFS-native commit DAG for retained Main history (`feat/vfs-history`、ADR-0081)。
//!
//! コミットは VFS の `root_tree` を内容の同一性（アイデンティティ）として参照する。
//! コミット自体は内容アドレスであり、その ID は親・ルートツリー・HLC・起点・承認者・来歴
//! ダイジェストの正規化バイト列の SHA-256。メタデータ（HLC・起点・承認者・来歴）は
//! ストアが `penumbra_core::history::CommitMeta` として渡し、VFS がここで `Commit` に組み立てる。
//!
//! Main は単一ライタなので履歴は線形（各コミットの親は head 1 つ）だが、モデルは将来の
//! マージ（親 2 つ）を許容する。

use penumbra_core::approval::ApproverKind;
use penumbra_core::core_types::HlcTimestamp;
use penumbra_core::history::{CommitMeta, CommitOrigin, Provenance};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;

/// コミット ID のドメイン分離プレフィックス。
const COMMIT_HASH_PREFIX: &[u8] = b"penumbra-commit-v1\0";

/// コミット ID（SHA-256 の 16 進文字列）。JSON ではマップのキーになるため文字列で持つ。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommitId(String);

impl CommitId {
    /// 32 バイトのハッシュから ID を作る。
    #[must_use]
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        Self(hex::encode(bytes))
    }

    /// 16 進文字列から ID を作る。
    ///
    /// # Errors
    /// 64 桁の 16 進でなければ `Err`。
    pub fn from_hex(s: &str) -> Result<Self, String> {
        if s.len() != 64 {
            return Err(format!("commit id '{s}' is not 64 hex characters"));
        }
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(s, &mut bytes).map_err(|e| format!("invalid commit id '{s}': {e}"))?;
        Ok(Self(hex::encode(bytes)))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CommitId({})", &self.0[..12.min(self.0.len())])
    }
}

impl fmt::Display for CommitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 1 つのコミット。内容アドレスで、`id` は他フィールドの正規化バイト列の SHA-256。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub id: CommitId,
    /// 親コミット（0 = ルート、1 = 通常、2 = マージ）。線形履歴では `[head]`。
    pub parents: Vec<CommitId>,
    /// このコミットが指すルート Merkle ツリーのハッシュ。
    pub root_tree: String,
    pub hlc: HlcTimestamp,
    pub origin: CommitOrigin,
    pub approver: Option<String>,
    pub provenance: Provenance,
    pub message: Option<String>,
}

impl Commit {
    /// メタデータから新しいコミットを作り、その ID を正規化バイト列の SHA-256 として計算する。
    #[must_use]
    pub fn new(parents: Vec<CommitId>, root_tree: String, meta: &CommitMeta) -> Self {
        let id = Self::compute_id(
            &parents,
            &root_tree,
            &meta.hlc,
            &meta.origin,
            meta.approver.as_deref(),
            &meta.provenance,
            meta.message.as_deref(),
        );
        Self {
            id,
            parents,
            root_tree,
            hlc: meta.hlc,
            origin: meta.origin.clone(),
            approver: meta.approver.clone(),
            provenance: meta.provenance.clone(),
            message: meta.message.clone(),
        }
    }

    /// コミット内容の正規化バイト列から ID を計算する。
    #[must_use]
    pub fn compute_id(
        parents: &[CommitId],
        root_tree: &str,
        hlc: &HlcTimestamp,
        origin: &CommitOrigin,
        approver: Option<&str>,
        provenance: &Provenance,
        message: Option<&str>,
    ) -> CommitId {
        let mut out = Vec::with_capacity(128 + parents.len() * 32);
        out.extend_from_slice(COMMIT_HASH_PREFIX);
        // parents（個数＋順序付き）
        out.extend_from_slice(&(parents.len() as u64).to_be_bytes());
        for parent in parents {
            push_field(&mut out, parent.as_str().as_bytes());
        }
        push_field(&mut out, root_tree.as_bytes());
        push_field(&mut out, &hlc.physical_ms.to_be_bytes());
        push_field(&mut out, &hlc.logical.to_be_bytes());
        push_field(&mut out, &hlc.node_id.to_be_bytes());
        // origin はタグ付きで符号化
        match origin {
            CommitOrigin::Human { user_id } => {
                out.push(0);
                push_field(&mut out, user_id.as_bytes());
            }
            CommitOrigin::Agent { agent_id } => {
                out.push(1);
                push_field(&mut out, agent_id.as_bytes());
            }
            CommitOrigin::System => out.push(2),
            CommitOrigin::Imported {
                source,
                git_id,
                author,
                committer,
            } => {
                out.push(3);
                push_field(&mut out, source.as_bytes());
                push_field(&mut out, git_id.as_bytes());
                push_field(&mut out, author.as_bytes());
                push_field(&mut out, committer.as_bytes());
            }
        }
        push_opt_str(&mut out, approver);
        // provenance（来歴ダイジェスト）
        push_opt_str(&mut out, provenance.agent_id.as_deref());
        push_opt_uuid(&mut out, provenance.token_id.as_ref());
        push_opt_str(&mut out, provenance.subject.as_deref());
        push_opt_bytes32(&mut out, provenance.scope_digest.as_ref());
        push_opt_str(&mut out, provenance.approver.as_deref());
        push_opt_bytes32(&mut out, provenance.approval_signature_digest.as_ref());
        out.extend_from_slice(&(provenance.approvals.len() as u64).to_be_bytes());
        for rec in &provenance.approvals {
            out.push(match rec.approver_kind {
                ApproverKind::Human => 0,
                ApproverKind::Agent => 1,
            });
            push_field(&mut out, rec.approver_id.as_bytes());
            push_opt_uuid(&mut out, rec.approver_token_id.as_ref());
            push_opt_bytes32(&mut out, rec.approver_scope_digest.as_ref());
            push_opt_str(&mut out, rec.device_id.as_deref());
            push_opt_bytes32(&mut out, rec.signature_digest.as_ref());
            match &rec.policy_evaluation {
                None => out.push(0),
                Some(pe) => {
                    out.push(1);
                    push_field(&mut out, pe.policy_id.as_bytes());
                    push_field(&mut out, pe.policy_version.as_bytes());
                    out.extend_from_slice(&pe.inputs_digest);
                    out.push(pe.verdict.as_u8());
                    push_field(&mut out, pe.rationale.as_bytes());
                }
            }
            out.push(u8::from(rec.escalated));
        }
        // message
        push_opt_str(&mut out, message);
        CommitId::from_bytes(&Sha256::digest(out).into())
    }
}

fn push_field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn push_opt_str(out: &mut Vec<u8>, value: Option<&str>) {
    match value {
        Some(s) => {
            out.push(1);
            push_field(out, s.as_bytes());
        }
        None => out.push(0),
    }
}

fn push_opt_bytes32(out: &mut Vec<u8>, value: Option<&[u8; 32]>) {
    match value {
        Some(b) => {
            out.push(1);
            out.extend_from_slice(b);
        }
        None => out.push(0),
    }
}

fn push_opt_uuid(out: &mut Vec<u8>, value: Option<&uuid::Uuid>) {
    match value {
        Some(u) => {
            out.push(1);
            out.extend_from_slice(u.as_bytes());
        }
        None => out.push(0),
    }
}

/// Main のコミット DAG。`commits` は ID → コミット、`head` は最新コミット。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDag {
    pub commits: imbl::OrdMap<CommitId, Arc<Commit>>,
    pub head: Option<CommitId>,
}

impl CommitDag {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.commits.len()
    }

    /// 現在の head コミット。
    #[must_use]
    pub fn head_commit(&self) -> Option<&Commit> {
        self.head.as_ref().and_then(|id| self.get(id))
    }

    #[must_use]
    pub fn get(&self, id: &CommitId) -> Option<&Commit> {
        self.commits.get(id).map(Arc::as_ref)
    }

    /// コミットを追加し、head を更新する（追記のみ）。
    #[must_use]
    pub fn seal(&self, commit: Commit) -> Self {
        let id = commit.id.clone();
        let mut next = self.clone();
        next.commits.insert(id.clone(), Arc::new(commit));
        next.head = Some(id);
        next
    }

    /// head から親をたどって到達できるコミットだけを残す（到達不能コミットの GC）。
    #[must_use]
    pub fn gc_unreachable(&self) -> Self {
        let reachable = self.reachable();
        let mut next = self.clone();
        next.commits = next
            .commits
            .into_iter()
            .filter(|(id, _)| reachable.contains(id))
            .collect();
        next
    }

    /// head 連鎖のうち直近 `keep` コミットだけを残す（浅い履歴化）。
    ///
    /// 残った最古コミットの親は切り離される（`parents = []`）。`keep` を超えて過去へ
    /// 巻き戻すことはできなくなる（メモリと復元可能性のトレードオフ）。
    #[must_use]
    pub fn compact(&self, keep: usize) -> Self {
        if keep == 0 {
            return Self::new();
        }
        let mut chain = Vec::new();
        let mut cur = self.head.clone();
        while let Some(id) = cur {
            let Some(commit) = self.get(&id) else {
                break;
            };
            chain.push(id.clone());
            if chain.len() >= keep {
                break;
            }
            cur = commit.parents.first().cloned();
        }

        let mut next = Self::new();
        // 逆順（最古 → 最新）で再構築し、最古は親を空にする
        for id in chain.iter().rev() {
            let commit = self.get(id).expect("chain commit present").clone();
            let parents = if commit.parents.is_empty() {
                Vec::new()
            } else if next.is_empty() {
                // このコミットが残存チェーンの最古：親を切り離す
                Vec::new()
            } else {
                vec![next.head.clone().expect("non-empty dag has a head")]
            };
            let mut rebuilt = commit;
            rebuilt.parents = parents;
            next = next.seal(rebuilt);
        }
        next
    }

    /// head から到達できる全コミット ID の集合。
    #[must_use]
    pub fn reachable(&self) -> HashSet<CommitId> {
        let mut seen = HashSet::new();
        let mut queue: VecDeque<CommitId> = VecDeque::new();
        if let Some(head) = &self.head {
            queue.push_back(head.clone());
        }
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id.clone()) {
                continue;
            }
            if let Some(commit) = self.get(&id) {
                for parent in &commit.parents {
                    queue.push_back(parent.clone());
                }
            }
        }
        seen
    }

    /// head から到達できる全コミットが参照する `root_tree` の集合（GC の保持対象）。
    #[must_use]
    pub fn reachable_root_trees(&self) -> HashSet<String> {
        self.reachable()
            .into_iter()
            .filter_map(|id| self.get(&id).map(|c| c.root_tree.clone()))
            .collect()
    }

    /// 履歴を（head に近い方が後ろになるように）古い順で返す。
    #[must_use]
    pub fn ordered_commits(&self) -> Vec<Commit> {
        let mut chain = Vec::new();
        let mut cur = self.head.clone();
        while let Some(id) = cur {
            let Some(commit) = self.get(&id) else {
                break;
            };
            cur = commit.parents.first().cloned();
            chain.push(commit.clone());
        }
        chain.reverse();
        chain
    }
}
