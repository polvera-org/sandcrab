use base64::{Engine as _, engine::general_purpose};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

pub const SERVER_LABEL: &str = "sandcrab";
/// The model name that means "the model this server was started with", listed by `/v1/models`.
pub const DEFAULT_MODEL_ALIAS: &str = crate::names::NAME;
/// The same alias by the agent's name in 0.4.x, still accepted (not listed) during 0.5.x.
pub const OLD_MODEL_ALIAS: &str = crate::names::OLD_NAME;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorType {
    InvalidRequestError,
    AuthenticationError,
    NotFoundError,
    ConflictError,
    ServerError,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorDetail {
    pub message: String,
    #[serde(rename = "type")]
    pub kind: ErrorType,
    pub param: Option<String>,
    pub code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApiErrorBody {
    pub error: ErrorDetail,
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub body: ApiErrorBody,
}

impl ApiError {
    pub fn new(
        kind: ErrorType,
        message: impl Into<String>,
        param: Option<String>,
        code: Option<String>,
    ) -> Self {
        let status = match kind {
            ErrorType::InvalidRequestError => 400,
            ErrorType::AuthenticationError => 401,
            ErrorType::NotFoundError => 404,
            ErrorType::ConflictError => 409,
            ErrorType::ServerError => 500,
        };
        Self {
            status,
            body: ApiErrorBody {
                error: ErrorDetail {
                    message: message.into(),
                    kind,
                    param,
                    code,
                },
            },
        }
    }

    pub fn invalid(param: &str, message: impl Into<String>) -> Self {
        Self::new(
            ErrorType::InvalidRequestError,
            message,
            Some(param.into()),
            None,
        )
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.body.error.message)
    }
}

impl std::error::Error for ApiError {}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateResponseRequest {
    pub model: Option<String>,
    pub input: Option<ResponseInput>,
    pub instructions: Option<String>,
    pub previous_response_id: Option<String>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub background: bool,
    pub store: Option<bool>,
    #[serde(default)]
    pub tools: Vec<ToolParam>,
    pub tool_choice: Option<String>,
    pub parallel_tool_calls: Option<bool>,
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    pub reasoning: Option<ReasoningParam>,
    pub text: Option<TextParam>,
    pub truncation: Option<String>,
    pub sandcrab: Option<SandcrabParam>,
}

impl CreateResponseRequest {
    /// Deserialize and validate an HTTP request body at the wire boundary.
    pub fn parse(body: &[u8]) -> Result<Self, ApiError> {
        let request: Self = serde_json::from_slice(body).map_err(|err| {
            ApiError::new(ErrorType::InvalidRequestError, err.to_string(), None, None)
        })?;
        request.validate()?;
        Ok(request)
    }

    pub fn validate(&self) -> Result<(), ApiError> {
        for (invalid, param, message) in [
            (self.store == Some(false), "store", "store must be true"),
            (
                self.parallel_tool_calls == Some(false),
                "parallel_tool_calls",
                "parallel_tool_calls must be true",
            ),
            (
                self.tool_choice
                    .as_deref()
                    .is_some_and(|choice| choice != "auto"),
                "tool_choice",
                "tool_choice must be auto",
            ),
            (
                self.max_output_tokens == Some(0),
                "max_output_tokens",
                "max_output_tokens must be positive",
            ),
            (
                self.include
                    .iter()
                    .any(|value| value != "reasoning.encrypted_content"),
                "include",
                "only reasoning.encrypted_content can be included",
            ),
            (
                self.metadata.len() > 16,
                "metadata",
                "metadata can contain at most 16 entries",
            ),
            (
                self.truncation
                    .as_deref()
                    .is_some_and(|value| !matches!(value, "auto" | "disabled")),
                "truncation",
                "truncation must be auto or disabled",
            ),
        ] {
            if invalid {
                return Err(ApiError::invalid(param, message));
            }
        }
        let mut functions = HashSet::new();
        let mut mcp = false;
        for tool in &self.tools {
            match tool {
                ToolParam::Function {
                    name, parameters, ..
                } => {
                    if matches!(name.as_str(), "tool_search" | "tool_call") {
                        return Err(ApiError::invalid(
                            "tools",
                            format!(
                                "caller function {name} conflicts with a reserved catalog tool"
                            ),
                        ));
                    }
                    if !function_name_ok(name)
                        || sandcrab_sdk::TOOL_NAMES.contains(&name.as_str())
                        || !functions.insert(name)
                    {
                        return Err(ApiError::invalid(
                            "tools",
                            format!("invalid or duplicate function name: {name}"),
                        ));
                    }
                    // Model providers take the schema as an object schema only.
                    if parameters
                        .as_ref()
                        .is_some_and(|value| value["type"] != "object")
                    {
                        return Err(ApiError::invalid(
                            "tools",
                            "function parameters must be a JSON schema with type object",
                        ));
                    }
                }
                ToolParam::Mcp {
                    server_label,
                    require_approval,
                    ..
                } => {
                    if mcp || server_label != SERVER_LABEL || require_approval != "never" {
                        return Err(ApiError::invalid(
                            "tools",
                            "only one sandcrab MCP declaration with require_approval=never is supported",
                        ));
                    }
                    mcp = true;
                }
            }
        }
        if let Some(ResponseInput::Items(items)) = &self.input {
            for item in items {
                item.validate()?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReasoningParam {
    pub effort: Option<ReasoningEffort>,
    pub summary: Option<ReasoningSummary>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningSummary {
    Auto,
    Concise,
    Detailed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextParam {
    pub format: TextFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum TextFormat {
    Text {},
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandcrabParam {
    pub session_id: Option<String>,
    pub template: Option<String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub mounts: Vec<MountParam>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountParam {
    pub host: String,
    pub guest: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolParam {
    Function {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        parameters: Option<Value>,
        strict: Option<bool>,
    },
    Mcp {
        server_label: String,
        require_approval: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_url: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ResponseInput {
    Text(String),
    Items(Vec<InputItem>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum InputItem {
    Tagged(TaggedInputItem),
    Message(InputMessage),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaggedInputItem {
    Message(InputMessage),
    FunctionCall {
        id: Option<String>,
        status: Option<ItemStatus>,
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        id: Option<String>,
        status: Option<ItemStatus>,
        call_id: String,
        output: String,
    },
    Reasoning {
        id: String,
        status: Option<ItemStatus>,
        #[serde(default)]
        summary: Vec<SummaryPart>,
        encrypted_content: Option<String>,
    },
    McpCall {
        id: String,
        status: Option<ItemStatus>,
        name: String,
        arguments: String,
        server_label: String,
        output: Option<String>,
        error: Option<String>,
        approval_request_id: Option<()>,
        exit_code: Option<i64>,
        duration_ms: Option<u64>,
        role: Option<()>,
        content: Option<()>,
        phase: Option<()>,
    },
}

impl InputItem {
    pub(crate) fn message(&self) -> Option<&InputMessage> {
        match self {
            Self::Message(message) | Self::Tagged(TaggedInputItem::Message(message)) => {
                Some(message)
            }
            _ => None,
        }
    }

    fn validate(&self) -> Result<(), ApiError> {
        if let Some(InputMessage {
            role,
            content: MessageContent::Parts(parts),
            ..
        }) = self.message()
        {
            for part in parts {
                if let MessagePart::InputImage { image_url, .. } = part {
                    if *role == MessageRole::Assistant {
                        return Err(ApiError::invalid("input", ASSISTANT_TEXT_ONLY));
                    }
                    image_data(image_url)?;
                }
            }
        }
        match self {
            Self::Tagged(TaggedInputItem::McpCall {
                server_label,
                status,
                ..
            }) if server_label != SERVER_LABEL
                || matches!(
                    status,
                    Some(ItemStatus::InProgress | ItemStatus::Incomplete)
                ) =>
            {
                Err(ApiError::invalid(
                    "input",
                    "an echoed mcp_call must belong to sandcrab and be finished",
                ))
            }
            Self::Tagged(
                TaggedInputItem::FunctionCall { arguments, .. }
                | TaggedInputItem::McpCall { arguments, .. },
            ) => arguments_object(arguments).map(|_| ()),
            _ => Ok(()),
        }
    }
}

/// The name rule model providers share (`^[A-Za-z0-9_-]{1,64}$`), without the `mcp__`
/// prefix of the host's MCP tools (`mcp__<server>__<tool>`).
fn function_name_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        && !name.starts_with("mcp__")
}

pub(crate) const ASSISTANT_TEXT_ONLY: &str = "assistant messages can contain only text";

pub(crate) fn arguments_object(arguments: &str) -> Result<Value, ApiError> {
    match serde_json::from_str::<Value>(arguments) {
        Ok(value) if value.is_object() => Ok(value),
        _ => Err(ApiError::invalid(
            "input",
            "tool arguments must encode a JSON object",
        )),
    }
}

pub(crate) fn image_data(url: &str) -> Result<(&str, &str), ApiError> {
    let invalid = || ApiError::invalid("input", "input_image requires a base64 image data URL");
    let (header, data) = url
        .strip_prefix("data:")
        .and_then(|url| url.split_once(','))
        .ok_or_else(invalid)?;
    let mime = header.strip_suffix(";base64").ok_or_else(invalid)?;
    if !matches!(
        mime,
        "image/jpeg" | "image/png" | "image/gif" | "image/webp"
    ) || data.is_empty()
        || general_purpose::STANDARD.decode(data).is_err()
    {
        return Err(invalid());
    }
    Ok((mime, data))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputMessage {
    pub id: Option<String>,
    pub role: MessageRole,
    pub content: MessageContent,
    pub status: Option<ItemStatus>,
    pub phase: Option<MessagePhase>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagePhase {
    Commentary,
    FinalAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Assistant,
    System,
    Developer,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<MessagePart>),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageDetail {
    Auto,
    Low,
    High,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum MessagePart {
    InputText {
        text: String,
    },
    OutputText {
        text: String,
        #[serde(default)]
        annotations: Vec<Value>,
        logprobs: Option<Vec<Value>>,
    },
    InputImage {
        image_url: String,
        detail: Option<ImageDetail>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SummaryPart {
    SummaryText { text: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    InProgress,
    Completed,
    Incomplete,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseStatus {
    Queued,
    InProgress,
    Completed,
    Cancelled,
    Incomplete,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputItem {
    Message {
        id: String,
        role: &'static str,
        status: ItemStatus,
        content: Vec<OutputText>,
    },
    Reasoning {
        id: String,
        summary: Vec<SummaryPart>,
        status: ItemStatus,
    },
    FunctionCall {
        id: String,
        call_id: String,
        name: String,
        arguments: String,
        status: ItemStatus,
    },
    McpCall {
        id: String,
        server_label: &'static str,
        name: String,
        arguments: String,
        status: ItemStatus,
        output: Option<String>,
        error: Option<String>,
        approval_request_id: Option<()>,
        exit_code: Option<i64>,
        duration_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct OutputText {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub text: String,
    pub annotations: [Value; 0],
    pub logprobs: [Value; 0],
}

impl OutputText {
    pub(crate) fn new(text: String) -> Self {
        Self {
            kind: "output_text",
            text,
            annotations: [],
            logprobs: [],
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ResponseObject {
    pub id: String,
    pub object: &'static str,
    pub created_at: u64,
    pub status: ResponseStatus,
    pub background: bool,
    pub model: String,
    pub output: Vec<OutputItem>,
    pub error: Option<ResponseError>,
    pub incomplete_details: Option<IncompleteDetails>,
    pub usage: Option<ResponseUsage>,
    pub instructions: Option<String>,
    pub previous_response_id: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub max_output_tokens: Option<u32>,
    pub reasoning: ReasoningParam,
    pub text: TextParam,
    pub truncation: String,
    pub tools: Vec<ToolParam>,
    pub tool_choice: &'static str,
    pub parallel_tool_calls: bool,
    pub store: bool,
    pub temperature: f32,
    pub top_p: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResponseError {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct IncompleteDetails {
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct ResponseUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub input_tokens_details: InputTokensDetails,
    pub output_tokens_details: OutputTokensDetails,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct InputTokensDetails {
    pub cached_tokens: u64,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct OutputTokensDetails {
    pub reasoning_tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SseEvent {
    #[serde(rename = "type")]
    kind: &'static str,
    pub sequence_number: u64,
    #[serde(flatten)]
    pub payload: Value,
}

impl SseEvent {
    pub(crate) fn new(kind: &'static str, sequence_number: u64, payload: Value) -> Self {
        Self {
            kind,
            sequence_number,
            payload,
        }
    }

    pub fn event_type(&self) -> &'static str {
        self.kind
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_unsupported_requests_with_openai_errors() {
        for body in [
            json!({"unknown": 1}),
            json!({"store": false}),
            json!({"parallel_tool_calls": false}),
            json!({"tool_choice": "none"}),
            json!({"max_output_tokens": 0}),
            json!({"text": {"format": {"type": "json_object"}}}),
            json!({"include": ["unknown"]}),
            json!({"sandcrab": {"backend": "docker"}}),
            json!({"tools": [{"type":"mcp","server_label":"other","require_approval":"never"}]}),
            json!({"tools": [{"type":"mcp","server_label":"sandcrab"}]}),
            json!({"tools": [{"type":"function","name":"bash"}]}),
            json!({"tools": [{"type":"function","name":"my tool"}]}),
            json!({"tools": [{"type":"function","name":"a.b"}]}),
            json!({"tools": [{"type":"function","name":"a".repeat(65)}]}),
            json!({"tools": [{"type":"function","name":"mcp__host__tool"}]}),
            json!({"tools": [{"type":"function","name":"f","parameters":{}}]}),
            json!({"tools": [{"type":"function","name":"f","parameters":{"type":"string"}}]}),
            json!({"input": [{"role":"assistant","content":[
                {"type":"input_image","image_url":"data:image/png;base64,b2s="}
            ]}]}),
            json!({"input": [{"type":"unknown"}]}),
            json!({"input": [{"type":"mcp_call","id":"mcp_1","name":"bash","arguments":"{}","server_label":"other"}]}),
        ] {
            let error = CreateResponseRequest::parse(body.to_string().as_bytes()).unwrap_err();
            assert_eq!(error.status, 400, "{body}");
            assert_eq!(json!(error.body)["error"]["type"], "invalid_request_error");
        }
    }

    #[test]
    fn rejects_reserved_catalog_names() {
        for name in ["tool_search", "tool_call"] {
            let body = json!({"tools":[{"type":"function","name":name}]});
            let error = CreateResponseRequest::parse(body.to_string().as_bytes()).unwrap_err();
            assert_eq!(error.status, 400);
            assert!(
                json!(error.body)["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(name)
            );
        }
    }

    #[test]
    fn accepts_provider_valid_function_tools() {
        let body = json!({"tools": [
            {"type":"function","name":"get_weather-2"},
            {"type":"function","name":"a".repeat(64),"parameters":{"type":"object"}},
            {"type":"function","name":"mcp_tool","parameters":
                {"type":"object","properties":{"city":{"type":"string"}}}},
        ]});
        assert!(CreateResponseRequest::parse(body.to_string().as_bytes()).is_ok());
    }

    #[test]
    fn accepts_sdk_mcp_declaration_and_echo() {
        for url in [None, Some("https://example.test")] {
            let body = json!({
                "include": ["reasoning.encrypted_content"],
                "tools": [{"type":"mcp","server_label":"sandcrab","require_approval":"never","server_url":url}],
                "input": [{"type":"mcp_call","id":"mcp_1","name":"bash","arguments":"{}",
                    "server_label":"sandcrab","output":"ok","status":"completed","exit_code":0,
                    "duration_ms":12,"role":null,"content":null,"phase":null,"approval_request_id":null}]
            });
            assert!(CreateResponseRequest::parse(body.to_string().as_bytes()).is_ok());
        }
    }
}
