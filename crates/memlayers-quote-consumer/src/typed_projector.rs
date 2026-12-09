//! Pure Rust deterministic typed-event L0 projector for manufacturing quote histories.
//!
//! Reads stored [`crate::QuoteEventRow::payload_json`] via [`crate::QuoteEventRow::parse_kind`]
//! in ascending `seq` order over eligible L2 events with **zero LLM calls**:
//! - [`QuoteEventKind::DrawingRevision`]: when `status` is `"draft_pending_review"` or contains
//!   `"pending"`, upserts `drawing / pending_draft_<drawing_slug>`.
//! - [`QuoteEventKind::Approval`]: upserts `approval / approved_<drawing_slug>` with
//!   [`EXPLICIT_REGRANT_TAG`], and if `pending_draft_<drawing_slug>` was active, emits
//!   [`CacheMutation::derived_resolve`] on `pending_draft_<drawing_slug>` to clear the draft.
//! - [`QuoteEventKind::OneOffException`]: upserts `exception / exception_<topic_slug>` with
//!   [`EXPLICIT_REGRANT_TAG`].
//! - [`QuoteEventKind::ValidityNotice`]: when `revoked_or_expired` is `true`, emits
//!   [`CacheMutation::derived_resolve`] on every prior active `exception` key matching the exact
//!   slug or sharing at least 2 significant tokens; when `false` (`EXTENDED`), upserts
//!   `exception / exception_<target_topic_slug>` with [`EXPLICIT_REGRANT_TAG`].
//! - [`QuoteEventKind::GeneralNote`]: emits **no** L0 mutation (remains verbatim in L2,
//!   searchable via L1 FTS5, and visible in the recent tail).
//!
//! ## Forget-of-revocation semantics
//!
//! When a revocation event ([`QuoteEventKind::ValidityNotice`]) itself is forgotten via `Forget`,
//! [`MemlayersQuoteStore::rebuild_typed_from_eligible`] replays strictly the remaining eligible L2
//! events in ascending `seq` order under optimistic `view_revision` fencing. Because the forgotten
//! revocation is excluded from the eligible stream and `rebuild_at_revision_sql` discards all
//! non-pinned prior L0 rows before replaying, the remaining eligible grant governs state again and
//! zero trace of the forgotten revocation survives in L2, L1, or persisted L0 storage.

use crate::events::{QuoteEventKind, QuoteEventRow};
use crate::memlayers_store::{
    overlap_count, significant_tokens, MemlayersQuoteStore, QuoteCategory, EXPLICIT_REGRANT_TAG,
};
use memlayers::{CacheEntry, CacheMutation, EntryStatus, MemoryError, RefreshOutcome};
use std::collections::{BTreeMap, HashSet};

/// Deterministically project `events` (in ascending `seq` order) into typed [`CacheMutation`]s,
/// using `existing_entries` to track currently active pending drafts and exceptions for
/// incremental resolution.
pub fn project_typed_events(
    events: &[QuoteEventRow],
    existing_entries: &[CacheEntry],
) -> Result<Vec<CacheMutation>, serde_json::Error> {
    let mut active_pending_drafts: HashSet<String> = existing_entries
        .iter()
        .filter(|e| {
            e.status == EntryStatus::Active
                && e.category == QuoteCategory::Drawing.as_str()
                && e.key.starts_with("pending_draft_")
        })
        .map(|e| e.key.clone())
        .collect();

    let mut active_exceptions: BTreeMap<String, Vec<String>> = existing_entries
        .iter()
        .filter(|e| {
            e.status == EntryStatus::Active && e.category == QuoteCategory::Exception.as_str()
        })
        .map(|e| {
            (
                e.key.clone(),
                significant_tokens(&format!("{} {}", e.key, e.value)),
            )
        })
        .collect();

    let mut ordered: Vec<&QuoteEventRow> = events.iter().collect();
    ordered.sort_by_key(|row| row.seq);

    let mut mutations = Vec::new();
    for row in ordered {
        match row.parse_kind()? {
            QuoteEventKind::DrawingRevision {
                drawing_id,
                revision,
                part_number,
                status,
                notes,
            } => {
                let status_lower = status.trim().to_ascii_lowercase();
                if status_lower == "draft_pending_review" || status_lower.contains("pending") {
                    let drawing_slug = slugify(&drawing_id);
                    if drawing_slug.is_empty() {
                        continue;
                    }
                    let key = format!("pending_draft_{drawing_slug}");
                    let value = format!(
                        "{drawing_id} {revision} (Part {part_number}) {status} (NOT approved): {notes}"
                    );
                    mutations.push(CacheMutation::derived_set(
                        QuoteCategory::Drawing.as_str(),
                        key.clone(),
                        value,
                        row.day.clone(),
                        row.seq,
                    ));
                    active_pending_drafts.insert(key);
                }
            }
            QuoteEventKind::Approval {
                subject,
                approved_ref,
                approver,
                conditions,
            } => {
                let drawing_slug = extract_drawing_slug(&approved_ref, &subject);
                if drawing_slug.is_empty() {
                    continue;
                }
                let key = format!("approved_{drawing_slug}");
                let value = match conditions.as_deref().map(str::trim) {
                    Some(cond) if !cond.is_empty() => format!(
                        "{approved_ref} approved by {approver} on {}. Conditions: {cond}",
                        row.day
                    ),
                    _ => format!("{approved_ref} approved by {approver} on {}", row.day),
                };
                mutations.push(
                    CacheMutation::derived_set(
                        QuoteCategory::Approval.as_str(),
                        key,
                        value,
                        row.day.clone(),
                        row.seq,
                    )
                    .with_metadata(EXPLICIT_REGRANT_TAG),
                );
                let pending_key = format!("pending_draft_{drawing_slug}");
                if active_pending_drafts.remove(&pending_key) {
                    mutations.push(CacheMutation::derived_resolve(
                        QuoteCategory::Drawing.as_str(),
                        pending_key,
                        format!("Superseded by approval of {approved_ref} on {}", row.day),
                        row.day.clone(),
                        row.seq,
                    ));
                }
            }
            QuoteEventKind::OneOffException {
                topic,
                scope,
                granted_value,
                reusable,
                rationale,
            } => {
                let topic_slug = slugify(&topic);
                if topic_slug.is_empty() {
                    continue;
                }
                let key = format!("exception_{topic_slug}");
                let reuse_label = if reusable {
                    "reusable for repeat orders"
                } else {
                    "ONE-OFF ONLY, NOT reusable for future/repeat orders"
                };
                let value = format!(
                    "{topic} ({scope}): {granted_value} ({reuse_label}). Rationale: {rationale}"
                );
                mutations.push(
                    CacheMutation::derived_set(
                        QuoteCategory::Exception.as_str(),
                        key.clone(),
                        value.clone(),
                        row.day.clone(),
                        row.seq,
                    )
                    .with_metadata(EXPLICIT_REGRANT_TAG),
                );
                active_exceptions.insert(
                    key.clone(),
                    significant_tokens(&format!("{key} {topic} {value}")),
                );
            }
            QuoteEventKind::ValidityNotice {
                target_topic,
                revoked_or_expired,
                details,
            } => {
                let target_slug = slugify(&target_topic);
                let exact_key = format!("exception_{target_slug}");
                if revoked_or_expired {
                    let notice_tokens = significant_tokens(&format!("{target_topic} {details}"));
                    let matched_keys: Vec<String> = active_exceptions
                        .iter()
                        .filter(|(key, entry_tokens)| {
                            (!target_slug.is_empty() && key.as_str() == exact_key)
                                || overlap_count(entry_tokens, &notice_tokens) >= 2
                        })
                        .map(|(key, _)| key.clone())
                        .collect();
                    for matched_key in matched_keys {
                        active_exceptions.remove(&matched_key);
                        mutations.push(CacheMutation::derived_resolve(
                            QuoteCategory::Exception.as_str(),
                            matched_key,
                            format!("{target_topic} (REVOKED/EXPIRED): {details}"),
                            row.day.clone(),
                            row.seq,
                        ));
                    }
                } else if !target_slug.is_empty() {
                    let value = format!("{target_topic} (EXTENDED): {details}");
                    mutations.push(
                        CacheMutation::derived_set(
                            QuoteCategory::Exception.as_str(),
                            exact_key.clone(),
                            value.clone(),
                            row.day.clone(),
                            row.seq,
                        )
                        .with_metadata(EXPLICIT_REGRANT_TAG),
                    );
                    active_exceptions.insert(
                        exact_key.clone(),
                        significant_tokens(&format!("{exact_key} {target_topic} {value}")),
                    );
                }
            }
            QuoteEventKind::GeneralNote { .. } => {
                // Intentionally emits no L0 mutation; stays verbatim in L2, searchable via L1
                // FTS5, and visible in the recent tail.
            }
        }
    }

    Ok(mutations)
}

impl MemlayersQuoteStore {
    /// Incrementally project unread eligible typed quote events into L0 (zero LLM calls).
    ///
    /// Captures `view_revision` before reading eligible L2 events and commits atomically via
    /// `apply_batch_at_revision_sql`, failing with [`MemoryError::StaleRevision`] if a concurrent
    /// `Clear`, `Forget`, or competing write intervenes.
    pub fn project_typed_eligible(&mut self) -> Result<RefreshOutcome, MemoryError> {
        let state = self.state()?;
        let expected_revision = state.view_revision;
        let start_seq = state.projected_through_seq;
        let existing_entries = self.memory_store().entries(self.connection())?;
        let total_count = self.total_event_count()?;
        let unread_rows = self.eligible_events_in_range(start_seq, total_count)?;
        let mutations = project_typed_events(&unread_rows, &existing_entries)
            .map_err(|_| MemoryError::CorruptState)?;
        let batch_end_seq = total_count.max(start_seq);
        self.apply_l0_batch_at_revision(expected_revision, &mutations, batch_end_seq)
    }

    /// Deterministically rebuild the L0 materialized view from scratch by replaying all currently
    /// eligible L2 events in ascending `seq` order (preserving pinned contract rules).
    ///
    /// Captures `view_revision` before reading eligible L2 events and commits atomically via
    /// `rebuild_at_revision_sql`. When a revocation ([`QuoteEventKind::ValidityNotice`]) itself is
    /// forgotten via `Forget`, calling `rebuild_typed_from_eligible` replays strictly the
    /// remaining eligible L2 events so the remaining eligible grant governs state again and zero
    /// trace of the forgotten revocation survives.
    pub fn rebuild_typed_from_eligible(&mut self) -> Result<Vec<CacheEntry>, MemoryError> {
        let state = self.state()?;
        let expected_revision = state.view_revision;
        let total_count = self.total_event_count()?;
        let eligible_rows = self.eligible_events_in_range(0, total_count)?;
        let mutations =
            project_typed_events(&eligible_rows, &[]).map_err(|_| MemoryError::CorruptState)?;
        let projected_through = total_count.max(state.clear_before_seq);
        self.rebuild_l0_at_revision(expected_revision, &mutations, projected_through)
    }
}

fn extract_drawing_slug(approved_ref: &str, subject: &str) -> String {
    if let Some(tok) = extract_dwg_token(approved_ref).or_else(|| extract_dwg_token(subject)) {
        return tok;
    }
    let fallback = if !subject.trim().is_empty() {
        subject
    } else {
        approved_ref
    };
    slugify(fallback)
}

fn extract_dwg_token(text: &str) -> Option<String> {
    for raw in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        let lower = raw.to_ascii_lowercase();
        if (lower.starts_with("dwg-") || lower.starts_with("dwg_")) && lower.len() > 4 {
            let slug = slugify(&lower);
            if !slug.is_empty() {
                return Some(slug);
            }
        }
    }
    None
}

fn slugify(text: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = true;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}
