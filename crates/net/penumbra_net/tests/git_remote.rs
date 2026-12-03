//! The host's Smart HTTP Git remote against an in-process HTTP server (ADR-0082): the protocol
//! round trip over HTTP and TLS, credential application, and what must never leak or be followed.
//! Uses tokio, so not run under Miri.

use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use penumbra_git::client::{PushRequest, fetch, push};
use penumbra_git::memory::MemoryGitServer;
use penumbra_git::object::{
    CommitData, ObjectId, ObjectKind, RawObject, Signature, TreeEntry, encode_tree, mode,
};
use penumbra_git::{GitError, GitRemote, GitService};
use penumbra_net::{GitCredential, GitRemoteRule, Secret, SmartHttpRemote, TlsSettings};
use penumbra_transport::memory::MemoryNetwork;
use penumbra_transport::{StreamListener, StreamNetwork};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio_rustls::TlsAcceptor;

const REPO_PATH: &str = "/owner/repo.git";
const TOKEN: &str = "ghp_super_secret_token_value";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Behavior {
    Normal,
    /// Answer every request with a redirect.
    Redirect,
    /// Answer with an HTML page and 200 (a captive portal or a sign-in page).
    Html,
    /// Answer with a body larger than any sane limit.
    Huge,
    /// Never answer.
    Hang,
}

async fn handle(
    request: Request<Incoming>,
    repo: Arc<MemoryGitServer>,
    expect_auth: Option<String>,
    behavior: Behavior,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let respond = |status: StatusCode, content_type: &str, body: Vec<u8>| {
        Ok(Response::builder()
            .status(status)
            .header(CONTENT_TYPE, content_type)
            .body(Full::new(Bytes::from(body)))
            .expect("response"))
    };
    match behavior {
        Behavior::Redirect => {
            return Ok(Response::builder()
                .status(StatusCode::FOUND)
                .header("location", "https://elsewhere.example/repo.git")
                .body(Full::new(Bytes::new()))
                .expect("response"));
        }
        Behavior::Html => {
            return respond(
                StatusCode::OK,
                "text/html",
                b"<html>sign in</html>".to_vec(),
            );
        }
        Behavior::Huge => {
            return respond(
                StatusCode::OK,
                "application/x-git-upload-pack-advertisement",
                vec![b'0'; 4096],
            );
        }
        Behavior::Hang => {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        Behavior::Normal => {}
    }
    let auth = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if auth != expect_auth {
        return respond(
            StatusCode::UNAUTHORIZED,
            "text/html",
            format!("<html>bad credentials: {}</html>", auth.unwrap_or_default()).into_bytes(),
        );
    }
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_string();
    let Some(rest) = path.strip_prefix(REPO_PATH) else {
        return respond(
            StatusCode::NOT_FOUND,
            "text/plain",
            b"no such repo".to_vec(),
        );
    };
    let service = |name: &str| match name {
        "git-upload-pack" => Some(GitService::UploadPack),
        "git-receive-pack" => Some(GitService::ReceivePack),
        _ => None,
    };
    if parts.method == Method::GET && rest == "/info/refs" {
        let query = parts.uri.query().unwrap_or_default();
        let Some(service) = query.strip_prefix("service=").and_then(service) else {
            return respond(StatusCode::BAD_REQUEST, "text/plain", b"service?".to_vec());
        };
        return match repo.advertise("origin", service).await {
            Ok(bytes) => respond(
                StatusCode::OK,
                &format!("application/x-{}-advertisement", service.name()),
                bytes,
            ),
            Err(e) => respond(
                StatusCode::INTERNAL_SERVER_ERROR,
                "text/plain",
                e.to_string().into_bytes(),
            ),
        };
    }
    if parts.method == Method::POST {
        if let Some(service) = rest.strip_prefix('/').and_then(service) {
            let body = body.collect().await.expect("request body").to_bytes();
            return match repo.rpc("origin", service, body.to_vec()).await {
                Ok(bytes) => respond(
                    StatusCode::OK,
                    &format!("application/x-{}-result", service.name()),
                    bytes,
                ),
                Err(e) => respond(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "text/plain",
                    e.to_string().into_bytes(),
                ),
            };
        }
    }
    respond(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec())
}

struct TestServer {
    network: Arc<MemoryNetwork>,
    addr: SocketAddr,
    repo: Arc<MemoryGitServer>,
}

async fn start(
    expect_auth: Option<String>,
    behavior: Behavior,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> TestServer {
    let network = Arc::new(MemoryNetwork::new());
    let repo = Arc::new(MemoryGitServer::new("origin"));
    let listener: Box<dyn StreamListener> = network
        .listen("127.0.0.1:0".parse().expect("addr"))
        .await
        .expect("listen");
    let addr = listener.local_addr();
    let served = repo.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let repo = served.clone();
            let expect_auth = expect_auth.clone();
            let tls = tls.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    handle(request, repo.clone(), expect_auth.clone(), behavior)
                });
                let result = match tls {
                    Some(config) => {
                        let Ok(stream) = TlsAcceptor::from(config).accept(stream).await else {
                            return;
                        };
                        hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await
                    }
                    None => {
                        hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await
                    }
                };
                let _ = result;
            });
        }
    });
    TestServer {
        network,
        addr,
        repo,
    }
}

fn remote_for(server: &TestServer, rule: GitRemoteRule) -> SmartHttpRemote {
    SmartHttpRemote::new(
        server.network.clone(),
        BTreeMap::from([("origin".to_string(), rule)]),
    )
}

fn plain_rule(server: &TestServer) -> GitRemoteRule {
    GitRemoteRule::new(server.addr, "git.example.test", REPO_PATH)
}

fn commit_with(file: &[u8], parent: Option<ObjectId>) -> (ObjectId, Vec<RawObject>) {
    let blob = RawObject::new(ObjectKind::Blob, file.to_vec());
    let tree = RawObject::new(
        ObjectKind::Tree,
        encode_tree(&[TreeEntry {
            mode: mode::FILE,
            name: b"f".to_vec(),
            id: blob.id(),
        }]),
    );
    let sig = Signature {
        name: "T".into(),
        email: "t@example.com".into(),
        time: 1,
        zone: "+0000".into(),
    };
    let commit = CommitData {
        tree: tree.id(),
        parents: parent.into_iter().collect(),
        author: sig.clone(),
        committer: sig,
        message: b"m\n".to_vec(),
    }
    .to_object();
    (commit.id(), vec![blob, tree, commit])
}

fn push_request(expected: Option<ObjectId>, tip: ObjectId, objects: Vec<RawObject>) -> PushRequest {
    PushRequest {
        remote: "origin".into(),
        ref_name: "refs/heads/main".into(),
        expected,
        new_tip: tip,
        objects,
    }
}

fn basic(user: &str, password: &str) -> GitCredential {
    GitCredential::Basic {
        user: user.to_string(),
        password: Secret::new(password),
    }
}

fn basic_header(user: &str, password: &str) -> String {
    use base64::Engine as _;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn push_and_fetch_over_http_with_a_credential() {
    let server = start(
        Some(basic_header("x-access-token", TOKEN)),
        Behavior::Normal,
        None,
    )
    .await;
    let remote = remote_for(
        &server,
        plain_rule(&server).with_credential(basic("x-access-token", TOKEN)),
    );

    let (c1, objects) = commit_with(b"one", None);
    push(&remote, push_request(None, c1, objects))
        .await
        .expect("push");
    assert_eq!(server.repo.ref_value("refs/heads/main"), Some(c1));

    let fetched = fetch(&remote, "origin", "refs/heads/main", None)
        .await
        .expect("fetch")
        .expect("something to fetch");
    assert_eq!(fetched.tip, c1);
    assert_eq!(fetched.objects.len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn bearer_credentials_are_applied_too() {
    let server = start(Some(format!("Bearer {TOKEN}")), Behavior::Normal, None).await;
    let rule = plain_rule(&server).with_credential(GitCredential::Bearer(Secret::new(TOKEN)));
    let remote = remote_for(&server, rule);
    let advert = remote
        .advertise("origin", GitService::UploadPack)
        .await
        .expect("advertise");
    assert!(!advert.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn bad_credentials_fail_without_echoing_anything() {
    let server = start(
        Some(basic_header("x-access-token", TOKEN)),
        Behavior::Normal,
        None,
    )
    .await;
    let wrong = "ghp_the_wrong_token";
    let remote = remote_for(
        &server,
        plain_rule(&server).with_credential(basic("x-access-token", wrong)),
    );
    let err = remote
        .advertise("origin", GitService::ReceivePack)
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(matches!(err, GitError::Remote(_)), "{text}");
    assert!(text.contains("401"), "{text}");
    assert!(
        !text.contains(wrong),
        "the token must not appear in an error: {text}"
    );
    assert!(!text.contains(TOKEN), "{text}");
    assert!(
        !text.contains("bad credentials"),
        "the response body is not echoed: {text}"
    );

    // No credential at all is refused the same way.
    let anonymous = remote_for(&server, plain_rule(&server));
    assert!(
        anonymous
            .advertise("origin", GitService::UploadPack)
            .await
            .is_err()
    );
}

#[test]
fn credentials_have_a_redacted_debug() {
    let credential = basic("user", TOKEN);
    let text = format!("{credential:?} {:?}", Secret::new(TOKEN));
    assert!(!text.contains(TOKEN), "{text}");
    let rule = GitRemoteRule::new("127.0.0.1:1".parse().expect("addr"), "h", "/r.git")
        .with_credential(GitCredential::Bearer(Secret::new(TOKEN)));
    assert!(!format!("{rule:?}").contains(TOKEN));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn redirects_are_not_followed_and_html_is_not_a_git_response() {
    let redirect = start(None, Behavior::Redirect, None).await;
    let remote = remote_for(
        &redirect,
        plain_rule(&redirect).with_credential(basic("u", TOKEN)),
    );
    let err = remote
        .advertise("origin", GitService::UploadPack)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("redirect"), "{err}");
    assert!(!err.to_string().contains("elsewhere.example"), "{err}");

    let html = start(None, Behavior::Html, None).await;
    let remote = remote_for(&html, plain_rule(&html));
    let err = remote
        .advertise("origin", GitService::UploadPack)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("did not answer with a Git response"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn oversized_responses_and_hangs_are_cut_off() {
    let huge = start(None, Behavior::Huge, None).await;
    let mut rule = plain_rule(&huge);
    rule.max_response_bytes = 1024;
    let err = remote_for(&huge, rule)
        .advertise("origin", GitService::UploadPack)
        .await
        .unwrap_err();
    assert!(matches!(err, GitError::Limit(_)), "{err}");

    let hang = start(None, Behavior::Hang, None).await;
    let mut rule = plain_rule(&hang);
    rule.timeout = Duration::from_millis(200);
    let err = remote_for(&hang, rule)
        .advertise("origin", GitService::UploadPack)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn unknown_aliases_and_unreachable_hosts_are_refused() {
    let server = start(None, Behavior::Normal, None).await;
    let remote = remote_for(&server, plain_rule(&server));
    let err = remote
        .advertise("elsewhere", GitService::UploadPack)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not configured"), "{err}");

    let mut dead = plain_rule(&server);
    dead.addr = "127.0.0.1:9".parse().expect("addr");
    let err = remote_for(&server, dead)
        .advertise("origin", GitService::UploadPack)
        .await
        .unwrap_err();
    assert!(matches!(err, GitError::Transport(_)), "{err}");
}

fn tls_pair() -> (Arc<rustls::ServerConfig>, TlsSettings) {
    let certified =
        rcgen::generate_simple_self_signed(vec!["git.example.test".to_string()]).expect("cert");
    let cert: CertificateDer<'static> = certified.cert.der().clone();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .expect("server config");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).expect("root");
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    (
        Arc::new(server),
        TlsSettings {
            server_name: ServerName::try_from("git.example.test").expect("name"),
            config: Arc::new(client),
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn https_works_and_a_wrong_server_certificate_is_refused() {
    let (server_config, client_tls) = tls_pair();
    let server = start(
        Some(format!("Bearer {TOKEN}")),
        Behavior::Normal,
        Some(server_config),
    )
    .await;
    let rule = plain_rule(&server)
        .with_tls(client_tls)
        .with_credential(GitCredential::Bearer(Secret::new(TOKEN)));
    let remote = remote_for(&server, rule);
    let (c1, objects) = commit_with(b"tls", None);
    push(&remote, push_request(None, c1, objects))
        .await
        .expect("push over TLS");
    assert_eq!(server.repo.ref_value("refs/heads/main"), Some(c1));

    // A client that trusts a different CA must not talk to (or send a credential to) this server.
    let (_, other_tls) = tls_pair();
    let rule = plain_rule(&server)
        .with_tls(other_tls)
        .with_credential(GitCredential::Bearer(Secret::new(TOKEN)));
    let err = remote_for(&server, rule)
        .advertise("origin", GitService::UploadPack)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("TLS handshake failed"), "{err}");
}
