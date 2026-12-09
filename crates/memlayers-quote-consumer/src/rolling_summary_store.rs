//! Standalone `rolling_summary + bounded_search` baseline store (zero `memlayers` imports).
//!
//! Represents what a team would actually ship without adopting `memlayers`:
//! - Uses the exact same `quote_events` SQLite table.
//! - Maintains a stream-scoped rolling prose summary (`quote_rolling_summary`).
//! - Provides an **equivalent** stream-scoped contentless SQLite FTS5 bounded search backend
//!   with the exact same tokenizer (`porter unicode61`), term extraction, AND→OR fallback,
//!   BM25 top-K + newest-first ordering, `QUOTE_SEARCH_MAX_HITS = 3`, and
//!   `QUOTE_SEARCH_MAX_EXCERPT_CHARS = 260`.
//! - Enforces stream-scoped Clear/Forget suppression (`quote_summary_suppressed`) and
//!   optimistic revision fencing across reads, search, summary updates, and index rebuilds.

use crate::events::{
    append_quote_event, ensure_quote_events_table, get_quote_event_by_seq, open_wal_connection,
    read_quote_events_range, AuthoritativeRule, QuoteEvent, QuoteEventRow, QuoteSearchHit,
    QUOTE_SEARCH_MAX_EXCERPT_CHARS, QUOTE_SEARCH_MAX_HITS,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::HashSet;
use std::fmt;
use std::path::Path;

const MAX_QUERY_TERMS: usize = 8;

const SUMMARY_STORE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS quote_summary_state (
    stream_id TEXT PRIMARY KEY,
    clear_before_seq INTEGER NOT NULL DEFAULT 0 CHECK(clear_before_seq >= 0),
    view_revision INTEGER NOT NULL DEFAULT 0 CHECK(view_revision >= 0),
    summary_text TEXT NOT NULL DEFAULT '',
    events_covered INTEGER NOT NULL DEFAULT 0 CHECK(events_covered >= 0)
);

CREATE TABLE IF NOT EXISTS quote_summary_suppressed (
    stream_id TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK(seq >= 0),
    PRIMARY KEY (stream_id, seq)
);

CREATE TABLE IF NOT EXISTS quote_summary_rules (
    stream_id TEXT NOT NULL,
    rule_key TEXT NOT NULL,
    category TEXT NOT NULL,
    effective_day TEXT NOT NULL,
    rule_text TEXT NOT NULL,
    PRIMARY KEY (stream_id, rule_key)
);
";

/// Errors returned by [`RollingSummaryQuoteStore`].
#[derive(Debug)]
pub enum SummaryStoreError {
    Database(rusqlite::Error),
    StaleRevision { expected: i64, actual: i64 },
}

impl fmt::Display for SummaryStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(err) => write!(f, "summary store sqlite error: {err}"),
            Self::StaleRevision { expected, actual } => write!(
                f,
                "stale summary store revision: expected {expected}, actual {actual}"
            ),
        }
    }
}

impl std::error::Error for SummaryStoreError {}

impl From<rusqlite::Error> for SummaryStoreError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Database(value)
    }
}

/// Snapshot of eligible quote events captured before publishing an async FTS5 index rebuild.
#[derive(Debug, Clone)]
pub struct PreparedSummaryIndexRebuild {
    pub stream_id: String,
    pub base_revision: i64,
    pub rows: Vec<QuoteEventRow>,
}

/// Standalone rolling summary + equivalent bounded FTS5 search store (no `memlayers` dependency).
pub struct RollingSummaryQuoteStore {
    conn: Connection,
    stream_id: String,
}

impl RollingSummaryQuoteStore {
    pub fn open_in_memory(stream_id: impl Into<String>) -> Result<Self, SummaryStoreError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, stream_id)
    }

    pub fn open_wal(path: &Path, stream_id: impl Into<String>) -> Result<Self, SummaryStoreError> {
        let conn = open_wal_connection(path)?;
        Self::from_connection(conn, stream_id)
    }

    pub fn from_connection(
        conn: Connection,
        stream_id: impl Into<String>,
    ) -> Result<Self, SummaryStoreError> {
        let stream_id = stream_id.into();
        ensure_quote_events_table(&conn)?;
        conn.execute_batch(SUMMARY_STORE_SCHEMA_SQL)?;
        let fts = fts_table_name(&stream_id);
        conn.execute_batch(&format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {fts} USING fts5(\
                primary_text, details_text, content='', tokenize='porter unicode61'\
             );"
        ))?;
        conn.execute(
            "INSERT OR IGNORE INTO quote_summary_state \
             (stream_id, clear_before_seq, view_revision, summary_text, events_covered) \
             VALUES (?1, 0, 0, '', 0)",
            [&stream_id],
        )?;
        Ok(Self { conn, stream_id })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    fn fts_table(&self) -> String {
        fts_table_name(&self.stream_id)
    }

    pub fn view_revision(&self) -> Result<i64, SummaryStoreError> {
        Ok(self.conn.query_row(
            "SELECT view_revision FROM quote_summary_state WHERE stream_id = ?1",
            [&self.stream_id],
            |row| row.get(0),
        )?)
    }

    pub fn append_event(&self, event: &QuoteEvent) -> Result<(u64, String), SummaryStoreError> {
        let (seq, event_id) = append_quote_event(&self.conn, &self.stream_id, event)?;
        if let Some(row) = get_quote_event_by_seq(&self.conn, &self.stream_id, seq)? {
            let fts = self.fts_table();
            let details = row.details_text.as_deref().unwrap_or("");
            self.conn.execute(
                &format!(
                    "INSERT INTO {fts} (rowid, primary_text, details_text) VALUES (?1, ?2, ?3)"
                ),
                params![row.seq as i64, row.primary_text, details],
            )?;
        }
        Ok((seq, event_id))
    }

    pub fn pin_contract_rule(&self, rule: &AuthoritativeRule) -> Result<(), SummaryStoreError> {
        self.conn.execute(
            "INSERT INTO quote_summary_rules (stream_id, rule_key, category, effective_day, rule_text) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(stream_id, rule_key) DO UPDATE SET \
                category = excluded.category, \
                effective_day = excluded.effective_day, \
                rule_text = excluded.rule_text",
            params![
                self.stream_id,
                rule.key,
                rule.category,
                rule.effective_day,
                rule.text
            ],
        )?;
        Ok(())
    }

    pub fn contract_rules(&self) -> Result<Vec<AuthoritativeRule>, SummaryStoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT rule_key, category, effective_day, rule_text \
             FROM quote_summary_rules WHERE stream_id = ?1 ORDER BY rule_key",
        )?;
        let rows = stmt.query_map([&self.stream_id], |row| {
            Ok(AuthoritativeRule {
                key: row.get(0)?,
                category: row.get(1)?,
                effective_day: row.get(2)?,
                text: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn summary_text(&self) -> Result<String, SummaryStoreError> {
        Ok(self.conn.query_row(
            "SELECT summary_text FROM quote_summary_state WHERE stream_id = ?1",
            [&self.stream_id],
            |row| row.get(0),
        )?)
    }

    /// Read the actual persisted `quote_summary_state.summary_text` and
    /// `quote_summary_rules.rule_text` rows directly from SQLite for this stream
    /// (used for post-reopen privacy verification).
    pub fn persisted_summary_and_rules_raw(&self) -> Result<String, SummaryStoreError> {
        let summary: String = self.conn.query_row(
            "SELECT summary_text FROM quote_summary_state WHERE stream_id = ?1",
            [&self.stream_id],
            |row| row.get(0),
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT rule_key, rule_text FROM quote_summary_rules \
             WHERE stream_id = ?1 ORDER BY rule_key",
        )?;
        let rows = stmt.query_map([&self.stream_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = String::new();
        if !summary.is_empty() {
            out.push_str(&summary);
        }
        for row in rows {
            let (key, text) = row?;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&key);
            out.push_str(": ");
            out.push_str(&text);
        }
        Ok(out)
    }

    pub fn save_summary_at_revision(
        &mut self,
        expected_revision: i64,
        summary_text: &str,
        events_covered: u64,
    ) -> Result<i64, SummaryStoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let actual: i64 = tx.query_row(
            "SELECT view_revision FROM quote_summary_state WHERE stream_id = ?1",
            [&self.stream_id],
            |row| row.get(0),
        )?;
        if actual != expected_revision {
            return Err(SummaryStoreError::StaleRevision {
                expected: expected_revision,
                actual,
            });
        }
        let next_rev = actual + 1;
        tx.execute(
            "UPDATE quote_summary_state \
             SET summary_text = ?2, events_covered = ?3, view_revision = ?4 \
             WHERE stream_id = ?1",
            params![
                self.stream_id,
                summary_text,
                events_covered as i64,
                next_rev
            ],
        )?;
        tx.commit()?;
        Ok(next_rev)
    }

    pub fn render_prompt_view(&self) -> Result<String, SummaryStoreError> {
        let rules = self.contract_rules()?;
        let summary = self.summary_text()?;
        let mut out = String::from("# Quote Memory (Rolling Summary)\n");
        if !rules.is_empty() {
            out.push_str("## Authoritative Contract Rules\n");
            for r in &rules {
                out.push_str(&format!(
                    "- [{} {}] {} (locked contract_rule)\n",
                    r.key, r.effective_day, r.text
                ));
            }
        }
        if !summary.trim().is_empty() {
            out.push_str("## Rolling Summary\n");
            out.push_str(summary.trim());
            out.push('\n');
        }
        Ok(out)
    }

    fn suppression_state(&self) -> Result<(u64, HashSet<u64>), SummaryStoreError> {
        let clear_before: i64 = self.conn.query_row(
            "SELECT clear_before_seq FROM quote_summary_state WHERE stream_id = ?1",
            [&self.stream_id],
            |row| row.get(0),
        )?;
        let mut stmt = self
            .conn
            .prepare("SELECT seq FROM quote_summary_suppressed WHERE stream_id = ?1")?;
        let mut suppressed = HashSet::new();
        for seq in stmt.query_map([&self.stream_id], |row| row.get::<_, i64>(0))? {
            if let Ok(s) = u64::try_from(seq?) {
                suppressed.insert(s);
            }
        }
        Ok((u64::try_from(clear_before).unwrap_or(0), suppressed))
    }

    pub fn eligible_events(&self, limit: usize) -> Result<Vec<QuoteEventRow>, SummaryStoreError> {
        let (clear_before, suppressed) = self.suppression_state()?;
        let rows =
            read_quote_events_range(&self.conn, &self.stream_id, clear_before, usize::MAX / 4)?;
        Ok(rows
            .into_iter()
            .filter(|r| !suppressed.contains(&r.seq))
            .take(limit)
            .collect())
    }

    pub fn recent_eligible_events(
        &self,
        limit: usize,
    ) -> Result<Vec<QuoteEventRow>, SummaryStoreError> {
        let mut all = self.eligible_events(usize::MAX / 4)?;
        if all.len() > limit {
            all.drain(0..(all.len() - limit));
        }
        Ok(all)
    }

    /// Equivalent bounded FTS5 search matching `memlayers` SearchPolicy parameters exactly.
    pub fn search(&self, query: &str) -> Result<Vec<QuoteSearchHit>, SummaryStoreError> {
        let terms = extract_search_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let (clear_before, suppressed) = self.suppression_state()?;
        let fts = self.fts_table();
        let mut matched_seqs = Vec::new();
        for seq in query_fts(&self.conn, &fts, &build_fts_query(&terms, " AND "))? {
            if seq < clear_before || suppressed.contains(&seq) || matched_seqs.contains(&seq) {
                continue;
            }
            matched_seqs.push(seq);
            if matched_seqs.len() >= QUOTE_SEARCH_MAX_HITS {
                break;
            }
        }
        if matched_seqs.len() < QUOTE_SEARCH_MAX_HITS && terms.len() > 1 {
            for seq in query_fts(&self.conn, &fts, &build_fts_query(&terms, " OR "))? {
                if seq < clear_before || suppressed.contains(&seq) || matched_seqs.contains(&seq) {
                    continue;
                }
                matched_seqs.push(seq);
                if matched_seqs.len() >= QUOTE_SEARCH_MAX_HITS {
                    break;
                }
            }
        }
        let mut selected = Vec::new();
        for seq in matched_seqs {
            if let Some(row) = get_quote_event_by_seq(&self.conn, &self.stream_id, seq)? {
                selected.push(row);
            }
        }
        // Match `SearchOrdering::NewestFirst` over top-K BM25 matches.
        selected.sort_by(|a, b| b.day.cmp(&a.day).then_with(|| b.seq.cmp(&a.seq)));
        Ok(selected
            .into_iter()
            .map(|row| {
                let excerpt = match row.details_text.as_deref() {
                    Some(details) if !details.trim().is_empty() => format_paired_excerpt(
                        "Event",
                        "Details",
                        &row.primary_text,
                        details,
                        QUOTE_SEARCH_MAX_EXCERPT_CHARS,
                    ),
                    _ => truncate_chars(row.primary_text.trim(), QUOTE_SEARCH_MAX_EXCERPT_CHARS),
                };
                QuoteSearchHit {
                    event_id: row.event_id,
                    seq: row.seq,
                    day: row.day,
                    actor: row.actor,
                    excerpt,
                }
            })
            .collect())
    }

    pub fn begin_search_index_rebuild(
        &self,
    ) -> Result<PreparedSummaryIndexRebuild, SummaryStoreError> {
        let base_revision = self.view_revision()?;
        let rows = self.eligible_events(usize::MAX / 4)?;
        Ok(PreparedSummaryIndexRebuild {
            stream_id: self.stream_id.clone(),
            base_revision,
            rows,
        })
    }

    pub fn commit_search_index_rebuild(
        &mut self,
        prepared: &PreparedSummaryIndexRebuild,
    ) -> Result<usize, SummaryStoreError> {
        let fts = self.fts_table();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let actual: i64 = tx.query_row(
            "SELECT view_revision FROM quote_summary_state WHERE stream_id = ?1",
            [&self.stream_id],
            |row| row.get(0),
        )?;
        if actual != prepared.base_revision {
            return Err(SummaryStoreError::StaleRevision {
                expected: prepared.base_revision,
                actual,
            });
        }
        tx.execute(
            &format!("INSERT INTO {fts}({fts}) VALUES('delete-all')"),
            [],
        )?;
        for row in &prepared.rows {
            let details = row.details_text.as_deref().unwrap_or("");
            tx.execute(
                &format!(
                    "INSERT INTO {fts} (rowid, primary_text, details_text) VALUES (?1, ?2, ?3)"
                ),
                params![row.seq as i64, row.primary_text, details],
            )?;
        }
        tx.commit()?;
        Ok(prepared.rows.len())
    }

    pub fn forget_events(&mut self, seqs: &[u64]) -> Result<usize, SummaryStoreError> {
        self.conn.pragma_update(None, "secure_delete", "ON")?;
        let fts = self.fts_table();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut added = 0usize;
        for &seq in seqs {
            added += tx.execute(
                "INSERT OR IGNORE INTO quote_summary_suppressed (stream_id, seq) VALUES (?1, ?2)",
                params![self.stream_id, seq as i64],
            )?;
        }
        // Reset rolling summary so forgotten content cannot linger, and bump revision.
        tx.execute(
            "UPDATE quote_summary_state \
             SET summary_text = '', events_covered = 0, view_revision = view_revision + 1 \
             WHERE stream_id = ?1",
            [&self.stream_id],
        )?;
        let clear_before: i64 = tx.query_row(
            "SELECT clear_before_seq FROM quote_summary_state WHERE stream_id = ?1",
            [&self.stream_id],
            |row| row.get(0),
        )?;
        let mut suppressed = HashSet::new();
        {
            let mut stmt =
                tx.prepare("SELECT seq FROM quote_summary_suppressed WHERE stream_id = ?1")?;
            for seq in stmt.query_map([&self.stream_id], |row| row.get::<_, i64>(0))? {
                if let Ok(s) = u64::try_from(seq?) {
                    suppressed.insert(s);
                }
            }
        }
        let rows = read_quote_events_range(
            &tx,
            &self.stream_id,
            u64::try_from(clear_before).unwrap_or(0),
            usize::MAX / 4,
        )?;
        tx.execute(
            &format!("INSERT INTO {fts}({fts}) VALUES('delete-all')"),
            [],
        )?;
        for row in rows {
            if suppressed.contains(&row.seq) {
                continue;
            }
            let details = row.details_text.as_deref().unwrap_or("");
            tx.execute(
                &format!(
                    "INSERT INTO {fts} (rowid, primary_text, details_text) VALUES (?1, ?2, ?3)"
                ),
                params![row.seq as i64, row.primary_text, details],
            )?;
        }
        tx.commit()?;
        Ok(added)
    }
}

fn fts_table_name(stream_id: &str) -> String {
    let clean: String = stream_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let base = if clean.is_empty() {
        "default".to_owned()
    } else {
        clean
    };
    format!("quote_summary_fts_{base}")
}

fn extract_search_terms(raw_query: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "but", "by", "did", "do", "does", "for", "from",
        "had", "has", "have", "how", "i", "in", "is", "it", "me", "my", "of", "on", "or", "our",
        "so", "that", "the", "their", "this", "to", "was", "we", "were", "what", "when", "where",
        "which", "who", "why", "with", "you", "your",
    ];
    let mut terms = Vec::new();
    for token in raw_query.split(|c: char| !c.is_alphanumeric()) {
        let lower = token.to_lowercase();
        let has_digit = lower.chars().any(|c| c.is_ascii_digit());
        if lower.is_empty() || (!has_digit && lower.len() < 2) || STOP.contains(&lower.as_str()) {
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

fn build_fts_query(terms: &[String], combinator: &str) -> String {
    terms
        .iter()
        .map(|term| format!("\"{term}\""))
        .collect::<Vec<_>>()
        .join(combinator)
}

fn query_fts(
    conn: &Connection,
    fts_table: &str,
    match_expr: &str,
) -> Result<Vec<u64>, SummaryStoreError> {
    let sql = format!(
        "SELECT rowid FROM {fts_table} \
         WHERE {fts_table} MATCH ?1 \
         ORDER BY bm25({fts_table}, 2.0, 0.5) ASC, rowid DESC \
         LIMIT 24"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([match_expr], |row| row.get::<_, i64>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(seq) = u64::try_from(row?) {
            out.push(seq);
        }
    }
    Ok(out)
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

fn format_paired_excerpt(
    primary_label: &str,
    secondary_label: &str,
    primary_text: &str,
    secondary_text: &str,
    max_chars: usize,
) -> String {
    let primary_prefix = format!("{primary_label}: ");
    let secondary_prefix = format!(" | {secondary_label}: ");
    let primary = primary_text.trim();
    let secondary = secondary_text.trim();
    let overhead = primary_prefix.chars().count() + secondary_prefix.chars().count();
    if max_chars <= overhead {
        return truncate_chars(
            &format!("{primary_prefix}{primary}{secondary_prefix}{secondary}"),
            max_chars,
        );
    }
    let available = max_chars - overhead;
    let primary_len = primary.chars().count();
    let secondary_len = secondary.chars().count();
    let (primary_budget, secondary_budget) = if primary_len + secondary_len <= available {
        (primary_len, secondary_len)
    } else {
        let half = available / 2;
        if primary_len <= half {
            (primary_len, available - primary_len)
        } else if secondary_len <= available - half {
            (available - secondary_len, secondary_len)
        } else {
            (half, available - half)
        }
    };
    format!(
        "{primary_prefix}{}{secondary_prefix}{}",
        truncate_chars(primary, primary_budget),
        truncate_chars(secondary, secondary_budget),
    )
}

#[allow(dead_code)]
fn _keep_optional_extension_used() {
    let _ = Option::<i64>::None
        .ok_or(rusqlite::Error::QueryReturnedNoRows)
        .optional();
}
