//! `write_file` tool.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;

use crate::taskmemo::detailbook::DetailKind;
use crate::tools::{Tool, ToolConfig, ToolEffect, ToolError, ToolOutput, ToolSpec};

use super::{required_string, resolve_for_write};

pub struct WriteFileTool {
    spec: ToolSpec,
    config: ToolConfig,
}

impl WriteFileTool {
    pub fn new(config: ToolConfig) -> Self {
        Self {
            spec: ToolSpec {
                name: "write_file".into(),
                description: "Write UTF-8 text to a file in the task workspace. This is a mutating operation and always requires confirmation.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root" },
                        "content": { "type": "string", "description": "Complete replacement content" }
                    },
                    "required": ["path", "content"]
                }),
                idempotent: false,
            },
            config,
        }
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Write
    }

    async fn execute(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let path_text = required_string(&args, "write_file", "path")?;
        let content = required_string(&args, "write_file", "content")?;
        if content.len() > self.config.max_output_bytes {
            return Err(ToolError::invalid(
                "write_file",
                format!(
                    "content is {} bytes; limit is {} bytes",
                    content.len(),
                    self.config.max_output_bytes
                ),
            ));
        }

        let path = resolve_for_write(&self.config, &path_text)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ToolError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let mut file = File::create(&path).map_err(|source| ToolError::Io {
            path: path.clone(),
            source,
        })?;
        file.write_all(content.as_bytes())
            .map_err(|source| ToolError::Io {
                path: path.clone(),
                source,
            })?;
        drop(file);

        Ok(ToolOutput::success(
            DetailKind::FileWrite,
            format!("wrote {} bytes to {}", content.len(), path_text).into_bytes(),
            format!("wrote {} ({} bytes)", path_text, content.len()),
        )
        .with_metadata(json!({
            "path": path_text,
            "bytes": content.len()
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::common::read_file::ReadFileTool;
    use crate::tools::Tool;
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
    async fn read_and_write_stay_inside_the_workspace() {
        let dir = tempdir().unwrap();
        let cfg = config(dir.path());
        let write = WriteFileTool::new(cfg.clone());
        write
            .execute(json!({"path": "nested/a.txt", "content": "hello"}))
            .await
            .unwrap();
        let read = ReadFileTool::new(cfg);
        let out = read.execute(json!({"path": "nested/a.txt"})).await.unwrap();
        assert_eq!(out.content, b"hello");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn writing_through_an_outside_symlink_is_rejected() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let link = dir.path().join("link");
        let target = outside.path().join("target");
        fs::write(&target, b"original").unwrap();
        symlink(&target, &link).unwrap();
        let write = WriteFileTool::new(config(dir.path()));

        assert!(write
            .execute(json!({"path": "link", "content": "escaped"}))
            .await
            .is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
    }
}
