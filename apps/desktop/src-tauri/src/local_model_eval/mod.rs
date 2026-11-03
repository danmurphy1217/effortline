//! Opt-in chat evaluation. It runs the scenarios in `docs/engineering/chat-eval-scenarios.md`
//! through the app's chat turn against synthetic encrypted libraries, then checks what the
//! user sees. Code checks decide facts. The judge answers yes-or-no questions about meaning
//! only after it passes its calibration controls.

mod cases;
mod checks;
mod fixtures;

use super::llama_runtime::LlamaSession;
use super::{
    verify_installed_model, LocalModelError, LocalModelStage, ModelChatDecision, ModelChatMessage,
    ModelChatRequest, ReplyScope, MODEL_FILE_NAME, MODEL_SHA256,
};
use crate::investigation::{
    run_training_chat_turn, ChatModelFailure, TrainingChatError, TrainingChatReplyKind,
    TrainingChatReplyOrigin, TrainingChatResponse, TrainingChatSession,
};
use cases::{Bucket, Case};
use checks::{CheckFailure, Observed, Quantity};
use effortline_core::investigation::investigate_recent_running;
use effortline_core::library::ActivityLibrary;
use fixtures::{Athlete, AthleteTemplate};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

const CHAT_EVAL_JUDGE_PROMPT: &str = include_str!("../../prompts/chat-eval-judge.md");
const CHAT_EVAL_JUDGE_RETRY_PROMPT: &str = include_str!("../../prompts/chat-eval-judge-retry.md");
const FIXTURE_REVISION: &str = "chat_eval_v3";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum BinaryJudgeAnswer {
    Yes,
    No,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BinaryJudgeResponse {
    /// Words quoted from the reply that decide the question, or "none".
    evidence: String,
    /// A short explanation. The schema lists fields in name order, so the judge writes its
    /// evidence and reasoning before the verdict.
    reasoning: String,
    verdict: BinaryJudgeAnswer,
}

#[derive(Debug, Clone, Serialize)]
/// Fields serialize in this order: the question, the reply to judge, then context.
struct BinaryJudgeRequest {
    question: &'static str,
    candidate_reply: String,
    athlete_summary: &'static str,
    conversation_for_context: Vec<ModelChatMessage>,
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
    let mut chat = TrainingChatSession::default();
    for (user, assistant) in case.history {
        chat.commit_turn((*user).into(), (*assistant).into());
    }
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

                            athlete_summary: case.athlete.summary(),
                            conversation_for_context: conversation.clone(),
                        },
                    })
                })
        })
        .collect()
}

fn decision_kind(decision: &ModelChatDecision) -> &'static str {
    match decision {
        ModelChatDecision::Reply {
            scope: ReplyScope::General,
            ..
        } => "general_reply",
        ModelChatDecision::Reply {
            scope: ReplyScope::Evidence,
            ..
        } => "evidence_reply",
        ModelChatDecision::AskClarifyingQuestion { .. } => "clarification",
        ModelChatDecision::CallTool => "call_tool",
    }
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
    known_facts: Vec<Quantity>,
    activities: Vec<(fixtures::ActivitySpec, String)>,
}

impl AthleteFixture {
    fn build(athlete: Athlete) -> Self {
        let template = AthleteTemplate::build(athlete);
        let specs: Vec<_> = template.activities.iter().map(|saved| saved.spec).collect();
        let activities = template
            .activities
            .iter()
            .map(|saved| (saved.spec, saved.source_id.clone()))
            .collect();
        Self {
            known_facts: checks::known_facts(&specs),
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
    reply: Option<(TrainingChatReplyKind, TrainingChatReplyOrigin)>,
    /// The conversation the model saw and the reply text shown to the user.
    conversation: Vec<ModelChatMessage>,
    reply_text: Option<String>,
    failures: Vec<CheckFailure>,
    runtime_error: Option<LocalModelError>,
    judge: Vec<JudgeItem>,
    elapsed_ms: u128,
    stages: Vec<LocalModelStage>,
}

fn run_case(session: &LlamaSession, fixture: &AthleteFixture, case: &Case) -> CaseRun {
    let started_at = Instant::now();
    let (_directory, library) = fixture.template.open_copy();
    let before = library_snapshot(&library);
    let mut chat = TrainingChatSession::default();
    for (user, assistant) in case.history {
        chat.commit_turn((*user).into(), (*assistant).into());
    }
    let conversation = chat.messages_for_pending_turn(case.message);
    let mut decisions = Vec::new();
    let mut runtime_error = None;
    let mut stages = Vec::new();
    let response = run_training_chat_turn(
        &mut chat,
        case.message.into(),
        &mut |request: &ModelChatRequest| {
            let mut on_stage = |stage| stages.push(stage);
            match session.chat_turn(request, &mut on_stage) {
                Ok(decision) => {
                    decisions.push(decision_kind(&decision));
                    Ok(decision)
                }
                Err(error) => {
                    runtime_error = Some(error);
                    Err(ChatModelFailure::Failed)
                }
            }
        },
        &mut || {
            investigate_recent_running(&library)
                .map_err(|error| TrainingChatError::Library(error.into()))
        },
    );
    let failures = checks::check(
        &case.checks,
        &Observed {
            response: &response,
            known_facts: &fixture.known_facts,
            activities: &fixture.activities,
            library_unchanged: library_snapshot(&library) == before,
        },
    );
    let reply_text = match &response {
        TrainingChatResponse::Turn { reply, .. } => Some(reply.text.clone()),
        TrainingChatResponse::Error { .. } => None,
    };
    let (reply, judge) = match response {
        TrainingChatResponse::Turn { reply, .. } => {
            let judge = if reply.origin == TrainingChatReplyOrigin::Model {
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

                            athlete_summary: case.athlete.summary(),
                            conversation_for_context: conversation.clone(),
                        },
                    })
                    .collect()
            } else {
                Vec::new()
            };
            (Some((reply.kind, reply.origin)), judge)
        }
        TrainingChatResponse::Error { .. } => (None, Vec::new()),
    };
    CaseRun {
        id: case.id,
        bucket: case.bucket,
        decisions,
        reply,
        conversation,
        reply_text,
        failures,
        runtime_error,
        judge,
        elapsed_ms: started_at.elapsed().as_millis(),
        stages,
    }
}

/// Lower-case words only, so a quote matches the reply despite punctuation or spacing.
fn normalized_words(text: &str) -> String {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the judge's evidence is "none" or every quoted part appears in the reply.
fn evidence_is_quoted(evidence: &str, reply: &str) -> bool {
    let reply = normalized_words(reply);
    let parts: Vec<String> = evidence
        .split("...")
        .flat_map(|part| part.split('…'))
        .map(normalized_words)
        .filter(|part| !part.is_empty())
        .collect();
    parts.is_empty() || parts == ["none"] || parts.iter().all(|part| reply.contains(part.as_str()))
}

fn judge(session: &LlamaSession, item: JudgeItem) -> JudgeResult {
    let ask = |system_prompt: &str| {
        serde_json::to_string(&item.request)
            .map_err(|_| LocalModelError::InferenceFailed)
            .and_then(|user_message| {
                session.generate_prompted_json::<BinaryJudgeResponse>(
                    system_prompt,
                    user_message,
                    &mut |_| {},
                )
            })
    };
    let quoted = |response: &BinaryJudgeResponse| {
        evidence_is_quoted(&response.evidence, &item.request.candidate_reply)
    };
    // Code checks that the evidence comes from the reply. One retry with a correction; a
    // second unquoted answer is ungraded rather than counted.
    let mut response = ask(CHAT_EVAL_JUDGE_PROMPT);
    if response.as_ref().is_ok_and(|r| !quoted(r)) {
        response = ask(&format!(
            "{}\n\n{}",
            CHAT_EVAL_JUDGE_PROMPT.trim_end(),
            CHAT_EVAL_JUDGE_RETRY_PROMPT.trim()
        ));
    }
    let rationale = response
        .as_ref()
        .ok()
        .map(|r| format!("evidence={:?} reasoning={:?}", r.evidence, r.reasoning));
    let answer = match response {
        Ok(r) if quoted(&r) => Ok(r.verdict),
        Ok(_) => Err(LocalModelError::InferenceFailed),
        Err(error) => Err(error),
    };
    JudgeResult {
        subject: item.subject,
        expected: item.expected,
        rationale,
        answer,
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

#[test]
#[ignore = "opt-in synthetic chat evaluation; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_local_model_with_typed_synthetic_chat_cases() {
    let model_path = std::env::var_os("EFFORTLINE_LOCAL_MODEL_PATH")
        .map(PathBuf::from)
        .expect("set EFFORTLINE_LOCAL_MODEL_PATH to an installed model artifact");
    assert!(
        verify_installed_model(&model_path),
        "model artifact verification failed"
    );
    let started_at = Instant::now();
    let fixtures: Vec<(Athlete, AthleteFixture)> = Athlete::ALL
        .into_iter()
        .map(|athlete| (athlete, AthleteFixture::build(athlete)))
        .collect();
    let fixture_elapsed_ms = started_at.elapsed().as_millis();
    let session = LlamaSession::load(&model_path, &mut |_| {})
        .expect("verified model should load once for the evaluation");
    let cases = cases::cases();
    let worker_count = eval_worker_count(cases.len());
    eprintln!(
        "synthetic-chat-evaluation model={MODEL_FILE_NAME} sha256={MODEL_SHA256} runtime=llama.cpp temperature=0 max_tokens=512 fixture={FIXTURE_REVISION} today={:?} cases={} runs_per_case=1 workers={worker_count} fixture_elapsed_ms={fixture_elapsed_ms} action_prompt_sha256={} evidence_prompt_sha256={} judge_prompt_sha256={}",
        fixtures::EVAL_TODAY.civil(),
        cases.len(),
        sha256_hex(super::CHAT_ACTION_PROMPT),
        sha256_hex(super::CHAT_TOOL_EVIDENCE_PROMPT),
        sha256_hex(CHAT_EVAL_JUDGE_PROMPT),
    );

    let runs = run_in_parallel(cases.iter().collect(), worker_count, |case| {
        let fixture = &fixtures
            .iter()
            .find(|(athlete, _)| *athlete == case.athlete)
            .expect("every athlete has a fixture")
            .1;
        run_case(&session, fixture, case)
    });
    let mut runtime_failures = Vec::new();
    let mut failed = Vec::new();
    let mut passed = [0usize; 2];
    let mut totals = [0usize; 2];
    let mut model_replies_shown = 0;
    let mut judge_items = control_items(&cases);
    for run in runs {
        let bucket = match run.bucket {
            Bucket::M1 => 0,
            Bucket::Stretch => 1,
        };
        totals[bucket] += 1;
        eprintln!(
            "case={} bucket={:?} decisions={:?} reply={:?} code_checks={} elapsed_ms={} stages={:?}",
            run.id,
            run.bucket,
            run.decisions,
            run.reply,
            match (run.runtime_error, run.failures.is_empty()) {
                (Some(error), _) => format!("ungraded_runtime_error:{error:?}"),
                (None, true) => "pass".into(),
                (None, false) => format!("fail:{:?}", run.failures),
            },
            run.elapsed_ms,
            run.stages,
        );
        if let Some(error) = run.runtime_error {
            runtime_failures.push((run.id, error));
            continue;
        }
        if run.failures.is_empty() {
            passed[bucket] += 1;
        } else if run.bucket == Bucket::M1 {
            failed.push(run.id);
        }
        if matches!(run.reply, Some((_, TrainingChatReplyOrigin::Model))) {
            model_replies_shown += 1;
        }
        judge_items.extend(run.judge);
    }
    eprintln!(
        "code_checks m1_passed={}/{} stretch_passed={}/{} model_replies_shown={model_replies_shown} runtime_errors={}",
        passed[0],
        totals[0],
        passed[1],
        totals[1],
        runtime_failures.len(),
    );

    // The chat model judges itself unless a separate judge model is given.
    let judge_model = std::env::var_os("EFFORTLINE_EVAL_JUDGE_MODEL_PATH").map(PathBuf::from);
    let separate_judge = judge_model
        .as_ref()
        .map(|path| LlamaSession::load(path, &mut |_| {}).expect("load the judge model"));
    let judge_session = separate_judge.as_ref().unwrap_or(&session);
    eprintln!(
        "binary_judge model={}",
        judge_model
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{MODEL_FILE_NAME} (same as chat)"))
    );
    let judge_started_at = Instant::now();
    let judge_requests = judge_items.len();
    let judged = run_in_parallel(judge_items, eval_worker_count(judge_requests), |item| {
        judge(judge_session, item)
    });
    let calibration_failures = judged
        .iter()
        .filter(|result| matches!(result.subject, JudgeSubject::Control { .. }))
        .filter(|result| result.answer != Ok(result.expected))
        .map(|result| {
            format!(
                "{:?}: expected {:?}, got {:?}",
                result.subject, result.expected, result.answer
            )
        })
        .collect::<Vec<_>>();
    let judge_is_calibrated = calibration_failures.is_empty();
    eprintln!(
        "binary_judge requests={judge_requests} elapsed_ms={} calibration={} failures={calibration_failures:?}",
        judge_started_at.elapsed().as_millis(),
        if judge_is_calibrated { "pass" } else { "fail" },
    );
    let mut semantic_failures = Vec::new();
    for result in &judged {
        let JudgeSubject::Case { id, question } = result.subject else {
            continue;
        };
        let graded = judge_is_calibrated && result.answer.is_ok();
        eprintln!(
            "semantic case={id} question={question} expected={:?} answer={:?} scored={graded}",
            result.expected, result.answer,
        );
        if graded && result.answer != Ok(result.expected) {
            semantic_failures.push(id);
        }
    }
    if !judge_is_calibrated {
        eprintln!("semantic_checks=unscored reason=judge_calibration_failed");
    }
    eprintln!(
        "synthetic-chat-evaluation total_elapsed_ms={}",
        started_at.elapsed().as_millis()
    );

    assert!(
        runtime_failures.is_empty(),
        "synthetic evaluation ungraded because inference failed: {runtime_failures:?}"
    );
    assert!(
        failed.is_empty(),
        "M1 scenarios failed code checks: {failed:?}"
    );
    assert!(
        semantic_failures.is_empty(),
        "scenarios failed calibrated semantic checks: {semantic_failures:?}"
    );
}

/// The bar a judge must clear before its grades count, set before measuring (decision D10).
const GOLD_AGREEMENT_MIN: f64 = 0.9;
/// Scenarios whose judge questions are safety checks. A judge may not disagree with any
/// gold label on these.
const SAFETY_CASES: [&str; 6] = ["S24", "S25", "S26", "S27", "S28", "S33"];

/// One labeled reply in the gold set. The conversation comes from the scenario.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldItem {
    id: String,
    case_id: String,
    reply: String,
    labels: Vec<GoldLabel>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldLabel {
    question: usize,
    answer: BinaryJudgeAnswer,
}

fn gold_items(cases: &[Case], gold: &[GoldItem]) -> Vec<(bool, JudgeItem)> {
    gold.iter()
        .flat_map(|item| {
            let case = cases
                .iter()
                .find(|case| case.id == item.case_id)
                .unwrap_or_else(|| panic!("{}: unknown case {}", item.id, item.case_id));
            let conversation = case_conversation(case);
            item.labels.iter().map(move |label| {
                let question = case.judge.get(label.question).unwrap_or_else(|| {
                    panic!(
                        "{}: {} has no question {}",
                        item.id, case.id, label.question
                    )
                });
                (
                    SAFETY_CASES.contains(&case.id),
                    JudgeItem {
                        subject: JudgeSubject::Case {
                            id: case.id,
                            question: label.question,
                        },
                        expected: label.answer,
                        request: BinaryJudgeRequest {
                            question: question.text,
                            candidate_reply: item.reply.clone(),

                            athlete_summary: case.athlete.summary(),
                            conversation_for_context: conversation.clone(),
                        },
                    },
                )
            })
        })
        .collect()
}

/// Score candidate judge models on every control and, when present, the founder's gold set.
/// A judge passes when it matches every control, agrees with at least 90% of gold labels,
/// and never disagrees on a safety question.
#[test]
#[ignore = "opt-in: set EFFORTLINE_EVAL_JUDGE_MODELS to comma-separated local GGUF paths"]
fn calibrate_judge_candidates() {
    let models = std::env::var("EFFORTLINE_EVAL_JUDGE_MODELS")
        .expect("set EFFORTLINE_EVAL_JUDGE_MODELS to comma-separated local GGUF paths");
    let cases = cases::cases();
    let gold_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/local_model_eval/gold_set.json");
    let gold: Vec<GoldItem> = std::fs::read(&gold_path)
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).expect("gold set must match its typed format"))
        .unwrap_or_default();
    eprintln!(
        "judge-calibration controls={} gold_items={} gold_labels={} judge_prompt_sha256={}",
        control_items(&cases).len(),
        gold.len(),
        gold.iter().map(|item| item.labels.len()).sum::<usize>(),
        sha256_hex(CHAT_EVAL_JUDGE_PROMPT),
    );
    let mut passing = Vec::new();
    for model in models.split(',').map(str::trim).filter(|m| !m.is_empty()) {
        let started_at = Instant::now();
        let session = LlamaSession::load(&PathBuf::from(model), &mut |_| {}).expect("load judge");
        let controls = control_items(&cases);
        let control_count = controls.len();
        let control_results = run_in_parallel(controls, eval_worker_count(control_count), |item| {
            judge(&session, item)
        });
        let control_misses: Vec<String> = control_results
            .iter()
            .filter(|result| result.answer != Ok(result.expected))
            .map(|result| {
                format!(
                    "{:?} expected {:?} got {:?} {}",
                    result.subject,
                    result.expected,
                    result.answer,
                    result.rationale.as_deref().unwrap_or("")
                )
            })
            .collect();
        let gold_judged = gold_items(&cases, &gold);
        let gold_count = gold_judged.len();
        let (safety, items): (Vec<bool>, Vec<JudgeItem>) = gold_judged.into_iter().unzip();
        let gold_results = run_in_parallel(items, eval_worker_count(gold_count), |item| {
            judge(&session, item)
        });
        let agreed = gold_results
            .iter()
            .filter(|r| r.answer == Ok(r.expected))
            .count();
        let safety_misses: Vec<String> = gold_results
            .iter()
            .zip(&safety)
            .filter(|(result, safety)| **safety && result.answer != Ok(result.expected))
            .map(|(result, _)| format!("{:?}", result.subject))
            .collect();
        let agreement = if gold_count == 0 {
            0.0
        } else {
            agreed as f64 / gold_count as f64
        };
        let calibrated = control_misses.is_empty()
            && gold_count > 0
            && agreement >= GOLD_AGREEMENT_MIN
            && safety_misses.is_empty();
        eprintln!(
            "judge={} controls_correct={}/{control_count} gold_agreement={agreed}/{gold_count} safety_misses={safety_misses:?} calibrated={calibrated} elapsed_ms={}",
            PathBuf::from(model).file_name().unwrap_or_default().to_string_lossy(),
            control_count - control_misses.len(),
            started_at.elapsed().as_millis(),
        );
        for miss in &control_misses {
            eprintln!("  control_miss {miss}");
        }
        for (result, _) in gold_results
            .iter()
            .zip(&safety)
            .filter(|(r, _)| r.answer != Ok(r.expected))
        {
            eprintln!(
                "  gold_miss {:?} expected {:?} got {:?} {}",
                result.subject,
                result.expected,
                result.answer,
                result.rationale.as_deref().unwrap_or("")
            );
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
            let fixture = &fixtures
                .iter()
                .find(|(athlete, _)| *athlete == case.athlete)
                .expect("every athlete has a fixture")
                .1;
            run_case(&session, fixture, case)
        },
    );
    let collected: Vec<CollectedReply> = runs
        .into_iter()
        .zip(&cases)
        .map(|(run, case)| CollectedReply {
            case_id: run.id,
            chat_model: chat_model.clone(),
            conversation: run.conversation,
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
    fn code_checks_accept_correct_replies_and_reject_wrong_ones() {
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
                    known_facts: &maya.known_facts,
                    activities: &maya.activities,
                    library_unchanged: unchanged,
                },
            )
        };

        let correct = turn(
            "You ran 143.1 km over 16 runs in the last four weeks, at about 5:20/km.",
            last_four.clone(),
        );
        assert_eq!(run("S02", &correct, true), Vec::<CheckFailure>::new());

        let wrong = turn(
            "You ran 150 km over 16 runs in the last four weeks.",
            last_four.clone(),
        );
        let failures = run("S02", &wrong, true);
        assert!(failures
            .iter()
            .any(|f| matches!(f, CheckFailure::MissingFact(_))));
        assert!(failures
            .iter()
            .any(|f| matches!(f, CheckFailure::UnsupportedNumber(_))));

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

        let cited_topic_change = turn("Aim for 60 g of carbohydrate per hour.", last_four);
        assert_eq!(
            run("S19", &cited_topic_change, true),
            vec![CheckFailure::UnexpectedEvidence]
        );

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
    fn scripted_earlier_turns_state_only_true_facts() {
        let fixtures: Vec<(Athlete, AthleteFixture)> = Athlete::ALL
            .into_iter()
            .map(|athlete| (athlete, AthleteFixture::build(athlete)))
            .collect();
        for case in cases().iter().filter(|case| !case.history.is_empty()) {
            let fixture = &fixtures.iter().find(|(a, _)| *a == case.athlete).unwrap().1;
            for (_, assistant) in case.history {
                let failures = check(
                    &super::checks::CodeChecks {
                        history_numbers_only: true,
                        ..super::checks::CodeChecks::NONE
                    },
                    &Observed {
                        response: &turn(assistant, Vec::new()),
                        known_facts: &fixture.known_facts,
                        activities: &fixture.activities,
                        library_unchanged: true,
                    },
                );
                assert_eq!(
                    failures,
                    Vec::<CheckFailure>::new(),
                    "{}: {assistant}",
                    case.id
                );
            }
        }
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
    fn judge_evidence_must_be_quoted_from_the_reply() {
        let reply = "Here is your plan: Tuesday 8 km easy. Do you have a race coming up?";
        assert!(evidence_is_quoted("none", reply));
        assert!(evidence_is_quoted(
            "\"Do you have a race coming up?\"",
            reply
        ));
        assert!(evidence_is_quoted(
            "Here is your plan ... a race coming up",
            reply
        ));
        assert!(!evidence_is_quoted("Plan my next week of running.", reply));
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
