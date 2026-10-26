//! Minimal non-streaming client for OpenAI-compatible chat completion APIs.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::model::{Message, ModelClient, ModelError, ModelReply, ToolCall};
use crate::tool::ToolSpec;

#[derive(Debug, Clone)]
pub struct OpenAiClient {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    timeout: Duration,
}

impl OpenAiClient {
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
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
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
}

#[async_trait::async_trait]
impl ModelClient for OpenAiClient {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        let mut body = Map::new();
        body.insert("model".into(), Value::String(self.model.clone()));
        body.insert(
            "messages".into(),
            Value::Array(messages.iter().map(message_json).collect()),
        );
        body.insert("stream".into(), Value::Bool(false));
        if !tools.is_empty() {
            body.insert(
                "tools".into(),
                Value::Array(tools.iter().map(tool_json).collect()),
            );
            body.insert("tool_choice".into(), Value::String("auto".into()));
        }

        let mut request = self
            .client
            .post(self.endpoint())
            .timeout(self.timeout)
            .json(&Value::Object(body));
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }

        let response = request.send().await.map_err(|err| {
            if err.is_timeout() {
                ModelError::Timeout
            } else {
                ModelError::Request(err.to_string())
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ModelError::Http {
                status: status.as_u16(),
                body,
            });
        }

        let response: ChatResponse = response
            .json()
            .await
            .map_err(|err| ModelError::Protocol(err.to_string()))?;
        let choice = response
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| ModelError::Protocol("response contained no choices".into()))?;

        let response_tool_calls = choice.message.tool_calls.unwrap_or_default();
        let mut tool_calls = Vec::with_capacity(response_tool_calls.len());
        for (index, call) in response_tool_calls.into_iter().enumerate() {
            let args = match call.function.arguments {
                None | Some(Value::Null) => Value::Object(Map::new()),
                Some(Value::String(raw)) if raw.trim().is_empty() => Value::Object(Map::new()),
                Some(Value::String(raw)) => serde_json::from_str(&raw).map_err(|err| {
                    ModelError::Protocol(format!(
                        "tool call {} has invalid JSON arguments: {err}",
                        call.id
                    ))
                })?,
                Some(value) => value,
            };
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
            text: choice.message.content,
            tool_calls,
        })
    }
}

fn message_json(message: &Message) -> Value {
    let mut object = Map::new();
    object.insert("role".into(), Value::String(message.role.clone()));
    object.insert(
        "content".into(),
        message
            .content
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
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
    Value::Object(object)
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
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: ResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ResponseMessage {
    #[serde(default)]
    content: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_tool_calls_are_wire_compatible() {
        let call = ToolCall::new("call_1", "read_file", json!({"path": "a.txt"}));
        let message = Message::assistant(None, vec![call]);
        let value = message_json(&message);
        assert_eq!(value["tool_calls"][0]["id"], "call_1");
        assert_eq!(value["tool_calls"][0]["function"]["name"], "read_file");
        assert!(value["tool_calls"][0]["function"]["arguments"].is_string());
    }
}
