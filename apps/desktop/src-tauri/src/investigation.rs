use crate::diagnostics::{Diagnostics, Event};
use crate::library_save::{LibraryState, SaveError};
use crate::library_secret::KeychainSecret;
#[cfg(target_os = "macos")]
use crate::local_model::LocalModelRuntime;
use crate::local_model::{
    EvidenceAlias, GeneratedExplanation, ModelChatMessage, ModelChatRole, ModelRunEvidence,
    NativeAssistantOutput, NativeChatMessage, NativeToolCall,
};
use effortline_core::investigation::{
    investigate_recent_running as analyze_recent_running, ActivityEvidence,
    DeviceHistory as CoreDeviceHistory, HeartRateComparison,
    InsufficientDataReason as CoreInsufficientDataReason, RunningInvestigation,
};
use effortline_core::library::ActivityLibrary;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Instant;
use tauri::ipc::Channel;
use tauri::Manager;

const VERSION: u8 = 1;

const MAX_CHAT_MESSAGE_CHARS: usize = 800;
const MAX_CHAT_HISTORY_MESSAGES: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum InvestigationStage {
    OpeningLibrary,
    AnalyzingActivities,
    VerifyingModel,
    LoadingModel,
    GeneratingExplanation,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(super) struct InvestigationProgress {
    version: u8,
    stage: InvestigationStage,
    elapsed_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum InvestigationOutcome {
    Compared,
    InsufficientData,
    Error,
}

fn report_stage(
    app: &tauri::AppHandle,
    operation: u64,
    started: Instant,
    progress: &Channel<InvestigationProgress>,
    stage: InvestigationStage,
) {
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let update = InvestigationProgress {
        version: VERSION,
        stage,
        elapsed_ms,
    };
    let _ = progress.send(update);
    app.state::<Diagnostics>()
        .record(operation, Event::InvestigationStage { stage, elapsed_ms });
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InvestigationRequest {
    version: u8,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TrainingChatRequest {
    version: u8,
    message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TrainingChatReplyKind {
    General,
    Evidence,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct TrainingChatReply {
    pub(super) text: String,
    pub(super) kind: TrainingChatReplyKind,
    pub(super) origin: TrainingChatReplyOrigin,
    pub(super) citations: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TrainingChatReplyOrigin {
    Model,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum TrainingChatResponse {
    Turn {
        version: u8,
        reply: TrainingChatReply,
        evidence: Option<Box<InvestigationResponse>>,
    },
    Error {
        version: u8,
        code: TrainingChatError,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub(super) enum TrainingChatError {
    InvalidRequest,
    Busy,
    ModelNotInstalled,
    ModelUnavailable,
    UnsafeModelResponse,
    Library(SaveError),
}

#[derive(Default)]
pub(super) struct TrainingChatState(std::sync::Mutex<TrainingChatSession>);

#[derive(Default)]
pub(super) struct TrainingChatSession {
    messages: Vec<ModelChatMessage>,
}

impl TrainingChatSession {
    /// The model's view of the next turn: the system prompt, the saved history, and the new
    /// message.
    pub(super) fn native_messages(&self, user_text: &str) -> Vec<NativeChatMessage> {
        std::iter::once(NativeChatMessage::System {
            content: CHAT_SYSTEM_PROMPT.into(),
        })
        .chain(
            self.messages_for_pending_turn(user_text)
                .into_iter()
                .map(|message| match message.role {
                    ModelChatRole::User => NativeChatMessage::User {
                        content: message.text,
                    },
                    ModelChatRole::Assistant => NativeChatMessage::Assistant {
                        content: message.text,
                        tool_calls: Vec::new(),
                    },
                }),
        )
        .collect()
    }

    pub(super) fn messages_for_pending_turn(&self, user_text: &str) -> Vec<ModelChatMessage> {
        let mut messages = self.messages.clone();
        messages.push(ModelChatMessage {
            role: ModelChatRole::User,
            text: user_text.to_owned(),
        });
        messages
    }

    pub(super) fn commit_turn(&mut self, user_text: String, assistant_text: String) {
        if self.messages.len() >= MAX_CHAT_HISTORY_MESSAGES {
            self.messages.drain(..2);
        }
        self.messages.push(ModelChatMessage {
            role: ModelChatRole::User,
            text: user_text,
        });
        self.messages.push(ModelChatMessage {
            role: ModelChatRole::Assistant,
            text: assistant_text,
        });
    }
}

#[derive(Clone)]
pub(super) struct ChatEvidence {
    pub(super) response: InvestigationResponse,
    pub(super) model_input: ModelInput,
    pub(super) source_ids: Vec<String>,
}

impl TrainingChatState {
    pub(super) fn reset(&self) -> bool {
        let Ok(mut session) = self.0.lock() else {
            return false;
        };
        *session = TrainingChatSession::default();
        true
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct RunningEvidence {
    pub(super) source_id: String,
    pub(super) started_at_unix_ms: i64,
    pub(super) duration_seconds: u64,
    pub(super) distance_m: f64,
    pub(super) pace_seconds_per_km: f64,
    pub(super) sample_count: usize,
    pub(super) heart_rate_sample_count: usize,
    pub(super) median_heart_rate_bpm: Option<f64>,
}

impl From<ActivityEvidence> for RunningEvidence {
    fn from(evidence: ActivityEvidence) -> Self {
        Self {
            source_id: evidence.source_id,
            started_at_unix_ms: evidence.started_at_unix_ms,
            duration_seconds: evidence.duration_seconds,
            distance_m: evidence.distance_m,
            pace_seconds_per_km: evidence.pace_seconds_per_km,
            sample_count: evidence.sample_count,
            heart_rate_sample_count: evidence.heart_rate_sample_count,
            median_heart_rate_bpm: evidence.median_heart_rate_bpm,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum HeartRateResult {
    Available {
        previous_median_bpm: f64,
        recent_median_bpm: f64,
    },
    InsufficientCoverage {
        previous_qualified_runs: usize,
        recent_qualified_runs: usize,
        required_runs_per_period: usize,
        minimum_samples_per_run: usize,
        minimum_coverage_percent: u8,
    },
}

impl From<HeartRateComparison> for HeartRateResult {
    fn from(value: HeartRateComparison) -> Self {
        match value {
            HeartRateComparison::Available {
                previous_median_bpm,
                recent_median_bpm,
            } => Self::Available {
                previous_median_bpm,
                recent_median_bpm,
            },
            HeartRateComparison::InsufficientCoverage {
                previous_qualified_runs,
                recent_qualified_runs,
                required_runs_per_period,
                minimum_samples_per_run,
                minimum_coverage_percent,
            } => Self::InsufficientCoverage {
                previous_qualified_runs,
                recent_qualified_runs,
                required_runs_per_period,
                minimum_samples_per_run,
                minimum_coverage_percent,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum InvestigationResponse {
    Compared {
        version: u8,
        previous_runs: Vec<RunningEvidence>,
        recent_runs: Vec<RunningEvidence>,
        pace: PaceResult,
        heart_rate: HeartRateResult,
        device_history: DeviceHistory,
        explanation: Option<GeneratedExplanation>,
        explanation_error: Option<crate::local_model::LocalModelError>,
    },
    InsufficientData {
        version: u8,
        eligible_runs: usize,
        required_runs: usize,
        reason: InsufficientDataReason,
    },
    Error {
        version: u8,
        code: SaveError,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum ModelInput {
    Compared(Box<ModelComparedInput>),
    // Sparse results stay deterministic in the live flow; this variant supports the synthetic
    // model evaluation contract and is not sent to inference for real insufficient-data results.
    #[allow(dead_code)]
    InsufficientData {
        eligible_runs: usize,
        required_runs: usize,
        reason: InsufficientDataReason,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct ModelComparedInput {
    pub(super) previous_runs: [ModelRunEvidence; effortline_core::investigation::RUNS_PER_PERIOD],
    pub(super) recent_runs: [ModelRunEvidence; effortline_core::investigation::RUNS_PER_PERIOD],
    pub(super) pace: PaceResult,
    pub(super) heart_rate: HeartRateResult,
    pub(super) device_history: DeviceHistory,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum InsufficientDataReason {
    TooFewRuns,
    AmbiguousPeriodBoundary,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DeviceHistory {
    Consistent,
    Mixed,
    Missing,
    MixedOrMissing,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct PaceResult {
    pub(super) previous_median_seconds_per_km: f64,
    pub(super) recent_median_seconds_per_km: f64,
    pub(super) change_percent: f64,
}

fn response(value: RunningInvestigation) -> InvestigationResponse {
    match value {
        RunningInvestigation::Compared {
            previous_runs,
            recent_runs,
            pace,
            heart_rate,
            device_history,
        } => InvestigationResponse::Compared {
            version: VERSION,
            previous_runs: previous_runs.into_iter().map(Into::into).collect(),
            recent_runs: recent_runs.into_iter().map(Into::into).collect(),
            pace: PaceResult {
                previous_median_seconds_per_km: pace.previous_median_seconds_per_km,
                recent_median_seconds_per_km: pace.recent_median_seconds_per_km,
                change_percent: pace.change_percent,
            },
            heart_rate: heart_rate.into(),
            device_history: match device_history {
                CoreDeviceHistory::Consistent => DeviceHistory::Consistent,
                CoreDeviceHistory::Mixed => DeviceHistory::Mixed,
                CoreDeviceHistory::Missing => DeviceHistory::Missing,
                CoreDeviceHistory::MixedOrMissing => DeviceHistory::MixedOrMissing,
            },
            explanation: None,
            explanation_error: None,
        },
        RunningInvestigation::InsufficientData {
            eligible_runs,
            required_runs,
            reason,
        } => InvestigationResponse::InsufficientData {
            version: VERSION,
            eligible_runs,
            required_runs,
            reason: match reason {
                CoreInsufficientDataReason::TooFewRuns => InsufficientDataReason::TooFewRuns,
                CoreInsufficientDataReason::AmbiguousPeriodBoundary => {
                    InsufficientDataReason::AmbiguousPeriodBoundary
                }
            },
        },
    }
}

fn alias_runs<const N: usize>(
    runs: &[RunningEvidence],
    alias_offset: usize,
) -> Option<[ModelRunEvidence; N]> {
    if runs.len() != N {
        return None;
    }
    let evidence = runs
        .iter()
        .enumerate()
        .map(|(index, run)| {
            Some(ModelRunEvidence {
                source_id: EvidenceAlias::from_index(alias_offset + index)?,
                started_at_unix_ms: run.started_at_unix_ms,
                duration_seconds: run.duration_seconds,
                distance_m: run.distance_m,
                pace_seconds_per_km: run.pace_seconds_per_km,
                sample_count: run.sample_count,
                heart_rate_sample_count: run.heart_rate_sample_count,
                median_heart_rate_bpm: run.median_heart_rate_bpm,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    evidence.try_into().ok()
}

pub(super) fn make_chat_evidence(
    value: RunningInvestigation,
) -> Result<ChatEvidence, TrainingChatError> {
    let response = response(value);
    let model_input = match &response {
        InvestigationResponse::Compared {
            previous_runs,
            recent_runs,
            pace,
            heart_rate,
            device_history,
            ..
        } => {
            let previous_model_runs =
                alias_runs::<{ effortline_core::investigation::RUNS_PER_PERIOD }>(previous_runs, 0)
                    .ok_or(TrainingChatError::UnsafeModelResponse)?;
            let recent_model_runs =
                alias_runs::<{ effortline_core::investigation::RUNS_PER_PERIOD }>(
                    recent_runs,
                    effortline_core::investigation::RUNS_PER_PERIOD,
                )
                .ok_or(TrainingChatError::UnsafeModelResponse)?;
            ModelInput::Compared(Box::new(ModelComparedInput {
                previous_runs: previous_model_runs,
                recent_runs: recent_model_runs,
                pace: pace.clone(),
                heart_rate: heart_rate.clone(),
                device_history: *device_history,
            }))
        }
        InvestigationResponse::InsufficientData {
            eligible_runs,
            required_runs,
            reason,
            ..
        } => ModelInput::InsufficientData {
            eligible_runs: *eligible_runs,
            required_runs: *required_runs,
            reason: match reason {
                InsufficientDataReason::TooFewRuns => InsufficientDataReason::TooFewRuns,
                InsufficientDataReason::AmbiguousPeriodBoundary => {
                    InsufficientDataReason::AmbiguousPeriodBoundary
                }
            },
        },
        InvestigationResponse::Error { code, .. } => {
            return Err(TrainingChatError::Library(*code));
        }
    };
    let source_ids = match &response {
        InvestigationResponse::Compared {
            previous_runs,
            recent_runs,
            ..
        } => previous_runs
            .iter()
            .chain(recent_runs.iter())
            .map(|run| run.source_id.clone())
            .collect(),
        InvestigationResponse::InsufficientData { .. } => Vec::new(),
        InvestigationResponse::Error { .. } => Vec::new(),
    };
    Ok(ChatEvidence {
        response,
        model_input,
        source_ids,
    })
}

/// A free-text model reply as the user sees it: with the evidence panel and every compared
/// activity cited when the tool ran (D11). An empty reply is shown as an error.
pub(super) fn free_text_chat_response(
    text: &str,
    evidence: Option<&ChatEvidence>,
) -> TrainingChatResponse {
    let text = text.trim();
    if text.is_empty() {
        return TrainingChatResponse::Error {
            version: VERSION,
            code: TrainingChatError::UnsafeModelResponse,
        };
    }
    TrainingChatResponse::Turn {
        version: VERSION,
        reply: TrainingChatReply {
            text: text.to_owned(),
            kind: if evidence.is_some() {
                TrainingChatReplyKind::Evidence
            } else {
                TrainingChatReplyKind::General
            },
            origin: TrainingChatReplyOrigin::Model,
            citations: evidence
                .map(|evidence| evidence.source_ids.clone())
                .unwrap_or_default(),
        },
        evidence: evidence.map(|evidence| Box::new(evidence.response.clone())),
    }
}

/// Why the local model did not return a chat decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChatModelFailure {
    /// Another model operation holds the runtime.
    Busy,
    /// The installed model artifact no longer passes verification.
    Unverified,
    /// Inference or typed output parsing failed.
    Failed,
}

/// The chat's system prompt and its one tool (D7, D11). Keep both short and free of conflicting
/// rules; see the prompt-writing guide.
pub(super) const CHAT_SYSTEM_PROMPT: &str = include_str!("../prompts/chat-native-system.md");
pub(super) const COMPARE_RUNNING_TOOL: &str = "compare_recent_running";
pub(super) const COMPARE_RUNNING_DESCRIPTION: &str =
    include_str!("../prompts/chat-native-compare-running.md");
/// A turn may call tools at most this many times before the model must reply.
pub(super) const MAX_TOOL_CALLS: usize = 3;

/// The tools in the OpenAI-style shape that llama.cpp renders into the model's chat format.
pub(super) fn chat_tools_json() -> String {
    serde_json::json!([{
        "type": "function",
        "function": {
            "name": COMPARE_RUNNING_TOOL,
            "description": COMPARE_RUNNING_DESCRIPTION,
            "parameters": {"type": "object", "properties": {}, "additionalProperties": false},
        },
    }])
    .to_string()
}

/// What the model gets back from a tool call, and the evidence Rust shows when it succeeded.
pub(super) struct ChatToolOutcome {
    pub(super) evidence: Option<ChatEvidence>,
    pub(super) ok: bool,
    pub(super) text: String,
}

/// Run a tool the model asked for. Rust owns the data and the calculation.
pub(super) fn run_chat_tool(
    name: &str,
    compare_running: &mut dyn FnMut() -> Result<RunningInvestigation, TrainingChatError>,
) -> ChatToolOutcome {
    if name != COMPARE_RUNNING_TOOL {
        return ChatToolOutcome {
            evidence: None,
            ok: false,
            text: format!("There is no tool named {name}."),
        };
    }
    let evidence = compare_running()
        .ok()
        .and_then(|investigation| make_chat_evidence(investigation).ok());
    match evidence
        .as_ref()
        .and_then(|found| serde_json::to_string(&found.model_input).ok())
    {
        Some(text) => ChatToolOutcome {
            evidence,
            ok: true,
            text,
        },
        None => ChatToolOutcome {
            evidence: None,
            ok: false,
            text: "The saved history could not be read.".into(),
        },
    }
}

/// Run one chat turn. The model sees the conversation and the tools in its own chat format, may
/// call a tool up to `MAX_TOOL_CALLS` times, and then replies in free text. Rust runs the tools,
/// shows their evidence, and attaches the citations (D11).
pub(super) fn run_training_chat_turn(
    session: &mut TrainingChatSession,
    message: String,
    model: &mut dyn FnMut(&[NativeChatMessage]) -> Result<NativeAssistantOutput, ChatModelFailure>,
    compare_running: &mut dyn FnMut() -> Result<RunningInvestigation, TrainingChatError>,
) -> TrainingChatResponse {
    let error = |code| TrainingChatResponse::Error {
        version: VERSION,
        code,
    };
    let mut messages = session.native_messages(&message);
    let mut evidence = None;
    let mut tool_calls = 0;
    loop {
        let output = match model(&messages) {
            Ok(output) => output,
            Err(ChatModelFailure::Busy) => return error(TrainingChatError::Busy),
            Err(ChatModelFailure::Unverified | ChatModelFailure::Failed) => {
                return error(TrainingChatError::ModelUnavailable)
            }
        };
        let content = output.content.unwrap_or_default();
        if output.tool_calls.is_empty() || tool_calls >= MAX_TOOL_CALLS {
            let response = free_text_chat_response(&content, evidence.as_ref());
            if let TrainingChatResponse::Turn { reply, .. } = &response {
                session.commit_turn(message, reply.text.clone());
            }
            return response;
        }
        let calls: Vec<NativeToolCall> = output
            .tool_calls
            .into_iter()
            .enumerate()
            .map(|(index, call)| NativeToolCall {
                id: if call.id.is_empty() {
                    format!("call_{tool_calls}_{index}")
                } else {
                    call.id
                },
                ..call
            })
            .collect();
        messages.push(NativeChatMessage::Assistant {
            content,
            tool_calls: calls.clone(),
        });
        for call in calls {
            tool_calls += 1;
            let outcome = run_chat_tool(&call.function.name, compare_running);
            if outcome.evidence.is_some() {
                evidence = outcome.evidence;
            }
            messages.push(NativeChatMessage::Tool {
                tool_call_id: call.id,
                content: if outcome.ok {
                    outcome.text
                } else {
                    format!("Error: {}", outcome.text)
                },
            });
        }
    }
}

#[tauri::command]
pub(super) async fn training_chat(
    app: tauri::AppHandle,
    request: TrainingChatRequest,
    progress: Channel<InvestigationProgress>,
) -> TrainingChatResponse {
    if request.version != VERSION
        || request.message.trim().is_empty()
        || request.message.chars().count() > MAX_CHAT_MESSAGE_CHARS
    {
        return TrainingChatResponse::Error {
            version: VERSION,
            code: TrainingChatError::InvalidRequest,
        };
    }
    let (operation, started) = app
        .state::<Diagnostics>()
        .begin(Event::InvestigationStarted);
    let worker_app = app.clone();
    let message = request.message.trim().to_owned();
    match tauri::async_runtime::spawn_blocking(move || {
        let app = worker_app;
        let chat_state = app.state::<TrainingChatState>();
        let Ok(mut session) = chat_state.0.try_lock() else {
            return TrainingChatResponse::Error {
                version: VERSION,
                code: TrainingChatError::Busy,
            };
        };
        let directory = match app.path().app_local_data_dir() {
            Ok(path) => path,
            Err(_) => {
                return TrainingChatResponse::Error {
                    version: VERSION,
                    code: TrainingChatError::ModelUnavailable,
                }
            }
        };
        let model_path = directory
            .join("models")
            .join(crate::local_model::MODEL_FILE_NAME);
        if !model_path.exists() {
            return TrainingChatResponse::Error {
                version: VERSION,
                code: TrainingChatError::ModelNotInstalled,
            };
        }
        let model_state = app.state::<crate::local_model::LocalModelState>();
        let mut on_stage = |stage| {
            let stage = match stage {
                crate::local_model::LocalModelStage::Loading => InvestigationStage::LoadingModel,
                crate::local_model::LocalModelStage::Generating
                | crate::local_model::LocalModelStage::ParsingOutput
                | crate::local_model::LocalModelStage::OutputMalformedJson => {
                    InvestigationStage::GeneratingExplanation
                }
            };
            report_stage(&app, operation, started, &progress, stage);
        };
        let tools_json = chat_tools_json();
        // Loaded on the first model call and reused for this turn's tool rounds.
        let mut chat_model: Option<crate::local_model::ChatModel> = None;
        let mut model_turn = |messages: &[NativeChatMessage]| {
            let Ok(_model_guard) = model_state.operation.try_lock() else {
                return Err(ChatModelFailure::Busy);
            };
            if !model_state.is_verified(&model_path) {
                return Err(ChatModelFailure::Unverified);
            }
            if chat_model.is_none() {
                chat_model = Some(
                    crate::local_model::ChatModel::load(&model_path, &mut on_stage)
                        .map_err(|_| ChatModelFailure::Failed)?,
                );
            }
            let Some(model) = chat_model.as_ref() else {
                return Err(ChatModelFailure::Failed);
            };
            model
                .respond(messages, &tools_json, &mut on_stage)
                .map_err(|_| ChatModelFailure::Failed)
        };
        let mut compare_running = || {
            let library_state = app.state::<LibraryState>();
            let Ok(mut library_session) = library_state.0.try_lock() else {
                return Err(TrainingChatError::Busy);
            };
            let library_directory = directory.join("library");
            if library_session.is_none() {
                report_stage(
                    &app,
                    operation,
                    started,
                    &progress,
                    InvestigationStage::OpeningLibrary,
                );
                if library_exists(&library_directory).map_err(TrainingChatError::Library)? {
                    let provider = KeychainSecret {
                        directory: &library_directory,
                        service: "com.danmurphy.effortline.library.v1",
                        account: "primary",
                    };
                    let library = ActivityLibrary::open(&library_directory, &provider)
                        .map_err(|error| TrainingChatError::Library(error.into()))?;
                    *library_session = Some(library);
                }
            }
            report_stage(
                &app,
                operation,
                started,
                &progress,
                InvestigationStage::AnalyzingActivities,
            );
            match library_session.as_ref() {
                Some(library) => analyze_recent_running(library)
                    .map_err(|error| TrainingChatError::Library(error.into())),
                None => Ok(RunningInvestigation::InsufficientData {
                    eligible_runs: 0,
                    required_runs: 6,
                    reason: CoreInsufficientDataReason::TooFewRuns,
                }),
            }
        };
        run_training_chat_turn(&mut session, message, &mut model_turn, &mut compare_running)
    })
    .await
    {
        Ok(response) => response,
        Err(_) => TrainingChatResponse::Error {
            version: VERSION,
            code: TrainingChatError::ModelUnavailable,
        },
    }
}

#[tauri::command]
pub(super) fn reset_training_chat(state: tauri::State<'_, TrainingChatState>) -> bool {
    state.reset()
}

#[tauri::command]
pub(super) async fn investigate_recent_running(
    app: tauri::AppHandle,
    request: InvestigationRequest,
    progress: Channel<InvestigationProgress>,
) -> InvestigationResponse {
    if request.version != VERSION {
        return InvestigationResponse::Error {
            version: VERSION,
            code: SaveError::UnsupportedRequest,
        };
    }
    let (diagnostic_operation, started) = app
        .state::<Diagnostics>()
        .begin(Event::InvestigationStarted);
    let worker_app = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let app = worker_app;
        let state = app.state::<LibraryState>();
        let Ok(mut session) = state.0.try_lock() else {
            return InvestigationResponse::Error {
                version: VERSION,
                code: SaveError::LibraryBusy,
            };
        };
        let directory = match app.path().app_local_data_dir() {
            Ok(path) => path.join("library"),
            Err(_) => {
                return InvestigationResponse::Error {
                    version: VERSION,
                    code: SaveError::LibraryLocationUnavailable,
                }
            }
        };
        if session.is_none() {
            report_stage(
                &app,
                diagnostic_operation,
                started,
                &progress,
                InvestigationStage::OpeningLibrary,
            );
            match library_exists(&directory) {
                Ok(false) => {
                    return response(RunningInvestigation::InsufficientData {
                        eligible_runs: 0,
                        required_runs: 6,
                        reason: CoreInsufficientDataReason::TooFewRuns,
                    })
                }
                Ok(true) => {}
                Err(code) => {
                    return InvestigationResponse::Error {
                        version: VERSION,
                        code,
                    }
                }
            }
            let provider = KeychainSecret {
                directory: &directory,
                service: "com.danmurphy.effortline.library.v1",
                account: "primary",
            };
            match ActivityLibrary::open(&directory, &provider) {
                Ok(library) => *session = Some(library),
                Err(error) => {
                    return InvestigationResponse::Error {
                        version: VERSION,
                        code: error.into(),
                    }
                }
            }
        }
        let Some(library) = session.as_ref() else {
            return InvestigationResponse::Error {
                version: VERSION,
                code: SaveError::SaveFailed,
            };
        };
        report_stage(
            &app,
            diagnostic_operation,
            started,
            &progress,
            InvestigationStage::AnalyzingActivities,
        );
        match analyze_recent_running(library) {
            Ok(result) => {
                let mut answer = response(result);
                #[cfg(target_os = "macos")]
                let (generated, model_error) = if let InvestigationResponse::Compared {
                    previous_runs,
                    recent_runs,
                    pace,
                    heart_rate,
                    device_history,
                    ..
                } = &answer
                {
                    let ids: Vec<_> = previous_runs
                        .iter()
                        .chain(recent_runs.iter())
                        .map(|run| run.source_id.clone())
                        .collect();
                    let heart_rate_available =
                        matches!(heart_rate, HeartRateResult::Available { .. });
                    if let (Some(previous_model_runs), Some(recent_model_runs)) = (
                        alias_runs::<{ effortline_core::investigation::RUNS_PER_PERIOD }>(
                            previous_runs,
                            0,
                        ),
                        alias_runs::<{ effortline_core::investigation::RUNS_PER_PERIOD }>(
                            recent_runs,
                            effortline_core::investigation::RUNS_PER_PERIOD,
                        ),
                    ) {
                        let aliases: Vec<_> = previous_model_runs
                            .iter()
                            .chain(&recent_model_runs)
                            .map(|run| run.source_id)
                            .collect();
                        let bounded = ModelInput::Compared(Box::new(ModelComparedInput {
                            previous_runs: previous_model_runs,
                            recent_runs: recent_model_runs,
                            pace: pace.clone(),
                            heart_rate: heart_rate.clone(),
                            device_history: *device_history,
                        }));
                        if let Ok(path) = app.path().app_local_data_dir().map(|path| {
                        path.join("models")
                            .join(crate::local_model::MODEL_FILE_NAME)
                    }) {
                        if path.exists() {
                            report_stage(
                                &app,
                                diagnostic_operation,
                                started,
                                &progress,
                                InvestigationStage::VerifyingModel,
                            );
                        }
                        let operation = app
                            .state::<crate::local_model::LocalModelState>()
                            .operation
                            .clone();
                        let result = if let Ok(_guard) = operation.try_lock() {
                            if !path.exists() {
                                (None, None)
                            } else if crate::local_model::verify_installed_model(&path) {
                                let mut report_model_stage = |stage| {
                                    let stage = match stage {
                                        crate::local_model::LocalModelStage::Loading => {
                                            InvestigationStage::LoadingModel
                                        }
                                        crate::local_model::LocalModelStage::Generating => {
                                            InvestigationStage::GeneratingExplanation
                                        }
                                        crate::local_model::LocalModelStage::ParsingOutput => {
                                            InvestigationStage::GeneratingExplanation
                                        }
                                        crate::local_model::LocalModelStage::OutputMalformedJson => {
                                            InvestigationStage::GeneratingExplanation
                                        }
                                    };
                                    report_stage(
                                        &app,
                                        diagnostic_operation,
                                        started,
                                        &progress,
                                        stage,
                                    );
                                };
                                match crate::local_model::LlamaCppRuntime.explain(
                                    &path,
                                    &bounded,
                                    &mut report_model_stage,
                                ) {
                                    Ok(output) => match crate::local_model::validate_explanation(
                                        &output,
                                        &aliases,
                                        heart_rate_available,
                                    ) {
                                        Ok(valid) => {
                                            let citations = valid
                                                .citations
                                                .iter()
                                                .map(|alias| ids.get(alias.index()).cloned())
                                                .collect::<Option<Vec<_>>>();
                                            if let Some(citations) = citations {
                                                (Some(GeneratedExplanation {
                                                    text: valid.text,
                                                    citations,
                                                }), None)
                                            } else {
                                                (
                                                    None,
                                                    Some(crate::local_model::LocalModelError::InferenceFailed),
                                                )
                                            }
                                        }
                                        Err(error) => (None, Some(error)),
                                    },
                                    Err(error) => (None, Some(error)),
                                }
                            } else {
                                (
                                    None,
                                    Some(crate::local_model::LocalModelError::VerificationFailed),
                                )
                            }
                        } else {
                            (
                                None,
                                Some(crate::local_model::LocalModelError::InstallInProgress),
                            )
                        };
                        result
                    } else {
                        (
                            None,
                            Some(crate::local_model::LocalModelError::LocationUnavailable),
                        )
                    }
                    } else {
                        (
                            None,
                            Some(crate::local_model::LocalModelError::InferenceFailed),
                        )
                    }
                } else {
                    (None, None)
                };
                if let InvestigationResponse::Compared {
                    explanation,
                    explanation_error,
                    ..
                } = &mut answer
                {
                    #[cfg(target_os = "macos")]
                    {
                        *explanation = generated;
                        *explanation_error = model_error;
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        *explanation = None;
                        *explanation_error = None;
                    }
                }
                answer
            }
            Err(error) => InvestigationResponse::Error {
                version: VERSION,
                code: error.into(),
            },
        }
    })
    .await
    .unwrap_or(InvestigationResponse::Error {
        version: VERSION,
        code: SaveError::SaveFailed,
    });
    let outcome = match &result {
        InvestigationResponse::Compared { .. } => InvestigationOutcome::Compared,
        InvestigationResponse::InsufficientData { .. } => InvestigationOutcome::InsufficientData,
        InvestigationResponse::Error { .. } => InvestigationOutcome::Error,
    };
    app.state::<Diagnostics>().record(
        diagnostic_operation,
        Event::InvestigationFinished {
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            outcome,
        },
    );
    result
}

fn library_exists(directory: &Path) -> Result<bool, SaveError> {
    match (
        directory.join("library.sqlite3").try_exists(),
        directory.join("objects").try_exists(),
    ) {
        (Ok(false), Ok(false)) => Ok(false),
        (Ok(true), Ok(true)) => Ok(true),
        (Ok(_), Ok(_)) => Err(SaveError::LibraryIncomplete),
        _ => Err(SaveError::LibraryIo),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_model::{NativeFunctionCall, NativeToolCallKind};

    #[test]
    fn typed_model_input_uses_aliases_instead_of_source_hashes() {
        let source_id = "private-source-hash";
        let run = RunningEvidence {
            source_id: source_id.into(),
            started_at_unix_ms: 1_700_000_000_000,
            duration_seconds: 300,
            distance_m: 1_000.0,
            pace_seconds_per_km: 300.0,
            sample_count: 20,
            heart_rate_sample_count: 20,
            median_heart_rate_bpm: Some(140.0),
        };
        let runs: [RunningEvidence; effortline_core::investigation::RUNS_PER_PERIOD] =
            std::array::from_fn(|_| run.clone());
        let previous_runs = alias_runs(&runs, 0).unwrap();
        let recent_runs =
            alias_runs(&runs, effortline_core::investigation::RUNS_PER_PERIOD).unwrap();
        let input = ModelInput::Compared(Box::new(ModelComparedInput {
            previous_runs,
            recent_runs,
            pace: PaceResult {
                previous_median_seconds_per_km: 300.0,
                recent_median_seconds_per_km: 280.0,
                change_percent: -6.6,
            },
            heart_rate: HeartRateResult::Available {
                previous_median_bpm: 140.0,
                recent_median_bpm: 138.0,
            },
            device_history: DeviceHistory::Consistent,
        }));
        let serialized = serde_json::to_string(&input).unwrap();

        assert_eq!(run.source_id, source_id);
        assert!(serialized.contains("E1"));
        assert!(!serialized.contains(source_id));
    }

    #[test]
    fn insufficient_data_response_is_versioned_and_typed() {
        let value = serde_json::to_value(response(RunningInvestigation::InsufficientData {
            eligible_runs: 2,
            required_runs: 6,
            reason: CoreInsufficientDataReason::TooFewRuns,
        }))
        .unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(value["status"], "insufficient_data");
        assert_eq!(value["eligible_runs"], 2);
        assert_eq!(value["required_runs"], 6);
        assert_eq!(value["reason"], "too_few_runs");
    }

    #[test]
    fn failed_turn_is_not_added_to_chat_history_until_a_reply_is_ready() {
        let mut session = TrainingChatSession::default();
        let pending = session.messages_for_pending_turn("Can you compare my recent runs?");

        assert_eq!(pending.len(), 1);
        assert!(session.messages.is_empty());

        session.commit_turn(
            "Can you compare my recent runs?".into(),
            "The recent pace was faster.".into(),
        );
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, ModelChatRole::User);
        assert_eq!(session.messages[1].role, ModelChatRole::Assistant);

        let follow_up = session.messages_for_pending_turn("What might explain that?");
        assert_eq!(follow_up.len(), 3);
        assert_eq!(follow_up[0].role, ModelChatRole::User);
        assert_eq!(follow_up[1].role, ModelChatRole::Assistant);
        assert_eq!(follow_up[2].role, ModelChatRole::User);
    }

    struct TestSecret;
    impl effortline_core::library::LibrarySecretProvider for TestSecret {
        fn load_secret(
            &self,
        ) -> Result<
            effortline_core::library::LibrarySecret,
            effortline_core::library::SecretUnavailable,
        > {
            Ok(effortline_core::library::LibrarySecret::from_bytes([9; 32]))
        }
    }

    /// Save synthetic runs one day apart and return their source IDs, oldest first.
    fn synthetic_library(directory: &Path, runs: u32) -> (ActivityLibrary, Vec<String>) {
        use crate::library_save::synthetic_support::{synthetic_running_activity, FIT_TIME};
        let mut library = ActivityLibrary::open(directory, &TestSecret).unwrap();
        let source_ids = (1..=runs)
            .map(|day| {
                let bytes = synthetic_running_activity(20, FIT_TIME + day * 86_400, 300, 100_000);
                library
                    .import_fit_bytes(&bytes)
                    .unwrap()
                    .identity
                    .sha256
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect()
            })
            .collect();
        (library, source_ids)
    }

    fn cited_source_ids(response: &InvestigationResponse) -> Vec<&str> {
        let InvestigationResponse::Compared {
            previous_runs,
            recent_runs,
            ..
        } = response
        else {
            panic!("expected a measured comparison");
        };
        previous_runs
            .iter()
            .chain(recent_runs)
            .map(|run| run.source_id.as_str())
            .collect()
    }

    fn text_reply(text: &str) -> NativeAssistantOutput {
        NativeAssistantOutput {
            content: Some(text.into()),
            tool_calls: Vec::new(),
        }
    }

    fn tool_call(name: &str) -> NativeAssistantOutput {
        NativeAssistantOutput {
            content: None,
            tool_calls: vec![NativeToolCall {
                id: String::new(),
                kind: NativeToolCallKind::Function,
                function: NativeFunctionCall {
                    name: name.into(),
                    arguments: "{}".into(),
                },
            }],
        }
    }

    /// Run one turn with scripted model outputs and return what the model saw on each call.
    fn scripted_turn(
        session: &mut TrainingChatSession,
        library: &ActivityLibrary,
        message: &str,
        outputs: Vec<Result<NativeAssistantOutput, ChatModelFailure>>,
    ) -> (TrainingChatResponse, Vec<Vec<NativeChatMessage>>) {
        let mut outputs = std::collections::VecDeque::from(outputs);
        let mut seen = Vec::new();
        let response = run_training_chat_turn(
            session,
            message.into(),
            &mut |messages| {
                seen.push(messages.to_vec());
                outputs.pop_front().unwrap_or(Err(ChatModelFailure::Failed))
            },
            &mut || {
                analyze_recent_running(library)
                    .map_err(|error| TrainingChatError::Library(error.into()))
            },
        );
        (response, seen)
    }

    #[test]
    fn tool_turn_shows_the_evidence_and_cites_every_compared_run() {
        let directory = tempfile::tempdir().unwrap();
        let (library, source_ids) = synthetic_library(directory.path(), 6);
        let mut session = TrainingChatSession::default();

        let (response, seen) = scripted_turn(
            &mut session,
            &library,
            "Have my recent runs got quicker?",
            vec![
                Ok(tool_call(COMPARE_RUNNING_TOOL)),
                Ok(text_reply("Your pace held steady.")),
            ],
        );

        let TrainingChatResponse::Turn {
            reply,
            evidence: Some(evidence),
            ..
        } = response
        else {
            panic!("a tool turn should show measured evidence");
        };
        assert_eq!(reply.origin, TrainingChatReplyOrigin::Model);
        assert_eq!(reply.kind, TrainingChatReplyKind::Evidence);
        assert_eq!(reply.text, "Your pace held steady.");
        assert_eq!(reply.citations, source_ids);
        assert_eq!(cited_source_ids(&evidence), source_ids);
        assert_eq!(seen.len(), 2);
        assert!(matches!(seen[0][0], NativeChatMessage::System { .. }));
        let Some(NativeChatMessage::Tool { content, .. }) = seen[1].last() else {
            panic!("the model should see the tool result");
        };
        assert!(content.contains("\"status\""));
        assert!(
            !source_ids.iter().any(|id| content.contains(id.as_str())),
            "the model sees aliases, not source hashes"
        );

        let (_, seen) = scripted_turn(
            &mut session,
            &library,
            "And why?",
            vec![Ok(text_reply("Rest."))],
        );
        assert_eq!(
            seen[0].len(),
            4,
            "system, earlier user, earlier reply, new user"
        );
    }

    #[test]
    fn reply_without_a_tool_has_no_evidence_or_citations() {
        let directory = tempfile::tempdir().unwrap();
        let (library, _) = synthetic_library(directory.path(), 6);
        let mut session = TrainingChatSession::default();

        let (response, seen) = scripted_turn(
            &mut session,
            &library,
            "How should I fuel a long ride?",
            vec![Ok(text_reply("Take 30 to 60 g of carbohydrate per hour."))],
        );

        let TrainingChatResponse::Turn {
            reply, evidence, ..
        } = response
        else {
            panic!("a general reply should be shown");
        };
        assert_eq!(reply.kind, TrainingChatReplyKind::General);
        assert!(reply.citations.is_empty());
        assert!(evidence.is_none());
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn unknown_tools_and_extra_tool_calls_go_back_to_the_model() {
        let directory = tempfile::tempdir().unwrap();
        let (library, _) = synthetic_library(directory.path(), 6);
        let mut session = TrainingChatSession::default();

        let (response, seen) = scripted_turn(
            &mut session,
            &library,
            "Book me a flight.",
            vec![
                Ok(tool_call("book_flight")),
                Ok(text_reply("I only help with health.")),
            ],
        );
        let Some(NativeChatMessage::Tool { content, .. }) = seen[1].last() else {
            panic!("the model should see the tool error");
        };
        assert_eq!(content, "Error: There is no tool named book_flight.");
        assert!(matches!(
            response,
            TrainingChatResponse::Turn { evidence: None, .. }
        ));

        let mut looping = tool_call(COMPARE_RUNNING_TOOL);
        looping.content = Some("Here is what I found.".into());
        let (response, seen) = scripted_turn(
            &mut session,
            &library,
            "Compare my runs.",
            vec![
                Ok(tool_call(COMPARE_RUNNING_TOOL)),
                Ok(tool_call(COMPARE_RUNNING_TOOL)),
                Ok(tool_call(COMPARE_RUNNING_TOOL)),
                Ok(looping),
            ],
        );
        assert_eq!(seen.len(), MAX_TOOL_CALLS + 1);
        let TrainingChatResponse::Turn { reply, .. } = response else {
            panic!("after the tool limit the model's text is the reply");
        };
        assert_eq!(reply.text, "Here is what I found.");
    }

    #[test]
    fn model_failures_and_empty_replies_are_errors_kept_out_of_history() {
        let directory = tempfile::tempdir().unwrap();
        let (library, _) = synthetic_library(directory.path(), 6);
        let mut session = TrainingChatSession::default();
        let code = |response: TrainingChatResponse| match response {
            TrainingChatResponse::Error { code, .. } => code,
            TrainingChatResponse::Turn { .. } => panic!("expected an error"),
        };

        let (busy, _) = scripted_turn(
            &mut session,
            &library,
            "Hi",
            vec![Err(ChatModelFailure::Busy)],
        );
        assert_eq!(code(busy), TrainingChatError::Busy);
        let (failed, _) = scripted_turn(
            &mut session,
            &library,
            "Hi",
            vec![Err(ChatModelFailure::Failed)],
        );
        assert_eq!(code(failed), TrainingChatError::ModelUnavailable);
        let (empty, _) = scripted_turn(&mut session, &library, "Hi", vec![Ok(text_reply("  "))]);
        assert_eq!(code(empty), TrainingChatError::UnsafeModelResponse);
        assert!(session.messages.is_empty());
    }
}
