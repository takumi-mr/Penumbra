//! Commit metadata for retained Main history (`feat/vfs-history`、ADR-0059 §2 / ADR-0081)。
//!
//! A commit needs store-level metadata that a pure `StateDomain::transition` cannot see: the
//! HLC stamp, the origin (human or which agent), the approver, and provenance digests. The store
//! assembles these into a [`CommitMeta`] and hands it to the domain via the defaulted
//! `StateDomain::seal_commit` / `StateDomain::restore_commit` hooks. Domains that do not implement
//! history simply keep the no-op defaults, so they are unaffected.
//!
//! This module deliberately stops short of the commit DAG itself. The DAG is domain-native
//! (`penumbra_vfs::history` for the VFS) because the domain owns the root-tree representation,
//! garbage collection and Merkle leaves. Here we keep only the metadata that the store owns.

use crate::approval::ApprovalRecord;
use crate::core_types::HlcTimestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The acting party recorded on a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommitOrigin {
    /// A human through physical or protected-UI input.
    Human { user_id: String },
    /// An AI agent (the agent id; the capability is recorded in [`Provenance`]).
    Agent { agent_id: String },
    /// An OS-internal transition (effect result applied, etc.).
    System,
    /// A commit fetched from an external Git remote (ADR-0082). It keeps the remote's own id and
    /// the author and committer lines as Git wrote them, so it can be recognized and re-exported.
    Imported {
        /// The remote alias it was fetched from.
        source: String,
        /// The commit's Git (SHA-1) id.
        git_id: String,
        /// The `author` line: `Name <email> <seconds> <zone>`.
        author: String,
        /// The `committer` line.
        committer: String,
    },
}

impl CommitOrigin {
    /// A short human-readable label (audit and conflict reports).
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Human { user_id } => format!("human:{user_id}"),
            Self::Agent { agent_id } => format!("agent:{agent_id}"),
            Self::System => "system".to_string(),
            Self::Imported { source, git_id, .. } => {
                format!("imported:{source}:{}", &git_id[..12.min(git_id.len())])
            }
        }
    }
}

/// Provenance digests recorded on a commit (ADR-0059 §2).
///
/// Token secrets and HMAC signatures are never stored (invariant 1). The caveat list and the ECDSA
/// approval signature are public values, so only their SHA-256 digests are recorded. Prompts are
/// not recorded unless a deployment opts in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// The agent that produced the change, if any.
    pub agent_id: Option<String>,
    /// The capability token's id (not its secret), when the change was authorized by a token.
    pub token_id: Option<Uuid>,
    /// The token subject (the grantee).
    pub subject: Option<String>,
    /// SHA-256 of the token's non-secret scope: allowed actions, resource prefix, side-effect
    /// ceiling, effect budget, expiry and caveats (never the signature).
    pub scope_digest: Option<[u8; 32]>,
    /// The human or supervisor label that approved the change, if separate from the origin.
    pub approver: Option<String>,
    /// SHA-256 of the approval signature bytes, for irreversible changes (ADR-0041).
    pub approval_signature_digest: Option<[u8; 32]>,
    /// Typed records for every approval proof accepted for this commit (ADR-0061 / ADR-0086).
    #[serde(default)]
    pub approvals: Vec<ApprovalRecord>,
}

impl Provenance {
    /// Build provenance from a verified token, keeping only non-secret digests.
    #[must_use]
    pub fn from_token(
        token: &penumbra_capability::CapabilityToken,
        agent_id: Option<String>,
    ) -> Self {
        Self {
            agent_id,
            token_id: Some(token.id),
            subject: Some(token.subject.clone()),
            scope_digest: Some(token.scope_digest()),
            approver: None,
            approval_signature_digest: None,
            approvals: Vec::new(),
        }
    }

    /// Record an accepted approval proof onto this provenance block.
    pub fn record_approval(&mut self, record: ApprovalRecord, approver_label: String) {
        self.approver = Some(approver_label);
        if let Some(sig) = record.signature_digest {
            self.approval_signature_digest = Some(sig);
        }
        self.approvals.push(record);
    }
}

/// The store-owned metadata a domain needs to seal (or restore) a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMeta {
    pub hlc: HlcTimestamp,
    pub origin: CommitOrigin,
    /// The human approver, if the commit was sealed by an approval rather than by the origin itself.
    pub approver: Option<String>,
    pub provenance: Provenance,
    pub message: Option<String>,
}

impl CommitMeta {
    /// A commit sealed by an OS-internal transition (effect result applied), with no provenance.
    #[must_use]
    pub fn system(hlc: HlcTimestamp) -> Self {
        Self {
            hlc,
            origin: CommitOrigin::System,
            approver: None,
            provenance: Provenance::default(),
            message: None,
        }
    }
}
