//! How a provider session follows a change of model, mode, or workspace.
//! Port of upstream `ProviderSessionTransitionPolicy`.

use t3rs_contracts::{
    Json, ProviderDriverKind, ProviderSendTurnInputModelSelection as ModelSelection,
    ProviderSendTurnInputModelSelectionOptions as ModelSelectionOptions, RuntimeMode,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderSessionTransition {
    Reuse,
    SwitchModelInSession,
    RestartAndResume,
    CreateWithHandoff,
    Reject { reason: String },
}

/// What lets one driver resume another's conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuationIdentity {
    pub driver_kind: ProviderDriverKind,
    pub continuation_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderSessionTransitionState {
    pub driver: ProviderDriverKind,
    pub continuation_identity: ContinuationIdentity,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub workspace: String,
}

/// The provider adapter's classification of a selection change within one instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionTransitionPlan {
    ApplyOnNextTurn,
    RestartSession,
    CreateWithHandoff,
    Reject { reason: String },
}

fn canonical_options(selection: &ModelSelection) -> Vec<(String, Json)> {
    let mut options: Vec<(String, Json)> = match selection.options.clone().flatten() {
        None => Vec::new(),
        Some(ModelSelectionOptions::ProviderOptionSelectionList(list)) => list
            .into_iter()
            .map(|option| {
                (
                    option.id,
                    serde_json::to_value(option.value).unwrap_or(Json::Null),
                )
            })
            .collect(),
        Some(ModelSelectionOptions::JsonMap(map)) => map.into_iter().collect(),
    };
    // Stable sort: readers use the first entry for an id, so same-id order must survive.
    options.sort_by(|left, right| left.0.cmp(&right.0));
    options
}

/// Upstream `modelSelectionsEqual`: same instance, model, and options in any order.
pub fn model_selections_equal(left: &ModelSelection, right: &ModelSelection) -> bool {
    left.instance_id == right.instance_id
        && left.model == right.model
        && canonical_options(left) == canonical_options(right)
}

/// Decides what happens to the current session. `target_available` is
/// whether the target provider instance can be used at all.
pub fn decide_provider_session_transition(
    current: Option<&ProviderSessionTransitionState>,
    target: &ProviderSessionTransitionState,
    target_available: bool,
    selection_transition: Option<&SelectionTransitionPlan>,
) -> ProviderSessionTransition {
    use ProviderSessionTransition as T;
    if !target_available {
        return T::Reject {
            reason: "The target provider instance is unavailable.".to_owned(),
        };
    }
    let Some(current) = current else {
        return T::CreateWithHandoff;
    };
    if current.continuation_identity != target.continuation_identity
        || current.driver != target.driver
    {
        return T::CreateWithHandoff;
    }

    let instance_changed =
        current.model_selection.instance_id != target.model_selection.instance_id;
    let selection_changed =
        !model_selections_equal(&current.model_selection, &target.model_selection);
    if selection_changed && !instance_changed {
        match selection_transition {
            Some(SelectionTransitionPlan::CreateWithHandoff) => return T::CreateWithHandoff,
            Some(SelectionTransitionPlan::Reject { reason }) => {
                return T::Reject {
                    reason: reason.clone(),
                }
            }
            None => {
                return T::Reject {
                    reason: "The provider adapter did not classify the selection change."
                        .to_owned(),
                }
            }
            Some(
                SelectionTransitionPlan::ApplyOnNextTurn | SelectionTransitionPlan::RestartSession,
            ) => {}
        }
    }
    if instance_changed
        || current.runtime_mode != target.runtime_mode
        || current.workspace != target.workspace
    {
        return T::RestartAndResume;
    }
    if selection_changed {
        match selection_transition {
            Some(SelectionTransitionPlan::ApplyOnNextTurn) => return T::SwitchModelInSession,
            Some(SelectionTransitionPlan::RestartSession) => return T::RestartAndResume,
            _ => {}
        }
    }
    // Interaction mode applies on the next turn.
    T::Reuse
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn state(model: &str, runtime_mode: RuntimeMode) -> ProviderSessionTransitionState {
        ProviderSessionTransitionState {
            driver: ProviderDriverKind::new("codex"),
            continuation_identity: ContinuationIdentity {
                driver_kind: ProviderDriverKind::new("codex"),
                continuation_key: "home".to_owned(),
            },
            model_selection: ModelSelection {
                provider: None,
                instance_id: Some(json!("codex")),
                model: json!(model),
                options: None,
            },
            runtime_mode,
            workspace: "/work".to_owned(),
        }
    }

    #[test]
    fn covers_each_outcome() {
        use ProviderSessionTransition as T;
        let current = state("a", RuntimeMode::Auto);
        let decide = |target: &ProviderSessionTransitionState, plan| {
            decide_provider_session_transition(Some(&current), target, true, plan)
        };
        assert_eq!(decide(&current, None), T::Reuse);
        assert_eq!(
            decide_provider_session_transition(None, &current, true, None),
            T::CreateWithHandoff
        );
        assert!(matches!(
            decide_provider_session_transition(Some(&current), &current, false, None),
            T::Reject { .. }
        ));
        let other_model = state("b", RuntimeMode::Auto);
        assert!(matches!(decide(&other_model, None), T::Reject { .. }));
        assert_eq!(
            decide(
                &other_model,
                Some(&SelectionTransitionPlan::ApplyOnNextTurn)
            ),
            T::SwitchModelInSession
        );
        assert_eq!(
            decide(&other_model, Some(&SelectionTransitionPlan::RestartSession)),
            T::RestartAndResume
        );
        assert_eq!(
            decide(&state("a", RuntimeMode::FullAccess), None),
            T::RestartAndResume
        );
        let mut other_driver = current.clone();
        other_driver.continuation_identity.continuation_key = "elsewhere".to_owned();
        assert_eq!(decide(&other_driver, None), T::CreateWithHandoff);
    }
}
