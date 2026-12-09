//! Shared domain types and SQLite L2 table schema for synthetic manufacturing quote histories.
//!
//! Used identically by both [`crate::MemlayersQuoteStore`] and [`crate::RollingSummaryQuoteStore`]
//! so both approaches operate over the exact same events, authoritative contract rules, and
//! bounded search parameters.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

/// Shared bounded search hit cap for both `memlayers` and `rolling_summary + bounded_search`.
pub const QUOTE_SEARCH_MAX_HITS: usize = 3;
/// Shared excerpt character budget per hit for both arms.
pub const QUOTE_SEARCH_MAX_EXCERPT_CHARS: usize = 260;

pub(crate) const QUOTE_EVENTS_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS quote_events (
    stream_id TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK(seq >= 0),
    event_id TEXT NOT NULL,
    day TEXT NOT NULL,
    actor TEXT NOT NULL,
    kind TEXT NOT NULL,
    primary_text TEXT NOT NULL,
    details_text TEXT,
    payload_json TEXT NOT NULL,
    PRIMARY KEY (stream_id, seq),
    UNIQUE (stream_id, event_id)
);
";

/// Structured quote-history event variants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuoteEventKind {
    DrawingRevision {
        drawing_id: String,
        revision: String,
        part_number: String,
        status: String,
        notes: String,
    },
    Approval {
        subject: String,
        approved_ref: String,
        approver: String,
        conditions: Option<String>,
    },
    OneOffException {
        topic: String,
        scope: String,
        granted_value: String,
        reusable: bool,
        rationale: String,
    },
    /// Added to measure the work of introducing one new event type + correction rule across
    /// both `memlayers` and `rolling_summary + bounded_search`.
    ValidityNotice {
        target_topic: String,
        revoked_or_expired: bool,
        details: String,
    },
    GeneralNote {
        topic: String,
        details: String,
    },
}

impl QuoteEventKind {
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::DrawingRevision { .. } => "drawing_revision",
            Self::Approval { .. } => "approval",
            Self::OneOffException { .. } => "one_off_exception",
            Self::ValidityNotice { .. } => "validity_notice",
            Self::GeneralNote { .. } => "general_note",
        }
    }

    /// Canonical structured single-line primary text stored in L2 and indexed by FTS5.
    pub fn primary_text(&self) -> String {
        match self {
            Self::DrawingRevision {
                drawing_id,
                revision,
                part_number,
                status,
                notes,
            } => format!(
                "[DRAWING_REVISION] {drawing_id} {revision} (Part {part_number}) status={status}: {notes}"
            ),
            Self::Approval {
                subject,
                approved_ref,
                approver,
                conditions,
            } => match conditions {
                Some(cond) if !cond.trim().is_empty() => format!(
                    "[APPROVAL] {subject}: approved {approved_ref} by {approver}. Conditions: {cond}"
                ),
                _ => format!("[APPROVAL] {subject}: approved {approved_ref} by {approver}."),
            },
            Self::OneOffException {
                topic,
                scope,
                granted_value,
                reusable,
                rationale,
            } => {
                let reuse_label = if *reusable {
                    "reusable for repeat orders"
                } else {
                    "ONE-OFF ONLY, NOT reusable for future/repeat orders"
                };
                format!(
                    "[ONE_OFF_EXCEPTION] {topic} ({scope}): {granted_value} ({reuse_label}). Rationale: {rationale}"
                )
            }
            Self::ValidityNotice {
                target_topic,
                revoked_or_expired,
                details,
            } => {
                let state = if *revoked_or_expired {
                    "REVOKED/EXPIRED"
                } else {
                    "EXTENDED"
                };
                format!("[VALIDITY_NOTICE] {target_topic} ({state}): {details}")
            }
            Self::GeneralNote { topic, details } => format!("[NOTE] {topic}: {details}"),
        }
    }
}

/// One quote-history event appended by the host application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteEvent {
    pub day: String,
    pub actor: String,
    pub kind: QuoteEventKind,
    pub details: Option<String>,
}

/// Persisted row returned from `quote_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteEventRow {
    pub seq: u64,
    pub event_id: String,
    pub day: String,
    pub actor: String,
    pub kind_tag: String,
    pub primary_text: String,
    pub details_text: Option<String>,
    pub payload_json: String,
}

impl QuoteEventRow {
    /// Parse the persisted JSON payload back into its strongly typed [`QuoteEventKind`].
    pub fn parse_kind(&self) -> Result<QuoteEventKind, serde_json::Error> {
        serde_json::from_str(&self.payload_json)
    }
}

/// Authoritative customer contract or quality rule injected identically into all arms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthoritativeRule {
    pub key: String,
    pub category: String,
    pub effective_day: String,
    pub text: String,
}

/// Common bounded search hit shape returned by both stores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteSearchHit {
    pub event_id: String,
    pub seq: u64,
    pub day: String,
    pub actor: String,
    pub excerpt: String,
}

/// Open a SQLite connection configured with WAL mode and busy timeout for concurrent tests.
pub fn open_wal_connection(path: &Path) -> Result<Connection, rusqlite::Error> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    Ok(conn)
}

pub(crate) fn ensure_quote_events_table(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(QUOTE_EVENTS_SCHEMA_SQL)
}

pub(crate) fn append_quote_event(
    conn: &Connection,
    stream_id: &str,
    event: &QuoteEvent,
) -> Result<(u64, String), rusqlite::Error> {
    let next_seq: i64 = conn.query_row(
        "SELECT COALESCE(MAX(seq) + 1, 0) FROM quote_events WHERE stream_id = ?1",
        [stream_id],
        |row| row.get(0),
    )?;
    let seq = u64::try_from(next_seq).unwrap_or(0);
    let event_id = format!("qt:{seq}");
    let primary_text = event.kind.primary_text();
    let payload_json = serde_json::to_string(&event.kind).unwrap_or_else(|_| "{}".to_owned());
    conn.execute(
        "INSERT INTO quote_events \
         (stream_id, seq, event_id, day, actor, kind, primary_text, details_text, payload_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            stream_id,
            next_seq,
            event_id,
            event.day,
            event.actor,
            event.kind.tag(),
            primary_text,
            event.details,
            payload_json,
        ],
    )?;
    Ok((seq, event_id))
}

pub(crate) fn count_quote_events(
    conn: &Connection,
    stream_id: &str,
) -> Result<u64, rusqlite::Error> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM quote_events WHERE stream_id = ?1",
        [stream_id],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(count).unwrap_or(0))
}

pub(crate) fn read_quote_events_range(
    conn: &Connection,
    stream_id: &str,
    start_seq: u64,
    limit: usize,
) -> Result<Vec<QuoteEventRow>, rusqlite::Error> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT seq, event_id, day, actor, kind, primary_text, details_text, payload_json \
         FROM quote_events WHERE stream_id = ?1 AND seq >= ?2 ORDER BY seq LIMIT ?3",
    )?;
    let rows = stmt.query_map(
        params![stream_id, start_seq as i64, limit as i64],
        map_quote_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(crate) fn get_quote_event_by_seq(
    conn: &Connection,
    stream_id: &str,
    seq: u64,
) -> Result<Option<QuoteEventRow>, rusqlite::Error> {
    conn.query_row(
        "SELECT seq, event_id, day, actor, kind, primary_text, details_text, payload_json \
         FROM quote_events WHERE stream_id = ?1 AND seq = ?2",
        params![stream_id, seq as i64],
        map_quote_row,
    )
    .optional()
}

pub(crate) fn get_quote_event_by_id(
    conn: &Connection,
    stream_id: &str,
    event_id: &str,
) -> Result<Option<QuoteEventRow>, rusqlite::Error> {
    conn.query_row(
        "SELECT seq, event_id, day, actor, kind, primary_text, details_text, payload_json \
         FROM quote_events WHERE stream_id = ?1 AND event_id = ?2",
        params![stream_id, event_id],
        map_quote_row,
    )
    .optional()
}

fn map_quote_row(row: &rusqlite::Row<'_>) -> Result<QuoteEventRow, rusqlite::Error> {
    Ok(QuoteEventRow {
        seq: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
        event_id: row.get(1)?,
        day: row.get(2)?,
        actor: row.get(3)?,
        kind_tag: row.get(4)?,
        primary_text: row.get(5)?,
        details_text: row.get(6)?,
        payload_json: row.get(7)?,
    })
}

/// Format an event row consistently for recent-tail or chunk update prompts.
pub fn format_quote_event_line(row: &QuoteEventRow) -> String {
    match row.details_text.as_deref() {
        Some(details) if !details.trim().is_empty() => format!(
            "[{} | {} | {}] {} | Details: {}",
            row.event_id, row.day, row.actor, row.primary_text, details
        ),
        _ => format!(
            "[{} | {} | {}] {}",
            row.event_id, row.day, row.actor, row.primary_text
        ),
    }
}
