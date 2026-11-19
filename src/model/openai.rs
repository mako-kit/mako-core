//! Minimal non-streaming client for OpenAI-compatible chat completion APIs.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::model::{
    ContentBlock, ImageSource, Message, ModelClient, ModelContextProfile, ModelError, ModelReply,
    ModelUsage, ModelUsageObserver, ReasoningEffort, ReasoningRequest, ResolvedRunOptions,
    RunOptions, ToolCall,
};
use crate::tools::ToolSpec;

#[derive(Clone)]
pub struct OpenAiClient {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    timeout: Duration,
    image_support: bool,
    reasoning_effort_support: ReasoningEffortSupport,
    usage_reporting: UsageReporting,
    default_context_profile: ModelContextProfile,
    model_context_profiles: HashMap<String, ModelContextProfile>,
    default_routing: Option<super::ModelRouting>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReasoningEffortSupport {
    #[default]
    Unknown,
    Supported,
    Unsupported,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UsageReporting {
    #[default]
    Passive,
    StreamIncludeUsage,
}

impl fmt::Debug for OpenAiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiClient")
            .field("client", &self.client)
            .field("base_url", &self.base_url)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .field("image_support", &self.image_support)
            .field("reasoning_effort_support", &self.reasoning_effort_support)
            .field("usage_reporting", &self.usage_reporting)
            .finish()
    }
}

impl OpenAiClient {
    pub fn with_routing(mut self, routing: Option<super::ModelRouting>) -> Self {
        self.default_routing = routing;
        self
    }

    fn freeze_routing(
        &self,
        routing: &super::ModelRouting,
        effort: ReasoningEffort,
    ) -> Result<ResolvedRunOptions, ModelError> {
        routing.validate()?;
        let mut routing = routing.clone();
        for candidate in &mut routing.candidates {
            let profile = candidate.context_profile.get_or_insert_with(|| {
                self.model_context_profiles
                    .get(&candidate.model)
                    .unwrap_or(&self.default_context_profile)
                    .clone()
            });
            profile.validate()?;
        }
        let candidate = routing
            .eligible(false, false, effort)
            .first()
            .copied()
            .ok_or_else(|| {
                ModelError::UnsupportedParameter(
                    "routing has no candidate declaring required capabilities".into(),
                )
            })?;
        let mut resolved = self.resolve_run_options(&RunOptions {
            model: Some(candidate.model.clone()),
            reasoning_effort: None,
            routing: None,
        })?;
        resolved.requested_reasoning_effort = effort;
        resolved.reasoning_request = match effort {
            ReasoningEffort::Auto => ReasoningRequest::Omitted,
            ReasoningEffort::Low => ReasoningRequest::Low,
            ReasoningEffort::Medium => ReasoningRequest::Medium,
            ReasoningEffort::High => ReasoningRequest::High,
        };
        resolved.context_profile = candidate.context_profile.clone().unwrap();
        resolved.routing = Some(routing);
        Ok(resolved)
    }
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            timeout: Duration::from_secs(120),
            image_support: false,
            reasoning_effort_support: ReasoningEffortSupport::Unknown,
            usage_reporting: UsageReporting::Passive,
            default_context_profile: ModelContextProfile::default(),
            model_context_profiles: HashMap::new(),
            default_routing: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Explicitly opt in to sending image content. The default is off so a
    /// text-only model is never surprised by image blocks.
    pub fn with_image_support(mut self, enabled: bool) -> Self {
        self.image_support = enabled;
        self
    }

    pub fn with_reasoning_effort_support(mut self, support: ReasoningEffortSupport) -> Self {
        self.reasoning_effort_support = support;
        self
    }

    /// Explicit provider capability. Passive mode parses unsolicited usage
    /// without mutating requests; include-usage mode sends the stream option.
    pub fn with_usage_reporting(mut self, usage_reporting: UsageReporting) -> Self {
        self.usage_reporting = usage_reporting;
        self
    }

    pub fn with_context_profiles(
        mut self,
        default: ModelContextProfile,
        by_model: HashMap<String, ModelContextProfile>,
    ) -> Self {
        self.default_context_profile = default;
        self.model_context_profiles = by_model;
        self
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    fn endpoint(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_owned()
        } else {
            format!("{base}/chat/completions")
        }
    }

    #[cfg(test)]
    fn message_json(&self, message: &Message) -> Result<Value, ModelError> {
        self.message_json_with_images(message, self.image_support)
    }

    fn message_json_with_images(
        &self,
        message: &Message,
        image_support: bool,
    ) -> Result<Value, ModelError> {
        if message.contains_images() {
            if !image_support {
                return Err(ModelError::UnsupportedImages);
            }
            if message.role != "user" {
                return Err(ModelError::ImageInNonUserMessage(message.role.clone()));
            }
        }

        let mut object = Map::new();
        object.insert("role".into(), Value::String(message.role.clone()));
        object.insert("content".into(), content_json(&message.content)?);
        if !message.tool_calls.is_empty() {
            object.insert(
                "tool_calls".into(),
                Value::Array(
                    message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.call_id.clone(),
                                "type": "function",
                                "function": {
                                    "name": call.name.clone(),
                                    "arguments": serde_json::to_string(&call.args).unwrap_or_else(|_| "{}".into())
                                }
                            })
                        })
                        .collect(),
                ),
            );
        }
        if let Some(call_id) = &message.tool_call_id {
            object.insert("tool_call_id".into(), Value::String(call_id.clone()));
        }
        Ok(Value::Object(object))
    }

    /// Build the request body shared by the streaming and non-streaming paths.
    fn build_body(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        stream: bool,
        options: &ResolvedRunOptions,
    ) -> Result<Value, ModelError> {
        super::validate_model_name(options.model.as_deref().unwrap_or(&self.model))?;
        let image_support = options
            .routing
            .as_ref()
            .map(|routing| {
                routing.candidates.iter().any(|candidate| {
                    Some(&candidate.model) == options.model.as_ref()
                        && candidate
                            .capabilities
                            .contains(&super::ModelCapability::Image)
                })
            })
            .unwrap_or(self.image_support);
        let messages = messages
            .iter()
            .map(|message| self.message_json_with_images(message, image_support))
            .collect::<Result<Vec<_>, _>>()?;

        let mut body = Map::new();
        body.insert(
            "model".into(),
            Value::String(options.model.clone().unwrap_or_else(|| self.model.clone())),
        );
        body.insert("messages".into(), Value::Array(messages));
        body.insert("stream".into(), Value::Bool(stream));
        if stream && self.usage_reporting == UsageReporting::StreamIncludeUsage {
            body.insert("stream_options".into(), json!({"include_usage": true}));
        }
        let effort = match options.reasoning_request {
            ReasoningRequest::Omitted => None,
            ReasoningRequest::Low => Some("low"),
            ReasoningRequest::Medium => Some("medium"),
            ReasoningRequest::High => Some("high"),
        };
        if let Some(effort) = effort {
            body.insert("reasoning_effort".into(), Value::String(effort.into()));
        }
        if !tools.is_empty() {
            body.insert(
                "tools".into(),
                Value::Array(tools.iter().map(tool_json).collect()),
            );
            body.insert("tool_choice".into(), Value::String("auto".into()));
        }
        Ok(Value::Object(body))
    }

    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.api_key.is_empty() {
            request
        } else {
            request.bearer_auth(&self.api_key)
        }
    }

    fn redact(&self, value: String) -> String {
        if self.api_key.is_empty() {
            value
        } else {
            value.replace(&self.api_key, "[REDACTED]")
        }
    }

    fn sanitize_error(&self, error: ModelError) -> ModelError {
        match error {
            ModelError::Request(message) => ModelError::Request(self.redact(message)),
            ModelError::Http { status, body } => ModelError::Http {
                status,
                body: self.redact(body),
            },
            ModelError::Protocol(message) => ModelError::Protocol(self.redact(message)),
            other => other,
        }
    }
}

fn content_json(blocks: &[ContentBlock]) -> Result<Value, ModelError> {
    if blocks.is_empty() {
        return Ok(Value::Null);
    }
    if let [ContentBlock::Text(text)] = blocks {
        return Ok(Value::String(text.clone()));
    }

    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            ContentBlock::Text(text) => parts.push(json!({
                "type": "text",
                "text": text,
            })),
            ContentBlock::Image(ImageSource::Url(url)) => parts.push(json!({
                "type": "image_url",
                "image_url": { "url": url },
            })),
            ContentBlock::Image(ImageSource::Inline { .. } | ImageSource::Blob { .. }) => {
                return Err(ModelError::UnresolvedImage)
            }
        }
    }
    Ok(Value::Array(parts))
}

// Retry-After delta seconds or IMF-fixdate. Unknown header formats stop
// routing as well; they never authorize an immediate retry.
fn retry_after_ms(value: Option<&str>) -> u64 {
    let Some(value) = value else {
        return 60_000;
    };
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return seconds.saturating_mul(1000);
    }
    let parse_date = || -> Option<u64> {
        let parts: Vec<_> = value.split_whitespace().collect();
        if parts.len() != 6 || parts[5] != "GMT" {
            return None;
        }
        let day: i64 = parts[1].parse().ok()?;
        let month = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ]
        .iter()
        .position(|month| *month == parts[2])? as i64
            + 1;
        let year: i64 = parts[3].parse().ok()?;
        if !(1970..=9999).contains(&year) || !(1..=31).contains(&day) {
            return None;
        }
        let clock: Vec<u64> = parts[4]
            .split(':')
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        if clock.len() != 3 || clock[0] > 23 || clock[1] > 59 || clock[2] > 59 {
            return None;
        }
        let y = year - i64::from(month <= 2);
        let era = y / 400;
        let yoe = y - era * 400;
        let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
        let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
        let target =
            (u64::try_from(days).ok()? * 86400 + clock[0] * 3600 + clock[1] * 60 + clock[2]) * 1000;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        Some(target.saturating_sub(now))
    };
    parse_date().unwrap_or(60_000)
}

/// Normalize the response forms that Chat Completions gateways commonly use
/// without widening the engine's host-facing text contract. Unsupported parts
/// fail explicitly instead of being dropped from an otherwise successful run.
fn response_content_text(content: Value, label: &str) -> Result<Option<String>, ModelError> {
    match content {
        Value::Null => Ok(None),
        Value::String(text) => Ok((!text.is_empty()).then_some(text)),
        Value::Array(parts) => {
            let mut rendered = Vec::with_capacity(parts.len());
            for (index, part) in parts.into_iter().enumerate() {
                let object = part.as_object().ok_or_else(|| {
                    ModelError::Protocol(format!(
                        "{label}[{index}] must be an object, received {}",
                        json_value_kind(&part)
                    ))
                })?;
                let part_type = object.get("type").and_then(Value::as_str).ok_or_else(|| {
                    ModelError::Protocol(format!("{label}[{index}] requires string field \"type\""))
                })?;
                match part_type {
                    "text" => {
                        let text = object.get("text").and_then(Value::as_str).ok_or_else(|| {
                            ModelError::Protocol(format!(
                                "{label}[{index}] type \"text\" requires string field \"text\""
                            ))
                        })?;
                        if !text.is_empty() {
                            rendered.push(text.to_owned());
                        }
                    }
                    "image_url" => {
                        let url = object
                            .get("image_url")
                            .and_then(Value::as_object)
                            .and_then(|image| image.get("url"))
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ModelError::Protocol(format!(
                                    "{label}[{index}] type \"image_url\" requires string field \"image_url.url\""
                                ))
                            })?;
                        let url = reqwest::Url::parse(url).map_err(|_| {
                            ModelError::Protocol(format!(
                                "{label}[{index}] type \"image_url\" has an invalid URL"
                            ))
                        })?;
                        if !matches!(url.scheme(), "http" | "https")
                            || !url.username().is_empty()
                            || url.password().is_some()
                        {
                            return Err(ModelError::Protocol(format!(
                                "{label}[{index}] type \"image_url\" requires an http(s) URL without credentials"
                            )));
                        }
                        rendered.push(format!("![Generated image](<{}>)", url.as_str()));
                    }
                    unsupported => {
                        return Err(ModelError::Protocol(format!(
                            "unsupported {label}[{index}] type \"{unsupported}\""
                        )));
                    }
                }
            }
            let text = rendered.join("\n\n");
            Ok((!text.is_empty()).then_some(text))
        }
        other => Err(ModelError::Protocol(format!(
            "{label} must be a string, array, or null; received {}",
            json_value_kind(&other)
        ))),
    }
}

fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Convert OpenAI's `function.arguments` (which may be absent, null, an empty
/// string, a JSON string, or already-parsed JSON) into the internal args
/// object. An empty/absent value becomes `{}`; a non-empty string must parse
/// as JSON or it is a protocol error.
fn coerce_arguments(arguments: Option<Value>, call_label: &str) -> Result<Value, ModelError> {
    match arguments {
        None | Some(Value::Null) => Ok(Value::Object(Map::new())),
        Some(Value::String(raw)) if raw.trim().is_empty() => Ok(Value::Object(Map::new())),
        Some(Value::String(raw)) => serde_json::from_str(&raw).map_err(|err| {
            ModelError::Protocol(format!(
                "tool call {call_label} has invalid JSON arguments: {err}"
            ))
        }),
        Some(value) => Ok(value),
    }
}

/// Convert accumulated streaming tool-call arguments (always a string built by
/// concatenating fragments) into the internal args object. A stream that broke
/// mid-fragment leaves invalid JSON here, which surfaces as a protocol error so
/// the engine retries non-streaming rather than executing on partial args.
fn parse_streamed_arguments(raw: &str, call_label: &str) -> Result<Value, ModelError> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_str(raw).map_err(|err| {
        ModelError::Protocol(format!(
            "tool call {call_label} has incomplete or invalid streamed JSON arguments: {err}"
        ))
    })
}

struct NoopUsageObserver;

impl ModelUsageObserver for NoopUsageObserver {
    fn on_usage(
        &mut self,
        _usage: ModelUsage,
        _provider_usage_final: bool,
    ) -> Result<(), ModelError> {
        Ok(())
    }
}

async fn chat_with_usage_impl(
    client: &OpenAiClient,
    messages: &[Message],
    tools: &[ToolSpec],
    options: &ResolvedRunOptions,
    observer: &mut dyn ModelUsageObserver,
) -> Result<ModelReply, ModelError> {
    if client.api_key.is_empty() {
        return Err(ModelError::MissingKey);
    }
    let body = client.build_body(messages, tools, false, options)?;
    let request = client
        .authorized(
            client
                .client
                .post(client.endpoint())
                .timeout(client.timeout),
        )
        .json(&body);
    let response = request.send().await.map_err(|err| {
        if err.is_timeout() {
            ModelError::Timeout
        } else {
            ModelError::Request(client.redact(err.to_string()))
        }
    })?;
    let status = response.status();
    if status.as_u16() == 429 {
        return Err(ModelError::RateLimited {
            retry_after_ms: retry_after_ms(
                response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok()),
            ),
        });
    }
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(ModelError::Http {
            status: status.as_u16(),
            body: client.redact(body),
        });
    }

    let response: ChatResponse = response
        .json()
        .await
        .map_err(|err| ModelError::Protocol(client.redact(err.to_string())))?;
    if let Some(usage) = response.usage {
        observer.on_usage(usage.into_model_usage(), true)?;
    }
    let choice = response
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| ModelError::Protocol("response contained no choices".into()))?;
    let response_text = response_content_text(choice.message.content, "assistant content")?;
    let response_tool_calls = choice.message.tool_calls.unwrap_or_default();
    let mut tool_calls = Vec::with_capacity(response_tool_calls.len());
    for (index, call) in response_tool_calls.into_iter().enumerate() {
        let args = coerce_arguments(call.function.arguments, &call.id)?;
        let call_id = if call.id.is_empty() {
            format!("call_{index}")
        } else {
            call.id
        };
        tool_calls.push(ToolCall {
            call_id,
            name: call.function.name,
            args,
        });
    }
    Ok(ModelReply {
        text: response_text,
        tool_calls,
    })
}

async fn chat_stream_with_usage_impl(
    client: &OpenAiClient,
    messages: &[Message],
    tools: &[ToolSpec],
    sink: &mut dyn crate::model::DeltaSink,
    options: &ResolvedRunOptions,
    observer: &mut dyn ModelUsageObserver,
) -> Result<ModelReply, ModelError> {
    use futures_util::StreamExt as _;

    if client.api_key.is_empty() {
        return Err(ModelError::MissingKey);
    }
    let body = client.build_body(messages, tools, true, options)?;
    let request = client
        .authorized(
            client
                .client
                .post(client.endpoint())
                .timeout(client.timeout),
        )
        .json(&body);
    let response = request.send().await.map_err(|err| {
        if err.is_timeout() {
            ModelError::Timeout
        } else {
            ModelError::Request(client.redact(err.to_string()))
        }
    })?;
    let status = response.status();
    if status.as_u16() == 429 {
        return Err(ModelError::RateLimited {
            retry_after_ms: retry_after_ms(
                response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok()),
            ),
        });
    }
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let body = client.redact(body);
        if status.as_u16() == 400
            && client.usage_reporting == UsageReporting::StreamIncludeUsage
            && is_usage_capability_rejection(&body)
        {
            return Err(ModelError::UsageCapability(body));
        }
        return Err(ModelError::Http {
            status: status.as_u16(),
            body,
        });
    }

    let mut acc = StreamAccumulator::default();
    let mut buffer = String::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| ModelError::Request(client.redact(err.to_string())))?;
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(frame) = take_sse_frame(&mut buffer) {
            if process_sse_frame(&frame, &mut acc, sink, observer)
                .map_err(|err| client.sanitize_error(err))?
            {
                return acc.into_reply().map_err(|err| client.sanitize_error(err));
            }
        }
    }
    if !buffer.trim().is_empty() {
        let frame = std::mem::take(&mut buffer);
        let _ = process_sse_frame(&frame, &mut acc, sink, observer)
            .map_err(|err| client.sanitize_error(err))?;
    }
    acc.into_reply().map_err(|err| client.sanitize_error(err))
}

fn is_usage_capability_rejection(body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    (body.contains("stream_options") || body.contains("include_usage"))
        && (body.contains("unsupported")
            || body.contains("unknown")
            || body.contains("unrecognized")
            || body.contains("invalid"))
}

#[async_trait::async_trait]
impl ModelClient for OpenAiClient {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        let options = self.resolve_run_options(&RunOptions::default())?;
        self.chat_with_options(messages, tools, &options).await
    }

    fn resolve_run_options(&self, options: &RunOptions) -> Result<ResolvedRunOptions, ModelError> {
        if options.model.is_some() && options.routing.is_some() {
            return Err(ModelError::UnsupportedParameter(
                "model and routing are mutually exclusive".into(),
            ));
        }
        if let Some(routing) = options.routing.as_ref().or_else(|| {
            options
                .model
                .is_none()
                .then_some(self.default_routing.as_ref())
                .flatten()
        }) {
            return self.freeze_routing(
                routing,
                options.reasoning_effort.unwrap_or(ReasoningEffort::Auto),
            );
        }
        let model = options.model.as_deref().unwrap_or(&self.model);
        super::validate_model_name(model)?;
        if model.trim().is_empty() {
            return Err(ModelError::UnsupportedParameter(
                "model must not be empty or whitespace-only".into(),
            ));
        }
        let requested = options.reasoning_effort.unwrap_or(ReasoningEffort::Auto);
        let reasoning_request = match requested {
            ReasoningEffort::Auto => ReasoningRequest::Omitted,
            ReasoningEffort::Low | ReasoningEffort::Medium | ReasoningEffort::High => {
                match self.reasoning_effort_support {
                    ReasoningEffortSupport::Supported => match requested {
                        ReasoningEffort::Low => ReasoningRequest::Low,
                        ReasoningEffort::Medium => ReasoningRequest::Medium,
                        ReasoningEffort::High => ReasoningRequest::High,
                        ReasoningEffort::Auto => unreachable!(),
                    },
                    ReasoningEffortSupport::Unsupported => {
                        return Err(ModelError::UnsupportedParameter(
                            "reasoning_effort is declared unsupported by this provider".into(),
                        ));
                    }
                    ReasoningEffortSupport::Unknown => {
                        return Err(ModelError::UnsupportedParameter(
                            "reasoning_effort capability is unknown; the host must declare support"
                                .into(),
                        ));
                    }
                }
            }
        };
        Ok(ResolvedRunOptions {
            routing: None,
            model: Some(model.to_owned()),
            requested_reasoning_effort: requested,
            reasoning_request,
            context_profile: self
                .model_context_profiles
                .get(model)
                .unwrap_or(&self.default_context_profile)
                .clone(),
        })
    }

    fn validate_resolved_run_options(
        &self,
        options: &ResolvedRunOptions,
    ) -> Result<(), ModelError> {
        options.context_profile.validate()?;
        if let Some(routing) = &options.routing {
            routing.validate()?;
            if routing
                .candidates
                .iter()
                .any(|candidate| candidate.context_profile.is_none())
            {
                return Err(ModelError::UnsupportedParameter(
                    "persisted routing must have frozen profiles".into(),
                ));
            }
            let frozen = self.freeze_routing(routing, options.requested_reasoning_effort)?;
            if frozen != *options {
                return Err(ModelError::UnsupportedParameter(
                    "persisted routing settings are inconsistent".into(),
                ));
            }
            return Ok(());
        }
        let resolved = self.resolve_run_options(&RunOptions {
            model: options.model.clone(),
            reasoning_effort: Some(options.requested_reasoning_effort),
            routing: None,
        })?;
        if resolved.model != options.model
            || resolved.reasoning_request != options.reasoning_request
        {
            return Err(ModelError::UnsupportedParameter(
                "persisted run settings are incompatible".into(),
            ));
        }
        Ok(())
    }

    async fn chat_with_options(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        options: &ResolvedRunOptions,
    ) -> Result<ModelReply, ModelError> {
        let mut observer = NoopUsageObserver;
        chat_with_usage_impl(self, messages, tools, options, &mut observer).await
    }

    async fn chat_with_usage(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        options: &ResolvedRunOptions,
        observer: &mut dyn ModelUsageObserver,
    ) -> Result<ModelReply, ModelError> {
        chat_with_usage_impl(self, messages, tools, options, observer).await
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        sink: &mut dyn crate::model::DeltaSink,
    ) -> Result<ModelReply, ModelError> {
        let options = self.resolve_run_options(&RunOptions::default())?;
        self.chat_stream_with_options(messages, tools, sink, &options)
            .await
    }

    async fn chat_stream_with_options(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        sink: &mut dyn crate::model::DeltaSink,
        options: &ResolvedRunOptions,
    ) -> Result<ModelReply, ModelError> {
        let mut observer = NoopUsageObserver;
        chat_stream_with_usage_impl(self, messages, tools, sink, options, &mut observer).await
    }

    async fn chat_stream_with_usage(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        sink: &mut dyn crate::model::DeltaSink,
        options: &ResolvedRunOptions,
        observer: &mut dyn ModelUsageObserver,
    ) -> Result<ModelReply, ModelError> {
        chat_stream_with_usage_impl(self, messages, tools, sink, options, observer).await
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn supports_images(&self) -> bool {
        self.image_support
            || self.default_routing.as_ref().is_some_and(|routing| {
                !routing
                    .eligible(false, true, ReasoningEffort::Auto)
                    .is_empty()
            })
    }
}

/// Remove and return the first complete SSE frame from `buffer`.
///
/// SSE permits LF, CRLF, and CR line endings. A blank line terminates a frame,
/// so the separators are `\n\n`, `\r\n\r\n`, and `\r\r`. The earliest one wins;
/// a separator split across network chunks stays buffered until it completes.
fn take_sse_frame(buffer: &mut String) -> Option<String> {
    let separators = [("\r\n\r\n", 4usize), ("\n\n", 2usize), ("\r\r", 2usize)];
    let (pos, len) = separators
        .iter()
        .filter_map(|(separator, len)| buffer.find(separator).map(|pos| (pos, *len)))
        .min_by_key(|(pos, len)| (*pos, *len))?;
    let frame = buffer[..pos].to_owned();
    buffer.drain(..pos + len);
    Some(frame)
}

/// Parse one SSE frame (one or more `data:` lines). Returns `Ok(true)` when the
/// `[DONE]` sentinel was seen. Text content deltas are pushed to `sink`; tool
/// call fragments are folded into `acc` by index.
fn process_sse_frame(
    frame: &str,
    acc: &mut StreamAccumulator,
    sink: &mut dyn crate::model::DeltaSink,
    observer: &mut dyn ModelUsageObserver,
) -> Result<bool, ModelError> {
    for line in frame.lines() {
        let line = line.trim_start();
        let Some(data) = line.strip_prefix("data:") else {
            continue; // ignore comments / event: / id: lines
        };
        let data = data.trim();
        if data == "[DONE]" {
            return Ok(true);
        }
        if data.is_empty() {
            continue;
        }
        let chunk: StreamChunk = serde_json::from_str(data)
            .map_err(|err| ModelError::Protocol(format!("invalid stream chunk: {err}")))?;
        let provider_usage_final = chunk.choices.is_empty();
        if let Some(usage) = chunk.usage {
            observer.on_usage(usage.into_model_usage(), provider_usage_final)?;
        }
        for choice in chunk.choices {
            if let Some(text) = response_content_text(choice.delta.content, "stream delta content")?
            {
                if !text.is_empty() {
                    sink.on_text(&text);
                    acc.text.push_str(&text);
                }
            }
            for call in choice.delta.tool_calls {
                acc.fold_tool_call(call);
            }
        }
    }
    Ok(false)
}

/// Accumulates a streamed response: text plus per-index tool-call fragments.
#[derive(Default)]
struct StreamAccumulator {
    text: String,
    /// Keyed by the stream's tool_call `index`, preserving arrival order.
    tool_calls: Vec<StreamToolCall>,
}

struct StreamToolCall {
    index: u32,
    id: String,
    name: String,
    arguments: String,
}

impl StreamAccumulator {
    fn fold_tool_call(&mut self, delta: StreamToolCallDelta) {
        let index = delta.index;
        let slot = match self.tool_calls.iter_mut().find(|c| c.index == index) {
            Some(slot) => slot,
            None => {
                self.tool_calls.push(StreamToolCall {
                    index,
                    id: String::new(),
                    name: String::new(),
                    arguments: String::new(),
                });
                self.tool_calls
                    .last_mut()
                    .expect("just pushed a tool call slot")
            }
        };
        if let Some(id) = delta.id {
            if !id.is_empty() {
                slot.id = id;
            }
        }
        if let Some(function) = delta.function {
            if let Some(name) = function.name {
                if !name.is_empty() {
                    slot.name = name;
                }
            }
            if let Some(args) = function.arguments {
                slot.arguments.push_str(&args);
            }
        }
    }

    fn into_reply(self) -> Result<ModelReply, ModelError> {
        let mut tool_calls = Vec::with_capacity(self.tool_calls.len());
        for call in self.tool_calls {
            let label = if call.id.is_empty() {
                format!("index {}", call.index)
            } else {
                call.id.clone()
            };
            let args = parse_streamed_arguments(&call.arguments, &label)?;
            let call_id = if call.id.is_empty() {
                format!("call_{}", call.index)
            } else {
                call.id
            };
            tool_calls.push(ToolCall {
                call_id,
                name: call.name,
                args,
            });
        }
        let text = (!self.text.is_empty()).then_some(self.text);
        Ok(ModelReply { text, tool_calls })
    }
}

fn tool_json(tool: &ToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name.clone(),
            "description": tool.description.clone(),
            "parameters": tool.parameters.clone(),
        }
    })
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<ProviderUsage>,
}

#[derive(Debug, Deserialize)]
struct ProviderUsage {
    #[serde(default, alias = "input_tokens")]
    prompt_tokens: Option<u64>,
    #[serde(default, alias = "output_tokens")]
    completion_tokens: Option<u64>,
    #[serde(default)]
    total_tokens: Option<u64>,
    #[serde(default, alias = "input_tokens_details")]
    prompt_tokens_details: Option<PromptTokenDetails>,
    #[serde(default, alias = "output_tokens_details")]
    completion_tokens_details: Option<CompletionTokenDetails>,
}

#[derive(Debug, Deserialize)]
struct PromptTokenDetails {
    #[serde(default, alias = "cached_input_tokens")]
    cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CompletionTokenDetails {
    #[serde(default, alias = "reasoning_output_tokens")]
    reasoning_tokens: Option<u64>,
}

impl ProviderUsage {
    fn into_model_usage(self) -> ModelUsage {
        ModelUsage {
            input_tokens: self.prompt_tokens,
            output_tokens: self.completion_tokens,
            total_tokens: self.total_tokens,
            cached_input_tokens: self
                .prompt_tokens_details
                .and_then(|details| details.cached_tokens),
            reasoning_output_tokens: self
                .completion_tokens_details
                .and_then(|details| details.reasoning_tokens),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: ResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ResponseMessage {
    #[serde(default)]
    content: Value,
    #[serde(default)]
    tool_calls: Option<Vec<ResponseToolCall>>,
}

#[derive(Debug, Deserialize)]
struct ResponseToolCall {
    #[serde(default)]
    id: String,
    function: ResponseFunction,
}

#[derive(Debug, Deserialize)]
struct ResponseFunction {
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

// --- Streaming (SSE) response shapes ---

#[derive(Debug, Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    #[serde(default)]
    usage: Option<ProviderUsage>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: StreamDelta,
}

#[derive(Debug, Default, Deserialize)]
struct StreamDelta {
    #[serde(default)]
    content: Value,
    #[serde(default)]
    tool_calls: Vec<StreamToolCallDelta>,
}

#[derive(Debug, Deserialize)]
struct StreamToolCallDelta {
    #[serde(default)]
    index: u32,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<StreamFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct StreamFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    /// Arguments arrive as string fragments across chunks and are concatenated.
    #[serde(default)]
    arguments: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DeltaSink;
    use crate::taskmemo::detailbook::{DetailKind, DetailRef};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn retry_after_honors_seconds_and_http_date_without_persisting_headers() {
        assert_eq!(retry_after_ms(None), 60_000);
        assert_eq!(retry_after_ms(Some("120")), 120_000);
        assert_eq!(retry_after_ms(Some("0")), 0);
        assert_eq!(retry_after_ms(Some("Thu, 01 Jan 1970 00:00:00 GMT")), 0);
        assert!(retry_after_ms(Some("Thu, 01 Jan 2099 00:00:00 GMT")) > 60_000);
        assert_eq!(retry_after_ms(Some("unrecognized")), 60_000);
    }

    #[derive(Default)]
    struct CollectSink {
        text: String,
    }

    impl DeltaSink for CollectSink {
        fn on_text(&mut self, delta: &str) {
            self.text.push_str(delta);
        }
    }

    #[derive(Default)]
    struct CollectUsage {
        snapshots: Vec<(ModelUsage, bool)>,
    }

    impl ModelUsageObserver for CollectUsage {
        fn on_usage(
            &mut self,
            usage: ModelUsage,
            provider_usage_final: bool,
        ) -> Result<(), ModelError> {
            self.snapshots.push((usage, provider_usage_final));
            Ok(())
        }
    }

    fn client(image_support: bool) -> OpenAiClient {
        OpenAiClient::new("http://localhost", "test", "fake").with_image_support(image_support)
    }

    fn blob() -> ImageSource {
        ImageSource::Blob {
            mime: "image/png".into(),
            detail: DetailRef {
                key: "a".repeat(64),
                bytes: 3,
                kind: DetailKind::Image,
            },
        }
    }

    fn error_server(
        status: &str,
        body: &str,
        request_count: usize,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let status = status.to_owned();
        let body = body.to_owned();
        let handle = thread::spawn(move || {
            for _ in 0..request_count {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 8192];
                let _ = stream.read(&mut request).unwrap();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{address}/v1"), handle)
    }

    fn json_server(body: Value) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = body.to_string();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = stream.read(&mut request).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        (format!("http://{address}/v1"), handle)
    }

    #[test]
    fn internal_tool_calls_are_wire_compatible() {
        let call = ToolCall::new("call_1", "read_file", json!({"path": "a.txt"}));
        let message = Message::assistant(None, vec![call]);
        let value = client(false).message_json(&message).unwrap();
        assert_eq!(value["tool_calls"][0]["id"], "call_1");
        assert_eq!(value["tool_calls"][0]["function"]["name"], "read_file");
        assert!(value["tool_calls"][0]["function"]["arguments"].is_string());
        assert!(value["content"].is_null());
    }

    #[test]
    fn debug_never_exposes_the_api_key() {
        let secret = "debug-secret-key";
        let debug = format!(
            "{:?}",
            OpenAiClient::new("http://localhost", secret, "fake")
        );
        assert!(!debug.contains(secret));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn run_options_resolve_model_and_reasoning_request_semantics() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "run-model".into(),
            ModelContextProfile {
                effective_context_tokens: 32_000,
                reserved_output_tokens: 2_000,
                estimator_id: "run-profile".into(),
                safety_margin_tokens: 128,
            },
        );
        let client = OpenAiClient::new("http://localhost", "test", "default-model")
            .with_reasoning_effort_support(ReasoningEffortSupport::Supported)
            .with_context_profiles(ModelContextProfile::default(), profiles);
        let explicit = client
            .resolve_run_options(&RunOptions {
                model: Some("run-model".into()),
                routing: None,
                reasoning_effort: Some(ReasoningEffort::High),
            })
            .unwrap();
        assert_eq!(explicit.model.as_deref(), Some("run-model"));
        assert_eq!(explicit.requested_reasoning_effort, ReasoningEffort::High);
        assert_eq!(explicit.reasoning_request, ReasoningRequest::High);
        assert_eq!(explicit.context_profile.estimator_id, "run-profile");
        let body = client
            .build_body(&[Message::user("hello")], &[], false, &explicit)
            .unwrap();
        assert_eq!(body["model"], "run-model");
        assert_eq!(body["reasoning_effort"], "high");

        let automatic = client.resolve_run_options(&RunOptions::default()).unwrap();
        assert_eq!(automatic.model.as_deref(), Some("default-model"));
        assert_eq!(automatic.requested_reasoning_effort, ReasoningEffort::Auto);
        assert_eq!(automatic.reasoning_request, ReasoningRequest::Omitted);
        assert_eq!(automatic.context_profile, ModelContextProfile::default());
        let body = client
            .build_body(&[Message::user("hello")], &[], true, &automatic)
            .unwrap();
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("stream_options").is_none());

        let include = client
            .with_usage_reporting(UsageReporting::StreamIncludeUsage)
            .build_body(&[Message::user("hello")], &[], true, &automatic)
            .unwrap();
        assert_eq!(include["stream_options"]["include_usage"], true);
    }

    #[test]
    fn explicit_reasoning_requires_declared_provider_support() {
        for support in [
            ReasoningEffortSupport::Unknown,
            ReasoningEffortSupport::Unsupported,
        ] {
            let client = OpenAiClient::new("http://localhost", "test", "fake")
                .with_reasoning_effort_support(support);
            let err = client
                .resolve_run_options(&RunOptions {
                    model: None,
                    routing: None,
                    reasoning_effort: Some(ReasoningEffort::Low),
                })
                .unwrap_err();
            assert_eq!(err.reason(), crate::event::ErrorReason::UnsupportedParam);
        }
    }

    #[test]
    fn provider_rejection_of_reasoning_is_structured_as_unsupported_param() {
        let (base_url, server) = error_server(
            "400 Bad Request",
            "unsupported reasoning_effort parameter",
            1,
        );
        let client = OpenAiClient::new(base_url, "test", "fake")
            .with_reasoning_effort_support(ReasoningEffortSupport::Supported);
        let options = client
            .resolve_run_options(&RunOptions {
                model: None,
                routing: None,
                reasoning_effort: Some(ReasoningEffort::Medium),
            })
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = runtime
            .block_on(client.chat_with_options(&[Message::user("hello")], &[], &options))
            .unwrap_err();
        assert_eq!(err.reason(), crate::event::ErrorReason::UnsupportedParam);
        server.join().unwrap();
    }

    #[test]
    fn non_stream_response_reports_normalized_usage() {
        let (base_url, server) = json_server(json!({
            "choices": [{"message": {"content": "ok"}}],
            "usage": {
                "prompt_tokens": 9,
                "completion_tokens": 3,
                "total_tokens": 12,
                "prompt_tokens_details": {"cached_tokens": 4},
                "completion_tokens_details": {"reasoning_tokens": 2}
            }
        }));
        let client = OpenAiClient::new(base_url, "test", "fake");
        let options = client.resolve_run_options(&RunOptions::default()).unwrap();
        let mut observer = CollectUsage::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let reply = runtime
            .block_on(client.chat_with_usage(
                &[Message::user("hello")],
                &[],
                &options,
                &mut observer,
            ))
            .unwrap();
        assert_eq!(reply.text.as_deref(), Some("ok"));
        assert_eq!(
            observer.snapshots,
            vec![(
                ModelUsage {
                    input_tokens: Some(9),
                    output_tokens: Some(3),
                    total_tokens: Some(12),
                    cached_input_tokens: Some(4),
                    reasoning_output_tokens: Some(2),
                },
                true,
            )]
        );
        server.join().unwrap();
    }

    #[test]
    fn include_usage_rejection_has_a_non_fallback_error() {
        let (base_url, server) = error_server(
            "400 Bad Request",
            "unsupported stream_options.include_usage",
            1,
        );
        let client = OpenAiClient::new(base_url, "test", "fake")
            .with_usage_reporting(UsageReporting::StreamIncludeUsage);
        let options = client.resolve_run_options(&RunOptions::default()).unwrap();
        let mut sink = CollectSink::default();
        let mut observer = CollectUsage::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = runtime
            .block_on(client.chat_stream_with_usage(
                &[Message::user("hello")],
                &[],
                &mut sink,
                &options,
                &mut observer,
            ))
            .unwrap_err();
        assert!(matches!(&err, ModelError::UsageCapability(_)));
        assert!(!err.allows_stream_fallback());
        server.join().unwrap();
    }

    #[test]
    fn provider_errors_redact_the_api_key_for_streaming_and_non_streaming() {
        let secret = "provider-echoed-secret";
        let (base_url, server) = error_server(
            "500 Internal Server Error",
            &format!("provider echoed {secret}"),
            2,
        );
        let client = OpenAiClient::new(base_url, secret, "fake");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let err = runtime
            .block_on(client.chat(&[Message::user("hello")], &[]))
            .unwrap_err();
        let message = err.to_string();
        assert!(!message.contains(secret));
        assert!(message.contains("[REDACTED]"));

        let mut sink = CollectSink::default();
        let err = runtime
            .block_on(client.chat_stream(&[Message::user("hello")], &[], &mut sink))
            .unwrap_err();
        let message = err.to_string();
        assert!(!message.contains(secret));
        assert!(message.contains("[REDACTED]"));
        server.join().unwrap();
    }

    #[test]
    fn transport_errors_redact_a_key_echoed_in_the_request_url() {
        let secret = "transport-secret-key";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = OpenAiClient::new(format!("http://{address}/{secret}"), secret, "fake")
            .with_timeout(Duration::from_secs(2));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let err = runtime
            .block_on(client.chat(&[Message::user("hello")], &[]))
            .unwrap_err();
        assert!(!err.to_string().contains(secret));

        let mut sink = CollectSink::default();
        let err = runtime
            .block_on(client.chat_stream(&[Message::user("hello")], &[], &mut sink))
            .unwrap_err();
        assert!(!err.to_string().contains(secret));
    }

    #[test]
    fn a_single_text_block_becomes_a_string() {
        let value = client(false)
            .message_json(&Message::user_text("hello"))
            .unwrap();
        assert_eq!(value["content"], "hello");
    }

    #[test]
    fn multiple_text_blocks_stay_an_array() {
        let message = Message::user_with_content(vec![
            ContentBlock::Text("one".into()),
            ContentBlock::Text("two".into()),
        ]);
        let value = client(false).message_json(&message).unwrap();
        assert_eq!(value["content"][0]["text"], "one");
        assert_eq!(value["content"][1]["text"], "two");
    }

    #[test]
    fn response_content_parts_preserve_text_and_remote_image_links() {
        let content = json!([
            {"type": "text", "text": "Created"},
            {"type": "image_url", "image_url": {"url": "https://cdn.example/out.png"}}
        ]);
        assert_eq!(
            response_content_text(content, "assistant content").unwrap(),
            Some("Created\n\n![Generated image](<https://cdn.example/out.png>)".into())
        );
    }

    #[test]
    fn unsupported_response_content_reports_the_exact_part_shape() {
        let err = response_content_text(
            json!([{"type": "audio", "audio_url": {"url": "https://example.com/a.mp3"}}]),
            "assistant content",
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid model response: unsupported assistant content[0] type \"audio\""
        );

        let err = response_content_text(json!({"type": "text", "text": "no"}), "assistant content")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid model response: assistant content must be a string, array, or null; received object"
        );
    }

    #[test]
    fn structured_stream_content_reaches_the_existing_text_sink() {
        let chunk = json!({"choices": [{"delta": {"content": [
            {"type": "text", "text": "Ready"},
            {"type": "image_url", "image_url": {"url": "https://cdn.example/out.webp"}}
        ]}}]});
        let mut acc = StreamAccumulator::default();
        let mut sink = CollectSink::default();
        let mut observer = NoopUsageObserver;
        process_sse_frame(
            &format!("data: {chunk}"),
            &mut acc,
            &mut sink,
            &mut observer,
        )
        .unwrap();
        assert_eq!(
            sink.text,
            "Ready\n\n![Generated image](<https://cdn.example/out.webp>)"
        );
        assert_eq!(acc.into_reply().unwrap().text, Some(sink.text));
    }

    #[test]
    fn text_and_image_become_openai_parts() {
        let message = Message::user_with_content(vec![
            ContentBlock::Text("look".into()),
            ContentBlock::Image(ImageSource::Url("data:image/png;base64,AAAA".into())),
        ]);
        let value = client(true).message_json(&message).unwrap();
        assert_eq!(value["content"][0]["type"], "text");
        assert_eq!(value["content"][1]["type"], "image_url");
        assert_eq!(
            value["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
    }

    #[test]
    fn a_remote_image_url_is_sent_verbatim() {
        let message = Message::user_with_content(vec![ContentBlock::Image(ImageSource::Url(
            "https://example.com/a.png".into(),
        ))]);
        let value = client(true).message_json(&message).unwrap();
        assert_eq!(value["content"][0]["type"], "image_url");
        assert_eq!(
            value["content"][0]["image_url"]["url"],
            "https://example.com/a.png"
        );
    }

    #[test]
    fn inline_and_blob_are_rejected_as_unresolved() {
        for image in [
            ImageSource::Inline {
                mime: "image/png".into(),
                base64: "AAAA".into(),
            },
            blob(),
        ] {
            let message = Message::user_with_content(vec![ContentBlock::Image(image)]);
            assert!(matches!(
                client(true).message_json(&message),
                Err(ModelError::UnresolvedImage)
            ));
        }
    }

    #[test]
    fn image_support_must_be_enabled() {
        let message = Message::user_with_content(vec![ContentBlock::Image(ImageSource::Url(
            "https://example.com/a.png".into(),
        ))]);
        assert!(matches!(
            client(false).message_json(&message),
            Err(ModelError::UnsupportedImages)
        ));
        assert!(!client(false).supports_images());
        assert!(client(true).supports_images());
    }

    #[test]
    fn images_are_only_allowed_in_user_messages() {
        let mut message = Message::system("system");
        message.content.push(ContentBlock::Image(ImageSource::Url(
            "https://example.com/a.png".into(),
        )));
        assert!(matches!(
            client(true).message_json(&message),
            Err(ModelError::ImageInNonUserMessage(role)) if role == "system"
        ));
    }

    #[test]
    fn sse_frames_accept_lf_crlf_and_cr_separators() {
        for separator in ["\n\n", "\r\n\r\n", "\r\r"] {
            let mut buffer = format!("data: first{separator}data: second");
            assert_eq!(take_sse_frame(&mut buffer).as_deref(), Some("data: first"));
            assert_eq!(buffer, "data: second");
        }

        let mut split = "data: first\r\n\r".to_string();
        assert_eq!(take_sse_frame(&mut split), None);
        split.push('\n');
        assert_eq!(take_sse_frame(&mut split).as_deref(), Some("data: first"));
    }

    #[test]
    fn streamed_text_and_tool_arguments_are_accumulated_by_index() {
        let mut acc = StreamAccumulator::default();
        let mut sink = CollectSink::default();
        let mut observer = NoopUsageObserver;
        let chunks = [
            json!({"choices": [{"delta": {"content": "hel"}}]}),
            json!({"choices": [{"delta": {"content": "lo"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "id": "call_1",
                "function": {"name": "read_file", "arguments": "{\"pa"}
            }]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "function": {"arguments": "th\":\"a.txt\"}"}
            }]}}]}),
        ];
        for chunk in chunks {
            let frame = format!("data: {chunk}");
            assert!(!process_sse_frame(&frame, &mut acc, &mut sink, &mut observer).unwrap());
        }

        assert_eq!(sink.text, "hello");
        let reply = acc.into_reply().unwrap();
        assert_eq!(reply.text.as_deref(), Some("hello"));
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].call_id, "call_1");
        assert_eq!(reply.tool_calls[0].name, "read_file");
        assert_eq!(reply.tool_calls[0].args, json!({"path": "a.txt"}));
    }

    #[test]
    fn multiple_data_lines_in_one_frame_are_all_applied() {
        let first = json!({"choices": [{"delta": {"content": "a"}}]});
        let second = json!({"choices": [{"delta": {"content": "b"}}]});
        let frame = format!("data: {first}\ndata: {second}");
        let mut acc = StreamAccumulator::default();
        let mut sink = CollectSink::default();
        let mut observer = NoopUsageObserver;
        process_sse_frame(&frame, &mut acc, &mut sink, &mut observer).unwrap();
        assert_eq!(sink.text, "ab");
        assert_eq!(acc.into_reply().unwrap().text.as_deref(), Some("ab"));
    }

    #[test]
    fn a_truncated_tool_argument_stream_is_a_protocol_error() {
        let chunk = json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": "call_1",
            "function": {"name": "read_file", "arguments": "{\"path\":\"a"}
        }]}}]});
        let mut acc = StreamAccumulator::default();
        let mut sink = CollectSink::default();
        let mut observer = NoopUsageObserver;
        process_sse_frame(
            &format!("data: {chunk}"),
            &mut acc,
            &mut sink,
            &mut observer,
        )
        .unwrap();
        assert!(matches!(acc.into_reply(), Err(ModelError::Protocol(_))));
    }

    #[test]
    fn the_done_sentinel_ends_the_stream() {
        let mut acc = StreamAccumulator::default();
        let mut sink = CollectSink::default();
        let mut observer = NoopUsageObserver;
        assert!(process_sse_frame("data: [DONE]", &mut acc, &mut sink, &mut observer).unwrap());
    }

    #[test]
    fn usage_only_stream_tail_is_reported_as_final_without_text() {
        let chunk = json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 4,
                "total_tokens": 16,
                "prompt_tokens_details": {"cached_tokens": 5},
                "completion_tokens_details": {"reasoning_tokens": 2}
            }
        });
        let mut acc = StreamAccumulator::default();
        let mut sink = CollectSink::default();
        let mut observer = CollectUsage::default();
        assert!(!process_sse_frame(
            &format!("data: {chunk}"),
            &mut acc,
            &mut sink,
            &mut observer,
        )
        .unwrap());
        assert!(sink.text.is_empty());
        assert_eq!(
            observer.snapshots,
            vec![(
                ModelUsage {
                    input_tokens: Some(12),
                    output_tokens: Some(4),
                    total_tokens: Some(16),
                    cached_input_tokens: Some(5),
                    reasoning_output_tokens: Some(2),
                },
                true,
            )]
        );
    }

    #[test]
    fn negative_or_oversized_provider_usage_is_rejected() {
        for value in [json!(-1), json!("18446744073709551616")] {
            let chunk = json!({"choices": [], "usage": {"prompt_tokens": value}});
            assert!(serde_json::from_value::<StreamChunk>(chunk).is_err());
        }
    }
}
