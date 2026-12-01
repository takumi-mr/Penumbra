use bytes::Bytes;
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoServerBuilder;
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, SideEffectLevel};
use penumbra_net::{
    ArgConstraint, GatewayConfig, HEADER_CALLER_SUBJECT, HEADER_CAPABILITY_TOKEN, L7PolicyEngine,
    L7Protocol, MethodPolicy, ProtoRegistry, SemanticL7Gateway, build_tls_server_config,
    encode_capability_header, encode_grpc_frame, encode_json_to_protobuf,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

const TEST_PROTO: &str = r#"
syntax = "proto3";
package payments;

message ChargeRequest {
  int64 amount_cents = 1;
  string currency = 2;
}

message ChargeResponse {
  bool ok = 1;
}

service PaymentService {
  rpc Charge(ChargeRequest) returns (ChargeResponse);
}
"#;

fn generate_self_signed_tls() -> (
    Vec<CertificateDer<'static>>,
    PrivateKeyDer<'static>,
    Arc<rustls::ClientConfig>,
) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("generate self-signed cert");
    let cert_der = certified.cert.der().clone();
    let key_der =
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der.clone()).expect("add test root cert");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut client_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("client TLS protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    (vec![cert_der], key_der, Arc::new(client_cfg))
}

async fn spawn_mock_upstream(
    hits: Arc<AtomicUsize>,
    saw_cap_header: Arc<AtomicUsize>,
    cancel: CancellationToken,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let addr = listener.local_addr().expect("upstream local_addr");

    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { continue };
                    let hits = Arc::clone(&hits);
                    let saw_cap_header = Arc::clone(&saw_cap_header);
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let hits = Arc::clone(&hits);
                            let saw_cap_header = Arc::clone(&saw_cap_header);
                            async move {
                                hits.fetch_add(1, Ordering::SeqCst);
                                if req.headers().contains_key(HEADER_CAPABILITY_TOKEN) {
                                    saw_cap_header.fetch_add(1, Ordering::SeqCst);
                                }
                                let is_grpc = req
                                    .headers()
                                    .get(http::header::CONTENT_TYPE)
                                    .and_then(|v| v.to_str().ok())
                                    .is_some_and(|ct| ct.starts_with("application/grpc"));
                                let mut resp = Response::new(Full::new(Bytes::from_static(b"{\"upstream\":\"ok\"}")));
                                *resp.status_mut() = StatusCode::OK;
                                if is_grpc {
                                    resp.headers_mut().insert(
                                        http::header::CONTENT_TYPE,
                                        HeaderValue::from_static("application/grpc"),
                                    );
                                    resp.headers_mut().insert("grpc-status", HeaderValue::from_static("0"));
                                } else {
                                    resp.headers_mut().insert(
                                        http::header::CONTENT_TYPE,
                                        HeaderValue::from_static("application/json"),
                                    );
                                }
                                Ok::<_, std::convert::Infallible>(resp)
                            }
                        });
                        let _ = AutoServerBuilder::new(TokioExecutor::new())
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
    });

    addr
}

async fn send_tls_http1(
    addr: SocketAddr,
    client_tls: Arc<rustls::ClientConfig>,
    req: Request<Full<Bytes>>,
) -> Response<Bytes> {
    let mut cfg = (*client_tls).clone();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(cfg));
    let tcp = TcpStream::connect(addr).await.expect("connect gateway");
    let server_name = ServerName::try_from("localhost").expect("valid server name");
    let tls = connector
        .connect(server_name, tcp)
        .await
        .expect("TLS handshake");
    let io = TokioIo::new(tls);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .expect("h1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = sender.send_request(req).await.expect("send h1 request");
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.expect("read body").to_bytes();
    Response::from_parts(parts, bytes)
}

async fn send_tls_http2(
    addr: SocketAddr,
    client_tls: Arc<rustls::ClientConfig>,
    req: Request<Full<Bytes>>,
) -> Response<Bytes> {
    let mut cfg = (*client_tls).clone();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let connector = TlsConnector::from(Arc::new(cfg));
    let tcp = TcpStream::connect(addr).await.expect("connect gateway");
    let server_name = ServerName::try_from("localhost").expect("valid server name");
    let tls = connector
        .connect(server_name, tcp)
        .await
        .expect("TLS handshake");
    let io = TokioIo::new(tls);
    let (mut sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
        .await
        .expect("h2 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = sender.send_request(req).await.expect("send h2 request");
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.expect("read body").to_bytes();
    Response::from_parts(parts, bytes)
}

#[cfg_attr(miri, ignore = "uses tokio TCP/TLS sockets")]
#[tokio::test]
async fn tls_http1_gateway_enforces_capabilities_strips_token_and_tracks_budget() {
    let cancel = CancellationToken::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let saw_cap_header = Arc::new(AtomicUsize::new(0));
    let upstream_addr = spawn_mock_upstream(
        Arc::clone(&hits),
        Arc::clone(&saw_cap_header),
        cancel.clone(),
    )
    .await;

    let authority =
        CapabilityAuthority::new("penumbra-kernel", [0x11u8; 32], penumbra_hal::env::system());
    let mut policy = L7PolicyEngine::new();
    let mut constraints = BTreeMap::new();
    constraints.insert(
        "amount".to_string(),
        ArgConstraint {
            min_i64: Some(1),
            max_i64: Some(500),
            required: true,
            ..ArgConstraint::default()
        },
    );
    policy.register_method(MethodPolicy {
        protocol: L7Protocol::Http,
        route: "POST /v1/payments".to_string(),
        action_name: "http:POST:/v1/payments".to_string(),
        resource_uri: "https://api.internal/v1/payments".to_string(),
        side_effect: SideEffectLevel::Reversible,
        cost: 1,
        max_body_bytes: 1024,
        arg_constraints: constraints,
        description: None,
    });

    let (certs, key, client_tls) = generate_self_signed_tls();
    let server_tls = build_tls_server_config(certs, key).expect("build server TLS config");
    let gateway = SemanticL7Gateway::new(GatewayConfig {
        network: Arc::new(penumbra_hal_net::HostNetwork),
        upstream_addr,
        authority: authority.clone(),
        policy,
        proto_registry: ProtoRegistry::new(),
    });
    let handle = gateway
        .spawn_tls(
            "127.0.0.1:0".parse().expect("addr"),
            server_tls,
            cancel.clone(),
        )
        .await
        .expect("spawn TLS gateway");

    let manifest = CapabilityManifest {
        task_name: "http-agent".to_string(),
        justification: "Small payments".to_string(),
        requested_subject: "agent-http".to_string(),
        requested_actions: BTreeSet::from(["http:POST:/v1/payments".to_string()]),
        resource_prefix: "https://api.internal/".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 1,
    };
    let token = authority.approve_manifest(&manifest);
    let cap_hdr = encode_capability_header(&token).expect("encode header");

    // 1. Over-limit argument is rejected BEFORE hitting upstream.
    let over_req = Request::builder()
        .method("POST")
        .uri("/v1/payments")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(HEADER_CAPABILITY_TOKEN, &cap_hdr)
        .header(HEADER_CALLER_SUBJECT, "agent-http")
        .body(Full::new(Bytes::from(json!({ "amount": 999 }).to_string())))
        .expect("build req");
    let over_resp = send_tls_http1(handle.local_addr, Arc::clone(&client_tls), over_req).await;
    assert_eq!(over_resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 2. Missing capability header -> 401, upstream untouched.
    let unauth_req = Request::builder()
        .method("POST")
        .uri("/v1/payments")
        .header("host", "localhost")
        .body(Full::new(Bytes::from(json!({ "amount": 100 }).to_string())))
        .expect("build req");
    let unauth_resp = send_tls_http1(handle.local_addr, Arc::clone(&client_tls), unauth_req).await;
    assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 3. Valid request passes TLS termination, reaches upstream, and strips capability header.
    let ok_req = Request::builder()
        .method("POST")
        .uri("/v1/payments")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(HEADER_CAPABILITY_TOKEN, &cap_hdr)
        .header(HEADER_CALLER_SUBJECT, "agent-http")
        .body(Full::new(Bytes::from(json!({ "amount": 250 }).to_string())))
        .expect("build req");
    let ok_resp = send_tls_http1(handle.local_addr, Arc::clone(&client_tls), ok_req).await;
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        saw_cap_header.load(Ordering::SeqCst),
        0,
        "capability token header must never leak to upstream"
    );

    // 4. Second request exceeds token budget (max_effect_budget = 1) -> 429 Too Many Requests.
    let budget_req = Request::builder()
        .method("POST")
        .uri("/v1/payments")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(HEADER_CAPABILITY_TOKEN, &cap_hdr)
        .header(HEADER_CALLER_SUBJECT, "agent-http")
        .body(Full::new(Bytes::from(json!({ "amount": 100 }).to_string())))
        .expect("build req");
    let budget_resp = send_tls_http1(handle.local_addr, Arc::clone(&client_tls), budget_req).await;
    assert_eq!(budget_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    handle.shutdown().await;
}

#[cfg_attr(miri, ignore = "uses tokio TCP/TLS sockets")]
#[tokio::test]
async fn tls_grpc_http2_gateway_inspects_protobuf_payload_before_forwarding() {
    let cancel = CancellationToken::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let saw_cap_header = Arc::new(AtomicUsize::new(0));
    let upstream_addr = spawn_mock_upstream(
        Arc::clone(&hits),
        Arc::clone(&saw_cap_header),
        cancel.clone(),
    )
    .await;

    let mut proto_registry = ProtoRegistry::new();
    proto_registry
        .register_proto_str(TEST_PROTO)
        .expect("register test proto");

    let authority =
        CapabilityAuthority::new("penumbra-kernel", [0x22u8; 32], penumbra_hal::env::system());
    let mut policy = L7PolicyEngine::new();
    let mut constraints = BTreeMap::new();
    constraints.insert(
        "amount_cents".to_string(),
        ArgConstraint {
            min_i64: Some(1),
            max_i64: Some(2000),
            required: true,
            ..ArgConstraint::default()
        },
    );
    policy.register_method(MethodPolicy {
        protocol: L7Protocol::Grpc,
        route: "/payments.PaymentService/Charge".to_string(),
        action_name: "grpc:/payments.PaymentService/Charge".to_string(),
        resource_uri: "https://grpc.internal/payments.PaymentService/Charge".to_string(),
        side_effect: SideEffectLevel::Irreversible,
        cost: 1,
        max_body_bytes: 2048,
        arg_constraints: constraints,
        description: None,
    });

    let (certs, key, client_tls) = generate_self_signed_tls();
    let server_tls = build_tls_server_config(certs, key).expect("build server TLS config");
    let gateway = SemanticL7Gateway::new(GatewayConfig {
        network: Arc::new(penumbra_hal_net::HostNetwork),
        upstream_addr,
        authority: authority.clone(),
        policy,
        proto_registry: proto_registry.clone(),
    });
    let handle = gateway
        .spawn_tls(
            "127.0.0.1:0".parse().expect("addr"),
            server_tls,
            cancel.clone(),
        )
        .await
        .expect("spawn TLS gateway");

    let manifest = CapabilityManifest {
        task_name: "grpc-agent".to_string(),
        justification: "Execute gRPC charges".to_string(),
        requested_subject: "agent-grpc".to_string(),
        requested_actions: BTreeSet::from(["grpc:/payments.PaymentService/Charge".to_string()]),
        resource_prefix: "https://grpc.internal/".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 5,
    };
    let token = authority.approve_manifest(&manifest);
    let cap_hdr = encode_capability_header(&token).expect("encode header");

    // 1. Protobuf payload with amount_cents = 9999 (> 2000) -> rejected with grpc-status: 3.
    let over_proto = encode_json_to_protobuf(
        &json!({ "amount_cents": 9999, "currency": "USD" }),
        "payments.ChargeRequest",
        &proto_registry,
    )
    .expect("encode over-limit protobuf");
    let over_frame = encode_grpc_frame(&over_proto).expect("frame");
    let over_req = Request::builder()
        .method("POST")
        .uri("https://localhost/payments.PaymentService/Charge")
        .header("content-type", "application/grpc")
        .header(HEADER_CAPABILITY_TOKEN, &cap_hdr)
        .header(HEADER_CALLER_SUBJECT, "agent-grpc")
        .body(Full::new(Bytes::from(over_frame)))
        .expect("build gRPC req");
    let over_resp = send_tls_http2(handle.local_addr, Arc::clone(&client_tls), over_req).await;
    assert_eq!(
        over_resp
            .headers()
            .get("grpc-status")
            .and_then(|v| v.to_str().ok()),
        Some("3"),
        "over-limit protobuf must fail with INVALID_ARGUMENT (3)"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 2. Compressed gRPC frame is rejected fail-closed with grpc-status: 3.
    let ok_proto = encode_json_to_protobuf(
        &json!({ "amount_cents": 1500, "currency": "USD" }),
        "payments.ChargeRequest",
        &proto_registry,
    )
    .expect("encode valid protobuf");
    let mut compressed_frame = encode_grpc_frame(&ok_proto).expect("frame");
    compressed_frame[0] = 1;
    let comp_req = Request::builder()
        .method("POST")
        .uri("https://localhost/payments.PaymentService/Charge")
        .header("content-type", "application/grpc")
        .header(HEADER_CAPABILITY_TOKEN, &cap_hdr)
        .header(HEADER_CALLER_SUBJECT, "agent-grpc")
        .body(Full::new(Bytes::from(compressed_frame)))
        .expect("build compressed gRPC req");
    let comp_resp = send_tls_http2(handle.local_addr, Arc::clone(&client_tls), comp_req).await;
    assert_eq!(
        comp_resp
            .headers()
            .get("grpc-status")
            .and_then(|v| v.to_str().ok()),
        Some("3")
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 3. Valid uncompressed gRPC frame within limit -> forwarded over HTTP/2, grpc-status: 0.
    let ok_frame = encode_grpc_frame(&ok_proto).expect("frame");
    let ok_req = Request::builder()
        .method("POST")
        .uri("https://localhost/payments.PaymentService/Charge")
        .header("content-type", "application/grpc")
        .header(HEADER_CAPABILITY_TOKEN, &cap_hdr)
        .header(HEADER_CALLER_SUBJECT, "agent-grpc")
        .body(Full::new(Bytes::from(ok_frame)))
        .expect("build valid gRPC req");
    let ok_resp = send_tls_http2(handle.local_addr, Arc::clone(&client_tls), ok_req).await;
    assert_eq!(
        ok_resp
            .headers()
            .get("grpc-status")
            .and_then(|v| v.to_str().ok()),
        Some("0")
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(saw_cap_header.load(Ordering::SeqCst), 0);

    handle.shutdown().await;
}
