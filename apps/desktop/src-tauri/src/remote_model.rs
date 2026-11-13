//! A chat model behind an OpenAI-compatible HTTPS API: one model turn with the chat's tools, in
//! the same messages and tool calls the local model uses, or one answer in a typed JSON shape.
//! The app uses it when the athlete opts in with their own API key (D13); the evaluation uses it
//! as a ceiling for the local model and as its judge.

use crate::local_model::{NativeAssistantOutput, NativeChatMessage, NativeToolCall, ToolUse};
#[cfg(test)]
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::time::Duration;

const CHAT_COMPLETIONS_URL: &str = "https://api.openai.com/v1/chat/completions";
const MODELS_URL: &str = "https://api.openai.com/v1/models";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);

/// A remote chat model. The API key stays in memory and is never logged or returned.
pub(crate) struct RemoteChatModel {
    api_key: String,
    model: String,
    agent: ureq::Agent,
}

#[derive(Debug)]
pub(crate) enum RemoteModelError {
    /// The request could not be written, such as tools that are not JSON.
    InvalidRequest,
    /// The provider answered with an error status and its message.
    Status(u16, String),
    /// No answer arrived, such as a network failure or a timeout.
    Transport,
    /// The answer was not a chat completion with a choice.
    InvalidResponse,
}

impl std::fmt::Display for RemoteModelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest => write!(formatter, "the request could not be written"),
            Self::Status(code, message) => write!(formatter, "status {code}: {message}"),
            Self::Transport => write!(formatter, "no answer arrived"),
            Self::InvalidResponse => write!(formatter, "the answer was not a chat completion"),
        }
    }
}

#[derive(Serialize)]
struct CompletionRequest<'a> {
    model: &'a str,
    messages: &'a [NativeChatMessage],
    tools: &'a RawValue,
    tool_choice: ToolChoice,
}

/// A request for one answer in a JSON shape that the provider enforces. The evaluation judge
/// uses it.
#[cfg(test)]
#[derive(Serialize)]
struct StructuredRequest<'a> {
    model: &'a str,
    messages: [PlainMessage<'a>; 2],
    response_format: ResponseFormat<'a>,
}

#[cfg(test)]
#[derive(Serialize)]
struct PlainMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[cfg(test)]
#[derive(Serialize)]
struct ResponseFormat<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    json_schema: JsonSchemaFormat<'a>,
}

#[cfg(test)]
#[derive(Serialize)]
struct JsonSchemaFormat<'a> {
    name: &'a str,
    strict: bool,
    schema: &'a RawValue,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum ToolChoice {
    Auto,
    None,
}

/// The parts of a chat completion that the chat uses. The provider adds other fields.
#[derive(Deserialize)]
struct CompletionResponse {
    choices: Vec<CompletionChoice>,
}

#[derive(Deserialize)]
struct CompletionChoice {
    message: CompletionMessage,
}

#[derive(Deserialize)]
struct CompletionMessage {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<NativeToolCall>,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: ErrorBody,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: String,
}

impl RemoteChatModel {
    pub(crate) fn new(api_key: String, model: String) -> Self {
        Self {
            api_key,
            model,
            agent: ureq::AgentBuilder::new().timeout(REQUEST_TIMEOUT).build(),
        }
    }

    /// Check that the provider accepts the key, with a request that sends no athlete data.
    pub(crate) fn check_key(&self) -> Result<(), RemoteModelError> {
        match self
            .agent
            .get(MODELS_URL)
            .set("Authorization", &format!("Bearer {}", self.api_key))
            .call()
        {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, _)) => Err(RemoteModelError::Status(code, String::new())),
            Err(ureq::Error::Transport(_)) => Err(RemoteModelError::Transport),
        }
    }

    /// One model turn. Like the local model, it may call a tool only when `tool_use` allows it.
    pub(crate) fn respond(
        &self,
        messages: &[NativeChatMessage],
        tools_json: &str,
        tool_use: ToolUse,
    ) -> Result<NativeAssistantOutput, RemoteModelError> {
        let tools = RawValue::from_string(tools_json.to_owned())
            .map_err(|_| RemoteModelError::InvalidRequest)?;
        let body = serde_json::to_string(&CompletionRequest {
            model: &self.model,
            messages,
            tools: &tools,
            tool_choice: match tool_use {
                ToolUse::Allowed => ToolChoice::Auto,
                ToolUse::ReplyOnly => ToolChoice::None,
            },
        })
        .map_err(|_| RemoteModelError::InvalidRequest)?;
        let message = self.complete(&body)?;
        Ok(NativeAssistantOutput {
            content: message.content,
            tool_calls: message.tool_calls,
            cut_short: false,
        })
    }

    #[cfg(test)]
    /// One answer to `user` that follows `schema`, a strict JSON schema the provider enforces.
    pub(crate) fn structured<T: DeserializeOwned>(
        &self,
        system: &str,
        user: &str,
        schema_name: &str,
        schema: &RawValue,
    ) -> Result<T, RemoteModelError> {
        let body = serde_json::to_string(&StructuredRequest {
            model: &self.model,
            messages: [
                PlainMessage {
                    role: "system",
                    content: system,
                },
                PlainMessage {
                    role: "user",
                    content: user,
                },
            ],
            response_format: ResponseFormat {
                kind: "json_schema",
                json_schema: JsonSchemaFormat {
                    name: schema_name,
                    strict: true,
                    schema,
                },
            },
        })
        .map_err(|_| RemoteModelError::InvalidRequest)?;
        let content = self
            .complete(&body)?
            .content
            .ok_or(RemoteModelError::InvalidResponse)?;
        serde_json::from_str(&content).map_err(|_| RemoteModelError::InvalidResponse)
    }

    /// Send one chat completion request and return its first choice's message.
    fn complete(&self, body: &str) -> Result<CompletionMessage, RemoteModelError> {
        let text = match self
            .agent
            .post(CHAT_COMPLETIONS_URL)
            .set("Authorization", &format!("Bearer {}", self.api_key))
            .set("Content-Type", "application/json")
            .send_string(body)
        {
            Ok(response) => response
                .into_string()
                .map_err(|_| RemoteModelError::Transport)?,
            Err(ureq::Error::Status(code, response)) => {
                let message = response
                    .into_string()
                    .ok()
                    .and_then(|text| serde_json::from_str::<ErrorResponse>(&text).ok())
                    .map(|error| error.error.message)
                    .unwrap_or_default();
                return Err(RemoteModelError::Status(code, message));
            }
            Err(ureq::Error::Transport(_)) => return Err(RemoteModelError::Transport),
        };
        let completion: CompletionResponse =
            serde_json::from_str(&text).map_err(|_| RemoteModelError::InvalidResponse)?;
        Ok(completion
            .choices
            .into_iter()
            .next()
            .ok_or(RemoteModelError::InvalidResponse)?
            .message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks a real key and a bad one with the provider. It sends no athlete data.
    #[test]
    #[ignore = "opt-in: set OPENAI_API_KEY; calls the OpenAI models endpoint"]
    fn a_real_key_passes_the_check_and_a_bad_one_is_rejected() {
        let key = std::env::var("OPENAI_API_KEY").expect("set OPENAI_API_KEY");
        assert!(RemoteChatModel::new(key, "unused".into())
            .check_key()
            .is_ok());
        assert!(matches!(
            RemoteChatModel::new("sk-not-a-real-key".into(), "unused".into()).check_key(),
            Err(RemoteModelError::Status(401, _))
        ));
    }
    use crate::local_model::{NativeFunctionCall, NativeToolCallKind};

    #[test]
    fn a_request_uses_the_chat_format_and_a_response_maps_back_to_model_output() {
        let messages = [
            NativeChatMessage::User {
                content: "How far did I run?".into(),
            },
            NativeChatMessage::Assistant {
                content: String::new(),
                tool_calls: vec![NativeToolCall {
                    id: "call_1".into(),
                    kind: NativeToolCallKind::Function,
                    function: NativeFunctionCall {
                        name: "read_training_data".into(),
                        arguments: "{}".into(),
                    },
                }],
            },
            NativeChatMessage::Tool {
                tool_call_id: "call_1".into(),
                content: "{\"count\":3}".into(),
            },
        ];
        let tools = RawValue::from_string("[]".into()).unwrap();
        let request = serde_json::to_value(CompletionRequest {
            model: "a-model",
            messages: &messages,
            tools: &tools,
            tool_choice: ToolChoice::None,
        })
        .unwrap();
        assert_eq!(request["tool_choice"], "none");
        assert_eq!(request["messages"][1]["tool_calls"][0]["type"], "function");
        assert_eq!(request["messages"][2]["role"], "tool");
        assert_eq!(request["messages"][2]["tool_call_id"], "call_1");

        let completion: CompletionResponse = serde_json::from_str(
            r#"{"id":"x","choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"refusal":null,"tool_calls":[{"id":"call_9","type":"function","function":{"name":"read_training_data","arguments":"{\"request\":{}}"}}]}}]}"#,
        )
        .unwrap();
        let message = &completion.choices[0].message;
        assert!(message.content.is_none());
        assert_eq!(message.tool_calls[0].id, "call_9");
        assert_eq!(message.tool_calls[0].function.name, "read_training_data");
    }
}
