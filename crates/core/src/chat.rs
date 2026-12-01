use crate::usage::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Selected reasoning effort for a run. Ordered weakest → strongest.
/// Mirrors the levels models.dev declares in `reasoning_options` (the same
/// source opencode uses): `off/minimal/low/medium/high/xhigh/max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningLevel {
    #[default]
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningLevel {
    pub const ALL: [ReasoningLevel; 7] = [
        ReasoningLevel::Off,
        ReasoningLevel::Minimal,
        ReasoningLevel::Low,
        ReasoningLevel::Medium,
        ReasoningLevel::High,
        ReasoningLevel::XHigh,
        ReasoningLevel::Max,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Parse a models.dev `reasoning_options` effort value (or TOML string).
    pub fn parse_effort(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Self::Off,
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" | "x-high" => Self::XHigh,
            "max" | "maximum" => Self::Max,
            _ => return None,
        })
    }

    /// Clamp to the closest supported level: the smallest allowed level at
    /// or above `self`, or the largest allowed one when none exists.
    /// `allowed = None` means "no declared limit" → unchanged.
    pub fn clamp_to(self, allowed: Option<&[ReasoningLevel]>) -> ReasoningLevel {
        let Some(allowed) = allowed else {
            return self;
        };
        if allowed.contains(&self) {
            return self;
        }
        if let Some(next) = allowed.iter().copied().find(|l| *l > self) {
            return next;
        }
        allowed.iter().copied().max().unwrap_or(ReasoningLevel::Off)
    }
}

impl fmt::Display for ReasoningLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Neutral tool definition handed to adapters; each provider maps it
/// to its wire format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object describing arguments.
    pub parameters: Value,
}

/// A tool invocation requested by the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// Why the model stopped generating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    Length,
    Refusal,
    Error,
    Other,
}

impl StopReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::ToolUse => "tool_use",
            Self::Length => "length",
            Self::Refusal => "refusal",
            Self::Error => "error",
            Self::Other => "other",
        }
    }
}

/// One message in a provider-neutral conversation.
///
/// `provider_state` carries opaque adapter continuation data (e.g. raw
/// Anthropic content blocks including thinking signatures) so adapters can
/// round-trip their own formats without leaking details into the core.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    pub tool_calls: Vec<ToolCallRequest>,
    pub tool_call_id: Option<String>,
    /// Name of the invoked function (Gemini's `functionResponse.name`
    /// requires it; OpenAI/Anthropic key off the id alone).
    #[serde(default)]
    pub tool_name: Option<String>,
    pub is_error: bool,
    /// Adapter-specific raw assistant blocks from the previous turn, echoed
    /// back verbatim on the next request. This is the *history* side of the
    /// pair: Anthropic thinking signatures, Gemini thought parts and similar
    /// unparseable state live here (wire fidelity invariant).
    pub provider_state: Option<Value>,
}

impl Default for ChatMessage {
    fn default() -> Self {
        Self {
            role: Role::User,
            content: String::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            provider_state: None,
        }
    }
}

impl ChatMessage {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: text.into(),
            ..Default::default()
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: text.into(),
            ..Default::default()
        }
    }

    pub fn assistant_with_tool_calls(
        text: impl Into<String>,
        calls: Vec<ToolCallRequest>,
        provider_state: Option<Value>,
    ) -> Self {
        Self {
            role: Role::Assistant,
            content: text.into(),
            tool_calls: calls,
            provider_state,
            ..Default::default()
        }
    }

    pub fn tool_result(id: &str, text: impl Into<String>, is_error: bool) -> Self {
        Self {
            role: Role::Tool,
            content: text.into(),
            tool_call_id: Some(id.to_string()),
            tool_name: None,
            is_error,
            ..Default::default()
        }
    }

    /// Tool result carrying the invoked function name (needed by Gemini).
    pub fn named_tool_result(
        id: &str,
        name: &str,
        text: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: text.into(),
            tool_call_id: Some(id.to_string()),
            tool_name: Some(name.to_string()),
            is_error,
            ..Default::default()
        }
    }
}

/// Request for one completion turn.
///
/// `Serialize`/`Deserialize` exist for the arena's internal LLM proxy: the
/// worker sends exactly this document over the Unix socket and the backend
/// hands it to the native provider adapter unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub reasoning: ReasoningLevel,
    pub max_tokens: u32,
    /// Explicit thinking budget in tokens when the model declares one
    /// (models.dev `reasoning_options.budget_tokens`); adapters otherwise
    /// derive it from the reasoning level constants.
    pub thinking_budget: Option<u32>,
    /// Ask the adapter to use prompt caching when supported.
    /// Adapters must degrade gracefully when it is not.
    pub enable_prompt_cache: bool,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, system: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            system: system.into(),
            messages: Vec::new(),
            tools: Vec::new(),
            reasoning: ReasoningLevel::Off,
            max_tokens: 16_384,
            thinking_budget: None,
            enable_prompt_cache: true,
        }
    }

    pub fn with_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_messages(mut self, messages: Vec<ChatMessage>) -> Self {
        self.messages = messages;
        self
    }

    pub fn with_reasoning(mut self, level: ReasoningLevel) -> Self {
        self.reasoning = level;
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Set the explicit thinking budget (tokens) for this request.
    pub fn with_thinking_budget(mut self, budget: Option<u32>) -> Self {
        self.thinking_budget = budget;
        self
    }

    pub fn with_prompt_cache(mut self, enabled: bool) -> Self {
        self.enable_prompt_cache = enabled;
        self
    }

    /// Convenience for building a single-shot stream from a complete
    /// response (the default `chat_stream` implementation).
    pub fn completed_stream(
        response: ChatResponse,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = crate::Result<ChatStreamItem>> + Send>> {
        Box::pin(futures::stream::once(async move {
            Ok(ChatStreamItem::Completed(response))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_keeps_supported_levels() {
        let allowed = [
            ReasoningLevel::Off,
            ReasoningLevel::High,
            ReasoningLevel::Max,
        ];
        assert_eq!(
            ReasoningLevel::Off.clamp_to(Some(&allowed)),
            ReasoningLevel::Off
        );
        assert_eq!(
            ReasoningLevel::High.clamp_to(Some(&allowed)),
            ReasoningLevel::High
        );
        assert_eq!(
            ReasoningLevel::Max.clamp_to(Some(&allowed)),
            ReasoningLevel::Max
        );
    }

    #[test]
    fn clamp_raises_to_next_supported_level() {
        // Model supports only high/max (e.g. deepseek-v4-flash): off/low/medium
        // all clamp up to high.
        let allowed = [ReasoningLevel::High, ReasoningLevel::Max];
        assert_eq!(
            ReasoningLevel::Off.clamp_to(Some(&allowed)),
            ReasoningLevel::High
        );
        assert_eq!(
            ReasoningLevel::Medium.clamp_to(Some(&allowed)),
            ReasoningLevel::High
        );
    }

    #[test]
    fn clamp_lowers_over_requests() {
        // Model caps at high (e.g. mistral-small-4: none/high): max → high.
        let allowed = [ReasoningLevel::Off, ReasoningLevel::High];
        assert_eq!(
            ReasoningLevel::Max.clamp_to(Some(&allowed)),
            ReasoningLevel::High
        );
    }

    #[test]
    fn clamp_ignores_unknown_declarations() {
        assert_eq!(ReasoningLevel::High.clamp_to(None), ReasoningLevel::High);
    }

    #[test]
    fn parses_catalog_effort_names() {
        assert_eq!(
            ReasoningLevel::parse_effort("none"),
            Some(ReasoningLevel::Off)
        );
        assert_eq!(
            ReasoningLevel::parse_effort("xhigh"),
            Some(ReasoningLevel::XHigh)
        );
        assert_eq!(
            ReasoningLevel::parse_effort("max"),
            Some(ReasoningLevel::Max)
        );
        assert_eq!(ReasoningLevel::parse_effort("turbo"), None);
    }

    fn request_with_provider_state() -> ChatRequest {
        let tool_call = ToolCallRequest {
            id: "call_1".into(),
            name: "write_file".into(),
            arguments: serde_json::json!({"path": "app/page.tsx", "content": "<main/>"}),
        };
        ChatRequest {
            model: "gpt-5.5".into(),
            system: "You are a precise static-site engineer.".into(),
            messages: vec![
                ChatMessage::user("Build the site."),
                ChatMessage::assistant_with_tool_calls(
                    "writing",
                    vec![tool_call],
                    Some(serde_json::json!({
                        "provider": "anthropic",
                        "content": [{"type": "thinking", "signature": "sig-123"}],
                    })),
                ),
                ChatMessage::named_tool_result("call_1", "write_file", "ok", false),
            ],
            tools: vec![ToolSpec {
                name: "write_file".into(),
                description: "Write one file.".into(),
                parameters: serde_json::json!({"type": "object"}),
            }],
            reasoning: ReasoningLevel::High,
            max_tokens: 16_384,
            thinking_budget: Some(8_192),
            enable_prompt_cache: true,
        }
    }

    #[test]
    fn chat_request_round_trips_json_with_tools_and_provider_state() {
        let request = request_with_provider_state();
        let json = serde_json::to_string(&request).unwrap();
        let decoded: ChatRequest = serde_json::from_str(&json).unwrap();

        assert_eq!(decoded.model, request.model);
        assert_eq!(decoded.system, request.system);
        assert_eq!(decoded.reasoning, ReasoningLevel::High);
        assert_eq!(decoded.max_tokens, 16_384);
        assert_eq!(decoded.thinking_budget, Some(8_192));
        assert_eq!(decoded.messages.len(), 3);
        assert_eq!(decoded.messages[1].tool_calls.len(), 1);
        assert_eq!(decoded.messages[1].tool_calls[0].name, "write_file");
        assert_eq!(
            decoded.messages[1].provider_state,
            request.messages[1].provider_state
        );
        assert_eq!(decoded.messages[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(decoded.tools[0].name, "write_file");
    }

    #[test]
    fn chat_response_round_trips_json_with_raw_state_usage_and_stop_reason() {
        let response = ChatResponse {
            text: "done".into(),
            thinking: Some("considered the layout".into()),
            tool_calls: vec![ToolCallRequest {
                id: "call_2".into(),
                name: "run_command".into(),
                arguments: serde_json::json!({"argv": ["node", "-v"]}),
            }],
            usage: Usage {
                input_tokens: 120_000,
                output_tokens: 18_000,
                reasoning_tokens: Some(2_000),
                cache_read_tokens: Some(40_000),
                cache_write_tokens: None,
            },
            stop_reason: StopReason::ToolUse,
            raw_assistant_message: Some(serde_json::json!({
                "role": "assistant",
                "content": [{"type": "text", "text": "done"}],
                "signature": "sig-456",
            })),
            warnings: vec!["provider retried once".into()],
            duration_ms: 1_234,
        };
        let json = serde_json::to_string(&response).unwrap();
        let decoded: ChatResponse = serde_json::from_str(&json).unwrap();

        assert_eq!(decoded.text, response.text);
        assert_eq!(decoded.thinking, response.thinking);
        assert_eq!(decoded.tool_calls.len(), 1);
        assert_eq!(decoded.tool_calls[0].name, "run_command");
        assert_eq!(decoded.usage, response.usage);
        assert_eq!(decoded.stop_reason, StopReason::ToolUse);
        assert_eq!(
            decoded.raw_assistant_message,
            response.raw_assistant_message
        );
        assert_eq!(decoded.warnings, response.warnings);
        assert_eq!(decoded.duration_ms, response.duration_ms);
    }
}

/// One incremental piece of a streamed completion (UI-facing only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatDelta {
    Text(String),
    Thinking(String),
}

/// Boxed stream of streaming items (delta…, then exactly one `Completed`).
pub type ChatStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = crate::Result<ChatStreamItem>> + Send>>;

/// One item of a streaming chat exchange. Every stream terminates with
/// exactly one [`ChatStreamItem::Completed`] carrying the fully assembled
/// response — identical to what the non-streaming path returns.
#[derive(Debug, Clone)]
pub enum ChatStreamItem {
    Delta(ChatDelta),
    Completed(ChatResponse),
}

/// Response for one completion turn.
///
/// Serialized by the arena proxy and deserialized by the worker's
/// `RemoteProvider`. `raw_assistant_message` and the history-side
/// `ChatMessage::provider_state` must survive this round-trip verbatim so
/// signed/opaque provider blocks keep their wire fidelity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatResponse {
    pub text: String,
    /// Chain-of-thought / reasoning summary if the provider exposes one.
    pub thinking: Option<String>,
    pub tool_calls: Vec<ToolCallRequest>,
    pub usage: Usage,
    pub stop_reason: StopReason,
    /// Adapter-specific raw assistant payload to be echoed back in history.
    /// This is the *response* side of the pair with
    /// [`ChatMessage::provider_state`]: the agent copies it into the
    /// assistant history message unchanged, so signed/opaque blocks survive
    /// round-trips.
    pub raw_assistant_message: Option<Value>,
    /// Non-fatal issues detected by the adapter (retries, fallbacks).
    pub warnings: Vec<String>,
    pub duration_ms: u64,
}
