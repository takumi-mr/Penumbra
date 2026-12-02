//! Types shared by the host gateway and the guest SDK.

/// A successful `dispatch-action`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchReply {
    /// The action froze its branch and waits for human approval.
    pub awaiting_approval: bool,
    /// The serialized `DispatchOutcome`.
    pub outcome_json: String,
}

/// A failed call: a code from [`crate::codes`] and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayError {
    pub code: i32,
    pub message: String,
}

#[cfg(feature = "host")]
impl GatewayError {
    pub(crate) fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}
