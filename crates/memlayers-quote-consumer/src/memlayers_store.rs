//! `memlayers`-backed quote history store.
//!
//! Imports `memlayers` strictly through its public Rust interface with zero host-app imports
//! and zero domain policy inside `memlayers` core. Uses no wording-based search gate and no
//! stop-after-any-hit rule.

use crate::events::{
    append_quote_event, count_quote_events, ensure_quote_events_table, get_quote_event_by_id,
    get_quote_event_by_seq, open_wal_connection, read_quote_events_range, AuthoritativeRule,
    QuoteEvent, QuoteEventRow, QuoteSearchHit, QUOTE_SEARCH_MAX_EXCERPT_CHARS,
    QUOTE_SEARCH_MAX_HITS,
};
use memlayers::{
    lexical_source_support, AdmissionDecision, CacheEntry, CacheMutation, CachePolicy,
    ConflictResolution, EventId, EventLog, EventRecord, FieldFilter, InvalidationDecision,
    MarkdownViewRenderer, MemoryError, MemoryStore, MutationAction, PreparedIndexRebuild,
    RefreshOutcome, SearchOrdering, SearchPolicy, SearchQuery, SourceVerification,
    SuppressionReport, ViewSnapshot,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Domain-specific L0 categories for quote histories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteCategory {
    Drawing,
    Approval,
    Exception,
    Constraint,
}

impl QuoteCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Drawing => "drawing",
            Self::Approval => "approval",
            Self::Exception => "exception",
            Self::Constraint => "constraint",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "drawing" => Some(Self::Drawing),
            "approval" => Some(Self::Approval),
            "exception" => Some(Self::Exception),
            "constraint" => Some(Self::Constraint),
            _ => None,
        }
    }
}

/// Custom [`CachePolicy`] for quote histories:
/// - Admits only `drawing`, `approval`, `exception`, and `constraint`.
/// - Preserves locked customer contract rules (`Authority::PINNED`) over derived chat updates.
/// - Deterministically resolves active non-pinned exceptions/constraints/approvals when a
///   `[VALIDITY_NOTICE]` revokes or expires that topic.
/// - Grounds derived entries against cited L2 quote events via `lexical_source_support`.
#[derive(Debug, Default, Clone, Copy)]
pub struct QuoteCachePolicy;

impl CachePolicy for QuoteCachePolicy {
    fn admit(&self, mutation: &CacheMutation, existing: Option<&CacheEntry>) -> AdmissionDecision {
        let cat = mutation.category.trim().to_lowercase();
        if QuoteCategory::parse(&cat).is_none() || mutation.key.trim().is_empty() {
            return AdmissionDecision::Reject;
        }
        // Reject closing/revoking a key that does not exist yet or revoking an `approval`
        // (approvals are superseded by newer approvals via `Set`, never closed into invisible state).
        if matches!(
            mutation.action,
            MutationAction::Resolve | MutationAction::Invalidate
        ) && (existing.is_none() || cat == QuoteCategory::Approval.as_str())
        {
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
        if existing.pinned {
            return InvalidationDecision::Keep;
        }
        let existing_tokens = significant_tokens(&format!("{} {}", existing.key, existing.value));
        if existing_tokens.is_empty() {
            return InvalidationDecision::Keep;
        }
        // Deterministic correction rule for `ValidityNotice` (revoked/expired exceptions/terms).
        if matches!(
            existing.category.as_str(),
            "exception" | "constraint" | "approval"
        ) && batch_events.iter().any(|event| {
            event.content.contains("[VALIDITY_NOTICE]")
                && event.content.contains("REVOKED/EXPIRED")
                && overlap_count(&existing_tokens, &significant_tokens(&event.content)) >= 2
        }) {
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
            if let Some(sec) = &src.secondary_content {
                combined_text.push_str(sec);
                combined_text.push(' ');
            }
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

fn significant_tokens(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the",
        "and",
        "for",
        "with",
        "that",
        "this",
        "from",
        "was",
        "were",
        "are",
        "not",
        "only",
        "one",
        "off",
        "exception",
        "validity",
        "notice",
        "revoked",
        "expired",
        "quote",
        "order",
        "orders",
        "future",
        "repeat",
        "reusable",
        "rationale",
    ];
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        let lower = raw.to_lowercase();
        if lower.len() < 3 || STOP.contains(&lower.as_str()) {
            continue;
        }
        if !out.contains(&lower) {
            out.push(lower);
        }
    }
    out
}

fn overlap_count(a: &[String], b: &[String]) -> usize {
    a.iter().filter(|tok| b.contains(tok)).count()
}

/// Zero-copy [`EventLog`] adapter over `quote_events` for one `stream_id`.
struct QuoteEventLog<'a> {
    conn: &'a Connection,
    stream_id: &'a str,
}

impl QuoteEventLog<'_> {
    fn to_record(row: QuoteEventRow) -> EventRecord {
        EventRecord {
            id: EventId::new(row.event_id),
            seq: row.seq,
            timestamp: row.day,
            role: row.actor,
            content: row.primary_text,
            secondary_content: row.details_text,
        }
    }
}

impl EventLog for QuoteEventLog<'_> {
    type Error = rusqlite::Error;

    fn event_count(&self) -> Result<u64, Self::Error> {
        count_quote_events(self.conn, self.stream_id)
    }

    fn read_range(&self, start_seq: u64, limit: usize) -> Result<Vec<EventRecord>, Self::Error> {
        Ok(
            read_quote_events_range(self.conn, self.stream_id, start_seq, limit)?
                .into_iter()
                .map(Self::to_record)
                .collect(),
        )
    }

    fn get_by_seq(&self, seq: u64) -> Result<Option<EventRecord>, Self::Error> {
        Ok(get_quote_event_by_seq(self.conn, self.stream_id, seq)?.map(Self::to_record))
    }

    fn get_by_id(&self, id: &EventId) -> Result<Option<EventRecord>, Self::Error> {
        Ok(get_quote_event_by_id(self.conn, self.stream_id, id.as_str())?.map(Self::to_record))
    }
}

/// Owned snapshot needed because `MemoryStore` write APIs borrow `&mut Connection` alongside `&EventLog`.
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

/// `memlayers`-backed quote history store.
pub struct MemlayersQuoteStore {
    conn: Connection,
    stream_id: String,
    memory: MemoryStore,
    policy: QuoteCachePolicy,
}

impl MemlayersQuoteStore {
    pub fn open_in_memory(stream_id: impl Into<String>) -> Result<Self, MemoryError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, stream_id)
    }

    pub fn open_wal(path: &Path, stream_id: impl Into<String>) -> Result<Self, MemoryError> {
        let conn = open_wal_connection(path)?;
        Self::from_connection(conn, stream_id)
    }

    pub fn from_connection(
        conn: Connection,
        stream_id: impl Into<String>,
    ) -> Result<Self, MemoryError> {
        let stream_id = stream_id.into();
        let namespace = format!("quote_{stream_id}");
        ensure_quote_events_table(&conn)?;
        let memory = MemoryStore::new(namespace).with_search_policy(
            SearchPolicy::default()
                .with_labels("Event", "Details")
                .with_max_hits(QUOTE_SEARCH_MAX_HITS)
                .with_max_excerpt_chars(QUOTE_SEARCH_MAX_EXCERPT_CHARS)
                .with_ordering(SearchOrdering::NewestFirst),
        );
        memory.ensure_schema(&conn)?;
        Ok(Self {
            conn,
            stream_id,
            memory,
            policy: QuoteCachePolicy,
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    pub fn memory_store(&self) -> &MemoryStore {
        &self.memory
    }

    fn log(&self) -> QuoteEventLog<'_> {
        QuoteEventLog {
            conn: &self.conn,
            stream_id: &self.stream_id,
        }
    }

    fn snapshot_log(&self) -> Result<SnapshotLog, MemoryError> {
        let log = self.log();
        let total = log.event_count()?;
        let events = log.read_range(0, usize::try_from(total).unwrap_or(usize::MAX))?;
        Ok(SnapshotLog { events })
    }

    pub fn append_event(&mut self, event: &QuoteEvent) -> Result<(u64, String), MemoryError> {
        let (seq, event_id) = append_quote_event(&self.conn, &self.stream_id, event)?;
        Ok((seq, event_id))
    }

    pub fn rebuild_search_index(&mut self) -> Result<usize, MemoryError> {
        let log = self.snapshot_log()?;
        self.memory.rebuild_index(&mut self.conn, &log)
    }

    pub fn pin_contract_rule(&mut self, rule: &AuthoritativeRule) -> Result<i64, MemoryError> {
        let log = self.snapshot_log()?;
        let mutation = CacheMutation::pinned_set(
            rule.category.clone(),
            rule.key.clone(),
            rule.text.clone(),
            rule.effective_day.clone(),
            "contract_rule",
        );
        self.memory
            .save_entry(&mut self.conn, &log, &self.policy, &mutation)
    }

    pub fn eligible_events(&self, limit: usize) -> Result<Vec<QuoteEventRow>, MemoryError> {
        let log = self.log();
        let records = self.memory.eligible_events_from(&self.conn, &log, 0)?;
        let mut out = Vec::with_capacity(records.len().min(limit));
        for rec in records.into_iter().take(limit) {
            if let Some(row) = get_quote_event_by_seq(&self.conn, &self.stream_id, rec.seq)? {
                out.push(row);
            }
        }
        Ok(out)
    }

    pub fn recent_eligible_events(&self, limit: usize) -> Result<Vec<QuoteEventRow>, MemoryError> {
        let mut all = self.eligible_events(usize::MAX / 4)?;
        if all.len() > limit {
            all.drain(0..(all.len() - limit));
        }
        Ok(all)
    }

    pub fn search(&self, query: &str) -> Result<Vec<QuoteSearchHit>, MemoryError> {
        let log = self.log();
        let hits = self.memory.search(
            &self.conn,
            &log,
            &SearchQuery {
                query: query.to_owned(),
                from_timestamp: None,
                to_timestamp: None,
                role: None,
                field_filter: FieldFilter::Any,
                limit: Some(QUOTE_SEARCH_MAX_HITS),
            },
        )?;
        Ok(hits
            .into_iter()
            .map(|h| QuoteSearchHit {
                event_id: h.event_id.as_str().to_owned(),
                seq: h.seq,
                day: h.timestamp,
                actor: h.role,
                excerpt: h.excerpt,
            })
            .collect())
    }

    pub fn state(&self) -> Result<memlayers::LayerState, MemoryError> {
        self.memory.state(&self.conn)
    }

    pub fn apply_l0_batch(
        &mut self,
        mutations: &[CacheMutation],
        projected_through_seq: u64,
    ) -> Result<RefreshOutcome, MemoryError> {
        let log = self.snapshot_log()?;
        self.memory.apply_batch(
            &mut self.conn,
            &log,
            &self.policy,
            mutations,
            projected_through_seq,
        )
    }

    pub fn apply_l0_batch_at_revision(
        &mut self,
        expected_revision: i64,
        mutations: &[CacheMutation],
        projected_through_seq: u64,
    ) -> Result<RefreshOutcome, MemoryError> {
        let log = self.snapshot_log()?;
        self.memory.apply_batch_at_revision(
            &mut self.conn,
            &log,
            &self.policy,
            mutations,
            projected_through_seq,
            expected_revision,
        )
    }

    pub fn rebuild_l0_at_revision(
        &mut self,
        expected_revision: i64,
        mutations: &[CacheMutation],
        projected_through_seq: u64,
    ) -> Result<Vec<CacheEntry>, MemoryError> {
        let log = self.snapshot_log()?;
        self.memory.rebuild_at_revision(
            &mut self.conn,
            &log,
            &self.policy,
            mutations,
            projected_through_seq,
            expected_revision,
        )
    }

    pub fn verify_l0_sources(&mut self) -> Result<Vec<CacheEntry>, MemoryError> {
        let log = self.snapshot_log()?;
        self.memory
            .verify_sources(&mut self.conn, &log, &self.policy)
    }

    pub fn record_refresh_failure(&mut self, reason: &str) -> Result<RefreshOutcome, MemoryError> {
        self.memory.record_refresh_failure(&mut self.conn, reason)
    }

    pub fn snapshot(&self) -> Result<ViewSnapshot, MemoryError> {
        let log = self.log();
        self.memory.snapshot(&self.conn, &log)
    }

    pub fn render_prompt_view(
        &self,
        exclude_source_ids: &[EventId],
    ) -> Result<String, MemoryError> {
        let snap = self.snapshot()?;
        let renderer = MarkdownViewRenderer::new()
            .with_compact(true)
            .with_headings(
                "## Quote Memory (L0)",
                "## Quote Memory (STALE: verify via search_quote_history or note uncertainty)",
            )
            .with_empty_stale_note(
                "- [stale] Cache lagged/failed; verify via search_quote_history.",
            )
            .with_unverified_note(
                "Source unsupported; verify via search_quote_history or say unverified.",
            );
        Ok(renderer.render_excluding_sources(&snap, exclude_source_ids))
    }

    pub fn begin_search_index_rebuild(&self) -> Result<PreparedIndexRebuild, MemoryError> {
        let log = self.log();
        self.memory.begin_index_rebuild(&self.conn, &log)
    }

    pub fn commit_search_index_rebuild(
        &mut self,
        prepared: &PreparedIndexRebuild,
    ) -> Result<usize, MemoryError> {
        self.memory.commit_index_rebuild(&mut self.conn, prepared)
    }

    pub fn clear_before(&mut self, seq: u64) -> Result<SuppressionReport, MemoryError> {
        self.memory.clear_before(&mut self.conn, seq)
    }

    pub fn forget_events(
        &mut self,
        seqs: &[u64],
        transient_terms: &[&str],
    ) -> Result<SuppressionReport, MemoryError> {
        let needles: Vec<String> = transient_terms
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let log = self.snapshot_log()?;
        self.memory.forget_matching(
            &mut self.conn,
            &log,
            seqs,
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
}
