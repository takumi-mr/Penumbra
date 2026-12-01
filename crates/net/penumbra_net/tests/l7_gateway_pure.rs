use penumbra_capability::{CapabilityAuthority, CapabilityError, Caveat, SideEffectLevel};
use penumbra_net::{
    ArgConstraint, GatewayError, L7CheckRequest, L7PolicyEngine, L7Protocol, MethodPolicy,
    ProtoParseError, ProtoRegistry, WireError, decode_grpc_frame, decode_protobuf_to_json,
    encode_grpc_frame, encode_json_to_protobuf, generate_mcp_tools, parse_proto,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

const SAMPLE_PROTO: &str = r#"
syntax = "proto3";
package payments.v1;

// Currency supported by the payment gateway.
enum Currency {
  CURRENCY_UNSPECIFIED = 0;
  USD = 1;
  JPY = 2;
}

message Recipient {
  string email = 1;
  string account_id = 2;
}

message ChargeRequest {
  // Amount in minor currency units.
  int64 amount_cents = 1;
  Currency currency = 2;
  Recipient recipient = 3;
  repeated string tags = 4;
  map<string, string> metadata = 5;
  optional bool dry_run = 6;
  sint32 priority = 7;
}

message ChargeResponse {
  string transaction_id = 1;
  bool accepted = 2;
}

message BalanceRequest {
  string account_id = 1;
}

message BalanceResponse {
  int64 balance_cents = 1;
}

// External payment service exposed via the Semantic L7 Gateway.
service PaymentService {
  // Execute a payment charge.
  rpc Charge(ChargeRequest) returns (ChargeResponse);
  // Query current account balance.
  rpc GetBalance(BalanceRequest) returns (BalanceResponse);
}
"#;

fn test_authority() -> CapabilityAuthority {
    CapabilityAuthority::new(
        "penumbra-kernel",
        [0x42u8; 32],
        penumbra_capability::env::Environment::deterministic(1, 1_700_000_000_000).0,
    )
}

fn build_payment_policy() -> L7PolicyEngine {
    let mut engine = L7PolicyEngine::new();

    let mut charge_constraints = BTreeMap::new();
    charge_constraints.insert(
        "amount_cents".to_string(),
        ArgConstraint {
            min_i64: Some(1),
            max_i64: Some(10_000),
            required: true,
            ..ArgConstraint::default()
        },
    );
    charge_constraints.insert(
        "currency".to_string(),
        ArgConstraint {
            allowed_values: Some(BTreeSet::from(["USD".to_string(), "JPY".to_string()])),
            required: true,
            ..ArgConstraint::default()
        },
    );
    charge_constraints.insert(
        "recipient.email".to_string(),
        ArgConstraint {
            max_string_len: Some(64),
            required_prefix: Some("billing@".to_string()),
            required: true,
            ..ArgConstraint::default()
        },
    );
    charge_constraints.insert(
        "tags".to_string(),
        ArgConstraint {
            max_array_len: Some(3),
            ..ArgConstraint::default()
        },
    );

    engine.register_method(MethodPolicy {
        protocol: L7Protocol::Grpc,
        route: "/payments.v1.PaymentService/Charge".to_string(),
        action_name: "grpc:/payments.v1.PaymentService/Charge".to_string(),
        resource_uri: "https://payments.internal/payments.v1.PaymentService/Charge".to_string(),
        side_effect: SideEffectLevel::Irreversible,
        cost: 2,
        max_body_bytes: 4096,
        arg_constraints: charge_constraints,
        description: Some("Charge a verified recipient within policy bounds".to_string()),
    });

    engine.register_method(MethodPolicy {
        protocol: L7Protocol::Grpc,
        route: "/payments.v1.PaymentService/GetBalance".to_string(),
        action_name: "grpc:/payments.v1.PaymentService/GetBalance".to_string(),
        resource_uri: "https://payments.internal/payments.v1.PaymentService/GetBalance".to_string(),
        side_effect: SideEffectLevel::ReadOnly,
        cost: 0,
        max_body_bytes: 1024,
        arg_constraints: BTreeMap::new(),
        description: None,
    });

    engine
}

#[test]
fn proto_parser_extracts_services_messages_enums_and_maps() {
    let file = parse_proto(SAMPLE_PROTO).expect("sample proto should parse");
    assert_eq!(file.package.as_deref(), Some("payments.v1"));
    assert_eq!(file.services.len(), 1);
    assert_eq!(file.services[0].methods.len(), 2);
    assert_eq!(file.enums.len(), 1);
    assert_eq!(file.messages.len(), 5);

    let mut reg = ProtoRegistry::new();
    reg.register_file(&file);
    let rpc = reg
        .get_rpc("/payments.v1.PaymentService/Charge")
        .expect("Charge RPC registered");
    assert_eq!(rpc.input_type_qualified, "payments.v1.ChargeRequest");
    assert_eq!(rpc.output_type_qualified, "payments.v1.ChargeResponse");
    assert!(
        rpc.method
            .doc
            .as_deref()
            .is_some_and(|d| d.contains("Execute a payment charge"))
    );
}

#[test]
fn proto_parser_rejects_malformed_field_number_and_eof() {
    let bad_num = "syntax = \"proto3\"; message Bad { string name = abc; }";
    let err = parse_proto(bad_num).expect_err("invalid field number must fail");
    assert!(matches!(err, ProtoParseError::InvalidFieldNumber { .. }));

    let eof = "syntax = \"proto3\"; service Broken { rpc Ping(A) returns (B)";
    let err = parse_proto(eof).expect_err("unterminated service must fail");
    assert!(matches!(err, ProtoParseError::UnexpectedEof { .. }));
}

#[test]
fn protobuf_wire_roundtrip_and_grpc_frame_validation() {
    let mut reg = ProtoRegistry::new();
    reg.register_proto_str(SAMPLE_PROTO)
        .expect("register proto");

    let original = json!({
        "amount_cents": 2500,
        "currency": "USD",
        "recipient": {
            "email": "billing@acme.example",
            "account_id": "acct-01"
        },
        "tags": ["invoice", "q4"],
        "metadata": {
            "env": "prod",
            "region": "us"
        },
        "dry_run": true,
        "priority": -5
    });

    let encoded = encode_json_to_protobuf(&original, "payments.v1.ChargeRequest", &reg)
        .expect("encode protobuf");
    let frame = encode_grpc_frame(&encoded).expect("encode gRPC frame");
    let decoded_frame = decode_grpc_frame(&frame).expect("decode gRPC frame");
    assert!(!decoded_frame.compressed);

    let decoded_json =
        decode_protobuf_to_json(&decoded_frame.payload, "payments.v1.ChargeRequest", &reg)
            .expect("decode protobuf");
    assert_eq!(decoded_json, original);

    // Compressed gRPC frame must be rejected fail-closed.
    let mut compressed = frame.clone();
    compressed[0] = 1;
    assert_eq!(
        decode_grpc_frame(&compressed),
        Err(WireError::CompressedFrameUnsupported)
    );

    // Truncated frame must be rejected.
    assert!(matches!(
        decode_grpc_frame(&frame[..3]),
        Err(WireError::FrameTooShort { actual: 3 })
    ));
}

#[test]
fn policy_engine_enforces_capability_and_argument_limits() {
    let authority = test_authority();
    let mut engine = build_payment_policy();
    let now_ms = 1_700_000_000_000;

    let token = authority.mint(
        "agent-1",
        BTreeSet::from([
            "grpc:/payments.v1.PaymentService/Charge".to_string(),
            "grpc:/payments.v1.PaymentService/GetBalance".to_string(),
        ]),
        "https://payments.internal/",
        SideEffectLevel::Irreversible,
        now_ms + 60_000,
        4,
    );

    let valid_args = json!({
        "amount_cents": 5000,
        "currency": "USD",
        "recipient": { "email": "billing@vendor.example" },
        "tags": ["a", "b"]
    });

    // 1. Valid call passes.
    let auth = engine
        .authorize(
            &authority,
            &L7CheckRequest {
                protocol: L7Protocol::Grpc,
                route: "/payments.v1.PaymentService/Charge",
                caller_subject: "agent-1",
                token: &token,
                body_bytes_len: 128,
                arguments: &valid_args,
                used_budget: 0,
                now_ms: now_ms + 100,
            },
        )
        .expect("valid request should be authorized");
    assert_eq!(auth.cost, 2);
    assert_eq!(auth.side_effect, SideEffectLevel::Irreversible);

    // 2. Unregistered route is rejected fail-closed.
    let err = engine
        .authorize(
            &authority,
            &L7CheckRequest {
                protocol: L7Protocol::Grpc,
                route: "/payments.v1.PaymentService/Refund",
                caller_subject: "agent-1",
                token: &token,
                body_bytes_len: 32,
                arguments: &valid_args,
                used_budget: 0,
                now_ms: now_ms + 100,
            },
        )
        .expect_err("unregistered route must fail");
    assert!(matches!(err, GatewayError::RouteNotAllowed { .. }));

    // 3. Body size limit exceeded.
    let err = engine
        .authorize(
            &authority,
            &L7CheckRequest {
                protocol: L7Protocol::Grpc,
                route: "/payments.v1.PaymentService/Charge",
                caller_subject: "agent-1",
                token: &token,
                body_bytes_len: 8192,
                arguments: &valid_args,
                used_budget: 0,
                now_ms: now_ms + 100,
            },
        )
        .expect_err("oversized body must fail");
    assert!(matches!(err, GatewayError::BodyTooLarge { .. }));

    // 4. Amount exceeds max_i64.
    let too_expensive = json!({
        "amount_cents": 50_000,
        "currency": "USD",
        "recipient": { "email": "billing@vendor.example" }
    });
    let err = engine
        .authorize(
            &authority,
            &L7CheckRequest {
                protocol: L7Protocol::Grpc,
                route: "/payments.v1.PaymentService/Charge",
                caller_subject: "agent-1",
                token: &token,
                body_bytes_len: 64,
                arguments: &too_expensive,
                used_budget: 0,
                now_ms: now_ms + 100,
            },
        )
        .expect_err("amount above limit must fail");
    assert!(matches!(
        err,
        GatewayError::ArgumentLimitExceeded { ref field, .. } if field == "amount_cents"
    ));

    // 5. Nested field prefix mismatch.
    let bad_email = json!({
        "amount_cents": 100,
        "currency": "USD",
        "recipient": { "email": "attacker@evil.example" }
    });
    let err = engine
        .authorize(
            &authority,
            &L7CheckRequest {
                protocol: L7Protocol::Grpc,
                route: "/payments.v1.PaymentService/Charge",
                caller_subject: "agent-1",
                token: &token,
                body_bytes_len: 64,
                arguments: &bad_email,
                used_budget: 0,
                now_ms: now_ms + 100,
            },
        )
        .expect_err("wrong email prefix must fail");
    assert!(matches!(
        err,
        GatewayError::ArgumentLimitExceeded { ref field, .. } if field == "recipient.email"
    ));

    // 6. Array length limit exceeded.
    let too_many_tags = json!({
        "amount_cents": 100,
        "currency": "USD",
        "recipient": { "email": "billing@vendor.example" },
        "tags": ["1", "2", "3", "4"]
    });
    let err = engine
        .authorize(
            &authority,
            &L7CheckRequest {
                protocol: L7Protocol::Grpc,
                route: "/payments.v1.PaymentService/Charge",
                caller_subject: "agent-1",
                token: &token,
                body_bytes_len: 64,
                arguments: &too_many_tags,
                used_budget: 0,
                now_ms: now_ms + 100,
            },
        )
        .expect_err("too many tags must fail");
    assert!(matches!(
        err,
        GatewayError::ArgumentLimitExceeded { ref field, .. } if field == "tags"
    ));

    // 7. Monotonic attenuation: widening fails, narrowing succeeds and blocks 5000.
    let widen_err = engine
        .attach_token_arg_limit(
            token.id,
            L7Protocol::Grpc,
            "/payments.v1.PaymentService/Charge",
            "amount_cents",
            ArgConstraint {
                max_i64: Some(20_000),
                ..ArgConstraint::default()
            },
        )
        .expect_err("widening max_i64 must be rejected");
    assert!(matches!(widen_err, GatewayError::InvalidAttenuation(_)));

    engine
        .attach_token_arg_limit(
            token.id,
            L7Protocol::Grpc,
            "/payments.v1.PaymentService/Charge",
            "amount_cents",
            ArgConstraint {
                max_i64: Some(1000),
                ..ArgConstraint::default()
            },
        )
        .expect("narrowing max_i64 should succeed");

    let err = engine
        .authorize(
            &authority,
            &L7CheckRequest {
                protocol: L7Protocol::Grpc,
                route: "/payments.v1.PaymentService/Charge",
                caller_subject: "agent-1",
                token: &token,
                body_bytes_len: 64,
                arguments: &valid_args,
                used_budget: 0,
                now_ms: now_ms + 100,
            },
        )
        .expect_err("narrowed token limit must block 5000");
    assert!(matches!(
        err,
        GatewayError::ArgumentLimitExceeded { ref field, .. } if field == "amount_cents"
    ));

    // 8. Tampered token is rejected cryptographically.
    let mut forged = token.clone();
    forged.max_effect_budget = 999;
    let err = engine
        .authorize(
            &authority,
            &L7CheckRequest {
                protocol: L7Protocol::Grpc,
                route: "/payments.v1.PaymentService/GetBalance",
                caller_subject: "agent-1",
                token: &forged,
                body_bytes_len: 16,
                arguments: &json!({}),
                used_budget: 0,
                now_ms: now_ms + 100,
            },
        )
        .expect_err("forged token must fail");
    assert_eq!(
        err,
        GatewayError::CapabilityDenied(CapabilityError::InvalidSignature)
    );
}

#[test]
fn proto_to_mcp_schema_embeds_limits_and_filters_by_token() {
    let mut reg = ProtoRegistry::new();
    reg.register_proto_str(SAMPLE_PROTO)
        .expect("register proto");
    let engine = build_payment_policy();
    let authority = test_authority();
    let now_ms = 1_700_000_000_000;

    let full_token = authority.mint(
        "agent-ro",
        BTreeSet::from(["*".to_string()]),
        "https://payments.internal/",
        SideEffectLevel::Irreversible,
        now_ms + 60_000,
        5,
    );
    let ro_token = full_token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
        .expect("attenuate to ReadOnly");

    let tools = generate_mcp_tools(&reg, &engine, Some(&ro_token), now_ms + 10);
    assert_eq!(tools.len(), 2);

    let charge = tools
        .iter()
        .find(|t| t.name == "grpc:/payments.v1.PaymentService/Charge")
        .expect("Charge tool present");
    assert_eq!(charge.side_effect, SideEffectLevel::Irreversible);
    assert!(
        !charge.guard_passed,
        "ReadOnly token must disable Irreversible Charge tool"
    );
    assert_eq!(
        charge.input_schema["properties"]["amount_cents"]["maximum"],
        json!(10_000)
    );
    assert_eq!(
        charge.input_schema["properties"]["amount_cents"]["minimum"],
        json!(1)
    );
    assert_eq!(
        charge.input_schema["properties"]["tags"]["maxItems"],
        json!(3)
    );
    assert_eq!(
        charge.input_schema["properties"]["recipient"]["properties"]["email"]["maxLength"],
        json!(64)
    );

    let balance = tools
        .iter()
        .find(|t| t.name == "grpc:/payments.v1.PaymentService/GetBalance")
        .expect("GetBalance tool present");
    assert_eq!(balance.side_effect, SideEffectLevel::ReadOnly);
    assert!(
        balance.guard_passed,
        "ReadOnly token should allow GetBalance"
    );
}
