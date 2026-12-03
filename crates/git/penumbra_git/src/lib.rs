//! Pure Git interop for the VFS history (ADR-0059 §3 / ADR-0082).
//!
//! Git is an external protocol the OS speaks, not something embedded in the core. This crate
//! holds the parts that are plain data and plain functions:
//!
//! - [`object`]: blobs, trees and commits in Git's format, with SHA-1 object ids;
//! - [`pack`]: reading and writing packfiles (including delta objects);
//! - [`pktline`]: Git's length-prefixed framing;
//! - [`protocol`]: the Smart HTTP request and response bodies;
//! - [`remote`]: the [`GitRemote`] capability through which a remote is reached, and the
//!   [`client`] that drives a push or a fetch over it.
//!
//! The crate never opens a socket, resolves a name or touches the file system. A remote is an
//! alias the host maps to a URL and a credential, so no credential ever reaches a `State`, an
//! `Action` or an `Effect` (ADR-0073 §1).

pub mod client;
pub mod memory;
pub mod object;
pub mod pack;
pub mod pktline;
pub mod protocol;
pub mod remote;

pub use object::{CommitData, ObjectId, ObjectKind, RawObject, Signature, TreeEntry};
pub use remote::{BoxFuture, GitRemote, GitService};

/// Errors from parsing Git data or talking to a remote.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GitError {
    /// A Git object, packfile or protocol message is malformed.
    #[error("malformed git data: {0}")]
    Malformed(String),
    /// A size or count limit was exceeded.
    #[error("limit exceeded: {0}")]
    Limit(String),
    /// The remote refused the request or reported a failure.
    #[error("remote error: {0}")]
    Remote(String),
    /// The remote's state does not allow the operation (it moved, or the history diverged).
    #[error("rejected: {0}")]
    Rejected(String),
    /// The capability could not reach the remote.
    #[error("transport error: {0}")]
    Transport(String),
}

/// The result type of this crate.
pub type Result<T> = std::result::Result<T, GitError>;

pub(crate) fn malformed(msg: impl Into<String>) -> GitError {
    GitError::Malformed(msg.into())
}
