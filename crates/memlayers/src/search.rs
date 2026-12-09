//! L1 — Bounded full-text search over eligible L2 events (SQLite FTS5 backend).
//!
//! Uses a **contentless** FTS5 index (`content=''`, `tokenize='porter unicode61'`) so host
//! transcripts are never duplicated inside SQLite. Every matched rowid is checked against
//! suppression eligibility and hydrated verbatim from the host's [`crate::EventLog`].

use serde::{Deserialize, Serialize};

/// Default maximum hits returned by a single bounded L1 search.
pub const DEFAULT_MAX_SEARCH_HITS: usize = 3;
/// Default maximum characters per returned excerpt.
pub const DEFAULT_MAX_EXCERPT_CHARS: usize = 280;
/// Maximum keywords extracted from an untrusted search query.
const MAX_QUERY_TERMS: usize = 8;

/// Which text fields of an event a search should consider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldFilter {
    /// Match either primary or secondary content; prefer primary text when both match.
    #[default]
    Any,
    /// Match only `EventRecord::content`.
    PrimaryOnly,
    /// Match only `EventRecord::secondary_content`.
    SecondaryOnly,
}

/// Ordering applied to the selected top-K BM25 matches before returning hits to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchOrdering {
    /// Keep BM25 relevance order (`bm25(...) ASC, seq DESC`).
    Relevance,
    /// Select the top-K hits by BM25 relevance, then present them newest-first so recent
    /// corrections appear before older superseded statements.
    #[default]
    NewestFirst,
}

/// Host-configurable bounds, BM25 weights, and excerpt formatting policy for L1 search.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchPolicy {
    pub max_hits: usize,
    pub max_excerpt_chars: usize,
    pub primary_weight: f64,
    pub secondary_weight: f64,
    pub ordering: SearchOrdering,
    pub primary_label: String,
    pub secondary_label: String,
}

impl Default for SearchPolicy {
    fn default() -> Self {
        Self {
            max_hits: DEFAULT_MAX_SEARCH_HITS,
            max_excerpt_chars: DEFAULT_MAX_EXCERPT_CHARS,
            primary_weight: 2.0,
            secondary_weight: 0.5,
            ordering: SearchOrdering::NewestFirst,
            primary_label: "Primary".to_owned(),
            secondary_label: "Reply".to_owned(),
        }
    }
}

impl SearchPolicy {
    /// Builder helper to configure custom primary/secondary excerpt labels (e.g. `"User"` /
    /// `"Assistant"`, or `"Author"` / `"Discussion"`).
    pub fn with_labels(
        mut self,
        primary_label: impl Into<String>,
        secondary_label: impl Into<String>,
    ) -> Self {
        self.primary_label = primary_label.into();
        self.secondary_label = secondary_label.into();
        self
    }

    /// Builder helper to set maximum returned hits per query.
    pub fn with_max_hits(mut self, max_hits: usize) -> Self {
        self.max_hits = max_hits.max(1);
        self
    }

    /// Builder helper to set maximum characters per returned excerpt.
    pub fn with_max_excerpt_chars(mut self, max_excerpt_chars: usize) -> Self {
        self.max_excerpt_chars = max_excerpt_chars.max(32);
        self
    }

    /// Builder helper to choose hit presentation ordering.
    pub fn with_ordering(mut self, ordering: SearchOrdering) -> Self {
        self.ordering = ordering;
        self
    }

    /// Builder helper to tune BM25 column weights `(primary, secondary)`.
    pub fn with_bm25_weights(mut self, primary_weight: f64, secondary_weight: f64) -> Self {
        self.primary_weight = primary_weight;
        self.secondary_weight = secondary_weight;
        self
    }
}

/// Bounded read-only search query validated in Rust before touching SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SearchQuery {
    pub query: String,
    pub from_timestamp: Option<String>,
    pub to_timestamp: Option<String>,
    pub role: Option<String>,
    pub field_filter: FieldFilter,
    /// Optional per-query hit cap, always clamped to `1..=policy.max_hits`.
    pub limit: Option<usize>,
}

/// Which field triggered a returned search hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchedField {
    Primary,
    Secondary,
}

/// One bounded search hit hydrated verbatim from L2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub event_id: crate::EventId,
    pub seq: u64,
    pub timestamp: String,
    pub role: String,
    pub matched_field: MatchedField,
    pub excerpt: String,
}

/// Extract clean lowercase alphanumeric search terms from untrusted user/model input.
pub(crate) fn extract_search_terms(raw_query: &str) -> Vec<String> {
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

/// Build a safe FTS5 MATCH expression where every token is quoted to neutralize syntax injection.
pub(crate) fn build_fts_query(terms: &[String], filter: FieldFilter, combinator: &str) -> String {
    let prefix = match filter {
        FieldFilter::Any => "",
        FieldFilter::PrimaryOnly => "primary_text:",
        FieldFilter::SecondaryOnly => "secondary_text:",
    };
    terms
        .iter()
        .map(|term| format!("{prefix}\"{term}\""))
        .collect::<Vec<_>>()
        .join(combinator)
}

/// Truncate a UTF-8 string cleanly to at most `max_chars` Unicode scalar values (including `…`).
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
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

/// Format a paired `<primary_label>: <primary> | <secondary_label>: <secondary>` excerpt so a
/// secondary match never loses the primary prompt/context that produced it.
pub(crate) fn format_paired_excerpt(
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
