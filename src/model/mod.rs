//! Model client contract and OpenAI-compatible implementation.

pub mod openai;

use serde::{Deserialize, Serialize};
use thiserror::Error;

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

    #[error("image was not resolved before reaching the model client")]
    UnresolvedImage,

    #[error("images are only allowed in user messages, got role `{0}`")]
    ImageInNonUserMessage(String),
}

#[async_trait::async_trait]
pub trait ModelClient: Send + Sync {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ModelReply, ModelError>;

    /// Whether this client can carry image blocks. The engine always resolves
    /// Blob references before calling `chat`; clients decide whether to accept
    /// the resulting image URLs.
    fn supports_images(&self) -> bool {
        false
    }
}
