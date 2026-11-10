//! The boundary between the evaluation and a chat harness. A harness answers one scenario turn
//! against the athlete's library and returns what the user would see. The evaluation owns the
//! library copy, the checks, and the judge, so every harness is scored the same way.
//!
//! - `RustOrchestration`: the app's chat turn today, with structured decisions.
//! - `RustNativeTools`: Rust shows the model its tools in the model's own chat format and lets
//!   it reply in free text (D11).
//! - `PiHarness` (`pi_harness.rs`): the same prompt and tool through pi's agent loop (D11 trial).

use super::{decision_kind, sha256_hex, LlamaSession, LocalModelStage, ModelChatRequest};
use crate::investigation::{
    free_text_chat_response, make_chat_evidence, run_training_chat_turn, ChatEvidence,
    ChatModelFailure, TrainingChatError, TrainingChatResponse, TrainingChatSession,
};
use crate::local_model::{NativeChatMessage, NativeFunctionCall, NativeToolCall};
use effortline_core::investigation::investigate_recent_running;
use effortline_core::library::ActivityLibrary;
use serde::{Deserialize, Serialize};

/// The short system prompt and the one tool shared by the native and pi harnesses.
pub(super) const NATIVE_SYSTEM_PROMPT: &str = include_str!("../../prompts/chat-native-system.md");
pub(super) const COMPARE_RUNNING_DESCRIPTION: &str =
    include_str!("../../prompts/chat-native-compare-running.md");
pub(super) const COMPARE_RUNNING_TOOL: &str = "compare_recent_running";
/// A turn may call tools at most this many times.
pub(super) const MAX_TOOL_CALLS: usize = 3;

pub(super) fn native_prompt_sha256() -> String {
    sha256_hex(&format!(
        "{NATIVE_SYSTEM_PROMPT}\n{COMPARE_RUNNING_DESCRIPTION}"
    ))
}

/// What the model gets back from a tool call, and the evidence Rust shows when it succeeded.
pub(super) struct ToolOutcome {
    pub(super) evidence: Option<ChatEvidence>,
    pub(super) ok: bool,
    pub(super) text: String,
}

/// Run a tool the model asked for. Rust owns the data and the calculation.
pub(super) fn run_tool(library: &ActivityLibrary, name: &str) -> ToolOutcome {
    let evidence = (name == COMPARE_RUNNING_TOOL)
        .then(|| {
            investigate_recent_running(library)
                .ok()
                .and_then(|investigation| make_chat_evidence(investigation).ok())
        })
        .flatten();
    match evidence
        .as_ref()
        .and_then(|found| serde_json::to_string(&found.model_input).ok())
    {
        Some(text) => ToolOutcome {
            evidence,
            ok: true,
            text,
        },
        None if name == COMPARE_RUNNING_TOOL => ToolOutcome {
            evidence: None,
            ok: false,
            text: "The saved history could not be read.".into(),
        },
        None => ToolOutcome {
            evidence: None,
            ok: false,
            text: format!("There is no tool named {name}."),
        },
    }
}

/// What a harness returns for one scenario turn.
pub(super) struct HarnessTurn {
    /// What the user would see.
    pub(super) response: TrainingChatResponse,
    /// Model decisions in order, before validation. Diagnostic only.
    pub(super) decisions: Vec<&'static str>,
    pub(super) stages: Vec<LocalModelStage>,
    /// Set when the harness itself failed. The run is ungraded, never a pass or a product
    /// failure.
    pub(super) error: Option<HarnessError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HarnessError {
    /// The model could not produce a decision, such as an inference failure.
    ModelFailed,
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
    ) -> HarnessTurn;
}

/// The app's own chat turn: Rust orchestration around the local model.
pub(super) struct RustOrchestration<'a> {
    pub(super) session: &'a LlamaSession,
}

impl ChatHarness for RustOrchestration<'_> {
    fn name(&self) -> &'static str {
        "rust_orchestration"
    }

    fn prompt_sha256(&self) -> String {
        sha256_hex(&format!(
            "{}\n{}",
            crate::local_model::CHAT_ACTION_PROMPT,
            crate::local_model::CHAT_TOOL_EVIDENCE_PROMPT
        ))
    }

    fn turn(
        &self,
        library: &ActivityLibrary,
        history: &[(&'static str, &'static str)],
        message: &str,
    ) -> HarnessTurn {
        let mut chat = TrainingChatSession::default();
        for (user, assistant) in history {
            chat.commit_turn((*user).into(), (*assistant).into());
        }
        let mut decisions = Vec::new();
        let mut error = None;
        let mut stages = Vec::new();
        let response = run_training_chat_turn(
            &mut chat,
            message.into(),
            &mut |request: &ModelChatRequest| {
                let mut on_stage = |stage| stages.push(stage);
                match self.session.chat_turn(request, &mut on_stage) {
                    Ok(decision) => {
                        decisions.push(decision_kind(&decision));
                        Ok(decision)
                    }
                    Err(_) => {
                        error = Some(HarnessError::ModelFailed);
                        Err(ChatModelFailure::Failed)
                    }
                }
            },
            &mut || {
                investigate_recent_running(library)
                    .map_err(|failure| TrainingChatError::Library(failure.into()))
            },
        );
        HarnessTurn {
            response,
            decisions,
            stages,
            error,
        }
    }
}

/// Rust runs the agent loop in-process: the model sees its tools in its own chat format, may
/// call them, and replies in free text. The reply is shown as written, with Rust's evidence when
/// the tool ran.
pub(super) struct RustNativeTools<'a> {
    pub(super) session: &'a LlamaSession,
}

impl RustNativeTools<'_> {
    fn tools_json() -> String {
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
    ) -> HarnessTurn {
        let tools_json = Self::tools_json();
        let mut messages = vec![NativeChatMessage::System {
            content: NATIVE_SYSTEM_PROMPT.into(),
        }];
        for (user, assistant) in history {
            messages.push(NativeChatMessage::User {
                content: (*user).into(),
            });
            messages.push(NativeChatMessage::Assistant {
                content: (*assistant).into(),
                tool_calls: Vec::new(),
            });
        }
        messages.push(NativeChatMessage::User {
            content: message.into(),
        });
        let mut decisions = Vec::new();
        let mut evidence = None;
        let mut tool_calls = 0;
        loop {
            let output = match self.session.native_chat(&messages, &tools_json) {
                Ok(output) => output,
                Err(_) => {
                    return HarnessTurn {
                        response: free_text_chat_response("", None),
                        decisions,
                        stages: Vec::new(),
                        error: Some(HarnessError::ModelFailed),
                    }
                }
            };
            let content = output.content.unwrap_or_default();
            if output.tool_calls.is_empty() || tool_calls >= MAX_TOOL_CALLS {
                decisions.push("reply");
                return HarnessTurn {
                    response: free_text_chat_response(&content, evidence.as_ref()),
                    decisions,
                    stages: Vec::new(),
                    error: None,
                };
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
                    kind: call.kind,
                    function: NativeFunctionCall {
                        name: call.function.name,
                        arguments: call.function.arguments,
                    },
                })
                .collect();
            messages.push(NativeChatMessage::Assistant {
                content,
                tool_calls: calls.clone(),
            });
            for call in calls {
                decisions.push("call_tool");
                tool_calls += 1;
                let outcome = run_tool(library, &call.function.name);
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
}
