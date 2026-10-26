//! Filesystem tools with a workspace sandbox.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::taskmemo::detailbook::DetailKind;
use crate::tool::{Tool, ToolConfig, ToolError, ToolOutput, ToolSpec};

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

    fn needs_confirm(&self, _args: &Value) -> bool {
        false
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

    fn needs_confirm(&self, _args: &Value) -> bool {
        true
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

fn required_string(args: &Value, tool: &str, field: &str) -> Result<String, ToolError> {
    args.get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolError::invalid(tool, format!("missing non-empty string `{field}`")))
}

fn validate_relative(path: &str) -> Result<PathBuf, ToolError> {
    let path = Path::new(path);
    if path.is_absolute() {
        return Err(ToolError::invalid(
            "filesystem",
            "absolute paths are not allowed",
        ));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ToolError::PathOutsideWorkspace(path.to_path_buf()));
            }
        }
    }
    Ok(path.to_path_buf())
}

fn workspace_root(config: &ToolConfig) -> Result<PathBuf, ToolError> {
    fs::canonicalize(&config.workspace_root).map_err(|source| ToolError::Io {
        path: config.workspace_root.clone(),
        source,
    })
}

fn resolve_existing(config: &ToolConfig, path: &str) -> Result<PathBuf, ToolError> {
    let root = workspace_root(config)?;
    let relative = validate_relative(path)?;
    let candidate = root.join(relative);
    let canonical = fs::canonicalize(&candidate).map_err(|source| ToolError::Io {
        path: candidate,
        source,
    })?;
    if !canonical.starts_with(&root) {
        return Err(ToolError::PathOutsideWorkspace(PathBuf::from(path)));
    }
    Ok(canonical)
}

fn resolve_for_write(config: &ToolConfig, path: &str) -> Result<PathBuf, ToolError> {
    let root = workspace_root(config)?;
    let relative = validate_relative(path)?;
    let candidate = root.join(relative);

    // If the destination already exists, resolve it too. Without this check a
    // symlink at the final component could redirect the write outside the
    // workspace even though its parent directory is inside.
    match fs::symlink_metadata(&candidate) {
        Ok(_) => {
            let canonical = fs::canonicalize(&candidate).map_err(|source| ToolError::Io {
                path: candidate,
                source,
            })?;
            if !canonical.starts_with(&root) {
                return Err(ToolError::PathOutsideWorkspace(PathBuf::from(path)));
            }
            return Ok(canonical);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ToolError::Io {
                path: candidate,
                source,
            });
        }
    }

    // Check the existing ancestor after symlink resolution. This catches a
    // workspace subdirectory that is a symlink to somewhere outside the root.
    let mut ancestor = candidate.parent();
    while let Some(parent) = ancestor {
        if parent.exists() {
            let canonical_parent = fs::canonicalize(parent).map_err(|source| ToolError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
            if !canonical_parent.starts_with(&root) {
                return Err(ToolError::PathOutsideWorkspace(PathBuf::from(path)));
            }
            break;
        }
        ancestor = parent.parent();
    }

    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[tokio::test]
    async fn traversal_is_rejected() {
        let dir = tempdir().unwrap();
        let read = ReadFileTool::new(config(dir.path()));
        assert!(read
            .execute(json!({"path": "../outside.txt"}))
            .await
            .is_err());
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
