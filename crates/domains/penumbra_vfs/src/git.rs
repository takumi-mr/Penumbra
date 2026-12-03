//! Git export and import for the VFS history (`feat/git-export`, `feat/git-import`, ADR-0082).
//!
//! Our ids stay SHA-256. A Git id is the SHA-1 of a Git-formatted object, so exporting converts
//! our trees and commits into Git objects and records the mapping (`GitLinks`). Importing does
//! the reverse and keeps the remote's own commit id and author lines (`CommitOrigin::Imported`).
//!
//! Everything here is a pure function of the state and of bytes. The network exchange happens in
//! an `Effect` executor, never here.
//!
//! What Git has and the VFS does not: file modes (everything is written as `100644`, and an
//! executable bit is dropped on import), symbolic links and submodules (skipped on import and
//! reported), and empty directories (the VFS has none).

use crate::history::{Commit, CommitId};
use crate::tree::{self, TreeEntry as VfsEntry, TreeNode};
use crate::{Blob, VfsState, blob_hash, empty_tree_hash, normalize_path};
use penumbra_core::core_types::HlcTimestamp;
use penumbra_core::history::{CommitMeta, CommitOrigin, Provenance};
use penumbra_git::object::{
    CommitData, ObjectId, ObjectKind, RawObject, Signature, TreeEntry as GitEntry, encode_tree,
    mode, parse_tree,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

/// The most bytes of Git objects one fetch may bring into the state (they travel in the effect
/// result, which is logged and replicated).
pub const MAX_IMPORT_BYTES: usize = 64 << 20;

/// The mapping between our ids and Git ids, and what each remote last had.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitLinks {
    /// Our commit id (SHA-256 hex) to its Git commit id (SHA-1 hex). Trees and blobs need no
    /// table: their Git ids follow from their content.
    pub commits: imbl::OrdMap<String, String>,
    /// `"<remote alias> <ref>"` to the Git commit id the remote ref pointed to when we last
    /// pushed to it or fetched from it.
    pub remotes: imbl::OrdMap<String, String>,
}

impl GitLinks {
    /// The key under which a remote ref's last known tip is stored.
    #[must_use]
    pub fn remote_key(remote: &str, ref_name: &str) -> String {
        format!("{remote} {ref_name}")
    }

    /// The last known tip of `ref_name` on `remote`.
    #[must_use]
    pub fn remote_tip(&self, remote: &str, ref_name: &str) -> Option<&String> {
        self.remotes.get(&Self::remote_key(remote, ref_name))
    }
}

/// The kind of a Git object carried in an effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitObjectKind {
    Commit,
    Tree,
    Blob,
}

/// A Git object carried in an effect or an effect result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitObject {
    pub kind: GitObjectKind,
    pub data: Vec<u8>,
}

impl GitObject {
    /// Converts from a [`RawObject`]. Tags are not used by this history and are dropped.
    #[must_use]
    pub fn from_raw(raw: RawObject) -> Option<Self> {
        let kind = match raw.kind {
            ObjectKind::Commit => GitObjectKind::Commit,
            ObjectKind::Tree => GitObjectKind::Tree,
            ObjectKind::Blob => GitObjectKind::Blob,
            ObjectKind::Tag => return None,
        };
        Some(Self {
            kind,
            data: raw.data,
        })
    }

    /// Converts to a [`RawObject`].
    #[must_use]
    pub fn to_raw(&self) -> RawObject {
        let kind = match self.kind {
            GitObjectKind::Commit => ObjectKind::Commit,
            GitObjectKind::Tree => ObjectKind::Tree,
            GitObjectKind::Blob => ObjectKind::Blob,
        };
        RawObject::new(kind, self.data.clone())
    }
}

/// What a push will send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushPlan {
    /// The Git commit id the remote ref must have now (`None` = it must not exist).
    pub expected: Option<String>,
    /// The Git commit id the remote ref will point to.
    pub new_tip: String,
    /// `(our commit id, Git commit id)` for every commit this push records.
    pub links: Vec<(String, String)>,
    /// The objects the remote lacks.
    pub objects: Vec<GitObject>,
}

/// Converts our trees to Git trees, remembering what it has seen.
struct Exporter<'a> {
    state: &'a VfsState,
    objects: HashMap<ObjectId, RawObject>,
    blob_ids: HashMap<String, ObjectId>,
    tree_ids: HashMap<String, ObjectId>,
}

impl<'a> Exporter<'a> {
    fn new(state: &'a VfsState) -> Self {
        Self {
            state,
            objects: HashMap::new(),
            blob_ids: HashMap::new(),
            tree_ids: HashMap::new(),
        }
    }

    fn blob(&mut self, hash: &str) -> Result<ObjectId, String> {
        if let Some(id) = self.blob_ids.get(hash) {
            return Ok(*id);
        }
        let blob =
            self.state.blobs.get(hash).ok_or_else(|| {
                format!("content {hash} is no longer in memory (compacted history)")
            })?;
        let object = RawObject::new(ObjectKind::Blob, blob.as_bytes().to_vec());
        let id = object.id();
        self.objects.insert(id, object);
        self.blob_ids.insert(hash.to_string(), id);
        Ok(id)
    }

    fn tree(&mut self, hash: &str) -> Result<ObjectId, String> {
        if let Some(id) = self.tree_ids.get(hash) {
            return Ok(*id);
        }
        let node = self
            .state
            .trees
            .get(hash)
            .cloned()
            .ok_or_else(|| format!("tree {hash} is no longer in memory (compacted history)"))?;
        let mut entries = Vec::with_capacity(node.entries.len());
        for (name, entry) in &node.entries {
            let (mode, id) = match entry {
                VfsEntry::Blob { hash } => (mode::FILE, self.blob(hash)?),
                VfsEntry::Tree { hash } => (mode::TREE, self.tree(hash)?),
            };
            entries.push(GitEntry {
                mode,
                name: name.as_bytes().to_vec(),
                id,
            });
        }
        let object = RawObject::new(ObjectKind::Tree, encode_tree(&entries));
        let id = object.id();
        self.objects.insert(id, object);
        self.tree_ids.insert(hash.to_string(), id);
        Ok(id)
    }

    /// Every blob and tree id reachable from the Git tree `root`.
    fn closure(&self, root: ObjectId) -> HashSet<ObjectId> {
        let mut seen = HashSet::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            if let Some(object) = self.objects.get(&id) {
                if object.kind == ObjectKind::Tree {
                    if let Ok(entries) = parse_tree(&object.data) {
                        stack.extend(entries.into_iter().map(|e| e.id));
                    }
                }
            }
        }
        seen
    }
}

/// A name usable in an author line and an e-mail local part.
fn slug(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn signature(label: &str, id: &str, time: i64) -> Signature {
    Signature {
        name: label.to_string(),
        email: format!("{}@penumbra.invalid", slug(id)),
        time,
        zone: "+0000".to_string(),
    }
}

/// Builds the Git commit for one of our commits. Provenance is carried as trailers, which is
/// lossy: Git hosts show only the author and committer (ADR-0059). Secrets are never included;
/// the digests and the capability token id are not secrets.
fn git_commit(
    commit: &Commit,
    tree: ObjectId,
    parents: Vec<ObjectId>,
) -> Result<CommitData, String> {
    if let CommitOrigin::Imported {
        author, committer, ..
    } = &commit.origin
    {
        return Ok(CommitData {
            tree,
            parents,
            author: Signature::parse(author).map_err(|e| e.to_string())?,
            committer: Signature::parse(committer).map_err(|e| e.to_string())?,
            message: commit.message.clone().unwrap_or_default().into_bytes(),
        });
    }
    let time = i64::try_from(commit.hlc.physical_ms / 1000).unwrap_or(0);
    let (author_label, author_id) = match &commit.origin {
        CommitOrigin::Human { user_id } => (format!("human:{user_id}"), user_id.clone()),
        CommitOrigin::Agent { agent_id } => (format!("agent:{agent_id}"), agent_id.clone()),
        CommitOrigin::System | CommitOrigin::Imported { .. } => {
            ("penumbra".to_string(), "system".to_string())
        }
    };
    let author = signature(&author_label, &author_id, time);
    let committer = commit.approver.as_ref().map_or_else(
        || author.clone(),
        |approver| signature(&format!("human:{approver}"), approver, time),
    );

    let subject = commit
        .message
        .as_deref()
        .map(str::trim_end)
        .filter(|m| !m.is_empty())
        .unwrap_or("Update from Penumbra");
    let mut message = format!("{subject}\n\nPenumbra-Commit: {}\n", commit.id);
    let _ = writeln!(message, "Penumbra-Origin: {}", commit.origin.label());
    if let Some(approver) = &commit.approver {
        let _ = writeln!(message, "Penumbra-Approver: {approver}");
    }
    if let Some(token) = &commit.provenance.token_id {
        let _ = writeln!(message, "Penumbra-Token-Id: {token}");
    }
    if let Some(digest) = &commit.provenance.scope_digest {
        let _ = writeln!(message, "Penumbra-Scope-Digest: {}", hex::encode(digest));
    }
    if let Some(digest) = &commit.provenance.approval_signature_digest {
        let _ = writeln!(message, "Penumbra-Approval-Digest: {}", hex::encode(digest));
    }
    Ok(CommitData {
        tree,
        parents,
        author,
        committer,
        message: message.into_bytes(),
    })
}

impl VfsState {
    /// Plans a push of the history head to `ref_name` on `remote`.
    ///
    /// # Errors
    /// If there is no history, nothing new to push, the remote's last known tip is not part of
    /// this history, or old content has been compacted away.
    pub fn plan_git_push(&self, remote: &str, ref_name: &str) -> Result<PushPlan, String> {
        let chain = self.history.ordered_commits();
        if chain.is_empty() {
            return Err("there is no history to push; commit first".to_string());
        }
        let expected = self.git.remote_tip(remote, ref_name).cloned();

        let mut exporter = Exporter::new(self);
        let mut git_ids: HashMap<CommitId, ObjectId> = HashMap::new();
        let mut commit_objects: HashMap<ObjectId, RawObject> = HashMap::new();
        let mut order: Vec<(CommitId, ObjectId)> = Vec::new();
        for commit in &chain {
            let id = if let Some(linked) = self.git.commits.get(commit.id.as_str()) {
                ObjectId::from_hex(linked).map_err(|e| e.to_string())?
            } else {
                let parents = commit
                    .parents
                    .iter()
                    .map(|p| {
                        git_ids.get(p).copied().ok_or_else(|| {
                            format!("parent {p} of {} is not in the history", commit.id)
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let tree = exporter.tree(&commit.root_tree)?;
                let object = git_commit(commit, tree, parents)?.to_object();
                let id = object.id();
                commit_objects.insert(id, object);
                id
            };
            git_ids.insert(commit.id.clone(), id);
            order.push((commit.id.clone(), id));
        }

        let new_tip = order.last().map(|(_, id)| *id).expect("chain is not empty");
        let start = match &expected {
            None => 0,
            Some(tip) => {
                let tip = ObjectId::from_hex(tip).map_err(|e| e.to_string())?;
                if tip == new_tip {
                    return Err(format!("{remote} already has the history head"));
                }
                order
                    .iter()
                    .position(|(_, id)| *id == tip)
                    .map(|i| i + 1)
                    .ok_or_else(|| {
                        format!(
                            "the last known tip of {ref_name} on {remote} is not in this history; fetch and merge first"
                        )
                    })?
            }
        };
        let send = &order[start..];

        // Objects the remote already has: everything in the tree of its current tip.
        let excluded: HashSet<ObjectId> = match start.checked_sub(1) {
            Some(i) => {
                let base = &chain[i];
                exporter
                    .tree(&base.root_tree)
                    .map(|root| exporter.closure(root))
                    .unwrap_or_default()
            }
            None => HashSet::new(),
        };

        let mut objects = Vec::new();
        let mut queued: HashSet<ObjectId> = HashSet::new();
        let mut links = Vec::new();
        for (our_id, git_id) in send {
            let commit = self
                .history
                .get(our_id)
                .ok_or_else(|| format!("commit {our_id} vanished"))?;
            let tree = exporter.tree(&commit.root_tree)?;
            for id in exporter.closure(tree) {
                if !excluded.contains(&id) && queued.insert(id) {
                    if let Some(object) = exporter.objects.get(&id) {
                        objects.push(object.clone());
                    }
                }
            }
            let object = if let Some(object) = commit_objects.remove(git_id) {
                object
            } else {
                // An imported commit sent to a remote it did not come from: rebuild it and
                // require the very same id, or the history would not be the original.
                let parents = commit.parents.iter().map(|p| git_ids[p]).collect();
                let object = git_commit(commit, tree, parents)?.to_object();
                if object.id() != *git_id {
                    return Err(format!(
                        "cannot re-export imported commit {git_id}: it cannot be rebuilt byte for byte"
                    ));
                }
                object
            };
            objects.push(object);
            links.push((our_id.as_str().to_string(), git_id.to_hex()));
        }
        // Git wants the commits last in the pack only by convention; order is otherwise free.
        let objects = objects
            .into_iter()
            .filter_map(GitObject::from_raw)
            .collect();
        Ok(PushPlan {
            expected,
            new_tip: new_tip.to_hex(),
            links,
            objects,
        })
    }

    /// Records a completed push: the mapping and the remote's new tip.
    #[must_use]
    pub fn record_git_push(
        &self,
        remote: &str,
        ref_name: &str,
        new_tip: &str,
        links: &[(String, String)],
    ) -> Self {
        let mut next = self.clone();
        for (ours, git) in links {
            next.git.commits.insert(ours.clone(), git.clone());
        }
        next.git
            .remotes
            .insert(GitLinks::remote_key(remote, ref_name), new_tip.to_string());
        next
    }

    /// The Git id of the history head, if it has one.
    #[must_use]
    pub fn head_git_id(&self) -> Option<&String> {
        self.history
            .head
            .as_ref()
            .and_then(|head| self.git.commits.get(head.as_str()))
    }

    /// Checks that a fetch of `ref_name` from `remote` can only fast-forward this history.
    ///
    /// # Errors
    /// If there are uncommitted changes, or local history the remote does not have.
    pub fn check_git_fetch(&self, remote: &str, ref_name: &str) -> Result<(), String> {
        if self.has_uncommitted_changes() {
            return Err("commit or discard the uncommitted changes before fetching".to_string());
        }
        let known = self.git.remote_tip(remote, ref_name);
        match (&self.history.head, known) {
            (None, _) => Ok(()),
            (Some(_), None) => Err(format!(
                "this VFS already has history that {remote} has never seen; fetching would not be a fast-forward"
            )),
            (Some(_), Some(tip)) if self.head_git_id() == Some(tip) => Ok(()),
            (Some(_), Some(_)) => Err(format!(
                "the VFS has commits that are not on {remote}; push them or restore before fetching"
            )),
        }
    }

    /// Applies a fetch: imports the commits that are new and moves Main to the remote tip.
    ///
    /// # Errors
    /// If the state changed since the fetch was planned, the pack is incomplete, or a file
    /// breaks the VFS's limits in a way that cannot be skipped.
    pub fn apply_git_fetch(
        &self,
        remote: &str,
        ref_name: &str,
        tip: &str,
        expected_head: Option<&str>,
        objects: &[GitObject],
    ) -> Result<(Self, ImportReport), String> {
        if self.history.head.as_ref().map(CommitId::as_str) != expected_head {
            return Err("the history changed while the fetch was running".to_string());
        }
        if self.has_uncommitted_changes() {
            return Err("the working tree changed while the fetch was running".to_string());
        }
        let tip_id = ObjectId::from_hex(tip).map_err(|e| e.to_string())?;
        let mut importer = Importer::new(self, objects);
        let new_commits = importer.commits_to_import(tip_id)?;
        let mut next = self.clone();
        let mut report = ImportReport::default();
        let mut last_tree = importer.head_root_tree_hash.clone();
        for (git_id, data) in new_commits {
            let tree_hash = importer.import_tree(&mut next, data.tree, "", &mut report)?;
            let parents = data
                .parents
                .iter()
                .map(|p| {
                    importer
                        .commit_ids
                        .get(p)
                        .cloned()
                        .ok_or_else(|| format!("parent {p} is not known"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let meta = CommitMeta {
                hlc: HlcTimestamp {
                    physical_ms: u64::try_from(data.committer.time)
                        .unwrap_or(0)
                        .saturating_mul(1000),
                    logical: 0,
                    node_id: 0,
                },
                origin: CommitOrigin::Imported {
                    source: remote.to_string(),
                    git_id: git_id.to_hex(),
                    author: data.author.to_line(),
                    committer: data.committer.to_line(),
                },
                approver: None,
                provenance: Provenance::default(),
                message: Some(String::from_utf8_lossy(&data.message).into_owned()),
            };
            let commit = Commit::new(parents, tree_hash.clone(), &meta);
            importer.commit_ids.insert(git_id, commit.id.clone());
            next.git
                .commits
                .insert(commit.id.as_str().to_string(), git_id.to_hex());
            next.history = next.history.seal(commit);
            last_tree = tree_hash;
            report.imported_commits += 1;
        }
        next.root_tree = last_tree;
        next.files = tree::list_files(&next.trees, &next.root_tree);
        if next.files.len() > crate::MAX_LOAD_FILES {
            return Err(format!(
                "the fetched tree has {} files; the limit is {}",
                next.files.len(),
                crate::MAX_LOAD_FILES
            ));
        }
        next.git
            .remotes
            .insert(GitLinks::remote_key(remote, ref_name), tip.to_string());
        Ok((next, report))
    }
}

/// What an import skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub imported_commits: usize,
    /// Paths dropped because the VFS cannot hold them (symlinks, submodules, oversized files,
    /// names that are not valid paths).
    pub skipped: Vec<String>,
}

/// Converts fetched Git objects into VFS trees, blobs and commits.
struct Importer {
    objects: HashMap<ObjectId, RawObject>,
    /// Git blob id to our blob hash, for blobs the pack did not need to resend.
    known_blobs: HashMap<ObjectId, String>,
    /// Git tree id to our tree hash, for the same reason.
    known_trees: HashMap<ObjectId, String>,
    commit_ids: HashMap<ObjectId, CommitId>,
    head_root_tree_hash: String,
    memo: HashMap<(ObjectId, String), String>,
}

impl Importer {
    fn new(state: &VfsState, objects: &[GitObject]) -> Self {
        let objects: HashMap<ObjectId, RawObject> = objects
            .iter()
            .map(|o| {
                let raw = o.to_raw();
                (raw.id(), raw)
            })
            .collect();
        let mut known_blobs = HashMap::new();
        let mut known_trees = HashMap::new();
        let mut exporter = Exporter::new(state);
        let head_root = state
            .history
            .head_commit()
            .map_or_else(empty_tree_hash, |c| c.root_tree.clone());
        if exporter.tree(&head_root).is_ok() {
            known_blobs = exporter
                .blob_ids
                .iter()
                .map(|(h, id)| (*id, h.clone()))
                .collect();
            known_trees = exporter
                .tree_ids
                .iter()
                .map(|(h, id)| (*id, h.clone()))
                .collect();
        }
        let commit_ids = state
            .git
            .commits
            .iter()
            .filter_map(|(ours, git)| {
                Some((
                    ObjectId::from_hex(git).ok()?,
                    CommitId::from_hex(ours).ok()?,
                ))
            })
            .collect();
        Self {
            objects,
            known_blobs,
            known_trees,
            commit_ids,
            head_root_tree_hash: head_root,
            memo: HashMap::new(),
        }
    }

    /// The commits from `tip` back to history we already have, oldest first.
    fn commits_to_import(&self, tip: ObjectId) -> Result<Vec<(ObjectId, CommitData)>, String> {
        let mut ordered = Vec::new();
        let mut visited = HashSet::new();
        // Iterative post-order walk: parents before children.
        let mut stack = vec![(tip, false)];
        while let Some((id, expanded)) = stack.pop() {
            if self.commit_ids.contains_key(&id) {
                continue;
            }
            if expanded {
                let object = &self.objects[&id];
                ordered.push((
                    id,
                    CommitData::parse(&object.data).map_err(|e| e.to_string())?,
                ));
                continue;
            }
            if !visited.insert(id) {
                continue;
            }
            let object = self
                .objects
                .get(&id)
                .filter(|o| o.kind == ObjectKind::Commit)
                .ok_or_else(|| format!("commit {id} is missing from the fetched pack"))?;
            let data = CommitData::parse(&object.data).map_err(|e| e.to_string())?;
            stack.push((id, true));
            for parent in data.parents.iter().rev() {
                stack.push((*parent, false));
            }
        }
        Ok(ordered)
    }

    fn import_tree(
        &mut self,
        next: &mut VfsState,
        id: ObjectId,
        prefix: &str,
        report: &mut ImportReport,
    ) -> Result<String, String> {
        let key = (id, prefix.to_string());
        if let Some(hash) = self.memo.get(&key) {
            return Ok(hash.clone());
        }
        let existing = self
            .known_trees
            .get(&id)
            .filter(|hash| next.trees.contains_key(*hash))
            .cloned();
        let hash = if let Some(hash) = existing {
            hash
        } else {
            let object = self
                .objects
                .get(&id)
                .filter(|o| o.kind == ObjectKind::Tree)
                .ok_or_else(|| format!("tree {id} is missing from the fetched pack"))?
                .clone();
            let mut entries = imbl::OrdMap::new();
            for entry in parse_tree(&object.data).map_err(|e| e.to_string())? {
                let Ok(name) = String::from_utf8(entry.name.clone()) else {
                    report
                        .skipped
                        .push(format!("{prefix}{}", String::from_utf8_lossy(&entry.name)));
                    continue;
                };
                let path = format!("{prefix}{name}");
                if name.eq_ignore_ascii_case(".git") || normalize_path(&path).is_err() {
                    report.skipped.push(path);
                    continue;
                }
                match entry.mode {
                    mode::TREE => {
                        let child =
                            self.import_tree(next, entry.id, &format!("{path}/"), report)?;
                        if child != empty_tree_hash() {
                            entries.insert(name, VfsEntry::Tree { hash: child });
                        }
                    }
                    mode::FILE | mode::EXECUTABLE => match self.import_blob(next, entry.id)? {
                        Some(blob) => {
                            entries.insert(name, VfsEntry::Blob { hash: blob });
                        }
                        None => report.skipped.push(path),
                    },
                    _ => report.skipped.push(path),
                }
            }
            let node = Arc::new(TreeNode { entries });
            let hash = node.hash();
            next.trees.entry(hash.clone()).or_insert(node);
            hash
        };
        self.memo.insert(key, hash.clone());
        Ok(hash)
    }

    /// Returns our hash for the blob, or `None` if it is too large to hold.
    fn import_blob(&mut self, next: &mut VfsState, id: ObjectId) -> Result<Option<String>, String> {
        if let Some(hash) = self.known_blobs.get(&id) {
            if next.blobs.contains_key(hash) {
                return Ok(Some(hash.clone()));
            }
        }
        let object = self
            .objects
            .get(&id)
            .filter(|o| o.kind == ObjectKind::Blob)
            .ok_or_else(|| format!("blob {id} is missing from the fetched pack"))?;
        if object.data.len() as u64 > crate::MAX_FILE_BYTES {
            return Ok(None);
        }
        let hash = blob_hash(&object.data);
        next.blobs
            .entry(hash.clone())
            .or_insert_with(|| Blob::new(&object.data));
        Ok(Some(hash))
    }
}
