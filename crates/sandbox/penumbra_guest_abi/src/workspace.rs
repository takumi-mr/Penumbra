//! Working-copy sync between a guest's local files and the host's VFS (ADR-0068).
//!
//! A tool inside a sandbox wants ordinary files. The guest cannot be given the host's VFS as a
//! file system, and does not need to be: it **pulls** the tree through the guest ABI into a local
//! working copy, runs its tools on that, and **pushes** the difference back. Every change goes
//! through the host's capability check as its own `vfs.*` call, lands in the guest's
//! `ShadowBranch`, and reaches `Main` only through approval. A push sends each file with the hash
//! it started from, so the host can three-way merge a concurrent human edit or reject a conflict.
//!
//! The logic is independent of how files are stored: the guest supplies a [`LocalTree`].

use crate::sdk::{GuestSdk, GuestTransport, SdkError};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use thiserror::Error;

/// A failure of the guest's local file storage.
#[derive(Debug, Error)]
#[error("local tree: {0}")]
pub struct TreeError(pub String);

/// The guest's working copy: UTF-8 text files by relative path (`/`-separated).
pub trait LocalTree {
    /// Every file in the working copy.
    ///
    /// # Errors
    /// [`TreeError`] if the storage cannot be read.
    fn list(&self) -> Result<BTreeMap<String, String>, TreeError>;

    /// Creates or replaces a file, creating directories as needed.
    ///
    /// # Errors
    /// [`TreeError`] if the file cannot be written.
    fn write(&mut self, path: &str, content: &str) -> Result<(), TreeError>;

    /// Removes a file.
    ///
    /// # Errors
    /// [`TreeError`] if the file cannot be removed.
    fn remove(&mut self, path: &str) -> Result<(), TreeError>;
}

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error(transparent)]
    Sdk(#[from] SdkError),
    #[error(transparent)]
    Tree(#[from] TreeError),
    #[error("unexpected reply from the host: {0}")]
    BadReply(String),
}

/// What the host had when the working copy was pulled: for each path, the host's content hash and
/// the content itself. A push compares against it.
#[derive(Debug, Clone, Default)]
pub struct Baseline {
    files: BTreeMap<String, (String, String)>,
}

impl Baseline {
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// A file the host refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub path: String,
    /// A code from [`crate::codes`].
    pub code: i32,
    pub message: String,
}

/// The result of a push. Rejections do not stop the push: each file is its own host call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushReport {
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub deleted: Vec<String>,
    pub rejected: Vec<Rejected>,
}

impl PushReport {
    /// Nothing was sent, or everything sent was accepted.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.rejected.is_empty()
    }
}

/// A path the guest will write under its working copy: relative, no `..`, no empty parts.
fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\\', '\0'])
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

fn read_only_value(outcome_json: &str) -> Result<Value, WorkspaceError> {
    let outcome: Value = serde_json::from_str(outcome_json)
        .map_err(|e| WorkspaceError::BadReply(format!("outcome is not JSON: {e}")))?;
    outcome
        .get("ReadOnly")
        .and_then(|r| r.get("value"))
        .cloned()
        .ok_or_else(|| WorkspaceError::BadReply(format!("not a read result: {outcome_json}")))
}

fn str_field<'a>(value: &'a Value, name: &str) -> Result<&'a str, WorkspaceError> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| WorkspaceError::BadReply(format!("missing '{name}'")))
}

/// Copies the host's files under `prefix` (all files for `""`) into `tree`, and returns what the
/// host had. The tree should start empty.
///
/// # Errors
/// [`WorkspaceError`] if a call fails, the host's reply is malformed, or it names an unsafe path.
pub fn pull<T: GuestTransport, L: LocalTree>(
    sdk: &mut GuestSdk<T>,
    tree: &mut L,
    prefix: &str,
) -> Result<Baseline, WorkspaceError> {
    let listing =
        sdk.dispatch_action("vfs.list_files", &json!({ "prefix": prefix }).to_string())?;
    let listing = read_only_value(&listing.outcome_json)?;
    let files = listing
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| WorkspaceError::BadReply("no 'files' in the listing".into()))?;

    let mut baseline = Baseline::default();
    for entry in files {
        let path = str_field(entry, "path")?;
        if !safe_path(path) {
            return Err(WorkspaceError::BadReply(format!(
                "the host named an unsafe path '{path}'"
            )));
        }
        let read = sdk.dispatch_action("vfs.read_file", &json!({ "path": path }).to_string())?;
        let read = read_only_value(&read.outcome_json)?;
        let hash = str_field(&read, "hash")?.to_string();
        let content = str_field(&read, "content")?.to_string();
        tree.write(path, &content)?;
        baseline.files.insert(path.to_string(), (hash, content));
    }
    Ok(baseline)
}

/// Sends the difference between `tree` and `baseline` to the host: new files, changed files
/// (with the hash they started from) and deleted files. Unchanged files are not sent.
///
/// # Errors
/// [`WorkspaceError`] if the tree cannot be read or the transport fails. A refusal by the host is
/// not an error: it is listed in [`PushReport::rejected`].
pub fn push<T: GuestTransport, L: LocalTree>(
    sdk: &mut GuestSdk<T>,
    tree: &L,
    baseline: &Baseline,
) -> Result<PushReport, WorkspaceError> {
    let current = tree.list()?;
    let mut report = PushReport::default();

    let mut send = |sdk: &mut GuestSdk<T>,
                    path: &str,
                    tool: &str,
                    args: Value|
     -> Result<bool, WorkspaceError> {
        match sdk.dispatch_action(tool, &args.to_string()) {
            Ok(_) => Ok(true),
            Err(SdkError::Host(e)) => {
                report.rejected.push(Rejected {
                    path: path.to_string(),
                    code: e.code,
                    message: e.message,
                });
                Ok(false)
            }
            Err(other) => Err(other.into()),
        }
    };

    let mut created = Vec::new();
    let mut updated = Vec::new();
    let mut deleted = Vec::new();
    for (path, content) in &current {
        match baseline.files.get(path) {
            None => {
                let args = json!({ "path": path, "content": content });
                if send(sdk, path, "vfs.write_file", args)? {
                    created.push(path.clone());
                }
            }
            Some((_, original)) if original == content => {}
            Some((hash, _)) => {
                let args = json!({ "path": path, "content": content, "base_hash": hash });
                if send(sdk, path, "vfs.write_file", args)? {
                    updated.push(path.clone());
                }
            }
        }
    }
    for (path, (hash, _)) in &baseline.files {
        if !current.contains_key(path) {
            let args = json!({ "path": path, "base_hash": hash });
            if send(sdk, path, "vfs.delete_file", args)? {
                deleted.push(path.clone());
            }
        }
    }
    report.created = created;
    report.updated = updated;
    report.deleted = deleted;
    Ok(report)
}
