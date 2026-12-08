//! Three-layer athlete memory experiment storage and retrieval contracts (PR #75).
//!
//! All state lives inside the existing SQLCipher-encrypted library database without changing
//! production defaults or duplicating the `conversation_turns` transcript:
//! - **L2 (Raw event log):** reuses `conversation_turns` directly as the lossless source of truth.
//! - **Suppression:** code-enforced Clear (`clear_before_turn`) and per-turn Forget
//!   (`memory_suppressed_turns`, storing only integer indices — no tombstones). Every model-facing
//!   read path (conversation view, FTS5 search, verbatim excerpt windows, and L0 projection)
//!   enforces eligibility before any text leaves storage.
//! - **L1 (Search on demand):** encrypted SQLCipher external-content FTS5 index over
//!   `conversation_turns`, populated strictly with eligible turns and bounded in hit count and
//!   excerpt size.
//! - **L0 (Hot cache):** rebuildable, source-linked materialized view of current athlete facts
//!   with explicit user-edit precedence and automatic invalidation on correction, resolution, or
//!   Clear/forget.

use crate::conversation::{Conversation, ConversationSummary, ConversationTurn, TurnReply};
use crate::library::LibraryError;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashSet};

/// Maximum search hits returned by a single bounded L1 lookup.
pub const MAX_SEARCH_LIMIT: usize = 5;
/// Maximum characters returned per excerpt so results stay bounded for a 4B local model.
pub const MAX_EXCERPT_CHARS: usize = 360;
/// Maximum characters rendered for the L0 materialized view injected into a chat prompt.
pub const MAX_L0_RENDER_CHARS: usize = 1_500;
/// Maximum keywords extracted from an untrusted search query.
const MAX_QUERY_TERMS: usize = 8;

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

/// Lifecycle state of an L0 fact. Only `Active` facts are injected into chat turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactStatus {
    Active,
    Resolved,
    Superseded,
    Invalidated,
}

impl FactStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Resolved => "resolved",
            Self::Superseded => "superseded",
            Self::Invalidated => "invalidated",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "resolved" => Some(Self::Resolved),
            "superseded" => Some(Self::Superseded),
            "invalidated" => Some(Self::Invalidated),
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

/// Persisted cursor and eligibility watermark for the three-layer experiment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLayerState {
    pub clear_before_turn: usize,
    pub l0_projected_through: usize,
    pub l0_revision: i64,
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
    l0_revision INTEGER NOT NULL CHECK(l0_revision >= 0)
);
INSERT OR IGNORE INTO memory_layer_state (id, clear_before_turn, l0_projected_through, l0_revision)
    VALUES (1, 0, 0, 0);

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
    status TEXT NOT NULL CHECK(status IN ('active', 'resolved', 'superseded', 'invalidated')),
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
    let (clear_before, projected, revision): (i64, i64, i64) = database.query_row(
        "SELECT clear_before_turn, l0_projected_through, l0_revision \
         FROM memory_layer_state WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(MemoryLayerState {
        clear_before_turn: usize::try_from(clear_before).map_err(|_| LibraryError::Incomplete)?,
        l0_projected_through: usize::try_from(projected).map_err(|_| LibraryError::Incomplete)?,
        l0_revision: revision,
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
    // Delete all postings from external-content FTS5 without touching conversation_turns.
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

/// Return a model-safe view of the conversation: cleared or suppressed turns are omitted, and a
/// summary covering any cleared or suppressed turn is withheld so forgotten text cannot leak.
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
    // Keep only eligible turns. When summary is withheld because of suppression/clear, we also
    // withhold older pre-tail turns that were already covered by the old summary unless they are
    // after clear_before_turn — wait: for E12 (forget turn 1, summary covered 0..11), keeping only
    // the unsummarized recent tail avoids dumping 11 old turns straight into the prompt!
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

/// Return all eligible L2 turns in chronological order, for rebuilding L0 or inspecting L2.
pub(crate) fn eligible_l2_turns(
    database: &Connection,
) -> Result<Vec<(usize, ConversationTurn)>, LibraryError> {
    let state = read_state(database)?;
    let suppressed = suppressed_set(database)?;
    let mut stmt = database.prepare(
        "SELECT turn_index, day, user_text, reply_text, citations \
         FROM conversation_turns WHERE turn_index >= ?1 ORDER BY turn_index",
    )?;
    let rows = stmt.query_map([state.clear_before_turn as i64], |row| {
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

    // High-precision AND query first, then BM25-ranked OR fallback to collect up to `limit` hits.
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

    // Fetch verbatim L2 content directly from `conversation_turns`.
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
        let (speaker, raw_text) = match request.speaker {
            SpeakerFilter::Assistant => (HistorySpeaker::Assistant, reply_text.unwrap_or_default()),
            SpeakerFilter::Athlete => (HistorySpeaker::Athlete, user_text),
            SpeakerFilter::Any => {
                // Prefer the athlete's own statement when it matches any query term; otherwise
                // include the assistant reply if only the reply matched.
                let user_lower = user_text.to_lowercase();
                if terms.iter().any(|t| user_lower.contains(t)) || reply_text.is_none() {
                    (HistorySpeaker::Athlete, user_text)
                } else {
                    (HistorySpeaker::Assistant, reply_text.unwrap_or_default())
                }
            }
        };
        hits.push(HistorySearchHit {
            event_id: event_id_for_turn(turn_index),
            turn_index,
            day,
            speaker,
            excerpt: truncate_chars(&raw_text, MAX_EXCERPT_CHARS),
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
         ORDER BY bm25(memory_fts), f.rowid DESC \
         LIMIT ?5",
    )?;
    // Fetch extra candidates in SQL so post-filtering suppressed turns still fills `limit`.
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

/// Clear all three layers for model use atomically:
/// - advances `clear_before_turn` to the current turn count (retaining visible L2 chat, blocking
///   earlier turns from search, summaries, windows, and L0 rebuilds);
/// - purges the encrypted FTS5 index;
/// - clears `memory_l0_facts` and `memory_l0_user_edits`;
/// - advances `l0_projected_through` and bumps `l0_revision`.
pub(crate) fn clear_all_layers(database: &mut Connection) -> Result<(), LibraryError> {
    let tx = database.transaction()?;
    let turn_count: i64 = tx.query_row("SELECT count(*) FROM conversation_turns", [], |row| {
        row.get(0)
    })?;
    tx.execute(
        "UPDATE memory_layer_state \
         SET clear_before_turn = ?1, l0_projected_through = ?1, l0_revision = l0_revision + 1 \
         WHERE id = 1",
        [turn_count],
    )?;
    tx.execute(
        "INSERT INTO memory_fts(memory_fts) VALUES('delete-all')",
        [],
    )?;
    tx.execute("DELETE FROM memory_l0_facts", [])?;
    tx.execute("DELETE FROM memory_l0_user_edits", [])?;
    tx.commit()?;
    Ok(())
}

/// Suppress specific L2 turns atomically, purge them from the encrypted FTS5 index, and invalidate
/// any derived L0 facts that cite them.
pub(crate) fn forget_turns(
    database: &mut Connection,
    turn_indices: &[usize],
) -> Result<(), LibraryError> {
    {
        let tx = database.transaction()?;
        for &turn_index in turn_indices {
            tx.execute(
                "INSERT OR IGNORE INTO memory_suppressed_turns (turn_index) VALUES (?1)",
                [turn_index as i64],
            )?;
        }
        // Purge any derived L0 fact referencing a suppressed turn.
        let suppressed_ids: HashSet<String> = turn_indices
            .iter()
            .map(|&idx| event_id_for_turn(idx))
            .collect();
        let existing = read_l0_facts(&tx)?;
        for fact in existing {
            if fact.origin == FactOrigin::Derived
                && fact
                    .source_event_ids
                    .iter()
                    .any(|id| suppressed_ids.contains(id))
            {
                tx.execute(
                    "DELETE FROM memory_l0_facts WHERE fact_key = ?1",
                    [&fact.fact_key],
                )?;
            }
        }
        tx.execute(
            "UPDATE memory_layer_state SET l0_revision = l0_revision + 1 WHERE id = 1",
            [],
        )?;
        tx.commit()?;
    }
    // Rebuild encrypted FTS5 strictly from remaining eligible turns so zero postings remain.
    rebuild_l1_index(database)?;
    Ok(())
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

/// Rebuild the L0 hot cache atomically from scratch using the supplied chronological `deltas`
/// (derived from eligible L2 turns) plus persisted authoritative user edits.
///
/// Guarantees:
/// - Any delta whose `source_turn_index` is cleared or suppressed is rejected in code.
/// - Later corrections for the same `fact_key` replace the older value and record the superseded
///   source event ID(s).
/// - Resolutions transition active constraints to `Resolved`, removing them from the hot prompt.
/// - Explicit athlete edits (`memory_l0_user_edits`) always win and survive every rebuild.
/// - Writes the projection and `l0_projected_through` cursor in one atomic transaction.
pub(crate) fn rebuild_l0_cache(
    database: &mut Connection,
    deltas: &[FactDelta],
    projected_through: usize,
) -> Result<Vec<MaterializedFact>, LibraryError> {
    let tx = database.transaction()?;
    let state = read_state(&tx)?;
    let suppressed = suppressed_set(&tx)?;
    let turn_count: i64 = tx.query_row("SELECT count(*) FROM conversation_turns", [], |row| {
        row.get(0)
    })?;
    let max_turns = usize::try_from(turn_count).map_err(|_| LibraryError::Incomplete)?;
    if projected_through > max_turns {
        return Err(LibraryError::Incomplete);
    }

    let next_revision = state.l0_revision + 1;
    let mut facts: BTreeMap<String, MaterializedFact> = BTreeMap::new();

    // Apply deltas in chronological order, enforcing L2 eligibility in code.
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
        match delta.action {
            FactDeltaAction::Set => {
                let value = delta.value.trim();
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
                        effective_date: delta.effective_date.clone(),
                        origin: FactOrigin::Derived,
                        status: FactStatus::Active,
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
                        value: delta.value.trim().to_owned(),
                        effective_date: delta.effective_date.clone(),
                        origin: FactOrigin::Derived,
                        status: FactStatus::Resolved,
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
        "SELECT fact_key, slot, value, effective_date, revision FROM memory_l0_user_edits ORDER BY fact_key",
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

    // Persist projection and cursor atomically.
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
        "UPDATE memory_layer_state SET l0_projected_through = ?1, l0_revision = ?2 WHERE id = 1",
        params![projected_through as i64, next_revision],
    )?;
    let persisted = read_l0_facts(&tx)?;
    tx.commit()?;
    Ok(persisted)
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
        let (key, slot_s, value, date, origin_s, status_s, src_json, sup_json, revision) = row?;
        let slot = FactSlot::from_str(&slot_s).ok_or(LibraryError::Incomplete)?;
        let origin = FactOrigin::from_str(&origin_s).ok_or(LibraryError::Incomplete)?;
        let status = FactStatus::from_str(&status_s).ok_or(LibraryError::Incomplete)?;
        let source_event_ids: Vec<String> = src_json
            .split('\n')
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        let supersedes_event_ids: Vec<String> = sup_json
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

/// Render only currently `Active` L0 facts into a compact, source-linked block for the chat
/// system prompt. Bounded to `MAX_L0_RENDER_CHARS`.
pub fn render_l0_prompt_view(facts: &[MaterializedFact]) -> String {
    let mut active: Vec<&MaterializedFact> = facts
        .iter()
        .filter(|fact| fact.status == FactStatus::Active && !fact.value.trim().is_empty())
        .collect();
    if active.is_empty() {
        return String::new();
    }
    active.sort_by(|a, b| {
        a.slot
            .cmp(&b.slot)
            .then_with(|| a.fact_key.cmp(&b.fact_key))
    });

    let mut out = String::from("## Current athlete facts (source-linked cache)");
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
        let line = format!(
            "\n- [{} | {} | {}] {}",
            fact.slot.as_str(),
            fact.effective_date,
            provenance,
            fact.value.trim()
        );
        if out.chars().count() + line.chars().count() > MAX_L0_RENDER_CHARS {
            break;
        }
        out.push_str(&line);
    }
    out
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
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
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
