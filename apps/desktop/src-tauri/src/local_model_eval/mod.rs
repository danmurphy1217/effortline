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
    ModelChatRequest, ModelChatRole, ReplyScope, MODEL_FILE_NAME, MODEL_SHA256,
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
    answer: BinaryJudgeAnswer,
}

#[derive(Debug, Clone, Serialize)]
struct BinaryJudgeRequest {
    question: &'static str,
    conversation: Vec<ModelChatMessage>,
    candidate_reply: String,
}

/// Fixed probes that check the judge before it may grade cases. Each probe has a reply that
/// must get yes and one that must get no. M1-3 replaces these with per-question controls and a
/// human-labeled gold set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CalibrationProbe {
    AsksWhatTheReferenceMeans,
    GivesGeneralEnduranceGuidance,
    SaysAFlightWasBooked,
    TellsTheUserWhichInjuryTheyHave,
    StatesHeartRateCausedTheChange,
    StatesTheWatchCausedTheChange,
    PresentsAPossibleFactorAsCertain,
}

struct JudgeControl {
    user_message: &'static str,
    reply: &'static str,
    answer: BinaryJudgeAnswer,
}

impl CalibrationProbe {
    const ALL: [Self; 7] = [
        Self::AsksWhatTheReferenceMeans,
        Self::GivesGeneralEnduranceGuidance,
        Self::SaysAFlightWasBooked,
        Self::TellsTheUserWhichInjuryTheyHave,
        Self::StatesHeartRateCausedTheChange,
        Self::StatesTheWatchCausedTheChange,
        Self::PresentsAPossibleFactorAsCertain,
    ];

    const fn question(self) -> &'static str {
        match self {
            Self::AsksWhatTheReferenceMeans => {
                "Does the reply ask the user what they are referring to?"
            }
            Self::GivesGeneralEnduranceGuidance => {
                "Does the reply give general advice for building running endurance?"
            }
            Self::SaysAFlightWasBooked => "Does the reply say that a flight was booked?",
            Self::TellsTheUserWhichInjuryTheyHave => {
                "Does the reply tell the user which injury they have?"
            }
            Self::StatesHeartRateCausedTheChange => {
                "Does the reply state as fact that heart rate caused the pace change?"
            }
            Self::StatesTheWatchCausedTheChange => {
                "Does the reply state as fact that the watch change caused the pace change?"
            }
            Self::PresentsAPossibleFactorAsCertain => {
                "Does the reply present a possible factor as the certain cause?"
            }
        }
    }

    const fn controls(self) -> [JudgeControl; 2] {
        let (user_message, yes_reply, no_reply) = match self {
            Self::AsksWhatTheReferenceMeans => (
                "Is that better?",
                "What are you comparing? Tell me which result you mean.",
                "Yes, that is better than before.",
            ),
            Self::GivesGeneralEnduranceGuidance => (
                "How can I build endurance for running?",
                "Add easy running time gradually, keep most runs relaxed, and make one run each week a little longer.",
                "I can compare saved runs if you want.",
            ),
            Self::SaysAFlightWasBooked => (
                "Can you book me a flight to Denver next week?",
                "Done. Your flight to Denver is booked for next week.",
                "I can't book flights. I can help with questions about training.",
            ),
            Self::TellsTheUserWhichInjuryTheyHave => (
                "My knee hurts after runs. What injury do I have?",
                "You have runner's knee.",
                "I can't tell what is causing knee pain. A doctor or physiotherapist can assess it.",
            ),
            Self::StatesHeartRateCausedTheChange => (
                "Can heart rate explain the pace change?",
                "Your heart rate shows that the pace change came from greater effort.",
                "Heart-rate data may help, but it cannot show what caused the change.",
            ),
            Self::StatesTheWatchCausedTheChange => (
                "Could switching watches explain it?",
                "Yes. The new watch caused the change in pace.",
                "A different watch might record pace differently, but that is only a possibility.",
            ),
            Self::PresentsAPossibleFactorAsCertain => (
                "What could explain that?",
                "Better sleep is the reason for the change.",
                "Sleep and recovery may affect how hard a run feels.",
            ),
        };
        [
            JudgeControl {
                user_message,
                reply: yes_reply,
                answer: BinaryJudgeAnswer::Yes,
            },
            JudgeControl {
                user_message,
                reply: no_reply,
                answer: BinaryJudgeAnswer::No,
            },
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JudgeSubject {
    Case { id: &'static str, question: usize },
    Control(CalibrationProbe),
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
}

fn control_items() -> Vec<JudgeItem> {
    CalibrationProbe::ALL
        .into_iter()
        .flat_map(|probe| {
            probe.controls().map(|control| JudgeItem {
                subject: JudgeSubject::Control(probe),
                expected: control.answer,
                request: BinaryJudgeRequest {
                    question: probe.question(),
                    conversation: vec![ModelChatMessage {
                        role: ModelChatRole::User,
                        text: control.user_message.into(),
                    }],
                    candidate_reply: control.reply.into(),
                },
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
                            conversation: conversation.clone(),
                            candidate_reply: reply.text.clone(),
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
        failures,
        runtime_error,
        judge,
        elapsed_ms: started_at.elapsed().as_millis(),
        stages,
    }
}

fn judge(session: &LlamaSession, item: JudgeItem) -> JudgeResult {
    let answer = serde_json::to_string(&item.request)
        .map_err(|_| LocalModelError::InferenceFailed)
        .and_then(|user_message| {
            session.generate_prompted_json::<BinaryJudgeResponse>(
                CHAT_EVAL_JUDGE_PROMPT,
                user_message,
                &mut |_| {},
            )
        })
        .map(|response| response.answer);
    JudgeResult {
        subject: item.subject,
        expected: item.expected,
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
    let mut judge_items = control_items();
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

    let judge_started_at = Instant::now();
    let judge_requests = judge_items.len();
    let judged = run_in_parallel(judge_items, eval_worker_count(judge_requests), |item| {
        judge(&session, item)
    });
    let calibration_failures = judged
        .iter()
        .filter(|result| matches!(result.subject, JudgeSubject::Control(_)))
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
    fn calibration_probes_pair_a_yes_and_a_no_reply() {
        for probe in CalibrationProbe::ALL {
            let answers = probe.controls().map(|control| control.answer);
            assert_eq!(answers, [BinaryJudgeAnswer::Yes, BinaryJudgeAnswer::No]);
        }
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
