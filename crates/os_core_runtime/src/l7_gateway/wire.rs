use crate::l7_gateway::proto::{FieldLabel, ProtoFieldType, ProtoRegistry};
use serde_json::{Map, Number, Value};
use thiserror::Error;

const MAX_PROTO_DEPTH: usize = 32;

/// Errors returned during gRPC framing or Protobuf wire decoding/encoding.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WireError {
    #[error("gRPC frame too short (need at least 5-byte prefix, got {actual} bytes)")]
    FrameTooShort { actual: usize },
    #[error("gRPC frame length mismatch (declared {declared} bytes, available {available} bytes)")]
    FrameLengthMismatch { declared: usize, available: usize },
    #[error("compressed gRPC frames are rejected by the L7 gateway for fail-closed inspection")]
    CompressedFrameUnsupported,
    #[error("invalid gRPC compression flag: {flag}")]
    InvalidCompressionFlag { flag: u8 },
    #[error("unknown protobuf message type '{0}'")]
    UnknownMessage(String),
    #[error("unexpected end of protobuf buffer")]
    UnexpectedEof,
    #[error("malformed varint in protobuf payload")]
    MalformedVarint,
    #[error("invalid protobuf wire type {0}")]
    InvalidWireType(u8),
    #[error("wire type mismatch for field '{field}': got wire type {wire_type}")]
    WireTypeMismatch { field: String, wire_type: u8 },
    #[error("invalid UTF-8 in protobuf string field '{field}'")]
    InvalidUtf8 { field: String },
    #[error("protobuf message nesting exceeded max depth {MAX_PROTO_DEPTH}")]
    MaxDepthExceeded,
    #[error("cannot encode JSON value for field '{field}': {reason}")]
    EncodeError { field: String, reason: String },
}

/// A single decoded gRPC length-prefixed message frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcFrame {
    pub compressed: bool,
    pub payload: Vec<u8>,
}

/// Encodes a Protobuf payload into an uncompressed 5-byte length-prefixed gRPC frame.
pub fn encode_grpc_frame(payload: &[u8]) -> Result<Vec<u8>, WireError> {
    let len = u32::try_from(payload.len()).map_err(|_| WireError::EncodeError {
        field: "<frame>".to_string(),
        reason: "payload exceeds u32::MAX".to_string(),
    })?;
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(0u8);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decodes a single gRPC length-prefixed message frame.
/// Compressed frames (`flag == 1`) are rejected so argument inspection stays fail-closed.
pub fn decode_grpc_frame(bytes: &[u8]) -> Result<GrpcFrame, WireError> {
    if bytes.len() < 5 {
        return Err(WireError::FrameTooShort {
            actual: bytes.len(),
        });
    }
    let flag = bytes[0];
    let compressed = match flag {
        0 => false,
        1 => return Err(WireError::CompressedFrameUnsupported),
        other => return Err(WireError::InvalidCompressionFlag { flag: other }),
    };
    let declared = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
    let available = bytes.len() - 5;
    if declared != available {
        return Err(WireError::FrameLengthMismatch {
            declared,
            available,
        });
    }
    Ok(GrpcFrame {
        compressed,
        payload: bytes[5..5 + declared].to_vec(),
    })
}

/// Decodes a binary Protobuf message into a JSON object using [`ProtoRegistry`].
pub fn decode_protobuf_to_json(
    bytes: &[u8],
    message_name: &str,
    registry: &ProtoRegistry,
) -> Result<Value, WireError> {
    decode_message_inner(bytes, message_name, registry, 0)
}

fn decode_message_inner(
    bytes: &[u8],
    message_name: &str,
    registry: &ProtoRegistry,
    depth: usize,
) -> Result<Value, WireError> {
    if depth >= MAX_PROTO_DEPTH {
        return Err(WireError::MaxDepthExceeded);
    }
    let msg = registry
        .get_message(message_name)
        .ok_or_else(|| WireError::UnknownMessage(message_name.to_string()))?;

    let mut result = Map::new();
    let mut cursor = 0;

    while cursor < bytes.len() {
        let tag = read_varint(bytes, &mut cursor)?;
        let wire_type = (tag & 0x07) as u8;
        let field_number = u32::try_from(tag >> 3).map_err(|_| WireError::MalformedVarint)?;

        let Some(field) = msg.fields.iter().find(|f| f.number == field_number) else {
            skip_unknown_field(bytes, &mut cursor, wire_type)?;
            continue;
        };

        if let ProtoFieldType::Map { key, value } = &field.field_type {
            if wire_type != 2 {
                return Err(WireError::WireTypeMismatch {
                    field: field.name.clone(),
                    wire_type,
                });
            }
            let entry_bytes = read_length_delimited(bytes, &mut cursor)?;
            let (k_str, v_val) = decode_map_entry(entry_bytes, key, value, registry, depth + 1)?;
            let map_obj = result
                .entry(field.name.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(obj) = map_obj {
                obj.insert(k_str, v_val);
            }
            continue;
        }

        let decoded = decode_field_value(
            bytes,
            &mut cursor,
            wire_type,
            &field.name,
            &field.field_type,
            registry,
            depth,
        )?;

        if field.label == FieldLabel::Repeated {
            let arr = result
                .entry(field.name.clone())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Value::Array(vec) = arr {
                vec.push(decoded);
            }
        } else {
            result.insert(field.name.clone(), decoded);
        }
    }

    Ok(Value::Object(result))
}

fn decode_map_entry(
    bytes: &[u8],
    key_ty: &ProtoFieldType,
    val_ty: &ProtoFieldType,
    registry: &ProtoRegistry,
    depth: usize,
) -> Result<(String, Value), WireError> {
    let mut cursor = 0;
    let mut key_str = String::new();
    let mut val = Value::Null;
    while cursor < bytes.len() {
        let tag = read_varint(bytes, &mut cursor)?;
        let wire_type = (tag & 0x07) as u8;
        let field_number = (tag >> 3) as u32;
        match field_number {
            1 => {
                let k_val = decode_field_value(
                    bytes,
                    &mut cursor,
                    wire_type,
                    "key",
                    key_ty,
                    registry,
                    depth,
                )?;
                key_str = match k_val {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
            }
            2 => {
                val = decode_field_value(
                    bytes,
                    &mut cursor,
                    wire_type,
                    "value",
                    val_ty,
                    registry,
                    depth,
                )?;
            }
            _ => skip_unknown_field(bytes, &mut cursor, wire_type)?,
        }
    }
    Ok((key_str, val))
}

fn decode_field_value(
    bytes: &[u8],
    cursor: &mut usize,
    wire_type: u8,
    field_name: &str,
    field_type: &ProtoFieldType,
    registry: &ProtoRegistry,
    depth: usize,
) -> Result<Value, WireError> {
    match field_type {
        ProtoFieldType::Int32 | ProtoFieldType::Int64 => {
            expect_wire_type(field_name, wire_type, 0)?;
            let raw = read_varint(bytes, cursor)?;
            Ok(Value::Number(Number::from(raw as i64)))
        }
        ProtoFieldType::Uint32 | ProtoFieldType::Uint64 => {
            expect_wire_type(field_name, wire_type, 0)?;
            let raw = read_varint(bytes, cursor)?;
            Ok(Value::Number(Number::from(raw)))
        }
        ProtoFieldType::Sint32 => {
            expect_wire_type(field_name, wire_type, 0)?;
            let raw = read_varint(bytes, cursor)? as u32;
            let decoded = ((raw >> 1) as i32) ^ (-((raw & 1) as i32));
            Ok(Value::Number(Number::from(decoded)))
        }
        ProtoFieldType::Sint64 => {
            expect_wire_type(field_name, wire_type, 0)?;
            let raw = read_varint(bytes, cursor)?;
            let decoded = ((raw >> 1) as i64) ^ (-((raw & 1) as i64));
            Ok(Value::Number(Number::from(decoded)))
        }
        ProtoFieldType::Bool => {
            expect_wire_type(field_name, wire_type, 0)?;
            let raw = read_varint(bytes, cursor)?;
            Ok(Value::Bool(raw != 0))
        }
        ProtoFieldType::Fixed64 => {
            expect_wire_type(field_name, wire_type, 1)?;
            let slice = read_exact(bytes, cursor, 8)?;
            let val = u64::from_le_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]);
            Ok(Value::Number(Number::from(val)))
        }
        ProtoFieldType::Sfixed64 => {
            expect_wire_type(field_name, wire_type, 1)?;
            let slice = read_exact(bytes, cursor, 8)?;
            let val = i64::from_le_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]);
            Ok(Value::Number(Number::from(val)))
        }
        ProtoFieldType::Double => {
            expect_wire_type(field_name, wire_type, 1)?;
            let slice = read_exact(bytes, cursor, 8)?;
            let val = f64::from_le_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]);
            let num = Number::from_f64(val).ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "non-finite f64".to_string(),
            })?;
            Ok(Value::Number(num))
        }
        ProtoFieldType::Fixed32 => {
            expect_wire_type(field_name, wire_type, 5)?;
            let slice = read_exact(bytes, cursor, 4)?;
            let val = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
            Ok(Value::Number(Number::from(val)))
        }
        ProtoFieldType::Sfixed32 => {
            expect_wire_type(field_name, wire_type, 5)?;
            let slice = read_exact(bytes, cursor, 4)?;
            let val = i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
            Ok(Value::Number(Number::from(val)))
        }
        ProtoFieldType::Float => {
            expect_wire_type(field_name, wire_type, 5)?;
            let slice = read_exact(bytes, cursor, 4)?;
            let val = f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
            let num = Number::from_f64(f64::from(val)).ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "non-finite f32".to_string(),
            })?;
            Ok(Value::Number(num))
        }
        ProtoFieldType::String => {
            expect_wire_type(field_name, wire_type, 2)?;
            let slice = read_length_delimited(bytes, cursor)?;
            let s = std::str::from_utf8(slice).map_err(|_| WireError::InvalidUtf8 {
                field: field_name.to_string(),
            })?;
            Ok(Value::String(s.to_string()))
        }
        ProtoFieldType::Bytes => {
            expect_wire_type(field_name, wire_type, 2)?;
            let slice = read_length_delimited(bytes, cursor)?;
            Ok(Value::String(hex::encode(slice)))
        }
        ProtoFieldType::Named(type_name) => {
            if let Some(en) = registry.get_enum(type_name) {
                expect_wire_type(field_name, wire_type, 0)?;
                let raw = read_varint(bytes, cursor)? as i32;
                if let Some((variant_name, _)) = en.values.iter().find(|(_, v)| *v == raw) {
                    Ok(Value::String(variant_name.clone()))
                } else {
                    Ok(Value::Number(Number::from(raw)))
                }
            } else {
                expect_wire_type(field_name, wire_type, 2)?;
                let slice = read_length_delimited(bytes, cursor)?;
                decode_message_inner(slice, type_name, registry, depth + 1)
            }
        }
        ProtoFieldType::Map { .. } => Err(WireError::WireTypeMismatch {
            field: field_name.to_string(),
            wire_type,
        }),
    }
}

/// Encodes a JSON object into a binary Protobuf payload according to [`ProtoRegistry`].
pub fn encode_json_to_protobuf(
    value: &Value,
    message_name: &str,
    registry: &ProtoRegistry,
) -> Result<Vec<u8>, WireError> {
    encode_message_inner(value, message_name, registry, 0)
}

fn encode_message_inner(
    value: &Value,
    message_name: &str,
    registry: &ProtoRegistry,
    depth: usize,
) -> Result<Vec<u8>, WireError> {
    if depth >= MAX_PROTO_DEPTH {
        return Err(WireError::MaxDepthExceeded);
    }
    let msg = registry
        .get_message(message_name)
        .ok_or_else(|| WireError::UnknownMessage(message_name.to_string()))?;
    let Some(obj) = value.as_object() else {
        return Err(WireError::EncodeError {
            field: message_name.to_string(),
            reason: "expected JSON object".to_string(),
        });
    };

    let mut out = Vec::new();
    for field in &msg.fields {
        let Some(field_val) = obj.get(&field.name) else {
            continue;
        };
        if field_val.is_null() {
            continue;
        }
        if let ProtoFieldType::Map { key, value: val_ty } = &field.field_type {
            let Some(map_obj) = field_val.as_object() else {
                return Err(WireError::EncodeError {
                    field: field.name.clone(),
                    reason: "expected JSON object for map field".to_string(),
                });
            };
            for (k, v) in map_obj {
                let mut entry_buf = Vec::new();
                encode_single_field(
                    &mut entry_buf,
                    1,
                    "key",
                    key,
                    &Value::String(k.clone()),
                    registry,
                    depth + 1,
                )?;
                encode_single_field(&mut entry_buf, 2, "value", val_ty, v, registry, depth + 1)?;
                write_tag(&mut out, field.number, 2);
                write_varint(&mut out, entry_buf.len() as u64);
                out.extend_from_slice(&entry_buf);
            }
            continue;
        }
        if field.label == FieldLabel::Repeated {
            let Some(arr) = field_val.as_array() else {
                return Err(WireError::EncodeError {
                    field: field.name.clone(),
                    reason: "expected JSON array for repeated field".to_string(),
                });
            };
            for elem in arr {
                encode_single_field(
                    &mut out,
                    field.number,
                    &field.name,
                    &field.field_type,
                    elem,
                    registry,
                    depth,
                )?;
            }
        } else {
            encode_single_field(
                &mut out,
                field.number,
                &field.name,
                &field.field_type,
                field_val,
                registry,
                depth,
            )?;
        }
    }
    Ok(out)
}

fn encode_single_field(
    out: &mut Vec<u8>,
    field_number: u32,
    field_name: &str,
    field_type: &ProtoFieldType,
    val: &Value,
    registry: &ProtoRegistry,
    depth: usize,
) -> Result<(), WireError> {
    match field_type {
        ProtoFieldType::Int32 | ProtoFieldType::Int64 => {
            let n = val.as_i64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected signed integer".to_string(),
            })?;
            write_tag(out, field_number, 0);
            write_varint(out, n as u64);
        }
        ProtoFieldType::Uint32 | ProtoFieldType::Uint64 => {
            let n = val.as_u64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected unsigned integer".to_string(),
            })?;
            write_tag(out, field_number, 0);
            write_varint(out, n);
        }
        ProtoFieldType::Sint32 => {
            let n = val.as_i64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected sint32".to_string(),
            })? as i32;
            let zigzag = ((n << 1) ^ (n >> 31)) as u32;
            write_tag(out, field_number, 0);
            write_varint(out, u64::from(zigzag));
        }
        ProtoFieldType::Sint64 => {
            let n = val.as_i64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected sint64".to_string(),
            })?;
            let zigzag = ((n << 1) ^ (n >> 63)) as u64;
            write_tag(out, field_number, 0);
            write_varint(out, zigzag);
        }
        ProtoFieldType::Bool => {
            let b = val.as_bool().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected bool".to_string(),
            })?;
            write_tag(out, field_number, 0);
            write_varint(out, u64::from(b));
        }
        ProtoFieldType::Fixed64 => {
            let n = val.as_u64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected u64".to_string(),
            })?;
            write_tag(out, field_number, 1);
            out.extend_from_slice(&n.to_le_bytes());
        }
        ProtoFieldType::Sfixed64 => {
            let n = val.as_i64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected i64".to_string(),
            })?;
            write_tag(out, field_number, 1);
            out.extend_from_slice(&n.to_le_bytes());
        }
        ProtoFieldType::Double => {
            let f = val.as_f64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected f64".to_string(),
            })?;
            write_tag(out, field_number, 1);
            out.extend_from_slice(&f.to_le_bytes());
        }
        ProtoFieldType::Fixed32 => {
            let n = val.as_u64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected u32".to_string(),
            })? as u32;
            write_tag(out, field_number, 5);
            out.extend_from_slice(&n.to_le_bytes());
        }
        ProtoFieldType::Sfixed32 => {
            let n = val.as_i64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected i32".to_string(),
            })? as i32;
            write_tag(out, field_number, 5);
            out.extend_from_slice(&n.to_le_bytes());
        }
        ProtoFieldType::Float => {
            let f = val.as_f64().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected f32".to_string(),
            })? as f32;
            write_tag(out, field_number, 5);
            out.extend_from_slice(&f.to_le_bytes());
        }
        ProtoFieldType::String => {
            let s = val.as_str().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected string".to_string(),
            })?;
            write_tag(out, field_number, 2);
            write_varint(out, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
        }
        ProtoFieldType::Bytes => {
            let s = val.as_str().ok_or_else(|| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "expected hex string for bytes".to_string(),
            })?;
            let decoded = hex::decode(s).map_err(|_| WireError::EncodeError {
                field: field_name.to_string(),
                reason: "invalid hex for bytes".to_string(),
            })?;
            write_tag(out, field_number, 2);
            write_varint(out, decoded.len() as u64);
            out.extend_from_slice(&decoded);
        }
        ProtoFieldType::Named(type_name) => {
            if let Some(en) = registry.get_enum(type_name) {
                let num = if let Some(name) = val.as_str() {
                    en.values
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, v)| *v)
                        .ok_or_else(|| WireError::EncodeError {
                            field: field_name.to_string(),
                            reason: format!("unknown enum variant '{name}'"),
                        })?
                } else if let Some(n) = val.as_i64() {
                    n as i32
                } else {
                    return Err(WireError::EncodeError {
                        field: field_name.to_string(),
                        reason: "expected enum string or integer".to_string(),
                    });
                };
                write_tag(out, field_number, 0);
                write_varint(out, num as u64);
            } else {
                let nested = encode_message_inner(val, type_name, registry, depth + 1)?;
                write_tag(out, field_number, 2);
                write_varint(out, nested.len() as u64);
                out.extend_from_slice(&nested);
            }
        }
        ProtoFieldType::Map { .. } => {
            return Err(WireError::EncodeError {
                field: field_name.to_string(),
                reason: "nested map is not valid in proto3".to_string(),
            });
        }
    }
    Ok(())
}

fn expect_wire_type(field_name: &str, actual: u8, expected: u8) -> Result<(), WireError> {
    if actual != expected {
        return Err(WireError::WireTypeMismatch {
            field: field_name.to_string(),
            wire_type: actual,
        });
    }
    Ok(())
}

fn read_varint(bytes: &[u8], cursor: &mut usize) -> Result<u64, WireError> {
    let mut result: u64 = 0;
    let mut shift: u32 = 0;
    for _ in 0..10 {
        if *cursor >= bytes.len() {
            return Err(WireError::UnexpectedEof);
        }
        let b = bytes[*cursor];
        *cursor += 1;
        result |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(WireError::MalformedVarint)
}

fn read_exact<'a>(bytes: &'a [u8], cursor: &mut usize, n: usize) -> Result<&'a [u8], WireError> {
    let end = cursor.checked_add(n).ok_or(WireError::UnexpectedEof)?;
    if end > bytes.len() {
        return Err(WireError::UnexpectedEof);
    }
    let slice = &bytes[*cursor..end];
    *cursor = end;
    Ok(slice)
}

fn read_length_delimited<'a>(bytes: &'a [u8], cursor: &mut usize) -> Result<&'a [u8], WireError> {
    let len = usize::try_from(read_varint(bytes, cursor)?).map_err(|_| WireError::UnexpectedEof)?;
    read_exact(bytes, cursor, len)
}

fn skip_unknown_field(bytes: &[u8], cursor: &mut usize, wire_type: u8) -> Result<(), WireError> {
    match wire_type {
        0 => {
            let _ = read_varint(bytes, cursor)?;
            Ok(())
        }
        1 => {
            let _ = read_exact(bytes, cursor, 8)?;
            Ok(())
        }
        2 => {
            let _ = read_length_delimited(bytes, cursor)?;
            Ok(())
        }
        5 => {
            let _ = read_exact(bytes, cursor, 4)?;
            Ok(())
        }
        other => Err(WireError::InvalidWireType(other)),
    }
}

fn write_tag(out: &mut Vec<u8>, field_number: u32, wire_type: u8) {
    let tag = (u64::from(field_number) << 3) | u64::from(wire_type);
    write_varint(out, tag);
}

fn write_varint(out: &mut Vec<u8>, mut val: u64) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}
