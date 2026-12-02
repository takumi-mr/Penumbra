//! Content-addressed Merkle directory tree for the VFS (ADR-0059 §1).
//!
//! Directories are immutable [`TreeNode`]s keyed by entry name and hashed deterministically with
//! SHA-256 over their sorted entries. Editing a file only rebuilds the ancestor chain along that
//! path; unchanged sibling subtrees keep the same hash and share the exact same `Arc<TreeNode>`.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::Arc;

/// Domain separation prefix for canonical SHA-256 tree hashing.
const TREE_HASH_PREFIX: &[u8] = b"penumbra-tree-v1\0";

/// One entry inside a [`TreeNode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TreeEntry {
    /// A file leaf referencing a content-addressed blob by its SHA-256 hex digest.
    Blob { hash: String },
    /// A subdirectory referencing another [`TreeNode`] by its SHA-256 hex digest.
    Tree { hash: String },
}

impl TreeEntry {
    /// Returns the SHA-256 hex digest of the referenced blob or subtree.
    #[must_use]
    pub fn hash(&self) -> &str {
        match self {
            Self::Blob { hash } | Self::Tree { hash } => hash,
        }
    }
}

/// An immutable Merkle directory node keyed by entry name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeNode {
    pub entries: imbl::OrdMap<String, TreeEntry>,
}

impl TreeNode {
    /// Creates an empty directory node.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            entries: imbl::OrdMap::new(),
        }
    }

    /// Computes the canonical SHA-256 hex digest of this directory node.
    #[must_use]
    pub fn hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(TREE_HASH_PREFIX);
        for (name, entry) in &self.entries {
            let tag = match entry {
                TreeEntry::Blob { .. } => b"B",
                TreeEntry::Tree { .. } => b"T",
            };
            hasher.update(tag);
            hasher.update(u32::try_from(name.len()).unwrap_or(u32::MAX).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update(b"\0");
            hasher.update(entry.hash().as_bytes());
            hasher.update(b"\n");
        }
        hex::encode(hasher.finalize())
    }
}

/// Canonical SHA-256 hash of an empty directory tree.
#[must_use]
pub fn empty_tree_hash() -> String {
    TreeNode::empty().hash()
}

/// Ensures `trees` contains the empty root node and returns `(empty_hash, trees)`.
#[must_use]
pub fn initial_trees() -> (String, imbl::OrdMap<String, Arc<TreeNode>>) {
    let empty = Arc::new(TreeNode::empty());
    let hash = empty.hash();
    let mut trees = imbl::OrdMap::new();
    trees.insert(hash.clone(), empty);
    (hash, trees)
}

/// Checks whether writing a file at `path` conflicts with an existing file/directory layout
/// (for example, writing `a/b` when `a` is already a file, or writing `a` when `a` is a directory).
pub fn check_path_conflict(
    trees: &imbl::OrdMap<String, Arc<TreeNode>>,
    root_hash: &str,
    path: &str,
) -> Result<(), String> {
    let segments: Vec<&str> = path.split('/').collect();
    let mut current_hash = root_hash;
    for (i, seg) in segments.iter().enumerate() {
        let Some(node) = trees.get(current_hash) else {
            return Ok(());
        };
        let is_last = i + 1 == segments.len();
        match node.entries.get(*seg) {
            Some(TreeEntry::Blob { .. }) if !is_last => {
                let prefix = segments[..=i].join("/");
                return Err(format!(
                    "cannot create '{path}': '{prefix}' is already a file"
                ));
            }
            Some(TreeEntry::Tree { .. }) if is_last => {
                return Err(format!("cannot write '{path}': '{path}' is a directory"));
            }
            Some(TreeEntry::Tree { hash }) => {
                current_hash = hash;
            }
            None | Some(TreeEntry::Blob { .. }) => return Ok(()),
        }
    }
    Ok(())
}

/// Inserts or updates a file leaf at `path` in the Merkle tree, returning the new root tree hash.
///
/// Only nodes along `path` are rebuilt; untouched sibling subtrees keep their hash and `Arc`.
pub fn insert_path(
    trees: &mut imbl::OrdMap<String, Arc<TreeNode>>,
    root_hash: &str,
    path: &str,
    blob_hash: String,
) -> Result<String, String> {
    check_path_conflict(trees, root_hash, path)?;
    let segments: Vec<&str> = path.split('/').collect();
    Ok(insert_segments(
        trees,
        Some(root_hash),
        &segments,
        blob_hash,
    ))
}

fn insert_segments(
    trees: &mut imbl::OrdMap<String, Arc<TreeNode>>,
    node_hash: Option<&str>,
    segments: &[&str],
    blob_hash: String,
) -> String {
    let mut entries = node_hash
        .and_then(|h| trees.get(h))
        .map_or_else(imbl::OrdMap::new, |n| n.entries.clone());

    if let [leaf] = segments {
        entries.insert((*leaf).to_string(), TreeEntry::Blob { hash: blob_hash });
    } else {
        let (dir, rest) = (segments[0], &segments[1..]);
        let child_hash = match entries.get(dir) {
            Some(TreeEntry::Tree { hash }) => Some(hash.as_str()),
            _ => None,
        };
        let new_child_hash = insert_segments(trees, child_hash, rest, blob_hash);
        entries.insert(
            dir.to_string(),
            TreeEntry::Tree {
                hash: new_child_hash,
            },
        );
    }

    let node = Arc::new(TreeNode { entries });
    let hash = node.hash();
    trees.entry(hash.clone()).or_insert(node);
    hash
}

/// Removes a file leaf at `path` and prunes empty ancestor directories, returning the new root hash.
pub fn remove_path(
    trees: &mut imbl::OrdMap<String, Arc<TreeNode>>,
    root_hash: &str,
    path: &str,
) -> String {
    let segments: Vec<&str> = path.split('/').collect();
    if let Some(new_root) = remove_segments(trees, root_hash, &segments) {
        new_root
    } else {
        let empty = Arc::new(TreeNode::empty());
        let hash = empty.hash();
        trees.entry(hash.clone()).or_insert(empty);
        hash
    }
}

fn remove_segments(
    trees: &mut imbl::OrdMap<String, Arc<TreeNode>>,
    node_hash: &str,
    segments: &[&str],
) -> Option<String> {
    let existing = trees.get(node_hash)?;
    let mut entries = existing.entries.clone();

    if let [leaf] = segments {
        entries.remove(*leaf);
    } else {
        let (dir, rest) = (segments[0], &segments[1..]);
        let Some(TreeEntry::Tree { hash: child_hash }) = entries.get(dir) else {
            return Some(node_hash.to_string());
        };
        let child_hash = child_hash.clone();
        match remove_segments(trees, &child_hash, rest) {
            Some(new_child) => {
                entries.insert(dir.to_string(), TreeEntry::Tree { hash: new_child });
            }
            None => {
                entries.remove(dir);
            }
        }
    }

    if entries.is_empty() {
        return None;
    }
    let node = Arc::new(TreeNode { entries });
    let hash = node.hash();
    trees.entry(hash.clone()).or_insert(node);
    Some(hash)
}

/// Looks up the [`TreeEntry`] at `path` (or the root `TreeEntry::Tree` when `path` is empty).
#[must_use]
pub fn lookup_entry(
    trees: &imbl::OrdMap<String, Arc<TreeNode>>,
    root_hash: &str,
    path: &str,
) -> Option<TreeEntry> {
    if path.is_empty() {
        return trees.contains_key(root_hash).then(|| TreeEntry::Tree {
            hash: root_hash.to_string(),
        });
    }
    let segments: Vec<&str> = path.split('/').collect();
    let mut current_hash = root_hash;
    for (i, seg) in segments.iter().enumerate() {
        let node = trees.get(current_hash)?;
        let entry = node.entries.get(*seg)?;
        if i + 1 == segments.len() {
            return Some(entry.clone());
        }
        match entry {
            TreeEntry::Tree { hash } => current_hash = hash,
            TreeEntry::Blob { .. } => return None,
        }
    }
    None
}

/// Rebuilds a Merkle tree from a flat `path -> blob_hash` map.
pub fn rebuild_from_files(
    files: &imbl::OrdMap<String, String>,
) -> Result<(String, imbl::OrdMap<String, Arc<TreeNode>>), String> {
    let (mut root, mut trees) = initial_trees();
    for (path, hash) in files {
        root = insert_path(&mut trees, &root, path, hash.clone())?;
    }
    let kept = reachable_trees(&trees, &root);
    Ok((root, kept))
}

/// Walks the tree rooted at `root_hash` and returns a flat `path -> blob_hash` map.
///
/// Used to restore the working `files` index from a historical commit's `root_tree` (ADR-0081).
/// Missing tree nodes are simply skipped, so the caller can detect and reject incomplete history.
#[must_use]
pub fn list_files(
    trees: &imbl::OrdMap<String, Arc<TreeNode>>,
    root_hash: &str,
) -> imbl::OrdMap<String, String> {
    fn walk(
        trees: &imbl::OrdMap<String, Arc<TreeNode>>,
        node_hash: &str,
        prefix: &str,
        out: &mut imbl::OrdMap<String, String>,
    ) {
        let Some(node) = trees.get(node_hash) else {
            return;
        };
        for (name, entry) in &node.entries {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            match entry {
                TreeEntry::Blob { hash } => {
                    out.insert(path, hash.clone());
                }
                TreeEntry::Tree { hash } => walk(trees, hash, &path, out),
            }
        }
    }
    let mut out = imbl::OrdMap::new();
    walk(trees, root_hash, "", &mut out);
    out
}

/// Collects every blob hash referenced by the tree rooted at `root_hash`.
#[must_use]
pub fn blob_hashes_in_tree(
    trees: &imbl::OrdMap<String, Arc<TreeNode>>,
    root_hash: &str,
) -> HashSet<String> {
    let mut hashes = HashSet::new();
    let mut stack = vec![root_hash.to_string()];
    let mut visited = HashSet::new();
    while let Some(hash) = stack.pop() {
        if !visited.insert(hash.clone()) {
            continue;
        }
        if let Some(node) = trees.get(&hash) {
            for entry in node.entries.values() {
                match entry {
                    TreeEntry::Blob { hash } => {
                        hashes.insert(hash.clone());
                    }
                    TreeEntry::Tree { hash } => stack.push(hash.clone()),
                }
            }
        }
    }
    hashes
}

/// Returns a map containing only the [`TreeNode`]s reachable from `root_hash`, preserving `Arc`
/// structural sharing.
#[must_use]
pub fn reachable_trees(
    trees: &imbl::OrdMap<String, Arc<TreeNode>>,
    root_hash: &str,
) -> imbl::OrdMap<String, Arc<TreeNode>> {
    let mut visited = HashSet::new();
    let mut stack = vec![root_hash.to_string()];
    let mut kept = imbl::OrdMap::new();
    while let Some(hash) = stack.pop() {
        if !visited.insert(hash.clone()) {
            continue;
        }
        if let Some(node) = trees.get(&hash) {
            for entry in node.entries.values() {
                if let TreeEntry::Tree { hash: child } = entry {
                    stack.push(child.clone());
                }
            }
            kept.insert(hash, Arc::clone(node));
        }
    }
    kept
}
