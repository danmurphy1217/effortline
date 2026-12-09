//! L2 — Raw event log contract.
//!
//! Host applications own their original, lossless event log (e.g. an encrypted chat table, an
//! issue/decision thread log, or an append-only audit stream). `memlayers` reads through
//! [`EventLog`] without copying or duplicating host transcripts.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Stable, opaque identifier for a host-owned L2 event (for example `"turn:7"` or `"dec:12"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventId(pub String);

impl EventId {
    /// Create a new event ID from any string-like value.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Borrow the underlying string identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for EventId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for EventId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// One verbatim event projected from the host application's L2 event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRecord {
    /// Stable host-assigned identifier for citations and source links.
    pub id: EventId,
    /// Strictly increasing zero-based sequence index in the host log.
    pub seq: u64,
    /// ISO-8601 date (`YYYY-MM-DD`) or timestamp string for ordering and date-range filters.
    pub timestamp: String,
    /// Host-defined role or speaker label (e.g. `"user"`, `"author"`, `"system"`).
    pub role: String,
    /// Primary verbatim text (e.g. user message or decision entry).
    pub content: String,
    /// Optional secondary verbatim text bound to the same sequence (e.g. paired assistant reply
    /// or discussion comment). Indexed separately with configurable BM25 weight and always paired
    /// with `content` when returned as a search hit so context is never orphaned.
    pub secondary_content: Option<String>,
}

/// Read-only interface over the host application's lossless L2 event log.
///
/// Implementations should read directly from the host's canonical storage (such as an existing
/// SQLite/SQLCipher table) rather than duplicating history.
pub trait EventLog {
    /// Host-specific storage error type.
    type Error: fmt::Display;

    /// Total number of events currently persisted in the log (`0..event_count()`).
    fn event_count(&self) -> Result<u64, Self::Error>;

    /// Read up to `limit` events starting at sequence `start_seq`, in ascending `seq` order.
    fn read_range(&self, start_seq: u64, limit: usize) -> Result<Vec<EventRecord>, Self::Error>;

    /// Read a single event by its sequence index.
    fn get_by_seq(&self, seq: u64) -> Result<Option<EventRecord>, Self::Error>;

    /// Read a single event by its stable [`EventId`].
    fn get_by_id(&self, id: &EventId) -> Result<Option<EventRecord>, Self::Error>;

    /// Read a bounded window `[center_seq - radius ..= center_seq + radius]` in ascending order.
    fn read_window(&self, center_seq: u64, radius: usize) -> Result<Vec<EventRecord>, Self::Error> {
        let radius_u64 = u64::try_from(radius).unwrap_or(u64::MAX);
        let lo = center_seq.saturating_sub(radius_u64);
        let span = radius.saturating_mul(2).saturating_add(1);
        let mut events = self.read_range(lo, span)?;
        let hi = center_seq.saturating_add(radius_u64);
        events.retain(|event| event.seq >= lo && event.seq <= hi);
        Ok(events)
    }
}

/// Connection-backed read-only interface for SQLite/SQLCipher hosts whose canonical L2 table
/// lives in the same SQLite database as `memlayers`.
///
/// Unlike [`EventLog`], every method receives `&rusqlite::Connection` from [`crate::MemoryStore`]
/// so Forget, index rebuilds, and L0 projection writes read canonical L2 rows directly through
/// the active `IMMEDIATE` write transaction (`&*tx`) without copying the log into memory.
pub trait SqlEventLog {
    /// Host-specific storage error type.
    type Error: fmt::Display;

    /// Total number of events currently persisted in the log (`0..event_count(conn)`).
    fn event_count(&self, conn: &Connection) -> Result<u64, Self::Error>;

    /// Read up to `limit` events starting at sequence `start_seq`, in ascending `seq` order.
    fn read_range(
        &self,
        conn: &Connection,
        start_seq: u64,
        limit: usize,
    ) -> Result<Vec<EventRecord>, Self::Error>;

    /// Read a single event by its sequence index.
    fn get_by_seq(&self, conn: &Connection, seq: u64) -> Result<Option<EventRecord>, Self::Error>;

    /// Read a single event by its stable [`EventId`].
    fn get_by_id(
        &self,
        conn: &Connection,
        id: &EventId,
    ) -> Result<Option<EventRecord>, Self::Error>;

    /// Read a bounded window `[center_seq - radius ..= center_seq + radius]` in ascending order.
    fn read_window(
        &self,
        conn: &Connection,
        center_seq: u64,
        radius: usize,
    ) -> Result<Vec<EventRecord>, Self::Error> {
        let radius_u64 = u64::try_from(radius).unwrap_or(u64::MAX);
        let lo = center_seq.saturating_sub(radius_u64);
        let span = radius.saturating_mul(2).saturating_add(1);
        let mut events = self.read_range(conn, lo, span)?;
        let hi = center_seq.saturating_add(radius_u64);
        events.retain(|event| event.seq >= lo && event.seq <= hi);
        Ok(events)
    }
}

/// Lightweight in-memory [`EventLog`] for tests, prototypes, and non-SQLite hosts.
#[derive(Debug, Default, Clone)]
pub struct InMemoryEventLog {
    events: Vec<EventRecord>,
}

impl InMemoryEventLog {
    /// Create an empty in-memory event log.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one event and return its assigned sequence number.
    pub fn push(
        &mut self,
        id: impl Into<EventId>,
        timestamp: impl Into<String>,
        role: impl Into<String>,
        content: impl Into<String>,
        secondary_content: Option<String>,
    ) -> u64 {
        let seq = self.events.len() as u64;
        self.events.push(EventRecord {
            id: id.into(),
            seq,
            timestamp: timestamp.into(),
            role: role.into(),
            content: content.into(),
            secondary_content,
        });
        seq
    }

    /// Inspect all raw events stored in memory.
    pub fn raw_events(&self) -> &[EventRecord] {
        &self.events
    }
}

impl EventLog for InMemoryEventLog {
    type Error = std::convert::Infallible;

    fn event_count(&self) -> Result<u64, Self::Error> {
        Ok(self.events.len() as u64)
    }

    fn read_range(&self, start_seq: u64, limit: usize) -> Result<Vec<EventRecord>, Self::Error> {
        let start = usize::try_from(start_seq).unwrap_or(self.events.len());
        if start >= self.events.len() || limit == 0 {
            return Ok(Vec::new());
        }
        let end = start.saturating_add(limit).min(self.events.len());
        Ok(self.events[start..end].to_vec())
    }

    fn get_by_seq(&self, seq: u64) -> Result<Option<EventRecord>, Self::Error> {
        let idx = usize::try_from(seq).ok();
        Ok(idx.and_then(|i| self.events.get(i).cloned()))
    }

    fn get_by_id(&self, id: &EventId) -> Result<Option<EventRecord>, Self::Error> {
        Ok(self.events.iter().find(|event| &event.id == id).cloned())
    }
}
