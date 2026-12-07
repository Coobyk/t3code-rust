//! Model selection and runtime policy as adapters consume them.
//!
//! The generated wire types keep these loosely typed for forward
//! compatibility; adapters need the decoded shape.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use t3rs_contracts::{ProviderInstanceId, ProviderInteractionMode, RuntimeMode};

/// "Use the provider's own default": a sentinel, never sent as a model id.
pub const DEFAULT_MODEL_SENTINEL: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OptionValue {
    Bool(bool),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionSelection {
    pub id: String,
    pub value: OptionValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelSelection {
    #[serde(rename = "instanceId")]
    pub instance_id: ProviderInstanceId,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<OptionSelection>>,
}

impl ModelSelection {
    pub fn new(instance_id: ProviderInstanceId, model: impl Into<String>) -> Self {
        Self {
            instance_id,
            model: model.into(),
            options: None,
        }
    }

    pub fn string_option(&self, id: &str) -> Option<&str> {
        self.options
            .as_deref()?
            .iter()
            .find_map(|option| match (&option.value, option.id == id) {
                (OptionValue::Text(text), true) => Some(text.as_str()),
                _ => None,
            })
    }

    pub fn bool_option(&self, id: &str) -> Option<bool> {
        self.options
            .as_deref()?
            .iter()
            .find_map(|option| match (&option.value, option.id == id) {
                (OptionValue::Bool(value), true) => Some(*value),
                _ => None,
            })
    }

    /// The model id to send to the provider, or `None` to inherit its default.
    pub fn explicit_model(&self) -> Option<&str> {
        let model = self.model.trim();
        (!model.is_empty() && !model.eq_ignore_ascii_case(DEFAULT_MODEL_SENTINEL)).then_some(model)
    }
}

impl<'de> Deserialize<'de> for ModelSelection {
    /// Accepts the legacy `provider` key for the instance id, and options as
    /// either an array of selections or an `{id: value}` map.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let raw = Value::deserialize(deserializer)?;
        let instance = raw
            .get("instanceId")
            .filter(|v| !v.is_null())
            .or_else(|| raw.get("provider").filter(|v| v.is_string()))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| D::Error::custom("model selection needs an instanceId"))?;
        let model = raw
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| D::Error::custom("model selection needs a model"))?;
        let options = match raw.get("options") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|item| serde_json::from_value(item.clone()).map_err(D::Error::custom))
                    .collect::<Result<Vec<OptionSelection>, _>>()?,
            ),
            Some(Value::Object(map)) => Some(
                map.iter()
                    .map(|(id, value)| {
                        serde_json::from_value(value.clone())
                            .map(|value| OptionSelection {
                                id: id.clone(),
                                value,
                            })
                            .map_err(D::Error::custom)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Some(_) => return Err(D::Error::custom("model selection options must be a list")),
        };
        Ok(Self {
            instance_id: ProviderInstanceId::new(instance),
            model: model.to_owned(),
            options,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFolder {
    pub name: String,
    pub path: String,
    #[serde(rename = "isGitRepository")]
    pub is_git_repository: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeWorkspace {
    pub folders: Vec<WorkspaceFolder>,
    #[serde(rename = "extraRoots")]
    pub extra_roots: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimePolicy {
    #[serde(rename = "runtimeMode")]
    pub runtime_mode: RuntimeMode,
    #[serde(rename = "interactionMode")]
    pub interaction_mode: ProviderInteractionMode,
    pub cwd: Option<String>,
    #[serde(
        rename = "approvalPolicy",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub approval_policy: Option<Value>,
    #[serde(
        rename = "sandboxPolicy",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub sandbox_policy: Option<Value>,
    #[serde(
        rename = "maxRuntimeMode",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub max_runtime_mode: Option<RuntimeMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<RuntimeWorkspace>,
}

impl RuntimePolicy {
    pub fn new(runtime_mode: RuntimeMode, cwd: Option<String>) -> Self {
        Self {
            runtime_mode,
            interaction_mode: ProviderInteractionMode::Default,
            cwd,
            approval_policy: None,
            sandbox_policy: None,
            max_runtime_mode: None,
            workspace: None,
        }
    }

    /// Full access with no explicit approval or sandbox override.
    pub fn is_unrestricted_full_access(&self) -> bool {
        self.runtime_mode == RuntimeMode::FullAccess
            && self.approval_policy.is_none()
            && self.sandbox_policy.is_none()
    }

    pub fn is_plan(&self) -> bool {
        self.interaction_mode == ProviderInteractionMode::Plan
    }
}

/// How an adapter wants a selection change applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionTransitionPlan {
    ApplyOnNextTurn,
    RestartSession,
    CreateWithHandoff,
    Reject { reason: String },
}

/// ACP sessions switch models only when the agent advertised the capability.
pub fn acp_selection_transition(
    current: &ModelSelection,
    target: &ModelSelection,
    supports_model_switch_in_session: bool,
) -> SelectionTransitionPlan {
    if current.model != target.model && !supports_model_switch_in_session {
        return SelectionTransitionPlan::Reject {
            reason: "The active ACP session does not expose a model-switch capability.".to_owned(),
        };
    }
    SelectionTransitionPlan::ApplyOnNextTurn
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_legacy_provider_key_and_option_map() {
        let selection: ModelSelection = serde_json::from_value(json!({
            "provider": "kiro",
            "model": " auto ",
            "options": {"effortLevel": "high", "fast": true}
        }))
        .unwrap();
        assert_eq!(selection.instance_id.as_str(), "kiro");
        assert_eq!(selection.model, "auto");
        assert_eq!(selection.string_option("effortLevel"), Some("high"));
        assert_eq!(selection.bool_option("fast"), Some(true));
        assert_eq!(selection.string_option("fast"), None);
    }

    #[test]
    fn default_is_a_sentinel_not_a_model_id() {
        let instance = ProviderInstanceId::new("pi");
        assert_eq!(
            ModelSelection::new(instance.clone(), "Default").explicit_model(),
            None
        );
        assert_eq!(
            ModelSelection::new(instance, "anthropic/claude").explicit_model(),
            Some("anthropic/claude")
        );
    }

    #[test]
    fn acp_transition_rejects_unsupported_model_switch() {
        let instance = ProviderInstanceId::new("fx");
        let a = ModelSelection::new(instance.clone(), "a");
        let b = ModelSelection::new(instance, "b");
        assert!(matches!(
            acp_selection_transition(&a, &b, false),
            SelectionTransitionPlan::Reject { .. }
        ));
        assert_eq!(
            acp_selection_transition(&a, &b, true),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
        assert_eq!(
            acp_selection_transition(&a, &a, false),
            SelectionTransitionPlan::ApplyOnNextTurn
        );
    }
}
