//! A guest SDK talking to the host proxy over a byte channel, against a real store.
//! Uses tokio threads, so it is not run under Miri.

use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, Caveat, SideEffectLevel,
};
use penumbra_demo::WorkspaceDomain;
use penumbra_guest_abi::codes::{
    HOST_RC_CAPABILITY_DENIED, HOST_RC_GUARD_FAILED, HOST_RC_PARSE_ERROR, HOST_RC_UNKNOWN_METHOD,
};
use penumbra_guest_abi::wire::{Request, decode_response, encode_request};
use penumbra_guest_abi::{
    GuestProxy, GuestSdk, GuestTransport, McpGateway, SdkError, TransportError,
};
use penumbra_store::OsCoreStore;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

type Exchange = (Vec<u8>, oneshot::Sender<Vec<u8>>);

/// The guest's end of the channel: a blocking round trip.
struct ChannelTransport(mpsc::UnboundedSender<Exchange>);

impl GuestTransport for ChannelTransport {
    fn round_trip(&mut self, request: &[u8]) -> Result<Vec<u8>, TransportError> {
        let (tx, rx) = oneshot::channel();
        self.0
            .send((request.to_vec(), tx))
            .map_err(|_| TransportError("host went away".into()))?;
        rx.blocking_recv()
            .map_err(|_| TransportError("no reply".into()))
    }
}

fn manifest(max: SideEffectLevel) -> CapabilityManifest {
    CapabilityManifest {
        task_name: "Guest ABI Test".to_string(),
        justification: "Exercise the guest ABI".to_string(),
        requested_subject: "guest-bot".to_string(),
        requested_actions: [
            "workspace.inspect_summary",
            "workspace.add_task",
            "workspace.toggle_task",
            "workspace.set_release_note",
            "workspace.publish_release",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: max,
        ttl_ms: 60_000,
        max_effect_budget: 10,
    }
}

struct Host {
    sender: mpsc::UnboundedSender<Exchange>,
    server: tokio::task::JoinHandle<GuestProxy<WorkspaceDomain>>,
}

/// Starts a proxy serving one guest and returns the guest's transport.
fn start(token_for: impl FnOnce(CapabilityToken) -> CapabilityToken) -> Host {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (handle, _task) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let token = token_for(auth.approve_manifest(&manifest(SideEffectLevel::Irreversible)));
    let gateway = McpGateway::new("guest-bot".into(), token, None, handle);
    let mut proxy = GuestProxy::new(gateway);
    let (sender, mut rx) = mpsc::unbounded_channel::<Exchange>();
    let server = tokio::spawn(async move {
        while let Some((request, reply)) = rx.recv().await {
            let response = proxy.handle(&request).await;
            let _ = reply.send(response);
        }
        proxy
    });
    Host { sender, server }
}

const NOTE: &str = r#"{"note":"from-guest"}"#;
const PUBLISH: &str = r#"{"version":"3.0.0","target_endpoint":"https://edge"}"#;

#[tokio::test]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_reversible_call_is_isolated_in_a_branch_and_readable() {
    let host = start(|t| t);
    let mut sdk = GuestSdk::new(ChannelTransport(host.sender.clone()));
    let (reply, state) = tokio::task::spawn_blocking(move || {
        let reply = sdk
            .dispatch_action("workspace.set_release_note", NOTE)
            .expect("dispatch");
        let state = sdk.read_state().expect("state");
        (reply, state)
    })
    .await
    .expect("guest thread");

    assert!(!reply.awaiting_approval);
    assert!(
        reply.outcome_json.contains("IsolatedInShadow"),
        "{}",
        reply.outcome_json
    );
    // The draft in the guest's branch is visible to the guest; Main is untouched.
    assert!(
        state.contains("from-guest") && state.contains("branch_id"),
        "{state}"
    );

    drop(host.sender);
    let proxy = host.server.await.expect("server");
    assert!(proxy.gateway().active_branch().is_some());
    assert_eq!(proxy.gateway().dispatched_count(), 1);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn an_irreversible_call_freezes_the_branch_and_awaits_approval() {
    let host = start(|t| t);
    let mut sdk = GuestSdk::new(ChannelTransport(host.sender.clone()));
    let (guarded, reply) = tokio::task::spawn_blocking(move || {
        // The guard is evaluated on the host: publishing is refused until the draft qualifies.
        let guarded = sdk
            .dispatch_action("workspace.publish_release", PUBLISH)
            .expect_err("guard");
        sdk.dispatch_action("workspace.set_release_note", NOTE)
            .expect("note");
        sdk.dispatch_action("workspace.add_task", r#"{"id":"t1","title":"ship"}"#)
            .expect("add");
        sdk.dispatch_action("workspace.toggle_task", r#"{"id":"t1","completed":true}"#)
            .expect("toggle");
        let reply = sdk
            .dispatch_action("workspace.publish_release", PUBLISH)
            .expect("publish");
        (guarded, reply)
    })
    .await
    .expect("guest thread");

    match guarded {
        SdkError::Host(e) => assert_eq!(e.code, HOST_RC_GUARD_FAILED, "{e:?}"),
        other => panic!("expected a guard failure, got {other:?}"),
    }
    assert!(reply.awaiting_approval);
    assert!(
        reply.outcome_json.contains("AwaitingApproval"),
        "{}",
        reply.outcome_json
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_narrowed_token_is_enforced_on_the_host_not_by_the_guest() {
    let host = start(|t| {
        t.attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
            .expect("attenuate")
    });
    let mut sdk = GuestSdk::new(ChannelTransport(host.sender.clone()));
    let err = tokio::task::spawn_blocking(move || {
        sdk.dispatch_action("workspace.set_release_note", NOTE)
            .expect_err("denied")
    })
    .await
    .expect("guest thread");
    match err {
        SdkError::Host(e) => assert_eq!(e.code, HOST_RC_CAPABILITY_DENIED, "{e:?}"),
        other => panic!("expected a host error, got {other:?}"),
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn bad_arguments_and_unknown_tools_are_parse_errors() {
    let host = start(|t| t);
    let mut sdk = GuestSdk::new(ChannelTransport(host.sender.clone()));
    let (bad_json, bad_tool) = tokio::task::spawn_blocking(move || {
        (
            sdk.dispatch_action("workspace.set_release_note", "{not json")
                .expect_err("bad json"),
            sdk.dispatch_action("no.such.tool", "{}")
                .expect_err("bad tool"),
        )
    })
    .await
    .expect("guest thread");
    for err in [bad_json, bad_tool] {
        match err {
            SdkError::Host(e) => assert_eq!(e.code, HOST_RC_PARSE_ERROR, "{e:?}"),
            other => panic!("expected a host error, got {other:?}"),
        }
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_hostile_guest_cannot_stop_the_proxy() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (handle, _task) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let token = auth.approve_manifest(&manifest(SideEffectLevel::Reversible));
    let mut proxy = GuestProxy::new(McpGateway::new("guest-bot".into(), token, None, handle));

    // Garbage: an error response with request id 0, never a panic.
    let (id, out) = decode_response(&proxy.handle(b"\xff\xff garbage").await).expect("response");
    assert_eq!(id, 0);
    assert_eq!(out.expect_err("error").code, HOST_RC_PARSE_ERROR);

    // A response sent as a request.
    let wrong = penumbra_guest_abi::wire::encode_ok(5, b"");
    let (_, out) = decode_response(&proxy.handle(&wrong).await).expect("response");
    assert_eq!(out.expect_err("error").code, HOST_RC_PARSE_ERROR);

    // An unknown method keeps its request id.
    let unknown = {
        use capnp::message::Builder;
        use penumbra_guest_abi::wire::WIRE_VERSION;
        use penumbra_ipc::ipc_capnp::message;
        let mut b = Builder::new_default();
        let mut m = b.init_root::<message::Builder<'_>>();
        m.set_request_id(77);
        m.set_endpoint(WIRE_VERSION);
        let mut r = m.init_body().init_request();
        r.set_method("fs.read");
        r.set_payload(b"");
        capnp::serialize::write_message_to_words(&b)
    };
    let (id, out) = decode_response(&proxy.handle(&unknown).await).expect("response");
    assert_eq!(id, 77);
    assert_eq!(out.expect_err("error").code, HOST_RC_UNKNOWN_METHOD);

    // An unsupported wire version is rejected cleanly with HOST_RC_UNSUPPORTED_VERSION.
    let wrong_ver = {
        use capnp::message::Builder;
        use penumbra_ipc::ipc_capnp::message;
        let mut b = Builder::new_default();
        let mut m = b.init_root::<message::Builder<'_>>();
        m.set_request_id(78);
        m.set_endpoint(99);
        let mut r = m.init_body().init_request();
        r.set_method("mcp.read-state");
        r.set_payload(b"");
        capnp::serialize::write_message_to_words(&b)
    };
    let (_, out) = decode_response(&proxy.handle(&wrong_ver).await).expect("response");
    assert_eq!(
        out.expect_err("error").code,
        penumbra_guest_abi::codes::HOST_RC_UNSUPPORTED_VERSION
    );

    // The proxy still serves valid requests afterwards.
    let (id, out) =
        decode_response(&proxy.handle(&encode_request(8, &Request::ReadState)).await).expect("ok");
    assert_eq!(id, 8);
    assert!(out.is_ok());
}

#[tokio::test]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn the_token_is_not_in_the_gateway_debug_output() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (handle, _task) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let token = auth.approve_manifest(&manifest(SideEffectLevel::Reversible));
    let token_text = format!("{token:?}");
    let proxy = GuestProxy::new(McpGateway::new("guest-bot".into(), token, None, handle));
    let shown = format!("{proxy:?}");
    assert!(!shown.contains(&token_text), "{shown}");
    assert!(!shown.contains("signature"), "{shown}");
}
