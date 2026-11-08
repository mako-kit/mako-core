//! Cross-platform tools.

pub mod http;
pub mod read_file;
pub mod write_file;

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::config::ToolConfig;
use mako_core::ToolError;

pub(super) fn required_string(args: &Value, tool: &str, field: &str) -> Result<String, ToolError> {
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
                return Err(outside_workspace(path));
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

pub(super) fn resolve_existing(config: &ToolConfig, path: &str) -> Result<PathBuf, ToolError> {
    let root = workspace_root(config)?;
    let relative = validate_relative(path)?;
    let candidate = root.join(relative);
    let canonical = fs::canonicalize(&candidate).map_err(|source| ToolError::Io {
        path: candidate,
        source,
    })?;
    if !canonical.starts_with(&root) {
        return Err(outside_workspace(path));
    }
    Ok(canonical)
}

pub(super) fn resolve_for_write(config: &ToolConfig, path: &str) -> Result<PathBuf, ToolError> {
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
                return Err(outside_workspace(path));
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
                return Err(outside_workspace(path));
            }
            break;
        }
        ancestor = parent.parent();
    }

    Ok(candidate)
}

fn outside_workspace(path: impl AsRef<Path>) -> ToolError {
    ToolError::PermissionDenied {
        tool: "filesystem".into(),
        message: format!("path is outside the workspace: {}", path.as_ref().display()),
    }
}
