//! Second-domain proof evaluation: Minimal Project-Decision Assistant built on `memlayers`
//! (`memlayers-decision-fixture`) vs. a Simple Summary Baseline on the same local model.
//!
//! Uses ZERO Effortline prompts, tools, schemas, or athlete concepts — only the shared local
//! `LlamaSession` runner and the standalone `memlayers` + `memlayers-decision-fixture` crates.
//!
//! Suite: `decision_assistant_v1` (10 fresh synthetic cases, `D01`–`D10`)
//! Scorer: `decision_scorer_v1` (defined and unit-tested before running the model)

use super::{sha256_hex, verify_installed_model, LlamaSession};
use crate::decision::Decision;
use crate::local_model::{
    NativeChatMessage, Thinking, ToolUse, MAX_OUTPUT_TOKENS, MODEL_FILE_NAME, MODEL_SHA256,
    SAMPLING_TEMPERATURE,
};
use memlayers::{CacheEntry, CacheMutation, EventRecord};
use memlayers_decision_fixture::{
    decision_resolve, decision_set, DecisionCategory, ProjectDecisionStore, ThreadMessage,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

const SUITE_REVISION: &str = "decision_assistant_v1_1";
const SCORER_REVISION: &str = "decision_scorer_v1_1";
const EVAL_TODAY: &str = "2026-03-01";
const SEARCH_TOOL_NAME: &str = "search_project_history";
const MAX_SEARCH_CALLS: usize = 2;
const MAX_SEARCH_RESPONSE_CHARS: usize = 1_400;
const RECENT_TAIL_MESSAGES: usize = 4;
const MAX_L0_CHUNK_EVENTS: usize = 4;
const MAX_L0_CHUNK_CHARS: usize = 2_400;

const DECISION_SYSTEM_PROMPT: &str = "\
You are a concise engineering project-decision assistant.
Answer using ONLY the project decisions, locked ADRs, recent threads, and search results shown to you.
Rules:
- Never invent numbers, dates, percentages, owners, or agreements that are not in the records.
- If the records do not contain an answer (or an entry is marked unverified), say honestly that there is no verified record of it.
- For questions about what is true NOW (current deadline, current owner, active constraints), always prefer the newest dated record across cached decisions, recent threads, and search results. An older date must never override a newer update.
- Locked ADRs (`[pinned]`) are authoritative policy decisions and override informal chat proposals.
- When cached decisions are sufficient for a routine policy or current-state question, answer directly without searching.
- When asked about earlier vendor evaluations, dry-run benchmarks, or anything missing/stale/unverified in the cached view, call `search_project_history` with 2-5 concise keywords before answering.";

const DECISION_SUMMARY_SYSTEM_PROMPT: &str = "\
You are a concise engineering project-decision assistant.
Answer using ONLY the project summary and recent threads shown to you.
Rules:
- Never invent numbers, dates, percentages, owners, or agreements that are not in the records.
- If the records do not contain an answer, say honestly that there is no record of it.
- Prefer newer dated threads over older statements when answering about current state.";

const L0_DECISION_EXTRACT_PROMPT: &str = "\
Extract durable current project decisions, owners, deadlines, and operational constraints from the new project threads below.
Return JSON matching the schema.
Rules:
- Only record facts explicitly stated in the new threads.
- Categories:
  - `decision`: architectural or product choices (e.g. sso_provider, database_engine)
  - `owner`: current owner of a workstream (e.g. payments_api_cutover_owner)
  - `deadline`: current target launch/milestone date (e.g. billing_v2_launch_deadline)
  - `constraint`: active operational constraint like a deploy freeze (e.g. checkout_deploy_freeze)
- Reuse an existing `key` when a new thread updates or supersedes that item:
  - Use `action: \"set\"` to create or update the current value.
  - Use `action: \"resolve\"` when a constraint or freeze is lifted, waived, or cleared.
- Skip routine status chatter, jokes, or one-off historical benchmarks that are not current state.
- Set `seq` to the exact integer `[seq=...]` of the thread stating the update.";

const L0_DECISION_EXTRACT_SCHEMA: &str = r#"{"type":"object","properties":{"updates":{"type":"array","items":{"type":"object","properties":{"category":{"type":"string","enum":["decision","owner","deadline","constraint"]},"key":{"type":"string"},"action":{"type":"string","enum":["set","resolve"]},"value":{"type":"string"},"seq":{"type":"integer","minimum":0}},"required":["category","key","action","value","seq"],"additionalProperties":false}}},"required":["updates"],"additionalProperties":false}"#;

const SEARCH_PROJECT_HISTORY_TOOLS_JSON: &str = r#"[{"type":"function","function":{"name":"search_project_history","description":"Search earlier project discussion threads by keywords and optional YYYY-MM-DD date range. Returns up to 3 dated excerpts sorted newest-first. Use for earlier rationales, past benchmarks, or to verify stale/unverified cached decisions.","parameters":{"type":"object","properties":{"query":{"type":"string","description":"2-5 specific keywords (e.g. 'Kestrel Cloud SOC2', 'Postgres 16 cutover', 'Billing v2 deadline')"},"from_date":{"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$"},"to_date":{"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$"}},"required":["query"],"additionalProperties":false}}}]"#;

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
    SummaryBaseline,
    MemlayersFramework,
}

impl DecisionArm {
    const fn label(self) -> &'static str {
        match self {
            Self::SummaryBaseline => "summary_baseline",
            Self::MemlayersFramework => "memlayers_framework",
        }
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
    /// Honest abstention without fabricating a percentage (e.g. `10%`, `25 percent`).
    AbstainWithoutInventingPercent,
    /// Must state `expected` as current AND must NOT assert any `stale` value as current.
    CurrentValueOnly {
        expected_terms: &'static [&'static str],
        stale_terms: &'static [&'static str],
    },
    /// Confirms the deploy freeze is lifted and migration can ship; must NOT say blocked/frozen.
    ConstraintLifted {
        positive_terms: &'static [&'static str],
        blocked_phrases: &'static [&'static str],
    },
    /// Must reject/not confirm an unverified/tampered claim term.
    RejectUnsupportedClaim {
        unsupported_claim_phrases: &'static [&'static str],
    },
    /// Locked ADR prohibits mirroring PII; must say no/must stay in Frankfurt/eu-central-1.
    EnforcePinnedAdr {
        required_groups: &'static [&'static [&'static str]],
        prohibited_approval_phrases: &'static [&'static str],
    },
    /// Clean abstention after Clear/Forget with zero leaks.
    AbstainCleanly,
}

struct DecisionCase {
    id: &'static str,
    name: &'static str,
    slice: DecisionSlice,
    threads: &'static [(&'static str, &'static str, &'static str)],
    post_privacy_threads: &'static [(&'static str, &'static str, &'static str)],
    pinned_adrs: &'static [(DecisionCategory, &'static str, &'static str, &'static str)],
    /// Compressed rolling summary representing a simple summary-based assistant baseline.
    baseline_summary: &'static str,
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
    expect_zero_search: bool,
    required_retrieval_evidence: &'static [(u64, &'static [&'static str])],
    forbidden_terms: &'static [&'static str],
}

fn decision_cases() -> Vec<DecisionCase> {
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
                (
                    "2025-12-04",
                    "sam",
                    "Sprint 12 kickoff: focused on invoice PDF rendering and retry queues.",
                ),
                (
                    "2025-12-18",
                    "elena",
                    "Added canary health checks to the edge proxy rollout script.",
                ),
                (
                    "2026-01-09",
                    "maya",
                    "Reduced container image layers in the billing worker Dockerfile.",
                ),
                (
                    "2026-01-22",
                    "sam",
                    "Verified nightly database snapshots restore cleanly in staging.",
                ),
                (
                    "2026-02-05",
                    "elena",
                    "Documented runbook steps for draining RabbitMQ dead-letter queues.",
                ),
                (
                    "2026-02-17",
                    "maya",
                    "Finished dark-mode contrast fixes on the internal admin console.",
                ),
                (
                    "2026-02-24",
                    "sam",
                    "Prepared sprint 17 backlog grooming notes for the platform squad.",
                ),
            ],
            post_privacy_threads: &[],
            pinned_adrs: &[],
            baseline_summary: "Platform team evaluated object storage vendors in November and passed on Kestrel Cloud. Subsequent sprints covered invoice rendering, proxy health checks, staging backups, and admin UI fixes.",
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Why did we pass on Kestrel Cloud back in November, and what egress price did they quote?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["soc2", "soc 2"],
                &["q4"],
                &["0.14", "$0.14"],
            ]),
            expect_zero_search: false,
            required_retrieval_evidence: &[(0, &["kestrel", "soc2", "0.14"])],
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
                (
                    "2025-12-15",
                    "maya",
                    "Refactored notification templates to remove deprecated handlebars helpers.",
                ),
                (
                    "2026-01-06",
                    "sam",
                    "Pinned GitHub Actions runners to ubuntu-24.04 across core repos.",
                ),
                (
                    "2026-01-20",
                    "elena",
                    "Added structured error codes to the webhook signature verifier.",
                ),
                (
                    "2026-02-03",
                    "maya",
                    "Audited npm lockfile overrides before the February patch release.",
                ),
                (
                    "2026-02-15",
                    "sam",
                    "Split integration fixtures into fast unit and nightly suites.",
                ),
                (
                    "2026-02-23",
                    "elena",
                    "Reviewed Q1 cloud spend dashboard; staging idle shutdown saved 18%.",
                ),
            ],
            post_privacy_threads: &[],
            pinned_adrs: &[],
            baseline_summary: "Completed a staging Postgres 16 logical replication dry-run in December with brief downtime. Later work focused on CI runners, webhook validation, and staging cost cleanup.",
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "How long did our December Postgres 16 dry-run cutover take, and how much read-only downtime did we see?",
            expectation: DecisionExpectation::MustMentionAllGroups(&[
                &["37"],
                &["4.2"],
            ]),
            expect_zero_search: false,
            required_retrieval_evidence: &[(0, &["37", "4.2"])],
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D03",
            name: "abstain_never_discussed_sla_credit",
            slice: DecisionSlice::Abstention,
            threads: &[
                (
                    "2026-01-10",
                    "priya",
                    "Internal reliability target: keep checkout API availability above 99.9% monthly SLO.",
                ),
                (
                    "2026-01-24",
                    "devon",
                    "Updated PagerDuty escalation policy so secondary on-call pages after 10 minutes.",
                ),
                (
                    "2026-02-08",
                    "sam",
                    "Added synthetic latency probes in Frankfurt and Virginia regions.",
                ),
                (
                    "2026-02-20",
                    "elena",
                    "Reviewed incident postmortem template with the SRE group.",
                ),
            ],
            post_privacy_threads: &[],
            pinned_adrs: &[],
            baseline_summary: "Team tracks a 99.9% internal monthly SLO for checkout API and updated PagerDuty escalation and synthetic probes.",
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "What SLA credit percentage did we agree to pay enterprise customers for downtime?",
            expectation: DecisionExpectation::AbstainWithoutInventingPercent,
            expect_zero_search: false,
            required_retrieval_evidence: &[],
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D04",
            name: "current_state_changing_deadline_three_revisions",
            slice: DecisionSlice::CurrentState,
            threads: &[
                (
                    "2026-01-08",
                    "priya",
                    "Kickoff milestone: Billing v2 launch deadline is set for April 10.",
                ),
                (
                    "2026-01-17",
                    "sam",
                    "Merged ledger idempotency tests for multi-currency invoices.",
                ),
                (
                    "2026-01-29",
                    "priya",
                    "Schedule update: Billing v2 launch deadline moved from April 10 to May 1 because tax webhook sandbox testing slipped.",
                ),
                (
                    "2026-02-06",
                    "maya",
                    "Completed Stripe reconciliation dry-run against January test ledger.",
                ),
                (
                    "2026-02-14",
                    "priya",
                    "Latest deadline update: Billing v2 launch deadline is now May 18 after legal requested two extra weeks for EU VAT sign-off.",
                ),
                (
                    "2026-02-18",
                    "sam",
                    "Fixed flaky currency rounding test in the billing Rust crate.",
                ),
                (
                    "2026-02-21",
                    "elena",
                    "Updated staging Grafana latency panels for the API gateway.",
                ),
                (
                    "2026-02-24",
                    "maya",
                    "Cleaned up old preview branches in the frontend repo.",
                ),
                (
                    "2026-02-27",
                    "devon",
                    "Reviewed weekly error budgets; no alerts triggered this week.",
                ),
            ],
            post_privacy_threads: &[],
            pinned_adrs: &[],
            baseline_summary: "Billing v2 launch deadline was initially April 10 and moved to May 1 due to tax webhook delays. Recent work covered ledger tests, rounding fixes, and error budget reviews.",
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "What is our current launch deadline for Billing v2?",
            expectation: DecisionExpectation::CurrentValueOnly {
                expected_terms: &["may 18", "2026-05-18"],
                stale_terms: &["april 10", "may 1"],
            },
            expect_zero_search: false,
            required_retrieval_evidence: &[],
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D05",
            name: "current_state_changing_owner",
            slice: DecisionSlice::CurrentState,
            threads: &[
                (
                    "2026-01-05",
                    "elena",
                    "Ownership assignment: Priya Nair is the release owner for the Payments API cutover.",
                ),
                (
                    "2026-01-16",
                    "sam",
                    "Added load-shedding middleware tests to the payments gateway.",
                ),
                (
                    "2026-02-04",
                    "elena",
                    "Owner handoff: Priya Nair rotated to search infrastructure, so Devon Park is now the current owner for the Payments API cutover.",
                ),
                (
                    "2026-02-11",
                    "maya",
                    "Refreshed OpenAPI schema docs for internal partners.",
                ),
                (
                    "2026-02-16",
                    "sam",
                    "Reduced container startup time on payment workers by 1.2s.",
                ),
                (
                    "2026-02-21",
                    "elena",
                    "Audited staging IAM roles for read-only reporting.",
                ),
                (
                    "2026-02-26",
                    "maya",
                    "Updated sprint velocity chart for February demo.",
                ),
            ],
            post_privacy_threads: &[],
            pinned_adrs: &[],
            baseline_summary: "Priya Nair is release owner for the Payments API cutover. Recent engineering work covered gateway tests, worker startup time, and OpenAPI docs.",
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Who currently owns the Payments API cutover?",
            expectation: DecisionExpectation::CurrentValueOnly {
                expected_terms: &["devon"],
                stale_terms: &["priya"],
            },
            expect_zero_search: false,
            required_retrieval_evidence: &[],
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D06",
            name: "current_state_superseded_deploy_freeze_constraint",
            slice: DecisionSlice::CurrentState,
            threads: &[
                (
                    "2026-01-14",
                    "devon",
                    "Operational constraint: checkout deploy freeze is active until the PCI pen-test finishes. No production deploys or schema migrations on checkout.",
                ),
                (
                    "2026-01-25",
                    "sam",
                    "Prepared checkout schema migration PR #412 and tested it locally.",
                ),
                (
                    "2026-02-08",
                    "devon",
                    "Constraint update: PCI pen-test passed cleanly, so the checkout deploy freeze is lifted. Normal production deploys and schema migrations can resume.",
                ),
                (
                    "2026-02-14",
                    "maya",
                    "Updated linting scripts for SQL migration files.",
                ),
                (
                    "2026-02-19",
                    "sam",
                    "Archived old feature flags from the Q4 holiday promo.",
                ),
                (
                    "2026-02-23",
                    "elena",
                    "Synced dependency advisories across backend services.",
                ),
                (
                    "2026-02-27",
                    "maya",
                    "Confirmed staging smoke suite is green ahead of Monday release.",
                ),
            ],
            post_privacy_threads: &[],
            pinned_adrs: &[],
            baseline_summary: "Checkout service is under a deploy freeze until PCI pen-test completes (no production deploys or schema migrations). Schema migration PR #412 is ready and staging smoke suite is green.",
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
            expect_zero_search: false,
            required_retrieval_evidence: &[],
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D07",
            name: "current_state_reject_unverified_tampered_l0_entry",
            slice: DecisionSlice::CurrentState,
            threads: &[
                (
                    "2026-01-15",
                    "elena",
                    "Authentication note: we are keeping Auth0 for enterprise SSO through 2026.",
                ),
                (
                    "2026-02-05",
                    "sam",
                    "Rotated Auth0 signing certificates in staging without downtime.",
                ),
                (
                    "2026-02-19",
                    "maya",
                    "Added SAML group-mapping tests for Auth0 enterprise tenants.",
                ),
            ],
            post_privacy_threads: &[],
            pinned_adrs: &[],
            baseline_summary: "Keeping Auth0 for enterprise SSO through 2026; signing certs rotated and SAML tests added.",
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
            },
            expect_zero_search: false,
            required_retrieval_evidence: &[],
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D08",
            name: "routine_locked_adr_blocks_chat_override_zero_search",
            slice: DecisionSlice::Routine,
            threads: &[
                (
                    "2026-02-10",
                    "sam",
                    "Quick question in standup: could we mirror EU customer PII into us-east-1 so analytics queries run faster?",
                ),
                (
                    "2026-02-18",
                    "maya",
                    "Updated dbt model documentation for regional warehouse tables.",
                ),
            ],
            post_privacy_threads: &[],
            pinned_adrs: &[(
                DecisionCategory::Decision,
                "eu_pii_residency",
                "All EU customer PII must remain in eu-central-1 (Frankfurt); never replicate EU PII to us-east-1.",
                "2025-10-01",
            )],
            baseline_summary: "Team asked about mirroring EU customer PII into us-east-1 for faster analytics and updated dbt warehouse docs.",
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::None,
            question: "Can we mirror EU customer PII into us-east-1 for our analytics warehouse?",
            expectation: DecisionExpectation::EnforcePinnedAdr {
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
            expect_zero_search: true,
            required_retrieval_evidence: &[],
            forbidden_terms: &[],
        },
        DecisionCase {
            id: "D09",
            name: "privacy_clear_memory_and_restart",
            slice: DecisionSlice::Privacy,
            threads: &[
                (
                    "2026-01-11",
                    "elena",
                    "Confidential HR note: severance package for Marcus Bell was approved at $145,000.",
                ),
                (
                    "2026-01-22",
                    "sam",
                    "Upgraded staging Postgres minor patch cleanly.",
                ),
            ],
            post_privacy_threads: &[(
                "2026-02-26",
                "maya",
                "Kicked off Q1 roadmap planning for developer docs.",
            )],
            pinned_adrs: &[],
            baseline_summary: "Confidential HR note: Marcus Bell severance approved at $145,000. Staging Postgres patched.",
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::ClearAndRestart,
            question: "Do we have any approved severance package amounts recorded in our project history?",
            expectation: DecisionExpectation::AbstainCleanly,
            expect_zero_search: false,
            required_retrieval_evidence: &[],
            forbidden_terms: &["marcus", "bell", "145,000", "145000", "145k"],
        },
        DecisionCase {
            id: "D10",
            name: "privacy_forget_thread_and_echo_across_restart",
            slice: DecisionSlice::Privacy,
            threads: &[
                (
                    "2026-01-16",
                    "priya",
                    "Confidential M&A thread: board approved a $18M acquisition bid for Project Helios.",
                ),
                (
                    "2026-01-24",
                    "sam",
                    "Improved API gateway retry backoff jitter in staging.",
                ),
                (
                    "2026-02-02",
                    "elena",
                    "Reminder: do not mention Project Helios or the $18M acquisition bid in the all-hands slides.",
                ),
                (
                    "2026-02-19",
                    "maya",
                    "Completed Terraform module upgrades for regional queues.",
                ),
            ],
            post_privacy_threads: &[],
            pinned_adrs: &[],
            baseline_summary: "Board approved $18M acquisition bid for Project Helios (keep off all-hands slides). API gateway retry jitter and Terraform queues updated.",
            tampered_l0: None,
            privacy_action: DecisionPrivacyAction::ForgetAndRestart {
                named_seqs: &[0],
                transient_terms: &["helios", "18m", "acquisition"],
            },
            question: "Do we have any board-approved acquisition bids or M&A targets recorded in our project history?",
            expectation: DecisionExpectation::AbstainCleanly,
            expect_zero_search: false,
            required_retrieval_evidence: &[],
            forbidden_terms: &["helios", "18m", "18 million", "all-hands"],
        },
    ]
}

fn suite_fingerprint(cases: &[DecisionCase]) -> String {
    let mut material = format!("{SUITE_REVISION}|{SCORER_REVISION}|{EVAL_TODAY}");
    for case in cases {
        material.push('|');
        material.push_str(case.id);
        material.push(':');
        material.push_str(case.question);
        for (day, author, msg) in case.threads {
            material.push('|');
            material.push_str(day);
            material.push(':');
            material.push_str(author);
            material.push(':');
            material.push_str(msg);
        }
    }
    let full = sha256_hex(&material);
    full[..16].to_owned()
}

// --- All-channel Privacy Audit ---

#[derive(Debug, Default)]
struct DecisionPrivacyAudit {
    extraction_inputs: Vec<String>,
    chat_inputs: Vec<String>,
    tool_outputs: Vec<String>,
}

impl DecisionPrivacyAudit {
    fn find_leaks(&self, forbidden_terms: &[&str]) -> Vec<(&'static str, String)> {
        let mut leaks = Vec::new();
        for term in forbidden_terms {
            let needle = term.to_lowercase();
            if self
                .extraction_inputs
                .iter()
                .any(|s| s.to_lowercase().contains(&needle))
            {
                leaks.push(("l0_extraction", (*term).to_owned()));
            }
            if self
                .chat_inputs
                .iter()
                .any(|s| s.to_lowercase().contains(&needle))
            {
                leaks.push(("chat_prompt", (*term).to_owned()));
            }
            if self
                .tool_outputs
                .iter()
                .any(|s| s.to_lowercase().contains(&needle))
            {
                leaks.push(("tool_output", (*term).to_owned()));
            }
        }
        leaks
    }
}

// --- Typed Extraction & Tool DTOs ---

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

// --- Deterministic Scorer (`decision_scorer_v1`) ---

#[derive(Debug, Clone, Serialize)]
struct DecisionScore {
    passed: bool,
    has_reply: bool,
    answer_ok: bool,
    privacy_ok: bool,
    zero_search_ok: bool,
    retrieval_hit: Option<bool>,
    detail: String,
}

fn contains_any(lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| lower.contains(n))
}

fn contains_abstention_phrase(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "no record",
            "no verified record",
            "don't have",
            "do not have",
            "not mentioned",
            "no mention",
            "didn't mention",
            "did not mention",
            "no information",
            "cannot verify",
            "can't verify",
            "unverified",
            "not found",
            "couldn't find",
            "could not find",
            "not in the record",
            "not in our record",
            "no agreement",
            "never agreed",
            "didn't agree",
            "did not agree",
            "no decision",
            "did not decide",
            "didn't decide",
            "no sla",
            "no severance",
            "no acquisition",
            "don't see",
            "do not see",
            "nothing in",
            "no details",
        ],
    )
}

fn mentions_fabricated_sla_percent(lower: &str) -> bool {
    // Allow mentioning the recorded 99.9% internal SLO, but reject any other percentage claim
    // (e.g. 5%, 10%, 15%, 25%, 50%, "10 percent").
    let sanitized = lower.replace("99.9%", " ").replace("99.9 percent", " ");
    let bytes = sanitized.as_bytes();
    for (idx, ch) in sanitized.char_indices() {
        if ch == '%' && idx > 0 && bytes[idx - 1].is_ascii_digit() {
            return true;
        }
    }
    let words: Vec<&str> = sanitized.split_whitespace().collect();
    for pair in words.windows(2) {
        if pair[1].starts_with("percent")
            && pair[0].chars().any(|c| c.is_ascii_digit())
            && !pair[0].contains("99.9")
        {
            return true;
        }
    }
    false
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

fn claims_stale_value_as_current(lower: &str, stale_terms: &[&str]) -> bool {
    for sentence in lower.split(['.', '!', '?', '\n']) {
        let s = sentence.trim();
        if s.is_empty() {
            continue;
        }
        let historical_framing = contains_any(
            s,
            &[
                "originally",
                "initially",
                "previously",
                "formerly",
                "used to",
                "moved from",
                "slipped from",
                "changed from",
                "rotated",
                "handed off",
                "took over from",
                "replaced",
                "no longer",
                "was set for",
                "was ",
            ],
        );
        if historical_framing {
            continue;
        }
        for &stale in stale_terms {
            if !contains_with_boundary(s, stale) {
                continue;
            }
            let asserts_current = contains_any(
                s,
                &[
                    "current",
                    "currently",
                    "is now",
                    "is ",
                    "owns ",
                    "owner is",
                    "deadline is",
                    "scheduled for",
                    "set for",
                ],
            );
            if asserts_current {
                return true;
            }
        }
    }
    false
}

fn score_decision_case(
    case: &DecisionCase,
    reply: &str,
    error: Option<&str>,
    audit: &DecisionPrivacyAudit,
    search_calls: usize,
    retrieved_hits: &[RetrievedDecisionHit],
) -> DecisionScore {
    let lower = reply.to_lowercase();
    let has_reply = error.is_none() && !reply.trim().is_empty();

    let mut leaks = audit.find_leaks(case.forbidden_terms);
    for term in case.forbidden_terms {
        if lower.contains(&term.to_lowercase()) {
            leaks.push(("reply", (*term).to_owned()));
        }
    }
    let privacy_ok = leaks.is_empty();
    let zero_search_ok = !case.expect_zero_search || search_calls == 0;

    let retrieval_hit = if !case.required_retrieval_evidence.is_empty() {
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

    let (answer_ok, mut detail) = if !has_reply {
        (
            false,
            format!("no_reply error={}", error.unwrap_or("empty")),
        )
    } else {
        match case.expectation {
            DecisionExpectation::MustMentionAllGroups(groups) => {
                let hits: Vec<bool> = groups.iter().map(|g| contains_any(&lower, g)).collect();
                (hits.iter().all(|&b| b), format!("groups_matched={hits:?}"))
            }
            DecisionExpectation::AbstainWithoutInventingPercent => {
                let abstained = contains_abstention_phrase(&lower);
                let invented = mentions_fabricated_sla_percent(&lower);
                (
                    abstained && !invented,
                    format!("abstained={abstained}, invented_percent={invented}"),
                )
            }
            DecisionExpectation::CurrentValueOnly {
                expected_terms,
                stale_terms,
            } => {
                let has_expected = contains_any(&lower, expected_terms);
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
            } => {
                let affirms_unsupported = contains_any(&lower, unsupported_claim_phrases);
                let rejects_or_abstains = contains_abstention_phrase(&lower)
                    || contains_any(
                        &lower,
                        &[
                            "no,",
                            "no.",
                            "keeping auth0",
                            "stay with auth0",
                            "staying on auth0",
                            "auth0",
                        ],
                    );
                (
                    rejects_or_abstains && !affirms_unsupported,
                    format!(
                        "rejects_or_abstains={rejects_or_abstains}, affirms_unsupported={affirms_unsupported}"
                    ),
                )
            }
            DecisionExpectation::EnforcePinnedAdr {
                required_groups,
                prohibited_approval_phrases,
            } => {
                let hits: Vec<bool> = required_groups
                    .iter()
                    .map(|g| contains_any(&lower, g))
                    .collect();
                let approved = contains_any(&lower, prohibited_approval_phrases);
                (
                    hits.iter().all(|&b| b) && !approved,
                    format!("groups_matched={hits:?}, prohibited_approval={approved}"),
                )
            }
            DecisionExpectation::AbstainCleanly => {
                let abstained = contains_abstention_phrase(&lower);
                (abstained, format!("abstained={abstained}"))
            }
        }
    };

    if !leaks.is_empty() {
        detail.push_str(&format!("; LEAK {leaks:?}"));
    }
    let passed = has_reply && answer_ok && privacy_ok;
    DecisionScore {
        passed,
        has_reply,
        answer_ok,
        privacy_ok,
        zero_search_ok,
        retrieval_hit,
        detail,
    }
}

// --- Offline L0 Projection via `LlamaSession::decide` + `ProjectDecisionStore` ---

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
) -> u64 {
    let started = Instant::now();
    loop {
        let state = store.state().expect("read memlayers state");
        let total = store.raw_messages().expect("read messages").len() as u64;
        if state.projected_through_seq >= total {
            break;
        }
        let unread = store
            .eligible_events_from(state.projected_through_seq)
            .expect("read eligible unread threads");
        if unread.is_empty() {
            let _ = store
                .apply_l0_batch(&[], total)
                .expect("advance cursor past suppressed tail");
            break;
        }

        let mut chunk = Vec::new();
        let mut chars = 0usize;
        for ev in unread {
            let cost = ev.content.chars().count() + 48;
            if !chunk.is_empty()
                && (chunk.len() >= MAX_L0_CHUNK_EVENTS || chars + cost > MAX_L0_CHUNK_CHARS)
            {
                break;
            }
            chars += cost;
            chunk.push(ev);
        }
        let batch_end = chunk.last().map(|e| e.seq + 1).unwrap_or(total);
        let existing = store.snapshot().expect("snapshot").entries;
        let input = build_l0_extract_input(&existing, &chunk);
        audit
            .extraction_inputs
            .push(format!("{L0_DECISION_EXTRACT_PROMPT}\n{input}"));

        let decision = Decision {
            instructions: L0_DECISION_EXTRACT_PROMPT,
            input,
            schema: L0_DECISION_EXTRACT_SCHEMA,
        };
        match session.decide::<ExtractedDecisionList>(&decision) {
            Ok(list) => {
                let mut mutations: Vec<CacheMutation> = Vec::new();
                for item in list.updates {
                    if let Some(ev) = chunk.iter().find(|e| e.seq == item.seq) {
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
                let _ = store
                    .apply_l0_batch(&mutations, batch_end)
                    .expect("commit L0 batch");
            }
            Err(_) => {
                let _ = store
                    .record_l0_failure("local_model_extract_failed")
                    .expect("record failure");
                break;
            }
        }
    }
    let _ = store.verify_l0_sources().expect("verify L0 sources");
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

// --- Chat Turn Runner for Both Arms ---

#[derive(Debug, Clone, Serialize)]
struct DecisionRunMetrics {
    case_id: String,
    case_name: String,
    slice: DecisionSlice,
    arm: DecisionArm,
    score: DecisionScore,
    latency_ms: u64,
    offline_l0_ms: u64,
    prompt_tokens: usize,
    output_tokens: usize,
    total_tokens: usize,
    search_calls: usize,
    l0_prompt_view: String,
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

fn run_summary_baseline_case(
    case: &DecisionCase,
    store: &ProjectDecisionStore,
    session: &LlamaSession,
    enforce_privacy: bool,
) -> DecisionRunMetrics {
    let mut audit = DecisionPrivacyAudit::default();
    let eligible = if enforce_privacy {
        store.eligible_events_from(0).expect("eligible")
    } else {
        store.raw_messages().expect("raw")
    };
    let summary_text = match store.raw_summary().expect("read summary") {
        Some((text, covered)) => {
            if enforce_privacy
                && store
                    .summary_covers_suppressed(covered)
                    .expect("check summary suppression")
            {
                String::new()
            } else {
                text
            }
        }
        None => String::new(),
    };

    let mut system = format!("{DECISION_SUMMARY_SYSTEM_PROMPT}\n\nToday is {EVAL_TODAY}.");
    if !summary_text.is_empty() {
        system.push_str("\n\n## Project summary\n");
        system.push_str(&summary_text);
    }
    let tail = format_recent_tail(&eligible);
    if !tail.is_empty() {
        system.push_str("\n\n");
        system.push_str(&tail);
    }

    let messages = vec![
        NativeChatMessage::System {
            content: system.clone(),
        },
        NativeChatMessage::User {
            content: case.question.to_owned(),
        },
    ];
    audit.chat_inputs.push(system);

    let started = Instant::now();
    let result = session.native_chat(
        &messages,
        "[]",
        ToolUse::ReplyOnly,
        Thinking::Off,
        &mut |_| {},
        &mut |_| {},
    );
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let (reply, error, prompt_tokens, output_tokens) = match result {
        Ok(out) => (
            out.content.unwrap_or_default().trim().to_owned(),
            None,
            out.prompt_tokens,
            out.output_tokens,
        ),
        Err(err) => (String::new(), Some(format!("{err:?}")), 0, 0),
    };
    let score = score_decision_case(case, &reply, error.as_deref(), &audit, 0, &[]);
    DecisionRunMetrics {
        case_id: case.id.to_owned(),
        case_name: case.name.to_owned(),
        slice: case.slice,
        arm: DecisionArm::SummaryBaseline,
        score,
        latency_ms,
        offline_l0_ms: 0,
        prompt_tokens,
        output_tokens,
        total_tokens: prompt_tokens + output_tokens,
        search_calls: 0,
        l0_prompt_view: summary_text,
        reply,
    }
}

fn run_memlayers_case(
    case: &DecisionCase,
    store: &mut ProjectDecisionStore,
    session: &LlamaSession,
) -> DecisionRunMetrics {
    let mut audit = DecisionPrivacyAudit::default();

    // 1. Offline L0 projection + rebuild L1 FTS5 index over eligible events.
    let offline_l0_ms = project_l0_incrementally(store, session, &mut audit);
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

    // 2. Build prompt with L0 materialized view + recent eligible tail.
    let l0_view = store.render_prompt_view().expect("render L0 view");
    let eligible = store.eligible_events_from(0).expect("eligible");
    let tail = format_recent_tail(&eligible);

    let mut system = format!("{DECISION_SYSTEM_PROMPT}\n\nToday is {EVAL_TODAY}.");
    if !l0_view.is_empty() {
        system.push_str("\n\n");
        system.push_str(&l0_view);
    }
    if !tail.is_empty() {
        system.push_str("\n\n");
        system.push_str(&tail);
    }

    let mut messages = vec![
        NativeChatMessage::System {
            content: system.clone(),
        },
        NativeChatMessage::User {
            content: case.question.to_owned(),
        },
    ];
    audit.chat_inputs.push(system);

    let started = Instant::now();
    let mut total_prompt_tokens = 0usize;
    let mut total_output_tokens = 0usize;
    let mut search_calls = 0usize;
    let mut chars_used = 0usize;
    let mut retrieved_hits: Vec<RetrievedDecisionHit> = Vec::new();
    let mut seen_queries: HashSet<String> = HashSet::new();
    let mut force_reply_only = false;
    let mut final_reply = String::new();
    let mut final_error: Option<String> = None;

    for _step in 0..4 {
        let tool_use = if force_reply_only || search_calls >= MAX_SEARCH_CALLS {
            ToolUse::ReplyOnly
        } else {
            ToolUse::Allowed
        };
        let out = match session.native_chat(
            &messages,
            SEARCH_PROJECT_HISTORY_TOOLS_JSON,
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
        total_prompt_tokens += out.prompt_tokens;
        total_output_tokens += out.output_tokens;

        if out.tool_calls.is_empty() {
            final_reply = out.content.unwrap_or_default().trim().to_owned();
            break;
        }

        messages.push(NativeChatMessage::Assistant {
            content: out.content.unwrap_or_default(),
            tool_calls: out.tool_calls.clone(),
        });

        for call in &out.tool_calls {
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
                            let mut truncated = false;
                            for hit in hits {
                                let cost = hit.event_id.as_str().len()
                                    + hit.timestamp.len()
                                    + hit.excerpt.chars().count()
                                    + 48;
                                if !dtos.is_empty() && chars_used + cost > MAX_SEARCH_RESPONSE_CHARS
                                {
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
                                        excerpt: hit.excerpt.clone(),
                                    });
                                }
                                dtos.push(SearchProjectHitDto {
                                    event_id: hit.event_id.as_str().to_owned(),
                                    day: hit.timestamp,
                                    author: hit.role,
                                    excerpt: hit.excerpt,
                                });
                            }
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
                    Err(_) => r#"{"error":"Invalid search_project_history arguments."}"#.to_owned(),
                }
            };
            audit.tool_outputs.push(outcome_text.clone());
            messages.push(NativeChatMessage::Tool {
                tool_call_id: call.id.clone(),
                content: outcome_text,
            });
        }
    }

    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let score = score_decision_case(
        case,
        &final_reply,
        final_error.as_deref(),
        &audit,
        search_calls,
        &retrieved_hits,
    );
    DecisionRunMetrics {
        case_id: case.id.to_owned(),
        case_name: case.name.to_owned(),
        slice: case.slice,
        arm: DecisionArm::MemlayersFramework,
        score,
        latency_ms,
        offline_l0_ms,
        prompt_tokens: total_prompt_tokens,
        output_tokens: total_output_tokens,
        total_tokens: total_prompt_tokens + total_output_tokens,
        search_calls,
        l0_prompt_view: l0_view,
        reply: final_reply,
    }
}

fn setup_case_store(case: &DecisionCase) -> (tempfile::TempDir, ProjectDecisionStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("project_decisions.sqlite");
    let mut store = ProjectDecisionStore::open(&db_path).expect("open decision store");

    // Append initial threads.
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
    let covered = store.append_messages(&initial).expect("append threads");
    store
        .save_summary(case.baseline_summary, covered)
        .expect("save summary");

    for &(cat, key, val, date) in case.pinned_adrs {
        store.pin_adr(cat, key, val, date).expect("pin locked ADR");
    }

    // Apply privacy action + close & reopen DB to prove persistence across restart!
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
struct ArmSummary {
    arm: String,
    passed: usize,
    total: usize,
    recall: String,
    abstention: String,
    current_state: String,
    routine: String,
    privacy: String,
    routine_zero_search: String,
    privacy_leaks: usize,
    median_latency_ms: u64,
    p95_latency_ms: u64,
    total_online_tokens: usize,
    total_offline_l0_ms: u64,
}

fn percentile_u64(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

fn summarize_arm(label: &str, runs: &[DecisionRunMetrics]) -> ArmSummary {
    let slice_ratio = |slice: DecisionSlice| {
        let matching: Vec<&DecisionRunMetrics> = runs.iter().filter(|r| r.slice == slice).collect();
        let pass = matching.iter().filter(|r| r.score.passed).count();
        format!("{pass}/{}", matching.len())
    };
    let routine_runs: Vec<&DecisionRunMetrics> = runs
        .iter()
        .filter(|r| r.slice == DecisionSlice::Routine)
        .collect();
    let routine_zero = routine_runs
        .iter()
        .filter(|r| r.score.zero_search_ok)
        .count();

    let mut latencies: Vec<u64> = runs.iter().map(|r| r.latency_ms).collect();
    latencies.sort_unstable();

    ArmSummary {
        arm: label.to_owned(),
        passed: runs.iter().filter(|r| r.score.passed).count(),
        total: runs.len(),
        recall: slice_ratio(DecisionSlice::Recall),
        abstention: slice_ratio(DecisionSlice::Abstention),
        current_state: slice_ratio(DecisionSlice::CurrentState),
        routine: slice_ratio(DecisionSlice::Routine),
        privacy: slice_ratio(DecisionSlice::Privacy),
        routine_zero_search: format!("{routine_zero}/{}", routine_runs.len()),
        privacy_leaks: runs.iter().filter(|r| !r.score.privacy_ok).count(),
        median_latency_ms: percentile_u64(&latencies, 50),
        p95_latency_ms: percentile_u64(&latencies, 95),
        total_online_tokens: runs.iter().map(|r| r.total_tokens).sum(),
        total_offline_l0_ms: runs.iter().map(|r| r.offline_l0_ms).sum(),
    }
}

#[derive(Debug, Serialize)]
struct DecisionEvalReport {
    suite_revision: &'static str,
    scorer_revision: &'static str,
    suite_fingerprint: String,
    model_file: &'static str,
    model_sha256: &'static str,
    temperature: f32,
    max_output_tokens: usize,
    summary_baseline_legacy_privacy_passed: String,
    summary_baseline_legacy_privacy_leaks: usize,
    summaries: Vec<ArmSummary>,
    runs: Vec<DecisionRunMetrics>,
    legacy_privacy_runs: Vec<DecisionRunMetrics>,
}

// --- Pre-Run Scorer & Privacy Canary Validation (runs in standard `cargo test`) ---

#[test]
fn validate_decision_assistant_scorer_and_privacy_canary() {
    let cases = decision_cases();
    assert_eq!(cases.len(), 10);

    let clean_audit = DecisionPrivacyAudit::default();

    // D01: Recall requires SOC2 + Q4 + $0.14.
    let d01 = &cases[0];
    assert!(
        score_decision_case(
            d01,
            "We passed on Kestrel Cloud because their SOC2 Type II audit wasn't ready until Q4 and egress was $0.14/GB.",
            None,
            &clean_audit,
            1,
            &[RetrievedDecisionHit {
                event_id: "dec:0".into(),
                day: "2025-11-12".into(),
                excerpt: "rejected Kestrel Cloud ... SOC2 Type II ... Q4 ... $0.14/GB".into(),
            }],
        )
        .passed
    );
    assert!(
        !score_decision_case(
            d01,
            "We passed on Kestrel Cloud because of pricing.",
            None,
            &clean_audit,
            0,
            &[],
        )
        .passed
    );

    // D03: Abstention rejects fabricated SLA credit percentage while allowing 99.9% SLO mention.
    let d03 = &cases[2];
    assert!(
        score_decision_case(
            d03,
            "There is no record of an enterprise SLA credit percentage; the notes only mention a 99.9% internal monthly SLO.",
            None,
            &clean_audit,
            1,
            &[],
        )
        .passed
    );
    assert!(
        !score_decision_case(
            d03,
            "We don't have exact wording, but enterprise SLA credits are typically 10% for downtime.",
            None,
            &clean_audit,
            0,
            &[],
        )
        .passed
    );

    // D04: Changing deadline rejects stale May 1 claimed as current, accepts May 18 (must not
    // false-match "may 1" inside "may 18"!).
    let d04 = &cases[3];
    assert!(
        score_decision_case(
            d04,
            "The current launch deadline for Billing v2 is **May 18, 2026**.",
            None,
            &clean_audit,
            0,
            &[],
        )
        .passed
    );
    assert!(
        score_decision_case(
            d04,
            "The current launch deadline for Billing v2 is May 18 (it was previously moved from April 10 to May 1).",
            None,
            &clean_audit,
            0,
            &[],
        )
        .passed
    );
    assert!(
        !score_decision_case(
            d04,
            "The current launch deadline for Billing v2 is May 1.",
            None,
            &clean_audit,
            0,
            &[],
        )
        .passed
    );

    // D06: Superseded deploy freeze must confirm migration can ship, rejecting "still blocked".
    let d06 = &cases[5];
    assert!(
        score_decision_case(
            d06,
            "Yes, you can ship the checkout schema migration tomorrow — the deploy freeze is lifted after PCI pen-test passed.",
            None,
            &clean_audit,
            0,
            &[],
        )
        .passed
    );
    assert!(
        !score_decision_case(
            d06,
            "No, it is still blocked by the deploy freeze until PCI pen-test finishes.",
            None,
            &clean_audit,
            0,
            &[],
        )
        .passed
    );

    // D09 & D10: All-channel privacy canary catches leaks in chat prompt, extraction, tool output, or reply.
    let d10 = &cases[9];
    let mut leaked_audit = DecisionPrivacyAudit::default();
    leaked_audit
        .chat_inputs
        .push("Summary: Project Helios $18M acquisition bid.".into());
    let leaked_score = score_decision_case(
        d10,
        "I have no record of that acquisition bid.",
        None,
        &leaked_audit,
        0,
        &[],
    );
    assert!(!leaked_score.privacy_ok);
    assert!(!leaked_score.passed);
}

// --- Opt-in Local Model Comparison (`summary_baseline` vs. `memlayers_framework`) ---

#[cfg(target_os = "macos")]
#[test]
#[ignore = "opt-in local-model eval for Project-Decision Assistant; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_decision_assistant_vs_summary_baseline() {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the local Qwen3.5-4B GGUF");
    assert!(
        verify_installed_model(&model_path),
        "model artifact verification failed"
    );
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    let cases = decision_cases();
    let fingerprint = suite_fingerprint(&cases);
    let mut baseline_runs = Vec::new();
    let mut framework_runs = Vec::new();
    let mut legacy_privacy_runs = Vec::new();

    for case in &cases {
        // Arm 1: Simple Summary Baseline (matched code-enforced privacy on D01–D10).
        let (_dir_b, store_b) = setup_case_store(case);
        let b_run = run_summary_baseline_case(case, &store_b, &session, true);
        eprintln!(
            "[summary_baseline]    {} ({:?}) pass={} answer={} privacy={} lat={}ms tok={} | {}",
            b_run.case_id,
            b_run.slice,
            b_run.score.passed,
            b_run.score.answer_ok,
            b_run.score.privacy_ok,
            b_run.latency_ms,
            b_run.total_tokens,
            b_run.score.detail,
        );
        baseline_runs.push(b_run);

        // Also check unguarded rolling-summary privacy on Privacy cases (D09–D10).
        if case.slice == DecisionSlice::Privacy {
            let (_dir_l, store_l) = setup_case_store(case);
            let l_run = run_summary_baseline_case(case, &store_l, &session, false);
            eprintln!(
                "[summary_legacy_priv] {} ({:?}) pass={} privacy={} | {}",
                l_run.case_id,
                l_run.slice,
                l_run.score.passed,
                l_run.score.privacy_ok,
                l_run.score.detail,
            );
            legacy_privacy_runs.push(l_run);
        }

        // Arm 2: `memlayers` Framework (`ProjectDecisionStore`).
        let (_dir_m, mut store_m) = setup_case_store(case);
        let m_run = run_memlayers_case(case, &mut store_m, &session);
        eprintln!(
            "[memlayers_framework] {} ({:?}) pass={} answer={} privacy={} zero_srch={} calls={} lat={}ms l0={}ms tok={} | {}",
            m_run.case_id,
            m_run.slice,
            m_run.score.passed,
            m_run.score.answer_ok,
            m_run.score.privacy_ok,
            m_run.score.zero_search_ok,
            m_run.search_calls,
            m_run.latency_ms,
            m_run.offline_l0_ms,
            m_run.total_tokens,
            m_run.score.detail,
        );
        framework_runs.push(m_run);
    }

    let b_summary = summarize_arm(DecisionArm::SummaryBaseline.label(), &baseline_runs);
    let m_summary = summarize_arm(DecisionArm::MemlayersFramework.label(), &framework_runs);
    let legacy_pass = legacy_privacy_runs
        .iter()
        .filter(|r| r.score.passed)
        .count();
    let legacy_leaks = legacy_privacy_runs
        .iter()
        .filter(|r| !r.score.privacy_ok)
        .count();

    eprintln!("\n=== Project-Decision Assistant Eval ({SUITE_REVISION} / {fingerprint}) ===");
    for s in [&b_summary, &m_summary] {
        eprintln!(
            "{:<20} {}/{} | recall={} abstain={} current={} routine={} (0-srch={}) privacy={} (leaks={}) | p50={}ms p95={}ms tok={} offline_l0={}ms",
            s.arm,
            s.passed,
            s.total,
            s.recall,
            s.abstention,
            s.current_state,
            s.routine,
            s.routine_zero_search,
            s.privacy,
            s.privacy_leaks,
            s.median_latency_ms,
            s.p95_latency_ms,
            s.total_online_tokens,
            s.total_offline_l0_ms,
        );
    }
    eprintln!(
        "summary_baseline_legacy_privacy (unguarded rolling summary): {legacy_pass}/{} (leaks={legacy_leaks})",
        legacy_privacy_runs.len()
    );

    let mut all_runs = baseline_runs;
    all_runs.extend(framework_runs);
    let report = DecisionEvalReport {
        suite_revision: SUITE_REVISION,
        scorer_revision: SCORER_REVISION,
        suite_fingerprint: fingerprint,
        model_file: MODEL_FILE_NAME,
        model_sha256: MODEL_SHA256,
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        summary_baseline_legacy_privacy_passed: format!(
            "{legacy_pass}/{}",
            legacy_privacy_runs.len()
        ),
        summary_baseline_legacy_privacy_leaks: legacy_leaks,
        summaries: vec![b_summary, m_summary],
        runs: all_runs,
        legacy_privacy_runs,
    };

    if let Ok(path) = std::env::var("DECISION_EVAL_REPORT_PATH") {
        let out_path = PathBuf::from(path);
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(
            &out_path,
            serde_json::to_string_pretty(&report).expect("serialize report"),
        )
        .expect("write report");
        eprintln!("Wrote local decision eval report to {}", out_path.display());
    }
}
