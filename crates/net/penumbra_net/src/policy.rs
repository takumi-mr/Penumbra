use penumbra_capability::{
    CapabilityAuthority, CapabilityCheckRequest, CapabilityError, CapabilityToken, SideEffectLevel,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;
use uuid::Uuid;

/// L7 protocol handled by the Semantic L7 Gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum L7Protocol {
    Http,
    Grpc,
}

impl L7Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Grpc => "grpc",
        }
    }
}

/// Argument-level bounds enforced on JSON or decoded Protobuf request payloads.
/// Supports monotonic attenuation via [`ArgConstraint::tighten`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ArgConstraint {
    pub min_i64: Option<i64>,
    pub max_i64: Option<i64>,
    pub min_f64: Option<f64>,
    pub max_f64: Option<f64>,
    pub max_string_len: Option<usize>,
    pub max_array_len: Option<usize>,
    pub allowed_values: Option<BTreeSet<String>>,
    pub required_prefix: Option<String>,
    pub required: bool,
}

impl ArgConstraint {
    /// Returns a monotonically narrower constraint, rejecting any attempt to widen bounds.
    pub fn tighten(&self, narrower: &Self) -> Result<Self, GatewayError> {
        let lower_int = match (self.min_i64, narrower.min_i64) {
            (Some(base), Some(n)) if n < base => {
                return Err(GatewayError::InvalidAttenuation(format!(
                    "cannot lower min_i64 from {base} to {n}"
                )));
            }
            (Some(base), Some(n)) => Some(base.max(n)),
            (Some(base), None) => Some(base),
            (None, Some(n)) => Some(n),
            (None, None) => None,
        };
        let upper_int = match (self.max_i64, narrower.max_i64) {
            (Some(base), Some(n)) if n > base => {
                return Err(GatewayError::InvalidAttenuation(format!(
                    "cannot raise max_i64 from {base} to {n}"
                )));
            }
            (Some(base), Some(n)) => Some(base.min(n)),
            (Some(base), None) => Some(base),
            (None, Some(n)) => Some(n),
            (None, None) => None,
        };
        let lower_float = match (self.min_f64, narrower.min_f64) {
            (Some(base), Some(n)) if n < base => {
                return Err(GatewayError::InvalidAttenuation(format!(
                    "cannot lower min_f64 from {base} to {n}"
                )));
            }
            (Some(base), Some(n)) => Some(base.max(n)),
            (Some(base), None) => Some(base),
            (None, Some(n)) => Some(n),
            (None, None) => None,
        };
        let upper_float = match (self.max_f64, narrower.max_f64) {
            (Some(base), Some(n)) if n > base => {
                return Err(GatewayError::InvalidAttenuation(format!(
                    "cannot raise max_f64 from {base} to {n}"
                )));
            }
            (Some(base), Some(n)) => Some(base.min(n)),
            (Some(base), None) => Some(base),
            (None, Some(n)) => Some(n),
            (None, None) => None,
        };
        let max_string_len = match (self.max_string_len, narrower.max_string_len) {
            (Some(base), Some(n)) if n > base => {
                return Err(GatewayError::InvalidAttenuation(format!(
                    "cannot raise max_string_len from {base} to {n}"
                )));
            }
            (Some(base), Some(n)) => Some(base.min(n)),
            (Some(base), None) => Some(base),
            (None, Some(n)) => Some(n),
            (None, None) => None,
        };
        let max_array_len = match (self.max_array_len, narrower.max_array_len) {
            (Some(base), Some(n)) if n > base => {
                return Err(GatewayError::InvalidAttenuation(format!(
                    "cannot raise max_array_len from {base} to {n}"
                )));
            }
            (Some(base), Some(n)) => Some(base.min(n)),
            (Some(base), None) => Some(base),
            (None, Some(n)) => Some(n),
            (None, None) => None,
        };
        let allowed_values = match (&self.allowed_values, &narrower.allowed_values) {
            (Some(base), Some(n)) => {
                if !n.is_subset(base) {
                    return Err(GatewayError::InvalidAttenuation(
                        "cannot add unpermitted values to allowed_values".to_string(),
                    ));
                }
                Some(n.clone())
            }
            (Some(base), None) => Some(base.clone()),
            (None, Some(n)) => Some(n.clone()),
            (None, None) => None,
        };
        let required_prefix = match (&self.required_prefix, &narrower.required_prefix) {
            (Some(base), Some(n)) => {
                if !n.starts_with(base.as_str()) {
                    return Err(GatewayError::InvalidAttenuation(format!(
                        "prefix '{n}' does not narrow '{base}'"
                    )));
                }
                Some(n.clone())
            }
            (Some(base), None) => Some(base.clone()),
            (None, Some(n)) => Some(n.clone()),
            (None, None) => None,
        };
        let required = self.required || narrower.required;

        Ok(Self {
            min_i64: lower_int,
            max_i64: upper_int,
            min_f64: lower_float,
            max_f64: upper_float,
            max_string_len,
            max_array_len,
            allowed_values,
            required_prefix,
            required,
        })
    }

    /// Validates a single field value against this constraint.
    pub fn validate(&self, field_path: &str, value: Option<&Value>) -> Result<(), GatewayError> {
        let Some(val) = value else {
            if self.required {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: "required argument is missing".to_string(),
                });
            }
            return Ok(());
        };
        if val.is_null() {
            if self.required {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: "required argument is null".to_string(),
                });
            }
            return Ok(());
        }

        if let Some(min) = self.min_i64 {
            let actual = val
                .as_i64()
                .ok_or_else(|| GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: "expected integer for min_i64 check".to_string(),
                })?;
            if actual < min {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: format!("value {actual} is below minimum {min}"),
                });
            }
        }
        if let Some(max) = self.max_i64 {
            let actual = val
                .as_i64()
                .ok_or_else(|| GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: "expected integer for max_i64 check".to_string(),
                })?;
            if actual > max {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: format!("value {actual} exceeds maximum {max}"),
                });
            }
        }
        if let Some(min) = self.min_f64 {
            let actual = val
                .as_f64()
                .ok_or_else(|| GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: "expected number for min_f64 check".to_string(),
                })?;
            if !actual.is_finite() || actual < min {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: format!("value {actual} is below minimum {min}"),
                });
            }
        }
        if let Some(max) = self.max_f64 {
            let actual = val
                .as_f64()
                .ok_or_else(|| GatewayError::ArgumentLimitExceeded {
                    field: field_name_or(field_path),
                    reason: "expected number for max_f64 check".to_string(),
                })?;
            if !actual.is_finite() || actual > max {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: format!("value {actual} exceeds maximum {max}"),
                });
            }
        }
        if let Some(max_len) = self.max_string_len {
            let s = val
                .as_str()
                .ok_or_else(|| GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: "expected string for max_string_len check".to_string(),
                })?;
            if s.chars().count() > max_len {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: format!("string length {} exceeds max {max_len}", s.chars().count()),
                });
            }
        }
        if let Some(max_items) = self.max_array_len {
            let arr = val
                .as_array()
                .ok_or_else(|| GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: "expected array for max_array_len check".to_string(),
                })?;
            if arr.len() > max_items {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: format!("array length {} exceeds max {max_items}", arr.len()),
                });
            }
        }
        if let Some(allowed) = &self.allowed_values {
            let s = val
                .as_str()
                .ok_or_else(|| GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: "expected string for allowed_values check".to_string(),
                })?;
            if !allowed.contains(s) {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: format!("value '{s}' is not in allowed set"),
                });
            }
        }
        if let Some(prefix) = &self.required_prefix {
            let s = val
                .as_str()
                .ok_or_else(|| GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: "expected string for required_prefix check".to_string(),
                })?;
            if !s.starts_with(prefix.as_str()) {
                return Err(GatewayError::ArgumentLimitExceeded {
                    field: field_path.to_string(),
                    reason: format!("value '{s}' does not start with required prefix '{prefix}'"),
                });
            }
        }

        Ok(())
    }
}

fn field_name_or(field_path: &str) -> String {
    field_path.to_string()
}

/// Per-method L7 policy describing capability mapping and argument limits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MethodPolicy {
    pub protocol: L7Protocol,
    /// Route key: e.g. `"/pkg.Service/Method"` for gRPC, `"POST /v1/payments"` for HTTP.
    pub route: String,
    /// Action name matched against `CapabilityToken::allowed_actions`.
    pub action_name: String,
    /// Canonical resource URI matched against `CapabilityToken::resource_prefix`.
    pub resource_uri: String,
    pub side_effect: SideEffectLevel,
    pub cost: u32,
    pub max_body_bytes: usize,
    /// Dot-separated field path -> [`ArgConstraint`] (e.g. `"amount"`, `"recipient.domain"`).
    pub arg_constraints: BTreeMap<String, ArgConstraint>,
    pub description: Option<String>,
}

/// Request metadata evaluated by [`L7PolicyEngine::authorize`].
#[derive(Debug, Clone)]
pub struct L7CheckRequest<'a> {
    pub protocol: L7Protocol,
    /// Route key (`"/pkg.Service/Method"` for gRPC, `"METHOD /path"` for HTTP).
    pub route: &'a str,
    pub caller_subject: &'a str,
    pub token: &'a CapabilityToken,
    pub body_bytes_len: usize,
    /// Parsed JSON representation of the request arguments (HTTP JSON or decoded Protobuf).
    pub arguments: &'a Value,
    pub used_budget: u32,
    pub now_ms: u64,
}

/// Proof that an L7 request passed both cryptographic capability verification and argument limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedCall {
    pub protocol: L7Protocol,
    pub route: String,
    pub action_name: String,
    pub resource_uri: String,
    pub side_effect: SideEffectLevel,
    pub cost: u32,
    pub token_id: Uuid,
    pub subject: String,
}

/// Errors returned by the Semantic L7 Gateway policy engine.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum GatewayError {
    #[error("L7 route '{protocol} {route}' is not permitted by gateway policy")]
    RouteNotAllowed { protocol: String, route: String },
    #[error("request body size {actual} bytes exceeds policy limit {limit} bytes")]
    BodyTooLarge { actual: usize, limit: usize },
    #[error("capability verification failed: {0}")]
    CapabilityDenied(#[from] CapabilityError),
    #[error("argument '{field}' violated L7 constraint: {reason}")]
    ArgumentLimitExceeded { field: String, reason: String },
    #[error("invalid L7 constraint attenuation: {0}")]
    InvalidAttenuation(String),
}

/// Pure, fail-closed L7 policy engine enforcing method-level and argument-limit capabilities.
#[derive(Debug, Clone, Default)]
pub struct L7PolicyEngine {
    methods: BTreeMap<(L7Protocol, String), MethodPolicy>,
    /// Optional per-token narrowed argument limits keyed by `(token_id, protocol, route)`.
    token_overrides: BTreeMap<(Uuid, L7Protocol, String), BTreeMap<String, ArgConstraint>>,
}

impl L7PolicyEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a permitted L7 method route and its policy.
    pub fn register_method(&mut self, policy: MethodPolicy) {
        self.methods
            .insert((policy.protocol, policy.route.clone()), policy);
    }

    /// Looks up a registered method policy.
    pub fn get_method(&self, protocol: L7Protocol, route: &str) -> Option<&MethodPolicy> {
        self.methods.get(&(protocol, route.to_string()))
    }

    /// Iterates over all registered method policies.
    pub fn methods(&self) -> impl Iterator<Item = &MethodPolicy> {
        self.methods.values()
    }

    /// Attaches a monotonically narrower argument constraint for a specific token and route.
    pub fn attach_token_arg_limit(
        &mut self,
        token_id: Uuid,
        protocol: L7Protocol,
        route: impl Into<String>,
        field_path: impl Into<String>,
        narrower: ArgConstraint,
    ) -> Result<(), GatewayError> {
        let route_str = route.into();
        let field_str = field_path.into();
        let policy = self
            .methods
            .get(&(protocol, route_str.clone()))
            .ok_or_else(|| GatewayError::RouteNotAllowed {
                protocol: protocol.as_str().to_string(),
                route: route_str.clone(),
            })?;

        let effective = if let Some(base) = policy.arg_constraints.get(&field_str) {
            base.tighten(&narrower)?
        } else {
            narrower
        };

        let key = (token_id, protocol, route_str);
        let entry = self.token_overrides.entry(key).or_default();
        if let Some(existing) = entry.get(&field_str) {
            let tightened = existing.tighten(&effective)?;
            entry.insert(field_str, tightened);
        } else {
            entry.insert(field_str, effective);
        }
        Ok(())
    }

    /// Authorizes an L7 call in pure Rust:
    /// 1. Route lookup (fail-closed)
    /// 2. Body size limit check
    /// 3. Cryptographic `CapabilityAuthority::verify`
    /// 4. Method-level and token-attenuated argument limit checks
    pub fn authorize(
        &self,
        authority: &CapabilityAuthority,
        req: &L7CheckRequest<'_>,
    ) -> Result<AuthorizedCall, GatewayError> {
        let policy = self
            .methods
            .get(&(req.protocol, req.route.to_string()))
            .ok_or_else(|| GatewayError::RouteNotAllowed {
                protocol: req.protocol.as_str().to_string(),
                route: req.route.to_string(),
            })?;

        if req.body_bytes_len > policy.max_body_bytes {
            return Err(GatewayError::BodyTooLarge {
                actual: req.body_bytes_len,
                limit: policy.max_body_bytes,
            });
        }

        let grant = authority.verify(
            req.token,
            &CapabilityCheckRequest {
                caller_subject: req.caller_subject,
                action: &policy.action_name,
                resource: &policy.resource_uri,
                side_effect: policy.side_effect,
                cost: policy.cost,
                used_budget: req.used_budget,
                now_ms: req.now_ms,
            },
        )?;

        let token_key = (grant.token_id, req.protocol, req.route.to_string());
        let overrides = self.token_overrides.get(&token_key);

        for (field_path, base_constraint) in &policy.arg_constraints {
            let effective = if let Some(ov) = overrides.and_then(|m| m.get(field_path)) {
                base_constraint.tighten(ov)?
            } else {
                base_constraint.clone()
            };
            let val = lookup_json_path(req.arguments, field_path);
            effective.validate(field_path, val)?;
        }

        if let Some(ov_map) = overrides {
            for (field_path, ov_constraint) in ov_map {
                if !policy.arg_constraints.contains_key(field_path) {
                    let val = lookup_json_path(req.arguments, field_path);
                    ov_constraint.validate(field_path, val)?;
                }
            }
        }

        Ok(AuthorizedCall {
            protocol: req.protocol,
            route: policy.route.clone(),
            action_name: policy.action_name.clone(),
            resource_uri: policy.resource_uri.clone(),
            side_effect: policy.side_effect,
            cost: policy.cost,
            token_id: grant.token_id,
            subject: grant.subject,
        })
    }
}

/// Resolves a dot-separated field path (e.g. `"recipient.email"`) inside a JSON value.
pub fn lookup_json_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    for segment in path.split('.') {
        current = current.as_object()?.get(segment)?;
    }
    Some(current)
}
