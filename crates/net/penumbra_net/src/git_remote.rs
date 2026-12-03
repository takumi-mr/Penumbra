//! The host's Git remote: Smart HTTP over the transport capability, with credentials applied at
//! egress (ADR-0082, ADR-0073 §1 and §5).
//!
//! An agent or a `State` names only a remote **alias**. This module maps the alias to an address,
//! a path and an optional credential that the host configured, so:
//!
//! - the destination is never chosen by an agent;
//! - the credential exists only here and in the outgoing request. It has no `Serialize`
//!   implementation and a redacted `Debug`, and no error message includes it or any header;
//! - redirects are not followed (a redirect could send the credential to another host);
//! - responses are size-capped, and a non-Git response (for example an HTML sign-in page) is
//!   rejected by its content type without being echoed.

use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE, HOST, USER_AGENT};
use http::{HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use penumbra_git::remote::{BoxFuture, GitRemote, GitService};
use penumbra_git::{GitError, Result};
use penumbra_transport::{BoxedStream, StreamNetwork};
use rustls::pki_types::ServerName;
use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio_rustls::TlsConnector;

/// Default cap on a response body.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 128 << 20;
/// Default time allowed for one request, including connecting.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// A secret string: no `Serialize`, no `Display`, and a redacted `Debug`.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// How a credential is applied to a request.
#[derive(Debug, Clone)]
pub enum GitCredential {
    /// `Authorization: Bearer <token>`.
    Bearer(Secret),
    /// `Authorization: Basic <user:password>` (a personal access token goes in `password`).
    Basic { user: String, password: Secret },
}

impl GitCredential {
    fn header_value(&self) -> Result<HeaderValue> {
        use base64::Engine as _;
        let text = match self {
            Self::Bearer(token) => format!("Bearer {}", token.0),
            Self::Basic { user, password } => format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{user}:{}", password.0))
            ),
        };
        let mut value = HeaderValue::from_str(&text)
            .map_err(|_| GitError::Transport("the configured credential is not valid".into()))?;
        value.set_sensitive(true);
        Ok(value)
    }
}

/// TLS settings for a remote. The host supplies the trust roots.
#[derive(Clone)]
pub struct TlsSettings {
    pub server_name: ServerName<'static>,
    pub config: Arc<rustls::ClientConfig>,
}

impl fmt::Debug for TlsSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsSettings")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

/// One remote the host allows: where it is and how to authenticate.
#[derive(Debug, Clone)]
pub struct GitRemoteRule {
    /// The address to connect to (the host resolves the name when it builds the rule).
    pub addr: SocketAddr,
    /// The `Host` header value.
    pub host: String,
    /// The repository path, for example `/owner/repo.git`.
    pub path: String,
    /// `None` for plain HTTP (only sensible on a trusted local network or in tests).
    pub tls: Option<TlsSettings>,
    pub credential: Option<GitCredential>,
    pub max_response_bytes: usize,
    pub timeout: Duration,
}

impl GitRemoteRule {
    /// A rule with the default limits.
    #[must_use]
    pub fn new(addr: SocketAddr, host: &str, path: &str) -> Self {
        Self {
            addr,
            host: host.to_string(),
            path: path.trim_end_matches('/').to_string(),
            tls: None,
            credential: None,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }

    #[must_use]
    pub fn with_tls(mut self, tls: TlsSettings) -> Self {
        self.tls = Some(tls);
        self
    }

    #[must_use]
    pub fn with_credential(mut self, credential: GitCredential) -> Self {
        self.credential = Some(credential);
        self
    }
}

/// A [`GitRemote`] that speaks Smart HTTP to the remotes the host configured.
#[derive(Debug)]
pub struct SmartHttpRemote {
    network: Arc<dyn StreamNetwork>,
    rules: BTreeMap<String, GitRemoteRule>,
}

impl SmartHttpRemote {
    /// A remote that connects through `network`. Aliases not in `rules` are refused.
    #[must_use]
    pub fn new(network: Arc<dyn StreamNetwork>, rules: BTreeMap<String, GitRemoteRule>) -> Self {
        Self { network, rules }
    }

    fn rule(&self, alias: &str) -> Result<&GitRemoteRule> {
        self.rules
            .get(alias)
            .ok_or_else(|| GitError::Transport(format!("remote '{alias}' is not configured")))
    }

    async fn send(
        &self,
        alias: &str,
        method: Method,
        target: String,
        content_type: Option<&'static str>,
        accept: &'static str,
        body: Vec<u8>,
    ) -> Result<(StatusCode, Option<String>, Bytes)> {
        let rule = self.rule(alias)?;
        let exchange = self.exchange(rule, method, target, content_type, accept, body);
        tokio::time::timeout(rule.timeout, exchange)
            .await
            .map_err(|_| GitError::Transport(format!("request to '{alias}' timed out")))?
    }

    async fn exchange(
        &self,
        rule: &GitRemoteRule,
        method: Method,
        target: String,
        content_type: Option<&'static str>,
        accept: &'static str,
        body: Vec<u8>,
    ) -> Result<(StatusCode, Option<String>, Bytes)> {
        let transport =
            |what: &str, e: &dyn fmt::Display| GitError::Transport(format!("{what}: {e}"));
        let tcp = self
            .network
            .connect(rule.addr)
            .await
            .map_err(|e| transport("connect failed", &e))?;
        let stream: BoxedStream = match &rule.tls {
            Some(tls) => {
                let connector = TlsConnector::from(tls.config.clone());
                let stream = connector
                    .connect(tls.server_name.clone(), tcp)
                    .await
                    .map_err(|e| transport("TLS handshake failed", &e))?;
                Box::new(stream)
            }
            None => tcp,
        };
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| transport("HTTP handshake failed", &e))?;
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });

        let mut request = Request::builder()
            .method(method)
            .uri(format!("{}{target}", rule.path))
            .header(HOST, rule.host.as_str())
            .header(USER_AGENT, "penumbra")
            .header(http::header::ACCEPT, accept);
        if let Some(content_type) = content_type {
            request = request.header(CONTENT_TYPE, content_type);
        }
        // Whatever the caller supplied is irrelevant: the only authentication header is the one
        // built from the host's credential.
        if let Some(credential) = &rule.credential {
            request = request.header(AUTHORIZATION, credential.header_value()?);
        }
        let request = request
            .body(Full::new(Bytes::from(body)))
            .map_err(|e| transport("invalid request", &e))?;

        let response = sender
            .send_request(request)
            .await
            .map_err(|e| transport("request failed", &e))?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let collected = Limited::new(response.into_body(), rule.max_response_bytes)
            .collect()
            .await
            .map_err(|e| {
                GitError::Limit(format!(
                    "response body could not be read within {} bytes: {e}",
                    rule.max_response_bytes
                ))
            })?;
        driver.abort();
        Ok((status, content_type, collected.to_bytes()))
    }
}

/// Turns an HTTP status into an error that never contains a header or a body.
fn check_status(status: StatusCode) -> Result<()> {
    match status {
        s if s.is_success() => Ok(()),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(GitError::Remote(format!(
            "the remote refused our credentials (HTTP {})",
            status.as_u16()
        ))),
        StatusCode::NOT_FOUND => Err(GitError::Remote(
            "the repository was not found (HTTP 404)".into(),
        )),
        s if s.is_redirection() => Err(GitError::Remote(format!(
            "the remote redirected the request (HTTP {}); redirects are not followed, so \
             configure the final URL",
            s.as_u16()
        ))),
        s => Err(GitError::Remote(format!(
            "the remote answered HTTP {}",
            s.as_u16()
        ))),
    }
}

fn expect_content_type(actual: Option<&str>, expected: &str) -> Result<()> {
    let essence = actual.and_then(|c| c.split(';').next()).map(str::trim);
    if essence == Some(expected) {
        Ok(())
    } else {
        Err(GitError::Remote(format!(
            "the remote did not answer with a Git response (expected {expected})"
        )))
    }
}

impl GitRemote for SmartHttpRemote {
    fn advertise(&self, remote: &str, service: GitService) -> BoxFuture<'_, Result<Vec<u8>>> {
        let alias = remote.to_string();
        Box::pin(async move {
            let accept = match service {
                GitService::UploadPack => "application/x-git-upload-pack-advertisement",
                GitService::ReceivePack => "application/x-git-receive-pack-advertisement",
            };
            let (status, content_type, body) = self
                .send(
                    &alias,
                    Method::GET,
                    format!("/info/refs?service={}", service.name()),
                    None,
                    accept,
                    Vec::new(),
                )
                .await?;
            check_status(status)?;
            expect_content_type(content_type.as_deref(), accept)?;
            Ok(body.to_vec())
        })
    }

    fn rpc(
        &self,
        remote: &str,
        service: GitService,
        body: Vec<u8>,
    ) -> BoxFuture<'_, Result<Vec<u8>>> {
        let alias = remote.to_string();
        Box::pin(async move {
            let (request_type, result_type) = match service {
                GitService::UploadPack => (
                    "application/x-git-upload-pack-request",
                    "application/x-git-upload-pack-result",
                ),
                GitService::ReceivePack => (
                    "application/x-git-receive-pack-request",
                    "application/x-git-receive-pack-result",
                ),
            };
            let (status, content_type, response) = self
                .send(
                    &alias,
                    Method::POST,
                    format!("/{}", service.name()),
                    Some(request_type),
                    result_type,
                    body,
                )
                .await?;
            check_status(status)?;
            expect_content_type(content_type.as_deref(), result_type)?;
            Ok(response.to_vec())
        })
    }
}
