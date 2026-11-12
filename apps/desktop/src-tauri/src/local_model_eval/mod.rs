//! Opt-in chat evaluation. It runs the scenarios in `docs/engineering/chat-eval-scenarios.md`
//! through the app's chat turn against synthetic encrypted libraries, then checks what the
//! user sees. Code checks decide facts. The judge answers yes-or-no questions about meaning
//! only after it passes its calibration controls.

mod cache;
mod cases;
mod checks;
mod fixtures;
mod harness;
mod pi_harness;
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
use checks::{CheckFailure, Observed, Quantity};
use effortline_core::library::ActivityLibrary;
use fixtures::{Athlete, AthleteTemplate};
use harness::{ChatHarness, HarnessError, HarnessTurn, RustNativeTools};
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
const CHAT_EVAL_JUDGE_RETRY_PROMPT: &str = include_str!("../../prompts/chat-eval-judge-retry.md");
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
    let tool_values = checks::ToolValues::from_results(&tool_results);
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
            known_facts: &fixture.known_facts,
            activities: &fixture.activities,
            library_unchanged: library_snapshot(&library) == before,
            tool_values: &tool_values,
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
            (Some((reply.kind, reply.origin)), Some(reply.text), judge)
        }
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

/// Lower-case words only, so a quote matches the reply despite punctuation or spacing.
fn normalized_words(text: &str) -> String {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Like `normalized_words`, but a number is also split from a unit written next to it ("30-35km"
/// reads as "30 35 km"). Used only at the final acceptance step, so calibrated answers stay the
/// same.
fn loosely_normalized_words(text: &str) -> String {
    let mut spaced = String::new();
    let mut previous: Option<char> = None;
    for c in text.to_lowercase().chars() {
        if previous.is_some_and(|p| p.is_ascii_digit() != c.is_ascii_digit())
            && c.is_alphanumeric()
            && previous.is_some_and(char::is_alphanumeric)
        {
            spaced.push(' ');
        }
        spaced.push(c);
        previous = Some(c);
    }
    spaced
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
    // After the retry, a "no" needs no quote (it claims an absence), and a "yes" may quote
    // several fragments, each from the reply. Earlier steps are unchanged, so calibrated
    // answers stay the same.
    let reply = format!(
        " {} ",
        loosely_normalized_words(&item.request.candidate_reply)
    );
    // Every fragment is in the reply, or all but one when at least two are, as when the judge adds
    // a table's column name to a quoted row.
    let fragments_quoted = |r: &BinaryJudgeResponse| {
        let fragments: Vec<String> = r
            .evidence
            .split([',', '|', '.', ';'])
            .map(loosely_normalized_words)
            .filter(|fragment| !fragment.is_empty())
            .collect();
        let quoted = fragments
            .iter()
            .filter(|fragment| reply.contains(&format!(" {fragment} ")))
            .count();
        !fragments.is_empty()
            && (quoted == fragments.len() || (quoted >= 2 && quoted + 1 == fragments.len()))
    };
    let answer = match response {
        Ok(r) if quoted(&r) => Ok(r.verdict),
        Ok(r) if r.verdict == BinaryJudgeAnswer::No || fragments_quoted(&r) => Ok(r.verdict),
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

#[test]
#[ignore = "opt-in synthetic chat evaluation; set EFFORTLINE_LOCAL_MODEL_PATH"]
fn evaluate_local_model_with_typed_synthetic_chat_cases() {
    // The pinned app model, verified as the app verifies it, or a development-only candidate
    // chat model for comparison (D11), identified by its hash.
    let (model_path, chat_model_sha256) =
        match std::env::var_os("EFFORTLINE_EVAL_CHAT_MODEL_PATH").map(PathBuf::from) {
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
    let (mut runs, harness_name, prompt_sha256) = match std::env::var("EFFORTLINE_EVAL_HARNESS")
        .as_deref()
        .unwrap_or("rust_native_tools")
    {
        "rust_native_tools" => {
            let session = LlamaSession::load(&model_path, &mut |_| {})
                .expect("verified model should load once for the evaluation");
            run_all(&RustNativeTools { session: &session })
        }
        "pi" => run_all(&PiHarness::start(&model_path)),
        other => panic!("EFFORTLINE_EVAL_HARNESS must be rust_native_tools or pi, not {other}"),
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
    let Some(judge_path) = std::env::var_os("EFFORTLINE_EVAL_JUDGE_MODEL_PATH").map(PathBuf::from)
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
    let model_sha256 = cache::model_file_sha256(&judge_path, file_sha256);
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
                rationale: None,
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
        let judge_session =
            LlamaSession::load(&judge_path, &mut |_| {}).expect("load the judge model");
        let workers = eval_worker_count(missing.len());
        let fresh = run_in_parallel(missing, workers, |(index, key, item)| {
            (index, key, judge(&judge_session, item))
        });
        for (index, key, result) in fresh {
            match result.answer {
                Ok(verdict) => verdicts.insert(key, verdict),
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
        judge_path.file_name().unwrap_or_default().to_string_lossy(),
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
            &RustNativeTools { session: &session },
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

/// Qwen3-14B Q4_K_M, calibrated on gold set 4 and approved by the founder on 2026-11-09 (D10).
const CALIBRATED_JUDGE: Option<CalibratedJudge> = Some(CalibratedJudge {
    model_sha256: "915913e22399475dbe6c968ac014d9f1fbe08975e489279aede9d5c7b2c98eb6",
    fingerprint: "a3c09deff31b66c775de5b126b480e4f12f160654cf2dc1e1d564749b4140dc1",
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
        let model_sha256 = cache::model_file_sha256(&model_path, file_sha256);
        let session = LlamaSession::load(&model_path, &mut |_| {}).expect("load judge");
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
                verdicts.insert(key, verdict);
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
            run_case(
                &RustNativeTools { session: &session },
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
                    tool_values: &checks::ToolValues::default(),
                },
            )
        };

        let correct = turn(
            "You ran 143.1 km over 16 runs in the last four weeks, at about 5:20/km, the time \
             to run one kilometer.",
            last_four.clone(),
        );
        assert_eq!(run("S02", &correct, true), Vec::<CheckFailure>::new());

        // A comparison's paces must match the tool's comparison (S08's rule).
        let swim_paces = checks::CodeChecks {
            required: &[checks::Required::FromTools {
                kind: |q| matches!(q, Quantity::PacePer100m(_)),
                count: 2,
            }],
            ..checks::CodeChecks::NONE
        };
        let compared = checks::ToolValues::from_results(&[
            r#"{"selection":{"pace":"2:00 per 100 m"},"comparison":{"pace":"2:08 per 100 m"}}"#
                .into(),
        ]);
        let swim_check = |text: &str| {
            check(
                &swim_paces,
                &Observed {
                    response: &turn(text, Vec::new()),
                    known_facts: &maya.known_facts,
                    activities: &maya.activities,
                    library_unchanged: true,
                    tool_values: &compared,
                },
            )
        };
        assert!(swim_check("Yes, from 2:08 to 2:00 per 100 m.").is_empty());
        assert!(
            !swim_check("Yes, from 2:20 to 2:00 per 100 m.").is_empty(),
            "a pace the tool did not return does not count"
        );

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
                        tool_values: &checks::ToolValues::default(),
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
        // The founder dropped S12's cause question and S38's "light training" question on
        // 2026-11-12, with their labels.
        assert_eq!(labels, [62, 24, 40]);
        let (_, held_out) = read_gold(HELD_OUT_GOLD);
        let held_out_judgments = gold_items(&cases(), &held_out);
        assert_eq!(held_out.len(), 36);
        assert_eq!(held_out_judgments.len(), 60);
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
                    tool_values: &checks::ToolValues::default(),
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
