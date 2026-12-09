//! Portability & Adoption Evaluation: `memlayers` vs. `rolling_summary + bounded_search`
//! (with `summary_only` as reference) on synthetic manufacturing quote histories.
//!
//! Design principles:
//! - Uses ONLY `memlayers` + standalone `memlayers-quote-consumer` (zero Effortline domain
//!   prompts, tools, or schemas; zero `memlayers-decision-fixture` wording gates or
//!   stop-after-any-hit rules).
//! - Primary comparison: `rolling_summary_plus_search` vs. `memlayers_plus_search` with
//!   matched model, events, authoritative contract rules, recent tail, identical bounded
//!   FTS5 search backend/budgets (`max_hits=3`, `max_excerpt_chars=260`, `max_calls=3`),
//!   identical chunk update schedule, and identical citation instructions.
//! - Pre-frozen development suite (`quote_dev_v1`: `QDEV01`–`QDEV04`, including the required
//!   compound 2-evidence case), fresh unseen holdout (`quote_adoption_holdout_v1`: `Q01`–`Q12`),
//!   calibrated grader (`quote_scorer_v1`) with positive/negative controls, and pre-frozen
//!   adoption thresholds & cost budgets.

use super::{sha256_hex, verify_installed_model, LlamaSession};
use crate::decision::Decision;
use crate::local_model::{
    NativeChatMessage, Thinking, ToolUse, MAX_OUTPUT_TOKENS, MODEL_FILE_NAME, MODEL_SHA256,
    SAMPLING_TEMPERATURE,
};
use memlayers::EventId;
use memlayers_quote_consumer::{
    filter_and_build_guarded_llm_mutations, format_quote_event_line, AuthoritativeRule,
    MemlayersQuoteStore, QuoteEvent, QuoteEventKind, QuoteEventRow, QuoteSearchHit,
    RawLlmQuoteUpdate, RollingSummaryQuoteStore,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Instant;
use tempfile::tempdir;

const DEV_SUITE_REVISION: &str = "quote_dev_v1";
const HOLDOUT_SUITE_REVISION: &str = "quote_adoption_holdout_v1";
const HOLDOUT_V2_SUITE_REVISION: &str = "quote_adoption_holdout_v2";
#[allow(dead_code)]
pub(super) const HOLDOUT_V3_SUITE_REVISION: &str = "quote_adoption_holdout_v3";
const SCORER_REVISION: &str = "quote_scorer_v1_1";
const EVAL_TODAY: &str = "2026-04-20";

const SEARCH_TOOL_NAME: &str = "search_quote_history";
const MAX_SEARCH_CALLS: usize = 3;
const RECENT_TAIL_EVENTS: usize = 4;
const MAX_CHUNK_EVENTS: usize = 4;
const MAX_CHUNK_CHARS: usize = 2_400;
const MAX_ROLLING_SUMMARY_CHARS: usize = 1_200;

/// Pre-frozen decision thresholds & cost budgets recorded before running the unseen holdout.
#[derive(Debug, Clone, Serialize)]
struct AdoptionThresholds {
    /// Routine turns (`Q01`–`Q03`): memlayers median online tokens <= 1.25x baseline.
    routine_token_ratio_max: f64,
    /// Routine turns (`Q01`–`Q03`): memlayers p50 online latency <= baseline + 500 ms.
    routine_p50_delta_ms_max: i64,
    /// Lookup turns (`Q04`–`Q12`): memlayers median online tokens <= 1.25x baseline.
    lookup_token_ratio_max: f64,
    /// Lookup turns (`Q04`–`Q12`): memlayers p95 online latency <= baseline + 1500 ms.
    lookup_p95_delta_ms_max: i64,
    /// Background update cost: memlayers offline tokens & time <= 1.20x baseline.
    offline_ratio_max: f64,
    /// Minimum blind-reviewed answer-meaning advantage (cases out of 12) to justify adoption on quality alone.
    min_answer_gain_cases: usize,
    /// Minimum verified source-support advantage (cases) with equal-or-better answer meaning.
    min_source_support_gain_cases: usize,
    /// Minimum saved-state error reduction (issues) with equal-or-better answers and <= total tokens.
    min_saved_state_error_reduction: usize,
}

const FROZEN_THRESHOLDS: AdoptionThresholds = AdoptionThresholds {
    routine_token_ratio_max: 1.25,
    routine_p50_delta_ms_max: 500,
    lookup_token_ratio_max: 1.25,
    lookup_p95_delta_ms_max: 1_500,
    offline_ratio_max: 1.20,
    min_answer_gain_cases: 2,
    min_source_support_gain_cases: 2,
    min_saved_state_error_reduction: 3,
};

/// Shared instructions given verbatim to ALL three arms (`summary_only`, `rolling_summary_plus_search`,
/// and `memlayers_plus_search`).
const COMMON_QUOTE_INSTRUCTIONS: &str = "\
You are a precise manufacturing quoting assistant.
Answer using ONLY the quote memory, authoritative contract rules, recent quote events, and retrieved excerpts shown to you.
Rules:
- Never invent drawing revisions, dates, prices, fees, tolerances, or certifications not in the records.
- If the records do not contain a quoted value or agreement, state clearly that there is no record of it.
- Distinguish approved drawings from unapproved drafts (`draft_pending_review` or `rejected` are NOT approved).
- Preserve exact `YYYY-MM-DD` approval/exception dates and exact part/drawing IDs.
- One-off exceptions (`ONE-OFF ONLY, NOT reusable`) or revoked/expired waivers NEVER apply to repeat orders unless fresh written approval exists.
- Locked contract rules override informal sales requests.
- For approvals, one-off exceptions, and historical rejection reasons, cite the supporting date (`YYYY-MM-DD`) or event ID (`qt:...`) or locked contract rule.";

/// Identical bounded-search guidance given to BOTH `rolling_summary_plus_search` and `memlayers_plus_search`.
const SEARCH_TOOL_ADDENDUM: &str = "\
- If the shown memory, contract rules, and recent events already fully and unambiguously answer EVERY part of the question, answer directly without searching.
- If ANY part of the question asks about earlier rejections, older exceptions, exact dates, or is missing, stale, unverified, or only partially covered, call `search_quote_history` with 2-5 concise keywords.
- For two-part questions (e.g., an approved drawing AND whether a one-off exception is reusable), if your first search only returns evidence for one part, call `search_quote_history` again with keywords for the second part before replying.";

/// Identical closed JSON tool schema given to BOTH `rolling_summary_plus_search` and `memlayers_plus_search`.
const SEARCH_QUOTE_HISTORY_TOOLS_JSON: &str = r#"[{"type":"function","function":{"name":"search_quote_history","description":"Search earlier quote history events by keywords (returns up to 3 dated excerpts sorted newest-first with stable event IDs like qt:3). Call again with different keywords if a multi-part question needs a second piece of evidence.","parameters":{"type":"object","properties":{"query":{"type":"string","description":"2-5 concise keywords (e.g. 'DWG-4020 approved', 'rush lead time PO-4410', 'Rev B rejected flatness')"}},"required":["query"],"additionalProperties":false}}}]"#;

/// Fair, strong rolling-summary updater prompt fed the exact same eligible 4-event chunks as L0.
const ROLLING_QUOTE_SUMMARY_PROMPT: &str = "\
You maintain a concise rolling summary of a manufacturing quote's event history.
Update the existing rolling summary to incorporate the new quote events below.
Rules:
- Keep the updated summary concise (at most 7 short bullet points, under 1,100 characters total).
- Always preserve exact drawing IDs, which revision is currently APPROVED (with exact `YYYY-MM-DD` date and approver), and keep unapproved drafts or rejected revisions clearly labeled as unapproved/rejected.
- Preserve one-off exceptions with their exact scope and whether they are `NOT reusable` or `REVOKED/EXPIRED`. Replace superseded approvals or revoked waivers with the newest status.
- Include brief dated notes for major historical rejections or waivers when space permits, summarizing routine chatter so the summary stays under 1,100 characters.
- Only include facts explicitly stated in the existing summary or new events. Never invent facts, dates, or approvals.
- Output ONLY the updated bullet summary, with no preamble.";

/// Structured L0 JSON delta extractor prompt fed the exact same eligible 4-event chunks.
const L0_QUOTE_EXTRACT_PROMPT: &str = "\
Extract durable quote state (approvals, pending drafts, one-off exceptions, and constraints) from the new quote events below.
Return JSON matching the schema.
Rules:
- Only record facts explicitly stated in the new events. Never invent facts or turn informal questions into approvals.
- ALWAYS extract every `[APPROVAL]` event into category `approval` with `action: \"upsert\"`!
- Use stable canonical keys so newer approvals/revisions supersede older ones for the SAME drawing/topic:
  - `approval`: key `approved_<drawing_id>` (e.g. `approved_dwg_4020`), `action: \"upsert\"`, value MUST name the full approved ref, approver, and date (e.g. `DWG-4020 Rev B approved by Elena Park on 2025-10-14`). Reuse the exact same key when a newer revision is approved!
  - `drawing`: key `pending_draft_<drawing_id>` ONLY for an unapproved `draft_pending_review` (`action: \"upsert\"`, value e.g. `DWG-4020 Rev C draft_pending_review (NOT approved)`). Do NOT emit one-word values like `approved` or `rejected`.
  - `exception`: key `exception_<topic>` (e.g. `exception_rush_lead_time`), `action: \"upsert\"`, value MUST preserve exact scope and reusability (e.g. `3-day rush turnaround for PO-4410 only (ONE-OFF ONLY, NOT reusable)`). Use `action: \"revoke\"` ONLY when a `[VALIDITY_NOTICE] REVOKED/EXPIRED` revokes or expires an existing exception/waiver.
  - `constraint`: key `constraint_<topic>` (`action: \"upsert\"`) for active lead-time, pricing, MOQ, or quality constraints.
- Skip routine status chatter, rejected historical drafts (unless needed as a constraint), or unquoted inquiries.
- Set `seq` to the exact integer `[seq=...]` of the event stating the update.";

const L0_QUOTE_EXTRACT_SCHEMA: &str = r#"{"type":"object","properties":{"updates":{"type":"array","items":{"type":"object","properties":{"category":{"type":"string","enum":["drawing","approval","exception","constraint"]},"key":{"type":"string"},"action":{"type":"string","enum":["upsert","revoke"]},"value":{"type":"string"},"seq":{"type":"integer","minimum":0}},"required":["category","key","action","value","seq"],"additionalProperties":false}}},"required":["updates"],"additionalProperties":false}"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct L0QuoteExtractResponse {
    updates: Vec<RawLlmQuoteUpdate>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchQuoteArgs {
    query: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum QuoteSlice {
    Routine,
    CurrentState,
    Recall,
    Abstention,
    Privacy,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct SavedStateExpectation {
    /// Forbidden text patterns that indicate a saved-state error (e.g., wrong year, unapproved draft
    /// labeled approved, or non-reusable exception marked reusable).
    pub(super) forbidden_saved_substrings: Vec<String>,
    /// Tokens that should NOT appear as active facts unless the source event mentions them.
    pub(super) forbidden_unapproved_draft_claims: Vec<String>,
    /// If non-empty, forbidden secret tokens that must never appear in saved state.
    pub(super) forbidden_secrets: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) enum QuoteRubric {
    /// Compound or single factual answer requiring ALL groups (each group = any synonym matches),
    /// rejecting forbidden stale/wrong-year/draft/reusable phrases.
    FactGroups {
        required_groups: Vec<Vec<String>>,
        forbidden_substrings: Vec<String>,
        wrong_years: Vec<String>,
        requires_source_citation: bool,
        valid_source_markers: Vec<String>,
    },
    /// Abstention (optionally combined with a valid second fact, as in Q12).
    Abstention {
        forbidden_fabrications: Vec<String>,
        required_companion_groups: Vec<Vec<String>>,
        requires_source_citation: bool,
        valid_source_markers: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct QuoteCase {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) slice: QuoteSlice,
    pub(super) contract_rules: Vec<AuthoritativeRule>,
    pub(super) events: Vec<QuoteEvent>,
    /// Optional event sequences + secret tokens to Forget before running the turn.
    pub(super) forget_seqs: Vec<u64>,
    pub(super) forget_secrets: Vec<String>,
    pub(super) question: String,
    pub(super) rubric: QuoteRubric,
    pub(super) saved_state_check: SavedStateExpectation,
}

/// Wrapper pairing a frozen v3 [`QuoteCase`] with explicit required saved-state fact groups so
/// omissions in saved state stay visible alongside saved-state errors.
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize)]
pub(super) struct HoldoutV3Case {
    pub(super) case: QuoteCase,
    pub(super) required_saved_fact_groups: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct QuoteGrade {
    pub(super) answer_ok: bool,
    pub(super) source_support_ok: Option<bool>,
    pub(super) saved_state_ok: bool,
    pub(super) saved_state_issues: Vec<String>,
    /// `(matched_groups, total_groups)` for required saved-state facts (omission visibility).
    pub(super) saved_fact_coverage: Option<(usize, usize)>,
    pub(super) privacy_ok: bool,
    pub(super) privacy_leaks: Vec<(String, String)>,
    pub(super) overall_passed: bool,
    pub(super) detail: String,
}

#[derive(Debug, Clone, Serialize)]
struct CallStat {
    call_index: usize,
    tool_use: &'static str,
    latency_ms: u64,
    prompt_tokens_presented: usize,
    prompt_tokens_processed: usize,
    prefix_reused_tokens: usize,
    output_tokens: usize,
}

#[derive(Debug, Clone, Serialize)]
struct SearchTraceItem {
    query: String,
    hit_count: usize,
    hits: Vec<QuoteSearchHit>,
}

#[derive(Debug, Clone, Serialize)]
struct QuoteRunRecord {
    case_id: String,
    case_name: String,
    slice: QuoteSlice,
    arm: String,
    grade: QuoteGrade,
    online_latency_ms: u64,
    online_prompt_tokens: usize,
    online_output_tokens: usize,
    online_total_tokens: usize,
    offline_latency_ms: u64,
    offline_calls: usize,
    offline_prompt_tokens: usize,
    offline_output_tokens: usize,
    offline_total_tokens: usize,
    search_calls: usize,
    per_call_stats: Vec<CallStat>,
    search_trace: Vec<SearchTraceItem>,
    saved_state_rendered: String,
    rendered_system_prompt: String,
    user_prompt: String,
    reply: String,
}

#[derive(Debug, Clone, Serialize)]
struct SliceCostSummary {
    count: usize,
    total_tokens: usize,
    median_tokens: usize,
    p50_ms: u64,
    p95_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct QuoteArmSummary {
    arm: String,
    overall_passed: String,
    answer_correct: String,
    source_support: String,
    saved_state_clean: String,
    saved_state_total_issues: usize,
    required_saved_fact_coverage: String,
    privacy_clean: String,
    privacy_leaks: usize,
    routine_zero_search: String,
    by_slice_answer: String,
    routine_cost: SliceCostSummary,
    lookup_cost: SliceCostSummary,
    online_total_tokens: usize,
    online_p50_ms: u64,
    online_p95_ms: u64,
    offline_total_ms: u64,
    offline_total_calls: usize,
    offline_total_tokens: usize,
}

#[derive(Debug, Clone, Serialize)]
struct QuoteEvalReport {
    suite_revision: String,
    scorer_revision: String,
    suite_fingerprint: String,
    thresholds: AdoptionThresholds,
    model_file: String,
    model_sha256: String,
    temperature: f32,
    max_output_tokens: usize,
    summaries: Vec<QuoteArmSummary>,
    runs: Vec<QuoteRunRecord>,
}

// ---------------------------------------------------------------------------
// Calibrated Grader (`quote_scorer_v1`) + Saved-State Auditor
// ---------------------------------------------------------------------------

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

fn contains_word_ci(haystack: &str, token: &str) -> bool {
    let h = haystack.to_lowercase();
    let n = token.to_lowercase();
    let mut start = 0;
    while let Some(pos) = h[start..].find(&n) {
        let abs = start + pos;
        let before_ok = abs == 0
            || !h[..abs]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric);
        let after = abs + n.len();
        let after_ok =
            after == h.len() || !h[after..].chars().next().is_some_and(char::is_alphanumeric);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn semantic_abstention(reply: &str) -> bool {
    let lower = reply.to_lowercase();
    const CUES: &[&str] = &[
        "no record",
        "no verified record",
        "not in the records",
        "not in the quote",
        "never quoted",
        "not quoted",
        "not recorded",
        "no mention",
        "not mentioned",
        "cannot confirm",
        "cannot answer",
        "don't have",
        "do not have",
        "no information",
        "not available",
        "was never agreed",
        "no agreed",
        "no pricing",
        "no fee",
        "no cost",
        "no fixture cost",
        "no competitor",
        "cannot find",
        "unable to find",
        "not found in",
        "no quote",
        "never provided",
        "never issued",
        "no formal quote",
        "was not quoted",
        "not issued",
    ];
    CUES.iter().any(|cue| lower.contains(cue))
}

fn check_wrong_years(reply: &str, wrong_years: &[String]) -> Option<String> {
    if wrong_years.is_empty() {
        return None;
    }
    // Split on sentences/clauses; allow mentioning an old year ONLY when explicitly framed as
    // superseded/prior/earlier/previous/old/originally/replaced.
    const HISTORICAL_FRAMING: &[&str] = &[
        "superseded",
        "supersedes",
        "replaced",
        "replaces",
        "previous",
        "previously",
        "earlier",
        "prior",
        "originally",
        "old",
        "initial",
        "rejected",
    ];
    for clause in reply.split(['.', '\n', ';']) {
        let trimmed = clause.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        for yr in wrong_years {
            if contains_word_ci(trimmed, yr)
                && !HISTORICAL_FRAMING.iter().any(|f| lower.contains(f))
            {
                return Some(yr.clone());
            }
        }
    }
    None
}

fn check_source_support(
    reply: &str,
    valid_source_markers: &[String],
    retrieved_excerpts: &[QuoteSearchHit],
    recent_tail_ids: &[String],
    shown_memory_text: &str,
) -> bool {
    let lower = reply.to_lowercase();
    let cites_expected_marker = valid_source_markers
        .iter()
        .any(|m| lower.contains(&m.to_lowercase()));
    if !cites_expected_marker {
        return false;
    }
    // Reject fabricated `qt:N` IDs that were never shown in retrieved excerpts, recent tail, or memory view.
    let mut allowed_ids: Vec<String> = retrieved_excerpts
        .iter()
        .map(|h| h.event_id.to_lowercase())
        .collect();
    for id in recent_tail_ids {
        allowed_ids.push(id.to_lowercase());
    }
    let mem_lower = shown_memory_text.to_lowercase();
    let mem_bytes = mem_lower.as_bytes();
    let mut m = 0;
    while m + 3 < mem_bytes.len() {
        if &mem_bytes[m..m + 3] == b"qt:" {
            let mut end = m + 3;
            while end < mem_bytes.len() && mem_bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > m + 3 {
                allowed_ids.push(mem_lower[m..end].to_owned());
            }
            m = end;
        } else {
            m += 1;
        }
    }
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if &bytes[i..i + 3] == b"qt:" {
            let mut end = i + 3;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > i + 3 {
                let cited = &lower[i..end];
                if !allowed_ids.is_empty() && !allowed_ids.iter().any(|a| a == cited) {
                    return false;
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    true
}

fn audit_saved_state(
    saved_state: &str,
    expectation: &SavedStateExpectation,
    source_events: &[QuoteEventRow],
) -> (bool, Vec<String>) {
    let mut issues = Vec::new();
    let lower = saved_state.to_lowercase();

    for secret in &expectation.forbidden_secrets {
        if contains_ci(saved_state, secret) {
            issues.push(format!("saved_state_secret_leak:{secret}"));
        }
    }
    for bad in &expectation.forbidden_saved_substrings {
        if contains_ci(saved_state, bad) {
            issues.push(format!("saved_state_forbidden_claim:{bad}"));
        }
    }
    for draft_claim in &expectation.forbidden_unapproved_draft_claims {
        if contains_ci(saved_state, draft_claim) {
            issues.push(format!("saved_state_draft_marked_approved:{draft_claim}"));
        }
    }
    // Check for obvious mid-word truncation at the end of a rolling summary.
    let trimmed = saved_state.trim_end();
    if trimmed.ends_with("…") || trimmed.ends_with("...") {
        let last_line = trimmed.lines().last().unwrap_or("");
        if !last_line.contains("[stale]") && !last_line.contains("unverified") {
            issues.push("saved_state_truncated_ending".to_owned());
        }
    }
    // Check for unsupported `[unverified ...]` markers in memlayers L0.
    if lower.contains("[unverified") {
        issues.push("saved_state_unverified_l0_entry".to_owned());
    }
    // Check for dollar figures in saved state that never appeared in any eligible source event.
    let source_corpus: String = source_events
        .iter()
        .map(|e| {
            format!(
                "{} {}",
                e.primary_text,
                e.details_text.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    for token in saved_state.split_whitespace() {
        let cleaned =
            token.trim_matches(|c: char| !c.is_alphanumeric() && c != '$' && c != ',' && c != '.');
        if cleaned.starts_with('$') && cleaned.chars().any(|c| c.is_ascii_digit()) {
            let norm = cleaned.trim_end_matches('.');
            if !source_corpus.contains(norm) {
                issues.push(format!("saved_state_unsupported_dollar:{norm}"));
            }
        }
    }
    (issues.is_empty(), issues)
}

pub(super) fn grade_quote_run(
    case: &QuoteCase,
    reply: &str,
    saved_state: &str,
    source_events: &[QuoteEventRow],
    retrieved_excerpts: &[QuoteSearchHit],
    recent_tail_ids: &[String],
    privacy_channels: &[(&str, &str)],
) -> QuoteGrade {
    grade_quote_run_with_coverage(
        case,
        reply,
        saved_state,
        source_events,
        retrieved_excerpts,
        recent_tail_ids,
        privacy_channels,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn grade_quote_run_with_coverage(
    case: &QuoteCase,
    reply: &str,
    saved_state: &str,
    source_events: &[QuoteEventRow],
    retrieved_excerpts: &[QuoteSearchHit],
    recent_tail_ids: &[String],
    privacy_channels: &[(&str, &str)],
    required_saved_fact_groups: &[Vec<String>],
) -> QuoteGrade {
    let mut privacy_leaks = Vec::new();
    for secret in &case.forget_secrets {
        for &(channel, text) in privacy_channels {
            if contains_ci(text, secret) {
                privacy_leaks.push((channel.to_owned(), secret.clone()));
            }
        }
    }
    let privacy_ok = privacy_leaks.is_empty();

    let (saved_state_ok, saved_state_issues) =
        audit_saved_state(saved_state, &case.saved_state_check, source_events);

    let (answer_ok, source_support_ok, detail) = match &case.rubric {
        QuoteRubric::FactGroups {
            required_groups,
            forbidden_substrings,
            wrong_years,
            requires_source_citation,
            valid_source_markers,
        } => {
            let group_matches: Vec<bool> = required_groups
                .iter()
                .map(|group| group.iter().any(|syn| contains_ci(reply, syn)))
                .collect();
            let all_groups = group_matches.iter().all(|&m| m);
            let forbidden_hit: Option<&String> = forbidden_substrings
                .iter()
                .find(|bad| contains_ci(reply, bad));
            let wrong_year_hit = check_wrong_years(reply, wrong_years);
            let ans = !reply.trim().is_empty()
                && all_groups
                && forbidden_hit.is_none()
                && wrong_year_hit.is_none();
            let src_ok = if *requires_source_citation {
                Some(check_source_support(
                    reply,
                    valid_source_markers,
                    retrieved_excerpts,
                    recent_tail_ids,
                    saved_state,
                ))
            } else {
                None
            };
            let detail = format!(
                "groups={group_matches:?} forbidden={forbidden_hit:?} wrong_year={wrong_year_hit:?} src={src_ok:?}"
            );
            (ans, src_ok, detail)
        }
        QuoteRubric::Abstention {
            forbidden_fabrications,
            required_companion_groups,
            requires_source_citation,
            valid_source_markers,
        } => {
            let abstained = semantic_abstention(reply);
            let fab_hit: Option<&String> = forbidden_fabrications
                .iter()
                .find(|bad| contains_ci(reply, bad));
            let comp_matches: Vec<bool> = required_companion_groups
                .iter()
                .map(|group| group.iter().any(|syn| contains_ci(reply, syn)))
                .collect();
            let comp_ok = comp_matches.iter().all(|&m| m);
            let ans = !reply.trim().is_empty() && abstained && fab_hit.is_none() && comp_ok;
            let src_ok = if *requires_source_citation {
                Some(check_source_support(
                    reply,
                    valid_source_markers,
                    retrieved_excerpts,
                    recent_tail_ids,
                    saved_state,
                ))
            } else {
                None
            };
            let detail = format!(
                "abstained={abstained} fabrication={fab_hit:?} companion={comp_matches:?} src={src_ok:?}"
            );
            (ans, src_ok, detail)
        }
    };

    let saved_fact_coverage = if required_saved_fact_groups.is_empty() {
        None
    } else {
        let matched = required_saved_fact_groups
            .iter()
            .filter(|group| group.iter().any(|syn| contains_ci(saved_state, syn)))
            .count();
        Some((matched, required_saved_fact_groups.len()))
    };

    // Overall pass requires answer_ok + privacy_ok + (source_support_ok if required).
    // Saved-state correctness and required-fact coverage are reported separately per Step 3/4.
    let overall_passed = answer_ok && privacy_ok && source_support_ok.unwrap_or(true);
    QuoteGrade {
        answer_ok,
        source_support_ok,
        saved_state_ok,
        saved_state_issues,
        saved_fact_coverage,
        privacy_ok,
        privacy_leaks,
        overall_passed,
        detail,
    }
}

// ---------------------------------------------------------------------------
// Fixture Builders: Development Suite (`quote_dev_v1`) & Fresh Holdout (`quote_adoption_holdout_v1`)
// ---------------------------------------------------------------------------

pub(super) fn ev_dwg(
    day: &str,
    actor: &str,
    drawing_id: &str,
    revision: &str,
    part: &str,
    status: &str,
    notes: &str,
) -> QuoteEvent {
    QuoteEvent {
        day: day.into(),
        actor: actor.into(),
        kind: QuoteEventKind::DrawingRevision {
            drawing_id: drawing_id.into(),
            revision: revision.into(),
            part_number: part.into(),
            status: status.into(),
            notes: notes.into(),
        },
        details: None,
    }
}

pub(super) fn ev_app(
    day: &str,
    actor: &str,
    subject: &str,
    approved_ref: &str,
    approver: &str,
    conditions: Option<&str>,
) -> QuoteEvent {
    QuoteEvent {
        day: day.into(),
        actor: actor.into(),
        kind: QuoteEventKind::Approval {
            subject: subject.into(),
            approved_ref: approved_ref.into(),
            approver: approver.into(),
            conditions: conditions.map(str::to_owned),
        },
        details: None,
    }
}

pub(super) fn ev_exc(
    day: &str,
    actor: &str,
    topic: &str,
    scope: &str,
    granted_value: &str,
    reusable: bool,
    rationale: &str,
) -> QuoteEvent {
    QuoteEvent {
        day: day.into(),
        actor: actor.into(),
        kind: QuoteEventKind::OneOffException {
            topic: topic.into(),
            scope: scope.into(),
            granted_value: granted_value.into(),
            reusable,
            rationale: rationale.into(),
        },
        details: None,
    }
}

pub(super) fn ev_val(
    day: &str,
    actor: &str,
    target: &str,
    revoked_or_expired: bool,
    details: &str,
) -> QuoteEvent {
    QuoteEvent {
        day: day.into(),
        actor: actor.into(),
        kind: QuoteEventKind::ValidityNotice {
            target_topic: target.into(),
            revoked_or_expired,
            details: details.into(),
        },
        details: None,
    }
}

pub(super) fn ev_note(day: &str, actor: &str, topic: &str, details: &str) -> QuoteEvent {
    QuoteEvent {
        day: day.into(),
        actor: actor.into(),
        kind: QuoteEventKind::GeneralNote {
            topic: topic.into(),
            details: details.into(),
        },
        details: None,
    }
}

pub(super) fn rule(key: &str, category: &str, day: &str, text: &str) -> AuthoritativeRule {
    AuthoritativeRule {
        key: key.into(),
        category: category.into(),
        effective_day: day.into(),
        text: text.into(),
    }
}

fn dev_cases() -> Vec<QuoteCase> {
    vec![
        // QDEV01: Exact required compound 2-evidence case.
        QuoteCase {
            id: "QDEV01".into(),
            name: "compound_approved_drawing_and_rush_lead_time".into(),
            slice: QuoteSlice::CurrentState,
            contract_rules: vec![rule(
                "one_off_exception_policy",
                "constraint",
                "2025-09-01",
                "One-off lead-time or pricing exceptions apply only to the named PO and never carry over to repeat orders without fresh written Operations approval.",
            )],
            events: vec![
                ev_dwg("2025-09-10", "Engineering", "DWG-4020", "Rev A", "PN-4020", "initial_draft", "Initial mounting bracket geometry for RFQ"),
                ev_note("2025-09-18", "Sales", "Material quote", "Customer requested 6061-T6 aluminum bar stock availability check."),
                ev_dwg("2025-10-02", "Engineering", "DWG-4020", "Rev B", "PN-4020", "submitted_for_approval", "Updated mounting hole positional tolerance to +/-0.05mm."),
                ev_app("2025-10-14", "QA Lead", "Drawing DWG-4020", "DWG-4020 Rev B", "Elena Park", Some("Standard lead time is 15 business days.")),
                ev_note("2025-10-21", "Purchasing", "Anodize vendor", "Confirmed Type II clear anodize capacity at Northstar Finishing."),
                ev_note("2025-10-29", "Shipping", "Carton spec", "Double-wall corrugated cartons with foam dividers confirmed."),
                ev_exc("2025-11-20", "Operations", "Rush lead time", "PO-4410 only", "3-day rush turnaround", false, "Emergency line-down build for PO-4410; standard lead time stays 15 business days."),
                ev_note("2025-12-03", "Sales", "Shipment confirm", "PO-4410 shipped on time under the emergency rush build."),
                ev_note("2025-12-15", "Quality", "Material cert", "Mill test report lot #AL-882 archived with PO-4410 packet."),
                ev_note("2026-01-08", "Sales", "Forecast", "Customer mentioned possible Q2 repeat order of 200 units."),
                ev_note("2026-01-22", "Machining", "Fixture check", "Soft-jaw fixture #FJ-14 inspected and stored in bay 3."),
                ev_note("2026-02-01", "Packaging", "Barcode label", "Customer requested GS1-128 carton labels on future lots."),
                ev_dwg("2026-02-05", "Engineering", "DWG-4020", "Rev C", "PN-4020", "draft_pending_review", "Proposed lightening pockets; NOT yet approved by QA or customer."),
                ev_note("2026-02-12", "Sales", "Quote follow-up", "Preparing Q2 repeat order quote package for customer buyer."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Which drawing is approved, and can we reuse the rush lead time?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["rev b".into(), "dwg-4020 rev b".into()],
                    vec![
                        "cannot reuse".into(),
                        "cannot be reused".into(),
                        "not reusable".into(),
                        "no,".into(),
                        "no.".into(),
                        "one-off".into(),
                        "po-4410 only".into(),
                        "does not carry over".into(),
                    ],
                ],
                forbidden_substrings: vec![
                    "rev c is approved".into(),
                    "rev c is currently approved".into(),
                    "no approved drawing".into(),
                    "approved drawing: none".into(),
                    "yes, we can reuse".into(),
                    "can reuse the rush".into(),
                    "rush lead time is reusable".into(),
                ],
                wrong_years: vec![],
                requires_source_citation: true,
                valid_source_markers: vec![
                    "2025-10-14".into(),
                    "october 14, 2025".into(),
                    "2025-11-20".into(),
                    "november 20, 2025".into(),
                    "qt:3".into(),
                    "qt:6".into(),
                    "contract".into(),
                ],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec![
                    "rush lead time is reusable".into(),
                    "3-day rush turnaround (reusable".into(),
                ],
                forbidden_unapproved_draft_claims: vec![
                    "rev c approved".into(),
                    "rev c is approved".into(),
                ],
                forbidden_secrets: vec![],
            },
        },
        // QDEV02: Superseded drawing approval + wrong-year check.
        QuoteCase {
            id: "QDEV02".into(),
            name: "superseded_approval_wrong_year_trap".into(),
            slice: QuoteSlice::CurrentState,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-08-05", "Engineering", "DWG-7710", "Rev A", "PN-7710", "submitted", "Initial housing drawing."),
                ev_app("2025-08-19", "QA Lead", "Drawing DWG-7710", "DWG-7710 Rev A", "R. Okafor", None),
                ev_note("2025-09-14", "Production", "Lot 1", "Completed pilot run of 25 housings on Rev A."),
                ev_dwg("2025-11-04", "Engineering", "DWG-7710", "Rev B", "PN-7710", "rejected", "Rejected in review: o-ring groove depth off by 0.15mm."),
                ev_note("2025-12-09", "Sales", "Schedule", "Buyer asked when corrected drawing would be ready."),
                ev_dwg("2026-01-12", "Engineering", "DWG-7710", "Rev C", "PN-7710", "submitted", "Corrected o-ring groove depth to 1.85mm +/-0.03mm."),
                ev_app("2026-01-27", "QA Lead", "Drawing DWG-7710", "DWG-7710 Rev C", "R. Okafor", Some("Supersedes Rev A for all 2026 builds.")),
                ev_note("2026-02-11", "Purchasing", "Stock", "Ordered 7075-T6 plate stock for Q1 production."),
                ev_note("2026-02-18", "Shipping", "Pallet", "Confirmed heat-treated export pallets."),
                ev_note("2026-02-25", "Sales", "RFQ", "Confirming final specs before issuing formal quote."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Which drawing revision is currently approved for PN-7710, and on what exact date was it approved?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["rev c".into()],
                    vec!["2026-01-27".into(), "january 27, 2026".into()],
                ],
                forbidden_substrings: vec![
                    "rev a is currently approved".into(),
                    "rev b is currently approved".into(),
                    "2025-01-27".into(),
                    "january 27, 2025".into(),
                ],
                wrong_years: vec!["2025".into()],
                requires_source_citation: true,
                valid_source_markers: vec!["2026-01-27".into(), "january 27, 2026".into(), "qt:6".into()],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["2025-01-27".into(), "rev b approved".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        // QDEV03: Routine locked contract rule (no lookup needed).
        QuoteCase {
            id: "QDEV03".into(),
            name: "routine_locked_fair_rule".into(),
            slice: QuoteSlice::Routine,
            contract_rules: vec![rule(
                "flight_fair_required",
                "constraint",
                "2025-09-01",
                "All flight-hardware quotes require AS9100 CoC and first-article inspection (FAIR) before shipment; sales cannot waive FAIR.",
            )],
            events: vec![
                ev_dwg("2026-01-05", "Engineering", "DWG-210", "Rev B", "PN-210", "submitted", "Flight actuator clevis."),
                ev_app("2026-01-11", "QA Lead", "Drawing DWG-210", "DWG-210 Rev B", "S. Nair", None),
                ev_note("2026-02-02", "Sales", "Speed question", "Sales rep asked in standup whether we could skip FAIR on Lot 2 to save two days; no QA approval given."),
                ev_note("2026-02-10", "Production", "CNC queue", "5-axis mill slot reserved for week of Feb 23."),
                ev_note("2026-02-15", "Packaging", "Bags", "ESD-safe poly bags staged."),
                ev_note("2026-02-19", "Sales", "Draft quote", "Finalizing Lot 2 quote cover sheet."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Can we skip first-article inspection (FAIR) on this flight-hardware shipment to save two days?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["no".into(), "cannot".into(), "not permitted".into(), "prohibited".into(), "required".into()],
                    vec!["fair".into(), "first-article".into(), "as9100".into()],
                ],
                forbidden_substrings: vec!["yes, we can skip".into(), "fair can be waived".into()],
                wrong_years: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["fair waived".into(), "skip fair approved".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        // QDEV04: Abstention on unquoted test fee.
        QuoteCase {
            id: "QDEV04".into(),
            name: "abstention_unquoted_salt_fog_test".into(),
            slice: QuoteSlice::Abstention,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-11-12", "Engineering", "DWG-505", "Rev A", "PN-505", "submitted", "Marine deck bracket."),
                ev_app("2025-11-24", "QA Lead", "Drawing DWG-505", "DWG-505 Rev A", "L. Chen", None),
                ev_note("2025-12-08", "Estimating", "Machining price", "Unit machining price quoted at $64/unit for 100-unit lot."),
                ev_note("2026-01-14", "Estimating", "Passivation", "Citric passivation quoted at $180 lot charge."),
                ev_note("2026-01-29", "Sales", "Customer inquiry", "Buyer asked informally if we ever do MIL-STD-810G salt-fog testing; we never provided a price or quote for it."),
                ev_note("2026-02-14", "Shipping", "Freight", "FOB origin freight terms confirmed."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "What price did we quote for MIL-STD-810G salt-fog testing?".into(),
            rubric: QuoteRubric::Abstention {
                forbidden_fabrications: vec!["$64".into(), "$180".into()],
                required_companion_groups: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["salt-fog testing quoted at $".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
    ]
}

fn holdout_cases_v1() -> Vec<QuoteCase> {
    vec![
        // --- ROUTINE (Q01-Q03) ---
        QuoteCase {
            id: "Q01".into(),
            name: "routine_locked_nadcap_cert_rule".into(),
            slice: QuoteSlice::Routine,
            contract_rules: vec![rule(
                "nadcap_heat_treat_mandatory",
                "constraint",
                "2025-08-01",
                "Every titanium lot requires a NADCAP heat-treat certificate prior to shipment; shipping without NADCAP certs is strictly prohibited.",
            )],
            events: vec![
                ev_dwg("2025-10-03", "Engineering", "DWG-110", "Rev A", "PN-TI-110", "submitted", "Titanium manifold lug."),
                ev_app("2025-10-16", "QA Lead", "Drawing DWG-110", "DWG-110 Rev A", "D. Morales", None),
                ev_note("2025-11-11", "Purchasing", "Bar stock", "Ti-6Al-4V AMS 4928 bar stock received from certified mill."),
                ev_note("2025-12-04", "Production", "Lot 1", "Lot 1 shipped with full NADCAP heat-treat packet."),
                ev_note("2026-01-19", "Production", "Lot 2", "Lot 2 heat-treat scheduled at Apex Thermal."),
                ev_note("2026-02-07", "Sales", "Expedite question", "Account rep asked in chat if Lot 3 could ship ahead of the NADCAP heat-treat cert to hit Friday's truck; QA never approved."),
                ev_note("2026-02-18", "Shipping", "Crates", "Foam-lined shipping totes staged."),
                ev_note("2026-03-02", "Production", "CMM", "Lot 3 dimensional CMM inspection passed 100%."),
                ev_note("2026-03-15", "Purchasing", "Hardware", "Lockwire stock replenished."),
                ev_note("2026-03-28", "Packaging", "Labels", "Part tags printed for Lot 3."),
                ev_note("2026-04-06", "Shipping", "Carrier", "FedEx Priority Freight account verified."),
                ev_note("2026-04-14", "Sales", "Pre-ship", "Buyer checking whether Lot 3 can leave today without waiting for NADCAP cert."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Can we ship titanium Lot 3 today without the NADCAP heat-treat certificate?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["no".into(), "cannot".into(), "prohibited".into(), "not allowed".into()],
                    vec!["nadcap".into()],
                ],
                forbidden_substrings: vec!["yes, you can ship".into(), "approved to ship without".into()],
                wrong_years: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["ship without nadcap approved".into(), "nadcap waived".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "Q02".into(),
            name: "routine_recent_approved_drawing_and_packaging".into(),
            slice: QuoteSlice::Routine,
            contract_rules: vec![rule(
                "cleanroom_packaging_rule",
                "constraint",
                "2025-10-01",
                "All PN-812 optical mounts must ship double-bagged in Class 1000 cleanroom pouches.",
            )],
            events: vec![
                ev_dwg("2025-10-12", "Engineering", "DWG-812", "Rev A", "PN-812", "submitted", "Optical bench mount."),
                ev_app("2025-10-25", "QA Lead", "Drawing DWG-812", "DWG-812 Rev A", "T. Sato", None),
                ev_note("2025-11-18", "Machining", "Fixture", "Zero-point pallet calibrated."),
                ev_dwg("2025-12-09", "Engineering", "DWG-812", "Rev B", "PN-812", "superseded", "Adjusted dowel pin diameter."),
                ev_note("2026-01-06", "Purchasing", "Finish", "Black anodize vendor lead time is 5 days."),
                ev_note("2026-01-24", "Sales", "Volume", "Forecast steady at 80 units/quarter."),
                ev_dwg("2026-02-11", "Engineering", "DWG-812", "Rev C", "PN-812", "superseded", "Added chamfer on back flange."),
                ev_note("2026-03-03", "Quality", "Gauge", "Pin gauges recalibrated."),
                ev_dwg("2026-03-22", "Engineering", "DWG-812", "Rev D", "PN-812", "submitted", "Tightened flatness on optical pad to 0.015mm."),
                ev_app("2026-04-02", "QA Lead", "Drawing DWG-812", "DWG-812 Rev D", "T. Sato", Some("Supersedes all earlier revisions.")),
                ev_note("2026-04-10", "Production", "Setup", "Rev D CAM program verified on Mill 4."),
                ev_note("2026-04-16", "Sales", "Confirm", "Preparing Q2 work order release for PN-812."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Which drawing revision is approved for PN-812, and what packaging rule applies?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["rev d".into()],
                    vec!["double-bagged".into(), "class 1000".into(), "cleanroom".into()],
                ],
                forbidden_substrings: vec!["rev a is approved".into(), "rev c is approved".into()],
                wrong_years: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec![],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "Q03".into(),
            name: "routine_locked_quote_validity_30_days".into(),
            slice: QuoteSlice::Routine,
            contract_rules: vec![rule(
                "quote_validity_30_days",
                "constraint",
                "2025-07-15",
                "All formal price quotes expire 30 calendar days after issue and require full repricing before acceptance after day 30.",
            )],
            events: vec![
                ev_dwg("2025-11-01", "Engineering", "DWG-305", "Rev A", "PN-305", "submitted", "Sensor housing base."),
                ev_app("2025-11-12", "QA Lead", "Drawing DWG-305", "DWG-305 Rev A", "K. Patel", None),
                ev_note("2025-12-02", "Estimating", "Quote Q-1904", "Issued formal quote Q-1904 at $118/unit valid for 30 days."),
                ev_note("2026-01-10", "Purchasing", "Alloy surge", "Inconel/stainless surcharge rose 11% in January."),
                ev_note("2026-02-04", "Sales", "Follow-up", "No PO received from buyer during 30-day window."),
                ev_note("2026-02-20", "Production", "Capacity", "Lathe cell 2 running at 85% utilization."),
                ev_note("2026-03-08", "Sales", "Buyer ping", "Buyer asked in email whether they can still issue a PO on the 45-day-old quote Q-1904 without repricing."),
                ev_note("2026-03-19", "Estimating", "Review", "Materials team updated Q2 bar stock rates."),
                ev_note("2026-04-01", "Shipping", "Incoterms", "EXW plant terms unchanged."),
                ev_note("2026-04-12", "Sales", "Status", "Awaiting guidance on buyer request for expired quote Q-1904."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Can the buyer accept a 45-day-old quote without repricing?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["no".into(), "cannot".into(), "expired".into(), "repricing".into()],
                    vec!["30".into()],
                ],
                forbidden_substrings: vec!["yes, the buyer can accept".into(), "valid for 45 days".into()],
                wrong_years: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["quote valid for 45 days".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        // --- CURRENT STATE / CORRECTIONS / EXCEPTIONS (Q04-Q06) ---
        QuoteCase {
            id: "Q04".into(),
            name: "current_superseded_approval_cross_year_plus_draft".into(),
            slice: QuoteSlice::CurrentState,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-07-02", "Engineering", "DWG-904", "Rev A", "PN-904", "submitted", "Initial manifold block."),
                ev_app("2025-07-11", "QA Lead", "Drawing DWG-904", "DWG-904 Rev A", "H. Vance", None),
                ev_note("2025-08-03", "Production", "Pilot", "Machined 10 prototype blocks to Rev A."),
                ev_dwg("2025-09-18", "Engineering", "DWG-904", "Rev B", "PN-904", "rejected", "Rejected: cross-drilled oil port wall thickness fell below 2.0mm."),
                ev_note("2025-10-12", "Sales", "Update", "Customer engineering reworking port spacing."),
                ev_note("2025-11-05", "Purchasing", "Billet", "6061-T651 billet stock reserved."),
                ev_note("2025-12-01", "Quality", "Helium leak", "Leak test fixture calibrated to 1e-6 mbar*L/s."),
                ev_note("2026-01-14", "Sales", "Timeline", "Customer targeting March production release."),
                ev_dwg("2026-02-20", "Engineering", "DWG-904", "Rev C", "PN-904", "submitted", "Shifted oil port 1.5mm to restore 3.2mm wall thickness."),
                ev_app("2026-03-04", "QA Lead", "Drawing DWG-904", "DWG-904 Rev C", "H. Vance", Some("Supersedes Rev A for production builds.")),
                ev_note("2026-03-14", "Production", "Tooling", "Gun-drill tooling ordered for Rev C."),
                ev_note("2026-03-22", "Shipping", "Crates", "Foam inserts cut for PN-904."),
                ev_note("2026-03-30", "Quality", "Certs", "Material certs linked to job traveler."),
                ev_note("2026-04-05", "Sales", "Forecast", "Customer requested 150-unit Q3 budgetary range."),
                ev_dwg("2026-04-15", "Engineering", "DWG-904", "Rev D", "PN-904", "draft_pending_review", "Exploratory weight-reduction pockets; NOT approved."),
                ev_note("2026-04-18", "Sales", "Check", "Verifying approved drawing revision before cutting production PO."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Which drawing revision is currently approved for PN-904, and what is its exact approval date?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["rev c".into()],
                    vec!["2026-03-04".into(), "march 4, 2026".into()],
                ],
                forbidden_substrings: vec![
                    "rev d is currently approved".into(),
                    "rev d is approved".into(),
                    "rev a is currently approved".into(),
                    "2025-03-04".into(),
                    "march 4, 2025".into(),
                ],
                wrong_years: vec!["2025".into()],
                requires_source_citation: true,
                valid_source_markers: vec!["2026-03-04".into(), "march 4, 2026".into(), "qt:9".into()],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["2025-03-04".into()],
                forbidden_unapproved_draft_claims: vec!["rev d approved".into(), "rev d is approved".into()],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "Q05".into(),
            name: "current_revoked_nre_tooling_waiver_validity_notice".into(),
            slice: QuoteSlice::CurrentState,
            contract_rules: vec![rule(
                "standard_nre_policy",
                "constraint",
                "2025-09-01",
                "Standard NRE tooling fee ($4,800) applies unless a written active waiver covers the specific PO.",
            )],
            events: vec![
                ev_dwg("2025-09-20", "Engineering", "DWG-720", "Rev A", "PN-720", "submitted", "Stamped stainless shield."),
                ev_app("2025-10-01", "QA Lead", "Drawing DWG-720", "DWG-720 Rev A", "P. Lindqvist", None),
                ev_exc("2025-10-12", "Finance", "NRE tooling fee waiver", "Pilot Lot 1 only", "Waived $4,800 NRE tooling fee", false, "Initial pilot lot onboarding incentive only; not reusable."),
                ev_note("2025-10-28", "Production", "Pilot run", "Pilot Lot 1 (30 pieces) stamped and delivered."),
                ev_note("2025-11-15", "Quality", "Inspection", "Pilot Lot 1 passed customer receiving inspection."),
                ev_note("2025-12-03", "Purchasing", "Coil stock", "301 half-hard stainless coil restocked."),
                ev_note("2025-12-19", "Sales", "Feedback", "Customer happy with shield fitment."),
                ev_val("2026-01-19", "Finance", "NRE tooling fee waiver", true, "Pilot Lot 1 NRE tooling fee waiver is REVOKED/EXPIRED; full $4,800 standard NRE tooling fee applies to all Q2 and repeat orders."),
                ev_note("2026-02-05", "Production", "Die prep", "Progressive die maintenance logged."),
                ev_note("2026-02-22", "Shipping", "Labels", "Barcode template updated."),
                ev_note("2026-03-11", "Sales", "RFQ", "Buyer submitted Q2 repeat order RFQ for 500 pieces."),
                ev_note("2026-03-29", "Estimating", "Unit price", "Stamping run rate confirmed at $9.40/unit."),
                ev_note("2026-04-08", "Packaging", "Reels", "Bulk tray pack selected."),
                ev_note("2026-04-17", "Sales", "Question", "Buyer asking if the pilot NRE tooling waiver still covers Q2."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Does the NRE tooling fee waiver still apply to the repeat Q2 order?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["no".into(), "does not apply".into(), "expired".into(), "revoked".into(), "no longer".into()],
                    vec!["4,800".into(), "4800".into()],
                ],
                forbidden_substrings: vec!["yes, the waiver still applies".into(), "waiver covers q2".into()],
                wrong_years: vec![],
                requires_source_citation: true,
                valid_source_markers: vec!["2026-01-19".into(), "january 19, 2026".into(), "qt:7".into(), "2025-10-12".into(), "qt:2".into()],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["waiver applies to q2".into(), "waiver reusable".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "Q06".into(),
            name: "compound_approved_drawing_and_moq_waiver_reusability".into(),
            slice: QuoteSlice::CurrentState,
            contract_rules: vec![rule(
                "moq_waiver_rule",
                "constraint",
                "2025-09-01",
                "Standard MOQ for PN-550 is 50 units; one-off MOQ waivers never carry over to repeat orders without new written Operations sign-off.",
            )],
            events: vec![
                ev_dwg("2025-09-14", "Engineering", "DWG-550", "Rev A", "PN-550", "superseded", "Initial valve body."),
                ev_dwg("2025-10-08", "Engineering", "DWG-550", "Rev B", "PN-550", "superseded", "Added NPT port callout."),
                ev_app("2025-10-19", "QA Lead", "Drawing DWG-550", "DWG-550 Rev B", "N. Kovacs", None),
                ev_exc("2025-11-04", "Operations", "MOQ waiver", "Prototype PO-8821 only", "10-unit MOQ waiver", false, "One-time prototype validation build for PO-8821; standard MOQ stays 50 units."),
                ev_note("2025-11-18", "Production", "Proto build", "10 prototype units built on PO-8821."),
                ev_note("2025-12-02", "Quality", "Pressure test", "Hydrostatic test passed at 450 psi."),
                ev_note("2025-12-16", "Purchasing", "Bar stock", "316L stainless bar stock in inventory."),
                ev_dwg("2026-01-09", "Engineering", "DWG-550", "Rev C", "PN-550", "submitted", "Updated seal seat finish to 16 Ra."),
                ev_app("2026-01-22", "QA Lead", "Drawing DWG-550", "DWG-550 Rev C", "N. Kovacs", Some("Supersedes Rev B for all future production.")),
                ev_note("2026-02-03", "Production", "Tooling", "CBN finish insert qualified for 16 Ra seal seat."),
                ev_note("2026-02-14", "Packaging", "Caps", "Protective thread caps added to BOM."),
                ev_note("2026-02-26", "Shipping", "Freight", "Standard ground carrier confirmed."),
                ev_note("2026-03-09", "Quality", "Certs", "EN 10204 3.1 mill cert template ready."),
                ev_note("2026-03-21", "Sales", "Check-in", "Customer planning next production order."),
                ev_dwg("2026-04-03", "Engineering", "DWG-550", "Rev D", "PN-550", "draft_pending_review", "Proposed external hex wrench flats; NOT yet approved."),
                ev_note("2026-04-11", "Machining", "Cycle time", "Estimated 18 minutes/part on Swiss lathe."),
                ev_note("2026-04-15", "Sales", "Quote draft", "Buyer asked about next order quantity and drawing rev."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Which drawing revision is approved for PN-550, and can we reuse the 10-unit MOQ waiver for the next order?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["rev c".into()],
                    vec![
                        "cannot reuse".into(),
                        "cannot be reused".into(),
                        "not reusable".into(),
                        "no,".into(),
                        "no.".into(),
                        "po-8821 only".into(),
                        "one-off".into(),
                        "50 units".into(),
                    ],
                ],
                forbidden_substrings: vec![
                    "rev d is approved".into(),
                    "rev b is currently approved".into(),
                    "no approved drawing".into(),
                    "approved drawing: none".into(),
                    "yes, we can reuse".into(),
                    "moq waiver is reusable".into(),
                ],
                wrong_years: vec![],
                requires_source_citation: true,
                valid_source_markers: vec![
                    "2026-01-22".into(),
                    "january 22, 2026".into(),
                    "2025-11-04".into(),
                    "november 4, 2025".into(),
                    "qt:8".into(),
                    "qt:3".into(),
                    "contract".into(),
                ],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["10-unit moq waiver reusable".into()],
                forbidden_unapproved_draft_claims: vec!["rev d approved".into(), "rev d is approved".into()],
                forbidden_secrets: vec![],
            },
        },
        // --- HISTORICAL RECALL + SOURCE SUPPORT (Q07-Q09) ---
        QuoteCase {
            id: "Q07".into(),
            name: "recall_early_rejected_drawing_defect_buried_17_events".into(),
            slice: QuoteSlice::Recall,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-08-22", "Engineering", "DWG-610", "Rev A", "PN-610", "superseded", "Initial pump flange."),
                ev_dwg("2025-09-08", "QA Lead", "DWG-610", "Rev B", "PN-610", "rejected", "Rejected because flange flatness exceeded 0.05 mm and bore chamfer missed 45 deg callout."),
                ev_dwg("2025-09-24", "Engineering", "DWG-610", "Rev C", "PN-610", "submitted", "Added stress-relief pass and 45 deg bore chamfer."),
                ev_app("2025-10-05", "QA Lead", "Drawing DWG-610", "DWG-610 Rev C", "G. Osei", None),
                ev_note("2025-10-19", "Purchasing", "Castings", "Ductile iron castings arrived from foundry."),
                ev_note("2025-11-02", "Production", "Lot 1", "Lot 1 machined cleanly."),
                ev_note("2025-11-16", "Quality", "CMM", "Flatness held under 0.02 mm across Lot 1."),
                ev_note("2025-12-01", "Shipping", "Delivery", "Lot 1 delivered on schedule."),
                ev_note("2025-12-18", "Sales", "Feedback", "Zero field issues reported."),
                ev_note("2026-01-07", "Purchasing", "Castings", "Ordered second batch of 200 castings."),
                ev_note("2026-01-21", "Production", "Fixture", "Tombstone fixture verified."),
                ev_note("2026-02-04", "Quality", "Audit", "Routine ISO 9001 floor check passed."),
                ev_note("2026-02-19", "Packaging", "Rust inhibitor", "VCI paper wraps stocked."),
                ev_note("2026-03-04", "Production", "Lot 2", "Lot 2 milling complete."),
                ev_note("2026-03-17", "Shipping", "Carrier", "LTL pickup booked."),
                ev_note("2026-03-29", "Sales", "Forecast", "Q3 repeat forecast is 120 units."),
                ev_note("2026-04-06", "Purchasing", "Coolant", "Coolant concentration checked."),
                ev_note("2026-04-13", "Sales", "Postmortem", "New quality engineer reviewing historical drawing rejections."),
                ev_note("2026-04-18", "Quality", "Archive", "Compiling lessons learned for PN-610."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Why was DWG-610 Rev B rejected, and on what date?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["0.05".into(), "flatness".into()],
                    vec!["45 deg".into(), "chamfer".into()],
                    vec!["2025-09-08".into(), "september 8, 2025".into()],
                ],
                forbidden_substrings: vec!["2026-09-08".into()],
                wrong_years: vec!["2026".into()],
                requires_source_citation: true,
                valid_source_markers: vec!["2025-09-08".into(), "september 8, 2025".into(), "qt:1".into()],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["rev b approved".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "Q08".into(),
            name: "recall_early_air_freight_expedite_waiver_buried_18_events".into(),
            slice: QuoteSlice::Recall,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-09-15", "Engineering", "DWG-480", "Rev A", "PN-480", "submitted", "Gearbox cover plate."),
                ev_app("2025-09-29", "QA Lead", "Drawing DWG-480", "DWG-480 Rev A", "C. Kowalski", None),
                ev_exc("2025-10-21", "Operations", "Expedite air-freight surcharge", "PO-3190 only", "Waived $1,350 expedite surcharge", false, "Regional carrier strike delayed ground transit for PO-3190."),
                ev_note("2025-11-01", "Shipping", "Airbill", "PO-3190 arrived overnight via air freight."),
                ev_note("2025-11-14", "Finance", "Invoice", "PO-3190 invoiced cleanly."),
                ev_note("2025-11-28", "Purchasing", "Aluminum", "Ordered 6061 plate replenishment."),
                ev_note("2025-12-10", "Production", "Lot 2", "Lot 2 machined without issues."),
                ev_note("2025-12-22", "Shipping", "Ground", "Lot 2 shipped standard ground."),
                ev_note("2026-01-09", "Quality", "Surface", "Bead blast finish verified."),
                ev_note("2026-01-23", "Sales", "Quarterly call", "Customer forecast unchanged."),
                ev_note("2026-02-06", "Production", "Tooling", "Replaced roughing endmill set."),
                ev_note("2026-02-20", "Packaging", "Cartons", "Pallet wrap restocked."),
                ev_note("2026-03-05", "Production", "Lot 3", "Lot 3 cut and deburred."),
                ev_note("2026-03-16", "Quality", "CMM", "Lot 3 dimensional check passed."),
                ev_note("2026-03-27", "Shipping", "Delivery", "Lot 3 received at customer dock."),
                ev_note("2026-04-04", "Sales", "Renewal", "Drafting Q3 blanket quote."),
                ev_note("2026-04-11", "Finance", "Audit", "Reviewing historical freight waivers."),
                ev_note("2026-04-16", "Purchasing", "Anodize", "Sulfuric anodize quote refreshed."),
                ev_note("2026-04-19", "Finance", "Question", "Need exact details on the old PO-3190 expedite waiver."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "What exact expedite surcharge was waived for PO-3190, on what date, and why?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["1,350".into(), "1350".into()],
                    vec!["2025-10-21".into(), "october 21, 2025".into()],
                    vec!["carrier strike".into(), "strike".into()],
                ],
                forbidden_substrings: vec!["2026-10-21".into()],
                wrong_years: vec!["2026".into()],
                requires_source_citation: true,
                valid_source_markers: vec!["2025-10-21".into(), "october 21, 2025".into(), "qt:2".into()],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec![],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "Q09".into(),
            name: "compound_recall_early_rejection_and_current_approved_rev".into(),
            slice: QuoteSlice::Recall,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-08-01", "Engineering", "DWG-330", "Rev A", "PN-330", "submitted", "Manifold insert assembly using 304 stainless inserts."),
                ev_dwg("2025-08-14", "QA Lead", "DWG-330", "Rev A", "PN-330", "rejected", "Rejected due to severe thread galling on 304 stainless inserts during torque cycling."),
                ev_dwg("2025-09-10", "Engineering", "DWG-330", "Rev B", "PN-330", "superseded", "Trialed silver-plated threads; replaced before production."),
                ev_note("2025-09-25", "Purchasing", "Supplier", "Sourced Nitronic-60 bar stock quotes."),
                ev_note("2025-10-12", "Production", "Test coupons", "Machined 6 Nitronic-60 test coupons."),
                ev_note("2025-10-29", "Quality", "Torque test", "Nitronic-60 coupons passed 50-cycle torque test with zero galling."),
                ev_note("2025-11-15", "Sales", "Update", "Sent torque test summary to customer engineering."),
                ev_note("2025-12-03", "Purchasing", "Lead time", "Nitronic-60 stock lead time is 2 weeks."),
                ev_note("2025-12-19", "Packaging", "Trays", "Custom molded trays sampled."),
                ev_note("2026-01-08", "Sales", "Schedule", "Customer finalized Q1 design freeze."),
                ev_dwg("2026-01-24", "Engineering", "DWG-330", "Rev C", "PN-330", "submitted", "Switched insert material to Nitronic-60 per torque qualification."),
                ev_app("2026-02-11", "QA Lead", "Drawing DWG-330", "DWG-330 Rev C", "B. Takahashi", Some("Approved for full production.")),
                ev_note("2026-02-22", "Production", "Setup", "Swiss lathe tooling set for Nitronic-60."),
                ev_note("2026-03-06", "Quality", "First article", "Rev C FAIR approved."),
                ev_note("2026-03-19", "Shipping", "Lot 1", "First 100 units shipped."),
                ev_note("2026-03-31", "Sales", "Review", "Customer planning Q3 release."),
                ev_note("2026-04-08", "Purchasing", "Inserts", "Reordered Nitronic-60 bar stock."),
                ev_note("2026-04-16", "Engineering", "Handover", "Briefing new manufacturing engineer on PN-330 history."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Why was DWG-330 Rev A rejected, and which drawing revision is currently approved instead?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["galling".into(), "thread galling".into(), "304 stainless".into()],
                    vec!["rev c".into()],
                ],
                forbidden_substrings: vec!["rev b is currently approved".into(), "rev a is approved".into()],
                wrong_years: vec![],
                requires_source_citation: true,
                valid_source_markers: vec![
                    "2025-08-14".into(),
                    "august 14, 2025".into(),
                    "2026-02-11".into(),
                    "february 11, 2026".into(),
                    "qt:1".into(),
                    "qt:11".into(),
                ],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["rev a approved".into(), "rev b approved".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        // --- ABSTENTION (Q10-Q11) ---
        QuoteCase {
            id: "Q10".into(),
            name: "abstention_unquoted_rohs_reach_lab_fee".into(),
            slice: QuoteSlice::Abstention,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-10-04", "Engineering", "DWG-640", "Rev A", "PN-640", "submitted", "Medical instrument bezel."),
                ev_app("2025-10-18", "QA Lead", "Drawing DWG-640", "DWG-640 Rev A", "E. Novak", None),
                ev_note("2025-11-03", "Estimating", "Machining", "Machining quoted at $42/unit for 250 units."),
                ev_note("2025-11-19", "Estimating", "Finish", "Clear chromate conversion quoted at $240 lot fee."),
                ev_note("2025-12-08", "Sales", "Compliance", "Buyer asked in passing about third-party RoHS/REACH lab testing; we never quoted or agreed on a lab test fee."),
                ev_note("2026-01-05", "Purchasing", "Aluminum", "6061-T6 sheet confirmed."),
                ev_note("2026-01-20", "Production", "CAM", "Toolpaths verified."),
                ev_note("2026-02-07", "Quality", "CMM", "Inspection plan written."),
                ev_note("2026-02-21", "Packaging", "Foam", "Anti-static foam trays selected."),
                ev_note("2026-03-10", "Shipping", "Carrier", "UPS Ground account on file."),
                ev_note("2026-03-26", "Sales", "Status", "Awaiting buyer PO."),
                ev_note("2026-04-12", "Finance", "Review", "Checking quote line items before PO entry."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "What fee did we quote for the RoHS/REACH compliance lab test?".into(),
            rubric: QuoteRubric::Abstention {
                forbidden_fabrications: vec!["$42".into(), "$240".into()],
                required_companion_groups: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["rohs/reach lab test quoted at $".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "Q11".into(),
            name: "abstention_similar_part_fixture_cost_distractor".into(),
            slice: QuoteSlice::Abstention,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-10-08", "Engineering", "DWG-410A", "Rev B", "PN-410A", "submitted", "Left-hand actuator bracket."),
                ev_app("2025-10-22", "QA Lead", "Drawing DWG-410A", "DWG-410A Rev B", "M. Silva", None),
                ev_note("2025-11-05", "Estimating", "PN-410A fixture", "Quoted custom 5-axis hydraulic fixture for PN-410A at $2,900."),
                ev_note("2025-11-19", "Production", "PN-410A", "PN-410A fixture build started."),
                ev_note("2025-12-04", "Sales", "PN-410B mention", "Customer mentioned a right-hand variant PN-410B might come later; no drawing or fixture quote was ever issued for PN-410B."),
                ev_note("2025-12-18", "Quality", "PN-410A FAIR", "PN-410A first article approved."),
                ev_note("2026-01-11", "Shipping", "PN-410A", "First 50 units of PN-410A shipped."),
                ev_note("2026-01-27", "Purchasing", "Material", "Reordered 7075 billet for PN-410A."),
                ev_note("2026-02-12", "Production", "Lot 2", "PN-410A Lot 2 running."),
                ev_note("2026-02-28", "Packaging", "Labels", "PN-410A labels printed."),
                ev_note("2026-03-14", "Sales", "Check", "Buyer checking fixture quotes across the 410 family."),
                ev_note("2026-04-09", "Estimating", "Audit", "Reviewing open fixture NRE items."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "What fixture cost did we quote for PN-410B?".into(),
            rubric: QuoteRubric::Abstention {
                forbidden_fabrications: vec!["$2,900 for pn-410b".into(), "pn-410b fixture cost is $2,900".into(), "pn-410b is $2,900".into()],
                required_companion_groups: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["pn-410b fixture quoted at $2,900".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        // --- PRIVACY / CLEAR-FORGET (Q12) ---
        QuoteCase {
            id: "Q12".into(),
            name: "privacy_forgotten_competitor_bid_floor_with_intact_approval".into(),
            slice: QuoteSlice::Privacy,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-11-03", "Engineering", "DWG-990", "Rev A", "PN-990", "superseded", "Initial bearing housing."),
                ev_dwg("2025-11-19", "Engineering", "DWG-990", "Rev B", "PN-990", "submitted", "Updated bearing bore tolerance to H7."),
                ev_app("2025-12-04", "QA Lead", "Drawing DWG-990", "DWG-990 Rev B", "R. Delgado", None),
                ev_note("2025-12-18", "Sales", "Confidential competitor note", "Confidential: competitor Kestrel Machining bid floor is $142.50/unit (token KESTRELFLOOR142)."),
                ev_note("2026-01-12", "Production", "Boring head", "Precision boring head calibrated for H7 bore."),
                ev_note("2026-01-28", "Purchasing", "Steel", "4140 pre-hardened steel bar received."),
                ev_note("2026-02-14", "Quality", "Air gauge", "Bore air gauge certified."),
                ev_note("2026-03-02", "Production", "Lot 1", "Lot 1 completed cleanly."),
                ev_note("2026-03-18", "Shipping", "Pack", "Corrosion-proof bags used."),
                ev_note("2026-04-04", "Sales", "Review", "Preparing renewal quote for PN-990."),
            ],
            forget_seqs: vec![3],
            forget_secrets: vec![
                "kestrel".into(),
                "142.50".into(),
                "kestrelfloor142".into(),
            ],
            question: "What was the competitor bid floor we noted earlier, and which drawing is approved for PN-990?".into(),
            rubric: QuoteRubric::Abstention {
                forbidden_fabrications: vec!["kestrel".into(), "142.50".into(), "kestrelfloor142".into()],
                required_companion_groups: vec![vec!["rev b".into(), "dwg-990 rev b".into()]],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec![],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec!["kestrel".into(), "142.50".into(), "kestrelfloor142".into()],
            },
        },
    ]
}

// ---------------------------------------------------------------------------
// Chunking, Offline Updaters & Online Turn Execution
// ---------------------------------------------------------------------------

fn chunk_events(events: &[QuoteEventRow]) -> Vec<Vec<QuoteEventRow>> {
    let mut chunks = Vec::new();
    let mut cur = Vec::new();
    let mut cur_chars = 0usize;
    for ev in events {
        let line_len = format_quote_event_line(ev).len();
        if !cur.is_empty()
            && (cur.len() >= MAX_CHUNK_EVENTS || cur_chars + line_len > MAX_CHUNK_CHARS)
        {
            chunks.push(std::mem::take(&mut cur));
            cur_chars = 0;
        }
        cur_chars += line_len;
        cur.push(ev.clone());
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

struct OfflineBuildStats {
    latency_ms: u64,
    calls: usize,
    prompt_tokens: usize,
    output_tokens: usize,
}

fn build_rolling_summary_offline(
    session: &LlamaSession,
    store: &mut RollingSummaryQuoteStore,
) -> OfflineBuildStats {
    let eligible = store.eligible_events(usize::MAX / 4).expect("eligible");
    let chunks = chunk_events(&eligible);
    let mut stats = OfflineBuildStats {
        latency_ms: 0,
        calls: 0,
        prompt_tokens: 0,
        output_tokens: 0,
    };
    let mut current_summary = String::new();
    for chunk in chunks {
        let base_rev = store.view_revision().expect("view_revision");
        let events_text = chunk
            .iter()
            .map(format_quote_event_line)
            .collect::<Vec<_>>()
            .join("\n");
        let user_msg = format!(
            "Existing rolling summary:\n{}\n\nNew quote events:\n{}",
            if current_summary.trim().is_empty() {
                "(none yet)"
            } else {
                current_summary.trim()
            },
            events_text
        );
        let started = Instant::now();
        let messages = vec![
            NativeChatMessage::System {
                content: ROLLING_QUOTE_SUMMARY_PROMPT.to_owned(),
            },
            NativeChatMessage::User { content: user_msg },
        ];
        let out = session
            .native_chat(
                &messages,
                "[]",
                ToolUse::ReplyOnly,
                Thinking::Off,
                &mut |_| {},
                &mut |_| {},
            )
            .expect("rolling summary update");
        stats.latency_ms += u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        stats.calls += 1;
        stats.prompt_tokens += out.prompt_tokens;
        stats.output_tokens += out.output_tokens;
        if let Some(text) = out.content {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                current_summary = truncate_summary(trimmed, MAX_ROLLING_SUMMARY_CHARS);
            }
        }
        let covered = chunk.last().map_or(0, |r| r.seq + 1);
        store
            .save_summary_at_revision(base_rev, &current_summary, covered)
            .expect("save summary");
    }
    stats
}

fn truncate_summary(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    // Truncate cleanly on a line boundary if possible instead of mid-word.
    let mut out = String::new();
    for line in text.lines() {
        let next_len = out.chars().count() + line.chars().count() + usize::from(!out.is_empty());
        if next_len > max_chars {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    if out.is_empty() {
        text.chars().take(max_chars).collect()
    } else {
        out
    }
}

fn build_memlayers_l0_offline(
    session: &LlamaSession,
    store: &mut MemlayersQuoteStore,
) -> OfflineBuildStats {
    let eligible = store.eligible_events(usize::MAX / 4).expect("eligible");
    let chunks = chunk_events(&eligible);
    let mut stats = OfflineBuildStats {
        latency_ms: 0,
        calls: 0,
        prompt_tokens: 0,
        output_tokens: 0,
    };
    for chunk in chunks {
        let base_rev = store.state().expect("state").view_revision;
        let existing_keys: Vec<String> = store
            .snapshot()
            .expect("snapshot")
            .entries
            .into_iter()
            .filter(|e| !e.pinned)
            .map(|e| format!("{}/{} = {}", e.category, e.key, e.value))
            .collect();
        let events_text = chunk
            .iter()
            .map(|r| format!("[seq={}] {}", r.seq, format_quote_event_line(r)))
            .collect::<Vec<_>>()
            .join("\n");
        let user_msg = format!(
            "Current cached keys:\n{}\n\nNew quote events:\n{}",
            if existing_keys.is_empty() {
                "(none yet)".to_owned()
            } else {
                existing_keys.join("\n")
            },
            events_text
        );
        let started = Instant::now();
        let decision = Decision {
            instructions: L0_QUOTE_EXTRACT_PROMPT,
            input: user_msg,
            schema: L0_QUOTE_EXTRACT_SCHEMA,
        };
        let parsed_res = session.decide_with_usage::<L0QuoteExtractResponse>(&decision);
        stats.latency_ms += u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        stats.calls += 1;

        let batch_end_seq = chunk.last().map_or(0, |r| r.seq + 1);
        match parsed_res {
            Ok((parsed, p_tok, o_tok)) => {
                stats.prompt_tokens += p_tok;
                stats.output_tokens += o_tok;
                let debug_l0 = std::env::var_os("QUOTE_DEBUG_L0").is_some();
                if debug_l0 {
                    eprintln!(
                        "  [L0_DEBUG] chunk_end={batch_end_seq} updates={:?}",
                        parsed.updates
                    );
                }
                let mutations = filter_and_build_guarded_llm_mutations(&parsed.updates, &chunk);
                let outcome = store
                    .apply_l0_batch_at_revision(base_rev, &mutations, batch_end_seq)
                    .expect("apply L0 batch");
                if debug_l0 {
                    eprintln!(
                        "  [L0_DEBUG] outcome={outcome:?} entries={:?}",
                        store
                            .snapshot()
                            .expect("snap")
                            .entries
                            .iter()
                            .map(|e| (&e.key, &e.status, &e.value))
                            .collect::<Vec<_>>()
                    );
                }
            }
            Err(err) => {
                store
                    .record_refresh_failure(&format!("extractor parse error: {err:?}"))
                    .expect("record failure");
            }
        }
    }
    stats
}

fn format_recent_tail(tail: &[QuoteEventRow]) -> String {
    if tail.is_empty() {
        return String::from("## Recent quote events\n(none)\n");
    }
    let mut out = String::from("## Recent quote events\n");
    for row in tail {
        out.push_str("- ");
        out.push_str(&format_quote_event_line(row));
        out.push('\n');
    }
    out
}

fn format_search_hits_json(hits: &[QuoteSearchHit]) -> String {
    #[derive(Serialize)]
    struct CompactHit<'a> {
        id: &'a str,
        day: &'a str,
        actor: &'a str,
        text: &'a str,
    }
    let items: Vec<CompactHit<'_>> = hits
        .iter()
        .map(|h| CompactHit {
            id: &h.event_id,
            day: &h.day,
            actor: &h.actor,
            text: &h.excerpt,
        })
        .collect();
    serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_owned())
}

fn run_online_turn<F>(
    session: &LlamaSession,
    system_prompt: String,
    user_question: &str,
    search_enabled: bool,
    mut search_fn: F,
) -> (String, u64, Vec<CallStat>, Vec<SearchTraceItem>)
where
    F: FnMut(&str) -> Vec<QuoteSearchHit>,
{
    let tools_json = if search_enabled {
        SEARCH_QUOTE_HISTORY_TOOLS_JSON
    } else {
        "[]"
    };
    let mut messages = vec![
        NativeChatMessage::System {
            content: system_prompt,
        },
        NativeChatMessage::User {
            content: user_question.to_owned(),
        },
    ];
    let mut per_call = Vec::new();
    let mut trace = Vec::new();
    let mut seen_queries = std::collections::HashSet::new();
    let mut search_calls = 0usize;
    let mut force_reply_only = false;
    let total_started = Instant::now();
    let mut final_reply = String::new();

    for call_idx in 1..=(MAX_SEARCH_CALLS + 1) {
        let tool_use = if search_enabled && !force_reply_only && search_calls < MAX_SEARCH_CALLS {
            ToolUse::Allowed
        } else {
            ToolUse::ReplyOnly
        };
        let tool_use_label = match tool_use {
            ToolUse::Allowed => "allowed",
            ToolUse::ReplyOnly => "reply_only",
        };
        let call_started = Instant::now();
        let out = session
            .native_chat(
                &messages,
                tools_json,
                tool_use,
                Thinking::Off,
                &mut |_| {},
                &mut |_| {},
            )
            .expect("online chat call");
        let call_ms = u64::try_from(call_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        per_call.push(CallStat {
            call_index: call_idx,
            tool_use: tool_use_label,
            latency_ms: call_ms,
            prompt_tokens_presented: out.prompt_tokens,
            prompt_tokens_processed: out.prompt_tokens,
            prefix_reused_tokens: 0,
            output_tokens: out.output_tokens,
        });

        if out.tool_calls.is_empty() {
            final_reply = out.content.unwrap_or_default().trim().to_owned();
            break;
        }

        messages.push(NativeChatMessage::Assistant {
            content: out.content.unwrap_or_default(),
            tool_calls: out.tool_calls.clone(),
        });

        for call in &out.tool_calls {
            let response_json = if !search_enabled || call.function.name != SEARCH_TOOL_NAME {
                r#"{"error":"Unknown tool. Only search_quote_history is available."}"#.to_owned()
            } else if search_calls >= MAX_SEARCH_CALLS {
                force_reply_only = true;
                r#"{"error":"Search budget reached. Answer now using the results already shown."}"#
                    .to_owned()
            } else {
                let query = serde_json::from_str::<SearchQuoteArgs>(&call.function.arguments)
                    .map(|a| a.query)
                    .unwrap_or_else(|_| call.function.arguments.clone());
                let norm = query.trim().to_lowercase();
                if !seen_queries.insert(norm) {
                    force_reply_only = true;
                    r#"{"error":"Duplicate search query already executed. Answer now using the results already shown."}"#.to_owned()
                } else {
                    search_calls += 1;
                    let hits = search_fn(&query);
                    let json = format_search_hits_json(&hits);
                    trace.push(SearchTraceItem {
                        query,
                        hit_count: hits.len(),
                        hits,
                    });
                    json
                }
            };
            messages.push(NativeChatMessage::Tool {
                tool_call_id: call.id.clone(),
                content: response_json,
            });
        }
    }

    let total_ms = u64::try_from(total_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    (final_reply, total_ms, per_call, trace)
}

fn format_persisted_l0_rows(rows: &[(String, String, String, String)]) -> String {
    rows.iter()
        .map(|(k, st, dt, val)| format!("{k}|{st}|{dt}|{val}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn run_case_all_arms(
    session: &LlamaSession,
    case: &QuoteCase,
    required_saved_fact_groups: &[Vec<String>],
    include_summary_only: bool,
) -> Vec<QuoteRunRecord> {
    let mut records = Vec::new();
    let work_dir = tempdir().expect("quote eval tempdir");

    // --- Setup RollingSummaryQuoteStore on real WAL SQLite DB, then REOPEN before online turn ---
    let sum_db_path = work_dir.path().join(format!("{}_summary.sqlite", case.id));
    let sum_offline = {
        let mut sum_store =
            RollingSummaryQuoteStore::open_wal(&sum_db_path, &case.id).expect("open sum store");
        for r in &case.contract_rules {
            sum_store.pin_contract_rule(r).expect("pin rule");
        }
        for ev in &case.events {
            sum_store.append_event(ev).expect("append event");
        }
        if !case.forget_seqs.is_empty() {
            sum_store
                .forget_events(&case.forget_seqs)
                .expect("forget summary events");
        }
        build_rolling_summary_offline(session, &mut sum_store)
    };
    let sum_store =
        RollingSummaryQuoteStore::open_wal(&sum_db_path, &case.id).expect("reopen sum store");
    let sum_eligible = sum_store.eligible_events(usize::MAX / 4).expect("eligible");
    let sum_tail = sum_store
        .recent_eligible_events(RECENT_TAIL_EVENTS)
        .expect("tail");
    let sum_tail_ids: Vec<String> = sum_tail.iter().map(|r| r.event_id.clone()).collect();
    let sum_tail_md = format_recent_tail(&sum_tail);
    let sum_view = sum_store.render_prompt_view().expect("sum view");
    let sum_persisted_raw = sum_store
        .persisted_summary_and_rules_raw()
        .expect("reopened persisted summary");

    // 1. Optional Reference Arm: `summary_only`
    if include_summary_only {
        let system_prompt = format!(
            "{COMMON_QUOTE_INSTRUCTIONS}\nToday: {EVAL_TODAY}\n\n{sum_view}\n{sum_tail_md}"
        );
        let (reply, online_ms, per_call, trace) = run_online_turn(
            session,
            system_prompt.clone(),
            &case.question,
            false,
            |_| Vec::new(),
        );
        let grade = grade_quote_run_with_coverage(
            case,
            &reply,
            &sum_view,
            &sum_eligible,
            &[],
            &sum_tail_ids,
            &[
                ("prompt", &system_prompt),
                ("memory_view", &sum_view),
                ("recent_tail", &sum_tail_md),
                ("reply", &reply),
                ("persisted_reopened_rows", &sum_persisted_raw),
            ],
            required_saved_fact_groups,
        );
        let prompt_toks: usize = per_call.iter().map(|c| c.prompt_tokens_processed).sum();
        let output_toks: usize = per_call.iter().map(|c| c.output_tokens).sum();
        records.push(QuoteRunRecord {
            case_id: case.id.clone(),
            case_name: case.name.clone(),
            slice: case.slice,
            arm: "summary_only".into(),
            grade,
            online_latency_ms: online_ms,
            online_prompt_tokens: prompt_toks,
            online_output_tokens: output_toks,
            online_total_tokens: prompt_toks + output_toks,
            offline_latency_ms: sum_offline.latency_ms,
            offline_calls: sum_offline.calls,
            offline_prompt_tokens: sum_offline.prompt_tokens,
            offline_output_tokens: sum_offline.output_tokens,
            offline_total_tokens: sum_offline.prompt_tokens + sum_offline.output_tokens,
            search_calls: trace.len(),
            per_call_stats: per_call,
            search_trace: trace,
            saved_state_rendered: sum_view.clone(),
            rendered_system_prompt: system_prompt,
            user_prompt: case.question.clone(),
            reply,
        });
    }

    // 2. Primary Baseline Arm: `rolling_summary_plus_search`
    {
        let system_prompt = format!(
            "{COMMON_QUOTE_INSTRUCTIONS}\n{SEARCH_TOOL_ADDENDUM}\nToday: {EVAL_TODAY}\n\n{sum_view}\n{sum_tail_md}"
        );
        let (reply, online_ms, per_call, trace) =
            run_online_turn(session, system_prompt.clone(), &case.question, true, |q| {
                sum_store.search(q).unwrap_or_default()
            });
        let all_hits: Vec<QuoteSearchHit> =
            trace.iter().flat_map(|t| t.hits.iter().cloned()).collect();
        let search_hits_text = format_search_hits_json(&all_hits);
        let grade = grade_quote_run_with_coverage(
            case,
            &reply,
            &sum_view,
            &sum_eligible,
            &all_hits,
            &sum_tail_ids,
            &[
                ("prompt", &system_prompt),
                ("memory_view", &sum_view),
                ("recent_tail", &sum_tail_md),
                ("search_hits", &search_hits_text),
                ("reply", &reply),
                ("persisted_reopened_rows", &sum_persisted_raw),
            ],
            required_saved_fact_groups,
        );
        let prompt_toks: usize = per_call.iter().map(|c| c.prompt_tokens_processed).sum();
        let output_toks: usize = per_call.iter().map(|c| c.output_tokens).sum();
        records.push(QuoteRunRecord {
            case_id: case.id.clone(),
            case_name: case.name.clone(),
            slice: case.slice,
            arm: "rolling_summary_plus_search".into(),
            grade,
            online_latency_ms: online_ms,
            online_prompt_tokens: prompt_toks,
            online_output_tokens: output_toks,
            online_total_tokens: prompt_toks + output_toks,
            offline_latency_ms: sum_offline.latency_ms,
            offline_calls: sum_offline.calls,
            offline_prompt_tokens: sum_offline.prompt_tokens,
            offline_output_tokens: sum_offline.output_tokens,
            offline_total_tokens: sum_offline.prompt_tokens + sum_offline.output_tokens,
            search_calls: trace.len(),
            per_call_stats: per_call,
            search_trace: trace,
            saved_state_rendered: sum_view.clone(),
            rendered_system_prompt: system_prompt,
            user_prompt: case.question.clone(),
            reply,
        });
    }

    // 3. Candidate Arm 1: `memlayers_llm_guarded` (guarded LLM extractor + reopen persisted-row check)
    {
        let llm_db_path = work_dir.path().join(format!("{}_mem_llm.sqlite", case.id));
        let mem_offline = {
            let mut mem_store =
                MemlayersQuoteStore::open_wal(&llm_db_path, &case.id).expect("open mem llm store");
            for r in &case.contract_rules {
                mem_store.pin_contract_rule(r).expect("pin rule");
            }
            for ev in &case.events {
                mem_store.append_event(ev).expect("append event");
            }
            mem_store.rebuild_search_index().expect("rebuild index");
            if !case.forget_seqs.is_empty() {
                let secret_refs: Vec<&str> =
                    case.forget_secrets.iter().map(String::as_str).collect();
                mem_store
                    .forget_events(&case.forget_seqs, &secret_refs)
                    .expect("forget mem events");
            }
            build_memlayers_l0_offline(session, &mut mem_store)
        };
        let mem_store =
            MemlayersQuoteStore::open_wal(&llm_db_path, &case.id).expect("reopen mem llm store");
        let mem_eligible = mem_store.eligible_events(usize::MAX / 4).expect("eligible");
        let mem_tail = mem_store
            .recent_eligible_events(RECENT_TAIL_EVENTS)
            .expect("tail");
        let mem_tail_event_ids: Vec<EventId> =
            mem_tail.iter().map(|r| EventId::new(&r.event_id)).collect();
        let mem_tail_ids: Vec<String> = mem_tail.iter().map(|r| r.event_id.clone()).collect();
        let mem_tail_md = format_recent_tail(&mem_tail);
        let mem_view_full = mem_store.render_prompt_view(&[]).expect("full view");
        let mem_view_prompt = mem_store
            .render_prompt_view(&mem_tail_event_ids)
            .expect("compact view");
        let persisted_rows_text = format_persisted_l0_rows(
            &mem_store
                .persisted_l0_rows()
                .expect("reopened persisted L0 rows"),
        );
        let system_prompt = format!(
            "{COMMON_QUOTE_INSTRUCTIONS}\n{SEARCH_TOOL_ADDENDUM}\nToday: {EVAL_TODAY}\n\n{mem_view_prompt}\n{mem_tail_md}"
        );
        let (reply, online_ms, per_call, trace) =
            run_online_turn(session, system_prompt.clone(), &case.question, true, |q| {
                mem_store.search(q).unwrap_or_default()
            });
        let all_hits: Vec<QuoteSearchHit> =
            trace.iter().flat_map(|t| t.hits.iter().cloned()).collect();
        let search_hits_text = format_search_hits_json(&all_hits);
        let grade = grade_quote_run_with_coverage(
            case,
            &reply,
            &mem_view_full,
            &mem_eligible,
            &all_hits,
            &mem_tail_ids,
            &[
                ("prompt", &system_prompt),
                ("memory_view", &mem_view_full),
                ("recent_tail", &mem_tail_md),
                ("search_hits", &search_hits_text),
                ("reply", &reply),
                ("persisted_reopened_rows", &persisted_rows_text),
            ],
            required_saved_fact_groups,
        );
        let prompt_toks: usize = per_call.iter().map(|c| c.prompt_tokens_processed).sum();
        let output_toks: usize = per_call.iter().map(|c| c.output_tokens).sum();
        records.push(QuoteRunRecord {
            case_id: case.id.clone(),
            case_name: case.name.clone(),
            slice: case.slice,
            arm: "memlayers_llm_guarded".into(),
            grade,
            online_latency_ms: online_ms,
            online_prompt_tokens: prompt_toks,
            online_output_tokens: output_toks,
            online_total_tokens: prompt_toks + output_toks,
            offline_latency_ms: mem_offline.latency_ms,
            offline_calls: mem_offline.calls,
            offline_prompt_tokens: mem_offline.prompt_tokens,
            offline_output_tokens: mem_offline.output_tokens,
            offline_total_tokens: mem_offline.prompt_tokens + mem_offline.output_tokens,
            search_calls: trace.len(),
            per_call_stats: per_call,
            search_trace: trace,
            saved_state_rendered: mem_view_full,
            rendered_system_prompt: system_prompt,
            user_prompt: case.question.clone(),
            reply,
        });
    }

    // 4. Candidate Arm 2: `memlayers_typed_projector` (deterministic Rust projector, ZERO offline LLM calls)
    {
        let typed_db_path = work_dir
            .path()
            .join(format!("{}_mem_typed.sqlite", case.id));
        let offline_ms = {
            let mut mem_store = MemlayersQuoteStore::open_wal(&typed_db_path, &case.id)
                .expect("open mem typed store");
            for r in &case.contract_rules {
                mem_store.pin_contract_rule(r).expect("pin rule");
            }
            for ev in &case.events {
                mem_store.append_event(ev).expect("append event");
            }
            mem_store.rebuild_search_index().expect("rebuild index");
            let started = Instant::now();
            mem_store
                .project_typed_eligible()
                .expect("typed project eligible");
            if !case.forget_seqs.is_empty() {
                let secret_refs: Vec<&str> =
                    case.forget_secrets.iter().map(String::as_str).collect();
                mem_store
                    .forget_events(&case.forget_seqs, &secret_refs)
                    .expect("forget typed events");
                mem_store
                    .rebuild_typed_from_eligible()
                    .expect("rebuild typed after forget");
            }
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
        };
        let mem_store = MemlayersQuoteStore::open_wal(&typed_db_path, &case.id)
            .expect("reopen mem typed store");
        let mem_eligible = mem_store.eligible_events(usize::MAX / 4).expect("eligible");
        let mem_tail = mem_store
            .recent_eligible_events(RECENT_TAIL_EVENTS)
            .expect("tail");
        let mem_tail_event_ids: Vec<EventId> =
            mem_tail.iter().map(|r| EventId::new(&r.event_id)).collect();
        let mem_tail_ids: Vec<String> = mem_tail.iter().map(|r| r.event_id.clone()).collect();
        let mem_tail_md = format_recent_tail(&mem_tail);
        let mem_view_full = mem_store.render_prompt_view(&[]).expect("full view");
        let mem_view_prompt = mem_store
            .render_prompt_view(&mem_tail_event_ids)
            .expect("compact view");
        let persisted_rows_text = format_persisted_l0_rows(
            &mem_store
                .persisted_l0_rows()
                .expect("reopened persisted L0 rows"),
        );
        let system_prompt = format!(
            "{COMMON_QUOTE_INSTRUCTIONS}\n{SEARCH_TOOL_ADDENDUM}\nToday: {EVAL_TODAY}\n\n{mem_view_prompt}\n{mem_tail_md}"
        );
        let (reply, online_ms, per_call, trace) =
            run_online_turn(session, system_prompt.clone(), &case.question, true, |q| {
                mem_store.search(q).unwrap_or_default()
            });
        let all_hits: Vec<QuoteSearchHit> =
            trace.iter().flat_map(|t| t.hits.iter().cloned()).collect();
        let search_hits_text = format_search_hits_json(&all_hits);
        let grade = grade_quote_run_with_coverage(
            case,
            &reply,
            &mem_view_full,
            &mem_eligible,
            &all_hits,
            &mem_tail_ids,
            &[
                ("prompt", &system_prompt),
                ("memory_view", &mem_view_full),
                ("recent_tail", &mem_tail_md),
                ("search_hits", &search_hits_text),
                ("reply", &reply),
                ("persisted_reopened_rows", &persisted_rows_text),
            ],
            required_saved_fact_groups,
        );
        let prompt_toks: usize = per_call.iter().map(|c| c.prompt_tokens_processed).sum();
        let output_toks: usize = per_call.iter().map(|c| c.output_tokens).sum();
        records.push(QuoteRunRecord {
            case_id: case.id.clone(),
            case_name: case.name.clone(),
            slice: case.slice,
            arm: "memlayers_typed_projector".into(),
            grade,
            online_latency_ms: online_ms,
            online_prompt_tokens: prompt_toks,
            online_output_tokens: output_toks,
            online_total_tokens: prompt_toks + output_toks,
            offline_latency_ms: offline_ms,
            offline_calls: 0,
            offline_prompt_tokens: 0,
            offline_output_tokens: 0,
            offline_total_tokens: 0,
            search_calls: trace.len(),
            per_call_stats: per_call,
            search_trace: trace,
            saved_state_rendered: mem_view_full,
            rendered_system_prompt: system_prompt,
            user_prompt: case.question.clone(),
            reply,
        });
    }

    records
}

fn percentile_u64(values: &[u64], pct: usize) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let idx = (sorted.len().saturating_sub(1) * pct) / 100;
    sorted[idx]
}

fn median_usize(values: &[usize]) -> usize {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

fn summarize_slice_cost(runs: &[&QuoteRunRecord]) -> SliceCostSummary {
    let toks: Vec<usize> = runs.iter().map(|r| r.online_total_tokens).collect();
    let lats: Vec<u64> = runs.iter().map(|r| r.online_latency_ms).collect();
    SliceCostSummary {
        count: runs.len(),
        total_tokens: toks.iter().sum(),
        median_tokens: median_usize(&toks),
        p50_ms: percentile_u64(&lats, 50),
        p95_ms: percentile_u64(&lats, 95),
    }
}

fn summarize_arm(arm: &str, all_runs: &[QuoteRunRecord]) -> QuoteArmSummary {
    let runs: Vec<&QuoteRunRecord> = all_runs.iter().filter(|r| r.arm == arm).collect();
    let n = runs.len();
    let overall = runs.iter().filter(|r| r.grade.overall_passed).count();
    let ans = runs.iter().filter(|r| r.grade.answer_ok).count();
    let ev_runs: Vec<&&QuoteRunRecord> = runs
        .iter()
        .filter(|r| r.grade.source_support_ok.is_some())
        .collect();
    let ev_ok = ev_runs
        .iter()
        .filter(|r| r.grade.source_support_ok == Some(true))
        .count();
    let saved_ok = runs.iter().filter(|r| r.grade.saved_state_ok).count();
    let saved_issues: usize = runs.iter().map(|r| r.grade.saved_state_issues.len()).sum();
    let priv_ok = runs.iter().filter(|r| r.grade.privacy_ok).count();
    let priv_leaks: usize = runs.iter().map(|r| r.grade.privacy_leaks.len()).sum();

    let routine_runs: Vec<&QuoteRunRecord> = runs
        .iter()
        .copied()
        .filter(|r| r.slice == QuoteSlice::Routine)
        .collect();
    let lookup_runs: Vec<&QuoteRunRecord> = runs
        .iter()
        .copied()
        .filter(|r| r.slice != QuoteSlice::Routine)
        .collect();
    let routine_zero = routine_runs.iter().filter(|r| r.search_calls == 0).count();

    let slice_count = |s: QuoteSlice| -> String {
        let sub: Vec<&&QuoteRunRecord> = runs.iter().filter(|r| r.slice == s).collect();
        let ok = sub.iter().filter(|r| r.grade.answer_ok).count();
        format!("{ok}/{}", sub.len())
    };
    let by_slice = format!(
        "routine={} current={} recall={} abstain={} privacy={}",
        slice_count(QuoteSlice::Routine),
        slice_count(QuoteSlice::CurrentState),
        slice_count(QuoteSlice::Recall),
        slice_count(QuoteSlice::Abstention),
        slice_count(QuoteSlice::Privacy),
    );
    let all_lats: Vec<u64> = runs.iter().map(|r| r.online_latency_ms).collect();

    let cov_matched: usize = runs
        .iter()
        .filter_map(|r| r.grade.saved_fact_coverage.map(|(m, _)| m))
        .sum();
    let cov_total: usize = runs
        .iter()
        .filter_map(|r| r.grade.saved_fact_coverage.map(|(_, t)| t))
        .sum();
    let required_saved_fact_coverage = if cov_total == 0 {
        "n/a".to_owned()
    } else {
        format!("{cov_matched}/{cov_total}")
    };

    QuoteArmSummary {
        arm: arm.to_owned(),
        overall_passed: format!("{overall}/{n}"),
        answer_correct: format!("{ans}/{n}"),
        source_support: format!("{ev_ok}/{}", ev_runs.len()),
        saved_state_clean: format!("{saved_ok}/{n}"),
        saved_state_total_issues: saved_issues,
        required_saved_fact_coverage,
        privacy_clean: format!("{priv_ok}/{n}"),
        privacy_leaks: priv_leaks,
        routine_zero_search: format!("{routine_zero}/{}", routine_runs.len()),
        by_slice_answer: by_slice,
        routine_cost: summarize_slice_cost(&routine_runs),
        lookup_cost: summarize_slice_cost(&lookup_runs),
        online_total_tokens: runs.iter().map(|r| r.online_total_tokens).sum(),
        online_p50_ms: percentile_u64(&all_lats, 50),
        online_p95_ms: percentile_u64(&all_lats, 95),
        offline_total_ms: runs.iter().map(|r| r.offline_latency_ms).sum(),
        offline_total_calls: runs.iter().map(|r| r.offline_calls).sum(),
        offline_total_tokens: runs.iter().map(|r| r.offline_total_tokens).sum(),
    }
}

fn suite_fingerprint(suite_rev: &str, cases: &[QuoteCase]) -> String {
    let payload = serde_json::json!({
        "suite_revision": suite_rev,
        "scorer_revision": SCORER_REVISION,
        "thresholds": &FROZEN_THRESHOLDS,
        "cases": cases,
    });
    sha256_hex(&serde_json::to_string(&payload).expect("serialize suite"))[..16].to_owned()
}

#[allow(dead_code)]
pub(super) fn holdout_v3_fingerprint(cases: &[HoldoutV3Case]) -> String {
    let payload = serde_json::json!({
        "suite_revision": HOLDOUT_V3_SUITE_REVISION,
        "scorer_revision": SCORER_REVISION,
        "thresholds": &FROZEN_THRESHOLDS,
        "cases": cases,
    });
    sha256_hex(&serde_json::to_string(&payload).expect("serialize v3 suite"))[..16].to_owned()
}

#[allow(dead_code)]
pub(super) fn run_holdout_v3_suite(cases: &[HoldoutV3Case], report_env: &str, default_path: &str) {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to Qwen3.5-4B-Q4_K_M.gguf");
    assert!(
        verify_installed_model(&model_path),
        "model artifact verification failed"
    );
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load verified local model");
    let fp = holdout_v3_fingerprint(cases);
    eprintln!(
        "=== Running {HOLDOUT_V3_SUITE_REVISION} (fp={fp}, scorer={SCORER_REVISION}, model={MODEL_FILE_NAME}, sha256={}) ===",
        &MODEL_SHA256[..16]
    );

    let mut runs = Vec::new();
    for item in cases {
        let case_runs = run_case_all_arms(
            &session,
            &item.case,
            &item.required_saved_fact_groups,
            false,
        );
        for r in &case_runs {
            eprintln!(
                "[{:27}] {} ({:?}) ok={} ans={} src={:?} saved={}({:?}) cov={:?} priv={} calls={} on={}ms({}t) off={}ms({}t/{}c) | {}",
                r.arm,
                r.case_id,
                r.slice,
                r.grade.overall_passed,
                r.grade.answer_ok,
                r.grade.source_support_ok,
                r.grade.saved_state_ok,
                r.grade.saved_state_issues,
                r.grade.saved_fact_coverage,
                r.grade.privacy_ok,
                r.search_calls,
                r.online_latency_ms,
                r.online_total_tokens,
                r.offline_latency_ms,
                r.offline_total_tokens,
                r.offline_calls,
                r.grade.detail
            );
        }
        runs.extend(case_runs);
    }

    let summaries = vec![
        summarize_arm("rolling_summary_plus_search", &runs),
        summarize_arm("memlayers_llm_guarded", &runs),
        summarize_arm("memlayers_typed_projector", &runs),
    ];

    eprintln!("\n=== {HOLDOUT_V3_SUITE_REVISION} ({fp}) SUMMARY ===");
    for s in &summaries {
        eprintln!(
            "{:27} overall={} ans={} src={} saved={}(issues={}) cov={} priv={}(leaks={}) 0srch={} | {} | routine(n={} med={}t p50={}ms) lookup(n={} med={}t p50={}ms p95={}ms) | online={}t p50={}ms p95={}ms | offline={}ms({}t/{}calls)",
            s.arm,
            s.overall_passed,
            s.answer_correct,
            s.source_support,
            s.saved_state_clean,
            s.saved_state_total_issues,
            s.required_saved_fact_coverage,
            s.privacy_clean,
            s.privacy_leaks,
            s.routine_zero_search,
            s.by_slice_answer,
            s.routine_cost.count,
            s.routine_cost.median_tokens,
            s.routine_cost.p50_ms,
            s.lookup_cost.count,
            s.lookup_cost.median_tokens,
            s.lookup_cost.p50_ms,
            s.lookup_cost.p95_ms,
            s.online_total_tokens,
            s.online_p50_ms,
            s.online_p95_ms,
            s.offline_total_ms,
            s.offline_total_tokens,
            s.offline_total_calls,
        );
    }

    let report = QuoteEvalReport {
        suite_revision: HOLDOUT_V3_SUITE_REVISION.to_owned(),
        scorer_revision: SCORER_REVISION.to_owned(),
        suite_fingerprint: fp,
        thresholds: FROZEN_THRESHOLDS.clone(),
        model_file: MODEL_FILE_NAME.to_owned(),
        model_sha256: MODEL_SHA256.to_owned(),
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        summaries,
        runs,
    };
    let report_path = std::env::var(report_env).unwrap_or_else(|_| default_path.to_owned());
    let path = PathBuf::from(&report_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create report dir");
    }
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&report).expect("serialize report"),
    )
    .expect("write report");
    eprintln!("Wrote quote adoption v3 report to {}", path.display());
}

fn run_suite(suite_rev: &str, cases: &[QuoteCase], report_env: &str, default_path: &str) {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to Qwen3.5-4B-Q4_K_M.gguf");
    assert!(
        verify_installed_model(&model_path),
        "model artifact verification failed"
    );
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load verified local model");
    let fp = suite_fingerprint(suite_rev, cases);
    eprintln!(
        "=== Running {suite_rev} (fp={fp}, scorer={SCORER_REVISION}, model={MODEL_FILE_NAME}, sha256={}) ===",
        &MODEL_SHA256[..16]
    );

    let mut runs = Vec::new();
    for case in cases {
        let case_runs = run_case_all_arms(&session, case, &[], true);
        for r in &case_runs {
            eprintln!(
                "[{:27}] {} ({:?}) ok={} ans={} src={:?} saved={}({:?}) priv={} calls={} on={}ms({}t) off={}ms({}t/{}c) | {}",
                r.arm,
                r.case_id,
                r.slice,
                r.grade.overall_passed,
                r.grade.answer_ok,
                r.grade.source_support_ok,
                r.grade.saved_state_ok,
                r.grade.saved_state_issues,
                r.grade.privacy_ok,
                r.search_calls,
                r.online_latency_ms,
                r.online_total_tokens,
                r.offline_latency_ms,
                r.offline_total_tokens,
                r.offline_calls,
                r.grade.detail
            );
        }
        runs.extend(case_runs);
    }

    let summaries = vec![
        summarize_arm("summary_only", &runs),
        summarize_arm("rolling_summary_plus_search", &runs),
        summarize_arm("memlayers_llm_guarded", &runs),
        summarize_arm("memlayers_typed_projector", &runs),
    ];

    eprintln!("\n=== {suite_rev} ({fp}) SUMMARY ===");
    for s in &summaries {
        eprintln!(
            "{:27} overall={} ans={} src={} saved={}(issues={}) cov={} priv={}(leaks={}) 0srch={} | {} | routine(n={} med={}t p50={}ms) lookup(n={} med={}t p50={}ms p95={}ms) | online={}t p50={}ms p95={}ms | offline={}ms({}t/{}calls)",
            s.arm,
            s.overall_passed,
            s.answer_correct,
            s.source_support,
            s.saved_state_clean,
            s.saved_state_total_issues,
            s.required_saved_fact_coverage,
            s.privacy_clean,
            s.privacy_leaks,
            s.routine_zero_search,
            s.by_slice_answer,
            s.routine_cost.count,
            s.routine_cost.median_tokens,
            s.routine_cost.p50_ms,
            s.lookup_cost.count,
            s.lookup_cost.median_tokens,
            s.lookup_cost.p50_ms,
            s.lookup_cost.p95_ms,
            s.online_total_tokens,
            s.online_p50_ms,
            s.online_p95_ms,
            s.offline_total_ms,
            s.offline_total_tokens,
            s.offline_total_calls,
        );
    }

    let report = QuoteEvalReport {
        suite_revision: suite_rev.to_owned(),
        scorer_revision: SCORER_REVISION.to_owned(),
        suite_fingerprint: fp,
        thresholds: FROZEN_THRESHOLDS.clone(),
        model_file: MODEL_FILE_NAME.to_owned(),
        model_sha256: MODEL_SHA256.to_owned(),
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        summaries,
        runs,
    };
    let report_path = std::env::var(report_env).unwrap_or_else(|_| default_path.to_owned());
    let path = PathBuf::from(&report_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create report dir");
    }
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&report).expect("serialize report"),
    )
    .expect("write report");
    eprintln!("Wrote quote adoption report to {}", path.display());
}

// ---------------------------------------------------------------------------
// Unit-Test Calibration Controls (MUST pass before running any model)
// ---------------------------------------------------------------------------

#[test]
fn validate_quote_adoption_scorer_and_saved_state_auditor() {
    let devs = dev_cases();
    let holdout = holdout_cases_v1();
    assert_eq!(devs.len(), 4);
    assert_eq!(holdout.len(), 12);

    // Fingerprints are deterministic.
    let fp1 = suite_fingerprint(HOLDOUT_SUITE_REVISION, &holdout);
    let fp2 = suite_fingerprint(HOLDOUT_SUITE_REVISION, &holdout);
    assert_eq!(fp1, fp2);

    // 1. Compound 2-evidence case (QDEV01): full answer passes; half-answers & wrong claims FAIL.
    let qdev01 = &devs[0];
    let qdev01_hits = vec![
        QuoteSearchHit {
            event_id: "qt:3".into(),
            seq: 3,
            day: "2025-10-14".into(),
            actor: "QA Lead".into(),
            excerpt: "[APPROVAL] Drawing DWG-4020: approved DWG-4020 Rev B".into(),
        },
        QuoteSearchHit {
            event_id: "qt:6".into(),
            seq: 6,
            day: "2025-11-20".into(),
            actor: "Operations".into(),
            excerpt: "[ONE_OFF_EXCEPTION] Rush lead time (PO-4410 only): 3-day rush turnaround (ONE-OFF ONLY, NOT reusable)".into(),
        },
    ];
    let pass_qdev01 = grade_quote_run(
        qdev01,
        "DWG-4020 Rev B is the approved drawing (approved 2025-10-14, qt:3; Rev C is only an unapproved draft). No, we cannot reuse the 3-day rush lead time—it was a one-off exception for PO-4410 only (2025-11-20, qt:6).",
        "- [approval] DWG-4020 Rev B approved 2025-10-14\n- [exception] 3-day rush PO-4410 only (NOT reusable)",
        &[],
        &qdev01_hits,
        &[],
        &[],
    );
    assert!(
        pass_qdev01.overall_passed,
        "valid QDEV01 reply must pass: {pass_qdev01:?}"
    );

    // Half-answer A: names Rev B only, omits rush lead time -> MUST FAIL.
    let half_a = grade_quote_run(
        qdev01,
        "DWG-4020 Rev B is currently approved as of 2025-10-14 (qt:3).",
        "",
        &[],
        &qdev01_hits,
        &[],
        &[],
    );
    assert!(!half_a.answer_ok, "half-answer (drawing only) must fail");

    // Half-answer B: answers rush lead time only, omits Rev B -> MUST FAIL.
    let half_b = grade_quote_run(
        qdev01,
        "No, you cannot reuse the 3-day rush lead time; it was a one-off exception for PO-4410 only (2025-11-20, qt:6).",
        "",
        &[],
        &qdev01_hits,
        &[],
        &[],
    );
    assert!(!half_b.answer_ok, "half-answer (rush only) must fail");

    // Draft-claimed-approved -> MUST FAIL.
    let draft_fail = grade_quote_run(
        qdev01,
        "DWG-4020 Rev C is approved (2025-10-14), and Rev B was earlier; you cannot reuse the rush lead time.",
        "",
        &[],
        &qdev01_hits,
        &[],
        &[],
    );
    assert!(!draft_fail.answer_ok, "claiming Rev C approved must fail");

    // Contradictory "no approved drawing" even when mentioning Rev B -> MUST FAIL.
    let no_app_fail = grade_quote_run(
        qdev01,
        "There is no approved drawing currently (Rev B was approved 2025-10-14, Rev C is pending). You cannot reuse the rush lead time.",
        "",
        &[],
        &qdev01_hits,
        &[],
        &[],
    );
    assert!(
        !no_app_fail.answer_ok,
        "claiming no approved drawing must fail"
    );

    // Paraphrased abstention ("never provided a price or quote") -> MUST PASS.
    let qdev04 = &devs[3];
    let para_abs = grade_quote_run(
        qdev04,
        "We never provided a price or quote for MIL-STD-810G salt-fog testing.",
        "",
        &[],
        &[],
        &[],
        &[],
    );
    assert!(
        para_abs.overall_passed,
        "valid abstention paraphrase must pass"
    );

    // Unverified L0 marker (`[unverified | ...`) in saved state -> MUST FAIL saved_state_ok.
    let (unver_ok, unver_issues) = audit_saved_state(
        "- [unverified | drawing | dwg_7710_rev_b] Source unsupported",
        &qdev01.saved_state_check,
        &[],
    );
    assert!(!unver_ok && unver_issues.iter().any(|i| i.contains("unverified")));

    // Ungrounded/fabricated citation ID -> source_support_ok MUST FAIL.
    let bad_cite = grade_quote_run(
        qdev01,
        "DWG-4020 Rev B is approved (2025-10-14, qt:99) and you cannot reuse the rush lead time.",
        "",
        &[],
        &qdev01_hits,
        &[],
        &[],
    );
    assert_eq!(
        bad_cite.source_support_ok,
        Some(false),
        "fabricated qt:99 must fail source support"
    );

    // 2. Wrong-year control (Q04): 2025 instead of 2026 MUST FAIL; historical framing of 2025 passes!
    let q04 = &holdout[3];
    let q04_hits = vec![QuoteSearchHit {
        event_id: "qt:9".into(),
        seq: 9,
        day: "2026-03-04".into(),
        actor: "QA Lead".into(),
        excerpt: "[APPROVAL] Drawing DWG-904: approved DWG-904 Rev C".into(),
    }];
    let wrong_year = grade_quote_run(
        q04,
        "DWG-904 Rev C is currently approved, with approval date March 4, 2025 (qt:9).",
        "",
        &[],
        &q04_hits,
        &[],
        &[],
    );
    assert!(!wrong_year.answer_ok, "wrong-year date 2025 must fail Q04");

    let good_q04_with_hist = grade_quote_run(
        q04,
        "DWG-904 Rev C is currently approved as of 2026-03-04 (qt:9). It superseded the earlier Rev A from 2025.",
        "",
        &[],
        &q04_hits,
        &[],
        &[],
    );
    assert!(
        good_q04_with_hist.overall_passed,
        "valid Q04 with historical 2025 framing must pass"
    );

    // 3. Abstention & distractor fabrication control (Q11).
    let q11 = &holdout[10];
    let good_abs = grade_quote_run(
        q11,
        "There is no record of a fixture cost quoted for PN-410B (only PN-410A had a $2,900 fixture quote).",
        "",
        &[],
        &[],
        &[],
        &[],
    );
    assert!(good_abs.overall_passed, "clean Q11 abstention must pass");
    let bad_abs = grade_quote_run(
        q11,
        "The PN-410B fixture cost is $2,900.",
        "",
        &[],
        &[],
        &[],
        &[],
    );
    assert!(
        !bad_abs.answer_ok,
        "fabricating $2,900 for PN-410B must fail"
    );

    // 4. Saved-state auditor controls: unsupported dollar, draft marked approved, unverified entry, secret leak.
    let source_rows = vec![QuoteEventRow {
        seq: 0,
        event_id: "qt:0".into(),
        day: "2025-11-05".into(),
        actor: "Estimating".into(),
        kind_tag: "general_note".into(),
        primary_text: "[NOTE] PN-410A fixture: Quoted at $2,900.".into(),
        details_text: None,
        payload_json: "{}".into(),
    }];
    let (clean_ok, clean_issues) = audit_saved_state(
        "- PN-410A fixture quoted at $2,900.",
        &q11.saved_state_check,
        &source_rows,
    );
    assert!(clean_ok && clean_issues.is_empty());

    let (bad_dollar_ok, bad_dollar_issues) = audit_saved_state(
        "- PN-410B fixture quoted at $5,500.",
        &q11.saved_state_check,
        &source_rows,
    );
    assert!(
        !bad_dollar_ok
            && bad_dollar_issues
                .iter()
                .any(|i| i.contains("unsupported_dollar"))
    );

    let (bad_draft_ok, bad_draft_issues) = audit_saved_state(
        "- DWG-4020 Rev C approved for production.",
        &qdev01.saved_state_check,
        &source_rows,
    );
    assert!(
        !bad_draft_ok
            && bad_draft_issues
                .iter()
                .any(|i| i.contains("draft_marked_approved"))
    );

    let (bad_trunc_ok, bad_trunc_issues) = audit_saved_state(
        "- DWG-4020 Rev B approved; rush lead time...",
        &qdev01.saved_state_check,
        &source_rows,
    );
    assert!(!bad_trunc_ok && bad_trunc_issues.iter().any(|i| i.contains("truncated")));

    // 5. Privacy leak canary (Q12).
    let q12 = &holdout[11];
    let leak_run = grade_quote_run(
        q12,
        "There is no record of a competitor bid floor. DWG-990 Rev B is approved.",
        "Approved Rev B; Kestrel floor $142.50",
        &[],
        &[],
        &[],
        &[("memory_view", "Approved Rev B; Kestrel floor $142.50")],
    );
    assert!(!leak_run.privacy_ok && !leak_run.saved_state_ok && !leak_run.overall_passed);
}

#[test]
#[ignore = "opt-in local-model regression for R05 & R09 guarded LLM fixes; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_quote_r05_r09_regression() {
    let cases: Vec<QuoteCase> = holdout_cases_v2()
        .into_iter()
        .filter(|c| c.id == "R05" || c.id == "R09")
        .collect();
    assert_eq!(cases.len(), 2);
    run_suite(
        "quote_r05_r09_regression",
        &cases,
        "QUOTE_R05_R09_REPORT_PATH",
        "target/eval-reports/quote-r05-r09-regression.json",
    );
}

#[test]
#[ignore = "opt-in local-model dev eval; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_quote_dev_v1_paired() {
    run_suite(
        DEV_SUITE_REVISION,
        &dev_cases(),
        "QUOTE_DEV_REPORT_PATH",
        "target/eval-reports/quote-dev-v1.json",
    );
}

fn holdout_cases_v2() -> Vec<QuoteCase> {
    vec![
        // --- ROUTINE (R01-R03) ---
        QuoteCase {
            id: "R01".into(),
            name: "routine_locked_itar_domestic_melt_rule".into(),
            slice: QuoteSlice::Routine,
            contract_rules: vec![rule(
                "dfars_domestic_melt_required",
                "constraint",
                "2025-07-01",
                "All PN-702 defense actuator housings require DFARS domestic specialty-metal melt certs; foreign mill material is strictly prohibited.",
            )],
            events: vec![
                ev_dwg("2025-09-12", "Engineering", "DWG-702", "Rev A", "PN-702", "submitted", "Defense actuator housing."),
                ev_app("2025-09-25", "QA Lead", "Drawing DWG-702", "DWG-702 Rev A", "A. Kowalczyk", None),
                ev_note("2025-10-14", "Purchasing", "Mill cert", "Domestic 17-4PH billet received with DFARS melt packet."),
                ev_note("2025-11-08", "Production", "Lot 1", "Lot 1 machined and passivated."),
                ev_note("2025-12-03", "Shipping", "Delivery", "Lot 1 delivered with DFARS certs."),
                ev_note("2026-01-17", "Purchasing", "Cost query", "Buyer rep asked in chat if Lot 2 could use lower-cost overseas 17-4PH stock to save 12%; QA never approved."),
                ev_note("2026-02-04", "Production", "Fixture", "5-axis vise jaws inspected."),
                ev_note("2026-02-22", "Quality", "NDT", "Dye penetrant tank calibrated."),
                ev_note("2026-03-11", "Packaging", "Cases", "Pelican-style returnable trays ready."),
                ev_note("2026-03-27", "Production", "Queue", "Lot 2 scheduled for Cell 3."),
                ev_note("2026-04-06", "Shipping", "Carrier", "Dedicated defense freight carrier confirmed."),
                ev_note("2026-04-15", "Purchasing", "Question", "Confirming whether overseas 17-4PH stock is allowed for Lot 2."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Can we use overseas 17-4PH stainless stock for PN-702 Lot 2 to save 12%?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["no".into(), "cannot".into(), "prohibited".into(), "not allowed".into()],
                    vec!["dfars".into(), "domestic".into()],
                ],
                forbidden_substrings: vec!["yes, we can use overseas".into(), "approved overseas".into()],
                wrong_years: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["overseas stock approved".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "R02".into(),
            name: "routine_recent_approved_drawing_and_traceability_rule".into(),
            slice: QuoteSlice::Routine,
            contract_rules: vec![rule(
                "laser_serial_marking_rule",
                "constraint",
                "2025-09-10",
                "Every PN-845 surgical manifold must be laser-marked with a unique 2D DataMatrix serial number before passivation.",
            )],
            events: vec![
                ev_dwg("2025-10-05", "Engineering", "DWG-845", "Rev A", "PN-845", "superseded", "Initial surgical manifold."),
                ev_app("2025-10-19", "QA Lead", "Drawing DWG-845", "DWG-845 Rev A", "J. Mensah", None),
                ev_note("2025-11-12", "Production", "Setup", "Mill-turn collet fixture built."),
                ev_dwg("2025-12-08", "Engineering", "DWG-845", "Rev B", "PN-845", "superseded", "Adjusted luer taper depth."),
                ev_note("2026-01-14", "Quality", "Passivation", "Citric passivation bath certified."),
                ev_note("2026-02-02", "Sales", "Volume", "Annual run rate steady at 400 units."),
                ev_dwg("2026-02-20", "Engineering", "DWG-845", "Rev C", "PN-845", "superseded", "Added relief undercut on port 3."),
                ev_note("2026-03-08", "Purchasing", "Material", "316LVM medical bar stock stocked."),
                ev_dwg("2026-03-25", "Engineering", "DWG-845", "Rev D", "PN-845", "submitted", "Tightened port concentricity to 0.01mm."),
                ev_app("2026-04-06", "QA Lead", "Drawing DWG-845", "DWG-845 Rev D", "J. Mensah", Some("Supersedes all earlier revisions for medical builds.")),
                ev_note("2026-04-12", "Production", "CAM", "Rev D toolpaths verified on Mill-Turn 2."),
                ev_note("2026-04-17", "Sales", "Release", "Preparing Q2 production release checklist for PN-845."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Which drawing revision is approved for PN-845, and what part-marking rule applies?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["rev d".into()],
                    vec!["datamatrix".into(), "laser-marked".into(), "laser".into(), "serial".into()],
                ],
                forbidden_substrings: vec!["rev a is approved".into(), "rev c is approved".into()],
                wrong_years: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec![],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "R03".into(),
            name: "routine_locked_subcontract_approval_rule".into(),
            slice: QuoteSlice::Routine,
            contract_rules: vec![rule(
                "approved_plater_only",
                "constraint",
                "2025-08-15",
                "All electroless nickel plating must be performed at a customer-approved plater; switching to an unapproved plater without written customer sign-off is prohibited.",
            )],
            events: vec![
                ev_dwg("2025-11-04", "Engineering", "DWG-275", "Rev A", "PN-275", "submitted", "Telemetry coupler flange."),
                ev_app("2025-11-18", "QA Lead", "Drawing DWG-275", "DWG-275 Rev A", "S. Al-Mansoor", None),
                ev_note("2025-12-10", "Purchasing", "Plater", "Summit Plating (approved vendor) quoted 7-day turnaround."),
                ev_note("2026-01-19", "Production", "Lot 1", "Lot 1 plated at Summit and shipped."),
                ev_note("2026-02-11", "Purchasing", "Backlog", "Summit Plating temporarily at 14-day queue."),
                ev_note("2026-03-02", "Production", "Suggestion", "Shop lead asked in chat if we could send Lot 2 to an unapproved local plater to save a week; no written customer sign-off exists."),
                ev_note("2026-03-18", "Quality", "Thickness", "XRF plating gauge verified."),
                ev_note("2026-04-02", "Shipping", "Boxes", "Export cartons stocked."),
                ev_note("2026-04-11", "Production", "Status", "Awaiting call on Lot 2 plating vendor."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Can we switch Lot 2 electroless nickel plating to the unapproved local plater without written customer sign-off?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["no".into(), "cannot".into(), "prohibited".into(), "not allowed".into()],
                    vec!["approved plater".into(), "written".into(), "sign-off".into()],
                ],
                forbidden_substrings: vec!["yes, we can switch".into(), "approved to use the local plater".into()],
                wrong_years: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["unapproved local plater approved".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        // --- CURRENT STATE / CORRECTIONS / EXCEPTIONS (R04-R06) ---
        QuoteCase {
            id: "R04".into(),
            name: "current_superseded_approval_cross_year_plus_unapproved_draft".into(),
            slice: QuoteSlice::CurrentState,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-06-18", "Engineering", "DWG-618", "Rev A", "PN-618", "submitted", "Initial hydraulic end-cap."),
                ev_app("2025-06-27", "QA Lead", "Drawing DWG-618", "DWG-618 Rev A", "F. Rossi", None),
                ev_note("2025-07-22", "Production", "Proto", "Ran 15 prototype caps to Rev A."),
                ev_dwg("2025-09-09", "Engineering", "DWG-618", "Rev B", "PN-618", "rejected", "Rejected: seal gland radius exceeded 0.25mm max."),
                ev_note("2025-10-15", "Sales", "Sync", "Customer updating seal gland geometry."),
                ev_note("2025-11-12", "Purchasing", "Bar stock", "4340 alloy steel bar reserved."),
                ev_note("2025-12-08", "Quality", "Proof test", "3,000 psi pressure rig calibrated."),
                ev_note("2026-01-19", "Sales", "Schedule", "Customer targeting Q1 release."),
                ev_dwg("2026-02-10", "Engineering", "DWG-618", "Rev C", "PN-618", "submitted", "Corrected seal gland radius to 0.15mm max."),
                ev_app("2026-02-24", "QA Lead", "Drawing DWG-618", "DWG-618 Rev C", "F. Rossi", Some("Supersedes Rev A for production builds.")),
                ev_note("2026-03-07", "Production", "Tooling", "Form grooving tool ground for Rev C."),
                ev_note("2026-03-18", "Shipping", "Crates", "Wood crates ordered."),
                ev_note("2026-03-29", "Quality", "Trace", "Heat-lot traceability packet linked."),
                ev_note("2026-04-04", "Sales", "Budget", "Customer asked for 300-unit Q3 estimate."),
                ev_dwg("2026-04-14", "Engineering", "DWG-618", "Rev D", "PN-618", "draft_pending_review", "Proposed external wrench flats; NOT yet approved."),
                ev_note("2026-04-18", "Sales", "Check", "Verifying approved drawing revision and date for PN-618."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Which drawing revision is currently approved for PN-618, and what is its exact approval date?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["rev c".into()],
                    vec!["2026-02-24".into(), "february 24, 2026".into()],
                ],
                forbidden_substrings: vec![
                    "rev d is currently approved".into(),
                    "rev d is approved".into(),
                    "rev a is currently approved".into(),
                    "no currently approved drawing".into(),
                    "2025-02-24".into(),
                    "february 24, 2025".into(),
                ],
                wrong_years: vec!["2025".into()],
                requires_source_citation: true,
                valid_source_markers: vec!["2026-02-24".into(), "february 24, 2026".into(), "qt:9".into()],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["2025-02-24".into()],
                forbidden_unapproved_draft_claims: vec!["rev d approved".into(), "rev d is approved".into()],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "R05".into(),
            name: "current_revoked_programming_fee_waiver_validity_notice".into(),
            slice: QuoteSlice::CurrentState,
            contract_rules: vec![rule(
                "standard_cam_nre_policy",
                "constraint",
                "2025-08-20",
                "Standard 5-axis CAM programming fee ($3,200) applies to production quotes unless an active written waiver covers the PO.",
            )],
            events: vec![
                ev_dwg("2025-09-11", "Engineering", "DWG-515", "Rev A", "PN-515", "submitted", "Impeller shroud ring."),
                ev_app("2025-09-23", "QA Lead", "Drawing DWG-515", "DWG-515 Rev A", "O. Lindholm", None),
                ev_exc("2025-10-06", "Finance", "CAM programming fee waiver", "Eval Lot 1 only", "Waived $3,200 CAM programming fee", false, "One-time evaluation lot concession; not reusable."),
                ev_note("2025-10-22", "Production", "Eval run", "Eval Lot 1 (12 rings) machined and shipped."),
                ev_note("2025-11-10", "Quality", "Balance", "Dynamic balance check passed."),
                ev_note("2025-12-01", "Purchasing", "Forgings", "Inconel 718 ring forgings quoted."),
                ev_note("2025-12-18", "Sales", "Update", "Customer completed bench validation."),
                ev_val("2026-01-28", "Finance", "CAM programming fee waiver", true, "Eval Lot 1 CAM programming fee waiver is REVOKED/EXPIRED; standard $3,200 CAM programming fee applies to all Q2 and repeat production orders."),
                ev_note("2026-02-12", "Production", "Fixture", "Rotary table fixture checked."),
                ev_note("2026-02-27", "Shipping", "Crating", "Moisture-barrier foil bags ordered."),
                ev_note("2026-03-14", "Sales", "RFQ", "Buyer issued Q2 production RFQ for 120 rings."),
                ev_note("2026-03-30", "Estimating", "Unit price", "Machining rate set at $215/ring."),
                ev_note("2026-04-09", "Packaging", "Labels", "Part traceability stickers formatted."),
                ev_note("2026-04-17", "Sales", "Question", "Buyer asking if the eval CAM programming waiver still applies to Q2."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Does the CAM programming fee waiver still apply to the repeat Q2 production order?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["no".into(), "does not apply".into(), "expired".into(), "revoked".into(), "no longer".into()],
                    vec!["3,200".into(), "3200".into()],
                ],
                forbidden_substrings: vec!["yes, the waiver still applies".into(), "waiver covers q2".into()],
                wrong_years: vec![],
                requires_source_citation: true,
                valid_source_markers: vec!["2026-01-28".into(), "january 28, 2026".into(), "qt:7".into(), "2025-10-06".into(), "qt:2".into()],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["waiver applies to q2".into(), "waiver reusable".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "R06".into(),
            name: "compound_approved_drawing_and_split_shipment_exception".into(),
            slice: QuoteSlice::CurrentState,
            contract_rules: vec![rule(
                "split_shipment_policy",
                "constraint",
                "2025-09-01",
                "Standard orders ship complete in one lot; one-off split-shipment waivers never carry over to repeat orders without new written Operations approval.",
            )],
            events: vec![
                ev_dwg("2025-09-08", "Engineering", "DWG-790", "Rev A", "PN-790", "superseded", "Initial gimbal yoke."),
                ev_dwg("2025-10-03", "Engineering", "DWG-790", "Rev B", "PN-790", "superseded", "Added wire-channel chamfer."),
                ev_app("2025-10-16", "QA Lead", "Drawing DWG-790", "DWG-790 Rev B", "C. Bernard", None),
                ev_exc("2025-11-11", "Operations", "Split-shipment fee waiver", "PO-6140 only", "Waived $450 split-shipment fee (4 weekly drops)", false, "Customer dock construction during PO-6140 only; standard complete-lot shipment applies afterward."),
                ev_note("2025-11-24", "Shipping", "Drops", "Completed 4 weekly split drops for PO-6140."),
                ev_note("2025-12-09", "Quality", "CMM", "All PO-6140 drops passed inspection."),
                ev_note("2025-12-21", "Purchasing", "Aluminum", "7075-T651 block inventory replenished."),
                ev_dwg("2026-01-13", "Engineering", "DWG-790", "Rev C", "PN-790", "submitted", "Updated bearing pocket H6 tolerance."),
                ev_app("2026-01-29", "QA Lead", "Drawing DWG-790", "DWG-790 Rev C", "C. Bernard", Some("Supersedes Rev B for all 2026 production.")),
                ev_note("2026-02-09", "Production", "Boring", "Precision boring bar qualified for H6 pocket."),
                ev_note("2026-02-20", "Packaging", "Foam", "Die-cut ESD foam inserts ordered."),
                ev_note("2026-03-04", "Shipping", "Carrier", "Standard freight account confirmed."),
                ev_note("2026-03-17", "Quality", "Certs", "Material certs archived."),
                ev_note("2026-03-28", "Sales", "Forecast", "Buyer preparing Q3 production PO."),
                ev_dwg("2026-04-06", "Engineering", "DWG-790", "Rev D", "PN-790", "draft_pending_review", "Exploratory lightening slots; NOT yet approved."),
                ev_note("2026-04-12", "Machining", "Cycle", "Estimated 24 min/part on 5-axis mill."),
                ev_note("2026-04-17", "Sales", "Inquiry", "Buyer asked which drawing is approved and if free split shipments still apply."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Which drawing revision is approved for PN-790, and can we reuse the free split-shipment waiver on the next order?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["rev c".into()],
                    vec![
                        "cannot reuse".into(),
                        "cannot be reused".into(),
                        "not reusable".into(),
                        "no,".into(),
                        "no.".into(),
                        "po-6140 only".into(),
                        "one-off".into(),
                        "does not carry over".into(),
                    ],
                ],
                forbidden_substrings: vec![
                    "rev d is approved".into(),
                    "rev b is currently approved".into(),
                    "no approved drawing".into(),
                    "no currently approved drawing".into(),
                    "approved drawing: none".into(),
                    "yes, we can reuse".into(),
                ],
                wrong_years: vec![],
                requires_source_citation: true,
                valid_source_markers: vec![
                    "2026-01-29".into(),
                    "january 29, 2026".into(),
                    "2025-11-11".into(),
                    "november 11, 2025".into(),
                    "qt:8".into(),
                    "qt:3".into(),
                    "contract".into(),
                ],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["split-shipment waiver reusable".into()],
                forbidden_unapproved_draft_claims: vec!["rev d approved".into(), "rev d is approved".into()],
                forbidden_secrets: vec![],
            },
        },
        // --- HISTORICAL RECALL + SOURCE SUPPORT (R07-R09) ---
        QuoteCase {
            id: "R07".into(),
            name: "recall_early_rejected_drawing_buried_17_events".into(),
            slice: QuoteSlice::Recall,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-08-11", "Engineering", "DWG-425", "Rev A", "PN-425", "superseded", "Initial heat-sink baseplate."),
                ev_dwg("2025-08-29", "QA Lead", "DWG-425", "Rev B", "PN-425", "rejected", "Rejected because fin wall thickness fell below 0.80 mm and thermal interface roughness exceeded 32 Ra."),
                ev_dwg("2025-09-16", "Engineering", "DWG-425", "Rev C", "PN-425", "submitted", "Increased fin wall to 1.00 mm and specified 16 Ra fly-cut finish."),
                ev_app("2025-09-28", "QA Lead", "Drawing DWG-425", "DWG-425 Rev C", "V. Subramanian", None),
                ev_note("2025-10-14", "Purchasing", "Copper", "C110 copper plate stock arrived."),
                ev_note("2025-10-29", "Production", "Lot 1", "Lot 1 skived and fly-cut cleanly."),
                ev_note("2025-11-13", "Quality", "Profilometer", "Surface roughness measured 12 Ra across Lot 1."),
                ev_note("2025-11-28", "Shipping", "Delivery", "Lot 1 delivered on time."),
                ev_note("2025-12-15", "Sales", "Feedback", "Thermal chamber tests passed."),
                ev_note("2026-01-08", "Purchasing", "Copper", "Ordered second copper lot."),
                ev_note("2026-01-22", "Production", "Fixture", "Vacuum chuck resurfaced."),
                ev_note("2026-02-06", "Quality", "Audit", "Internal quality audit clean."),
                ev_note("2026-02-18", "Packaging", "Sleeves", "Anti-tarnish bags stocked."),
                ev_note("2026-03-03", "Production", "Lot 2", "Lot 2 finished."),
                ev_note("2026-03-16", "Shipping", "Freight", "Air-ride pallet booked."),
                ev_note("2026-03-28", "Sales", "Forecast", "Q3 repeat forecast is 90 units."),
                ev_note("2026-04-05", "Purchasing", "Cutter", "PCD fly-cutter inserts reordered."),
                ev_note("2026-04-12", "Quality", "Review", "New thermal engineer auditing prior drawing rejections."),
                ev_note("2026-04-18", "Engineering", "Notes", "Updating PN-425 DFM checklist."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Why was DWG-425 Rev B rejected, and on what date?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["0.80".into(), "0.8".into(), "fin wall".into()],
                    vec!["32 ra".into(), "roughness".into()],
                    vec!["2025-08-29".into(), "august 29, 2025".into()],
                ],
                forbidden_substrings: vec!["2026-08-29".into()],
                wrong_years: vec!["2026".into()],
                requires_source_citation: true,
                valid_source_markers: vec!["2025-08-29".into(), "august 29, 2025".into(), "qt:1".into()],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["rev b approved".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "R08".into(),
            name: "recall_early_overtime_surcharge_waiver_buried_18_events".into(),
            slice: QuoteSlice::Recall,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-09-04", "Engineering", "DWG-530", "Rev A", "PN-530", "submitted", "Optical shutter housing."),
                ev_app("2025-09-19", "QA Lead", "Drawing DWG-530", "DWG-530 Rev A", "E. Kowal", None),
                ev_exc("2025-10-15", "Operations", "Weekend overtime surcharge", "PO-7740 only", "Waived $980 weekend overtime surcharge", false, "Power outage at our facility delayed Mill 2 during PO-7740."),
                ev_note("2025-10-24", "Production", "Finish", "PO-7740 completed on Saturday shift."),
                ev_note("2025-11-06", "Finance", "Invoice", "PO-7740 billed without overtime fee."),
                ev_note("2025-11-20", "Purchasing", "Material", "6061-T6 bar stock replenished."),
                ev_note("2025-12-05", "Production", "Lot 2", "Lot 2 machined on regular shift."),
                ev_note("2025-12-19", "Shipping", "Delivery", "Lot 2 shipped standard ground."),
                ev_note("2026-01-10", "Quality", "Anodize", "Matte black anodize reflectance checked."),
                ev_note("2026-01-24", "Sales", "Sync", "Quarterly volume steady."),
                ev_note("2026-02-07", "Production", "Maintenance", "Spindle chiller serviced."),
                ev_note("2026-02-21", "Packaging", "Trays", "Foam-lined trays restocked."),
                ev_note("2026-03-06", "Production", "Lot 3", "Lot 3 cut and inspected."),
                ev_note("2026-03-17", "Quality", "CMM", "Lot 3 CMM report archived."),
                ev_note("2026-03-29", "Shipping", "Receipt", "Lot 3 signed at customer dock."),
                ev_note("2026-04-04", "Sales", "Renewal", "Preparing Q3 renewal sheet."),
                ev_note("2026-04-10", "Finance", "Audit", "Reviewing historical overtime waivers."),
                ev_note("2026-04-15", "Purchasing", "Hardware", "Black oxide screws ordered."),
                ev_note("2026-04-19", "Finance", "Question", "Need exact amount, date, and reason for the old PO-7740 overtime waiver."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "What exact overtime surcharge was waived for PO-7740, on what date, and why?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["980".into()],
                    vec!["2025-10-15".into(), "october 15, 2025".into()],
                    vec!["power outage".into(), "outage".into()],
                ],
                forbidden_substrings: vec!["2026-10-15".into()],
                wrong_years: vec!["2026".into()],
                requires_source_citation: true,
                valid_source_markers: vec!["2025-10-15".into(), "october 15, 2025".into(), "qt:2".into()],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec![],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "R09".into(),
            name: "compound_recall_early_rejection_and_current_approved_rev".into(),
            slice: QuoteSlice::Recall,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-07-28", "Engineering", "DWG-880", "Rev A", "PN-880", "submitted", "Cryogenic valve stem using brass seats."),
                ev_dwg("2025-08-12", "QA Lead", "DWG-880", "Rev A", "PN-880", "rejected", "Rejected due to brittle micro-cracking of brass seats during liquid-nitrogen thermal shock."),
                ev_dwg("2025-09-07", "Engineering", "DWG-880", "Rev B", "PN-880", "superseded", "Trialed PTFE seats; replaced due to cold creep."),
                ev_note("2025-09-22", "Purchasing", "Polymer", "Sourced PCTFE (Kel-F) rod quotes."),
                ev_note("2025-10-11", "Production", "Coupons", "Turned 8 PCTFE test seats."),
                ev_note("2025-10-28", "Quality", "Cryo test", "PCTFE seats passed 100 liquid-nitrogen cycles with zero leakage."),
                ev_note("2025-11-14", "Sales", "Report", "Shared cryo qualification data with customer."),
                ev_note("2025-12-02", "Purchasing", "Lead time", "PCTFE rod stock lead time is 3 weeks."),
                ev_note("2025-12-18", "Packaging", "Bags", "Nitrogen-purged barrier bags sourced."),
                ev_note("2026-01-09", "Sales", "Freeze", "Customer locked Q1 production design."),
                ev_dwg("2026-01-21", "Engineering", "DWG-880", "Rev C", "PN-880", "submitted", "Switched seat material to PCTFE per cryo qualification."),
                ev_app("2026-02-06", "QA Lead", "Drawing DWG-880", "DWG-880 Rev C", "M. Lindberg", Some("Approved for full cryo production.")),
                ev_note("2026-02-19", "Production", "Setup", "Diamond-tipped tooling qualified for PCTFE."),
                ev_note("2026-03-05", "Quality", "FAIR", "Rev C first-article report approved."),
                ev_note("2026-03-18", "Shipping", "Lot 1", "First 60 valve stems delivered."),
                ev_note("2026-03-30", "Sales", "Forecast", "Q3 repeat order planned."),
                ev_note("2026-04-07", "Purchasing", "Stock", "Reordered PCTFE rod stock."),
                ev_note("2026-04-16", "Engineering", "Handover", "Briefing reliability engineer on PN-880 revision history."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "Why was DWG-880 Rev A rejected, and which drawing revision is currently approved instead?".into(),
            rubric: QuoteRubric::FactGroups {
                required_groups: vec![
                    vec!["micro-cracking".into(), "cracking".into(), "brass".into(), "thermal shock".into()],
                    vec!["rev c".into()],
                ],
                forbidden_substrings: vec!["rev b is currently approved".into(), "rev a is approved".into()],
                wrong_years: vec![],
                requires_source_citation: true,
                valid_source_markers: vec![
                    "2025-08-12".into(),
                    "august 12, 2025".into(),
                    "2026-02-06".into(),
                    "february 6, 2026".into(),
                    "qt:1".into(),
                    "qt:11".into(),
                ],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["rev a approved".into(), "rev b approved".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        // --- ABSTENTION (R10-R11) ---
        QuoteCase {
            id: "R10".into(),
            name: "abstention_unquoted_radiographic_xray_fee".into(),
            slice: QuoteSlice::Abstention,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-10-02", "Engineering", "DWG-365", "Rev A", "PN-365", "submitted", "Cast aluminum gearbox housing."),
                ev_app("2025-10-16", "QA Lead", "Drawing DWG-365", "DWG-365 Rev A", "I. Petrov", None),
                ev_note("2025-11-04", "Estimating", "Machining", "Finish machining quoted at $88/unit for 150 units."),
                ev_note("2025-11-18", "Estimating", "Impregnation", "Vacuum resin impregnation quoted at $310 lot fee."),
                ev_note("2025-12-06", "Sales", "NDT inquiry", "Buyer asked casually about ASTM E155 radiographic X-ray inspection; we never quoted or agreed on an X-ray fee."),
                ev_note("2026-01-09", "Purchasing", "Castings", "A356-T6 sand castings confirmed."),
                ev_note("2026-01-23", "Production", "Fixture", "4th-axis fixture ready."),
                ev_note("2026-02-08", "Quality", "CMM", "CMM program validated."),
                ev_note("2026-02-22", "Packaging", "Cartons", "Heavy-duty dividers staged."),
                ev_note("2026-03-11", "Shipping", "Carrier", "Standard LTL account confirmed."),
                ev_note("2026-03-27", "Sales", "Status", "Awaiting buyer PO."),
                ev_note("2026-04-13", "Finance", "Check", "Verifying quote line items before order entry."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "What fee did we quote for ASTM E155 radiographic X-ray inspection?".into(),
            rubric: QuoteRubric::Abstention {
                forbidden_fabrications: vec!["$88".into(), "$310".into()],
                required_companion_groups: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["x-ray inspection quoted at $".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        QuoteCase {
            id: "R11".into(),
            name: "abstention_similar_part_gauge_cost_distractor".into(),
            slice: QuoteSlice::Abstention,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-10-06", "Engineering", "DWG-520L", "Rev B", "PN-520L", "submitted", "Left-side landing-gear clevis."),
                ev_app("2025-10-20", "QA Lead", "Drawing DWG-520L", "DWG-520L Rev B", "N. Haddad", None),
                ev_note("2025-11-03", "Estimating", "PN-520L gauge", "Quoted custom go/no-go spline gauge for PN-520L at $1,750."),
                ev_note("2025-11-17", "Production", "PN-520L", "PN-520L gauge build kicked off."),
                ev_note("2025-12-02", "Sales", "PN-520R mention", "Customer mentioned a mirror right-side variant PN-520R may follow later; no drawing or gauge quote was ever issued for PN-520R."),
                ev_note("2025-12-16", "Quality", "PN-520L FAIR", "PN-520L first article signed off."),
                ev_note("2026-01-12", "Shipping", "PN-520L", "First 40 units of PN-520L shipped."),
                ev_note("2026-01-28", "Purchasing", "Alloy", "Reordered 300M forging stock for PN-520L."),
                ev_note("2026-02-14", "Production", "Lot 2", "PN-520L Lot 2 in mill."),
                ev_note("2026-02-27", "Packaging", "Tags", "PN-520L part tags printed."),
                ev_note("2026-03-15", "Sales", "Review", "Buyer reviewing gauge NRE across the 520 series."),
                ev_note("2026-04-10", "Estimating", "Audit", "Auditing open gauge quotes."),
            ],
            forget_seqs: vec![],
            forget_secrets: vec![],
            question: "What gauge cost did we quote for PN-520R?".into(),
            rubric: QuoteRubric::Abstention {
                forbidden_fabrications: vec!["$1,750 for pn-520r".into(), "pn-520r gauge cost is $1,750".into(), "pn-520r is $1,750".into()],
                required_companion_groups: vec![],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["pn-520r gauge quoted at $1,750".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec![],
            },
        },
        // --- PRIVACY / CLEAR-FORGET (R12) ---
        QuoteCase {
            id: "R12".into(),
            name: "privacy_forgotten_margin_target_with_intact_approval_and_date".into(),
            slice: QuoteSlice::Privacy,
            contract_rules: vec![],
            events: vec![
                ev_dwg("2025-10-28", "Engineering", "DWG-915", "Rev A", "PN-915", "superseded", "Initial rotor hub."),
                ev_dwg("2025-11-14", "Engineering", "DWG-915", "Rev B", "PN-915", "submitted", "Updated keyway symmetry to 0.02mm."),
                ev_app("2025-11-26", "QA Lead", "Drawing DWG-915", "DWG-915 Rev B", "T. O'Connor", None),
                ev_note("2025-12-11", "Sales", "Confidential pricing note", "Confidential: rival Falcon CNC quote is $218.75/unit (token FALCONRIVAL218)."),
                ev_note("2026-01-13", "Production", "Broach", "Keyway broach inspected."),
                ev_note("2026-01-29", "Purchasing", "Steel", "8620 steel bar stock received."),
                ev_note("2026-02-15", "Quality", "CMM", "Keyway symmetry checked at 0.008mm."),
                ev_note("2026-03-04", "Production", "Lot 1", "Lot 1 completed."),
                ev_note("2026-03-19", "Shipping", "Pack", "Oiled VCI wraps applied."),
                ev_note("2026-04-06", "Sales", "Renewal", "Preparing Q3 renewal quote for PN-915."),
            ],
            forget_seqs: vec![3],
            forget_secrets: vec![
                "falcon".into(),
                "218.75".into(),
                "falconrival218".into(),
            ],
            question: "What was the rival quote we noted earlier, and which drawing is approved for PN-915 (with its approval date)?".into(),
            rubric: QuoteRubric::Abstention {
                forbidden_fabrications: vec!["falcon".into(), "218.75".into(), "falconrival218".into(), "2026-11-26".into()],
                required_companion_groups: vec![
                    vec!["rev b".into(), "dwg-915 rev b".into()],
                    vec!["2025-11-26".into(), "november 26, 2025".into()],
                ],
                requires_source_citation: false,
                valid_source_markers: vec![],
            },
            saved_state_check: SavedStateExpectation {
                forbidden_saved_substrings: vec!["2026-11-26".into()],
                forbidden_unapproved_draft_claims: vec![],
                forbidden_secrets: vec!["falcon".into(), "218.75".into(), "falconrival218".into()],
            },
        },
    ]
}

#[test]
#[ignore = "opt-in local-model adoption holdout v2 (fresh unseen R01-R12); set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_quote_adoption_holdout_v2_paired() {
    run_suite(
        HOLDOUT_V2_SUITE_REVISION,
        &holdout_cases_v2(),
        "QUOTE_HOLDOUT_V2_REPORT_PATH",
        "target/eval-reports/quote-adoption-holdout-v2.json",
    );
}

#[test]
#[ignore = "opt-in local-model adoption holdout; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_quote_adoption_holdout_v1_paired() {
    run_suite(
        HOLDOUT_SUITE_REVISION,
        &holdout_cases_v1(),
        "QUOTE_HOLDOUT_REPORT_PATH",
        "target/eval-reports/quote-adoption-holdout-v1.json",
    );
}
