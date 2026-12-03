//! The branch decision ledger (`feat/approval-ledger`, ADR-0089).
//!
//! A commit is sealed only when an approval changed the tree (ADR-0082 §5), so the commit DAG
//! cannot be the record of who approved what: approving a Git push, a fetch or a mount leaves no
//! commit. The ledger is that record. Every approval and every rejection of a `ShadowBranch`
//! appends one [`DecisionEntry`], whether or not it sealed a commit.
//!
//! The ledger is append-only and hash-chained: each record's id covers the previous record's id
//! and the entry, so a removed, reordered or altered record breaks [`DecisionLedger::verify`]. It
//! holds only non-secret data: [`ApprovalRecord`]s keep token ids and digests, never secrets
//! (invariant 1).
//!
//! The store builds the entry and hands it to the domain through the defaulted
//! `StateDomain::record_decision` hook, like `seal_commit`. A domain that keeps history stores the
//! ledger in its state, so snapshots, the state digest, the Merkle root and replication cover it.

use crate::approval::ApprovalRecord;
use crate::core_types::HlcTimestamp;
use crate::runtime_model::{BranchId, EffectId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Domain separation prefix for [`LedgerRecord`] ids.
pub const LEDGER_HASH_PREFIX: &[u8] = b"penumbra/decision-ledger/v1";

/// What was decided about a branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BranchDecision {
    /// The branch was merged into Main.
    Approved {
        /// Every approval the store accepted, in the order given (an agent, then a human, when
        /// the acceptance policy asked for both).
        approvals: Vec<ApprovalRecord>,
        /// The effect the approval started, if the branch held one.
        effect_id: Option<EffectId>,
        /// The commit the approval sealed (hex id). `None` when the tree did not change.
        commit: Option<String>,
    },
    /// The branch was discarded.
    Rejected {
        /// Who rejected it, as the caller named itself.
        rejected_by: String,
    },
}

/// One decision about a branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionEntry {
    pub hlc: HlcTimestamp,
    pub branch_id: BranchId,
    /// The agent whose work the branch held.
    pub agent_id: String,
    /// `ShadowBranch::evaluation_digest` when the decision was made: the domain, branch, base
    /// revision, actions, diff, escalation and pending effect. A supervisor's
    /// `PolicyEvaluationRecord::inputs_digest` equals it.
    pub branch_digest: [u8; 32],
    pub decision: BranchDecision,
}

/// An entry with its place in the chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerRecord {
    /// SHA-256 over [`LEDGER_HASH_PREFIX`], `prev` and the entry.
    pub id: [u8; 32],
    /// The previous record's id; `None` for the first.
    pub prev: Option<[u8; 32]>,
    pub entry: DecisionEntry,
}

impl LedgerRecord {
    /// The id a record with this predecessor and entry must have.
    #[must_use]
    pub fn compute_id(prev: Option<&[u8; 32]>, entry: &DecisionEntry) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(LEDGER_HASH_PREFIX);
        match prev {
            Some(prev) => {
                hasher.update([1]);
                hasher.update(prev);
            }
            None => hasher.update([0]),
        }
        // Every field is a fixed struct, enum or sequence, so the JSON form is canonical for a
        // given version of these types.
        let body = serde_json::to_vec(entry).expect("a decision entry always serializes");
        hasher.update((body.len() as u64).to_be_bytes());
        hasher.update(&body);
        hasher.finalize().into()
    }
}

/// The append-only, hash-chained list of branch decisions.
///
/// The persistent vector shares its storage, so cloning a state that holds the ledger is cheap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionLedger {
    records: imbl::Vector<LedgerRecord>,
}

impl DecisionLedger {
    /// A ledger with `entry` appended.
    #[must_use]
    pub fn append(&self, entry: DecisionEntry) -> Self {
        let prev = self.head().copied();
        let id = LedgerRecord::compute_id(prev.as_ref(), &entry);
        let mut next = self.clone();
        next.records.push_back(LedgerRecord { id, prev, entry });
        next
    }

    /// The newest record's id.
    #[must_use]
    pub fn head(&self) -> Option<&[u8; 32]> {
        self.records.last().map(|r| &r.id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Records, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &LedgerRecord> {
        self.records.iter()
    }

    /// Records about one branch, oldest first.
    pub fn for_branch(&self, branch_id: BranchId) -> impl Iterator<Item = &LedgerRecord> {
        self.iter().filter(move |r| r.entry.branch_id == branch_id)
    }

    /// Checks that every record links to the one before it and that its id matches its content.
    ///
    /// # Errors
    /// The position of the first record that does not.
    pub fn verify(&self) -> Result<(), String> {
        let mut prev: Option<[u8; 32]> = None;
        for (i, record) in self.iter().enumerate() {
            if record.prev != prev {
                return Err(format!(
                    "ledger record {i} does not link to the record before it"
                ));
            }
            if record.id != LedgerRecord::compute_id(prev.as_ref(), &record.entry) {
                return Err(format!("ledger record {i} does not match its id"));
            }
            prev = Some(record.id);
        }
        Ok(())
    }
}
