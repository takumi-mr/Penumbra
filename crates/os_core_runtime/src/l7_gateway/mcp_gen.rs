use crate::capability::{CapabilityToken, SideEffectLevel};
use crate::core_types::McpToolSpec;
use crate::l7_gateway::policy::{ArgConstraint, L7PolicyEngine, L7Protocol, MethodPolicy};
use crate::l7_gateway::proto::{FieldLabel, ProtoFieldType, ProtoMessage, ProtoRegistry};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

const MAX_SCHEMA_DEPTH: usize = 16;

/// Projects all RPCs registered in [`ProtoRegistry`] into Penumbra [`McpToolSpec`] definitions.
///
/// - Each RPC's input message is converted into a JSON Schema Draft-07 `input_schema`.
/// - Any [`ArgConstraint`] configured in [`L7PolicyEngine`] is embedded into the schema
///   (`minimum`, `maximum`, `maxLength`, `maxItems`, `enum`, `required`).
/// - If `token` is provided, `guard_passed` reflects both policy registration and whether the
///   token permits the method at `now_ms`.
pub fn generate_mcp_tools(
    registry: &ProtoRegistry,
    policy_engine: &L7PolicyEngine,
    token: Option<&CapabilityToken>,
    now_ms: u64,
) -> Vec<McpToolSpec> {
    let mut tools = Vec::new();
    for rpc in registry.rpcs() {
        let policy = policy_engine.get_method(L7Protocol::Grpc, &rpc.grpc_path);
        let action_name = policy.map_or_else(
            || format!("grpc:{}", rpc.grpc_path),
            |p| p.action_name.clone(),
        );
        let side_effect = policy.map_or(SideEffectLevel::Irreversible, |p| p.side_effect);
        let description = policy
            .and_then(|p| p.description.clone())
            .or_else(|| rpc.method.doc.clone())
            .unwrap_or_else(|| format!("gRPC RPC {}", rpc.grpc_path));

        let input_schema = registry.get_message(&rpc.input_type_qualified).map_or_else(
            || json!({ "type": "object", "properties": {} }),
            |msg| message_to_json_schema(msg, registry, policy.map(|p| &p.arg_constraints), "", 0),
        );

        let (guard_passed, guard_reason) = evaluate_tool_guard(policy, token, now_ms);

        tools.push(McpToolSpec {
            name: action_name,
            description,
            side_effect,
            input_schema,
            guard_passed,
            guard_reason,
        });
    }
    tools
}

fn evaluate_tool_guard(
    policy: Option<&MethodPolicy>,
    token: Option<&CapabilityToken>,
    now_ms: u64,
) -> (bool, Option<String>) {
    let Some(policy) = policy else {
        return (
            false,
            Some("RPC is not registered in L7 gateway policy (fail-closed)".to_string()),
        );
    };
    let Some(tok) = token else {
        return (true, None);
    };
    if tok.permits_tool(&policy.action_name, policy.side_effect, now_ms) {
        (true, None)
    } else {
        (
            false,
            Some(format!(
                "capability token does not permit '{}' ({:?})",
                policy.action_name, policy.side_effect
            )),
        )
    }
}

fn message_to_json_schema(
    msg: &ProtoMessage,
    registry: &ProtoRegistry,
    constraints: Option<&BTreeMap<String, ArgConstraint>>,
    prefix: &str,
    depth: usize,
) -> Value {
    if depth >= MAX_SCHEMA_DEPTH {
        return json!({ "type": "object" });
    }

    let mut properties = Map::new();
    let mut required = Vec::new();

    for field in &msg.fields {
        let field_path = if prefix.is_empty() {
            field.name.clone()
        } else {
            format!("{prefix}.{}", field.name)
        };
        let constraint = constraints.and_then(|m| m.get(&field_path));
        let mut field_schema =
            field_type_to_schema(&field.field_type, registry, constraints, &field_path, depth);

        if field.label == FieldLabel::Repeated {
            field_schema = json!({
                "type": "array",
                "items": field_schema
            });
        }

        if let Some(doc) = &field.doc
            && let Value::Object(ref mut obj) = field_schema
        {
            obj.insert("description".to_string(), Value::String(doc.clone()));
        }

        if let Some(c) = constraint {
            apply_constraint_to_schema(&mut field_schema, c);
            if c.required {
                required.push(Value::String(field.name.clone()));
            }
        }

        properties.insert(field.name.clone(), field_schema);
    }

    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".to_string(), Value::Array(required));
    }
    schema.insert("additionalProperties".to_string(), Value::Bool(false));
    Value::Object(schema)
}

fn field_type_to_schema(
    field_type: &ProtoFieldType,
    registry: &ProtoRegistry,
    constraints: Option<&BTreeMap<String, ArgConstraint>>,
    field_path: &str,
    depth: usize,
) -> Value {
    match field_type {
        ProtoFieldType::Double | ProtoFieldType::Float => json!({ "type": "number" }),
        ProtoFieldType::Int32
        | ProtoFieldType::Int64
        | ProtoFieldType::Sint32
        | ProtoFieldType::Sint64
        | ProtoFieldType::Sfixed32
        | ProtoFieldType::Sfixed64 => json!({ "type": "integer" }),
        ProtoFieldType::Uint32
        | ProtoFieldType::Uint64
        | ProtoFieldType::Fixed32
        | ProtoFieldType::Fixed64 => {
            json!({ "type": "integer", "minimum": 0 })
        }
        ProtoFieldType::Bool => json!({ "type": "boolean" }),
        ProtoFieldType::String => json!({ "type": "string" }),
        ProtoFieldType::Bytes => json!({ "type": "string", "contentEncoding": "hex" }),
        ProtoFieldType::Map { value, .. } => {
            let val_schema =
                field_type_to_schema(value, registry, constraints, field_path, depth + 1);
            json!({
                "type": "object",
                "additionalProperties": val_schema
            })
        }
        ProtoFieldType::Named(name) => {
            if let Some(en) = registry.get_enum(name) {
                let variants: Vec<Value> = en
                    .values
                    .iter()
                    .map(|(v, _)| Value::String(v.clone()))
                    .collect();
                json!({
                    "type": "string",
                    "enum": variants
                })
            } else if let Some(nested) = registry.get_message(name) {
                message_to_json_schema(nested, registry, constraints, field_path, depth + 1)
            } else {
                json!({ "type": "object" })
            }
        }
    }
}

fn apply_constraint_to_schema(schema: &mut Value, c: &ArgConstraint) {
    let Value::Object(obj) = schema else {
        return;
    };
    if let Some(min) = c.min_i64 {
        obj.insert("minimum".to_string(), json!(min));
    }
    if let Some(max) = c.max_i64 {
        obj.insert("maximum".to_string(), json!(max));
    }
    if let Some(min) = c.min_f64 {
        obj.insert("minimum".to_string(), json!(min));
    }
    if let Some(max) = c.max_f64 {
        obj.insert("maximum".to_string(), json!(max));
    }
    if let Some(max_len) = c.max_string_len {
        obj.insert("maxLength".to_string(), json!(max_len));
    }
    if let Some(max_items) = c.max_array_len {
        obj.insert("maxItems".to_string(), json!(max_items));
    }
    if let Some(allowed) = &c.allowed_values {
        let vals: Vec<Value> = allowed.iter().map(|v| Value::String(v.clone())).collect();
        obj.insert("enum".to_string(), Value::Array(vals));
    }
    if let Some(prefix) = &c.required_prefix {
        obj.insert(
            "x-required-prefix".to_string(),
            Value::String(prefix.clone()),
        );
    }
}
