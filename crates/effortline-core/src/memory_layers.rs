//! Effortline's production three-layer memory adapter over [`memlayers`] (D15, D17).
//!
//! All generic mechanics (L2 suppression-enforced reads, L1 contentless FTS5 indexing & search,
//! L0 atomic materialized views, failure/staleness tracking, and Clear/Forget enforcement) live
//! in [`memlayers`]. This module supplies ONLY Effortline's domain schema and host bindings:
//! - [`ConversationSqlEventLog`]: zero-copy [`memlayers::SqlEventLog`] directly over Effortline's
//!   encrypted `conversation_turns` SQLCipher table (reads through the active transaction `&*tx`).
//! - [`FactSlot`], [`FactOrigin`], [`FactStatus`], and Effortline's [`memlayers::CachePolicy`]
//!   configuration (5 structured athlete fact slots + pinned `athlete_notes` for athlete edits and
//!   v7 -> v8 migrated wording, authoritative athlete edits via `Authority::PINNED`, and lexical
//!   source grounding).
//! - Production memory page read/edit/clear, revision-fenced L0 updates, and v7 -> v8 migration.

use crate::athlete_memory::{check_text, normalize, MAX_MEMORY_CHARS};
use crate::conversation::{Conversation, ConversationTurn, TurnReply};
use crate::library::{
    AthleteMemory, LibraryError, MemoryAuthor, MemoryFailure, MemoryWrite,
    MAX_MEMORY_UPDATE_FAILURES,
};
use memlayers::{
    lexical_source_support, Authority, CacheEntry, CacheFreshness, CacheMutation,
    DefaultCachePolicy, EntryStatus, EventId, EventRecord, FieldFilter, MarkdownViewRenderer,
    MatchedField, MemoryError, MemoryStore, RefreshOutcome, SearchOrdering, SearchPolicy,
    SearchQuery, SqlEventLog, ViewSnapshot,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

/// Maximum search hits returned by a single bounded L1 lookup.
pub const MAX_SEARCH_LIMIT: usize = 3;
/// Maximum characters returned per excerpt so results stay bounded for a 4B local model.
pub const MAX_EXCERPT_CHARS: usize = 280;
/// Maximum characters rendered for the L0 materialized view injected into a chat prompt.
pub const MAX_L0_RENDER_CHARS: usize = 1_500;

const EFFORTLINE_NAMESPACE: &str = "effortline";
const ATHLETE_NOTES_KEY: &str = "athlete_notes";

const ADAPTER_STATE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS effortline_memory_adapter_state (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    legacy_profile_eligible INTEGER NOT NULL DEFAULT 1 CHECK(legacy_profile_eligible IN (0, 1)),
    updated_at_unix_ms INTEGER,
    updated_by TEXT CHECK(updated_by IN ('athlete', 'update'))
);
INSERT OR IGNORE INTO effortline_memory_adapter_state (id, legacy_profile_eligible)
VALUES (1, 1);
";

/// Who spoke in a logical L2 event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySpeaker {
    Athlete,
    Assistant,
}

/// Speaker filter accepted by L1 search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpeakerFilter {
    #[default]
    Any,
    Athlete,
    Assistant,
}

/// One verbatim L2 event projected directly from `conversation_turns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEvent {
    pub event_id: String,
    pub turn_index: usize,
    pub day: String,
    pub speaker: HistorySpeaker,
    pub content: String,
}

/// Bounded read-only search request validated in Rust before touching SQLite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySearchRequest {
    pub query: String,
    pub from_date: Option<String>,
    pub to_date: Option<String>,
    pub speaker: SpeakerFilter,
    pub limit: usize,
}

/// One ranked L1 hit pointing back to an eligible L2 turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySearchHit {
    pub event_id: String,
    pub turn_index: usize,
    pub day: String,
    pub speaker: HistorySpeaker,
    pub excerpt: String,
}

/// Effortline-specific category of a materialized L0 fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FactSlot {
    Background,
    ActiveGoal,
    TrainingSchedule,
    FuelingPreference,
    HealthConstraint,
    /// Pinned free-form notes written by the athlete in More > Memory or migrated verbatim from
    /// schema v6/v7 `athlete_memory`. Never written or overwritten by derived model updates.
    AthleteNotes,
}

impl FactSlot {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::ActiveGoal => "goal",
            Self::TrainingSchedule => "schedule",
            Self::FuelingPreference => "fueling",
            Self::HealthConstraint => "health",
            Self::AthleteNotes => "athlete_notes",
        }
    }

    /// True for slots that automatic L0 extraction is allowed to write.
    pub const fn is_model_writable(self) -> bool {
        !matches!(self, Self::AthleteNotes)
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "background" => Some(Self::Background),
            "goal" => Some(Self::ActiveGoal),
            "schedule" => Some(Self::TrainingSchedule),
            "fueling" => Some(Self::FuelingPreference),
            "health" => Some(Self::HealthConstraint),
            "athlete_notes" => Some(Self::AthleteNotes),
            _ => None,
        }
    }
}

/// Provenance authority of an L0 entry. Explicit athlete edits outrank derived facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactOrigin {
    Derived,
    UserEdit,
}

/// Lifecycle state of an L0 fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactStatus {
    Active,
    Resolved,
    /// Derived entry whose cited L2 source turn did not support its claim; withheld from prompt
    /// and replaced with a verification reminder.
    Unverified,
}

/// One source-linked entry in Effortline's L0 hot cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedFact {
    pub slot: FactSlot,
    pub fact_key: String,
    pub value: String,
    pub effective_date: String,
    pub origin: FactOrigin,
    pub status: FactStatus,
    pub source_event_ids: Vec<String>,
    pub supersedes_event_ids: Vec<String>,
    pub revision: i64,
}

/// Action proposed by Effortline's L0 extractor from an eligible L2 turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactDeltaAction {
    Set,
    Resolve,
}

/// One structured update proposed for L0 from a specific dated L2 turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactDelta {
    pub slot: FactSlot,
    pub fact_key: String,
    pub action: FactDeltaAction,
    pub value: String,
    pub source_turn_index: usize,
    pub effective_date: String,
}

/// Why an L0 extraction batch failed (cursor must NOT advance on failure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L0ProjectionFailureReason {
    ExtractionError,
    ContextOverflow,
}

impl L0ProjectionFailureReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ExtractionError => "extraction_error",
            Self::ContextOverflow => "context_overflow",
        }
    }
}

/// Explicit outcome of an L0 incremental projection step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L0ProjectionOutcome {
    Applied {
        projected_through: usize,
        l0_revision: i64,
        active_facts: usize,
        unverified_facts: usize,
    },
    Failed {
        projected_through: usize,
        failures: u32,
        reason: L0ProjectionFailureReason,
    },
}

/// Summary of a forget operation (counts and integer turn indices only — no tombstones).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgetReport {
    pub suppressed_turns: Vec<usize>,
    pub legacy_lines_removed: usize,
    pub l0_facts_removed: usize,
}

/// Persisted cursor, failure counter, and eligibility watermark for Effortline's memory layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLayerState {
    pub clear_before_turn: usize,
    pub l0_projected_through: usize,
    pub l0_revision: i64,
    pub l0_projection_failures: u32,
    pub legacy_profile_eligible: bool,
}

/// Format the stable L2 event ID for a conversation turn.
pub fn event_id_for_turn(turn_index: usize) -> String {
    format!("turn:{turn_index}")
}

/// Parse a stable event ID (`"turn:12"`) back to its `turn_index`.
pub fn parse_event_id(event_id: &str) -> Option<usize> {
    let rest = event_id.trim().strip_prefix("turn:")?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// Check whether a derived fact's value is lexically grounded in its cited L2 athlete text.
pub fn value_supported_by_source(value: &str, source_text: &str, source_day: &str) -> bool {
    lexical_source_support(value, source_text, source_day, 1, 3)
}

/// Zero-copy [`memlayers::SqlEventLog`] adapter directly over Effortline's encrypted
/// `conversation_turns` SQLCipher table. Reads through whatever `&Connection` or active `&*tx`
/// `MemoryStore` holds — never copies the transcript into RAM.
struct ConversationSqlEventLog;

impl SqlEventLog for ConversationSqlEventLog {
    type Error = rusqlite::Error;

    fn event_count(&self, conn: &Connection) -> Result<u64, Self::Error> {
        let count: i64 = conn.query_row("SELECT count(*) FROM conversation_turns", [], |row| {
            row.get(0)
        })?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    fn read_range(
        &self,
        conn: &Connection,
        start_seq: u64,
        limit: usize,
    ) -> Result<Vec<EventRecord>, Self::Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let start = i64::try_from(start_seq).unwrap_or(i64::MAX);
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare(
            "SELECT turn_index, day, user_text, reply_text \
             FROM conversation_turns \
             WHERE turn_index >= ?1 \
             ORDER BY turn_index \
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![start, limit_i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (idx, day, user_text, reply_text) = row?;
            let seq = u64::try_from(idx).unwrap_or(0);
            out.push(EventRecord {
                id: EventId::new(event_id_for_turn(seq as usize)),
                seq,
                timestamp: day,
                role: "athlete".to_owned(),
                content: user_text,
                secondary_content: reply_text,
            });
        }
        Ok(out)
    }

    fn get_by_seq(&self, conn: &Connection, seq: u64) -> Result<Option<EventRecord>, Self::Error> {
        let idx = i64::try_from(seq).unwrap_or(i64::MAX);
        let row: Option<(String, String, Option<String>)> = conn
            .query_row(
                "SELECT day, user_text, reply_text FROM conversation_turns WHERE turn_index = ?1",
                [idx],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        Ok(row.map(|(day, user_text, reply_text)| EventRecord {
            id: EventId::new(event_id_for_turn(seq as usize)),
            seq,
            timestamp: day,
            role: "athlete".to_owned(),
            content: user_text,
            secondary_content: reply_text,
        }))
    }

    fn get_by_id(
        &self,
        conn: &Connection,
        id: &EventId,
    ) -> Result<Option<EventRecord>, Self::Error> {
        let Some(turn_index) = parse_event_id(id.as_str()) else {
            return Ok(None);
        };
        self.get_by_seq(conn, turn_index as u64)
    }
}

fn effortline_store() -> MemoryStore {
    MemoryStore::new(EFFORTLINE_NAMESPACE).with_search_policy(
        SearchPolicy::default()
            .with_labels("Athlete", "Assistant")
            .with_max_hits(MAX_SEARCH_LIMIT)
            .with_max_excerpt_chars(MAX_EXCERPT_CHARS)
            .with_bm25_weights(2.0, 0.5)
            .with_ordering(SearchOrdering::Relevance),
    )
}

fn effortline_policy() -> DefaultCachePolicy {
    DefaultCachePolicy::new()
        .allow_categories([
            "background",
            "goal",
            "schedule",
            "fueling",
            "health",
            "athlete_notes",
        ])
        .respect_higher_authority(true)
        .with_lexical_grounding(1, 3)
}

fn effortline_renderer() -> MarkdownViewRenderer {
    MarkdownViewRenderer::new()
        .with_headings(
            "## Current athlete facts (source-linked cache)",
            "## Cached athlete facts (STALE: newer chats have not been processed; verify with search_chat_history before treating any cached fact as current, or acknowledge that it may be out of date)",
        )
        .with_empty_stale_note(
            "- [stale] Cache update failed or has not processed the latest turns; search chat history or note uncertainty before stating current facts.",
        )
        .with_unverified_note(
            "Cited source did not support cached entry; verify via search_chat_history or ask the athlete before answering.",
        )
        .with_max_chars(MAX_L0_RENDER_CHARS)
}

fn map_mem_error(err: MemoryError) -> LibraryError {
    match err {
        MemoryError::Database(db_err) => LibraryError::Database(db_err),
        MemoryError::HostLog(_) | MemoryError::CorruptState | MemoryError::StaleRevision { .. } => {
            LibraryError::Incomplete
        }
    }
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn entry_to_fact(entry: CacheEntry) -> Result<MaterializedFact, LibraryError> {
    let slot = FactSlot::parse(&entry.category).ok_or(LibraryError::Incomplete)?;
    let origin = if entry.pinned || entry.authority >= Authority::PINNED {
        FactOrigin::UserEdit
    } else {
        FactOrigin::Derived
    };
    let status = match entry.status {
        EntryStatus::Active => FactStatus::Active,
        EntryStatus::Resolved | EntryStatus::Invalidated => FactStatus::Resolved,
        EntryStatus::Unverified => FactStatus::Unverified,
    };
    Ok(MaterializedFact {
        slot,
        fact_key: entry.key,
        value: entry.value,
        effective_date: entry.effective_at,
        origin,
        status,
        source_event_ids: entry.source_ids.into_iter().map(|id| id.0).collect(),
        supersedes_event_ids: entry.supersedes.into_iter().map(|id| id.0).collect(),
        revision: entry.revision,
    })
}

fn fact_to_entry(fact: &MaterializedFact) -> CacheEntry {
    let (authority, pinned, provenance_label) = match fact.origin {
        FactOrigin::UserEdit => (Authority::PINNED, true, "athlete edit".to_owned()),
        FactOrigin::Derived => (Authority::DERIVED, false, "derived".to_owned()),
    };
    let status = match fact.status {
        FactStatus::Active => EntryStatus::Active,
        FactStatus::Resolved => EntryStatus::Resolved,
        FactStatus::Unverified => EntryStatus::Unverified,
    };
    CacheEntry {
        category: fact.slot.as_str().to_owned(),
        key: fact.fact_key.clone(),
        value: fact.value.clone(),
        effective_at: fact.effective_date.clone(),
        status,
        authority,
        pinned,
        provenance_label,
        source_ids: fact
            .source_event_ids
            .iter()
            .cloned()
            .map(EventId::new)
            .collect(),
        supersedes: fact
            .supersedes_event_ids
            .iter()
            .cloned()
            .map(EventId::new)
            .collect(),
        revision: fact.revision,
        metadata: None,
    }
}

fn delta_to_mutation(delta: &FactDelta) -> CacheMutation {
    match delta.action {
        FactDeltaAction::Set => CacheMutation::derived_set(
            delta.slot.as_str(),
            &delta.fact_key,
            &delta.value,
            &delta.effective_date,
            delta.source_turn_index as u64,
        ),
        FactDeltaAction::Resolve => CacheMutation::derived_resolve(
            delta.slot.as_str(),
            &delta.fact_key,
            &delta.value,
            &delta.effective_date,
            delta.source_turn_index as u64,
        ),
    }
}

fn read_adapter_meta(
    database: &Connection,
) -> Result<(bool, Option<i64>, Option<MemoryAuthor>), LibraryError> {
    let row: Option<(i64, Option<i64>, Option<String>)> = database
        .query_row(
            "SELECT legacy_profile_eligible, updated_at_unix_ms, updated_by \
             FROM effortline_memory_adapter_state WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    match row {
        None => Ok((true, None, None)),
        Some((eligible, updated_at, updated_by)) => {
            let author = match updated_by.as_deref() {
                None => None,
                Some("athlete") => Some(MemoryAuthor::Athlete),
                Some("update") => Some(MemoryAuthor::Update),
                Some(_) => return Err(LibraryError::Incomplete),
            };
            Ok((eligible != 0, updated_at, author))
        }
    }
}

fn set_legacy_profile_eligible(database: &Connection, eligible: bool) -> Result<(), LibraryError> {
    database.execute(
        "UPDATE effortline_memory_adapter_state SET legacy_profile_eligible = ?1 WHERE id = 1",
        [i64::from(eligible)],
    )?;
    Ok(())
}

fn set_updated_meta(
    database: &Connection,
    updated_at_unix_ms: Option<i64>,
    updated_by: Option<&str>,
) -> Result<(), LibraryError> {
    database.execute(
        "UPDATE effortline_memory_adapter_state \
         SET updated_at_unix_ms = ?1, updated_by = ?2 WHERE id = 1",
        params![updated_at_unix_ms, updated_by],
    )?;
    Ok(())
}

/// Ensure the `memlayers` and Effortline adapter metadata tables exist inside `database` (works
/// inside an active SQLite transaction).
pub(crate) fn ensure_schema(database: &Connection) -> Result<(), LibraryError> {
    effortline_store()
        .ensure_schema(database)
        .map_err(map_mem_error)?;
    database.execute_batch(ADAPTER_STATE_SCHEMA)?;
    // Upgrade older opt-in experimental tables that predated v8 metadata columns.
    ensure_adapter_meta_columns(database)?;
    Ok(())
}

fn ensure_adapter_meta_columns(database: &Connection) -> Result<(), LibraryError> {
    let mut stmt = database.prepare("PRAGMA table_info(effortline_memory_adapter_state)")?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<_, _>>()?;
    if !cols.iter().any(|c| c == "updated_at_unix_ms") {
        database.execute_batch(
            "ALTER TABLE effortline_memory_adapter_state ADD COLUMN updated_at_unix_ms INTEGER;",
        )?;
    }
    if !cols.iter().any(|c| c == "updated_by") {
        database.execute_batch(
            "ALTER TABLE effortline_memory_adapter_state \
             ADD COLUMN updated_by TEXT CHECK(updated_by IN ('athlete', 'update'));",
        )?;
    }
    Ok(())
}

/// Incrementally index newly appended `conversation_turns` (`turn_index >= first_index`) inside
/// the caller's active SQLite transaction so L1 search immediately reflects new turns.
pub(crate) fn index_new_turns_in_tx(
    tx: &Connection,
    first_index: usize,
) -> Result<usize, LibraryError> {
    effortline_store()
        .index_new_events_in_tx(tx, &ConversationSqlEventLog, first_index as u64)
        .map_err(map_mem_error)
}

/// Atomic v7 -> v8 migration inside the caller's transaction:
/// 1. Initializes `memlayers` tables and Effortline metadata.
/// 2. Migrates any non-empty legacy `athlete_memory.memory_text` verbatim into L0 as pinned
///    `athlete_notes` (`Authority::PINNED`, preserving wording and user-edit precedence).
/// 3. Preserves the legacy `read_through` watermark, revision, failure count, and author metadata.
/// 4. Rebuilds the encrypted L1 FTS5 index over all existing `conversation_turns`.
/// 5. Drops the retired `conversation_summary` and `athlete_memory` tables.
pub(crate) fn migrate_v7_to_v8_in_tx(tx: &Connection) -> Result<(), LibraryError> {
    ensure_schema(tx)?;

    struct LegacyMemoryRow {
        raw_text: String,
        revision: i64,
        read_through: i64,
        failures: i64,
        updated_at: Option<i64>,
        updated_by: Option<String>,
    }

    let legacy_row: Option<LegacyMemoryRow> = if table_exists(tx, "athlete_memory")? {
        tx.query_row(
            "SELECT memory_text, revision, read_through, failures, updated_at_unix_ms, \
             updated_by FROM athlete_memory WHERE id = 1",
            [],
            |row| {
                Ok(LegacyMemoryRow {
                    raw_text: row.get(0)?,
                    revision: row.get(1)?,
                    read_through: row.get(2)?,
                    failures: row.get(3)?,
                    updated_at: row.get(4)?,
                    updated_by: row.get(5)?,
                })
            },
        )
        .optional()?
    } else {
        None
    };

    let turn_count = ConversationSqlEventLog.event_count(tx)?;
    let store = effortline_store();
    let policy = effortline_policy();

    if let Some(LegacyMemoryRow {
        raw_text,
        revision: old_rev,
        read_through: old_read_through,
        failures: old_failures,
        updated_at,
        updated_by,
    }) = legacy_row
    {
        let text = normalize(&raw_text);
        let read_through = u64::try_from(old_read_through).unwrap_or(0).min(turn_count);
        let min_rev = old_rev.max(0);

        if !text.is_empty() {
            let effective_date = latest_turn_day(tx)?.unwrap_or_else(|| "migrated".to_owned());
            let mutation = CacheMutation::pinned_set(
                FactSlot::AthleteNotes.as_str(),
                ATHLETE_NOTES_KEY,
                text,
                effective_date,
                "athlete edit",
            );
            // Save verbatim pinned notes if not already present (idempotent if opt-in experiment
            // tables existed on the library prior to v8 upgrade).
            let existing = store.entries(tx).map_err(map_mem_error)?;
            if !existing.iter().any(|e| {
                e.category == FactSlot::AthleteNotes.as_str() && e.key == ATHLETE_NOTES_KEY
            }) {
                let mut by_key = vec![mutation];
                // Preserve any pre-existing experimental L0 entries alongside migrated notes by
                // using apply_batch only if empty; otherwise upsert pinned athlete_notes directly.
                if existing.is_empty() {
                    let _ = store
                        .replace_authoritative_entries_in_tx(
                            tx,
                            &ConversationSqlEventLog,
                            &policy,
                            &by_key,
                            None,
                        )
                        .map_err(map_mem_error)?;
                } else {
                    // Keep existing entries and add pinned athlete_notes atomically.
                    for e in existing {
                        let m = if e.pinned {
                            CacheMutation::pinned_set(
                                e.category,
                                e.key,
                                e.value,
                                e.effective_at,
                                e.provenance_label,
                            )
                        } else if let Some(seq) = e
                            .source_ids
                            .first()
                            .and_then(|id| parse_event_id(id.as_str()))
                        {
                            CacheMutation::derived_set(
                                e.category,
                                e.key,
                                e.value,
                                e.effective_at,
                                seq as u64,
                            )
                        } else {
                            continue;
                        };
                        by_key.push(m);
                    }
                    let _ = store
                        .replace_authoritative_entries_in_tx(
                            tx,
                            &ConversationSqlEventLog,
                            &policy,
                            &by_key,
                            None,
                        )
                        .map_err(map_mem_error)?;
                }
            }
        }

        store
            .advance_projected_through_in_tx(tx, read_through, Some(min_rev), false)
            .map_err(map_mem_error)?;

        let failures = u32::try_from(old_failures).unwrap_or(0);
        if failures > 0 {
            tx.execute(
                "UPDATE memlayers_state \
                 SET projection_failures = MAX(projection_failures, ?2) \
                 WHERE namespace = ?1",
                params![EFFORTLINE_NAMESPACE, i64::from(failures)],
            )?;
        }

        set_updated_meta(tx, updated_at, updated_by.as_deref())?;
    }

    let _ = store
        .rebuild_index_in_tx(tx, &ConversationSqlEventLog)
        .map_err(map_mem_error)?;

    // Retire legacy rolling-summary and Markdown-memory tables so no unlinked copies remain.
    tx.execute_batch(
        "DROP TABLE IF EXISTS conversation_summary;
         DROP TABLE IF EXISTS athlete_memory;",
    )?;

    Ok(())
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool, LibraryError> {
    let found: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn latest_turn_day(conn: &Connection) -> Result<Option<String>, LibraryError> {
    conn.query_row(
        "SELECT day FROM conversation_turns ORDER BY turn_index DESC LIMIT 1",
        [],
        |row| row.get(0),
    )
    .optional()
    .map_err(LibraryError::from)
}

/// Read persisted suppression watermark, L0 cursor, revision, and failure state.
pub(crate) fn read_state(database: &Connection) -> Result<MemoryLayerState, LibraryError> {
    let state = effortline_store().state(database).map_err(map_mem_error)?;
    let (legacy_profile_eligible, _, _) = read_adapter_meta(database)?;
    Ok(MemoryLayerState {
        clear_before_turn: usize::try_from(state.clear_before_seq)
            .map_err(|_| LibraryError::Incomplete)?,
        l0_projected_through: usize::try_from(state.projected_through_seq)
            .map_err(|_| LibraryError::Incomplete)?,
        l0_revision: state.view_revision,
        l0_projection_failures: state.projection_failures,
        legacy_profile_eligible,
    })
}

/// Render the athlete's editable memory view (`More > Memory`) backed by `memlayers` L0.
///
/// - When only pinned `athlete_notes` exist (for example right after a v7 -> v8 migration or an
///   athlete edit), returns the athlete's exact verbatim wording.
/// - When active structured L0 facts also exist (or exist alone), renders them cleanly within the
///   1,500-character limit so the athlete can view, edit, or remove anything.
pub(crate) fn read_athlete_memory(database: &Connection) -> Result<AthleteMemory, LibraryError> {
    let state = effortline_store().state(database).map_err(map_mem_error)?;
    let (notes_eligible, updated_at_unix_ms, updated_by) = read_adapter_meta(database)?;
    let entries = effortline_store()
        .entries(database)
        .map_err(map_mem_error)?;

    let text = render_editable_memory_text(&entries, notes_eligible);

    Ok(AthleteMemory {
        text,
        revision: state.view_revision,
        read_through: usize::try_from(state.projected_through_seq)
            .map_err(|_| LibraryError::Incomplete)?,
        failures: state.projection_failures,
        updated_at_unix_ms,
        updated_by,
    })
}

fn render_editable_memory_text(entries: &[CacheEntry], notes_eligible: bool) -> String {
    let mut notes: Option<&str> = None;
    let mut structured_lines: Vec<String> = Vec::new();

    for entry in entries {
        if entry.status != EntryStatus::Active {
            continue;
        }
        if entry.category == FactSlot::AthleteNotes.as_str() {
            if notes_eligible && !entry.value.trim().is_empty() {
                notes = Some(entry.value.as_str());
            }
            continue;
        }
        let date_suffix = if entry.effective_at.trim().is_empty() {
            String::new()
        } else {
            format!(" ({})", entry.effective_at.trim())
        };
        structured_lines.push(format!(
            "- [{}] {}{}",
            entry.category,
            entry.value.trim(),
            date_suffix
        ));
    }

    match (notes, structured_lines.is_empty()) {
        (Some(verbatim), true) => verbatim.to_owned(),
        (None, true) => String::new(),
        (None, false) => fit_lines_to_limit(String::new(), &structured_lines, MAX_MEMORY_CHARS),
        (Some(verbatim), false) => {
            fit_lines_to_limit(verbatim.to_owned(), &structured_lines, MAX_MEMORY_CHARS)
        }
    }
}

fn fit_lines_to_limit(mut base: String, lines: &[String], max_chars: usize) -> String {
    for line in lines {
        let sep = if base.is_empty() { "" } else { "\n" };
        let next_len = base.chars().count() + sep.len() + line.chars().count();
        if next_len > max_chars {
            break;
        }
        base.push_str(sep);
        base.push_str(line);
    }
    base
}

/// Save athlete-edited memory atomically into `memlayers` L0 with `Authority::PINNED` precedence,
/// fenced by `expected_revision` so an athlete edit never overwrites an unseen update.
pub(crate) fn save_athlete_memory(
    database: &mut Connection,
    text: &str,
    expected_revision: i64,
) -> Result<MemoryWrite, LibraryError> {
    let normalized = normalize(text);
    if let Err(err) = check_text(&normalized) {
        return Ok(MemoryWrite::Refused(err));
    }

    database.execute_batch("PRAGMA secure_delete = ON;")?;
    let tx = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let store = effortline_store();
    let policy = effortline_policy();
    let effective_date = latest_turn_day(&tx)?.unwrap_or_else(|| "athlete-edit".to_owned());

    let mutations = if normalized.is_empty() {
        Vec::new()
    } else {
        vec![CacheMutation::pinned_set(
            FactSlot::AthleteNotes.as_str(),
            ATHLETE_NOTES_KEY,
            normalized,
            effective_date,
            "athlete edit",
        )]
    };

    let revision = match store.replace_authoritative_entries_in_tx(
        &tx,
        &ConversationSqlEventLog,
        &policy,
        &mutations,
        Some(expected_revision),
    ) {
        Ok(rev) => rev,
        Err(MemoryError::StaleRevision { .. }) => return Ok(MemoryWrite::Conflict),
        Err(err) => return Err(map_mem_error(err)),
    };

    set_legacy_profile_eligible(&tx, true)?;
    set_updated_meta(&tx, Some(now_unix_ms()), Some("athlete"))?;
    tx.commit()?;
    Ok(MemoryWrite::Saved { revision })
}

/// Clear all three memory layers atomically at `expected_revision` while keeping visible chat rows
/// in `conversation_turns`. Cleared history and facts are excluded from model context across L0,
/// L1 search, and recent turns.
pub(crate) fn clear_athlete_memory(
    database: &mut Connection,
    expected_revision: i64,
) -> Result<MemoryWrite, LibraryError> {
    database.execute_batch("PRAGMA secure_delete = ON;")?;
    let tx = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let turn_count = ConversationSqlEventLog.event_count(&tx)?;
    let store = effortline_store();

    match store.clear_before_at_revision_in_tx(&tx, turn_count, Some(expected_revision)) {
        Ok(_) => {}
        Err(MemoryError::StaleRevision { .. }) => return Ok(MemoryWrite::Conflict),
        Err(err) => return Err(map_mem_error(err)),
    }
    set_legacy_profile_eligible(&tx, true)?;
    set_updated_meta(&tx, Some(now_unix_ms()), Some("athlete"))?;
    let new_rev = store.state(&tx).map_err(map_mem_error)?.view_revision;
    tx.commit()?;
    Ok(MemoryWrite::Saved { revision: new_rev })
}

/// Commit a revision-fenced automatic L0 update covering eligible turns before `read_through`.
///
/// Rust owns IDs, date derivation from `conversation_turns.day`, source verification, pinned
/// precedence (`athlete_notes` and any `Authority::PINNED` entry cannot be overwritten), and
/// atomic commits. An empty delta list moves only `projected_through_seq` without bumping
/// `view_revision` or clobbering an open edit.
pub(crate) fn commit_l0_memory_update(
    database: &mut Connection,
    expected_revision: i64,
    deltas: &[FactDelta],
    read_through: usize,
) -> Result<MemoryWrite, LibraryError> {
    if deltas.iter().any(|d| !d.slot.is_model_writable()) {
        return Ok(MemoryWrite::Refused(
            crate::athlete_memory::MemoryError::InvalidText,
        ));
    }

    let tx = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let store = effortline_store();
    let state = store.state(&tx).map_err(map_mem_error)?;
    if state.view_revision != expected_revision {
        return Ok(MemoryWrite::Conflict);
    }
    let current_projected =
        usize::try_from(state.projected_through_seq).map_err(|_| LibraryError::Incomplete)?;
    let total_turns = usize::try_from(ConversationSqlEventLog.event_count(&tx)?)
        .map_err(|_| LibraryError::Incomplete)?;
    if read_through < current_projected || read_through > total_turns {
        return Err(LibraryError::Incomplete);
    }

    if deltas.is_empty() {
        store
            .advance_projected_through_in_tx(&tx, read_through as u64, None, true)
            .map_err(map_mem_error)?;
        tx.commit()?;
        return Ok(MemoryWrite::Saved {
            revision: state.view_revision,
        });
    }

    // Derive `effective_date` strictly from each cited L2 turn in SQLite so model dates cannot
    // override source truth.
    let mut grounded_mutations = Vec::with_capacity(deltas.len());
    for delta in deltas {
        let Some(src) = ConversationSqlEventLog.get_by_seq(&tx, delta.source_turn_index as u64)?
        else {
            continue;
        };
        let mut verified = delta.clone();
        verified.effective_date = src.timestamp;
        grounded_mutations.push(delta_to_mutation(&verified));
    }

    if grounded_mutations.is_empty() {
        store
            .advance_projected_through_in_tx(&tx, read_through as u64, None, true)
            .map_err(map_mem_error)?;
        tx.commit()?;
        return Ok(MemoryWrite::Saved {
            revision: state.view_revision,
        });
    }

    let policy = effortline_policy();
    let outcome = match store.apply_batch_at_revision_in_tx(
        &tx,
        &ConversationSqlEventLog,
        &policy,
        &grounded_mutations,
        read_through as u64,
        expected_revision,
    ) {
        Ok(outcome) => outcome,
        Err(MemoryError::StaleRevision { .. }) => return Ok(MemoryWrite::Conflict),
        Err(err) => return Err(map_mem_error(err)),
    };

    let revision = match outcome {
        RefreshOutcome::Applied { view_revision, .. } => view_revision,
        RefreshOutcome::Failed { .. } => return Err(LibraryError::Incomplete),
    };
    set_updated_meta(&tx, Some(now_unix_ms()), Some("update"))?;
    tx.commit()?;
    Ok(MemoryWrite::Saved { revision })
}

/// Count a failed automatic update on the turns before `batch_end`.
///
/// The first two failures mark L0 stale (`last_failure_reason`) without advancing `read_through`;
/// the third failure in a row advances `projected_through_seq` to `batch_end` and resets the
/// counter so no batch can block memory forever (D17).
pub(crate) fn record_memory_update_failure(
    database: &mut Connection,
    batch_end: usize,
) -> Result<MemoryFailure, LibraryError> {
    let tx = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let store = effortline_store();
    let state = store.state(&tx).map_err(map_mem_error)?;
    let current_projected =
        usize::try_from(state.projected_through_seq).map_err(|_| LibraryError::Incomplete)?;
    let total_turns = usize::try_from(ConversationSqlEventLog.event_count(&tx)?)
        .map_err(|_| LibraryError::Incomplete)?;
    if batch_end < current_projected || batch_end > total_turns {
        return Err(LibraryError::Incomplete);
    }

    let next_failures = state.projection_failures + 1;
    let outcome = if next_failures >= MAX_MEMORY_UPDATE_FAILURES {
        store
            .advance_projected_through_in_tx(&tx, batch_end as u64, None, true)
            .map_err(map_mem_error)?;
        MemoryFailure::Skipped
    } else {
        let _ = store
            .record_refresh_failure_in_tx(&tx, L0ProjectionFailureReason::ExtractionError.as_str())
            .map_err(map_mem_error)?;
        MemoryFailure::Counted {
            failures: next_failures,
        }
    };
    tx.commit()?;
    Ok(outcome)
}

/// Rebuild the encrypted contentless FTS5 index strictly from currently eligible L2 turns.
pub(crate) fn rebuild_l1_index(database: &mut Connection) -> Result<usize, LibraryError> {
    effortline_store()
        .rebuild_index_sql(database, &ConversationSqlEventLog)
        .map_err(map_mem_error)
}

/// Return the model-safe athlete-authored profile notes (`athlete_notes` pinned entry), failing
/// closed to empty if named-turn suppression invalidated unlinked note provenance.
pub(crate) fn eligible_legacy_profile_for_model(
    database: &Connection,
) -> Result<String, LibraryError> {
    let (eligible, _, _) = read_adapter_meta(database)?;
    if !eligible {
        return Ok(String::new());
    }
    let entries = effortline_store()
        .entries(database)
        .map_err(map_mem_error)?;
    Ok(entries
        .into_iter()
        .find(|e| e.category == FactSlot::AthleteNotes.as_str() && e.status == EntryStatus::Active)
        .map(|e| e.value)
        .unwrap_or_default())
}

/// Return a model-safe view of the conversation: cleared or suppressed turns are omitted (which
/// also protects reply-gate routing via `last_reply`). Live chat carries no rolling summary.
pub(crate) fn eligible_conversation_for_model(
    database: &Connection,
    full: &Conversation,
) -> Result<Conversation, LibraryError> {
    let store = effortline_store();
    let state = store.state(database).map_err(map_mem_error)?;
    let suppressed = store
        .suppressed_sequences(database)
        .map_err(map_mem_error)?;
    let clear_before =
        usize::try_from(state.clear_before_seq).map_err(|_| LibraryError::Incomplete)?;

    let summary = full.summary.as_ref().and_then(|summary| {
        let covers_ineligible = store
            .covers_suppressed(database, summary.turns_covered as u64)
            .unwrap_or(true);
        if covers_ineligible {
            None
        } else {
            Some(summary.clone())
        }
    });
    let start_tail = if summary.is_some() {
        0
    } else {
        full.summary
            .as_ref()
            .map_or(0, |old| old.turns_covered)
            .max(clear_before)
    };
    let turns: Vec<ConversationTurn> = full
        .turns
        .iter()
        .enumerate()
        .filter(|(idx, _)| {
            *idx >= start_tail && *idx >= clear_before && !suppressed.contains(&(*idx as u64))
        })
        .map(|(_, turn)| turn.clone())
        .collect();
    Ok(Conversation { turns, summary })
}

/// Return eligible L2 turns starting at `from_turn_index` in chronological order without
/// duplicating the transcript.
pub(crate) fn eligible_l2_turns_from(
    database: &Connection,
    from_turn_index: usize,
) -> Result<Vec<(usize, ConversationTurn)>, LibraryError> {
    let store = effortline_store();
    let state = store.state(database).map_err(map_mem_error)?;
    let suppressed = store
        .suppressed_sequences(database)
        .map_err(map_mem_error)?;
    let start = from_turn_index
        .max(usize::try_from(state.clear_before_seq).map_err(|_| LibraryError::Incomplete)?);
    let mut stmt = database.prepare(
        "SELECT turn_index, day, user_text, reply_text, citations \
         FROM conversation_turns WHERE turn_index >= ?1 ORDER BY turn_index",
    )?;
    let rows = stmt.query_map([start as i64], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (idx, day, user, reply_text, citations) = row?;
        let turn_index = usize::try_from(idx).map_err(|_| LibraryError::Incomplete)?;
        if suppressed.contains(&(turn_index as u64)) {
            continue;
        }
        let reply = match reply_text {
            None => TurnReply::Quiet,
            Some(text) => TurnReply::Text {
                text,
                citations: citations
                    .split('\n')
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect(),
            },
        };
        out.push((turn_index, ConversationTurn { day, user, reply }));
    }
    Ok(out)
}

/// Return all eligible L2 turns in chronological order.
pub(crate) fn eligible_l2_turns(
    database: &Connection,
) -> Result<Vec<(usize, ConversationTurn)>, LibraryError> {
    eligible_l2_turns_from(database, 0)
}

/// Bounded read-only L1 search over encrypted FTS5, reading verbatim excerpts directly from L2
/// via [`ConversationSqlEventLog`] and enforcing Clear/Forget eligibility in code.
pub(crate) fn search_history(
    database: &Connection,
    request: &HistorySearchRequest,
) -> Result<Vec<HistorySearchHit>, LibraryError> {
    let field_filter = match request.speaker {
        SpeakerFilter::Any => FieldFilter::Any,
        SpeakerFilter::Athlete => FieldFilter::PrimaryOnly,
        SpeakerFilter::Assistant => FieldFilter::SecondaryOnly,
    };
    let hits = effortline_store()
        .search_sql(
            database,
            &ConversationSqlEventLog,
            &SearchQuery {
                query: request.query.clone(),
                from_timestamp: request.from_date.clone(),
                to_timestamp: request.to_date.clone(),
                role: None,
                field_filter,
                limit: Some(request.limit),
            },
        )
        .map_err(map_mem_error)?;

    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let turn_index = usize::try_from(hit.seq).map_err(|_| LibraryError::Incomplete)?;
        let speaker = match hit.matched_field {
            MatchedField::Primary => HistorySpeaker::Athlete,
            MatchedField::Secondary => HistorySpeaker::Assistant,
        };
        out.push(HistorySearchHit {
            event_id: hit.event_id.0,
            turn_index,
            day: hit.timestamp,
            speaker,
            excerpt: hit.excerpt,
        });
    }
    Ok(out)
}

/// Read a bounded verbatim window `[center - radius ..= center + radius]` directly from L2,
/// strictly omitting any cleared or suppressed turn.
pub(crate) fn read_history_window(
    database: &Connection,
    center_turn_index: usize,
    radius: usize,
) -> Result<Vec<HistoryEvent>, LibraryError> {
    let events = effortline_store()
        .read_eligible_window_sql(
            database,
            &ConversationSqlEventLog,
            center_turn_index as u64,
            radius.min(2),
        )
        .map_err(map_mem_error)?;
    let mut out = Vec::with_capacity(events.len());
    for event in events {
        let turn_index = usize::try_from(event.seq).map_err(|_| LibraryError::Incomplete)?;
        let truncated = if event
            .content
            .char_indices()
            .nth(MAX_EXCERPT_CHARS)
            .is_none()
        {
            event.content
        } else {
            let end = event
                .content
                .char_indices()
                .nth(MAX_EXCERPT_CHARS - 1)
                .map_or(event.content.len(), |(idx, _)| idx);
            format!("{}…", &event.content[..end])
        };
        out.push(HistoryEvent {
            event_id: event.id.0,
            turn_index,
            day: event.timestamp,
            speaker: HistorySpeaker::Athlete,
            content: truncated,
        });
    }
    Ok(out)
}

/// Clear all three memory layers atomically while retaining visible L2 transcript rows.
pub(crate) fn clear_all_layers(database: &mut Connection) -> Result<(), LibraryError> {
    database.execute_batch("PRAGMA secure_delete = ON;")?;
    let tx = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let turn_count = ConversationSqlEventLog.event_count(&tx)?;
    effortline_store()
        .clear_before_at_revision_in_tx(&tx, turn_count, None)
        .map_err(map_mem_error)?;
    set_legacy_profile_eligible(&tx, true)?;
    set_updated_meta(&tx, Some(now_unix_ms()), Some("athlete"))?;
    tx.commit()?;
    Ok(())
}

/// Suppress specific named L2 turns atomically, failing closed on unlinked pinned `athlete_notes`.
/// Documented limit: forgets only the named `turn_indices`, not echoes in other turns.
pub(crate) fn forget_turns(
    database: &mut Connection,
    turn_indices: &[usize],
) -> Result<ForgetReport, LibraryError> {
    forget_turns_inner(database, turn_indices, &[], false)
}

/// Suppress named L2 turns plus any turns echoing `transient_terms` (zero tombstones persisted),
/// scrub matching lines from pinned `athlete_notes`, purge matching L0 entries, and rebuild FTS5.
pub(crate) fn forget_turns_and_echoes(
    database: &mut Connection,
    turn_indices: &[usize],
    transient_terms: &[&str],
) -> Result<ForgetReport, LibraryError> {
    forget_turns_inner(database, turn_indices, transient_terms, true)
}

fn forget_turns_inner(
    database: &mut Connection,
    turn_indices: &[usize],
    transient_terms: &[&str],
    scrub_notes_with_terms: bool,
) -> Result<ForgetReport, LibraryError> {
    let needles: Vec<String> = transient_terms
        .iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    let named_seqs: Vec<u64> = turn_indices.iter().map(|&idx| idx as u64).collect();

    // Preserve multi-line `athlete_notes` for selective line-scrubbing below; purge all other
    // matching L0 entries cleanly via `forget_matching_sql`.
    let report = effortline_store()
        .forget_matching_sql(
            database,
            &ConversationSqlEventLog,
            &named_seqs,
            |event| {
                if needles.is_empty() {
                    return false;
                }
                let combined = format!(
                    "{}\n{}",
                    event.content,
                    event.secondary_content.as_deref().unwrap_or("")
                )
                .to_lowercase();
                needles.iter().any(|needle| combined.contains(needle))
            },
            |entry| {
                entry.category != FactSlot::AthleteNotes.as_str()
                    && !needles.is_empty()
                    && needles
                        .iter()
                        .any(|needle| entry.value.to_lowercase().contains(needle))
            },
        )
        .map_err(map_mem_error)?;

    let mut legacy_lines_removed = 0usize;
    {
        database.execute_batch("PRAGMA secure_delete = ON;")?;
        let tx = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if scrub_notes_with_terms && !needles.is_empty() {
            let notes_entry: Option<(String, String)> = tx
                .query_row(
                    "SELECT value, effective_at FROM memlayers_l0_entries \
                     WHERE namespace = ?1 AND category = ?2 AND entry_key = ?3",
                    params![
                        EFFORTLINE_NAMESPACE,
                        FactSlot::AthleteNotes.as_str(),
                        ATHLETE_NOTES_KEY
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((notes_text, _effective_at)) = notes_entry {
                let mut kept = Vec::new();
                for line in notes_text.lines() {
                    let lower = line.to_lowercase();
                    if needles.iter().any(|needle| lower.contains(needle)) {
                        legacy_lines_removed += 1;
                    } else {
                        kept.push(line);
                    }
                }
                if legacy_lines_removed > 0 {
                    let scrubbed = normalize(&kept.join("\n"));
                    if scrubbed.is_empty() {
                        tx.execute(
                            "DELETE FROM memlayers_l0_entries \
                             WHERE namespace = ?1 AND category = ?2 AND entry_key = ?3",
                            params![
                                EFFORTLINE_NAMESPACE,
                                FactSlot::AthleteNotes.as_str(),
                                ATHLETE_NOTES_KEY
                            ],
                        )?;
                    } else {
                        tx.execute(
                            "UPDATE memlayers_l0_entries SET value = ?4 \
                             WHERE namespace = ?1 AND category = ?2 AND entry_key = ?3",
                            params![
                                EFFORTLINE_NAMESPACE,
                                FactSlot::AthleteNotes.as_str(),
                                ATHLETE_NOTES_KEY,
                                scrubbed
                            ],
                        )?;
                    }
                    tx.execute(
                        "UPDATE memlayers_state SET view_revision = view_revision + 1 \
                         WHERE namespace = ?1",
                        [EFFORTLINE_NAMESPACE],
                    )?;
                }
            }
            set_legacy_profile_eligible(&tx, true)?;
        } else if !report.suppressed_seqs.is_empty() {
            set_legacy_profile_eligible(&tx, false)?;
        }
        tx.commit()?;
    }

    let suppressed_turns = report
        .suppressed_seqs
        .into_iter()
        .map(|seq| usize::try_from(seq).map_err(|_| LibraryError::Incomplete))
        .collect::<Result<Vec<_>, _>>()?;

    Ok(ForgetReport {
        suppressed_turns,
        legacy_lines_removed,
        l0_facts_removed: report.purged_cache_entries,
    })
}

/// Record an L0 extraction failure or context overflow WITHOUT advancing `l0_projected_through`.
pub(crate) fn record_l0_projection_failure(
    database: &mut Connection,
    reason: L0ProjectionFailureReason,
) -> Result<L0ProjectionOutcome, LibraryError> {
    let outcome = effortline_store()
        .record_refresh_failure(database, reason.as_str())
        .map_err(map_mem_error)?;
    match outcome {
        RefreshOutcome::Failed {
            projected_through,
            consecutive_failures,
            ..
        } => Ok(L0ProjectionOutcome::Failed {
            projected_through: usize::try_from(projected_through)
                .map_err(|_| LibraryError::Incomplete)?,
            failures: consecutive_failures,
            reason,
        }),
        RefreshOutcome::Applied { .. } => Err(LibraryError::Incomplete),
    }
}

/// Persist an explicit athlete edit in L0 (pinned, `Authority::PINNED` outranks derived facts).
pub(crate) fn save_l0_user_edit(
    database: &mut Connection,
    slot: FactSlot,
    fact_key: &str,
    value: &str,
    effective_date: &str,
) -> Result<i64, LibraryError> {
    let policy = effortline_policy();
    let mutation = CacheMutation::pinned_set(
        slot.as_str(),
        fact_key,
        value.trim(),
        effective_date,
        "athlete edit",
    );
    effortline_store()
        .save_entry_sql(database, &ConversationSqlEventLog, &policy, &mutation)
        .map_err(map_mem_error)
}

/// Incrementally commit validated L0 deltas up to `batch_end` via `memlayers::MemoryStore`.
pub(crate) fn apply_l0_projection_batch(
    database: &mut Connection,
    deltas: &[FactDelta],
    batch_end: usize,
) -> Result<L0ProjectionOutcome, LibraryError> {
    let policy = effortline_policy();
    let mutations: Vec<CacheMutation> = deltas
        .iter()
        .filter(|d| d.slot.is_model_writable())
        .map(delta_to_mutation)
        .collect();
    let outcome = effortline_store()
        .apply_batch_sql(
            database,
            &ConversationSqlEventLog,
            &policy,
            &mutations,
            batch_end as u64,
        )
        .map_err(map_mem_error)?;
    match outcome {
        RefreshOutcome::Applied {
            projected_through,
            view_revision,
            active_entries,
            unverified_entries,
            ..
        } => Ok(L0ProjectionOutcome::Applied {
            projected_through: usize::try_from(projected_through)
                .map_err(|_| LibraryError::Incomplete)?,
            l0_revision: view_revision,
            active_facts: active_entries,
            unverified_facts: unverified_entries,
        }),
        RefreshOutcome::Failed { .. } => Err(LibraryError::Incomplete),
    }
}

/// Atomically rebuild L0 from eligible deltas + pinned athlete edits via `memlayers::MemoryStore`.
pub(crate) fn rebuild_l0_cache(
    database: &mut Connection,
    deltas: &[FactDelta],
    projected_through: usize,
) -> Result<Vec<MaterializedFact>, LibraryError> {
    let policy = effortline_policy();
    let mutations: Vec<CacheMutation> = deltas
        .iter()
        .filter(|d| d.slot.is_model_writable())
        .map(delta_to_mutation)
        .collect();
    let entries = effortline_store()
        .rebuild_sql(
            database,
            &ConversationSqlEventLog,
            &policy,
            &mutations,
            projected_through as u64,
        )
        .map_err(map_mem_error)?;
    entries.into_iter().map(entry_to_fact).collect()
}

/// Re-verify all persisted derived L0 facts against their cited eligible L2 turns.
pub(crate) fn verify_l0_sources(
    database: &mut Connection,
) -> Result<Vec<MaterializedFact>, LibraryError> {
    let policy = effortline_policy();
    let entries = effortline_store()
        .verify_sources_sql(database, &ConversationSqlEventLog, &policy)
        .map_err(map_mem_error)?;
    entries.into_iter().map(entry_to_fact).collect()
}

/// Read all persisted L0 facts directly.
pub(crate) fn read_l0_facts(database: &Connection) -> Result<Vec<MaterializedFact>, LibraryError> {
    let entries = effortline_store()
        .entries(database)
        .map_err(map_mem_error)?;
    entries.into_iter().map(entry_to_fact).collect()
}

/// True when L0 projection recorded a failure or unread eligible L2 turns exist.
pub(crate) fn is_l0_cache_stale(database: &Connection) -> Result<bool, LibraryError> {
    Ok(effortline_store()
        .freshness_sql(database, &ConversationSqlEventLog)
        .map_err(map_mem_error)?
        .is_stale)
}

/// Render the library's L0 prompt view while enforcing freshness / staleness signaling in code.
///
/// Used by the 15/15 regression and 4/4 safeguards harnesses (always treats lagging L0 as stale).
pub(crate) fn render_l0_prompt_view_for_library(
    database: &Connection,
) -> Result<String, LibraryError> {
    render_production_l0_prompt(database, true)
}

/// Render the production L0 prompt view for live chat.
///
/// - Renders pinned `athlete_notes` (migrated or athlete-edited via `More > Memory`) verbatim when
///   eligible, preserving exact athlete wording and user-edit precedence.
/// - Renders structured L0 facts (`background`, `goal`, `schedule`, `fueling`, `health`) via
///   [`MarkdownViewRenderer`] with explicit source links and staleness signaling.
/// - When `automatic_updates` is `false` (free local model, manual-only L0 writes per D17) and no
///   refresh error occurred and no derived L0 facts exist, omits the automatic-refresh STALE alarm
///   so routine local turns do not trigger unnecessary history searches.
pub(crate) fn render_production_l0_prompt(
    database: &Connection,
    automatic_updates: bool,
) -> Result<String, LibraryError> {
    let snapshot = effortline_store()
        .snapshot_sql(database, &ConversationSqlEventLog)
        .map_err(map_mem_error)?;
    let (notes_eligible, _, _) = read_adapter_meta(database)?;

    let mut pinned_notes: Option<String> = None;
    let mut structured_entries: Vec<CacheEntry> = Vec::new();
    let mut has_derived = false;

    for entry in snapshot.entries {
        if entry.category == FactSlot::AthleteNotes.as_str() {
            if notes_eligible
                && entry.status == EntryStatus::Active
                && !entry.value.trim().is_empty()
            {
                pinned_notes = Some(entry.value);
            }
            continue;
        }
        if !entry.pinned && matches!(entry.status, EntryStatus::Active | EntryStatus::Unverified) {
            has_derived = true;
        }
        structured_entries.push(entry);
    }

    let effective_stale = snapshot.freshness.last_failure_reason.is_some()
        || (snapshot.freshness.is_stale && (automatic_updates || has_derived));

    let structured_snapshot = ViewSnapshot {
        namespace: snapshot.namespace,
        entries: structured_entries,
        freshness: CacheFreshness {
            is_stale: effective_stale,
            ..snapshot.freshness
        },
        revision: snapshot.revision,
    };
    let structured_block = effortline_renderer().render(&structured_snapshot);

    match (pinned_notes, structured_block.is_empty()) {
        (None, true) => Ok(String::new()),
        (None, false) => Ok(structured_block),
        (Some(notes), true) => Ok(format!("## Athlete-edited memory (pinned)\n{notes}")),
        (Some(notes), false) => {
            // When the structured cache is stale, lead with the STALE banner + structured facts so
            // a near-1,500-char pinned note cannot truncate the staleness warning.
            let combined = if effective_stale {
                format!("{structured_block}\n\n## Athlete-edited memory (pinned)\n{notes}")
            } else {
                format!("## Athlete-edited memory (pinned)\n{notes}\n\n{structured_block}")
            };
            Ok(truncate_chars(&combined, MAX_L0_RENDER_CHARS))
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let end = text
        .char_indices()
        .nth(max_chars.saturating_sub(1))
        .map_or(text.len(), |(idx, _)| idx);
    format!("{}…", &text[..end])
}

/// Render currently `Active` L0 facts into a compact, source-linked block for the chat prompt.
pub fn render_l0_prompt_view(facts: &[MaterializedFact]) -> String {
    render_l0_prompt_view_with_freshness(facts, false)
}

/// Render L0 facts while surfacing cache staleness whenever `is_stale` is true.
pub fn render_l0_prompt_view_with_freshness(facts: &[MaterializedFact], is_stale: bool) -> String {
    let snapshot = ViewSnapshot {
        namespace: EFFORTLINE_NAMESPACE.to_owned(),
        entries: facts.iter().map(fact_to_entry).collect(),
        freshness: CacheFreshness {
            projected_through: 0,
            latest_event_count: 0,
            unread_eligible_count: usize::from(is_stale),
            consecutive_failures: 0,
            last_failure_reason: None,
            is_stale,
        },
        revision: 0,
    };
    effortline_renderer().render(&snapshot)
}
