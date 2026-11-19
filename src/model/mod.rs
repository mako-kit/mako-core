//! Model client contract and OpenAI-compatible implementation.

pub mod openai;
mod routing;
pub(crate) use routing::validate_model_name;
pub use routing::{ModelCandidate, ModelCapability, ModelRouting, RoutingMode};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::event::ErrorReason;
use crate::tools::ToolSpec;

pub use crate::taskmemo::{ContentBlock, ImageSource, ToolCall};

/// One message in the per-run model view. The view is reconstructed from the
/// journal on resume; it is not itself TaskMemo state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self::text("system", content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::user_text(content)
    }

    pub fn user_text(content: impl Into<String>) -> Self {
        Self::text("user", content)
    }

    pub fn user_with_content(blocks: Vec<ContentBlock>) -> Self {
        Self {
            role: "user".into(),
            content: blocks,
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn assistant(content: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".into(),
            content: content
                .map(|text| vec![ContentBlock::Text(text)])
                .unwrap_or_default(),
            tool_calls,
            tool_call_id: None,
        }
    }

    pub fn tool(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: vec![ContentBlock::Text(content.into())],
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
        }
    }

    fn text(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: vec![ContentBlock::Text(content.into())],
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// Concatenate text blocks. This is a convenience for host/tests; it does
    /// not change the wire representation, which preserves each block.
    pub fn text_content(&self) -> Option<String> {
        let mut text = String::new();
        let mut found = false;
        for block in &self.content {
            if let ContentBlock::Text(part) = block {
                text.push_str(part);
                found = true;
            }
        }
        found.then_some(text)
    }

    pub fn contains_images(&self) -> bool {
        self.content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image(_)))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelReply {
    pub text: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}

/// Provider-reported usage for one physical model request. Missing fields stay
/// unknown; zero is meaningful only when the provider explicitly reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_output_tokens: Option<u64>,
}

/// Receives cumulative provider usage snapshots during a physical request.
/// Implementations may durably persist the snapshot and reject it on failure.
pub trait ModelUsageObserver: Send {
    fn on_usage(&mut self, usage: ModelUsage, provider_usage_final: bool)
        -> Result<(), ModelError>;
}

/// Host-requested model settings for one run. Endpoint and credentials remain
/// properties of the engine's model client and cannot be overridden here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<ModelRouting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Auto,
    Low,
    Medium,
    High,
}

/// The actual provider request semantics chosen for a run. `Omitted` means no
/// reasoning-effort field is sent and the provider applies its own default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningRequest {
    Omitted,
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRunOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<ModelRouting>,
    /// `None` means the client has an opaque default model name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub requested_reasoning_effort: ReasoningEffort,
    pub reasoning_request: ReasoningRequest,
    #[serde(default)]
    pub context_profile: ModelContextProfile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelContextProfile {
    pub effective_context_tokens: u32,
    pub reserved_output_tokens: u32,
    pub estimator_id: String,
    pub safety_margin_tokens: u32,
}

impl Default for ModelContextProfile {
    fn default() -> Self {
        Self {
            effective_context_tokens: 8_192,
            reserved_output_tokens: 1_024,
            estimator_id: "compat_bytes_v1".into(),
            safety_margin_tokens: 256,
        }
    }
}

impl ModelContextProfile {
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.effective_context_tokens == 0
            || self.reserved_output_tokens >= self.effective_context_tokens
        {
            return Err(ModelError::UnsupportedParameter(
                "context profile requires effective_context_tokens > reserved_output_tokens".into(),
            ));
        }
        if self.estimator_id.trim().is_empty() {
            return Err(ModelError::UnsupportedParameter(
                "context profile estimator_id must not be empty".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenEstimate {
    pub estimated_tokens: u64,
    pub uncertainty_tokens: u64,
}

impl ModelReply {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            tool_calls: Vec::new(),
        }
    }

    pub fn calls(tool_calls: Vec<ToolCall>) -> Self {
        Self {
            text: None,
            tool_calls,
        }
    }
}

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("model returned HTTP 429; retry after {retry_after_ms} ms")]
    RateLimited { retry_after_ms: u64 },
    #[error("Auto routing stopped: {message}; attempted={attempted:?}")]
    Routing {
        reason: ErrorReason,
        status: Option<u16>,
        attempted: Vec<String>,
        message: String,
    },
    #[error("model api key is missing")]
    MissingKey,

    #[error("model request failed: {0}")]
    Request(String),

    #[error("model returned HTTP {status}: {body}")]
    Http { status: u16, body: String },

    #[error("invalid model response: {0}")]
    Protocol(String),

    #[error("model request timed out")]
    Timeout,

    #[error("model client does not support image input")]
    UnsupportedImages,

    #[error("unsupported model parameter: {0}")]
    UnsupportedParameter(String),

    #[error("provider rejected stream usage reporting: {0}")]
    UsageCapability(String),

    #[error("image was not resolved before reaching the model client")]
    UnresolvedImage,

    #[error("images are only allowed in user messages, got role `{0}`")]
    ImageInNonUserMessage(String),
}

impl ModelError {
    pub fn reason(&self) -> ErrorReason {
        match self {
            Self::Routing { reason, .. } => *reason,
            Self::RateLimited { .. } => ErrorReason::RateLimited,
            Self::MissingKey => ErrorReason::MissingKey,
            Self::Timeout => ErrorReason::Timeout,
            Self::Http { status, body } => classify_http(*status, body),
            Self::Request(message) => classify_transport(message),
            Self::UnsupportedParameter(_) | Self::UsageCapability(_) => {
                ErrorReason::UnsupportedParam
            }
            Self::Protocol(_)
            | Self::UnsupportedImages
            | Self::UnresolvedImage
            | Self::ImageInNonUserMessage(_) => ErrorReason::Internal,
        }
    }

    pub fn retryable(&self) -> bool {
        self.reason().retryable()
    }

    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::Routing { status, .. } => *status,
            Self::RateLimited { .. } => Some(429),
            Self::Http { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Fallback repairs a broken stream protocol, not endpoint availability.
    /// Transient failures need a later caller retry, not an immediate second
    /// billable request. Capability and other HTTP errors stay authoritative.
    pub fn allows_stream_fallback(&self) -> bool {
        match self {
            Self::Protocol(_) | Self::Request(_) => !self.retryable(),
            Self::Http {
                status: 400 | 405 | 422 | 501,
                body,
            } => {
                let body = body.to_ascii_lowercase();
                body.contains("stream") && !is_context_overflow(&body)
            }
            _ => false,
        }
    }
}

fn classify_http(status: u16, body: &str) -> ErrorReason {
    // Narrow model-scoped denial confirmed by the host. Never infer an auth
    // exception from substring matching or from an unknown 403 response.
    if status == 403
        && serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .is_some_and(|value| {
                value.pointer("/error/message").and_then(|v| v.as_str())
                    == Some("This model is not available in your region.")
                    && value.pointer("/error/code").and_then(|v| v.as_u64()) == Some(403)
            })
    {
        return ErrorReason::ModelUnavailable;
    }
    let body = body.to_ascii_lowercase();
    match status {
        401 | 403 => ErrorReason::AuthFailed,
        429 => ErrorReason::RateLimited,
        502 | 503 => ErrorReason::EndpointUnreachable,
        504 => ErrorReason::Timeout,
        404 if body.contains("model") => ErrorReason::ModelNotFound,
        408 => ErrorReason::Timeout,
        _ if is_context_overflow(&body) => ErrorReason::ContextLengthExceeded,
        400 if body.contains("unsupported")
            || body.contains("unknown parameter")
            || body.contains("unrecognized") =>
        {
            ErrorReason::UnsupportedParam
        }
        _ => ErrorReason::Internal,
    }
}

fn is_context_overflow(body: &str) -> bool {
    body.contains("context_length_exceeded")
        || body.contains("maximum context length")
        || body.contains("context length")
        || body.contains("too many tokens")
}

fn classify_transport(message: &str) -> ErrorReason {
    let message = message.to_ascii_lowercase();
    if message.contains("dns")
        || message.contains("resolve")
        || message.contains("connect")
        || message.contains("connection")
        || message.contains("tls")
        || message.contains("certificate")
        || message.contains("unreachable")
        || message.contains("error sending request")
    {
        ErrorReason::EndpointUnreachable
    } else {
        ErrorReason::Internal
    }
}

/// Receives streamed assistant text as it arrives. The engine passes a sink
/// into `chat_stream`; the client pushes each text slice via `on_text`. Only
/// assistant text is streamed — tool call argument fragments are accumulated
/// internally by the client and never surface as deltas.
pub trait DeltaSink: Send {
    fn on_text(&mut self, delta: &str);
}

#[async_trait::async_trait]
pub trait ModelClient: Send + Sync {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError>;

    /// Resolve and validate requested run settings before the run is appended
    /// to the journal. Existing clients accept only their opaque defaults;
    /// clients that support overrides must opt in explicitly.
    fn resolve_run_options(&self, options: &RunOptions) -> Result<ResolvedRunOptions, ModelError> {
        if options.routing.is_some() {
            return Err(ModelError::UnsupportedParameter(
                "routing is not supported by this model client".into(),
            ));
        }
        if options.model.is_some() {
            return Err(ModelError::UnsupportedParameter(
                "model override is not supported by this model client".into(),
            ));
        }
        let effort = options.reasoning_effort.unwrap_or(ReasoningEffort::Auto);
        if effort != ReasoningEffort::Auto {
            return Err(ModelError::UnsupportedParameter(
                "reasoning_effort is not supported by this model client".into(),
            ));
        }
        Ok(ResolvedRunOptions {
            routing: None,
            model: None,
            requested_reasoning_effort: effort,
            reasoning_request: ReasoningRequest::Omitted,
            context_profile: ModelContextProfile::default(),
        })
    }

    /// Revalidate persisted settings on resume without replacing them with
    /// current defaults. This catches incompatible adapters and inconsistent
    /// journal values before transport.
    fn validate_resolved_run_options(
        &self,
        options: &ResolvedRunOptions,
    ) -> Result<(), ModelError> {
        options.context_profile.validate()?;
        let resolved = self.resolve_run_options(&RunOptions {
            routing: options.routing.clone(),
            model: options.model.clone(),
            reasoning_effort: Some(options.requested_reasoning_effort),
        })?;
        if resolved.model != options.model
            || resolved.requested_reasoning_effort != options.requested_reasoning_effort
            || resolved.reasoning_request != options.reasoning_request
        {
            return Err(ModelError::UnsupportedParameter(
                "persisted run options are incompatible with this model client".into(),
            ));
        }
        Ok(())
    }

    /// Options-aware request entry point used by the engine. The default is
    /// compatible with existing clients because non-default options are
    /// rejected by `resolve_run_options` before this method can be called.
    async fn chat_with_options(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        _options: &ResolvedRunOptions,
    ) -> Result<ModelReply, ModelError> {
        self.chat(messages, tools).await
    }

    /// Observer-aware request entry point. The default preserves existing
    /// custom clients by delegating to their options-aware implementation.
    async fn chat_with_usage(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        options: &ResolvedRunOptions,
        _observer: &mut dyn ModelUsageObserver,
    ) -> Result<ModelReply, ModelError> {
        self.chat_with_options(messages, tools, options).await
    }

    fn estimate_request(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        _options: &ResolvedRunOptions,
    ) -> Result<TokenEstimate, ModelError> {
        let mut bytes = serde_json::to_vec(messages)
            .map_err(|err| ModelError::Protocol(err.to_string()))?
            .len() as u64;
        bytes += serde_json::to_vec(tools)
            .map_err(|err| ModelError::Protocol(err.to_string()))?
            .len() as u64;
        bytes += (messages.len() as u64) * 32;
        bytes += messages
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| matches!(block, ContentBlock::Image(_)))
            .count() as u64
            * 4_096;
        Ok(TokenEstimate {
            estimated_tokens: bytes,
            uncertainty_tokens: bytes / 10,
        })
    }

    /// Streaming variant: push text deltas to `sink` as they arrive and return
    /// the fully accumulated reply (text + tool_calls) once the stream ends.
    ///
    /// The default implementation falls back to the non-streaming `chat` and
    /// emits the whole text as a single delta, so existing clients and test
    /// doubles keep working without change. A client that breaks mid-stream
    /// (so tool-call arguments are an incomplete JSON fragment) MUST return an
    /// error rather than a reply with partial arguments; the engine then
    /// retries non-streaming. See v6 design §1.
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        sink: &mut dyn DeltaSink,
    ) -> Result<ModelReply, ModelError> {
        let reply = self.chat(messages, tools).await?;
        if let Some(text) = &reply.text {
            if !text.is_empty() {
                sink.on_text(text);
            }
        }
        Ok(reply)
    }

    async fn chat_stream_with_options(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        sink: &mut dyn DeltaSink,
        _options: &ResolvedRunOptions,
    ) -> Result<ModelReply, ModelError> {
        self.chat_stream(messages, tools, sink).await
    }

    /// Streaming observer-aware entry point. Text and usage are independent:
    /// providers may report usage in a final chunk with no choices or text.
    async fn chat_stream_with_usage(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        sink: &mut dyn DeltaSink,
        options: &ResolvedRunOptions,
        _observer: &mut dyn ModelUsageObserver,
    ) -> Result<ModelReply, ModelError> {
        self.chat_stream_with_options(messages, tools, sink, options)
            .await
    }

    /// Whether this client supports true incremental streaming. When false the
    /// engine does not take the streaming path (the default `chat_stream` would
    /// only emit one lump delta, which adds a spurious StreamReset on no
    /// benefit). OpenAiClient returns true.
    fn supports_streaming(&self) -> bool {
        false
    }

    /// Whether this client can carry image blocks. The engine always resolves
    /// Blob references before calling `chat`; clients decide whether to accept
    /// the resulting image URLs.
    fn supports_images(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_key_maps_to_missing_key() {
        let err = ModelError::MissingKey;
        assert_eq!(err.reason(), ErrorReason::MissingKey);
        assert!(!err.retryable());
        assert_eq!(err.http_status(), None);
    }

    #[test]
    fn http_401_and_403_map_to_auth_failed() {
        for status in [401, 403] {
            let err = ModelError::Http {
                status,
                body: "invalid token".into(),
            };
            assert_eq!(err.reason(), ErrorReason::AuthFailed);
            assert!(!err.retryable());
            assert_eq!(err.http_status(), Some(status));
        }
    }

    #[test]
    fn http_429_maps_to_rate_limited() {
        let err = ModelError::Http {
            status: 429,
            body: "slow down".into(),
        };
        assert_eq!(err.reason(), ErrorReason::RateLimited);
        assert!(err.retryable());
        assert_eq!(err.http_status(), Some(429));
    }

    #[test]
    fn transport_resolution_failure_maps_to_endpoint_unreachable() {
        let err = ModelError::Request("dns error: failed to resolve host".into());
        assert_eq!(err.reason(), ErrorReason::EndpointUnreachable);
        assert!(err.retryable());
    }

    #[test]
    fn http_404_naming_a_model_maps_to_model_not_found() {
        let err = ModelError::Http {
            status: 404,
            body: "The model `gpt-9` does not exist".into(),
        };
        assert_eq!(err.reason(), ErrorReason::ModelNotFound);
        assert!(!err.retryable());
    }

    #[test]
    fn unsupported_parameter_maps_and_keeps_the_name_in_message() {
        let err = ModelError::Http {
            status: 400,
            body: r#"{"error":{"message":"Unsupported parameter: 'temperature'"}}"#.into(),
        };
        assert_eq!(err.reason(), ErrorReason::UnsupportedParam);
        assert!(!err.retryable());
        assert!(err.to_string().contains("temperature"));
    }

    #[test]
    fn context_overflow_maps_to_context_length_exceeded() {
        let err = ModelError::Http {
            status: 400,
            body: r#"{"error":{"code":"context_length_exceeded"}}"#.into(),
        };
        assert_eq!(err.reason(), ErrorReason::ContextLengthExceeded);
        assert!(!err.retryable());
    }

    #[test]
    fn stream_fallback_only_repairs_protocol_or_explicit_stream_rejection() {
        for (status, body, fallback) in [
            (400, "unsupported stream", true),
            (405, "stream not supported", true),
            (422, "stream not supported", true),
            (501, "stream not implemented", true),
            (400, "stream MAXIMUM CONTEXT LENGTH exceeded", false),
            (400, "unsupported temperature", false),
            (401, "invalid key", false),
            (429, "stream rate limit", false),
            (502, "stream unavailable", false),
            (503, "no_available_channel", false),
            (504, "stream timeout", false),
        ] {
            assert_eq!(
                ModelError::Http {
                    status,
                    body: body.into()
                }
                .allows_stream_fallback(),
                fallback
            );
        }
        assert!(ModelError::Protocol("broken stream".into()).allows_stream_fallback());
        assert!(!ModelError::Request("connection refused".into()).allows_stream_fallback());
        assert!(!ModelError::Timeout.allows_stream_fallback());
        assert!(!ModelError::UnsupportedImages.allows_stream_fallback());
    }

    #[test]
    fn timeout_maps_to_timeout() {
        let err = ModelError::Timeout;
        assert_eq!(err.reason(), ErrorReason::Timeout);
        assert!(err.retryable());
    }

    #[test]
    fn protocol_error_maps_to_internal() {
        let err = ModelError::Protocol("bad json".into());
        assert_eq!(err.reason(), ErrorReason::Internal);
        assert!(!err.retryable());
    }

    #[test]
    fn retryable_is_exactly_the_three_transient_reasons() {
        for reason in [
            ErrorReason::RateLimited,
            ErrorReason::EndpointUnreachable,
            ErrorReason::Timeout,
        ] {
            assert!(reason.retryable(), "{reason:?} should retry");
        }
        for reason in [
            ErrorReason::MissingKey,
            ErrorReason::AuthFailed,
            ErrorReason::ModelNotFound,
            ErrorReason::ModelUnavailable,
            ErrorReason::UnsupportedParam,
            ErrorReason::ContextLengthExceeded,
            ErrorReason::Cancelled,
            ErrorReason::WorkerMissing,
            ErrorReason::ToolFailed,
            ErrorReason::Internal,
        ] {
            assert!(!reason.retryable(), "{reason:?} should not retry");
        }
    }
}
