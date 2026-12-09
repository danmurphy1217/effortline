//! Reusable three-layer agent memory framework:
//! - **L2 ([`EventLog`]):** Read-only interface over the host app's lossless, original event log
//!   with stable [`EventId`]s, timestamps, and bounded reads (no transcript duplication).
//! - **L1 ([`SearchPolicy`], [`SearchQuery`], [`SearchHit`]):** Bounded SQLite contentless FTS5
//!   search over eligible events returning dated excerpts and stable source IDs.
//! - **L0 ([`CachePolicy`], [`DefaultCachePolicy`], [`ViewSnapshot`], [`MarkdownViewRenderer`]):**
//!   Host-controlled, source-linked materialized views with atomic rebuilds, custom admission and
//!   invalidation hooks, source grounding verification, and explicit staleness signaling.
//! - **Suppression ([`SuppressionReport`]):** Host defines Clear/Forget scope; [`MemoryStore`]
//!   enforces it in code across L2 reads, adjacent windows, L1 search/rebuilds, and L0 views
//!   without persisting text tombstones.

pub mod cache;
pub mod event_log;
pub mod search;
pub mod store;
pub mod suppression;

pub use cache::{
    lexical_source_support, AdmissionDecision, Authority, CacheEntry, CacheFreshness,
    CacheMutation, CachePolicy, ConflictResolution, DefaultCachePolicy, EntryStatus,
    InvalidationDecision, MarkdownViewRenderer, MutationAction, RefreshOutcome, SourceVerification,
    ViewSnapshot, DEFAULT_MAX_VIEW_CHARS,
};
pub use event_log::{EventId, EventLog, EventRecord, InMemoryEventLog, SqlEventLog};
pub use search::{
    FieldFilter, MatchedField, SearchHit, SearchOrdering, SearchPolicy, SearchQuery,
    DEFAULT_MAX_EXCERPT_CHARS, DEFAULT_MAX_SEARCH_HITS,
};
pub use store::{MemoryStore, PreparedIndexRebuild, DEFAULT_NAMESPACE};
pub use suppression::{LayerState, SuppressionReport};

use std::fmt;

/// Typed errors returned by `memlayers` storage and host-log operations.
#[derive(Debug)]
pub enum MemoryError {
    /// Underlying SQLite / SQLCipher database error.
    Database(rusqlite::Error),
    /// Host [`EventLog`] returned an error.
    HostLog(String),
    /// Persisted internal state failed integrity or bounds conversion.
    CorruptState,
    /// Optimistic concurrency check failed: the stream's view or suppression state changed
    /// between reading L2 and publishing a cache/index update. Callers should re-read and retry.
    StaleRevision { expected: i64, actual: i64 },
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(err) => write!(f, "memlayers database error: {err}"),
            Self::HostLog(msg) => write!(f, "host event log error: {msg}"),
            Self::CorruptState => write!(f, "corrupt memlayers state"),
            Self::StaleRevision { expected, actual } => write!(
                f,
                "stale memlayers revision: expected {expected}, actual {actual}"
            ),
        }
    }
}

impl std::error::Error for MemoryError {}

impl From<rusqlite::Error> for MemoryError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Database(value)
    }
}
