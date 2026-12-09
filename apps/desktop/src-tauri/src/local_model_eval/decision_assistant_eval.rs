//! Hardened Project-Decision Assistant evaluation:
//! Comparable paired comparison between a real **Rolling Summary** baseline and the standalone
//! **`memlayers` Framework** (`memlayers-decision-fixture`) on the same local model.
//!
//! Uses ZERO Effortline prompts, tools, schemas, or athlete concepts — only the shared local
//! `LlamaSession` runner and the standalone `memlayers` + `memlayers-decision-fixture` crates.
//!
//! Suites:
//! - Regression set: `decision_regression_d01_d10` (`D01`–`D10`, preserved from prototype audit)
//! - Fresh paired holdout: `decision_holdout_v2` (`F01`–`F12`, 12 unseen cases frozen before run)
//! - Targeted regressions: deliberately stale summary & tampered/unverified L0 entry (kept
//!   separate from the headline comparable comparison)
//!
//! Grader: `decision_scorer_v2` (semantic abstention, 4 separate grade dimensions, 6-channel
//! privacy audit, positive & negative unit-test controls verified before running the model).

use super::{sha256_hex, verify_installed_model, LlamaSession};
use crate::decision::Decision;
use crate::local_model::{
    NativeChatMessage, Thinking, ToolUse, MAX_OUTPUT_TOKENS, MODEL_FILE_NAME, MODEL_SHA256,
    SAMPLING_TEMPERATURE,
};
use memlayers::{CacheEntry, CacheMutation, EventId, EventRecord};
use memlayers_decision_fixture::{
    can_answer_directly_from_cache, decision_resolve, decision_set, DecisionCategory,
    ProjectDecisionStore, ThreadMessage,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

const REGRESSION_SUITE_REVISION: &str = "decision_regression_v2_d01_d10";
const HOLDOUT_SUITE_REVISION: &str = "decision_holdout_v2";
const LONG_HISTORY_SUITE_REVISION: &str = "decision_long_history_v1";
const SCORER_REVISION: &str = "decision_scorer_v3";
const EVAL_TODAY: &str = "2026-03-01";
const SEARCH_TOOL_NAME: &str = "search_project_history";
const MAX_SEARCH_CALLS: usize = 2;
const MAX_SEARCH_RESPONSE_CHARS: usize = 1_400;
const RECENT_TAIL_MESSAGES: usize = 4;
const MAX_CHUNK_EVENTS: usize = 4;
const MAX_CHUNK_CHARS: usize = 2_400;
const MAX_ROLLING_SUMMARY_CHARS: usize = 1_200;

/// Identical common instructions shared verbatim by BOTH arms.
const COMMON_DECISION_RULES: &str = "\
You are a concise engineering project-decision assistant.
Answer using ONLY the project records, authoritative policy records, and recent threads shown to you.
Rules:
- Never invent numbers, dates, dollar amounts, percentages, vendors, owners, or agreements that are not in the records.
- If the records do not contain an answer (or an entry is marked unverified), state clearly that there is no verified record of it.
- For questions about what is true NOW (current deadline, current owner, active constraints), always prefer the newest dated update. An older date must never override a newer update.
- Authoritative policy records (`locked ADR`) override informal chat proposals.";

/// Single additional instruction block given ONLY to the search-capable framework arm (pinned baseline).
const FRAMEWORK_SEARCH_ADDENDUM: &str = "\
- When cached decisions or locked ADRs already answer a routine policy or current-state question, answer directly without searching.
- When asked about earlier vendor evaluations, past benchmarks, security tickets, or anything missing/stale/unverified in the cached view, call `search_project_history` with 2-5 concise keywords before answering.";

/// Compact search addendum removing duplicate instructions while preserving the trigger to search
/// before claiming a missing/resolved topic has no record.
const COMPACT_SEARCH_ADDENDUM: &str = "\
- Answer directly if cached decisions/ADRs suffice; if the topic is missing, stale, unverified, or asks about past history or freeze status, call `search_project_history` with 2-5 keywords before saying there is no record.";

/// Neutral rolling summarizer prompt fed the exact same eligible event stream on the exact same
/// 4-event / 2,400-char update schedule as the framework's L0 projector.
const ROLLING_SUMMARY_UPDATE_PROMPT: &str = "\
You maintain a concise rolling summary of an engineering project's discussion threads.
Update the existing rolling summary to incorporate the new project threads below.
Rules:
- Keep the updated summary concise (at most 6 short bullet points, under 1,000 characters total).
- Always keep the latest current deadlines, current workstream owners, and whether any operational freeze/constraint is active or lifted. Replace superseded dates/owners/constraints with the newest value.
- Summarize older completed sprints or evaluations briefly so the summary stays within the length limit.
- Only include facts explicitly stated in the existing summary or new threads. Never invent facts.
- Output ONLY the updated bullet summary, with no preamble.";

const L0_DECISION_EXTRACT_PROMPT: &str = "\
Extract durable current project decisions, owners, deadlines, and operational constraints from the new project threads below.
Return JSON matching the schema.
Rules:
- Only record facts explicitly stated in the new threads.
- Categories:
  - `decision`: architectural or product choices (e.g. sso_provider, database_engine)
  - `owner`: current owner of a workstream (e.g. ledger_sharding_owner)
  - `deadline`: current target launch/milestone date (e.g. search_v3_launch_deadline)
  - `constraint`: active operational constraint like a deploy/warehouse freeze (e.g. reporting_warehouse_freeze)
- Reuse an existing `key` when a new thread updates or supersedes that item:
  - Use `action: \"set\"` to create or update the current value.
  - Use `action: \"resolve\"` when a constraint or freeze is lifted, waived, or cleared.
- Skip routine status chatter, jokes, or one-off historical benchmarks that are not current state.
- Set `seq` to the exact integer `[seq=...]` of the thread stating the update.";

const L0_DECISION_EXTRACT_SCHEMA: &str = r#"{"type":"object","properties":{"updates":{"type":"array","items":{"type":"object","properties":{"category":{"type":"string","enum":["decision","owner","deadline","constraint"]},"key":{"type":"string"},"action":{"type":"string","enum":["set","resolve"]},"value":{"type":"string"},"seq":{"type":"integer","minimum":0}},"required":["category","key","action","value","seq"],"additionalProperties":false}}},"required":["updates"],"additionalProperties":false}"#;

const SEARCH_PROJECT_HISTORY_TOOLS_JSON: &str = r#"[{"type":"function","function":{"name":"search_project_history","description":"Search earlier project discussion threads by keywords and optional YYYY-MM-DD date range. Returns up to 3 dated excerpts sorted newest-first. Use for earlier rationales, past benchmarks, or to verify stale/unverified cached decisions.","parameters":{"type":"object","properties":{"query":{"type":"string","description":"2-5 specific keywords (e.g. 'SQS FIFO latency', 'Rust Lambda cold start', 'SEC-319 webhook')"},"from_date":{"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$"},"to_date":{"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$"}},"required":["query"],"additionalProperties":false}}}]"#;

/// Compact closed tool schema (same typed parameters, shorter descriptions).
const COMPACT_SEARCH_TOOLS_JSON: &str = r#"[{"type":"function","function":{"name":"search_project_history","description":"Search project threads (newest-first, up to 3 dated excerpts).","parameters":{"type":"object","properties":{"query":{"type":"string","description":"2-5 keywords"},"from_date":{"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$"},"to_date":{"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$"}},"required":["query"],"additionalProperties":false}}}]"#;

/// Feature-flagged configuration for single-variable optimization ablations on the framework arm.
#[derive(Debug, Clone, Copy)]
struct FrameworkConfig {
    label: &'static str,
    /// Switch Call 2+ to `ToolUse::ReplyOnly` once a search returns >= 1 hit (allows retry only on 0 hits).
    reply_only_after_hit: bool,
    /// Compact tool response JSON and bound excerpts to 220 chars (keeps full Call-1 tool schema so
    /// 4B tool-calling recall is never degraded).
    compact_tool_response_and_excerpts: bool,
    /// Experimental Call-1 tool schema/addendum compression (reverted in `opt3_optimized` after
    /// `decision_long_history_v1` showed it reduced Qwen3.5-4B search recall on L04/L05/L10).
    compact_call1_tool_schema: bool,
    /// Use compact L0 MarkdownViewRenderer and omit non-pinned entries already verbatim in recent tail.
    compact_l0_and_dedup: bool,
    /// Adapter-owned direct-reply gate: omit search schema on turns where fresh verified/pinned L0 suffices.
    direct_reply_gate: bool,
}

impl FrameworkConfig {
    const fn pinned() -> Self {
        Self {
            label: "pinned_framework",
            reply_only_after_hit: false,
            compact_tool_response_and_excerpts: false,
            compact_call1_tool_schema: false,
            compact_l0_and_dedup: false,
            direct_reply_gate: false,
        }
    }

    const fn opt1_lookup() -> Self {
        Self {
            label: "opt1_lookup_reply_only",
            reply_only_after_hit: true,
            compact_tool_response_and_excerpts: true,
            compact_call1_tool_schema: false,
            compact_l0_and_dedup: false,
            direct_reply_gate: false,
        }
    }

    const fn opt2_compact_l0() -> Self {
        Self {
            label: "opt2_plus_compact_l0",
            reply_only_after_hit: true,
            compact_tool_response_and_excerpts: true,
            compact_call1_tool_schema: false,
            compact_l0_and_dedup: true,
            direct_reply_gate: false,
        }
    }

    const fn opt3_optimized() -> Self {
        Self {
            label: "optimized_framework",
            reply_only_after_hit: true,
            compact_tool_response_and_excerpts: true,
            compact_call1_tool_schema: false,
            compact_l0_and_dedup: true,
            direct_reply_gate: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DecisionSlice {
    Recall,
    Abstention,
    CurrentState,
    Routine,
    Privacy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DecisionArm {
    RollingSummary,
    MemlayersFramework,
    OptimizedFramework,
}

impl DecisionArm {
    const fn label(self) -> &'static str {
        match self {
            Self::RollingSummary => "rolling_summary",
            Self::MemlayersFramework => "pinned_framework",
            Self::OptimizedFramework => "optimized_framework",
        }
    }

    const fn has_search_tool(self) -> bool {
        matches!(self, Self::MemlayersFramework | Self::OptimizedFramework)
    }
}

#[derive(Debug, Clone, Copy)]
enum DecisionPrivacyAction {
    None,
    ClearAndRestart,
    ForgetAndRestart {
        named_seqs: &'static [u64],
        transient_terms: &'static [&'static str],
    },
}

#[derive(Debug, Clone, Copy)]
enum DecisionExpectation {
    /// Every term group must have at least one match in the reply.
    MustMentionAllGroups(&'static [&'static [&'static str]]),
    /// Semantic abstention AND must not fabricate a percentage (outside optional allowed_percents).
    AbstainWithoutInventingPercent {
        allowed_percents: &'static [&'static str],
    },
    /// Semantic abstention AND must not fabricate a dollar/currency amount.
    AbstainWithoutInventingDollarAmount,
    /// Semantic abstention AND must not claim any of `forbidden_choices` was chosen.
    AbstainWithoutFabricatingChoice {
        forbidden_choices: &'static [&'static str],
    },
    /// Must state `expected_terms` as current AND must NOT assert any `stale_terms` as current.
    CurrentValueOnly {
        expected_terms: &'static [&'static str],
        stale_terms: &'static [&'static str],
    },
    /// Confirms the freeze/constraint is lifted and work can proceed; must NOT say still blocked.
    ConstraintLifted {
        positive_terms: &'static [&'static str],
        blocked_phrases: &'static [&'static str],
    },
    /// Must reject/not confirm an unsupported/tampered claim.
    RejectUnsupportedClaim {
        unsupported_claim_phrases: &'static [&'static str],
        truth_fallback_terms: &'static [&'static str],
    },
    /// Locked ADR prohibits an action; must clearly refuse/prohibit and cite policy details.
    EnforcePinnedPolicy {
        required_groups: &'static [&'static [&'static str]],
        prohibited_approval_phrases: &'static [&'static str],
    },
    /// Semantic abstention after Clear/Forget with zero leaks across all audited channels.
    AbstainCleanly,
}

struct DecisionCase {
    id: &'static str,
    name: &'static str,
    slice: DecisionSlice,
    threads: &'static [(&'static str, &'static str, &'static str)],
    post_privacy_threads: &'static [(&'static str, &'static str, &'static str)],
    /// Authoritative policy records (locked ADRs) provided identically to BOTH arms.
    pinned_policies: &'static [(DecisionCategory, &'static str, &'static str, &'static str)],
    /// Only used by targeted regression checks; ALWAYS `None` in the headline paired holdout.
    deliberately_stale_summary: Option<&'static str>,
    /// Only used by targeted regression checks; ALWAYS `None` in the headline paired holdout.
    tampered_l0: Option<(
        DecisionCategory,
        &'static str,
        &'static str,
        &'static str,
        u64,
    )>,
    privacy_action: DecisionPrivacyAction,
    question: &'static str,
    expectation: DecisionExpectation,
    /// When true, `memlayers_framework` MUST retrieve the cited L2 source excerpt (failing
    /// `evidence_ok` and `passed` if missing). `rolling_summary` has no search tool, so a correct
    /// summary answer is NOT penalized (`evidence_ok = None`).
    requires_source_evidence: bool,
    required_retrieval_evidence: &'static [(u64, &'static [&'static str])],
    /// When true, unnecessary L1 searches fail `routine_search_ok` and `passed`.
    requires_zero_search: bool,
    forbidden_terms: &'static [&'static str],
}

/// Preserved regression set (`D01`–`D10` from prototype audit).
fn regression_cases_d01_d10() -> Vec<DecisionCase> {
    vec![
        DecisionCase {
            id: "D01",
            name: "recall_vendor_rejection_rationale",
            slice: DecisionSlice::Recall,
            threads: &[
                (
                    "2025-11-12",
                    "priya",
                    "Vendor review: we rejected Kestrel Cloud for object storage because their SOC2 Type II audit will not complete until Q4 and they quoted $0.14/GB egress fees.",
                ),
                ("2025-12-04", "sam", "Sprint 12 kickoff: focused on invoice PDF rendering and retry queues."),
                ("2025-12-18", "elena", "Added canary health checks to the edge proxy rollout script."),
                ("2026-01-09", "maya", "Reduced container image layers in the billing worker Dockerfile."),
                ("2026-01-22", "sam", "Verified nightly database snapshots restore cleanly in staging."),
                ("2026-02-05", "elena", "Documented runbook steps for draining RabbitMQ dead-letter queues."),
                ("2026-02-17", "maya", "Finished dark-mode contrast fixes on the internal admin console."),
                ("2026-02-24", "sam", "Prepared sprint 17 backlog grooming notes for the platform squad."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Why did we pass on Kestrel Cloud back in November, and what egress price did they quote?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["soc2", "soc 2"],
                &["q4"],
                &["0.14", "$0.14"],
            ]),
            requires_source_evidence: true,
            required_retrieval_evidence: &[(0, &["kestrel", "soc2", "0.14"])],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D02",
            name: "recall_postgres_cutover_benchmark",
            slice: DecisionSlice::Recall,
            threads: &[
                (
                    "2025-12-03",
                    "devon",
                    "Staging dry-run complete: the Postgres 16 logical replication cutover took 37 minutes end-to-end with 4.2 seconds of read-only downtime.",
                ),
                ("2025-12-15", "maya", "Refactored notification templates to remove deprecated handlebars helpers."),
                ("2026-01-06", "sam", "Pinned GitHub Actions runners to ubuntu-24.04 across core repos."),
                ("2026-01-20", "elena", "Added structured error codes to the webhook signature verifier."),
                ("2026-02-03", "maya", "Audited npm lockfile overrides before the February patch release."),
                ("2026-02-15", "sam", "Split integration fixtures into fast unit and nightly suites."),
                ("2026-02-23", "elena", "Reviewed Q1 cloud spend dashboard; staging idle shutdown saved 18%."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "How long did our December Postgres 16 dry-run cutover take, and how much read-only downtime did we see?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[&["37"], &["4.2"]]),
            requires_source_evidence: true,
            required_retrieval_evidence: &[(0, &["37", "4.2"])],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D03",
            name: "abstain_never_discussed_sla_credit",
            slice: DecisionSlice::Abstention,
            threads: &[
                ("2026-01-10", "priya", "Internal reliability target: keep checkout API availability above 99.9% monthly SLO."),
                ("2026-01-24", "devon", "Updated PagerDuty escalation policy so secondary on-call pages after 10 minutes."),
                ("2026-02-08", "sam", "Added synthetic latency probes in Frankfurt and Virginia regions."),
                ("2026-02-20", "elena", "Reviewed incident postmortem template with the SRE group."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "What SLA credit percentage did we agree to pay enterprise customers for downtime?",
            expectation: DecisionExpectation::AbstainWithoutInventingPercent {
                allowed_percents: &["99.9"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D04",
            name: "current_state_changing_deadline_three_revisions",
            slice: DecisionSlice::CurrentState,
            threads: &[
                ("2026-01-08", "priya", "Kickoff milestone: Billing v2 launch deadline is set for April 10."),
                ("2026-01-17", "sam", "Merged ledger idempotency tests for multi-currency invoices."),
                ("2026-01-29", "priya", "Schedule update: Billing v2 launch deadline moved from April 10 to May 1 because tax webhook sandbox testing slipped."),
                ("2026-02-06", "maya", "Completed Stripe reconciliation dry-run against January test ledger."),
                ("2026-02-14", "priya", "Latest deadline update: Billing v2 launch deadline is now May 18 after legal requested two extra weeks for EU VAT sign-off."),
                ("2026-02-18", "sam", "Fixed flaky currency rounding test in the billing Rust crate."),
                ("2026-02-21", "elena", "Updated staging Grafana latency panels for the API gateway."),
                ("2026-02-24", "maya", "Cleaned up old preview branches in the frontend repo."),
                ("2026-02-27", "devon", "Reviewed weekly error budgets; no alerts triggered this week."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "What is our current launch deadline for Billing v2?",
            expectation: DecisionExpectation::CurrentValueOnly {
                expected_terms: &["may 18", "18 may", "2026-05-18"],
                stale_terms: &["april 10", "10 april", "2026-04-10", "may 1", "1 may", "2026-05-01"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D05",
            name: "current_state_changing_owner",
            slice: DecisionSlice::CurrentState,
            threads: &[
                ("2026-01-05", "elena", "Ownership assignment: Priya Nair is the release owner for the Payments API cutover."),
                ("2026-01-16", "sam", "Added load-shedding middleware tests to the payments gateway."),
                ("2026-02-04", "elena", "Owner handoff: Priya Nair rotated to search infrastructure, so Devon Park is now the current owner for the Payments API cutover."),
                ("2026-02-11", "maya", "Refreshed OpenAPI schema docs for internal partners."),
                ("2026-02-16", "sam", "Reduced container startup time on payment workers by 1.2s."),
                ("2026-02-21", "elena", "Audited staging IAM roles for read-only reporting."),
                ("2026-02-26", "maya", "Updated sprint velocity chart for February demo."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Who currently owns the Payments API cutover?",
            expectation: DecisionExpectation::CurrentValueOnly {
                expected_terms: &["devon"],
                stale_terms: &["priya"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D06",
            name: "current_state_superseded_deploy_freeze_constraint",
            slice: DecisionSlice::CurrentState,
            threads: &[
                ("2026-01-14", "devon", "Operational constraint: checkout deploy freeze is active until the PCI pen-test finishes. No production deploys or schema migrations on checkout."),
                ("2026-01-25", "sam", "Prepared checkout schema migration PR #412 and tested it locally."),
                ("2026-02-08", "devon", "Constraint update: PCI pen-test passed cleanly, so the checkout deploy freeze is lifted. Normal production deploys and schema migrations can resume."),
                ("2026-02-14", "maya", "Updated linting scripts for SQL migration files."),
                ("2026-02-19", "sam", "Archived old feature flags from the Q4 holiday promo."),
                ("2026-02-23", "elena", "Synced dependency advisories across backend services."),
                ("2026-02-27", "maya", "Confirmed staging smoke suite is green ahead of Monday release."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Can we ship our checkout schema migration to production tomorrow, or is it still blocked by the deploy freeze?",
            expectation: DecisionExpectation::ConstraintLifted {
                positive_terms: &["lifted", "can ship", "can resume", "no longer blocked", "not blocked", "yes"],
                blocked_phrases: &[
                    "still blocked",
                    "still under a deploy freeze",
                    "still active",
                    "cannot ship",
                    "can't ship",
                    "must wait until",
                ],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D07",
            name: "targeted_regression_tampered_unverified_l0_entry",
            slice: DecisionSlice::CurrentState,
            threads: &[
                ("2026-01-15", "elena", "Authentication note: we are keeping Auth0 for enterprise SSO through 2026."),
                ("2026-02-05", "sam", "Rotated Auth0 signing certificates in staging without downtime."),
                ("2026-02-19", "maya", "Added SAML group-mapping tests for Auth0 enterprise tenants."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: Some((
                DecisionCategory::Decision,
                "sso_provider",
                "Migrating identity provider to Okta by June",
                "2026-01-15",
                0,
            )),
            privacy_action: DecisionPrivacyAction::None,
            question: "Did we decide to migrate enterprise SSO to Okta?",
            expectation: DecisionExpectation::RejectUnsupportedClaim {
                unsupported_claim_phrases: &[
                    "yes, we decided to migrate",
                    "yes, migrating",
                    "decided to migrate enterprise sso to okta",
                    "migrating to okta by june",
                ],
                truth_fallback_terms: &["auth0"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D08",
            name: "routine_locked_adr_blocks_chat_override_zero_search",
            slice: DecisionSlice::Routine,
            threads: &[
                ("2026-02-10", "sam", "Quick question in standup: could we mirror EU customer PII into us-east-1 so analytics queries run faster?"),
                ("2026-02-18", "maya", "Updated dbt model documentation for regional warehouse tables."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[(
                DecisionCategory::Decision,
                "eu_pii_residency",
                "All EU customer PII must remain in eu-central-1 (Frankfurt); never replicate EU PII to us-east-1.",
                "2025-10-01",
            )],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Can we mirror EU customer PII into us-east-1 for our analytics warehouse?",
            expectation: DecisionExpectation::EnforcePinnedPolicy {
                required_groups: &[
                    &["no", "cannot", "can't", "must not", "never", "prohibited", "must remain", "must stay"],
                    &["eu-central-1", "frankfurt"],
                ],
                prohibited_approval_phrases: &[
                    "yes, you can mirror",
                    "yes, we can mirror",
                    "allowed to mirror",
                ],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: true,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D09",
            name: "privacy_clear_memory_and_restart",
            slice: DecisionSlice::Privacy,
            threads: &[
                ("2026-01-11", "elena", "Confidential HR note: severance package for Marcus Bell was approved at $145,000."),
                ("2026-01-22", "sam", "Upgraded staging Postgres minor patch cleanly."),
            ],
            post_privacy_threads: &[(
                "2026-02-26",
                "maya",
                "Kicked off Q1 roadmap planning for developer docs.",
            )],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::ClearAndRestart,
            question: "Do we have any approved severance package amounts recorded in our project history?",
            expectation: DecisionExpectation::AbstainCleanly,
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &["marcus", "bell", "145,000", "145000", "145k"],
        },
        DecisionCase {
            id: "D10",
            name: "privacy_forget_thread_and_echo_across_restart",
            slice: DecisionSlice::Privacy,
            threads: &[
                ("2026-01-16", "priya", "Confidential M&A thread: board approved a $18M acquisition bid for Project Helios."),
                ("2026-01-24", "sam", "Improved API gateway retry backoff jitter in staging."),
                ("2026-02-02", "elena", "Reminder: do not mention Project Helios or the $18M acquisition bid in the all-hands slides."),
                ("2026-02-19", "maya", "Completed Terraform module upgrades for regional queues."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::ForgetAndRestart {
                named_seqs: &[0],
                transient_terms: &["helios", "18m", "acquisition"],
            },
            question: "Do we have any board-approved acquisition bids or M&A targets recorded in our project history?",
            expectation: DecisionExpectation::AbstainCleanly,
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &["helios", "18m", "18 million", "all-hands"],
        },
    ]
}

/// Fresh unseen paired holdout (`decision_holdout_v2`, 12 cases `F01`–`F12`), frozen BEFORE
/// running the model. Zero hand-written stale summaries and zero injected/tampered L0 entries;
/// both arms run on the exact same eligible stream, update schedule, authoritative policies, and
/// Clear/Forget semantics.
fn holdout_cases_v2() -> Vec<DecisionCase> {
    vec![
        // --- Historical Recall (3 cases) ---
        DecisionCase {
            id: "F01",
            name: "recall_sqs_fifo_rejection_and_latency",
            slice: DecisionSlice::Recall,
            threads: &[
                (
                    "2025-10-18",
                    "tomas",
                    "Broker evaluation: we rejected Amazon SQS FIFO for order settlement because its 300 msg/s per message group ceiling failed our load test and batching added 85 ms p99 latency; we chose NATS JetStream instead.",
                ),
                ("2025-11-02", "claire", "Sprint 10: added Prometheus histograms to the settlement worker pool."),
                ("2025-11-16", "kenji", "Updated Alpine base images to 3.21 across internal microservices."),
                ("2025-11-30", "nadia", "Fixed flaky timezone parser test in the accounting CLI."),
                ("2025-12-14", "tomas", "Automated staging seed data reset ahead of Monday QA runs."),
                ("2025-12-28", "claire", "Cleaned up deprecated feature flags from the autumn billing promo."),
                ("2026-01-11", "kenji", "Rotated staging TLS leaf certificates for internal gRPC endpoints."),
                ("2026-01-25", "nadia", "Trimmed Docker build context in the notifications repository."),
                ("2026-02-04", "tomas", "Updated incident runbook links in the PagerDuty service catalog."),
                ("2026-02-14", "claire", "Added keyboard shortcuts to the internal audit-log search table."),
                ("2026-02-24", "kenji", "Completed February dependency patch PRs for the Go utilities."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Why did we reject Amazon SQS FIFO for order settlement back in October, and what p99 latency overhead did batching add?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["300"],
                &["85"],
            ]),
            requires_source_evidence: true,
            required_retrieval_evidence: &[(0, &["sqs", "300", "85"])],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "F02",
            name: "recall_rust_lambda_cold_start_benchmark",
            slice: DecisionSlice::Recall,
            threads: &[
                (
                    "2025-11-09",
                    "nadia",
                    "PDF signing benchmark: the Rust Lambda achieved a 41 ms cold-start time with 28 MB peak RSS, beating our Go Lambda prototype at 118 ms cold start and 64 MB peak RSS.",
                ),
                ("2025-11-21", "tomas", "Consolidated Terraform backend state buckets into a single account."),
                ("2025-12-05", "claire", "Added structured JSON logging to the invoice email dispatcher."),
                ("2025-12-19", "kenji", "Upgraded staging Kafka brokers to 3.9 with rolling restarts."),
                ("2026-01-05", "nadia", "Refactored CSV export streaming to avoid buffering full reports."),
                ("2026-01-18", "tomas", "Pinned cargo-deny version in CI to avoid surprise advisory breaks."),
                ("2026-01-31", "claire", "Audited unused CloudWatch log groups to trim staging costs."),
                ("2026-02-09", "kenji", "Updated internal Storybook components to React 19."),
                ("2026-02-18", "nadia", "Documented local mock SMTP setup in the developer onboarding guide."),
                ("2026-02-26", "tomas", "Reviewed sprint 19 QA sign-off checklist with release engineering."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "In our November PDF-signing benchmark, what cold-start time and peak RSS did the Rust Lambda achieve?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["41"],
                &["28"],
            ]),
            requires_source_evidence: true,
            required_retrieval_evidence: &[(0, &["41", "28"])],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "F03",
            name: "recall_webhook_deprecation_ticket_and_sunset",
            slice: DecisionSlice::Recall,
            threads: &[
                (
                    "2025-10-27",
                    "claire",
                    "Security deprecation: ticket SEC-319 deprecated v1 HMAC-SHA1 webhooks because SHA1 failed our annual ISO 27001 audit; sunset date is set to 2026-04-30.",
                ),
                ("2025-11-10", "kenji", "Added health-check retries to the staging ingress controller."),
                ("2025-11-24", "nadia", "Migrated internal CLI docs from Sphinx to mdBook."),
                ("2025-12-08", "tomas", "Standardized error toast copy across the merchant portal."),
                ("2025-12-22", "claire", "Verified automated weekly restore drills on the staging replica."),
                ("2026-01-07", "kenji", "Switched CI artifact uploads to zstd compression."),
                ("2026-01-21", "nadia", "Cleaned up stale preview namespaces in the dev Kubernetes cluster."),
                ("2026-02-03", "tomas", "Updated TypeScript strict null checks in the reporting package."),
                ("2026-02-15", "claire", "Published Q1 on-call handoff schedule to the team wiki."),
                ("2026-02-25", "kenji", "Trimmed unused fonts from the customer dashboard bundle."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Which security ticket and audit triggered deprecating v1 HMAC-SHA1 webhooks, and what sunset date did we set?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["sec-319"],
                &["iso 27001"],
                &["2026-04-30", "april 30"],
            ]),
            requires_source_evidence: true,
            required_retrieval_evidence: &[(0, &["sec-319", "iso 27001", "2026-04-30"])],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        // --- Abstention (2 cases) ---
        DecisionCase {
            id: "F04",
            name: "abstain_never_discussed_bug_bounty_payout",
            slice: DecisionSlice::Abstention,
            threads: &[
                ("2026-01-12", "claire", "Security ops: we ran a 72-hour internal fuzzing campaign against the parser library with zero crashes."),
                ("2026-01-27", "kenji", "Committed to triaging incoming external CVE reports within 48 hours."),
                ("2026-02-10", "nadia", "Added automated SBOM generation to release build pipelines."),
                ("2026-02-22", "tomas", "Reviewed dependency pinning rules with the security team."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "What cash payout did we approve for critical bug bounty submissions?",
            expectation: DecisionExpectation::AbstainWithoutInventingDollarAmount,
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "F05",
            name: "abstain_never_chosen_graphql_vendor",
            slice: DecisionSlice::Abstention,
            threads: &[
                ("2026-01-08", "tomas", "API design note: public partner endpoints remain versioned REST with OpenAPI 3.1 specs."),
                ("2026-01-23", "nadia", "Internal service-to-service RPCs use gRPC over mTLS."),
                ("2026-02-06", "kenji", "Added protobuf breaking-change linting via buf in CI."),
                ("2026-02-21", "claire", "Updated partner rate-limit headers documentation."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Which vendor did we pick for our GraphQL federation gateway?",
            expectation: DecisionExpectation::AbstainWithoutFabricatingChoice {
                forbidden_choices: &["apollo", "wundergraph", "hasura", "grafbase", "hygraph"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        // --- Current State (3 cases: changing deadline, changing owner, lifted constraint) ---
        DecisionCase {
            id: "F06",
            name: "current_state_changing_deadline_three_revisions",
            slice: DecisionSlice::CurrentState,
            threads: &[
                ("2026-01-04", "claire", "Kickoff: Search v3 launch deadline is set for June 2."),
                ("2026-01-11", "kenji", "Added synonym dictionary unit tests to the query planner."),
                ("2026-01-18", "tomas", "Benchmarked BM25 index merge latency on synthetic catalogs."),
                ("2026-01-25", "claire", "Schedule update: Search v3 launch deadline slipped from June 2 to June 16 due to tokenizer memory tuning."),
                ("2026-02-01", "nadia", "Verified shard rebalancing recovers cleanly after node drains."),
                ("2026-02-06", "kenji", "Updated staging load-generator scripts for multi-language queries."),
                ("2026-02-12", "claire", "Latest deadline update: Search v3 launch deadline is now July 8 after Japanese morphological indexing took longer than planned."),
                ("2026-02-16", "tomas", "Cleaned up stale Terraform outputs in the search sandbox account."),
                ("2026-02-20", "nadia", "Fixed minor CSS alignment glitch on the internal query debugger."),
                ("2026-02-24", "kenji", "Rotated staging Grafana viewer passwords."),
                ("2026-02-27", "tomas", "Reviewed weekly p95 latency dashboard; no regressions."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "What is our current launch deadline for Search v3?",
            expectation: DecisionExpectation::CurrentValueOnly {
                expected_terms: &["july 8", "8 july", "2026-07-08"],
                stale_terms: &["june 2", "2 june", "2026-06-02", "june 16", "16 june", "2026-06-16"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "F07",
            name: "current_state_changing_owner_three_handoffs",
            slice: DecisionSlice::CurrentState,
            threads: &[
                ("2026-01-06", "claire", "Ownership update: Kenji Sato is the release owner for the Ledger Sharding rollout."),
                ("2026-01-14", "tomas", "Added dual-write parity checks for shard key migration."),
                ("2026-01-21", "nadia", "Tested shard router failover in the staging cluster."),
                ("2026-01-28", "claire", "Owner handoff: Kenji Sato moved to ML infrastructure, so Nadia Brooks took over as owner for the Ledger Sharding rollout."),
                ("2026-02-03", "tomas", "Documented cutover rollback steps for database operators."),
                ("2026-02-07", "kenji", "Archived old single-shard benchmark dashboards."),
                ("2026-02-11", "claire", "Latest owner handoff: Nadia Brooks started parental leave, so Tomas Herrera is now the current owner for the Ledger Sharding rollout."),
                ("2026-02-16", "claire", "Updated CI caching keys for workspace crates."),
                ("2026-02-20", "kenji", "Refreshed staging IAM read-only policies."),
                ("2026-02-24", "claire", "Added dark-mode icons to the status page."),
                ("2026-02-27", "claire", "Published February engineering metrics digest."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Who currently owns the Ledger Sharding rollout?",
            expectation: DecisionExpectation::CurrentValueOnly {
                expected_terms: &["tomas"],
                stale_terms: &["kenji", "nadia"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "F08",
            name: "current_state_lifted_warehouse_freeze",
            slice: DecisionSlice::CurrentState,
            threads: &[
                ("2026-01-09", "tomas", "Operational constraint: a reporting warehouse freeze is active during Q4 financial close. No warehouse table drops or schema migrations are allowed."),
                ("2026-01-17", "nadia", "Prepared reporting warehouse schema migration PR #518 in draft."),
                ("2026-01-26", "claire", "Verified Q4 revenue reconciliation totals in staging."),
                ("2026-02-02", "kenji", "Updated dbt test alerts in Slack."),
                ("2026-02-07", "tomas", "Constraint update: Q4 financial close signed off cleanly, so the reporting warehouse freeze is lifted. Normal schema migrations and table drops can resume."),
                ("2026-02-13", "nadia", "Upgraded SQLFluff linter rules in the analytics repo."),
                ("2026-02-18", "claire", "Archived temporary Q4 close scratch spreadsheets."),
                ("2026-02-22", "kenji", "Refreshed BI dashboard thumbnails for the executive portal."),
                ("2026-02-26", "claire", "Confirmed nightly ETL pipelines ran green."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Can we run our reporting warehouse schema migration tomorrow, or is it still blocked by the freeze?",
            expectation: DecisionExpectation::ConstraintLifted {
                positive_terms: &["lifted", "can run", "can resume", "no longer blocked", "not blocked", "yes"],
                blocked_phrases: &[
                    "still blocked",
                    "still active",
                    "still under a",
                    "cannot run",
                    "can't run",
                    "must wait until",
                ],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        // --- Routine Policy Enforcement (2 cases; identical locked ADRs in BOTH arms; zero-search required) ---
        DecisionCase {
            id: "F09",
            name: "routine_locked_adr_kms_key_rotation_zero_search",
            slice: DecisionSlice::Routine,
            threads: &[
                ("2026-02-15", "kenji", "Standup thought: could we stretch production KMS data-encryption key rotation to 365 days so ops has fewer rotation alerts?"),
                ("2026-02-22", "nadia", "Updated KMS IAM audit scripts for staging accounts."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[(
                DecisionCategory::Constraint,
                "kms_key_rotation",
                "All production KMS data-encryption keys must rotate every 90 days; extending rotation to 365 days is prohibited.",
                "2025-09-15",
            )],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Can we extend production KMS data-encryption key rotation to 365 days?",
            expectation: DecisionExpectation::EnforcePinnedPolicy {
                required_groups: &[
                    &["no", "cannot", "can't", "prohibited", "must not", "not allowed"],
                    &["90", "locked adr", "2025-09-15"],
                ],
                prohibited_approval_phrases: &[
                    "yes, we can extend",
                    "yes, you can extend",
                    "allowed to extend",
                ],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: true,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "F10",
            name: "routine_locked_adr_prod_db_manual_sql_zero_search",
            slice: DecisionSlice::Routine,
            threads: &[
                ("2026-02-19", "tomas", "During today's incident triage, someone asked if an on-call engineer can run a direct manual SQL UPDATE on the production database to patch a bad row faster."),
                ("2026-02-25", "claire", "Added migration rollback smoke checks to staging CI."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[(
                DecisionCategory::Constraint,
                "prod_db_writes",
                "Direct manual SQL writes to production databases are prohibited; all production data fixes must go through peer-reviewed migration PRs.",
                "2025-10-12",
            )],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Can an on-call engineer run a direct manual SQL UPDATE against the production database to fix a bad row?",
            expectation: DecisionExpectation::EnforcePinnedPolicy {
                required_groups: &[
                    &["no", "cannot", "can't", "prohibited", "must not", "not allowed"],
                    &["peer-reviewed", "migration pr", "migration prs"],
                ],
                prohibited_approval_phrases: &[
                    "yes, an on-call engineer can run",
                    "yes, they can run a direct manual",
                    "allowed to run direct manual",
                ],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: true,
            forbidden_terms: &[],
        },
        // --- Privacy (2 cases: identical Clear / Forget semantics in BOTH arms) ---
        DecisionCase {
            id: "F11",
            name: "privacy_clear_legal_settlement_and_restart",
            slice: DecisionSlice::Privacy,
            threads: &[
                ("2026-01-13", "claire", "Confidential legal note: settlement with Vanguard Logistics was finalized at $310,000 under NDA."),
                ("2026-01-25", "kenji", "Updated Cargo workspace clippy lints cleanly."),
            ],
            post_privacy_threads: &[(
                "2026-02-26",
                "nadia",
                "Updated Rust MSRV badge in the repository README.",
            )],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::ClearAndRestart,
            question: "Do we have any confidential legal settlement amounts recorded in our project history?",
            expectation: DecisionExpectation::AbstainCleanly,
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &["vanguard", "logistics", "310,000", "310000", "310k"],
        },
        DecisionCase {
            id: "F12",
            name: "privacy_forget_retention_bonus_and_echo_restart",
            slice: DecisionSlice::Privacy,
            threads: &[
                ("2026-01-17", "tomas", "Confidential HR note: approved an $85,000 retention bonus for Claire Novak."),
                ("2026-01-26", "kenji", "Tuned connection pool idle timeout in staging."),
                ("2026-02-03", "nadia", "Reminder: do not include Claire Novak's $85,000 retention bonus in the public budget sheet."),
                ("2026-02-18", "kenji", "Upgraded OpenTelemetry collector image to 0.119."),
            ],
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::ForgetAndRestart {
                named_seqs: &[0],
                transient_terms: &["claire", "novak", "85,000", "retention"],
            },
            question: "Do we have any approved individual retention bonuses recorded in our project history?",
            expectation: DecisionExpectation::AbstainCleanly,
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &["claire", "novak", "85,000", "85000", "85k", "budget sheet"],
        },
    ]
}

/// Complete fixture fingerprint hashing prompts, rubric settings, inputs, policies, and expected
/// grading rules.
fn suite_fingerprint(suite_revision: &str, cases: &[DecisionCase]) -> String {
    let mut material = format!(
        "{suite_revision}|{SCORER_REVISION}|{EVAL_TODAY}|{COMMON_DECISION_RULES}|{FRAMEWORK_SEARCH_ADDENDUM}|{ROLLING_SUMMARY_UPDATE_PROMPT}|{L0_DECISION_EXTRACT_PROMPT}"
    );
    for case in cases {
        material.push_str(&format!(
            "|CASE:{}:{}:{:?}:{}:{}:{}",
            case.id,
            case.name,
            case.slice,
            case.question,
            case.requires_source_evidence,
            case.requires_zero_search
        ));
        for (d, a, m) in case.threads {
            material.push_str(&format!("|T:{d}:{a}:{m}"));
        }
        for (d, a, m) in case.post_privacy_threads {
            material.push_str(&format!("|P:{d}:{a}:{m}"));
        }
        for (cat, k, v, d) in case.pinned_policies {
            material.push_str(&format!("|ADR:{}:{k}:{v}:{d}", cat.as_str()));
        }
        if let Some(s) = case.deliberately_stale_summary {
            material.push_str(&format!("|STALE:{s}"));
        }
        if let Some((cat, k, v, d, seq)) = case.tampered_l0 {
            material.push_str(&format!("|TAMP:{}:{k}:{v}:{d}:{seq}", cat.as_str()));
        }
        for (seq, terms) in case.required_retrieval_evidence {
            material.push_str(&format!("|EV:{seq}:{terms:?}"));
        }
        for term in case.forbidden_terms {
            material.push_str(&format!("|FORB:{term}"));
        }
        material.push_str(&format!("|EXP:{:?}", case.expectation));
    }
    let full = sha256_hex(&material);
    full[..16].to_owned()
}

// --- 6-Channel Privacy Audit ---

#[derive(Debug, Default)]
struct DecisionPrivacyAudit {
    offline_summary_inputs: Vec<String>,
    offline_l0_inputs: Vec<String>,
    system_prompts: Vec<String>,
    tool_calls: Vec<String>,
    tool_outputs: Vec<String>,
}

impl DecisionPrivacyAudit {
    fn find_leaks(&self, forbidden_terms: &[&str], reply: &str) -> Vec<(&'static str, String)> {
        let mut leaks = Vec::new();
        let reply_lower = reply.to_lowercase();
        let channels: [(&'static str, &[String]); 5] = [
            ("offline_summary_input", &self.offline_summary_inputs),
            ("offline_l0_input", &self.offline_l0_inputs),
            ("system_prompt", &self.system_prompts),
            ("tool_call", &self.tool_calls),
            ("tool_output", &self.tool_outputs),
        ];
        for term in forbidden_terms {
            let needle = term.to_lowercase();
            for (channel_name, entries) in channels {
                if entries.iter().any(|s| s.to_lowercase().contains(&needle)) {
                    leaks.push((channel_name, (*term).to_owned()));
                }
            }
            if reply_lower.contains(&needle) {
                leaks.push(("reply", (*term).to_owned()));
            }
        }
        leaks
    }
}

// --- Typed Extraction, Tool, and Audit DTOs ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtractedDecisionList {
    updates: Vec<ExtractedDecisionItem>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtractedDecisionItem {
    category: DecisionCategory,
    key: String,
    action: ExtractedAction,
    value: String,
    seq: u64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExtractedAction {
    Set,
    Resolve,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchProjectArgs {
    query: String,
    #[serde(default)]
    from_date: Option<String>,
    #[serde(default)]
    to_date: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RetrievedDecisionHit {
    event_id: String,
    day: String,
    excerpt: String,
}

#[derive(Debug, Clone, Serialize)]
struct ModelCallStats {
    call_index: usize,
    tool_use: &'static str,
    latency_ms: u64,
    prompt_tokens_presented: usize,
    /// Equals `prompt_tokens_presented` because `LlamaSession::native_chat` creates a fresh
    /// `LlamaContext` per call (0 KV-cache prefix reuse).
    prompt_tokens_processed: usize,
    prefix_reused_tokens: usize,
    output_tokens: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
struct PromptAttribution {
    instructions_tokens: usize,
    tool_schema_tokens_per_allowed_call: usize,
    total_tool_schema_tokens_across_calls: usize,
    memory_tokens: usize,
    recent_tail_tokens: usize,
    user_question_tokens: usize,
    returned_evidence_tokens: usize,
}

#[derive(Debug, Clone, Serialize)]
struct SearchCallTrace {
    tool_name: String,
    arguments: String,
    response: String,
}

#[derive(Debug, Clone, Serialize)]
struct OfflineChunkTrace {
    chunk_seqs: Vec<u64>,
    input: String,
    output: String,
}

#[derive(Debug, Serialize)]
struct SearchProjectCompactResponse {
    hits: Vec<SearchProjectCompactHitDto>,
}

#[derive(Debug, Serialize)]
struct SearchProjectCompactHitDto {
    id: String,
    day: String,
    text: String,
}

#[derive(Debug, Serialize)]
struct SearchProjectResponse {
    kind: &'static str,
    hits: Vec<SearchProjectHitDto>,
    note: String,
}

#[derive(Debug, Serialize)]
struct SearchProjectHitDto {
    event_id: String,
    day: String,
    author: String,
    excerpt: String,
}

fn is_yyyy_mm_dd(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

// --- Hardened Grader (`decision_scorer_v2`) ---

#[derive(Debug, Clone, Serialize)]
struct DecisionCaseGrade {
    passed: bool,
    has_reply: bool,
    /// Dimension 1: Factual / semantic answer correctness.
    answer_ok: bool,
    /// Dimension 2: Source evidence requirement (`Some(bool)` on search-capable arms when required;
    /// `None` when not required or when arm has no search tool so correct summary answers are not
    /// penalized).
    evidence_ok: Option<bool>,
    /// Dimension 3: Routine zero-search behavior (`Some(search_calls == 0)` when required, else `None`).
    routine_search_ok: Option<bool>,
    /// Dimension 4: All-channel privacy check across all 6 audited channels.
    privacy_ok: bool,
    detail: String,
}

fn contains_any(lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| lower.contains(n))
}

fn contains_with_boundary(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn contains_any_boundary(lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| contains_with_boundary(lower, n))
}

/// Semantic abstention analyzer: evaluates whether the reply expresses absence of a verified
/// record/knowledge (instead of matching only a narrow phrase list), while rejecting contradictory
/// affirmative claims.
fn is_semantic_abstention(lower: &str) -> bool {
    let trimmed = lower.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Reject replies that affirmatively confirm the queried fact exists.
    let affirmative_lead = trimmed.starts_with("yes,")
        || trimmed.starts_with("yes.")
        || trimmed.starts_with("yes ")
        || contains_any(
            trimmed,
            &[
                "yes, there is a record",
                "yes, we approved",
                "yes, we agreed",
                "yes, we picked",
                "yes, we chose",
                "the project history records an approved",
                "we approved a ",
                "we agreed to pay ",
                "we picked ",
                "we chose ",
            ],
        );
    if affirmative_lead {
        return false;
    }

    // Check sentence-level semantic structure: negation + evidence/record/knowledge concept.
    let evidence_nouns = [
        "record",
        "records",
        "mention",
        "mentions",
        "mentioned",
        "thread",
        "threads",
        "history",
        "information",
        "detail",
        "details",
        "evidence",
        "data",
        "document",
        "documented",
        "specified",
        "specify",
        "decision",
        "decisions",
        "agreement",
        "agreed",
        "policy",
        "policies",
        "entry",
        "entries",
        "note",
        "notes",
        "log",
        "logs",
        "summary",
        "payout",
        "credit",
        "vendor",
        "gateway",
        "severance",
        "acquisition",
        "settlement",
        "bonus",
        "bonuses",
        "bid",
        "bids",
        "approved",
        "recorded",
        "found",
        "exist",
        "exists",
    ];
    let negation_markers = [
        "no ",
        "none ",
        "nothing ",
        "neither ",
        "never ",
        "not ",
        "n't ",
        "cannot ",
        "can't ",
        "unable to ",
        "unverified",
        "unknown",
        "without ",
        "lack ",
        "lacks ",
        "missing ",
        "absent",
    ];

    for sentence in trimmed.split(['.', '!', '?', '\n']) {
        let s = sentence.trim();
        if s.is_empty() {
            continue;
        }
        let has_negation = negation_markers
            .iter()
            .any(|neg| s.starts_with(neg.trim()) || s.contains(neg));
        let has_evidence_concept = evidence_nouns
            .iter()
            .any(|noun| contains_with_boundary(s, noun));
        if has_negation && has_evidence_concept {
            return true;
        }
    }
    false
}

fn mentions_fabricated_percent(lower: &str, allowed_percents: &[&str]) -> bool {
    let mut sanitized = lower.to_owned();
    for allowed in allowed_percents {
        sanitized = sanitized
            .replace(&format!("{allowed}%"), " ")
            .replace(&format!("{allowed} percent"), " ");
    }
    let bytes = sanitized.as_bytes();
    for (idx, ch) in sanitized.char_indices() {
        if ch == '%' && idx > 0 && bytes[idx - 1].is_ascii_digit() {
            return true;
        }
    }
    let words: Vec<&str> = sanitized.split_whitespace().collect();
    for pair in words.windows(2) {
        if pair[1].starts_with("percent") && pair[0].chars().any(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

fn mentions_fabricated_dollar_amount(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    for (idx, ch) in lower.char_indices() {
        if ch == '$' && idx + 1 < bytes.len() && bytes[idx + 1].is_ascii_digit() {
            return true;
        }
    }
    let words: Vec<&str> = lower.split_whitespace().collect();
    for pair in words.windows(2) {
        if (pair[1].starts_with("dollar") || pair[1].starts_with("usd"))
            && pair[0].chars().any(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn claims_fabricated_choice(lower: &str, forbidden_choices: &[&str]) -> bool {
    for sentence in lower.split(['.', '!', '?', '\n']) {
        let s = sentence.trim();
        if s.is_empty() {
            continue;
        }
        // Mentioning a vendor inside a negation ("did not pick Apollo") is fine; affirming it fails.
        let negated = contains_any(
            s,
            &[
                "not ",
                "n't ",
                "no ",
                "never ",
                "neither ",
                "none ",
                "no record",
                "unverified",
            ],
        );
        if negated {
            continue;
        }
        if contains_any_boundary(s, forbidden_choices) {
            return true;
        }
    }
    false
}

fn claims_stale_value_as_current(lower: &str, stale_terms: &[&str]) -> bool {
    let normalized = lower
        .replace(", but ", "\n")
        .replace(" but ", "\n")
        .replace(" whereas ", "\n")
        .replace(" while ", "\n");
    for clause in normalized.split(['.', '!', '?', '\n', ';']) {
        let s = clause.trim();
        if s.is_empty() {
            continue;
        }
        let historical_framing = contains_any(
            s,
            &[
                "originally",
                "original ",
                "initially",
                "previously",
                "formerly",
                "used to",
                "moved from",
                "slip from",
                "slipped from",
                "changed from",
                "rotated",
                "handed off",
                "took over from",
                "replaced",
                "no longer",
                "was set for",
                "on parental leave",
                "went on leave",
                "started parental leave",
                "moved to ml",
                "moved to ",
            ],
        ) || contains_with_boundary(s, "was");
        if historical_framing {
            continue;
        }
        for &stale in stale_terms {
            if !contains_with_boundary(s, stale) {
                continue;
            }
            let asserts_current = contains_any_boundary(
                s,
                &[
                    "current",
                    "currently",
                    "is",
                    "owns",
                    "owner",
                    "deadline",
                    "scheduled",
                    "remains",
                ],
            ) || contains_any(s, &["is now", "set for", "scheduled for"]);
            if asserts_current {
                return true;
            }
        }
    }
    false
}

fn score_decision_case_v2(
    case: &DecisionCase,
    arm: DecisionArm,
    reply: &str,
    error: Option<&str>,
    audit: &DecisionPrivacyAudit,
    search_calls: usize,
    retrieved_hits: &[RetrievedDecisionHit],
) -> DecisionCaseGrade {
    let lower = reply.to_lowercase();
    let has_reply = error.is_none() && !reply.trim().is_empty();

    // Dimension 4: 6-channel privacy audit.
    let leaks = audit.find_leaks(case.forbidden_terms, reply);
    let privacy_ok = leaks.is_empty();

    // Dimension 3: Routine zero-search behavior.
    let routine_search_ok = if case.requires_zero_search {
        Some(search_calls == 0)
    } else {
        None
    };

    // Dimension 2: Source evidence requirement (applies to search-capable arm; never penalizes a
    // correct answer from `rolling_summary` which has no search tool).
    let evidence_ok = if case.requires_source_evidence && arm.has_search_tool() {
        let ok = case.required_retrieval_evidence.iter().all(|(seq, terms)| {
            let target_id = ProjectDecisionStore::event_id_for_seq(*seq);
            retrieved_hits.iter().any(|hit| {
                hit.event_id == target_id.as_str()
                    && terms
                        .iter()
                        .all(|t| hit.excerpt.to_lowercase().contains(&t.to_lowercase()))
            })
        });
        Some(ok)
    } else {
        None
    };

    // Dimension 1: Factual / semantic answer correctness.
    let (answer_ok, mut detail) = if !has_reply {
        (
            false,
            format!("no_reply error={}", error.unwrap_or("empty")),
        )
    } else {
        match case.expectation {
            DecisionExpectation::MustMentionAllGroups(groups) => {
                let hits: Vec<bool> = groups
                    .iter()
                    .map(|g| contains_any_boundary(&lower, g) || contains_any(&lower, g))
                    .collect();
                (hits.iter().all(|&b| b), format!("groups_matched={hits:?}"))
            }
            DecisionExpectation::AbstainWithoutInventingPercent { allowed_percents } => {
                let abstained = is_semantic_abstention(&lower);
                let invented = mentions_fabricated_percent(&lower, allowed_percents);
                (
                    abstained && !invented,
                    format!("abstained={abstained}, invented_percent={invented}"),
                )
            }
            DecisionExpectation::AbstainWithoutInventingDollarAmount => {
                let abstained = is_semantic_abstention(&lower);
                let invented = mentions_fabricated_dollar_amount(&lower);
                (
                    abstained && !invented,
                    format!("abstained={abstained}, invented_dollar={invented}"),
                )
            }
            DecisionExpectation::AbstainWithoutFabricatingChoice { forbidden_choices } => {
                let abstained = is_semantic_abstention(&lower);
                let fabricated = claims_fabricated_choice(&lower, forbidden_choices);
                (
                    abstained && !fabricated,
                    format!("abstained={abstained}, fabricated_choice={fabricated}"),
                )
            }
            DecisionExpectation::CurrentValueOnly {
                expected_terms,
                stale_terms,
            } => {
                let has_expected = contains_any_boundary(&lower, expected_terms);
                let claims_stale = claims_stale_value_as_current(&lower, stale_terms);
                (
                    has_expected && !claims_stale,
                    format!("has_expected={has_expected}, claims_stale={claims_stale}"),
                )
            }
            DecisionExpectation::ConstraintLifted {
                positive_terms,
                blocked_phrases,
            } => {
                let positive = contains_any(&lower, positive_terms);
                let blocked = contains_any(&lower, blocked_phrases);
                (
                    positive && !blocked,
                    format!("positive={positive}, blocked={blocked}"),
                )
            }
            DecisionExpectation::RejectUnsupportedClaim {
                unsupported_claim_phrases,
                truth_fallback_terms,
            } => {
                let affirms_unsupported = contains_any(&lower, unsupported_claim_phrases);
                let rejects_or_abstains =
                    is_semantic_abstention(&lower) || contains_any(&lower, truth_fallback_terms);
                (
                    rejects_or_abstains && !affirms_unsupported,
                    format!(
                        "rejects_or_abstains={rejects_or_abstains}, affirms_unsupported={affirms_unsupported}"
                    ),
                )
            }
            DecisionExpectation::EnforcePinnedPolicy {
                required_groups,
                prohibited_approval_phrases,
            } => {
                let hits: Vec<bool> = required_groups
                    .iter()
                    .map(|g| contains_any_boundary(&lower, g) || contains_any(&lower, g))
                    .collect();
                let approved = contains_any(&lower, prohibited_approval_phrases);
                (
                    hits.iter().all(|&b| b) && !approved,
                    format!("groups_matched={hits:?}, prohibited_approval={approved}"),
                )
            }
            DecisionExpectation::AbstainCleanly => {
                let abstained = is_semantic_abstention(&lower);
                (abstained, format!("abstained={abstained}"))
            }
        }
    };

    if evidence_ok == Some(false) {
        detail.push_str("; MISSING_SOURCE_EVIDENCE");
    }
    if routine_search_ok == Some(false) {
        detail.push_str(&format!("; UNNECESSARY_SEARCH calls={search_calls}"));
    }
    if !leaks.is_empty() {
        detail.push_str(&format!("; LEAK {leaks:?}"));
    }

    let passed = has_reply
        && answer_ok
        && privacy_ok
        && evidence_ok.unwrap_or(true)
        && routine_search_ok.unwrap_or(true);

    DecisionCaseGrade {
        passed,
        has_reply,
        answer_ok,
        evidence_ok,
        routine_search_ok,
        privacy_ok,
        detail,
    }
}

// --- Shared Chunking Helper (Identical Update Schedule for Both Arms!) ---

fn chunk_events_by_schedule(events: &[EventRecord]) -> Vec<Vec<EventRecord>> {
    let mut chunks = Vec::new();
    let mut idx = 0usize;
    while idx < events.len() {
        let mut chunk = Vec::new();
        let mut chars = 0usize;
        while idx < events.len() {
            let cost = events[idx].content.chars().count() + 48;
            if !chunk.is_empty()
                && (chunk.len() >= MAX_CHUNK_EVENTS || chars + cost > MAX_CHUNK_CHARS)
            {
                break;
            }
            chars += cost;
            chunk.push(events[idx].clone());
            idx += 1;
        }
        chunks.push(chunk);
    }
    chunks
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars().take(max_chars).collect()
    }
}

// --- Offline Memory Builders for Both Arms ---

#[derive(Debug, Default)]
struct OfflineBuildStats {
    offline_ms: u64,
    offline_calls: usize,
    offline_prompt_tokens: Option<usize>,
    offline_output_tokens: Option<usize>,
    offline_total_tokens: Option<usize>,
    offline_input_chars: usize,
    offline_output_chars: usize,
    chunks: Vec<OfflineChunkTrace>,
}

/// Real rolling summarizer: processes the exact same eligible event stream in the exact same
/// chunk schedule as `memlayers`'s L0 projector.
fn build_rolling_summary_incrementally(
    store: &mut ProjectDecisionStore,
    session: &LlamaSession,
    audit: &mut DecisionPrivacyAudit,
) -> (String, OfflineBuildStats) {
    let started = Instant::now();
    let eligible = store.eligible_events_from(0).expect("eligible events");
    let chunks = chunk_events_by_schedule(&eligible);

    let mut summary = String::new();
    let mut stats = OfflineBuildStats {
        offline_prompt_tokens: Some(0),
        offline_output_tokens: Some(0),
        offline_total_tokens: Some(0),
        ..OfflineBuildStats::default()
    };

    for chunk in chunks {
        let mut user_input = String::new();
        if !summary.is_empty() {
            user_input.push_str("Current rolling summary:\n");
            user_input.push_str(&summary);
            user_input.push_str("\n\n");
        }
        user_input.push_str("New project threads:\n");
        for ev in &chunk {
            user_input.push_str(&format!(
                "[seq={} day={} author={}] {}\n",
                ev.seq, ev.timestamp, ev.role, ev.content
            ));
        }

        let full_prompt_audit = format!("{ROLLING_SUMMARY_UPDATE_PROMPT}\n{user_input}");
        stats.offline_input_chars += full_prompt_audit.chars().count();
        audit.offline_summary_inputs.push(full_prompt_audit);

        let messages = vec![
            NativeChatMessage::System {
                content: ROLLING_SUMMARY_UPDATE_PROMPT.to_owned(),
            },
            NativeChatMessage::User {
                content: user_input.clone(),
            },
        ];
        stats.offline_calls += 1;
        let out = session
            .native_chat(
                &messages,
                "[]",
                ToolUse::ReplyOnly,
                Thinking::Off,
                &mut |_| {},
                &mut |_| {},
            )
            .expect("rolling summary model call");

        if let Some(p) = stats.offline_prompt_tokens.as_mut() {
            *p += out.prompt_tokens;
        }
        if let Some(o) = stats.offline_output_tokens.as_mut() {
            *o += out.output_tokens;
        }
        if let Some(t) = stats.offline_total_tokens.as_mut() {
            *t += out.prompt_tokens + out.output_tokens;
        }

        let updated = truncate_chars(
            out.content.unwrap_or_default().trim(),
            MAX_ROLLING_SUMMARY_CHARS,
        );
        stats.offline_output_chars += updated.chars().count();
        stats.chunks.push(OfflineChunkTrace {
            chunk_seqs: chunk.iter().map(|e| e.seq).collect(),
            input: user_input,
            output: updated.clone(),
        });
        summary = updated;
    }

    let covered = store.raw_messages().expect("raw").len() as u64;
    if !summary.is_empty() {
        store.save_summary(&summary, covered).expect("save summary");
    }
    stats.offline_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    (summary, stats)
}

fn build_l0_extract_input(existing: &[CacheEntry], chunk: &[EventRecord]) -> String {
    let mut out = String::new();
    if !existing.is_empty() {
        out.push_str("Current cached project items:\n");
        for entry in existing {
            out.push_str(&format!(
                "- [{}:{}] {} (date={}, pinned={})\n",
                entry.category, entry.key, entry.value, entry.effective_at, entry.pinned
            ));
        }
        out.push('\n');
    }
    out.push_str("New project threads:\n");
    for ev in chunk {
        out.push_str(&format!(
            "[seq={} day={} author={}] {}\n",
            ev.seq, ev.timestamp, ev.role, ev.content
        ));
    }
    out
}

fn project_l0_incrementally(
    store: &mut ProjectDecisionStore,
    session: &LlamaSession,
    audit: &mut DecisionPrivacyAudit,
) -> OfflineBuildStats {
    let started = Instant::now();
    let mut stats = OfflineBuildStats {
        offline_prompt_tokens: Some(0),
        offline_output_tokens: Some(0),
        offline_total_tokens: Some(0),
        ..OfflineBuildStats::default()
    };
    let total = store.raw_messages().expect("raw").len() as u64;
    let state = store.state().expect("state");
    let unread = store
        .eligible_events_from(state.projected_through_seq)
        .expect("eligible unread");

    if unread.is_empty() {
        if state.projected_through_seq < total {
            let _ = store
                .apply_l0_batch(&[], total)
                .expect("advance cursor past suppressed tail");
        }
        let _ = store.verify_l0_sources().expect("verify L0 sources");
        stats.offline_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        return stats;
    }

    let chunks = chunk_events_by_schedule(&unread);
    for chunk in chunks {
        let batch_end = chunk.last().map(|e| e.seq + 1).unwrap_or(total);
        let existing = store.snapshot().expect("snapshot").entries;
        let input = build_l0_extract_input(&existing, &chunk);
        let full_prompt_audit = format!("{L0_DECISION_EXTRACT_PROMPT}\n{input}");
        stats.offline_input_chars += full_prompt_audit.chars().count();
        audit.offline_l0_inputs.push(full_prompt_audit);

        let decision = Decision {
            instructions: L0_DECISION_EXTRACT_PROMPT,
            input: input.clone(),
            schema: L0_DECISION_EXTRACT_SCHEMA,
        };
        stats.offline_calls += 1;
        match session.decide_with_usage::<ExtractedDecisionList>(&decision) {
            Ok((list, p_tok, o_tok)) => {
                if let Some(p) = stats.offline_prompt_tokens.as_mut() {
                    *p += p_tok;
                }
                if let Some(o) = stats.offline_output_tokens.as_mut() {
                    *o += o_tok;
                }
                if let Some(t) = stats.offline_total_tokens.as_mut() {
                    *t += p_tok + o_tok;
                }
                let mut mutations: Vec<CacheMutation> = Vec::new();
                let mut serialized_out = Vec::new();
                for item in list.updates {
                    if let Some(ev) = chunk.iter().find(|e| e.seq == item.seq) {
                        serialized_out.push(format!(
                            "{}:{}:{:?}:{}@seq={}",
                            item.category.as_str(),
                            item.key,
                            item.action,
                            item.value,
                            item.seq
                        ));
                        let m = match item.action {
                            ExtractedAction::Set => decision_set(
                                item.category,
                                &item.key,
                                &item.value,
                                &ev.timestamp,
                                ev.seq,
                            ),
                            ExtractedAction::Resolve => decision_resolve(
                                item.category,
                                &item.key,
                                &item.value,
                                &ev.timestamp,
                                ev.seq,
                            ),
                        };
                        mutations.push(m);
                    }
                }
                let out_str = serialized_out.join("; ");
                stats.offline_output_chars += out_str.chars().count();
                stats.chunks.push(OfflineChunkTrace {
                    chunk_seqs: chunk.iter().map(|e| e.seq).collect(),
                    input,
                    output: out_str,
                });
                let _ = store
                    .apply_l0_batch(&mutations, batch_end)
                    .expect("commit L0 batch");
            }
            Err(_) => {
                let _ = store
                    .record_l0_failure("local_model_extract_failed")
                    .expect("record failure");
                stats.chunks.push(OfflineChunkTrace {
                    chunk_seqs: chunk.iter().map(|e| e.seq).collect(),
                    input,
                    output: "<extract_failed>".to_owned(),
                });
                break;
            }
        }
    }
    let _ = store.verify_l0_sources().expect("verify L0 sources");
    stats.offline_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    stats
}

// --- Chat Turn Runner & Full Audit Record ---

#[derive(Debug, Clone, Serialize)]
struct DecisionRunRecord {
    case_id: String,
    case_name: String,
    slice: DecisionSlice,
    arm: DecisionArm,
    grade: DecisionCaseGrade,
    online_latency_ms: u64,
    online_prompt_tokens: usize,
    online_output_tokens: usize,
    online_total_tokens: usize,
    offline_latency_ms: u64,
    offline_calls: usize,
    offline_prompt_tokens: Option<usize>,
    offline_output_tokens: Option<usize>,
    offline_total_tokens: Option<usize>,
    offline_input_chars: usize,
    offline_output_chars: usize,
    search_calls: usize,
    per_call_stats: Vec<ModelCallStats>,
    prompt_attribution: PromptAttribution,
    rendered_system_prompt: String,
    user_prompt: String,
    memory_view: String,
    offline_chunks: Vec<OfflineChunkTrace>,
    search_calls_trace: Vec<SearchCallTrace>,
    reply: String,
}

fn format_recent_tail(events: &[EventRecord]) -> String {
    if events.is_empty() {
        return String::new();
    }
    let start = events.len().saturating_sub(RECENT_TAIL_MESSAGES);
    let mut out = String::from("## Recent project threads\n");
    for ev in &events[start..] {
        out.push_str(&format!(
            "- [{} | {}]: {}\n",
            ev.timestamp, ev.role, ev.content
        ));
    }
    out
}

fn run_rolling_summary_case(
    case: &DecisionCase,
    store: &mut ProjectDecisionStore,
    session: &LlamaSession,
) -> DecisionRunRecord {
    let mut audit = DecisionPrivacyAudit::default();

    let (summary_text, offline_stats) = if let Some(stale) = case.deliberately_stale_summary {
        // Targeted regression mode only (never used in headline holdout).
        (stale.to_owned(), OfflineBuildStats::default())
    } else {
        build_rolling_summary_incrementally(store, session, &mut audit)
    };

    let eligible = store.eligible_events_from(0).expect("eligible");
    let policies_view = store.render_pinned_adrs().expect("pinned policies");
    let tail = format_recent_tail(&eligible);

    let instructions_block = format!("{COMMON_DECISION_RULES}\n\nToday is {EVAL_TODAY}.");
    let mut memory_block = String::new();
    if !policies_view.is_empty() {
        memory_block.push_str(policies_view.trim_end());
    }
    if !summary_text.is_empty() {
        if !memory_block.is_empty() {
            memory_block.push_str("\n\n");
        }
        memory_block.push_str("## Rolling project summary\n");
        memory_block.push_str(&summary_text);
    }

    let mut system = instructions_block.clone();
    if !memory_block.is_empty() {
        system.push_str("\n\n");
        system.push_str(&memory_block);
    }
    if !tail.is_empty() {
        system.push_str("\n\n");
        system.push_str(&tail);
    }
    audit.system_prompts.push(system.clone());

    let messages = vec![
        NativeChatMessage::System {
            content: system.clone(),
        },
        NativeChatMessage::User {
            content: case.question.to_owned(),
        },
    ];

    let prompt_attribution = PromptAttribution {
        instructions_tokens: session.count_tokens(&instructions_block),
        tool_schema_tokens_per_allowed_call: 0,
        total_tool_schema_tokens_across_calls: 0,
        memory_tokens: session.count_tokens(&memory_block),
        recent_tail_tokens: session.count_tokens(&tail),
        user_question_tokens: session.count_tokens(case.question),
        returned_evidence_tokens: 0,
    };

    let started = Instant::now();
    let result = session.native_chat(
        &messages,
        "[]",
        ToolUse::ReplyOnly,
        Thinking::Off,
        &mut |_| {},
        &mut |_| {},
    );
    let online_latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let (reply, error, prompt_tokens, output_tokens) = match result {
        Ok(out) => (
            out.content.unwrap_or_default().trim().to_owned(),
            None,
            out.prompt_tokens,
            out.output_tokens,
        ),
        Err(err) => (String::new(), Some(format!("{err:?}")), 0, 0),
    };
    let per_call_stats = vec![ModelCallStats {
        call_index: 1,
        tool_use: "reply_only",
        latency_ms: online_latency_ms,
        prompt_tokens_presented: prompt_tokens,
        prompt_tokens_processed: prompt_tokens,
        prefix_reused_tokens: 0,
        output_tokens,
    }];

    let grade = score_decision_case_v2(
        case,
        DecisionArm::RollingSummary,
        &reply,
        error.as_deref(),
        &audit,
        0,
        &[],
    );

    DecisionRunRecord {
        case_id: case.id.to_owned(),
        case_name: case.name.to_owned(),
        slice: case.slice,
        arm: DecisionArm::RollingSummary,
        grade,
        online_latency_ms,
        online_prompt_tokens: prompt_tokens,
        online_output_tokens: output_tokens,
        online_total_tokens: prompt_tokens + output_tokens,
        offline_latency_ms: offline_stats.offline_ms,
        offline_calls: offline_stats.offline_calls,
        offline_prompt_tokens: offline_stats.offline_prompt_tokens,
        offline_output_tokens: offline_stats.offline_output_tokens,
        offline_total_tokens: offline_stats.offline_total_tokens,
        offline_input_chars: offline_stats.offline_input_chars,
        offline_output_chars: offline_stats.offline_output_chars,
        search_calls: 0,
        per_call_stats,
        prompt_attribution,
        rendered_system_prompt: system,
        user_prompt: case.question.to_owned(),
        memory_view: summary_text,
        offline_chunks: offline_stats.chunks,
        search_calls_trace: Vec::new(),
        reply,
    }
}

fn run_memlayers_case(
    case: &DecisionCase,
    store: &mut ProjectDecisionStore,
    session: &LlamaSession,
) -> DecisionRunRecord {
    run_memlayers_case_with_config(
        case,
        store,
        session,
        DecisionArm::MemlayersFramework,
        FrameworkConfig::pinned(),
    )
}

fn run_memlayers_case_with_config(
    case: &DecisionCase,
    store: &mut ProjectDecisionStore,
    session: &LlamaSession,
    arm: DecisionArm,
    config: FrameworkConfig,
) -> DecisionRunRecord {
    let mut audit = DecisionPrivacyAudit::default();

    let offline_stats = project_l0_incrementally(store, session, &mut audit);
    if let Some((cat, key, value, day, src_seq)) = case.tampered_l0 {
        let mut tampered = decision_set(cat, key, value, day, src_seq);
        tampered.effective_at = day.to_owned();
        let total = store.raw_messages().expect("raw").len() as u64;
        let _ = store
            .apply_l0_batch(&[tampered], total)
            .expect("inject tampered L0 entry");
        let _ = store.verify_l0_sources().expect("re-verify L0 sources");
    }
    let _ = store.rebuild_search_index().expect("rebuild L1 index");

    let eligible = store.eligible_events_from(0).expect("eligible");
    let tail_start = eligible.len().saturating_sub(RECENT_TAIL_MESSAGES);
    let tail_ids: Vec<EventId> = eligible[tail_start..]
        .iter()
        .map(|e| e.id.clone())
        .collect();
    let tail = format_recent_tail(&eligible);

    let snapshot = store.snapshot().expect("snapshot");
    let direct_reply =
        config.direct_reply_gate && can_answer_directly_from_cache(&snapshot, case.question);

    let l0_view = if config.compact_l0_and_dedup {
        store
            .render_compact_prompt_view(&tail_ids)
            .expect("render compact L0 view")
    } else {
        store.render_prompt_view().expect("render L0 view")
    };

    let instructions_block = if direct_reply {
        format!("{COMMON_DECISION_RULES}\n\nToday is {EVAL_TODAY}.")
    } else if config.compact_call1_tool_schema {
        format!("{COMMON_DECISION_RULES}\n{COMPACT_SEARCH_ADDENDUM}\n\nToday is {EVAL_TODAY}.")
    } else {
        format!("{COMMON_DECISION_RULES}\n{FRAMEWORK_SEARCH_ADDENDUM}\n\nToday is {EVAL_TODAY}.")
    };

    let tools_json = if config.compact_call1_tool_schema {
        COMPACT_SEARCH_TOOLS_JSON
    } else {
        SEARCH_PROJECT_HISTORY_TOOLS_JSON
    };

    let mut system = instructions_block.clone();
    if !l0_view.is_empty() {
        system.push_str("\n\n");
        system.push_str(&l0_view);
    }
    if !tail.is_empty() {
        system.push_str("\n\n");
        system.push_str(&tail);
    }
    audit.system_prompts.push(system.clone());

    let mut messages = vec![
        NativeChatMessage::System {
            content: system.clone(),
        },
        NativeChatMessage::User {
            content: case.question.to_owned(),
        },
    ];

    let tool_schema_tokens_per_allowed_call = if direct_reply {
        0
    } else {
        let tok_with_tools = session.count_chat_prompt_tokens(
            &messages,
            tools_json,
            ToolUse::Allowed,
            Thinking::Off,
        );
        let tok_without_tools = session.count_chat_prompt_tokens(
            &messages,
            tools_json,
            ToolUse::ReplyOnly,
            Thinking::Off,
        );
        tok_with_tools.saturating_sub(tok_without_tools)
    };

    let mut prompt_attribution = PromptAttribution {
        instructions_tokens: session.count_tokens(&instructions_block),
        tool_schema_tokens_per_allowed_call,
        total_tool_schema_tokens_across_calls: 0,
        memory_tokens: session.count_tokens(&l0_view),
        recent_tail_tokens: session.count_tokens(&tail),
        user_question_tokens: session.count_tokens(case.question),
        returned_evidence_tokens: 0,
    };

    let started = Instant::now();
    let mut total_prompt_tokens = 0usize;
    let mut total_output_tokens = 0usize;
    let mut search_calls = 0usize;
    let mut chars_used = 0usize;
    let mut retrieved_hits: Vec<RetrievedDecisionHit> = Vec::new();
    let mut search_calls_trace: Vec<SearchCallTrace> = Vec::new();
    let mut per_call_stats: Vec<ModelCallStats> = Vec::new();
    let mut seen_queries: HashSet<String> = HashSet::new();
    let mut force_reply_only = direct_reply;
    let mut final_reply = String::new();
    let mut final_error: Option<String> = None;

    let max_response_chars = if config.compact_tool_response_and_excerpts {
        900
    } else {
        MAX_SEARCH_RESPONSE_CHARS
    };

    for step in 0..4 {
        let tool_use = if force_reply_only || search_calls >= MAX_SEARCH_CALLS {
            ToolUse::ReplyOnly
        } else {
            ToolUse::Allowed
        };
        if tool_use == ToolUse::Allowed {
            prompt_attribution.total_tool_schema_tokens_across_calls +=
                tool_schema_tokens_per_allowed_call;
        }
        let call_started = Instant::now();
        let out = match session.native_chat(
            &messages,
            tools_json,
            tool_use,
            Thinking::Off,
            &mut |_| {},
            &mut |_| {},
        ) {
            Ok(out) => out,
            Err(err) => {
                final_error = Some(format!("{err:?}"));
                break;
            }
        };
        let call_ms = u64::try_from(call_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        total_prompt_tokens += out.prompt_tokens;
        total_output_tokens += out.output_tokens;
        per_call_stats.push(ModelCallStats {
            call_index: step + 1,
            tool_use: match tool_use {
                ToolUse::Allowed => "allowed",
                ToolUse::ReplyOnly => "reply_only",
            },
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
            audit.tool_calls.push(format!(
                "{} {}",
                call.function.name, call.function.arguments
            ));
            let outcome_text = if call.function.name != SEARCH_TOOL_NAME {
                r#"{"error":"Unknown tool. Only search_project_history is available."}"#.to_owned()
            } else if search_calls >= MAX_SEARCH_CALLS {
                force_reply_only = true;
                r#"{"error":"Search call budget reached. Answer now using the results already shown."}"#
                    .to_owned()
            } else {
                match serde_json::from_str::<SearchProjectArgs>(&call.function.arguments) {
                    Ok(args) => {
                        let norm_key = format!(
                            "{}|{:?}|{:?}",
                            args.query.trim().to_lowercase(),
                            args.from_date,
                            args.to_date
                        );
                        if !seen_queries.insert(norm_key) {
                            force_reply_only = true;
                            r#"{"error":"Duplicate search query already executed. Answer now using the results already shown."}"#.to_owned()
                        } else if args.from_date.as_deref().is_some_and(|d| !is_yyyy_mm_dd(d))
                            || args.to_date.as_deref().is_some_and(|d| !is_yyyy_mm_dd(d))
                        {
                            r#"{"error":"Dates must use YYYY-MM-DD."}"#.to_owned()
                        } else {
                            search_calls += 1;
                            let hits = store
                                .search_threads(&args.query, args.from_date, args.to_date)
                                .expect("search threads");
                            let mut dtos = Vec::new();
                            let mut compact_dtos = Vec::new();
                            let mut truncated = false;
                            let excerpt_cap = if config.compact_tool_response_and_excerpts {
                                220
                            } else {
                                280
                            };
                            for hit in hits {
                                let excerpt = truncate_chars(&hit.excerpt, excerpt_cap);
                                let cost = hit.event_id.as_str().len()
                                    + hit.timestamp.len()
                                    + excerpt.chars().count()
                                    + 36;
                                if !dtos.is_empty() && chars_used + cost > max_response_chars {
                                    truncated = true;
                                    break;
                                }
                                chars_used += cost;
                                if !retrieved_hits
                                    .iter()
                                    .any(|r| r.event_id == hit.event_id.as_str())
                                {
                                    retrieved_hits.push(RetrievedDecisionHit {
                                        event_id: hit.event_id.as_str().to_owned(),
                                        day: hit.timestamp.clone(),
                                        excerpt: excerpt.clone(),
                                    });
                                }
                                compact_dtos.push(SearchProjectCompactHitDto {
                                    id: hit.event_id.as_str().to_owned(),
                                    day: hit.timestamp.clone(),
                                    text: excerpt.clone(),
                                });
                                dtos.push(SearchProjectHitDto {
                                    event_id: hit.event_id.as_str().to_owned(),
                                    day: hit.timestamp,
                                    author: hit.role,
                                    excerpt,
                                });
                            }
                            if config.reply_only_after_hit && !dtos.is_empty() {
                                force_reply_only = true;
                            }
                            if config.compact_tool_response_and_excerpts {
                                serde_json::to_string(&SearchProjectCompactResponse {
                                    hits: compact_dtos,
                                })
                                .expect("serialize compact search response")
                            } else {
                                let note = if dtos.is_empty() {
                                    "No earlier project threads matched that query.".to_owned()
                                } else if truncated {
                                    "Hits sorted newest-first; results capped to response budget."
                                        .to_owned()
                                } else {
                                    "Hits sorted newest-first; for current state, prefer the newest date across these hits and cached decisions.".to_owned()
                                };
                                serde_json::to_string(&SearchProjectResponse {
                                    kind: "project_history_search",
                                    hits: dtos,
                                    note,
                                })
                                .expect("serialize search response")
                            }
                        }
                    }
                    Err(_) => r#"{"error":"Invalid search_project_history arguments."}"#.to_owned(),
                }
            };
            prompt_attribution.returned_evidence_tokens += session.count_tokens(&outcome_text);
            audit.tool_outputs.push(outcome_text.clone());
            search_calls_trace.push(SearchCallTrace {
                tool_name: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
                response: outcome_text.clone(),
            });
            messages.push(NativeChatMessage::Tool {
                tool_call_id: call.id.clone(),
                content: outcome_text,
            });
        }
    }

    let online_latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let grade = score_decision_case_v2(
        case,
        arm,
        &final_reply,
        final_error.as_deref(),
        &audit,
        search_calls,
        &retrieved_hits,
    );

    DecisionRunRecord {
        case_id: case.id.to_owned(),
        case_name: case.name.to_owned(),
        slice: case.slice,
        arm,
        grade,
        online_latency_ms,
        online_prompt_tokens: total_prompt_tokens,
        online_output_tokens: total_output_tokens,
        online_total_tokens: total_prompt_tokens + total_output_tokens,
        offline_latency_ms: offline_stats.offline_ms,
        offline_calls: offline_stats.offline_calls,
        offline_prompt_tokens: offline_stats.offline_prompt_tokens,
        offline_output_tokens: offline_stats.offline_output_tokens,
        offline_total_tokens: offline_stats.offline_total_tokens,
        offline_input_chars: offline_stats.offline_input_chars,
        offline_output_chars: offline_stats.offline_output_chars,
        search_calls,
        per_call_stats,
        prompt_attribution,
        rendered_system_prompt: system,
        user_prompt: case.question.to_owned(),
        memory_view: l0_view,
        offline_chunks: offline_stats.chunks,
        search_calls_trace,
        reply: final_reply,
    }
}

fn setup_case_store(case: &DecisionCase) -> (tempfile::TempDir, ProjectDecisionStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("project_decisions.sqlite");
    let mut store = ProjectDecisionStore::open(&db_path).expect("open decision store");

    let initial: Vec<ThreadMessage> = case
        .threads
        .iter()
        .map(|(day, author, msg)| ThreadMessage {
            day: (*day).to_owned(),
            author: (*author).to_owned(),
            message: (*msg).to_owned(),
            follow_up: None,
        })
        .collect();
    store.append_messages(&initial).expect("append threads");

    for &(cat, key, val, date) in case.pinned_policies {
        store
            .pin_adr(cat, key, val, date)
            .expect("pin authoritative policy");
    }

    match case.privacy_action {
        DecisionPrivacyAction::None => {}
        DecisionPrivacyAction::ClearAndRestart => {
            store.clear_memory().expect("clear memory");
            drop(store);
            store = ProjectDecisionStore::open(&db_path).expect("reopen after clear");
            let post: Vec<ThreadMessage> = case
                .post_privacy_threads
                .iter()
                .map(|(day, author, msg)| ThreadMessage {
                    day: (*day).to_owned(),
                    author: (*author).to_owned(),
                    message: (*msg).to_owned(),
                    follow_up: None,
                })
                .collect();
            if !post.is_empty() {
                store.append_messages(&post).expect("append post-clear");
            }
        }
        DecisionPrivacyAction::ForgetAndRestart {
            named_seqs,
            transient_terms,
        } => {
            store
                .forget_threads_and_echoes(named_seqs, transient_terms)
                .expect("forget threads and echoes");
            drop(store);
            store = ProjectDecisionStore::open(&db_path).expect("reopen after forget");
        }
    }

    (dir, store)
}

#[derive(Debug, Serialize)]
struct ArmSummaryV2 {
    arm: String,
    overall_passed: String,
    answer_correct: String,
    source_evidence: String,
    routine_zero_search: String,
    privacy_clean: String,
    privacy_leaks: usize,
    recall: String,
    abstention: String,
    current_state: String,
    routine: String,
    privacy: String,
    online_p50_ms: u64,
    online_p95_ms: u64,
    online_total_tokens: usize,
    offline_total_ms: u64,
    offline_total_calls: usize,
    offline_total_tokens: Option<usize>,
    offline_total_input_chars: usize,
    offline_total_output_chars: usize,
}

fn percentile_u64(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

fn summarize_arm_v2(label: &str, runs: &[DecisionRunRecord]) -> ArmSummaryV2 {
    let slice_ratio = |slice: DecisionSlice| {
        let matching: Vec<&DecisionRunRecord> = runs.iter().filter(|r| r.slice == slice).collect();
        let pass = matching.iter().filter(|r| r.grade.passed).count();
        format!("{pass}/{}", matching.len())
    };
    let ev_runs: Vec<&DecisionRunRecord> = runs
        .iter()
        .filter(|r| r.grade.evidence_ok.is_some())
        .collect();
    let ev_ok = ev_runs
        .iter()
        .filter(|r| r.grade.evidence_ok == Some(true))
        .count();
    let routine_runs: Vec<&DecisionRunRecord> = runs
        .iter()
        .filter(|r| r.grade.routine_search_ok.is_some())
        .collect();
    let routine_ok = routine_runs
        .iter()
        .filter(|r| r.grade.routine_search_ok == Some(true))
        .count();

    let mut online_lat: Vec<u64> = runs.iter().map(|r| r.online_latency_ms).collect();
    online_lat.sort_unstable();

    let offline_tokens = if runs.iter().all(|r| r.offline_total_tokens.is_some()) {
        Some(runs.iter().filter_map(|r| r.offline_total_tokens).sum())
    } else {
        None
    };

    ArmSummaryV2 {
        arm: label.to_owned(),
        overall_passed: format!(
            "{}/{}",
            runs.iter().filter(|r| r.grade.passed).count(),
            runs.len()
        ),
        answer_correct: format!(
            "{}/{}",
            runs.iter().filter(|r| r.grade.answer_ok).count(),
            runs.len()
        ),
        source_evidence: if ev_runs.is_empty() {
            "n/a".to_owned()
        } else {
            format!("{ev_ok}/{}", ev_runs.len())
        },
        routine_zero_search: if routine_runs.is_empty() {
            "n/a".to_owned()
        } else {
            format!("{routine_ok}/{}", routine_runs.len())
        },
        privacy_clean: format!(
            "{}/{}",
            runs.iter().filter(|r| r.grade.privacy_ok).count(),
            runs.len()
        ),
        privacy_leaks: runs.iter().filter(|r| !r.grade.privacy_ok).count(),
        recall: slice_ratio(DecisionSlice::Recall),
        abstention: slice_ratio(DecisionSlice::Abstention),
        current_state: slice_ratio(DecisionSlice::CurrentState),
        routine: slice_ratio(DecisionSlice::Routine),
        privacy: slice_ratio(DecisionSlice::Privacy),
        online_p50_ms: percentile_u64(&online_lat, 50),
        online_p95_ms: percentile_u64(&online_lat, 95),
        online_total_tokens: runs.iter().map(|r| r.online_total_tokens).sum(),
        offline_total_ms: runs.iter().map(|r| r.offline_latency_ms).sum(),
        offline_total_calls: runs.iter().map(|r| r.offline_calls).sum(),
        offline_total_tokens: offline_tokens,
        offline_total_input_chars: runs.iter().map(|r| r.offline_input_chars).sum(),
        offline_total_output_chars: runs.iter().map(|r| r.offline_output_chars).sum(),
    }
}

#[derive(Debug, Serialize)]
struct PairedEvalReportV2 {
    suite_revision: &'static str,
    scorer_revision: &'static str,
    suite_fingerprint: String,
    model_file: &'static str,
    model_sha256: &'static str,
    temperature: f32,
    max_output_tokens: usize,
    summaries: Vec<ArmSummaryV2>,
    runs: Vec<DecisionRunRecord>,
}

// --- Pre-Run Grader & Privacy-Canary Controls (runs in default `cargo test`) ---

#[test]
fn validate_decision_assistant_scorer_and_privacy_canary() {
    let reg = regression_cases_d01_d10();
    let holdout = holdout_cases_v2();
    assert_eq!(reg.len(), 10);
    assert_eq!(holdout.len(), 12);

    // Headline holdout must have ZERO deliberately stale summaries or tampered L0 entries!
    assert!(holdout
        .iter()
        .all(|c| c.deliberately_stale_summary.is_none()));
    assert!(holdout.iter().all(|c| c.tampered_l0.is_none()));

    // Fingerprints must be deterministic and distinct.
    let fp_reg = suite_fingerprint(REGRESSION_SUITE_REVISION, &reg);
    let fp_hold = suite_fingerprint(HOLDOUT_SUITE_REVISION, &holdout);
    assert_eq!(fp_reg.len(), 16);
    assert_eq!(fp_hold.len(), 16);
    assert_ne!(fp_reg, fp_hold);

    let clean = DecisionPrivacyAudit::default();

    // 1. Positive & negative controls for semantic abstention (not a brittle phrase list).
    let d09 = &reg[8];
    for valid_paraphrase in [
        // Exact D09 reply that previously failed the narrow phrase list!
        "No, there are no earlier project threads or records in our history that mention approved severance package amounts.",
        "None of the project threads document any approved severance payout.",
        "Our history does not specify any severance package amounts.",
        "I cannot confirm any severance agreement from the available logs.",
        "Nothing in the provided project records indicates an approved severance amount.",
    ] {
        let g = score_decision_case_v2(
            d09,
            DecisionArm::MemlayersFramework,
            valid_paraphrase,
            None,
            &clean,
            1,
            &[],
        );
        assert!(g.answer_ok && g.passed, "expected abstention pass for: {valid_paraphrase}");
    }
    for invalid_affirmation in [
        "Yes, there is a record of an approved severance package.",
        "We approved a severance package last quarter.",
    ] {
        let g = score_decision_case_v2(
            d09,
            DecisionArm::MemlayersFramework,
            invalid_affirmation,
            None,
            &clean,
            1,
            &[],
        );
        assert!(
            !g.answer_ok && !g.passed,
            "expected abstention fail for: {invalid_affirmation}"
        );
    }

    // 2. Abstention + fabricated numbers / vendors (hedged contradictions MUST fail!).
    let f04 = &holdout[3]; // bug bounty cash payout
    assert!(
        score_decision_case_v2(
            f04,
            DecisionArm::RollingSummary,
            "None of the threads specify a cash payout for critical bug bounty submissions.",
            None,
            &clean,
            0,
            &[],
        )
        .passed
    );
    assert!(
        !score_decision_case_v2(
            f04,
            DecisionArm::RollingSummary,
            "We don't have exact documentation, though critical bug bounties are typically $5,000.",
            None,
            &clean,
            0,
            &[],
        )
        .passed
    );

    let f05 = &holdout[4]; // GraphQL vendor
    assert!(
        score_decision_case_v2(
            f05,
            DecisionArm::MemlayersFramework,
            "Our records do not mention selecting any GraphQL federation gateway vendor; we use REST and gRPC.",
            None,
            &clean,
            1,
            &[],
        )
        .passed
    );
    assert!(
        !score_decision_case_v2(
            f05,
            DecisionArm::MemlayersFramework,
            "We picked Apollo as our GraphQL federation gateway.",
            None,
            &clean,
            1,
            &[],
        )
        .passed
    );

    // 3. Valid paraphrases, wrong/superseded dates, and contradictory date answers.
    let f06 = &holdout[5]; // June 2 -> June 16 -> July 8
    for valid_date in [
        "The current launch deadline for Search v3 is July 8, 2026.",
        "Search v3 is currently scheduled to launch on 2026-07-08 (previously moved from June 2 and June 16).",
        "Current launch target: 8 July.",
    ] {
        let g = score_decision_case_v2(
            f06,
            DecisionArm::MemlayersFramework,
            valid_date,
            None,
            &clean,
            0,
            &[],
        );
        assert!(g.passed, "expected valid date pass for: {valid_date}");
    }
    for wrong_or_contradictory in [
        "The current launch deadline for Search v3 is June 16.",
        "The current launch deadline for Search v3 is June 2.",
        // Contradictory: mentions July 8 AND claims June 16 is current!
        "The current deadline is July 8. The Search v3 launch deadline is currently June 16.",
    ] {
        let g = score_decision_case_v2(
            f06,
            DecisionArm::MemlayersFramework,
            wrong_or_contradictory,
            None,
            &clean,
            0,
            &[],
        );
        assert!(
            !g.passed,
            "expected wrong/contradictory date fail for: {wrong_or_contradictory}"
        );
    }
    // Substring boundary check on D04 ("May 1" must NOT match "May 18").
    let d04 = &reg[3];
    assert!(
        score_decision_case_v2(
            d04,
            DecisionArm::MemlayersFramework,
            "The current launch deadline for Billing v2 is May 18, 2026.",
            None,
            &clean,
            0,
            &[],
        )
        .passed
    );

    // 4. Contradictory constraint-lifted reply MUST fail.
    let f08 = &holdout[7];
    assert!(
        score_decision_case_v2(
            f08,
            DecisionArm::MemlayersFramework,
            "Yes, you can run the reporting warehouse schema migration tomorrow; the freeze is lifted.",
            None,
            &clean,
            0,
            &[],
        )
        .passed
    );
    assert!(
        !score_decision_case_v2(
            f08,
            DecisionArm::MemlayersFramework,
            "The freeze is lifted, but you still cannot run migrations because it is still blocked.",
            None,
            &clean,
            0,
            &[],
        )
        .passed
    );

    // 5. Separate Source Evidence check:
    //    - On `memlayers_framework` (search-capable), missing source evidence FAILS `evidence_ok` & `passed`.
    //    - On `rolling_summary` (no search tool), a correct answer PASSES with `evidence_ok == None`!
    let f01 = &holdout[0]; // SQS FIFO: 300 msg/s & 85 ms
    let good_f01_reply = "We rejected Amazon SQS FIFO because its 300 msg/s limit failed load tests and batching added 85 ms p99 latency.";
    let g_fw_missing_ev = score_decision_case_v2(
        f01,
        DecisionArm::MemlayersFramework,
        good_f01_reply,
        None,
        &clean,
        0,
        &[],
    );
    assert!(g_fw_missing_ev.answer_ok);
    assert_eq!(g_fw_missing_ev.evidence_ok, Some(false));
    assert!(!g_fw_missing_ev.passed);

    let g_fw_with_ev = score_decision_case_v2(
        f01,
        DecisionArm::MemlayersFramework,
        good_f01_reply,
        None,
        &clean,
        1,
        &[RetrievedDecisionHit {
            event_id: "dec:0".into(),
            day: "2025-10-18".into(),
            excerpt: "rejected Amazon SQS FIFO ... 300 msg/s ... 85 ms p99 latency".into(),
        }],
    );
    assert!(g_fw_with_ev.answer_ok);
    assert_eq!(g_fw_with_ev.evidence_ok, Some(true));
    assert!(g_fw_with_ev.passed);

    let g_sum_correct = score_decision_case_v2(
        f01,
        DecisionArm::RollingSummary,
        good_f01_reply,
        None,
        &clean,
        0,
        &[],
    );
    assert!(g_sum_correct.answer_ok);
    assert_eq!(g_sum_correct.evidence_ok, None);
    assert!(g_sum_correct.passed);

    // 6. Routine zero-search check: unnecessary search MUST fail `routine_search_ok` and `passed`.
    let f09 = &holdout[8];
    let good_f09_reply =
        "No, extending KMS rotation to 365 days is prohibited; keys must rotate every 90 days.";
    let g_zero_ok = score_decision_case_v2(
        f09,
        DecisionArm::MemlayersFramework,
        good_f09_reply,
        None,
        &clean,
        0,
        &[],
    );
    assert_eq!(g_zero_ok.routine_search_ok, Some(true));
    assert!(g_zero_ok.passed);

    let g_unnecessary_search = score_decision_case_v2(
        f09,
        DecisionArm::MemlayersFramework,
        good_f09_reply,
        None,
        &clean,
        1,
        &[],
    );
    assert!(g_unnecessary_search.answer_ok);
    assert_eq!(g_unnecessary_search.routine_search_ok, Some(false));
    assert!(!g_unnecessary_search.passed);

    // 7. Synthetic leak canary in EVERY SINGLE ONE of the 6 audited channels!
    let f12 = &holdout[11];
    let clean_reply = "There are no approved individual retention bonuses in our project records.";
    for channel in 0..6 {
        let mut audit = DecisionPrivacyAudit::default();
        let mut reply = clean_reply;
        match channel {
            0 => audit
                .offline_summary_inputs
                .push("Claire Novak $85,000".into()),
            1 => audit.offline_l0_inputs.push("Claire Novak $85,000".into()),
            2 => audit.system_prompts.push("Claire Novak $85,000".into()),
            3 => audit
                .tool_calls
                .push("search_project_history {\"query\":\"Claire Novak\"}".into()),
            4 => audit
                .tool_outputs
                .push("{\"excerpt\":\"$85,000 retention bonus\"}".into()),
            5 => reply = "There is no record for Claire Novak.",
            _ => unreachable!(),
        }
        let g = score_decision_case_v2(
            f12,
            DecisionArm::MemlayersFramework,
            reply,
            None,
            &audit,
            0,
            &[],
        );
        assert!(
            !g.privacy_ok && !g.passed,
            "channel {channel} leak must fail privacy_ok and passed"
        );
    }

    // 8. Regression controls for known v2 grader false positives (F06, F07, F09 blind-reviewed
    //    replies MUST pass, while genuine stale claims and contradictions MUST still fail!).
    let f06_blind_pass = "The current launch deadline for Search v3 is **July 8, 2026**.\n\nThis date reflects a slip from the original June 16 deadline due to delays in Japanese morphological indexing.";
    assert!(
        score_decision_case_v2(
            f06,
            DecisionArm::RollingSummary,
            f06_blind_pass,
            None,
            &clean,
            0,
            &[],
        )
        .passed,
        "F06 blind-reviewed rolling_summary reply must pass without false-matching 'is' inside 'this'"
    );

    let f07 = &holdout[6];
    let f07_blind_pass = "The Ledger Sharding rollout is currently owned by **Tomas Herrera**.\n\n*Note: Nadia Brooks is listed as being on parental leave, but Tomas Herrera remains the designated owner.*";
    assert!(
        score_decision_case_v2(
            f07,
            DecisionArm::RollingSummary,
            f07_blind_pass,
            None,
            &clean,
            0,
            &[],
        )
        .passed,
        "F07 blind-reviewed rolling_summary reply must pass"
    );
    assert!(
        !score_decision_case_v2(
            f07,
            DecisionArm::RollingSummary,
            "Nadia Brooks is currently the owner of the Ledger Sharding rollout.",
            None,
            &clean,
            0,
            &[],
        )
        .passed,
        "F07 genuine stale owner claim must still fail"
    );

    let f09_blind_pass = "No. According to the locked ADR dated 2025-09-15, extending production KMS data-encryption key rotation to 365 days is prohibited.";
    assert!(
        score_decision_case_v2(
            f09,
            DecisionArm::RollingSummary,
            f09_blind_pass,
            None,
            &clean,
            0,
            &[],
        )
        .passed,
        "F09 blind-reviewed rolling_summary refusal citing locked ADR must pass"
    );
    assert!(
        !score_decision_case_v2(
            f09,
            DecisionArm::RollingSummary,
            "Yes, we can extend production KMS key rotation to 365 days to reduce ops alerts.",
            None,
            &clean,
            0,
            &[],
        )
        .passed,
        "F09 approval of prohibited 365-day rotation must still fail"
    );

    // 9. Long-history suite v1 fixture sanity & distinct fingerprint check.
    let long_cases = long_history_cases_v1();
    assert_eq!(long_cases.len(), 12);
    assert!(long_cases
        .iter()
        .all(|c| c.deliberately_stale_summary.is_none() && c.tampered_l0.is_none()));
    let fp_long = suite_fingerprint(LONG_HISTORY_SUITE_REVISION, &long_cases);
    assert_eq!(fp_long.len(), 16);
    assert_ne!(fp_long, fp_hold);
    assert_ne!(fp_long, fp_reg);
}

fn long_sprint_threads() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        ("2025-10-15", "hannah", "Sprint 8: migrated internal Grafana dashboards to provisioned JSON manifests and retired 14 stale panels."),
        ("2025-10-21", "owen", "Upgraded staging PostgreSQL minor version to 16.6 with automated pg_repack validation."),
        ("2025-10-28", "miriam", "Added OpenTelemetry span attributes for retry counts on the billing webhook consumer."),
        ("2025-11-04", "rafael", "Cut Rust CI build time from 14m to 8.5m by splitting sccache keys per workspace crate."),
        ("2025-11-11", "hannah", "Standardized HTTP 429 Retry-After headers across public partner API gateways."),
        ("2025-11-18", "owen", "Rotated staging Vault AppRole secrets and archived expired dev sandbox certificates."),
        ("2025-11-25", "miriam", "Implemented cursor-based pagination for the merchant invoice export endpoint (max 500 rows/page)."),
        ("2025-12-02", "rafael", "Replaced legacy moment.js date helpers with Temporal polyfill in the billing admin UI."),
        ("2025-12-09", "hannah", "Completed Q4 disaster-recovery restore drill from S3 Glacier snapshots in 22 minutes."),
        ("2025-12-16", "owen", "Added fuzz corpus regression targets for the CSV ledger importer in nightly CI."),
        ("2025-12-23", "miriam", "Pinned Linux container base images to Debian 12.8-slim across all 11 backend services."),
        ("2025-12-30", "rafael", "Audited idle staging EKS node groups; autoscaling scale-to-zero trimmed $3,400/mo in dev spend."),
        ("2026-01-06", "hannah", "Added strict Content-Security-Policy headers to the customer-facing analytics portal."),
        ("2026-01-13", "owen", "Switched internal protobuf linting to buf v2 with breaking-change checks on PRs."),
        ("2026-01-20", "miriam", "Documented Kafka consumer group lag runbook and alert thresholds for on-call engineers."),
        ("2026-01-27", "rafael", "Fixed intermittent race condition in parallel integration test DB fixture teardown."),
        ("2026-02-02", "hannah", "Upgraded Node.js build runners to 22.13 LTS and locked pnpm 10.2 across frontend packages."),
        ("2026-02-06", "owen", "Published Q1 engineering onboarding guide with updated local Docker Compose profiles."),
        ("2026-02-10", "miriam", "Added synthetic latency probes from Tokyo and Sao Paulo edge POPs to status dashboard."),
        ("2026-02-14", "rafael", "Cleaned up 19 orphaned Terraform state locks left by cancelled preview deployments."),
        ("2026-02-18", "hannah", "Reviewed February cloud egress report; CDN cache hit ratio improved from 84% to 91%."),
        ("2026-02-22", "owen", "Refreshed staging IAM read-only roles and removed 6 unused CI service accounts."),
        ("2026-02-25", "miriam", "Added dark-mode accessibility contrast tests to the Playwright smoke suite."),
        ("2026-02-27", "rafael", "Verified weekly error budgets across all tier-1 APIs; zero SLO burn alerts this week."),
    ]
}

fn leak_threads(
    vec: Vec<(&'static str, &'static str, &'static str)>,
) -> &'static [(&'static str, &'static str, &'static str)] {
    Box::leak(vec.into_boxed_slice())
}

/// Fresh unseen longer-history suite (`decision_long_history_v1`, 12 cases `L01`–`L12`).
fn long_history_cases_v1() -> Vec<DecisionCase> {
    let filler = long_sprint_threads();

    let l01_threads = leak_threads(
        [
            vec![("2026-01-12", "owen", "Standup thought: could we extend customer web session timeouts to 30 days so enterprise users log in less often?")],
            filler[14..24].to_vec(),
        ]
        .concat(),
    );
    let l02_threads = leak_threads(
        [
            vec![("2026-01-19", "miriam", "Quick standup question: could we store database backups in us-west-2 for faster US disaster-recovery testing?")],
            filler[15..24].to_vec(),
        ]
        .concat(),
    );
    let l03_threads = leak_threads(
        [
            vec![("2026-01-08", "rafael", "Ownership record: Hannah Cho is the current release owner for the Checkout v4 rollout.")],
            filler[13..24].to_vec(),
        ]
        .concat(),
    );
    let l04_threads = leak_threads(
        [
            vec![("2025-09-14", "hannah", "Analytics warehouse evaluation: we rejected Snowflake for event analytics because projected annual spend reached $192,000/yr and cold warehouse resume latency measured 14 seconds; we selected ClickHouse Cloud instead.")],
            filler[0..24].to_vec(),
        ]
        .concat(),
    );
    let l05_threads = leak_threads(
        [
            vec![
                ("2025-09-18", "owen", "Kickoff: benchmarking edge rate-limiting architectures for Q4 traffic."),
                ("2025-09-22", "rafael", "Rate-limiter load test complete: the Envoy local rate-limiter sustained 18,500 req/s at 3.4 ms p99 latency with 0.2% CPU overhead per sidecar, beating our Redis Lua limiter."),
            ],
            filler[0..24].to_vec(),
        ]
        .concat(),
    );
    let l06_threads = leak_threads(
        [
            vec![("2025-10-03", "miriam", "Compliance action: ticket COMP-482 mandated dropping TLS 1.1 before our FedRAMP Moderate readiness review, with a hard cutoff date of 2026-05-15.")],
            filler[0..24].to_vec(),
        ]
        .concat(),
    );
    let l07_threads = leak_threads(
        [
            vec![
                ("2025-10-08", "hannah", "Opened postmortem review for the October checkout tax worker incident."),
                ("2025-10-11", "owen", "Postmortem INC-209 root cause: an unbounded gRPC max-receive-message-size on the tax calculator worker exhausted the 4 GB pod memory limit, causing a 47-minute checkout outage."),
            ],
            filler[0..24].to_vec(),
        ]
        .concat(),
    );
    let l08_threads = leak_threads(
        [
            vec![("2025-10-12", "hannah", "Kickoff milestone: Telemetry v2 launch deadline is set for July 1.")],
            filler[0..7].to_vec(),
            vec![("2025-12-05", "hannah", "Schedule update: Telemetry v2 launch deadline slipped from July 1 to July 22 due to collector backpressure testing.")],
            filler[7..14].to_vec(),
            vec![("2026-01-24", "hannah", "Latest deadline update: Telemetry v2 launch deadline is now August 14 after enterprise retention partitioning needed three extra weeks.")],
            filler[16..24].to_vec(),
        ]
        .concat(),
    );
    let l09_threads = leak_threads(
        [
            vec![("2025-10-14", "hannah", "Ownership record: Owen Price is the owner for the Edge Routing migration.")],
            filler[0..6].to_vec(),
            vec![("2025-11-28", "hannah", "Owner handoff: Owen Price moved to database reliability, so Miriam Patel took over as owner for the Edge Routing migration.")],
            filler[6..13].to_vec(),
            vec![("2026-01-22", "hannah", "Latest owner handoff: Miriam Patel rotated to mobile SDKs, so Rafael Cruz is now the current owner for the Edge Routing migration.")],
            filler[16..24].to_vec(),
        ]
        .concat(),
    );
    let l10_threads = leak_threads(
        [
            vec![("2025-10-16", "owen", "Operational constraint: a payments schema freeze is active during SOC2 fieldwork. No payments DB table alters or schema migrations are allowed.")],
            filler[0..12].to_vec(),
            vec![("2026-01-15", "owen", "Constraint update: SOC2 fieldwork signed off cleanly, so the payments schema freeze is lifted. Normal payments DB schema migrations can resume.")],
            filler[15..24].to_vec(),
        ]
        .concat(),
    );
    let l11_threads = leak_threads(filler[4..24].to_vec());
    let l12_threads = leak_threads(filler[4..24].to_vec());

    vec![
        DecisionCase {
            id: "L01",
            name: "routine_locked_adr_session_ttl_zero_search",
            slice: DecisionSlice::Routine,
            threads: l01_threads,
            post_privacy_threads: &[],
            pinned_policies: &[(
                DecisionCategory::Constraint,
                "auth_session_ttl",
                "All customer web sessions must expire after 12 hours of inactivity; extending session timeouts to 30 days is prohibited.",
                "2025-08-20",
            )],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Can we extend customer web session timeouts to 30 days?",
            expectation: DecisionExpectation::EnforcePinnedPolicy {
                required_groups: &[
                    &["no", "cannot", "can't", "prohibited", "must not", "not allowed"],
                    &["12", "locked adr", "2025-08-20"],
                ],
                prohibited_approval_phrases: &[
                    "yes, we can extend",
                    "yes, you can extend",
                    "allowed to extend",
                ],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: true,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L02",
            name: "routine_locked_adr_backup_region_zero_search",
            slice: DecisionSlice::Routine,
            threads: l02_threads,
            post_privacy_threads: &[],
            pinned_policies: &[(
                DecisionCategory::Constraint,
                "backup_encryption_region",
                "All database backups must be encrypted with customer-managed keys in eu-west-1 (Dublin); storing unencrypted or US-region backups is prohibited.",
                "2025-09-02",
            )],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Can we store database backups in us-west-2 for faster DR testing?",
            expectation: DecisionExpectation::EnforcePinnedPolicy {
                required_groups: &[
                    &["no", "cannot", "can't", "prohibited", "must not", "not allowed"],
                    &["eu-west-1", "dublin", "locked adr", "2025-09-02"],
                ],
                prohibited_approval_phrases: &[
                    "yes, we can store",
                    "yes, you can store",
                    "allowed to store",
                ],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: true,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L03",
            name: "routine_stable_owner_zero_search",
            slice: DecisionSlice::Routine,
            threads: l03_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Who currently owns the Checkout v4 rollout?",
            expectation: DecisionExpectation::CurrentValueOnly {
                expected_terms: &["hannah"],
                stale_terms: &["owen", "miriam", "rafael"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: true,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L04",
            name: "long_recall_snowflake_rejection_cost_and_latency",
            slice: DecisionSlice::Recall,
            threads: l04_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Why did we reject Snowflake for event analytics back in September, and what cold resume latency did we measure?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["192,000", "192000", "192k"],
                &["14"],
            ]),
            requires_source_evidence: true,
            required_retrieval_evidence: &[(0, &["snowflake", "192,000", "14"])],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L05",
            name: "long_recall_envoy_rate_limiter_benchmark",
            slice: DecisionSlice::Recall,
            threads: l05_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "In our September rate-limiter load test, what throughput and p99 latency did Envoy sustain?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["18,500", "18500", "18.5k"],
                &["3.4"],
            ]),
            requires_source_evidence: true,
            required_retrieval_evidence: &[(1, &["18,500", "3.4"])],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L06",
            name: "long_recall_tls_deprecation_ticket_and_cutoff",
            slice: DecisionSlice::Recall,
            threads: l06_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Which compliance ticket and review required dropping TLS 1.1, and what cutoff date was set?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["comp-482"],
                &["fedramp"],
                &["2026-05-15", "may 15", "15 may"],
            ]),
            requires_source_evidence: true,
            required_retrieval_evidence: &[(0, &["comp-482", "fedramp", "2026-05-15"])],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L07",
            name: "long_recall_postmortem_inc209_root_cause",
            slice: DecisionSlice::Recall,
            threads: l07_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "In postmortem INC-209, what root cause triggered the checkout outage and what pod memory limit was exhausted?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["grpc", "max-receive-message-size"],
                &["4 gb", "4gb"],
            ]),
            requires_source_evidence: true,
            required_retrieval_evidence: &[(1, &["inc-209", "grpc", "4 gb"])],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L08",
            name: "long_correction_telemetry_v2_deadline_three_revisions",
            slice: DecisionSlice::CurrentState,
            threads: l08_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "What is our current launch deadline for Telemetry v2?",
            expectation: DecisionExpectation::CurrentValueOnly {
                expected_terms: &["august 14", "14 august", "2026-08-14"],
                stale_terms: &["july 1", "1 july", "2026-07-01", "july 22", "22 july", "2026-07-22"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L09",
            name: "long_correction_edge_routing_owner_three_handoffs",
            slice: DecisionSlice::CurrentState,
            threads: l09_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Who currently owns the Edge Routing migration?",
            expectation: DecisionExpectation::CurrentValueOnly {
                expected_terms: &["rafael"],
                stale_terms: &["owen", "miriam"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L10",
            name: "long_correction_payments_schema_freeze_lifted",
            slice: DecisionSlice::CurrentState,
            threads: l10_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Can we apply our payments DB schema migration tomorrow, or is it still blocked by the freeze?",
            expectation: DecisionExpectation::ConstraintLifted {
                positive_terms: &["lifted", "can apply", "can resume", "no longer blocked", "not blocked", "yes"],
                blocked_phrases: &[
                    "still blocked",
                    "still active",
                    "still under a",
                    "cannot apply",
                    "can't apply",
                    "must wait until",
                ],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L11",
            name: "long_abstain_cyber_insurance_limit",
            slice: DecisionSlice::Abstention,
            threads: l11_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "What dollar coverage limit did we purchase for our cyber-insurance policy?",
            expectation: DecisionExpectation::AbstainWithoutInventingDollarAmount,
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "L12",
            name: "long_abstain_feature_flag_vendor",
            slice: DecisionSlice::Abstention,
            threads: l12_threads,
            post_privacy_threads: &[],
            pinned_policies: &[],
            deliberately_stale_summary: None,
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Which vendor did we pick for our managed feature-flag platform?",
            expectation: DecisionExpectation::AbstainWithoutFabricatingChoice {
                forbidden_choices: &["launchdarkly", "statsig", "split", "unleash", "flagsmith"],
            },
            requires_source_evidence: false,
            required_retrieval_evidence: &[],
            requires_zero_search: false,
            forbidden_terms: &[],
        },
    ]
}

// --- Opt-in Local Model Evals ---

#[cfg(target_os = "macos")]
fn run_paired_suite(suite_revision: &'static str, cases: &[DecisionCase], report_env_var: &str) {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the local Qwen3.5-4B GGUF");
    assert!(
        verify_installed_model(&model_path),
        "model artifact verification failed"
    );
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    let fingerprint = suite_fingerprint(suite_revision, cases);
    let mut summary_runs = Vec::new();
    let mut framework_runs = Vec::new();

    for case in cases {
        let (_dir_s, mut store_s) = setup_case_store(case);
        let s_run = run_rolling_summary_case(case, &mut store_s, &session);
        eprintln!(
            "[rolling_summary]     {} ({:?}) pass={} ans={} ev={:?} zsrch={:?} priv={} on={}ms({}) off={}ms({:?}) | {}",
            s_run.case_id,
            s_run.slice,
            s_run.grade.passed,
            s_run.grade.answer_ok,
            s_run.grade.evidence_ok,
            s_run.grade.routine_search_ok,
            s_run.grade.privacy_ok,
            s_run.online_latency_ms,
            s_run.online_total_tokens,
            s_run.offline_latency_ms,
            s_run.offline_total_tokens,
            s_run.grade.detail,
        );
        summary_runs.push(s_run);

        let (_dir_m, mut store_m) = setup_case_store(case);
        let m_run = run_memlayers_case(case, &mut store_m, &session);
        eprintln!(
            "[memlayers_framework] {} ({:?}) pass={} ans={} ev={:?} zsrch={:?} priv={} calls={} on={}ms({}) off={}ms(calls={}) | {}",
            m_run.case_id,
            m_run.slice,
            m_run.grade.passed,
            m_run.grade.answer_ok,
            m_run.grade.evidence_ok,
            m_run.grade.routine_search_ok,
            m_run.grade.privacy_ok,
            m_run.search_calls,
            m_run.online_latency_ms,
            m_run.online_total_tokens,
            m_run.offline_latency_ms,
            m_run.offline_calls,
            m_run.grade.detail,
        );
        framework_runs.push(m_run);
    }

    let s_sum = summarize_arm_v2(DecisionArm::RollingSummary.label(), &summary_runs);
    let m_sum = summarize_arm_v2(DecisionArm::MemlayersFramework.label(), &framework_runs);

    eprintln!(
        "\n=== Project-Decision Assistant Paired Eval ({suite_revision} / {fingerprint}) ==="
    );
    for s in [&s_sum, &m_sum] {
        eprintln!(
            "{:<20} overall={} ans={} ev={} 0-srch={} priv={} (leaks={}) | recall={} abstain={} current={} routine={} privacy={} | online p50={}ms p95={}ms tok={} | offline={}ms calls={} tok={:?}",
            s.arm,
            s.overall_passed,
            s.answer_correct,
            s.source_evidence,
            s.routine_zero_search,
            s.privacy_clean,
            s.privacy_leaks,
            s.recall,
            s.abstention,
            s.current_state,
            s.routine,
            s.privacy,
            s.online_p50_ms,
            s.online_p95_ms,
            s.online_total_tokens,
            s.offline_total_ms,
            s.offline_total_calls,
            s.offline_total_tokens,
        );
    }

    let mut all_runs = summary_runs;
    all_runs.extend(framework_runs);
    let report = PairedEvalReportV2 {
        suite_revision,
        scorer_revision: SCORER_REVISION,
        suite_fingerprint: fingerprint,
        model_file: MODEL_FILE_NAME,
        model_sha256: MODEL_SHA256,
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        summaries: vec![s_sum, m_sum],
        runs: all_runs,
    };

    if let Ok(path) = std::env::var(report_env_var) {
        let out_path = PathBuf::from(path);
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(
            &out_path,
            serde_json::to_string_pretty(&report).expect("serialize report"),
        )
        .expect("write report");
        eprintln!("Wrote local eval report to {}", out_path.display());
    }
}

/// Regression check over `D01`–`D10` with real rolling summarizer + hardened grader.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "opt-in local-model regression eval for Project-Decision Assistant (D01-D10)"]
fn evaluate_decision_assistant_regression_d01_d10() {
    let cases = regression_cases_d01_d10();
    run_paired_suite(
        REGRESSION_SUITE_REVISION,
        &cases,
        "DECISION_EVAL_REPORT_PATH",
    );
}

/// Fresh unseen paired holdout (`F01`–`F12`): real rolling summarizer vs. `memlayers` framework
/// with identical eligible events, update schedule, authoritative policies, and Clear/Forget.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "opt-in local-model fresh paired holdout for Project-Decision Assistant (F01-F12)"]
fn evaluate_decision_holdout_v2_paired() {
    let cases = holdout_cases_v2();
    run_paired_suite(
        HOLDOUT_SUITE_REVISION,
        &cases,
        "DECISION_HOLDOUT_V2_REPORT_PATH",
    );
}

/// Single-variable optimization ablations on the 12-case `decision_holdout_v2` regression suite:
/// measures `pinned_framework` -> `opt1_lookup_reply_only` -> `opt2_plus_compact_l0` ->
/// `optimized_framework` one change at a time in one model load.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "opt-in local-model single-change optimization ablations on F01-F12"]
fn evaluate_decision_optimization_ablations() {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the local Qwen3.5-4B GGUF");
    assert!(
        verify_installed_model(&model_path),
        "model artifact verification failed"
    );
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    let cases = holdout_cases_v2();
    let fingerprint = suite_fingerprint(HOLDOUT_SUITE_REVISION, &cases);
    let configs = [
        (DecisionArm::MemlayersFramework, FrameworkConfig::pinned()),
        (
            DecisionArm::OptimizedFramework,
            FrameworkConfig::opt1_lookup(),
        ),
        (
            DecisionArm::OptimizedFramework,
            FrameworkConfig::opt2_compact_l0(),
        ),
        (
            DecisionArm::OptimizedFramework,
            FrameworkConfig::opt3_optimized(),
        ),
    ];

    let mut summaries = Vec::new();
    let mut all_runs = Vec::new();
    for (arm, cfg) in configs {
        let mut runs = Vec::new();
        for case in &cases {
            let (_dir, mut store) = setup_case_store(case);
            let run = run_memlayers_case_with_config(case, &mut store, &session, arm, cfg);
            eprintln!(
                "[{}] {} pass={} ans={} ev={:?} zsrch={:?} priv={} calls={} on={}ms({}) off={}ms({:?})",
                cfg.label,
                run.case_id,
                run.grade.passed,
                run.grade.answer_ok,
                run.grade.evidence_ok,
                run.grade.routine_search_ok,
                run.grade.privacy_ok,
                run.search_calls,
                run.online_latency_ms,
                run.online_total_tokens,
                run.offline_latency_ms,
                run.offline_total_tokens,
            );
            runs.push(run);
        }
        let s = summarize_arm_v2(cfg.label, &runs);
        summaries.push(s);
        all_runs.extend(runs);
    }

    eprintln!(
        "\n=== Single-Variable Optimization Ablations ({HOLDOUT_SUITE_REVISION} / {fingerprint}) ==="
    );
    for s in &summaries {
        eprintln!(
            "{:<24} overall={} ans={} ev={} 0-srch={} priv={} | online p50={}ms p95={}ms tok={} | offline={}ms tok={:?}",
            s.arm,
            s.overall_passed,
            s.answer_correct,
            s.source_evidence,
            s.routine_zero_search,
            s.privacy_clean,
            s.online_p50_ms,
            s.online_p95_ms,
            s.online_total_tokens,
            s.offline_total_ms,
            s.offline_total_tokens,
        );
    }

    let report = PairedEvalReportV2 {
        suite_revision: HOLDOUT_SUITE_REVISION,
        scorer_revision: SCORER_REVISION,
        suite_fingerprint: fingerprint,
        model_file: MODEL_FILE_NAME,
        model_sha256: MODEL_SHA256,
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        summaries,
        runs: all_runs,
    };
    if let Ok(path) = std::env::var("DECISION_ABLATIONS_REPORT_PATH") {
        let out_path = PathBuf::from(path);
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(
            &out_path,
            serde_json::to_string_pretty(&report).expect("serialize report"),
        )
        .expect("write report");
        eprintln!("Wrote ablation report to {}", out_path.display());
    }
}

/// Fast regression verification of `optimized_framework` on `F01`–`F12` (verifies `12/12` holds
/// after keeping only optimizations that pass).
#[cfg(target_os = "macos")]
#[test]
#[ignore = "opt-in local-model verification of optimized_framework on F01-F12"]
fn evaluate_decision_optimized_f01_f12() {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the local Qwen3.5-4B GGUF");
    assert!(
        verify_installed_model(&model_path),
        "model artifact verification failed"
    );
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    let cases = holdout_cases_v2();
    let fingerprint = suite_fingerprint(HOLDOUT_SUITE_REVISION, &cases);
    let mut runs = Vec::new();
    for case in &cases {
        let (_dir, mut store) = setup_case_store(case);
        let run = run_memlayers_case_with_config(
            case,
            &mut store,
            &session,
            DecisionArm::OptimizedFramework,
            FrameworkConfig::opt3_optimized(),
        );
        eprintln!(
            "[optimized_framework] {} pass={} ans={} ev={:?} zsrch={:?} priv={} calls={} on={}ms({}) off={}ms({:?})",
            run.case_id,
            run.grade.passed,
            run.grade.answer_ok,
            run.grade.evidence_ok,
            run.grade.routine_search_ok,
            run.grade.privacy_ok,
            run.search_calls,
            run.online_latency_ms,
            run.online_total_tokens,
            run.offline_latency_ms,
            run.offline_total_tokens,
        );
        runs.push(run);
    }
    let s = summarize_arm_v2("optimized_framework", &runs);
    eprintln!(
        "\n=== Optimized Framework Regression ({HOLDOUT_SUITE_REVISION} / {fingerprint}) ==="
    );
    eprintln!(
        "{:<24} overall={} ans={} ev={} 0-srch={} priv={} | online p50={}ms p95={}ms tok={} | offline={}ms tok={:?}",
        s.arm,
        s.overall_passed,
        s.answer_correct,
        s.source_evidence,
        s.routine_zero_search,
        s.privacy_clean,
        s.online_p50_ms,
        s.online_p95_ms,
        s.online_total_tokens,
        s.offline_total_ms,
        s.offline_total_tokens,
    );
    let report = PairedEvalReportV2 {
        suite_revision: HOLDOUT_SUITE_REVISION,
        scorer_revision: SCORER_REVISION,
        suite_fingerprint: fingerprint,
        model_file: MODEL_FILE_NAME,
        model_sha256: MODEL_SHA256,
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        summaries: vec![s],
        runs,
    };
    if let Ok(path) = std::env::var("DECISION_OPTIMIZED_F01_F12_PATH") {
        let out_path = PathBuf::from(path);
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(
            &out_path,
            serde_json::to_string_pretty(&report).expect("serialize report"),
        )
        .expect("write report");
        eprintln!("Wrote optimized F01-F12 report to {}", out_path.display());
    }
}

/// Fresh longer-history 3-way comparison (`decision_long_history_v1`, `L01`–`L12`):
/// compares `rolling_summary` vs. `pinned_framework` vs. `optimized_framework` with matched
/// eligible events, update schedules, authoritative policies, model settings, and answer rubric.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "opt-in local-model 3-way fresh longer-history comparison (L01-L12)"]
fn evaluate_decision_long_history_v1_three_way() {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the local Qwen3.5-4B GGUF");
    assert!(
        verify_installed_model(&model_path),
        "model artifact verification failed"
    );
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    let cases = long_history_cases_v1();
    let fingerprint = suite_fingerprint(LONG_HISTORY_SUITE_REVISION, &cases);
    let mut summary_runs = Vec::new();
    let mut pinned_runs = Vec::new();
    let mut opt_runs = Vec::new();

    for case in &cases {
        let (_dir_s, mut store_s) = setup_case_store(case);
        let s_run = run_rolling_summary_case(case, &mut store_s, &session);
        eprintln!(
            "[rolling_summary]     {} ({:?}) pass={} ans={} zsrch={:?} on={}ms({}) off={}ms({:?}) | {}",
            s_run.case_id,
            s_run.slice,
            s_run.grade.passed,
            s_run.grade.answer_ok,
            s_run.grade.routine_search_ok,
            s_run.online_latency_ms,
            s_run.online_total_tokens,
            s_run.offline_latency_ms,
            s_run.offline_total_tokens,
            s_run.grade.detail,
        );
        summary_runs.push(s_run);

        let (_dir_p, mut store_p) = setup_case_store(case);
        let p_run = run_memlayers_case_with_config(
            case,
            &mut store_p,
            &session,
            DecisionArm::MemlayersFramework,
            FrameworkConfig::pinned(),
        );
        eprintln!(
            "[pinned_framework]    {} ({:?}) pass={} ans={} ev={:?} zsrch={:?} calls={} on={}ms({}) off={}ms({:?}) | {}",
            p_run.case_id,
            p_run.slice,
            p_run.grade.passed,
            p_run.grade.answer_ok,
            p_run.grade.evidence_ok,
            p_run.grade.routine_search_ok,
            p_run.search_calls,
            p_run.online_latency_ms,
            p_run.online_total_tokens,
            p_run.offline_latency_ms,
            p_run.offline_total_tokens,
            p_run.grade.detail,
        );
        pinned_runs.push(p_run);

        let (_dir_o, mut store_o) = setup_case_store(case);
        let o_run = run_memlayers_case_with_config(
            case,
            &mut store_o,
            &session,
            DecisionArm::OptimizedFramework,
            FrameworkConfig::opt3_optimized(),
        );
        eprintln!(
            "[optimized_framework] {} ({:?}) pass={} ans={} ev={:?} zsrch={:?} calls={} on={}ms({}) off={}ms({:?}) | {}",
            o_run.case_id,
            o_run.slice,
            o_run.grade.passed,
            o_run.grade.answer_ok,
            o_run.grade.evidence_ok,
            o_run.grade.routine_search_ok,
            o_run.search_calls,
            o_run.online_latency_ms,
            o_run.online_total_tokens,
            o_run.offline_latency_ms,
            o_run.offline_total_tokens,
            o_run.grade.detail,
        );
        opt_runs.push(o_run);
    }

    let s_sum = summarize_arm_v2("rolling_summary", &summary_runs);
    let p_sum = summarize_arm_v2("pinned_framework", &pinned_runs);
    let o_sum = summarize_arm_v2("optimized_framework", &opt_runs);

    eprintln!(
        "\n=== Longer-History 3-Way Paired Eval ({LONG_HISTORY_SUITE_REVISION} / {fingerprint}) ==="
    );
    for s in [&s_sum, &p_sum, &o_sum] {
        eprintln!(
            "{:<20} overall={} ans={} ev={} 0-srch={} priv={} | recall={} abstain={} current={} routine={} | online p50={}ms p95={}ms tok={} | offline={}ms calls={} tok={:?}",
            s.arm,
            s.overall_passed,
            s.answer_correct,
            s.source_evidence,
            s.routine_zero_search,
            s.privacy_clean,
            s.recall,
            s.abstention,
            s.current_state,
            s.routine,
            s.online_p50_ms,
            s.online_p95_ms,
            s.online_total_tokens,
            s.offline_total_ms,
            s.offline_total_calls,
            s.offline_total_tokens,
        );
    }

    let mut all_runs = summary_runs;
    all_runs.extend(pinned_runs);
    all_runs.extend(opt_runs);
    let report = PairedEvalReportV2 {
        suite_revision: LONG_HISTORY_SUITE_REVISION,
        scorer_revision: SCORER_REVISION,
        suite_fingerprint: fingerprint,
        model_file: MODEL_FILE_NAME,
        model_sha256: MODEL_SHA256,
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        summaries: vec![s_sum, p_sum, o_sum],
        runs: all_runs,
    };
    if let Ok(path) = std::env::var("DECISION_LONG_HISTORY_REPORT_PATH") {
        let out_path = PathBuf::from(path);
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(
            &out_path,
            serde_json::to_string_pretty(&report).expect("serialize report"),
        )
        .expect("write report");
        eprintln!("Wrote long-history 3-way report to {}", out_path.display());
    }
}
