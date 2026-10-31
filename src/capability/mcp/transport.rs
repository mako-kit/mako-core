use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use std::process::Stdio;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use super::McpError;
use crate::capability::McpServerSpec;

/// One JSON-RPC request/response channel.
///
/// Implementations are deliberately replaceable: the connection and tool
/// layers never need to know whether the bytes came from a child process or a
/// test double.
#[async_trait]
pub trait McpTransport: Send + Sync {
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError>;

    /// JSON-RPC notifications have no response. The default keeps simple test
    /// transports focused on the two request methods they actually script.
    async fn notify(&self, _method: &str, _params: Value) -> Result<(), McpError> {
        Ok(())
    }
}

struct StdioInner {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// MCP over a child process using JSON-RPC over stdio.
///
/// Both directions use the MCP stdio framing: a `Content-Length` header,
/// a blank line, then exactly that many bytes of JSON.
pub struct StdioTransport {
    timeout: Duration,
    next_id: AtomicU64,
    inner: Mutex<StdioInner>,
}

impl StdioTransport {
    pub(crate) async fn spawn(
        server: &str,
        spec: &McpServerSpec,
        timeout: Duration,
    ) -> Result<Self, McpError> {
        let mut command = Command::new(&spec.command);
        command
            .args(&spec.args)
            .envs(spec.env.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|source| McpError::Spawn {
            server: server.to_owned(),
            source,
        })?;
        let stdin = child.stdin.take().ok_or_else(|| McpError::Spawn {
            server: server.to_owned(),
            source: io::Error::new(io::ErrorKind::BrokenPipe, "stdin pipe unavailable"),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| McpError::Spawn {
            server: server.to_owned(),
            source: io::Error::new(io::ErrorKind::BrokenPipe, "stdout pipe unavailable"),
        })?;

        Ok(Self {
            timeout,
            next_id: AtomicU64::new(1),
            inner: Mutex::new(StdioInner {
                child,
                stdin,
                stdout: BufReader::new(stdout),
            }),
        })
    }

    async fn write_message(&self, message: &Value) -> Result<(), McpError> {
        let mut inner = self.inner.lock().await;
        if inner
            .child
            .try_wait()
            .map_err(|err| McpError::Protocol(err.to_string()))?
            .is_some()
        {
            return Err(McpError::Closed);
        }
        write_frame(&mut inner.stdin, message).await
    }

    async fn read_message(&self, expected_id: u64) -> Result<Value, McpError> {
        let mut inner = self.inner.lock().await;
        loop {
            let message = read_frame(&mut inner.stdout).await?;
            let Some(id) = message.get("id") else {
                // Notifications and server log messages are not responses to
                // the request we are waiting for.
                continue;
            };
            if id.as_u64() != Some(expected_id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_owned();
                return Err(McpError::ServerError {
                    code,
                    message: text,
                });
            }
            return message.get("result").cloned().ok_or_else(|| {
                McpError::Protocol("JSON-RPC response has neither result nor error".into())
            });
        }
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let exchange = async {
            self.write_message(&message).await?;
            self.read_message(id).await
        };
        tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| McpError::Timeout {
                method: method.to_owned(),
            })?
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let message = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        tokio::time::timeout(self.timeout, self.write_message(&message))
            .await
            .map_err(|_| McpError::Timeout {
                method: method.to_owned(),
            })?
    }
}

async fn write_frame<W>(writer: &mut W, message: &Value) -> Result<(), McpError>
where
    W: AsyncWrite + Unpin,
{
    let body = serde_json::to_vec(message)
        .map_err(|err| McpError::Protocol(format!("serialize request: {err}")))?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer
        .write_all(header.as_bytes())
        .await
        .map_err(|err| McpError::Protocol(format!("write request header: {err}")))?;
    writer
        .write_all(&body)
        .await
        .map_err(|err| McpError::Protocol(format!("write request body: {err}")))?;
    writer
        .flush()
        .await
        .map_err(|err| McpError::Protocol(format!("flush request: {err}")))
}

async fn read_frame<R>(reader: &mut R) -> Result<Value, McpError>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|err| McpError::Protocol(format!("read response: {err}")))?;
        if n == 0 {
            return Err(McpError::Closed);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if !trimmed.to_ascii_lowercase().starts_with("content-length:") {
            return Err(McpError::Protocol(
                "MCP stdio response must start with a Content-Length header".into(),
            ));
        }
        let length = trimmed
            .split_once(':')
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .ok_or_else(|| McpError::Protocol("invalid Content-Length header".into()))?;

        // Consume the remaining headers up to the blank line.
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|err| McpError::Protocol(format!("read headers: {err}")))?;
            if n == 0 {
                return Err(McpError::Closed);
            }
            if line.trim().is_empty() {
                break;
            }
        }

        let mut body = vec![0u8; length];
        reader
            .read_exact(&mut body)
            .await
            .map_err(|err| McpError::Protocol(format!("read framed body: {err}")))?;
        return serde_json::from_slice(&body)
            .map_err(|err| McpError::Protocol(format!("parse framed response: {err}")));
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{duplex, BufReader};

    use super::*;

    #[tokio::test]
    async fn content_length_frames_are_written_and_read_exactly() {
        let message = json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}});
        let body = serde_json::to_vec(&message).unwrap();
        let mut encoded = Vec::new();
        write_frame(&mut encoded, &message).await.unwrap();
        assert_eq!(
            encoded,
            [
                format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes(),
                body
            ]
            .concat()
        );

        let (mut writer, reader) = duplex(4096);
        let sent = message.clone();
        let task = tokio::spawn(async move {
            write_frame(&mut writer, &sent).await.unwrap();
        });
        let mut reader = BufReader::new(reader);
        assert_eq!(read_frame(&mut reader).await.unwrap(), message);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn newline_delimited_json_is_rejected() {
        let (mut writer, reader) = duplex(4096);
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1}\n")
            .await
            .unwrap();
        writer.shutdown().await.unwrap();
        let error = read_frame(&mut BufReader::new(reader)).await.unwrap_err();
        assert!(error.to_string().contains("Content-Length"));
    }

    #[test]
    fn stdio_transport_uses_the_server_name_for_spawn_errors() {
        let spec = McpServerSpec::new("/definitely/not/a/mako-mcp-server");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime
            .block_on(StdioTransport::spawn("demo", &spec, Duration::from_secs(1)))
            .err()
            .unwrap();
        assert!(error.to_string().contains("demo"));
    }
}
