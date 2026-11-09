//! The boundary between the evaluation and a chat harness. A harness answers one scenario turn
//! against the athlete's library and returns what the user would see. The evaluation owns the
//! library copy, the checks, and the judge, so every harness is scored the same way. The Rust
//! orchestration implements it now; the pi trial (D11) adds a second implementation.

use super::{decision_kind, sha256_hex, LlamaSession, LocalModelStage, ModelChatRequest};
use crate::investigation::{
    run_training_chat_turn, ChatModelFailure, TrainingChatError, TrainingChatResponse,
    TrainingChatSession,
};
use effortline_core::investigation::investigate_recent_running;
use effortline_core::library::ActivityLibrary;
use serde::{Deserialize, Serialize};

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
