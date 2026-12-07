//! Runtime and interaction mode limits. Port of upstream `DispatchModeLimit`
//! and `isRuntimeModeAbove`.

use std::collections::{HashMap, HashSet};

use t3rs_contracts::{
    OrchestrationV2DomainEvent, OrchestrationV2DomainEventThreadArchivedType as ThreadEventType,
    ProviderInteractionMode, RuntimeMode, ThreadId,
};

use crate::projection::event_thread_id;

/// How much a runtime mode grants the agent. Unknown future modes rank
/// above every known one, so a ceiling refuses them.
pub fn runtime_mode_rank(mode: &RuntimeMode) -> u8 {
    match mode {
        RuntimeMode::ApprovalRequired => 0,
        RuntimeMode::AutoAcceptEdits => 1,
        RuntimeMode::Auto => 2,
        RuntimeMode::FullAccess => 3,
        _ => u8::MAX,
    }
}

/// Whether `mode` grants the agent more than `ceiling`; no ceiling allows every mode.
pub fn is_runtime_mode_above(mode: &RuntimeMode, ceiling: Option<&RuntimeMode>) -> bool {
    ceiling.is_some_and(|ceiling| runtime_mode_rank(mode) > runtime_mode_rank(ceiling))
}

fn interaction_mode_rank(mode: &ProviderInteractionMode) -> u8 {
    match mode {
        ProviderInteractionMode::Plan => 0,
        ProviderInteractionMode::Default => 1,
        _ => u8::MAX,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchModes {
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: ProviderInteractionMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExceededMode {
    Runtime,
    Interaction,
}

/// Which of `modes` goes beyond what `limit` allows, runtime first.
pub fn exceeded_dispatch_mode_limit(
    limit: &DispatchModes,
    modes: &DispatchModes,
) -> Option<ExceededMode> {
    if is_runtime_mode_above(&modes.runtime_mode, Some(&limit.runtime_mode)) {
        Some(ExceededMode::Runtime)
    } else if interaction_mode_rank(&modes.interaction_mode)
        > interaction_mode_rank(&limit.interaction_mode)
    {
        Some(ExceededMode::Interaction)
    } else {
        None
    }
}

/// A caller's limit, lowered to the administrator's ceiling when it would otherwise go above it.
pub fn narrow_to_ceiling(
    limit: Option<DispatchModes>,
    max_runtime_mode: Option<&RuntimeMode>,
) -> Option<DispatchModes> {
    let mut limit = limit?;
    if let Some(ceiling) = max_runtime_mode {
        if is_runtime_mode_above(&limit.runtime_mode, Some(ceiling)) {
            limit.runtime_mode = ceiling.clone();
        }
    }
    Some(limit)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CeilingRefusalKind {
    /// A thread would be created in or switched to the mode.
    Mode,
    /// A turn would run in it.
    Turn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeModeCeilingRefusal {
    pub thread_id: ThreadId,
    pub runtime_mode: RuntimeMode,
    pub refused: CeilingRefusalKind,
}

/// What planned events would do above the ceiling. `runtime_modes` holds the
/// committed mode of each thread a planned run belongs to. Lowering a mode,
/// and commands that start no work, stay open on a thread above the ceiling.
pub fn runtime_mode_ceiling_refusal(
    max_runtime_mode: &RuntimeMode,
    events: &[OrchestrationV2DomainEvent],
    runtime_modes: &HashMap<ThreadId, RuntimeMode>,
) -> Option<RuntimeModeCeilingRefusal> {
    use OrchestrationV2DomainEvent as E;
    let mut planned = runtime_modes.clone();
    for event in events {
        let thread_id = event_thread_id(event);
        let switched = match event {
            E::ThreadCreated(created) => Some(&created.payload.runtime_mode),
            E::ThreadArchived(updated)
                if updated.r#type == ThreadEventType::ThreadRuntimeModeUpdated =>
            {
                Some(&updated.payload.runtime_mode)
            }
            _ => None,
        };
        if let Some(runtime_mode) = switched {
            planned.insert(thread_id.clone(), runtime_mode.clone());
            if is_runtime_mode_above(runtime_mode, Some(max_runtime_mode)) {
                return Some(RuntimeModeCeilingRefusal {
                    thread_id: thread_id.clone(),
                    runtime_mode: runtime_mode.clone(),
                    refused: CeilingRefusalKind::Mode,
                });
            }
        } else if matches!(event, E::RunCreated(_) | E::RunAttemptCreated(_)) {
            if let Some(runtime_mode) = planned.get(thread_id) {
                if is_runtime_mode_above(runtime_mode, Some(max_runtime_mode)) {
                    return Some(RuntimeModeCeilingRefusal {
                        thread_id: thread_id.clone(),
                        runtime_mode: runtime_mode.clone(),
                        refused: CeilingRefusalKind::Turn,
                    });
                }
            }
        }
    }
    None
}

/// Threads whose committed mode [`runtime_mode_ceiling_refusal`] needs: those a planned run belongs to.
pub fn threads_starting_work(events: &[OrchestrationV2DomainEvent]) -> HashSet<ThreadId> {
    use OrchestrationV2DomainEvent as E;
    let mut created = HashSet::new();
    let mut starting = HashSet::new();
    for event in events {
        let thread_id = event_thread_id(event);
        match event {
            E::ThreadCreated(_) => {
                created.insert(thread_id.clone());
            }
            E::RunCreated(_) | E::RunAttemptCreated(_) if !created.contains(thread_id) => {
                starting.insert(thread_id.clone());
            }
            _ => {}
        }
    }
    starting
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modes(runtime: RuntimeMode, interaction: ProviderInteractionMode) -> DispatchModes {
        DispatchModes {
            runtime_mode: runtime,
            interaction_mode: interaction,
        }
    }

    #[test]
    fn runtime_is_checked_before_interaction() {
        let limit = modes(RuntimeMode::Auto, ProviderInteractionMode::Plan);
        assert_eq!(
            exceeded_dispatch_mode_limit(
                &limit,
                &modes(RuntimeMode::FullAccess, ProviderInteractionMode::Default)
            ),
            Some(ExceededMode::Runtime)
        );
        assert_eq!(
            exceeded_dispatch_mode_limit(
                &limit,
                &modes(RuntimeMode::Auto, ProviderInteractionMode::Default)
            ),
            Some(ExceededMode::Interaction)
        );
        assert_eq!(
            exceeded_dispatch_mode_limit(
                &limit,
                &modes(RuntimeMode::ApprovalRequired, ProviderInteractionMode::Plan)
            ),
            None
        );
    }

    #[test]
    fn ceiling_only_lowers_a_limit() {
        let limit = modes(RuntimeMode::FullAccess, ProviderInteractionMode::Default);
        let narrowed = narrow_to_ceiling(Some(limit.clone()), Some(&RuntimeMode::Auto)).unwrap();
        assert_eq!(narrowed.runtime_mode, RuntimeMode::Auto);
        assert_eq!(narrow_to_ceiling(Some(limit.clone()), None), Some(limit));
        assert!(!is_runtime_mode_above(&RuntimeMode::FullAccess, None));
        assert!(is_runtime_mode_above(
            &RuntimeMode::from("godmode"),
            Some(&RuntimeMode::FullAccess)
        ));
    }
}
