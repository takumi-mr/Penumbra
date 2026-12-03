use crate::policy::{AuthorizedCall, GatewayError, L7CheckRequest, L7PolicyEngine, L7Protocol};
use crate::proto::ProtoRegistry;
use crate::wire::{decode_grpc_frame, decode_protobuf_to_json};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::Bytes;
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoServerBuilder;
use penumbra_capability::{CapabilityAuthority, CapabilityError, CapabilityToken};
use penumbra_transport::StreamNetwork;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Header carrying a Base64-encoded JSON [`CapabilityToken`].
pub const HEADER_CAPABILITY_TOKEN: &str = "x-penumbra-capability";
/// Header identifying the caller subject matched against the token.
pub const HEADER_CALLER_SUBJECT: &str = "x-penumbra-subject";

/// Errors returned while configuring or binding the TLS L7 gateway server.
#[derive(Debug, Error)]
pub enum GatewayServerError {
    #[error("TLS configuration failed: {0}")]
    TlsConfig(#[from] rustls::Error),
    #[error("failed to bind gateway listener: {0}")]
    Bind(#[from] std::io::Error),
}

/// Builds a `rustls::ServerConfig` using the `ring` crypto provider with ALPN for `h2` and `http/1.1`.
pub fn build_tls_server_config(
    cert_chain: Vec<CertificateDer<'static>>,
    private_key: PrivateKeyDer<'static>,
) -> Result<Arc<rustls::ServerConfig>, GatewayServerError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(cert_chain, private_key)?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Encodes a [`CapabilityToken`] into the Base64 header value expected by [`HEADER_CAPABILITY_TOKEN`].
pub fn encode_capability_header(token: &CapabilityToken) -> Result<String, serde_json::Error> {
    let raw = serde_json::to_vec(token)?;
    Ok(BASE64_STANDARD.encode(raw))
}

/// Runtime configuration for [`SemanticL7Gateway`].
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// Network capability used to listen for clients and to reach the upstream (ADR-0050).
    pub network: Arc<dyn StreamNetwork>,
    pub upstream_addr: SocketAddr,
    pub authority: CapabilityAuthority,
    pub policy: L7PolicyEngine,
    pub proto_registry: ProtoRegistry,
}

/// Handle to a running TLS-terminating Semantic L7 Gateway task.
#[derive(Debug)]
pub struct GatewayHandle {
    pub local_addr: SocketAddr,
    cancel: CancellationToken,
    join_handle: JoinHandle<()>,
}

impl GatewayHandle {
    /// Signals graceful shutdown and awaits the accept loop task.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        let _ = self.join_handle.await;
    }
}

/// Async TLS-terminating Semantic L7 Gateway for HTTP/1.1 and HTTP/2 (gRPC).
#[derive(Debug, Clone)]
pub struct SemanticL7Gateway {
    config: Arc<GatewayConfig>,
    budget_ledger: Arc<Mutex<BTreeMap<Uuid, u32>>>,
}

impl SemanticL7Gateway {
    pub fn new(config: GatewayConfig) -> Self {
        Self {
            config: Arc::new(config),
            budget_ledger: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Returns the total effect budget consumed by `token_id` through this gateway.
    pub fn used_budget_for(&self, token_id: Uuid) -> u32 {
        let guard = self
            .budget_ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(&token_id).copied().unwrap_or(0)
    }

    fn record_budget_use(&self, call: &AuthorizedCall) {
        if call.cost == 0 {
            return;
        }
        let mut guard = self
            .budget_ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.entry(call.token_id).or_insert(0);
        *entry = entry.saturating_add(call.cost);
    }

    /// Listens through the configured network capability, terminates TLS with `tls_config`, and serves HTTP/1.1 + HTTP/2 (gRPC).
    pub async fn spawn_tls(
        self,
        bind_addr: SocketAddr,
        tls_config: Arc<rustls::ServerConfig>,
        cancel: CancellationToken,
    ) -> Result<GatewayHandle, GatewayServerError> {
        let listener = self.config.network.listen(bind_addr).await?;
        let local_addr = listener.local_addr();
        let acceptor = TlsAcceptor::from(tls_config);
        let loop_cancel = cancel.clone();

        let join_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = loop_cancel.cancelled() => break,
                    accept_res = listener.accept() => {
                        let Ok((tcp_stream, _peer)) = accept_res else {
                            continue;
                        };
                        let acceptor = acceptor.clone();
                        let gw = self.clone();
                        tokio::spawn(async move {
                            let Ok(tls_stream) = acceptor.accept(tcp_stream).await else {
                                return;
                            };
                            let io = TokioIo::new(tls_stream);
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let gw = gw.clone();
                                async move { Ok::<_, std::convert::Infallible>(gw.handle_http_request(req).await) }
                            });
                            let _ = AutoServerBuilder::new(TokioExecutor::new())
                                .serve_connection(io, svc)
                                .await;
                        });
                    }
                }
            }
        });

        Ok(GatewayHandle {
            local_addr,
            cancel,
            join_handle,
        })
    }

    async fn handle_http_request(&self, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let is_grpc = req
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("application/grpc"));

        let protocol = if is_grpc {
            L7Protocol::Grpc
        } else {
            L7Protocol::Http
        };

        let route = if is_grpc {
            req.uri().path().to_string()
        } else {
            format!("{} {}", req.method().as_str(), req.uri().path())
        };

        // 1. Extract and decode capability token + caller subject (fail-closed)
        let (token, caller_subject) = match extract_auth_headers(req.headers()) {
            Ok(pair) => pair,
            Err(msg) => {
                return reject_response(is_grpc, StatusCode::UNAUTHORIZED, 16, &msg);
            }
        };

        // 2. Collect request body
        let (parts, body) = req.into_parts();
        let Ok(collected) = body.collect().await else {
            return reject_response(
                is_grpc,
                StatusCode::BAD_REQUEST,
                3,
                "failed to read request body",
            );
        };
        let body_bytes = collected.to_bytes();

        // 3. Parse L7 payload into JSON arguments for uniform argument-limit enforcement
        let arguments = if is_grpc {
            match self.decode_grpc_arguments(&route, &body_bytes) {
                Ok(val) => val,
                Err((status, grpc_code, msg)) => {
                    return reject_response(true, status, grpc_code, &msg);
                }
            }
        } else {
            match decode_http_json_arguments(&body_bytes) {
                Ok(val) => val,
                Err(msg) => {
                    return reject_response(false, StatusCode::BAD_REQUEST, 3, &msg);
                }
            }
        };

        // 4. Pure capability + argument-limit authorization (before any upstream I/O)
        let used_budget = self.used_budget_for(token.id);
        let check = L7CheckRequest {
            protocol,
            route: &route,
            caller_subject: &caller_subject,
            token: &token,
            body_bytes_len: body_bytes.len(),
            arguments: &arguments,
            used_budget,
            now_ms: self.config.authority.environment().now_ms(),
        };

        let authorized = match self.config.policy.authorize(&self.config.authority, &check) {
            Ok(auth) => auth,
            Err(err) => {
                let (http_status, grpc_code) = map_gateway_error(&err);
                return reject_response(is_grpc, http_status, grpc_code, &err.to_string());
            }
        };

        // 5. Forward authorized request to upstream
        match self.forward_upstream(is_grpc, parts, body_bytes).await {
            Ok(resp) => {
                self.record_budget_use(&authorized);
                resp
            }
            Err(msg) => reject_response(is_grpc, StatusCode::BAD_GATEWAY, 14, &msg),
        }
    }

    fn decode_grpc_arguments(
        &self,
        route: &str,
        body_bytes: &[u8],
    ) -> Result<Value, (StatusCode, u8, String)> {
        let Some(rpc) = self.config.proto_registry.get_rpc(route) else {
            return Err((
                StatusCode::FORBIDDEN,
                7,
                format!("gRPC method '{route}' is not registered in ProtoRegistry"),
            ));
        };
        let frame = decode_grpc_frame(body_bytes)
            .map_err(|e| (StatusCode::BAD_REQUEST, 3, e.to_string()))?;
        decode_protobuf_to_json(
            &frame.payload,
            &rpc.input_type_qualified,
            &self.config.proto_registry,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, 3, e.to_string()))
    }

    async fn forward_upstream(
        &self,
        is_grpc: bool,
        mut parts: http::request::Parts,
        body_bytes: Bytes,
    ) -> Result<Response<Full<Bytes>>, String> {
        // Strip gateway-internal capability headers before forwarding upstream
        parts.headers.remove(HEADER_CAPABILITY_TOKEN);
        parts.headers.remove(HEADER_CALLER_SUBJECT);

        let stream = self
            .config
            .network
            .connect(self.config.upstream_addr)
            .await
            .map_err(|e| format!("upstream connect failed: {e}"))?;
        let io = TokioIo::new(stream);

        let mut upstream_req = Request::from_parts(parts, Full::new(body_bytes));

        if is_grpc {
            let (mut sender, conn) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
                    .await
                    .map_err(|e| format!("upstream h2 handshake failed: {e}"))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let resp = sender
                .send_request(upstream_req)
                .await
                .map_err(|e| format!("upstream h2 request failed: {e}"))?;
            let (resp_parts, resp_body) = resp.into_parts();
            let collected = resp_body
                .collect()
                .await
                .map_err(|e| format!("upstream h2 body read failed: {e}"))?;
            Ok(Response::from_parts(
                resp_parts,
                Full::new(collected.to_bytes()),
            ))
        } else {
            if !upstream_req.headers().contains_key(http::header::HOST)
                && let Ok(host_val) = HeaderValue::from_str(&self.config.upstream_addr.to_string())
            {
                upstream_req
                    .headers_mut()
                    .insert(http::header::HOST, host_val);
            }
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
                .await
                .map_err(|e| format!("upstream h1 handshake failed: {e}"))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let resp = sender
                .send_request(upstream_req)
                .await
                .map_err(|e| format!("upstream h1 request failed: {e}"))?;
            let (resp_parts, resp_body) = resp.into_parts();
            let collected = resp_body
                .collect()
                .await
                .map_err(|e| format!("upstream h1 body read failed: {e}"))?;
            Ok(Response::from_parts(
                resp_parts,
                Full::new(collected.to_bytes()),
            ))
        }
    }
}

fn extract_auth_headers(headers: &http::HeaderMap) -> Result<(CapabilityToken, String), String> {
    let raw_token = headers
        .get(HEADER_CAPABILITY_TOKEN)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| format!("missing '{HEADER_CAPABILITY_TOKEN}' header"))?;
    let subject = headers
        .get(HEADER_CALLER_SUBJECT)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing '{HEADER_CALLER_SUBJECT}' header"))?;
    let decoded = BASE64_STANDARD
        .decode(raw_token)
        .map_err(|_| "invalid base64 in capability header".to_string())?;
    let token: CapabilityToken = serde_json::from_slice(&decoded)
        .map_err(|_| "invalid JSON in capability token".to_string())?;
    Ok((token, subject.to_string()))
}

fn decode_http_json_arguments(body: &[u8]) -> Result<Value, String> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|e| format!("invalid JSON request body: {e}"))
}

fn map_gateway_error(err: &GatewayError) -> (StatusCode, u8) {
    match err {
        GatewayError::RouteNotAllowed { .. } | GatewayError::InvalidAttenuation(_) => {
            (StatusCode::FORBIDDEN, 7)
        }
        GatewayError::BodyTooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, 8),
        GatewayError::ArgumentLimitExceeded { .. } => (StatusCode::BAD_REQUEST, 3),
        GatewayError::CapabilityDenied(cap_err) => match cap_err {
            CapabilityError::InvalidSignature | CapabilityError::Expired { .. } => {
                (StatusCode::UNAUTHORIZED, 16)
            }
            CapabilityError::BudgetExceeded { .. } => (StatusCode::TOO_MANY_REQUESTS, 8),
            CapabilityError::ActionNotPermitted { .. }
            | CapabilityError::ResourceOutOfScope { .. }
            | CapabilityError::SideEffectExceeded { .. }
            | CapabilityError::SubjectMismatch { .. }
            | CapabilityError::DomainNotPermitted { .. }
            | CapabilityError::RiskScoreExceeded { .. }
            | CapabilityError::InvalidAttenuation(_) => (StatusCode::FORBIDDEN, 7),
        },
    }
}

fn reject_response(
    is_grpc: bool,
    http_status: StatusCode,
    grpc_code: u8,
    message: &str,
) -> Response<Full<Bytes>> {
    if is_grpc {
        let mut resp = Response::new(Full::new(Bytes::new()));
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut().insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/grpc"),
        );
        if let Ok(code_val) = HeaderValue::from_str(&grpc_code.to_string()) {
            resp.headers_mut().insert("grpc-status", code_val);
        }
        let sanitized = message.replace(['\r', '\n'], " ");
        if let Ok(msg_val) = HeaderValue::from_str(&sanitized) {
            resp.headers_mut().insert("grpc-message", msg_val);
        }
        resp
    } else {
        let payload = json!({
            "error": message,
            "status": http_status.as_u16(),
        })
        .to_string();
        let mut resp = Response::new(Full::new(Bytes::from(payload)));
        *resp.status_mut() = http_status;
        resp.headers_mut().insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        resp
    }
}
