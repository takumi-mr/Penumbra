//! The remote capability.
//!
//! A remote is an alias the host knows, not a URL. The host maps the alias to an address and a
//! credential, applies the credential to the request, refuses a destination that is not on its
//! egress profile, and never returns the credential (ADR-0073). Everything above this trait sees
//! only request and response bodies.

use crate::Result;
use std::fmt;
use std::future::Future;
use std::pin::Pin;

/// A `Send` boxed future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The two Smart HTTP services.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitService {
    /// Serves a fetch or a clone.
    UploadPack,
    /// Accepts a push.
    ReceivePack,
}

impl GitService {
    /// The service name used in the URL and the content types.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::UploadPack => "git-upload-pack",
            Self::ReceivePack => "git-receive-pack",
        }
    }
}

/// A Git remote, reached by alias.
pub trait GitRemote: Send + Sync + fmt::Debug {
    /// `GET <url>/info/refs?service=<service>`: the ref advertisement.
    fn advertise(&self, remote: &str, service: GitService) -> BoxFuture<'_, Result<Vec<u8>>>;

    /// `POST <url>/<service>`: sends `body` and returns the response body.
    fn rpc(
        &self,
        remote: &str,
        service: GitService,
        body: Vec<u8>,
    ) -> BoxFuture<'_, Result<Vec<u8>>>;
}
