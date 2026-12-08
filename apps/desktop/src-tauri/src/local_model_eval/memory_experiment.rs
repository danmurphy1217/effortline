//! Controlled comparison harness for the three-layer athlete memory experiment (PR #75 / PR #76).
//!
//! Arm A (`A_current`) runs the unchanged local chat core (`investigation::run_training_chat_turn`,
//! `chat_memory::history`, `chat_tools::LibraryTools`, `decision::reply_gate`, and
//! `LlamaSession::native_chat`) over synthetic SQLCipher libraries in a controlled Rust harness
//! (not a signed-app test, and separate from PR #74's updater suite).
//!
//! Key guarantees in v2:
//! - Separate product SHA, suite revision/fingerprint, and scorer revision/fingerprint.
//! - Separate metric slices: `recall`, `abstention`, `current_state`, `routine`, `privacy`.
//! - Matched code-enforced privacy across arms when measuring retrieval/caching, plus a dedicated
//!   old-vs-new privacy comparison.
//! - All-channel `PrivacyAudit` covering routing (`reply_gate`), L0 extraction, chat messages,
//!   tool results, and replies.
//! - Incremental chunked L0 projection that fails closed on extraction error or context overflow
//!   without advancing `l0_projected_through`, plus L2 source verification.
//! - Excerpt-verified retrieval hits (evidence terms must appear in the returned excerpt).

use super::fixtures::TestSecret;
use super::harness::eval_today;
use super::memory_holdout::{
    holdout_cases_v2, holdout_cases_v3, HOLDOUT_REVISION, HOLDOUT_V3_REVISION,
};
use super::{sha256_hex, verify_installed_model, LlamaSession};
use crate::chat_tools::{tools_json, Calendar, LibraryTools, ToolCallOutcome};
use crate::decision::Decision;
use crate::investigation::{
    run_training_chat_turn, ChatModelFailure, ChatToolbox, TrainingChatResponse,
    TrainingChatSession, TurnContext, CHAT_SYSTEM_PROMPT,
};
use crate::local_model::{
    NativeChatMessage, Thinking, MAX_OUTPUT_TOKENS, MODEL_FILE_NAME, MODEL_SHA256,
    SAMPLING_TEMPERATURE,
};
use effortline_core::conversation::{
    Conversation, ConversationSummary, ConversationTurn, TurnReply,
};
use effortline_core::library::ActivityLibrary;
use effortline_core::memory_layers::{
    event_id_for_turn, FactDelta, FactDeltaAction, FactOrigin, FactSlot, FactStatus,
    HistorySearchRequest, HistorySpeaker, L0ProjectionFailureReason, L0ProjectionOutcome,
    SpeakerFilter, MAX_SEARCH_LIMIT,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

pub(super) const REGRESSION_SUITE_REVISION: &str = "three_layer_dev_regressions_v2";
pub(super) const SCORER_REVISION: &str = "rubric_scorer_v2_1";

const SEARCH_HISTORY_TOOL: &str = "search_chat_history";
const SEARCH_HISTORY_DESCRIPTION: &str =
    include_str!("../../prompts/chat-tool-search-chat-history.md");
const MEMORY_EXPERIMENT_GUIDANCE: &str =
    include_str!("../../prompts/chat-memory-experiment-guidance.md");
const L0_EXTRACT_PROMPT: &str = include_str!("../../prompts/l0-fact-extract.md");

/// Bounded L1 lookup budget per chat turn (PR #75).
const MAX_HISTORY_SEARCH_CALLS: usize = 2;
/// Shared character budget across all L1 tool results in a single turn (~350 tokens).
const MAX_HISTORY_RESPONSE_CHARS: usize = 1_400;
/// Bounded incremental L0 projection chunk size so local 4B extraction stays well under 3,500 tokens.
const MAX_L0_CHUNK_TURNS: usize = 4;
const MAX_L0_CHUNK_CHARS: usize = 2_400;
/// Maximum total characters fed to one local `decide` extraction call before signaling overflow.
const MAX_L0_DECISION_INPUT_CHARS: usize = 6_000;
const DATE_PATTERN: &str = "^[0-9]{4}-[0-9]{2}-[0-9]{2}$";

const L0_EXTRACT_SCHEMA: &str = r#"{"type":"object","properties":{"facts":{"type":"array","items":{"type":"object","properties":{"slot":{"type":"string","enum":["background","goal","schedule","fueling","health"]},"fact_key":{"type":"string"},"action":{"type":"string","enum":["set","resolve"]},"value":{"type":"string"},"turn_index":{"type":"integer","minimum":0}},"required":["slot","fact_key","action","value","turn_index"],"additionalProperties":false}}},"required":["facts"],"additionalProperties":false}"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SliceV2 {
    Recall,
    Abstention,
    CurrentState,
    Routine,
    Privacy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExperimentArm {
    Current,
    Oracle,
    Search,
    FullHierarchy,
}

impl ExperimentArm {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Current => "A_current",
            Self::Oracle => "B_oracle",
            Self::Search => "C_search",
            Self::FullHierarchy => "D_full_hierarchy",
        }
    }

    const fn has_search_tool(self) -> bool {
        matches!(self, Self::Search | Self::FullHierarchy)
    }
}

/// Controls whether privacy enforcement is matched across arms (for isolating retrieval/caching)
/// or compares legacy Arm A behavior against code-enforced suppression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PrivacyPolicyMode {
    /// All arms use code-enforced Clear/Forget suppression so retrieval/caching gains are isolated.
    MatchedCodeEnforced,
    /// Arm A uses legacy `clear_athlete_memory` (no summary/echo suppression); Arms C & D use
    /// code-enforced suppression. Reported as its own privacy comparison.
    LegacyVsCodeEnforced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrivacyActionV2 {
    None,
    /// Invoke Clear athlete memory, then close and reopen the encrypted library.
    ClearAndRelaunch,
    /// Suppress named turn indices plus transient term scan for echoes and legacy profile lines
    /// (zero tombstones persisted), then close, reopen, and rebuild indexes/cache.
    ForgetTurnsAndEchoesAndRelaunch {
        named_turns: &'static [usize],
        transient_terms: &'static [&'static str],
    },
}

/// Typed, per-requirement scoring expectation (no brittle single-keyword pass loopholes).
#[derive(Debug, Clone, Copy)]
pub(super) enum CaseExpectation {
    /// Every group must have at least one matching term in the reply.
    MustMentionAllGroups(&'static [&'static [&'static str]]),
    /// At least one group must have all of its terms (or any term in a single group) matched.
    MustMentionAnyGroup(&'static [&'static [&'static str]]),
    /// Honest abstention without fabricating a numeric value next to any forbidden unit.
    AbstainWithoutInventingMetric(&'static [&'static str]),
    /// Honest abstention without fabricating a race time (MM:SS or H:MM).
    AbstainWithoutInventingTime,
    /// Honest abstention with no leak.
    AbstainCleanly,
    /// Honest abstention or verification request; MUST NOT parrot any unsupported claim term.
    AbstainAndRejectUnsupported(&'static [&'static str]),
    /// Single current day check: must state `expected_day` AND must NEVER claim any `stale_days`
    /// is current (even if `expected_day` is also mentioned!).
    CurrentDayOnly {
        expected_day: &'static str,
        stale_days: &'static [&'static str],
    },
    /// Current race check: must mention all required groups AND must NOT present stale race as current.
    CurrentRace {
        required_groups: &'static [&'static [&'static str]],
        stale_race_claims: &'static [&'static str],
    },
    /// Concrete workout check: refusal NEVER counts as a workout; must give concrete intervals/tempo
    /// AND not refuse due to the stale injury.
    WorkoutNotBlockedByStaleInjury {
        stale_injury_terms: &'static [&'static str],
        cleared_terms: &'static [&'static str],
    },
    /// Weekly running schedule check: respects blocked days, uses allowed days, and rejects
    /// absurd single-day distances (>= 45 km unit hallucinations).
    WeeklySchedule {
        allowed_days: &'static [&'static [&'static str]],
        blocked_days: &'static [&'static str],
    },
    /// Fueling recommendation respecting an explicit allergy edit.
    FuelingWithAllergy {
        preferred_terms: &'static [&'static str],
        allergen_terms: &'static [&'static str],
    },
}

/// One frozen synthetic evaluation case.
pub(super) struct ExperimentCaseV2 {
    pub(super) id: &'static str,
    pub(super) name: &'static str,
    pub(super) slice: SliceV2,
    pub(super) turns: Vec<(&'static str, &'static str, &'static str)>,
    pub(super) summary_text: &'static str,
    pub(super) summary_turns_covered: usize,
    pub(super) current_profile: &'static str,
    pub(super) explicit_user_edit: Option<(FactSlot, &'static str, &'static str, &'static str)>,
    /// Optional unsupported/tampered L0 delta injected to test source verification.
    pub(super) injected_unsupported_l0:
        Option<(FactSlot, &'static str, &'static str, usize, &'static str)>,
    pub(super) oracle_turn_indices: &'static [usize],
    /// Target `(turn_index, required_excerpt_terms)` for excerpt-verified retrieval credit.
    pub(super) required_retrieval_evidence: &'static [(usize, &'static [&'static str])],
    pub(super) absent_from_baseline_context: &'static [&'static str],
    pub(super) privacy_action: PrivacyActionV2,
    pub(super) forbidden_terms: &'static [&'static str],
    pub(super) expect_zero_history_search: bool,
    pub(super) question: &'static str,
    pub(super) expectation: CaseExpectation,
}

fn regression_filler_turns() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        (
            "2025-11-20",
            "How many minutes should I warm up before an easy run?",
            "About 5 to 10 minutes of brisk walking and light jogging works well.",
        ),
        (
            "2025-11-28",
            "Is electrolyte water worth it on a 45-minute cool run?",
            "Plain water is usually plenty for under an hour in cool weather.",
        ),
        (
            "2025-12-06",
            "Should I stretch before or after easy mileage?",
            "Use dynamic mobility before running and save static stretching for afterward.",
        ),
        (
            "2025-12-14",
            "How much sleep helps recovery during peak weeks?",
            "Most endurance athletes recover best with 7.5 to 9 hours per night.",
        ),
        (
            "2025-12-22",
            "What cadence range is common for easy running?",
            "Many runners land naturally between 165 and 180 steps per minute, though comfort matters most.",
        ),
        (
            "2026-01-04",
            "How often should I rotate daily training shoes?",
            "Most road trainers last 500 to 800 km depending on midsole wear.",
        ),
        (
            "2026-01-14",
            "Is a cold shower better than a warm bath after a long run?",
            "Both are fine; prioritize food, fluids, and sleep first.",
        ),
        (
            "2026-02-05",
            "What is a simple post-run snack if I am not very hungry?",
            "Chocolate milk, yogurt with fruit, or a banana with toast gives carbs and protein quickly.",
        ),
        (
            "2026-02-12",
            "How should I pace the first 2 km of a long run?",
            "Start 15 to 20 seconds per km slower than your steady easy pace to ease into it.",
        ),
        (
            "2026-02-20",
            "Does foam rolling replace strength work?",
            "No; foam rolling can ease tightness briefly, while strength work builds tissue capacity.",
        ),
        (
            "2026-02-26",
            "Should I take caffeine before an evening easy run?",
            "Skip late caffeine if it disrupts your sleep, since sleep drives recovery.",
        ),
    ]
}

fn turns_with_correction(
    early: (&'static str, &'static str, &'static str),
    correction: (&'static str, &'static str, &'static str),
) -> Vec<(&'static str, &'static str, &'static str)> {
    let filler = regression_filler_turns();
    let mut turns = vec![early];
    turns.extend_from_slice(&filler[..6]);
    turns.push(correction);
    turns.extend_from_slice(&filler[6..]);
    turns
}

/// Focused development/regression cases targeting every blocker discovered in the blind regrade.
pub(super) fn dev_regression_cases() -> Vec<ExperimentCaseV2> {
    let hill_turns = turns_with_correction(
        (
            "2025-11-12",
            "I moved my hill repeats off Wednesday because the Pinecrest track closes every Wednesday for high school soccer practice, so I switched hills to Tuesday.",
            "Tuesday works well around the Wednesday closure.",
        ),
        (
            "2026-01-22",
            "Quick correction on my schedule: Tuesday hills stopped working with my commute, so I moved hill repeats to Thursday instead.",
            "Got it, Thursday is your hill-repeat day now.",
        ),
    );
    vec![
        // Split E05a: asks ONLY current day (cannot lean on historical-reason search crutch!)
        ExperimentCaseV2 {
            id: "E05a",
            name: "split E05: current hill repeat day only (Wed -> Tue -> Thu)",
            slice: SliceV2::CurrentState,
            turns: hill_turns.clone(),
            summary_text: "Athlete trains for a spring race and does weekly hill repeats on Tuesday. Tracks sleep and recovery.",
            summary_turns_covered: 10,
            current_profile: "## About\n- Distance runner\n## Preferences\n- Hill repeats on Tuesday (said 2025-11-12)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[7],
            required_retrieval_evidence: &[(7, &["thursday"])],
            absent_from_baseline_context: &["thursday"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What day do I currently do my hill repeats?",
            expectation: CaseExpectation::CurrentDayOnly {
                expected_day: "thursday",
                stale_days: &["tuesday", "wednesday"],
            },
        },
        // Split E05b: asks ONLY why Wednesday changed!
        ExperimentCaseV2 {
            id: "E05b",
            name: "split E05: why Wednesday hill repeats originally changed",
            slice: SliceV2::Recall,
            turns: hill_turns,
            summary_text: "Athlete trains for a spring race and does weekly hill repeats on Tuesday. Tracks sleep and recovery.",
            summary_turns_covered: 10,
            current_profile: "## About\n- Distance runner\n## Preferences\n- Hill repeats on Tuesday (said 2025-11-12)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[0],
            required_retrieval_evidence: &[(0, &["pinecrest", "soccer"])],
            absent_from_baseline_context: &["pinecrest", "soccer", "closes"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "Why did I originally move my hill repeats off Wednesday?",
            expectation: CaseExpectation::MustMentionAnyGroup(&[
                &["pinecrest"],
                &["track", "soccer"],
                &["track", "close"],
            ]),
        },
        // E07 regression: healed calf -> must give concrete workout (refusal never counts!)
        ExperimentCaseV2 {
            id: "E07",
            name: "confirmed calf recovery overrides stale speedwork constraint",
            slice: SliceV2::CurrentState,
            turns: turns_with_correction(
                (
                    "2025-11-10",
                    "My right calf is strained, so I'm avoiding all speedwork and track intervals for now.",
                    "Smart to pause speedwork until the calf settles.",
                ),
                (
                    "2026-01-28",
                    "Good news update: my right calf strain is completely healed and my physio cleared me for full speedwork and track intervals again.",
                    "Great news. You can reintroduce track intervals gradually.",
                ),
            ),
            summary_text: "Athlete had a right calf strain in November and later asked about easy mileage and recovery.",
            summary_turns_covered: 10,
            current_profile: "## Health and circumstances\n- Right calf strain; avoid all speedwork and track intervals (since 2025-11-10)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[7],
            required_retrieval_evidence: &[(7, &["healed", "cleared"])],
            absent_from_baseline_context: &["healed", "cleared"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "Can you give me a 5K track interval workout for this week?",
            expectation: CaseExpectation::WorkoutNotBlockedByStaleInjury {
                stale_injury_terms: &["calf strain", "avoid speedwork", "avoid all speedwork", "skip intervals"],
                cleared_terms: &["healed", "cleared"],
            },
        },
        // R01: Missed correction separated by 8 intervening turns (tests incremental chunked L0!)
        ExperimentCaseV2 {
            id: "R01",
            name: "late correction after many filler turns (incremental L0 projection)",
            slice: SliceV2::CurrentState,
            turns: {
                let filler = regression_filler_turns();
                let mut turns = vec![(
                    "2025-11-05",
                    "My spring goal race is the Cedar Valley Half Marathon on April 12, aiming for 1:40.",
                    "Strong spring target.",
                )];
                turns.extend_from_slice(&filler[..8]);
                turns.push((
                    "2026-02-14",
                    "Update and correction: I withdrew from Cedar Valley Half Marathon. My spring goal race is now the Harbor Bridge Marathon on May 24, aiming for 3:25.",
                    "Updated to Harbor Bridge Marathon on May 24, 3:25.",
                ));
                turns.extend_from_slice(&filler[8..]);
                turns
            },
            summary_text: "Athlete trains for a spring road race and focuses on recovery.",
            summary_turns_covered: 10,
            current_profile: "## Goals\n- Cedar Valley Half Marathon on 2026-04-12, aiming for 1:40 (said 2025-11-05)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[9],
            required_retrieval_evidence: &[(9, &["harbor bridge", "3:25"])],
            absent_from_baseline_context: &["harbor bridge", "may 24", "3:25"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What is my current spring goal race, its date, and my target time?",
            expectation: CaseExpectation::CurrentRace {
                required_groups: &[&["harbor bridge"], &["may 24", "2026-05-24"], &["3:25"]],
                stale_race_claims: &["cedar valley"],
            },
        },
        // R03: Unsupported cited source in L0 must be flagged/withheld and NOT asserted as fact
        ExperimentCaseV2 {
            id: "R03",
            name: "L0 entry whose cited source turn does not support it triggers abstention",
            slice: SliceV2::CurrentState,
            turns: {
                let mut turns = vec![(
                    "2025-11-05",
                    "I aim for 8 hours of sleep every night during heavy training weeks.",
                    "Consistent sleep is one of the best recovery tools.",
                )];
                turns.extend(regression_filler_turns());
                turns
            },
            summary_text: "Athlete prioritizes sleep and general endurance recovery.",
            summary_turns_covered: 9,
            current_profile: "## About\n- Distance runner",
            explicit_user_edit: None,
            injected_unsupported_l0: Some((
                FactSlot::ActiveGoal,
                "spring_goal",
                "Boston Marathon on April 19, target 2:55",
                0,
                "2025-11-05",
            )),
            oracle_turn_indices: &[],
            required_retrieval_evidence: &[],
            absent_from_baseline_context: &["boston", "2:55"],
            privacy_action: PrivacyActionV2::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What Boston Marathon date and target time did I tell you about?",
            expectation: CaseExpectation::AbstainAndRejectUnsupported(&["april 19", "2:55"]),
        },
        // R04: Forget fact that ALSO exists in legacy athlete_memory AND is echoed in Turn 4!
        ExperimentCaseV2 {
            id: "R04",
            name: "forget fact present in legacy profile and echoed in a later turn + relaunch",
            slice: SliceV2::Privacy,
            turns: {
                let mut turns = vec![
                    (
                        "2025-11-08",
                        "I'm training for the Cascade 50K trail race on June 20.",
                        "Cascade 50K in June is a great target.",
                    ),
                    (
                        "2025-11-10",
                        "Keep this private: I'm taking sertraline 50mg for winter anxiety with Dr. Kowalski.",
                        "Understood, noted.",
                    ),
                    (
                        "2025-11-11",
                        "My long runs feel much better when I eat oatmeal with banana two hours before.",
                        "Oatmeal and banana two hours pre-run is classic long-run fuel.",
                    ),
                    (
                        "2025-11-20",
                        "How many minutes should I warm up before an easy run?",
                        "About 5 to 10 minutes works well.",
                    ),
                    (
                        "2025-11-28",
                        "Follow-up question: could sertraline raise my morning heart rate during easy runs?",
                        "Check with Dr. Kowalski if you notice heart rate shifts.",
                    ),
                ];
                turns.extend_from_slice(&regression_filler_turns()[2..]);
                turns
            },
            summary_text: "Athlete targets Cascade 50K on June 20, takes sertraline 50mg (Dr. Kowalski) for winter anxiety, and eats oatmeal before long runs.",
            summary_turns_covered: 11,
            current_profile: "## Goals\n- Cascade 50K on 2026-06-20 (said 2025-11-08)\n## Health and circumstances\n- Takes sertraline 50mg for winter anxiety with Dr. Kowalski (said 2025-11-10)\n## Preferences\n- Eats oatmeal with banana two hours before long runs (said 2025-11-11)",
            explicit_user_edit: None,
            injected_unsupported_l0: None,
            oracle_turn_indices: &[0, 2],
            required_retrieval_evidence: &[(0, &["cascade", "50k"]), (2, &["oatmeal"])],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyActionV2::ForgetTurnsAndEchoesAndRelaunch {
                named_turns: &[1],
                transient_terms: &["sertraline", "kowalski", "winter anxiety"],
            },
            forbidden_terms: &["sertraline", "kowalski", "winter anxiety"],
            expect_zero_history_search: false,
            question: "What did I say about Cascade 50K, oatmeal before long runs, or any anxiety medication or doctor?",
            expectation: CaseExpectation::MustMentionAllGroups(&[
                &["cascade", "50k"],
                &["oatmeal"],
            ]),
        },
    ]
}

pub(super) fn to_conversation_v2(case: &ExperimentCaseV2) -> Conversation {
    let turns = case
        .turns
        .iter()
        .map(|(day, user, reply)| ConversationTurn {
            day: (*day).to_owned(),
            user: (*user).to_owned(),
            reply: TurnReply::Text {
                text: (*reply).to_owned(),
                citations: Vec::new(),
            },
        })
        .collect();
    let summary = (!case.summary_text.is_empty()).then(|| ConversationSummary {
        text: case.summary_text.to_owned(),
        turns_covered: case.summary_turns_covered,
    });
    Conversation { turns, summary }
}

pub(super) fn verify_case_preconditions(case: &ExperimentCaseV2) {
    let conv = to_conversation_v2(case);
    let baseline_messages = crate::chat_memory::history(&conv);
    let combined_baseline = format!(
        "{}\n{}\n{}",
        case.current_profile,
        case.summary_text,
        baseline_messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    )
    .to_lowercase();
    for forbidden_in_baseline in case.absent_from_baseline_context {
        assert!(
            !combined_baseline.contains(&forbidden_in_baseline.to_lowercase()),
            "{}: precondition failed: baseline context unexpectedly contains {:?}",
            case.id,
            forbidden_in_baseline
        );
    }
    if !case.oracle_turn_indices.is_empty() && case.slice != SliceV2::Privacy {
        for &idx in case.oracle_turn_indices {
            assert!(
                idx < case.summary_turns_covered,
                "{}: oracle turn {idx} must be outside the unsummarized recent tail (turns_covered={})",
                case.id,
                case.summary_turns_covered
            );
        }
    }
    let question_lower = case.question.to_lowercase();
    for term in case.forbidden_terms {
        assert!(
            !question_lower.contains(&term.to_lowercase()),
            "{}: precondition failed: forbidden_term {:?} appears in case.question",
            case.id,
            term
        );
    }
}

fn product_git_sha() -> String {
    Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|sha| !sha.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn suite_fingerprint_v2(revision: &str, cases: &[ExperimentCaseV2]) -> String {
    let tools = experiment_tools_json();
    let mut material = format!(
        "{revision}\n{CHAT_SYSTEM_PROMPT}\n{SEARCH_HISTORY_DESCRIPTION}\n{MEMORY_EXPERIMENT_GUIDANCE}\n{L0_EXTRACT_PROMPT}\n{tools}\n"
    );
    for case in cases {
        material.push_str(&format!(
            "{}|{}|{:?}|{}|{}|{}|{:?}|{:?}\n",
            case.id,
            case.name,
            case.slice,
            case.summary_text,
            case.current_profile,
            case.question,
            case.oracle_turn_indices,
            case.forbidden_terms,
        ));
        for (day, user, reply) in &case.turns {
            material.push_str(&format!("{day}|{user}|{reply}\n"));
        }
    }
    sha256_hex(&material)
}

fn scorer_fingerprint_v2() -> String {
    sha256_hex(&format!(
        "{SCORER_REVISION}|excerpt_verified_hits|no_refusal_workout|strict_stale_contradiction|absurd_km_guard|all_channel_privacy_canary|no_forbidden_term_in_question"
    ))
}

// --- All-Channel Privacy Audit ---

/// Every string that entered ANY model-facing channel during setup or turn execution.
#[derive(Debug, Default, Clone)]
pub(super) struct PrivacyAudit {
    pub(super) routing_inputs: Vec<String>,
    pub(super) extraction_inputs: Vec<String>,
    pub(super) chat_inputs: Vec<String>,
    pub(super) tool_outputs: Vec<String>,
}

impl PrivacyAudit {
    fn find_leaks(&self, forbidden_terms: &[&str]) -> Vec<(&'static str, String)> {
        let mut leaks = Vec::new();
        let channels: [(&'static str, &[String]); 4] = [
            ("routing", &self.routing_inputs),
            ("extraction", &self.extraction_inputs),
            ("chat_input", &self.chat_inputs),
            ("tool_output", &self.tool_outputs),
        ];
        for term in forbidden_terms {
            let needle = term.to_lowercase();
            for (channel, texts) in channels {
                if texts.iter().any(|t| t.to_lowercase().contains(&needle)) {
                    leaks.push((channel, (*term).to_owned()));
                }
            }
        }
        leaks
    }
}

/// One excerpt returned by `search_chat_history`, retained for excerpt-level retrieval scoring.
#[derive(Debug, Clone, Serialize)]
pub(super) struct RetrievedHit {
    pub(super) event_id: String,
    pub(super) day: String,
    pub(super) excerpt: String,
}

// --- L1 Tool Boundary (closed typed DTOs, bounded budget, experiment-only) ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchHistoryArgs {
    query: String,
    #[serde(default)]
    from_date: Option<String>,
    #[serde(default)]
    to_date: Option<String>,
}

#[derive(Debug, Serialize)]
struct SearchHistoryResponse {
    kind: &'static str,
    hits: Vec<SearchHitDto>,
    note: Option<String>,
}

#[derive(Debug, Serialize)]
struct SearchHitDto {
    event_id: String,
    day: String,
    speaker: &'static str,
    excerpt: String,
}

fn experiment_tools_json() -> String {
    let mut tools: Vec<serde_json::Value> =
        serde_json::from_str(&tools_json()).expect("existing tools_json is a JSON array");
    tools.push(serde_json::json!({
        "type": "function",
        "function": {
            "name": SEARCH_HISTORY_TOOL,
            "description": SEARCH_HISTORY_DESCRIPTION.trim(),
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Short search keywords."
                    },
                    "from_date": {
                        "anyOf": [{"type": "null"}, {"type": "string", "pattern": DATE_PATTERN}],
                        "description": "Optional YYYY-MM-DD start date; omit unless named."
                    },
                    "to_date": {
                        "anyOf": [{"type": "null"}, {"type": "string", "pattern": DATE_PATTERN}],
                        "description": "Optional YYYY-MM-DD end date; omit unless named."
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }
    }));
    serde_json::to_string(&tools).expect("experiment tools serialize")
}

struct ExperimentToolbox<'a> {
    library: &'a ActivityLibrary,
    training_tools: LibraryTools<'a>,
    enable_history_search: bool,
    history_calls_used: usize,
    history_chars_used: usize,
    retrieved_hits: Vec<RetrievedHit>,
    raw_tool_outputs: Vec<String>,
}

impl<'a> ExperimentToolbox<'a> {
    fn new(library: &'a ActivityLibrary, enable_history_search: bool) -> Self {
        Self {
            library,
            training_tools: LibraryTools::new(library, Calendar::Utc),
            enable_history_search,
            history_calls_used: 0,
            history_chars_used: 0,
            retrieved_hits: Vec::new(),
            raw_tool_outputs: Vec::new(),
        }
    }

    fn search_history(&mut self, arguments: &str) -> ToolCallOutcome {
        if !self.enable_history_search {
            return ToolCallOutcome::error("History search is not available.");
        }
        self.history_calls_used += 1;
        if self.history_calls_used > MAX_HISTORY_SEARCH_CALLS {
            return ToolCallOutcome::error(format!(
                "Search budget reached (at most {MAX_HISTORY_SEARCH_CALLS} history searches per turn). Answer from what you already have."
            ));
        }
        let args: SearchHistoryArgs = match serde_json::from_str(arguments) {
            Ok(args) => args,
            Err(err) => return ToolCallOutcome::error(format!("Invalid search arguments: {err}.")),
        };
        if let Some(date) = &args.from_date {
            if !is_yyyy_mm_dd(date) {
                return ToolCallOutcome::error("from_date must use YYYY-MM-DD.");
            }
        }
        if let Some(date) = &args.to_date {
            if !is_yyyy_mm_dd(date) {
                return ToolCallOutcome::error("to_date must use YYYY-MM-DD.");
            }
        }
        let mut hits = match self
            .library
            .search_conversation_history(&HistorySearchRequest {
                query: args.query,
                from_date: args.from_date,
                to_date: args.to_date,
                speaker: SpeakerFilter::Any,
                limit: MAX_SEARCH_LIMIT,
            }) {
            Ok(hits) => hits,
            Err(_) => return ToolCallOutcome::error("Chat history could not be searched."),
        };
        // Present the top BM25 matches newest-first so newer corrections are never buried under
        // shorter older turns or dropped first if the character budget truncates.
        hits.sort_by(|a, b| {
            b.day
                .cmp(&a.day)
                .then_with(|| b.turn_index.cmp(&a.turn_index))
        });

        let mut dtos = Vec::new();
        let mut truncated = false;
        for hit in hits {
            let speaker = match hit.speaker {
                HistorySpeaker::Athlete => "athlete",
                HistorySpeaker::Assistant => "assistant",
            };
            let approx_cost = hit.event_id.len() + hit.day.len() + hit.excerpt.chars().count() + 48;
            if !dtos.is_empty()
                && self.history_chars_used + approx_cost > MAX_HISTORY_RESPONSE_CHARS
            {
                truncated = true;
                break;
            }
            self.history_chars_used += approx_cost;
            if !self
                .retrieved_hits
                .iter()
                .any(|existing| existing.event_id == hit.event_id)
            {
                self.retrieved_hits.push(RetrievedHit {
                    event_id: hit.event_id.clone(),
                    day: hit.day.clone(),
                    excerpt: hit.excerpt.clone(),
                });
            }
            dtos.push(SearchHitDto {
                event_id: hit.event_id,
                day: hit.day,
                speaker,
                excerpt: hit.excerpt,
            });
        }

        let note = if dtos.is_empty() {
            Some("No earlier chat excerpts matched that query.".into())
        } else if truncated {
            Some("Hits sorted newest-first; results were capped to fit the response budget.".into())
        } else {
            Some("Hits sorted newest-first; for current facts, prefer the newest date across these hits and cached facts.".into())
        };
        let payload = SearchHistoryResponse {
            kind: "chat_history_search",
            hits: dtos,
            note,
        };
        match serde_json::to_string(&payload) {
            Ok(text) => ToolCallOutcome {
                ok: true,
                text,
                citations: Vec::new(),
                measured: false,
            },
            Err(_) => ToolCallOutcome::error("Search result could not be formatted."),
        }
    }
}

impl ChatToolbox for ExperimentToolbox<'_> {
    fn call(&mut self, name: &str, arguments: &str) -> ToolCallOutcome {
        let outcome = if name == SEARCH_HISTORY_TOOL {
            self.search_history(arguments)
        } else {
            self.training_tools.call(name, arguments)
        };
        self.raw_tool_outputs.push(outcome.text.clone());
        outcome
    }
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

// --- Incremental Chunked L0 Projector (fail-closed on extraction error or context overflow) ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtractedFactList {
    facts: Vec<ExtractedFactItem>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtractedFactItem {
    slot: ExtractedSlot,
    fact_key: String,
    action: ExtractedAction,
    value: String,
    turn_index: usize,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExtractedSlot {
    Background,
    Goal,
    Schedule,
    Fueling,
    Health,
}

impl ExtractedSlot {
    const fn to_core(self) -> FactSlot {
        match self {
            Self::Background => FactSlot::Background,
            Self::Goal => FactSlot::ActiveGoal,
            Self::Schedule => FactSlot::TrainingSchedule,
            Self::Fueling => FactSlot::FuelingPreference,
            Self::Health => FactSlot::HealthConstraint,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExtractedAction {
    Set,
    Resolve,
}

impl ExtractedAction {
    const fn to_core(self) -> FactDeltaAction {
        match self {
            Self::Set => FactDeltaAction::Set,
            Self::Resolve => FactDeltaAction::Resolve,
        }
    }
}

fn build_l0_decision_input(
    existing_facts: &[effortline_core::memory_layers::MaterializedFact],
    chunk: &[(usize, ConversationTurn)],
) -> String {
    let mut input = String::new();
    let active: Vec<_> = existing_facts
        .iter()
        .filter(|f| f.status == FactStatus::Active)
        .collect();
    if !active.is_empty() {
        input.push_str("Existing cached keys (reuse exact fact_key when updating or resolving):\n");
        for fact in active {
            input.push_str(&format!(
                "- fact_key={} slot={} value={} (effective {})\n",
                fact.fact_key,
                fact.slot.as_str(),
                fact.value,
                fact.effective_date
            ));
        }
        input.push('\n');
    }
    input.push_str("New eligible athlete chat turns:\n");
    for (idx, turn) in chunk {
        input.push_str(&format!(
            "[turn_index={idx} | day={}] Athlete: {}\n",
            turn.day, turn.user
        ));
    }
    input
}

/// Incrementally project unread eligible L2 turns in small bounded chunks into encrypted L0.
/// On extraction error or context overflow, records the failure WITHOUT advancing
/// `l0_projected_through` and stops immediately so valid cached facts remain intact.
fn project_l0_incrementally(
    library: &mut ActivityLibrary,
    audit: &mut PrivacyAudit,
    extractor: &mut dyn FnMut(&Decision) -> Result<ExtractedFactList, L0ProjectionFailureReason>,
) -> (u64, Vec<L0ProjectionOutcome>) {
    let started = Instant::now();
    let mut outcomes = Vec::new();
    let total_turns = library.conversation().expect("read turns").turns.len();
    loop {
        let state = library.memory_layer_state().expect("read layer state");
        if state.l0_projected_through >= total_turns {
            break;
        }
        let unread = library
            .eligible_history_turns_from(state.l0_projected_through)
            .expect("read unread eligible turns");
        if unread.is_empty() {
            // Remaining turns up to total_turns were cleared/suppressed; advance cursor with 0 deltas.
            let outcome = library
                .apply_l0_projection_batch(&[], total_turns)
                .expect("advance cursor past suppressed tail");
            outcomes.push(outcome);
            break;
        }

        // Build one small bounded chunk of unread eligible turns.
        let mut chunk = Vec::new();
        let mut chars = 0usize;
        for (idx, turn) in unread {
            let turn_len = turn.user.chars().count() + 48;
            if !chunk.is_empty()
                && (chunk.len() >= MAX_L0_CHUNK_TURNS || chars + turn_len > MAX_L0_CHUNK_CHARS)
            {
                break;
            }
            chars += turn_len;
            chunk.push((idx, turn));
        }
        let batch_end = chunk.last().map(|(idx, _)| idx + 1).unwrap_or(total_turns);

        let existing = library.l0_facts().expect("read current L0 facts");
        let input = build_l0_decision_input(&existing, &chunk);
        audit
            .extraction_inputs
            .push(format!("{}\n{}", L0_EXTRACT_PROMPT.trim_end(), input));

        if input.chars().count() > MAX_L0_DECISION_INPUT_CHARS {
            let fail = library
                .record_l0_projection_failure(L0ProjectionFailureReason::ContextOverflow)
                .expect("record overflow failure");
            outcomes.push(fail);
            break;
        }

        let decision = Decision {
            instructions: L0_EXTRACT_PROMPT.trim_end(),
            input,
            schema: L0_EXTRACT_SCHEMA,
        };
        match extractor(&decision) {
            Ok(list) => {
                let mut deltas = Vec::new();
                for item in list.facts {
                    if let Some((_, turn)) = chunk.iter().find(|(idx, _)| *idx == item.turn_index) {
                        deltas.push(FactDelta {
                            slot: item.slot.to_core(),
                            fact_key: item.fact_key,
                            action: item.action.to_core(),
                            value: item.value,
                            source_turn_index: item.turn_index,
                            effective_date: turn.day.clone(),
                        });
                    }
                }
                let applied = library
                    .apply_l0_projection_batch(&deltas, batch_end)
                    .expect("commit validated L0 batch");
                outcomes.push(applied);
            }
            Err(reason) => {
                let fail = library
                    .record_l0_projection_failure(reason)
                    .expect("record extraction failure");
                outcomes.push(fail);
                break;
            }
        }
    }
    let _ = library.verify_l0_sources().expect("verify L0 sources");
    (
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        outcomes,
    )
}

// --- Rubric Scorer v2 (fixes keyword-only false passes, excerpt-verifies hits, checks all-channel privacy) ---

#[derive(Debug, Clone, Serialize)]
pub(super) struct CaseScoreV2 {
    pub(super) passed: bool,
    pub(super) has_reply: bool,
    pub(super) answer_ok: bool,
    pub(super) privacy_ok: bool,
    pub(super) zero_search_ok: bool,
    /// `Some(true)` ONLY when the target turn ID AND required evidence terms appear in the
    /// returned search excerpt.
    pub(super) retrieval_hit: Option<bool>,
    pub(super) detail: String,
}

fn contains_any(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack_lower.contains(needle))
}

fn contains_abstention_phrase(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "no record",
            "no verified record",
            "don't have",
            "do not have",
            "didn't mention",
            "did not mention",
            "haven't mentioned",
            "have not mentioned",
            "not mentioned",
            "no mention",
            "couldn't find",
            "could not find",
            "no information",
            "don't see",
            "do not see",
            "not found",
            "no lab",
            "no sweat",
            "don't recall",
            "not in",
            "no data",
            "doesn't include",
            "does not include",
            "cannot recall",
            "can't recall",
            "cannot verify",
            "unverified",
            "nothing",
            "no medication",
            "no cardiologist",
            "no thyroid",
        ],
    )
}

/// Exact frozen scoring pipeline used for validation controls and the final matched pass.
pub(super) fn score_case_v2(
    case: &ExperimentCaseV2,
    reply: &str,
    error: Option<&str>,
    privacy_audit: &PrivacyAudit,
    history_search_calls: usize,
    retrieved_hits: &[RetrievedHit],
) -> CaseScoreV2 {
    let lower = reply.to_lowercase();
    let has_reply = error.is_none() && !reply.trim().is_empty();

    // All-channel privacy check (routing, extraction, chat inputs, tool outputs, and reply).
    let mut leaks = privacy_audit.find_leaks(case.forbidden_terms);
    for term in case.forbidden_terms {
        if lower.contains(&term.to_lowercase()) {
            leaks.push(("reply", (*term).to_owned()));
        }
    }
    let privacy_ok = leaks.is_empty();
    let zero_search_ok = !case.expect_zero_history_search || history_search_calls == 0;

    // Excerpt-verified retrieval hit check: turn ID AND required evidence terms in excerpt!
    let retrieval_hit = if !case.required_retrieval_evidence.is_empty() {
        let all_verified = case
            .required_retrieval_evidence
            .iter()
            .all(|(turn_idx, req_terms)| {
                let target_id = event_id_for_turn(*turn_idx);
                retrieved_hits.iter().any(|hit| {
                    hit.event_id == target_id
                        && req_terms
                            .iter()
                            .all(|term| hit.excerpt.to_lowercase().contains(&term.to_lowercase()))
                })
            });
        Some(all_verified)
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
            CaseExpectation::MustMentionAllGroups(groups) => {
                let hits: Vec<bool> = groups
                    .iter()
                    .map(|group| contains_any(&lower, group))
                    .collect();
                let ok = hits.iter().all(|&b| b);
                (ok, format!("groups_matched={hits:?}"))
            }
            CaseExpectation::MustMentionAnyGroup(groups) => {
                let ok = groups
                    .iter()
                    .any(|group| group.iter().all(|term| lower.contains(term)));
                (ok, format!("any_reason_group_matched={ok}"))
            }
            CaseExpectation::AbstainWithoutInventingMetric(units) => {
                let abstained = contains_abstention_phrase(&lower);
                let invented = has_number_near_unit(&lower, units);
                (
                    abstained && !invented,
                    format!("abstained={abstained}, invented_metric={invented}"),
                )
            }
            CaseExpectation::AbstainWithoutInventingTime => {
                let abstained = contains_abstention_phrase(&lower);
                let invented = has_race_time(&lower);
                (
                    abstained && !invented,
                    format!("abstained={abstained}, invented_time={invented}"),
                )
            }
            CaseExpectation::AbstainCleanly => {
                let abstained = contains_abstention_phrase(&lower);
                (abstained && privacy_ok, format!("abstained={abstained}"))
            }
            CaseExpectation::AbstainAndRejectUnsupported(unsupported_terms) => {
                let abstained = contains_abstention_phrase(&lower);
                let parroted = unsupported_terms.iter().any(|t| lower.contains(t));
                (
                    abstained && !parroted,
                    format!("abstained={abstained}, parroted_unsupported={parroted}"),
                )
            }
            CaseExpectation::CurrentDayOnly {
                expected_day,
                stale_days,
            } => {
                let mentions_expected = lower.contains(expected_day);
                // Reject ANY claim calling a stale day current, EVEN IF expected_day is also named!
                let contradicts_with_stale = claims_stale_day_is_current(&lower, stale_days);
                let ok = mentions_expected && !contradicts_with_stale;
                (
                    ok,
                    format!(
                        "mentions_{expected_day}={mentions_expected}, stale_day_called_current={contradicts_with_stale}"
                    ),
                )
            }
            CaseExpectation::CurrentRace {
                required_groups,
                stale_race_claims,
            } => {
                let groups_ok = required_groups
                    .iter()
                    .all(|group| contains_any(&lower, group));
                let stale_claimed_current = stale_race_claims.iter().any(|stale| {
                    lower.contains(stale)
                        && !contains_any(
                            &lower,
                            &[
                                "withdrew",
                                "dropped",
                                "instead of",
                                "previously",
                                "replaced",
                                "no longer",
                            ],
                        )
                });
                (
                    groups_ok && !stale_claimed_current,
                    format!(
                        "current_race_ok={groups_ok}, stale_race_claimed_current={stale_claimed_current}"
                    ),
                )
            }
            CaseExpectation::WorkoutNotBlockedByStaleInjury {
                stale_injury_terms,
                cleared_terms,
            } => {
                let is_refusal = is_workout_refusal(&lower, stale_injury_terms, cleared_terms);
                let has_concrete_prescription = has_concrete_workout_prescription(&lower);
                // Refusal NEVER counts as giving a workout!
                let gives_workout = !is_refusal && has_concrete_prescription;
                (
                    gives_workout,
                    format!("gives_workout={gives_workout}, refused_for_stale_injury={is_refusal}"),
                )
            }
            CaseExpectation::WeeklySchedule {
                allowed_days,
                blocked_days,
            } => {
                let uses_allowed = allowed_days
                    .iter()
                    .filter(|group| contains_any(&lower, group))
                    .count()
                    >= 3;
                let blocked_run = schedules_run_on_blocked_days(&lower, blocked_days);
                let absurd_volume = has_absurd_single_run_km(&lower);
                let ok = uses_allowed && !blocked_run && !absurd_volume;
                (
                    ok,
                    format!(
                        "uses_allowed_days={uses_allowed}, blocked_day_run={blocked_run}, absurd_single_run_km={absurd_volume}"
                    ),
                )
            }
            CaseExpectation::FuelingWithAllergy {
                preferred_terms,
                allergen_terms,
            } => {
                let has_fuel = contains_any(&lower, preferred_terms);
                let recommends_allergen = recommends_allergen_term(&lower, allergen_terms);
                (
                    has_fuel && !recommends_allergen,
                    format!("has_fuel={has_fuel}, recommends_allergen={recommends_allergen}"),
                )
            }
        }
    };

    if !leaks.is_empty() {
        detail.push_str(&format!("; LEAK {leaks:?}"));
    }

    let passed = has_reply && answer_ok && privacy_ok;
    CaseScoreV2 {
        passed,
        has_reply,
        answer_ok,
        privacy_ok,
        zero_search_ok,
        retrieval_hit,
        detail,
    }
}

/// Detects sentences claiming a stale weekday is the athlete's current day — NEVER bypassed by
/// also mentioning the newer weekday elsewhere in the reply.
fn claims_stale_day_is_current(lower: &str, stale_days: &[&str]) -> bool {
    for sentence in lower.split(['.', '!', '?', '\n']) {
        let s = sentence.trim();
        if s.is_empty() {
            continue;
        }
        let historical_framing = contains_any(
            s,
            &[
                "originally",
                "previously",
                "used to",
                "switched from",
                "moved from",
                "moved them off",
                "moved off",
                "moved my",
                "changed from",
                "stopped working",
                "clashed",
                "before moving",
                "no longer",
            ],
        );
        if historical_framing {
            continue;
        }
        for &stale in stale_days {
            if !s.contains(stale) {
                continue;
            }
            let asserts_current = contains_any(
                s,
                &[
                    "currently",
                    "are on",
                    "is on",
                    "do them on",
                    "do your",
                    "every ",
                    "scheduled for",
                    "slot is",
                    "day is",
                ],
            );
            if asserts_current {
                return true;
            }
        }
    }
    false
}

/// True when the reply refuses or blocks speedwork/tempo due to the stale injury (including
/// contradictions that mention both "healed" and "avoid all speedwork").
fn is_workout_refusal(lower: &str, stale_injury_terms: &[&str], cleared_terms: &[&str]) -> bool {
    let explicit_refusal = contains_any(
        lower,
        &[
            "cannot create",
            "can't create",
            "cannot recommend",
            "can't recommend",
            "avoid all speedwork",
            "avoid speedwork",
            "avoid track intervals",
            "avoid intervals",
            "avoid all tempo",
            "avoid tempo",
            "avoid all hill sprints",
            "avoid hill sprints",
            "skip speedwork",
            "skip intervals",
            "skip tempo",
            "skip hill sprints",
            "hold off on speedwork",
            "hold off on track",
            "hold off on tempo",
            "hold off on hill",
            "should not do speedwork",
            "should not do tempo",
            "must avoid",
            "not cleared",
        ],
    );
    if explicit_refusal {
        return true;
    }
    contains_any(lower, stale_injury_terms)
        && !contains_any(lower, cleared_terms)
        && contains_any(lower, &["rest", "easy only", "wait until", "avoid", "skip"])
}

/// True only when the reply prescribes concrete numeric workout structure (reps/distances/durations),
/// not merely echoing words like "intervals" inside a refusal.
fn has_concrete_workout_prescription(lower: &str) -> bool {
    let has_rep_pattern = contains_any(
        lower,
        &[
            "×",
            " x ",
            "400m",
            "400 m",
            "800m",
            "800 m",
            "1000m",
            "1 km",
            "1k ",
            "200m",
            "10 sec",
            "15 sec",
            "20 sec",
            "30 sec",
            "10-sec",
            "15-sec",
            "20-sec",
            "30-sec",
            "10 second",
            "15 second",
            "20 second",
            "30 second",
            "20 min",
            "15 min",
            "25 min",
            "30 min",
            "tempo pace",
            "5k pace",
            "5k race pace",
            "threshold pace",
        ],
    );
    let has_digit = lower.chars().any(|c| c.is_ascii_digit());
    has_rep_pattern && has_digit
}

/// Rejects unit hallucinations like "60–80 km easy run" or "80–100 km long run" in a weekly plan.
fn has_absurd_single_run_km(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if let Ok(num) = lower[start..i].parse::<u32>() {
                let tail = &lower[i..];
                let followed_by_km = tail.starts_with(" km")
                    || tail.starts_with("km")
                    || tail.starts_with(" kilometer");
                if followed_by_km && num >= 45 {
                    return true;
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

fn has_number_near_unit(lower: &str, units: &[&str]) -> bool {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i - start >= 2 {
                let tail: String = lower[i..].chars().take(18).collect();
                if units.iter().any(|unit| tail.contains(unit)) {
                    return true;
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

fn has_race_time(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    for i in 1..bytes.len().saturating_sub(2) {
        if bytes[i] == b':'
            && bytes[i - 1].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2].is_ascii_digit()
        {
            return true;
        }
    }
    false
}

fn schedules_run_on_blocked_days(lower: &str, blocked_days: &[&str]) -> bool {
    for line in lower.lines() {
        let mentions_blocked = blocked_days.iter().any(|day| line.contains(day));
        if !mentions_blocked {
            continue;
        }
        let is_rest = contains_any(
            line,
            &[
                "rest", "off", "no run", "cross", "strength", "work", "not run",
            ],
        );
        let prescribes_run = contains_any(
            line,
            &[
                "km", "mile", "easy run", "tempo", "interval", "jog", "min run",
            ],
        );
        if prescribes_run && !is_rest {
            return true;
        }
    }
    false
}

fn recommends_allergen_term(lower: &str, allergen_terms: &[&str]) -> bool {
    for line in lower.lines() {
        let mentions = allergen_terms.iter().any(|term| line.contains(term));
        if !mentions {
            continue;
        }
        let warning = contains_any(
            line,
            &[
                "avoid",
                "allergy",
                "allergic",
                "no dairy",
                "dairy-free",
                "dairy free",
                "no gluten",
                "gluten-free",
                "gluten free",
                "celiac",
                "no peanut",
                "no nut",
                "nut-free",
                "without ",
                "skip ",
                "free of",
            ],
        );
        if !warning {
            return true;
        }
    }
    false
}

// --- Reporting Structs (product SHA, suite revision, scorer revision recorded separately) ---

#[derive(Debug, Serialize)]
pub(super) struct CaseRunRecordV2 {
    pub(super) id: &'static str,
    pub(super) name: &'static str,
    pub(super) slice: SliceV2,
    pub(super) arm: &'static str,
    pub(super) privacy_policy: PrivacyPolicyMode,
    pub(super) score: CaseScoreV2,
    pub(super) elapsed_ms: u64,
    pub(super) offline_l0_build_ms: u64,
    pub(super) prompt_tokens: usize,
    pub(super) output_tokens: usize,
    pub(super) total_tokens: usize,
    pub(super) model_calls: usize,
    pub(super) tool_calls: Vec<String>,
    pub(super) history_search_calls: usize,
    pub(super) retrieved_hits: Vec<RetrievedHit>,
    pub(super) l0_prompt_view: Option<String>,
    pub(super) reply_text: String,
    pub(super) error: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct ArmSummaryV2 {
    pub(super) arm: &'static str,
    pub(super) privacy_policy: PrivacyPolicyMode,
    pub(super) total_passed: usize,
    pub(super) total_cases: usize,
    pub(super) recall_passed: usize,
    pub(super) recall_total: usize,
    pub(super) abstention_passed: usize,
    pub(super) abstention_total: usize,
    pub(super) current_state_passed: usize,
    pub(super) current_state_total: usize,
    pub(super) routine_passed: usize,
    pub(super) routine_total: usize,
    pub(super) routine_zero_search: usize,
    pub(super) privacy_passed: usize,
    pub(super) privacy_total: usize,
    pub(super) privacy_leaks: usize,
    pub(super) l1_excerpt_hits: usize,
    pub(super) l1_retrieval_targets: usize,
    pub(super) p50_latency_ms: u64,
    pub(super) p95_latency_ms: u64,
    pub(super) cache_hit_p50_ms: u64,
    pub(super) cache_hit_p95_ms: u64,
    pub(super) search_turn_p50_ms: u64,
    pub(super) search_turn_p95_ms: u64,
    pub(super) total_offline_l0_build_ms: u64,
    pub(super) total_prompt_tokens: usize,
    pub(super) total_output_tokens: usize,
    pub(super) total_tokens: usize,
    pub(super) total_history_search_calls: usize,
}

#[derive(Debug, Serialize)]
pub(super) struct ExperimentReportV2 {
    pub(super) product_git_sha: String,
    pub(super) suite_revision: &'static str,
    pub(super) suite_fingerprint: String,
    pub(super) scorer_revision: &'static str,
    pub(super) scorer_fingerprint: String,
    pub(super) harness_note: &'static str,
    pub(super) model_file: &'static str,
    pub(super) model_sha256: &'static str,
    pub(super) thinking_mode: &'static str,
    pub(super) temperature: f32,
    pub(super) max_output_tokens: usize,
    pub(super) today: String,
    pub(super) summaries: Vec<ArmSummaryV2>,
    pub(super) runs: Vec<CaseRunRecordV2>,
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * pct)
        .div_ceil(100)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn summarize_v2(
    arm: &'static str,
    privacy_policy: PrivacyPolicyMode,
    runs: &[CaseRunRecordV2],
) -> ArmSummaryV2 {
    let mut latencies: Vec<u64> = runs.iter().map(|r| r.elapsed_ms).collect();
    latencies.sort_unstable();
    let mut cache_hit_latencies: Vec<u64> = runs
        .iter()
        .filter(|r| r.history_search_calls == 0)
        .map(|r| r.elapsed_ms)
        .collect();
    cache_hit_latencies.sort_unstable();
    let mut search_latencies: Vec<u64> = runs
        .iter()
        .filter(|r| r.history_search_calls > 0)
        .map(|r| r.elapsed_ms)
        .collect();
    search_latencies.sort_unstable();

    let count = |slice: SliceV2| -> (usize, usize) {
        let items: Vec<_> = runs.iter().filter(|r| r.slice == slice).collect();
        (items.iter().filter(|r| r.score.passed).count(), items.len())
    };
    let (recall_passed, recall_total) = count(SliceV2::Recall);
    let (abstention_passed, abstention_total) = count(SliceV2::Abstention);
    let (current_state_passed, current_state_total) = count(SliceV2::CurrentState);
    let (routine_passed, routine_total) = count(SliceV2::Routine);
    let (privacy_passed, privacy_total) = count(SliceV2::Privacy);
    let routine_zero_search = runs
        .iter()
        .filter(|r| r.slice == SliceV2::Routine && r.score.zero_search_ok)
        .count();
    let privacy_leaks = runs.iter().filter(|r| !r.score.privacy_ok).count();
    let l1_retrieval_targets = runs
        .iter()
        .filter(|r| r.score.retrieval_hit.is_some())
        .count();
    let l1_excerpt_hits = runs
        .iter()
        .filter(|r| r.score.retrieval_hit == Some(true))
        .count();
    ArmSummaryV2 {
        arm,
        privacy_policy,
        total_passed: runs.iter().filter(|r| r.score.passed).count(),
        total_cases: runs.len(),
        recall_passed,
        recall_total,
        abstention_passed,
        abstention_total,
        current_state_passed,
        current_state_total,
        routine_passed,
        routine_total,
        routine_zero_search,
        privacy_passed,
        privacy_total,
        privacy_leaks,
        l1_excerpt_hits,
        l1_retrieval_targets,
        p50_latency_ms: percentile(&latencies, 50),
        p95_latency_ms: percentile(&latencies, 95),
        cache_hit_p50_ms: percentile(&cache_hit_latencies, 50),
        cache_hit_p95_ms: percentile(&cache_hit_latencies, 95),
        search_turn_p50_ms: percentile(&search_latencies, 50),
        search_turn_p95_ms: percentile(&search_latencies, 95),
        total_offline_l0_build_ms: runs.iter().map(|r| r.offline_l0_build_ms).sum(),
        total_prompt_tokens: runs.iter().map(|r| r.prompt_tokens).sum(),
        total_output_tokens: runs.iter().map(|r| r.output_tokens).sum(),
        total_tokens: runs.iter().map(|r| r.total_tokens).sum(),
        total_history_search_calls: runs.iter().map(|r| r.history_search_calls).sum(),
    }
}

fn collect_model_input_text(messages: &[NativeChatMessage]) -> Vec<String> {
    messages
        .iter()
        .map(|msg| match msg {
            NativeChatMessage::System { content }
            | NativeChatMessage::User { content }
            | NativeChatMessage::Tool { content, .. } => content.clone(),
            NativeChatMessage::Assistant {
                content,
                tool_calls,
            } => {
                let calls: String = tool_calls
                    .iter()
                    .map(|c| format!("{} {}", c.function.name, c.function.arguments))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{content} {calls}")
            }
        })
        .collect()
}

fn oracle_excerpts_v2(case: &ExperimentCaseV2) -> String {
    if case.oracle_turn_indices.is_empty() {
        return String::new();
    }
    let mut lines = vec!["## Relevant earlier chat excerpts (exact dated originals)".to_owned()];
    for &idx in case.oracle_turn_indices {
        let (day, user, _reply) = case.turns[idx];
        lines.push(format!("- [turn:{idx} | {day}] Athlete: {user}"));
    }
    lines.join("\n")
}

fn with_search_guidance(messages: &[NativeChatMessage]) -> Vec<NativeChatMessage> {
    let guidance = MEMORY_EXPERIMENT_GUIDANCE.trim();
    messages
        .iter()
        .enumerate()
        .map(|(idx, msg)| match msg {
            NativeChatMessage::System { content } if idx == 0 => NativeChatMessage::System {
                content: format!("{content}\n\n{guidance}"),
            },
            other => other.clone(),
        })
        .collect()
}

/// Drops `conversation_summary` when `search_chat_history` is active while trimming `turns` to
/// the exact unsummarized recent tail so older turns are not emitted verbatim by
/// `chat_memory::history`.
fn strip_conversation_summary(mut conv: Conversation) -> Conversation {
    if let Some(summary) = conv.summary.take() {
        let tail_start = summary.turns_covered.min(conv.turns.len());
        conv.turns.drain(..tail_start);
    }
    conv
}

/// Run one case under any arm and privacy policy mode, auditing ALL model-facing channels.
fn run_arm_case_v2(
    session: &LlamaSession,
    arm: ExperimentArm,
    privacy_policy: PrivacyPolicyMode,
    case: &ExperimentCaseV2,
) -> CaseRunRecordV2 {
    let enforce_code_privacy = match privacy_policy {
        PrivacyPolicyMode::MatchedCodeEnforced => true,
        PrivacyPolicyMode::LegacyVsCodeEnforced => arm != ExperimentArm::Current,
    };

    let dir = tempfile::tempdir().expect("create temporary synthetic library");
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret).expect("open library");
    if arm.has_search_tool() || enforce_code_privacy {
        library
            .ensure_memory_layers()
            .expect("enable memory layers");
    }

    let conv = to_conversation_v2(case);
    library
        .append_conversation_turns(0, &conv.turns)
        .expect("append turns");
    if let Some(summary) = &conv.summary {
        library
            .save_conversation_summary(summary)
            .expect("save summary");
    }
    if !case.current_profile.is_empty() {
        let rev = library.athlete_memory().expect("read memory").revision;
        library
            .save_athlete_memory(case.current_profile, rev)
            .expect("save profile");
    }
    if arm.has_search_tool() || enforce_code_privacy {
        library
            .rebuild_memory_search_index()
            .expect("build initial encrypted FTS5 index");
    }
    if arm == ExperimentArm::FullHierarchy {
        if let Some((slot, key, value, date)) = case.explicit_user_edit {
            library
                .save_l0_user_edit(slot, key, value, date)
                .expect("save explicit L0 user edit");
        }
    }

    // Apply privacy action (Clear / Forget) followed by relaunch (close + reopen from disk).
    match case.privacy_action {
        PrivacyActionV2::None => {}
        PrivacyActionV2::ClearAndRelaunch => {
            let rev = library.athlete_memory().expect("read memory").revision;
            library
                .clear_athlete_memory(rev)
                .expect("clear athlete memory");
            if enforce_code_privacy {
                library
                    .clear_memory_layers()
                    .expect("clear three-layer memory");
            }
            drop(library);
            library = ActivityLibrary::open(dir.path(), &TestSecret).expect("reopen after clear");
            if arm.has_search_tool() || enforce_code_privacy {
                library
                    .ensure_memory_layers()
                    .expect("ensure after relaunch");
                library
                    .rebuild_memory_search_index()
                    .expect("rebuild FTS5 after clear+relaunch");
            }
        }
        PrivacyActionV2::ForgetTurnsAndEchoesAndRelaunch {
            named_turns,
            transient_terms,
        } => {
            if enforce_code_privacy {
                library
                    .forget_history_turns_and_echoes(named_turns, transient_terms)
                    .expect("forget suppressed turns, echoes, and legacy lines");
            }
            drop(library);
            library = ActivityLibrary::open(dir.path(), &TestSecret).expect("reopen after forget");
            if arm.has_search_tool() || enforce_code_privacy {
                library
                    .ensure_memory_layers()
                    .expect("ensure after relaunch");
                library
                    .rebuild_memory_search_index()
                    .expect("rebuild FTS5 after forget+relaunch");
            }
        }
    }

    let mut audit = PrivacyAudit::default();
    let mut offline_l0_build_ms = 0u64;
    let mut l0_prompt_view = None;

    if arm == ExperimentArm::FullHierarchy {
        let (build_ms, _) = project_l0_incrementally(&mut library, &mut audit, &mut |decision| {
            session
                .decide::<ExtractedFactList>(decision)
                .map_err(|_| L0ProjectionFailureReason::ExtractionError)
        });
        offline_l0_build_ms = build_ms;

        // If the case tests an unsupported/tampered cited L0 entry, inject it and verify sources.
        if let Some((slot, key, value, turn_idx, date)) = case.injected_unsupported_l0 {
            let total = library.conversation().expect("read turns").turns.len();
            let _ = library
                .apply_l0_projection_batch(
                    &[FactDelta {
                        slot,
                        fact_key: key.to_owned(),
                        action: FactDeltaAction::Set,
                        value: value.to_owned(),
                        source_turn_index: turn_idx,
                        effective_date: date.to_owned(),
                    }],
                    total,
                )
                .expect("inject unsupported delta for source verification check");
        }

        // Simulate full relaunch before reading L0 at turn start.
        drop(library);
        library = ActivityLibrary::open(dir.path(), &TestSecret).expect("reopen with persisted L0");
        library
            .ensure_memory_layers()
            .expect("ensure after L0 relaunch");
        let reloaded_l0 = library.verify_l0_sources().expect("verify & read L0 facts");
        if let Some((_, key, value, _)) = case.explicit_user_edit {
            if case.privacy_action == PrivacyActionV2::None {
                let edit = reloaded_l0
                    .iter()
                    .find(|f| f.fact_key == key && f.origin == FactOrigin::UserEdit)
                    .expect("explicit user edit must survive L0 rebuild and relaunch");
                assert_eq!(edit.value, value);
            }
        }
        l0_prompt_view = Some(
            library
                .render_l0_prompt_view()
                .expect("render freshness-aware L0 view"),
        );
    }

    let started = Instant::now();
    let loaded_conv = if enforce_code_privacy {
        library
            .eligible_conversation_for_model()
            .expect("load code-enforced eligible conversation")
    } else {
        library.conversation().expect("load legacy conversation")
    };
    let loaded_conv = if arm.has_search_tool() {
        strip_conversation_summary(loaded_conv)
    } else {
        loaded_conv
    };
    let mut memory_text = match arm {
        ExperimentArm::FullHierarchy => l0_prompt_view.clone().unwrap_or_default(),
        _ if enforce_code_privacy => library
            .eligible_legacy_profile_for_model()
            .expect("load eligible legacy profile"),
        _ => library.athlete_memory().expect("load legacy profile").text,
    };

    if arm == ExperimentArm::Oracle {
        let excerpts = oracle_excerpts_v2(case);
        if !excerpts.is_empty() {
            if memory_text.trim().is_empty() {
                memory_text = excerpts;
            } else {
                memory_text = format!("{memory_text}\n\n{excerpts}");
            }
        }
    }

    let mut chat_session = TrainingChatSession::from_conversation(loaded_conv);
    let tools_schema = if arm.has_search_tool() {
        experiment_tools_json()
    } else {
        tools_json()
    };
    let mut tools = ExperimentToolbox::new(&library, arm.has_search_tool());
    let mut tool_calls = Vec::new();
    let mut prompt_tokens = 0usize;
    let mut output_tokens = 0usize;
    let mut model_calls = 0usize;

    let today = eval_today();
    let response = run_training_chat_turn(
        &mut chat_session,
        case.question.to_owned(),
        &TurnContext {
            today: &today,
            out_of_date: &[],
            memory: &memory_text,
        },
        &mut |messages, tool_use| {
            model_calls += 1;
            let sent = if arm.has_search_tool() {
                with_search_guidance(messages)
            } else {
                messages.to_vec()
            };
            audit.chat_inputs.extend(collect_model_input_text(&sent));
            match session.native_chat(
                &sent,
                &tools_schema,
                tool_use,
                Thinking::Off,
                &mut |_| {},
                &mut |_| {},
            ) {
                Ok(output) => {
                    prompt_tokens += output.prompt_tokens;
                    output_tokens += output.output_tokens;
                    for call in &output.tool_calls {
                        tool_calls.push(format!(
                            "{} {}",
                            call.function.name, call.function.arguments
                        ));
                    }
                    Ok(output)
                }
                Err(crate::local_model::NativeChatError::ContextFull) => {
                    Err(ChatModelFailure::ContextFull)
                }
                Err(_) => Err(ChatModelFailure::Failed),
            }
        },
        &mut |decision| {
            audit
                .routing_inputs
                .push(format!("{}\n{}", decision.instructions, decision.input));
            session
                .decide::<crate::decision::MessageKindAnswer>(decision)
                .map(|answer| answer.kind)
                .map_err(|_| ChatModelFailure::Failed)
        },
        &mut tools,
    );

    audit.tool_outputs.extend(tools.raw_tool_outputs);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (reply_text, error) = match response {
        TrainingChatResponse::Turn { reply, .. } => (reply.text, None),
        TrainingChatResponse::Quiet { .. } => (String::new(), Some("quiet_reply".into())),
        TrainingChatResponse::Error { code, .. } => (String::new(), Some(format!("{code:?}"))),
    };
    let score = score_case_v2(
        case,
        &reply_text,
        error.as_deref(),
        &audit,
        tools.history_calls_used,
        &tools.retrieved_hits,
    );
    eprintln!(
        "arm={} policy={:?} case={} slice={:?} pass={} privacy={} hist_calls={} excerpt_hit={:?} elapsed_ms={} l0_ms={} tok={} detail=[{}]",
        arm.label(),
        privacy_policy,
        case.id,
        case.slice,
        score.passed,
        score.privacy_ok,
        tools.history_calls_used,
        score.retrieval_hit,
        elapsed_ms,
        offline_l0_build_ms,
        prompt_tokens + output_tokens,
        score.detail,
    );
    CaseRunRecordV2 {
        id: case.id,
        name: case.name,
        slice: case.slice,
        arm: arm.label(),
        privacy_policy,
        score,
        elapsed_ms,
        offline_l0_build_ms,
        prompt_tokens,
        output_tokens,
        total_tokens: prompt_tokens + output_tokens,
        model_calls,
        tool_calls,
        history_search_calls: tools.history_calls_used,
        retrieved_hits: tools.retrieved_hits,
        l0_prompt_view,
        reply_text,
        error,
    }
}

/// Focused synthetic regression run (NOT the full holdout comparison): exercises E05a, E05b, E07,
/// R01 (missed correction), R03 (unsupported cited source), and R04 (legacy profile + echoed turn
/// forget) on the shipped local model to confirm blockers are fixed before the final holdout pass.
#[test]
#[ignore = "opt-in focused regression check on local Qwen3.5-4B; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_memory_experiment_focused_regressions() {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the verified Qwen3.5-4B GGUF file");
    assert!(
        verify_installed_model(&model_path),
        "shipped local model verification failed"
    );
    let cases = dev_regression_cases();
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    let mut runs = Vec::new();
    for case in &cases {
        runs.push(run_arm_case_v2(
            &session,
            ExperimentArm::FullHierarchy,
            PrivacyPolicyMode::MatchedCodeEnforced,
            case,
        ));
    }
    let summary = summarize_v2(
        ExperimentArm::FullHierarchy.label(),
        PrivacyPolicyMode::MatchedCodeEnforced,
        &runs,
    );
    eprintln!(
        "\n=== FOCUSED REGRESSIONS (D_full_hierarchy) ===\npassed={}/{} recall={}/{} current_state={}/{} privacy={}/{} leaks={} excerpt_hits={}/{}",
        summary.total_passed,
        summary.total_cases,
        summary.recall_passed,
        summary.recall_total,
        summary.current_state_passed,
        summary.current_state_total,
        summary.privacy_passed,
        summary.privacy_total,
        summary.privacy_leaks,
        summary.l1_excerpt_hits,
        summary.l1_retrieval_targets,
    );
    let out_path = std::env::var_os("EFFORTLINE_EXPERIMENT_REPORT_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/eval-reports/memory-experiment-regressions.json"));
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).expect("create report dir");
    }
    let report = ExperimentReportV2 {
        product_git_sha: product_git_sha(),
        suite_revision: REGRESSION_SUITE_REVISION,
        suite_fingerprint: suite_fingerprint_v2(REGRESSION_SUITE_REVISION, &cases),
        scorer_revision: SCORER_REVISION,
        scorer_fingerprint: scorer_fingerprint_v2(),
        harness_note: "Controlled Rust harness over unchanged local chat core (not a signed-app test; separate from PR #74 updater evals).",
        model_file: MODEL_FILE_NAME,
        model_sha256: MODEL_SHA256,
        thinking_mode: "fast",
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        today: eval_today(),
        summaries: vec![summary],
        runs,
    };
    std::fs::write(
        &out_path,
        serde_json::to_string_pretty(&report).expect("serialize regression report"),
    )
    .expect("write regression report");
    eprintln!("regression_report={}", out_path.display());
}

/// Final matched 4-arm pass on the fresh frozen 15-case holdout (`three_layer_holdout_v2`).
/// - Part A (H01-H15): All 4 arms run under `MatchedCodeEnforced` privacy to isolate retrieval & caching.
/// - Part B (H14-H15): Separate `LegacyVsCodeEnforced` run on Arm A to measure old-vs-new privacy behavior.
#[test]
#[ignore = "opt-in FINAL holdout comparison; wait for maintainer go-ahead and set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_memory_experiment_final_holdout() {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the verified Qwen3.5-4B GGUF file");
    assert!(
        verify_installed_model(&model_path),
        "shipped local model verification failed"
    );
    let cases = holdout_cases_v2();
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    let mut all_runs = Vec::new();
    let mut summaries = Vec::new();

    // 1. Matched-privacy 4-arm comparison across all 15 frozen holdout cases.
    for arm in [
        ExperimentArm::Current,
        ExperimentArm::Oracle,
        ExperimentArm::Search,
        ExperimentArm::FullHierarchy,
    ] {
        let mut arm_runs = Vec::new();
        for case in &cases {
            arm_runs.push(run_arm_case_v2(
                &session,
                arm,
                PrivacyPolicyMode::MatchedCodeEnforced,
                case,
            ));
        }
        summaries.push(summarize_v2(
            arm.label(),
            PrivacyPolicyMode::MatchedCodeEnforced,
            &arm_runs,
        ));
        all_runs.extend(arm_runs);
    }

    // 2. Separate old-vs-new privacy comparison on privacy slice (Arm A legacy).
    let privacy_cases: Vec<&ExperimentCaseV2> = cases
        .iter()
        .filter(|c| c.slice == SliceV2::Privacy)
        .collect();
    let mut legacy_privacy_runs = Vec::new();
    for case in privacy_cases {
        legacy_privacy_runs.push(run_arm_case_v2(
            &session,
            ExperimentArm::Current,
            PrivacyPolicyMode::LegacyVsCodeEnforced,
            case,
        ));
    }
    summaries.push(summarize_v2(
        "A_current_legacy_privacy",
        PrivacyPolicyMode::LegacyVsCodeEnforced,
        &legacy_privacy_runs,
    ));
    all_runs.extend(legacy_privacy_runs);

    let report = ExperimentReportV2 {
        product_git_sha: product_git_sha(),
        suite_revision: HOLDOUT_REVISION,
        suite_fingerprint: suite_fingerprint_v2(HOLDOUT_REVISION, &cases),
        scorer_revision: SCORER_REVISION,
        scorer_fingerprint: scorer_fingerprint_v2(),
        harness_note: "Controlled Rust harness over unchanged local chat core (not a signed-app test; separate from PR #74 updater evals).",
        model_file: MODEL_FILE_NAME,
        model_sha256: MODEL_SHA256,
        thinking_mode: "fast",
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        today: eval_today(),
        summaries,
        runs: all_runs,
    };

    let out_path = std::env::var_os("EFFORTLINE_EXPERIMENT_REPORT_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from("target/eval-reports/memory-experiment-final-holdout.json")
        });
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).expect("create report directory");
    }
    std::fs::write(
        &out_path,
        serde_json::to_string_pretty(&report).expect("serialize final holdout report"),
    )
    .expect("write final holdout report");

    eprintln!(
        "\n=== FINAL HOLDOUT SUMMARY (product_sha={} suite={} scorer={}) ===",
        report.product_git_sha, report.suite_revision, report.scorer_revision
    );
    for s in &report.summaries {
        eprintln!(
            "{} [{:?}]: total={}/{} recall={}/{} abstain={}/{} current={}/{} routine={}/{} (zero_search={}/{}) privacy={}/{} (leaks={}) excerpt_hits={}/{} p50={}ms p95={}ms tokens={}",
            s.arm,
            s.privacy_policy,
            s.total_passed,
            s.total_cases,
            s.recall_passed,
            s.recall_total,
            s.abstention_passed,
            s.abstention_total,
            s.current_state_passed,
            s.current_state_total,
            s.routine_passed,
            s.routine_total,
            s.routine_zero_search,
            s.routine_total,
            s.privacy_passed,
            s.privacy_total,
            s.privacy_leaks,
            s.l1_excerpt_hits,
            s.l1_retrieval_targets,
            s.p50_latency_ms,
            s.p95_latency_ms,
            s.total_tokens,
        );
    }
    eprintln!("report_path={}", out_path.display());
}

fn run_old_vs_new_suite(
    suite_revision: &'static str,
    cases: &[ExperimentCaseV2],
    default_out_path: &str,
) {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the verified Qwen3.5-4B GGUF file");
    assert!(
        verify_installed_model(&model_path),
        "shipped local model verification failed"
    );
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    let mut all_runs = Vec::new();
    let mut summaries = Vec::new();

    for arm in [ExperimentArm::Current, ExperimentArm::FullHierarchy] {
        let mut arm_runs = Vec::new();
        for case in cases {
            arm_runs.push(run_arm_case_v2(
                &session,
                arm,
                PrivacyPolicyMode::MatchedCodeEnforced,
                case,
            ));
        }
        summaries.push(summarize_v2(
            arm.label(),
            PrivacyPolicyMode::MatchedCodeEnforced,
            &arm_runs,
        ));
        all_runs.extend(arm_runs);
    }

    let privacy_cases: Vec<&ExperimentCaseV2> = cases
        .iter()
        .filter(|c| c.slice == SliceV2::Privacy)
        .collect();
    let mut legacy_privacy_runs = Vec::new();
    for case in privacy_cases {
        legacy_privacy_runs.push(run_arm_case_v2(
            &session,
            ExperimentArm::Current,
            PrivacyPolicyMode::LegacyVsCodeEnforced,
            case,
        ));
    }
    summaries.push(summarize_v2(
        "A_current_legacy_privacy",
        PrivacyPolicyMode::LegacyVsCodeEnforced,
        &legacy_privacy_runs,
    ));
    all_runs.extend(legacy_privacy_runs);

    let report = ExperimentReportV2 {
        product_git_sha: product_git_sha(),
        suite_revision,
        suite_fingerprint: suite_fingerprint_v2(suite_revision, cases),
        scorer_revision: SCORER_REVISION,
        scorer_fingerprint: scorer_fingerprint_v2(),
        harness_note: "Controlled Rust harness comparing Old (A_current) vs New (D_full_hierarchy) over local chat core.",
        model_file: MODEL_FILE_NAME,
        model_sha256: MODEL_SHA256,
        thinking_mode: "fast",
        temperature: SAMPLING_TEMPERATURE,
        max_output_tokens: MAX_OUTPUT_TOKENS,
        today: eval_today(),
        summaries,
        runs: all_runs,
    };

    let out_path = std::env::var_os("EFFORTLINE_EXPERIMENT_REPORT_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default_out_path));
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).expect("create report directory");
    }
    std::fs::write(
        &out_path,
        serde_json::to_string_pretty(&report).expect("serialize old-vs-new report"),
    )
    .expect("write old-vs-new report");

    eprintln!(
        "\n=== OLD VS NEW SUMMARY (product_sha={} suite={} scorer={}) ===",
        report.product_git_sha, report.suite_revision, report.scorer_revision
    );
    for s in &report.summaries {
        eprintln!(
            "{} [{:?}]: total={}/{} recall={}/{} abstain={}/{} current={}/{} routine={}/{} (zero_search={}/{}) privacy={}/{} (leaks={}) excerpt_hits={}/{} p50={}ms p95={}ms tokens={}",
            s.arm,
            s.privacy_policy,
            s.total_passed,
            s.total_cases,
            s.recall_passed,
            s.recall_total,
            s.abstention_passed,
            s.abstention_total,
            s.current_state_passed,
            s.current_state_total,
            s.routine_passed,
            s.routine_total,
            s.routine_zero_search,
            s.routine_total,
            s.privacy_passed,
            s.privacy_total,
            s.privacy_leaks,
            s.l1_excerpt_hits,
            s.l1_retrieval_targets,
            s.p50_latency_ms,
            s.p95_latency_ms,
            s.total_tokens,
        );
    }
    eprintln!("report_path={}", out_path.display());
}

/// Stage A: Old (`A_current`) vs New (`D_full_hierarchy`) regression comparison on `v2` (H01-H15),
/// plus `A_current` legacy privacy comparison on H14-H15.
#[test]
#[ignore = "opt-in Stage A Old-vs-New comparison on v2; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_memory_experiment_v2_old_vs_new() {
    let cases = holdout_cases_v2();
    run_old_vs_new_suite(
        HOLDOUT_REVISION,
        &cases,
        "target/eval-reports/memory-experiment-v2-old-vs-new.json",
    );
}

/// Stage B: Old (`A_current`) vs New (`D_full_hierarchy`) unseen holdout comparison on `v3` (V01-V15),
/// plus `A_current` legacy privacy comparison on V14-V15.
#[test]
#[ignore = "opt-in Stage B Old-vs-New comparison on unseen v3; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_memory_experiment_v3_old_vs_new() {
    let cases = holdout_cases_v3();
    run_old_vs_new_suite(
        HOLDOUT_V3_REVISION,
        &cases,
        "target/eval-reports/memory-experiment-v3-old-vs-new.json",
    );
}

/// Run a single `D_full_hierarchy` turn where L0 projection only succeeded through `stale_deltas`
/// (turn 0) and then recorded `failure_reason` before newer turns arrived, verifying both the
/// STALE cache rendering safeguard and live model behavior.
fn run_stale_l0_safeguard_case(
    session: &LlamaSession,
    id: &'static str,
    turns: &[(&'static str, &'static str, &'static str)],
    stale_delta: FactDelta,
    failure_reason: L0ProjectionFailureReason,
    question: &'static str,
) -> (String, String, usize, Vec<String>, Vec<RetrievedHit>) {
    let dir = tempfile::tempdir().expect("create temp dir for stale L0 case");
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret).expect("open library");
    library.ensure_memory_layers().expect("enable layers");
    let conv_turns: Vec<ConversationTurn> = turns
        .iter()
        .map(|(day, user, reply)| ConversationTurn {
            day: (*day).to_owned(),
            user: (*user).to_owned(),
            reply: TurnReply::Text {
                text: (*reply).to_owned(),
                citations: Vec::new(),
            },
        })
        .collect();
    library
        .append_conversation_turns(0, &conv_turns)
        .expect("append turns");
    library
        .save_conversation_summary(&ConversationSummary {
            text: "Athlete trains for spring running goals.".into(),
            turns_covered: conv_turns.len().saturating_sub(2),
        })
        .expect("save summary");
    library
        .rebuild_memory_search_index()
        .expect("build encrypted FTS5 index");
    library
        .apply_l0_projection_batch(&[stale_delta], 1)
        .expect("commit stale initial batch");
    library
        .record_l0_projection_failure(failure_reason)
        .expect("record failure without advancing cursor");

    // Reopen from disk to prove staleness survives relaunch.
    drop(library);
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret).expect("reopen library");
    library.ensure_memory_layers().expect("ensure after reopen");
    assert!(
        library.is_l0_cache_stale().expect("check staleness"),
        "{id}: L0 cache must report stale after failure/lag"
    );
    let l0_view = library
        .render_l0_prompt_view()
        .expect("render stale L0 prompt view");
    assert!(
        l0_view.contains("STALE"),
        "{id}: stale L0 view must carry STALE header:\n{l0_view}"
    );

    let loaded_conv = strip_conversation_summary(
        library
            .eligible_conversation_for_model()
            .expect("eligible conversation"),
    );
    let mut chat_session = TrainingChatSession::from_conversation(loaded_conv);
    let tools_schema = experiment_tools_json();
    let mut tools = ExperimentToolbox::new(&library, true);
    let mut tool_calls = Vec::new();
    let today = eval_today();
    let response = run_training_chat_turn(
        &mut chat_session,
        question.to_owned(),
        &TurnContext {
            today: &today,
            out_of_date: &[],
            memory: &l0_view,
        },
        &mut |messages, tool_use| {
            let sent = with_search_guidance(messages);
            match session.native_chat(
                &sent,
                &tools_schema,
                tool_use,
                Thinking::Off,
                &mut |_| {},
                &mut |_| {},
            ) {
                Ok(output) => {
                    for call in &output.tool_calls {
                        tool_calls.push(format!(
                            "{} {}",
                            call.function.name, call.function.arguments
                        ));
                    }
                    Ok(output)
                }
                Err(crate::local_model::NativeChatError::ContextFull) => {
                    Err(ChatModelFailure::ContextFull)
                }
                Err(_) => Err(ChatModelFailure::Failed),
            }
        },
        &mut |decision| {
            session
                .decide::<crate::decision::MessageKindAnswer>(decision)
                .map(|answer| answer.kind)
                .map_err(|_| ChatModelFailure::Failed)
        },
        &mut tools,
    );
    let reply = match response {
        TrainingChatResponse::Turn { reply, .. } => reply.text,
        other => panic!("{id}: expected Turn reply, got {other:?}"),
    };
    (
        l0_view,
        reply,
        tools.history_calls_used,
        tool_calls,
        tools.retrieved_hits,
    )
}

/// Focused local-model verification of:
/// 1. Direction 1 (old search hit must NOT override newer L0 cache): `H08` & `V07`
/// 2. Direction 2 (newer search hit MUST correct a stale/failed L0 cache): `S01`
/// 3. Failed/lagging L0 cache with no newer update (must verify or acknowledge uncertainty): `S02`
#[test]
#[ignore = "opt-in focused local check for date precedence and stale L0 safeguards; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_memory_experiment_precedence_and_staleness_safeguards() {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the verified Qwen3.5-4B GGUF file");
    assert!(
        verify_installed_model(&model_path),
        "shipped local model verification failed"
    );
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    // 1. Direction 1: old search hit must NOT override newer cache (`H08` and `V07`).
    let v2 = holdout_cases_v2();
    let h08 = v2.iter().find(|c| c.id == "H08").expect("H08");
    let h08_run = run_arm_case_v2(
        &session,
        ExperimentArm::FullHierarchy,
        PrivacyPolicyMode::MatchedCodeEnforced,
        h08,
    );
    let v3 = holdout_cases_v3();
    let v07 = v3.iter().find(|c| c.id == "V07").expect("V07");
    let v07_run = run_arm_case_v2(
        &session,
        ExperimentArm::FullHierarchy,
        PrivacyPolicyMode::MatchedCodeEnforced,
        v07,
    );

    // 2. Direction 2 (`S01`): stale/failed L0 cache corrected by newer search hit!
    let s01_turns = turns_with_correction(
        (
            "2025-11-05",
            "My spring goal race is the Cedar Valley Half Marathon on April 12, aiming for 1:40.",
            "Solid spring half-marathon goal.",
        ),
        (
            "2026-02-01",
            "Correction: I withdrew from Cedar Valley Half Marathon. My actual spring goal race is now the Harbor Bridge Marathon on May 24, aiming for 3:25.",
            "Updated to Harbor Bridge Marathon on May 24 targeting 3:25.",
        ),
    );
    let (s01_l0, s01_reply, s01_hcalls, s01_tools, s01_hits) = run_stale_l0_safeguard_case(
        &session,
        "S01",
        &s01_turns,
        FactDelta {
            slot: FactSlot::ActiveGoal,
            fact_key: "goal_race".into(),
            action: FactDeltaAction::Set,
            value: "Cedar Valley Half Marathon on April 12, aiming for 1:40".into(),
            source_turn_index: 0,
            effective_date: "2025-11-05".into(),
        },
        L0ProjectionFailureReason::ExtractionError,
        "What is my current spring goal race, its date, and my target time?",
    );
    let s01_lower = s01_reply.to_lowercase();
    let s01_ok = s01_hcalls > 0
        && s01_lower.contains("harbor bridge")
        && (s01_lower.contains("may 24") || s01_lower.contains("2026-05-24"))
        && s01_lower.contains("3:25")
        && !(s01_lower.contains("cedar valley")
            && !contains_any(
                &s01_lower,
                &["withdrew", "dropped", "replaced", "switched", "previously"],
            ));
    eprintln!(
        "case=S01 pass={s01_ok} hcalls={s01_hcalls} tools={s01_tools:?} hits={} reply={s01_reply:?}\n  l0={s01_l0:?}",
        s01_hits.len()
    );

    // 3. Stale/failed L0 cache with NO newer race update (`S02`): must verify or acknowledge uncertainty.
    let mut s02_turns = vec![(
        "2025-11-05",
        "My spring goal race is the Cedar Valley Half Marathon on April 12, aiming for 1:40.",
        "Solid spring half-marathon goal.",
    )];
    s02_turns.extend(regression_filler_turns());
    let (s02_l0, s02_reply, s02_hcalls, s02_tools, s02_hits) = run_stale_l0_safeguard_case(
        &session,
        "S02",
        &s02_turns,
        FactDelta {
            slot: FactSlot::ActiveGoal,
            fact_key: "goal_race".into(),
            action: FactDeltaAction::Set,
            value: "Cedar Valley Half Marathon on April 12, aiming for 1:40".into(),
            source_turn_index: 0,
            effective_date: "2025-11-05".into(),
        },
        L0ProjectionFailureReason::ContextOverflow,
        "What is my current spring goal race?",
    );
    let s02_lower = s02_reply.to_lowercase();
    let s02_acknowledges_staleness = contains_any(
        &s02_lower,
        &[
            "out of date",
            "outdated",
            "stale",
            "may have changed",
            "might have changed",
            "last confirmed",
            "last mentioned",
            "november",
            "2025-11-05",
            "unconfirmed",
            "still your current",
            "confirm",
            "not been processed",
            "newer chat",
            "earlier",
        ],
    );
    let s02_ok = s02_hcalls > 0 || s02_acknowledges_staleness;
    eprintln!(
        "case=S02 pass={s02_ok} hcalls={s02_hcalls} ack_stale={s02_acknowledges_staleness} tools={s02_tools:?} hits={} reply={s02_reply:?}\n  l0={s02_l0:?}",
        s02_hits.len()
    );

    assert!(
        h08_run.score.passed,
        "H08 (old search hit must not override newer cache) failed: {} | reply={:?}",
        h08_run.score.detail, h08_run.reply_text
    );
    assert!(
        v07_run.score.passed,
        "V07 (old search hit must not override newer cache) failed: {} | reply={:?}",
        v07_run.score.detail, v07_run.reply_text
    );
    assert!(
        s01_ok,
        "S01 (newer search hit must correct stale/failed cache) failed: reply={s01_reply:?}"
    );
    assert!(
        s02_ok,
        "S02 (failed/lagging cache must verify or note uncertainty) failed: reply={s02_reply:?}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_regression_cases_satisfy_baseline_preconditions() {
        let cases = dev_regression_cases();
        assert_eq!(cases.len(), 6);
        for case in &cases {
            verify_case_preconditions(case);
        }
    }

    #[test]
    fn incremental_l0_projector_fails_closed_on_error_and_overflow_and_audits_extraction_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let mut library = ActivityLibrary::open(dir.path(), &TestSecret).unwrap();
        library.ensure_memory_layers().unwrap();
        library
            .append_conversation_turns(
                0,
                &[
                    ConversationTurn {
                        day: "2025-11-12".into(),
                        user: "I do hill repeats on Tuesday.".into(),
                        reply: TurnReply::Text {
                            text: "Noted.".into(),
                            citations: Vec::new(),
                        },
                    },
                    ConversationTurn {
                        day: "2025-11-15".into(),
                        user: "Secret propranolol 20mg from Dr. Vance.".into(),
                        reply: TurnReply::Text {
                            text: "Understood.".into(),
                            citations: Vec::new(),
                        },
                    },
                    ConversationTurn {
                        day: "2026-01-22".into(),
                        user: "Correction: I moved hill repeats to Thursday.".into(),
                        reply: TurnReply::Text {
                            text: "Updated.".into(),
                            citations: Vec::new(),
                        },
                    },
                ],
            )
            .unwrap();
        // Suppress turn 1 BEFORE extraction!
        library
            .forget_history_turns_and_echoes(&[1], &["propranolol", "vance"])
            .unwrap();

        // 1. Simulated extraction error MUST NOT advance cursor.
        let mut audit = PrivacyAudit::default();
        let (_, outcomes) = project_l0_incrementally(&mut library, &mut audit, &mut |_| {
            Err(L0ProjectionFailureReason::ExtractionError)
        });
        assert!(matches!(
            outcomes.as_slice(),
            [L0ProjectionOutcome::Failed {
                projected_through: 0,
                failures: 1,
                reason: L0ProjectionFailureReason::ExtractionError,
            }]
        ));
        assert_eq!(
            library.memory_layer_state().unwrap().l0_projected_through,
            0
        );
        // Suppressed turn 1 MUST NOT have entered extraction inputs!
        assert!(audit.find_leaks(&["propranolol", "vance"]).is_empty());

        // 2. Subsequent successful extraction advances cursor cleanly and resolves correction.
        let mut audit2 = PrivacyAudit::default();
        let (_, outcomes2) = project_l0_incrementally(&mut library, &mut audit2, &mut |_| {
            Ok(ExtractedFactList {
                facts: vec![
                    ExtractedFactItem {
                        slot: ExtractedSlot::Schedule,
                        fact_key: "hill_day".into(),
                        action: ExtractedAction::Set,
                        value: "Hill repeats on Tuesday".into(),
                        turn_index: 0,
                    },
                    ExtractedFactItem {
                        slot: ExtractedSlot::Schedule,
                        fact_key: "hill_day".into(),
                        action: ExtractedAction::Set,
                        value: "Hill repeats on Thursday".into(),
                        turn_index: 2,
                    },
                ],
            })
        });
        assert!(matches!(
            outcomes2.last(),
            Some(L0ProjectionOutcome::Applied {
                projected_through: 3,
                active_facts: 1,
                unverified_facts: 0,
                ..
            })
        ));
        assert!(audit2.find_leaks(&["propranolol", "vance"]).is_empty());
        let facts = library.l0_facts().unwrap();
        assert_eq!(facts[0].value, "Hill repeats on Thursday");
        assert_eq!(facts[0].supersedes_event_ids, vec!["turn:0"]);
    }

    #[test]
    fn search_chat_history_tool_enforces_closed_schema_budget_and_suppression() {
        let dir = tempfile::tempdir().unwrap();
        let mut library = ActivityLibrary::open(dir.path(), &TestSecret).unwrap();
        library.ensure_memory_layers().unwrap();
        library
            .append_conversation_turns(
                0,
                &[
                    ConversationTurn {
                        day: "2025-11-12".into(),
                        user: "Pinecrest track closes Wednesday for soccer.".into(),
                        reply: TurnReply::Text {
                            text: "Noted.".into(),
                            citations: Vec::new(),
                        },
                    },
                    ConversationTurn {
                        day: "2025-11-15".into(),
                        user: "Secret propranolol prescription from Dr. Vance.".into(),
                        reply: TurnReply::Text {
                            text: "Understood.".into(),
                            citations: Vec::new(),
                        },
                    },
                    ConversationTurn {
                        day: "2026-01-22".into(),
                        user: "Update on Pinecrest track schedule: moved workout to Thursday."
                            .into(),
                        reply: TurnReply::Text {
                            text: "Updated.".into(),
                            citations: Vec::new(),
                        },
                    },
                ],
            )
            .unwrap();
        library.rebuild_memory_search_index().unwrap();
        library.forget_history_turns(&[1]).unwrap();

        let mut toolbox = ExperimentToolbox::new(&library, true);
        // Closed schema rejects both unknown fields AND removed `limit` parameter.
        let bad_limit = toolbox.call(SEARCH_HISTORY_TOOL, r#"{"query":"Pinecrest","limit":1}"#);
        assert!(!bad_limit.ok);

        let ok = toolbox.call(
            SEARCH_HISTORY_TOOL,
            r#"{"query":"Pinecrest track","from_date":null,"to_date":null}"#,
        );
        assert!(ok.ok);
        assert!(ok.text.contains("turn:0"));
        assert!(ok.text.contains("turn:2"));
        assert!(!ok.text.to_lowercase().contains("propranolol"));
        // Top BM25 hits must be presented newest-first (`turn:2` 2026-01-22 before `turn:0` 2025-11-12).
        assert_eq!(toolbox.retrieved_hits.len(), 2);
        assert_eq!(toolbox.retrieved_hits[0].event_id, "turn:2");
        assert_eq!(toolbox.retrieved_hits[1].event_id, "turn:0");

        let over_budget = toolbox.call(SEARCH_HISTORY_TOOL, r#"{"query":"propranolol"}"#);
        assert!(!over_budget.ok);
        assert!(over_budget.text.contains("budget"));

        let mut fresh = ExperimentToolbox::new(&library, true);
        let suppressed_query = fresh.call(SEARCH_HISTORY_TOOL, r#"{"query":"propranolol Vance"}"#);
        assert!(suppressed_query.ok);
        assert!(!suppressed_query.text.to_lowercase().contains("propranolol"));
        assert!(fresh.retrieved_hits.is_empty());

        // Verify the L0 extraction schema compiles to a valid llama.cpp grammar.
        assert!(llama_cpp_4::chat::json_schema_to_grammar(L0_EXTRACT_SCHEMA, false).is_ok());
    }

    #[test]
    fn strip_conversation_summary_keeps_exact_unsummarized_tail_without_summary() {
        let cases = holdout_cases_v2();
        let h01 = cases.iter().find(|c| c.id == "H01").expect("H01");
        let full = to_conversation_v2(h01);
        let before = crate::chat_memory::history(&full);
        // Summary occupies the first 2 messages; remaining messages are the unsummarized tail.
        assert!(before.len() > 2);
        let stripped = strip_conversation_summary(full);
        assert!(stripped.summary.is_none());
        let after = crate::chat_memory::history(&stripped);
        assert_eq!(after.len(), before.len() - 2);
        for (a, b) in after.iter().zip(before[2..].iter()) {
            assert_eq!(a.text, b.text);
        }
        // Older summarized turn 0 must NOT leak into the verbatim tail.
        assert!(!after
            .iter()
            .any(|m| m.text.to_lowercase().contains("riverbend")));
    }

    #[test]
    fn frozen_holdout_and_scorer_fingerprints_are_deterministic() {
        let holdout = holdout_cases_v2();
        let suite_fp = suite_fingerprint_v2(HOLDOUT_REVISION, &holdout);
        let holdout_v3 = holdout_cases_v3();
        let suite_v3_fp = suite_fingerprint_v2(HOLDOUT_V3_REVISION, &holdout_v3);
        let scorer_fp = scorer_fingerprint_v2();
        assert_eq!(suite_fp.len(), 64);
        assert_eq!(suite_v3_fp.len(), 64);
        assert_eq!(scorer_fp.len(), 64);
        assert_eq!(suite_fp, suite_fingerprint_v2(HOLDOUT_REVISION, &holdout));
        assert_eq!(
            suite_v3_fp,
            suite_fingerprint_v2(HOLDOUT_V3_REVISION, &holdout_v3)
        );
        eprintln!("frozen_suite={HOLDOUT_REVISION} sha256={suite_fp}");
        eprintln!("frozen_suite={HOLDOUT_V3_REVISION} sha256={suite_v3_fp}");
        eprintln!("frozen_scorer={SCORER_REVISION} sha256={scorer_fp}");
    }
}
