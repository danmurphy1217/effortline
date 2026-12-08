//! Minimal Project-Decision Assistant adapter built solely on [`memlayers`]'s public API.
//!
//! Demonstrates plugging a completely different domain (engineering decisions, owners, changing
//! deadlines, superseded constraints, and locked ADRs) into `memlayers` with:
//! - Its own L2 SQLite table (`project_threads`) implementing [`memlayers::EventLog`] directly.
//! - Its own L0 schema ([`DecisionCategory`]) and custom [`DecisionCachePolicy`] implementing
//!   [`memlayers::CachePolicy`] (category allow-list, locked ADR precedence, custom freeze-lift
//!   invalidation, and lexical source grounding).
//! - Zero host-app dependencies and zero domain edits to `memlayers` core.

use memlayers::{
    lexical_source_support, AdmissionDecision, Authority, CacheEntry, CacheMutation, CachePolicy,
    ConflictResolution, EventId, EventLog, EventRecord, FieldFilter, InvalidationDecision,
    MarkdownViewRenderer, MemoryError, MemoryStore, MutationAction, RefreshOutcome, SearchHit,
    SearchOrdering, SearchPolicy, SearchQuery, SourceVerification, SuppressionReport, ViewSnapshot,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;

const DECISION_NAMESPACE: &str = "project_decisions";

const HOST_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS project_threads (
    stream_id TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK(seq >= 0),
    event_id TEXT NOT NULL,
    day TEXT NOT NULL,
    author TEXT NOT NULL,
    message TEXT NOT NULL,
    follow_up TEXT,
    PRIMARY KEY (stream_id, seq),
    UNIQUE (stream_id, event_id)
);

CREATE TABLE IF NOT EXISTS project_summary (
    stream_id TEXT PRIMARY KEY,
    summary_text TEXT NOT NULL,
    events_covered INTEGER NOT NULL CHECK(events_covered >= 0)
);
";

/// Domain-specific categories for the project-decision assistant's L0 materialized view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionCategory {
    Decision,
    Owner,
    Deadline,
    Constraint,
}

impl DecisionCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Owner => "owner",
            Self::Deadline => "deadline",
            Self::Constraint => "constraint",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "decision" => Some(Self::Decision),
            "owner" => Some(Self::Owner),
            "deadline" => Some(Self::Deadline),
            "constraint" => Some(Self::Constraint),
            _ => None,
        }
    }
}

/// One raw thread entry stored in the host's `project_threads` L2 table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMessage {
    pub day: String,
    pub author: String,
    pub message: String,
    pub follow_up: Option<String>,
}

/// Custom [`CachePolicy`] for the project-decision domain:
/// - Admits only `decision`, `owner`, `deadline`, and `constraint` entries.
/// - Preserves locked ADRs (`Authority::PINNED`) over lower-authority derived chat updates.
/// - Automatically invalidates active `constraint` entries mentioning a freeze when a new thread
///   event explicitly states the freeze is lifted or waived.
/// - Grounds derived entries against their cited L2 thread messages via `lexical_source_support`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DecisionCachePolicy;

impl CachePolicy for DecisionCachePolicy {
    fn admit(&self, mutation: &CacheMutation, _existing: Option<&CacheEntry>) -> AdmissionDecision {
        let cat = mutation.category.trim().to_lowercase();
        if DecisionCategory::parse(&cat).is_none() || mutation.key.trim().is_empty() {
            return AdmissionDecision::Reject;
        }
        if mutation.action == MutationAction::Set && mutation.value.trim().is_empty() {
            return AdmissionDecision::Reject;
        }
        AdmissionDecision::Accept
    }

    fn resolve_conflict(
        &self,
        existing: &CacheEntry,
        incoming: &CacheMutation,
    ) -> ConflictResolution {
        if incoming.authority < existing.authority {
            return ConflictResolution::KeepExisting;
        }
        match incoming.action {
            MutationAction::Set => ConflictResolution::Supersede,
            MutationAction::Resolve => ConflictResolution::Resolve,
            MutationAction::Invalidate => ConflictResolution::Invalidate,
            MutationAction::Remove => ConflictResolution::Remove,
        }
    }

    fn evaluate_invalidation(
        &self,
        existing: &CacheEntry,
        batch_events: &[EventRecord],
    ) -> InvalidationDecision {
        if existing.category == DecisionCategory::Constraint.as_str()
            && !existing.pinned
            && existing.value.to_lowercase().contains("freeze")
            && batch_events.iter().any(|event| {
                let lower = event.content.to_lowercase();
                lower.contains("freeze") && (lower.contains("lifted") || lower.contains("waived"))
            })
        {
            return InvalidationDecision::Resolve;
        }
        InvalidationDecision::Keep
    }

    fn verify_source(&self, entry: &CacheEntry, sources: &[EventRecord]) -> SourceVerification {
        if entry.pinned {
            return SourceVerification::Verified;
        }
        if sources.is_empty() {
            return SourceVerification::Unverified;
        }
        let mut combined_text = String::new();
        let mut combined_day = String::new();
        for src in sources {
            combined_text.push_str(&src.content);
            combined_text.push(' ');
            combined_day.push_str(&src.timestamp);
            combined_day.push(' ');
        }
        if lexical_source_support(&entry.value, &combined_text, &combined_day, 1, 3) {
            SourceVerification::Verified
        } else {
            SourceVerification::Unverified
        }
    }
}

/// Zero-copy [`EventLog`] directly over `project_threads` for one `stream_id`.
struct ProjectThreadLog<'a> {
    conn: &'a Connection,
    stream_id: &'a str,
}

impl EventLog for ProjectThreadLog<'_> {
    type Error = rusqlite::Error;

    fn event_count(&self) -> Result<u64, Self::Error> {
        let count: i64 = self.conn.query_row(
            "SELECT count(*) FROM project_threads WHERE stream_id = ?1",
            [self.stream_id],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    fn read_range(&self, start_seq: u64, limit: usize) -> Result<Vec<EventRecord>, Self::Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT seq, event_id, day, author, message, follow_up \
             FROM project_threads WHERE stream_id = ?1 AND seq >= ?2 ORDER BY seq LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![self.stream_id, start_seq as i64, limit as i64],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, event_id, day, author, message, follow_up) = row?;
            out.push(EventRecord {
                id: EventId::new(event_id),
                seq: u64::try_from(seq).unwrap_or(0),
                timestamp: day,
                role: author,
                content: message,
                secondary_content: follow_up,
            });
        }
        Ok(out)
    }

    fn get_by_seq(&self, seq: u64) -> Result<Option<EventRecord>, Self::Error> {
        let row: Option<(String, String, String, String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT event_id, day, author, message, follow_up \
                 FROM project_threads WHERE stream_id = ?1 AND seq = ?2",
                params![self.stream_id, seq as i64],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        Ok(
            row.map(|(event_id, day, author, message, follow_up)| EventRecord {
                id: EventId::new(event_id),
                seq,
                timestamp: day,
                role: author,
                content: message,
                secondary_content: follow_up,
            }),
        )
    }

    fn get_by_id(&self, id: &EventId) -> Result<Option<EventRecord>, Self::Error> {
        let row: Option<(i64, String, String, String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT seq, day, author, message, follow_up \
                 FROM project_threads WHERE stream_id = ?1 AND event_id = ?2",
                params![self.stream_id, id.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        Ok(
            row.map(|(seq, day, author, message, follow_up)| EventRecord {
                id: id.clone(),
                seq: u64::try_from(seq).unwrap_or(0),
                timestamp: day,
                role: author,
                content: message,
                secondary_content: follow_up,
            }),
        )
    }
}

struct SnapshotLog {
    events: Vec<EventRecord>,
}

impl EventLog for SnapshotLog {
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
        Ok(usize::try_from(seq)
            .ok()
            .and_then(|i| self.events.get(i).cloned()))
    }

    fn get_by_id(&self, id: &EventId) -> Result<Option<EventRecord>, Self::Error> {
        Ok(self.events.iter().find(|e| &e.id == id).cloned())
    }
}

/// Complete host repository for the minimal Project-Decision Assistant fixture.
pub struct ProjectDecisionStore {
    conn: Connection,
    stream_id: String,
    mem: MemoryStore,
}

impl ProjectDecisionStore {
    /// Open or create a SQLite database backing the default `project_decisions` stream.
    pub fn open(path: &Path) -> Result<Self, MemoryError> {
        Self::open_stream(path, DECISION_NAMESPACE)
    }

    /// Open or create a SQLite database scoped to a specific `stream_id` so multiple project
    /// streams can safely coexist in one SQLite database with overlapping sequence numbers.
    pub fn open_stream(path: &Path, stream_id: &str) -> Result<Self, MemoryError> {
        let conn = Connection::open(path)?;
        conn.execute_batch(HOST_SCHEMA_SQL)?;
        let mem = MemoryStore::new(stream_id).with_search_policy(
            SearchPolicy::default()
                .with_labels("Author", "Notes")
                .with_max_hits(3)
                .with_max_excerpt_chars(280)
                .with_bm25_weights(2.0, 0.5)
                .with_ordering(SearchOrdering::NewestFirst),
        );
        let canonical_stream = mem.namespace().to_owned();
        mem.ensure_schema(&conn)?;
        Ok(Self {
            conn,
            stream_id: canonical_stream,
            mem,
        })
    }

    fn thread_log(&self) -> ProjectThreadLog<'_> {
        ProjectThreadLog {
            conn: &self.conn,
            stream_id: &self.stream_id,
        }
    }

    /// Format stable host event ID (`"dec:<seq>"`).
    pub fn event_id_for_seq(seq: u64) -> EventId {
        EventId::new(format!("dec:{seq}"))
    }

    fn snapshot_log(&self) -> Result<SnapshotLog, MemoryError> {
        let direct = self.thread_log();
        let total = direct.event_count()?;
        let events = direct.read_range(0, usize::try_from(total).unwrap_or(usize::MAX))?;
        Ok(SnapshotLog { events })
    }

    /// Append raw thread messages into this stream's L2 `project_threads` rows.
    pub fn append_messages(&mut self, messages: &[ThreadMessage]) -> Result<u64, MemoryError> {
        let mut next_seq = self.thread_log().event_count()?;
        let stream_id = self.stream_id.clone();
        let tx = self.conn.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO project_threads (stream_id, seq, event_id, day, author, message, follow_up) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for msg in messages {
                let id = Self::event_id_for_seq(next_seq);
                insert.execute(params![
                    &stream_id,
                    next_seq as i64,
                    id.as_str(),
                    &msg.day,
                    &msg.author,
                    &msg.message,
                    msg.follow_up.as_deref(),
                ])?;
                next_seq += 1;
            }
        }
        tx.commit()?;
        Ok(next_seq)
    }

    /// Save a baseline rolling summary for this stream.
    pub fn save_summary(&mut self, text: &str, events_covered: u64) -> Result<(), MemoryError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO project_summary (stream_id, summary_text, events_covered) \
             VALUES (?1, ?2, ?3)",
            params![&self.stream_id, text, events_covered as i64],
        )?;
        Ok(())
    }

    /// Read the baseline summary for this stream.
    pub fn raw_summary(&self) -> Result<Option<(String, u64)>, MemoryError> {
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT summary_text, events_covered FROM project_summary WHERE stream_id = ?1",
                [&self.stream_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(text, covered)| (text, u64::try_from(covered).unwrap_or(0))))
    }

    /// Read all raw thread messages for this stream.
    pub fn raw_messages(&self) -> Result<Vec<EventRecord>, MemoryError> {
        let log = self.thread_log();
        let total = log.event_count()?;
        Ok(log.read_range(0, usize::try_from(total).unwrap_or(usize::MAX))?)
    }

    /// Read eligible L2 events starting at `from_seq` (suppression enforced in code).
    pub fn eligible_events_from(&self, from_seq: u64) -> Result<Vec<EventRecord>, MemoryError> {
        let log = self.thread_log();
        self.mem.eligible_events_from(&self.conn, &log, from_seq)
    }

    /// Read an adjacent window of eligible L2 events (suppression enforced in code).
    pub fn read_eligible_window(
        &self,
        center_seq: u64,
        radius: usize,
    ) -> Result<Vec<EventRecord>, MemoryError> {
        let log = self.thread_log();
        self.mem
            .read_eligible_window(&self.conn, &log, center_seq, radius)
    }

    /// Return all authoritative pinned ADRs stored in this stream (so both comparison arms
    /// receive identical authoritative policy records).
    pub fn pinned_adrs(&self) -> Result<Vec<CacheEntry>, MemoryError> {
        Ok(self
            .mem
            .entries(&self.conn)?
            .into_iter()
            .filter(|e| e.pinned)
            .collect())
    }

    /// Render authoritative pinned ADRs in a consistent Markdown section.
    pub fn render_pinned_adrs(&self) -> Result<String, MemoryError> {
        let pinned = self.pinned_adrs()?;
        if pinned.is_empty() {
            return Ok(String::new());
        }
        let mut out = String::from("## Authoritative policy records (locked ADRs)\n");
        for entry in pinned {
            out.push_str(&format!(
                "- [{} | {} | {} | locked ADR] {}\n",
                entry.category, entry.key, entry.effective_at, entry.value
            ));
        }
        Ok(out)
    }

    /// Rebuild L1 FTS5 index strictly over currently eligible `project_threads` rows.
    pub fn rebuild_search_index(&mut self) -> Result<usize, MemoryError> {
        let log = self.snapshot_log()?;
        self.mem.rebuild_index(&mut self.conn, &log)
    }

    /// Run bounded L1 search over eligible project threads (top-3 BM25 sorted newest-first).
    pub fn search_threads(
        &self,
        query: &str,
        from_date: Option<String>,
        to_date: Option<String>,
    ) -> Result<Vec<SearchHit>, MemoryError> {
        let log = self.thread_log();
        self.mem.search(
            &self.conn,
            &log,
            &SearchQuery {
                query: query.to_owned(),
                from_timestamp: from_date,
                to_timestamp: to_date,
                role: None,
                field_filter: FieldFilter::Any,
                limit: None,
            },
        )
    }

    /// Pin an authoritative locked ADR into L0 (`Authority::PINNED`).
    pub fn pin_adr(
        &mut self,
        category: DecisionCategory,
        key: &str,
        value: &str,
        effective_date: &str,
    ) -> Result<i64, MemoryError> {
        let log = self.snapshot_log()?;
        let mutation =
            CacheMutation::pinned_set(category.as_str(), key, value, effective_date, "locked ADR");
        self.mem
            .save_entry(&mut self.conn, &log, &DecisionCachePolicy, &mutation)
    }

    /// Incrementally commit L0 mutations up to `batch_end_seq`.
    pub fn apply_l0_batch(
        &mut self,
        mutations: &[CacheMutation],
        batch_end_seq: u64,
    ) -> Result<RefreshOutcome, MemoryError> {
        let log = self.snapshot_log()?;
        self.mem.apply_batch(
            &mut self.conn,
            &log,
            &DecisionCachePolicy,
            mutations,
            batch_end_seq,
        )
    }

    /// Record a failed L0 refresh without advancing `projected_through_seq`.
    pub fn record_l0_failure(&mut self, reason: &str) -> Result<RefreshOutcome, MemoryError> {
        self.mem.record_refresh_failure(&mut self.conn, reason)
    }

    /// Rebuild L0 from scratch while preserving pinned ADRs and enforcing suppression.
    pub fn rebuild_l0(
        &mut self,
        mutations: &[CacheMutation],
        projected_through_seq: u64,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let log = self.snapshot_log()?;
        self.mem.rebuild(
            &mut self.conn,
            &log,
            &DecisionCachePolicy,
            mutations,
            projected_through_seq,
        )
    }

    /// Verify all derived L0 entries against eligible L2 thread messages.
    pub fn verify_l0_sources(&mut self) -> Result<Vec<CacheEntry>, MemoryError> {
        let log = self.snapshot_log()?;
        self.mem
            .verify_sources(&mut self.conn, &log, &DecisionCachePolicy)
    }

    /// Read current L0 snapshot (entries + explicit freshness).
    pub fn snapshot(&self) -> Result<ViewSnapshot, MemoryError> {
        let log = self.thread_log();
        self.mem.snapshot(&self.conn, &log)
    }

    /// Render the project-decision L0 prompt view with explicit staleness/unverified notices.
    pub fn render_prompt_view(&self) -> Result<String, MemoryError> {
        let snapshot = self.snapshot()?;
        Ok(Self::renderer().render(&snapshot))
    }

    pub fn renderer() -> MarkdownViewRenderer {
        MarkdownViewRenderer::new()
            .with_headings(
                "## Current project decisions & constraints (source-linked cache)",
                "## Cached project decisions (STALE: newer threads have not been processed; verify with search_project_history before treating any cached decision as current, or note uncertainty)",
            )
            .with_empty_stale_note(
                "- [stale] Decision cache update failed or lagged; verify via search_project_history before stating current decisions.",
            )
            .with_unverified_note(
                "Cited thread did not support cached decision; verify via search_project_history or say it is unverified.",
            )
    }

    /// Clear all project memory before current log end (retains raw table, blocks model use).
    pub fn clear_memory(&mut self) -> Result<SuppressionReport, MemoryError> {
        let total = self.thread_log().event_count()?;
        self.mem.clear_before(&mut self.conn, total)
    }

    /// Forget specific thread sequences plus transient echo scan (zero tombstones persisted).
    pub fn forget_threads_and_echoes(
        &mut self,
        named_seqs: &[u64],
        transient_terms: &[&str],
    ) -> Result<SuppressionReport, MemoryError> {
        let needles: Vec<String> = transient_terms
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let log = self.snapshot_log()?;
        self.mem.forget_matching(
            &mut self.conn,
            &log,
            named_seqs,
            |event| {
                let combined = format!(
                    "{}\n{}",
                    event.content,
                    event.secondary_content.as_deref().unwrap_or("")
                )
                .to_lowercase();
                needles.iter().any(|needle| combined.contains(needle))
            },
            |entry| {
                needles
                    .iter()
                    .any(|needle| entry.value.to_lowercase().contains(needle))
            },
        )
    }

    /// Current persisted `memlayers` cursor/state.
    pub fn state(&self) -> Result<memlayers::LayerState, MemoryError> {
        self.mem.state(&self.conn)
    }

    /// Verify whether a summary covering `0..events_covered` touches any suppressed/cleared event.
    pub fn summary_covers_suppressed(&self, events_covered: u64) -> Result<bool, MemoryError> {
        self.mem.covers_suppressed(&self.conn, events_covered)
    }
}

/// Helper to build a derived `Set` mutation for the project-decision domain.
pub fn decision_set(
    category: DecisionCategory,
    key: &str,
    value: &str,
    day: &str,
    source_seq: u64,
) -> CacheMutation {
    CacheMutation::derived_set(category.as_str(), key, value, day, source_seq)
}

/// Helper to build a derived `Resolve` mutation for the project-decision domain.
pub fn decision_resolve(
    category: DecisionCategory,
    key: &str,
    value: &str,
    day: &str,
    source_seq: u64,
) -> CacheMutation {
    CacheMutation::derived_resolve(category.as_str(), key, value, day, source_seq)
}

/// Assert `Authority::PINNED` outranks `Authority::DERIVED` for callers building custom rules.
pub const LOCKED_ADR_AUTHORITY: Authority = Authority::PINNED;
