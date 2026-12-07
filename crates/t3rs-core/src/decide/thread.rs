//! Thread-management commands. Port of the store-free part of upstream
//! `dispatchThreadMutation`.

use t3rs_contracts::{
    CommandId, DateTimeUtc, EventId, OrchestrationV2AppThread,
    OrchestrationV2AppThreadSettledOverride as SettledOverride, OrchestrationV2Command,
    OrchestrationV2DomainEvent, OrchestrationV2DomainEventThreadArchived,
    OrchestrationV2DomainEventThreadArchivedType as ThreadEventType, OrchestrationV2RunStatus,
    OrchestrationV2RuntimeRequestStatus, OrchestrationV2ThreadProjection, ProviderInteractionMode,
    RuntimeMode, ThreadId, ThreadToolOverrides,
};

use super::{DecideError, Decision, DecisionContext};
use crate::pull_requests::end_pull_request_watch;
use crate::time::{format_iso_millis, parse_iso_millis};

/// Facts about a thread that live outside its projection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadFacts {
    /// The shell's `latestRunCompletedAt`; `thread.mark-unread` needs it.
    pub latest_run_completed_at: Option<DateTimeUtc>,
    /// Whether every queued user run waits behind a provider usage limit, so
    /// it cannot start until the reset. Lets such a thread be snoozed.
    pub queue_held_behind_usage_limit: bool,
}

/// A validated thread change: everything [`next_thread_state`] needs, with
/// timestamps already parsed.
#[derive(Debug, Clone, PartialEq)]
pub enum ThreadMutation {
    Archive,
    Unarchive,
    Settle {
        settled_at: Option<DateTimeUtc>,
    },
    /// `restore_unsettled_at`: `None` stamps now, `Some(anchor)` restores it.
    Unsettle {
        restore_unsettled_at: Option<Option<DateTimeUtc>>,
    },
    Snooze {
        snoozed_until: DateTimeUtc,
    },
    Unsnooze,
    AutoSettleSet {
        enabled: bool,
    },
    Pin {
        order_key: Option<String>,
    },
    Unpin,
    PinReorder {
        order_key: String,
    },
    ActiveReorder {
        order_key: String,
    },
    ToolOverridesSet {
        tool_overrides: ThreadToolOverrides,
    },
    TagSet {
        tag: String,
        tagged: bool,
    },
    MarkUnread {
        visited_at: Option<DateTimeUtc>,
    },
    RuntimeModeSet {
        runtime_mode: RuntimeMode,
    },
    InteractionModeSet {
        interaction_mode: ProviderInteractionMode,
    },
}

/// The event a mutation is recorded as.
pub fn thread_event_type(mutation: &ThreadMutation) -> ThreadEventType {
    use ThreadMutation as M;
    match mutation {
        M::Archive => ThreadEventType::ThreadArchived,
        M::Unarchive => ThreadEventType::ThreadUnarchived,
        M::Settle { .. } => ThreadEventType::ThreadSettled,
        M::Unsettle { .. } => ThreadEventType::ThreadUnsettled,
        M::Snooze { .. } => ThreadEventType::ThreadSnoozed,
        M::Unsnooze => ThreadEventType::ThreadUnsnoozed,
        M::AutoSettleSet { .. } => ThreadEventType::ThreadAutoSettleSet,
        M::Pin { .. } => ThreadEventType::ThreadPinned,
        M::Unpin => ThreadEventType::ThreadUnpinned,
        M::PinReorder { .. } => ThreadEventType::ThreadPinReordered,
        M::ActiveReorder { .. } => ThreadEventType::ThreadActiveReordered,
        M::ToolOverridesSet { .. } => ThreadEventType::ThreadToolOverridesUpdated,
        M::TagSet { .. } => ThreadEventType::ThreadTagsUpdated,
        M::MarkUnread { .. } => ThreadEventType::ThreadMarkedUnread,
        M::RuntimeModeSet { .. } => ThreadEventType::ThreadRuntimeModeUpdated,
        M::InteractionModeSet { .. } => ThreadEventType::ThreadInteractionModeUpdated,
    }
}

fn is_settled(thread: &OrchestrationV2AppThread) -> bool {
    thread.settled_override == Some(Some(SettledOverride::Settled))
}

/// The thread after a mutation, as the recorded event carries it. Idempotent
/// repeats keep `updatedAt`, so they do not reorder the thread list.
pub fn next_thread_state(
    thread: &OrchestrationV2AppThread,
    mutation: ThreadMutation,
    now: &DateTimeUtc,
) -> OrchestrationV2AppThread {
    use ThreadMutation as M;
    let mut next = thread.clone();
    let stamp = || Some(Some(now.clone()));
    let snoozed = thread.snoozed_until.clone().flatten().is_some();
    match mutation {
        M::Archive => {
            next.archived_at = Some(now.clone());
            next.title_regeneration = Some(None);
            next.guest_share = Some(None);
            if let Some(links) = next.pull_requests.as_mut() {
                links.iter_mut().for_each(end_pull_request_watch);
            }
            next.updated_at = now.clone();
        }
        M::Unarchive => {
            next.archived_at = None;
            next.updated_at = now.clone();
        }
        M::Settle { settled_at } => {
            let was_pinned = thread.pinned_at.clone().flatten().is_some();
            let already_settled =
                is_settled(thread) && thread.settled_at.clone().flatten().is_some() && !was_pinned;
            next.settled_override = Some(Some(SettledOverride::Settled));
            if !already_settled {
                next.settled_at = Some(Some(settled_at.unwrap_or_else(|| now.clone())));
            }
            // Settled threads refuse recovery, so an armed resume would stay hidden until un-settled.
            if let Some(Some(recovery)) = next.limit_recovery.as_mut() {
                recovery.auto_resume = false;
                recovery.snooze = Some(false);
            }
            if let Some(links) = next.pull_requests.as_mut() {
                links.iter_mut().for_each(end_pull_request_watch);
            }
            next.unsettled_at = Some(None);
            next.pinned_at = Some(None);
            next.pin_order_key = Some(None);
            next.active_order_key = Some(None);
            next.active_order_at = Some(None);
            next.snoozed_until = Some(None);
            next.snoozed_at = Some(None);
            let was_snoozed = snoozed || thread.snoozed_at.clone().flatten().is_some();
            if !(already_settled && !was_snoozed) {
                next.updated_at = now.clone();
            }
        }
        M::Unsettle {
            restore_unsettled_at,
        } => {
            let already_active = thread.settled_override == Some(Some(SettledOverride::Active));
            next.settled_override = Some(Some(SettledOverride::Active));
            next.settled_at = Some(None);
            if already_active {
                next.unsettled_at = Some(thread.unsettled_at.clone().flatten());
            } else {
                next.unsettled_at = Some(match restore_unsettled_at {
                    None => Some(now.clone()),
                    Some(anchor) => anchor,
                });
                next.updated_at = now.clone();
            }
        }
        M::Snooze { snoozed_until } => {
            // Re-snoozing acknowledges the latest wake even at the same time.
            next.snoozed_until = Some(Some(snoozed_until));
            match next.limit_recovery.as_mut() {
                Some(Some(recovery)) => recovery.snooze = Some(false),
                _ => next.limit_recovery = Some(None),
            }
            next.snoozed_at = stamp();
            next.updated_at = now.clone();
        }
        M::Unsnooze => {
            next.snoozed_until = Some(None);
            next.snoozed_at = Some(None);
            if snoozed {
                next.last_snooze_wake_at = stamp();
                next.updated_at = now.clone();
            }
        }
        M::AutoSettleSet { enabled } => {
            let disabled_at = thread.auto_settle_disabled_at.clone().flatten();
            if enabled != disabled_at.is_none() {
                next.updated_at = now.clone();
            }
            next.auto_settle_disabled_at = Some(if enabled {
                None
            } else {
                Some(disabled_at.unwrap_or_else(|| now.clone()))
            });
        }
        M::Pin { order_key } => {
            let already_pinned = thread.pinned_at.clone().flatten().is_some();
            let was_settled = is_settled(thread);
            if !already_pinned {
                next.pinned_at = stamp();
                if let Some(order_key) = order_key {
                    next.pin_order_key = Some(Some(order_key));
                }
            }
            if was_settled {
                next.settled_override = Some(Some(SettledOverride::Active));
                next.settled_at = Some(None);
                next.unsettled_at = stamp();
            }
            next.snoozed_until = Some(None);
            next.snoozed_at = Some(None);
            if snoozed {
                next.last_snooze_wake_at = stamp();
            }
            if !already_pinned || was_settled || snoozed {
                next.updated_at = now.clone();
            }
        }
        M::Unpin => {
            if thread.pinned_at.clone().flatten().is_some() {
                next.updated_at = now.clone();
            }
            next.pinned_at = Some(None);
            next.pin_order_key = Some(None);
        }
        M::PinReorder { order_key } => {
            if thread.pin_order_key.clone().flatten().as_deref() != Some(order_key.as_str()) {
                next.updated_at = now.clone();
            }
            next.pin_order_key = Some(Some(order_key));
        }
        M::ActiveReorder { order_key } => {
            next.active_order_key = Some(Some(order_key));
            next.active_order_at = stamp();
        }
        M::ToolOverridesSet { tool_overrides } => next.tool_overrides = Some(tool_overrides),
        M::TagSet { tag, tagged } => {
            let mut tags = thread.tags.clone().unwrap_or_default();
            if !tagged {
                tags.retain(|existing| *existing != tag);
            } else if !tags.contains(&tag) {
                tags.push(tag);
            }
            next.tags = Some(tags);
        }
        M::MarkUnread { visited_at } => {
            // Retire the wake before rewinding the visit, preserving its settlement timer.
            let expired = thread.snoozed_until.clone().flatten().filter(|until| {
                matches!(
                    (parse_iso_millis(until), parse_iso_millis(now)),
                    (Some(until), Some(now)) if until <= now
                )
            });
            next.last_visited_at = Some(visited_at);
            if let Some(woke_at) = expired {
                next.snoozed_until = Some(None);
                next.snoozed_at = Some(None);
                next.last_snooze_wake_at = Some(Some(woke_at));
            }
        }
        M::RuntimeModeSet { runtime_mode } => {
            next.runtime_mode = runtime_mode;
            next.updated_at = now.clone();
        }
        M::InteractionModeSet { interaction_mode } => {
            next.interaction_mode = interaction_mode;
            next.updated_at = now.clone();
        }
    }
    next
}

struct Target<'a> {
    command_id: &'a CommandId,
    thread_id: &'a ThreadId,
    command_type: &'static str,
}

impl Target<'_> {
    fn reject(&self, cause: String) -> DecideError {
        DecideError::Rejected {
            command_id: self.command_id.clone(),
            command_type: self.command_type,
            cause,
        }
    }
}

/// Decides a thread-management command against the thread's projection.
///
/// Decided here: `thread.unarchive`, `thread.unsettle`, `thread.snooze`,
/// `thread.unsnooze`, `thread.auto-settle.set`, `thread.pin`, `thread.unpin`,
/// `thread.pin.reorder`, `thread.active.reorder`, `thread.tag.set`,
/// `thread.mark-unread`, and `thread.interaction-mode.set`.
///
/// `thread.archive`, `thread.settle`, `thread.runtime-mode.set`, and
/// `thread.tool-overrides.set` also detach provider sessions and cancel
/// queued work upstream; their thread change is available through
/// [`next_thread_state`], but the full decision is not ported, so they and
/// every other command return [`DecideError::Unsupported`].
pub fn decide_thread_command(
    projection: &OrchestrationV2ThreadProjection,
    command: &OrchestrationV2Command,
    facts: &ThreadFacts,
    context: &mut DecisionContext<'_>,
) -> Result<Decision, DecideError> {
    use OrchestrationV2Command as C;
    let thread = &projection.thread;
    let now_millis = parse_iso_millis(&context.now)
        .ok_or_else(|| DecideError::InvalidNow(context.now.clone()))?;
    let target = |command_id, thread_id, command_type| Target {
        command_id,
        thread_id,
        command_type,
    };
    let (target, rejects_archived) = match command {
        C::ThreadUnarchive(c) => (
            target(&c.command_id, &c.thread_id, "thread.unarchive"),
            false,
        ),
        C::ThreadUnsettle(c) => (target(&c.command_id, &c.thread_id, "thread.unsettle"), true),
        C::ThreadSnooze(c) => (target(&c.command_id, &c.thread_id, "thread.snooze"), true),
        C::ThreadUnsnooze(c) => (target(&c.command_id, &c.thread_id, "thread.unsnooze"), true),
        C::ThreadAutoSettleSet(c) => (
            target(&c.command_id, &c.thread_id, "thread.auto-settle.set"),
            true,
        ),
        C::ThreadPin(c) => (target(&c.command_id, &c.thread_id, "thread.pin"), true),
        C::ThreadUnpin(c) => (target(&c.command_id, &c.thread_id, "thread.unpin"), true),
        C::ThreadPinReorder(c) => (
            target(&c.command_id, &c.thread_id, "thread.pin.reorder"),
            true,
        ),
        C::ThreadActiveReorder(c) => (
            target(&c.command_id, &c.thread_id, "thread.active.reorder"),
            true,
        ),
        C::ThreadTagSet(c) => (target(&c.command_id, &c.thread_id, "thread.tag.set"), false),
        C::ThreadMarkUnread(c) => (
            target(&c.command_id, &c.thread_id, "thread.mark-unread"),
            false,
        ),
        C::ThreadInteractionModeSet(c) => (
            target(&c.command_id, &c.thread_id, "thread.interaction-mode.set"),
            false,
        ),
        other => {
            let command_type = serde_json::to_value(other)
                .ok()
                .and_then(|value| {
                    value
                        .get("type")
                        .and_then(|tag| tag.as_str().map(str::to_owned))
                })
                .unwrap_or_default();
            return Err(DecideError::Unsupported { command_type });
        }
    };
    let thread_id = target.thread_id;
    if *thread_id != thread.id {
        return Err(DecideError::ThreadMismatch {
            command_thread_id: thread_id.clone(),
            projection_thread_id: thread.id.clone(),
        });
    }
    if thread.deleted_at.is_some() {
        return Err(target.reject(format!("Thread {thread_id} is deleted.")));
    }
    if rejects_archived && thread.archived_at.is_some() {
        return Err(target.reject(format!("Thread {thread_id} is archived.")));
    }

    let mutation = match command {
        C::ThreadUnarchive(_) => {
            if thread.archived_at.is_none() {
                return Err(target.reject(format!("Thread {thread_id} is not archived.")));
            }
            ThreadMutation::Unarchive
        }
        C::ThreadUnsettle(c) => ThreadMutation::Unsettle {
            restore_unsettled_at: match &c.restore_unsettled_at {
                None => None,
                Some(None) => Some(None),
                Some(Some(anchor)) => Some(Some(
                    parse_iso_millis(anchor)
                        .map(format_iso_millis)
                        .ok_or_else(|| {
                            target.reject(format!(
                                "Thread {thread_id} unsettle anchor {anchor} is not a valid time."
                            ))
                        })?,
                )),
            },
        },
        C::ThreadSnooze(c) => {
            let until = parse_iso_millis(&c.snoozed_until).filter(|until| *until > now_millis);
            let Some(until) = until else {
                return Err(target.reject(format!(
                    "Thread {thread_id} snooze wake time {} is not in the future.",
                    c.snoozed_until
                )));
            };
            let pending_approval = projection.runtime_requests.iter().any(|request| {
                request.status == OrchestrationV2RuntimeRequestStatus::Pending
                    && request.kind.as_str() != "user_input"
            });
            if pending_approval {
                return Err(target.reject(format!(
                    "Thread {thread_id} has a pending approval and cannot be snoozed."
                )));
            }
            // Notifications, delegated completions, and scheduled tasks queue on their own.
            let has_user_run = projection
                .runs
                .iter()
                .filter(|run| run.status == OrchestrationV2RunStatus::Queued)
                .any(|run| {
                    !projection.messages.iter().any(|message| {
                        message.id == run.user_message_id
                            && (message.notification.is_some()
                                || message.delegated_completion.is_some()
                                || message.scheduled_task_id.is_some())
                    })
                });
            if has_user_run && !facts.queue_held_behind_usage_limit {
                return Err(target.reject(format!(
                    "Thread {thread_id} has a queued run and cannot be snoozed."
                )));
            }
            ThreadMutation::Snooze {
                snoozed_until: format_iso_millis(until),
            }
        }
        C::ThreadUnsnooze(_) => ThreadMutation::Unsnooze,
        C::ThreadAutoSettleSet(c) => ThreadMutation::AutoSettleSet { enabled: c.enabled },
        C::ThreadPin(c) => ThreadMutation::Pin {
            order_key: c.order_key.clone(),
        },
        C::ThreadUnpin(_) => ThreadMutation::Unpin,
        C::ThreadPinReorder(c) => {
            // Reject reorder after unpin so a raced request cannot restore a cleared pin.
            if thread.pinned_at.clone().flatten().is_none() {
                return Err(target.reject(format!(
                    "Thread {thread_id} is not pinned and cannot be reordered."
                )));
            }
            ThreadMutation::PinReorder {
                order_key: c.order_key.clone(),
            }
        }
        C::ThreadActiveReorder(c) => {
            if thread.pinned_at.clone().flatten().is_some() || is_settled(thread) {
                return Err(target.reject(format!(
                    "Thread {thread_id} is not active and cannot be reordered."
                )));
            }
            ThreadMutation::ActiveReorder {
                order_key: c.order_key.clone(),
            }
        }
        C::ThreadTagSet(c) => ThreadMutation::TagSet {
            tag: c.tag.clone(),
            tagged: c.tagged,
        },
        C::ThreadMarkUnread(_) => {
            let completed_at = facts
                .latest_run_completed_at
                .as_deref()
                .and_then(parse_iso_millis)
                .ok_or_else(|| {
                    target.reject(format!(
                        "Thread {thread_id} has no completed run to mark unread."
                    ))
                })?;
            ThreadMutation::MarkUnread {
                visited_at: Some(format_iso_millis(completed_at - 1)),
            }
        }
        C::ThreadInteractionModeSet(c) => ThreadMutation::InteractionModeSet {
            interaction_mode: c.interaction_mode.clone(),
        },
        _ => unreachable!("unsupported commands returned above"),
    };

    let r#type = thread_event_type(&mutation);
    let payload = next_thread_state(thread, mutation, &context.now);
    let event = thread_event(
        context.event_ids.next_event_id(),
        r#type,
        payload,
        &context.now,
    );
    Ok(Decision {
        events: vec![event],
        effects: Vec::new(),
    })
}

/// Wraps a thread snapshot in the event that records it.
pub(crate) fn thread_event(
    id: EventId,
    r#type: ThreadEventType,
    payload: OrchestrationV2AppThread,
    occurred_at: &DateTimeUtc,
) -> OrchestrationV2DomainEvent {
    OrchestrationV2DomainEvent::ThreadArchived(OrchestrationV2DomainEventThreadArchived {
        id,
        thread_id: payload.id.clone(),
        run_id: None,
        node_id: None,
        driver: None,
        provider_instance_id: Some(payload.provider_instance_id.clone()),
        raw_event_id: None,
        occurred_at: occurred_at.clone(),
        r#type,
        payload,
    })
}
