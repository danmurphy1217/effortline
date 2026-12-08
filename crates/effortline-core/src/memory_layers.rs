//! Effortline adapter over the standalone [`memlayers`] three-layer memory framework.
//!
//! All generic mechanics (L2 suppression-enforced reads, L1 contentless FTS5 indexing & search,
//! L0 atomic materialized views, failure/staleness tracking, and Clear/Forget enforcement) live
//! in [`memlayers`]. This module supplies ONLY Effortline's domain schema and host bindings:
//! - [`ConversationEventLog`]: zero-copy [`memlayers::EventLog`] view directly over Effortline's
//!   encrypted `conversation_turns` SQLCipher table.
//! - [`FactSlot`], [`FactOrigin`], [`FactStatus`], and Effortline's [`memlayers::CachePolicy`]
//!   configuration (5 athlete fact slots, authoritative athlete edits via `Authority::PINNED`,
//!   and lexical source grounding).
//! - Legacy `athlete_memory` Markdown fail-closed / line-scrubbing coordination on Clear/Forget.
//!
//! Production defaults (`SCHEMA_VERSION = 7`) remain untouched; all `memlayers_*` tables are
//! strictly opt-in.

use crate::athlete_memory::normalize;
use crate::conversation::{Conversation, ConversationSummary, ConversationTurn, TurnReply};
use crate::library::LibraryError;
use memlayers::{
    lexical_source_support, Authority, CacheEntry, CacheFreshness, CacheMutation,
    DefaultCachePolicy, EntryStatus, EventId, EventLog, EventRecord, FieldFilter,
    MarkdownViewRenderer, MatchedField, MemoryError, MemoryStore, RefreshOutcome, SearchOrdering,
    SearchPolicy, SearchQuery, ViewSnapshot,
};
use rusqlite::{params, Connection, OptionalExtension};

/// Maximum search hits returned by a single bounded L1 lookup.
pub const MAX_SEARCH_LIMIT: usize = 3;
/// Maximum characters returned per excerpt so results stay bounded for a 4B local model.
pub const MAX_EXCERPT_CHARS: usize = 280;
/// Maximum characters rendered for the L0 materialized view injected into a chat prompt.
pub const MAX_L0_RENDER_CHARS: usize = 1_500;

const EFFORTLINE_NAMESPACE: &str = "effortline";
const ADAPTER_STATE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS effortline_memory_adapter_state (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    legacy_profile_eligible INTEGER NOT NULL DEFAULT 1 CHECK(legacy_profile_eligible IN (0, 1))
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
}

impl FactSlot {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::ActiveGoal => "goal",
            Self::TrainingSchedule => "schedule",
            Self::FuelingPreference => "fueling",
            Self::HealthConstraint => "health",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "background" => Some(Self::Background),
            "goal" => Some(Self::ActiveGoal),
            "schedule" => Some(Self::TrainingSchedule),
            "fueling" => Some(Self::FuelingPreference),
            "health" => Some(Self::HealthConstraint),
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

/// Zero-copy [`memlayers::EventLog`] adapter directly over Effortline's encrypted
/// `conversation_turns` SQLCipher table (never copies transcripts).
struct ConversationEventLog<'a>(&'a Connection);

impl EventLog for ConversationEventLog<'_> {
    type Error = rusqlite::Error;

    fn event_count(&self) -> Result<u64, Self::Error> {
        let count: i64 =
            self.0
                .query_row("SELECT count(*) FROM conversation_turns", [], |row| {
                    row.get(0)
                })?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    fn read_range(&self, start_seq: u64, limit: usize) -> Result<Vec<EventRecord>, Self::Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let start = i64::try_from(start_seq).unwrap_or(i64::MAX);
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.0.prepare(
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

    fn get_by_seq(&self, seq: u64) -> Result<Option<EventRecord>, Self::Error> {
        let idx = i64::try_from(seq).unwrap_or(i64::MAX);
        let row: Option<(String, String, Option<String>)> = self
            .0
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

    fn get_by_id(&self, id: &EventId) -> Result<Option<EventRecord>, Self::Error> {
        let Some(turn_index) = parse_event_id(id.as_str()) else {
            return Ok(None);
        };
        self.get_by_seq(turn_index as u64)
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
        .allow_categories(["background", "goal", "schedule", "fueling", "health"])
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

fn entry_to_fact(entry: CacheEntry) -> Result<MaterializedFact, LibraryError> {
    let slot = FactSlot::from_str(&entry.category).ok_or(LibraryError::Incomplete)?;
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

fn read_legacy_profile_eligible(database: &Connection) -> Result<bool, LibraryError> {
    let val: Option<i64> = database
        .query_row(
            "SELECT legacy_profile_eligible FROM effortline_memory_adapter_state WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(val.unwrap_or(1) != 0)
}

fn set_legacy_profile_eligible(database: &Connection, eligible: bool) -> Result<(), LibraryError> {
    database.execute(
        "UPDATE effortline_memory_adapter_state SET legacy_profile_eligible = ?1 WHERE id = 1",
        [i64::from(eligible)],
    )?;
    Ok(())
}

/// Ensure the opt-in `memlayers` and Effortline adapter tables exist inside the encrypted library.
pub(crate) fn ensure_schema(database: &Connection) -> Result<(), LibraryError> {
    effortline_store()
        .ensure_schema(database)
        .map_err(map_mem_error)?;
    database.execute_batch(ADAPTER_STATE_SCHEMA)?;
    Ok(())
}

/// Read persisted suppression watermark, L0 cursor, revision, and failure state.
pub(crate) fn read_state(database: &Connection) -> Result<MemoryLayerState, LibraryError> {
    let state = effortline_store().state(database).map_err(map_mem_error)?;
    let legacy_profile_eligible = read_legacy_profile_eligible(database)?;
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

/// Rebuild the encrypted contentless FTS5 index strictly from currently eligible L2 turns.
pub(crate) fn rebuild_l1_index(database: &mut Connection) -> Result<usize, LibraryError> {
    let snapshot_log = build_turn_log_snapshot(database)?;
    effortline_store()
        .rebuild_index(database, &snapshot_log)
        .map_err(map_mem_error)
}

/// Build a lightweight `EventLog` snapshot of `conversation_turns` when a `MemoryStore` method
/// requires `&mut Connection` alongside `&L` (borrowing rules prevent `&mut Connection` +
/// `&Connection` simultaneously on one handle). For all read-only calls (`search`, `snapshot`,
/// `read_eligible_window`, `eligible_events_from`), `ConversationEventLog(database)` is used
/// directly with zero copying.
struct TurnRowSnapshot {
    events: Vec<EventRecord>,
}

impl EventLog for TurnRowSnapshot {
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
        let Some(turn_index) = parse_event_id(id.as_str()) else {
            return Ok(None);
        };
        self.get_by_seq(turn_index as u64)
    }
}

fn build_turn_log_snapshot(database: &Connection) -> Result<TurnRowSnapshot, LibraryError> {
    let direct = ConversationEventLog(database);
    let total = direct.event_count()?;
    let count = usize::try_from(total).unwrap_or(usize::MAX);
    let events = direct.read_range(0, count)?;
    Ok(TurnRowSnapshot { events })
}

/// Return the model-safe legacy Markdown profile (`athlete_memory.memory_text`), failing closed
/// to empty if named-turn suppression invalidated unlinked legacy provenance.
pub(crate) fn eligible_legacy_profile_for_model(
    database: &Connection,
) -> Result<String, LibraryError> {
    if !read_legacy_profile_eligible(database)? {
        return Ok(String::new());
    }
    let text: String = database.query_row(
        "SELECT memory_text FROM athlete_memory WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(text)
}

/// Return a model-safe view of the conversation: cleared or suppressed turns are omitted (which
/// also protects reply-gate routing via `last_reply`), and any summary covering a cleared or
/// suppressed turn is withheld so forgotten text cannot leak.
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
            Some(ConversationSummary {
                text: summary.text.clone(),
                turns_covered: summary.turns_covered,
            })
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
/// via [`ConversationEventLog`] and enforcing Clear/Forget eligibility in code.
pub(crate) fn search_history(
    database: &Connection,
    request: &HistorySearchRequest,
) -> Result<Vec<HistorySearchHit>, LibraryError> {
    let field_filter = match request.speaker {
        SpeakerFilter::Any => FieldFilter::Any,
        SpeakerFilter::Athlete => FieldFilter::PrimaryOnly,
        SpeakerFilter::Assistant => FieldFilter::SecondaryOnly,
    };
    let log = ConversationEventLog(database);
    let hits = effortline_store()
        .search(
            database,
            &log,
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
    let log = ConversationEventLog(database);
    let events = effortline_store()
        .read_eligible_window(database, &log, center_turn_index as u64, radius.min(2))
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

/// Clear all three memory layers and legacy `athlete_memory` atomically while retaining visible L2.
pub(crate) fn clear_all_layers(database: &mut Connection) -> Result<(), LibraryError> {
    let turn_count = ConversationEventLog(database).event_count()?;
    effortline_store()
        .clear_before(database, turn_count)
        .map_err(map_mem_error)?;
    let tx = database.transaction()?;
    set_legacy_profile_eligible(&tx, true)?;
    tx.execute(
        "UPDATE athlete_memory \
         SET memory_text = '', revision = revision + 1, read_through = ?1, failures = 0 \
         WHERE id = 1",
        [turn_count as i64],
    )?;
    tx.commit()?;
    Ok(())
}

/// Suppress specific named L2 turns atomically, fail closed on unlinked legacy `athlete_memory`.
/// Documented limit: forgets only the named `turn_indices`, not echoes in other turns.
pub(crate) fn forget_turns(
    database: &mut Connection,
    turn_indices: &[usize],
) -> Result<ForgetReport, LibraryError> {
    forget_turns_inner(database, turn_indices, &[], false)
}

/// Suppress named L2 turns plus any turns echoing `transient_terms` (zero tombstones persisted),
/// scrub matching lines from legacy `athlete_memory`, purge matching L0 entries, and rebuild FTS5.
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
    scrub_legacy_with_terms: bool,
) -> Result<ForgetReport, LibraryError> {
    let needles: Vec<String> = transient_terms
        .iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    let named_seqs: Vec<u64> = turn_indices.iter().map(|&idx| idx as u64).collect();
    let log = build_turn_log_snapshot(database)?;

    let report = effortline_store()
        .forget_matching(
            database,
            &log,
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
                !needles.is_empty()
                    && needles
                        .iter()
                        .any(|needle| entry.value.to_lowercase().contains(needle))
            },
        )
        .map_err(map_mem_error)?;

    let mut legacy_lines_removed = 0usize;
    {
        let tx = database.transaction()?;
        if scrub_legacy_with_terms && !needles.is_empty() {
            let legacy_text: String = tx.query_row(
                "SELECT memory_text FROM athlete_memory WHERE id = 1",
                [],
                |row| row.get(0),
            )?;
            let mut kept = Vec::new();
            for line in legacy_text.lines() {
                let lower = line.to_lowercase();
                if needles.iter().any(|needle| lower.contains(needle)) {
                    legacy_lines_removed += 1;
                } else {
                    kept.push(line);
                }
            }
            if legacy_lines_removed > 0 {
                let scrubbed = normalize(&kept.join("\n"));
                tx.execute(
                    "UPDATE athlete_memory SET memory_text = ?1, revision = revision + 1 WHERE id = 1",
                    [scrubbed],
                )?;
            }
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
    let log = build_turn_log_snapshot(database)?;
    let policy = effortline_policy();
    let mutation = CacheMutation::pinned_set(
        slot.as_str(),
        fact_key,
        value.trim(),
        effective_date,
        "athlete edit",
    );
    effortline_store()
        .save_entry(database, &log, &policy, &mutation)
        .map_err(map_mem_error)
}

/// Incrementally commit validated L0 deltas up to `batch_end` via `memlayers::MemoryStore`.
pub(crate) fn apply_l0_projection_batch(
    database: &mut Connection,
    deltas: &[FactDelta],
    batch_end: usize,
) -> Result<L0ProjectionOutcome, LibraryError> {
    let log = build_turn_log_snapshot(database)?;
    let policy = effortline_policy();
    let mutations: Vec<CacheMutation> = deltas.iter().map(delta_to_mutation).collect();
    let outcome = effortline_store()
        .apply_batch(database, &log, &policy, &mutations, batch_end as u64)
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
    let log = build_turn_log_snapshot(database)?;
    let policy = effortline_policy();
    let mutations: Vec<CacheMutation> = deltas.iter().map(delta_to_mutation).collect();
    let entries = effortline_store()
        .rebuild(
            database,
            &log,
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
    let log = build_turn_log_snapshot(database)?;
    let policy = effortline_policy();
    let entries = effortline_store()
        .verify_sources(database, &log, &policy)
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
    let log = ConversationEventLog(database);
    Ok(effortline_store()
        .freshness(database, &log)
        .map_err(map_mem_error)?
        .is_stale)
}

/// Render the library's L0 prompt view while enforcing freshness / staleness signaling in code.
pub(crate) fn render_l0_prompt_view_for_library(
    database: &Connection,
) -> Result<String, LibraryError> {
    let log = ConversationEventLog(database);
    let snapshot = effortline_store()
        .snapshot(database, &log)
        .map_err(map_mem_error)?;
    Ok(effortline_renderer().render(&snapshot))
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
