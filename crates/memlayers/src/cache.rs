//! L0 — Flexible, source-linked materialized views with host-controlled admission, conflict
//! resolution, invalidation, source grounding, and explicit staleness.
//!
//! Host applications control *what* lands in L0 and *how* entries are updated or invalidated by
//! configuring [`DefaultCachePolicy`] or implementing [`CachePolicy`]. The framework owns atomic
//! SQLite persistence, suppression enforcement, cursor management, fail-closed refresh tracking,
//! and explicit staleness reporting.

use crate::{EventId, EventRecord};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Default character cap when rendering a materialized L0 view into a prompt.
pub const DEFAULT_MAX_VIEW_CHARS: usize = 1_500;

/// Domain-neutral precedence level for a cache entry.
///
/// Hosts can use [`Authority::DERIVED`] and [`Authority::PINNED`] or define any custom ordering
/// (for example: inferred `10`, reviewed `50`, human-edited/locked ADR `100`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Authority(pub u8);

impl Authority {
    /// Default authority for model- or rule-derived entries.
    pub const DERIVED: Self = Self(10);
    /// Default authority for host-pinned or human-authored entries.
    pub const PINNED: Self = Self(100);
}

impl Default for Authority {
    fn default() -> Self {
        Self::DERIVED
    }
}

/// Lifecycle state of an L0 materialized entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    /// Currently valid and rendered into the hot view.
    Active,
    /// Explicitly resolved (e.g. completed constraint or closed issue); retained for lineage,
    /// omitted from active prompt views.
    Resolved,
    /// Invalidated by a host invalidation rule or expired; omitted from active prompt views.
    Invalidated,
    /// Derived entry whose cited source events did not pass grounding verification; claim text
    /// is withheld from active views and replaced with a verification notice.
    Unverified,
}

impl EntryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Resolved => "resolved",
            Self::Invalidated => "invalidated",
            Self::Unverified => "unverified",
        }
    }

    pub(crate) fn from_str(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "resolved" => Some(Self::Resolved),
            "invalidated" => Some(Self::Invalidated),
            "unverified" => Some(Self::Unverified),
            _ => None,
        }
    }
}

/// One persisted, source-linked entry in an L0 materialized view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub category: String,
    pub key: String,
    pub value: String,
    pub effective_at: String,
    pub status: EntryStatus,
    pub authority: Authority,
    /// When `true`, this entry survives full L0 rebuilds unless explicitly suppressed or removed.
    pub pinned: bool,
    /// Short host-defined provenance tag (e.g. `"derived"`, `"human edit"`, `"ADR-pinned"`).
    pub provenance_label: String,
    /// Stable L2 event IDs supporting this entry.
    pub source_ids: Vec<EventId>,
    /// Earlier L2 event IDs superseded or resolved by this entry.
    pub supersedes: Vec<EventId>,
    pub revision: i64,
    /// Optional host-owned metadata payload (opaque string or JSON).
    pub metadata: Option<String>,
}

/// Requested state transition for one L0 cache entry.
///
/// **Model-facing prompt guidance:** When exposing L0 mutations in an LLM JSON schema, prefer the
/// unambiguous verbs **`"upsert"`** (mapped to [`MutationAction::Set`]) and **`"revoke"`**
/// (mapped to [`MutationAction::Resolve`] or [`MutationAction::Invalidate`]). Smaller local models
/// frequently misread the English word `"resolve"` as *"settled / approved"* and accidentally emit
/// it for brand-new active facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationAction {
    /// Insert or replace the entry as `Active` (recommended model-facing verb: `"upsert"`).
    Set,
    /// Mark an existing entry `Resolved` while preserving supersession lineage (recommended
    /// model-facing verb: `"revoke"`).
    Resolve,
    /// Mark an existing entry `Invalidated` while preserving lineage (recommended model-facing
    /// verb: `"revoke"`).
    Invalidate,
    /// Delete the entry from L0 entirely.
    Remove,
}

/// One host-proposed mutation into an L0 materialized view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMutation {
    pub category: String,
    pub key: String,
    pub action: MutationAction,
    pub value: String,
    pub effective_at: String,
    pub authority: Authority,
    pub pinned: bool,
    pub provenance_label: String,
    /// Sequence numbers in L2 supporting this mutation (enforced against suppression in code).
    pub source_seqs: Vec<u64>,
    pub metadata: Option<String>,
}

impl CacheMutation {
    /// Convenience constructor for a derived `Set` mutation linked to a single L2 sequence.
    pub fn derived_set(
        category: impl Into<String>,
        key: impl Into<String>,
        value: impl Into<String>,
        effective_at: impl Into<String>,
        source_seq: u64,
    ) -> Self {
        Self {
            category: category.into(),
            key: key.into(),
            action: MutationAction::Set,
            value: value.into(),
            effective_at: effective_at.into(),
            authority: Authority::DERIVED,
            pinned: false,
            provenance_label: "derived".to_owned(),
            source_seqs: vec![source_seq],
            metadata: None,
        }
    }

    /// Convenience constructor for a derived `Resolve` mutation linked to a single L2 sequence.
    pub fn derived_resolve(
        category: impl Into<String>,
        key: impl Into<String>,
        value: impl Into<String>,
        effective_at: impl Into<String>,
        source_seq: u64,
    ) -> Self {
        Self {
            category: category.into(),
            key: key.into(),
            action: MutationAction::Resolve,
            value: value.into(),
            effective_at: effective_at.into(),
            authority: Authority::DERIVED,
            pinned: false,
            provenance_label: "derived".to_owned(),
            source_seqs: vec![source_seq],
            metadata: None,
        }
    }

    /// Convenience constructor for a pinned / higher-authority `Set` mutation (survives rebuilds).
    pub fn pinned_set(
        category: impl Into<String>,
        key: impl Into<String>,
        value: impl Into<String>,
        effective_at: impl Into<String>,
        provenance_label: impl Into<String>,
    ) -> Self {
        Self {
            category: category.into(),
            key: key.into(),
            action: MutationAction::Set,
            value: value.into(),
            effective_at: effective_at.into(),
            authority: Authority::PINNED,
            pinned: true,
            provenance_label: provenance_label.into(),
            source_seqs: Vec::new(),
            metadata: None,
        }
    }

    /// Attach optional opaque host metadata (for example an explicit regrant tag).
    pub fn with_metadata(mut self, metadata: impl Into<String>) -> Self {
        self.metadata = Some(metadata.into());
        self
    }

    /// Override mutation authority level.
    pub fn with_authority(mut self, authority: Authority) -> Self {
        self.authority = authority;
        self
    }
}

/// Explicit freshness metadata attached to every [`ViewSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheFreshness {
    pub projected_through: u64,
    pub latest_event_count: u64,
    pub unread_eligible_count: usize,
    pub consecutive_failures: u32,
    pub last_failure_reason: Option<String>,
    /// True whenever `consecutive_failures > 0` or `unread_eligible_count > 0`.
    pub is_stale: bool,
}

/// Full typed snapshot of an L0 materialized view, including explicit freshness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewSnapshot {
    pub namespace: String,
    pub entries: Vec<CacheEntry>,
    pub freshness: CacheFreshness,
    pub revision: i64,
}

impl ViewSnapshot {
    /// Return only currently `Active` entries with non-empty values.
    pub fn active_entries(&self) -> Vec<&CacheEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.status == EntryStatus::Active && !entry.value.trim().is_empty())
            .collect()
    }

    /// Return entries marked `Unverified` by source verification.
    pub fn unverified_entries(&self) -> Vec<&CacheEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.status == EntryStatus::Unverified)
            .collect()
    }
}

/// Outcome of an incremental L0 refresh batch or recorded failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefreshOutcome {
    Applied {
        projected_through: u64,
        view_revision: i64,
        active_entries: usize,
        unverified_entries: usize,
        rejected_mutations: usize,
        invalidated_entries: usize,
    },
    Failed {
        projected_through: u64,
        consecutive_failures: u32,
        reason: String,
    },
}

/// Decision returned by [`CachePolicy::admit`] controlling what enters L0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionDecision {
    /// Accept the mutation as provided.
    Accept,
    /// Accept after normalizing/rewriting fields (e.g. canonicalizing keys or trimming values).
    AcceptNormalized(CacheMutation),
    /// Reject this mutation without failing the batch.
    Reject,
}

/// Decision returned by [`CachePolicy::resolve_conflict`] when an entry already exists for a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictResolution {
    /// Preserve the existing entry unchanged (e.g. higher-authority entry outranks derived update).
    KeepExisting,
    /// Replace the existing entry with the incoming value and record superseded source IDs.
    Supersede,
    /// Mark the entry `Resolved` and record superseded source IDs.
    Resolve,
    /// Mark the entry `Invalidated` and record superseded source IDs.
    Invalidate,
    /// Remove the entry completely.
    Remove,
}

/// Decision returned by [`CachePolicy::evaluate_invalidation`] when scanning active entries
/// against newly processed events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidationDecision {
    Keep,
    Invalidate,
    Resolve,
    Remove,
}

/// Outcome of [`CachePolicy::verify_source`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceVerification {
    Verified,
    Unverified,
}

/// Host-supplied policy governing what lands in L0, how conflicts resolve, how entries are
/// invalidated, and how derived entries are verified against L2 sources.
///
/// Every method has a sensible default so simple hosts can configure [`DefaultCachePolicy`] and
/// advanced hosts can override only the hooks they need.
pub trait CachePolicy {
    /// Decide whether an incoming mutation is admitted, normalized, or rejected.
    fn admit(&self, mutation: &CacheMutation, _existing: Option<&CacheEntry>) -> AdmissionDecision {
        if normalize_key(&mutation.key).is_empty()
            || normalize_key(&mutation.category).is_empty()
            || (mutation.action == MutationAction::Set && mutation.value.trim().is_empty())
        {
            AdmissionDecision::Reject
        } else {
            AdmissionDecision::Accept
        }
    }

    /// Decide how an incoming mutation resolves against an existing entry with the same key.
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

    /// Optional hook evaluated when an incoming [`MutationAction::Set`] attempts to reopen an
    /// existing entry whose status is [`EntryStatus::Resolved`] or [`EntryStatus::Invalidated`].
    ///
    /// Receives the verified L2 `sources` cited by `incoming` so host policies can block
    /// accidental reopening from casual mentions while authorizing a genuine, later,
    /// source-backed regrant. Defaults to delegating to [`Self::resolve_conflict`].
    fn authorize_reopen(
        &self,
        existing: &CacheEntry,
        incoming: &CacheMutation,
        _sources: &[EventRecord],
    ) -> ConflictResolution {
        self.resolve_conflict(existing, incoming)
    }

    /// Optional custom invalidation hook evaluated for each existing active entry whenever a new
    /// batch of eligible L2 events is processed (e.g. expiry, superseded topics, or domain rules).
    fn evaluate_invalidation(
        &self,
        _existing: &CacheEntry,
        _batch_events: &[EventRecord],
    ) -> InvalidationDecision {
        InvalidationDecision::Keep
    }

    /// Verify that a non-pinned derived entry is grounded in its cited L2 source events.
    fn verify_source(&self, _entry: &CacheEntry, _sources: &[EventRecord]) -> SourceVerification {
        SourceVerification::Verified
    }

    /// Optional maximum number of active entries allowed in the view.
    fn max_entries(&self) -> Option<usize> {
        None
    }
}

/// Ergonomic, composable [`CachePolicy`] builder covering the most common L0 workflows out of the
/// box without forcing hosts to implement a trait from scratch.
#[derive(Debug, Clone)]
pub struct DefaultCachePolicy {
    allowed_categories: Option<HashSet<String>>,
    respect_higher_authority: bool,
    block_reopening_closed: bool,
    regrant_metadata: Option<String>,
    lexical_grounding: Option<(usize, usize)>,
    max_entries: Option<usize>,
}

impl Default for DefaultCachePolicy {
    fn default() -> Self {
        Self {
            allowed_categories: None,
            respect_higher_authority: true,
            block_reopening_closed: false,
            regrant_metadata: None,
            lexical_grounding: None,
            max_entries: None,
        }
    }
}

impl DefaultCachePolicy {
    /// Start with default settings: allow any non-empty category, respect higher authority,
    /// reject `Resolve`/`Invalidate` on missing keys.
    pub fn new() -> Self {
        Self::default()
    }

    /// Restrict admitted L0 entries to an explicit set of category names.
    pub fn allow_categories<I, S>(mut self, categories: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_categories = Some(
            categories
                .into_iter()
                .map(|c| normalize_key(&c.into()))
                .filter(|c| !c.is_empty())
                .collect(),
        );
        self
    }

    /// Control whether higher-authority entries outrank lower-authority incoming mutations.
    pub fn respect_higher_authority(mut self, enabled: bool) -> Self {
        self.respect_higher_authority = enabled;
        self
    }

    /// Opt-in guard blocking lower- or equal-authority `Set` updates from reopening
    /// [`EntryStatus::Resolved`] or [`EntryStatus::Invalidated`] entries.
    ///
    /// Higher-authority mutations (e.g. [`Authority::PINNED`]) can still reopen closed entries,
    /// and a host can additionally authorize source-backed equal-authority regrants via
    /// [`Self::with_regrant_metadata`] or by overriding [`CachePolicy::authorize_reopen`].
    pub fn block_reopening_closed(mut self, enabled: bool) -> Self {
        self.block_reopening_closed = enabled;
        self
    }

    /// Allow an equal-authority `Set` mutation to reopen a `Resolved`/`Invalidated` entry when
    /// `mutation.metadata` matches `tag` **and** its cited L2 source events pass verification.
    pub fn with_regrant_metadata(mut self, tag: impl Into<String>) -> Self {
        self.regrant_metadata = Some(tag.into());
        self
    }

    /// Enable reusable lexical grounding verification (`numerator / denominator` salient token
    /// overlap against cited L2 source text; e.g. `(1, 3)` requires at least 1/3 salient tokens).
    pub fn with_lexical_grounding(mut self, numerator: usize, denominator: usize) -> Self {
        self.lexical_grounding = Some((numerator.max(1), denominator.max(1)));
        self
    }

    /// Cap the maximum number of active entries admitted into L0.
    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = Some(max_entries);
        self
    }
}

impl CachePolicy for DefaultCachePolicy {
    fn admit(&self, mutation: &CacheMutation, existing: Option<&CacheEntry>) -> AdmissionDecision {
        let cat = normalize_key(&mutation.category);
        let key = normalize_key(&mutation.key);
        if cat.is_empty() || key.is_empty() {
            return AdmissionDecision::Reject;
        }
        if let Some(allowed) = &self.allowed_categories {
            if !allowed.contains(&cat) {
                return AdmissionDecision::Reject;
            }
        }
        // Reject closing/invalidating a key that does not exist in L0.
        if matches!(
            mutation.action,
            MutationAction::Resolve | MutationAction::Invalidate
        ) && existing.is_none()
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
        if self.respect_higher_authority && incoming.authority < existing.authority {
            return ConflictResolution::KeepExisting;
        }
        if self.block_reopening_closed
            && incoming.action == MutationAction::Set
            && matches!(
                existing.status,
                EntryStatus::Resolved | EntryStatus::Invalidated
            )
            && incoming.authority <= existing.authority
        {
            return ConflictResolution::KeepExisting;
        }
        match incoming.action {
            MutationAction::Set => ConflictResolution::Supersede,
            MutationAction::Resolve => ConflictResolution::Resolve,
            MutationAction::Invalidate => ConflictResolution::Invalidate,
            MutationAction::Remove => ConflictResolution::Remove,
        }
    }

    fn authorize_reopen(
        &self,
        existing: &CacheEntry,
        incoming: &CacheMutation,
        sources: &[EventRecord],
    ) -> ConflictResolution {
        if self.respect_higher_authority && incoming.authority < existing.authority {
            return ConflictResolution::KeepExisting;
        }
        if self.block_reopening_closed
            && incoming.action == MutationAction::Set
            && matches!(
                existing.status,
                EntryStatus::Resolved | EntryStatus::Invalidated
            )
            && incoming.authority <= existing.authority
        {
            let tag_matches = self
                .regrant_metadata
                .as_deref()
                .is_some_and(|tag| incoming.metadata.as_deref() == Some(tag));
            if tag_matches && !sources.is_empty() {
                let probe = CacheEntry {
                    category: normalize_key(&incoming.category),
                    key: normalize_key(&incoming.key),
                    value: incoming.value.trim().to_owned(),
                    effective_at: incoming.effective_at.clone(),
                    status: EntryStatus::Active,
                    authority: incoming.authority,
                    pinned: incoming.pinned,
                    provenance_label: incoming.provenance_label.clone(),
                    source_ids: sources.iter().map(|s| s.id.clone()).collect(),
                    supersedes: Vec::new(),
                    revision: existing.revision + 1,
                    metadata: incoming.metadata.clone(),
                };
                if self.verify_source(&probe, sources) == SourceVerification::Verified {
                    return ConflictResolution::Supersede;
                }
            }
            return ConflictResolution::KeepExisting;
        }
        self.resolve_conflict(existing, incoming)
    }

    fn verify_source(&self, entry: &CacheEntry, sources: &[EventRecord]) -> SourceVerification {
        let Some((num, den)) = self.lexical_grounding else {
            return SourceVerification::Verified;
        };
        if entry.pinned {
            return SourceVerification::Verified;
        }
        if sources.is_empty() {
            return SourceVerification::Unverified;
        }
        let mut combined_text = String::new();
        let mut combined_ts = String::new();
        for src in sources {
            combined_text.push_str(&src.content);
            combined_text.push(' ');
            combined_ts.push_str(&src.timestamp);
            combined_ts.push(' ');
        }
        if lexical_source_support(&entry.value, &combined_text, &combined_ts, num, den) {
            SourceVerification::Verified
        } else {
            SourceVerification::Unverified
        }
    }

    fn max_entries(&self) -> Option<usize> {
        self.max_entries
    }
}

/// Configurable Markdown renderer for [`ViewSnapshot`] with mandatory staleness and unverified
/// claim safeguards.
#[derive(Debug, Clone)]
pub struct MarkdownViewRenderer {
    pub fresh_heading: String,
    pub stale_heading: String,
    pub empty_stale_note: String,
    pub unverified_note: String,
    pub max_chars: usize,
    pub include_key: bool,
    pub compact: bool,
}

impl Default for MarkdownViewRenderer {
    fn default() -> Self {
        Self {
            fresh_heading: "## Current materialized facts (source-linked cache)".to_owned(),
            stale_heading: "## Cached facts (STALE: newer events have not been processed; verify with search before treating any cached fact as current, or acknowledge that it may be out of date)".to_owned(),
            empty_stale_note: "- [stale] Cache update failed or has not processed the latest events; search history or note uncertainty before stating current facts.".to_owned(),
            unverified_note: "Cited source did not support cached entry; verify via search or ask before answering.".to_owned(),
            max_chars: DEFAULT_MAX_VIEW_CHARS,
            include_key: true,
            compact: false,
        }
    }
}

impl MarkdownViewRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_headings(
        mut self,
        fresh_heading: impl Into<String>,
        stale_heading: impl Into<String>,
    ) -> Self {
        self.fresh_heading = fresh_heading.into();
        self.stale_heading = stale_heading.into();
        self
    }

    pub fn with_empty_stale_note(mut self, note: impl Into<String>) -> Self {
        self.empty_stale_note = note.into();
        self
    }

    pub fn with_unverified_note(mut self, note: impl Into<String>) -> Self {
        self.unverified_note = note.into();
        self
    }

    pub fn with_max_chars(mut self, max_chars: usize) -> Self {
        self.max_chars = max_chars;
        self
    }

    pub fn with_compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }

    /// Render a [`ViewSnapshot`] to bounded Markdown, withholding unverified claim text and
    /// surfacing staleness whenever `snapshot.freshness.is_stale` is true.
    pub fn render(&self, snapshot: &ViewSnapshot) -> String {
        self.render_excluding_sources(snapshot, &[])
    }

    /// Render a [`ViewSnapshot`] while omitting non-pinned active entries whose every cited
    /// [`EventId`] is already shown verbatim in the caller's recent-tail context (preventing
    /// duplicate context tokens). Pinned authoritative entries, unverified notices, and staleness
    /// banners are ALWAYS preserved.
    pub fn render_excluding_sources(
        &self,
        snapshot: &ViewSnapshot,
        already_shown_ids: &[EventId],
    ) -> String {
        let mut active: Vec<&CacheEntry> = snapshot
            .active_entries()
            .into_iter()
            .filter(|entry| {
                entry.pinned
                    || entry.source_ids.is_empty()
                    || !entry
                        .source_ids
                        .iter()
                        .all(|id| already_shown_ids.contains(id))
            })
            .collect();
        let mut unverified = snapshot.unverified_entries();
        let is_stale = snapshot.freshness.is_stale;
        if active.is_empty() && unverified.is_empty() && !is_stale {
            return String::new();
        }
        active.sort_by(|a, b| a.category.cmp(&b.category).then_with(|| a.key.cmp(&b.key)));
        unverified.sort_by(|a, b| a.category.cmp(&b.category).then_with(|| a.key.cmp(&b.key)));

        let mut out = if is_stale {
            self.stale_heading.clone()
        } else {
            self.fresh_heading.clone()
        };
        if active.is_empty() && unverified.is_empty() && is_stale {
            out.push('\n');
            out.push_str(&self.empty_stale_note);
            return out;
        }
        for entry in active {
            let provenance = if entry.pinned || entry.source_ids.is_empty() {
                entry.provenance_label.clone()
            } else {
                entry
                    .source_ids
                    .iter()
                    .map(EventId::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let line = if self.compact {
                let prefix = if is_stale { "stale|" } else { "" };
                format!(
                    "\n- [{}{}/{} {} {}] {}",
                    prefix,
                    entry.category,
                    entry.key,
                    entry.effective_at,
                    provenance,
                    entry.value.trim()
                )
            } else if self.include_key {
                let prefix = if is_stale { "stale | " } else { "" };
                format!(
                    "\n- [{}{} | {} | {} | {}] {}",
                    prefix,
                    entry.category,
                    entry.key,
                    entry.effective_at,
                    provenance,
                    entry.value.trim()
                )
            } else {
                let prefix = if is_stale { "stale | " } else { "" };
                format!(
                    "\n- [{}{} | {} | {}] {}",
                    prefix,
                    entry.category,
                    entry.effective_at,
                    provenance,
                    entry.value.trim()
                )
            };
            if out.chars().count() + line.chars().count() > self.max_chars {
                break;
            }
            out.push_str(&line);
        }
        for entry in unverified {
            let line = format!(
                "\n- [unverified | {} | {}] {}",
                entry.category, entry.key, self.unverified_note
            );
            if out.chars().count() + line.chars().count() > self.max_chars {
                break;
            }
            out.push_str(&line);
        }
        out
    }
}

/// Reusable lexical grounding helper: checks whether at least `numerator / denominator` salient
/// tokens in `claim` appear (or share a 4-char stem prefix) in `source_text` + `source_timestamp`.
pub fn lexical_source_support(
    claim: &str,
    source_text: &str,
    source_timestamp: &str,
    numerator: usize,
    denominator: usize,
) -> bool {
    let claim_tokens = salient_tokens(claim);
    if claim_tokens.is_empty() {
        return true;
    }
    let source_tokens = salient_tokens(&format!("{source_text} {source_timestamp}"));
    if source_tokens.is_empty() {
        return false;
    }
    let matched = claim_tokens
        .iter()
        .filter(|claim_tok| {
            source_tokens.iter().any(|src| {
                src == *claim_tok
                    || (claim_tok.len() >= 4
                        && src.len() >= 4
                        && (src.starts_with(claim_tok.as_str())
                            || claim_tok.starts_with(src.as_str())
                            || claim_tok.as_bytes()[..4] == src.as_bytes()[..4]))
            })
        })
        .count();
    matched > 0 && matched * denominator.max(1) >= claim_tokens.len() * numerator.max(1)
}

pub(crate) fn normalize_key(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .to_owned()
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
