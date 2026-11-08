//! Shell command tool.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::process::Command;

use crate::config::ToolConfig;
use mako_core::{DetailKind, ErrorReason, Tool, ToolEffect, ToolError, ToolOutput, ToolSpec};

pub struct ShellTool {
    spec: ToolSpec,
    config: ToolConfig,
}

impl ShellTool {
    pub fn new(config: ToolConfig) -> Self {
        Self {
            spec: ToolSpec {
                name: "shell".into(),
                description: "Run a shell command in the task workspace. This is a mutating operation and always requires confirmation.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Command line to execute" },
                        "cwd": { "type": "string", "description": "Optional working directory relative to the workspace root" }
                    },
                    "required": ["command"]
                }),
                idempotent: false,
            },
            config,
        }
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::SideEffect
    }

    async fn execute(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let command_text = args
            .get("command")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ToolError::invalid("shell", "missing non-empty string `command`"))?;
        let cwd = resolve_cwd(&self.config, args.get("cwd").and_then(Value::as_str))?;

        let mut command = {
            let mut command = Command::new("sh");
            command.arg("-c").arg(command_text);
            command
        };

        command
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(self.config.timeout, command.output())
            .await
            .map_err(|_| ToolError::Timeout {
                tool: "shell".into(),
            })?
            .map_err(|err| ToolError::failed("shell", err.to_string()))?;

        let stdout_len = output.stdout.len();
        let stderr_len = output.stderr.len();
        let mut content = output.stdout;
        if stderr_len > 0 {
            if !content.is_empty() && !content.ends_with(b"\n") {
                content.push(b'\n');
            }
            content.extend_from_slice(b"[stderr]\n");
            content.extend_from_slice(&output.stderr);
        }
        let truncated = content.len() > self.config.max_output_bytes;
        if truncated {
            content.truncate(self.config.max_output_bytes);
        }

        let exit_code = output.status.code();
        let success = output.status.success();
        let summary = format!(
            "exit {} (stdout {} B, stderr {} B){}",
            exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".into()),
            stdout_len,
            stderr_len,
            if truncated { ", truncated" } else { "" }
        );
        Ok(ToolOutput {
            content,
            kind: DetailKind::ShellOutput,
            is_error: !success,
            error_reason: (!success).then_some(ErrorReason::ToolFailed),
            summary,
            metadata: json!({
                "command": command_text,
                "cwd": cwd.to_string_lossy().to_string(),
                "exit_code": exit_code,
                "stdout_bytes": stdout_len,
                "stderr_bytes": stderr_len,
                "truncated": truncated,
            }),
        })
    }
}

fn resolve_cwd(config: &ToolConfig, cwd: Option<&str>) -> Result<PathBuf, ToolError> {
    let root = std::fs::canonicalize(&config.workspace_root).map_err(|source| ToolError::Io {
        path: config.workspace_root.clone(),
        source,
    })?;
    let Some(cwd) = cwd else {
        return Ok(root);
    };
    let relative = Path::new(cwd);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Err(ToolError::PermissionDenied {
            tool: "shell".into(),
            message: format!("cwd is outside the workspace: {}", relative.display()),
        });
    }
    let candidate = root.join(relative);
    let canonical = std::fs::canonicalize(&candidate).map_err(|source| ToolError::Io {
        path: candidate,
        source,
    })?;
    if !canonical.starts_with(&root) {
        return Err(ToolError::PermissionDenied {
            tool: "shell".into(),
            message: format!("cwd is outside the workspace: {}", relative.display()),
        });
    }
    Ok(canonical)
}
