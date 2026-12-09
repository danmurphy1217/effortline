use crate::chat_tools::ToolCallOutcome;
use crate::diagnostics::{Diagnostics, Event};
use crate::library_save::{LibraryState, SaveError};
use crate::library_secret::KeychainSecret;
#[cfg(target_os = "macos")]
use crate::local_model::LocalModelRuntime;
use crate::local_model::{
    EvidenceAlias, GeneratedExplanation, ModelChatMessage, ModelChatRole, ModelRunEvidence,
    NativeAssistantOutput, NativeChatMessage, NativeToolCall, ToolUse,
};
use effortline_core::conversation::{Conversation, ConversationTurn, TurnReply};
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

pub(super) const VERSION: u8 = 1;

const MAX_CHAT_MESSAGE_CHARS: usize = 800;
/// The newest turns the app shows when it opens.
const SHOWN_TURNS: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum InvestigationStage {
    OpeningLibrary,
    AnalyzingActivities,
    VerifyingModel,
    LoadingModel,
    /// The local model reasons before it replies.
    Thinking,
    GeneratingExplanation,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(super) struct InvestigationProgress {
    version: u8,
    stage: InvestigationStage,
    elapsed_ms: f64,
}

/// A training chat update: a stage, or the reply so far while the model writes it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum TrainingChatProgress {
    Stage(InvestigationProgress),
    Reply { version: u8, text: String },
}

impl From<InvestigationProgress> for TrainingChatProgress {
    fn from(progress: InvestigationProgress) -> Self {
        Self::Stage(progress)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum InvestigationOutcome {
    Compared,
    InsufficientData,
    Error,
}

fn report_stage<T: From<InvestigationProgress> + tauri::ipc::IpcResponse>(
    app: &tauri::AppHandle,
    operation: u64,
    started: Instant,
    progress: &Channel<T>,
    stage: InvestigationStage,
) {
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let update = InvestigationProgress {
        version: VERSION,
        stage,
        elapsed_ms,
    };
    let _ = progress.send(update.into());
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
    /// The model chose to say nothing, as for "thanks".
    Quiet { version: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub(super) enum TrainingChatError {
    InvalidRequest,
    Busy,
    ModelNotInstalled,
    ModelUnavailable,
    UnsafeModelResponse,
    /// The athlete chose the remote model, but its key cannot be read (D13).
    RemoteKeyMissing,
    /// The provider did not accept the athlete's key.
    RemoteKeyRejected,
    /// The provider says the key reached its usage limit.
    RemoteLimit,
    /// The saved chat could not be read, so a new turn would not be kept with it.
    HistoryUnavailable,
    /// The provider could not be reached or did not answer.
    RemoteUnavailable,
}

#[derive(Default)]
pub(crate) struct TrainingChatState(std::sync::Mutex<TrainingChatSession>);

impl TrainingChatState {
    /// Hold the chat while `delete` runs, so no turn or compaction saves meanwhile, then forget it;
    /// the next turn reads the chat from the library again. `None` when the chat cannot be held.
    pub(super) fn forget_after<T>(&self, delete: impl FnOnce() -> T) -> Option<T> {
        let mut session = self.0.lock().ok()?;
        let result = delete();
        *session = TrainingChatSession::default();
        Some(result)
    }

    /// Hold the chat while `work` runs (preserving `TrainingChatState -> LibraryState` lock
    /// order), and drop the cached chat session before releasing the lock if `should_invalidate`
    /// returns `true`. Used by Clear memory so no concurrent chat turn can observe stale pre-clear
    /// turns in RAM.
    pub(crate) fn run_and_invalidate_if<T>(
        &self,
        work: impl FnOnce() -> T,
        should_invalidate: impl FnOnce(&T) -> bool,
    ) -> Option<T> {
        let mut session = self.0.lock().ok()?;
        let result = work();
        if should_invalidate(&result) {
            *session = TrainingChatSession::default();
        }
        Some(result)
    }

    /// Hold the chat while `work` runs, so no turn or memory update uses the model meanwhile.
    /// `None` when the chat cannot be held.
    pub(crate) fn hold<T>(&self, work: impl FnOnce() -> T) -> Option<T> {
        let _session = self.0.lock().ok()?;
        Some(work())
    }
}

/// The one long-running chat. The library keeps every turn verbatim (L2); this caches the
/// currently eligible turns for model context and tracks unsaved turns.
#[derive(Default)]
pub(super) struct TrainingChatSession {
    /// Model-safe eligible turns only (cleared/forgotten turns excluded).
    conversation: Conversation,
    /// Whether the saved chat has been read from the library.
    loaded: bool,
    /// Total rows persisted in `conversation_turns` (including cleared/suppressed rows so new
    /// appends always use the exact next `turn_index`).
    total_saved_turns: usize,
    /// Turns appended in this session that have not yet been written to SQLite.
    pending_turns: Vec<ConversationTurn>,
}

impl TrainingChatSession {
    /// The model's view of the next turn: the system prompt, the saved history, and the new
    /// message. Today's date goes with the new message, after the history and close to the
    /// question, because it changes and a small model reads it more reliably there.
    pub(super) fn native_messages(
        &self,
        user_text: &str,
        context: &TurnContext<'_>,
    ) -> Vec<NativeChatMessage> {
        let messages = self.messages_for_pending_turn(user_text);
        let newest = messages.len().saturating_sub(1);
        std::iter::once(NativeChatMessage::System {
            content: system_prompt(context.memory),
        })
        .chain(
            messages
                .into_iter()
                .enumerate()
                .map(|(index, message)| match message.role {
                    ModelChatRole::User if index == newest => NativeChatMessage::User {
                        content: dated_message(context.today, context.out_of_date, &message.text),
                    },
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
        let mut messages = crate::chat_memory::history(&self.conversation);
        messages.push(ModelChatMessage {
            role: ModelChatRole::User,
            text: user_text.to_owned(),
        });
        messages
    }

    /// The last reply the athlete saw, or `None` before the first one.
    pub(super) fn last_reply(&self) -> Option<&str> {
        self.conversation
            .turns
            .iter()
            .rev()
            .find_map(|turn| match &turn.reply {
                TurnReply::Text { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
                _ => None,
            })
    }

    pub(super) fn commit_turn(&mut self, day: &str, user_text: String, reply: TurnReply) {
        let turn = ConversationTurn {
            day: day.to_owned(),
            user: user_text,
            reply,
        };
        self.conversation.turns.push(turn.clone());
        self.pending_turns.push(turn);
    }

    /// A chat built from an explicit dated conversation and optional summary, for tests and
    /// evaluations.
    #[cfg(test)]
    pub(super) fn from_conversation(conversation: Conversation) -> Self {
        let total_saved_turns = conversation.turns.len();
        Self {
            conversation,
            loaded: true,
            total_saved_turns,
            pending_turns: Vec::new(),
        }
    }

    /// A chat that already holds `history`, as (message, reply) pairs, for tests and evaluations.
    /// An empty reply is a quiet turn.
    #[cfg(test)]
    pub(super) fn with_history(history: &[(&str, &str)]) -> Self {
        let mut session = Self::default();
        for (user, reply) in history {
            let reply = if reply.trim().is_empty() {
                TurnReply::Quiet
            } else {
                TurnReply::Text {
                    text: (*reply).to_owned(),
                    citations: Vec::new(),
                }
            };
            session.commit_turn("2026-01-01", (*user).to_owned(), reply);
        }
        session
    }

    /// Read the saved eligible chat once. Without a library there is nothing saved yet.
    fn load(&mut self, app: &tauri::AppHandle) -> Result<(), ()> {
        if self.loaded {
            return Ok(());
        }
        let loaded = crate::chat_memory::with_library(app, false, |library| {
            let total = library.conversation()?.turns.len();
            let eligible = library.eligible_conversation_for_model()?;
            Ok((total, eligible))
        })?;
        let (total_saved_turns, conversation) = loaded.unwrap_or_default();
        self.total_saved_turns = total_saved_turns;
        self.conversation = conversation;
        self.pending_turns.clear();
        self.loaded = true;
        Ok(())
    }

    /// Save new turns (which also incrementally updates `memlayers` L1 FTS5 in the same
    /// transaction). A failed save is tried again after the next turn.
    fn save(&mut self, app: &tauri::AppHandle) {
        if self.pending_turns.is_empty() {
            return;
        }
        let first = self.total_saved_turns;
        let turns = &self.pending_turns;
        let saved = crate::chat_memory::with_library(app, true, |library| {
            library.append_conversation_turns(first, turns)
        });
        if saved.is_ok() {
            self.total_saved_turns += self.pending_turns.len();
            self.pending_turns.clear();
        }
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

/// A free-text model reply as the user sees it, citing the activities its tools used (D11).
/// An empty reply is shown as an error.
pub(super) fn free_text_chat_response(text: &str, citations: Vec<String>) -> TrainingChatResponse {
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
            kind: if citations.is_empty() {
                TrainingChatReplyKind::General
            } else {
                TrainingChatReplyKind::Evidence
            },
            origin: TrainingChatReplyOrigin::Model,
            citations,
        },
        evidence: None,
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
    /// The conversation and tool results do not fit the model's context.
    ContextFull,
    /// The remote model failed (D13).
    Remote(RemoteFailure),
}

/// Why a remote model turn failed, in the athlete's terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteFailure {
    KeyRejected,
    Limit,
    Unavailable,
}

/// What the model sees in place of a tool result cleared to make room.
const CLEARED_TOOL_RESULT: &str =
    "This result was cleared to save space. Call the tool again if you need it.";

/// Clear the oldest tool result that is not cleared yet. False when none is left.
fn clear_oldest_tool_result(messages: &mut [NativeChatMessage]) -> bool {
    messages
        .iter_mut()
        .find_map(|message| match message {
            NativeChatMessage::Tool { content, .. } if content != CLEARED_TOOL_RESULT => {
                Some(content)
            }
            _ => None,
        })
        .map(|content| *content = CLEARED_TOOL_RESULT.into())
        .is_some()
}

/// The chat's system prompt (D7, D11). Keep it short and free of conflicting rules; see the
/// prompt-writing guide. The tools and their descriptions live in `chat_tools`.
pub(super) const CHAT_SYSTEM_PROMPT: &str = include_str!("../prompts/chat-native-system.md");
/// A turn may call tools at most this many times before the model must reply.
/// A guard against loops, not a budget: the context limit and the repeat check bound real work.
pub(super) const MAX_TOOL_CALLS: usize = 8;

/// True when the model wrote nothing and read nothing: the turn stays quiet. No text after a read
/// is a failure. Whether a message needs an answer at all is the reply gate's decision, made
/// before the turn.
pub(super) fn is_quiet(content: &str, read: bool) -> bool {
    content.trim().is_empty() && !read
}

/// The newest message as the model sees it: an app note with today's date and weekday, which Rust
/// works out so the model does not, placed after the history where a small model reads it
/// reliably. It also names each connected source whose last sync failed, so the model does not
/// read missing activities as rest. The note is marked as the app's, so the model does not answer it.
pub(super) fn dated_message(today: &str, out_of_date: &[OutOfDateSource], message: &str) -> String {
    let mut note = match crate::chat_tools::weekday(today) {
        Some(weekday) => format!("today is {weekday}, {today}."),
        None => format!("today is {today}."),
    };
    for source in out_of_date {
        note.push_str(&format!(
            " {} last synced on {}, so newer activities may be missing.",
            source.name, source.last_synced
        ));
    }
    format!("[App note: {note}]\n\n{message}")
}

/// What the app tells the model with a turn, apart from the chat itself.
pub(super) struct TurnContext<'a> {
    /// Today on the athlete's calendar, as YYYY-MM-DD.
    pub(super) today: &'a str,
    pub(super) out_of_date: &'a [OutOfDateSource],
    /// The athlete's memory (D17); empty when there is none.
    pub(super) memory: &'a str,
}

const MEMORY_LABEL: &str = include_str!("../prompts/chat-memory-label.md");
const MEMORY_GUIDANCE: &str = include_str!("../prompts/chat-memory-experiment-guidance.md");

/// The system prompt, optional athlete L0 memory when it holds more than headings (D17), and
/// memlayers guidance (newest-date precedence, STALE cache handling, and bounded search).
pub(super) fn system_prompt(memory: &str) -> String {
    let prompt = CHAT_SYSTEM_PROMPT.trim_end();
    let guidance = MEMORY_GUIDANCE.trim_end();
    let memory = memory.trim();
    let has_items = memory
        .lines()
        .any(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'));
    if has_items {
        format!(
            "{prompt}\n\n{}\n\n{memory}\n\n{guidance}",
            MEMORY_LABEL.trim_end()
        )
    } else {
        format!("{prompt}\n\n{guidance}")
    }
}

/// A connected source whose last sync failed, so its newer activities may be missing.
pub(super) struct OutOfDateSource {
    /// The source as the athlete knows it, such as "Garmin Connect".
    pub(super) name: &'static str,
    /// The day it last synced fully, as YYYY-MM-DD.
    pub(super) last_synced: String,
}

/// Runs the chat's tools for one turn. The app and the evaluation each supply the library.
pub(super) trait ChatToolbox {
    fn call(&mut self, name: &str, arguments: &str) -> ToolCallOutcome;
}

impl ChatToolbox for crate::chat_tools::LibraryTools<'_> {
    fn call(&mut self, name: &str, arguments: &str) -> ToolCallOutcome {
        crate::chat_tools::LibraryTools::call(self, name, arguments)
    }
}

/// One model turn: the conversation so far, and whether the model may call a tool.
pub(super) type ChatModelTurn<'a> = dyn FnMut(&[NativeChatMessage], ToolUse) -> Result<NativeAssistantOutput, ChatModelFailure>
    + 'a;

/// The reply gate, asked of the same model apart from any reply: what kind of message it is.
pub(super) type ChatDecide<'a> = dyn FnMut(&crate::decision::Decision) -> Result<crate::decision::MessageKind, ChatModelFailure>
    + 'a;

/// Run one chat turn. First the model classifies the message; one that only acknowledges the last
/// reply gets no answer. Otherwise the model sees the conversation and the tools in its own chat
/// format, may call tools up to `MAX_TOOL_CALLS` times, and then replies in free text; after the
/// last allowed call or a repeated identical tool call, the model must reply. Rust runs the tools
/// and attaches the citations (D11).
pub(super) fn run_training_chat_turn(
    session: &mut TrainingChatSession,
    message: String,
    context: &TurnContext<'_>,
    model: &mut ChatModelTurn<'_>,
    decide: &mut ChatDecide<'_>,
    tools: &mut dyn ChatToolbox,
) -> TrainingChatResponse {
    let error = |code| TrainingChatResponse::Error {
        version: VERSION,
        code,
    };
    // A message that only acknowledges the last reply, such as "thanks", gets no answer. The model
    // classifies it apart from writing a reply, which it does far more reliably. When the
    // decision fails, the turn answers.
    let gate = crate::decision::reply_gate(session.last_reply(), &message);
    if decide(&gate).is_ok_and(|kind| !kind.needs_answer()) {
        session.commit_turn(context.today, message, TurnReply::Quiet);
        return TrainingChatResponse::Quiet { version: VERSION };
    }
    let mut messages = session.native_messages(&message, context);
    // A reply cites what its measures used, or the listed activities when it only listed.
    let mut measured_citations = Vec::new();
    let mut listed_citations = Vec::new();
    let mut tool_calls = 0;
    let mut calls_made = std::collections::HashSet::new();
    let mut force_reply_only = false;
    loop {
        let tool_use = if force_reply_only || tool_calls >= MAX_TOOL_CALLS {
            ToolUse::ReplyOnly
        } else {
            ToolUse::Allowed
        };
        let output = match model(&messages, tool_use) {
            Ok(output) => output,
            Err(ChatModelFailure::Busy) => return error(TrainingChatError::Busy),
            Err(ChatModelFailure::Remote(failure)) => {
                return error(match failure {
                    RemoteFailure::KeyRejected => TrainingChatError::RemoteKeyRejected,
                    RemoteFailure::Limit => TrainingChatError::RemoteLimit,
                    RemoteFailure::Unavailable => TrainingChatError::RemoteUnavailable,
                })
            }
            // Clear old tool results, oldest first, until the conversation fits.
            Err(ChatModelFailure::ContextFull) if clear_oldest_tool_result(&mut messages) => {
                continue
            }
            Err(
                ChatModelFailure::Unverified
                | ChatModelFailure::Failed
                | ChatModelFailure::ContextFull,
            ) => return error(TrainingChatError::ModelUnavailable),
        };
        // The model wrote a tool call where it had to reply; its text is not an answer.
        if tool_use == ToolUse::ReplyOnly && !output.tool_calls.is_empty() {
            return error(TrainingChatError::ModelUnavailable);
        }
        let cut_short = output.cut_short;
        let mut content = output.content.unwrap_or_default();
        if output.tool_calls.is_empty() {
            // Nothing to say: the turn stays quiet.
            if is_quiet(&content, tool_calls > 0) {
                session.commit_turn(context.today, message, TurnReply::Quiet);
                return TrainingChatResponse::Quiet { version: VERSION };
            }
            // A reply that ran out of room says so, rather than ending mid-sentence.
            if cut_short && !content.trim().is_empty() {
                content = format!(
                    "{}\n\n(This reply was cut short. Ask me to continue.)",
                    content.trim_end()
                );
            }
            let mut citations = if measured_citations.is_empty() {
                listed_citations
            } else {
                measured_citations
            };
            let mut seen = std::collections::HashSet::new();
            citations.retain(|id: &String| seen.insert(id.clone()));
            let response = free_text_chat_response(&content, citations);
            if let TrainingChatResponse::Turn { reply, .. } = &response {
                session.commit_turn(
                    context.today,
                    message,
                    TurnReply::Text {
                        text: reply.text.clone(),
                        citations: reply.citations.clone(),
                    },
                );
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
            // The same call again would only repeat a result the model already has.
            let key = (
                call.function.name.clone(),
                call.function.arguments.trim().to_owned(),
            );
            if !calls_made.insert(key) {
                force_reply_only = true;
                messages.push(NativeChatMessage::Tool {
                    tool_call_id: call.id,
                    content: format!(
                        "Error: {} was already called with these arguments; its result is above. Reply directly now without calling more tools.",
                        call.function.name
                    ),
                });
                continue;
            }
            let outcome = tools.call(&call.function.name, &call.function.arguments);
            if outcome.measured {
                measured_citations.extend(outcome.citations);
            } else {
                listed_citations.extend(outcome.citations);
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

/// The chat's tools in the app: opens the encrypted library on first use, reads activities or
/// searches eligible earlier chat history, and enforces the per-turn history search budget.
struct AppToolbox<'a> {
    app: &'a tauri::AppHandle,
    directory: &'a Path,
    operation: u64,
    started: Instant,
    progress: &'a Channel<TrainingChatProgress>,
    history_search_calls: usize,
}

impl ChatToolbox for AppToolbox<'_> {
    fn call(&mut self, name: &str, arguments: &str) -> ToolCallOutcome {
        let report =
            |stage| report_stage(self.app, self.operation, self.started, self.progress, stage);
        let library_state = self.app.state::<LibraryState>();
        // A sync or import holds the library only while it saves one file, so this waits.
        let Ok(mut library_session) = library_state.0.lock() else {
            return ToolCallOutcome::error("The saved history could not be opened.");
        };
        let library_directory = self.directory.join("library");
        if library_session.is_none() {
            report(InvestigationStage::OpeningLibrary);
            match library_exists(&library_directory) {
                Ok(true) => {
                    let provider = KeychainSecret::library(&library_directory);
                    match ActivityLibrary::open(&library_directory, &provider) {
                        Ok(library) => *library_session = Some(library),
                        Err(_) => {
                            return ToolCallOutcome::error("The saved history could not be opened.")
                        }
                    }
                }
                Ok(false) => {
                    if name == crate::chat_tools::SEARCH_CHAT_HISTORY {
                        return ToolCallOutcome {
                            ok: true,
                            text: r#"{"hits":[],"note":"No saved chat history yet."}"#.to_owned(),
                            citations: Vec::new(),
                            measured: false,
                        };
                    }
                    return ToolCallOutcome::error("No activities are saved yet.");
                }
                Err(_) => return ToolCallOutcome::error("The saved history could not be opened."),
            }
        }
        report(InvestigationStage::AnalyzingActivities);
        let Some(library) = library_session.as_ref() else {
            return ToolCallOutcome::error("No activities are saved yet.");
        };
        let mut tools = crate::chat_tools::LibraryTools::with_history_search_calls(
            library,
            crate::chat_tools::Calendar::Local,
            self.history_search_calls,
        );
        let outcome = tools.call(name, arguments);
        self.history_search_calls = tools.history_search_calls();
        outcome
    }
}

#[tauri::command]
pub(super) async fn training_chat(
    app: tauri::AppHandle,
    request: TrainingChatRequest,
    progress: Channel<TrainingChatProgress>,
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
        let Ok(mut session) = chat_state.0.lock() else {
            return TrainingChatResponse::Error {
                version: VERSION,
                code: TrainingChatError::Busy,
            };
        };
        if session.load(&app).is_err() {
            return TrainingChatResponse::Error {
                version: VERSION,
                code: TrainingChatError::HistoryUnavailable,
            };
        }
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
        // The athlete's own remote model, when they chose it (D13); otherwise the local model.
        let remote = match crate::remote_settings::active_remote_model(&app) {
            Some(Ok(model)) => Some(model),
            Some(Err(_)) => {
                return TrainingChatResponse::Error {
                    version: VERSION,
                    code: TrainingChatError::RemoteKeyMissing,
                }
            }
            None => None,
        };
        // How the local model answers: fast, or thinking first.
        let thinking = crate::remote_settings::local_mode(&app).thinking();
        if remote.is_none() && !model_path.exists() {
            return TrainingChatResponse::Error {
                version: VERSION,
                code: TrainingChatError::ModelNotInstalled,
            };
        }
        let model_state = app.state::<crate::local_model::LocalModelState>();
        let on_stage = |stage| {
            let stage = match stage {
                crate::local_model::LocalModelStage::Loading => InvestigationStage::LoadingModel,
                crate::local_model::LocalModelStage::Generating
                    if thinking == crate::local_model::Thinking::On =>
                {
                    InvestigationStage::Thinking
                }
                crate::local_model::LocalModelStage::Generating
                | crate::local_model::LocalModelStage::ParsingOutput
                | crate::local_model::LocalModelStage::OutputMalformedJson => {
                    InvestigationStage::GeneratingExplanation
                }
            };
            report_stage(&app, operation, started, &progress, stage);
        };
        let tools_json = crate::chat_tools::tools_json();
        let remote_failure = |failure| {
            ChatModelFailure::Remote(match failure {
                crate::remote_model::RemoteModelError::Status(401 | 403, _) => {
                    RemoteFailure::KeyRejected
                }
                crate::remote_model::RemoteModelError::Status(429, _) => RemoteFailure::Limit,
                _ => RemoteFailure::Unavailable,
            })
        };
        let mut remote_turn = |messages: &[NativeChatMessage], tool_use| {
            report_stage(
                &app,
                operation,
                started,
                &progress,
                InvestigationStage::GeneratingExplanation,
            );
            let Some(model) = remote.as_ref() else {
                return Err(ChatModelFailure::Failed);
            };
            model
                .respond(messages, &tools_json, tool_use)
                .map_err(remote_failure)
        };
        let mut remote_decide = |decision: &crate::decision::Decision| {
            let Some(model) = remote.as_ref() else {
                return Err(ChatModelFailure::Failed);
            };
            model
                .decide::<crate::decision::MessageKindAnswer>(decision)
                .map(|answer| answer.kind)
                .map_err(remote_failure)
        };
        let mut local_decide = |decision: &crate::decision::Decision| {
            let Ok(_model_guard) = model_state.operation.try_lock() else {
                return Err(ChatModelFailure::Busy);
            };
            if !model_state.is_verified(&model_path) {
                return Err(ChatModelFailure::Unverified);
            }
            let chat_model = model_state
                .chat_model(&model_path, &mut |stage| on_stage(stage))
                .map_err(|_| ChatModelFailure::Failed)?;
            let Some(model) = chat_model.as_ref() else {
                return Err(ChatModelFailure::Failed);
            };
            model
                .decide::<crate::decision::MessageKindAnswer>(decision)
                .map(|answer| answer.kind)
                .map_err(|_| ChatModelFailure::Failed)
        };
        let mut local_turn = |messages: &[NativeChatMessage], tool_use| {
            let Ok(_model_guard) = model_state.operation.try_lock() else {
                return Err(ChatModelFailure::Busy);
            };
            if !model_state.is_verified(&model_path) {
                return Err(ChatModelFailure::Unverified);
            }
            let chat_model = model_state
                .chat_model(&model_path, &mut |stage| on_stage(stage))
                .map_err(|_| ChatModelFailure::Failed)?;
            let Some(model) = chat_model.as_ref() else {
                return Err(ChatModelFailure::Failed);
            };
            let mut on_reply = |text: &str| {
                let _ = progress.send(TrainingChatProgress::Reply {
                    version: VERSION,
                    text: text.to_owned(),
                });
            };
            // Each model call starts a new draft; a call can end in a tool call instead.
            on_reply("");
            model
                .respond(
                    messages,
                    &tools_json,
                    tool_use,
                    thinking,
                    &mut |stage| on_stage(stage),
                    &mut on_reply,
                )
                .map_err(|error| match error {
                    crate::local_model::NativeChatError::ContextFull => {
                        ChatModelFailure::ContextFull
                    }
                    crate::local_model::NativeChatError::Model(_) => ChatModelFailure::Failed,
                })
        };
        let today = crate::chat_tools::Calendar::Local.date(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as i64)
                .unwrap_or_default(),
        );
        let out_of_date: Vec<OutOfDateSource> = crate::service_sync::out_of_date(&app)
            .into_iter()
            .map(|(service, last_success_at)| OutOfDateSource {
                name: service.name(),
                last_synced: crate::chat_tools::Calendar::Local.date(last_success_at),
            })
            .collect();
        // A failed read leaves memory out of this turn; the chat still answers.
        let automatic_updates = remote.is_some();
        let memory_snapshot = crate::chat_memory::with_library(&app, false, |library| {
            let prompt_text = library.render_production_l0_prompt(automatic_updates)?;
            let read_through = library.athlete_memory()?.read_through;
            Ok((prompt_text, read_through))
        })
        .ok()
        .flatten();
        let context = TurnContext {
            today: &today,
            out_of_date: &out_of_date,
            memory: memory_snapshot
                .as_ref()
                .map_or("", |(prompt_text, _)| prompt_text.as_str()),
        };
        let mut tools = AppToolbox {
            app: &app,
            directory: &directory,
            operation,
            started,
            progress: &progress,
            history_search_calls: 0,
        };
        let (model_turn, decide): (&mut ChatModelTurn<'_>, &mut ChatDecide<'_>) =
            if remote.is_some() {
                (&mut remote_turn, &mut remote_decide)
            } else {
                (&mut local_turn, &mut local_decide)
            };
        let response = run_training_chat_turn(
            &mut session,
            message,
            &context,
            model_turn,
            decide,
            &mut tools,
        );
        session.save(&app);
        crate::memory_update::after_reply(
            &app,
            session.total_saved_turns,
            memory_snapshot.map(|(_, read_through)| read_through),
        );
        response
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

/// One saved turn as the app shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct ShownTurn {
    user: String,
    /// The reply, or `None` when nothing needed saying.
    reply: Option<ShownReply>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct ShownReply {
    text: String,
    citation_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum TrainingChatHistory {
    Ok { version: u8, turns: Vec<ShownTurn> },
    Error { version: u8 },
}

fn shown_turns(conversation: &Conversation) -> Vec<ShownTurn> {
    let start = conversation.turns.len().saturating_sub(SHOWN_TURNS);
    conversation.turns[start..]
        .iter()
        .map(|turn| ShownTurn {
            user: turn.user.clone(),
            reply: match &turn.reply {
                TurnReply::Quiet => None,
                TurnReply::Text { text, citations } => Some(ShownReply {
                    text: text.clone(),
                    citation_count: citations.len(),
                }),
            },
        })
        .collect()
}

/// The saved chat's newest visible turns, for the app to show when it opens.
/// Visible chat stays intact after Clear memory even while model context (`session.conversation`)
/// holds only post-clear eligible turns (D17).
#[tauri::command]
pub(super) async fn load_training_chat(app: tauri::AppHandle) -> TrainingChatHistory {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<TrainingChatState>();
        let Ok(mut session) = state.0.lock() else {
            return TrainingChatHistory::Error { version: VERSION };
        };
        if session.load(&app).is_err() {
            return TrainingChatHistory::Error { version: VERSION };
        }
        let Ok(saved_visible) =
            crate::chat_memory::with_library(&app, false, |library| library.conversation())
        else {
            return TrainingChatHistory::Error { version: VERSION };
        };
        let mut visible = saved_visible.unwrap_or_default();
        visible.turns.extend(session.pending_turns.iter().cloned());
        TrainingChatHistory::Ok {
            version: VERSION,
            turns: shown_turns(&visible),
        }
    })
    .await
    .unwrap_or(TrainingChatHistory::Error { version: VERSION })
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
            let provider = KeychainSecret::library(&directory);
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

pub(super) fn library_exists(directory: &Path) -> Result<bool, SaveError> {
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

    #[test]
    fn memory_follows_the_system_prompt_only_when_it_holds_an_item() {
        let prompt = CHAT_SYSTEM_PROMPT.trim_end();
        let guidance = MEMORY_GUIDANCE.trim_end();
        let memory = "## Goals\n- Boston Marathon on 2027-04-19 (confirmed 2026-12-10)";
        assert_eq!(
            system_prompt(memory),
            format!(
                "{prompt}\n\n{}\n\n{memory}\n\n{guidance}",
                MEMORY_LABEL.trim_end()
            )
        );
        assert_eq!(system_prompt(""), format!("{prompt}\n\n{guidance}"));
        assert_eq!(
            system_prompt(effortline_core::athlete_memory::MEMORY_OUTLINE),
            format!("{prompt}\n\n{guidance}"),
            "headings alone tell the model nothing"
        );
    }

    #[test]
    fn the_app_note_names_each_out_of_date_source() {
        let garmin = OutOfDateSource {
            name: "Garmin Connect",
            last_synced: "2026-11-27".into(),
        };
        assert_eq!(
            dated_message("2026-11-30", &[garmin], "How was my week?"),
            "[App note: today is Monday, 2026-11-30. Garmin Connect last synced on 2026-11-27, \
             so newer activities may be missing.]\n\nHow was my week?"
        );
        assert_eq!(
            dated_message("2026-11-30", &[], "How was my week?"),
            "[App note: today is Monday, 2026-11-30.]\n\nHow was my week?"
        );
    }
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
    fn chat_progress_tells_a_stage_from_the_reply_so_far() {
        let stage = serde_json::to_value(TrainingChatProgress::from(InvestigationProgress {
            version: VERSION,
            stage: InvestigationStage::LoadingModel,
            elapsed_ms: 12.0,
        }))
        .unwrap();
        assert_eq!(
            stage,
            serde_json::json!({"kind": "stage", "version": 1, "stage": "loading_model", "elapsed_ms": 12.0})
        );
        let reply = serde_json::to_value(TrainingChatProgress::Reply {
            version: VERSION,
            text: "You ran".to_owned(),
        })
        .unwrap();
        assert_eq!(
            reply,
            serde_json::json!({"kind": "reply", "version": 1, "text": "You ran"})
        );
    }

    #[test]
    fn failed_turn_is_not_added_to_chat_history_until_a_reply_is_ready() {
        let mut session = TrainingChatSession::default();
        let pending = session.messages_for_pending_turn("Can you compare my recent runs?");

        assert_eq!(pending.len(), 1);
        assert!(session.conversation.turns.is_empty());

        session.commit_turn(
            "2026-11-16",
            "Can you compare my recent runs?".into(),
            TurnReply::Text {
                text: "The recent pace was faster.".into(),
                citations: vec!["a1".into()],
            },
        );
        assert_eq!(session.conversation.turns.len(), 1);
        assert_eq!(
            shown_turns(&session.conversation),
            vec![ShownTurn {
                user: "Can you compare my recent runs?".into(),
                reply: Some(ShownReply {
                    text: "The recent pace was faster.".into(),
                    citation_count: 1,
                }),
            }]
        );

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
    #[test]
    fn a_read_sorted_by_distance_lists_what_limit_asks_and_pages_in_order() {
        use crate::library_save::synthetic_support::{synthetic_running_activity, FIT_TIME};
        let directory = tempfile::tempdir().unwrap();
        let mut library = ActivityLibrary::open(directory.path(), &TestSecret).unwrap();
        // 5 km in 25 min, 21 km in 105 min, then 10 km in 60 min, a day apart.
        for (day, seconds, centimeters) in [
            (1, 1_500, 500_000),
            (2, 6_300, 2_100_000),
            (3, 3_600, 1_000_000),
        ] {
            library
                .import_fit_bytes(&synthetic_running_activity(
                    20,
                    FIT_TIME + day * 86_400,
                    seconds,
                    centimeters,
                ))
                .unwrap();
        }
        let mut tools =
            crate::chat_tools::LibraryTools::new(&library, crate::chat_tools::Calendar::Utc);
        let mut read = |page: usize, limit: usize| {
            tools.call(
                crate::chat_tools::READ_TRAINING_DATA,
                &format!(
                    r#"{{"request":{{"kind":"activities","days":3650,"end_date":"2026-03-01","sport":"running","page":{page},"compare_with_previous":false,"order":"longest","limit":{limit}}}}}"#
                ),
            )
        };
        let longest = read(1, 1);
        assert!(longest.ok, "{}", longest.text);
        let result: serde_json::Value = serde_json::from_str(&longest.text).unwrap();
        let rows = result["activities"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{result}");
        assert_eq!(rows[0]["km"], 21.0);
        assert_eq!(
            rows[0]["pace"], "5:00 per km (8:03 per mile)",
            "its own pace, not a median"
        );
        assert_eq!(result["count"], 3, "totals still cover every match");
        assert!(!read(1, 21).ok, "limit is at most 20");
        // Pages continue in the same order: the next page holds the next longest.
        let next: serde_json::Value = serde_json::from_str(&read(2, 1).text).unwrap();
        assert_eq!(next["activities"][0]["km"], 10.0);
        assert!(next["note"]
            .as_str()
            .unwrap()
            .contains("Page 2 of 3, longest distance first."));
        let totals_only: serde_json::Value = serde_json::from_str(&read(1, 0).text).unwrap();
        assert!(totals_only.get("activities").is_none() && totals_only["count"] == 3);
    }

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

    fn text_reply(text: &str) -> NativeAssistantOutput {
        NativeAssistantOutput {
            content: Some(text.into()),
            ..NativeAssistantOutput::default()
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
            ..NativeAssistantOutput::default()
        }
    }

    /// `count` identical read_training_data calls, then `last`.
    fn repeated_find_calls(
        count: usize,
        last: Result<NativeAssistantOutput, ChatModelFailure>,
    ) -> Vec<Result<NativeAssistantOutput, ChatModelFailure>> {
        std::iter::repeat_with(|| Ok(tool_call(crate::chat_tools::READ_TRAINING_DATA)))
            .take(count)
            .chain(std::iter::once(last))
            .collect()
    }

    /// `count` distinct read_training_data calls, then `last`.
    fn distinct_find_calls(
        count: usize,
        last: Result<NativeAssistantOutput, ChatModelFailure>,
    ) -> Vec<Result<NativeAssistantOutput, ChatModelFailure>> {
        (1..=count)
            .map(|days| {
                Ok(tool_call_with(
                    crate::chat_tools::READ_TRAINING_DATA,
                    &format!(
                        r#"{{"request":{{"kind":"activities","days":{days},"end_date":"2026-03-01","sport":"running","page":1,"compare_with_previous":false,"order":"recent","limit":1}}}}"#
                    ),
                ))
            })
            .chain(std::iter::once(last))
            .collect()
    }

    /// Run one turn with scripted model outputs and return what the model saw on each call.
    fn scripted_turn(
        session: &mut TrainingChatSession,
        library: &ActivityLibrary,
        message: &str,
        outputs: Vec<Result<NativeAssistantOutput, ChatModelFailure>>,
    ) -> (
        TrainingChatResponse,
        Vec<Vec<NativeChatMessage>>,
        Vec<ToolUse>,
    ) {
        let (response, seen, tool_uses, _) = gated_turn(
            session,
            library,
            message,
            Ok(crate::decision::MessageKind::Question),
            outputs,
        );
        (response, seen, tool_uses)
    }

    /// A scripted turn with the reply gate's answer, which also returns what the gate saw.
    fn gated_turn(
        session: &mut TrainingChatSession,
        library: &ActivityLibrary,
        message: &str,
        gate: Result<crate::decision::MessageKind, ChatModelFailure>,
        outputs: Vec<Result<NativeAssistantOutput, ChatModelFailure>>,
    ) -> (
        TrainingChatResponse,
        Vec<Vec<NativeChatMessage>>,
        Vec<ToolUse>,
        Vec<String>,
    ) {
        let mut gate = Some(gate);
        let mut gate_inputs = Vec::new();
        let mut outputs = std::collections::VecDeque::from(outputs);
        let mut seen = Vec::new();
        let mut tool_uses = Vec::new();
        let mut tools =
            crate::chat_tools::LibraryTools::new(library, crate::chat_tools::Calendar::Utc);
        let response = run_training_chat_turn(
            session,
            message.into(),
            &TurnContext {
                today: "2026-03-01",
                out_of_date: &[],
                memory: "",
            },
            &mut |messages, tool_use| {
                seen.push(messages.to_vec());
                tool_uses.push(tool_use);
                outputs.pop_front().unwrap_or(Err(ChatModelFailure::Failed))
            },
            &mut |decision| {
                gate_inputs.push(decision.input.clone());
                gate.take().unwrap_or(Err(ChatModelFailure::Failed))
            },
            &mut tools,
        );
        (response, seen, tool_uses, gate_inputs)
    }

    fn tool_call_with(name: &str, arguments: &str) -> NativeAssistantOutput {
        let mut output = tool_call(name);
        output.tool_calls[0].function.arguments = arguments.into();
        output
    }

    #[test]
    fn replies_cite_what_the_read_used_and_the_model_sees_no_ids() {
        let directory = tempfile::tempdir().unwrap();
        let (library, source_ids) = synthetic_library(directory.path(), 6);
        let mut session = TrainingChatSession::default();
        let read = |request: &str| {
            Ok(tool_call_with(
                crate::chat_tools::READ_TRAINING_DATA,
                &format!(r#"{{"request":{request}}}"#),
            ))
        };

        let (response, seen, _) = scripted_turn(
            &mut session,
            &library,
            "How was my last run?",
            vec![
                read(
                    r#"{"kind":"activity_detail","date":null,"sport":"running","start_time":null}"#,
                ),
                Ok(text_reply("It was a steady 1 km.")),
            ],
        );
        let TrainingChatResponse::Turn {
            reply, evidence, ..
        } = response
        else {
            panic!("a tool turn should show a reply");
        };
        assert_eq!(reply.origin, TrainingChatReplyOrigin::Model);
        assert_eq!(reply.kind, TrainingChatReplyKind::Evidence);
        assert!(evidence.is_none());
        let newest = source_ids.last().unwrap().clone();
        assert_eq!(
            reply.citations,
            [newest],
            "only the activity the answer read"
        );
        let NativeChatMessage::System { content: system } = &seen[0][0] else {
            panic!("the first message is the system prompt");
        };
        assert!(
            !system.contains("Today is"),
            "the date changes, so it is not in the prompt"
        );
        let Some(NativeChatMessage::User { content: message }) = seen[0].last() else {
            panic!("the newest message is the user's");
        };
        assert_eq!(
            message,
            "[App note: today is Sunday, 2026-03-01.]\n\nHow was my last run?"
        );
        let Some(NativeChatMessage::Tool {
            content: detail, ..
        }) = seen[1].last()
        else {
            panic!("the model should see the activity");
        };
        assert!(
            detail.contains(r#""date":"2023-11-20","start_time":"22:13""#)
                && detail.contains(r#""device":"Garmin, product "#)
                && detail.contains(r#""samples":["#),
            "the latest run in depth, named by its date and time: {detail}"
        );
        assert!(
            !source_ids.iter().any(|id| detail.contains(id.as_str())) && !detail.contains("\"id\""),
            "the model sees no IDs"
        );

        let (response, seen, _) = scripted_turn(
            &mut session,
            &library,
            "What did I do that week?",
            vec![
                read(
                    r#"{"kind":"activities","days":7,"end_date":"2023-11-20","sport":null,"page":1,"compare_with_previous":false,"order":"newest","limit":20}"#,
                ),
                Ok(text_reply("Six short runs.")),
            ],
        );
        let TrainingChatResponse::Turn { reply, .. } = response else {
            panic!("a read turn should show a reply");
        };
        let mut cited = reply.citations.clone();
        cited.sort();
        let mut all = source_ids.clone();
        all.sort();
        assert_eq!(
            cited, all,
            "totals cover every match, so the answer cites them all"
        );
        let Some(NativeChatMessage::Tool { content: week, .. }) = seen[1].last() else {
            panic!("the model should see the week");
        };
        assert!(
            week.contains(r#""count":6"#) && week.contains("Page 1 of 1, newest first."),
            "totals and one page of rows: {week}"
        );
        // The totals' pace says it is a median; the longest run comes from a sorted list.
        let totals: serde_json::Value = serde_json::from_str(week).unwrap();
        let running = &totals["sports"][0];
        assert!(running["median_pace"].is_string() && running.get("pace").is_none());
        assert!(running.get("longest").is_none(), "{running}");

        let (_, seen, _) = scripted_turn(
            &mut session,
            &library,
            "And compared with the days before?",
            vec![
                read(
                    r#"{"kind":"activities","days":4,"end_date":"2023-11-20","sport":"running","page":1,"compare_with_previous":true,"order":"newest","limit":0}"#,
                ),
                Ok(text_reply("Busier.")),
            ],
        );
        let Some(NativeChatMessage::Tool {
            content: compared, ..
        }) = seen[1].last()
        else {
            panic!("the model should see the comparison");
        };
        assert!(
            compared.contains(r#""previous":{"from":"2023-11-13","to":"2023-11-16","count":2}"#)
                && compared.contains(r#""change_from_previous":{"count":2"#),
            "the range just before, with each total's change: {compared}"
        );

        let (_, seen, _) = scripted_turn(
            &mut session,
            &library,
            "Did I run this month?",
            vec![
                read(
                    r#"{"kind":"activities","days":29,"end_date":"2026-03-01","sport":"running","page":1,"compare_with_previous":false,"order":"newest","limit":0}"#,
                ),
                Ok(text_reply("Not since November 2023.")),
            ],
        );
        let Some(NativeChatMessage::Tool { content: empty, .. }) = seen[1].last() else {
            panic!("the model should see the empty range");
        };
        assert!(
            empty.contains(r#""count":0"#)
                && empty.contains(r#""before_range":[{"sport":"running","date":"2023-11-20""#),
            "an empty range points to the newest runs before it: {empty}"
        );

        let (_, seen, _) = scripted_turn(
            &mut session,
            &library,
            "And why?",
            vec![Ok(text_reply("Rest."))],
        );
        assert_eq!(
            seen[0].len(),
            10,
            "system, four earlier turns, and the new message"
        );
    }

    #[test]
    fn reply_without_a_tool_has_no_evidence_or_citations() {
        let directory = tempfile::tempdir().unwrap();
        let (library, _) = synthetic_library(directory.path(), 6);
        let mut session = TrainingChatSession::default();

        let (response, seen, _) = scripted_turn(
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

        let (response, _, _) = scripted_turn(
            &mut session,
            &library,
            "Plan my week.",
            vec![Ok(NativeAssistantOutput {
                cut_short: true,
                ..text_reply("Monday: 8 km easy. Tuesday: **Mental")
            })],
        );
        let TrainingChatResponse::Turn { reply, .. } = response else {
            panic!("a cut-off reply is still shown");
        };
        assert!(
            reply
                .text
                .ends_with("(This reply was cut short. Ask me to continue.)"),
            "a reply that ran out of room says so: {}",
            reply.text
        );
    }

    #[test]
    fn unknown_tools_and_extra_tool_calls_go_back_to_the_model() {
        let directory = tempfile::tempdir().unwrap();
        let (library, _) = synthetic_library(directory.path(), 6);
        let mut session = TrainingChatSession::default();

        let (response, seen, _) = scripted_turn(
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

        let (response, seen, tool_uses) = scripted_turn(
            &mut session,
            &library,
            "Compare my runs.",
            repeated_find_calls(2, Ok(text_reply("Here is what I found."))),
        );
        assert_eq!(seen.len(), 3, "a duplicate call ends tool use immediately");
        let Some(NativeChatMessage::Tool { content, .. }) = seen[2].last() else {
            panic!("the model should see the repeat check");
        };
        assert_eq!(
            content,
            "Error: read_training_data was already called with these arguments; its result is above. Reply directly now without calling more tools.",
            "a repeated call is not run again"
        );
        assert_eq!(
            tool_uses,
            vec![ToolUse::Allowed, ToolUse::Allowed, ToolUse::ReplyOnly],
            "after a duplicate call the very next pass must be reply-only"
        );
        let TrainingChatResponse::Turn { reply, .. } = response else {
            panic!("after a duplicate call the model's text is the reply");
        };
        assert_eq!(reply.text, "Here is what I found.");

        let (response, seen, tool_uses) = scripted_turn(
            &mut session,
            &library,
            "Compare my walks.",
            repeated_find_calls(2, Ok(tool_call(crate::chat_tools::READ_TRAINING_DATA))),
        );
        assert_eq!(seen.len(), 3);
        assert_eq!(
            tool_uses,
            vec![ToolUse::Allowed, ToolUse::Allowed, ToolUse::ReplyOnly]
        );
        assert!(
            matches!(
                response,
                TrainingChatResponse::Error {
                    code: TrainingChatError::ModelUnavailable,
                    ..
                }
            ),
            "a tool call on the reply-only pass after a duplicate is never shown as the reply"
        );

        let (response, seen, tool_uses) = scripted_turn(
            &mut session,
            &library,
            "Compare my swims.",
            distinct_find_calls(MAX_TOOL_CALLS, Ok(text_reply("Here is what I found."))),
        );
        assert_eq!(seen.len(), MAX_TOOL_CALLS + 1);
        assert_eq!(
            tool_uses.last(),
            Some(&ToolUse::ReplyOnly),
            "after the last allowed call the model must reply"
        );
        assert!(tool_uses[..MAX_TOOL_CALLS]
            .iter()
            .all(|tool_use| *tool_use == ToolUse::Allowed));
        let TrainingChatResponse::Turn { reply, .. } = response else {
            panic!("after the tool limit the model's text is the reply");
        };
        assert_eq!(reply.text, "Here is what I found.");

        let (response, _, _) = scripted_turn(
            &mut session,
            &library,
            "Compare my rides.",
            distinct_find_calls(
                MAX_TOOL_CALLS,
                Ok(tool_call(crate::chat_tools::READ_TRAINING_DATA)),
            ),
        );
        assert!(
            matches!(
                response,
                TrainingChatResponse::Error {
                    code: TrainingChatError::ModelUnavailable,
                    ..
                }
            ),
            "a tool call after the limit is never shown as the reply"
        );

        let (response, seen, _) = scripted_turn(
            &mut session,
            &library,
            "Look at everything.",
            vec![
                Ok(tool_call(crate::chat_tools::READ_TRAINING_DATA)),
                Err(ChatModelFailure::ContextFull),
                Ok(text_reply("Here is a short answer.")),
            ],
        );
        let Some(NativeChatMessage::Tool { content, .. }) = seen[2].last() else {
            panic!("the retry still holds the tool message");
        };
        assert_eq!(content, CLEARED_TOOL_RESULT, "the oldest result makes room");
        assert!(
            matches!(response, TrainingChatResponse::Turn { .. }),
            "a full context does not end the turn while a result can be cleared"
        );
    }

    #[test]
    fn model_failures_are_errors_kept_out_of_history_and_silence_is_quiet() {
        let directory = tempfile::tempdir().unwrap();
        let (library, _) = synthetic_library(directory.path(), 6);
        let mut session = TrainingChatSession::default();
        let code = |response: TrainingChatResponse| match response {
            TrainingChatResponse::Error { code, .. } => code,
            TrainingChatResponse::Turn { .. } | TrainingChatResponse::Quiet { .. } => {
                panic!("expected an error")
            }
        };

        let (busy, _, _) = scripted_turn(
            &mut session,
            &library,
            "Hi",
            vec![Err(ChatModelFailure::Busy)],
        );
        assert_eq!(code(busy), TrainingChatError::Busy);
        let (failed, _, _) = scripted_turn(
            &mut session,
            &library,
            "Hi",
            vec![Err(ChatModelFailure::Failed)],
        );
        assert_eq!(code(failed), TrainingChatError::ModelUnavailable);
        let (full, _, _) = scripted_turn(
            &mut session,
            &library,
            "Hi",
            vec![Err(ChatModelFailure::ContextFull)],
        );
        assert_eq!(
            code(full),
            TrainingChatError::ModelUnavailable,
            "with nothing to clear, a full context is an error"
        );
        assert!(
            session.conversation.turns.is_empty(),
            "errors stay out of history"
        );
        let (after_read, _, _) = scripted_turn(
            &mut session,
            &library,
            "How was my week?",
            vec![
                Ok(tool_call(crate::chat_tools::READ_TRAINING_DATA)),
                Ok(text_reply("  ")),
            ],
        );
        assert_eq!(
            code(after_read),
            TrainingChatError::UnsafeModelResponse,
            "an empty reply after a read is a failure"
        );
        let (said_nothing, _, _) =
            scripted_turn(&mut session, &library, "Hi", vec![Ok(text_reply("  "))]);
        assert_eq!(
            said_nothing,
            TrainingChatResponse::Quiet { version: VERSION },
            "a model that writes nothing and reads nothing stays quiet"
        );
    }

    #[test]
    fn a_message_that_needs_no_answer_gets_none_and_the_model_never_runs() {
        let directory = tempfile::tempdir().unwrap();
        let (library, _) = synthetic_library(directory.path(), 6);
        let mut session =
            TrainingChatSession::with_history(&[("How far did I run?", "You ran 12 km.")]);
        let (thanks, seen, _, gate_inputs) = gated_turn(
            &mut session,
            &library,
            "thanks",
            Ok(crate::decision::MessageKind::Acknowledgment),
            vec![Ok(text_reply("You're welcome!"))],
        );
        assert_eq!(thanks, TrainingChatResponse::Quiet { version: VERSION });
        assert!(seen.is_empty(), "no reply is written");
        assert!(gate_inputs[0].contains("You ran 12 km."));
        assert!(gate_inputs[0].ends_with("thanks"));
        assert_eq!(
            session.conversation.turns.len(),
            2,
            "a quiet turn stays in history, so the next message has its context"
        );
        assert_eq!(session.last_reply(), Some("You ran 12 km."));
        let (unsure, seen, _, _) = gated_turn(
            &mut session,
            &library,
            "u sure?",
            Err(ChatModelFailure::Failed),
            vec![Ok(text_reply("Yes: 12 km over two runs."))],
        );
        assert!(
            matches!(unsure, TrainingChatResponse::Turn { .. }),
            "when the decision fails, the turn answers"
        );
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn run_and_invalidate_if_clears_cached_session_only_on_commit() {
        let state = TrainingChatState(std::sync::Mutex::new(TrainingChatSession::with_history(&[
            ("Before clear", "Pre-clear answer."),
        ])));
        assert_eq!(state.0.lock().unwrap().conversation.turns.len(), 1);

        // Failed / conflict clear leaves cached session intact.
        let outcome = state.run_and_invalidate_if(|| "conflict", |_| false);
        assert_eq!(outcome, Some("conflict"));
        assert_eq!(state.0.lock().unwrap().conversation.turns.len(), 1);

        // Committed clear resets cached session atomically before releasing the lock.
        let outcome = state.run_and_invalidate_if(|| "saved", |value| *value == "saved");
        assert_eq!(outcome, Some("saved"));
        let session = state.0.lock().unwrap();
        assert!(session.conversation.turns.is_empty());
        assert!(!session.loaded);
    }
}
