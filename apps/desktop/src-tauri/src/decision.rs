//! Typed decisions asked of the chat's model apart from writing a reply. Each decision has a fixed
//! set of answers, and its JSON schema constrains the output: by llama.cpp's grammar on this Mac
//! and by structured outputs on a remote model. Small models choose among named answers far more
//! reliably than they hold back a reply (founder, 2026-11-16). The first decision classifies the
//! newest message, so that one that only acknowledges the last reply gets no answer.

use serde::Deserialize;

/// One decision: its question, what the model decides on, and the schema of its answers.
pub(crate) struct Decision {
    pub(crate) instructions: &'static str,
    pub(crate) input: String,
    pub(crate) schema: &'static str,
}

/// What kind of message the newest one is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MessageKind {
    Acknowledgment,
    Greeting,
    Question,
    Request,
    Other,
}

impl MessageKind {
    /// Every kind needs an answer except an acknowledgment of the last reply.
    pub(crate) fn needs_answer(self) -> bool {
        self != Self::Acknowledgment
    }
}

/// The reply gate's answer, as the model writes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MessageKindAnswer {
    pub(crate) kind: MessageKind,
}

const MESSAGE_KIND_SCHEMA: &str = r#"{"type":"object","properties":{"kind":{"type":"string","enum":["acknowledgment","greeting","question","request","other"]}},"required":["kind"],"additionalProperties":false}"#;

const REPLY_GATE_PROMPT: &str = include_str!("../prompts/chat-reply-gate.md");
/// The end of the last reply is enough to tell whether a message acknowledges it.
const LAST_REPLY_CHARS: usize = 1_200;

/// Classify the newest message, given the last reply it may acknowledge.
pub(crate) fn reply_gate(last_reply: Option<&str>, message: &str) -> Decision {
    let last_reply = last_reply.map_or("(none: this is the first message)".to_owned(), |text| {
        let skip = text.chars().count().saturating_sub(LAST_REPLY_CHARS);
        text.chars().skip(skip).collect()
    });
    Decision {
        instructions: REPLY_GATE_PROMPT.trim_end(),
        input: format!("Your last reply:\n{last_reply}\n\nThe newest message:\n{message}"),
        schema: MESSAGE_KIND_SCHEMA,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_allows_exactly_the_kinds_the_answer_reads() {
        let schema: serde_json::Value = serde_json::from_str(MESSAGE_KIND_SCHEMA).unwrap();
        let kinds = schema["properties"]["kind"]["enum"].as_array().unwrap();
        assert_eq!(kinds.len(), 5);
        for kind in kinds {
            let answer: MessageKindAnswer =
                serde_json::from_value(serde_json::json!({ "kind": kind })).unwrap();
            assert_eq!(
                answer.kind.needs_answer(),
                kind != "acknowledgment",
                "{kind}"
            );
        }
        assert!(serde_json::from_str::<MessageKindAnswer>(r#"{"kind":"thanks"}"#).is_err());
    }

    #[test]
    fn the_reply_gate_shows_the_end_of_the_last_reply_and_the_newest_message() {
        let first = reply_gate(None, "howdy");
        assert!(first.input.contains("(none: this is the first message)"));
        assert!(first.input.ends_with("The newest message:\nhowdy"));
        let long = format!("{}Want a plan for next week?", "x".repeat(5_000));
        let after = reply_gate(Some(&long), "thanks");
        assert!(after.input.contains("Want a plan for next week?"));
        assert!(after.input.len() < 1_400, "only the end of a long reply");
    }
}
