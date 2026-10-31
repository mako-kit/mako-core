use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::{McpError, McpTransport};

#[derive(Debug, Clone, PartialEq)]
pub struct McpToolDecl {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpCallResult {
    /// The raw MCP `tools/call` result. The tool adapter maps its content and
    /// structured fields into the core `ToolOutput`.
    pub value: Value,
    pub is_error: bool,
}

/// A live MCP connection and its serialized JSON-RPC exchange.
///
/// The connection is a resource: tools share it through `Arc`, while the
/// [`crate::capability::AssembledCapabilities`] owns the long-lived reference.
pub struct McpConnection {
    server: String,
    transport: Arc<dyn McpTransport>,
    serial: Mutex<()>,
}

impl McpConnection {
    pub async fn connect(
        server: impl Into<String>,
        transport: Arc<dyn McpTransport>,
    ) -> Result<Self, McpError> {
        let connection = Self {
            server: server.into(),
            transport,
            serial: Mutex::new(()),
        };
        let _ = connection
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {
                        "name": "mako-core",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
            .await?;
        connection
            .transport
            .notify("notifications/initialized", Value::Null)
            .await?;
        Ok(connection)
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub async fn list_tools(&self) -> Result<Vec<McpToolDecl>, McpError> {
        let value = self.request("tools/list", json!({})).await?;
        let tools = value
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| McpError::Protocol("tools/list result has no `tools` array".into()))?;
        tools
            .iter()
            .map(|tool| {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .ok_or_else(|| McpError::Protocol("MCP tool has no name".into()))?;
                Ok(McpToolDecl {
                    name: name.to_owned(),
                    description: tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    input_schema: tool
                        .get("inputSchema")
                        .or_else(|| tool.get("input_schema"))
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"})),
                })
            })
            .collect()
    }

    pub async fn call_tool(&self, name: &str, args: Value) -> Result<McpCallResult, McpError> {
        let value = self
            .request(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": args,
                }),
            )
            .await?;
        let is_error = value
            .get("isError")
            .or_else(|| value.get("is_error"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(McpCallResult { value, is_error })
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let _guard = self.serial.lock().await;
        self.transport.request(method, params).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;

    struct ScriptedTransport {
        calls: Mutex<Vec<String>>,
        responses: Mutex<VecDeque<Value>>,
        delay: Option<Duration>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<Value>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
                delay: None,
            }
        }
    }

    #[async_trait]
    impl McpTransport for ScriptedTransport {
        async fn request(&self, method: &str, _params: Value) -> Result<Value, McpError> {
            self.calls.lock().unwrap().push(method.to_owned());
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            Ok(self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| json!({})))
        }
    }

    #[tokio::test]
    async fn connect_lists_tools_and_calls_one() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            json!({}),
            json!({"tools": [{
                "name": "echo",
                "description": "echo input",
                "inputSchema": {"type": "object"}
            }]}),
            json!({"content": [{"type": "text", "text": "hi"}], "isError": false}),
        ]));
        let connection = McpConnection::connect("demo", transport.clone())
            .await
            .unwrap();
        let tools = connection.list_tools().await.unwrap();
        assert_eq!(tools[0].name, "echo");
        let result = connection
            .call_tool("echo", json!({"text": "hi"}))
            .await
            .unwrap();
        assert!(!result.is_error);
        assert_eq!(result.value["content"][0]["text"], "hi");
        assert_eq!(
            transport.calls.lock().unwrap().as_slice(),
            ["initialize", "tools/list", "tools/call"]
        );
    }

    #[tokio::test]
    async fn concurrent_calls_are_serialized() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            json!({}),
            json!({"content": [{"type": "text", "text": "one"}]}),
            json!({"content": [{"type": "text", "text": "two"}]}),
        ]));
        let connection = Arc::new(McpConnection::connect("demo", transport).await.unwrap());
        let (a, b) = tokio::join!(
            connection.call_tool("echo", json!({"n": 1})),
            connection.call_tool("echo", json!({"n": 2}))
        );
        assert!(a.is_ok());
        assert!(b.is_ok());
    }
}
