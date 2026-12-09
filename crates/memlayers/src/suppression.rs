//! Code-enforced Clear / Forget suppression metadata.
//!
//! Host applications define *what* scope to clear or forget (a watermark sequence, explicit event
//! sequences, or a transient forget-time predicate). The framework persists **only** integer
//! sequence numbers and watermarks — never text tombstones — and enforces eligibility across
//! every L2 read, L1 search/index rebuild, and L0 cache batch/rebuild/verification path.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Snapshot of the persisted watermark and projection state for a view namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerState {
    pub namespace: String,
    /// Events strictly before this sequence are cleared for model use.
    pub clear_before_seq: u64,
    /// Events up to (exclusive) this sequence have been projected into L0.
    pub projected_through_seq: u64,
    /// Monotonic revision bumped whenever L0 or suppression state changes.
    pub view_revision: i64,
    /// Consecutive L0 refresh failures since the last successful commit.
    pub projection_failures: u32,
    /// Optional reason string from the latest failed refresh.
    pub last_failure_reason: Option<String>,
}

/// Summary returned by a Clear or Forget operation so the host app can coordinate any app-owned
/// side artifacts (such as legacy summaries or external profiles) without persisting tombstones.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SuppressionReport {
    /// New `clear_before_seq` watermark after the operation.
    pub clear_before_seq: u64,
    /// Event sequences explicitly suppressed during this call (sorted, deduplicated).
    pub suppressed_seqs: Vec<u64>,
    /// Number of L0 cache entries removed because they cited suppressed events or matched the
    /// host's forget-time entry predicate.
    pub purged_cache_entries: usize,
}

/// Helper encapsulating eligibility checks against persisted watermark + suppressed sequences.
#[derive(Debug, Clone)]
pub(crate) struct Eligibility {
    pub(crate) clear_before_seq: u64,
    pub(crate) suppressed: HashSet<u64>,
}

impl Eligibility {
    pub(crate) fn is_eligible(&self, seq: u64) -> bool {
        seq >= self.clear_before_seq && !self.suppressed.contains(&seq)
    }

    pub(crate) fn covers_ineligible(&self, exclusive_end_seq: u64) -> bool {
        if exclusive_end_seq == 0 {
            return false;
        }
        if self.clear_before_seq > 0 {
            return true;
        }
        self.suppressed.iter().any(|&seq| seq < exclusive_end_seq)
    }
}
