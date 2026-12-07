//! Delivery order of a thread's queued runs. Port of upstream `QueuedRunOrder`.

use std::collections::HashSet;

use t3rs_contracts::{
    OrchestrationV2ConversationMessage, OrchestrationV2Run, OrchestrationV2RunStatus,
};

use crate::time::parse_iso_millis;

/// Whether the run delivers a delegated task's completion rather than user input.
pub fn is_automatic_completion_run(
    messages: &[OrchestrationV2ConversationMessage],
    run: &OrchestrationV2Run,
) -> bool {
    messages
        .iter()
        .any(|message| message.id == run.user_message_id && message.delegated_completion.is_some())
}

/// Queued runs in the order they start. Completions and messages each keep
/// their queue order and interleave by request time, so neither kind can
/// hold the other back while more of it keeps arriving.
pub fn queued_runs_in_delivery_order<'a>(
    runs: &'a [OrchestrationV2Run],
    messages: &[OrchestrationV2ConversationMessage],
) -> Vec<&'a OrchestrationV2Run> {
    let completion_message_ids: HashSet<_> = messages
        .iter()
        .filter(|message| message.delegated_completion.is_some())
        .map(|message| &message.id)
        .collect();
    let mut queued: Vec<_> = runs
        .iter()
        .filter(|run| run.status == OrchestrationV2RunStatus::Queued)
        .collect();
    queued.sort_by_key(|run| {
        (
            run.queue_position.flatten().unwrap_or(run.ordinal),
            run.ordinal,
        )
    });
    let (completions, user_messages): (Vec<_>, Vec<_>) = queued
        .into_iter()
        .partition(|run| completion_message_ids.contains(&run.user_message_id));

    let requested = |run: &OrchestrationV2Run| parse_iso_millis(&run.requested_at).unwrap_or(0);
    let mut ordered = Vec::with_capacity(completions.len() + user_messages.len());
    let (mut completion_index, mut message_index) = (0, 0);
    while let (Some(completion), Some(message)) = (
        completions.get(completion_index),
        user_messages.get(message_index),
    ) {
        if requested(completion) <= requested(message) {
            ordered.push(*completion);
            completion_index += 1;
        } else {
            ordered.push(*message);
            message_index += 1;
        }
    }
    ordered.extend(&completions[completion_index..]);
    ordered.extend(&user_messages[message_index..]);
    ordered
}
