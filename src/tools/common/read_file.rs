//! `read_file` tool.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::fs::File;
use std::io::Read;

use crate::taskmemo::detailbook::DetailKind;
use crate::tools::{Tool, ToolConfig, ToolEffect, ToolError, ToolExecution, ToolOutput, ToolSpec};

use super::{required_string, resolve_existing};

pub struct ReadFileTool {
    spec: ToolSpec,
    config: ToolConfig,
}

impl ReadFileTool {
    pub fn new(config: ToolConfig) -> Self {
        Self {
            spec: ToolSpec {
                name: "read_file".into(),
                description: "Read a file from the task workspace. The full raw content is stored in the DetailBook by the engine.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root" }
                    },
                    "required": ["path"]
                }),
                idempotent: true,
            },
            config,
        }
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn execution(&self) -> ToolExecution {
        ToolExecution::InProcess
    }

    async fn execute(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let path_text = required_string(&args, "read_file", "path")?;
        let path = resolve_existing(&self.config, &path_text)?;
        let limit = self.config.max_output_bytes;

        let file = File::open(&path).map_err(|source| ToolError::Io {
            path: path.clone(),
            source,
        })?;
        let mut content = Vec::new();
        file.take(limit as u64 + 1)
            .read_to_end(&mut content)
            .map_err(|source| ToolError::Io {
                path: path.clone(),
                source,
            })?;
        let truncated = content.len() > limit;
        if truncated {
            content.truncate(limit);
        }

        let summary = if truncated {
            format!("read {} (first {} bytes; truncated)", path_text, limit)
        } else {
            format!("read {} ({} bytes)", path_text, content.len())
        };
        Ok(
            ToolOutput::success(DetailKind::FileRead, content, summary).with_metadata(json!({
                "path": path_text,
                "truncated": truncated,
                "max_output_bytes": limit
            })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Duration;
    use tempfile::tempdir;

    fn config(root: &Path) -> ToolConfig {
        ToolConfig {
            workspace_root: root.to_path_buf(),
            timeout: Duration::from_secs(5),
            max_output_bytes: 1024,
        }
    }

    #[tokio::test]
    async fn traversal_is_rejected() {
        let dir = tempdir().unwrap();
        let read = ReadFileTool::new(config(dir.path()));
        assert!(read
            .execute(json!({"path": "../outside.txt"}))
            .await
            .is_err());
    }
}
