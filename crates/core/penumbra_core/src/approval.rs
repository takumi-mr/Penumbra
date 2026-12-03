//! Typed approval proofs and provenance records (`feat/approval-proofs`, ADR-0061 §1 / ADR-0086).
//!
//! `ApproveBranch` carries an [`ApprovalProof`] so the store can accept either a human
//! (with an optional registered device [`ApprovalAttestation`]) or an authorized supervisor agent
//! (with an approver [`CapabilityToken`] and a [`PolicyEvaluationRecord`]).
//!
//! [`ApprovalProof`] intentionally does **not** implement `Serialize` or `Deserialize`, preventing
//! live capability token secrets from ever leaking into replicated state or history (Invariant 1).
//! Instead, only non-secret digests and evaluation metadata are recorded in [`ApprovalRecord`].

use penumbra_capability::CapabilityToken;
use penumbra_capability::attestation::ApprovalAttestation;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use uuid::Uuid;

/// Maximum allowed length (in bytes) of a [`PolicyEvaluationRecord`] rationale.
pub const MAX_POLICY_RATIONALE_BYTES: usize = 4096;

/// Domain separation prefix for [`crate::runtime_model::ShadowBranch::evaluation_digest`].
pub const EVALUATION_DIGEST_DOMAIN: &[u8] = b"penumbra/approval-eval-input/v1";

/// Principal kind that authorized a branch merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApproverKind {
    Human,
    Agent,
}

impl ApproverKind {
    /// Short lowercase identifier for logs and projections.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Agent => "agent",
        }
    }
}

/// Verdict emitted by a supervisor policy evaluation before requesting branch approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyVerdict {
    Approve,
    Escalate,
    Reject,
}

impl PolicyVerdict {
    /// Canonical byte tag for content-addressed commit hashing.
    #[must_use]
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Approve => 0,
            Self::Escalate => 1,
            Self::Reject => 2,
        }
    }
}

/// Deterministic record of the policy evaluation produced by an approving agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEvaluationRecord {
    pub policy_id: String,
    pub policy_version: String,
    /// SHA-256 digest of the branch evaluation inputs (`ShadowBranch::evaluation_digest`).
    pub inputs_digest: [u8; 32],
    pub verdict: PolicyVerdict,
    pub rationale: String,
}

impl PolicyEvaluationRecord {
    /// Validate non-empty fields and bounded rationale length.
    ///
    /// # Errors
    /// Returns a descriptive reason if any required field is blank or `rationale` exceeds
    /// [`MAX_POLICY_RATIONALE_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        if self.policy_id.trim().is_empty() {
            return Err("policy_id must not be empty".to_string());
        }
        if self.policy_version.trim().is_empty() {
            return Err("policy_version must not be empty".to_string());
        }
        if self.rationale.trim().is_empty() {
            return Err("policy evaluation rationale must not be empty".to_string());
        }
        if self.rationale.len() > MAX_POLICY_RATIONALE_BYTES {
            return Err(format!(
                "policy evaluation rationale exceeds {MAX_POLICY_RATIONALE_BYTES} bytes"
            ));
        }
        Ok(())
    }
}

/// Typed proof attached to `ApproveBranch`.
///
/// This type intentionally omits `Serialize` / `Deserialize` so that live `CapabilityToken`
/// secrets can never be persisted in state snapshots or history commits (Invariant 1).
#[derive(Clone, PartialEq, Eq)]
pub enum ApprovalProof {
    /// Human approval through the protected UI / console, with optional hardware attestation.
    Human {
        user_id: String,
        attestation: Option<ApprovalAttestation>,
    },
    /// Supervisor agent approval backed by a bounded capability token and policy evaluation record.
    Agent {
        agent_id: String,
        token: Box<CapabilityToken>,
        policy_evaluation: PolicyEvaluationRecord,
    },
}

impl fmt::Debug for ApprovalProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Human {
                user_id,
                attestation,
            } => f
                .debug_struct("ApprovalProof::Human")
                .field("user_id", user_id)
                .field("attestation", attestation)
                .finish(),
            Self::Agent {
                agent_id,
                token,
                policy_evaluation,
            } => f
                .debug_struct("ApprovalProof::Agent")
                .field("agent_id", agent_id)
                .field("token_id", &token.id)
                .field("token_subject", &token.subject)
                .field("signature", &"<redacted>")
                .field("policy_evaluation", policy_evaluation)
                .finish(),
        }
    }
}

impl ApprovalProof {
    #[must_use]
    pub fn approver_kind(&self) -> ApproverKind {
        match self {
            Self::Human { .. } => ApproverKind::Human,
            Self::Agent { .. } => ApproverKind::Agent,
        }
    }

    #[must_use]
    pub fn approver_id(&self) -> &str {
        match self {
            Self::Human { user_id, .. } => user_id,
            Self::Agent { agent_id, .. } => agent_id,
        }
    }

    /// Canonical label stored in `CommitMeta::approver` and `Provenance::approver`.
    ///
    /// Human approvers retain their bare `user_id` for backwards compatibility with existing
    /// commit logs and queries; agent approvers are prefixed with `agent:`.
    #[must_use]
    pub fn commit_approver_label(&self) -> String {
        match self {
            Self::Human { user_id, .. } => user_id.clone(),
            Self::Agent { agent_id, .. } => format!("agent:{agent_id}"),
        }
    }
}

/// Non-secret provenance entry recorded on a commit for every accepted approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub approver_kind: ApproverKind,
    pub approver_id: String,
    pub approver_token_id: Option<Uuid>,
    pub approver_scope_digest: Option<[u8; 32]>,
    pub device_id: Option<String>,
    pub signature_digest: Option<[u8; 32]>,
    pub policy_evaluation: Option<PolicyEvaluationRecord>,
    pub escalated: bool,
}

impl ApprovalRecord {
    /// Build a provenance record from a verified human approval.
    #[must_use]
    pub fn from_human(
        user_id: String,
        attestation: Option<&ApprovalAttestation>,
        escalated: bool,
    ) -> Self {
        Self {
            approver_kind: ApproverKind::Human,
            approver_id: user_id,
            approver_token_id: None,
            approver_scope_digest: None,
            device_id: attestation.map(|a| a.device_id.to_string()),
            signature_digest: attestation.map(|a| Sha256::digest(a.signature).into()),
            policy_evaluation: None,
            escalated,
        }
    }

    /// Build a provenance record from a verified supervisor agent approval (never storing token secrets).
    #[must_use]
    pub fn from_agent(
        agent_id: String,
        token: &CapabilityToken,
        policy_evaluation: PolicyEvaluationRecord,
        branch_escalated: bool,
    ) -> Self {
        let escalated = branch_escalated || policy_evaluation.verdict == PolicyVerdict::Escalate;
        Self {
            approver_kind: ApproverKind::Agent,
            approver_id: agent_id,
            approver_token_id: Some(token.id),
            approver_scope_digest: Some(token.scope_digest()),
            device_id: None,
            signature_digest: None,
            policy_evaluation: Some(policy_evaluation),
            escalated,
        }
    }
}
