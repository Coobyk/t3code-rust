//! Folding domain events into a thread projection.
//!
//! Port of upstream `emptyProjection` / `applyToProjection`. A projection is
//! plain data; applying an event returns the next value and performs no I/O.
//!
//! Gaps: inherited (fork) visible rows need the source thread's projection
//! and are not rebuilt here, so `visibleTurnItems` holds the thread's local
//! rows only, as upstream's in-memory fold does.

use std::collections::HashMap;

use t3rs_contracts::{
    DateTimeUtc, OrchestrationV2AppThread, OrchestrationV2DomainEvent,
    OrchestrationV2DomainEventThreadArchivedType as ThreadEventType, OrchestrationV2PlanArtifact,
    OrchestrationV2ProjectedTurnItemVisibility, OrchestrationV2ProviderThread,
    OrchestrationV2ProviderThreadPendingBackgroundTasksItem as PendingBackgroundTask,
    OrchestrationV2ProviderThreadStatus, OrchestrationV2ProviderTurn, OrchestrationV2Run,
    OrchestrationV2Subagent, OrchestrationV2ThreadProjection,
    OrchestrationV2ThreadProjectionTurnItemsItem as StoredTurnItem,
    OrchestrationV2ThreadProjectionVisibleTurnItemsItem as VisibleRow, OrchestrationV2ThreadVisit,
    PlanId, RunId, ThreadId, ThreadPullRequestLink, TurnItemId,
};

use crate::pull_requests::{thread_pull_requests_of, PullRequestKeys};
use crate::timeline::TurnItemVisibility;
use crate::turn_item::{IntoTurnItem, TurnItemView};

/// Upstream `ORCHESTRATION_V2_PROJECTION_SCHEMA_VERSION`.
pub const PROJECTION_SCHEMA_VERSION: u32 = 2;

/// The projection of a thread that has only been created.
pub fn empty_projection(
    thread: OrchestrationV2AppThread,
    occurred_at: DateTimeUtc,
) -> OrchestrationV2ThreadProjection {
    OrchestrationV2ThreadProjection {
        thread,
        runs: Vec::new(),
        attempts: Vec::new(),
        nodes: Vec::new(),
        subagents: Vec::new(),
        provider_sessions: Vec::new(),
        provider_threads: Vec::new(),
        provider_turns: Vec::new(),
        runtime_requests: Vec::new(),
        messages: Vec::new(),
        plans: Vec::new(),
        turn_items: Vec::new(),
        checkpoint_scopes: Vec::new(),
        checkpoints: Vec::new(),
        context_handoffs: Vec::new(),
        context_transfers: Vec::new(),
        visible_turn_items: Vec::new(),
        updated_at: occurred_at,
    }
}

/// Folds events into per-thread projections, creating one on `thread.created`.
/// Events for a thread that was never created are skipped and returned.
pub fn fold_events(
    projections: &mut HashMap<ThreadId, OrchestrationV2ThreadProjection>,
    events: impl IntoIterator<Item = OrchestrationV2DomainEvent>,
    keys: &dyn PullRequestKeys,
) -> Vec<OrchestrationV2DomainEvent> {
    let mut orphans = Vec::new();
    for event in events {
        let thread_id = event_thread_id(&event).clone();
        match (projections.remove(&thread_id), event) {
            (None, OrchestrationV2DomainEvent::ThreadCreated(created)) => {
                projections.insert(
                    thread_id,
                    empty_projection(created.payload, created.occurred_at),
                );
            }
            (None, event) => orphans.push(event),
            (Some(projection), event) => {
                projections.insert(thread_id, apply_event(projection, event, keys));
            }
        }
    }
    orphans
}

/// The thread an event belongs to.
pub fn event_thread_id(event: &OrchestrationV2DomainEvent) -> &ThreadId {
    use OrchestrationV2DomainEvent as E;
    match event {
        E::ThreadCreated(e) => &e.thread_id,
        E::ThreadArchived(e) => &e.thread_id,
        E::ThreadPullRequestLinkUpdated(e) => &e.thread_id,
        E::ThreadVisitRecorded(e) => &e.thread_id,
        E::RunCreated(e) => &e.thread_id,
        E::RunUpdated(e) => &e.thread_id,
        E::RunBackgroundWorkCancelled(e) => &e.thread_id,
        E::RunOutputSubmitted(e) => &e.thread_id,
        E::RunAttemptCreated(e) => &e.thread_id,
        E::RunAttemptUpdated(e) => &e.thread_id,
        E::NodeUpdated(e) => &e.thread_id,
        E::SubagentUpdated(e) => &e.thread_id,
        E::ProviderSessionAttached(e) => &e.thread_id,
        E::ProviderSessionDetached(e) => &e.thread_id,
        E::ProviderThreadUpdated(e) => &e.thread_id,
        E::ProviderTurnUpdated(e) => &e.thread_id,
        E::RuntimeRequestUpdated(e) => &e.thread_id,
        E::MessageUpdated(e) => &e.thread_id,
        E::TurnItemUpdated(e) => &e.thread_id,
        E::PlanUpdated(e) => &e.thread_id,
        E::CheckpointScopeCreated(e) => &e.thread_id,
        E::CheckpointCaptured(e) => &e.thread_id,
        E::CheckpointRollbackRequested(e) => &e.thread_id,
        E::ContextHandoffUpdated(e) => &e.thread_id,
        E::ContextTransferCreated(e) => &e.thread_id,
        E::ContextTransferUpdated(e) => &e.thread_id,
    }
}

/// Applies one event to the projection of the thread it belongs to.
pub fn apply_event(
    mut projection: OrchestrationV2ThreadProjection,
    event: OrchestrationV2DomainEvent,
    keys: &dyn PullRequestKeys,
) -> OrchestrationV2ThreadProjection {
    use OrchestrationV2DomainEvent as E;
    match event {
        E::ThreadPullRequestLinkUpdated(e) => {
            apply_pull_request_link_update(&mut projection.thread, e.payload, keys);
        }
        E::ThreadVisitRecorded(e) => apply_thread_visit(&mut projection.thread, e.payload),
        E::ThreadCreated(e) => {
            projection.thread = e.payload;
            projection.updated_at = e.occurred_at;
        }
        E::ThreadArchived(e) => match e.r#type {
            // Read state changes leave the activity timestamps alone.
            ThreadEventType::ThreadVisited | ThreadEventType::ThreadMarkedUnread => {
                projection.thread = e.payload;
            }
            // Reordering and PR refreshes preserve the orchestrator's activity timestamp.
            ThreadEventType::ThreadActiveReordered
            | ThreadEventType::ThreadTagsUpdated
            | ThreadEventType::ThreadToolOverridesUpdated
            | ThreadEventType::ThreadPullRequestSynced
            | ThreadEventType::ThreadIssueSynced => {
                projection.updated_at = e.payload.updated_at.clone();
                projection.thread = e.payload;
            }
            _ => {
                projection.thread = e.payload;
                projection.updated_at = e.occurred_at;
            }
        },
        E::RunCreated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert_run(&mut projection.runs, e.payload);
            refresh_visible_turn_items(&mut projection);
        }
        E::RunUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert_run(&mut projection.runs, e.payload);
            refresh_visible_turn_items(&mut projection);
        }
        E::RunBackgroundWorkCancelled(e) => {
            touch(&mut projection, e.occurred_at);
            let payload = e.payload;
            if let Some(run) = projection
                .runs
                .iter_mut()
                .find(|run| run.id == payload.run_id)
            {
                run.restart_cancelled_background_work =
                    Some(payload.restart_cancelled_background_work);
            }
        }
        E::RunOutputSubmitted(e) => {
            touch(&mut projection, e.occurred_at);
            let payload = e.payload;
            if let Some(run) = projection
                .runs
                .iter_mut()
                .find(|run| run.id == payload.run_id)
            {
                run.output = Some(payload.output);
            }
        }
        E::RunAttemptCreated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.attempts, e.payload, |attempt| &attempt.id);
            refresh_visible_turn_items(&mut projection);
        }
        E::RunAttemptUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.attempts, e.payload, |attempt| &attempt.id);
            refresh_visible_turn_items(&mut projection);
        }
        E::NodeUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.nodes, e.payload, |node| &node.id);
        }
        E::SubagentUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert_subagent(&mut projection.subagents, e.payload);
        }
        E::ProviderSessionAttached(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.provider_sessions, e.payload, |session| {
                &session.id
            });
        }
        E::ProviderSessionDetached(e) => {
            touch(&mut projection, e.occurred_at);
            let detached = e.payload.provider_session_id;
            projection
                .provider_sessions
                .retain(|session| session.id != detached);
        }
        E::ProviderThreadUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            let mut next = e.payload;
            if next.app_thread_id.as_ref() == Some(&projection.thread.id)
                && !is_queued_provider_thread_placeholder(&next)
            {
                projection.thread.active_provider_thread_id = Some(next.id.clone());
            }
            let previous = projection
                .provider_threads
                .iter()
                .find(|thread| thread.id == next.id);
            attribute_pending_background_tasks(&mut next, previous, e.run_id.as_ref());
            upsert(&mut projection.provider_threads, next, |thread| &thread.id);
        }
        E::ProviderTurnUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert_provider_turn(&mut projection.provider_turns, e.payload);
        }
        E::RuntimeRequestUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.runtime_requests, e.payload, |request| {
                &request.id
            });
        }
        E::MessageUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.messages, e.payload, |message| &message.id);
        }
        E::TurnItemUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            let next: StoredTurnItem = e.payload.into_turn_item();
            let id = next.fields().id.to_owned();
            match projection
                .turn_items
                .iter_mut()
                .find(|item| item.fields().id == id)
            {
                Some(slot) => *slot = next,
                None => projection.turn_items.push(next),
            }
            refresh_visible_turn_items(&mut projection);
        }
        E::PlanUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.plans, e.payload, plan_id);
        }
        E::CheckpointScopeCreated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.checkpoint_scopes, e.payload, |scope| {
                &scope.id
            });
        }
        E::CheckpointCaptured(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.checkpoints, e.payload, |checkpoint| {
                &checkpoint.id
            });
        }
        E::CheckpointRollbackRequested(e) => touch(&mut projection, e.occurred_at),
        E::ContextHandoffUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.context_handoffs, e.payload, |handoff| {
                &handoff.id
            });
        }
        E::ContextTransferCreated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.context_transfers, e.payload, |transfer| {
                &transfer.id
            });
        }
        E::ContextTransferUpdated(e) => {
            touch(&mut projection, e.occurred_at);
            upsert(&mut projection.context_transfers, e.payload, |transfer| {
                &transfer.id
            });
        }
    }
    projection
}

fn plan_id(plan: &OrchestrationV2PlanArtifact) -> &PlanId {
    match plan {
        OrchestrationV2PlanArtifact::ProposedPlan(plan) => &plan.id,
        OrchestrationV2PlanArtifact::TodoList(plan) => &plan.id,
    }
}

fn touch(projection: &mut OrchestrationV2ThreadProjection, occurred_at: DateTimeUtc) {
    projection.thread.updated_at = occurred_at.clone();
    projection.updated_at = occurred_at;
}

/// Replaces the record with the same id in place, or appends it.
pub fn upsert<T, Id: PartialEq>(items: &mut Vec<T>, next: T, id: impl Fn(&T) -> &Id) {
    match items.iter().position(|item| id(item) == id(&next)) {
        Some(index) => items[index] = next,
        None => items.push(next),
    }
}

/// A lifecycle write carries a run as it was when read, so fields only one
/// dedicated event sets survive it.
fn upsert_run(runs: &mut Vec<OrchestrationV2Run>, mut next: OrchestrationV2Run) {
    if let Some(current) = runs.iter().find(|run| run.id == next.id) {
        if next.delegated_completion.is_none() {
            next.delegated_completion = current.delegated_completion.clone();
        }
        if next.restart_cancelled_background_work.is_none() {
            next.restart_cancelled_background_work =
                current.restart_cancelled_background_work.clone();
        }
        if next.explicit_queue.is_none() {
            next.explicit_queue = current.explicit_queue;
        }
        // Only a submission sets the output.
        if current.output.is_some() {
            next.output = current.output.clone();
        }
    }
    upsert(runs, next, |run| &run.id);
}

fn upsert_subagent(
    subagents: &mut Vec<OrchestrationV2Subagent>,
    mut next: OrchestrationV2Subagent,
) {
    if next.completion_delivery.is_none() {
        if let Some(current) = subagents.iter().find(|task| task.id == next.id) {
            next.completion_delivery = current.completion_delivery.clone();
        }
    }
    upsert(subagents, next, |task| &task.id);
}

fn upsert_provider_turn(
    turns: &mut Vec<OrchestrationV2ProviderTurn>,
    mut next: OrchestrationV2ProviderTurn,
) {
    if next.token_usage.is_none() {
        if let Some(current) = turns.iter().find(|turn| turn.id == next.id) {
            next.token_usage = current.token_usage.clone();
        }
    }
    upsert(turns, next, |turn| &turn.id);
}

/// A queued provider thread reserves a seat for the next run; it does not own the thread yet.
pub fn is_queued_provider_thread_placeholder(
    provider_thread: &OrchestrationV2ProviderThread,
) -> bool {
    provider_thread.status == OrchestrationV2ProviderThreadStatus::NotLoaded
        && provider_thread.first_run_ordinal.is_none()
        && provider_thread.native_thread_ref.is_none()
        && provider_thread.provider_session_id.is_none()
}

fn task_identity(task: &mut PendingBackgroundTask) -> (&str, &mut Option<String>) {
    use PendingBackgroundTask as T;
    match task {
        T::OrchestrationV2ProviderThreadPendingBackgroundTasksItemVariant1(t) => {
            (&t.task_id, &mut t.run_id)
        }
        T::OrchestrationV2ProviderThreadPendingBackgroundTasksItemVariant2(t) => {
            (&t.task_id, &mut t.run_id)
        }
        T::OrchestrationV2ProviderThreadPendingBackgroundTasksItemVariant3(t) => {
            (&t.task_id, &mut t.run_id)
        }
        T::OrchestrationV2ProviderThreadPendingBackgroundTasksItemVariant4(t) => {
            (&t.task_id, &mut t.run_id)
        }
        T::OrchestrationV2ProviderThreadPendingBackgroundTasksItemVariant5(t) => {
            (&t.task_id, &mut t.run_id)
        }
    }
}

/// Adapters resend whole rosters without runs, so a task keeps the run it first appeared under.
fn attribute_pending_background_tasks(
    next: &mut OrchestrationV2ProviderThread,
    previous: Option<&OrchestrationV2ProviderThread>,
    run_id: Option<&RunId>,
) {
    let Some(Some(tasks)) = next.pending_background_tasks.as_mut() else {
        return;
    };
    let mut known: HashMap<String, Option<String>> = HashMap::new();
    if let Some(Some(Some(previous))) =
        previous.map(|thread| thread.pending_background_tasks.clone())
    {
        for mut task in previous {
            let (task_id, owner) = task_identity(&mut task);
            known.insert(task_id.to_owned(), owner.clone());
        }
    }
    for task in tasks {
        let (task_id, owner) = task_identity(task);
        if owner.is_none() {
            *owner = match known.get(task_id) {
                Some(recorded) => recorded.clone(),
                None => run_id.map(|id| id.as_str().to_owned()),
            };
        }
    }
}

/// A visit changes read state only, so its event leaves the rest of the thread out.
pub fn apply_thread_visit(
    thread: &mut OrchestrationV2AppThread,
    visit: OrchestrationV2ThreadVisit,
) {
    thread.last_visited_at = visit.last_visited_at;
    if visit.opens.is_some() {
        thread.opens = visit.opens;
    }
}

/// Replaces the link naming the same pull request. Links stored before a
/// forge's key canonicalization widened can name one pull request twice; the
/// update stands for both.
pub fn apply_pull_request_link_update(
    thread: &mut OrchestrationV2AppThread,
    updated: ThreadPullRequestLink,
    keys: &dyn PullRequestKeys,
) {
    let updated_key = keys.key_of_link(&updated);
    let mut replacement = Some(updated);
    let mut links = Vec::new();
    for link in thread_pull_requests_of(thread, keys) {
        if keys.key_of_link(&link) != updated_key {
            links.push(link);
        } else if let Some(updated) = replacement.take() {
            links.push(updated);
        }
    }
    thread.pull_requests = Some(links);
}

/// The thread's own visible rows, in stored order.
pub fn local_visible_turn_items(projection: &OrchestrationV2ThreadProjection) -> Vec<VisibleRow> {
    let visibility = TurnItemVisibility::new(
        &projection.runs,
        &projection.attempts,
        &projection.turn_items,
    );
    projection
        .turn_items
        .iter()
        .filter(|item| visibility.is_visible(*item))
        .enumerate()
        .map(|(position, item)| {
            let fields = item.fields();
            VisibleRow {
                position: position as u64,
                visibility: OrchestrationV2ProjectedTurnItemVisibility::Local,
                source_thread_id: ThreadId::new(fields.thread_id),
                source_item_id: TurnItemId::new(fields.id),
                item: item.clone().into_turn_item(),
            }
        })
        .collect()
}

fn refresh_visible_turn_items(projection: &mut OrchestrationV2ThreadProjection) {
    projection.visible_turn_items = local_visible_turn_items(projection);
}
