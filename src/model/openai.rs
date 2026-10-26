//! Minimal non-streaming client for OpenAI-compatible chat completion APIs.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::model::{
    ContentBlock, ImageSource, Message, ModelClient, ModelError, ModelReply, ToolCall,
};
use crate::tools::ToolSpec;

#[derive(Debug, Clone)]
pub struct OpenAiClient {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    timeout: Duration,
    image_support: bool,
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
            image_support: false,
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

    fn message_json(&self, message: &Message) -> Result<Value, ModelError> {
        if message.contains_images() {
            if !self.image_support {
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

#[async_trait::async_trait]
impl ModelClient for OpenAiClient {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError> {
        let messages = messages
            .iter()
            .map(|message| self.message_json(message))
            .collect::<Result<Vec<_>, _>>()?;

        let mut body = Map::new();
        body.insert("model".into(), Value::String(self.model.clone()));
        body.insert("messages".into(), Value::Array(messages));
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

    fn supports_images(&self) -> bool {
        self.image_support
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
    use crate::taskmemo::detailbook::{DetailKind, DetailRef};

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
}
