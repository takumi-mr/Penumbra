# Penumbra internal IPC messages (ADR-0054).
#
# This file is the schema of record. The Rust module src/ipc_capnp.rs is generated
# from it by tools/capnp_codegen (`task ipc-codegen`) and checked in, so building
# Penumbra does not need the capnp compiler. CI regenerates it and fails on a diff.
#
# Messages travel through the shared-memory ring (src/ring.rs) and are read in place.
# Capabilities never travel inside message bytes: a kernel IPC endpoint carries
# capability handles out of band (ADR-0047, IpcHal::send_msg), and CapabilityToken
# secrets are never placed in shared memory (AGENTS.md invariant 1).

@0xaf6ccf42c75e0f50;

# Hybrid logical clock stamp (ADR-0016 / ADR-0044).
struct Hlc {
  wallMs @0 :UInt64;
  counter @1 :UInt32;
  nodeId @2 :UInt32;
}

# One message on a channel.
struct Message {
  # Correlates a response with its request. Zero for events.
  requestId @0 :UInt64;
  # Logical endpoint within the channel (for example, a store or a service).
  endpoint @1 :UInt32;
  hlc @2 :Hlc;

  body :union {
    request @3 :Request;
    response @4 :Response;
    event @5 :Event;
  }
}

struct Request {
  method @0 :Text;
  # Domain-defined payload, read in place by the receiver.
  payload @1 :Data;
}

struct Response {
  union {
    ok @0 :Data;
    error @1 :Error;
  }
}

struct Error {
  code @0 :UInt16;
  message @1 :Text;
}

struct Event {
  topic @0 :Text;
  payload @1 :Data;
}
