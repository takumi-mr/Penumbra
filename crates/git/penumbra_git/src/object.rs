//! Git objects: blob, tree, commit, and their SHA-1 ids.
//!
//! A Git id is the SHA-1 of `"<kind> <len>\0" + content`. These ids are an external format and
//! are never used as the VFS's own ids (ADR-0059 §3).

use crate::{GitError, Result, malformed};
use sha1::{Digest, Sha1};
use std::fmt;

/// A 20-byte SHA-1 Git object id.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId([u8; 20]);

impl ObjectId {
    /// The all-zero id Git uses for "no object" (a ref that does not exist yet).
    pub const ZERO: Self = Self([0; 20]);

    /// Wraps 20 raw bytes.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    /// Reads an id from 20 raw bytes.
    ///
    /// # Errors
    /// If `bytes` is not exactly 20 bytes.
    pub fn from_slice(bytes: &[u8]) -> Result<Self> {
        let array: [u8; 20] = bytes
            .try_into()
            .map_err(|_| malformed(format!("object id must be 20 bytes, got {}", bytes.len())))?;
        Ok(Self(array))
    }

    /// Parses a 40-digit hexadecimal id.
    ///
    /// # Errors
    /// If `hex` is not exactly 40 hexadecimal digits.
    pub fn from_hex(hex: &str) -> Result<Self> {
        if hex.len() != 40 {
            return Err(malformed(format!("object id '{hex}' is not 40 hex digits")));
        }
        let mut out = [0u8; 20];
        hex::decode_to_slice(hex, &mut out)
            .map_err(|e| malformed(format!("object id '{hex}': {e}")))?;
        Ok(Self(out))
    }

    /// The raw bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }

    /// The lowercase hexadecimal form.
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// Whether this is [`ObjectId::ZERO`].
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0 == [0; 20]
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({})", &self.to_hex()[..12])
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// The four Git object kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl ObjectKind {
    /// The name used in the object header.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }

    /// The type number used in a packfile object header.
    #[must_use]
    pub fn pack_type(self) -> u8 {
        match self {
            Self::Commit => 1,
            Self::Tree => 2,
            Self::Blob => 3,
            Self::Tag => 4,
        }
    }

    pub(crate) fn from_pack_type(n: u8) -> Option<Self> {
        match n {
            1 => Some(Self::Commit),
            2 => Some(Self::Tree),
            3 => Some(Self::Blob),
            4 => Some(Self::Tag),
            _ => None,
        }
    }
}

/// Computes the Git id of an object.
#[must_use]
pub fn hash_object(kind: ObjectKind, data: &[u8]) -> ObjectId {
    let mut hasher = Sha1::new();
    hasher.update(kind.as_str().as_bytes());
    hasher.update(b" ");
    hasher.update(data.len().to_string().as_bytes());
    hasher.update([0]);
    hasher.update(data);
    ObjectId(hasher.finalize().into())
}

/// An object with its kind and uncompressed content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawObject {
    pub kind: ObjectKind,
    pub data: Vec<u8>,
}

impl RawObject {
    #[must_use]
    pub fn new(kind: ObjectKind, data: Vec<u8>) -> Self {
        Self { kind, data }
    }

    /// The Git id of this object.
    #[must_use]
    pub fn id(&self) -> ObjectId {
        hash_object(self.kind, &self.data)
    }
}

/// File modes a tree entry can have.
pub mod mode {
    /// A regular file.
    pub const FILE: u32 = 0o100_644;
    /// An executable file.
    pub const EXECUTABLE: u32 = 0o100_755;
    /// A symbolic link.
    pub const SYMLINK: u32 = 0o120_000;
    /// A directory.
    pub const TREE: u32 = 0o040_000;
    /// A submodule commit.
    pub const GITLINK: u32 = 0o160_000;
}

/// One entry of a Git tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: u32,
    pub name: Vec<u8>,
    pub id: ObjectId,
}

impl TreeEntry {
    /// Whether this entry is a directory.
    #[must_use]
    pub fn is_tree(&self) -> bool {
        self.mode == mode::TREE
    }

    /// Git sorts entries by name with a directory name compared as if it ended in `/`.
    fn sort_key(&self) -> Vec<u8> {
        let mut key = self.name.clone();
        if self.is_tree() {
            key.push(b'/');
        }
        key
    }
}

/// Encodes a tree. Entries are sorted into Git's canonical order.
#[must_use]
pub fn encode_tree(entries: &[TreeEntry]) -> Vec<u8> {
    let mut sorted: Vec<&TreeEntry> = entries.iter().collect();
    sorted.sort_by_key(|e| e.sort_key());
    let mut out = Vec::new();
    for entry in sorted {
        out.extend_from_slice(format!("{:o}", entry.mode).as_bytes());
        out.push(b' ');
        out.extend_from_slice(&entry.name);
        out.push(0);
        out.extend_from_slice(entry.id.as_bytes());
    }
    out
}

/// Parses the content of a tree object.
///
/// # Errors
/// If an entry is truncated or has an invalid mode.
pub fn parse_tree(data: &[u8]) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| malformed("tree entry has no mode"))?;
        let mode_text = std::str::from_utf8(&rest[..space])
            .map_err(|_| malformed("tree entry mode is not text"))?;
        let mode = u32::from_str_radix(mode_text, 8)
            .map_err(|_| malformed(format!("tree entry mode '{mode_text}' is not octal")))?;
        rest = &rest[space + 1..];
        let nul = rest
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| malformed("tree entry has no name terminator"))?;
        let name = rest[..nul].to_vec();
        rest = &rest[nul + 1..];
        if rest.len() < 20 {
            return Err(malformed("tree entry id is truncated"));
        }
        let id = ObjectId::from_slice(&rest[..20])?;
        rest = &rest[20..];
        entries.push(TreeEntry { mode, name, id });
    }
    Ok(entries)
}

/// The author or committer line of a commit: `Name <email> <seconds> <zone>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    pub name: String,
    pub email: String,
    /// Seconds since the Unix epoch.
    pub time: i64,
    /// The time zone as Git writes it, for example `+0900`.
    pub zone: String,
}

impl Signature {
    /// The text after `author ` / `committer ` in a commit.
    #[must_use]
    pub fn to_line(&self) -> String {
        format!(
            "{} <{}> {} {}",
            sanitize(&self.name),
            sanitize(&self.email),
            self.time,
            self.zone
        )
    }

    /// Parses `Name <email> <seconds> <zone>`.
    ///
    /// # Errors
    /// If the line does not have that shape.
    pub fn parse(line: &str) -> Result<Self> {
        let lt = line
            .find('<')
            .ok_or_else(|| malformed("signature has no '<'"))?;
        let gt = line
            .rfind('>')
            .filter(|gt| *gt > lt)
            .ok_or_else(|| malformed("signature has no '>'"))?;
        let name = line[..lt].trim_end().to_string();
        let email = line[lt + 1..gt].to_string();
        let mut tail = line[gt + 1..].split_whitespace();
        let time = tail
            .next()
            .and_then(|t| t.parse::<i64>().ok())
            .ok_or_else(|| malformed("signature has no timestamp"))?;
        let zone = tail.next().unwrap_or("+0000").to_string();
        Ok(Self {
            name,
            email,
            time,
            zone,
        })
    }
}

/// Removes the characters that would break a signature line.
fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '<' | '>' | '\n' | '\r' | '\0'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// The fields of a commit that Penumbra reads or writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitData {
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author: Signature,
    pub committer: Signature,
    /// The full message, as bytes (Git does not require UTF-8).
    pub message: Vec<u8>,
}

impl CommitData {
    /// Encodes the commit content.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(out, "tree {}", self.tree);
        for parent in &self.parents {
            let _ = writeln!(out, "parent {parent}");
        }
        let _ = writeln!(out, "author {}", self.author.to_line());
        let _ = write!(
            out,
            "committer {}

",
            self.committer.to_line()
        );
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&self.message);
        bytes
    }

    /// Parses the content of a commit object. Unknown headers (such as `gpgsig`) are skipped.
    ///
    /// # Errors
    /// If the commit has no tree, author or committer, or a header is malformed.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let split = data.windows(2).position(|w| w == b"\n\n");
        let (header, message) = match split {
            Some(i) => (&data[..i], data[i + 2..].to_vec()),
            None => (data, Vec::new()),
        };
        let header =
            std::str::from_utf8(header).map_err(|_| malformed("commit header is not UTF-8"))?;
        let mut tree = None;
        let mut parents = Vec::new();
        let mut author = None;
        let mut committer = None;
        let mut in_continuation = false;
        for line in header.split('\n') {
            if line.starts_with(' ') && in_continuation {
                continue;
            }
            in_continuation = false;
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "tree" => tree = Some(ObjectId::from_hex(value)?),
                "parent" => parents.push(ObjectId::from_hex(value)?),
                "author" => author = Some(Signature::parse(value)?),
                "committer" => committer = Some(Signature::parse(value)?),
                _ => in_continuation = true,
            }
        }
        Ok(Self {
            tree: tree.ok_or_else(|| malformed("commit has no tree"))?,
            parents,
            author: author.ok_or_else(|| malformed("commit has no author"))?,
            committer: committer.ok_or_else(|| malformed("commit has no committer"))?,
            message,
        })
    }

    /// The commit as a [`RawObject`].
    #[must_use]
    pub fn to_object(&self) -> RawObject {
        RawObject::new(ObjectKind::Commit, self.encode())
    }
}

/// Validates a branch name for use as `refs/heads/<name>`, following `git check-ref-format`.
///
/// # Errors
/// If the name could be misread as a path, an option or a revision expression.
// `git check-ref-format` rejects the literal, case-sensitive suffix `.lock`.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
pub fn check_branch_name(name: &str) -> Result<()> {
    let bad = |why: &str| {
        Err(GitError::Rejected(format!(
            "invalid branch name '{name}': {why}"
        )))
    };
    if name.is_empty() || name.len() > 200 {
        return bad("empty or too long");
    }
    if name.starts_with('-') || name.starts_with('/') || name.ends_with('/') {
        return bad("must not start with '-' or '/' or end with '/'");
    }
    if name.ends_with('.') || name.ends_with(".lock") || name == "@" {
        return bad("reserved ending");
    }
    if name.contains("..") || name.contains("//") || name.contains("@{") {
        return bad("contains '..', '//' or '@{'");
    }
    if name
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
    {
        return bad("contains a forbidden character");
    }
    if name.split('/').any(|part| part.starts_with('.')) {
        return bad("a component starts with '.'");
    }
    Ok(())
}
