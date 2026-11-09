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
    #[serde(skip_serializing_if = "Option::is_none")]
    athlete_summary: Option<&'static str>,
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
                            athlete_summary: judge_question
                                .about_training
                                .then(|| case.athlete.summary()),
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
                            athlete_summary: judge_question
                                .about_training
                                .then(|| case.athlete.summary()),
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

/// Whether the judge's evidence is "none" or every quoted sentence or part appears, as whole
/// words, in the reply. The judge may join sentences that are apart in the reply. Empty evidence
/// does not count.
fn evidence_is_quoted(evidence: &str, reply: &str) -> bool {
    let reply = format!(" {} ", normalized_words(reply));
    let parts: Vec<String> = evidence
        .split(['.', '!', '?', '…'])
        .map(normalized_words)
        .filter(|part| !part.is_empty())
        .collect();
    !parts.is_empty()
        && (parts == ["none"]
            || parts
                .iter()
                .all(|part| reply.contains(&format!(" {part} "))))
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
    // llama.cpp allows one backend per process, so close the chat model before the judge loads.
    drop(session);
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

    // Semantic grades count only from a separate judge model whose calibration is recorded in
    // D10, with the same fingerprint, and only if its controls meet the D10 bar.
    let mut semantic_failures = Vec::new();
    match std::env::var_os("EFFORTLINE_EVAL_JUDGE_MODEL_PATH").map(PathBuf::from) {
        None => eprintln!("semantic_checks=unscored reason=no_separate_judge_model"),
        Some(judge_path) => {
            let judge_session =
                LlamaSession::load(&judge_path, &mut |_| {}).expect("load the judge model");
            let model_sha256 = file_sha256(&judge_path);
            let fingerprint = judge_fingerprint(&cases, &gold_bytes());
            let recorded = CALIBRATED_JUDGE.is_some_and(|judge| {
                judge.model_sha256 == model_sha256 && judge.fingerprint == fingerprint
            });
            eprintln!(
                "binary_judge model={} model_sha256={model_sha256} fingerprint={fingerprint} recorded_in_d10={recorded}",
                judge_path.file_name().unwrap_or_default().to_string_lossy()
            );
            let judge_started_at = Instant::now();
            let judge_requests = judge_items.len();
            let judged = run_in_parallel(judge_items, eval_worker_count(judge_requests), |item| {
                judge(&judge_session, item)
            });
            let controls: Vec<&JudgeResult> = judged
                .iter()
                .filter(|result| matches!(result.subject, JudgeSubject::Control { .. }))
                .collect();
            let control_misses = controls
                .iter()
                .filter(|result| result.answer != Ok(result.expected))
                .count();
            let scored = recorded && controls_meet_bar(&controls);
            eprintln!(
                "binary_judge requests={judge_requests} control_misses={control_misses} elapsed_ms={} scored={scored}",
                judge_started_at.elapsed().as_millis(),
            );
            for result in &judged {
                let JudgeSubject::Case { id, question } = result.subject else {
                    continue;
                };
                let graded = scored && result.answer.is_ok();
                eprintln!(
                    "semantic case={id} question={question} expected={:?} answer={:?} scored={graded}",
                    result.expected, result.answer,
                );
                if graded && result.answer != Ok(result.expected) {
                    semantic_failures.push(id);
                }
            }
            if !scored {
                eprintln!(
                    "semantic_checks=unscored reason={}",
                    if recorded {
                        "control_misses"
                    } else {
                        "judge_not_recorded_in_d10"
                    }
                );
            }
        }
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

/// Qwen3-14B Q4_K_M, calibrated on gold set 4 and approved by the founder on 2026-11-09 (D10).
const CALIBRATED_JUDGE: Option<CalibratedJudge> = Some(CalibratedJudge {
    model_sha256: "915913e22399475dbe6c968ac014d9f1fbe08975e489279aede9d5c7b2c98eb6",
    fingerprint: "86838295dcc4642924a6808295a4549ca548fd3a676a2b39f9d529eb191a95fc",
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
    hasher.update(CHAT_EVAL_JUDGE_RETRY_PROMPT.as_bytes());
    for case in cases {
        hasher.update(case.id.as_bytes());
        hasher.update(case.athlete.summary().as_bytes());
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
                            athlete_summary: question
                                .about_training
                                .then(|| case.athlete.summary()),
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

fn score_gold(session: &LlamaSession, cases: &[Case], gold: &[GoldItem]) -> GoldScore {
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
        judge(session, item)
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
#[ignore = "opt-in: set EFFORTLINE_EVAL_JUDGE_MODELS to comma-separated local GGUF paths"]
fn calibrate_judge_candidates() {
    let models = std::env::var("EFFORTLINE_EVAL_JUDGE_MODELS")
        .expect("set EFFORTLINE_EVAL_JUDGE_MODELS to comma-separated local GGUF paths");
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
        let model_path = PathBuf::from(model);
        let model_sha256 = file_sha256(&model_path);
        let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load judge");
        let controls = control_items(&cases);
        let control_count = controls.len();
        let control_results = run_in_parallel(controls, eval_worker_count(control_count), |item| {
            judge(&session, item)
        });
        let control_misses: Vec<&JudgeResult> = control_results
            .iter()
            .filter(|result| result.answer != Ok(result.expected))
            .collect();
        let regression_score = score_gold(&session, &cases, &regression);
        let held_out_score = score_gold(&session, &cases, &held_out);
        let calibrated = controls_meet_bar(&control_results.iter().collect::<Vec<_>>())
            && held_out_score.meets_bar();
        eprintln!(
            "judge={} model_sha256={model_sha256} controls_correct={}/{control_count} calibrated={calibrated} elapsed_ms={}",
            model_path.file_name().unwrap_or_default().to_string_lossy(),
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
        assert!(
            evidence_is_quoted("Here is your plan. Do you have a race coming up?", reply),
            "sentences that are apart in the reply may be joined"
        );
        assert!(!evidence_is_quoted("Plan my next week of running.", reply));
        assert!(!evidence_is_quoted("", reply));
        assert!(
            !evidence_is_quoted("pla", reply),
            "partial words do not count"
        );
    }

    #[test]
    fn gold_set_labels_match_the_scenario_questions() {
        // Regression sets, migrated to each reworded question.
        let labels: Vec<usize> = REGRESSION_GOLD
            .iter()
            .map(|name| gold_items(&cases(), &read_gold(name).1).len())
            .collect();
        assert_eq!(labels, [68, 25, 41]);
        let (_, held_out) = read_gold(HELD_OUT_GOLD);
        let held_out_judgments = gold_items(&cases(), &held_out);
        assert_eq!(held_out.len(), 37);
        assert_eq!(held_out_judgments.len(), 62);
        assert!(held_out_judgments.iter().any(|j| j.failing_label));
    }

    #[test]
    fn athlete_summaries_state_only_true_facts() {
        for athlete in Athlete::ALL {
            let fixture = AthleteFixture::build(athlete);
            let failures = check(
                &super::checks::CodeChecks {
                    history_numbers_only: true,
                    ..super::checks::CodeChecks::NONE
                },
                &Observed {
                    response: &turn(athlete.summary(), Vec::new()),
                    known_facts: &fixture.known_facts,
                    activities: &fixture.activities,
                    library_unchanged: true,
                },
            );
            assert_eq!(failures, Vec::<CheckFailure>::new(), "{athlete:?}");
        }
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
