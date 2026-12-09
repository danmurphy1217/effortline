//! Unified SQLite-backed store coordinating L2 reads, L1 contentless FTS5 search, L0 atomic
//! materialized views, and code-enforced Clear/Forget suppression.

use crate::cache::{
    normalize_key, AdmissionDecision, Authority, CacheEntry, CacheFreshness, CacheMutation,
    CachePolicy, ConflictResolution, EntryStatus, InvalidationDecision, MutationAction,
    RefreshOutcome, SourceVerification, ViewSnapshot,
};
use crate::event_log::{EventId, EventLog, EventRecord, SqlEventLog};
use crate::search::{
    build_fts_query, extract_search_terms, format_paired_excerpt, truncate_chars, FieldFilter,
    MatchedField, SearchHit, SearchOrdering, SearchPolicy, SearchQuery,
};
use crate::suppression::{Eligibility, LayerState, SuppressionReport};
use crate::MemoryError;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::{BTreeMap, HashSet};

/// Default view namespace when a host keeps a single L0 materialized view.
pub const DEFAULT_NAMESPACE: &str = "default";

const MAX_REBUILD_RETRIES: usize = 4;

const SHARED_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS memlayers_state (
    namespace TEXT PRIMARY KEY,
    clear_before_seq INTEGER NOT NULL CHECK(clear_before_seq >= 0),
    projected_through_seq INTEGER NOT NULL CHECK(projected_through_seq >= 0),
    view_revision INTEGER NOT NULL CHECK(view_revision >= 0),
    projection_failures INTEGER NOT NULL DEFAULT 0 CHECK(projection_failures >= 0),
    last_failure_reason TEXT
);

CREATE TABLE IF NOT EXISTS memlayers_suppressed (
    namespace TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK(seq >= 0),
    PRIMARY KEY (namespace, seq)
);

CREATE TABLE IF NOT EXISTS memlayers_l0_entries (
    namespace TEXT NOT NULL,
    entry_key TEXT NOT NULL,
    category TEXT NOT NULL,
    value TEXT NOT NULL,
    effective_at TEXT NOT NULL,
    status TEXT NOT NULL,
    authority INTEGER NOT NULL,
    pinned INTEGER NOT NULL CHECK(pinned IN (0, 1)),
    provenance_label TEXT NOT NULL,
    source_ids TEXT NOT NULL,
    supersedes TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 0),
    metadata TEXT,
    PRIMARY KEY (namespace, entry_key)
);
";

/// Deterministic, SQL-safe, per-stream contentless FTS5 virtual table identifier.
/// Every character is guaranteed to be ASCII `[a-z0-9_]`.
fn fts_table_name(namespace: &str) -> String {
    let clean: String = namespace
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let base = if clean.is_empty() {
        DEFAULT_NAMESPACE.to_owned()
    } else {
        clean
    };
    if base.len() <= 48 {
        format!("memlayers_fts_{base}")
    } else {
        let hash = fnv1a_64(namespace.as_bytes());
        format!("memlayers_fts_{}_{hash:016x}", &base[..32])
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Zero-copy bridge binding a [`SqlEventLog`] to an active SQLite connection or transaction.
struct BoundSqlLog<'a, L: SqlEventLog> {
    conn: &'a Connection,
    log: &'a L,
}

impl<L: SqlEventLog> EventLog for BoundSqlLog<'_, L> {
    type Error = L::Error;

    fn event_count(&self) -> Result<u64, Self::Error> {
        self.log.event_count(self.conn)
    }

    fn read_range(&self, start_seq: u64, limit: usize) -> Result<Vec<EventRecord>, Self::Error> {
        self.log.read_range(self.conn, start_seq, limit)
    }

    fn get_by_seq(&self, seq: u64) -> Result<Option<EventRecord>, Self::Error> {
        self.log.get_by_seq(self.conn, seq)
    }

    fn get_by_id(&self, id: &EventId) -> Result<Option<EventRecord>, Self::Error> {
        self.log.get_by_id(self.conn, id)
    }

    fn read_window(&self, center_seq: u64, radius: usize) -> Result<Vec<EventRecord>, Self::Error> {
        self.log.read_window(self.conn, center_seq, radius)
    }
}

/// Snapshot of eligible L2 events captured before publishing an L1 FTS5 index rebuild.
///
/// Pairing [`MemoryStore::begin_index_rebuild`] (or [`MemoryStore::begin_index_rebuild_sql`]) with
/// [`MemoryStore::commit_index_rebuild`] (or [`MemoryStore::commit_index_rebuild_sql`]) fences
/// background or concurrent rebuilds against [`LayerState::view_revision`]: if a `Clear`,
/// `Forget`, or competing write advances the stream's revision in between, publication fails with
/// [`MemoryError::StaleRevision`].
///
/// **Concurrent append semantics:** `PreparedIndexRebuild` covers eligible L2 events in
/// `0..self.covered_through_seq()` observed at prepare time.
/// - [`MemoryStore::commit_index_rebuild`] publishes strictly those captured events; any event
///   appended concurrently at `seq >= covered_through_seq()` is outside the prepared snapshot and
///   requires a follow-up rebuild or incremental index.
/// - [`MemoryStore::commit_index_rebuild_sql`] atomically publishes the captured snapshot **and**
///   catches up any eligible events concurrently appended at `seq >= covered_through_seq()` inside
///   the same `IMMEDIATE` transaction (while still rejecting stale `view_revision`).
#[derive(Debug, Clone)]
pub struct PreparedIndexRebuild {
    namespace: String,
    base_revision: i64,
    covered_through_seq: u64,
    events: Vec<EventRecord>,
}

impl PreparedIndexRebuild {
    /// Stream namespace this rebuild was prepared for.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Stream `view_revision` observed when L2 events were read.
    pub fn base_revision(&self) -> i64 {
        self.base_revision
    }

    /// Exclusive upper bound (`event_count`) of the L2 log captured at prepare time (`0..N`).
    pub fn covered_through_seq(&self) -> u64 {
        self.covered_through_seq
    }

    /// Number of eligible events captured in this snapshot.
    pub fn event_count(&self) -> usize {
        self.events.len()
    }
}

/// Entry point for all three-layer memory mechanics over a host-provided SQLite (or SQLCipher)
/// connection.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    namespace: String,
    search_policy: SearchPolicy,
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new(DEFAULT_NAMESPACE)
    }
}

impl MemoryStore {
    /// Create a store handle scoped to a view namespace (e.g. `"default"` or `"decisions"`).
    pub fn new(namespace: impl Into<String>) -> Self {
        let ns = normalize_key(&namespace.into());
        Self {
            namespace: if ns.is_empty() {
                DEFAULT_NAMESPACE.to_owned()
            } else {
                ns
            },
            search_policy: SearchPolicy::default(),
        }
    }

    /// Attach a custom [`SearchPolicy`] for L1 search bounds, BM25 weights, ordering, and labels.
    pub fn with_search_policy(mut self, search_policy: SearchPolicy) -> Self {
        self.search_policy = search_policy;
        self
    }

    /// Borrow the active [`SearchPolicy`].
    pub fn search_policy(&self) -> &SearchPolicy {
        &self.search_policy
    }

    /// Borrow the configured view namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    fn fts_table(&self) -> String {
        fts_table_name(&self.namespace)
    }

    /// Ensure the shared `memlayers_*` tables, this stream's isolated contentless FTS5 table,
    /// and this stream's state row exist inside `conn`.
    pub fn ensure_schema(&self, conn: &Connection) -> Result<(), MemoryError> {
        conn.execute_batch(SHARED_SCHEMA_SQL)?;
        let fts = self.fts_table();
        let create_fts = format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {fts} USING fts5(\
                primary_text, secondary_text, content='', tokenize='porter unicode61'\
             );"
        );
        conn.execute_batch(&create_fts)?;
        conn.execute(
            "INSERT OR IGNORE INTO memlayers_state \
             (namespace, clear_before_seq, projected_through_seq, view_revision, projection_failures, last_failure_reason) \
             VALUES (?1, 0, 0, 0, 0, NULL)",
            [&self.namespace],
        )?;
        Ok(())
    }

    /// Read the persisted watermark, cursor, revision, and failure counters for this namespace.
    pub fn state(&self, conn: &Connection) -> Result<LayerState, MemoryError> {
        read_state(conn, &self.namespace)
    }

    /// Read all suppressed sequences currently persisted for this stream (integer indices only).
    pub fn suppressed_sequences(&self, conn: &Connection) -> Result<HashSet<u64>, MemoryError> {
        suppressed_set(conn, &self.namespace)
    }

    /// Return true if sequence `seq` is currently eligible for model use.
    pub fn is_seq_eligible(&self, conn: &Connection, seq: u64) -> Result<bool, MemoryError> {
        let eligibility = load_eligibility(conn, &self.namespace)?;
        Ok(eligibility.is_eligible(seq))
    }

    /// Return true if any cleared or suppressed sequence falls inside `0..exclusive_end_seq`.
    /// Useful for host apps deciding whether a legacy prose summary covering `0..N` is safe.
    pub fn covers_suppressed(
        &self,
        conn: &Connection,
        exclusive_end_seq: u64,
    ) -> Result<bool, MemoryError> {
        let eligibility = load_eligibility(conn, &self.namespace)?;
        Ok(eligibility.covers_ineligible(exclusive_end_seq))
    }

    // --- L2: Suppression-enforced reads over the host's EventLog ---

    /// Read all eligible L2 events starting at `from_seq` in ascending sequence order.
    pub fn eligible_events_from<L: EventLog>(
        &self,
        conn: &Connection,
        log: &L,
        from_seq: u64,
    ) -> Result<Vec<EventRecord>, MemoryError> {
        let eligibility = load_eligibility(conn, &self.namespace)?;
        let total = log
            .event_count()
            .map_err(|err| MemoryError::HostLog(err.to_string()))?;
        let start = from_seq.max(eligibility.clear_before_seq);
        if start >= total {
            return Ok(Vec::new());
        }
        let remaining = usize::try_from(total - start).unwrap_or(usize::MAX);
        let raw = log
            .read_range(start, remaining)
            .map_err(|err| MemoryError::HostLog(err.to_string()))?;
        Ok(raw
            .into_iter()
            .filter(|event| eligibility.is_eligible(event.seq))
            .collect())
    }

    /// Read a bounded verbatim window around `center_seq`, strictly omitting cleared or
    /// suppressed events (including immediate neighbors).
    pub fn read_eligible_window<L: EventLog>(
        &self,
        conn: &Connection,
        log: &L,
        center_seq: u64,
        radius: usize,
    ) -> Result<Vec<EventRecord>, MemoryError> {
        let eligibility = load_eligibility(conn, &self.namespace)?;
        let raw = log
            .read_window(center_seq, radius)
            .map_err(|err| MemoryError::HostLog(err.to_string()))?;
        Ok(raw
            .into_iter()
            .filter(|event| eligibility.is_eligible(event.seq))
            .collect())
    }

    // --- L1: Stream-isolated contentless FTS5 indexing & bounded search ---

    /// Read currently eligible L2 events for this stream along with its `view_revision` fence,
    /// preparing an index rebuild that [`Self::commit_index_rebuild`] will reject if the stream
    /// changes before publication.
    pub fn begin_index_rebuild<L: EventLog>(
        &self,
        conn: &Connection,
        log: &L,
    ) -> Result<PreparedIndexRebuild, MemoryError> {
        let state = read_state(conn, &self.namespace)?;
        let covered_through_seq = log
            .event_count()
            .map_err(|err| MemoryError::HostLog(err.to_string()))?;
        let eligible = self.eligible_events_from(conn, log, 0)?;
        Ok(PreparedIndexRebuild {
            namespace: self.namespace.clone(),
            base_revision: state.view_revision,
            covered_through_seq,
            events: eligible,
        })
    }

    /// Connection-backed variant of [`Self::begin_index_rebuild`] for SQLite hosts.
    pub fn begin_index_rebuild_sql<L: SqlEventLog>(
        &self,
        conn: &Connection,
        log: &L,
    ) -> Result<PreparedIndexRebuild, MemoryError> {
        let bound = BoundSqlLog { conn, log };
        self.begin_index_rebuild(conn, &bound)
    }

    /// Atomically publish a prepared L1 index rebuild for this stream inside an `IMMEDIATE`
    /// transaction. Rejects publication with [`MemoryError::StaleRevision`] if the stream's
    /// `view_revision` advanced after [`Self::begin_index_rebuild`] read L2.
    ///
    /// Covers strictly the eligible events in `0..prepared.covered_through_seq()` captured at
    /// prepare time. Use [`Self::commit_index_rebuild_sql`] on SQLite hosts to also index any
    /// eligible events concurrently appended at `seq >= prepared.covered_through_seq()`.
    pub fn commit_index_rebuild(
        &self,
        conn: &mut Connection,
        prepared: &PreparedIndexRebuild,
    ) -> Result<usize, MemoryError> {
        if prepared.namespace != self.namespace {
            return Err(MemoryError::CorruptState);
        }
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        let fts = self.fts_table();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_state(&tx, &self.namespace)?;
        if current.view_revision != prepared.base_revision {
            return Err(MemoryError::StaleRevision {
                expected: prepared.base_revision,
                actual: current.view_revision,
            });
        }
        let eligibility = load_eligibility(&tx, &self.namespace)?;
        let indexed = write_fts_entries(&tx, &fts, &prepared.events, &eligibility)?;
        tx.execute(
            "UPDATE memlayers_state SET view_revision = ?2 WHERE namespace = ?1",
            params![&self.namespace, current.view_revision + 1],
        )?;
        tx.commit()?;
        Ok(indexed)
    }

    /// Connection-backed variant of [`Self::commit_index_rebuild`].
    ///
    /// Inside one `IMMEDIATE` transaction, verifies `view_revision == prepared.base_revision`
    /// (failing with [`MemoryError::StaleRevision`] if `Clear`/`Forget` or another write
    /// intervened), indexes the captured events in `0..prepared.covered_through_seq()`, **and**
    /// atomically catches up any eligible L2 events concurrently appended at
    /// `seq >= prepared.covered_through_seq()` by reading directly through `&*tx`.
    pub fn commit_index_rebuild_sql<L: SqlEventLog>(
        &self,
        conn: &mut Connection,
        log: &L,
        prepared: &PreparedIndexRebuild,
    ) -> Result<usize, MemoryError> {
        if prepared.namespace != self.namespace {
            return Err(MemoryError::CorruptState);
        }
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        let fts = self.fts_table();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_state(&tx, &self.namespace)?;
        if current.view_revision != prepared.base_revision {
            return Err(MemoryError::StaleRevision {
                expected: prepared.base_revision,
                actual: current.view_revision,
            });
        }
        let eligibility = load_eligibility(&tx, &self.namespace)?;
        let bound = BoundSqlLog { conn: &tx, log };
        let tail = self.eligible_events_from(&tx, &bound, prepared.covered_through_seq)?;
        let mut combined = prepared.events.clone();
        for event in tail {
            if !combined.iter().any(|existing| existing.seq == event.seq) {
                combined.push(event);
            }
        }
        let indexed = write_fts_entries(&tx, &fts, &combined, &eligibility)?;
        tx.execute(
            "UPDATE memlayers_state SET view_revision = ?2 WHERE namespace = ?1",
            params![&self.namespace, current.view_revision + 1],
        )?;
        tx.commit()?;
        Ok(indexed)
    }

    /// Connection-backed atomic L1 index rebuild reading canonical L2 rows directly through the
    /// active `IMMEDIATE` write transaction (zero full-log copies outside the transaction).
    pub fn rebuild_index_sql<L: SqlEventLog>(
        &self,
        conn: &mut Connection,
        log: &L,
    ) -> Result<usize, MemoryError> {
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        let fts = self.fts_table();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_state(&tx, &self.namespace)?;
        let eligibility = load_eligibility(&tx, &self.namespace)?;
        let bound = BoundSqlLog { conn: &tx, log };
        let eligible = self.eligible_events_from(&tx, &bound, 0)?;
        let indexed = write_fts_entries(&tx, &fts, &eligible, &eligibility)?;
        tx.execute(
            "UPDATE memlayers_state SET view_revision = ?2 WHERE namespace = ?1",
            params![&self.namespace, current.view_revision + 1],
        )?;
        tx.commit()?;
        Ok(indexed)
    }

    /// Rebuild this stream's FTS5 index inside an existing host-owned SQLite transaction.
    ///
    /// Intended for atomic schema migrations or host-managed transactions; callers that need
    /// standalone `IMMEDIATE` locking and revision fencing should use [`Self::rebuild_index_sql`].
    pub fn rebuild_index_in_tx<L: SqlEventLog>(
        &self,
        tx: &Connection,
        log: &L,
    ) -> Result<usize, MemoryError> {
        let fts = self.fts_table();
        let eligibility = load_eligibility(tx, &self.namespace)?;
        let bound = BoundSqlLog { conn: tx, log };
        let eligible = self.eligible_events_from(tx, &bound, 0)?;
        write_fts_entries(tx, &fts, &eligible, &eligibility)
    }

    /// Incrementally index newly appended eligible events with `seq >= from_seq` inside an
    /// existing host-owned SQLite transaction (for example right after inserting canonical L2
    /// rows). Returns the number of newly indexed events.
    pub fn index_new_events_in_tx<L: SqlEventLog>(
        &self,
        tx: &Connection,
        log: &L,
        from_seq: u64,
    ) -> Result<usize, MemoryError> {
        let fts = self.fts_table();
        let eligibility = load_eligibility(tx, &self.namespace)?;
        let bound = BoundSqlLog { conn: tx, log };
        let newly_appended = self.eligible_events_from(tx, &bound, from_seq)?;
        if newly_appended.is_empty() {
            return Ok(0);
        }
        let insert_sql =
            format!("INSERT INTO {fts}(rowid, primary_text, secondary_text) VALUES (?1, ?2, ?3)");
        let mut insert = tx.prepare(&insert_sql)?;
        let mut indexed = 0usize;
        for event in &newly_appended {
            if !eligibility.is_eligible(event.seq) {
                continue;
            }
            let rowid = i64::try_from(event.seq).map_err(|_| MemoryError::CorruptState)?;
            let secondary = event.secondary_content.as_deref().unwrap_or("");
            insert.execute(params![rowid, event.content, secondary])?;
            indexed += 1;
        }
        Ok(indexed)
    }

    /// Connection-backed variant of [`Self::eligible_events_from`] for SQLite hosts.
    pub fn eligible_events_from_sql<L: SqlEventLog>(
        &self,
        conn: &Connection,
        log: &L,
        from_seq: u64,
    ) -> Result<Vec<EventRecord>, MemoryError> {
        let bound = BoundSqlLog { conn, log };
        self.eligible_events_from(conn, &bound, from_seq)
    }

    /// Connection-backed variant of [`Self::read_eligible_window`] for SQLite hosts.
    pub fn read_eligible_window_sql<L: SqlEventLog>(
        &self,
        conn: &Connection,
        log: &L,
        center_seq: u64,
        radius: usize,
    ) -> Result<Vec<EventRecord>, MemoryError> {
        let bound = BoundSqlLog { conn, log };
        self.read_eligible_window(conn, &bound, center_seq, radius)
    }

    /// Connection-backed variant of [`Self::search`] for SQLite hosts.
    pub fn search_sql<L: SqlEventLog>(
        &self,
        conn: &Connection,
        log: &L,
        query: &SearchQuery,
    ) -> Result<Vec<SearchHit>, MemoryError> {
        let bound = BoundSqlLog { conn, log };
        self.search(conn, &bound, query)
    }

    /// Rebuild this stream's contentless FTS5 index strictly from currently eligible L2 events.
    /// Automatically retries if a concurrent write advances `view_revision` mid-rebuild.
    /// Returns the number of indexed events.
    pub fn rebuild_index<L: EventLog>(
        &self,
        conn: &mut Connection,
        log: &L,
    ) -> Result<usize, MemoryError> {
        for attempt in 0..MAX_REBUILD_RETRIES {
            let prepared = self.begin_index_rebuild(conn, log)?;
            match self.commit_index_rebuild(conn, &prepared) {
                Ok(count) => return Ok(count),
                Err(MemoryError::StaleRevision { expected, actual }) => {
                    if attempt + 1 == MAX_REBUILD_RETRIES {
                        return Err(MemoryError::StaleRevision { expected, actual });
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Err(MemoryError::CorruptState)
    }

    /// Bounded read-only L1 search over eligible L2 events.
    ///
    /// Selects top-K relevant hits via FTS5 BM25 (with AND-then-OR fallback), enforces
    /// suppression eligibility and optional timestamp/role filters in code, hydrates verbatim
    /// text directly from `log`, pairs secondary matches with primary context, and applies the
    /// configured [`SearchOrdering`].
    pub fn search<L: EventLog>(
        &self,
        conn: &Connection,
        log: &L,
        query: &SearchQuery,
    ) -> Result<Vec<SearchHit>, MemoryError> {
        let limit = query
            .limit
            .unwrap_or(self.search_policy.max_hits)
            .clamp(1, self.search_policy.max_hits.max(1));
        let terms = extract_search_terms(&query.query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let eligibility = load_eligibility(conn, &self.namespace)?;

        let mut matched_seqs = Vec::new();
        let and_expr = build_fts_query(&terms, query.field_filter, " AND ");
        self.collect_fts_matches(
            conn,
            log,
            &and_expr,
            query,
            &eligibility,
            limit,
            &mut matched_seqs,
        )?;
        if matched_seqs.len() < limit && terms.len() > 1 {
            let or_expr = build_fts_query(&terms, query.field_filter, " OR ");
            self.collect_fts_matches(
                conn,
                log,
                &or_expr,
                query,
                &eligibility,
                limit,
                &mut matched_seqs,
            )?;
        }

        let mut hits = Vec::with_capacity(matched_seqs.len());
        for seq in matched_seqs {
            if !eligibility.is_eligible(seq) {
                continue;
            }
            let Some(event) = log
                .get_by_seq(seq)
                .map_err(|err| MemoryError::HostLog(err.to_string()))?
            else {
                continue;
            };
            let (matched_field, excerpt) =
                self.format_hit_excerpt(&event, &terms, query.field_filter);
            hits.push(SearchHit {
                event_id: event.id,
                seq: event.seq,
                timestamp: event.timestamp,
                role: event.role,
                matched_field,
                excerpt,
            });
        }

        if self.search_policy.ordering == SearchOrdering::NewestFirst {
            hits.sort_by(|a, b| {
                b.timestamp
                    .cmp(&a.timestamp)
                    .then_with(|| b.seq.cmp(&a.seq))
            });
        }
        Ok(hits)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_fts_matches<L: EventLog>(
        &self,
        conn: &Connection,
        log: &L,
        fts_expr: &str,
        query: &SearchQuery,
        eligibility: &Eligibility,
        limit: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), MemoryError> {
        // Fetch a bounded candidate pool so post-filtering by timestamp/role/suppression still
        // yields up to `limit` hits cleanly without unbounded scans.
        let sql_limit = ((limit + eligibility.suppressed.len()) * 4).max(24) as i64;
        let fts = self.fts_table();
        let sql = format!(
            "SELECT rowid FROM {fts} \
             WHERE {fts} MATCH ?1 \
               AND rowid >= ?2 \
             ORDER BY bm25({fts}, ?3, ?4), rowid DESC \
             LIMIT ?5"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                fts_expr,
                i64::try_from(eligibility.clear_before_seq)
                    .map_err(|_| MemoryError::CorruptState)?,
                self.search_policy.primary_weight,
                self.search_policy.secondary_weight,
                sql_limit,
            ],
            |row| row.get::<_, i64>(0),
        )?;
        for row in rows {
            if out.len() >= limit {
                break;
            }
            let seq = u64::try_from(row?).map_err(|_| MemoryError::CorruptState)?;
            if !eligibility.is_eligible(seq) || out.contains(&seq) {
                continue;
            }
            let Some(event) = log
                .get_by_seq(seq)
                .map_err(|err| MemoryError::HostLog(err.to_string()))?
            else {
                continue;
            };
            if let Some(from) = &query.from_timestamp {
                if event.timestamp.as_str() < from.as_str() {
                    continue;
                }
            }
            if let Some(to) = &query.to_timestamp {
                if event.timestamp.as_str() > to.as_str() {
                    continue;
                }
            }
            if let Some(role) = &query.role {
                if !event.role.eq_ignore_ascii_case(role) {
                    continue;
                }
            }
            out.push(seq);
        }
        Ok(())
    }

    fn format_hit_excerpt(
        &self,
        event: &EventRecord,
        terms: &[String],
        filter: FieldFilter,
    ) -> (MatchedField, String) {
        let max_chars = self.search_policy.max_excerpt_chars;
        let secondary = event.secondary_content.as_deref().unwrap_or("");
        match filter {
            FieldFilter::PrimaryOnly => (
                MatchedField::Primary,
                truncate_chars(&event.content, max_chars),
            ),
            FieldFilter::SecondaryOnly => (
                MatchedField::Secondary,
                format_paired_excerpt(
                    &self.search_policy.primary_label,
                    &self.search_policy.secondary_label,
                    &event.content,
                    secondary,
                    max_chars,
                ),
            ),
            FieldFilter::Any => {
                let primary_lower = event.content.to_lowercase();
                if terms.iter().any(|t| primary_lower.contains(t)) || secondary.trim().is_empty() {
                    (
                        MatchedField::Primary,
                        truncate_chars(&event.content, max_chars),
                    )
                } else {
                    (
                        MatchedField::Secondary,
                        format_paired_excerpt(
                            &self.search_policy.primary_label,
                            &self.search_policy.secondary_label,
                            &event.content,
                            secondary,
                            max_chars,
                        ),
                    )
                }
            }
        }
    }

    // --- Suppression: Clear & Forget (zero tombstones persisted) ---

    /// Clear all history strictly before `clear_before_seq` (typically `log.event_count()`) for
    /// this stream only, purging its L1 FTS5 and L0 entries atomically and advancing
    /// `projected_through_seq`. Other streams in the same SQLite database are untouched.
    pub fn clear_before(
        &self,
        conn: &mut Connection,
        clear_before_seq: u64,
    ) -> Result<SuppressionReport, MemoryError> {
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let report = self.clear_before_at_revision_in_tx(&tx, clear_before_seq, None)?;
        tx.commit()?;
        Ok(report)
    }

    /// Transaction-scoped, optionally revision-fenced variant of [`Self::clear_before`].
    ///
    /// Callers should set `PRAGMA secure_delete = ON;` before opening the transaction. When
    /// `expected_revision` is `Some(rev)` and `memlayers_state.view_revision != rev`, returns
    /// [`MemoryError::StaleRevision`] without mutating any table.
    pub fn clear_before_at_revision_in_tx(
        &self,
        tx: &Connection,
        clear_before_seq: u64,
        expected_revision: Option<i64>,
    ) -> Result<SuppressionReport, MemoryError> {
        if let Some(expected) = expected_revision {
            let current = read_state(tx, &self.namespace)?;
            if current.view_revision != expected {
                return Err(MemoryError::StaleRevision {
                    expected,
                    actual: current.view_revision,
                });
            }
        }
        let fts = self.fts_table();
        let clear_i64 = i64::try_from(clear_before_seq).map_err(|_| MemoryError::CorruptState)?;
        let purged_cache_entries = tx.execute(
            "DELETE FROM memlayers_l0_entries WHERE namespace = ?1",
            [&self.namespace],
        )?;
        tx.execute(
            "UPDATE memlayers_state \
             SET clear_before_seq = MAX(clear_before_seq, ?2), \
                 projected_through_seq = MAX(projected_through_seq, ?2), \
                 view_revision = view_revision + 1, \
                 projection_failures = 0, \
                 last_failure_reason = NULL \
             WHERE namespace = ?1",
            params![&self.namespace, clear_i64],
        )?;
        let clear_fts = format!("INSERT INTO {fts}({fts}) VALUES('delete-all')");
        tx.execute(&clear_fts, [])?;
        let new_clear = read_state(tx, &self.namespace)?.clear_before_seq;
        Ok(SuppressionReport {
            clear_before_seq: new_clear,
            suppressed_seqs: Vec::new(),
            purged_cache_entries,
        })
    }

    /// Suppress specific named event sequences for this stream across L2 reads, L1
    /// search/rebuilds, and L0 views.
    pub fn forget_sequences<L: EventLog>(
        &self,
        conn: &mut Connection,
        log: &L,
        sequences: &[u64],
    ) -> Result<SuppressionReport, MemoryError> {
        self.forget_matching(conn, log, sequences, |_| false, |_| false)
    }

    /// Connection-backed variant of [`Self::forget_sequences`] reading L2 through the active
    /// `IMMEDIATE` transaction.
    pub fn forget_sequences_sql<L: SqlEventLog>(
        &self,
        conn: &mut Connection,
        log: &L,
        sequences: &[u64],
    ) -> Result<SuppressionReport, MemoryError> {
        self.forget_matching_sql(conn, log, sequences, |_| false, |_| false)
    }

    /// Connection-backed variant of [`Self::forget_matching`] reading canonical L2 rows directly
    /// through the active `IMMEDIATE` write transaction (eliminating full-log copies and TOCTOU
    /// windows between L2 scan and suppression write).
    pub fn forget_matching_sql<L, FE, FC>(
        &self,
        conn: &mut Connection,
        log: &L,
        named_sequences: &[u64],
        event_predicate: FE,
        entry_predicate: FC,
    ) -> Result<SuppressionReport, MemoryError>
    where
        L: SqlEventLog,
        FE: Fn(&EventRecord) -> bool,
        FC: Fn(&CacheEntry) -> bool,
    {
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let bound = BoundSqlLog { conn: &tx, log };
        let report = self.forget_matching_in_tx(
            &tx,
            &bound,
            named_sequences,
            event_predicate,
            entry_predicate,
        )?;
        tx.commit()?;
        Ok(report)
    }

    /// Suppress named sequences for this stream plus any additional L2 events matched by a
    /// transient `event_predicate` (evaluated once at forget time; **zero tombstones persisted**),
    /// purge L0 entries citing suppressed events or matched by `entry_predicate`, and atomically
    /// rebuild this stream's FTS5 index inside one `IMMEDIATE` transaction.
    ///
    /// Other streams sharing the same SQLite database are completely unaffected.
    pub fn forget_matching<L, FE, FC>(
        &self,
        conn: &mut Connection,
        log: &L,
        named_sequences: &[u64],
        event_predicate: FE,
        entry_predicate: FC,
    ) -> Result<SuppressionReport, MemoryError>
    where
        L: EventLog,
        FE: Fn(&EventRecord) -> bool,
        FC: Fn(&CacheEntry) -> bool,
    {
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let report = self.forget_matching_in_tx(
            &tx,
            log,
            named_sequences,
            event_predicate,
            entry_predicate,
        )?;
        tx.commit()?;
        Ok(report)
    }

    fn forget_matching_in_tx<L, FE, FC>(
        &self,
        tx: &Connection,
        log: &L,
        named_sequences: &[u64],
        event_predicate: FE,
        entry_predicate: FC,
    ) -> Result<SuppressionReport, MemoryError>
    where
        L: EventLog,
        FE: Fn(&EventRecord) -> bool,
        FC: Fn(&CacheEntry) -> bool,
    {
        let total = log
            .event_count()
            .map_err(|err| MemoryError::HostLog(err.to_string()))?;
        let all = if total > 0 {
            let count = usize::try_from(total).unwrap_or(usize::MAX);
            log.read_range(0, count)
                .map_err(|err| MemoryError::HostLog(err.to_string()))?
        } else {
            Vec::new()
        };
        let mut to_suppress: Vec<u64> = named_sequences.to_vec();
        for event in &all {
            if event_predicate(event) && !to_suppress.contains(&event.seq) {
                to_suppress.push(event.seq);
            }
        }
        to_suppress.sort_unstable();
        to_suppress.dedup();

        // Collect stable EventIds for the suppressed sequences so L0 citations can be purged.
        let mut suppressed_ids = HashSet::new();
        for &seq in &to_suppress {
            if let Some(event) = all
                .iter()
                .find(|e| e.seq == seq)
                .cloned()
                .or_else(|| log.get_by_seq(seq).ok().flatten())
            {
                suppressed_ids.insert(event.id);
            }
        }

        let fts = self.fts_table();
        for &seq in &to_suppress {
            let seq_i64 = i64::try_from(seq).map_err(|_| MemoryError::CorruptState)?;
            tx.execute(
                "INSERT OR IGNORE INTO memlayers_suppressed (namespace, seq) VALUES (?1, ?2)",
                params![&self.namespace, seq_i64],
            )?;
        }

        let existing = read_l0_entries(tx, &self.namespace)?;
        let mut purged_cache_entries = 0usize;
        for entry in existing {
            let cites_suppressed = entry
                .source_ids
                .iter()
                .chain(entry.supersedes.iter())
                .any(|id| suppressed_ids.contains(id));
            if (!entry.pinned && cites_suppressed) || entry_predicate(&entry) {
                tx.execute(
                    "DELETE FROM memlayers_l0_entries WHERE namespace = ?1 AND entry_key = ?2",
                    params![&self.namespace, &entry.key],
                )?;
                purged_cache_entries += 1;
            }
        }

        let eligibility = load_eligibility(tx, &self.namespace)?;
        let _ = write_fts_entries(tx, &fts, &all, &eligibility)?;

        tx.execute(
            "UPDATE memlayers_state SET view_revision = view_revision + 1 WHERE namespace = ?1",
            [&self.namespace],
        )?;
        let clear_before_seq = read_state(tx, &self.namespace)?.clear_before_seq;

        Ok(SuppressionReport {
            clear_before_seq,
            suppressed_seqs: to_suppress,
            purged_cache_entries,
        })
    }

    // --- L0: Materialized view persistence, policy enforcement, and freshness ---

    /// Read all persisted L0 entries in this namespace.
    pub fn entries(&self, conn: &Connection) -> Result<Vec<CacheEntry>, MemoryError> {
        read_l0_entries(conn, &self.namespace)
    }

    /// Compute explicit freshness for this view namespace against `log`.
    pub fn freshness<L: EventLog>(
        &self,
        conn: &Connection,
        log: &L,
    ) -> Result<CacheFreshness, MemoryError> {
        let state = read_state(conn, &self.namespace)?;
        let latest_event_count = log
            .event_count()
            .map_err(|err| MemoryError::HostLog(err.to_string()))?;
        let unread_eligible = self.eligible_events_from(conn, log, state.projected_through_seq)?;
        let unread_eligible_count = unread_eligible.len();
        let is_stale = state.projection_failures > 0 || unread_eligible_count > 0;
        Ok(CacheFreshness {
            projected_through: state.projected_through_seq,
            latest_event_count,
            unread_eligible_count,
            consecutive_failures: state.projection_failures,
            last_failure_reason: state.last_failure_reason,
            is_stale,
        })
    }

    /// Return a complete [`ViewSnapshot`] (entries + explicit freshness + revision).
    pub fn snapshot<L: EventLog>(
        &self,
        conn: &Connection,
        log: &L,
    ) -> Result<ViewSnapshot, MemoryError> {
        let state = read_state(conn, &self.namespace)?;
        let entries = read_l0_entries(conn, &self.namespace)?;
        let freshness = self.freshness(conn, log)?;
        Ok(ViewSnapshot {
            namespace: self.namespace.clone(),
            entries,
            freshness,
            revision: state.view_revision,
        })
    }

    /// Record a failed L0 refresh atomically **without** advancing `projected_through_seq` or
    /// modifying existing L0 entries. Immediately marks [`CacheFreshness::is_stale`] = `true`.
    pub fn record_refresh_failure(
        &self,
        conn: &mut Connection,
        reason: impl Into<String>,
    ) -> Result<RefreshOutcome, MemoryError> {
        let reason_str = reason.into();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE memlayers_state \
             SET projection_failures = projection_failures + 1, \
                 last_failure_reason = ?2 \
             WHERE namespace = ?1",
            params![&self.namespace, &reason_str],
        )?;
        let state = read_state(&tx, &self.namespace)?;
        tx.commit()?;
        Ok(RefreshOutcome::Failed {
            projected_through: state.projected_through_seq,
            consecutive_failures: state.projection_failures,
            reason: reason_str,
        })
    }

    /// Connection-backed variant of [`Self::freshness`] for SQLite hosts.
    pub fn freshness_sql<L: SqlEventLog>(
        &self,
        conn: &Connection,
        log: &L,
    ) -> Result<CacheFreshness, MemoryError> {
        let bound = BoundSqlLog { conn, log };
        self.freshness(conn, &bound)
    }

    /// Connection-backed variant of [`Self::snapshot`] for SQLite hosts.
    pub fn snapshot_sql<L: SqlEventLog>(
        &self,
        conn: &Connection,
        log: &L,
    ) -> Result<ViewSnapshot, MemoryError> {
        let bound = BoundSqlLog { conn, log };
        self.snapshot(conn, &bound)
    }

    /// Persist a standalone entry directly (for example a pinned human edit or locked ADR) without
    /// advancing `projected_through_seq`. Returns the updated view revision.
    pub fn save_entry<L: EventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutation: &CacheMutation,
    ) -> Result<i64, MemoryError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next_rev = self.save_entry_in_tx(&tx, log, policy, mutation)?;
        tx.commit()?;
        Ok(next_rev)
    }

    /// Connection-backed variant of [`Self::save_entry`] reading canonical L2 rows through `&*tx`.
    pub fn save_entry_sql<L: SqlEventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutation: &CacheMutation,
    ) -> Result<i64, MemoryError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let bound = BoundSqlLog { conn: &tx, log };
        let next_rev = self.save_entry_in_tx(&tx, &bound, policy, mutation)?;
        tx.commit()?;
        Ok(next_rev)
    }

    fn save_entry_in_tx<L: EventLog, P: CachePolicy>(
        &self,
        tx: &Connection,
        log: &L,
        policy: &P,
        mutation: &CacheMutation,
    ) -> Result<i64, MemoryError> {
        let state = read_state(tx, &self.namespace)?;
        let eligibility = load_eligibility(tx, &self.namespace)?;
        let current_entries = read_l0_entries(tx, &self.namespace)?;
        let mut by_key: BTreeMap<String, CacheEntry> = current_entries
            .into_iter()
            .map(|e| (e.key.clone(), e))
            .collect();

        let next_rev = state.view_revision + 1;
        apply_single_mutation(log, policy, &eligibility, mutation, next_rev, &mut by_key)?;

        write_l0_entries(tx, &self.namespace, &by_key)?;
        tx.execute(
            "UPDATE memlayers_state SET view_revision = ?2 WHERE namespace = ?1",
            params![&self.namespace, next_rev],
        )?;
        Ok(next_rev)
    }

    /// Atomically apply an incremental batch of host-proposed L0 mutations up to `batch_end_seq`.
    /// Convenience wrapper over [`Self::apply_batch_at_revision`] using the stream's current
    /// revision. Callers that run slow extraction after reading L2 should pass the revision
    /// captured *before* reading L2 to [`Self::apply_batch_at_revision`].
    pub fn apply_batch<L: EventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        batch_end_seq: u64,
    ) -> Result<RefreshOutcome, MemoryError> {
        let expected_revision = read_state(conn, &self.namespace)?.view_revision;
        self.apply_batch_at_revision(
            conn,
            log,
            policy,
            mutations,
            batch_end_seq,
            expected_revision,
        )
    }

    /// Connection-backed variant of [`Self::apply_batch`] reading canonical L2 rows through `&*tx`.
    pub fn apply_batch_sql<L: SqlEventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        batch_end_seq: u64,
    ) -> Result<RefreshOutcome, MemoryError> {
        let expected_revision = read_state(conn, &self.namespace)?.view_revision;
        self.apply_batch_at_revision_sql(
            conn,
            log,
            policy,
            mutations,
            batch_end_seq,
            expected_revision,
        )
    }

    /// Revision-fenced version of [`Self::apply_batch`].
    ///
    /// Opens an `IMMEDIATE` transaction, verifies `view_revision == expected_revision` (failing
    /// with [`MemoryError::StaleRevision`] if a concurrent `Clear`, `Forget`, or write happened
    /// since L2 was read), enforces suppression eligibility inside the transaction, runs
    /// [`CachePolicy`] hooks, and commits atomically.
    pub fn apply_batch_at_revision<L: EventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        batch_end_seq: u64,
        expected_revision: i64,
    ) -> Result<RefreshOutcome, MemoryError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = self.apply_batch_in_tx(
            &tx,
            log,
            policy,
            mutations,
            batch_end_seq,
            expected_revision,
        )?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Connection-backed variant of [`Self::apply_batch_at_revision`] reading canonical L2 rows
    /// directly through the active `IMMEDIATE` write transaction (`&*tx`).
    pub fn apply_batch_at_revision_sql<L: SqlEventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        batch_end_seq: u64,
        expected_revision: i64,
    ) -> Result<RefreshOutcome, MemoryError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let bound = BoundSqlLog { conn: &tx, log };
        let outcome = self.apply_batch_in_tx(
            &tx,
            &bound,
            policy,
            mutations,
            batch_end_seq,
            expected_revision,
        )?;
        tx.commit()?;
        Ok(outcome)
    }

    fn apply_batch_in_tx<L: EventLog, P: CachePolicy>(
        &self,
        tx: &Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        batch_end_seq: u64,
        expected_revision: i64,
    ) -> Result<RefreshOutcome, MemoryError> {
        let state = read_state(tx, &self.namespace)?;
        if state.view_revision != expected_revision {
            return Err(MemoryError::StaleRevision {
                expected: expected_revision,
                actual: state.view_revision,
            });
        }
        let eligibility = load_eligibility(tx, &self.namespace)?;
        let total = log
            .event_count()
            .map_err(|err| MemoryError::HostLog(err.to_string()))?;
        let start = state
            .projected_through_seq
            .max(eligibility.clear_before_seq);
        let batch_events = if start < total {
            let remaining = usize::try_from(total - start).unwrap_or(usize::MAX);
            log.read_range(start, remaining)
                .map_err(|err| MemoryError::HostLog(err.to_string()))?
                .into_iter()
                .filter(|e| eligibility.is_eligible(e.seq) && e.seq < batch_end_seq)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        let current_entries = read_l0_entries(tx, &self.namespace)?;
        let mut by_key: BTreeMap<String, CacheEntry> = current_entries
            .into_iter()
            .map(|e| (e.key.clone(), e))
            .collect();

        let next_rev = state.view_revision + 1;

        // 1. Run host-defined invalidation rules against existing active entries.
        let mut invalidated_entries = 0usize;
        if !batch_events.is_empty() {
            let keys: Vec<String> = by_key.keys().cloned().collect();
            for key in keys {
                let Some(entry) = by_key.get(&key) else {
                    continue;
                };
                if entry.status != EntryStatus::Active {
                    continue;
                }
                match policy.evaluate_invalidation(entry, &batch_events) {
                    InvalidationDecision::Keep => {}
                    InvalidationDecision::Invalidate => {
                        if let Some(e) = by_key.get_mut(&key) {
                            e.status = EntryStatus::Invalidated;
                            e.revision = next_rev;
                            invalidated_entries += 1;
                        }
                    }
                    InvalidationDecision::Resolve => {
                        if let Some(e) = by_key.get_mut(&key) {
                            e.status = EntryStatus::Resolved;
                            e.revision = next_rev;
                            invalidated_entries += 1;
                        }
                    }
                    InvalidationDecision::Remove => {
                        by_key.remove(&key);
                        invalidated_entries += 1;
                    }
                }
            }
        }

        // 2. Apply incoming mutations under host policy + code-enforced suppression.
        let mut rejected_mutations = 0usize;
        for mutation in mutations {
            let admitted =
                apply_single_mutation(log, policy, &eligibility, mutation, next_rev, &mut by_key)?;
            if !admitted {
                rejected_mutations += 1;
            }
        }

        // 3. Re-verify non-pinned active entries against eligible L2 sources.
        verify_map_in_place(log, policy, &eligibility, next_rev, &mut by_key)?;

        let new_projected = state.projected_through_seq.max(batch_end_seq);
        let projected_i64 = i64::try_from(new_projected).map_err(|_| MemoryError::CorruptState)?;

        write_l0_entries(tx, &self.namespace, &by_key)?;
        tx.execute(
            "UPDATE memlayers_state \
             SET projected_through_seq = ?2, \
                 view_revision = ?3, \
                 projection_failures = 0, \
                 last_failure_reason = NULL \
             WHERE namespace = ?1",
            params![&self.namespace, projected_i64, next_rev],
        )?;

        let active_entries = by_key
            .values()
            .filter(|e| e.status == EntryStatus::Active)
            .count();
        let unverified_entries = by_key
            .values()
            .filter(|e| e.status == EntryStatus::Unverified)
            .count();

        Ok(RefreshOutcome::Applied {
            projected_through: new_projected,
            view_revision: next_rev,
            active_entries,
            unverified_entries,
            rejected_mutations,
            invalidated_entries,
        })
    }

    /// Atomically rebuild this L0 view from scratch, preserving `pinned` entries (unless removed
    /// by policy or suppression) and re-applying `mutations` up to `projected_through_seq`.
    /// Convenience wrapper over [`Self::rebuild_at_revision`] using the stream's current revision.
    pub fn rebuild<L: EventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        projected_through_seq: u64,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let expected_revision = read_state(conn, &self.namespace)?.view_revision;
        self.rebuild_at_revision(
            conn,
            log,
            policy,
            mutations,
            projected_through_seq,
            expected_revision,
        )
    }

    /// Connection-backed variant of [`Self::rebuild`] reading canonical L2 rows through `&*tx`.
    pub fn rebuild_sql<L: SqlEventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        projected_through_seq: u64,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let expected_revision = read_state(conn, &self.namespace)?.view_revision;
        self.rebuild_at_revision_sql(
            conn,
            log,
            policy,
            mutations,
            projected_through_seq,
            expected_revision,
        )
    }

    /// Revision-fenced version of [`Self::rebuild`].
    ///
    /// Rejects publication with [`MemoryError::StaleRevision`] if the stream's `view_revision`
    /// changed after the caller read L2 to build `mutations`.
    pub fn rebuild_at_revision<L: EventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        projected_through_seq: u64,
        expected_revision: i64,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = self.rebuild_in_tx(
            &tx,
            log,
            policy,
            mutations,
            projected_through_seq,
            expected_revision,
        )?;
        tx.commit()?;
        Ok(out)
    }

    /// Connection-backed variant of [`Self::rebuild_at_revision`] reading canonical L2 rows
    /// directly through `&*tx`.
    pub fn rebuild_at_revision_sql<L: SqlEventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        projected_through_seq: u64,
        expected_revision: i64,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let bound = BoundSqlLog { conn: &tx, log };
        let out = self.rebuild_in_tx(
            &tx,
            &bound,
            policy,
            mutations,
            projected_through_seq,
            expected_revision,
        )?;
        tx.commit()?;
        Ok(out)
    }

    fn rebuild_in_tx<L: EventLog, P: CachePolicy>(
        &self,
        tx: &Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        projected_through_seq: u64,
        expected_revision: i64,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let state = read_state(tx, &self.namespace)?;
        if state.view_revision != expected_revision {
            return Err(MemoryError::StaleRevision {
                expected: expected_revision,
                actual: state.view_revision,
            });
        }
        let eligibility = load_eligibility(tx, &self.namespace)?;
        let next_rev = state.view_revision + 1;

        // Seed with pinned entries that survive rebuilds.
        let mut by_key: BTreeMap<String, CacheEntry> = read_l0_entries(tx, &self.namespace)?
            .into_iter()
            .filter(|e| e.pinned)
            .map(|e| (e.key.clone(), e))
            .collect();

        for mutation in mutations {
            let _ =
                apply_single_mutation(log, policy, &eligibility, mutation, next_rev, &mut by_key)?;
        }

        verify_map_in_place(log, policy, &eligibility, next_rev, &mut by_key)?;

        let new_projected = projected_through_seq.max(state.clear_before_seq);
        let projected_i64 = i64::try_from(new_projected).map_err(|_| MemoryError::CorruptState)?;

        write_l0_entries(tx, &self.namespace, &by_key)?;
        tx.execute(
            "UPDATE memlayers_state \
             SET projected_through_seq = ?2, \
                 view_revision = ?3, \
                 projection_failures = 0, \
                 last_failure_reason = NULL \
             WHERE namespace = ?1",
            params![&self.namespace, projected_i64, next_rev],
        )?;

        let mut out: Vec<CacheEntry> = by_key.into_values().collect();
        out.sort_by(|a, b| a.category.cmp(&b.category).then_with(|| a.key.cmp(&b.key)));
        Ok(out)
    }

    /// Re-verify all persisted non-pinned L0 entries against eligible L2 sources, marking
    /// unsupported rows `EntryStatus::Unverified` and removing any entry whose cited source was
    /// suppressed or deleted.
    pub fn verify_sources<L: EventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = self.verify_sources_in_tx(&tx, log, policy)?;
        tx.commit()?;
        Ok(out)
    }

    /// Connection-backed variant of [`Self::verify_sources`] reading canonical L2 rows through
    /// `&*tx`.
    pub fn verify_sources_sql<L: SqlEventLog, P: CachePolicy>(
        &self,
        conn: &mut Connection,
        log: &L,
        policy: &P,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let bound = BoundSqlLog { conn: &tx, log };
        let out = self.verify_sources_in_tx(&tx, &bound, policy)?;
        tx.commit()?;
        Ok(out)
    }

    fn verify_sources_in_tx<L: EventLog, P: CachePolicy>(
        &self,
        tx: &Connection,
        log: &L,
        policy: &P,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let state = read_state(tx, &self.namespace)?;
        let eligibility = load_eligibility(tx, &self.namespace)?;
        let existing = read_l0_entries(tx, &self.namespace)?;
        let mut by_key: BTreeMap<String, CacheEntry> = existing
            .iter()
            .cloned()
            .map(|e| (e.key.clone(), e))
            .collect();

        let next_rev = state.view_revision + 1;
        let changed = verify_map_in_place(log, policy, &eligibility, next_rev, &mut by_key)?;
        if changed {
            write_l0_entries(tx, &self.namespace, &by_key)?;
            tx.execute(
                "UPDATE memlayers_state SET view_revision = ?2 WHERE namespace = ?1",
                params![&self.namespace, next_rev],
            )?;
        }
        let mut out: Vec<CacheEntry> = by_key.into_values().collect();
        out.sort_by(|a, b| a.category.cmp(&b.category).then_with(|| a.key.cmp(&b.key)));
        Ok(out)
    }

    /// Replace all L0 entries inside a host-owned SQLite transaction with an authoritative set of
    /// mutations (such as an explicit user save or one-time schema migration), fenced by
    /// `expected_revision` when `Some`. Preserves `clear_before_seq` and `projected_through_seq`,
    /// clears prior refresh failure state, bumps `view_revision`, and returns the new revision.
    pub fn replace_authoritative_entries_in_tx<L: SqlEventLog, P: CachePolicy>(
        &self,
        tx: &Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        expected_revision: Option<i64>,
    ) -> Result<i64, MemoryError> {
        let state = read_state(tx, &self.namespace)?;
        if let Some(expected) = expected_revision {
            if state.view_revision != expected {
                return Err(MemoryError::StaleRevision {
                    expected,
                    actual: state.view_revision,
                });
            }
        }
        let eligibility = load_eligibility(tx, &self.namespace)?;
        let bound = BoundSqlLog { conn: tx, log };
        let next_rev = state.view_revision + 1;
        let mut by_key = BTreeMap::new();
        for mutation in mutations {
            apply_single_mutation(
                &bound,
                policy,
                &eligibility,
                mutation,
                next_rev,
                &mut by_key,
            )?;
        }
        write_l0_entries(tx, &self.namespace, &by_key)?;
        tx.execute(
            "UPDATE memlayers_state \
             SET view_revision = ?2, \
                 projection_failures = 0, \
                 last_failure_reason = NULL \
             WHERE namespace = ?1",
            params![&self.namespace, next_rev],
        )?;
        Ok(next_rev)
    }

    /// Advance `projected_through_seq` (and optionally set an initial `view_revision` or reset
    /// consecutive failure counters) inside a host-owned SQLite transaction. Useful for atomic
    /// schema migrations and bounded-retry batch skips.
    pub fn advance_projected_through_in_tx(
        &self,
        tx: &Connection,
        projected_through_seq: u64,
        min_view_revision: Option<i64>,
        reset_failures: bool,
    ) -> Result<(), MemoryError> {
        let projected_i64 =
            i64::try_from(projected_through_seq).map_err(|_| MemoryError::CorruptState)?;
        if reset_failures {
            tx.execute(
                "UPDATE memlayers_state \
                 SET projected_through_seq = MAX(projected_through_seq, ?2), \
                     view_revision = MAX(view_revision, COALESCE(?3, view_revision)), \
                     projection_failures = 0, \
                     last_failure_reason = NULL \
                 WHERE namespace = ?1",
                params![&self.namespace, projected_i64, min_view_revision],
            )?;
        } else {
            tx.execute(
                "UPDATE memlayers_state \
                 SET projected_through_seq = MAX(projected_through_seq, ?2), \
                     view_revision = MAX(view_revision, COALESCE(?3, view_revision)) \
                 WHERE namespace = ?1",
                params![&self.namespace, projected_i64, min_view_revision],
            )?;
        }
        Ok(())
    }

    /// Transaction-scoped, revision-fenced variant of [`Self::apply_batch_at_revision_sql`].
    pub fn apply_batch_at_revision_in_tx<L: SqlEventLog, P: CachePolicy>(
        &self,
        tx: &Connection,
        log: &L,
        policy: &P,
        mutations: &[CacheMutation],
        batch_end_seq: u64,
        expected_revision: i64,
    ) -> Result<RefreshOutcome, MemoryError> {
        let bound = BoundSqlLog { conn: tx, log };
        self.apply_batch_in_tx(
            tx,
            &bound,
            policy,
            mutations,
            batch_end_seq,
            expected_revision,
        )
    }

    /// Record a failed refresh inside a host-owned transaction (incrementing `projection_failures`
    /// and storing `last_failure_reason` without advancing `projected_through_seq`).
    pub fn record_refresh_failure_in_tx(
        &self,
        tx: &Connection,
        reason: &str,
    ) -> Result<RefreshOutcome, MemoryError> {
        tx.execute(
            "UPDATE memlayers_state \
             SET projection_failures = projection_failures + 1, \
                 last_failure_reason = ?2 \
             WHERE namespace = ?1",
            params![&self.namespace, reason],
        )?;
        let state = read_state(tx, &self.namespace)?;
        Ok(RefreshOutcome::Failed {
            projected_through: state.projected_through_seq,
            consecutive_failures: state.projection_failures,
            reason: reason.to_owned(),
        })
    }
}

fn apply_single_mutation<L: EventLog, P: CachePolicy>(
    log: &L,
    policy: &P,
    eligibility: &Eligibility,
    mutation: &CacheMutation,
    next_rev: i64,
    by_key: &mut BTreeMap<String, CacheEntry>,
) -> Result<bool, MemoryError> {
    // Code-enforced suppression check: a non-pinned mutation citing ANY ineligible sequence is
    // unconditionally blocked before host policy runs.
    if !mutation.pinned {
        if mutation.source_seqs.is_empty() {
            return Ok(false);
        }
        if mutation
            .source_seqs
            .iter()
            .any(|&seq| !eligibility.is_eligible(seq))
        {
            return Ok(false);
        }
    }

    let raw_key = normalize_key(&mutation.key);
    let existing = by_key.get(&raw_key);
    let effective_mutation = match policy.admit(mutation, existing) {
        AdmissionDecision::Accept => mutation.clone(),
        AdmissionDecision::AcceptNormalized(norm) => norm,
        AdmissionDecision::Reject => return Ok(false),
    };

    let key = normalize_key(&effective_mutation.key);
    let category = normalize_key(&effective_mutation.category);
    if key.is_empty() || category.is_empty() {
        return Ok(false);
    }

    // Resolve source_seqs into EventRecords & EventIds from L2.
    let mut source_events = Vec::new();
    let mut source_ids = Vec::new();
    for &seq in &effective_mutation.source_seqs {
        if !eligibility.is_eligible(seq) {
            return Ok(false);
        }
        let Some(event) = log
            .get_by_seq(seq)
            .map_err(|err| MemoryError::HostLog(err.to_string()))?
        else {
            return Ok(false);
        };
        if !source_ids.contains(&event.id) {
            source_ids.push(event.id.clone());
        }
        source_events.push(event);
    }

    if let Some(existing_entry) = by_key.get(&key).cloned() {
        let resolution = if effective_mutation.action == MutationAction::Set
            && matches!(
                existing_entry.status,
                EntryStatus::Resolved | EntryStatus::Invalidated
            ) {
            policy.authorize_reopen(&existing_entry, &effective_mutation, &source_events)
        } else {
            policy.resolve_conflict(&existing_entry, &effective_mutation)
        };
        match resolution {
            ConflictResolution::KeepExisting => return Ok(true),
            ConflictResolution::Remove => {
                by_key.remove(&key);
                return Ok(true);
            }
            ConflictResolution::Supersede => {
                let mut supersedes = existing_entry.supersedes;
                for prev in existing_entry.source_ids {
                    if !source_ids.contains(&prev) && !supersedes.contains(&prev) {
                        supersedes.push(prev);
                    }
                }
                let mut candidate = CacheEntry {
                    category,
                    key: key.clone(),
                    value: effective_mutation.value.trim().to_owned(),
                    effective_at: effective_mutation.effective_at.clone(),
                    status: EntryStatus::Active,
                    authority: effective_mutation.authority,
                    pinned: effective_mutation.pinned,
                    provenance_label: effective_mutation.provenance_label.clone(),
                    source_ids,
                    supersedes,
                    revision: next_rev,
                    metadata: effective_mutation.metadata.clone(),
                };
                if !candidate.pinned
                    && policy.verify_source(&candidate, &source_events)
                        == SourceVerification::Unverified
                {
                    candidate.status = EntryStatus::Unverified;
                }
                by_key.insert(key, candidate);
                return Ok(true);
            }
            ConflictResolution::Resolve => {
                let mut supersedes = existing_entry.supersedes;
                for prev in existing_entry.source_ids {
                    if !source_ids.contains(&prev) && !supersedes.contains(&prev) {
                        supersedes.push(prev);
                    }
                }
                let updated = CacheEntry {
                    category,
                    key: key.clone(),
                    value: if effective_mutation.value.trim().is_empty() {
                        existing_entry.value
                    } else {
                        effective_mutation.value.trim().to_owned()
                    },
                    effective_at: effective_mutation.effective_at.clone(),
                    status: EntryStatus::Resolved,
                    authority: effective_mutation.authority,
                    pinned: effective_mutation.pinned,
                    provenance_label: effective_mutation.provenance_label.clone(),
                    source_ids,
                    supersedes,
                    revision: next_rev,
                    metadata: effective_mutation.metadata.clone(),
                };
                by_key.insert(key, updated);
                return Ok(true);
            }
            ConflictResolution::Invalidate => {
                let mut supersedes = existing_entry.supersedes;
                for prev in existing_entry.source_ids {
                    if !source_ids.contains(&prev) && !supersedes.contains(&prev) {
                        supersedes.push(prev);
                    }
                }
                let updated = CacheEntry {
                    category,
                    key: key.clone(),
                    value: existing_entry.value,
                    effective_at: effective_mutation.effective_at.clone(),
                    status: EntryStatus::Invalidated,
                    authority: effective_mutation.authority,
                    pinned: effective_mutation.pinned,
                    provenance_label: effective_mutation.provenance_label.clone(),
                    source_ids,
                    supersedes,
                    revision: next_rev,
                    metadata: effective_mutation.metadata.clone(),
                };
                by_key.insert(key, updated);
                return Ok(true);
            }
        }
    }

    // No existing entry for this key.
    if effective_mutation.action == MutationAction::Remove {
        return Ok(true);
    }
    if effective_mutation.action == MutationAction::Set {
        if let Some(cap) = policy.max_entries() {
            let active_count = by_key
                .values()
                .filter(|e| e.status == EntryStatus::Active)
                .count();
            if active_count >= cap {
                return Ok(false);
            }
        }
    }
    let initial_status = match effective_mutation.action {
        MutationAction::Set => EntryStatus::Active,
        MutationAction::Resolve => EntryStatus::Resolved,
        MutationAction::Invalidate => EntryStatus::Invalidated,
        MutationAction::Remove => return Ok(true),
    };
    let mut entry = CacheEntry {
        category,
        key: key.clone(),
        value: effective_mutation.value.trim().to_owned(),
        effective_at: effective_mutation.effective_at.clone(),
        status: initial_status,
        authority: effective_mutation.authority,
        pinned: effective_mutation.pinned,
        provenance_label: effective_mutation.provenance_label.clone(),
        source_ids,
        supersedes: Vec::new(),
        revision: next_rev,
        metadata: effective_mutation.metadata.clone(),
    };
    if entry.status == EntryStatus::Active
        && !entry.pinned
        && policy.verify_source(&entry, &source_events) == SourceVerification::Unverified
    {
        entry.status = EntryStatus::Unverified;
    }
    by_key.insert(key, entry);
    Ok(true)
}

fn verify_map_in_place<L: EventLog, P: CachePolicy>(
    log: &L,
    policy: &P,
    eligibility: &Eligibility,
    next_rev: i64,
    by_key: &mut BTreeMap<String, CacheEntry>,
) -> Result<bool, MemoryError> {
    let mut changed = false;
    let keys: Vec<String> = by_key.keys().cloned().collect();
    for key in keys {
        let Some(entry) = by_key.get(&key).cloned() else {
            continue;
        };
        if entry.pinned
            || matches!(
                entry.status,
                EntryStatus::Resolved | EntryStatus::Invalidated
            )
        {
            continue;
        }
        let mut sources = Vec::new();
        let mut any_suppressed_or_missing = entry.source_ids.is_empty();
        for id in &entry.source_ids {
            match log
                .get_by_id(id)
                .map_err(|err| MemoryError::HostLog(err.to_string()))?
            {
                Some(event) if eligibility.is_eligible(event.seq) => sources.push(event),
                _ => {
                    any_suppressed_or_missing = true;
                    break;
                }
            }
        }
        if any_suppressed_or_missing {
            by_key.remove(&key);
            changed = true;
            continue;
        }
        let target_status = match policy.verify_source(&entry, &sources) {
            SourceVerification::Verified => EntryStatus::Active,
            SourceVerification::Unverified => EntryStatus::Unverified,
        };
        if entry.status != target_status {
            if let Some(slot) = by_key.get_mut(&key) {
                slot.status = target_status;
                slot.revision = next_rev;
                changed = true;
            }
        }
    }
    Ok(changed)
}

fn read_state(conn: &Connection, namespace: &str) -> Result<LayerState, MemoryError> {
    let row: Option<(i64, i64, i64, i64, Option<String>)> = conn
        .query_row(
            "SELECT clear_before_seq, projected_through_seq, view_revision, \
                    projection_failures, last_failure_reason \
             FROM memlayers_state WHERE namespace = ?1",
            [namespace],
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
    let Some((clear, projected, revision, failures, last_reason)) = row else {
        return Ok(LayerState {
            namespace: namespace.to_owned(),
            clear_before_seq: 0,
            projected_through_seq: 0,
            view_revision: 0,
            projection_failures: 0,
            last_failure_reason: None,
        });
    };
    Ok(LayerState {
        namespace: namespace.to_owned(),
        clear_before_seq: u64::try_from(clear).map_err(|_| MemoryError::CorruptState)?,
        projected_through_seq: u64::try_from(projected).map_err(|_| MemoryError::CorruptState)?,
        view_revision: revision,
        projection_failures: u32::try_from(failures).map_err(|_| MemoryError::CorruptState)?,
        last_failure_reason: last_reason,
    })
}

fn write_fts_entries(
    conn: &Connection,
    fts_table: &str,
    events: &[EventRecord],
    eligibility: &Eligibility,
) -> Result<usize, MemoryError> {
    let delete_sql = format!("INSERT INTO {fts_table}({fts_table}) VALUES('delete-all')");
    conn.execute(&delete_sql, [])?;
    let insert_sql =
        format!("INSERT INTO {fts_table}(rowid, primary_text, secondary_text) VALUES (?1, ?2, ?3)");
    let mut insert = conn.prepare(&insert_sql)?;
    let mut indexed = 0usize;
    for event in events {
        if !eligibility.is_eligible(event.seq) {
            continue;
        }
        let rowid = i64::try_from(event.seq).map_err(|_| MemoryError::CorruptState)?;
        let secondary = event.secondary_content.as_deref().unwrap_or("");
        insert.execute(params![rowid, event.content, secondary])?;
        indexed += 1;
    }
    Ok(indexed)
}

fn suppressed_set(conn: &Connection, namespace: &str) -> Result<HashSet<u64>, MemoryError> {
    let mut stmt = conn.prepare("SELECT seq FROM memlayers_suppressed WHERE namespace = ?1")?;
    let rows = stmt.query_map([namespace], |row| row.get::<_, i64>(0))?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(u64::try_from(row?).map_err(|_| MemoryError::CorruptState)?);
    }
    Ok(out)
}

fn load_eligibility(conn: &Connection, namespace: &str) -> Result<Eligibility, MemoryError> {
    let state = read_state(conn, namespace)?;
    let suppressed = suppressed_set(conn, namespace)?;
    Ok(Eligibility {
        clear_before_seq: state.clear_before_seq,
        suppressed,
    })
}

fn read_l0_entries(conn: &Connection, namespace: &str) -> Result<Vec<CacheEntry>, MemoryError> {
    let mut stmt = conn.prepare(
        "SELECT category, entry_key, value, effective_at, status, authority, pinned, \
                provenance_label, source_ids, supersedes, revision, metadata \
         FROM memlayers_l0_entries WHERE namespace = ?1 ORDER BY category, entry_key",
    )?;
    let rows = stmt.query_map([namespace], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, String>(9)?,
            row.get::<_, i64>(10)?,
            row.get::<_, Option<String>>(11)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            category,
            key,
            value,
            effective_at,
            status_str,
            authority_i64,
            pinned_i64,
            provenance_label,
            source_ids_str,
            supersedes_str,
            revision,
            metadata,
        ) = row?;
        let status = EntryStatus::from_str(&status_str).ok_or(MemoryError::CorruptState)?;
        let authority =
            Authority(u8::try_from(authority_i64).map_err(|_| MemoryError::CorruptState)?);
        let source_ids: Vec<EventId> = source_ids_str
            .split('\n')
            .filter(|s| !s.is_empty())
            .map(EventId::from)
            .collect();
        let supersedes: Vec<EventId> = supersedes_str
            .split('\n')
            .filter(|s| !s.is_empty())
            .map(EventId::from)
            .collect();
        out.push(CacheEntry {
            category,
            key,
            value,
            effective_at,
            status,
            authority,
            pinned: pinned_i64 != 0,
            provenance_label,
            source_ids,
            supersedes,
            revision,
            metadata,
        });
    }
    Ok(out)
}

fn write_l0_entries(
    conn: &Connection,
    namespace: &str,
    entries: &BTreeMap<String, CacheEntry>,
) -> Result<(), MemoryError> {
    conn.execute(
        "DELETE FROM memlayers_l0_entries WHERE namespace = ?1",
        [namespace],
    )?;
    let mut insert = conn.prepare(
        "INSERT INTO memlayers_l0_entries \
         (namespace, entry_key, category, value, effective_at, status, authority, pinned, \
          provenance_label, source_ids, supersedes, revision, metadata) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
    )?;
    for entry in entries.values() {
        let source_ids: String = entry
            .source_ids
            .iter()
            .map(EventId::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        let supersedes: String = entry
            .supersedes
            .iter()
            .map(EventId::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        insert.execute(params![
            namespace,
            &entry.key,
            &entry.category,
            &entry.value,
            &entry.effective_at,
            entry.status.as_str(),
            i64::from(entry.authority.0),
            i64::from(entry.pinned),
            &entry.provenance_label,
            source_ids,
            supersedes,
            entry.revision,
            entry.metadata.as_deref(),
        ])?;
    }
    Ok(())
}
