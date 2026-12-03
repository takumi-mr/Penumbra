//! Semantic L7 Gateway（ADR-0031 / ADR-0036）。
//!
//! - 純粋モジュール（`proto` / `wire` / `policy` / `mcp_gen`）は `penumbra_capability` と
//!   `McpToolSpec` のみに依存し、Miri で検証される。
//! - 非同期 I/O モジュール（`gateway`）は TLS 終端（`rustls` + `tokio-rustls`）を行い、
//!   認可済みの HTTP/1.1・HTTP/2（gRPC）通信を `hyper` で中継する。

pub mod gateway;
pub mod git_remote;
pub mod mcp_gen;
pub mod policy;
pub mod proto;
pub mod wire;

pub use gateway::{
    GatewayConfig, GatewayHandle, GatewayServerError, HEADER_CALLER_SUBJECT,
    HEADER_CAPABILITY_TOKEN, SemanticL7Gateway, build_tls_server_config, encode_capability_header,
};
pub use git_remote::{GitCredential, GitRemoteRule, Secret, SmartHttpRemote, TlsSettings};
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
