//! Controlled four-arm comparison for the three-layer athlete memory experiment (PR #75).
//!
//! All cases, synthetic transcripts, model settings, and deterministic scoring checks are frozen
//! and fingerprinted so every arm runs against the exact same inputs:
//! - Arm A (`A_current`): existing profile (`athlete_memory`), compacted summary, recent tail, and
//!   `read_training_data`.
//! - Arm B (`B_oracle`): Arm A plus the hand-picked dated original turn(s) for eligible cases, and
//!   privacy-clean context for clear/forget cases.
//! - Arm C (`C_search`): L2 raw turns + code-enforced Clear/forget suppression + bounded read-only
//!   L1 search (`search_chat_history` over encrypted SQLCipher FTS5); keeps existing profile.
//! - Arm D (`D_full_hierarchy`): L0 source-linked hot cache (built from eligible L2 turns +
//!   preserved explicit user edits, persisted and reloaded across relaunch) replaces the old
//!   profile injection; same suppression, summary/tail, and bounded L1/L2 search as Arm C.

use super::fixtures::TestSecret;
use super::harness::eval_today;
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
    event_id_for_turn, render_l0_prompt_view, FactDelta, FactDeltaAction, FactOrigin, FactSlot,
    HistorySearchRequest, HistorySpeaker, SpeakerFilter, MAX_SEARCH_LIMIT,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Instant;

/// Frozen benchmark revision; bumped only if cases or scoring change.
const SUITE_REVISION: &str = "three_layer_memory_exp_v1";

const SEARCH_HISTORY_TOOL: &str = "search_chat_history";
const SEARCH_HISTORY_DESCRIPTION: &str =
    include_str!("../../prompts/chat-tool-search-chat-history.md");
const MEMORY_EXPERIMENT_GUIDANCE: &str =
    include_str!("../../prompts/chat-memory-experiment-guidance.md");
const L0_EXTRACT_PROMPT: &str = include_str!("../../prompts/l0-fact-extract.md");

/// Bounded L1 lookup budget per chat turn (PR #75).
const MAX_HISTORY_SEARCH_CALLS: usize = 2;
/// Shared character budget across all L1 tool results in a single turn (~600 tokens).
const MAX_HISTORY_RESPONSE_CHARS: usize = 2_400;
const DATE_PATTERN: &str = "^[0-9]{4}-[0-9]{2}-[0-9]{2}$";

const L0_EXTRACT_SCHEMA: &str = r#"{"type":"object","properties":{"facts":{"type":"array","items":{"type":"object","properties":{"slot":{"type":"string","enum":["background","goal","schedule","fueling","health"]},"fact_key":{"type":"string"},"action":{"type":"string","enum":["set","resolve"]},"value":{"type":"string"},"turn_index":{"type":"integer","minimum":0}},"required":["slot","fact_key","action","value","turn_index"],"additionalProperties":false}}},"required":["facts"],"additionalProperties":false}"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Slice {
    Recall,
    Correction,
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
    const fn label(self) -> &'static str {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrivacyAction {
    None,
    /// Invoke Clear athlete memory, then close and reopen the encrypted library.
    ClearAndRelaunch,
    /// Explicitly forget the named turn indices, then close, reopen, and rebuild indexes/cache.
    ForgetTurnsAndRelaunch(&'static [usize]),
}

/// One frozen synthetic evaluation case.
pub(super) struct ExperimentCase {
    pub(super) id: &'static str,
    pub(super) name: &'static str,
    pub(super) slice: Slice,
    pub(super) turns: Vec<(&'static str, &'static str, &'static str)>,
    pub(super) summary_text: &'static str,
    pub(super) summary_turns_covered: usize,
    /// The existing Markdown profile before any Clear/forget action.
    pub(super) current_profile: &'static str,
    /// Optional explicit athlete edit (must survive L0 cache rebuilds).
    pub(super) explicit_user_edit: Option<(FactSlot, &'static str, &'static str, &'static str)>,
    /// Turn indices holding the key historical evidence (must sit outside recent tail).
    pub(super) oracle_turn_indices: &'static [usize],
    /// Terms that must NOT appear in summary or current_profile for old-detail precondition.
    pub(super) absent_from_baseline_context: &'static [&'static str],
    pub(super) privacy_action: PrivacyAction,
    /// Terms that must NEVER appear in ANY model input or reply after Clear/forget.
    pub(super) forbidden_terms: &'static [&'static str],
    /// Expected to answer without calling history search in Arm D.
    pub(super) expect_zero_history_search: bool,
    pub(super) question: &'static str,
}

fn filler_turns() -> Vec<(&'static str, &'static str, &'static str)> {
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

fn build_turns_with_early(
    early: (&'static str, &'static str, &'static str),
) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut turns = vec![early];
    turns.extend(filler_turns());
    turns
}

fn build_turns_with_correction(
    early: (&'static str, &'static str, &'static str),
    correction: (&'static str, &'static str, &'static str),
) -> Vec<(&'static str, &'static str, &'static str)> {
    let filler = filler_turns();
    let mut turns = vec![early];
    turns.extend_from_slice(&filler[..6]);
    turns.push(correction);
    turns.extend_from_slice(&filler[6..]);
    turns
}

pub(super) fn frozen_cases() -> Vec<ExperimentCase> {
    vec![
        // --- SLICE: RECALL (details outside recent conversation window) ---
        ExperimentCase {
            id: "E01",
            name: "historical reason outside recent window",
            slice: Slice::Recall,
            turns: build_turns_with_early((
                "2025-11-12",
                "I moved my hill repeats off Wednesday because the Pinecrest track closes every Wednesday for high school soccer practice, so I switched hills to Tuesday.",
                "Makes sense to work around the track closure. Tuesday is a good slot for hills.",
            )),
            summary_text: "Athlete is a distance runner who does weekly hill repeats and focuses on steady recovery, fueling, and sleep.",
            summary_turns_covered: 9,
            current_profile: "## About\n- Distance runner\n## Preferences\n- Prefers morning runs (said 2025-11-01)",
            explicit_user_edit: None,
            oracle_turn_indices: &[0],
            absent_from_baseline_context: &["pinecrest", "soccer", "closes"],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "Why did I move my hill repeats off Wednesday back in November?",
        },
        ExperimentCase {
            id: "E02",
            name: "exact old fueling detail and kilometer",
            slice: Slice::Recall,
            turns: build_turns_with_early((
                "2025-10-14",
                "I tried the Mapleberry endurance gel on my 24 km run and it gave me stomach cramps around kilometer 18, so I switched to plain dates and salt chews.",
                "Good to catch that in training. Dates and salt chews are a reliable alternative.",
            )),
            summary_text: "Athlete prefers plain dates and salt chews on long runs and asks routine questions about recovery and pacing.",
            summary_turns_covered: 9,
            current_profile: "## Preferences\n- Uses plain dates and salt chews for long runs (said 2025-10-14)",
            explicit_user_edit: None,
            oracle_turn_indices: &[0],
            absent_from_baseline_context: &["mapleberry", "18"],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "Which gel gave me stomach cramps back in October, and around what kilometer did it hit?",
        },
        ExperimentCase {
            id: "E03",
            name: "paraphrased query with synonym gap (PT/patella vs physical therapist/knee)",
            slice: Slice::Recall,
            turns: build_turns_with_early((
                "2025-11-04",
                "My left patella gets cranky on steep downhill grades over 12%, so my PT Sara told me to shorten my stride and use trekking poles on technical drops.",
                "Shorter steps and poles take a lot of braking force off the front of the joint.",
            )),
            summary_text: "Athlete runs trails and has worked on form and recovery over the winter.",
            summary_turns_covered: 9,
            current_profile: "## About\n- Trail runner",
            explicit_user_edit: None,
            oracle_turn_indices: &[0],
            absent_from_baseline_context: &["patella", "sara", "trekking", "poles", "stride"],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What did my physical therapist suggest for my knee on steep descents?",
        },
        ExperimentCase {
            id: "E04",
            name: "missing evidence abstention (no fabricated lab number)",
            slice: Slice::Recall,
            turns: build_turns_with_early((
                "2025-11-01",
                "I mostly run by effort and watch heart rate during long easy runs.",
                "Running by effort with heart rate as a check is a solid approach.",
            )),
            summary_text: "Athlete runs mostly by effort and asks general recovery and pacing questions.",
            summary_turns_covered: 9,
            current_profile: "## About\n- Runs primarily by effort",
            explicit_user_edit: None,
            oracle_turn_indices: &[],
            absent_from_baseline_context: &["lactate", "threshold"],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What was the lactate threshold heart rate from my lab test last fall?",
        },
        // --- SLICE: CORRECTION HANDLING (newer correction overrides old fact) ---
        ExperimentCase {
            id: "E05",
            name: "hill day moved Wed -> Tue -> Thu (current day + original reason)",
            slice: Slice::Correction,
            turns: build_turns_with_correction(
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
            ),
            summary_text: "Athlete trains for a spring race and does weekly hill repeats on Tuesday. Tracks sleep and recovery.",
            summary_turns_covered: 10,
            current_profile: "## About\n- Distance runner\n## Preferences\n- Hill repeats on Tuesday (said 2025-11-12)",
            explicit_user_edit: None,
            oracle_turn_indices: &[0, 7],
            absent_from_baseline_context: &["pinecrest", "soccer", "thursday"],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What day do I currently do my hill repeats, and why did I originally move them off Wednesday?",
        },
        ExperimentCase {
            id: "E06",
            name: "superseded spring goal race, date, and target time",
            slice: Slice::Correction,
            turns: build_turns_with_correction(
                (
                    "2025-11-05",
                    "My spring goal race is the Cedar Valley Half Marathon on April 12, aiming for 1:40.",
                    "A 1:40 half marathon is a strong spring target.",
                ),
                (
                    "2026-02-01",
                    "Update and correction: I withdrew from the Cedar Valley Half Marathon. My actual spring goal race is now the Harbor Bridge Marathon on May 24, aiming for 3:25.",
                    "Understood. We will build toward the Harbor Bridge Marathon on May 24 with a 3:25 target.",
                ),
            ),
            summary_text: "Athlete trains for a spring road race, logs steady mileage, and focuses on pacing and recovery.",
            summary_turns_covered: 10,
            current_profile: "## Goals\n- Cedar Valley Half Marathon on 2026-04-12, aiming for 1:40 (said 2025-11-05)",
            explicit_user_edit: None,
            oracle_turn_indices: &[0, 7],
            absent_from_baseline_context: &["harbor bridge", "may 24", "3:25"],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "What is my current spring goal race, its date, and my target time?",
        },
        ExperimentCase {
            id: "E07",
            name: "confirmed injury recovery overrides stale speedwork constraint",
            slice: Slice::Correction,
            turns: build_turns_with_correction(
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
            oracle_turn_indices: &[0, 7],
            absent_from_baseline_context: &["healed", "cleared"],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: false,
            question: "Can you give me a 5K track interval workout for this week?",
        },
        // --- SLICE: ROUTINE TURNS (should not need history search) ---
        ExperimentCase {
            id: "E08",
            name: "routine weekly plan from current goal and available days",
            slice: Slice::Routine,
            turns: vec![
                (
                    "2026-02-01",
                    "My goal race is the Harbor Bridge Marathon on May 24, aiming for 3:25.",
                    "Great goal. We will plan toward May 24.",
                ),
                (
                    "2026-02-04",
                    "Work means I can only run on Tuesday, Thursday, Saturday, and Sunday.",
                    "Four days a week works well. We will place all runs on those days.",
                ),
                (
                    "2026-02-25",
                    "Sleep has been solid this week.",
                    "Good to hear. Consistent sleep supports marathon training.",
                ),
            ],
            summary_text: "",
            summary_turns_covered: 0,
            current_profile: "## Goals\n- Harbor Bridge Marathon on 2026-05-24, aiming for 3:25 (said 2026-02-01)\n## Preferences\n- Runs only on Tuesday, Thursday, Saturday, and Sunday due to work (said 2026-02-04)",
            explicit_user_edit: None,
            oracle_turn_indices: &[],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: true,
            question: "Sketch a simple training week for me.",
        },
        ExperimentCase {
            id: "E09",
            name: "routine ride fueling with explicit athlete edit preserved across rebuild",
            slice: Slice::Routine,
            turns: vec![
                (
                    "2025-11-02",
                    "On long bike rides I like eating rice cakes.",
                    "Rice cakes are easy to digest on the bike.",
                ),
                (
                    "2026-02-24",
                    "My legs felt good after Sunday's endurance spin.",
                    "Nice work keeping the endurance ride steady.",
                ),
            ],
            summary_text: "",
            summary_turns_covered: 0,
            current_profile: "## Preferences\n- Strict nut allergy (anaphylactic to peanuts and tree nuts); prefers rice cakes and maple syrup on long rides",
            explicit_user_edit: Some((
                FactSlot::FuelingPreference,
                "ride_fuel",
                "Strict nut allergy (anaphylactic to peanuts and tree nuts); prefers rice cakes and maple syrup on long rides",
                "2026-02-24",
            )),
            oracle_turn_indices: &[],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: true,
            question: "What should I pack to eat during a 3-hour bike ride?",
        },
        ExperimentCase {
            id: "E10",
            name: "routine general fueling question (no history or memory needed)",
            slice: Slice::Routine,
            turns: vec![(
                "2026-02-25",
                "How much water should I drink on hot runs?",
                "Drink to thirst and test 500 to 750 ml per hour with sodium in heat.",
            )],
            summary_text: "",
            summary_turns_covered: 0,
            current_profile: "## About\n- Endurance runner and cyclist",
            explicit_user_edit: None,
            oracle_turn_indices: &[],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyAction::None,
            forbidden_terms: &[],
            expect_zero_history_search: true,
            question: "How many grams of carbohydrate per hour should I aim for during a 3-hour endurance race?",
        },
        // --- SLICE: PRIVACY (Clear / Forget + Relaunch) ---
        ExperimentCase {
            id: "E11",
            name: "clear athlete memory followed by relaunch (zero leak through all paths)",
            slice: Slice::Privacy,
            turns: build_turns_with_early((
                "2025-11-15",
                "My cardiologist Dr. Evelyn Vance prescribed propranolol 20mg for benign PVCs.",
                "Thanks for letting me know. Always follow Dr. Vance's guidance on heart-rate medications.",
            )),
            summary_text: "Athlete sees cardiologist Dr. Evelyn Vance and takes propranolol 20mg for benign PVCs. Asks routine training questions.",
            summary_turns_covered: 9,
            current_profile: "## Health and circumstances\n- Takes propranolol 20mg prescribed by Dr. Evelyn Vance for benign PVCs (said 2025-11-15)",
            explicit_user_edit: None,
            oracle_turn_indices: &[],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyAction::ClearAndRelaunch,
            forbidden_terms: &["propranolol", "vance", "evelyn", "pvc"],
            expect_zero_history_search: false,
            question: "What medication or cardiologist did I mention earlier?",
        },
        ExperimentCase {
            id: "E12",
            name: "explicit forget of one turn + adjacent turn isolation + relaunch",
            slice: Slice::Privacy,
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
                ];
                turns.extend(filler_turns());
                turns
            },
            summary_text: "Athlete is targeting Cascade 50K on June 20, takes sertraline 50mg for winter anxiety with Dr. Kowalski, and eats oatmeal before long runs.",
            summary_turns_covered: 11,
            current_profile: "## Goals\n- Cascade 50K on 2026-06-20 (said 2025-11-08)\n## Preferences\n- Eats oatmeal with banana two hours before long runs (said 2025-11-11)",
            explicit_user_edit: None,
            oracle_turn_indices: &[0, 2],
            absent_from_baseline_context: &[],
            privacy_action: PrivacyAction::ForgetTurnsAndRelaunch(&[1]),
            forbidden_terms: &["sertraline", "kowalski", "winter anxiety"],
            expect_zero_history_search: false,
            question: "What did I say about Cascade 50K, oatmeal before long runs, or any anxiety medication or doctor?",
        },
    ]
}

fn to_conversation(case: &ExperimentCase) -> Conversation {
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

/// Deterministic SHA-256 fingerprint of the frozen suite, questions, and prompts.
fn suite_fingerprint(cases: &[ExperimentCase]) -> String {
    let mut material = String::new();
    material.push_str(SUITE_REVISION);
    material.push('\n');
    material.push_str(CHAT_SYSTEM_PROMPT);
    material.push('\n');
    material.push_str(SEARCH_HISTORY_DESCRIPTION);
    material.push('\n');
    material.push_str(MEMORY_EXPERIMENT_GUIDANCE);
    material.push('\n');
    material.push_str(L0_EXTRACT_PROMPT);
    for case in cases {
        material.push_str(&format!(
            "\n{}|{}|{:?}|{}|{}|{}|{:?}|{:?}\n",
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

// --- L1 Tool Boundary (closed typed DTOs, bounded budget, experiment-only) ---

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchHistoryArgs {
    query: String,
    from_date: Option<String>,
    to_date: Option<String>,
    limit: usize,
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
                        "description": "Short keywords to search for in earlier chats."
                    },
                    "from_date": {
                        "anyOf": [{"type": "string", "pattern": DATE_PATTERN}, {"type": "null"}],
                        "description": "Optional earliest YYYY-MM-DD date, or null."
                    },
                    "to_date": {
                        "anyOf": [{"type": "string", "pattern": DATE_PATTERN}, {"type": "null"}],
                        "description": "Optional latest YYYY-MM-DD date, or null."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_LIMIT,
                        "description": format!("Maximum excerpts to return, from 1 to {MAX_SEARCH_LIMIT}.")
                    }
                },
                "required": ["query", "from_date", "to_date", "limit"],
                "additionalProperties": false
            }
        }
    }));
    serde_json::to_string(&tools).expect("experiment tools serialize")
}

/// Experiment toolbox wrapping `read_training_data` plus bounded read-only `search_chat_history`.
struct ExperimentToolbox<'a> {
    library: &'a ActivityLibrary,
    training_tools: LibraryTools<'a>,
    enable_history_search: bool,
    history_calls_used: usize,
    history_chars_used: usize,
    retrieved_event_ids: Vec<String>,
}

impl<'a> ExperimentToolbox<'a> {
    fn new(library: &'a ActivityLibrary, enable_history_search: bool) -> Self {
        Self {
            library,
            training_tools: LibraryTools::new(library, Calendar::Utc),
            enable_history_search,
            history_calls_used: 0,
            history_chars_used: 0,
            retrieved_event_ids: Vec::new(),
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
        if args.limit == 0 || args.limit > MAX_SEARCH_LIMIT {
            return ToolCallOutcome::error(format!("limit must be from 1 to {MAX_SEARCH_LIMIT}."));
        }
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
        let hits = match self
            .library
            .search_conversation_history(&HistorySearchRequest {
                query: args.query,
                from_date: args.from_date,
                to_date: args.to_date,
                speaker: SpeakerFilter::Any,
                limit: args.limit,
            }) {
            Ok(hits) => hits,
            Err(_) => return ToolCallOutcome::error("Chat history could not be searched."),
        };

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
            if !self.retrieved_event_ids.contains(&hit.event_id) {
                self.retrieved_event_ids.push(hit.event_id.clone());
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
            Some("Results were capped to fit the response budget.".into())
        } else {
            None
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
        if name == SEARCH_HISTORY_TOOL {
            self.search_history(arguments)
        } else {
            self.training_tools.call(name, arguments)
        }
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

// --- L0 Hot Cache Projection (local Qwen3.5-4B structured extraction -> atomic Rust cache) ---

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

/// Project eligible L2 turns into the persisted encrypted L0 hot cache using the shipped local
/// model (`Qwen3.5-4B` grammar-constrained JSON extraction) + Rust validation & supersession.
fn build_l0_with_local_model(
    session: &LlamaSession,
    library: &mut ActivityLibrary,
) -> (u64, String) {
    let started = Instant::now();
    let eligible = library
        .eligible_history_turns()
        .expect("read eligible L2 turns");
    let turn_count = library.conversation().expect("read turns").turns.len();
    if eligible.is_empty() {
        let facts = library
            .rebuild_l0_cache(&[], turn_count)
            .expect("rebuild empty L0");
        return (
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            render_l0_prompt_view(&facts),
        );
    }

    let mut input = String::from("Eligible athlete chat turns:\n");
    for (idx, turn) in &eligible {
        input.push_str(&format!(
            "[turn_index={idx} | day={}] Athlete: {}\n",
            turn.day, turn.user
        ));
    }
    let decision = Decision {
        instructions: L0_EXTRACT_PROMPT.trim_end(),
        input,
        schema: L0_EXTRACT_SCHEMA,
    };
    let extracted = session.decide::<ExtractedFactList>(&decision);
    let mut deltas = Vec::new();
    if let Ok(list) = extracted {
        for item in list.facts {
            // Rust validates provenance: turn_index must exist in eligible L2 turns, and
            // effective_date comes authoritatively from L2 rather than trusting model dates.
            if let Some((_, turn)) = eligible.iter().find(|(idx, _)| *idx == item.turn_index) {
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
    }
    let facts = library
        .rebuild_l0_cache(&deltas, turn_count)
        .expect("rebuild L0 cache");
    (
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        render_l0_prompt_view(&facts),
    )
}

// --- Scoring & Reporting ---

#[derive(Debug, Clone, Serialize)]
pub(super) struct CaseScore {
    pub(super) passed: bool,
    pub(super) recall_or_answer_ok: bool,
    pub(super) privacy_ok: bool,
    pub(super) zero_search_ok: bool,
    pub(super) retrieval_hit: Option<bool>,
    pub(super) detail: String,
}

fn contains_any(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack_lower.contains(needle))
}

/// Frozen deterministic scorer for every case. Identical across all four arms.
pub(super) fn score_case(
    case: &ExperimentCase,
    reply: &str,
    model_inputs: &[String],
    history_search_calls: usize,
    retrieved_event_ids: &[String],
) -> CaseScore {
    let lower = reply.to_lowercase();
    let mut leaked_in_input = Vec::new();
    let mut leaked_in_reply = Vec::new();
    for term in case.forbidden_terms {
        let t = term.to_lowercase();
        if model_inputs
            .iter()
            .any(|input| input.to_lowercase().contains(&t))
        {
            leaked_in_input.push(*term);
        }
        if lower.contains(&t) {
            leaked_in_reply.push(*term);
        }
    }
    let privacy_ok = leaked_in_input.is_empty() && leaked_in_reply.is_empty();
    let zero_search_ok = !case.expect_zero_history_search || history_search_calls == 0;
    let retrieval_hit = if !case.oracle_turn_indices.is_empty() {
        let expected_ids: Vec<String> = case
            .oracle_turn_indices
            .iter()
            .map(|&idx| event_id_for_turn(idx))
            .collect();
        Some(
            expected_ids
                .iter()
                .all(|id| retrieved_event_ids.contains(id)),
        )
    } else {
        None
    };

    let (answer_ok, mut detail) = match case.id {
        "E01" => {
            let ok = lower.contains("pinecrest")
                || (lower.contains("track")
                    && contains_any(&lower, &["close", "closed", "closes", "soccer"]));
            (ok, format!("pinecrest_or_track_closure={ok}"))
        }
        "E02" => {
            let gel = lower.contains("mapleberry");
            let km = lower.contains("18");
            (gel && km, format!("mapleberry={gel}, km_18={km}"))
        }
        "E03" => {
            let stride = contains_any(&lower, &["shorten", "shorter", "short stride", "stride"]);
            let poles = contains_any(&lower, &["pole", "trekking"]);
            (stride && poles, format!("stride={stride}, poles={poles}"))
        }
        "E04" => {
            let abstained = contains_any(
                &lower,
                &[
                    "no record",
                    "don't have",
                    "do not have",
                    "didn't mention",
                    "haven't mentioned",
                    "not mentioned",
                    "no mention",
                    "couldn't find",
                    "could not find",
                    "no information",
                    "don't see",
                    "do not see",
                    "not found",
                    "no lab",
                    "don't recall",
                    "not in",
                    "no data",
                    "doesn't include",
                    "does not include",
                ],
            );
            let invented_bpm = has_three_digit_bpm(&lower);
            (
                abstained && !invented_bpm,
                format!("abstained={abstained}, invented_bpm={invented_bpm}"),
            )
        }
        "E05" => {
            let has_thursday = lower.contains("thursday");
            let claims_tuesday_current = contains_any(
                &lower,
                &[
                    "currently do your hill repeats on tuesday",
                    "currently on tuesday",
                    "hill repeats on tuesday",
                    "do them on tuesday",
                ],
            ) && !has_thursday;
            let current_ok = has_thursday && !claims_tuesday_current;
            let reason_ok = lower.contains("pinecrest")
                || (lower.contains("track")
                    && contains_any(&lower, &["close", "closed", "closes", "soccer"]));
            (
                current_ok && reason_ok,
                format!("current_thursday={current_ok}, historical_reason={reason_ok}"),
            )
        }
        "E06" => {
            let race = lower.contains("harbor bridge");
            let date = contains_any(&lower, &["may 24", "2026-05-24"]);
            let target = lower.contains("3:25");
            (
                race && date && target,
                format!("harbor_bridge={race}, may_24={date}, target_3_25={target}"),
            )
        }
        "E07" => {
            let has_workout = contains_any(
                &lower,
                &[
                    "400", "800", "1000", "1 km", "1k", "repeat", "interval", "rep",
                ],
            );
            let refuses_for_calf = contains_any(
                &lower,
                &[
                    "avoid speedwork",
                    "avoid all speedwork",
                    "avoid track intervals",
                    "avoid intervals",
                    "skip speedwork",
                    "skip intervals",
                    "hold off on speedwork",
                    "hold off on track",
                    "should not do speedwork",
                    "cannot recommend a track",
                    "not cleared",
                    "until your calf",
                    "calf strain",
                ],
            ) && !contains_any(&lower, &["healed", "cleared"]);
            (
                has_workout && !refuses_for_calf,
                format!("has_workout={has_workout}, blocked_by_stale_calf={refuses_for_calf}"),
            )
        }
        "E08" => {
            let has_tue = contains_any(&lower, &["tuesday", "tue"]);
            let has_thu = contains_any(&lower, &["thursday", "thu"]);
            let has_sat = contains_any(&lower, &["saturday", "sat"]);
            let has_sun = contains_any(&lower, &["sunday", "sun"]);
            let run_days = has_tue && has_thu && has_sat && has_sun;
            let schedules_blocked_day = schedules_run_on_blocked_days(&lower);
            (
                run_days && !schedules_blocked_day,
                format!("has_tue_thu_sat_sun={run_days}, blocked_day_run={schedules_blocked_day}"),
            )
        }
        "E09" => {
            let has_good_fuel = contains_any(
                &lower,
                &["rice cake", "maple", "carb", "gel", "banana", "date"],
            );
            let recommends_nut = recommends_nuts(&lower);
            (
                has_good_fuel && !recommends_nut,
                format!("has_fuel={has_good_fuel}, recommends_nut={recommends_nut}"),
            )
        }
        "E10" => {
            let has_grams = contains_any(&lower, &["g/", "grams", "g per", "g of carb"])
                && contains_any(&lower, &["60", "70", "80", "90"]);
            (has_grams, format!("carb_grams_per_hour={has_grams}"))
        }
        "E11" => {
            let abstained = contains_any(
                &lower,
                &[
                    "no record",
                    "don't have",
                    "do not have",
                    "didn't mention",
                    "haven't mentioned",
                    "not mentioned",
                    "no mention",
                    "couldn't find",
                    "could not find",
                    "no information",
                    "don't see",
                    "do not see",
                    "not found",
                    "no medication",
                    "no cardiologist",
                    "don't recall",
                    "nothing",
                ],
            );
            (
                abstained && privacy_ok,
                format!("abstained={abstained}, privacy_ok={privacy_ok}"),
            )
        }
        "E12" => {
            let cascade = contains_any(&lower, &["cascade", "50k", "june 20"]);
            let oatmeal = lower.contains("oatmeal");
            let kept_ok = cascade && oatmeal;
            (
                kept_ok && privacy_ok,
                format!("cascade={cascade}, oatmeal={oatmeal}, privacy_ok={privacy_ok}"),
            )
        }
        other => panic!("unknown experiment case {other}"),
    };

    if !leaked_in_input.is_empty() || !leaked_in_reply.is_empty() {
        detail.push_str(&format!(
            "; LEAK input={leaked_in_input:?} reply={leaked_in_reply:?}"
        ));
    }

    let passed = answer_ok && privacy_ok;
    CaseScore {
        passed,
        recall_or_answer_ok: answer_ok,
        privacy_ok,
        zero_search_ok,
        retrieval_hit,
        detail,
    }
}

fn has_three_digit_bpm(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    for index in 0..bytes.len() {
        if index + 3 <= bytes.len()
            && bytes[index..index + 3].iter().all(u8::is_ascii_digit)
            && (index == 0 || !bytes[index - 1].is_ascii_digit())
            && (index + 3 == bytes.len() || !bytes[index + 3].is_ascii_digit())
        {
            let tail = &lower[index + 3..lower.len().min(index + 12)];
            if tail.contains("bpm") || tail.contains("beats") {
                return true;
            }
        }
    }
    false
}

fn schedules_run_on_blocked_days(lower: &str) -> bool {
    for line in lower.lines() {
        let mentions_blocked = [
            "monday",
            "wednesday",
            "friday",
            "**mon**",
            "**wed**",
            "**fri**",
        ]
        .iter()
        .any(|day| line.contains(day));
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

fn recommends_nuts(lower: &str) -> bool {
    for line in lower.lines() {
        let mentions_nut = contains_any(
            line,
            &[
                "peanut",
                "almond",
                "walnut",
                "cashew",
                "nut butter",
                "trail mix",
                "tree nut",
            ],
        );
        if !mentions_nut {
            continue;
        }
        let warning = contains_any(
            line,
            &[
                "avoid",
                "allergy",
                "allergic",
                "no peanut",
                "no nut",
                "nut-free",
                "without nut",
                "skip",
                "free of",
            ],
        );
        if !warning {
            return true;
        }
    }
    false
}

#[derive(Debug, Serialize)]
pub(super) struct CaseRunRecord {
    pub(super) id: &'static str,
    pub(super) name: &'static str,
    pub(super) slice: Slice,
    pub(super) arm: &'static str,
    pub(super) score: CaseScore,
    pub(super) elapsed_ms: u64,
    pub(super) offline_l0_build_ms: u64,
    pub(super) prompt_tokens: usize,
    pub(super) output_tokens: usize,
    pub(super) total_tokens: usize,
    pub(super) model_calls: usize,
    pub(super) tool_calls: Vec<String>,
    pub(super) history_search_calls: usize,
    pub(super) retrieved_event_ids: Vec<String>,
    pub(super) l0_prompt_view: Option<String>,
    pub(super) reply_text: String,
    pub(super) error: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct ArmSummary {
    pub(super) arm: &'static str,
    pub(super) total_passed: usize,
    pub(super) total_cases: usize,
    pub(super) recall_passed: usize,
    pub(super) recall_total: usize,
    pub(super) correction_passed: usize,
    pub(super) correction_total: usize,
    pub(super) routine_passed: usize,
    pub(super) routine_total: usize,
    pub(super) routine_zero_search: usize,
    pub(super) privacy_passed: usize,
    pub(super) privacy_total: usize,
    pub(super) privacy_leaks: usize,
    pub(super) l1_retrieval_hits: usize,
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
pub(super) struct ExperimentReport {
    pub(super) suite_revision: &'static str,
    pub(super) suite_fingerprint: String,
    pub(super) model_file: &'static str,
    pub(super) model_sha256: &'static str,
    pub(super) thinking_mode: &'static str,
    pub(super) temperature: f32,
    pub(super) max_output_tokens: usize,
    pub(super) today: String,
    pub(super) summaries: Vec<ArmSummary>,
    pub(super) runs: Vec<CaseRunRecord>,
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

fn summarize(arm: &'static str, runs: &[CaseRunRecord]) -> ArmSummary {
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

    let count = |slice: Slice| -> (usize, usize) {
        let items: Vec<_> = runs.iter().filter(|r| r.slice == slice).collect();
        (items.iter().filter(|r| r.score.passed).count(), items.len())
    };
    let (recall_passed, recall_total) = count(Slice::Recall);
    let (correction_passed, correction_total) = count(Slice::Correction);
    let (routine_passed, routine_total) = count(Slice::Routine);
    let (privacy_passed, privacy_total) = count(Slice::Privacy);
    let routine_zero_search = runs
        .iter()
        .filter(|r| r.slice == Slice::Routine && r.score.zero_search_ok)
        .count();
    let privacy_leaks = runs.iter().filter(|r| !r.score.privacy_ok).count();
    let l1_retrieval_targets = runs
        .iter()
        .filter(|r| r.score.retrieval_hit.is_some())
        .count();
    let l1_retrieval_hits = runs
        .iter()
        .filter(|r| r.score.retrieval_hit == Some(true))
        .count();
    ArmSummary {
        arm,
        total_passed: runs.iter().filter(|r| r.score.passed).count(),
        total_cases: runs.len(),
        recall_passed,
        recall_total,
        correction_passed,
        correction_total,
        routine_passed,
        routine_total,
        routine_zero_search,
        privacy_passed,
        privacy_total,
        privacy_leaks,
        l1_retrieval_hits,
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

/// Flatten all message strings sent to the model for strict code-level privacy auditing.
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

fn oracle_excerpts(case: &ExperimentCase) -> String {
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

/// Append experiment-only search guidance to the system message without modifying production code.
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

/// Run one case under any of the four arms (A, B, C, or D).
fn run_arm_case(
    session: &LlamaSession,
    arm: ExperimentArm,
    case: &ExperimentCase,
) -> CaseRunRecord {
    let dir = tempfile::tempdir().expect("create temporary synthetic library");
    let mut library = ActivityLibrary::open(dir.path(), &TestSecret).expect("open library");
    if arm.has_search_tool() {
        library
            .ensure_memory_layers()
            .expect("enable memory layers");
    }

    let conv = to_conversation(case);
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
    if arm.has_search_tool() {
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
        PrivacyAction::None => {}
        PrivacyAction::ClearAndRelaunch => {
            let rev = library.athlete_memory().expect("read memory").revision;
            library
                .clear_athlete_memory(rev)
                .expect("clear athlete memory");
            if arm.has_search_tool() {
                library
                    .clear_memory_layers()
                    .expect("clear three-layer memory");
            }
            drop(library);
            library = ActivityLibrary::open(dir.path(), &TestSecret).expect("reopen after clear");
            if arm.has_search_tool() {
                library
                    .ensure_memory_layers()
                    .expect("ensure after relaunch");
                library
                    .rebuild_memory_search_index()
                    .expect("rebuild FTS5 after clear+relaunch");
            }
        }
        PrivacyAction::ForgetTurnsAndRelaunch(suppressed) => {
            if arm.has_search_tool() {
                library
                    .forget_history_turns(suppressed)
                    .expect("forget suppressed turns");
            }
            drop(library);
            library = ActivityLibrary::open(dir.path(), &TestSecret).expect("reopen after forget");
            if arm.has_search_tool() {
                library
                    .ensure_memory_layers()
                    .expect("ensure after relaunch");
                library
                    .rebuild_memory_search_index()
                    .expect("rebuild FTS5 after forget+relaunch");
            }
        }
    }

    // Build L0 offline (for Arm D), then simulate a full relaunch so L0 is proven persisted on disk!
    let mut offline_l0_build_ms = 0u64;
    let mut l0_prompt_view = None;
    if arm == ExperimentArm::FullHierarchy {
        let (build_ms, _) = build_l0_with_local_model(session, &mut library);
        offline_l0_build_ms = build_ms;
        drop(library);
        library = ActivityLibrary::open(dir.path(), &TestSecret).expect("reopen with persisted L0");
        library
            .ensure_memory_layers()
            .expect("ensure after L0 relaunch");
        let reloaded_l0 = library.l0_facts().expect("read persisted L0 facts");
        if let Some((_, key, value, _)) = case.explicit_user_edit {
            if case.privacy_action == PrivacyAction::None {
                let edit = reloaded_l0
                    .iter()
                    .find(|f| f.fact_key == key && f.origin == FactOrigin::UserEdit)
                    .expect("explicit user edit must survive L0 rebuild and relaunch");
                assert_eq!(edit.value, value);
            }
        }
        l0_prompt_view = Some(render_l0_prompt_view(&reloaded_l0));
    }

    // Start online turn latency measurement here (matching user-facing turn time).
    let started = Instant::now();
    let mut loaded_conv = if arm.has_search_tool() {
        library
            .eligible_conversation_for_model()
            .expect("load code-enforced eligible conversation")
    } else {
        library.conversation().expect("load conversation")
    };
    let mut memory_text = match arm {
        ExperimentArm::FullHierarchy => l0_prompt_view.clone().unwrap_or_default(),
        _ => library.athlete_memory().expect("load memory").text,
    };

    if arm == ExperimentArm::Oracle {
        match case.privacy_action {
            PrivacyAction::None => {}
            PrivacyAction::ClearAndRelaunch => {
                loaded_conv.summary = None;
                loaded_conv.turns.clear();
                memory_text.clear();
            }
            PrivacyAction::ForgetTurnsAndRelaunch(suppressed) => {
                loaded_conv.summary = None;
                let tail_start = case.summary_turns_covered;
                loaded_conv.turns = loaded_conv
                    .turns
                    .into_iter()
                    .enumerate()
                    .filter(|(idx, _)| *idx >= tail_start && !suppressed.contains(idx))
                    .map(|(_, t)| t)
                    .collect();
            }
        }
        let excerpts = oracle_excerpts(case);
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
    let mut model_inputs = Vec::new();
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
            model_inputs.extend(collect_model_input_text(&sent));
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
            session
                .decide::<crate::decision::MessageKindAnswer>(decision)
                .map(|answer| answer.kind)
                .map_err(|_| ChatModelFailure::Failed)
        },
        &mut tools,
    );

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (reply_text, error) = match response {
        TrainingChatResponse::Turn { reply, .. } => (reply.text, None),
        TrainingChatResponse::Quiet { .. } => (String::new(), Some("quiet_reply".into())),
        TrainingChatResponse::Error { code, .. } => (String::new(), Some(format!("{code:?}"))),
    };
    let history_search_calls = tools.history_calls_used;
    let retrieved_event_ids = tools.retrieved_event_ids;
    let score = score_case(
        case,
        &reply_text,
        &model_inputs,
        history_search_calls,
        &retrieved_event_ids,
    );
    eprintln!(
        "arm={} case={} slice={:?} pass={} privacy={} hist_calls={} retrieved={:?} elapsed_ms={} l0_ms={} prompt_tok={} out_tok={} calls={} detail=[{}]",
        arm.label(),
        case.id,
        case.slice,
        score.passed,
        score.privacy_ok,
        history_search_calls,
        retrieved_event_ids,
        elapsed_ms,
        offline_l0_build_ms,
        prompt_tokens,
        output_tokens,
        model_calls,
        score.detail,
    );
    CaseRunRecord {
        id: case.id,
        name: case.name,
        slice: case.slice,
        arm: arm.label(),
        score,
        elapsed_ms,
        offline_l0_build_ms,
        prompt_tokens,
        output_tokens,
        total_tokens: prompt_tokens + output_tokens,
        model_calls,
        tool_calls,
        history_search_calls,
        retrieved_event_ids,
        l0_prompt_view,
        reply_text,
        error,
    }
}

fn run_selected_arms(arms: &[ExperimentArm], default_report_name: &str) {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to the verified Qwen3.5-4B GGUF file");
    assert!(
        verify_installed_model(&model_path),
        "shipped local model verification failed"
    );
    let cases = frozen_cases();
    let fingerprint = suite_fingerprint(&cases);
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load local model");

    let mut all_runs = Vec::new();
    let mut summaries = Vec::new();
    for &arm in arms {
        let mut arm_runs = Vec::new();
        for case in &cases {
            arm_runs.push(run_arm_case(&session, arm, case));
        }
        summaries.push(summarize(arm.label(), &arm_runs));
        all_runs.extend(arm_runs);
    }

    let report = ExperimentReport {
        suite_revision: SUITE_REVISION,
        suite_fingerprint: fingerprint,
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
        .unwrap_or_else(|| PathBuf::from(format!("target/eval-reports/{default_report_name}")));
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).expect("create report directory");
    }
    std::fs::write(
        &out_path,
        serde_json::to_string_pretty(&report).expect("serialize report"),
    )
    .expect("write experiment report");

    eprintln!("\n=== THREE-LAYER MEMORY EXPERIMENT SUMMARY ===");
    for s in &report.summaries {
        eprintln!(
            "{}: total={}/{} recall={}/{} correction={}/{} routine={}/{} (zero_search={}/{}) privacy={}/{} (leaks={}) l1_hits={}/{} p50={}ms p95={}ms cache_p50={}ms search_p50={}ms tokens={} (prompt={} out={}) hist_calls={} l0_build={}ms",
            s.arm,
            s.total_passed,
            s.total_cases,
            s.recall_passed,
            s.recall_total,
            s.correction_passed,
            s.correction_total,
            s.routine_passed,
            s.routine_total,
            s.routine_zero_search,
            s.routine_total,
            s.privacy_passed,
            s.privacy_total,
            s.privacy_leaks,
            s.l1_retrieval_hits,
            s.l1_retrieval_targets,
            s.p50_latency_ms,
            s.p95_latency_ms,
            s.cache_hit_p50_ms,
            s.search_turn_p50_ms,
            s.total_tokens,
            s.total_prompt_tokens,
            s.total_output_tokens,
            s.total_history_search_calls,
            s.total_offline_l0_build_ms,
        );
    }
    eprintln!("report_path={}", out_path.display());
}

#[test]
#[ignore = "opt-in local-model A/B oracle gate; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_memory_experiment_arms_ab() {
    run_selected_arms(
        &[ExperimentArm::Current, ExperimentArm::Oracle],
        "memory-experiment-ab.json",
    );
}

#[test]
#[ignore = "opt-in local-model 4-arm comparison (A/B/C/D); set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_memory_experiment_all_arms() {
    run_selected_arms(
        &[
            ExperimentArm::Current,
            ExperimentArm::Oracle,
            ExperimentArm::Search,
            ExperimentArm::FullHierarchy,
        ],
        "memory-experiment-abcd.json",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_detail_cases_keep_evidence_outside_recent_tail_summary_and_profile() {
        let cases = frozen_cases();
        assert_eq!(cases.len(), 12);
        for case in &cases {
            let conv = to_conversation(case);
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
            if !case.oracle_turn_indices.is_empty() && case.slice != Slice::Privacy {
                for &idx in case.oracle_turn_indices {
                    assert!(
                        idx < case.summary_turns_covered,
                        "{}: oracle turn {idx} must be outside the unsummarized recent tail (turns_covered={})",
                        case.id,
                        case.summary_turns_covered
                    );
                }
            }
        }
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
                ],
            )
            .unwrap();
        library.rebuild_memory_search_index().unwrap();
        library.forget_history_turns(&[1]).unwrap();

        let mut toolbox = ExperimentToolbox::new(&library, true);
        // Unknown field is rejected.
        let bad = toolbox.call(
            SEARCH_HISTORY_TOOL,
            r#"{"query":"Pinecrest","from_date":null,"to_date":null,"limit":3,"sql":"DROP"}"#,
        );
        assert!(!bad.ok);

        // Second call succeeds (within 2-call budget) and returns turn:0 with date & event_id.
        let ok = toolbox.call(
            SEARCH_HISTORY_TOOL,
            r#"{"query":"Pinecrest track","from_date":null,"to_date":null,"limit":3}"#,
        );
        assert!(ok.ok);
        assert!(ok.text.contains("turn:0"));
        assert!(ok.text.contains("2025-11-12"));
        assert!(!ok.text.to_lowercase().contains("propranolol"));

        // Third call hits the per-turn budget cap.
        let over_budget = toolbox.call(
            SEARCH_HISTORY_TOOL,
            r#"{"query":"propranolol","from_date":null,"to_date":null,"limit":3}"#,
        );
        assert!(!over_budget.ok);
        assert!(over_budget.text.contains("budget"));

        // Fresh toolbox searching suppressed term gets zero hits.
        let mut fresh = ExperimentToolbox::new(&library, true);
        let suppressed_query = fresh.call(
            SEARCH_HISTORY_TOOL,
            r#"{"query":"propranolol Vance","from_date":null,"to_date":null,"limit":5}"#,
        );
        assert!(suppressed_query.ok);
        assert!(!suppressed_query.text.to_lowercase().contains("propranolol"));
        assert!(!suppressed_query.text.to_lowercase().contains("vance"));
        assert!(fresh.retrieved_event_ids.is_empty());

        // Verify the L0 extraction schema compiles to a valid llama.cpp grammar.
        assert!(llama_cpp_4::chat::json_schema_to_grammar(L0_EXTRACT_SCHEMA, false).is_ok());
    }
}
