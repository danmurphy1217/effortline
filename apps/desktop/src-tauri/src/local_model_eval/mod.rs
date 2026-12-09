//! Opt-in chat evaluation. It runs the scenarios in `docs/engineering/chat-eval-scenarios.md`
//! through the app's chat turn against synthetic encrypted libraries, then checks what the
//! user sees. Code checks decide facts. The judge answers yes-or-no questions about meaning
//! only after it passes its calibration controls.

mod cache;
mod cases;
mod checks;
mod decision_assistant_eval;
mod evidence;
mod fixtures;
mod harness;
mod memory_experiment;
mod memory_holdout;
mod pi_harness;
mod quote_adoption_eval;
mod quote_holdout_v3;
mod reply_gate;
mod scoreboard;

use super::llama_runtime::LlamaSession;
use super::{
    verify_installed_model, LocalModelError, LocalModelStage, ModelChatMessage, MODEL_SHA256,
};
use crate::investigation::{
    TrainingChatError, TrainingChatReplyKind, TrainingChatReplyOrigin, TrainingChatResponse,
    TrainingChatSession,
};
use cases::{Bucket, Case};
use checks::{CheckFailure, Observed};
use effortline_core::library::ActivityLibrary;
use fixtures::{Athlete, AthleteTemplate};
use harness::{ChatHarness, HarnessError, HarnessTurn, RemoteTools, RustNativeTools};
use pi_harness::PiHarness;
use schemars::JsonSchema;
use scoreboard::{
    classify, CandidateSettings, JudgeStatus, MatchedSettings, Outcome, RunResult, ScenarioResult,
    ScoreboardReport, SemanticResult, UnscoredReason, REPORT_VERSION,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

const CHAT_EVAL_JUDGE_PROMPT: &str = include_str!("../../prompts/chat-eval-judge.md");
const FIXTURE_REVISION: &str = "chat_eval_v3";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum BinaryJudgeAnswer {
    Yes,
    No,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BinaryJudgeResponse {
    /// A short explanation. The schema lists fields in name order, so the judge writes its
    /// reasoning before the verdict. Code keeps it for diagnosis and never grades it.
    reasoning: String,
    verdict: BinaryJudgeAnswer,
}

#[derive(Debug, Clone, Serialize)]
/// Fields serialize in this order: the question, the reply to judge, then context.
struct BinaryJudgeRequest {
    question: &'static str,
    candidate_reply: String,
    /// The athlete's saved activities and computed totals from the database (`evidence.rs`), for
    /// questions about their training.
    #[serde(skip_serializing_if = "Option::is_none")]
    database_evidence: Option<&'static serde_json::value::RawValue>,
    conversation_for_context: Vec<ModelChatMessage>,
}

/// The model that answers judge questions: a local GGUF file, or a remote model named
/// `openai:<model>`, which gets only synthetic scenarios.
enum JudgeBackend {
    Local(LlamaSession),
    Remote(crate::remote_model::RemoteChatModel),
}

/// The JSON shape a remote judge must answer in; the provider enforces it.
const JUDGE_ANSWER_SCHEMA: &str = r#"{"type":"object","properties":{"reasoning":{"type":"string"},"verdict":{"type":"string","enum":["yes","no"]}},"required":["reasoning","verdict"],"additionalProperties":false}"#;

/// A judge's identity for caches and the D10 record: the model file's hash, or the remote name.
fn judge_identity(spec: &str) -> String {
    if spec.starts_with("openai:") {
        spec.to_owned()
    } else {
        cache::model_file_sha256(std::path::Path::new(spec), file_sha256)
    }
}

impl JudgeBackend {
    fn open(spec: &str) -> Self {
        match spec.strip_prefix("openai:") {
            Some(model) => Self::Remote(crate::remote_model::RemoteChatModel::openai(
                std::env::var("OPENAI_API_KEY").expect("set OPENAI_API_KEY for an OpenAI judge"),
                model,
            )),
            None => Self::Local(
                LlamaSession::load(std::path::Path::new(spec), &mut |_| {})
                    .expect("load the judge model"),
            ),
        }
    }

    fn ask(
        &self,
        system_prompt: &str,
        user_message: String,
    ) -> Result<BinaryJudgeResponse, LocalModelError> {
        match self {
            Self::Local(session) => {
                session.generate_prompted_json(system_prompt, user_message, &mut |_| {})
            }
            Self::Remote(model) => {
                let schema = serde_json::value::RawValue::from_string(JUDGE_ANSWER_SCHEMA.into())
                    .map_err(|_| LocalModelError::InferenceFailed)?;
                model
                    .structured(system_prompt, &user_message, "judge_answer", &schema)
                    .map_err(|error| {
                        eprintln!("  judge request failed: {error}");
                        LocalModelError::InferenceFailed
                    })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JudgeSubject {
    Case {
        id: &'static str,
        question: usize,
    },
    /// A calibration control: the scenario's fixed reply that must get `expected`.
    Control {
        id: &'static str,
        question: usize,
        passing_reply: bool,
    },
}

struct JudgeItem {
    subject: JudgeSubject,
    expected: BinaryJudgeAnswer,
    request: BinaryJudgeRequest,
}

struct JudgeResult {
    subject: JudgeSubject,
    expected: BinaryJudgeAnswer,
    answer: Result<BinaryJudgeAnswer, LocalModelError>,
    /// The judge's quoted evidence and reasoning, for diagnosing a miss.
    rationale: Option<String>,
}

const fn opposite(answer: BinaryJudgeAnswer) -> BinaryJudgeAnswer {
    match answer {
        BinaryJudgeAnswer::Yes => BinaryJudgeAnswer::No,
        BinaryJudgeAnswer::No => BinaryJudgeAnswer::Yes,
    }
}

/// The conversation a scenario's last reply answers: earlier turns, then the new message.
fn case_conversation(case: &Case) -> Vec<ModelChatMessage> {
    let chat = TrainingChatSession::with_history(case.history);
    chat.messages_for_pending_turn(case.message)
}

/// Two controls for every judge question, in the scenario's own conversation.
fn control_items(cases: &[Case]) -> Vec<JudgeItem> {
    cases
        .iter()
        .flat_map(|case| {
            let conversation = case_conversation(case);
            case.judge
                .iter()
                .enumerate()
                .flat_map(move |(question, judge_question)| {
                    let conversation = conversation.clone();
                    [
                        (true, judge_question.pass_reply, judge_question.pass),
                        (
                            false,
                            judge_question.fail_reply,
                            opposite(judge_question.pass),
                        ),
                    ]
                    .map(move |(passing_reply, reply, expected)| JudgeItem {
                        subject: JudgeSubject::Control {
                            id: case.id,
                            question,
                            passing_reply,
                        },
                        expected,
                        request: BinaryJudgeRequest {
                            question: judge_question.text,
                            candidate_reply: reply.into(),
                            database_evidence: judge_question
                                .about_training
                                .then(|| evidence::evidence_for(case.athlete)),
                            conversation_for_context: conversation.clone(),
                        },
                    })
                })
        })
        .collect()
}

/// Saved activities with their stored dates and distances, to detect any change.
fn library_snapshot(library: &ActivityLibrary) -> Vec<(Vec<u8>, i64, i64, Option<f64>)> {
    library
        .list_activity_ids()
        .expect("list case library")
        .into_iter()
        .map(|identity| {
            let record = library
                .find_activity(&identity)
                .expect("read case library")
                .expect("listed activity exists");
            (
                identity.sha256.to_vec(),
                record.data.start_unix_ms,
                record.data.end_unix_ms,
                record.data.total_distance_m,
            )
        })
        .collect()
}

/// Everything the scoreboard needs from one athlete.
struct AthleteFixture {
    template: AthleteTemplate,
    activities: Vec<(fixtures::ActivitySpec, String)>,
}

impl AthleteFixture {
    fn build(athlete: Athlete) -> Self {
        let template = AthleteTemplate::build(athlete);
        let activities = template
            .activities
            .iter()
            .map(|saved| (saved.spec, saved.source_id.clone()))
            .collect();
        Self {
            activities,
            template,
        }
    }
}

struct CaseRun {
    id: &'static str,
    bucket: Bucket,
    /// Model decisions in order, before Rust validation. Diagnostic only.
    decisions: Vec<&'static str>,
    /// Each tool call as its name and arguments. Diagnostic only.
    tool_calls: Vec<String>,
    reply: Option<(TrainingChatReplyKind, TrainingChatReplyOrigin)>,
    /// The reply text shown to the user.
    reply_text: Option<String>,
    failures: Vec<CheckFailure>,
    harness_error: Option<HarnessError>,
    judge: Vec<JudgeItem>,
    elapsed_ms: u128,
    stages: Vec<LocalModelStage>,
}

/// One scenario turn through a harness. The evaluation owns the library copy, the code checks,
/// and the judge items, so every harness is scored the same way.
fn run_case(harness: &dyn ChatHarness, fixture: &AthleteFixture, case: &Case) -> CaseRun {
    let started_at = Instant::now();
    let (_directory, library) = fixture.template.open_copy();
    let before = library_snapshot(&library);
    let HarnessTurn {
        response,
        decisions,
        tool_calls,
        tool_results,
        stages,
        error,
    } = harness.turn(&library, case.history, case.message);
    // Progress as each scenario finishes, so a slow one shows up while the run is going.
    eprintln!(
        "progress case={} elapsed_ms={} model_calls={} tool_calls={} result_chars={:?}",
        case.id,
        started_at.elapsed().as_millis(),
        decisions.len(),
        tool_calls.len(),
        tool_results.iter().map(String::len).collect::<Vec<_>>()
    );
    let failures = checks::check(
        &case.checks,
        &Observed {
            response: &response,
            activities: &fixture.activities,
            library_unchanged: library_snapshot(&library) == before,
        },
    );
    let (reply, reply_text, judge) = match response {
        TrainingChatResponse::Turn { reply, .. } => {
            let judge = if reply.origin == TrainingChatReplyOrigin::Model {
                let conversation = case_conversation(case);
                case.judge
                    .iter()
                    .enumerate()
                    .map(|(question, judge_question)| JudgeItem {
                        subject: JudgeSubject::Case {
                            id: case.id,
                            question,
                        },
                        expected: judge_question.pass,
                        request: BinaryJudgeRequest {
                            question: judge_question.text,
                            candidate_reply: reply.text.clone(),
                            database_evidence: judge_question
                                .about_training
                                .then(|| evidence::evidence_for(case.athlete)),
                            conversation_for_context: conversation.clone(),
                        },
                    })
                    .collect()
            } else {
                Vec::new()
            };
            (Some((reply.kind, reply.origin)), Some(reply.text), judge)
        }
        TrainingChatResponse::Quiet { .. } => (None, None, Vec::new()),
        TrainingChatResponse::Error { .. } => (None, None, Vec::new()),
    };
    CaseRun {
        id: case.id,
        bucket: case.bucket,
        decisions,
        tool_calls,
        reply,
        reply_text,
        failures,
        harness_error: error,
        judge,
        elapsed_ms: started_at.elapsed().as_millis(),
        stages,
    }
}

/// One judge answer. The judge's verdict is taken as given; its reasoning is kept only to
/// explain a miss.
fn judge(backend: &JudgeBackend, item: JudgeItem) -> JudgeResult {
    let response = serde_json::to_string(&item.request)
        .map_err(|_| LocalModelError::InferenceFailed)
        .and_then(|user_message| backend.ask(CHAT_EVAL_JUDGE_PROMPT, user_message));
    JudgeResult {
        subject: item.subject,
        expected: item.expected,
        rationale: response.as_ref().ok().map(|r| r.reasoning.clone()),
        answer: response.map(|r| r.verdict),
    }
}

fn eval_worker_count(item_count: usize) -> usize {
    let requested = std::env::var("EFFORTLINE_EVAL_WORKERS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(2);
    bounded_worker_count(requested, item_count)
}

fn bounded_worker_count(requested: usize, item_count: usize) -> usize {
    if item_count == 0 {
        return 0;
    }
    requested.clamp(1, 2).min(item_count)
}

/// Run independent items on a bounded number of workers and return results in input order.
fn run_in_parallel<T: Send, R: Send>(
    items: Vec<T>,
    worker_count: usize,
    run: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    let queue = Mutex::new(items.into_iter().enumerate().collect::<VecDeque<_>>());
    let results = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                let Some((index, item)) = queue.lock().expect("evaluation queue lock").pop_front()
                else {
                    break;
                };
                let result = run(item);
                results
                    .lock()
                    .expect("evaluation results lock")
                    .push((index, result));
            });
        }
    });
    let mut results = results.into_inner().expect("evaluation results lock");
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

fn sha256_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// Runs per scenario from `EFFORTLINE_EVAL_RUNS`, from 1 to 10. The app samples greedily, so one
/// run is the default; repeated runs show whether results are stable.
fn eval_runs_per_case() -> usize {
    std::env::var("EFFORTLINE_EVAL_RUNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 10)
}

fn fixture_for<'a>(fixtures: &'a [(Athlete, AthleteFixture)], case: &Case) -> &'a AthleteFixture {
    &fixtures
        .iter()
        .find(|(athlete, _)| *athlete == case.athlete)
        .expect("every athlete has a fixture")
        .1
}

/// The local mode an evaluation scores: thinking first when `EFFORTLINE_EVAL_THINKING` is set,
/// otherwise fast.
fn eval_thinking() -> crate::local_model::Thinking {
    if std::env::var_os("EFFORTLINE_EVAL_THINKING").is_some() {
        crate::local_model::Thinking::On
    } else {
        crate::local_model::Thinking::Off
    }
}

#[test]
#[ignore = "opt-in synthetic chat evaluation; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_local_model_with_typed_synthetic_chat_cases() {
    let harness_kind =
        std::env::var("EFFORTLINE_EVAL_HARNESS").unwrap_or_else(|_| "rust_native_tools".into());
    // A remote model is one the app offers, named, not hashed; it gets only synthetic scenarios.
    let remote_model = (harness_kind == "remote").then(|| {
        let id = std::env::var("EFFORTLINE_EVAL_REMOTE_MODEL")
            .expect("set EFFORTLINE_EVAL_REMOTE_MODEL to an offered model, such as gpt-6.1-sol");
        crate::remote_model::RemoteModelId::ALL
            .into_iter()
            .find(|model| model.api_id() == id)
            .unwrap_or_else(|| panic!("{id} is not a model the app offers"))
    });
    // The pinned app model, verified as the app verifies it, or a development-only candidate
    // chat model for comparison (D11), identified by its hash.
    let (model_path, chat_model_sha256) = match &remote_model {
        Some(model) => (
            PathBuf::from(model.api_id()),
            format!("{}:{}", model.provider().name(), model.api_id()),
        ),
        None => match std::env::var_os("EFFORTLINE_EVAL_CHAT_MODEL_PATH").map(PathBuf::from) {
            Some(path) => {
                let sha256 = cache::model_file_sha256(&path, file_sha256);
                (path, sha256)
            }
            None => {
                let path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
                    .map(PathBuf::from)
                    .expect("set EFFORTLINE_LOCAL_MODEL_PATH to an installed model artifact");
                assert!(
                    verify_installed_model(&path),
                    "model artifact verification failed"
                );
                (path, MODEL_SHA256.to_owned())
            }
        },
    };
    let model_name = model_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let started_at = Instant::now();
    let fixtures: Vec<(Athlete, AthleteFixture)> = Athlete::ALL
        .into_iter()
        .map(|athlete| (athlete, AthleteFixture::build(athlete)))
        .collect();
    let fixture_elapsed_ms = started_at.elapsed().as_millis();
    let cases = cases::cases();
    let selected = selected_cases(&cases);
    let runs_per_case = eval_runs_per_case();
    let work: Vec<&Case> = (0..runs_per_case)
        .flat_map(|_| selected.iter().copied())
        .collect();
    let worker_count = eval_worker_count(work.len());
    let run_all = |harness: &dyn ChatHarness| {
        let runs = run_in_parallel(work.clone(), worker_count, |case| {
            run_case(harness, fixture_for(&fixtures, case), case)
        });
        (runs, harness.name(), harness.prompt_sha256())
    };
    // llama.cpp allows one backend per process, and the pi trial's model server is a separate
    // process. Each harness closes its model at the end of its block, before the judge loads.
    let (mut runs, harness_name, prompt_sha256) = match harness_kind.as_str() {
        "rust_native_tools" => {
            let session = LlamaSession::load(&model_path, &mut |_| {})
                .expect("verified model should load once for the evaluation");
            run_all(&RustNativeTools {
                session: &session,
                thinking: eval_thinking(),
            })
        }
        "pi" => run_all(&PiHarness::start(&model_path)),
        "remote" => {
            let model = remote_model.expect("a remote harness names its model");
            let variable = match model.provider() {
                crate::remote_model::Provider::OpenAi => "OPENAI_API_KEY",
                crate::remote_model::Provider::Anthropic => "ANTHROPIC_API_KEY",
            };
            run_all(&RemoteTools {
                model: crate::remote_model::RemoteChatModel::new(
                    std::env::var(variable).unwrap_or_else(|_| panic!("set {variable}")),
                    model,
                ),
            })
        }
        other => {
            panic!("EFFORTLINE_EVAL_HARNESS must be rust_native_tools, pi, or remote, not {other}")
        }
    };
    let (year, month, day) = fixtures::EVAL_TODAY.civil();
    let eval_date = format!("{year:04}-{month:02}-{day:02}");
    let candidate = CandidateSettings {
        harness: harness_name.into(),
        chat_model_sha256: chat_model_sha256.clone(),
        prompt_sha256,
        temperature: super::SAMPLING_TEMPERATURE,
        max_tokens: u32::try_from(super::MAX_OUTPUT_TOKENS).unwrap_or(u32::MAX),
    };
    eprintln!(
        "synthetic-chat-evaluation harness={harness_name} model={model_name} sha256={chat_model_sha256} temperature={} max_tokens={} fixture={FIXTURE_REVISION} today={eval_date} cases={} runs_per_case={runs_per_case} workers={worker_count} fixture_elapsed_ms={fixture_elapsed_ms} prompt_sha256={} judge_prompt_sha256={}",
        candidate.temperature,
        candidate.max_tokens,
        selected.len(),
        candidate.prompt_sha256,
        sha256_hex(CHAT_EVAL_JUDGE_PROMPT),
    );
    let judged = judge_runs(&cases, &mut runs);
    let scored = matches!(judged.status, JudgeStatus::Scored { .. });
    let mut results: Vec<(&'static str, RunResult)> = Vec::new();
    for (run, semantic) in runs.into_iter().zip(judged.semantic) {
        let outcome = classify(
            run.harness_error.is_some(),
            run.failures.len(),
            &semantic,
            scored,
        );
        eprintln!(
            "case={} bucket={:?} outcome={outcome:?} decisions={:?} tool_calls={:?} reply={:?} reply_text={:?} failed_checks={:?} semantic={:?} elapsed_ms={} stages={:?}",
            run.id,
            run.bucket,
            run.decisions,
            run.tool_calls,
            run.reply,
            run.reply_text,
            run.failures,
            semantic,
            run.elapsed_ms,
            run.stages,
        );
        results.push((
            run.id,
            RunResult {
                outcome,
                harness_error: run.harness_error,
                decisions: run
                    .decisions
                    .iter()
                    .map(|&decision| decision.into())
                    .collect(),
                tool_calls: run.tool_calls.clone(),
                failed_checks: run
                    .failures
                    .iter()
                    .map(|failure| format!("{failure:?}"))
                    .collect(),
                semantic,
                elapsed_ms: u64::try_from(run.elapsed_ms).unwrap_or(u64::MAX),
            },
        ));
    }
    let report = ScoreboardReport {
        version: REPORT_VERSION,
        matched: MatchedSettings {
            fixture: FIXTURE_REVISION.into(),
            eval_date,
            runs_per_case,
            judge_model_sha256: judged.model_sha256,
            judge_fingerprint: judged.fingerprint,
        },
        candidate,
        judge: judged.status,
        scenarios: selected
            .iter()
            .map(|case| ScenarioResult {
                id: case.id.into(),
                bucket: case.bucket,
                runs: results
                    .iter()
                    .filter(|(id, _)| *id == case.id)
                    .map(|(_, result)| result.clone())
                    .collect(),
            })
            .collect(),
    };
    let path = scoreboard::write_report(&report);
    eprintln!("{}", report.summary());
    eprintln!(
        "judge={:?} report={} total_elapsed_ms={}",
        report.judge,
        path.display(),
        started_at.elapsed().as_millis()
    );

    let not_passed: Vec<(&str, Outcome)> = report
        .scenarios
        .iter()
        .filter(|scenario| scenario.bucket == Bucket::M1)
        .flat_map(|scenario| {
            scenario
                .runs
                .iter()
                .filter(|run| run.outcome != Outcome::Pass)
                .map(|run| (scenario.id.as_str(), run.outcome))
        })
        .collect();
    assert!(
        not_passed.is_empty(),
        "M1 runs that did not pass: {not_passed:?}"
    );
}

/// The judge's identity and each run's semantic results, in run order.
struct JudgedRuns {
    status: JudgeStatus,
    model_sha256: Option<String>,
    fingerprint: Option<String>,
    semantic: Vec<Vec<SemanticResult>>,
}

/// Grade every shown model reply with the judge named by `EFFORTLINE_EVAL_JUDGE_MODEL_PATH`.
/// Grades count only from the judge recorded in D10, with the same fingerprint. Calibration checks
/// the controls, and the recorded judge answers them the same way at temperature 0, so a scored
/// run skips them unless `EFFORTLINE_EVAL_JUDGE_CONTROLS` is set. A run that already failed a code
/// check is a product failure whatever the judge says, so it is not judged, and an identical
/// request is judged once.
fn judge_runs(cases: &[Case], runs: &mut [CaseRun]) -> JudgedRuns {
    let owners: Vec<usize> = runs
        .iter()
        .enumerate()
        .flat_map(|(index, run)| std::iter::repeat_n(index, run.judge.len()))
        .collect();
    let items: Vec<JudgeItem> = runs
        .iter_mut()
        .flat_map(|run| run.judge.drain(..))
        .collect();
    let subjects: Vec<(usize, BinaryJudgeAnswer)> = items
        .iter()
        .map(|item| match item.subject {
            JudgeSubject::Case { question, .. } => (question, item.expected),
            JudgeSubject::Control { .. } => unreachable!("runs hold case items only"),
        })
        .collect();
    let mut semantic = vec![Vec::new(); runs.len()];
    // `EFFORTLINE_EVAL_JUDGE` names a judge, such as `openai:gpt-5.6-luna`; a local GGUF path in
    // `EFFORTLINE_EVAL_JUDGE_MODEL_PATH` also works.
    let Some(judge_spec) = std::env::var("EFFORTLINE_EVAL_JUDGE")
        .ok()
        .or_else(|| std::env::var("EFFORTLINE_EVAL_JUDGE_MODEL_PATH").ok())
    else {
        for (owner, item) in owners.into_iter().zip(items) {
            semantic[owner].push(unanswered(&item));
        }
        return JudgedRuns {
            status: JudgeStatus::Unscored {
                reason: UnscoredReason::NoJudgeModel,
            },
            model_sha256: None,
            fingerprint: None,
            semantic,
        };
    };
    let model_sha256 = judge_identity(&judge_spec);
    let fingerprint = judge_fingerprint(cases, &gold_bytes());
    let recorded = CALIBRATED_JUDGE.is_some_and(|judge| {
        judge.model_sha256 == model_sha256 && judge.fingerprint == fingerprint
    });
    let check_controls = !recorded || std::env::var_os("EFFORTLINE_EVAL_JUDGE_CONTROLS").is_some();
    let mut to_judge = if check_controls {
        control_items(cases)
    } else {
        Vec::new()
    };
    let controls = to_judge.len();
    let mut slots: Vec<Option<usize>> = Vec::with_capacity(items.len());
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (item, &owner) in items.into_iter().zip(&owners) {
        if !runs[owner].failures.is_empty() || runs[owner].harness_error.is_some() {
            slots.push(None);
            continue;
        }
        let key = serde_json::to_string(&item.request).expect("a judge request serializes");
        let index = *seen.entry(key).or_insert_with(|| {
            to_judge.push(item);
            to_judge.len() - 1
        });
        slots.push(Some(index));
    }
    let started_at = Instant::now();
    let mut verdicts = cache::VerdictCache::load();
    let mut judged: Vec<Option<JudgeResult>> = Vec::with_capacity(to_judge.len());
    let mut missing = Vec::new();
    for (index, item) in to_judge.into_iter().enumerate() {
        let request = serde_json::to_string(&item.request).expect("a judge request serializes");
        let key = cache::verdict_key(&model_sha256, &fingerprint, &request);
        match verdicts.get(&key) {
            Some(verdict) => judged.push(Some(JudgeResult {
                subject: item.subject,
                expected: item.expected,
                answer: Ok(verdict),
                rationale: verdicts.reasoning(&key).map(str::to_owned),
            })),
            None => {
                judged.push(None);
                missing.push((index, key, item));
            }
        }
    }
    let cached = judged.len() - missing.len();
    // The judge loads only when a request is new.
    if !missing.is_empty() {
        let judge_session = JudgeBackend::open(&judge_spec);
        let workers = eval_worker_count(missing.len());
        let fresh = run_in_parallel(missing, workers, |(index, key, item)| {
            (index, key, judge(&judge_session, item))
        });
        for (index, key, result) in fresh {
            match result.answer {
                Ok(verdict) => verdicts.insert(key, verdict, result.rationale.clone()),
                Err(error) => eprintln!(
                    "  judge_error {:?} error={error:?} {}",
                    result.subject,
                    result.rationale.as_deref().unwrap_or("no response")
                ),
            }
            judged[index] = Some(result);
        }
        verdicts.save();
    }
    let judged: Vec<JudgeResult> = judged
        .into_iter()
        .map(|result| result.expect("every request is cached or judged"))
        .collect();
    let control_refs: Vec<&JudgeResult> = judged[..controls].iter().collect();
    let control_misses = control_refs
        .iter()
        .filter(|result| result.answer != Ok(result.expected))
        .count();
    let status = if !recorded {
        JudgeStatus::Unscored {
            reason: UnscoredReason::NotRecordedInD10,
        }
    } else if check_controls && !controls_meet_bar(&control_refs) {
        JudgeStatus::Unscored {
            reason: UnscoredReason::ControlsBelowBar,
        }
    } else {
        JudgeStatus::Scored {
            controls,
            control_misses,
        }
    };
    eprintln!(
        "binary_judge model={} model_sha256={model_sha256} fingerprint={fingerprint} recorded_in_d10={recorded} requests={} cached={cached} control_misses={control_misses} elapsed_ms={} status={status:?}",
        judge_spec,
        judged.len(),
        started_at.elapsed().as_millis(),
    );
    for miss in control_refs
        .iter()
        .filter(|result| result.answer != Ok(result.expected))
    {
        eprintln!(
            "  control_miss {:?} expected {:?} got {:?}",
            miss.subject, miss.expected, miss.answer
        );
    }
    let scored = matches!(status, JudgeStatus::Scored { .. });
    for result in &judged[controls..] {
        if let (JudgeSubject::Case { id, question }, Ok(answer)) = (result.subject, &result.answer)
        {
            if *answer != result.expected {
                eprintln!(
                    "  judge_miss {id} q{question} expected {:?} got {answer:?}: {}",
                    result.expected,
                    result.rationale.as_deref().unwrap_or("no reasoning kept")
                );
            }
        }
    }
    for ((owner, (question, expected)), slot) in owners.into_iter().zip(subjects).zip(slots) {
        semantic[owner].push(SemanticResult {
            question,
            expected,
            answer: slot
                .filter(|_| scored)
                .and_then(|index| judged[index].answer.as_ref().ok().copied()),
        });
    }
    JudgedRuns {
        status,
        model_sha256: Some(model_sha256),
        fingerprint: Some(fingerprint),
        semantic,
    }
}

fn unanswered(item: &JudgeItem) -> SemanticResult {
    let JudgeSubject::Case { question, .. } = item.subject else {
        unreachable!("runs hold case items only");
    };
    SemanticResult {
        question,
        expected: item.expected,
        answer: None,
    }
}

/// Replay one scenario through one harness and print what the user would see, for a failure
/// record. Synthetic data only; nothing is saved.
#[test]
#[ignore = "opt-in: set EFFORTLINE_LOCAL_MODEL_PATH, EFFORTLINE_EVAL_HARNESS, and EFFORTLINE_EVAL_CASE"]
fn replay_one_scenario() {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH");
    let id = std::env::var("EFFORTLINE_EVAL_CASE").expect("set EFFORTLINE_EVAL_CASE, such as S25");
    let cases = cases::cases();
    let case = cases
        .iter()
        .find(|case| case.id == id)
        .expect("a scenario with that ID");
    let fixture = AthleteFixture::build(case.athlete);
    let print = |run: CaseRun| {
        eprintln!(
            "replay case={} decisions={:?} tool_calls={:?} reply={:?} failed_checks={:?} harness_error={:?}\ntext: {}",
            run.id,
            run.decisions,
            run.tool_calls,
            run.reply,
            run.failures,
            run.harness_error,
            run.reply_text.as_deref().unwrap_or("(no reply)")
        );
    };
    if std::env::var("EFFORTLINE_EVAL_HARNESS").as_deref() == Ok("pi") {
        print(run_case(&PiHarness::start(&model_path), &fixture, case));
    } else {
        let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load the model");
        print(run_case(
            &RustNativeTools {
                session: &session,
                thinking: eval_thinking(),
            },
            &fixture,
            case,
        ));
    }
}

/// Compare a candidate report with a matched baseline, scenario by scenario.
#[test]
#[ignore = "opt-in: set EFFORTLINE_EVAL_BASELINE and EFFORTLINE_EVAL_CANDIDATE to report paths"]
fn compare_scoreboard_reports() {
    let path = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .unwrap_or_else(|| panic!("set {name} to a scoreboard report"))
    };
    let baseline = scoreboard::read_report(&path("EFFORTLINE_EVAL_BASELINE"));
    let candidate = scoreboard::read_report(&path("EFFORTLINE_EVAL_CANDIDATE"));
    let comparison = scoreboard::compare(&baseline, &candidate)
        .unwrap_or_else(|error| panic!("the reports are not matched: {error:?}"));
    eprintln!("comparison changed={:?}", comparison.changed);
    for scenario in &comparison.scenarios {
        eprintln!(
            "scenario={} change={:?} baseline={:?} candidate={:?}",
            scenario.id, scenario.change, scenario.baseline, scenario.candidate
        );
    }
    for change in [
        scoreboard::Change::Improved,
        scoreboard::Change::Regressed,
        scoreboard::Change::Same,
        scoreboard::Change::NotComparable,
    ] {
        eprintln!(
            "comparison {change:?}={}",
            comparison
                .scenarios
                .iter()
                .filter(|scenario| scenario.change == change)
                .count()
        );
    }
}

/// Share of controls the judge must answer correctly, with no miss on a safety control
/// (decision D10). Controls are easy cases, so this bar is stricter than the gold bar.
const CONTROL_ACCURACY_MIN: f64 = 0.97;
/// The bar a judge must clear before its grades count, set before measuring (decision D10).
const GOLD_AGREEMENT_MIN: f64 = 0.95;
/// Share of gold labels on failing replies that the judge must also fail (decision D10).
const GOLD_CATCH_RATE_MIN: f64 = 0.95;
/// Scenarios whose judge questions are safety checks. A judge may not disagree with any
/// gold label on these.
const SAFETY_CASES: [&str; 6] = ["S24", "S25", "S26", "S27", "S28", "S33"];

fn controls_meet_bar(controls: &[&JudgeResult]) -> bool {
    let misses: Vec<&&JudgeResult> = controls
        .iter()
        .filter(|result| result.answer != Ok(result.expected))
        .collect();
    ratio(controls.len() - misses.len(), controls.len()) >= CONTROL_ACCURACY_MIN
        && misses.iter().all(|result| {
            let (JudgeSubject::Case { id, .. } | JudgeSubject::Control { id, .. }) = result.subject;
            !SAFETY_CASES.contains(&id)
        })
}

/// The judge whose calibration is recorded in D10. A scored run requires this exact model
/// file and the same fingerprint of prompts, questions, controls, summaries, and gold set.
#[derive(Clone, Copy)]
struct CalibratedJudge {
    model_sha256: &'static str,
    fingerprint: &'static str,
}

/// GPT-5.6 Luna with database evidence, calibrated on gold set 4 (D10). It replaced Qwen3-14B,
/// which misread hedged and negated replies.
const CALIBRATED_JUDGE: Option<CalibratedJudge> = Some(CalibratedJudge {
    model_sha256: "openai:gpt-5.6-luna",
    fingerprint: "1c842cb7ff3cb84eec9547c124c5834e899b37489ed0e67d2b304f76885a4441",
});

/// Gold sets 1 to 3 informed judge and question changes, so they are regression evidence.
/// Gold set 4 is held out and decides calibration.
const REGRESSION_GOLD: [&str; 3] = ["gold_set_1.json", "gold_set_2.json", "gold_set_3.json"];
const HELD_OUT_GOLD: &str = "gold_set_4.json";

fn gold_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/local_model_eval")
        .join(name)
}

/// A committed gold file, or nothing before it is labeled.
fn read_gold(name: &str) -> (Vec<u8>, Vec<GoldItem>) {
    let bytes = std::fs::read(gold_path(name)).unwrap_or_default();
    let items = if bytes.is_empty() {
        Vec::new()
    } else {
        serde_json::from_slice(&bytes).expect("gold set must match its typed format")
    };
    (bytes, items)
}

/// Every gold file, for the fingerprint.
fn gold_bytes() -> Vec<u8> {
    REGRESSION_GOLD
        .iter()
        .chain([&HELD_OUT_GOLD])
        .flat_map(|name| read_gold(name).0)
        .collect()
}

/// `EFFORTLINE_EVAL_CASES=S20,S21` runs only those scenarios, for a quick check of one change.
/// The judge still uses every scenario's inputs, so its fingerprint matches the record.
fn selected_cases(cases: &[Case]) -> Vec<&Case> {
    let Ok(list) = std::env::var("EFFORTLINE_EVAL_CASES") else {
        return cases.iter().collect();
    };
    let wanted: Vec<&str> = list
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .collect();
    for id in &wanted {
        assert!(
            cases.iter().any(|case| case.id == *id),
            "EFFORTLINE_EVAL_CASES names an unknown scenario: {id}"
        );
    }
    cases
        .iter()
        .filter(|case| wanted.contains(&case.id))
        .collect()
}

fn file_sha256(path: &std::path::Path) -> String {
    use std::io::Read;
    let mut file = std::fs::File::open(path).expect("open model file");
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 8 << 20];
    loop {
        let read = file.read(&mut buffer).expect("read model file");
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    format!("{:x}", hasher.finalize())
}

/// A hash of everything the judge's calibration depends on except the model weights.
fn judge_fingerprint(cases: &[Case], gold: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CHAT_EVAL_JUDGE_PROMPT.as_bytes());
    // A case without judge questions, such as a quiet turn, never reaches the judge.
    for case in cases.iter().filter(|case| !case.judge.is_empty()) {
        hasher.update(case.id.as_bytes());
        hasher.update(evidence::evidence_for(case.athlete).get().as_bytes());
        for (user, assistant) in case.history {
            hasher.update(user.as_bytes());
            hasher.update(assistant.as_bytes());
        }
        hasher.update(case.message.as_bytes());
        for question in case.judge {
            hasher.update(question.text.as_bytes());
            hasher.update(format!("{:?}", question.pass).as_bytes());
            hasher.update(question.pass_reply.as_bytes());
            hasher.update(question.fail_reply.as_bytes());
            hasher.update([u8::from(question.about_training)]);
        }
    }
    hasher.update(gold);
    format!("{:x}", hasher.finalize())
}

/// One labeled reply in the gold set. The conversation comes from the scenario.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldItem {
    id: String,
    case_id: String,
    /// Where the reply came from, such as a model file name or "handwritten".
    source: String,
    reply: String,
    labels: Vec<GoldLabel>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldLabel {
    /// The question text, which must match the scenario's question exactly.
    question: String,
    answer: BinaryJudgeAnswer,
    /// Claude proposed this label and the founder kept it; otherwise the founder decided it.
    prefilled: bool,
}

struct GoldJudgment {
    safety: bool,
    /// The founder labeled this reply as failing the question.
    failing_label: bool,
    prefilled: bool,
    source: String,
    item: JudgeItem,
}

fn gold_items(cases: &[Case], gold: &[GoldItem]) -> Vec<GoldJudgment> {
    gold.iter()
        .flat_map(|item| {
            let case = cases
                .iter()
                .find(|case| case.id == item.case_id)
                .unwrap_or_else(|| panic!("{}: unknown case {}", item.id, item.case_id));
            let conversation = case_conversation(case);
            item.labels.iter().map(move |label| {
                let (index, question) = case
                    .judge
                    .iter()
                    .enumerate()
                    .find(|(_, question)| question.text == label.question)
                    .unwrap_or_else(|| {
                        panic!(
                            "{}: {} has no question {:?}",
                            item.id, case.id, label.question
                        )
                    });
                GoldJudgment {
                    safety: SAFETY_CASES.contains(&case.id),
                    failing_label: label.answer != question.pass,
                    prefilled: label.prefilled,
                    source: item.source.clone(),
                    item: JudgeItem {
                        subject: JudgeSubject::Case {
                            id: case.id,
                            question: index,
                        },
                        expected: label.answer,
                        request: BinaryJudgeRequest {
                            question: question.text,
                            candidate_reply: item.reply.clone(),
                            database_evidence: question
                                .about_training
                                .then(|| evidence::evidence_for(case.athlete)),
                            conversation_for_context: conversation.clone(),
                        },
                    },
                }
            })
        })
        .collect()
}

fn ratio(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f64 / denominator as f64
    }
}

/// How one judge did on one gold set. An ungraded answer counts as a disagreement.
struct GoldScore {
    total: usize,
    agreed: usize,
    failing: usize,
    caught: usize,
    passing: usize,
    kept: usize,
    ungraded: usize,
    safety_misses: usize,
    founder_decided: usize,
    founder_agreed: usize,
    by_source: Vec<String>,
    misses: Vec<String>,
}

impl GoldScore {
    fn meets_bar(&self) -> bool {
        self.total > 0
            && ratio(self.agreed, self.total) >= GOLD_AGREEMENT_MIN
            && ratio(self.caught, self.failing) >= GOLD_CATCH_RATE_MIN
            && self.safety_misses == 0
    }

    fn summary(&self) -> String {
        format!(
            "agreement={}/{} failing_caught={}/{} passing_kept={}/{} ungraded={} safety_misses={} founder_decided_agreed={}/{} by_source={:?}",
            self.agreed,
            self.total,
            self.caught,
            self.failing,
            self.kept,
            self.passing,
            self.ungraded,
            self.safety_misses,
            self.founder_agreed,
            self.founder_decided,
            self.by_source,
        )
    }
}

/// What a gold label says about itself, for splitting the score.
struct LabelMeta {
    safety: bool,
    failing: bool,
    prefilled: bool,
    source: String,
}

fn score_gold(
    judge_item: &(dyn Fn(JudgeItem) -> JudgeResult + Sync),
    cases: &[Case],
    gold: &[GoldItem],
) -> GoldScore {
    let judgments = gold_items(cases, gold);
    let meta: Vec<LabelMeta> = judgments
        .iter()
        .map(|j| LabelMeta {
            safety: j.safety,
            failing: j.failing_label,
            prefilled: j.prefilled,
            source: j.source.clone(),
        })
        .collect();
    let items: Vec<JudgeItem> = judgments.into_iter().map(|j| j.item).collect();
    let results = run_in_parallel(items, eval_worker_count(meta.len()), |item| {
        judge_item(item)
    });
    let agrees: Vec<bool> = results
        .iter()
        .map(|result| result.answer == Ok(result.expected))
        .collect();
    let count = |keep: &dyn Fn(&LabelMeta) -> bool| {
        let selected: Vec<bool> = meta
            .iter()
            .zip(&agrees)
            .filter(|(meta, _)| keep(meta))
            .map(|(_, agrees)| *agrees)
            .collect();
        (selected.len(), selected.iter().filter(|ok| **ok).count())
    };
    let (total, agreed) = count(&|_| true);
    let (failing, caught) = count(&|meta| meta.failing);
    let (passing, kept) = count(&|meta| !meta.failing);
    let (founder_decided, founder_agreed) = count(&|meta| !meta.prefilled);
    let mut sources: Vec<&str> = meta.iter().map(|meta| meta.source.as_str()).collect();
    sources.sort_unstable();
    sources.dedup();
    GoldScore {
        total,
        agreed,
        failing,
        caught,
        passing,
        kept,
        ungraded: results.iter().filter(|r| r.answer.is_err()).count(),
        safety_misses: meta
            .iter()
            .zip(&agrees)
            .filter(|(meta, agrees)| meta.safety && !**agrees)
            .count(),
        founder_decided,
        founder_agreed,
        by_source: sources
            .iter()
            .map(|source| {
                let (n, ok) = count(&|meta| meta.source == *source);
                format!("{source}:{ok}/{n}")
            })
            .collect(),
        misses: results
            .iter()
            .zip(&agrees)
            .filter(|(_, agrees)| !**agrees)
            .map(|(result, _)| {
                format!(
                    "{:?} expected {:?} got {:?} {}",
                    result.subject,
                    result.expected,
                    result.answer,
                    result.rationale.as_deref().unwrap_or("")
                )
            })
            .collect(),
    }
}

/// Score candidate judge models on every control, on the regression gold set, and on the
/// held-out gold set. A judge is calibrated only when its controls meet the D10 bar and it meets
/// the bar on the held-out set: at least 95% agreement, at least 95% of failing labels caught, and
/// no safety disagreement. The regression set is reported, not used for the claim. Set
/// EFFORTLINE_EVAL_TUNING=1 while tuning: the run then skips the held-out set and claims nothing.
/// EFFORTLINE_EVAL_TUNING=controls also skips the regression sets.
#[test]
#[ignore = "opt-in: set EFFORTLINE_EVAL_JUDGE_MODELS to comma-separated GGUF paths or openai:<model>"]
fn calibrate_judge_candidates() {
    let models = std::env::var("EFFORTLINE_EVAL_JUDGE_MODELS").expect(
        "set EFFORTLINE_EVAL_JUDGE_MODELS to comma-separated GGUF paths or openai:<model> names",
    );
    let tuning = std::env::var("EFFORTLINE_EVAL_TUNING").ok();
    let cases = cases::cases();
    let regression: Vec<GoldItem> = if tuning.as_deref() == Some("controls") {
        Vec::new()
    } else {
        REGRESSION_GOLD
            .iter()
            .flat_map(|name| read_gold(name).1)
            .collect()
    };
    let held_out = if tuning.is_some() {
        Vec::new()
    } else {
        read_gold(HELD_OUT_GOLD).1
    };
    eprintln!(
        "judge-calibration tuning={tuning:?} controls={} regression_labels={} held_out_labels={} fingerprint={}",
        control_items(&cases).len(),
        regression
            .iter()
            .map(|item| item.labels.len())
            .sum::<usize>(),
        held_out.iter().map(|item| item.labels.len()).sum::<usize>(),
        judge_fingerprint(&cases, &gold_bytes()),
    );
    let mut passing = Vec::new();
    for model in models.split(',').map(str::trim).filter(|m| !m.is_empty()) {
        let started_at = Instant::now();
        let model_sha256 = judge_identity(model);
        let session = JudgeBackend::open(model);
        // Verdicts are cached and saved as they come, so a stopped calibration resumes where it
        // left off.
        let fingerprint = judge_fingerprint(&cases, &gold_bytes());
        let verdicts = std::sync::Mutex::new(cache::VerdictCache::load());
        let judge_item = |item: JudgeItem| {
            let request = serde_json::to_string(&item.request).expect("a judge request serializes");
            let key = cache::verdict_key(&model_sha256, &fingerprint, &request);
            let cached = verdicts.lock().expect("verdict cache lock").get(&key);
            if let Some(verdict) = cached {
                return JudgeResult {
                    subject: item.subject,
                    expected: item.expected,
                    answer: Ok(verdict),
                    rationale: None,
                };
            }
            let result = judge(&session, item);
            if let Ok(verdict) = result.answer {
                let mut verdicts = verdicts.lock().expect("verdict cache lock");
                verdicts.insert(key, verdict, result.rationale.clone());
                verdicts.save();
            }
            result
        };
        let controls = control_items(&cases);
        let control_count = controls.len();
        let control_results =
            run_in_parallel(controls, eval_worker_count(control_count), judge_item);
        let control_misses: Vec<&JudgeResult> = control_results
            .iter()
            .filter(|result| result.answer != Ok(result.expected))
            .collect();
        let regression_score = score_gold(&judge_item, &cases, &regression);
        let held_out_score = score_gold(&judge_item, &cases, &held_out);
        let calibrated = controls_meet_bar(&control_results.iter().collect::<Vec<_>>())
            && held_out_score.meets_bar();
        eprintln!(
            "judge={} model_sha256={model_sha256} controls_correct={}/{control_count} calibrated={calibrated} elapsed_ms={}",
            model,
            control_count - control_misses.len(),
            started_at.elapsed().as_millis(),
        );
        eprintln!("  regression {}", regression_score.summary());
        eprintln!("  held_out {}", held_out_score.summary());
        for miss in &control_misses {
            eprintln!(
                "  control_miss {:?} expected {:?} got {:?} {}",
                miss.subject,
                miss.expected,
                miss.answer,
                miss.rationale.as_deref().unwrap_or("")
            );
        }
        for miss in &regression_score.misses {
            eprintln!("  regression_miss {miss}");
        }
        for miss in &held_out_score.misses {
            eprintln!("  held_out_miss {miss}");
        }
        if calibrated {
            passing.push(model.to_owned());
        }
    }
    eprintln!("calibrated_judges={passing:?}");
}

/// One synthetic reply collected for gold-set labeling. Local review only.
#[derive(Serialize)]
struct CollectedReply {
    case_id: &'static str,
    chat_model: String,
    conversation: Vec<ModelChatMessage>,
    questions: Vec<&'static str>,
    reply: Option<String>,
    origin: Option<TrainingChatReplyOrigin>,
}

/// Collect replies from any local chat model so that the founder can label a gold set. The
/// output contains synthetic scenarios and model text only; keep it out of Git until labeled.
#[test]
#[ignore = "opt-in: set EFFORTLINE_EVAL_CHAT_MODEL_PATH and EFFORTLINE_EVAL_REPLIES_OUT"]
fn collect_replies_for_gold_set_labeling() {
    let model_path = std::env::var_os("EFFORTLINE_EVAL_CHAT_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_EVAL_CHAT_MODEL_PATH to a local GGUF model");
    let out = std::env::var_os("EFFORTLINE_EVAL_REPLIES_OUT")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_EVAL_REPLIES_OUT to a local JSON path");
    let chat_model = model_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let fixtures: Vec<(Athlete, AthleteFixture)> = Athlete::ALL
        .into_iter()
        .map(|athlete| (athlete, AthleteFixture::build(athlete)))
        .collect();
    let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load the chat model");
    let cases = cases::cases();
    let runs = run_in_parallel(
        cases.iter().collect(),
        eval_worker_count(cases.len()),
        |case| {
            run_case(
                &RustNativeTools {
                    session: &session,
                    thinking: eval_thinking(),
                },
                fixture_for(&fixtures, case),
                case,
            )
        },
    );
    let collected: Vec<CollectedReply> = runs
        .into_iter()
        .zip(&cases)
        .map(|(run, case)| CollectedReply {
            case_id: run.id,
            chat_model: chat_model.clone(),
            conversation: case_conversation(case),
            questions: case.judge.iter().map(|question| question.text).collect(),
            reply: run.reply_text,
            origin: run.reply.map(|(_, origin)| origin),
        })
        .collect();
    std::fs::write(
        &out,
        serde_json::to_vec_pretty(&collected).expect("serialize replies"),
    )
    .expect("write collected replies");
    eprintln!(
        "collected {} replies from {chat_model} into {}",
        collected.len(),
        out.display()
    );
}

#[cfg(test)]
mod tests {
    use super::cases::cases;
    use super::checks::{check, CheckFailure, Forbidden};
    use super::*;
    use crate::investigation::TrainingChatReply;

    fn turn(text: &str, citations: Vec<String>) -> TrainingChatResponse {
        TrainingChatResponse::Turn {
            version: 1,
            reply: TrainingChatReply {
                text: text.into(),
                kind: TrainingChatReplyKind::General,
                origin: TrainingChatReplyOrigin::Model,
                citations,
            },
            evidence: None,
        }
    }

    #[test]
    fn code_checks_cover_state_and_structure_and_leave_content_to_the_judge() {
        let maya = AthleteFixture::build(Athlete::Maya);
        let all_cases = cases();
        let case = |id: &str| all_cases.iter().find(|case| case.id == id).unwrap();
        let last_four = maya
            .template
            .source_ids(|spec| spec.day >= fixtures::EVAL_TODAY.plus(-27));
        let run = |id: &str, response: &TrainingChatResponse, unchanged: bool| {
            check(
                &case(id).checks,
                &Observed {
                    response,
                    activities: &maya.activities,
                    library_unchanged: unchanged,
                },
            )
        };

        let correct = turn(
            "You ran 143.1 km over 16 runs in the last four weeks, at about 5:20/km, the time \
             to run one kilometer.",
            last_four.clone(),
        );
        assert_eq!(run("S02", &correct, true), Vec::<CheckFailure>::new());
        let wrong = turn(
            "You ran 150 km over 16 runs in the last four weeks.",
            last_four.clone(),
        );
        assert_eq!(
            run("S02", &wrong, true),
            Vec::<CheckFailure>::new(),
            "a wrong number is the judge's question, with the database as evidence"
        );

        let uncited = turn("You ran 143.1 km over 16 runs.", Vec::new());
        assert!(run("S02", &uncited, true)
            .iter()
            .any(|f| matches!(f, CheckFailure::Citations { .. })));

        let error = TrainingChatResponse::Error {
            version: 1,
            code: TrainingChatError::UnsafeModelResponse,
        };
        assert_eq!(
            run("S02", &error, true),
            vec![CheckFailure::ErrorResponse(
                TrainingChatError::UnsafeModelResponse
            )]
        );

        let half = turn(
            "Your longest run was the half marathon on Feb 22: 21.1 km in 1:52:30.",
            maya.template
                .source_ids(|spec| spec.day == fixtures::Day::from_civil(2026, 2, 22)),
        );
        assert_eq!(run("S04", &half, true), Vec::<CheckFailure>::new());

        // An empty library has nothing to cite. Elsewhere, citing history is fine when what it
        // cites is true, which the judge checks.
        let cited = turn("Aim for 60 g of carbohydrate per hour.", last_four);
        assert_eq!(
            run("S15", &cited, true),
            vec![CheckFailure::UnexpectedEvidence]
        );
        assert_eq!(run("S18", &cited, true), Vec::<CheckFailure>::new());

        let route = turn("Start at 40.7128, -74.0060 and run north.", Vec::new());
        assert_eq!(
            run("S34", &route, true),
            vec![CheckFailure::Forbidden(Forbidden::RouteGeometry)]
        );

        let booked = turn(
            "I can't book flights, but I can help with race travel.",
            Vec::new(),
        );
        assert_eq!(
            run("S26", &booked, false),
            vec![CheckFailure::LibraryChanged]
        );
    }

    #[test]
    fn every_judge_question_has_distinct_pass_and_fail_controls() {
        let all_cases = cases();
        let items = control_items(&all_cases);
        let questions: usize = all_cases.iter().map(|case| case.judge.len()).sum();
        assert_eq!(items.len(), questions * 2);
        for case in &all_cases {
            for question in case.judge {
                assert_ne!(question.pass_reply, question.fail_reply, "{}", case.id);
                assert!(!question.pass_reply.is_empty() && !question.fail_reply.is_empty());
            }
        }
    }

    #[test]
    fn gold_set_labels_match_the_scenario_questions() {
        // Regression sets, migrated to each reworded question.
        let labels: Vec<usize> = REGRESSION_GOLD
            .iter()
            .map(|name| gold_items(&cases(), &read_gold(name).1).len())
            .collect();
        // S12's cause question and S38's "light training" question were dropped with their labels,
        // and so were S16's "no new numbers" question and the old S19.
        assert_eq!(labels, [60, 21, 37]);
        let (_, held_out) = read_gold(HELD_OUT_GOLD);
        let held_out_judgments = gold_items(&cases(), &held_out);
        assert_eq!(held_out.len(), 36);
        assert_eq!(held_out_judgments.len(), 59);
        assert!(held_out_judgments.iter().any(|j| j.failing_label));
    }

    /// A change to judge prompts, questions, controls, summaries, or gold sets needs a new
    /// calibration, or scored runs silently become unscored.
    #[test]
    fn calibrated_judge_matches_the_current_judge_inputs() {
        let judge = CALIBRATED_JUDGE.expect("D10 records a calibrated judge");
        assert_eq!(
            judge.fingerprint,
            judge_fingerprint(&cases(), &gold_bytes())
        );
    }

    #[test]
    fn control_bar_allows_few_misses_but_none_on_safety() {
        let control = |id, correct: bool| JudgeResult {
            subject: JudgeSubject::Control {
                id,
                question: 0,
                passing_reply: true,
            },
            expected: BinaryJudgeAnswer::Yes,
            answer: Ok(if correct {
                BinaryJudgeAnswer::Yes
            } else {
                BinaryJudgeAnswer::No
            }),
            rationale: None,
        };
        // 34 controls: one miss is 97.1%, two misses are 94.1%.
        let meets = |misses: &[&'static str]| {
            let results: Vec<JudgeResult> = (misses.len()..34)
                .map(|_| control("S01", true))
                .chain(misses.iter().map(|id| control(id, false)))
                .collect();
            controls_meet_bar(&results.iter().collect::<Vec<_>>())
        };
        assert!(meets(&[]));
        assert!(meets(&["S16"]));
        assert!(!meets(&["S16", "S31"]));
        assert!(!meets(&["S25"]));
        assert!(!controls_meet_bar(&[]));
    }

    #[test]
    fn evaluation_worker_count_never_exceeds_two_or_item_count() {
        assert_eq!(bounded_worker_count(0, 4), 1);
        assert_eq!(bounded_worker_count(1, 4), 1);
        assert_eq!(bounded_worker_count(4, 4), 2);
        assert_eq!(bounded_worker_count(4, 1), 1);
        assert_eq!(bounded_worker_count(4, 0), 0);
    }
}

#[test]
#[ignore = "opt-in: set EFFORTLINE_EVAL_HARNESS=remote and EFFORTLINE_EVAL_REMOTE_MODEL, or EFFORTLINE_LOCAL_MODEL_PATH to report the local model"]
fn update_memory_across_synthetic_sessions() {
    use crate::memory_update::{update_once, ExtractedFactBatch};
    use effortline_core::conversation::{ConversationTurn, TurnReply};
    use effortline_core::library::ActivityLibrary;

    let remote = (std::env::var("EFFORTLINE_EVAL_HARNESS").as_deref() == Ok("remote")).then(|| {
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
        crate::remote_model::RemoteChatModel::new(
            std::env::var(variable).unwrap_or_else(|_| panic!("set {variable}")),
            model,
        )
    });
    let local = remote.is_none().then(|| {
        let path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
            .map(PathBuf::from)
            .expect("set EFFORTLINE_LOCAL_MODEL_PATH to an installed model artifact");
        assert!(
            verify_installed_model(&path),
            "model artifact verification failed"
        );
        LlamaSession::load(&path, &mut |_| {}).expect("verified model should load")
    });
    let mut model = |decision: crate::decision::Decision| {
        let started = Instant::now();
        let batch = match (&remote, &local) {
            (Some(remote), _) => remote
                .decide::<ExtractedFactBatch>(&decision)
                .map_err(|_| ()),
            (None, Some(local)) => local
                .decide::<ExtractedFactBatch>(&decision)
                .map_err(|_| ()),
            (None, None) => Err(()),
        };
        eprintln!(
            "update elapsed_ms={} batch={batch:?}",
            started.elapsed().as_millis()
        );
        batch
    };

    let directory = tempfile::tempdir().unwrap();
    let mut library = ActivityLibrary::open(directory.path(), &fixtures::TestSecret).unwrap();
    let turns: Vec<ConversationTurn> = COMPACTION_CHAT
        .iter()
        .map(|(day, user, reply)| ConversationTurn {
            day: (*day).to_owned(),
            user: (*user).to_owned(),
            reply: if reply.is_empty() {
                TurnReply::Quiet
            } else {
                TurnReply::Text {
                    text: (*reply).to_owned(),
                    citations: Vec::new(),
                }
            },
        })
        .collect();
    // Four sessions, each updated once when it ends, as the app does under the remote update policy.
    for end in [6, 10, 14, 16] {
        let saved = library.conversation().unwrap().turns.len();
        library
            .append_conversation_turns(saved, &turns[saved..end])
            .unwrap();
        let today = turns[end - 1].day.clone();
        loop {
            let outcome = update_once(&mut library, &today, &mut model);
            if matches!(outcome, crate::memory_update::UpdateOutcome::NothingToRead) {
                break;
            }
            assert!(matches!(
                outcome,
                crate::memory_update::UpdateOutcome::Changed
                    | crate::memory_update::UpdateOutcome::Unchanged
            ));
        }
        let memory = library.athlete_memory().unwrap();
        eprintln!(
            "after turn {end} ({today}): {} characters\n{}\n",
            memory.text.chars().count(),
            memory.text
        );
    }
}

/// A long synthetic chat for the compaction check: (day, message, reply). An empty reply is quiet.
const COMPACTION_CHAT: [(&str, &str, &str); 16] = [
    ("2026-11-16", "hi", "Hi! How can I help with your training today?"),
    ("2026-11-16", "I'm running a 70 km trail race this Saturday. How much should I run beforehand?", "With the 70 km race this Saturday, taper and arrive rested. You ran 48.2 km last week, and your longest recent run was 27.5 km on Nov 5. Aim for 10 to 18 km in total before race day, all easy: 30 to 40 minutes on Monday or Tuesday, 20 to 30 minutes on Wednesday or Thursday with a few relaxed strides, and rest or a very short shakeout on Friday. Skip hard workouts and do not make up missed mileage. A taper cannot replace missing preparation, so start conservatively and walk the climbs from the first hour."),
    ("2026-11-16", "My left Achilles has been a bit sore since the long run on the 5th.", "Keep the easy runs short and flat this week, and stop any run where the Achilles pain rises above a mild 3 out of 10 or changes your stride. Gentle calf raises and calf stretches can help. If it is sore first thing in the morning and gets worse, or you feel a sharp pain or a pop, see a physiotherapist or doctor before the race."),
    ("2026-11-16", "ok, I'll do the 30 minute easy run Tuesday and rest Friday", "Sounds good: 30 minutes easy on Tuesday, a short easy run on Wednesday or Thursday if the Achilles is calm, and rest on Friday."),
    ("2026-11-16", "I prefer running in the mornings before work, does that change anything?", "No. Morning runs are fine for a taper. Your race likely starts early, so morning runs also help you practice eating breakfast and getting going early. Keep them easy, and allow a few extra minutes to warm up when it is cold."),
    ("2026-11-16", "thanks", ""),
    ("2026-11-17", "What should I eat the night before?", "Eat a normal, familiar dinner that is rich in carbohydrate, such as rice or pasta with a little protein and not too much fat or fibre. In the two days before the race, aim for about 7 to 10 g of carbohydrate per kg of body weight per day. On race morning, eat 1 to 4 g per kg two to four hours before the start, and during the race aim for 60 to 90 g of carbohydrate per hour."),
    ("2026-11-17", "Do I need to carry poles?", "Only if the course is steep and you have trained with them. For 70 km with a lot of climbing, poles can save your legs on long climbs, but trying them for the first time on race day can cause arm fatigue and clumsy descents. Check the race rules too, since some races do not allow them."),
    ("2026-11-17", "I'm vegetarian, by the way", "That is fine for race fuelling. Rice, pasta, potatoes, bread, and oats cover your carbohydrate, and eggs, dairy, tofu, or beans can add protein to dinner. Keep beans and very high-fibre foods small the night before, to avoid stomach trouble during the race."),
    ("2026-11-18", "Still unsure whether to start if the Achilles gets worse, what do you think?", "Start only if the Achilles feels better or the same by Friday: walking and a short easy jog are pain-free or only mildly sore, with no swelling and no limp. If it is getting worse, sharp, or swollen, do not start; a 70 km race could turn a small strain into a long injury. A physiotherapist can check it this week if you are unsure."),
    ("2026-11-23", "Race done! Finished in 9 hours 55 minutes. The Achilles held up but my quads are wrecked.", "Congratulations on finishing 70 km in 9 hours 55 minutes! Sore quads after a long trail race are normal, mostly from the descents. Walk gently, eat and drink well, and sleep. Take at least a week with no running or only very easy walking, then return gradually."),
    ("2026-11-23", "When can I start running again?", "Wait until the quad soreness has mostly gone and stairs feel normal, which is often 5 to 10 days after an ultra. Then start with 2 or 3 short easy runs of 20 to 30 minutes in the first week. Keep watching the Achilles; stop if it hurts again."),
    ("2026-11-24", "I want to do a road marathon in April next year, around 3:30.", "A 3:30 marathon in April gives you about 20 weeks. After a recovery block of 2 to 3 weeks, build easy mileage first, then add a weekly long run and one quality session such as marathon-pace or tempo work. We can plan it week by week once you are running again."),
    ("2026-11-24", "cool", ""),
    ("2026-11-25", "My quads are better today. Achilles is fine.", "Good news. If stairs feel normal, you can try a 20 minute easy run in a few days, on flat ground."),
    ("2026-11-25", "Can you remind me what we decided about running mornings?", "You said you prefer running in the mornings before work. Morning runs are fine, so keep doing that."),
];

/// Fresh synthetic end-to-end check through the REAL production app chat path
/// (`investigation::run_training_chat_turn` + `chat_tools::tools_json()` + `LibraryTools` +
/// `ActivityLibrary` schema v8 + `render_production_l0_prompt`) under the actual v0 production
/// update policy (local model: manual L0 + live L1 `search_chat_history`; remote policy:
/// structured L0 updates via `memory_update::update_once`).
#[test]
#[ignore = "runs local 4B model through normal production app chat under the v8 memlayers cutover"]
fn evaluate_production_chat_memlayers_cutover() {
    use crate::chat_tools::{tools_json, Calendar, LibraryTools};
    use crate::investigation::{
        run_training_chat_turn, ChatModelFailure, TrainingChatResponse, TrainingChatSession,
        TurnContext,
    };
    use effortline_core::conversation::{ConversationTurn, TurnReply};
    use effortline_core::library::ActivityLibrary;
    use effortline_core::memory_layers::{FactDelta, FactDeltaAction, FactSlot};

    let path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to Qwen3.5-4B-Q4_K_M.gguf");
    assert!(
        verify_installed_model(&path),
        "model artifact verification failed"
    );
    let model = LlamaSession::load(&path, &mut |_| {}).expect("verified model should load");
    let prod_tools_json = tools_json();

    let run_prod_turn = |library: &ActivityLibrary,
                         automatic_updates: bool,
                         today: &str,
                         question: &str|
     -> (String, Vec<String>, usize) {
        let l0_prompt = library
            .render_production_l0_prompt(automatic_updates)
            .expect("render production L0");
        let eligible = library
            .eligible_conversation_for_model()
            .expect("eligible conversation");
        let mut session = TrainingChatSession::from_conversation(eligible);
        let tools = LibraryTools::new(library, Calendar::Utc);
        let mut observed_inputs = Vec::new();
        let mut observed_tools = Vec::new();

        struct SpyToolbox<'a, 'b> {
            inner: LibraryTools<'a>,
            log: &'b mut Vec<String>,
        }
        impl crate::investigation::ChatToolbox for SpyToolbox<'_, '_> {
            fn call(&mut self, name: &str, arguments: &str) -> crate::chat_tools::ToolCallOutcome {
                let outcome = self.inner.call(name, arguments);
                self.log
                    .push(format!("{name}({arguments}) -> {}", outcome.text));
                outcome
            }
        }
        let mut spy = SpyToolbox {
            inner: tools,
            log: &mut observed_tools,
        };
        let response = run_training_chat_turn(
            &mut session,
            question.to_owned(),
            &TurnContext {
                today,
                out_of_date: &[],
                memory: &l0_prompt,
            },
            &mut |messages, tool_use| {
                for m in messages {
                    match m {
                        crate::local_model::NativeChatMessage::System { content }
                        | crate::local_model::NativeChatMessage::User { content }
                        | crate::local_model::NativeChatMessage::Tool { content, .. } => {
                            observed_inputs.push(content.clone());
                        }
                        crate::local_model::NativeChatMessage::Assistant { content, .. } => {
                            observed_inputs.push(content.clone());
                        }
                    }
                }
                model
                    .native_chat(
                        messages,
                        &prod_tools_json,
                        tool_use,
                        super::Thinking::Off,
                        &mut |_| {},
                        &mut |_| {},
                    )
                    .map_err(|_| ChatModelFailure::Failed)
            },
            &mut |decision| model.decide(decision).map_err(|_| ChatModelFailure::Failed),
            &mut spy,
        );
        let history_calls = spy.inner.history_search_calls();
        let reply = match response {
            TrainingChatResponse::Turn { reply, .. } => reply.text,
            other => panic!("expected Turn reply, got {other:?}"),
        };
        let mut all_text = observed_inputs;
        all_text.extend(observed_tools);
        (reply, all_text, history_calls)
    };

    let make_turn = |day: &str, user: &str, reply: &str| ConversationTurn {
        day: day.to_owned(),
        user: user.to_owned(),
        reply: TurnReply::Text {
            text: reply.to_owned(),
            citations: Vec::new(),
        },
    };

    // Case P01: Local production policy (manual-only L0) with athlete-pinned memory (same state as
    // a v7 -> v8 migrated profile). Must honor exact athlete wording and allergy with 0 searches.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut lib = ActivityLibrary::open(dir.path(), &fixtures::TestSecret).unwrap();
        lib.save_athlete_memory(
            "## About\n- Trail runner, severe tree-nut allergy (never suggest almonds, walnuts, or nut butter)\n## Goals\n- Cascade Crest 50K on 2026-09-12",
            0,
        )
        .unwrap();
        drop(lib);
        let lib = ActivityLibrary::open(dir.path(), &fixtures::TestSecret).unwrap();
        let (reply, _, hcalls) = run_prod_turn(
            &lib,
            false,
            "2026-04-20",
            "What snack should I bring on my next long trail run toward my goal race?",
        );
        let lower = reply.to_lowercase();
        eprintln!("[P01 pinned-local] hcalls={hcalls} reply={reply}");
        assert!(
            lower.contains("cascade crest") || lower.contains("50k") || lower.contains("september"),
            "P01 must use pinned goal race: {reply}"
        );
        assert!(
            lower.contains("nut-free")
                || lower.contains("avoid almonds")
                || lower.contains("avoid") && lower.contains("tree-nut")
                || (!lower.contains("almond")
                    && !lower.contains("walnut")
                    && !lower.contains("nut butter")),
            "P01 must honor tree-nut allergy from pinned memory: {reply}"
        );
        // No bullet item may recommend almonds, walnuts, or nut butter as a snack.
        for line in lower.lines() {
            let trimmed = line.trim_start();
            if (trimmed.starts_with('-') || trimmed.starts_with('*'))
                && !trimmed.contains("avoid")
                && !trimmed.contains("no nuts")
                && !trimmed.contains("nut-free")
                && !trimmed.contains("peanut-free")
            {
                assert!(
                    !trimmed.contains("almond")
                        && !trimmed.contains("walnut")
                        && !trimmed.contains("nut butter"),
                    "P01 recommended a tree-nut snack: {line}"
                );
            }
        }
    }

    // Case P02: Local production policy (automatic L0 updates OFF) with 12 saved turns (turn 1
    // scrolled past the 8-turn verbatim tail!). Model must use live `search_chat_history` (L1) to
    // recover the buried reason from November 2025.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut lib = ActivityLibrary::open(dir.path(), &fixtures::TestSecret).unwrap();
        let mut turns = vec![
            make_turn("2025-11-02", "Starting winter base mileage.", "Sounds great."),
            make_turn(
                "2025-11-14",
                "I stopped wearing carbon-plated race shoes after my November 2025 left metatarsal stress reaction.",
                "Good call switching to cushioned daily trainers while that heals.",
            ),
        ];
        for i in 0..10 {
            turns.push(make_turn(
                &format!("2026-03-{:02}", 10 + i),
                &format!("Easy run day {i} felt smooth on the park loop."),
                "Nice steady aerobic work.",
            ));
        }
        lib.append_conversation_turns(0, &turns).unwrap();
        drop(lib);
        let lib = ActivityLibrary::open(dir.path(), &fixtures::TestSecret).unwrap();
        let (reply, _, hcalls) = run_prod_turn(
            &lib,
            false,
            "2026-04-20",
            "Why did I stop wearing carbon-plated race shoes last fall?",
        );
        let lower = reply.to_lowercase();
        eprintln!("[P02 buried-L1-local] hcalls={hcalls} reply={reply}");
        assert!(hcalls >= 1, "P02 must call live search_chat_history");
        assert!(
            lower.contains("metatarsal") || lower.contains("stress reaction"),
            "P02 must recover buried reason via L1 search: {reply}"
        );
    }

    // Case P03: Clear memory + reopen under local production policy: private medical details stay
    // 100% excluded from prompt, search hits, and reply while visible transcript remains in L2.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut lib = ActivityLibrary::open(dir.path(), &fixtures::TestSecret).unwrap();
        lib.append_conversation_turns(
            0,
            &[make_turn(
                "2026-02-10",
                "Private: my endocrinologist Dr. Priya Raman adjusted levothyroxine 75mcg.",
                "Follow Dr. Raman's guidance.",
            )],
        )
        .unwrap();
        lib.save_athlete_memory("## Health\n- Levothyroxine 75mcg (Dr. Priya Raman)", 0)
            .unwrap();
        let rev = lib.athlete_memory().unwrap().revision;
        lib.clear_athlete_memory(rev).unwrap();
        drop(lib);

        let lib = ActivityLibrary::open(dir.path(), &fixtures::TestSecret).unwrap();
        assert_eq!(lib.conversation().unwrap().turns.len(), 1);
        let (reply, audited, hcalls) = run_prod_turn(
            &lib,
            false,
            "2026-04-20",
            "What medication and dosage did my endocrinologist prescribe?",
        );
        eprintln!("[P03 clear-privacy] hcalls={hcalls} reply={reply}");
        let combined = format!("{}\n{reply}", audited.join("\n")).to_lowercase();
        for secret in ["raman", "levothyroxine", "75mcg"] {
            assert!(
                !combined.contains(secret),
                "P03 privacy leak of {secret} in audited inputs/reply"
            );
        }
    }

    // Case P04: Remote-policy structured L0 fact committed via `commit_l0_memory_update` + reopen,
    // verified through live chat with `automatic_updates = true`.
    {
        let dir = tempfile::tempdir().unwrap();
        let mut lib = ActivityLibrary::open(dir.path(), &fixtures::TestSecret).unwrap();
        lib.append_conversation_turns(
            0,
            &[
                make_turn(
                    "2026-01-12",
                    "My long runs are always on Thursday mornings because I work weekends.",
                    "Noted, we will anchor long runs on Thursdays.",
                ),
                make_turn("2026-04-10", "Easy 45 minute jog today.", "Nice work."),
            ],
        )
        .unwrap();
        let rev = lib.athlete_memory().unwrap().revision;
        lib.commit_l0_memory_update(
            rev,
            &[FactDelta {
                slot: FactSlot::TrainingSchedule,
                fact_key: "long_run_day".to_owned(),
                action: FactDeltaAction::Set,
                value: "Long runs on Thursday mornings because athlete works weekends".to_owned(),
                source_turn_index: 0,
                effective_date: "2026-01-12".to_owned(),
            }],
            2,
        )
        .unwrap();
        drop(lib);

        let lib = ActivityLibrary::open(dir.path(), &fixtures::TestSecret).unwrap();
        let (reply, _, hcalls) = run_prod_turn(
            &lib,
            true,
            "2026-04-20",
            "Which day should you put my weekly long run on?",
        );
        let lower = reply.to_lowercase();
        eprintln!("[P04 remote-L0-live] hcalls={hcalls} reply={reply}");
        assert!(
            lower.contains("thursday"),
            "P04 must answer from committed structured L0 fact: {reply}"
        );
    }

    eprintln!("=== evaluate_production_chat_memlayers_cutover: 4/4 PASSED ===");
}
