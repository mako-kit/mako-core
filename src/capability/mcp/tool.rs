use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{McpCallResult, McpConnection, McpError, McpToolDecl};
use crate::taskmemo::detailbook::DetailKind;
use crate::tools::{Tool, ToolEffect, ToolError, ToolExecution, ToolOutput, ToolSpec};

pub struct McpTool {
    spec: ToolSpec,
    raw_name: String,
    connection: Arc<McpConnection>,
    effect: ToolEffect,
    timeout: Duration,
}

impl McpTool {
    pub fn new(
        server: &str,
        decl: McpToolDecl,
        connection: Arc<McpConnection>,
        effect: ToolEffect,
        timeout: Duration,
    ) -> Result<Self, McpError> {
        let raw_name = decl.name.trim().to_owned();
        if raw_name.is_empty() {
            return Err(McpError::Protocol("MCP tool has an empty name".into()));
        }
        let name = format!("mcp__{server}__{raw_name}");
        Ok(Self {
            spec: ToolSpec {
                name,
                description: decl.description,
                parameters: decl.input_schema,
                idempotent: false,
            },
            raw_name,
            connection,
            effect,
            timeout,
        })
    }

    pub fn raw_name(&self) -> &str {
        &self.raw_name
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        self.effect
    }

    fn execution(&self) -> ToolExecution {
        ToolExecution::InProcess
    }

    async fn execute(&self, args: Value) -> Result<ToolOutput, ToolError> {
        match tokio::time::timeout(
            self.timeout,
            self.connection.call_tool(&self.raw_name, args),
        )
        .await
        {
            Err(_) => Ok(ToolOutput::error(
                DetailKind::ToolError,
                format!("mcp call `{}` timed out", self.spec.name),
            )),
            Ok(Err(err)) => Ok(ToolOutput::error(DetailKind::ToolError, err.to_string())),
            Ok(Ok(result)) => Ok(map_result(&self.spec.name, result)),
        }
    }
}

fn map_result(name: &str, result: McpCallResult) -> ToolOutput {
    let value = &result.value;
    let text = value
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| {
                    if block.get("type").and_then(Value::as_str) == Some("text") {
                        block.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| serde_json::to_string(value).unwrap_or_else(|_| "{}".into()));

    let summary = text
        .lines()
        .next()
        .filter(|line| !line.is_empty())
        .unwrap_or(name)
        .chars()
        .take(240)
        .collect::<String>();

    let mut output = if result.is_error {
        ToolOutput::error(DetailKind::ToolError, text)
    } else {
        ToolOutput::success(DetailKind::Generic, text.into_bytes(), summary)
    };

    let structured = value
        .get("structuredContent")
        .or_else(|| value.get("structured_content"))
        .cloned()
        .unwrap_or(Value::Null);
    output.metadata = json!({
        "mcp_tool": name,
        "structured": structured,
    });
    output
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{json, Value};

    use super::*;
    use crate::capability::mcp::McpTransport;
    use crate::tools::Tool;

    struct OneShot(Value);

    #[async_trait]
    impl McpTransport for OneShot {
        async fn request(&self, _method: &str, _params: Value) -> Result<Value, McpError> {
            Ok(self.0.clone())
        }
    }

    struct SlowCall;

    #[async_trait]
    impl McpTransport for SlowCall {
        async fn request(&self, method: &str, _params: Value) -> Result<Value, McpError> {
            if method == "tools/call" {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(json!({}))
        }
    }

    async fn tool(response: Value, effect: ToolEffect) -> McpTool {
        let conn = Arc::new(
            McpConnection::connect("demo", Arc::new(OneShot(response)))
                .await
                .unwrap(),
        );
        McpTool::new(
            "demo",
            McpToolDecl {
                name: "echo".into(),
                description: "echo".into(),
                input_schema: json!({"type": "object"}),
            },
            conn,
            effect,
            Duration::from_secs(1),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn maps_text_metadata_and_errors() {
        let success = tool(
            json!({
                "content": [{"type": "text", "text": "hello"}],
                "structuredContent": {"n": 1}
            }),
            ToolEffect::SideEffect,
        )
        .await;
        assert_eq!(success.spec().name, "mcp__demo__echo");
        assert_eq!(success.effect(), ToolEffect::SideEffect);
        let output = success.execute(json!({})).await.unwrap();
        assert!(!output.is_error);
        assert_eq!(output.content, b"hello");
        assert_eq!(output.metadata["structured"]["n"], 1);

        let failure = tool(
            json!({"content": [{"type": "text", "text": "bad"}], "isError": true}),
            ToolEffect::SideEffect,
        )
        .await;
        let output = failure.execute(json!({})).await.unwrap();
        assert!(output.is_error);
        assert_eq!(output.content, b"bad");
    }

    #[tokio::test]
    async fn timeout_maps_to_a_tool_error() {
        let conn = Arc::new(
            McpConnection::connect("demo", Arc::new(SlowCall))
                .await
                .unwrap(),
        );
        let tool = McpTool::new(
            "demo",
            McpToolDecl {
                name: "slow".into(),
                description: "slow".into(),
                input_schema: json!({"type": "object"}),
            },
            conn,
            ToolEffect::SideEffect,
            Duration::from_millis(5),
        )
        .unwrap();

        let output = tool.execute(json!({})).await.unwrap();
        assert!(output.is_error);
        assert!(output.summary.contains("timed out"));
    }
}
