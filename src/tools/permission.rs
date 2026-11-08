//! Generic tool admission and confirmation policy.
//!
//! Core treats tool names and arguments as opaque. Filesystem, network, and
//! credential policy belongs to the adapter that executes those capabilities.

use std::collections::BTreeSet;
use std::str::FromStr;

use serde_json::Value;

use super::ToolExecution;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffect {
    ReadOnly,
    SideEffect,
}

impl FromStr for ToolEffect {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read_only" | "read-only" => Ok(Self::ReadOnly),
            "side_effect" | "side-effect" => Ok(Self::SideEffect),
            other => Err(format!("unknown tool effect `{other}`")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    ReadOnly,
    OnRequest,
    FullAccess,
}

impl FromStr for ApprovalMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read-only" | "read_only" => Ok(Self::ReadOnly),
            "on-request" | "on_request" => Ok(Self::OnRequest),
            "full-access" | "full_access" => Ok(Self::FullAccess),
            other => Err(format!("unknown approval_mode `{other}`")),
        }
    }
}

pub struct ToolPolicyRequest<'a> {
    pub tool: &'a str,
    pub effect: ToolEffect,
    pub execution: ToolExecution,
    pub arguments: &'a Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Confirm { remember: bool },
    Deny { reason: String },
}

pub trait ToolPolicy: Send + Sync {
    fn evaluate(&self, request: ToolPolicyRequest<'_>) -> PolicyDecision;
}

#[derive(Debug, Clone)]
pub struct SimpleToolPolicy {
    allowed_tools: BTreeSet<String>,
    approval_mode: ApprovalMode,
}

impl SimpleToolPolicy {
    pub fn new(
        allowed_tools: impl IntoIterator<Item = String>,
        approval_mode: ApprovalMode,
    ) -> Self {
        Self {
            allowed_tools: allowed_tools.into_iter().collect(),
            approval_mode,
        }
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.approval_mode
    }

    pub fn allowed_tools(&self) -> impl Iterator<Item = &str> {
        self.allowed_tools.iter().map(String::as_str)
    }
}

impl Default for SimpleToolPolicy {
    fn default() -> Self {
        Self::new(Vec::new(), ApprovalMode::OnRequest)
    }
}

impl ToolPolicy for SimpleToolPolicy {
    fn evaluate(&self, request: ToolPolicyRequest<'_>) -> PolicyDecision {
        if !self.allowed_tools.is_empty() && !self.allowed_tools.contains(request.tool) {
            return PolicyDecision::Deny {
                reason: "tool is not in allowed_tools".into(),
            };
        }

        if request.effect == ToolEffect::ReadOnly {
            return PolicyDecision::Allow;
        }

        match self.approval_mode {
            ApprovalMode::ReadOnly => PolicyDecision::Deny {
                reason: "side-effect tools are disabled by read-only policy".into(),
            },
            ApprovalMode::OnRequest => PolicyDecision::Confirm { remember: true },
            ApprovalMode::FullAccess => PolicyDecision::Allow,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request<'a>(
        tool: &'a str,
        effect: ToolEffect,
        arguments: &'a Value,
    ) -> ToolPolicyRequest<'a> {
        ToolPolicyRequest {
            tool,
            effect,
            execution: ToolExecution::InProcess,
            arguments,
        }
    }

    #[test]
    fn default_allows_reads_and_confirms_side_effects() {
        let policy = SimpleToolPolicy::default();
        let args = json!({"path": "../opaque"});
        assert_eq!(
            policy.evaluate(request("inspect", ToolEffect::ReadOnly, &args)),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(request("mutate", ToolEffect::SideEffect, &args)),
            PolicyDecision::Confirm { remember: true }
        );
    }

    #[test]
    fn policy_does_not_interpret_arguments() {
        let policy = SimpleToolPolicy::new(["host".into()], ApprovalMode::FullAccess);
        let args = json!({"path": "../logical-id", "url": "device://opaque"});
        assert_eq!(
            policy.evaluate(request("host", ToolEffect::SideEffect, &args)),
            PolicyDecision::Allow
        );
    }
}
