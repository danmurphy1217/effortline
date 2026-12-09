//! The remote chat models an athlete can opt in to with their own API key (D13): which models the
//! app offers, and one model turn with the chat's tools through each provider's API, in the same
//! messages and tool calls the local model uses. OpenAI goes through the Responses API and
//! Anthropic through the Messages API. The evaluation also uses OpenAI as its judge.

use crate::local_model::{NativeAssistantOutput, NativeChatMessage, ToolUse};
#[cfg(test)]
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

const OPENAI_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";
const OPENAI_MODELS_URL: &str = "https://api.openai.com/v1/models";
#[cfg(test)]
const OPENAI_CHAT_COMPLETIONS_URL: &str = "https://api.openai.com/v1/chat/completions";
const ANTHROPIC_MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_MODELS_URL: &str = "https://api.anthropic.com/v1/models";
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Room for a reply and the thinking before it; the Messages API requires a limit.
const ANTHROPIC_MAX_TOKENS: u32 = 16_000;
/// Room for a decision and any thinking before it, which counts toward the limit.
const ANTHROPIC_DECISION_MAX_TOKENS: u32 = 2_048;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);

/// A provider whose models the athlete can use with their own key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Provider {
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "anthropic")]
    Anthropic,
}

impl Provider {
    pub(crate) const ALL: [Self; 2] = [Self::OpenAi, Self::Anthropic];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
        }
    }
}

/// A remote model the app offers. Each provider's default comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RemoteModelId {
    #[serde(rename = "gpt-6.1-terra")]
    Gpt61Terra,
    #[serde(rename = "gpt-6.1-sol")]
    Gpt61Sol,
    #[serde(rename = "gpt-6-luna")]
    Gpt6Luna,
    #[serde(rename = "claude-sonnet-5-5")]
    ClaudeSonnet55,
    #[serde(rename = "claude-opus-5-5")]
    ClaudeOpus55,
    #[serde(rename = "claude-haiku-5-5")]
    ClaudeHaiku55,
}

impl RemoteModelId {
    pub(crate) const ALL: [Self; 6] = [
        Self::Gpt61Terra,
        Self::Gpt61Sol,
        Self::Gpt6Luna,
        Self::ClaudeSonnet55,
        Self::ClaudeOpus55,
        Self::ClaudeHaiku55,
    ];

    pub(crate) fn provider(self) -> Provider {
        match self {
            Self::Gpt61Sol | Self::Gpt61Terra | Self::Gpt6Luna => Provider::OpenAi,
            Self::ClaudeSonnet55 | Self::ClaudeOpus55 | Self::ClaudeHaiku55 => Provider::Anthropic,
        }
    }

    /// The provider's name for the model. Settings and commands use the same name.
    pub(crate) fn api_id(self) -> &'static str {
        match self {
            Self::Gpt61Sol => "gpt-6.1-sol",
            Self::Gpt61Terra => "gpt-6.1-terra",
            Self::Gpt6Luna => "gpt-6-luna",
            Self::ClaudeSonnet55 => "claude-sonnet-5-5",
            Self::ClaudeOpus55 => "claude-opus-5-5",
            Self::ClaudeHaiku55 => "claude-haiku-5-5",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Gpt61Sol => "GPT-6.1 Sol",
            Self::Gpt61Terra => "GPT-6.1 Terra",
            Self::Gpt6Luna => "GPT-6 Luna",
            Self::ClaudeSonnet55 => "Claude Sonnet 5.5",
            Self::ClaudeOpus55 => "Claude Opus 5.5",
            Self::ClaudeHaiku55 => "Claude Haiku 5.5",
        }
    }

    /// Whether the model rejects a request with no reasoning, so a decision asks for the least it
    /// accepts: GPT-6.1 Sol starts at "low".
    pub(crate) fn requires_reasoning(self) -> bool {
        matches!(self, Self::Gpt61Sol)
    }

    /// The lab's own short label for the model, or the shortest faithful cut of its description.
    pub(crate) fn detail(self) -> &'static str {
        match self {
            Self::Gpt61Sol => "Complex work",
            Self::Gpt61Terra => "Fast",
            Self::Gpt6Luna => "Most efficient",
            Self::ClaudeOpus55 => "Most workloads",
            Self::ClaudeSonnet55 => "Speed and intelligence",
            Self::ClaudeHaiku55 => "Fastest",
        }
    }
}

#[derive(Debug)]
pub(crate) enum RemoteModelError {
    /// The request could not be written, such as tools that are not JSON.
    InvalidRequest,
    /// The provider answered with an error status and its message.
    Status(u16, String),
    /// No answer arrived, such as a network failure or a timeout.
    Transport,
    /// The answer was not in the provider's documented shape.
    InvalidResponse,
}

impl std::fmt::Display for RemoteModelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest => write!(formatter, "the request could not be written"),
            Self::Status(code, message) => write!(formatter, "status {code}: {message}"),
            Self::Transport => write!(formatter, "no answer arrived"),
            Self::InvalidResponse => write!(formatter, "the answer was not in the expected shape"),
        }
    }
}

/// A remote chat model for one chat turn. The API key stays in memory and is never logged or
/// returned.
pub(crate) struct RemoteChatModel {
    provider: Provider,
    api_key: String,
    model: String,
    requires_reasoning: bool,
    agent: ureq::Agent,
    /// What a provider needs back from a model call that ended in tool calls, such as its
    /// reasoning, keyed by the first tool call's ID. It lasts for one chat turn.
    replays: Mutex<HashMap<String, Replay>>,
}

enum Replay {
    OpenAi(Vec<openai::ReasoningItem>),
    Anthropic(Vec<anthropic::RequestBlock>),
}

/// The chat's tool, as `chat_tools` writes it in the chat-completions format.
#[derive(Deserialize)]
struct ChatTool {
    function: ChatFunction,
}

#[derive(Deserialize)]
struct ChatFunction {
    name: String,
    description: String,
    parameters: Box<RawValue>,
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
    pub(crate) fn new(api_key: String, model: RemoteModelId) -> Self {
        let mut chat = Self::named(api_key, model.provider(), model.api_id());
        chat.requires_reasoning = model.requires_reasoning();
        chat
    }

    fn named(api_key: String, provider: Provider, model: &str) -> Self {
        Self {
            provider,
            api_key,
            model: model.to_owned(),
            requires_reasoning: false,
            agent: ureq::AgentBuilder::new().timeout(REQUEST_TIMEOUT).build(),
            replays: Mutex::new(HashMap::new()),
        }
    }

    /// An OpenAI model outside the app's list, such as the evaluation's judge.
    #[cfg(test)]
    pub(crate) fn openai(api_key: String, model: &str) -> Self {
        Self::named(api_key, Provider::OpenAi, model)
    }

    fn authorized(&self, request: ureq::Request) -> ureq::Request {
        match self.provider {
            Provider::OpenAi => request.set("Authorization", &format!("Bearer {}", self.api_key)),
            Provider::Anthropic => request
                .set("x-api-key", &self.api_key)
                .set("anthropic-version", ANTHROPIC_VERSION),
        }
    }

    /// Check that the provider accepts the key, with a request that sends no athlete data.
    pub(crate) fn check_key(&self) -> Result<(), RemoteModelError> {
        let url = match self.provider {
            Provider::OpenAi => OPENAI_MODELS_URL,
            Provider::Anthropic => ANTHROPIC_MODELS_URL,
        };
        match self.authorized(self.agent.get(url)).call() {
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
        let tools: Vec<ChatTool> =
            serde_json::from_str(tools_json).map_err(|_| RemoteModelError::InvalidRequest)?;
        let mut replays = self
            .replays
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (output, replay) = match self.provider {
            Provider::OpenAi => {
                let body = openai::request(&self.model, messages, &tools, tool_use, &replays)?;
                openai::output(&self.post(OPENAI_RESPONSES_URL, &body)?)?
            }
            Provider::Anthropic => {
                let body = anthropic::request(&self.model, messages, &tools, tool_use, &replays)?;
                anthropic::output(&self.post(ANTHROPIC_MESSAGES_URL, &body)?)?
            }
        };
        if let (Some(call), Some(replay)) = (output.tool_calls.first(), replay) {
            replays.insert(call.id.clone(), replay);
        }
        Ok(output)
    }

    /// One decision, apart from any reply, in the provider's structured output.
    /// The same model, with each request stopped after `timeout` instead of the usual limit.
    pub(crate) fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.agent = ureq::AgentBuilder::new().timeout(timeout).build();
        self
    }

    pub(crate) fn decide<T: serde::de::DeserializeOwned>(
        &self,
        decision: &crate::decision::Decision,
    ) -> Result<T, RemoteModelError> {
        let schema = RawValue::from_string(decision.schema.to_owned())
            .map_err(|_| RemoteModelError::InvalidRequest)?;
        let (output, _) = match self.provider {
            Provider::OpenAi => {
                let body = openai::decision_request(
                    &self.model,
                    decision,
                    &schema,
                    self.requires_reasoning,
                )?;
                openai::output(&self.post(OPENAI_RESPONSES_URL, &body)?)?
            }
            Provider::Anthropic => {
                let body = anthropic::decision_request(&self.model, decision, &schema)?;
                anthropic::output(&self.post(ANTHROPIC_MESSAGES_URL, &body)?)?
            }
        };
        serde_json::from_str(output.content.unwrap_or_default().trim())
            .map_err(|_| RemoteModelError::InvalidResponse)
    }

    /// One answer to `user` that follows `schema`, a strict JSON schema the provider enforces,
    /// through OpenAI's chat completions, as the calibrated judge was recorded (D10).
    #[cfg(test)]
    pub(crate) fn structured<T: DeserializeOwned>(
        &self,
        system: &str,
        user: &str,
        schema_name: &str,
        schema: &RawValue,
    ) -> Result<T, RemoteModelError> {
        let body = serde_json::to_string(&judge::StructuredRequest {
            model: &self.model,
            messages: [
                judge::PlainMessage {
                    role: "system",
                    content: system,
                },
                judge::PlainMessage {
                    role: "user",
                    content: user,
                },
            ],
            response_format: judge::ResponseFormat {
                kind: "json_schema",
                json_schema: judge::JsonSchemaFormat {
                    name: schema_name,
                    strict: true,
                    schema,
                },
            },
        })
        .map_err(|_| RemoteModelError::InvalidRequest)?;
        let text = self.post(OPENAI_CHAT_COMPLETIONS_URL, &body)?;
        let content = serde_json::from_str::<judge::CompletionResponse>(&text)
            .ok()
            .and_then(|completion| completion.choices.into_iter().next())
            .and_then(|choice| choice.message.content)
            .ok_or(RemoteModelError::InvalidResponse)?;
        serde_json::from_str(&content).map_err(|_| RemoteModelError::InvalidResponse)
    }

    /// Send one request and return the answer's text.
    fn post(&self, url: &str, body: &str) -> Result<String, RemoteModelError> {
        let request = self
            .authorized(self.agent.post(url))
            .set("Content-Type", "application/json");
        match request.send_string(body) {
            Ok(response) => response
                .into_string()
                .map_err(|_| RemoteModelError::Transport),
            Err(ureq::Error::Status(code, response)) => {
                let message = response
                    .into_string()
                    .ok()
                    .and_then(|text| serde_json::from_str::<ErrorResponse>(&text).ok())
                    .map(|error| error.error.message)
                    .unwrap_or_default();
                Err(RemoteModelError::Status(code, message))
            }
            Err(ureq::Error::Transport(_)) => Err(RemoteModelError::Transport),
        }
    }
}

/// OpenAI's Responses API. The provider stores nothing (`store: false`), so a model call's
/// reasoning comes back encrypted and is sent again with the tool results that follow it.
mod openai {
    use super::{ChatTool, RemoteModelError, Replay};
    use crate::local_model::{
        NativeAssistantOutput, NativeChatMessage, NativeFunctionCall, NativeToolCall,
        NativeToolCallKind, ToolUse,
    };
    use serde::{Deserialize, Serialize};
    use serde_json::value::RawValue;
    use std::collections::HashMap;

    #[derive(Serialize)]
    pub(super) struct Request<'a> {
        pub(super) model: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub(super) instructions: Option<&'a str>,
        pub(super) input: Vec<InputItem<'a>>,
        pub(super) tools: Vec<Tool<'a>>,
        pub(super) tool_choice: ToolChoice,
        /// False: the provider keeps no copy of the conversation.
        pub(super) store: bool,
        pub(super) include: [&'static str; 1],
    }

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub(super) enum InputItem<'a> {
        Message {
            role: Role,
            content: &'a str,
        },
        Reasoning(&'a ReasoningItem),
        FunctionCall {
            call_id: &'a str,
            name: &'a str,
            arguments: &'a str,
        },
        FunctionCallOutput {
            call_id: &'a str,
            output: &'a str,
        },
    }

    #[derive(Serialize)]
    #[serde(rename_all = "lowercase")]
    pub(super) enum Role {
        User,
        Assistant,
    }

    #[derive(Serialize)]
    pub(super) struct Tool<'a> {
        #[serde(rename = "type")]
        kind: ToolKind,
        name: &'a str,
        description: &'a str,
        parameters: &'a RawValue,
        strict: bool,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "lowercase")]
    enum ToolKind {
        Function,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "lowercase")]
    pub(super) enum ToolChoice {
        Auto,
        None,
    }

    /// A decision: one input, an answer in a strict JSON schema, and no reasoning, or the least
    /// the model accepts, which keeps it fast.
    #[derive(Serialize)]
    struct DecisionRequest<'a> {
        model: &'a str,
        instructions: &'a str,
        input: [InputItem<'a>; 1],
        text: TextConfig<'a>,
        reasoning: ReasoningConfig,
        store: bool,
    }

    #[derive(Serialize)]
    struct TextConfig<'a> {
        format: TextFormat<'a>,
    }

    #[derive(Serialize)]
    struct TextFormat<'a> {
        #[serde(rename = "type")]
        kind: FormatKind,
        name: &'static str,
        schema: &'a RawValue,
        strict: bool,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    enum FormatKind {
        JsonSchema,
    }

    #[derive(Serialize)]
    struct ReasoningConfig {
        effort: ReasoningEffort,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "lowercase")]
    enum ReasoningEffort {
        None,
        Low,
    }

    pub(super) fn decision_request(
        model: &str,
        decision: &crate::decision::Decision,
        schema: &RawValue,
        requires_reasoning: bool,
    ) -> Result<String, RemoteModelError> {
        serde_json::to_string(&DecisionRequest {
            model,
            instructions: decision.instructions,
            input: [InputItem::Message {
                role: Role::User,
                content: &decision.input,
            }],
            text: TextConfig {
                format: TextFormat {
                    kind: FormatKind::JsonSchema,
                    name: "decision",
                    schema,
                    strict: true,
                },
            },
            reasoning: ReasoningConfig {
                effort: if requires_reasoning {
                    ReasoningEffort::Low
                } else {
                    ReasoningEffort::None
                },
            },
            store: false,
        })
        .map_err(|_| RemoteModelError::InvalidRequest)
    }

    /// A reasoning item, kept exactly as it arrived so it can be sent back.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub(crate) struct ReasoningItem {
        id: String,
        #[serde(default)]
        summary: Vec<ReasoningSummary>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum ReasoningSummary {
        SummaryText { text: String },
    }

    /// The parts of a response that the chat uses. The provider adds other fields.
    #[derive(Deserialize)]
    pub(super) struct Response {
        #[serde(default)]
        status: Option<Status>,
        output: Vec<OutputItem>,
    }

    #[derive(Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    enum Status {
        /// The reply reached the output limit.
        Incomplete,
        #[serde(other)]
        Other,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum OutputItem {
        Reasoning(ReasoningItem),
        Message {
            #[serde(default)]
            content: Vec<OutputContent>,
        },
        FunctionCall {
            call_id: String,
            name: String,
            arguments: String,
        },
        #[serde(other)]
        Other,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum OutputContent {
        OutputText {
            text: String,
        },
        Refusal {
            refusal: String,
        },
        #[serde(other)]
        Other,
    }

    pub(super) fn request(
        model: &str,
        messages: &[NativeChatMessage],
        tools: &[ChatTool],
        tool_use: ToolUse,
        replays: &HashMap<String, Replay>,
    ) -> Result<String, RemoteModelError> {
        let mut instructions = None;
        let mut input = Vec::new();
        for message in messages {
            match message {
                NativeChatMessage::System { content } => instructions = Some(content.as_str()),
                NativeChatMessage::User { content } => input.push(InputItem::Message {
                    role: Role::User,
                    content,
                }),
                NativeChatMessage::Assistant {
                    content,
                    tool_calls,
                } => {
                    if let Some(Replay::OpenAi(reasoning)) =
                        tool_calls.first().and_then(|call| replays.get(&call.id))
                    {
                        input.extend(reasoning.iter().map(InputItem::Reasoning));
                    }
                    if !content.is_empty() {
                        input.push(InputItem::Message {
                            role: Role::Assistant,
                            content,
                        });
                    }
                    input.extend(tool_calls.iter().map(|call| InputItem::FunctionCall {
                        call_id: &call.id,
                        name: &call.function.name,
                        arguments: &call.function.arguments,
                    }));
                }
                NativeChatMessage::Tool {
                    tool_call_id,
                    content,
                } => input.push(InputItem::FunctionCallOutput {
                    call_id: tool_call_id,
                    output: content,
                }),
            }
        }
        serde_json::to_string(&Request {
            model,
            instructions,
            input,
            tools: tools
                .iter()
                .map(|tool| Tool {
                    kind: ToolKind::Function,
                    name: &tool.function.name,
                    description: &tool.function.description,
                    parameters: &tool.function.parameters,
                    // `read_training_data` marks every property required for strict mode;
                    // `search_chat_history` leaves optional date filters out of `required` so
                    // small local models do not hallucinate dates, which requires `strict: false`
                    // on OpenAI Responses API.
                    strict: tool.function.name == crate::chat_tools::READ_TRAINING_DATA,
                })
                .collect(),
            tool_choice: match tool_use {
                ToolUse::Allowed => ToolChoice::Auto,
                ToolUse::ReplyOnly => ToolChoice::None,
            },
            store: false,
            include: ["reasoning.encrypted_content"],
        })
        .map_err(|_| RemoteModelError::InvalidRequest)
    }

    pub(super) fn output(
        text: &str,
    ) -> Result<(NativeAssistantOutput, Option<Replay>), RemoteModelError> {
        let response: Response =
            serde_json::from_str(text).map_err(|_| RemoteModelError::InvalidResponse)?;
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let mut reasoning = Vec::new();
        for item in response.output {
            match item {
                OutputItem::Reasoning(item) => reasoning.push(item),
                OutputItem::Message { content: parts } => {
                    for part in parts {
                        match part {
                            OutputContent::OutputText { text } => content.push_str(&text),
                            OutputContent::Refusal { refusal } => content.push_str(&refusal),
                            OutputContent::Other => {}
                        }
                    }
                }
                OutputItem::FunctionCall {
                    call_id,
                    name,
                    arguments,
                } => tool_calls.push(NativeToolCall {
                    id: call_id,
                    kind: NativeToolCallKind::Function,
                    function: NativeFunctionCall { name, arguments },
                }),
                OutputItem::Other => {}
            }
        }
        Ok((
            NativeAssistantOutput {
                content: Some(content),
                tool_calls,
                cut_short: response.status == Some(Status::Incomplete),
                ..NativeAssistantOutput::default()
            },
            Some(Replay::OpenAi(reasoning)),
        ))
    }
}

/// Anthropic's Messages API. A model call that thinks before its tool calls must get its
/// thinking blocks back, unchanged, with the tool results.
mod anthropic {
    use super::{
        ChatTool, RemoteModelError, Replay, ANTHROPIC_DECISION_MAX_TOKENS, ANTHROPIC_MAX_TOKENS,
    };
    use crate::local_model::{
        NativeAssistantOutput, NativeChatMessage, NativeFunctionCall, NativeToolCall,
        NativeToolCallKind, ToolUse,
    };
    use serde::{Deserialize, Serialize};
    use serde_json::value::RawValue;
    use std::collections::HashMap;

    #[derive(Serialize)]
    pub(super) struct Request<'a> {
        model: &'a str,
        max_tokens: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        system: Option<&'a str>,
        messages: Vec<Message>,
        tools: Vec<Tool<'a>>,
        tool_choice: ToolChoice,
    }

    #[derive(Serialize)]
    struct Message {
        role: Role,
        content: Vec<RequestBlock>,
    }

    #[derive(Serialize, Clone, Copy, PartialEq, Eq)]
    #[serde(rename_all = "lowercase")]
    enum Role {
        User,
        Assistant,
    }

    /// A content block as the chat sends it, including blocks sent back from an earlier call.
    #[derive(Debug, Clone, Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub(crate) enum RequestBlock {
        Text {
            text: String,
        },
        Thinking {
            thinking: String,
            signature: String,
        },
        RedactedThinking {
            data: String,
        },
        ToolUse {
            id: String,
            name: String,
            input: Box<RawValue>,
        },
        ToolResult {
            tool_use_id: String,
            content: String,
        },
    }

    #[derive(Serialize)]
    struct Tool<'a> {
        name: &'a str,
        description: &'a str,
        input_schema: &'a RawValue,
    }

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "lowercase")]
    enum ToolChoice {
        Auto,
        None,
    }

    /// A decision: one message, an answer in a JSON schema, at low effort, which keeps it fast.
    #[derive(Serialize)]
    struct DecisionRequest<'a> {
        model: &'a str,
        max_tokens: u32,
        system: &'a str,
        messages: [Message; 1],
        output_config: OutputConfig<'a>,
    }

    #[derive(Serialize)]
    struct OutputConfig<'a> {
        effort: Effort,
        format: OutputFormat<'a>,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "lowercase")]
    enum Effort {
        Low,
    }

    #[derive(Serialize)]
    struct OutputFormat<'a> {
        #[serde(rename = "type")]
        kind: FormatKind,
        schema: &'a RawValue,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    enum FormatKind {
        JsonSchema,
    }

    pub(super) fn decision_request(
        model: &str,
        decision: &crate::decision::Decision,
        schema: &RawValue,
    ) -> Result<String, RemoteModelError> {
        serde_json::to_string(&DecisionRequest {
            model,
            max_tokens: ANTHROPIC_DECISION_MAX_TOKENS,
            system: decision.instructions,
            messages: [Message {
                role: Role::User,
                content: vec![RequestBlock::Text {
                    text: decision.input.clone(),
                }],
            }],
            output_config: OutputConfig {
                effort: Effort::Low,
                format: OutputFormat {
                    kind: FormatKind::JsonSchema,
                    schema,
                },
            },
        })
        .map_err(|_| RemoteModelError::InvalidRequest)
    }

    /// The parts of a response that the chat uses. A content block is read field by field,
    /// because a tool call's input stays raw JSON until the chat's tool parses it.
    #[derive(Deserialize)]
    struct Response {
        content: Vec<ResponseBlock>,
        #[serde(default)]
        stop_reason: Option<StopReason>,
    }

    #[derive(Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    enum StopReason {
        /// The reply reached `max_tokens`.
        MaxTokens,
        #[serde(other)]
        Other,
    }

    #[derive(Deserialize)]
    struct ResponseBlock {
        #[serde(rename = "type")]
        kind: BlockKind,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        thinking: Option<String>,
        #[serde(default)]
        signature: Option<String>,
        #[serde(default)]
        data: Option<String>,
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        input: Option<Box<RawValue>>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum BlockKind {
        Text,
        Thinking,
        RedactedThinking,
        ToolUse,
        #[serde(other)]
        Other,
    }

    /// Add blocks to the conversation, joining them to the last message when it has the same
    /// role, since the API alternates user and assistant messages.
    fn push(messages: &mut Vec<Message>, role: Role, blocks: Vec<RequestBlock>) {
        if blocks.is_empty() {
            return;
        }
        match messages.last_mut() {
            Some(last) if last.role == role => last.content.extend(blocks),
            _ => messages.push(Message {
                role,
                content: blocks,
            }),
        }
    }

    pub(super) fn request(
        model: &str,
        messages: &[NativeChatMessage],
        tools: &[ChatTool],
        tool_use: ToolUse,
        replays: &HashMap<String, Replay>,
    ) -> Result<String, RemoteModelError> {
        let mut system = None;
        let mut conversation = Vec::new();
        for message in messages {
            match message {
                NativeChatMessage::System { content } => system = Some(content.as_str()),
                NativeChatMessage::User { content } => push(
                    &mut conversation,
                    Role::User,
                    vec![RequestBlock::Text {
                        text: content.clone(),
                    }],
                ),
                NativeChatMessage::Assistant {
                    content,
                    tool_calls,
                } => {
                    let blocks = match tool_calls.first().and_then(|call| replays.get(&call.id)) {
                        Some(Replay::Anthropic(blocks)) => blocks.clone(),
                        _ => {
                            let mut blocks = Vec::new();
                            if !content.trim().is_empty() {
                                blocks.push(RequestBlock::Text {
                                    text: content.clone(),
                                });
                            }
                            for call in tool_calls {
                                blocks.push(RequestBlock::ToolUse {
                                    id: call.id.clone(),
                                    name: call.function.name.clone(),
                                    input: RawValue::from_string(call.function.arguments.clone())
                                        .map_err(|_| RemoteModelError::InvalidRequest)?,
                                });
                            }
                            blocks
                        }
                    };
                    push(&mut conversation, Role::Assistant, blocks);
                }
                NativeChatMessage::Tool {
                    tool_call_id,
                    content,
                } => push(
                    &mut conversation,
                    Role::User,
                    vec![RequestBlock::ToolResult {
                        tool_use_id: tool_call_id.clone(),
                        content: content.clone(),
                    }],
                ),
            }
        }
        serde_json::to_string(&Request {
            model,
            max_tokens: ANTHROPIC_MAX_TOKENS,
            system,
            messages: conversation,
            tools: tools
                .iter()
                .map(|tool| Tool {
                    name: &tool.function.name,
                    description: &tool.function.description,
                    input_schema: &tool.function.parameters,
                })
                .collect(),
            tool_choice: match tool_use {
                ToolUse::Allowed => ToolChoice::Auto,
                ToolUse::ReplyOnly => ToolChoice::None,
            },
        })
        .map_err(|_| RemoteModelError::InvalidRequest)
    }

    pub(super) fn output(
        text: &str,
    ) -> Result<(NativeAssistantOutput, Option<Replay>), RemoteModelError> {
        let response: Response =
            serde_json::from_str(text).map_err(|_| RemoteModelError::InvalidResponse)?;
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let mut replay = Vec::new();
        for block in response.content {
            match block.kind {
                BlockKind::Text => {
                    let text = block.text.unwrap_or_default();
                    content.push_str(&text);
                    if !text.trim().is_empty() {
                        replay.push(RequestBlock::Text { text });
                    }
                }
                BlockKind::Thinking => replay.push(RequestBlock::Thinking {
                    thinking: block.thinking.unwrap_or_default(),
                    signature: block.signature.ok_or(RemoteModelError::InvalidResponse)?,
                }),
                BlockKind::RedactedThinking => replay.push(RequestBlock::RedactedThinking {
                    data: block.data.ok_or(RemoteModelError::InvalidResponse)?,
                }),
                BlockKind::ToolUse => {
                    let id = block.id.ok_or(RemoteModelError::InvalidResponse)?;
                    let name = block.name.ok_or(RemoteModelError::InvalidResponse)?;
                    let input = block.input.ok_or(RemoteModelError::InvalidResponse)?;
                    tool_calls.push(NativeToolCall {
                        id: id.clone(),
                        kind: NativeToolCallKind::Function,
                        function: NativeFunctionCall {
                            name: name.clone(),
                            arguments: input.get().to_owned(),
                        },
                    });
                    replay.push(RequestBlock::ToolUse { id, name, input });
                }
                BlockKind::Other => {}
            }
        }
        Ok((
            NativeAssistantOutput {
                content: Some(content),
                tool_calls,
                cut_short: response.stop_reason == Some(StopReason::MaxTokens),
                ..NativeAssistantOutput::default()
            },
            Some(Replay::Anthropic(replay)),
        ))
    }
}

/// The calibrated judge's request shape: one answer in a strict JSON schema, through OpenAI's
/// chat completions.
#[cfg(test)]
mod judge {
    use serde::{Deserialize, Serialize};
    use serde_json::value::RawValue;

    #[derive(Serialize)]
    pub(super) struct StructuredRequest<'a> {
        pub(super) model: &'a str,
        pub(super) messages: [PlainMessage<'a>; 2],
        pub(super) response_format: ResponseFormat<'a>,
    }

    #[derive(Serialize)]
    pub(super) struct PlainMessage<'a> {
        pub(super) role: &'static str,
        pub(super) content: &'a str,
    }

    #[derive(Serialize)]
    pub(super) struct ResponseFormat<'a> {
        #[serde(rename = "type")]
        pub(super) kind: &'static str,
        pub(super) json_schema: JsonSchemaFormat<'a>,
    }

    #[derive(Serialize)]
    pub(super) struct JsonSchemaFormat<'a> {
        pub(super) name: &'a str,
        pub(super) strict: bool,
        pub(super) schema: &'a RawValue,
    }

    #[derive(Deserialize)]
    pub(super) struct CompletionResponse {
        pub(super) choices: Vec<CompletionChoice>,
    }

    #[derive(Deserialize)]
    pub(super) struct CompletionChoice {
        pub(super) message: CompletionMessage,
    }

    #[derive(Deserialize)]
    pub(super) struct CompletionMessage {
        pub(super) content: Option<String>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_model::{NativeFunctionCall, NativeToolCall, NativeToolCallKind};

    fn conversation() -> Vec<NativeChatMessage> {
        vec![
            NativeChatMessage::System {
                content: "You are Effortline.".into(),
            },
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
                        arguments: r#"{"request":{"kind":"activities"}}"#.into(),
                    },
                }],
            },
            NativeChatMessage::Tool {
                tool_call_id: "call_1".into(),
                content: r#"{"count":3}"#.into(),
            },
        ]
    }

    fn tools() -> Vec<ChatTool> {
        serde_json::from_str(&crate::chat_tools::tools_json()).unwrap()
    }

    #[test]
    fn every_offered_model_is_named_the_same_way_in_settings_and_by_its_provider() {
        for model in RemoteModelId::ALL {
            assert_eq!(
                serde_json::to_value(model).unwrap(),
                model.api_id(),
                "{model:?}"
            );
        }
        for provider in Provider::ALL {
            assert_eq!(
                RemoteModelId::ALL
                    .iter()
                    .filter(|model| model.provider() == provider)
                    .count(),
                3,
                "three models for {}",
                provider.name()
            );
        }
    }

    #[test]
    fn an_openai_turn_stores_nothing_and_sends_its_reasoning_back_with_the_tool_results() {
        let (first, replay) = openai::output(
            r#"{"id":"resp_1","status":"completed","output":[{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"},{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_training_data","arguments":"{\"request\":{\"kind\":\"activities\"}}","status":"completed"}]}"#,
        )
        .unwrap();
        assert_eq!(first.tool_calls[0].id, "call_1");
        assert!(!first.cut_short);
        let replays = HashMap::from([("call_1".to_owned(), replay.unwrap())]);
        let body = openai::request(
            "gpt-6.1-sol",
            &conversation(),
            &tools(),
            ToolUse::ReplyOnly,
            &replays,
        )
        .unwrap();
        let request: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(request["store"], false);
        assert_eq!(request["instructions"], "You are Effortline.");
        assert_eq!(request["tool_choice"], "none");
        assert_eq!(request["tools"][0]["name"], "read_training_data");
        assert_eq!(request["tools"][0]["strict"], true);
        assert_eq!(request["tools"][1]["name"], "search_chat_history");
        assert_eq!(request["tools"][1]["strict"], false);
        let kinds: Vec<&str> = request["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "message",
                "reasoning",
                "function_call",
                "function_call_output"
            ]
        );
        assert_eq!(request["input"][1]["encrypted_content"], "opaque");
        assert_eq!(request["input"][3]["call_id"], "call_1");

        let (reply, _) = openai::output(
            r#"{"status":"incomplete","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"You ran 12 km.","annotations":[]}]}]}"#,
        )
        .unwrap();
        assert_eq!(reply.content.as_deref(), Some("You ran 12 km."));
        assert!(reply.cut_short, "an incomplete response ran out of room");
    }

    #[test]
    fn an_anthropic_turn_sends_its_thinking_back_and_groups_tool_results_as_the_user() {
        let (first, replay) = anthropic::output(
            r#"{"id":"msg_1","type":"message","role":"assistant","stop_reason":"tool_use","content":[{"type":"thinking","thinking":"Read the runs.","signature":"sig"},{"type":"tool_use","id":"call_1","name":"read_training_data","input":{"request":{"kind":"activities"}}}]}"#,
        )
        .unwrap();
        assert_eq!(
            first.tool_calls[0].function.arguments,
            r#"{"request":{"kind":"activities"}}"#
        );
        let replays = HashMap::from([("call_1".to_owned(), replay.unwrap())]);
        let body = anthropic::request(
            "claude-sonnet-5-5",
            &conversation(),
            &tools(),
            ToolUse::Allowed,
            &replays,
        )
        .unwrap();
        let request: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(request["system"], "You are Effortline.");
        assert_eq!(request["tool_choice"]["type"], "auto");
        assert!(request["tools"][0]["input_schema"].is_object());
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["type"], "thinking");
        assert_eq!(messages[1]["content"][0]["signature"], "sig");
        assert_eq!(messages[1]["content"][1]["type"], "tool_use");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_1");

        let (reply, _) = anthropic::output(
            r#"{"stop_reason":"max_tokens","content":[{"type":"text","text":"You ran 12 km."}]}"#,
        )
        .unwrap();
        assert_eq!(reply.content.as_deref(), Some("You ran 12 km."));
        assert!(reply.cut_short);
    }

    #[test]
    fn a_decision_asks_each_provider_for_a_constrained_answer_at_low_effort() {
        let decision = crate::decision::reply_gate(Some("You ran 12 km."), "thanks");
        let schema = RawValue::from_string(decision.schema.into()).unwrap();
        let openai: serde_json::Value = serde_json::from_str(
            &openai::decision_request("gpt-6.1-terra", &decision, &schema, false).unwrap(),
        )
        .unwrap();
        assert_eq!(openai["text"]["format"]["type"], "json_schema");
        assert_eq!(openai["text"]["format"]["strict"], true);
        assert_eq!(openai["reasoning"]["effort"], "none");
        // GPT-6.1 Sol rejects "none", which left the gate erroring and every "thanks" answered.
        assert!(RemoteModelId::Gpt61Sol.requires_reasoning());
        assert!(!RemoteModelId::Gpt61Terra.requires_reasoning());
        let sol: serde_json::Value = serde_json::from_str(
            &openai::decision_request("gpt-6.1-sol", &decision, &schema, true).unwrap(),
        )
        .unwrap();
        assert_eq!(sol["reasoning"]["effort"], "low");
        assert_eq!(openai["store"], false);
        assert_eq!(openai["input"][0]["role"], "user");
        let anthropic: serde_json::Value = serde_json::from_str(
            &anthropic::decision_request("claude-sonnet-5-5", &decision, &schema).unwrap(),
        )
        .unwrap();
        assert_eq!(anthropic["output_config"]["format"]["type"], "json_schema");
        assert_eq!(anthropic["output_config"]["effort"], "low");
        assert!(anthropic["system"]
            .as_str()
            .unwrap()
            .contains("acknowledgment"));
    }

    /// Checks a real key and a bad one with each provider. It sends no athlete data.
    #[test]
    #[ignore = "opt-in: set OPENAI_API_KEY and ANTHROPIC_API_KEY; calls each models endpoint"]
    fn a_real_key_passes_the_check_and_a_bad_one_is_rejected() {
        for (provider, variable) in [
            (Provider::OpenAi, "OPENAI_API_KEY"),
            (Provider::Anthropic, "ANTHROPIC_API_KEY"),
        ] {
            let key = std::env::var(variable).unwrap_or_else(|_| panic!("set {variable}"));
            assert!(RemoteChatModel::named(key, provider, "unused")
                .check_key()
                .is_ok());
            assert!(matches!(
                RemoteChatModel::named("not-a-real-key".into(), provider, "unused").check_key(),
                Err(RemoteModelError::Status(401, _))
            ));
        }
    }
}
