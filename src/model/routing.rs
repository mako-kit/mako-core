//! Host-declared routing data. No model discovery or name-based capabilities.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapability {
    Chat,
    Tools,
    Image,
    ReasoningEffort,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingMode {
    Auto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCandidate {
    pub model: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub capabilities: Vec<ModelCapability>,
    #[serde(default)]
    pub context_profile: Option<ModelContextProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRouting {
    pub mode: RoutingMode,
    #[serde(default)]
    pub requires: Vec<ModelCapability>,
    pub candidates: Vec<ModelCandidate>,
}

impl ModelRouting {
    pub fn validate(&self) -> Result<(), ModelError> {
        let mut seen = std::collections::HashSet::new();
        if self.candidates.is_empty() || self.candidates.len() > 64 {
            return Err(ModelError::UnsupportedParameter(
                "routing requires 1..=64 candidates".into(),
            ));
        }
        for candidate in &self.candidates {
            validate_model_name(&candidate.model)?;
            if !seen.insert(&candidate.model) {
                return Err(ModelError::UnsupportedParameter(
                    "routing contains duplicate models".into(),
                ));
            }
            if let Some(profile) = &candidate.context_profile {
                profile.validate()?;
            }
        }
        Ok(())
    }

    pub(crate) fn eligible(
        &self,
        tools: bool,
        images: bool,
        effort: ReasoningEffort,
    ) -> Vec<&ModelCandidate> {
        let mut needs = self.requires.clone();
        needs.push(ModelCapability::Chat);
        if tools {
            needs.push(ModelCapability::Tools);
        }
        if images {
            needs.push(ModelCapability::Image);
        }
        if effort != ReasoningEffort::Auto {
            needs.push(ModelCapability::ReasoningEffort);
        }
        let mut candidates: Vec<_> = self
            .candidates
            .iter()
            .filter(|candidate| {
                needs
                    .iter()
                    .all(|need| candidate.capabilities.contains(need))
            })
            .collect();
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.priority));
        candidates
    }
}

pub(crate) fn validate_model_name(model: &str) -> Result<(), ModelError> {
    if model.trim().is_empty()
        || model.trim().eq_ignore_ascii_case("auto")
        || model.len() > 256
        || model.chars().any(char::is_control)
    {
        return Err(ModelError::UnsupportedParameter(
            "model must be a concrete nonempty ID, never auto (maximum 256 bytes, no controls)"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_declared_capabilities_qualify_and_priority_ties_are_stable() {
        let routing: ModelRouting =
            serde_json::from_value(json!({"mode":"auto","requires":["tools"],"candidates":[
                {"model":"unknown","priority":100},
                {"model":"first","priority":10,"capabilities":["chat","tools","image"]},
                {"model":"second","priority":10,"capabilities":["chat","tools"]}
            ]}))
            .unwrap();
        routing.validate().unwrap();
        assert_eq!(
            routing
                .eligible(true, false, ReasoningEffort::Auto)
                .iter()
                .map(|c| c.model.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(
            routing
                .eligible(true, true, ReasoningEffort::Auto)
                .iter()
                .map(|c| c.model.as_str())
                .collect::<Vec<_>>(),
            ["first"]
        );
        assert!(routing
            .eligible(true, false, ReasoningEffort::High)
            .is_empty());
        assert!(
            super::super::openai::OpenAiClient::new("http://127.0.0.1:1", "fake", "manual")
                .with_routing(Some(routing))
                .supports_images()
        );
    }

    #[test]
    fn auto_is_never_a_model_and_manual_and_routing_are_exclusive() {
        for model in ["auto", " AUTO ", "", "bad\nmodel"] {
            assert!(validate_model_name(model).is_err());
        }
        let routing: ModelRouting = serde_json::from_value(
            json!({"mode":"auto","candidates":[{"model":"a","capabilities":["chat"]}]}),
        )
        .unwrap();
        let client =
            super::super::openai::OpenAiClient::new("http://127.0.0.1:1", "fake", "manual");
        assert!(client
            .resolve_run_options(&RunOptions {
                model: Some("a".into()),
                routing: Some(routing.clone()),
                reasoning_effort: None
            })
            .is_err());
        let mut duplicate = routing.clone();
        duplicate.candidates.push(duplicate.candidates[0].clone());
        assert!(duplicate.validate().is_err());
        let resolved = client
            .resolve_run_options(&RunOptions {
                routing: Some(routing),
                ..RunOptions::default()
            })
            .unwrap();
        assert!(resolved.routing.unwrap().candidates[0]
            .context_profile
            .is_some());
    }
}
