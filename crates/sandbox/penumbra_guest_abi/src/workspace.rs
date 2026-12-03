//! Working-copy sync between a guest's local files and the host's VFS (ADR-0068, ADR-0083).
//!
//! A tool inside a sandbox wants ordinary files. The guest cannot be given the host's VFS as a
//! file system, and does not need to be: it **pulls** the tree through the guest ABI into a local
//! working copy, runs its tools on that, and **pushes** the difference back. Every change goes
//! through the host's capability check as its own `vfs.*` call, lands in the guest's
//! `ShadowBranch`, and reaches `Main` only through approval. A push sends each file with the hash
//! it started from, so the host can three-way merge a concurrent human edit or reject a conflict.
//!
//! Files are bytes. UTF-8 content travels as text (`vfs.write_file`, which the host can merge);
//! anything else travels as base64 (`vfs.write_binary_file`, which conflicts instead of merging).
//!
//! The [`Baseline`] keeps only the host's hash of each file, never its content, and files are read,
//! hashed and sent one at a time, so memory does not grow with the tree. [`sync`] brings an
//! existing working copy up to date by reading only the files whose hash changed on the host, and
//! [`push`] moves the baseline forward for what the host accepted, so the next push or sync sends
//! and fetches only new differences.
//!
//! The logic is independent of how files are stored: the guest supplies a [`LocalTree`].

use crate::codes::{SYNC_RC_FILE_TOO_LARGE, SYNC_RC_OUTSIDE_PREFIX};
use crate::sdk::{GuestSdk, GuestTransport, SdkError};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use thiserror::Error;

/// The largest file the host's VFS accepts (`penumbra_capability::storage::MAX_FILE_BYTES`). A
/// larger local file is refused here, before it is read. The host still enforces its own limit.
pub const MAX_FILE_BYTES: u64 = 1 << 20;

/// The version written by [`Baseline::encode`].
const BASELINE_VERSION: u64 = 1;

/// A failure of the guest's local file storage.
#[derive(Debug, Error)]
#[error("local tree: {0}")]
pub struct TreeError(pub String);

/// The guest's working copy: files by relative path (`/`-separated).
pub trait LocalTree {
    /// Every file in the working copy, with its size in bytes.
    ///
    /// # Errors
    /// [`TreeError`] if the storage cannot be read.
    fn list(&self) -> Result<BTreeMap<String, u64>, TreeError>;

    /// The content of a file.
    ///
    /// # Errors
    /// [`TreeError`] if the file cannot be read.
    fn read(&self, path: &str) -> Result<Vec<u8>, TreeError>;

    /// Creates or replaces a file, creating directories as needed.
    ///
    /// # Errors
    /// [`TreeError`] if the file cannot be written.
    fn write(&mut self, path: &str, content: &[u8]) -> Result<(), TreeError>;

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
    #[error("not a saved baseline: {0}")]
    BadBaseline(String),
}

/// What the working copy was last in step with: the host's content hash of each file under
/// `prefix`. A push compares the working copy against it; a sync compares the host against it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Baseline {
    prefix: String,
    files: BTreeMap<String, String>,
}

impl Baseline {
    /// A baseline with no files, for a first pull of `prefix` (`""` for everything).
    #[must_use]
    pub fn empty(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            files: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The host's hash of `path` when the working copy was last in step with it.
    #[must_use]
    pub fn hash(&self, path: &str) -> Option<&str> {
        self.files.get(path).map(String::as_str)
    }

    /// Saves the baseline as JSON, so a guest that keeps its working copy (on a disk) can sync
    /// incrementally after a restart.
    #[must_use]
    pub fn encode(&self) -> String {
        let files: Map<String, Value> = self
            .files
            .iter()
            .map(|(p, h)| (p.clone(), Value::String(h.clone())))
            .collect();
        json!({ "version": BASELINE_VERSION, "prefix": self.prefix, "files": files }).to_string()
    }

    /// Loads a baseline saved by [`Baseline::encode`].
    ///
    /// # Errors
    /// [`WorkspaceError::BadBaseline`] if the text is not a baseline of this version, or names an
    /// unsafe path.
    pub fn decode(text: &str) -> Result<Self, WorkspaceError> {
        let bad = |m: &str| WorkspaceError::BadBaseline(m.to_string());
        let value: Value = serde_json::from_str(text).map_err(|e| bad(&e.to_string()))?;
        if value.get("version").and_then(Value::as_u64) != Some(BASELINE_VERSION) {
            return Err(bad("unsupported version"));
        }
        let prefix = value
            .get("prefix")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("no prefix"))?;
        let entries = value
            .get("files")
            .and_then(Value::as_object)
            .ok_or_else(|| bad("no files"))?;
        let mut files = BTreeMap::new();
        for (path, hash) in entries {
            let hash = hash.as_str().ok_or_else(|| bad("a hash is not a string"))?;
            if !safe_path(path) || !is_hash(hash) {
                return Err(bad(&format!("bad entry '{path}'")));
            }
            files.insert(path.clone(), hash.to_string());
        }
        Ok(Self {
            prefix: prefix.to_string(),
            files,
        })
    }
}

/// What a [`sync`] did to the working copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Files read from the host and written locally (new or changed on the host).
    pub fetched: Vec<String>,
    /// Files the host no longer has, removed locally.
    pub removed: Vec<String>,
    /// Files changed both locally and on the host. The local version is kept and the baseline is
    /// not moved, so the next push sends it with the old base hash and the host merges it or
    /// reports a conflict.
    pub kept_local: Vec<String>,
    /// Files whose host hash had not changed: not read.
    pub unchanged: usize,
}

/// A file the host refused, or the guest did not send.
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

/// The host's content hash of `bytes`: SHA-256, lower-case hex (`penumbra_vfs::blob_hash`).
#[must_use]
pub fn content_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn is_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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

/// The host's files under `prefix`, by path, with their hashes.
fn list_host<T: GuestTransport>(
    sdk: &mut GuestSdk<T>,
    prefix: &str,
) -> Result<BTreeMap<String, String>, WorkspaceError> {
    let listing =
        sdk.dispatch_action("vfs.list_files", &json!({ "prefix": prefix }).to_string())?;
    let listing = read_only_value(&listing.outcome_json)?;
    let entries = listing
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| WorkspaceError::BadReply("no 'files' in the listing".into()))?;
    let mut files = BTreeMap::new();
    for entry in entries {
        let path = str_field(entry, "path")?;
        if !safe_path(path) {
            return Err(WorkspaceError::BadReply(format!(
                "the host named an unsafe path '{path}'"
            )));
        }
        let hash = str_field(entry, "hash")?;
        if !is_hash(hash) {
            return Err(WorkspaceError::BadReply(format!(
                "the host gave '{path}' a malformed hash"
            )));
        }
        files.insert(path.to_string(), hash.to_string());
    }
    Ok(files)
}

/// Reads one file from the host: its bytes and its hash, which must match the bytes.
fn read_host<T: GuestTransport>(
    sdk: &mut GuestSdk<T>,
    path: &str,
) -> Result<(Vec<u8>, String), WorkspaceError> {
    let read = sdk.dispatch_action("vfs.read_file", &json!({ "path": path }).to_string())?;
    let read = read_only_value(&read.outcome_json)?;
    let hash = str_field(&read, "hash")?.to_string();
    let bytes = match read.get("encoding").and_then(Value::as_str) {
        None => str_field(&read, "content")?.as_bytes().to_vec(),
        Some("base64") => BASE64
            .decode(str_field(&read, "content_base64")?)
            .map_err(|e| WorkspaceError::BadReply(format!("'{path}' is not base64: {e}")))?,
        Some(other) => {
            return Err(WorkspaceError::BadReply(format!(
                "'{path}' has an unknown encoding '{other}'"
            )));
        }
    };
    if content_hash(&bytes) != hash {
        return Err(WorkspaceError::BadReply(format!(
            "the content of '{path}' does not match its hash"
        )));
    }
    Ok((bytes, hash))
}

/// Copies the host's files under `prefix` (all files for `""`) into `tree`, and returns what the
/// host had. The tree should start empty; to update a working copy that has been pulled before,
/// use [`sync`].
///
/// # Errors
/// [`WorkspaceError`] if a call fails, the host's reply is malformed, or it names an unsafe path.
pub fn pull<T: GuestTransport, L: LocalTree>(
    sdk: &mut GuestSdk<T>,
    tree: &mut L,
    prefix: &str,
) -> Result<Baseline, WorkspaceError> {
    let mut baseline = Baseline::empty(prefix);
    sync(sdk, tree, &mut baseline)?;
    Ok(baseline)
}

/// Brings `tree` up to date with the host's files under the baseline's prefix, reading only the
/// files whose host hash differs from `baseline`, and moves `baseline` to what was fetched.
///
/// A file the guest changed is never overwritten: if the host changed it too, it is listed in
/// [`SyncReport::kept_local`] and left for the next [`push`] to merge.
///
/// # Errors
/// [`WorkspaceError`] if a call fails, the host's reply is malformed, it names an unsafe path, or
/// the local tree fails. Files already written stay written, and `baseline` describes them.
pub fn sync<T: GuestTransport, L: LocalTree>(
    sdk: &mut GuestSdk<T>,
    tree: &mut L,
    baseline: &mut Baseline,
) -> Result<SyncReport, WorkspaceError> {
    let host = list_host(sdk, &baseline.prefix)?;
    let local = tree.list()?;
    let mut report = SyncReport::default();

    // The local hash of a file, or `None` if the working copy does not have it.
    let local_hash = |tree: &L, path: &str| -> Result<Option<String>, WorkspaceError> {
        if local.contains_key(path) {
            Ok(Some(content_hash(&tree.read(path)?)))
        } else {
            Ok(None)
        }
    };

    for (path, host_hash) in &host {
        let base = baseline.files.get(path).cloned();
        if base.as_ref() == Some(host_hash) {
            report.unchanged += 1;
            continue;
        }
        let current = local_hash(tree, path)?;
        if current.as_ref() == Some(host_hash) {
            // Already the same on both sides (for example the guest's own accepted edit).
            baseline.files.insert(path.clone(), host_hash.clone());
            report.unchanged += 1;
            continue;
        }
        if current != base {
            report.kept_local.push(path.clone());
            continue;
        }
        let (bytes, hash) = read_host(sdk, path)?;
        tree.write(path, &bytes)?;
        baseline.files.insert(path.clone(), hash);
        report.fetched.push(path.clone());
    }

    let gone: Vec<(String, String)> = baseline
        .files
        .iter()
        .filter(|(path, _)| !host.contains_key(*path))
        .map(|(p, h)| (p.clone(), h.clone()))
        .collect();
    for (path, base) in gone {
        match local_hash(tree, &path)? {
            None => {
                baseline.files.remove(&path);
            }
            Some(current) if current == base => {
                tree.remove(&path)?;
                baseline.files.remove(&path);
                report.removed.push(path);
            }
            Some(_) => report.kept_local.push(path),
        }
    }
    Ok(report)
}

/// Sends the difference between `tree` and `baseline` to the host: new files, changed files (with
/// the hash they started from) and deleted files. Unchanged files are not sent. What the host
/// accepts moves `baseline` forward, so a second push sends nothing.
///
/// # Errors
/// [`WorkspaceError`] if the tree cannot be read or the transport fails. A refusal by the host is
/// not an error: it is listed in [`PushReport::rejected`], as is a local file over
/// [`MAX_FILE_BYTES`], which is not sent.
pub fn push<T: GuestTransport, L: LocalTree>(
    sdk: &mut GuestSdk<T>,
    tree: &L,
    baseline: &mut Baseline,
) -> Result<PushReport, WorkspaceError> {
    let current = tree.list()?;
    let mut report = PushReport::default();

    let send = |sdk: &mut GuestSdk<T>,
                report: &mut PushReport,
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
    let too_large = |path: &str, size: u64| Rejected {
        path: path.to_string(),
        code: SYNC_RC_FILE_TOO_LARGE,
        message: format!("{size} bytes is over the {MAX_FILE_BYTES} byte limit; not sent"),
    };

    for (path, &size) in &current {
        if !path.starts_with(baseline.prefix.as_str()) {
            // The baseline could not track it, and the next sync would not see it.
            report.rejected.push(Rejected {
                path: path.clone(),
                code: SYNC_RC_OUTSIDE_PREFIX,
                message: format!("outside the synced prefix '{}'; not sent", baseline.prefix),
            });
            continue;
        }
        if size > MAX_FILE_BYTES {
            report.rejected.push(too_large(path, size));
            continue;
        }
        let bytes = tree.read(path)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            report.rejected.push(too_large(path, bytes.len() as u64));
            continue;
        }
        let hash = content_hash(&bytes);
        let base = baseline.files.get(path).cloned();
        if base.as_ref() == Some(&hash) {
            continue;
        }
        let (tool, mut args) = match std::str::from_utf8(&bytes) {
            Ok(text) => ("vfs.write_file", json!({ "path": path, "content": text })),
            Err(_) => (
                "vfs.write_binary_file",
                json!({ "path": path, "content_base64": BASE64.encode(&bytes) }),
            ),
        };
        if let Some(base) = &base {
            args["base_hash"] = Value::String(base.clone());
        }
        drop(bytes);
        if send(sdk, &mut report, path, tool, args)? {
            baseline.files.insert(path.clone(), hash);
            if base.is_some() {
                report.updated.push(path.clone());
            } else {
                report.created.push(path.clone());
            }
        }
    }

    let deleted: Vec<(String, String)> = baseline
        .files
        .iter()
        .filter(|(path, _)| !current.contains_key(*path))
        .map(|(p, h)| (p.clone(), h.clone()))
        .collect();
    for (path, hash) in deleted {
        let args = json!({ "path": path, "base_hash": hash });
        if send(sdk, &mut report, &path, "vfs.delete_file", args)? {
            baseline.files.remove(&path);
            report.deleted.push(path);
        }
    }
    Ok(report)
}
