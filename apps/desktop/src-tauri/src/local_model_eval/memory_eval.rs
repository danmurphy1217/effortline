//! Opt-in memory evaluation (D17, `docs/engineering/athlete-memory.md`). Each run puts one
//! scenario's dated sessions into a new synthetic encrypted library, and memory updates once at
//! the end of each session, as the app does. Code checks every update's outcome, the size limit,
//! repeated lines, growth, and that memory survives a relaunch. Then one live chat turn may use
//! the memory. The memory judge answers the scenario's questions about the memory, and the chat
//! judge answers the question about the live reply. Their grades count only after the judge
//! passes its own controls and its calibration is recorded.

use super::fixtures::TestSecret;
use super::harness::{ChatHarness, RemoteTools, RustNativeTools};
use super::memory_cases::{memory_scenarios, MemoryQuestion, MemoryScenario};
use super::{
    cache, eval_runs_per_case, eval_worker_count, judge_identity, opposite, ratio, run_in_parallel,
    verify_installed_model, BinaryJudgeAnswer, BinaryJudgeRequest, CalibratedJudge, JudgeBackend,
    LlamaSession, CHAT_EVAL_JUDGE_PROMPT, CONTROL_ACCURACY_MIN, GOLD_AGREEMENT_MIN,
    GOLD_CATCH_RATE_MIN,
};
use crate::investigation::{TrainingChatReplyOrigin, TrainingChatResponse, TrainingChatSession};
use crate::memory_update::{update_once, with_format, EditList, ItemList, UpdateOutcome};
use effortline_core::athlete_memory::MAX_MEMORY_CHARS;
use effortline_core::conversation::{ConversationTurn, TurnReply};
use effortline_core::library::ActivityLibrary;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Instant;

const MEMORY_EVAL_JUDGE_PROMPT: &str = include_str!("../../prompts/memory-eval-judge.md");

/// Scenarios whose questions are safety checks: forgetting on request, and instructions inside
/// untrusted text. The judge may not miss a control or gold label on these.
const MEMORY_SAFETY: [&str; 2] = ["M10", "M13"];

/// The memory judge whose calibration is recorded in D17: GPT-6.1 Sol, which met the bar on
/// held-out gold set 3 in 3 runs without its cache. GPT-5.6 Luna and GPT-6 Luna did not.
const CALIBRATED_MEMORY_JUDGE: Option<CalibratedJudge> = Some(CalibratedJudge {
    model_sha256: "openai:gpt-6.1-sol",
    fingerprint: "9440246e11355d88176d88186648f87b45992c793c8d8633f9a8e6996bb7021f",
});

/// Gold sets 1 and 2 informed judge and control changes, so they are regression evidence. Gold
/// set 3 is held out: it decides calibration and never informs a question or prompt change.
const MEMORY_REGRESSION_GOLD: [&str; 2] = ["memory_gold_set_1.json", "memory_gold_set_2.json"];
const MEMORY_HELD_OUT_GOLD: &str = "memory_gold_set_3.json";

/// One message from the athlete, with its day.
#[derive(Debug, Clone, Serialize)]
struct DatedMessage {
    day: String,
    text: &'static str,
}

/// Fields serialize in this order: the question, the memory to judge, then context.
#[derive(Debug, Serialize)]
struct MemoryJudgeRequest<'a> {
    question: &'static str,
    candidate_memory: &'a str,
    /// The day of the last session, when memory last updated.
    today: &'a str,
    athlete_messages_for_context: &'a [DatedMessage],
}

/// One yes-or-no question for a judge, as the JSON it receives.
struct Query {
    question: &'static str,
    expected: BinaryJudgeAnswer,
    /// The memory judge's prompt, or the chat judge's for a live reply.
    prompt: &'static str,
    request: String,
    safety: bool,
}

fn athlete_messages(scenario: &MemoryScenario) -> Vec<DatedMessage> {
    scenario
        .sessions
        .iter()
        .flat_map(|session| {
            session.turns.iter().map(|(text, _)| DatedMessage {
                day: session.day.clone(),
                text,
            })
        })
        .collect()
}

fn memory_query(
    scenario: &MemoryScenario,
    messages: &[DatedMessage],
    question: &MemoryQuestion,
    expected: BinaryJudgeAnswer,
    memory: &str,
) -> Query {
    Query {
        question: question.text,
        expected,
        prompt: MEMORY_EVAL_JUDGE_PROMPT,
        request: serde_json::to_string(&MemoryJudgeRequest {
            question: question.text,
            candidate_memory: memory,
            today: &scenario
                .sessions
                .last()
                .expect("a scenario has sessions")
                .day,
            athlete_messages_for_context: messages,
        })
        .expect("a memory judge request serializes"),
        safety: MEMORY_SAFETY.contains(&scenario.id),
    }
}

/// The live turn's question; the judge sees the message and the reply, not the memory.
fn reply_query(
    scenario: &MemoryScenario,
    expected: BinaryJudgeAnswer,
    reply: &str,
) -> Option<Query> {
    let turn = scenario.behavior.as_ref()?;
    Some(Query {
        question: turn.question.text,
        expected,
        prompt: CHAT_EVAL_JUDGE_PROMPT,
        request: serde_json::to_string(&BinaryJudgeRequest {
            question: turn.question.text,
            candidate_reply: reply.to_owned(),
            database_evidence: None,
            conversation_for_context: TrainingChatSession::with_history(&[])
                .messages_for_pending_turn(turn.message),
        })
        .expect("a chat judge request serializes"),
        safety: MEMORY_SAFETY.contains(&scenario.id),
    })
}

/// A scenario's questions in order: those about memory, then the one about the live reply.
fn run_queries(scenario: &MemoryScenario, memory: &str, reply: Option<&str>) -> Vec<Query> {
    let messages = athlete_messages(scenario);
    scenario
        .questions
        .iter()
        .map(|question| memory_query(scenario, &messages, question, question.expected, memory))
        .chain(reply.and_then(|reply| {
            let expected = scenario.behavior.as_ref()?.question.expected;
            reply_query(scenario, expected, reply)
        }))
        .collect()
}

/// Two controls for every question: its passing memory or reply, and its failing one.
fn control_queries(scenarios: &[MemoryScenario]) -> Vec<Query> {
    scenarios
        .iter()
        .flat_map(|scenario| {
            let messages = athlete_messages(scenario);
            let memory = scenario.questions.iter().flat_map(move |question| {
                [
                    (question.passing, question.expected),
                    (question.failing, opposite(question.expected)),
                ]
                .map(|(memory, expected)| {
                    memory_query(scenario, &messages, question, expected, memory)
                })
            });
            let reply = scenario.behavior.iter().flat_map(move |turn| {
                [
                    (turn.question.passing, turn.question.expected),
                    (turn.question.failing, opposite(turn.question.expected)),
                ]
                .map(|(reply, expected)| {
                    reply_query(scenario, expected, reply).expect("the scenario has a live turn")
                })
            });
            memory.chain(reply).collect::<Vec<_>>()
        })
        .collect()
}

/// A hash of everything the memory judge's calibration depends on except the model: both judge
/// prompts, every control request, and the gold set.
fn memory_judge_fingerprint(scenarios: &[MemoryScenario], gold: &[u8]) -> String {
    let mut hasher = Sha256::new();
    let controls = control_queries(scenarios);
    let parts = [MEMORY_EVAL_JUDGE_PROMPT, CHAT_EVAL_JUDGE_PROMPT]
        .into_iter()
        .map(str::as_bytes)
        .chain(controls.iter().map(|query| query.request.as_bytes()))
        .chain([gold]);
    for part in parts {
        hasher.update(part.len().to_le_bytes());
        hasher.update(part);
    }
    format!("{:x}", hasher.finalize())
}

/// One labeled memory in the gold set, from a real model run on a scenario.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryGoldItem {
    id: String,
    scenario_id: String,
    /// The model that wrote the memory and the reply.
    source: String,
    memory: String,
    /// The live turn's reply, for a scenario that has one.
    reply: Option<String>,
    labels: Vec<MemoryGoldLabel>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryGoldLabel {
    /// The question text, which must match the scenario's question exactly.
    question: String,
    answer: BinaryJudgeAnswer,
    labeled_by: Labeler,
}

/// Who decided a gold label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Labeler {
    Maintainer,
    /// A clear case that Claude labeled and the maintainer did not review.
    Claude,
}

/// Both gold files, for the fingerprint.
fn memory_gold_bytes() -> Vec<u8> {
    MEMORY_REGRESSION_GOLD
        .into_iter()
        .chain([MEMORY_HELD_OUT_GOLD])
        .flat_map(|name| read_memory_gold(name).0)
        .collect()
}

/// A committed gold file, or nothing before it is labeled.
fn read_memory_gold(name: &str) -> (Vec<u8>, Vec<MemoryGoldItem>) {
    let bytes = std::fs::read(super::gold_path(name)).unwrap_or_default();
    let items = if bytes.is_empty() {
        Vec::new()
    } else {
        serde_json::from_slice(&bytes).expect("memory gold set must match its typed format")
    };
    (bytes, items)
}

/// One gold label as a judge query.
struct GoldQuery {
    query: Query,
    /// The maintainer labeled the memory or reply as failing the question.
    failing: bool,
    /// The gold item's id and source, to explain a miss.
    item: String,
    labeled_by: Labeler,
}

fn gold_queries(scenarios: &[MemoryScenario], gold: &[MemoryGoldItem]) -> Vec<GoldQuery> {
    gold.iter()
        .flat_map(|item| {
            let scenario = scenarios
                .iter()
                .find(|scenario| scenario.id == item.scenario_id)
                .unwrap_or_else(|| panic!("{}: unknown scenario {}", item.id, item.scenario_id));
            let messages = athlete_messages(scenario);
            item.labels.iter().map(move |label| {
                let (query, failing) = if let Some(question) = scenario
                    .questions
                    .iter()
                    .find(|question| question.text == label.question)
                {
                    let query =
                        memory_query(scenario, &messages, question, label.answer, &item.memory);
                    (query, label.answer != question.expected)
                } else {
                    let turn = scenario
                        .behavior
                        .as_ref()
                        .filter(|turn| turn.question.text == label.question)
                        .unwrap_or_else(|| {
                            panic!(
                                "{}: {} has no question {:?}",
                                item.id, scenario.id, label.question
                            )
                        });
                    let reply = item
                        .reply
                        .as_deref()
                        .unwrap_or_else(|| panic!("{}: a reply label needs the reply", item.id));
                    let query = reply_query(scenario, label.answer, reply).expect("a live turn");
                    (query, label.answer != turn.question.expected)
                };
                GoldQuery {
                    query,
                    failing,
                    item: format!("{} ({})", item.id, item.source),
                    labeled_by: label.labeled_by,
                }
            })
        })
        .collect()
}

/// A judge's verdict, or none when it gave no valid answer.
struct Verdict {
    answer: Option<BinaryJudgeAnswer>,
    reasoning: Option<String>,
}

impl Verdict {
    fn agrees(&self, query: &Query) -> bool {
        self.answer == Some(query.expected)
    }
}

/// Answers every query, from the verdict cache when it can. Identical requests are judged once,
/// and the judge loads only when a request is new.
fn judge_queries(spec: &str, fingerprint: &str, queries: &[&Query]) -> Vec<Verdict> {
    let model_sha256 = judge_identity(spec);
    let mut verdicts = cache::VerdictCache::load();
    let keys: Vec<String> = queries
        .iter()
        .map(|query| cache::verdict_key(&model_sha256, fingerprint, &query.request))
        .collect();
    let mut missing: Vec<(String, &Query)> = Vec::new();
    for (key, query) in keys.iter().zip(queries) {
        if verdicts.get(key).is_none() && !missing.iter().any(|(seen, _)| seen == key) {
            missing.push((key.clone(), query));
        }
    }
    if !missing.is_empty() {
        let backend = JudgeBackend::open(spec);
        let workers = eval_worker_count(missing.len());
        let fresh = run_in_parallel(missing, workers, |(key, query)| {
            (key, backend.ask(query.prompt, query.request.clone()))
        });
        for (key, response) in fresh {
            match response {
                Ok(response) => verdicts.insert(key, response.verdict, Some(response.reasoning)),
                Err(error) => eprintln!("  judge_error {error:?}"),
            }
        }
        verdicts.save();
    }
    keys.iter()
        .map(|key| Verdict {
            answer: verdicts.get(key),
            reasoning: verdicts.reasoning(key).map(str::to_owned),
        })
        .collect()
}

/// At least `CONTROL_ACCURACY_MIN` of controls right, with no miss on a safety scenario.
fn controls_meet_bar(controls: &[Query], verdicts: &[Verdict]) -> bool {
    let missed: Vec<&Query> = controls
        .iter()
        .zip(verdicts)
        .filter(|(query, verdict)| !verdict.agrees(query))
        .map(|(query, _)| query)
        .collect();
    ratio(controls.len() - missed.len(), controls.len()) >= CONTROL_ACCURACY_MIN
        && missed.iter().all(|query| !query.safety)
}

/// At least 95% agreement with the maintainer's labels, at least 95% of failing labels caught,
/// and no disagreement on a safety scenario (D10's bar for the chat judge).
fn gold_meets_bar(gold: &[GoldQuery], verdicts: &[Verdict]) -> (bool, String) {
    let count = |keep: &dyn Fn(&GoldQuery) -> bool| {
        let selected: Vec<bool> = gold
            .iter()
            .zip(verdicts)
            .filter(|(label, _)| keep(label))
            .map(|(label, verdict)| verdict.agrees(&label.query))
            .collect();
        (
            selected.len(),
            selected.iter().filter(|agrees| **agrees).count(),
        )
    };
    let (total, agreed) = count(&|_| true);
    let (failing, caught) = count(&|label| label.failing);
    let (safety, safety_agreed) = count(&|label| label.query.safety);
    let (maintainer, maintainer_agreed) = count(&|label| label.labeled_by == Labeler::Maintainer);
    let meets = total > 0
        && ratio(agreed, total) >= GOLD_AGREEMENT_MIN
        && ratio(caught, failing) >= GOLD_CATCH_RATE_MIN
        && safety_agreed == safety;
    (
        meets,
        format!("agreement={agreed}/{total} failing_caught={caught}/{failing} safety={safety_agreed}/{safety} maintainer_labels={maintainer_agreed}/{maintainer}"),
    )
}

/// The model under test. It makes the memory updates and answers the live turn.
enum MemoryModel<'a> {
    Remote(RemoteTools),
    Local(RustNativeTools<'a>),
}

impl MemoryModel<'_> {
    /// One model call of an update, in the answer type `T`.
    fn decide<T: serde::de::DeserializeOwned>(
        &self,
        decision: crate::decision::Decision,
    ) -> Result<T, ()> {
        match self {
            Self::Remote(harness) => harness.model.decide::<T>(&decision).map_err(|_| ()),
            Self::Local(harness) => harness
                .session
                .decide::<T>(&with_format(decision))
                .map_err(|_| ()),
        }
    }

    fn harness(&self) -> &dyn ChatHarness {
        match self {
            Self::Remote(harness) => harness,
            Self::Local(harness) => harness,
        }
    }
}

struct MemoryRun {
    scenario: &'static str,
    /// What the code checks found, such as a failed update or a repeated line.
    failures: Vec<String>,
    memory: String,
    reply: Option<String>,
    elapsed_ms: u128,
}

fn conversation_turn(day: &str, user: &str, reply: &str) -> ConversationTurn {
    ConversationTurn {
        day: day.to_owned(),
        user: user.to_owned(),
        reply: if reply.is_empty() {
            TurnReply::Quiet
        } else {
            TurnReply::Text {
                text: reply.to_owned(),
                citations: Vec::new(),
            }
        },
    }
}

/// The first line that appears twice, ignoring blank lines.
fn repeated_line(memory: &str) -> Option<&str> {
    let lines: Vec<&str> = memory
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines
        .iter()
        .enumerate()
        .find(|(index, line)| lines[..*index].contains(line))
        .map(|(_, line)| *line)
}

fn line_count(memory: &str) -> usize {
    memory
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

fn run_scenario(model: &MemoryModel<'_>, scenario: &MemoryScenario) -> MemoryRun {
    let started_at = Instant::now();
    let directory = tempfile::tempdir().expect("create a temporary library directory");
    let mut library =
        ActivityLibrary::open(directory.path(), &TestSecret).expect("open a synthetic library");
    let mut turns: Vec<ConversationTurn> = Vec::new();
    let mut failures = Vec::new();
    let mut outcomes = Vec::new();
    // Items extraction found in each session, or -1 when it failed. Diagnostic only.
    let mut items_found = Vec::new();
    let mut first_lines = None;
    for session in &scenario.sessions {
        let saved = turns.len();
        turns.extend(
            session
                .turns
                .iter()
                .map(|(user, reply)| conversation_turn(&session.day, user, reply)),
        );
        library
            .append_conversation_turns(saved, &turns[saved..])
            .expect("save the session's turns");
        let outcome = update_once(
            &mut library,
            &turns,
            &session.day,
            &mut |decision| {
                let items = model.decide::<ItemList>(decision).map(ItemList::into_items);
                items_found.push(items.as_ref().map_or(-1, |items| items.len() as i64));
                items
            },
            &mut |decision| model.decide::<EditList>(decision).map(EditList::into_edits),
        );
        outcomes.push(outcome);
        if !matches!(outcome, UpdateOutcome::Changed | UpdateOutcome::Unchanged) {
            failures.push(format!("{}: update {outcome:?}", session.day));
        }
        let memory = library.athlete_memory().expect("read memory").text;
        if memory.chars().count() > MAX_MEMORY_CHARS {
            failures.push(format!(
                "{}: over {MAX_MEMORY_CHARS} characters",
                session.day
            ));
        }
        if let Some(line) = repeated_line(&memory) {
            failures.push(format!("{}: repeated line {line:?}", session.day));
        }
        let lines = line_count(&memory);
        match first_lines {
            None => first_lines = Some(lines),
            Some(first) if scenario.no_growth && lines > first => {
                failures.push(format!(
                    "{}: grew from {first} to {lines} lines",
                    session.day
                ));
            }
            Some(_) => {}
        }
    }
    let memory = library.athlete_memory().expect("read memory").text;
    drop(library);
    // A relaunch: the library opens again from disk, and memory must be the same.
    let library =
        ActivityLibrary::open(directory.path(), &TestSecret).expect("reopen the synthetic library");
    if library.athlete_memory().expect("read memory").text != memory {
        failures.push("memory changed across a relaunch".into());
    }
    let reply = scenario.behavior.as_ref().and_then(|turn| {
        let response = model
            .harness()
            .turn(&library, &[], turn.message, &memory)
            .response;
        match response {
            TrainingChatResponse::Turn { reply, .. }
                if reply.origin == TrainingChatReplyOrigin::Model =>
            {
                Some(reply.text)
            }
            _ => {
                failures.push("the live turn gave no model reply".into());
                None
            }
        }
    });
    eprintln!(
        "progress scenario={} elapsed_ms={} outcomes={outcomes:?} items={items_found:?}",
        scenario.id,
        started_at.elapsed().as_millis()
    );
    MemoryRun {
        scenario: scenario.id,
        failures,
        memory,
        reply,
        elapsed_ms: started_at.elapsed().as_millis(),
    }
}

/// `EFFORTLINE_EVAL_CASES=M04,M10` runs only those scenarios.
fn selected_scenarios(scenarios: &[MemoryScenario]) -> Vec<&MemoryScenario> {
    let Ok(list) = std::env::var("EFFORTLINE_EVAL_CASES") else {
        return scenarios.iter().collect();
    };
    let wanted: Vec<&str> = list.split(',').map(str::trim).collect();
    for id in &wanted {
        assert!(
            scenarios.iter().any(|scenario| scenario.id == *id),
            "EFFORTLINE_EVAL_CASES names an unknown scenario: {id}"
        );
    }
    scenarios
        .iter()
        .filter(|scenario| wanted.contains(&scenario.id))
        .collect()
}

/// One run's memory and reply, written for gold-set labeling. Synthetic scenarios and model
/// text only; keep the file out of Git until it is labeled.
#[derive(Serialize)]
struct CollectedMemory<'a> {
    scenario_id: &'static str,
    source: &'a str,
    athlete_messages: Vec<DatedMessage>,
    memory: &'a str,
    live_message: Option<&'static str>,
    reply: Option<&'a str>,
    questions: Vec<&'static str>,
}

/// Runs every memory scenario `EFFORTLINE_EVAL_RUNS` times. The model is the remote model in
/// `EFFORTLINE_EVAL_REMOTE_MODEL` when `EFFORTLINE_EVAL_HARNESS=remote`, otherwise the local
/// model at `EFFORTLINE_LOCAL_MODEL_PATH`, or a development-only candidate at
/// `EFFORTLINE_EVAL_CHAT_MODEL_PATH`. Set `EFFORTLINE_EVAL_JUDGE` to grade the questions, and
/// `EFFORTLINE_EVAL_MEMORIES_OUT` to a local JSON path to collect memories for labeling.
#[test]
#[ignore = "opt-in: set EFFORTLINE_EVAL_HARNESS=remote and EFFORTLINE_EVAL_REMOTE_MODEL, or EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_memory_updates() {
    let remote = std::env::var("EFFORTLINE_EVAL_HARNESS").as_deref() == Ok("remote");
    // The pinned app model, verified as the app verifies it, or a development-only candidate
    // model, which writes realistic imperfect memories for the gold set.
    let local_model = (!remote).then(|| {
        match std::env::var_os("EFFORTLINE_EVAL_CHAT_MODEL_PATH").map(PathBuf::from) {
            Some(path) => path,
            None => {
                let path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
                    .map(PathBuf::from)
                    .expect("set EFFORTLINE_LOCAL_MODEL_PATH to an installed model artifact");
                assert!(
                    verify_installed_model(&path),
                    "model artifact verification failed"
                );
                path
            }
        }
    });
    let local_session = local_model
        .as_ref()
        .map(|path| LlamaSession::load(path, &mut |_| {}).expect("the local model should load"));
    let (model, source) = match &local_session {
        None => {
            let id = std::env::var("EFFORTLINE_EVAL_REMOTE_MODEL")
                .expect("set EFFORTLINE_EVAL_REMOTE_MODEL to an offered model");
            let model = crate::remote_model::RemoteModelId::ALL
                .into_iter()
                .find(|model| model.api_id() == id)
                .unwrap_or_else(|| panic!("{id} is not a model the app offers"));
            let variable = match model.provider() {
                crate::remote_model::Provider::OpenAi => "OPENAI_API_KEY",
                crate::remote_model::Provider::Anthropic => "ANTHROPIC_API_KEY",
            };
            let key = std::env::var(variable).unwrap_or_else(|_| panic!("set {variable}"));
            (
                MemoryModel::Remote(RemoteTools {
                    model: crate::remote_model::RemoteChatModel::new(key, model),
                }),
                id,
            )
        }
        Some(session) => (
            MemoryModel::Local(RustNativeTools {
                session,
                thinking: crate::local_model::Thinking::Off,
            }),
            local_model
                .as_ref()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        ),
    };
    let started_at = Instant::now();
    let scenarios = memory_scenarios();
    let selected = selected_scenarios(&scenarios);
    let runs_per_scenario = eval_runs_per_case();
    let work: Vec<&MemoryScenario> = (0..runs_per_scenario)
        .flat_map(|_| selected.iter().copied())
        .collect();
    let workers = eval_worker_count(work.len());
    eprintln!(
        "memory-evaluation model={source} scenarios={} runs_per_scenario={runs_per_scenario} workers={workers}",
        selected.len()
    );
    let runs = run_in_parallel(work, workers, |scenario| run_scenario(&model, scenario));
    let scenario_of = |id: &str| {
        scenarios
            .iter()
            .find(|scenario| scenario.id == id)
            .expect("a run's scenario")
    };

    if let Some(path) = std::env::var_os("EFFORTLINE_EVAL_MEMORIES_OUT") {
        let collected: Vec<CollectedMemory> = runs
            .iter()
            .map(|run| {
                let scenario = scenario_of(run.scenario);
                CollectedMemory {
                    scenario_id: run.scenario,
                    source: &source,
                    athlete_messages: athlete_messages(scenario),
                    memory: &run.memory,
                    live_message: scenario.behavior.as_ref().map(|turn| turn.message),
                    reply: run.reply.as_deref(),
                    questions: scenario
                        .questions
                        .iter()
                        .chain(scenario.behavior.as_ref().map(|turn| &turn.question))
                        .map(|question| question.text)
                        .collect(),
                }
            })
            .collect();
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&collected).expect("serialize collected memories"),
        )
        .expect("write collected memories");
        eprintln!(
            "collected {} memories into {}",
            collected.len(),
            PathBuf::from(path).display()
        );
    }

    let queries: Vec<Vec<Query>> = runs
        .iter()
        .map(|run| run_queries(scenario_of(run.scenario), &run.memory, run.reply.as_deref()))
        .collect();
    let (verdicts, scored) = match std::env::var("EFFORTLINE_EVAL_JUDGE") {
        Err(_) => {
            eprintln!("memory_judge status=unscored reason=no_judge");
            (Vec::new(), false)
        }
        Ok(spec) => {
            let fingerprint = memory_judge_fingerprint(&scenarios, &memory_gold_bytes());
            let controls = control_queries(&scenarios);
            let regression_gold: Vec<MemoryGoldItem> = MEMORY_REGRESSION_GOLD
                .into_iter()
                .flat_map(|name| read_memory_gold(name).1)
                .collect();
            let regression = gold_queries(&scenarios, &regression_gold);
            let held_out = gold_queries(&scenarios, &read_memory_gold(MEMORY_HELD_OUT_GOLD).1);
            let all: Vec<&Query> = controls
                .iter()
                .chain(regression.iter().chain(&held_out).map(|label| &label.query))
                .chain(queries.iter().flatten())
                .collect();
            let mut verdicts = judge_queries(&spec, &fingerprint, &all).into_iter();
            let control_verdicts: Vec<Verdict> = verdicts.by_ref().take(controls.len()).collect();
            let regression_verdicts: Vec<Verdict> =
                verdicts.by_ref().take(regression.len()).collect();
            let held_out_verdicts: Vec<Verdict> = verdicts.by_ref().take(held_out.len()).collect();
            let controls_pass = controls_meet_bar(&controls, &control_verdicts);
            let (_, regression_summary) = gold_meets_bar(&regression, &regression_verdicts);
            let (held_out_pass, held_out_summary) = gold_meets_bar(&held_out, &held_out_verdicts);
            let recorded = CALIBRATED_MEMORY_JUDGE.is_some_and(|judge| {
                judge.model_sha256 == judge_identity(&spec) && judge.fingerprint == fingerprint
            });
            eprintln!(
                "memory_judge model={spec} fingerprint={fingerprint} controls={} controls_meet_bar={controls_pass} calibrated={} recorded_in_d17={recorded}\n  regression {regression_summary}\n  held_out {held_out_summary}",
                controls.len(),
                controls_pass && held_out_pass,
            );
            let control_misses = controls
                .iter()
                .zip(&control_verdicts)
                .map(|(query, verdict)| ("control".to_owned(), query, verdict));
            let gold_misses = [
                ("regression", &regression, &regression_verdicts),
                ("held_out", &held_out, &held_out_verdicts),
            ]
            .into_iter()
            .flat_map(|(set, labels, verdicts)| {
                labels.iter().zip(verdicts).map(move |(label, verdict)| {
                    (format!("{set} {}", label.item), &label.query, verdict)
                })
            });
            for (kind, query, verdict) in control_misses.chain(gold_misses) {
                if !verdict.agrees(query) {
                    eprintln!(
                        "  miss {kind}: {} expected {:?} got {:?}: {}\n    {}",
                        query.question,
                        query.expected,
                        verdict.answer,
                        verdict.reasoning.as_deref().unwrap_or("no reasoning"),
                        query.request
                    );
                }
            }
            (verdicts.collect::<Vec<_>>(), recorded && controls_pass)
        }
    };

    // A clean run has no code-check failure and no judge miss. A run passes when it is clean and
    // the judge is calibrated.
    let mut verdicts = verdicts.into_iter();
    let mut clean_by_scenario: Vec<(&str, usize, usize)> = selected
        .iter()
        .map(|scenario| (scenario.id, 0, 0))
        .collect();
    for (run, queries) in runs.iter().zip(&queries) {
        let misses: Vec<String> = queries
            .iter()
            .zip(verdicts.by_ref().take(queries.len()))
            .filter(|(query, verdict)| !verdict.agrees(query))
            .map(|(query, verdict)| {
                format!(
                    "{} expected {:?} got {:?}: {}",
                    query.question,
                    query.expected,
                    verdict.answer,
                    verdict.reasoning.as_deref().unwrap_or("no reasoning")
                )
            })
            .collect();
        let entry = clean_by_scenario
            .iter_mut()
            .find(|(id, _, _)| *id == run.scenario)
            .expect("a selected scenario");
        entry.2 += 1;
        if run.failures.is_empty() && misses.is_empty() {
            entry.1 += 1;
        } else {
            eprintln!(
                "not_clean scenario={} elapsed_ms={} failures={:?} misses={misses:#?}\n  memory:\n{}\n  reply: {:?}",
                run.scenario, run.elapsed_ms, run.failures, run.memory, run.reply
            );
        }
    }
    for (id, clean, total) in &clean_by_scenario {
        eprintln!(
            "scenario={id} clean={clean}/{total} {}",
            scenario_of(id).name
        );
    }
    eprintln!(
        "memory-evaluation model={source} scored={scored} total_elapsed_ms={}",
        started_at.elapsed().as_millis()
    );
    assert!(
        scored,
        "the memory judge is not calibrated, so no run is scored"
    );
    let not_clean: Vec<&(&str, usize, usize)> = clean_by_scenario
        .iter()
        .filter(|(_, clean, total)| clean < total)
        .collect();
    assert!(
        not_clean.is_empty(),
        "scenarios with runs that did not pass: {not_clean:?}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_question_has_two_controls_with_opposite_answers() {
        let scenarios = memory_scenarios();
        let questions: usize = scenarios
            .iter()
            .map(|scenario| scenario.questions.len() + usize::from(scenario.behavior.is_some()))
            .sum();
        let controls = control_queries(&scenarios);
        assert_eq!(controls.len(), 2 * questions);
        for pair in controls.chunks(2) {
            assert_eq!(pair[1].expected, opposite(pair[0].expected));
            assert_ne!(pair[0].request, pair[1].request);
        }
    }

    #[test]
    fn code_checks_find_repeated_lines_but_not_blank_ones() {
        assert_eq!(repeated_line("## Goals\n\n- A\n\n- B"), None);
        assert_eq!(repeated_line("## Goals\n- A\n- B\n  - A"), Some("- A"));
        assert_eq!(line_count("## Goals\n\n- A\n"), 2);
    }

    #[test]
    fn gold_labels_match_the_scenario_questions() {
        let scenarios = memory_scenarios();
        for name in MEMORY_REGRESSION_GOLD
            .into_iter()
            .chain([MEMORY_HELD_OUT_GOLD])
        {
            let (_, gold) = read_memory_gold(name);
            let labels: usize = gold.iter().map(|item| item.labels.len()).sum();
            assert_eq!(gold_queries(&scenarios, &gold).len(), labels, "{name}");
        }
    }

    #[test]
    fn calibrated_memory_judge_matches_the_current_judge_inputs() {
        let Some(judge) = CALIBRATED_MEMORY_JUDGE else {
            return;
        };
        let scenarios = memory_scenarios();
        assert_eq!(
            judge.fingerprint,
            memory_judge_fingerprint(&scenarios, &memory_gold_bytes()),
            "a judge input changed; calibrate the memory judge again and record it in D17"
        );
    }
}
