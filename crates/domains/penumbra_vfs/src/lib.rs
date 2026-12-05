//! VFS インメモリ `CoW` オーバーレイ（ADR-0028）。
//!
//! ファイル群を `StateDomain`（`VfsDomain`）として表現することで、既存のランタイム機構をそのまま再利用する。
//! - AI のファイル操作は `ShadowBranch` へ隔離される（`imbl` 永続マップによる O(1) フォーク）。却下時のロールバックはゼロコスト。
//! - 人間の並行編集で Main が進むと自動リベースが走り、`WriteFile` は `base_hash` を共通祖先とする3方向マージで統合される。
//!   統合できない場合は guard 違反となり `BranchConflicted` で AI に再計画を促す。
//! - ホストディスクへの読み込み（`Mount`）・書き出し（`CommitToDisk`）は `Irreversible` な `Effect` であり、
//!   AI からの要求は承認ゲートを通過しない限り実行されない。
//!
//! 状態遷移はすべて純粋関数。ディスク I/O は Effect の実行時に、起動時に渡された
//! ストレージの Capability（`VfsContext` の `TreeStorage`）を通じてだけ行う（ADR-0049）。
//! VFS 自身はホストのファイルシステムを直接使わない。

pub mod ast_merge;
pub mod git;
pub mod history;
pub mod merge;
pub mod tree;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use penumbra_capability::SideEffectLevel;
use penumbra_capability::storage::TreeStorage;
use penumbra_core::core_types::{
    ActionMeta, DiffEntry, DiffKind, McpToolSpec, StateDiff, StateDomain, TransitionOutput,
    ViewNodeIr,
};
use penumbra_core::history::CommitMeta;
use penumbra_core::ledger::{DecisionEntry, DecisionLedger};
use penumbra_core::replication::{BulkEntry, ReplicaBulk};
use penumbra_git::GitRemote;
use penumbra_store::EffectExecutor;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub use ast_merge::{AstLanguage, AstMerger, merge_ast};
pub use git::{GitLinks, GitObject, GitObjectKind, ImportReport, PushPlan};
pub use history::{Commit, CommitDag, CommitId};
pub use merge::{LineMerger, MergeConflict, SemanticMerger, merger_for, three_way_merge};
pub use penumbra_capability::storage::{
    LoadedTree, MAX_FILE_BYTES, MAX_LOAD_FILES, MAX_PATH_BYTES, MAX_PATH_DEPTH, normalize_path,
};
pub use tree::{TreeEntry, TreeNode, empty_tree_hash};

/// 任意バイト列の SHA-256（16進）。
#[must_use]
pub fn blob_hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// UTF-8 テキスト内容の SHA-256（16進）。`blob_hash(content.as_bytes())` と同一。
#[must_use]
pub fn content_hash(content: &str) -> String {
    blob_hash(content.as_bytes())
}

/// 参照カウントで共有される不変バイナリ blob（`imbl` ノード複製時に内容をコピーしない）。
#[derive(Clone, PartialEq, Eq)]
pub struct Blob(Arc<[u8]>);

impl Blob {
    #[must_use]
    pub fn new(bytes: impl AsRef<[u8]>) -> Self {
        Self(Arc::from(bytes.as_ref()))
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// 内容が妥当な UTF-8 なら `&str` を返す。バイナリなら `None`。
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn is_utf8(&self) -> bool {
        self.as_str().is_some()
    }
}

impl std::fmt::Debug for Blob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Blob")
            .field("bytes", &self.0.len())
            .field("utf8", &self.is_utf8())
            .finish()
    }
}

/// VFS の不変状態（バイナリ対応の Merkle ツリー、ADR-0059 §1）。
///
/// `blobs` と `trees` はシリアライズしないため、複製のスナップショットでは `ReplicaBulk` で
/// `blobs` を運び、復元時に `trees` を再構築して `root_tree` と照合する（ADR-0051）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsState {
    /// マウント済みのホストディレクトリ（絶対パス）。
    pub mount_root: Option<String>,
    /// ルートディレクトリ [`TreeNode`] の SHA-256 ハッシュ。
    #[serde(default = "empty_tree_hash")]
    pub root_tree: String,
    /// パス → 内容ハッシュ（パス単位の高速参照用インデックス）。
    pub files: imbl::OrdMap<String, String>,
    /// 最後にディスクと同期した時点のパス → 内容ハッシュ。
    pub persisted: imbl::OrdMap<String, String>,
    /// ディレクトリハッシュ → [`TreeNode`]（変更のない部分木は `Arc` で共有）。
    /// 履歴が過去のツリーを参照するためシリアライズする（ADR-0081）。blob の内容だけが
    /// `ReplicaBulk` で別送される。
    pub trees: imbl::OrdMap<String, Arc<TreeNode>>,
    /// 内容ハッシュ → バイナリ blob（Content-Addressed）。3方向マージの共通祖先の参照にも使う。
    /// MCP スナップショットへ全文を載せないためシリアライズしない（内容は `vfs.read_file` で取得）。
    #[serde(skip)]
    pub blobs: imbl::OrdMap<String, Blob>,
    /// Main のコミット DAG（`feat/vfs-history`、ADR-0081）。
    #[serde(default)]
    pub history: CommitDag,
    /// Git ids of commits and what each remote last had (`feat/git-export`、ADR-0082)。
    #[serde(default)]
    pub git: GitLinks,
    /// ブランチの承認・却下の判定台帳（`feat/approval-ledger`、ADR-0089）。コミットを封印しない
    /// 承認（Git の push・fetch など）も含めて、すべての判定を追記型で残す。
    #[serde(default)]
    pub ledger: DecisionLedger,
}

impl VfsState {
    /// パスの現在の内容（UTF-8 テキストの場合のみ `Some`）。
    pub fn content(&self, path: &str) -> Option<&str> {
        self.files
            .get(path)
            .and_then(|h| self.blobs.get(h))
            .and_then(Blob::as_str)
    }

    /// パスの現在の生バイト列（テキスト・バイナリ両対応）。
    pub fn content_bytes(&self, path: &str) -> Option<&[u8]> {
        self.files
            .get(path)
            .and_then(|h| self.blobs.get(h))
            .map(Blob::as_bytes)
    }

    /// 現在のルート Merkle ツリーの SHA-256 ハッシュ。
    #[must_use]
    pub fn root_tree_hash(&self) -> &str {
        &self.root_tree
    }

    /// ハッシュから [`TreeNode`] を引く。
    #[must_use]
    pub fn tree(&self, hash: &str) -> Option<&Arc<TreeNode>> {
        self.trees.get(hash)
    }

    /// ディレクトリパス（空文字でルート）に対応する部分木の SHA-256 ハッシュ。
    #[must_use]
    pub fn subtree_hash(&self, dir_path: &str) -> Option<String> {
        match tree::lookup_entry(&self.trees, &self.root_tree, dir_path) {
            Some(TreeEntry::Tree { hash }) => Some(hash),
            _ => None,
        }
    }

    fn with_bytes(&self, path: &str, bytes: &[u8]) -> Result<Self, String> {
        let mut next = self.clone();
        let hash = blob_hash(bytes);
        next.root_tree = tree::insert_path(&mut next.trees, &next.root_tree, path, hash.clone())?;
        next.blobs
            .entry(hash.clone())
            .or_insert_with(|| Blob::new(bytes));
        next.files.insert(path.to_string(), hash);
        Ok(next)
    }

    fn without_path(&self, path: &str) -> Self {
        let mut next = self.clone();
        next.files.remove(path);
        next.root_tree = tree::remove_path(&mut next.trees, &next.root_tree, path);
        next
    }

    /// `files` ・`persisted` ・履歴のどのツリーからも参照されていない孤立 blob と、
    /// 現在の `root_tree` と全コミットのツリーから到達不能なディレクトリノードを除去する（純粋関数）。
    ///
    /// `imbl::OrdMap` と `Arc<TreeNode>` は構造共有しているため、GC 後も生きているエントリのメモリは再利用される。
    pub fn gc_blobs(&self) -> Self {
        let reachable = self.reachable_blob_hashes();
        let mut next = self.clone();
        next.blobs = next
            .blobs
            .into_iter()
            .filter(|(hash, _)| reachable.contains(hash))
            .collect();
        next.trees = self.reachable_trees_all();
        next
    }

    /// GC で解放される blob の（個数, 合計バイト数）を返す（非破壊的プレビュー）。
    pub fn unreachable_blobs(&self) -> (usize, usize) {
        let reachable = self.reachable_blob_hashes();
        self.blobs
            .iter()
            .filter(|(hash, _)| !reachable.contains(*hash))
            .fold((0usize, 0usize), |(count, bytes), (_, blob)| {
                (count + 1, bytes + blob.len())
            })
    }

    /// 現在の作業ツリーと全コミットから到達可能な blob ハッシュ集合。
    fn reachable_blob_hashes(&self) -> HashSet<String> {
        let mut reachable: HashSet<String> = self
            .files
            .values()
            .chain(self.persisted.values())
            .cloned()
            .collect();
        reachable.extend(tree::blob_hashes_in_tree(&self.trees, &self.root_tree));
        for root in self.history.reachable_root_trees() {
            reachable.extend(tree::blob_hashes_in_tree(&self.trees, &root));
        }
        reachable
    }

    /// 現在の作業ツリーと全コミットから到達可能なディレクトリノードの集合。
    fn reachable_trees_all(&self) -> imbl::OrdMap<String, Arc<TreeNode>> {
        let mut kept = tree::reachable_trees(&self.trees, &self.root_tree);
        for root in self.history.reachable_root_trees() {
            for (hash, node) in tree::reachable_trees(&self.trees, &root) {
                kept.entry(hash).or_insert(node);
            }
        }
        kept
    }

    /// 現在の作業状態をコミットとして封印する（ADR-0081）。親は現在の head。
    ///
    /// head からツリーが変わっていなければ何もしない（ADR-0082）。承認は変更の有無に関わらず
    /// 封印を要求するが、Git の push / fetch のように状態を変えない承認が空のコミットを積むと、
    /// 履歴の head が動いて Git との対応表と食い違ってしまうため。
    #[must_use]
    pub fn seal_commit(&self, meta: &CommitMeta) -> Self {
        if !self.has_uncommitted_changes() {
            return self.clone();
        }
        let parents: Vec<CommitId> = self.history.head.clone().into_iter().collect();
        let commit = Commit::new(parents, self.root_tree.clone(), meta);
        let mut next = self.clone();
        next.history = next.history.seal(commit);
        next
    }

    /// 履歴の head に対して未コミットのツリー差分があるか。
    #[must_use]
    pub fn has_uncommitted_changes(&self) -> bool {
        match self.history.head_commit() {
            Some(head) => head.root_tree != self.root_tree,
            None => self.root_tree != empty_tree_hash(),
        }
    }

    /// 過去のコミット `target` のツリーを復元し、その復元を新しいコミットとして封印する
    /// （履歴は書き換えない、ADR-0081）。
    ///
    /// # Errors
    /// コミットが見つからない、またはそのツリーが `trees` に無い場合。
    pub fn restore_commit(&self, target: &CommitId, meta: &CommitMeta) -> Result<Self, String> {
        let commit = self
            .history
            .get(target)
            .ok_or_else(|| format!("commit '{target}' not found"))?;
        let root_tree = commit.root_tree.clone();
        if !self.trees.contains_key(&root_tree) {
            return Err(format!(
                "commit '{target}' references missing tree {root_tree}"
            ));
        }
        let files = tree::list_files(&self.trees, &root_tree);
        let mut next = self.clone();
        next.root_tree = root_tree;
        next.files = files;
        let parents: Vec<CommitId> = next.history.head.clone().into_iter().collect();
        let restore_commit = Commit::new(parents, next.root_tree.clone(), meta);
        next.history = next.history.seal(restore_commit);
        Ok(next)
    }

    /// 履歴を head 側の直近 `keep` コミットに圧縮する（ADR-0081）。切り捨てたコミットだけが
    /// 参照していたツリー・blob は `gc_blobs` で回収できる。それ以前の復元はできなくなる。
    #[must_use]
    pub fn compact_history(&self, keep: usize) -> Self {
        let mut next = self.clone();
        next.history = next.history.compact(keep);
        next
    }

    /// head から到達不能なコミットを履歴から除去する（ADR-0081）。blob/ツリーは
    /// `gc_blobs` が別途、到達性に基づいて回収する。
    #[must_use]
    pub fn gc_history(&self) -> Self {
        let mut next = self.clone();
        next.history = next.history.gc_unreachable();
        next
    }
}

/// VFS の派生状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsComputed {
    pub file_count: usize,
    pub total_bytes: usize,
    pub has_files: bool,
    pub mounted: bool,
    /// ディスクへ未反映の追加・変更・削除の数。
    pub pending_disk_changes: usize,
    /// どのファイルからも参照されていない孤立 blob の個数。
    pub unreachable_blob_count: usize,
    /// 孤立 blob の合計バイト数。
    pub unreachable_blob_bytes: usize,
    /// 履歴のコミット数。
    pub commit_count: usize,
    /// 未コミットのツリー差分があるか。
    pub has_uncommitted_changes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VfsAction {
    ListFiles {
        #[serde(default)]
        prefix: String,
    },
    ReadFile {
        path: String,
    },
    /// `base_hash` は編集の元にした内容のハッシュ。新規作成時は `None`。
    WriteFile {
        path: String,
        content: String,
        #[serde(default)]
        base_hash: Option<String>,
    },
    /// バイナリファイル（Base64 エンコード）を作成・更新する。
    /// 両側が並行変更した場合は自動マージせず競合として拒否する（ADR-0059 §1）。
    WriteBinaryFile {
        path: String,
        content_base64: String,
        #[serde(default)]
        base_hash: Option<String>,
    },
    DeleteFile {
        path: String,
        base_hash: String,
    },
    Mount {
        root: String,
    },
    CommitToDisk {},
    /// 到達不能 blob と不要なディレクトリノードをメモリから除去する。
    GcBlobs {},
    /// 履歴の head から到達不能なコミットを除去する。
    GcHistory {},
    /// Main のコミット DAG を古い順に列挙する（読み取り専用）。
    ListCommits {},
    /// 履歴の head をホストが知る Git リモート（別名）へ push する。承認が必要。
    GitPush {
        remote: String,
        branch: String,
    },
    /// Git リモート（別名）の履歴を取り込み、Main を早送りする。承認が必要。
    GitFetch {
        remote: String,
        branch: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VfsEffect {
    LoadFromDisk {
        root: String,
    },
    FlushToDisk {
        root: String,
        writes: Vec<(String, Vec<u8>)>,
        deletes: Vec<String>,
    },
    /// Git リモートへ push する（認証情報はホストの `GitRemote` が持ち、ここには現れない）。
    GitPush {
        remote: String,
        ref_name: String,
        /// リモートの ref が今指しているはずの Git コミット ID（`None` = まだ存在しない）。
        expected: Option<String>,
        new_tip: String,
        /// 記録するコミットの対応表（自分の ID, Git の ID）。
        links: Vec<(String, String)>,
        objects: Vec<GitObject>,
    },
    /// Git リモートから fetch する。
    GitFetch {
        remote: String,
        ref_name: String,
        /// すでに持っているリモート側のコミット（Git の ID）。
        base: Option<String>,
        /// 計画時の履歴の head（自分の ID）。
        expected_head: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VfsEffectResult {
    Loaded {
        root: String,
        files: Vec<(String, Vec<u8>)>,
        skipped: Vec<String>,
    },
    /// `written` はパスと書き出した内容のハッシュ。
    Flushed {
        written: Vec<(String, String)>,
        deleted: Vec<String>,
    },
    GitPushed {
        remote: String,
        ref_name: String,
        new_tip: String,
        links: Vec<(String, String)>,
    },
    /// `objects` が空なら、リモートは `tip` から進んでいない。
    GitFetched {
        remote: String,
        ref_name: String,
        tip: String,
        expected_head: Option<String>,
        objects: Vec<GitObject>,
    },
}

/// VFS ドメイン。
#[derive(Debug)]
pub struct VfsDomain;

penumbra_ui_macros::define_dual_actions! {
    module: vfs_dual_generated,
    state: VfsState,
    computed: VfsComputed,
    action: VfsAction,
    actions: {
        ListFiles {
            tool: "vfs.list_files",
            label: "List Files",
            description: "List VFS files (path, content hash, size), optionally filtered by path prefix.",
            side_effect: SideEffectLevel::ReadOnly,
            guard: true,
            guard_reason: "always allowed",
            schema: json!({
                "type": "object",
                "properties": { "prefix": { "type": "string" } }
            }),
        },
        ReadFile {
            tool: "vfs.read_file",
            label: "Read File",
            description: "Read a file's content and content hash. Pass the hash as base_hash when editing.",
            side_effect: SideEffectLevel::ReadOnly,
            guard: computed.has_files,
            guard_reason: "the VFS has no files",
            schema: json!({
                "type": "object",
                "required": ["path"],
                "properties": { "path": { "type": "string" } }
            }),
        },
        WriteFile {
            tool: "vfs.write_file",
            label: "Write File",
            description: "Create or update a UTF-8 file in the agent's ShadowBranch (Reversible). Concurrent human edits are three-way merged on rebase.",
            side_effect: SideEffectLevel::Reversible,
            guard: true,
            guard_reason: "always allowed",
            schema: json!({
                "type": "object",
                "required": ["path", "content"],
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "base_hash": { "type": "string", "description": "Hash from vfs.read_file; omit to create a new file." }
                }
            }),
        },
        WriteBinaryFile {
            tool: "vfs.write_binary_file",
            label: "Write Binary File",
            description: "Create or update a binary file (base64-encoded) in the agent's ShadowBranch (Reversible). Concurrent edits to binary files conflict rather than auto-merge.",
            side_effect: SideEffectLevel::Reversible,
            guard: true,
            guard_reason: "always allowed",
            schema: json!({
                "type": "object",
                "required": ["path", "content_base64"],
                "properties": {
                    "path": { "type": "string" },
                    "content_base64": { "type": "string", "description": "Standard base64-encoded file bytes." },
                    "base_hash": { "type": "string", "description": "Hash from vfs.read_file; omit to create a new file." }
                }
            }),
        },
        DeleteFile {
            tool: "vfs.delete_file",
            label: "Delete File",
            description: "Delete a file in the agent's ShadowBranch (Reversible). Fails if the file changed since base_hash.",
            side_effect: SideEffectLevel::Reversible,
            guard: computed.has_files,
            guard_reason: "the VFS has no files",
            schema: json!({
                "type": "object",
                "required": ["path", "base_hash"],
                "properties": {
                    "path": { "type": "string" },
                    "base_hash": { "type": "string" }
                }
            }),
        },
        Mount {
            tool: "vfs.mount",
            label: "Mount Directory (Irreversible)",
            description: "Load UTF-8 files from a host directory into the VFS. Requires human approval.",
            side_effect: SideEffectLevel::Irreversible,
            guard: computed.pending_disk_changes == 0,
            guard_reason: "unsaved VFS changes would be discarded by mounting",
            schema: json!({
                "type": "object",
                "required": ["root"],
                "properties": { "root": { "type": "string", "description": "Absolute host directory path" } }
            }),
        },
        CommitToDisk {
            tool: "vfs.commit_to_disk",
            label: "Commit to Disk (Irreversible)",
            description: "Write pending VFS changes to the mounted host directory. Requires human approval.",
            side_effect: SideEffectLevel::Irreversible,
            guard: computed.mounted && computed.pending_disk_changes > 0,
            guard_reason: "nothing to commit or no directory is mounted",
            schema: json!({ "type": "object", "properties": {} }),
        },
        GcBlobs {
            tool: "vfs.gc_blobs",
            label: "GC Unreachable Blobs",
            description: "Remove unreachable blobs from the in-memory VFS (blobs not referenced by any file or persisted snapshot). Safe to run at any time.",
            side_effect: SideEffectLevel::Reversible,
            guard: computed.unreachable_blob_count > 0,
            guard_reason: "no unreachable blobs to collect",
            schema: json!({ "type": "object", "properties": {} }),
        },
        ListCommits {
            tool: "vfs.list_commits",
            label: "List Commits",
            description: "List Main's commit history (id, parents, root tree, origin, approver) in oldest-first order.",
            side_effect: SideEffectLevel::ReadOnly,
            guard: true,
            guard_reason: "always allowed",
            schema: json!({ "type": "object", "properties": {} }),
        },
        GitPush {
            tool: "vfs.git_push",
            label: "Push to Git Remote (Irreversible)",
            description: "Push Main's committed history to a Git remote by alias. The host holds the URL and credentials. Requires human approval.",
            side_effect: SideEffectLevel::Irreversible,
            guard: computed.commit_count > 0,
            guard_reason: "there is no committed history to push",
            schema: json!({
                "type": "object",
                "required": ["remote", "branch"],
                "properties": {
                    "remote": { "type": "string", "description": "Remote alias configured on the host" },
                    "branch": { "type": "string", "description": "Branch name, for example main" }
                }
            }),
        },
        GitFetch {
            tool: "vfs.git_fetch",
            label: "Fetch from Git Remote (Irreversible)",
            description: "Import a Git remote's branch into Main's history and fast-forward to it. Requires human approval.",
            side_effect: SideEffectLevel::Irreversible,
            guard: !computed.has_uncommitted_changes,
            guard_reason: "commit or discard the uncommitted changes before fetching",
            schema: json!({
                "type": "object",
                "required": ["remote", "branch"],
                "properties": {
                    "remote": { "type": "string", "description": "Remote alias configured on the host" },
                    "branch": { "type": "string", "description": "Branch name, for example main" }
                }
            }),
        },
        GcHistory {
            tool: "vfs.gc_history",
            label: "GC Unreachable Commits",
            description: "Drop commits that are unreachable from the history head (abandoned history).",
            side_effect: SideEffectLevel::Reversible,
            guard: computed.commit_count > 0,
            guard_reason: "the VFS has no commit history",
            schema: json!({ "type": "object", "properties": {} }),
        },
    }
}

/// `WriteFile` / `WriteBinaryFile` の最終バイト列を決定する（guard と transition で共用する純粋関数）。
///
/// 3方向マージは祖先・現在・入力がいずれも妥当な UTF-8 テキストの場合にのみ適用する。
/// いずれかがバイナリの場合は並行編集を競合として拒否する（ADR-0059 §1）。
fn resolve_write_bytes(
    state: &VfsState,
    path: &str,
    content: &[u8],
    base_hash: Option<&str>,
) -> Result<(String, Vec<u8>), String> {
    let path = normalize_path(path)?;
    if content.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("'{path}' exceeds {MAX_FILE_BYTES} bytes"));
    }
    tree::check_path_conflict(&state.trees, &state.root_tree, &path)?;
    let final_bytes = match (state.files.get(&path), base_hash) {
        (None, None) => content.to_vec(),
        (Some(_), None) => {
            return Err(format!(
                "'{path}' already exists; pass base_hash from vfs.read_file to edit it"
            ));
        }
        (None, Some(_)) => return Err(format!("'{path}' no longer exists")),
        (Some(current), Some(base)) if current == base => content.to_vec(),
        (Some(current), Some(base)) => {
            let ancestor = state
                .blobs
                .get(base)
                .ok_or_else(|| format!("unknown base_hash for '{path}'"))?;
            let ours = state
                .blobs
                .get(current)
                .ok_or_else(|| format!("missing content for '{path}'"))?;
            match (
                ancestor.as_str(),
                ours.as_str(),
                std::str::from_utf8(content).ok(),
            ) {
                (Some(anc), Some(cur), Some(theirs)) => three_way_merge(&path, anc, cur, theirs)
                    .map(String::into_bytes)
                    .map_err(|c| {
                        format!(
                            "{} merge conflict in '{path}': concurrent edits overlap",
                            c.merger
                        )
                    })?,
                _ => {
                    return Err(format!(
                        "binary merge conflict in '{path}': concurrent edits to binary files cannot be merged"
                    ));
                }
            }
        }
    };
    Ok((path, final_bytes))
}

/// Git の push / fetch の宛先（リモートの別名とブランチ名）を検査する。
///
/// 別名は URL ではなくホストが知る名前でなければならない（認証情報と宛先はホストが決める）。
fn check_git_target(remote: &str, branch: &str) -> Result<(), String> {
    let alias_ok = !remote.is_empty()
        && remote.len() <= 64
        && remote
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !alias_ok {
        return Err(format!(
            "remote '{remote}' must be an alias of letters, digits, '.', '_' or '-'"
        ));
    }
    penumbra_git::object::check_branch_name(branch).map_err(|e| e.to_string())
}

fn decode_base64(path: &str, encoded: &str) -> Result<Vec<u8>, String> {
    BASE64
        .decode(encoded)
        .map_err(|e| format!("invalid base64 content for '{path}': {e}"))
}

/// `DeleteFile` の前提条件。
fn check_delete(state: &VfsState, path: &str, base_hash: &str) -> Result<String, String> {
    let path = normalize_path(path)?;
    match state.files.get(&path) {
        None => Err(format!("'{path}' does not exist")),
        Some(current) if current == base_hash => Ok(path),
        Some(_) => Err(format!(
            "'{path}' changed since base_hash; re-read before deleting"
        )),
    }
}

fn pending_disk_changes(state: &VfsState) -> (Vec<(String, Vec<u8>)>, Vec<String>) {
    let writes = state
        .files
        .iter()
        .filter(|(p, h)| state.persisted.get(*p) != Some(*h))
        .filter_map(|(p, _)| state.content_bytes(p).map(|b| (p.clone(), b.to_vec())))
        .collect();
    let deletes = state
        .persisted
        .keys()
        .filter(|p| !state.files.contains_key(*p))
        .cloned()
        .collect();
    (writes, deletes)
}

fn describe(state: &VfsState, path: &str) -> Option<String> {
    let hash = state.files.get(path)?;
    let bytes = state.blobs.get(hash).map_or(0, Blob::len);
    Some(format!("{} ({bytes} bytes)", &hash[..12.min(hash.len())]))
}

fn secure_chrome() -> ViewNodeIr {
    let button = |id: &str, label: &str| ViewNodeIr {
        id: id.to_string(),
        kind: "KernelButton".to_string(),
        label: label.to_string(),
        enabled: true,
        layer_tag: 2,
        diff_badge: None,
        children: Vec::new(),
    };
    ViewNodeIr {
        id: "kernel:secure_chrome".to_string(),
        kind: "SecureChromeApprovalGate".to_string(),
        label: "KERNEL SECURE CHROME: Irreversible VFS Action Awaiting Human Approval".to_string(),
        enabled: true,
        layer_tag: 2,
        diff_badge: Some("APPROVAL REQUIRED".to_string()),
        children: vec![
            button("kernel:btn_approve", "Approve & Commit"),
            button("kernel:btn_reject", "Reject & Rollback"),
        ],
    }
}

/// スナップショットにバイナリ対応の blob 内容を添え、レプリカで内容ハッシュと
/// Merkle ツリーのルートを検証して戻す（ADR-0051 / ADR-0059 §1）。
impl ReplicaBulk for VfsDomain {
    fn bulk_entries(state: &VfsState) -> Vec<BulkEntry> {
        state
            .blobs
            .iter()
            .map(|(hash, blob)| BulkEntry {
                key: hash.clone(),
                data: blob.as_bytes().to_vec(),
            })
            .collect()
    }

    fn restore_bulk(mut state: VfsState, entries: Vec<BulkEntry>) -> Result<VfsState, String> {
        let mut blobs = imbl::OrdMap::new();
        for entry in entries {
            let hash = blob_hash(&entry.data);
            if hash != entry.key {
                return Err(format!(
                    "blob {} does not match its content hash {hash}",
                    entry.key
                ));
            }
            blobs.insert(hash, Blob::new(entry.data));
        }

        // 1. シリアライズされた各ツリーノードの整合性（ハッシュがキーと一致するか）
        for (hash, node) in &state.trees {
            let actual = node.hash();
            if *hash != actual {
                return Err(format!("tree node {hash} does not match its hash {actual}"));
            }
        }

        // 2. 現在の `files` から再構築したルートが `root_tree` と一致するか
        let (rebuilt_root, _) = tree::rebuild_from_files(&state.files)?;
        if state.root_tree != rebuilt_root {
            return Err(format!(
                "snapshot root_tree {} does not match rebuilt Merkle tree {rebuilt_root}",
                state.root_tree
            ));
        }

        // 3. 現在のツリーと全コミットのツリーが `trees` に揃っているか
        let mut required_roots: HashSet<String> = state.history.reachable_root_trees();
        required_roots.insert(state.root_tree.clone());
        if let Some(missing) = required_roots
            .iter()
            .find(|root| !state.trees.contains_key(*root))
        {
            return Err(format!("snapshot is missing tree {missing}"));
        }

        // 4. 現在のツリー・全コミットのツリー・files・persisted が参照する blob が揃っているか
        let mut required_blobs: HashSet<String> = state
            .files
            .values()
            .chain(state.persisted.values())
            .cloned()
            .collect();
        for root in &required_roots {
            required_blobs.extend(tree::blob_hashes_in_tree(&state.trees, root));
        }
        if let Some(missing) = required_blobs.iter().find(|h| !blobs.contains_key(*h)) {
            return Err(format!("snapshot is missing blob {missing}"));
        }

        state.blobs = blobs;
        Ok(state)
    }
}

impl StateDomain for VfsDomain {
    type State = VfsState;
    type Computed = VfsComputed;
    type Action = VfsAction;
    type Effect = VfsEffect;
    type EffectResult = VfsEffectResult;

    const SUPPORTS_HISTORY: bool = true;

    fn domain_name() -> &'static str {
        "vfs"
    }

    fn initial_state() -> Self::State {
        let (root_tree, trees) = tree::initial_trees();
        VfsState {
            mount_root: None,
            root_tree,
            files: imbl::OrdMap::new(),
            persisted: imbl::OrdMap::new(),
            trees,
            blobs: imbl::OrdMap::new(),
            history: CommitDag::new(),
            git: GitLinks::default(),
            ledger: DecisionLedger::default(),
        }
    }

    fn compute(state: &Self::State) -> Self::Computed {
        let (writes, deletes) = pending_disk_changes(state);
        let total_bytes = state
            .files
            .values()
            .filter_map(|h| state.blobs.get(h))
            .map(Blob::len)
            .sum();
        let (unreachable_blob_count, unreachable_blob_bytes) = state.unreachable_blobs();
        VfsComputed {
            file_count: state.files.len(),
            total_bytes,
            has_files: !state.files.is_empty(),
            mounted: state.mount_root.is_some(),
            pending_disk_changes: writes.len() + deletes.len(),
            unreachable_blob_count,
            unreachable_blob_bytes,
            commit_count: state.history.len(),
            has_uncommitted_changes: state.has_uncommitted_changes(),
        }
    }

    fn action_meta(action: &Self::Action) -> ActionMeta {
        let meta =
            |name: &str, resource: String, side_effect, cost, risk_score, summary| ActionMeta {
                name: name.to_string(),
                resource,
                side_effect,
                cost,
                risk_score,
                summary,
                external_destination: None,
                monetary_amount: None,
            };
        match action {
            VfsAction::ListFiles { prefix } => meta(
                "vfs.list_files",
                "/vfs/files".to_string(),
                SideEffectLevel::ReadOnly,
                0,
                0,
                format!("List VFS files under '{prefix}'"),
            ),
            VfsAction::ReadFile { path } => meta(
                "vfs.read_file",
                format!("/vfs/files/{path}"),
                SideEffectLevel::ReadOnly,
                0,
                0,
                format!("Read {path}"),
            ),
            VfsAction::WriteFile { path, content, .. } => meta(
                "vfs.write_file",
                format!("/vfs/files/{path}"),
                SideEffectLevel::Reversible,
                1,
                20,
                format!("Write {path} ({} bytes)", content.len()),
            ),
            VfsAction::WriteBinaryFile {
                path,
                content_base64,
                ..
            } => meta(
                "vfs.write_binary_file",
                format!("/vfs/files/{path}"),
                SideEffectLevel::Reversible,
                1,
                20,
                format!("Write binary {path} ({} b64 chars)", content_base64.len()),
            ),
            VfsAction::DeleteFile { path, .. } => meta(
                "vfs.delete_file",
                format!("/vfs/files/{path}"),
                SideEffectLevel::Reversible,
                1,
                35,
                format!("Delete {path}"),
            ),
            VfsAction::Mount { root } => meta(
                "vfs.mount",
                "/vfs/mount".to_string(),
                SideEffectLevel::Irreversible,
                3,
                60,
                format!("Mount host directory {root}"),
            ),
            VfsAction::CommitToDisk {} => meta(
                "vfs.commit_to_disk",
                "/vfs/commit".to_string(),
                SideEffectLevel::Irreversible,
                5,
                80,
                "Write pending VFS changes to the mounted directory".to_string(),
            ),
            VfsAction::GcBlobs {} => meta(
                "vfs.gc_blobs",
                "/vfs/blobs".to_string(),
                SideEffectLevel::Reversible,
                0,
                0,
                "GC unreachable blobs from the in-memory VFS".to_string(),
            ),
            VfsAction::ListCommits {} => meta(
                "vfs.list_commits",
                "/vfs/history".to_string(),
                SideEffectLevel::ReadOnly,
                0,
                0,
                "List Main's commit history".to_string(),
            ),
            VfsAction::GitPush { remote, branch } => ActionMeta {
                external_destination: Some(format!("git:{remote}")),
                ..meta(
                    "vfs.git_push",
                    format!("/vfs/git/{remote}/{branch}"),
                    SideEffectLevel::Irreversible,
                    5,
                    85,
                    format!("Push history to Git remote '{remote}' branch '{branch}'"),
                )
            },
            VfsAction::GitFetch { remote, branch } => ActionMeta {
                external_destination: Some(format!("git:{remote}")),
                ..meta(
                    "vfs.git_fetch",
                    format!("/vfs/git/{remote}/{branch}"),
                    SideEffectLevel::Irreversible,
                    3,
                    60,
                    format!("Fetch Git remote '{remote}' branch '{branch}' into history"),
                )
            },
            VfsAction::GcHistory {} => meta(
                "vfs.gc_history",
                "/vfs/history".to_string(),
                SideEffectLevel::Reversible,
                0,
                0,
                "Drop commits unreachable from the history head".to_string(),
            ),
        }
    }

    fn check_guard(
        state: &Self::State,
        computed: &Self::Computed,
        action: &Self::Action,
    ) -> Result<(), String> {
        vfs_dual_generated::check_guard(state, computed, action)?;
        match action {
            VfsAction::ReadFile { path } => {
                let path = normalize_path(path)?;
                if state.files.contains_key(&path) {
                    Ok(())
                } else {
                    Err(format!("'{path}' does not exist"))
                }
            }
            VfsAction::WriteFile {
                path,
                content,
                base_hash,
            } => resolve_write_bytes(state, path, content.as_bytes(), base_hash.as_deref())
                .map(|_| ()),
            VfsAction::WriteBinaryFile {
                path,
                content_base64,
                base_hash,
            } => {
                let bytes = decode_base64(path, content_base64)?;
                resolve_write_bytes(state, path, &bytes, base_hash.as_deref()).map(|_| ())
            }
            VfsAction::DeleteFile { path, base_hash } => {
                check_delete(state, path, base_hash).map(|_| ())
            }
            VfsAction::Mount { root } => {
                if std::path::Path::new(root).is_absolute() {
                    Ok(())
                } else {
                    Err(format!("mount root '{root}' must be an absolute path"))
                }
            }
            VfsAction::GitPush { remote, branch } => {
                check_git_target(remote, branch)?;
                state
                    .plan_git_push(remote, &format!("refs/heads/{branch}"))
                    .map(|_| ())
            }
            VfsAction::GitFetch { remote, branch } => {
                check_git_target(remote, branch)?;
                state.check_git_fetch(remote, &format!("refs/heads/{branch}"))
            }
            VfsAction::ListFiles { .. }
            | VfsAction::CommitToDisk {}
            | VfsAction::GcBlobs {}
            | VfsAction::ListCommits {}
            | VfsAction::GcHistory {} => Ok(()),
        }
    }

    fn transition(state: &Self::State, action: &Self::Action) -> TransitionOutput<Self> {
        let unchanged = |read_result| TransitionOutput {
            new_state: state.clone(),
            pending_effect: None,
            read_result,
        };
        match action {
            VfsAction::ListFiles { prefix } => {
                let files: Vec<_> = state
                    .files
                    .iter()
                    .filter(|(p, _)| p.starts_with(prefix.as_str()))
                    .map(|(p, h)| {
                        let bytes = state.blobs.get(h).map_or(0, Blob::len);
                        json!({ "path": p, "hash": h, "bytes": bytes })
                    })
                    .collect();
                unchanged(Some(
                    json!({ "files": files, "root_tree": state.root_tree }),
                ))
            }
            VfsAction::ReadFile { path } => {
                let result = normalize_path(path).ok().and_then(|p| {
                    let hash = state.files.get(&p)?;
                    let blob = state.blobs.get(hash)?;
                    match blob.as_str() {
                        Some(text) => Some(json!({ "path": p, "hash": hash, "content": text })),
                        None => Some(json!({
                            "path": p,
                            "hash": hash,
                            "content_base64": BASE64.encode(blob.as_bytes()),
                            "encoding": "base64",
                            "bytes": blob.len(),
                        })),
                    }
                });
                unchanged(result)
            }
            VfsAction::WriteFile {
                path,
                content,
                base_hash,
            } => match resolve_write_bytes(state, path, content.as_bytes(), base_hash.as_deref())
                .and_then(|(p, bytes)| state.with_bytes(&p, &bytes))
            {
                Ok(new_state) => TransitionOutput {
                    new_state,
                    pending_effect: None,
                    read_result: None,
                },
                Err(_) => unchanged(None),
            },
            VfsAction::WriteBinaryFile {
                path,
                content_base64,
                base_hash,
            } => match decode_base64(path, content_base64)
                .and_then(|raw| resolve_write_bytes(state, path, &raw, base_hash.as_deref()))
                .and_then(|(p, bytes)| state.with_bytes(&p, &bytes))
            {
                Ok(new_state) => TransitionOutput {
                    new_state,
                    pending_effect: None,
                    read_result: None,
                },
                Err(_) => unchanged(None),
            },
            VfsAction::DeleteFile { path, base_hash } => match check_delete(state, path, base_hash)
            {
                Ok(path) => TransitionOutput {
                    new_state: state.without_path(&path),
                    pending_effect: None,
                    read_result: None,
                },
                Err(_) => unchanged(None),
            },
            VfsAction::Mount { root } => TransitionOutput {
                new_state: state.clone(),
                pending_effect: Some(VfsEffect::LoadFromDisk { root: root.clone() }),
                read_result: None,
            },
            VfsAction::CommitToDisk {} => {
                let Some(root) = state.mount_root.clone() else {
                    return unchanged(None);
                };
                let (writes, deletes) = pending_disk_changes(state);
                TransitionOutput {
                    new_state: state.clone(),
                    pending_effect: Some(VfsEffect::FlushToDisk {
                        root,
                        writes,
                        deletes,
                    }),
                    read_result: None,
                }
            }
            VfsAction::GitPush { remote, branch } => {
                let ref_name = format!("refs/heads/{branch}");
                match state.plan_git_push(remote, &ref_name) {
                    Ok(plan) => TransitionOutput {
                        new_state: state.clone(),
                        pending_effect: Some(VfsEffect::GitPush {
                            remote: remote.clone(),
                            ref_name,
                            expected: plan.expected,
                            new_tip: plan.new_tip,
                            links: plan.links,
                            objects: plan.objects,
                        }),
                        read_result: None,
                    },
                    Err(_) => unchanged(None),
                }
            }
            VfsAction::GitFetch { remote, branch } => {
                let ref_name = format!("refs/heads/{branch}");
                if state.check_git_fetch(remote, &ref_name).is_err() {
                    return unchanged(None);
                }
                TransitionOutput {
                    new_state: state.clone(),
                    pending_effect: Some(VfsEffect::GitFetch {
                        remote: remote.clone(),
                        base: state.git.remote_tip(remote, &ref_name).cloned(),
                        expected_head: state.history.head.as_ref().map(|h| h.as_str().to_string()),
                        ref_name,
                    }),
                    read_result: None,
                }
            }
            VfsAction::GcBlobs {} => {
                let (count, bytes) = state.unreachable_blobs();
                let new_state = state.gc_blobs();
                TransitionOutput {
                    new_state,
                    pending_effect: None,
                    read_result: Some(serde_json::json!({
                        "collected_blobs": count,
                        "freed_bytes": bytes,
                    })),
                }
            }
            VfsAction::ListCommits {} => {
                let commits: Vec<_> = state
                    .history
                    .ordered_commits()
                    .into_iter()
                    .map(|c| {
                        json!({
                            "id": c.id.as_str(),
                            "parents": c.parents.iter().map(CommitId::as_str).collect::<Vec<_>>(),
                            "root_tree": c.root_tree,
                            "hlc": {
                                "physical_ms": c.hlc.physical_ms,
                                "logical": c.hlc.logical,
                                "node_id": c.hlc.node_id,
                            },
                            "origin": c.origin.label(),
                            "approver": c.approver,
                            "provenance": c.provenance,
                            "message": c.message,
                        })
                    })
                    .collect();
                unchanged(Some(json!({
                    "head": state.history.head.as_ref().map(CommitId::as_str),
                    "commits": commits,
                })))
            }
            VfsAction::GcHistory {} => {
                let new_state = state.gc_history();
                let before = state.history.len();
                let after = new_state.history.len();
                TransitionOutput {
                    new_state,
                    pending_effect: None,
                    read_result: Some(serde_json::json!({
                        "removed_commits": before.saturating_sub(after),
                    })),
                }
            }
        }
    }

    fn apply_effect_result(state: &Self::State, result: Self::EffectResult) -> Self::State {
        let mut next = state.clone();
        match result {
            VfsEffectResult::Loaded { root, files, .. } => {
                let (root_tree, trees) = tree::initial_trees();
                next.mount_root = Some(root);
                next.root_tree = root_tree;
                next.trees = trees;
                next.files = imbl::OrdMap::new();
                for (path, content) in &files {
                    if let Ok(updated) = next.with_bytes(path, content) {
                        next = updated;
                    }
                }
                next.persisted = next.files.clone();
            }
            VfsEffectResult::Flushed { written, deleted } => {
                for (path, hash) in written {
                    next.persisted.insert(path, hash);
                }
                for path in deleted {
                    next.persisted.remove(&path);
                }
            }
            VfsEffectResult::GitPushed {
                remote,
                ref_name,
                new_tip,
                links,
            } => {
                next = next.record_git_push(&remote, &ref_name, &new_tip, &links);
            }
            VfsEffectResult::GitFetched {
                remote,
                ref_name,
                tip,
                expected_head,
                objects,
            } => {
                // 計画後に履歴が動いた場合は何も取り込まない（純粋関数なので失敗は返せない）。
                // パックの完全性は実行側が事前に検証している。
                if !objects.is_empty() {
                    if let Ok((imported, _report)) = next.apply_git_fetch(
                        &remote,
                        &ref_name,
                        &tip,
                        expected_head.as_deref(),
                        &objects,
                    ) {
                        next = imported;
                    }
                }
            }
        }
        // Effect 完了後に孤立 blob を自動解放する。
        // Mount では旧ファイルがすべて差し替わるため、Flushed 後と共に不要 blob が生じうる。
        next.gc_blobs()
    }

    fn diff_states(base: &Self::State, draft: &Self::State) -> StateDiff {
        let mut entries = Vec::new();
        if base.mount_root != draft.mount_root {
            entries.push(DiffEntry {
                path: "/vfs/mount".to_string(),
                kind: DiffKind::Modified,
                before: base.mount_root.clone(),
                after: draft.mount_root.clone(),
            });
        }
        for (path, hash) in &draft.files {
            let kind = match base.files.get(path) {
                None => DiffKind::Added,
                Some(h) if h != hash => DiffKind::Modified,
                Some(_) => continue,
            };
            entries.push(DiffEntry {
                path: format!("/vfs/files/{path}"),
                kind,
                before: describe(base, path),
                after: describe(draft, path),
            });
        }
        for path in base.files.keys() {
            if !draft.files.contains_key(path) {
                entries.push(DiffEntry {
                    path: format!("/vfs/files/{path}"),
                    kind: DiffKind::Removed,
                    before: describe(base, path),
                    after: None,
                });
            }
        }
        StateDiff { entries }
    }

    fn project_mcp_tools(state: &Self::State, computed: &Self::Computed) -> Vec<McpToolSpec> {
        vfs_dual_generated::project_mcp_tools(state, computed)
    }

    fn project_view(
        main: &Self::State,
        main_computed: &Self::Computed,
        shadow: Option<(&Self::State, &Self::Computed)>,
        awaiting_approval: bool,
    ) -> ViewNodeIr {
        let mut children = vec![ViewNodeIr {
            id: "panel:vfs_actions".to_string(),
            kind: "ActionBar".to_string(),
            label: format!(
                "VFS ({} files, {} pending)",
                main_computed.file_count, main_computed.pending_disk_changes
            ),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children: vfs_dual_generated::project_action_buttons(main, main_computed, 0),
        }];
        if let Some((draft, draft_computed)) = shadow {
            let diff = Self::diff_states(main, draft);
            children.push(ViewNodeIr {
                id: "overlay:vfs_shadow_diff".to_string(),
                kind: "ShadowOverlay".to_string(),
                label: format!("AI File Changes ({} files)", diff.entries.len()),
                enabled: true,
                layer_tag: 1,
                diff_badge: Some(format!("+{} diffs", diff.entries.len())),
                children: vfs_dual_generated::project_action_buttons(draft, draft_computed, 1),
            });
        }
        if awaiting_approval {
            children.push(secure_chrome());
        }
        ViewNodeIr {
            id: "root:vfs".to_string(),
            kind: "RootWindow".to_string(),
            label: "Penumbra VFS".to_string(),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children,
        }
    }

    fn parse_mcp_call(tool_name: &str, args: serde_json::Value) -> Result<Self::Action, String> {
        let kind = tool_name
            .strip_prefix("vfs.")
            .filter(|k| {
                [
                    "list_files",
                    "read_file",
                    "write_file",
                    "write_binary_file",
                    "delete_file",
                    "mount",
                    "commit_to_disk",
                    "gc_blobs",
                    "list_commits",
                    "gc_history",
                    "git_push",
                    "git_fetch",
                ]
                .contains(k)
            })
            .ok_or_else(|| format!("unknown vfs tool '{tool_name}'"))?;
        let mut obj = match args {
            serde_json::Value::Object(map) => map,
            serde_json::Value::Null => serde_json::Map::new(),
            _ => return Err("arguments must be a JSON object".to_string()),
        };
        obj.insert("type".to_string(), json!(kind));
        serde_json::from_value(serde_json::Value::Object(obj)).map_err(|e| e.to_string())
    }

    /// VFS の Merkle 葉集合（`feat/merkle-hlc-sync`、ADR-0062）。
    ///
    /// マウント情報・各ファイル（パスと参照先 blob の内容）・各 persisted ハッシュ・
    /// 全 blob の内容を、シリアライズから外れた分も含めて葉に載せる。これにより
    /// `state_digest` では検証できなかった blob の改ざん・欠落も Merkle ルートで
    /// 検出できる。
    fn merkle_leaves(state: &Self::State) -> Vec<penumbra_core::MerkleLeaf> {
        use penumbra_core::MerkleLeaf;

        let mut leaves = Vec::with_capacity(
            3 + state.files.len()
                + state.persisted.len()
                + state.blobs.len()
                + state.trees.len()
                + state.history.len()
                + state.ledger.len()
                + 2,
        );
        match &state.mount_root {
            Some(root) => leaves.push(MerkleLeaf::from_bytes("vfs:mount_root", root.as_bytes())),
            None => leaves.push(MerkleLeaf::new("vfs:mount_root", [0; 32])),
        }
        leaves.push(MerkleLeaf::from_bytes(
            "vfs:root_tree",
            state.root_tree.as_bytes(),
        ));
        // 履歴の head ポインタと全コミット（来歴ダイジェストを含む内容全体を葉に載せる）
        match &state.history.head {
            Some(head) => leaves.push(MerkleLeaf::from_bytes(
                "vfs:history:head",
                head.as_str().as_bytes(),
            )),
            None => leaves.push(MerkleLeaf::new("vfs:history:head", [0; 32])),
        }
        for commit in state.history.commits.values() {
            let bytes = serde_json::to_vec(commit.as_ref()).unwrap_or_default();
            leaves.push(MerkleLeaf::from_bytes(
                format!("vfs:history:commit:{}", commit.id.as_str()),
                &bytes,
            ));
        }
        // 判定台帳（ADR-0089）。各レコードの ID は直前の ID と内容を覆う
        match state.ledger.head() {
            Some(head) => leaves.push(MerkleLeaf::new("vfs:ledger:head", *head)),
            None => leaves.push(MerkleLeaf::new("vfs:ledger:head", [0; 32])),
        }
        for record in state.ledger.iter() {
            let bytes = serde_json::to_vec(record).unwrap_or_default();
            leaves.push(MerkleLeaf::from_bytes(
                format!("vfs:ledger:{}", hex::encode(record.id)),
                &bytes,
            ));
        }
        // Git の対応表とリモートの最終位置
        leaves.push(MerkleLeaf::from_bytes(
            "vfs:git:links",
            &serde_json::to_vec(&state.git).unwrap_or_default(),
        ));
        // 履歴を含む全ディレクトリノード（ツリー構造）を葉に載せる
        for (hash, node) in &state.trees {
            let bytes = serde_json::to_vec(node.as_ref()).unwrap_or_default();
            leaves.push(MerkleLeaf::from_bytes(format!("vfs:tree:{hash}"), &bytes));
        }
        for (path, hash) in &state.files {
            // パス → 実内容（バイナリ対応 blob）を指す葉。blob が欠けている場合も内容ハッシュが変わる
            let content = state.blobs.get(hash).map_or(&[][..], Blob::as_bytes);
            let mut hasher = Sha256::new();
            hasher.update(path.as_bytes());
            hasher.update(b"\0");
            hasher.update(content);
            leaves.push(MerkleLeaf::new(
                format!("vfs:file:{path}"),
                hasher.finalize().into(),
            ));
        }
        for (path, hash) in &state.persisted {
            let value = Sha256::digest(format!("{path}\0{hash}").as_bytes());
            leaves.push(MerkleLeaf::new(
                format!("vfs:persisted:{path}"),
                value.into(),
            ));
        }
        for (hash, blob) in &state.blobs {
            leaves.push(MerkleLeaf::from_bytes(
                format!("vfs:blob:{hash}"),
                blob.as_bytes(),
            ));
        }
        leaves
    }

    fn has_uncommitted_changes(state: &Self::State) -> bool {
        state.has_uncommitted_changes()
    }

    fn history_head(state: &Self::State) -> Option<String> {
        state
            .history
            .head
            .as_ref()
            .map(|id| id.as_str().to_string())
    }

    fn record_decision(state: &Self::State, entry: &DecisionEntry) -> Self::State {
        let mut next = state.clone();
        next.ledger = next.ledger.append(entry.clone());
        next
    }

    fn seal_commit(state: &Self::State, meta: &CommitMeta) -> Self::State {
        state.seal_commit(meta)
    }

    fn restore_commit(
        state: &Self::State,
        target_id: &str,
        meta: &CommitMeta,
    ) -> Result<Self::State, String> {
        let target = CommitId::from_hex(target_id)?;
        state.restore_commit(&target, meta)
    }
}

/// VFS の Effect 実行コンテキスト（ADR-0049）。
///
/// ディスクへの読み書きは、ここで許可されたストレージを通じてだけ行う。
/// 既定値はストレージを持たず、`Mount` / `CommitToDisk` の Effect は失敗する。
#[derive(Debug, Default, Clone)]
pub struct VfsContext {
    storage: Option<Arc<dyn TreeStorage>>,
    git_remote: Option<Arc<dyn GitRemote>>,
}

impl VfsContext {
    /// `storage` を通じたディスク I/O を許可するコンテキスト。
    #[must_use]
    pub fn with_storage(storage: Arc<dyn TreeStorage>) -> Self {
        Self {
            storage: Some(storage),
            git_remote: None,
        }
    }

    /// Git リモートへの到達を許可する（URL と認証情報はホストの実装が持つ、ADR-0082）。
    #[must_use]
    pub fn with_git_remote(mut self, remote: Arc<dyn GitRemote>) -> Self {
        self.git_remote = Some(remote);
        self
    }

    /// 許可された Git リモート（なければ `None`）。
    #[must_use]
    pub fn git_remote(&self) -> Option<&Arc<dyn GitRemote>> {
        self.git_remote.as_ref()
    }

    /// 許可されたストレージ（なければ `None`）。
    #[must_use]
    pub fn storage(&self) -> Option<&Arc<dyn TreeStorage>> {
        self.storage.as_ref()
    }
}

/// ストレージ Capability が渡されていないときのエラーメッセージ。
pub const NO_STORAGE_GRANTED: &str = "no storage capability granted to the VFS";

/// Git リモートの Capability が渡されていないときのエラーメッセージ。
pub const NO_GIT_REMOTE_GRANTED: &str = "no git remote capability granted to the VFS";

impl EffectExecutor for VfsDomain {
    type Context = VfsContext;

    fn execute_effect(
        ctx: Arc<VfsContext>,
        effect: Self::Effect,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Self::EffectResult, String>> + Send>> {
        if matches!(
            effect,
            VfsEffect::GitPush { .. } | VfsEffect::GitFetch { .. }
        ) {
            return Box::pin(async move {
                let remote = ctx
                    .git_remote
                    .clone()
                    .ok_or_else(|| NO_GIT_REMOTE_GRANTED.to_string())?;
                tokio::select! {
                    () = cancel.cancelled() => Err("git operation cancelled".to_string()),
                    result = run_git_effect(remote, effect) => result,
                }
            });
        }
        Box::pin(async move {
            let storage = ctx
                .storage
                .clone()
                .ok_or_else(|| NO_STORAGE_GRANTED.to_string())?;
            let cancelled = move || cancel.is_cancelled();
            tokio::task::spawn_blocking(move || match effect {
                VfsEffect::LoadFromDisk { root } => {
                    let tree = storage.load_tree(&root, &cancelled)?;
                    Ok(VfsEffectResult::Loaded {
                        root,
                        files: tree.files,
                        skipped: tree.skipped,
                    })
                }
                VfsEffect::FlushToDisk {
                    root,
                    writes,
                    deletes,
                } => {
                    storage.flush_tree(&root, &writes, &deletes, &cancelled)?;
                    Ok(VfsEffectResult::Flushed {
                        written: writes
                            .iter()
                            .map(|(p, c)| (p.clone(), blob_hash(c)))
                            .collect(),
                        deleted: deletes,
                    })
                }
                VfsEffect::GitPush { .. } | VfsEffect::GitFetch { .. } => {
                    Err("git effects run on the async path".to_string())
                }
            })
            .await
            .map_err(|e| format!("vfs disk worker failed: {e}"))?
        })
    }
}

/// Git の push / fetch を、渡されたリモートの Capability 越しに実行する。
async fn run_git_effect(
    remote: Arc<dyn GitRemote>,
    effect: VfsEffect,
) -> Result<VfsEffectResult, String> {
    use penumbra_git::client::{PushRequest, fetch, push};
    use penumbra_git::object::ObjectId;

    let parse = |hex: &str| ObjectId::from_hex(hex).map_err(|e| e.to_string());
    match effect {
        VfsEffect::GitPush {
            remote: alias,
            ref_name,
            expected,
            new_tip,
            links,
            objects,
        } => {
            let request = PushRequest {
                remote: alias.clone(),
                ref_name: ref_name.clone(),
                expected: expected.as_deref().map(parse).transpose()?,
                new_tip: parse(&new_tip)?,
                objects: objects.iter().map(GitObject::to_raw).collect(),
            };
            push(remote.as_ref(), request)
                .await
                .map_err(|e| e.to_string())?;
            Ok(VfsEffectResult::GitPushed {
                remote: alias,
                ref_name,
                new_tip,
                links,
            })
        }
        VfsEffect::GitFetch {
            remote: alias,
            ref_name,
            base,
            expected_head,
        } => {
            let base_id = base.as_deref().map(parse).transpose()?;
            let fetched = fetch(remote.as_ref(), &alias, &ref_name, base_id)
                .await
                .map_err(|e| e.to_string())?;
            let Some(fetched) = fetched else {
                return Ok(VfsEffectResult::GitFetched {
                    tip: base.unwrap_or_default(),
                    remote: alias,
                    ref_name,
                    expected_head,
                    objects: Vec::new(),
                });
            };
            let mut total = 0usize;
            let mut objects = Vec::with_capacity(fetched.objects.len());
            for raw in fetched.objects {
                total = total.saturating_add(raw.data.len());
                if total > git::MAX_IMPORT_BYTES {
                    return Err(format!(
                        "fetched objects exceed {} bytes",
                        git::MAX_IMPORT_BYTES
                    ));
                }
                objects.extend(GitObject::from_raw(raw));
            }
            Ok(VfsEffectResult::GitFetched {
                remote: alias,
                ref_name,
                tip: fetched.tip.to_hex(),
                expected_head,
                objects,
            })
        }
        VfsEffect::LoadFromDisk { .. } | VfsEffect::FlushToDisk { .. } => {
            Err("not a git effect".to_string())
        }
    }
}
