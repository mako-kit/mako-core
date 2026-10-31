use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::CapabilityError;
use crate::tools::ToolRegistry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub instructions: String,
    pub allowed_tools: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SkillManifest {
    name: String,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    instructions_file: Option<String>,
    #[serde(default)]
    allowed_tools: Vec<String>,
}

pub fn load_skill(dir: &Path) -> Result<Skill, CapabilityError> {
    let manifest_path = dir.join("skill.json");
    let raw = std::fs::read_to_string(&manifest_path).map_err(|err| {
        CapabilityError::Skill(format!("read `{}`: {err}", manifest_path.display()))
    })?;
    let manifest: SkillManifest = serde_json::from_str(&raw).map_err(|err| {
        CapabilityError::Skill(format!("parse `{}`: {err}", manifest_path.display()))
    })?;

    let name = manifest.name.trim().to_owned();
    if name.is_empty() {
        return Err(CapabilityError::Skill(
            "skill name must not be empty".into(),
        ));
    }

    let instructions = match (manifest.instructions, manifest.instructions_file) {
        (Some(_), Some(_)) => {
            return Err(CapabilityError::Skill(
                "skill must set only one of instructions and instructions_file".into(),
            ))
        }
        (Some(text), None) => text,
        (None, Some(file)) => read_instructions(dir, &file)?,
        (None, None) => {
            return Err(CapabilityError::Skill(
                "skill must set instructions or instructions_file".into(),
            ))
        }
    };
    if instructions.trim().is_empty() {
        return Err(CapabilityError::Skill(
            "skill instructions must not be empty".into(),
        ));
    }

    let mut seen = BTreeSet::new();
    let mut allowed_tools = Vec::with_capacity(manifest.allowed_tools.len());
    for tool in manifest.allowed_tools {
        let tool = tool.trim().to_owned();
        if tool.is_empty() {
            return Err(CapabilityError::Skill(
                "skill allowed_tools entries must not be empty".into(),
            ));
        }
        if !seen.insert(tool.clone()) {
            return Err(CapabilityError::Skill(format!(
                "skill allowed_tools contains duplicate `{tool}`"
            )));
        }
        allowed_tools.push(tool);
    }

    Ok(Skill {
        name,
        instructions,
        allowed_tools,
    })
}

fn read_instructions(dir: &Path, file: &str) -> Result<String, CapabilityError> {
    let candidate = PathBuf::from(file);
    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        dir.join(candidate)
    };
    let canonical_dir = std::fs::canonicalize(dir)
        .map_err(|err| CapabilityError::Skill(format!("resolve skill dir: {err}")))?;
    let canonical = std::fs::canonicalize(&candidate).map_err(|err| {
        CapabilityError::Skill(format!(
            "read instructions `{}`: {err}",
            candidate.display()
        ))
    })?;
    if !canonical.starts_with(&canonical_dir) {
        return Err(CapabilityError::Skill(
            "instructions_file must stay inside the skill directory".into(),
        ));
    }
    std::fs::read_to_string(&canonical)
        .map_err(|err| CapabilityError::Skill(format!("read `{}`: {err}", canonical.display())))
}

/// Keep only whitelisted tools. A whitelist entry that names a missing tool is
/// a configuration error; silently producing a smaller registry would hide a
/// typo at exactly the point the whitelist is supposed to be authoritative.
pub fn filter_registry(
    registry: &ToolRegistry,
    skill: &str,
    allowed: &[String],
) -> Result<ToolRegistry, CapabilityError> {
    let mut filtered = ToolRegistry::new();
    for name in allowed {
        let tool = registry
            .get(name)
            .ok_or_else(|| CapabilityError::UnknownTool {
                skill: skill.to_owned(),
                tool: name.clone(),
            })?;
        filtered.register_arc(tool)?;
    }
    Ok(filtered)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::taskmemo::detailbook::DetailKind;
    use crate::tools::{Tool, ToolEffect, ToolError, ToolOutput, ToolSpec};

    struct NamedTool {
        spec: ToolSpec,
    }

    impl NamedTool {
        fn new(name: &str) -> Self {
            Self {
                spec: ToolSpec {
                    name: name.into(),
                    description: name.into(),
                    parameters: json!({"type": "object"}),
                    idempotent: true,
                },
            }
        }
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn effect(&self) -> ToolEffect {
            ToolEffect::ReadOnly
        }

        async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::success(
                DetailKind::Generic,
                b"ok".to_vec(),
                "ok",
            ))
        }
    }

    fn write_skill(
        instructions: &str,
        allowed: &[&str],
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let manifest = json!({
            "name": "review",
            "instructions": instructions,
            "allowed_tools": allowed,
        });
        std::fs::write(dir.path().join("skill.json"), manifest.to_string()).unwrap();
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    #[test]
    fn loads_a_valid_skill_and_rejects_bad_manifests() {
        let (_dir, path) = write_skill("follow the review checklist", &["read_file"]);
        let skill = load_skill(&path).unwrap();
        assert_eq!(skill.name, "review");
        assert_eq!(skill.instructions, "follow the review checklist");
        assert_eq!(skill.allowed_tools, ["read_file"]);

        let missing = load_skill(std::path::Path::new("/no/such/skill")).unwrap_err();
        assert!(missing.to_string().contains("skill.json"));

        let (dir, _) = (tempfile::tempdir().unwrap(), ());
        std::fs::write(dir.path().join("skill.json"), "{not json").unwrap();
        assert!(load_skill(dir.path()).is_err());

        let (dir, _) = (tempfile::tempdir().unwrap(), ());
        std::fs::write(
            dir.path().join("skill.json"),
            json!({"name": "x", "instructions": "x", "allowed_tools": []}).to_string(),
        )
        .unwrap();
        assert!(load_skill(dir.path()).is_ok());
    }

    #[test]
    fn filter_rejects_unknown_tools_and_keeps_order() {
        let mut registry = ToolRegistry::new();
        registry.register(NamedTool::new("read_file")).unwrap();
        registry.register(NamedTool::new("write_file")).unwrap();
        let filtered = filter_registry(
            &registry,
            "review",
            &["write_file".into(), "read_file".into()],
        )
        .unwrap();
        assert_eq!(
            filtered
                .specs()
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            ["read_file", "write_file"]
        );
        assert!(filter_registry(&registry, "review", &["missing".into()]).is_err());
    }

    #[test]
    fn instructions_file_must_stay_inside_the_skill_directory() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            dir.path().join("skill.json"),
            json!({
                "name": "x",
                "instructions_file": outside.path(),
                "allowed_tools": []
            })
            .to_string(),
        )
        .unwrap();
        assert!(load_skill(dir.path()).is_err());
    }

    #[test]
    fn tool_arc_can_be_shared_without_clone_errors() {
        let mut registry = ToolRegistry::new();
        registry.register(NamedTool::new("read_file")).unwrap();
        let _arc: Arc<dyn Tool> = registry.get("read_file").unwrap();
    }
}
