use crate::codes::{HOST_RC_INTERNAL_ERROR, HOST_RC_PARSE_ERROR, store_error_code};
use penumbra_capability::CapabilityToken;
use penumbra_core::core_types::StateDomain;
use penumbra_core::runtime_model::{BranchId, DispatchOutcome};
use penumbra_store::StoreHandle;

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

impl GatewayError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// The host-side implementation of `penumbra:os/mcp`, for one guest.
///
/// It binds the agent identity, the capability token and the guest's active branch. The guest
/// never sees the token.
pub struct McpGateway<D: StateDomain> {
    agent_id: String,
    token: CapabilityToken,
    active_branch: Option<BranchId>,
    store: StoreHandle<D>,
    dispatched_count: u32,
    last_outcome_json: Option<String>,
}

impl<D: StateDomain> std::fmt::Debug for McpGateway<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token is deliberately not printed.
        f.debug_struct("McpGateway")
            .field("agent_id", &self.agent_id)
            .field("active_branch", &self.active_branch)
            .field("dispatched_count", &self.dispatched_count)
            .finish_non_exhaustive()
    }
}

impl<D: StateDomain> McpGateway<D> {
    #[must_use]
    pub fn new(
        agent_id: String,
        token: CapabilityToken,
        initial_branch: Option<BranchId>,
        store: StoreHandle<D>,
    ) -> Self {
        Self {
            agent_id,
            token,
            active_branch: initial_branch,
            store,
            dispatched_count: 0,
            last_outcome_json: None,
        }
    }

    #[must_use]
    pub fn active_branch(&self) -> Option<BranchId> {
        self.active_branch
    }

    #[must_use]
    pub fn dispatched_count(&self) -> u32 {
        self.dispatched_count
    }

    #[must_use]
    pub fn last_outcome_json(&self) -> Option<&str> {
        self.last_outcome_json.as_deref()
    }

    /// `dispatch-action`: runs an MCP tool call under the bound token.
    ///
    /// # Errors
    /// A [`GatewayError`] with a parse, capability, guard or internal code.
    pub async fn dispatch_action(
        &mut self,
        tool: &str,
        args_json: &str,
    ) -> Result<DispatchReply, GatewayError> {
        let args = if args_json.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(args_json).map_err(|e| {
                GatewayError::new(HOST_RC_PARSE_ERROR, format!("invalid args-json: {e}"))
            })?
        };
        let action = D::parse_mcp_call(tool, args).map_err(|e| {
            GatewayError::new(HOST_RC_PARSE_ERROR, format!("parse_mcp_call failed: {e}"))
        })?;

        self.dispatched_count += 1;
        let dispatched = self
            .store
            .dispatch_agent(
                self.agent_id.clone(),
                self.token.clone(),
                self.active_branch,
                action,
            )
            .await;

        match dispatched {
            Ok(outcome) => {
                let awaiting_approval = match &outcome {
                    DispatchOutcome::IsolatedInShadow { branch_id, .. } => {
                        self.active_branch = Some(*branch_id);
                        false
                    }
                    DispatchOutcome::AwaitingApproval { branch_id, .. } => {
                        self.active_branch = Some(*branch_id);
                        true
                    }
                    _ => false,
                };
                let outcome_json = serde_json::to_string(&outcome)
                    .map_err(|e| GatewayError::new(HOST_RC_INTERNAL_ERROR, e.to_string()))?;
                self.last_outcome_json = Some(outcome_json.clone());
                Ok(DispatchReply {
                    awaiting_approval,
                    outcome_json,
                })
            }
            Err(err) => Err(GatewayError::new(store_error_code(&err), err.to_string())),
        }
    }

    /// `read-state`: the guest's active branch draft if there is one, otherwise `Main`, as JSON.
    #[must_use]
    pub fn read_state(&self) -> String {
        let snap = self.store.read_view().snapshot();
        let payload = match self
            .active_branch
            .and_then(|id| snap.shadow_branches.get(&id))
        {
            Some(branch) => serde_json::json!({
                "revision": snap.revision.0,
                "branch_id": branch.branch_id,
                "state": branch.draft_state,
                "computed": branch.draft_computed,
            }),
            None => serde_json::json!({
                "revision": snap.revision.0,
                "state": snap.main_state,
                "computed": snap.main_computed,
            }),
        };
        payload.to_string()
    }
}
