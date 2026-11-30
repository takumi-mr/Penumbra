//! Semantic L7 Gateway (ADR-0031).
//!
//! Structured to align with ADR-0030's layered crate split:
//! - Pure modules (`proto`, `wire`, `policy`, `mcp_gen`) depend only on `capability` and
//!   `McpToolSpec` and are verified under Miri.
//! - The async I/O module (`gateway`) terminates TLS (`rustls` + `tokio-rustls`) and proxies
//!   authorized HTTP/1.1 and HTTP/2 (gRPC) traffic via `hyper`.

pub mod gateway;
pub mod mcp_gen;
pub mod policy;
pub mod proto;
pub mod wire;

pub use gateway::{
    GatewayConfig, GatewayHandle, GatewayServerError, HEADER_CALLER_SUBJECT,
    HEADER_CAPABILITY_TOKEN, SemanticL7Gateway, build_tls_server_config, encode_capability_header,
};
pub use mcp_gen::generate_mcp_tools;
pub use policy::{
    ArgConstraint, AuthorizedCall, GatewayError, L7CheckRequest, L7PolicyEngine, L7Protocol,
    MethodPolicy, lookup_json_path,
};
pub use proto::{
    FieldLabel, ProtoEnum, ProtoField, ProtoFieldType, ProtoFile, ProtoMessage, ProtoMethod,
    ProtoParseError, ProtoRegistry, ProtoService, RegisteredRpc, parse_proto,
};
pub use wire::{
    GrpcFrame, WireError, decode_grpc_frame, decode_protobuf_to_json, encode_grpc_frame,
    encode_json_to_protobuf,
};
