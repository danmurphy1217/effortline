//! Three-layer athlete memory experiment storage and retrieval contracts (PR #75 / PR #76).
//!
//! All state lives inside the existing SQLCipher-encrypted library database without changing
//! production defaults (`SCHEMA_VERSION = 7`) or duplicating the `conversation_turns` transcript:
//! - **L2 (Raw event log):** reuses `conversation_turns` directly as the lossless source of truth.
//! - **Suppression (code-enforced Clear / Forget):** persisted in encrypted SQLCipher
//!   (`memory_layer_state` and `memory_suppressed_turns`, storing integer turn indices only — no
//!   tombstones). Every model-facing read path (conversation/summary view, reply-gate routing,
//!   L0 extraction, L1 search, verbatim L2 windows, legacy profile eligibility, and L0 cache)
//!   enforces eligibility in code before any text leaves storage.
//!   - **Documented limit:** `forget_history_turns` forgets only named turn indices; it cannot
//!     automatically find echoes or semantic paraphrases in other turns. `forget_turns_and_echoes`
//!     performs a one-time transient scan at forget time (without persisting tombstones) to also
//!     suppress turns echoing exact terms and scrub matching legacy-profile lines, but still cannot
//!     guarantee catching unrelated paraphrases without stored tombstones.
//! - **L1 (Search on demand):** encrypted SQLCipher external-content FTS5 index over
//!   `conversation_turns`, populated strictly with eligible turns and bounded in hit count and
//!   excerpt size.
//! - **L0 (Hot cache):** rebuildable, incrementally projectable, source-linked materialized view
//!   of current athlete facts with explicit user-edit precedence, automatic invalidation on
//!   correction/resolution/suppression, fail-closed cursor handling on extraction error/overflow,
//!   and source-grounding verification against cited L2 turns.

use crate::athlete_memory::normalize;
use crate::conversation::{Conversation, ConversationSummary, ConversationTurn, TurnReply};
use crate::library::LibraryError;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashSet};

/// Maximum search hits returned by a single bounded L1 lookup.
pub const MAX_SEARCH_LIMIT: usize = 3;
/// Maximum characters returned per excerpt so results stay bounded for a 4B local model.
pub const MAX_EXCERPT_CHARS: usize = 280;
/// Maximum characters rendered for the L0 materialized view injected into a chat prompt.
pub const MAX_L0_RENDER_CHARS: usize = 1_500;
/// Maximum keywords extracted from an untrusted search query.
const MAX_QUERY_TERMS: usize = 8;
/// Minimum lexical support fraction for a derived L0 fact value against its cited L2 turn.
const MIN_SOURCE_SUPPORT_NUMERATOR: usize = 1;
const MIN_SOURCE_SUPPORT_DENOMINATOR: usize = 3;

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

/// Category of a materialized L0 fact.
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

/// Provenance of an L0 fact: derived from L2 or explicitly edited by the athlete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactOrigin {
    Derived,
    UserEdit,
}

impl FactOrigin {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Derived => "derived",
            Self::UserEdit => "user_edit",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "derived" => Some(Self::Derived),
            "user_edit" => Some(Self::UserEdit),
            _ => None,
        }
    }
}

/// Lifecycle state of an L0 fact.
/// Only `Active` facts are injected as trusted facts; `Unverified` facts emit a verification
/// reminder without injecting their unsupported claim value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactStatus {
    Active,
    Resolved,
    Superseded,
    Invalidated,
    /// Derived entry whose cited L2 turn is missing, ineligible, or does not support its value.
    Unverified,
}

impl FactStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Resolved => "resolved",
            Self::Superseded => "superseded",
            Self::Invalidated => "invalidated",
            Self::Unverified => "unverified",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "resolved" => Some(Self::Resolved),
            "superseded" => Some(Self::Superseded),
            "invalidated" => Some(Self::Invalidated),
            "unverified" => Some(Self::Unverified),
            _ => None,
        }
    }
}

/// One persisted, source-linked entry in the L0 hot cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedFact {
    pub fact_key: String,
    pub slot: FactSlot,
    pub value: String,
    pub effective_date: String,
    pub origin: FactOrigin,
    pub status: FactStatus,
    pub source_event_ids: Vec<String>,
    pub supersedes_event_ids: Vec<String>,
    pub revision: i64,
}

/// Action proposed by a projector for one eligible L2 turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactDeltaAction {
    /// Set or supersede the current value for `(slot, fact_key)`.
    Set,
    /// Mark an active constraint or temporary circumstance resolved/ended.
    Resolve,
}

/// One typed fact change derived from a specific eligible L2 turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactDelta {
    pub slot: FactSlot,
    pub fact_key: String,
    pub action: FactDeltaAction,
    pub value: String,
    pub source_turn_index: usize,
    pub effective_date: String,
}

/// Why an L0 extraction batch failed. Failure NEVER advances `l0_projected_through`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L0ProjectionFailureReason {
    ExtractionError,
    ContextOverflow,
}

/// Outcome of an incremental L0 projection batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L0ProjectionOutcome {
    Applied {
        projected_through: usize,
        revision: i64,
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

/// Persisted cursor, failure counter, and eligibility watermark for the three-layer experiment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLayerState {
    pub clear_before_turn: usize,
    pub l0_projected_through: usize,
    pub l0_revision: i64,
    pub l0_projection_failures: u32,
    /// False when turns were suppressed without scrubbing the unlinked legacy Markdown profile;
    /// callers fail closed and withhold the legacy profile from model input until scrubbed/cleared.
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

const EXPERIMENT_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_layer_state (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    clear_before_turn INTEGER NOT NULL CHECK(clear_before_turn >= 0),
    l0_projected_through INTEGER NOT NULL CHECK(l0_projected_through >= 0),
    l0_revision INTEGER NOT NULL CHECK(l0_revision >= 0),
    l0_projection_failures INTEGER NOT NULL DEFAULT 0 CHECK(l0_projection_failures >= 0),
    legacy_profile_eligible INTEGER NOT NULL DEFAULT 1 CHECK(legacy_profile_eligible IN (0, 1))
);
INSERT OR IGNORE INTO memory_layer_state (
    id, clear_before_turn, l0_projected_through, l0_revision,
    l0_projection_failures, legacy_profile_eligible
) VALUES (1, 0, 0, 0, 0, 1);

CREATE TABLE IF NOT EXISTS memory_suppressed_turns (
    turn_index INTEGER PRIMARY KEY CHECK(turn_index >= 0)
);

-- External-content FTS5 index pointing directly at conversation_turns (L2).
-- No duplicate copy of the transcript is stored; only eligible turns are indexed.
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
    user_text,
    reply_text,
    content='conversation_turns',
    content_rowid='turn_index',
    tokenize='porter unicode61'
);

CREATE TABLE IF NOT EXISTS memory_l0_user_edits (
    fact_key TEXT PRIMARY KEY,
    slot TEXT NOT NULL,
    value TEXT NOT NULL,
    effective_date TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 0)
);

CREATE TABLE IF NOT EXISTS memory_l0_facts (
    fact_key TEXT PRIMARY KEY,
    slot TEXT NOT NULL,
    value TEXT NOT NULL,
    effective_date TEXT NOT NULL,
    origin TEXT NOT NULL CHECK(origin IN ('derived', 'user_edit')),
    status TEXT NOT NULL CHECK(status IN ('active', 'resolved', 'superseded', 'invalidated', 'unverified')),
    source_event_ids TEXT NOT NULL,
    supersedes_event_ids TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 0)
);
";

/// Idempotently create the opt-in encrypted tables and FTS5 index inside `database`.
pub(crate) fn ensure_schema(database: &mut Connection) -> Result<(), LibraryError> {
    let tx = database.transaction()?;
    tx.execute_batch(EXPERIMENT_SCHEMA)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn read_state(database: &Connection) -> Result<MemoryLayerState, LibraryError> {
    let (clear_before, projected, revision, failures, legacy_ok): (i64, i64, i64, i64, i64) =
        database.query_row(
            "SELECT clear_before_turn, l0_projected_through, l0_revision, \
             l0_projection_failures, legacy_profile_eligible \
             FROM memory_layer_state WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
    Ok(MemoryLayerState {
        clear_before_turn: usize::try_from(clear_before).map_err(|_| LibraryError::Incomplete)?,
        l0_projected_through: usize::try_from(projected).map_err(|_| LibraryError::Incomplete)?,
        l0_revision: revision,
        l0_projection_failures: u32::try_from(failures).map_err(|_| LibraryError::Incomplete)?,
        legacy_profile_eligible: legacy_ok != 0,
    })
}

fn suppressed_set(database: &Connection) -> Result<HashSet<usize>, LibraryError> {
    let mut stmt = database.prepare("SELECT turn_index FROM memory_suppressed_turns")?;
    let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
    let mut out = HashSet::new();
    for row in rows {
        let index = usize::try_from(row?).map_err(|_| LibraryError::Incomplete)?;
        out.insert(index);
    }
    Ok(out)
}

fn is_eligible(turn_index: usize, clear_before: usize, suppressed: &HashSet<usize>) -> bool {
    turn_index >= clear_before && !suppressed.contains(&turn_index)
}

/// Rebuild the encrypted FTS5 index strictly from currently eligible L2 turns.
pub(crate) fn rebuild_l1_index(database: &mut Connection) -> Result<usize, LibraryError> {
    let tx = database.transaction()?;
    let state = read_state(&tx)?;
    let suppressed = suppressed_set(&tx)?;
    tx.execute(
        "INSERT INTO memory_fts(memory_fts) VALUES('delete-all')",
        [],
    )?;
    let mut select = tx.prepare(
        "SELECT turn_index, user_text, COALESCE(reply_text, '') \
         FROM conversation_turns WHERE turn_index >= ?1 ORDER BY turn_index",
    )?;
    let rows: Vec<(i64, String, String)> = select
        .query_map([state.clear_before_turn as i64], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    drop(select);
    let mut indexed = 0usize;
    {
        let mut insert =
            tx.prepare("INSERT INTO memory_fts(rowid, user_text, reply_text) VALUES (?1, ?2, ?3)")?;
        for (idx, user_text, reply_text) in rows {
            let turn_index = usize::try_from(idx).map_err(|_| LibraryError::Incomplete)?;
            if is_eligible(turn_index, state.clear_before_turn, &suppressed) {
                insert.execute(params![idx, user_text, reply_text])?;
                indexed += 1;
            }
        }
    }
    tx.commit()?;
    Ok(indexed)
}

/// Return the model-safe legacy Markdown profile (`athlete_memory.memory_text`), failing closed
/// to empty if Clear/Forget invalidated unlinked legacy profile provenance.
pub(crate) fn eligible_legacy_profile_for_model(
    database: &Connection,
) -> Result<String, LibraryError> {
    let state = read_state(database)?;
    if !state.legacy_profile_eligible {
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
    let state = read_state(database)?;
    let suppressed = suppressed_set(database)?;
    let summary = full.summary.as_ref().and_then(|summary| {
        let covers_cleared = state.clear_before_turn > 0;
        let covers_suppressed = suppressed
            .iter()
            .any(|&turn_index| turn_index < summary.turns_covered);
        if covers_cleared || covers_suppressed {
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
            .max(state.clear_before_turn)
    };
    let turns: Vec<ConversationTurn> = full
        .turns
        .iter()
        .enumerate()
        .filter(|(idx, _)| {
            *idx >= start_tail && is_eligible(*idx, state.clear_before_turn, &suppressed)
        })
        .map(|(_, turn)| turn.clone())
        .collect();
    Ok(Conversation { turns, summary })
}

/// Return eligible L2 turns starting at `from_turn_index` in chronological order, without
/// duplicating the transcript.
pub(crate) fn eligible_l2_turns_from(
    database: &Connection,
    from_turn_index: usize,
) -> Result<Vec<(usize, ConversationTurn)>, LibraryError> {
    let state = read_state(database)?;
    let suppressed = suppressed_set(database)?;
    let start = from_turn_index.max(state.clear_before_turn);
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
        if !is_eligible(turn_index, state.clear_before_turn, &suppressed) {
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

/// Bounded read-only L1 search over encrypted FTS5, reading verbatim excerpts from L2 and
/// enforcing Clear/forget eligibility in code.
pub(crate) fn search_history(
    database: &Connection,
    request: &HistorySearchRequest,
) -> Result<Vec<HistorySearchHit>, LibraryError> {
    let limit = request.limit.clamp(1, MAX_SEARCH_LIMIT);
    let terms = extract_search_terms(&request.query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let state = read_state(database)?;
    let suppressed = suppressed_set(database)?;

    let mut matched_indices = Vec::new();
    let and_expr = build_fts_query(&terms, request.speaker, " AND ");
    collect_fts_matches(
        database,
        &and_expr,
        request,
        &state,
        &suppressed,
        limit,
        &mut matched_indices,
    )?;
    if matched_indices.len() < limit && terms.len() > 1 {
        let or_expr = build_fts_query(&terms, request.speaker, " OR ");
        collect_fts_matches(
            database,
            &or_expr,
            request,
            &state,
            &suppressed,
            limit,
            &mut matched_indices,
        )?;
    }

    let mut hits = Vec::with_capacity(matched_indices.len());
    for turn_index in matched_indices {
        if !is_eligible(turn_index, state.clear_before_turn, &suppressed) {
            continue;
        }
        let row: Option<(String, String, Option<String>)> = database
            .query_row(
                "SELECT day, user_text, reply_text FROM conversation_turns WHERE turn_index = ?1",
                [turn_index as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((day, user_text, reply_text)) = row else {
            continue;
        };
        let (speaker, excerpt) = match request.speaker {
            SpeakerFilter::Athlete => (
                HistorySpeaker::Athlete,
                truncate_chars(&user_text, MAX_EXCERPT_CHARS),
            ),
            SpeakerFilter::Assistant => (
                HistorySpeaker::Assistant,
                format_paired_excerpt(
                    &user_text,
                    reply_text.as_deref().unwrap_or_default(),
                    MAX_EXCERPT_CHARS,
                ),
            ),
            SpeakerFilter::Any => {
                let user_lower = user_text.to_lowercase();
                let reply = reply_text.as_deref().unwrap_or_default();
                if terms.iter().any(|t| user_lower.contains(t)) || reply.trim().is_empty() {
                    (
                        HistorySpeaker::Athlete,
                        truncate_chars(&user_text, MAX_EXCERPT_CHARS),
                    )
                } else {
                    (
                        HistorySpeaker::Assistant,
                        format_paired_excerpt(&user_text, reply, MAX_EXCERPT_CHARS),
                    )
                }
            }
        };
        hits.push(HistorySearchHit {
            event_id: event_id_for_turn(turn_index),
            turn_index,
            day,
            speaker,
            excerpt,
        });
    }
    Ok(hits)
}

fn collect_fts_matches(
    database: &Connection,
    fts_expr: &str,
    request: &HistorySearchRequest,
    state: &MemoryLayerState,
    suppressed: &HashSet<usize>,
    limit: usize,
    out: &mut Vec<usize>,
) -> Result<(), LibraryError> {
    let mut stmt = database.prepare(
        "SELECT f.rowid, t.day \
         FROM memory_fts f \
         JOIN conversation_turns t ON t.turn_index = f.rowid \
         WHERE memory_fts MATCH ?1 \
           AND f.rowid >= ?2 \
           AND (?3 IS NULL OR t.day >= ?3) \
           AND (?4 IS NULL OR t.day <= ?4) \
         ORDER BY bm25(memory_fts, 2.0, 0.5), f.rowid DESC \
         LIMIT ?5",
    )?;
    let sql_limit = ((limit + suppressed.len()) * 2).max(10) as i64;
    let rows = stmt.query_map(
        params![
            fts_expr,
            state.clear_before_turn as i64,
            request.from_date.as_deref(),
            request.to_date.as_deref(),
            sql_limit,
        ],
        |row| row.get::<_, i64>(0),
    )?;
    for row in rows {
        if out.len() >= limit {
            break;
        }
        let idx = usize::try_from(row?).map_err(|_| LibraryError::Incomplete)?;
        if is_eligible(idx, state.clear_before_turn, suppressed) && !out.contains(&idx) {
            out.push(idx);
        }
    }
    Ok(())
}

/// Read a bounded verbatim window `[center - radius ..= center + radius]` directly from L2,
/// strictly omitting any cleared or suppressed turn (including neighbors of an eligible turn!).
pub(crate) fn read_history_window(
    database: &Connection,
    center_turn_index: usize,
    radius: usize,
) -> Result<Vec<HistoryEvent>, LibraryError> {
    let radius = radius.min(2);
    let state = read_state(database)?;
    let suppressed = suppressed_set(database)?;
    let lo = center_turn_index.saturating_sub(radius);
    let hi = center_turn_index.saturating_add(radius);
    let mut stmt = database.prepare(
        "SELECT turn_index, day, user_text FROM conversation_turns \
         WHERE turn_index >= ?1 AND turn_index <= ?2 ORDER BY turn_index",
    )?;
    let rows = stmt.query_map(params![lo as i64, hi as i64], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (idx, day, user_text) = row?;
        let turn_index = usize::try_from(idx).map_err(|_| LibraryError::Incomplete)?;
        if !is_eligible(turn_index, state.clear_before_turn, &suppressed) {
            continue;
        }
        events.push(HistoryEvent {
            event_id: event_id_for_turn(turn_index),
            turn_index,
            day,
            speaker: HistorySpeaker::Athlete,
            content: truncate_chars(&user_text, MAX_EXCERPT_CHARS),
        });
    }
    Ok(events)
}

/// Clear all memory layers for model use atomically:
/// - advances `clear_before_turn` to the current turn count (retaining visible L2 chat, blocking
///   earlier turns from routing, extraction, summaries, search, windows, and L0 rebuilds);
/// - purges the encrypted FTS5 index;
/// - clears `memory_l0_facts`, `memory_l0_user_edits`, and legacy `athlete_memory`;
/// - advances `l0_projected_through` and bumps `l0_revision`.
pub(crate) fn clear_all_layers(database: &mut Connection) -> Result<(), LibraryError> {
    let tx = database.transaction()?;
    let turn_count: i64 = tx.query_row("SELECT count(*) FROM conversation_turns", [], |row| {
        row.get(0)
    })?;
    tx.execute(
        "UPDATE memory_layer_state \
         SET clear_before_turn = ?1, l0_projected_through = ?1, \
             l0_revision = l0_revision + 1, l0_projection_failures = 0, \
             legacy_profile_eligible = 1 \
         WHERE id = 1",
        [turn_count],
    )?;
    tx.execute(
        "INSERT INTO memory_fts(memory_fts) VALUES('delete-all')",
        [],
    )?;
    tx.execute("DELETE FROM memory_l0_facts", [])?;
    tx.execute("DELETE FROM memory_l0_user_edits", [])?;
    tx.execute(
        "UPDATE athlete_memory \
         SET memory_text = '', revision = revision + 1, read_through = ?1, failures = 0 \
         WHERE id = 1",
        [turn_count],
    )?;
    tx.commit()?;
    Ok(())
}

/// Suppress specific named L2 turns atomically, purge them from encrypted FTS5, invalidate any
/// derived L0 facts citing them, and fail closed on the unlinked legacy Markdown profile so
/// facts without line-level provenance cannot leak through it.
///
/// **Documented limit:** Named-turn suppression forgets only the specified `turn_indices`. It does
/// not automatically identify echoes or paraphrases of the same fact in other turns.
pub(crate) fn forget_turns(
    database: &mut Connection,
    turn_indices: &[usize],
) -> Result<ForgetReport, LibraryError> {
    forget_turns_inner(database, turn_indices, &[], false)
}

/// Suppress named L2 turns plus any other turns echoing `transient_terms` (matched once at forget
/// time; **never persisted as tombstones**), scrub matching lines from legacy `athlete_memory`
/// (preserving unrelated profile lines), purge matching L0 facts and user edits, and rebuild FTS5.
///
/// **Documented limit:** Without storing tombstones, one-time transient term matching catches
/// exact echoes and legacy-profile duplicates at forget time, but cannot guarantee catching
/// unrelated paraphrases that share none of `transient_terms`.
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
    let mut newly_suppressed: Vec<usize> = turn_indices.to_vec();
    let mut legacy_lines_removed = 0usize;
    let mut l0_facts_removed = 0usize;

    {
        let tx = database.transaction()?;
        // One-time transient scan of conversation_turns for echoing turns (indices only persisted).
        if !needles.is_empty() {
            let mut stmt = tx.prepare(
                "SELECT turn_index, user_text, COALESCE(reply_text, '') FROM conversation_turns",
            )?;
            let rows: Vec<(i64, String, String)> = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<_, _>>()?;
            drop(stmt);
            for (idx, user_text, reply_text) in rows {
                let combined = format!("{user_text}\n{reply_text}").to_lowercase();
                if needles.iter().any(|needle| combined.contains(needle)) {
                    let turn_index = usize::try_from(idx).map_err(|_| LibraryError::Incomplete)?;
                    if !newly_suppressed.contains(&turn_index) {
                        newly_suppressed.push(turn_index);
                    }
                }
            }
        }
        newly_suppressed.sort_unstable();
        newly_suppressed.dedup();

        for &turn_index in &newly_suppressed {
            tx.execute(
                "INSERT OR IGNORE INTO memory_suppressed_turns (turn_index) VALUES (?1)",
                [turn_index as i64],
            )?;
        }

        // Purge any L0 fact citing a suppressed turn or matching transient forget terms.
        let suppressed_ids: HashSet<String> = newly_suppressed
            .iter()
            .map(|&idx| event_id_for_turn(idx))
            .collect();
        let existing = read_l0_facts(&tx)?;
        for fact in existing {
            let cites_suppressed = fact
                .source_event_ids
                .iter()
                .any(|id| suppressed_ids.contains(id));
            let text_matches = !needles.is_empty()
                && needles
                    .iter()
                    .any(|needle| fact.value.to_lowercase().contains(needle));
            if (fact.origin == FactOrigin::Derived && cites_suppressed) || text_matches {
                tx.execute(
                    "DELETE FROM memory_l0_facts WHERE fact_key = ?1",
                    [&fact.fact_key],
                )?;
                if fact.origin == FactOrigin::UserEdit && text_matches {
                    tx.execute(
                        "DELETE FROM memory_l0_user_edits WHERE fact_key = ?1",
                        [&fact.fact_key],
                    )?;
                }
                l0_facts_removed += 1;
            }
        }

        // Handle unlinked legacy Markdown profile (`athlete_memory`).
        if scrub_legacy_with_terms && !needles.is_empty() {
            let legacy_text: String = tx.query_row(
                "SELECT memory_text FROM athlete_memory WHERE id = 1",
                [],
                |row| row.get(0),
            )?;
            let mut kept_lines = Vec::new();
            for line in legacy_text.lines() {
                let lower = line.to_lowercase();
                if needles.iter().any(|needle| lower.contains(needle)) {
                    legacy_lines_removed += 1;
                } else {
                    kept_lines.push(line);
                }
            }
            if legacy_lines_removed > 0 {
                let scrubbed = normalize(&kept_lines.join("\n"));
                tx.execute(
                    "UPDATE athlete_memory SET memory_text = ?1, revision = revision + 1 WHERE id = 1",
                    [scrubbed],
                )?;
            }
            tx.execute(
                "UPDATE memory_layer_state SET l0_revision = l0_revision + 1 WHERE id = 1",
                [],
            )?;
        } else if !newly_suppressed.is_empty() {
            // Named-turn forget has no line-level provenance into legacy Markdown: fail closed
            // so the unverified legacy profile is withheld from model input.
            tx.execute(
                "UPDATE memory_layer_state \
                 SET l0_revision = l0_revision + 1, legacy_profile_eligible = 0 \
                 WHERE id = 1",
                [],
            )?;
        }
        tx.commit()?;
    }

    rebuild_l1_index(database)?;
    Ok(ForgetReport {
        suppressed_turns: newly_suppressed,
        legacy_lines_removed,
        l0_facts_removed,
    })
}

/// Record an L0 extraction failure or context overflow WITHOUT advancing `l0_projected_through`
/// and WITHOUT overwriting existing valid L0 facts.
pub(crate) fn record_l0_projection_failure(
    database: &mut Connection,
    reason: L0ProjectionFailureReason,
) -> Result<L0ProjectionOutcome, LibraryError> {
    let tx = database.transaction()?;
    tx.execute(
        "UPDATE memory_layer_state \
         SET l0_projection_failures = l0_projection_failures + 1 \
         WHERE id = 1",
        [],
    )?;
    let state = read_state(&tx)?;
    tx.commit()?;
    Ok(L0ProjectionOutcome::Failed {
        projected_through: state.l0_projected_through,
        failures: state.l0_projection_failures,
        reason,
    })
}

/// Save an explicit athlete edit into L0. User edits outrank derived facts and survive rebuilds.
pub(crate) fn save_l0_user_edit(
    database: &mut Connection,
    slot: FactSlot,
    fact_key: &str,
    value: &str,
    effective_date: &str,
) -> Result<i64, LibraryError> {
    let key = normalize_key(fact_key);
    let value = value.trim();
    if key.is_empty() || value.is_empty() {
        return Err(LibraryError::Incomplete);
    }
    let tx = database.transaction()?;
    tx.execute(
        "UPDATE memory_layer_state SET l0_revision = l0_revision + 1 WHERE id = 1",
        [],
    )?;
    let revision: i64 = tx.query_row(
        "SELECT l0_revision FROM memory_layer_state WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO memory_l0_user_edits (fact_key, slot, value, effective_date, revision) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(fact_key) DO UPDATE SET \
         slot = excluded.slot, value = excluded.value, \
         effective_date = excluded.effective_date, revision = excluded.revision",
        params![key, slot.as_str(), value, effective_date, revision],
    )?;
    tx.execute(
        "INSERT INTO memory_l0_facts \
         (fact_key, slot, value, effective_date, origin, status, source_event_ids, supersedes_event_ids, revision) \
         VALUES (?1, ?2, ?3, ?4, 'user_edit', 'active', '', '', ?5) \
         ON CONFLICT(fact_key) DO UPDATE SET \
         slot = excluded.slot, value = excluded.value, effective_date = excluded.effective_date, \
         origin = 'user_edit', status = 'active', source_event_ids = '', \
         supersedes_event_ids = '', revision = excluded.revision",
        params![key, slot.as_str(), value, effective_date, revision],
    )?;
    tx.commit()?;
    Ok(revision)
}

/// Incrementally commit validated L0 deltas for turns up to `batch_end`, preserving existing
/// facts, verifying every derived fact against its cited L2 turn, overlaying user edits, and
/// atomically advancing `l0_projected_through` while resetting `l0_projection_failures`.
pub(crate) fn apply_l0_projection_batch(
    database: &mut Connection,
    deltas: &[FactDelta],
    batch_end: usize,
) -> Result<L0ProjectionOutcome, LibraryError> {
    let tx = database.transaction()?;
    let state = read_state(&tx)?;
    let turn_count: i64 = tx.query_row("SELECT count(*) FROM conversation_turns", [], |row| {
        row.get(0)
    })?;
    let max_turns = usize::try_from(turn_count).map_err(|_| LibraryError::Incomplete)?;
    if batch_end < state.l0_projected_through || batch_end > max_turns {
        return Err(LibraryError::Incomplete);
    }
    let existing = read_l0_facts(&tx)?;
    let mut facts: BTreeMap<String, MaterializedFact> = existing
        .into_iter()
        .map(|fact| (fact.fact_key.clone(), fact))
        .collect();
    let persisted = persist_projection_tx(&tx, &state, &mut facts, deltas, batch_end)?;
    let next_state = read_state(&tx)?;
    tx.commit()?;
    let active_facts = persisted
        .iter()
        .filter(|f| f.status == FactStatus::Active)
        .count();
    let unverified_facts = persisted
        .iter()
        .filter(|f| f.status == FactStatus::Unverified)
        .count();
    Ok(L0ProjectionOutcome::Applied {
        projected_through: next_state.l0_projected_through,
        revision: next_state.l0_revision,
        active_facts,
        unverified_facts,
    })
}

/// Rebuild the L0 hot cache atomically from scratch using chronological `deltas` plus persisted
/// authoritative user edits, verifying every derived fact against its cited L2 turn.
pub(crate) fn rebuild_l0_cache(
    database: &mut Connection,
    deltas: &[FactDelta],
    projected_through: usize,
) -> Result<Vec<MaterializedFact>, LibraryError> {
    let tx = database.transaction()?;
    let state = read_state(&tx)?;
    let turn_count: i64 = tx.query_row("SELECT count(*) FROM conversation_turns", [], |row| {
        row.get(0)
    })?;
    let max_turns = usize::try_from(turn_count).map_err(|_| LibraryError::Incomplete)?;
    if projected_through > max_turns {
        return Err(LibraryError::Incomplete);
    }
    let mut facts: BTreeMap<String, MaterializedFact> = BTreeMap::new();
    let persisted = persist_projection_tx(&tx, &state, &mut facts, deltas, projected_through)?;
    tx.commit()?;
    Ok(persisted)
}

/// Re-verify all persisted derived L0 facts against their cited L2 turns (e.g. after relaunch
/// or detecting a stale/corrupted cache row). Any derived fact whose cited turn is missing,
/// ineligible, or does not support its claimed value transitions to `FactStatus::Unverified`.
pub(crate) fn verify_l0_sources(
    database: &mut Connection,
) -> Result<Vec<MaterializedFact>, LibraryError> {
    let tx = database.transaction()?;
    let state = read_state(&tx)?;
    let suppressed = suppressed_set(&tx)?;
    let facts = read_l0_facts(&tx)?;
    for fact in &facts {
        if fact.origin != FactOrigin::Derived || fact.status != FactStatus::Active {
            continue;
        }
        let supported = fact_is_supported_by_l2(&tx, fact, state.clear_before_turn, &suppressed)?;
        if !supported {
            tx.execute(
                "UPDATE memory_l0_facts SET status = 'unverified' WHERE fact_key = ?1",
                [&fact.fact_key],
            )?;
        }
    }
    let verified = read_l0_facts(&tx)?;
    tx.commit()?;
    Ok(verified)
}

fn persist_projection_tx(
    tx: &Connection,
    state: &MemoryLayerState,
    facts: &mut BTreeMap<String, MaterializedFact>,
    deltas: &[FactDelta],
    projected_through: usize,
) -> Result<Vec<MaterializedFact>, LibraryError> {
    let suppressed = suppressed_set(tx)?;
    let next_revision = state.l0_revision + 1;

    // Remove any existing derived fact whose source turn is no longer eligible.
    facts.retain(|_, fact| {
        if fact.origin == FactOrigin::UserEdit {
            return true;
        }
        fact.source_event_ids.iter().all(|id| {
            parse_event_id(id)
                .is_some_and(|idx| is_eligible(idx, state.clear_before_turn, &suppressed))
        })
    });

    let mut ordered: Vec<&FactDelta> = deltas.iter().collect();
    ordered.sort_by_key(|d| d.source_turn_index);
    for delta in ordered {
        if !is_eligible(
            delta.source_turn_index,
            state.clear_before_turn,
            &suppressed,
        ) {
            continue;
        }
        let key = normalize_key(&delta.fact_key);
        if key.is_empty() {
            continue;
        }
        let source_id = event_id_for_turn(delta.source_turn_index);
        let cited_turn = read_l2_turn_text(tx, delta.source_turn_index)?;
        let Some((authoritative_day, cited_user_text)) = cited_turn else {
            continue;
        };
        let value = delta.value.trim();
        let supported = value_supported_by_source(value, &cited_user_text, &authoritative_day);

        match delta.action {
            FactDeltaAction::Set => {
                if value.is_empty() {
                    continue;
                }
                let mut supersedes = Vec::new();
                if let Some(prev) = facts.get(&key) {
                    supersedes.extend(prev.supersedes_event_ids.iter().cloned());
                    supersedes.extend(prev.source_event_ids.iter().cloned());
                    dedup_preserve(&mut supersedes);
                }
                facts.insert(
                    key.clone(),
                    MaterializedFact {
                        fact_key: key,
                        slot: delta.slot,
                        value: value.to_owned(),
                        effective_date: authoritative_day,
                        origin: FactOrigin::Derived,
                        status: if supported {
                            FactStatus::Active
                        } else {
                            FactStatus::Unverified
                        },
                        source_event_ids: vec![source_id],
                        supersedes_event_ids: supersedes,
                        revision: next_revision,
                    },
                );
            }
            FactDeltaAction::Resolve => {
                let mut supersedes = Vec::new();
                if let Some(prev) = facts.get(&key) {
                    supersedes.extend(prev.supersedes_event_ids.iter().cloned());
                    supersedes.extend(prev.source_event_ids.iter().cloned());
                    dedup_preserve(&mut supersedes);
                }
                facts.insert(
                    key.clone(),
                    MaterializedFact {
                        fact_key: key,
                        slot: delta.slot,
                        value: value.to_owned(),
                        effective_date: authoritative_day,
                        origin: FactOrigin::Derived,
                        status: if supported {
                            FactStatus::Resolved
                        } else {
                            FactStatus::Unverified
                        },
                        source_event_ids: vec![source_id],
                        supersedes_event_ids: supersedes,
                        revision: next_revision,
                    },
                );
            }
        }
    }

    // Overlay authoritative explicit athlete edits: they always outrank derived facts.
    let mut edit_stmt = tx.prepare(
        "SELECT fact_key, slot, value, effective_date, revision \
         FROM memory_l0_user_edits ORDER BY fact_key",
    )?;
    let user_edits: Vec<(String, String, String, String, i64)> = edit_stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    drop(edit_stmt);
    for (fact_key, slot_str, value, effective_date, edit_rev) in user_edits {
        let Some(slot) = FactSlot::from_str(&slot_str) else {
            continue;
        };
        let mut supersedes = Vec::new();
        if let Some(prev) = facts.get(&fact_key) {
            supersedes.extend(prev.source_event_ids.iter().cloned());
            dedup_preserve(&mut supersedes);
        }
        facts.insert(
            fact_key.clone(),
            MaterializedFact {
                fact_key,
                slot,
                value,
                effective_date,
                origin: FactOrigin::UserEdit,
                status: FactStatus::Active,
                source_event_ids: Vec::new(),
                supersedes_event_ids: supersedes,
                revision: edit_rev.max(next_revision),
            },
        );
    }

    tx.execute("DELETE FROM memory_l0_facts", [])?;
    {
        let mut insert = tx.prepare(
            "INSERT INTO memory_l0_facts \
             (fact_key, slot, value, effective_date, origin, status, source_event_ids, supersedes_event_ids, revision) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for fact in facts.values() {
            let sources = fact.source_event_ids.join("\n");
            let supersedes = fact.supersedes_event_ids.join("\n");
            insert.execute(params![
                fact.fact_key,
                fact.slot.as_str(),
                fact.value,
                fact.effective_date,
                fact.origin.as_str(),
                fact.status.as_str(),
                sources,
                supersedes,
                fact.revision,
            ])?;
        }
    }
    tx.execute(
        "UPDATE memory_layer_state \
         SET l0_projected_through = ?1, l0_revision = ?2, l0_projection_failures = 0 \
         WHERE id = 1",
        params![projected_through as i64, next_revision],
    )?;
    read_l0_facts(tx)
}

fn read_l2_turn_text(
    database: &Connection,
    turn_index: usize,
) -> Result<Option<(String, String)>, LibraryError> {
    database
        .query_row(
            "SELECT day, user_text FROM conversation_turns WHERE turn_index = ?1",
            [turn_index as i64],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(LibraryError::Database)
}

fn fact_is_supported_by_l2(
    database: &Connection,
    fact: &MaterializedFact,
    clear_before: usize,
    suppressed: &HashSet<usize>,
) -> Result<bool, LibraryError> {
    if fact.source_event_ids.is_empty() {
        return Ok(false);
    }
    let mut combined_source = String::new();
    let mut combined_days = String::new();
    for id in &fact.source_event_ids {
        let Some(turn_index) = parse_event_id(id) else {
            return Ok(false);
        };
        if !is_eligible(turn_index, clear_before, suppressed) {
            return Ok(false);
        }
        let Some((day, user_text)) = read_l2_turn_text(database, turn_index)? else {
            return Ok(false);
        };
        combined_days.push_str(&day);
        combined_days.push(' ');
        combined_source.push_str(&user_text);
        combined_source.push(' ');
    }
    Ok(value_supported_by_source(
        &fact.value,
        &combined_source,
        &combined_days,
    ))
}

/// Check whether a derived fact's value is lexically grounded in its cited L2 athlete text.
/// Catches hallucinated, mis-cited, or tampered cache rows without rejecting benign wording shifts.
pub fn value_supported_by_source(value: &str, source_text: &str, source_day: &str) -> bool {
    let claim_tokens = salient_tokens(value);
    if claim_tokens.is_empty() {
        return true;
    }
    let source_tokens = salient_tokens(&format!("{source_text} {source_day}"));
    if source_tokens.is_empty() {
        return false;
    }
    let matched = claim_tokens
        .iter()
        .filter(|claim| {
            source_tokens.iter().any(|src| {
                src == *claim
                    || (claim.len() >= 4
                        && src.len() >= 4
                        && (src.starts_with(claim.as_str())
                            || claim.starts_with(src.as_str())
                            || claim.as_bytes()[..4] == src.as_bytes()[..4]))
            })
        })
        .count();
    matched > 0
        && matched * MIN_SOURCE_SUPPORT_DENOMINATOR
            >= claim_tokens.len() * MIN_SOURCE_SUPPORT_NUMERATOR
}

fn salient_tokens(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "about",
        "after",
        "again",
        "aiming",
        "also",
        "and",
        "are",
        "been",
        "before",
        "but",
        "can",
        "currently",
        "date",
        "days",
        "does",
        "for",
        "from",
        "goal",
        "had",
        "has",
        "have",
        "her",
        "his",
        "into",
        "just",
        "last",
        "more",
        "not",
        "now",
        "off",
        "only",
        "our",
        "out",
        "over",
        "prefers",
        "race",
        "said",
        "she",
        "some",
        "target",
        "that",
        "the",
        "their",
        "them",
        "then",
        "there",
        "these",
        "they",
        "this",
        "time",
        "using",
        "very",
        "was",
        "week",
        "were",
        "what",
        "when",
        "where",
        "which",
        "while",
        "with",
        "work",
        "would",
        "you",
        "your",
    ];
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        let lower = raw.to_lowercase();
        let has_digit = lower.chars().any(|c| c.is_ascii_digit());
        if (!has_digit && lower.len() < 3) || STOP.contains(&lower.as_str()) {
            continue;
        }
        if !out.contains(&lower) {
            out.push(lower);
        }
    }
    out
}

/// Read all persisted L0 facts directly (O(1), no search).
pub(crate) fn read_l0_facts(database: &Connection) -> Result<Vec<MaterializedFact>, LibraryError> {
    let mut stmt = database.prepare(
        "SELECT fact_key, slot, value, effective_date, origin, status, source_event_ids, supersedes_event_ids, revision \
         FROM memory_l0_facts ORDER BY slot, fact_key",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, i64>(8)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (key, slot_s, value, date, origin_s, status_s, src_str, sup_str, revision) = row?;
        let slot = FactSlot::from_str(&slot_s).ok_or(LibraryError::Incomplete)?;
        let origin = FactOrigin::from_str(&origin_s).ok_or(LibraryError::Incomplete)?;
        let status = FactStatus::from_str(&status_s).ok_or(LibraryError::Incomplete)?;
        let source_event_ids: Vec<String> = src_str
            .split('\n')
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        let supersedes_event_ids: Vec<String> = sup_str
            .split('\n')
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        out.push(MaterializedFact {
            fact_key: key,
            slot,
            value,
            effective_date: date,
            origin,
            status,
            source_event_ids,
            supersedes_event_ids,
            revision,
        });
    }
    Ok(out)
}

/// Render currently `Active` L0 facts into a compact, source-linked block for the chat system
/// prompt. Bounded to `MAX_L0_RENDER_CHARS`.
///
/// Any `Unverified` derived entry has its unsupported claim text **withheld** and replaced with a
/// short verification note so the model verifies in chat history or abstains instead of repeating
/// an unsupported claim.
pub fn render_l0_prompt_view(facts: &[MaterializedFact]) -> String {
    render_l0_prompt_view_with_freshness(facts, false)
}

/// Render L0 facts while surfacing cache staleness whenever projection failed
/// (`l0_projection_failures > 0`) or unread eligible turns exist after `l0_projected_through`.
/// When `is_stale` is true, cached values are explicitly labeled stale so the model verifies
/// newer history or acknowledges uncertainty instead of presenting them as confirmed current.
pub fn render_l0_prompt_view_with_freshness(facts: &[MaterializedFact], is_stale: bool) -> String {
    let mut active: Vec<&MaterializedFact> = facts
        .iter()
        .filter(|fact| fact.status == FactStatus::Active && !fact.value.trim().is_empty())
        .collect();
    let mut unverified: Vec<&MaterializedFact> = facts
        .iter()
        .filter(|fact| fact.status == FactStatus::Unverified)
        .collect();
    if active.is_empty() && unverified.is_empty() && !is_stale {
        return String::new();
    }
    active.sort_by(|a, b| {
        a.slot
            .cmp(&b.slot)
            .then_with(|| a.fact_key.cmp(&b.fact_key))
    });
    unverified.sort_by(|a, b| {
        a.slot
            .cmp(&b.slot)
            .then_with(|| a.fact_key.cmp(&b.fact_key))
    });

    let mut out = if is_stale {
        String::from(
            "## Cached athlete facts (STALE: newer chats have not been processed; verify with search_chat_history before treating any cached fact as current, or acknowledge that it may be out of date)",
        )
    } else {
        String::from("## Current athlete facts (source-linked cache)")
    };
    if active.is_empty() && unverified.is_empty() && is_stale {
        out.push_str(
            "\n- [stale] Cache update failed or has not processed the latest turns; search chat history or note uncertainty before stating current facts.",
        );
        return out;
    }
    for fact in active {
        let provenance = match fact.origin {
            FactOrigin::UserEdit => "athlete edit".to_owned(),
            FactOrigin::Derived => {
                if fact.source_event_ids.is_empty() {
                    "derived".to_owned()
                } else {
                    fact.source_event_ids.join(",")
                }
            }
        };
        let line = if is_stale {
            format!(
                "\n- [stale | {} | {} | {} | {}] {}",
                fact.slot.as_str(),
                fact.fact_key,
                fact.effective_date,
                provenance,
                fact.value.trim()
            )
        } else {
            format!(
                "\n- [{} | {} | {} | {}] {}",
                fact.slot.as_str(),
                fact.fact_key,
                fact.effective_date,
                provenance,
                fact.value.trim()
            )
        };
        if out.chars().count() + line.chars().count() > MAX_L0_RENDER_CHARS {
            break;
        }
        out.push_str(&line);
    }
    for fact in unverified {
        let line = format!(
            "\n- [unverified | {} | {}] Cited source did not support cached entry; verify via search_chat_history or ask the athlete before answering.",
            fact.slot.as_str(),
            fact.fact_key
        );
        if out.chars().count() + line.chars().count() > MAX_L0_RENDER_CHARS {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// True when L0 projection recorded a failure or eligible L2 turns exist after
/// `l0_projected_through`.
pub(crate) fn is_l0_cache_stale(database: &Connection) -> Result<bool, LibraryError> {
    let state = read_state(database)?;
    if state.l0_projection_failures > 0 {
        return Ok(true);
    }
    Ok(!eligible_l2_turns_from(database, state.l0_projected_through)?.is_empty())
}

/// Render the library's L0 prompt view while enforcing freshness / staleness signaling in code.
pub(crate) fn render_l0_prompt_view_for_library(
    database: &Connection,
) -> Result<String, LibraryError> {
    let facts = read_l0_facts(database)?;
    let stale = is_l0_cache_stale(database)?;
    Ok(render_l0_prompt_view_with_freshness(&facts, stale))
}

fn normalize_key(key: &str) -> String {
    key.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .to_owned()
}

fn dedup_preserve(items: &mut Vec<String>) {
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(item.clone()));
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.char_indices().nth(max_chars).is_none() {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    match text.char_indices().nth(max_chars - 1) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn format_paired_excerpt(user_text: &str, reply_text: &str, max_chars: usize) -> String {
    const USER_PREFIX: &str = "Athlete: ";
    const REPLY_PREFIX: &str = " | Assistant: ";
    let user = user_text.trim();
    let reply = reply_text.trim();
    let overhead = USER_PREFIX.chars().count() + REPLY_PREFIX.chars().count();
    if max_chars <= overhead {
        return truncate_chars(
            &format!("{USER_PREFIX}{user}{REPLY_PREFIX}{reply}"),
            max_chars,
        );
    }
    let budget = max_chars - overhead;
    let user_len = user.chars().count();
    let reply_len = reply.chars().count();
    let half = budget / 2;
    let (user_budget, reply_budget) = if user_len + reply_len <= budget {
        (user_len, reply_len)
    } else if user_len <= half {
        (user_len, budget - user_len)
    } else if reply_len <= budget - half {
        (budget - reply_len, reply_len)
    } else {
        (half, budget - half)
    };
    format!(
        "{USER_PREFIX}{}{REPLY_PREFIX}{}",
        truncate_chars(user, user_budget),
        truncate_chars(reply, reply_budget)
    )
}

/// Extract safe alphanumeric lowercase keywords from an untrusted query string, dropping English
/// stop words and capping at `MAX_QUERY_TERMS`.
fn extract_search_terms(query: &str) -> Vec<String> {
    const STOP_WORDS: &[&str] = &[
        "a", "an", "and", "any", "are", "as", "at", "back", "be", "been", "by", "can", "could",
        "did", "do", "does", "for", "from", "had", "has", "have", "how", "i", "in", "is", "it",
        "me", "my", "of", "off", "on", "or", "our", "said", "say", "should", "that", "the", "this",
        "to", "was", "we", "were", "what", "when", "where", "which", "who", "why", "with", "would",
        "you", "your",
    ];
    let mut terms = Vec::new();
    for raw in query.split(|c: char| !c.is_alphanumeric()) {
        let lower = raw.to_lowercase();
        if lower.len() < 2 || STOP_WORDS.contains(&lower.as_str()) {
            continue;
        }
        if !terms.contains(&lower) {
            terms.push(lower);
            if terms.len() >= MAX_QUERY_TERMS {
                break;
            }
        }
    }
    terms
}

fn build_fts_query(terms: &[String], speaker: SpeakerFilter, joiner: &str) -> String {
    let column_prefix = match speaker {
        SpeakerFilter::Any => "",
        SpeakerFilter::Athlete => "user_text:",
        SpeakerFilter::Assistant => "reply_text:",
    };
    terms
        .iter()
        .map(|term| format!("{column_prefix}\"{term}\""))
        .collect::<Vec<_>>()
        .join(joiner)
}
