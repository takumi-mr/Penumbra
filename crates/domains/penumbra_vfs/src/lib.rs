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
pub mod merge;

use penumbra_capability::SideEffectLevel;
use penumbra_capability::storage::TreeStorage;
use penumbra_core::core_types::{
    ActionMeta, DiffEntry, DiffKind, McpToolSpec, StateDiff, StateDomain, TransitionOutput,
    ViewNodeIr,
};
use penumbra_core::replication::{BulkEntry, ReplicaBulk};
use penumbra_store::EffectExecutor;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub use ast_merge::{AstLanguage, AstMerger, merge_ast};
pub use merge::{LineMerger, MergeConflict, SemanticMerger, merger_for, three_way_merge};
pub use penumbra_capability::storage::{
    LoadedTree, MAX_FILE_BYTES, MAX_LOAD_FILES, MAX_PATH_BYTES, MAX_PATH_DEPTH, normalize_path,
};

/// ファイル内容の SHA-256（16進）。
pub fn content_hash(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}

/// 参照カウントで共有される不変テキスト（`imbl` ノード複製時に内容をコピーしない）。
#[derive(Clone, PartialEq, Eq)]
pub struct Text(Arc<str>);

impl Text {
    pub fn new(s: &str) -> Self {
        Self(Arc::from(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Text")
            .field("bytes", &self.0.len())
            .finish()
    }
}

impl Serialize for Text {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

/// VFS の不変状態。
///
/// `blobs` はシリアライズしないため、複製のスナップショットでは `ReplicaBulk` で別に運ぶ（ADR-0051）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsState {
    /// マウント済みのホストディレクトリ（絶対パス）。
    pub mount_root: Option<String>,
    /// パス → 内容ハッシュ。
    pub files: imbl::OrdMap<String, String>,
    /// 最後にディスクと同期した時点のパス → 内容ハッシュ。
    pub persisted: imbl::OrdMap<String, String>,
    /// 内容ハッシュ → 内容（Content-Addressed）。3方向マージの共通祖先の参照にも使う。
    /// MCP スナップショットへ全文を載せないためシリアライズしない（内容は `vfs.read_file` で取得）。
    #[serde(skip)]
    pub blobs: imbl::OrdMap<String, Text>,
}

impl VfsState {
    /// パスの現在の内容。
    pub fn content(&self, path: &str) -> Option<&str> {
        self.files
            .get(path)
            .and_then(|h| self.blobs.get(h))
            .map(Text::as_str)
    }

    fn with_content(&self, path: &str, content: &str) -> Self {
        let mut next = self.clone();
        let hash = content_hash(content);
        next.blobs
            .entry(hash.clone())
            .or_insert_with(|| Text::new(content));
        next.files.insert(path.to_string(), hash);
        next
    }

    /// `files` にも `persisted` にも参照されていない孤立 blob を `blobs` から除去する（純粋関数）。
    ///
    /// `imbl::OrdMap` は構造共有しているため、GC 後も生きているエントリのメモリは再利用される。
    /// 参照される可能性のあるハッシュ集合は `files.values()` と `persisted.values()` の和集合とする。
    pub fn gc_blobs(&self) -> Self {
        let reachable: std::collections::HashSet<&String> =
            self.files.values().chain(self.persisted.values()).collect();
        let mut next = self.clone();
        next.blobs = next
            .blobs
            .into_iter()
            .filter(|(hash, _)| reachable.contains(hash))
            .collect();
        next
    }

    /// GC で解放される blob の（個数, 合計バイト数）を返す（非破壊的プレビュー）。
    pub fn unreachable_blobs(&self) -> (usize, usize) {
        let reachable: std::collections::HashSet<&String> =
            self.files.values().chain(self.persisted.values()).collect();
        self.blobs
            .iter()
            .filter(|(hash, _)| !reachable.contains(hash))
            .fold((0usize, 0usize), |(count, bytes), (_, text)| {
                (count + 1, bytes + text.as_str().len())
            })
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
    DeleteFile {
        path: String,
        base_hash: String,
    },
    Mount {
        root: String,
    },
    CommitToDisk {},
    /// 到達不能 blob をメモリから除去する。
    GcBlobs {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VfsEffect {
    LoadFromDisk {
        root: String,
    },
    FlushToDisk {
        root: String,
        writes: Vec<(String, String)>,
        deletes: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VfsEffectResult {
    Loaded {
        root: String,
        files: Vec<(String, String)>,
        skipped: Vec<String>,
    },
    /// `written` はパスと書き出した内容のハッシュ。
    Flushed {
        written: Vec<(String, String)>,
        deleted: Vec<String>,
    },
}

/// VFS ドメイン。
#[derive(Debug)]
pub struct VfsDomain;

os_ui_macros::define_dual_actions! {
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
            description: "Create or update a file in the agent's ShadowBranch (Reversible). Concurrent human edits are three-way merged on rebase.",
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
    }
}

/// `WriteFile` の最終内容を決定する（guard と transition で共用する純粋関数）。
fn resolve_write(
    state: &VfsState,
    path: &str,
    content: &str,
    base_hash: Option<&str>,
) -> Result<String, String> {
    let path = normalize_path(path)?;
    if content.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("'{path}' exceeds {MAX_FILE_BYTES} bytes"));
    }
    match (state.files.get(&path), base_hash) {
        (None, None) => Ok(content.to_string()),
        (Some(_), None) => Err(format!(
            "'{path}' already exists; pass base_hash from vfs.read_file to edit it"
        )),
        (None, Some(_)) => Err(format!("'{path}' no longer exists")),
        (Some(current), Some(base)) if current == base => Ok(content.to_string()),
        (Some(current), Some(base)) => {
            let ancestor = state
                .blobs
                .get(base)
                .ok_or_else(|| format!("unknown base_hash for '{path}'"))?;
            let ours = state
                .blobs
                .get(current)
                .ok_or_else(|| format!("missing content for '{path}'"))?;
            three_way_merge(&path, ancestor.as_str(), ours.as_str(), content).map_err(|c| {
                format!(
                    "{} merge conflict in '{path}': concurrent edits overlap",
                    c.merger
                )
            })
        }
    }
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

fn pending_disk_changes(state: &VfsState) -> (Vec<(String, String)>, Vec<String>) {
    let writes = state
        .files
        .iter()
        .filter(|(p, h)| state.persisted.get(*p) != Some(*h))
        .filter_map(|(p, _)| state.content(p).map(|c| (p.clone(), c.to_string())))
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
    let bytes = state.blobs.get(hash).map_or(0, |t| t.as_str().len());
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

/// スナップショットに blob の内容を添え、レプリカで内容ハッシュを検証して戻す（ADR-0051）。
impl ReplicaBulk for VfsDomain {
    fn bulk_entries(state: &VfsState) -> Vec<BulkEntry> {
        state
            .blobs
            .iter()
            .map(|(hash, text)| BulkEntry {
                key: hash.clone(),
                data: text.as_str().as_bytes().to_vec(),
            })
            .collect()
    }

    fn restore_bulk(mut state: VfsState, entries: Vec<BulkEntry>) -> Result<VfsState, String> {
        let mut blobs = imbl::OrdMap::new();
        for entry in entries {
            let content = String::from_utf8(entry.data)
                .map_err(|_| format!("blob {} is not UTF-8", entry.key))?;
            let hash = content_hash(&content);
            if hash != entry.key {
                return Err(format!(
                    "blob {} does not match its content hash {hash}",
                    entry.key
                ));
            }
            blobs.insert(hash, Text::new(&content));
        }
        if let Some(missing) = state
            .files
            .values()
            .chain(state.persisted.values())
            .find(|hash| !blobs.contains_key(*hash))
        {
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

    fn domain_name() -> &'static str {
        "vfs"
    }

    fn initial_state() -> Self::State {
        VfsState {
            mount_root: None,
            files: imbl::OrdMap::new(),
            persisted: imbl::OrdMap::new(),
            blobs: imbl::OrdMap::new(),
        }
    }

    fn compute(state: &Self::State) -> Self::Computed {
        let (writes, deletes) = pending_disk_changes(state);
        let total_bytes = state
            .files
            .values()
            .filter_map(|h| state.blobs.get(h))
            .map(|t| t.as_str().len())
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
            } => resolve_write(state, path, content, base_hash.as_deref()).map(|_| ()),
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
            VfsAction::ListFiles { .. } | VfsAction::CommitToDisk {} | VfsAction::GcBlobs {} => {
                Ok(())
            }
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
                        let bytes = state.blobs.get(h).map_or(0, |t| t.as_str().len());
                        json!({ "path": p, "hash": h, "bytes": bytes })
                    })
                    .collect();
                unchanged(Some(json!({ "files": files })))
            }
            VfsAction::ReadFile { path } => {
                let result = normalize_path(path).ok().and_then(|p| {
                    let hash = state.files.get(&p)?;
                    Some(json!({ "path": p, "hash": hash, "content": state.content(&p)? }))
                });
                unchanged(result)
            }
            VfsAction::WriteFile {
                path,
                content,
                base_hash,
            } => match (
                normalize_path(path),
                resolve_write(state, path, content, base_hash.as_deref()),
            ) {
                (Ok(path), Ok(final_content)) => TransitionOutput {
                    new_state: state.with_content(&path, &final_content),
                    pending_effect: None,
                    read_result: None,
                },
                _ => unchanged(None),
            },
            VfsAction::DeleteFile { path, base_hash } => match check_delete(state, path, base_hash)
            {
                Ok(path) => {
                    let mut next = state.clone();
                    next.files.remove(&path);
                    TransitionOutput {
                        new_state: next,
                        pending_effect: None,
                        read_result: None,
                    }
                }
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
        }
    }

    fn apply_effect_result(state: &Self::State, result: Self::EffectResult) -> Self::State {
        let mut next = state.clone();
        match result {
            VfsEffectResult::Loaded { root, files, .. } => {
                next.mount_root = Some(root);
                next.files = imbl::OrdMap::new();
                for (path, content) in &files {
                    next = next.with_content(path, content);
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
                    "delete_file",
                    "mount",
                    "commit_to_disk",
                    "gc_blobs",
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

        let mut leaves = Vec::with_capacity(2 + state.files.len() + state.persisted.len());
        match &state.mount_root {
            Some(root) => leaves.push(MerkleLeaf::from_bytes("vfs:mount_root", root.as_bytes())),
            None => leaves.push(MerkleLeaf::new("vfs:mount_root", [0; 32])),
        }
        for (path, hash) in &state.files {
            // パス → 実内容（blob）を指す葉。blob が欠けている場合も内容ハッシュが変わる
            let content = state.blobs.get(hash).map(Text::as_str).unwrap_or_default();
            let value = Sha256::digest(format!("{path}\0{content}").as_bytes());
            leaves.push(MerkleLeaf::new(format!("vfs:file:{path}"), value.into()));
        }
        for (path, hash) in &state.persisted {
            let value = Sha256::digest(format!("{path}\0{hash}").as_bytes());
            leaves.push(MerkleLeaf::new(
                format!("vfs:persisted:{path}"),
                value.into(),
            ));
        }
        for (hash, text) in &state.blobs {
            leaves.push(MerkleLeaf::from_bytes(
                format!("vfs:blob:{hash}"),
                text.as_str().as_bytes(),
            ));
        }
        leaves
    }
}

/// VFS の Effect 実行コンテキスト（ADR-0049）。
///
/// ディスクへの読み書きは、ここで許可されたストレージを通じてだけ行う。
/// 既定値はストレージを持たず、`Mount` / `CommitToDisk` の Effect は失敗する。
#[derive(Debug, Default, Clone)]
pub struct VfsContext {
    storage: Option<Arc<dyn TreeStorage>>,
}

impl VfsContext {
    /// `storage` を通じたディスク I/O を許可するコンテキスト。
    #[must_use]
    pub fn with_storage(storage: Arc<dyn TreeStorage>) -> Self {
        Self {
            storage: Some(storage),
        }
    }

    /// 許可されたストレージ（なければ `None`）。
    #[must_use]
    pub fn storage(&self) -> Option<&Arc<dyn TreeStorage>> {
        self.storage.as_ref()
    }
}

/// ストレージ Capability が渡されていないときのエラーメッセージ。
pub const NO_STORAGE_GRANTED: &str = "no storage capability granted to the VFS";

impl EffectExecutor for VfsDomain {
    type Context = VfsContext;

    fn execute_effect(
        ctx: Arc<VfsContext>,
        effect: Self::Effect,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Self::EffectResult, String>> + Send>> {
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
                            .map(|(p, c)| (p.clone(), content_hash(c)))
                            .collect(),
                        deleted: deletes,
                    })
                }
            })
            .await
            .map_err(|e| format!("vfs disk worker failed: {e}"))?
        })
    }
}
