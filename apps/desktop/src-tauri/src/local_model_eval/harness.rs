//! The boundary between the evaluation and a chat harness. A harness answers one scenario turn
//! against the athlete's library and returns what the user would see. The evaluation owns the
//! library copy, the checks, and the judge, so every harness is scored the same way.
//!
//! - `RustNativeTools`: the app's chat turn. The model sees its tools in its own chat format and
//!   replies in free text (D11).
//! - `PiHarness` (`pi_harness.rs`): the same prompt and tool through pi's agent loop, kept as a
//!   development-only benchmark.
//! - `OpenAiTools`: the app's chat turn with a remote model in place of the local one, as a
//!   development-only ceiling for the local model. It sends only synthetic scenarios.

use super::{sha256_hex, LlamaSession, LocalModelStage};
use crate::chat_tools::{tools_json, Calendar, LibraryTools, ToolCallOutcome};
use crate::investigation::{
    run_training_chat_turn, ChatModelFailure, ChatToolbox, TrainingChatResponse,
    TrainingChatSession, TurnContext, CHAT_SYSTEM_PROMPT,
};
use crate::local_model::{NativeAssistantOutput, NativeChatMessage, ToolUse};
use crate::remote_model::RemoteChatModel;
use effortline_core::library::ActivityLibrary;
use serde::{Deserialize, Serialize};

/// A hash of the prompt texts the model sees in the native and pi harnesses.
pub(super) fn native_prompt_sha256() -> String {
    sha256_hex(&format!("{CHAT_SYSTEM_PROMPT}\n{}", tools_json()))
}

/// The evaluation's "today", as the chat's date line writes it.
pub(super) fn eval_today() -> String {
    let (year, month, day) = super::fixtures::EVAL_TODAY.civil();
    format!("{year:04}-{month:02}-{day:02}")
}

/// What a harness returns for one scenario turn.
pub(super) struct HarnessTurn {
    /// What the user would see.
    pub(super) response: TrainingChatResponse,
    /// Model decisions in order. Diagnostic only.
    pub(super) decisions: Vec<&'static str>,
    /// Each tool call as its name and the arguments the model wrote. Diagnostic only.
    pub(super) tool_calls: Vec<String>,
    /// What each successful tool call returned to the model.
    pub(super) tool_results: Vec<String>,
    pub(super) stages: Vec<LocalModelStage>,
    /// Set when the harness itself failed. The run is ungraded, never a pass or a product
    /// failure.
    pub(super) error: Option<HarnessError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HarnessError {
    /// The model could not produce a reply, such as an inference failure.
    ModelFailed,
    /// The text streamed to the app did not match the final reply, such as tool-call markup.
    StreamMismatch,
}

pub(super) trait ChatHarness: Sync {
    /// A stable name for reports.
    fn name(&self) -> &'static str;

    /// A hash of every prompt text the harness gives the model, for reports.
    fn prompt_sha256(&self) -> String;

    fn turn(
        &self,
        library: &ActivityLibrary,
        history: &[(&'static str, &'static str)],
        message: &str,
        memory: &str,
    ) -> HarnessTurn;
}

/// Runs the app's tools and keeps what they returned, for the evaluation's number check.
struct Recording<T> {
    inner: T,
    results: Vec<String>,
}

impl<T: ChatToolbox> ChatToolbox for Recording<T> {
    fn call(&mut self, name: &str, arguments: &str) -> ToolCallOutcome {
        let outcome = self.inner.call(name, arguments);
        if outcome.ok {
            self.results.push(outcome.text.clone());
        }
        outcome
    }
}

/// The app's chat turn, `run_training_chat_turn`, with the in-process model.
pub(super) struct RustNativeTools<'a> {
    pub(super) session: &'a LlamaSession,
    /// The local mode under test: fast, or thinking first.
    pub(super) thinking: crate::local_model::Thinking,
}

impl ChatHarness for RustNativeTools<'_> {
    fn name(&self) -> &'static str {
        "rust_native_tools"
    }

    fn prompt_sha256(&self) -> String {
        native_prompt_sha256()
    }

    fn turn(
        &self,
        library: &ActivityLibrary,
        history: &[(&'static str, &'static str)],
        message: &str,
        memory: &str,
    ) -> HarnessTurn {
        let tools_json = tools_json();
        harness_turn(
            library,
            history,
            message,
            memory,
            &mut |messages, tool_use, stages| {
                let mut on_stage = |stage| stages.push(stage);
                let mut drafts: Vec<String> = Vec::new();
                match self.session.native_chat(
                    messages,
                    &tools_json,
                    tool_use,
                    self.thinking,
                    &mut on_stage,
                    &mut |draft| drafts.push(draft.to_owned()),
                ) {
                    Ok(output) => {
                        // Each streamed draft leads up to the final text; a reply streams in full.
                        let content = output.content.as_deref().unwrap_or_default().trim();
                        let streamed_in_full = output.tool_calls.is_empty() && !content.is_empty();
                        let mismatch = drafts
                            .iter()
                            .any(|draft| !content.starts_with(draft.trim()))
                            || (streamed_in_full
                                && drafts.last().map(|draft| draft.trim()) != Some(content));
                        ModelTurn {
                            result: Ok(output),
                            error: mismatch.then_some(HarnessError::StreamMismatch),
                        }
                    }
                    Err(crate::local_model::NativeChatError::ContextFull) => ModelTurn {
                        result: Err(ChatModelFailure::ContextFull),
                        error: None,
                    },
                    Err(_) => ModelTurn {
                        result: Err(ChatModelFailure::Failed),
                        error: Some(HarnessError::ModelFailed),
                    },
                }
            },
            &mut |decision| {
                self.session
                    .decide::<crate::decision::MessageKindAnswer>(decision)
                    .map(|answer| answer.kind)
                    .map_err(|_| ChatModelFailure::Failed)
            },
        )
    }
}

/// The app's chat turn with a remote model: the same prompt, tool, and loop as the app.
pub(super) struct RemoteTools {
    pub(super) model: RemoteChatModel,
}

impl ChatHarness for RemoteTools {
    fn name(&self) -> &'static str {
        "remote"
    }

    fn prompt_sha256(&self) -> String {
        native_prompt_sha256()
    }

    fn turn(
        &self,
        library: &ActivityLibrary,
        history: &[(&'static str, &'static str)],
        message: &str,
        memory: &str,
    ) -> HarnessTurn {
        let tools_json = tools_json();
        harness_turn(
            library,
            history,
            message,
            memory,
            &mut |messages, tool_use, _| match self.model.respond(messages, &tools_json, tool_use) {
                Ok(output) => ModelTurn {
                    result: Ok(output),
                    error: None,
                },
                Err(failure) => {
                    eprintln!("remote harness: model turn failed: {failure}");
                    ModelTurn {
                        result: Err(ChatModelFailure::Failed),
                        error: Some(HarnessError::ModelFailed),
                    }
                }
            },
            &mut |decision| {
                self.model
                    .decide::<crate::decision::MessageKindAnswer>(decision)
                    .map(|answer| answer.kind)
                    .map_err(|failure| {
                        eprintln!("remote harness: decision failed: {failure}");
                        ChatModelFailure::Failed
                    })
            },
        )
    }
}

/// What one model turn gave the shared turn loop.
struct ModelTurn {
    result: Result<NativeAssistantOutput, ChatModelFailure>,
    /// Set when the harness failed, even when the turn gave output.
    error: Option<HarnessError>,
}

/// One model turn for the shared loop; it may record the model's stages.
type ModelTurnFn<'a> =
    dyn FnMut(&[NativeChatMessage], ToolUse, &mut Vec<LocalModelStage>) -> ModelTurn + 'a;

/// One scenario turn through `run_training_chat_turn`, with `model` making each model turn.
fn harness_turn(
    library: &ActivityLibrary,
    history: &[(&'static str, &'static str)],
    message: &str,
    memory: &str,
    model: &mut ModelTurnFn<'_>,
    decide: &mut crate::investigation::ChatDecide<'_>,
) -> HarnessTurn {
    let mut chat = TrainingChatSession::with_history(history);
    let mut tools = Recording {
        inner: LibraryTools::new(library, Calendar::Utc),
        results: Vec::new(),
    };
    let mut decisions = Vec::new();
    let mut stayed_quiet = false;
    let mut tool_calls = Vec::new();
    let mut error = None;
    let mut stages = Vec::new();
    let response = run_training_chat_turn(
        &mut chat,
        message.into(),
        &TurnContext {
            today: &eval_today(),
            out_of_date: &[],
            memory,
        },
        &mut |messages, tool_use| {
            let turn = model(messages, tool_use, &mut stages);
            if turn.error.is_some() {
                error = turn.error;
            }
            if let Ok(output) = &turn.result {
                tool_calls.extend(
                    output
                        .tool_calls
                        .iter()
                        .map(|call| format!("{} {}", call.function.name, call.function.arguments)),
                );
                decisions.push(if output.tool_calls.is_empty() {
                    "reply"
                } else {
                    "call_tool"
                });
            }
            turn.result
        },
        &mut |decision| {
            let answer = decide(decision);
            stayed_quiet = answer.is_ok_and(|kind| !kind.needs_answer());
            answer
        },
        &mut tools,
    );
    if stayed_quiet {
        decisions.push("stay_quiet");
    }
    HarnessTurn {
        response,
        decisions,
        tool_calls,
        tool_results: tools.results,
        stages,
        error,
    }
}
