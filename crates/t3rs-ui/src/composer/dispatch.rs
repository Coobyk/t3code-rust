//! How a send reaches a thread: started now, queued behind the active turn, steering it,
//! or handled by the composer itself.

use super::trigger::{
    is_clear_command, is_usage_limits_command, parse_feedback_command, parse_side_chat_command,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchMode {
    Auto,
    Queue,
    Steer,
    Restart,
}

/// What a send does while a turn is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveTurnAction {
    Queue,
    #[default]
    Steer,
    Restart,
}

impl From<ActiveTurnAction> for DispatchMode {
    fn from(action: ActiveTurnAction) -> Self {
        match action {
            ActiveTurnAction::Queue => DispatchMode::Queue,
            ActiveTurnAction::Steer => DispatchMode::Steer,
            ActiveTurnAction::Restart => DispatchMode::Restart,
        }
    }
}

/// `can_steer` is false while the active turn cannot take steering input.
pub fn resolve_dispatch_mode(
    running: bool,
    alternate_modifier: bool,
    active_turn_default: ActiveTurnAction,
    can_steer: bool,
) -> DispatchMode {
    if !running {
        return DispatchMode::Auto;
    }
    if !can_steer {
        return DispatchMode::Queue;
    }
    if alternate_modifier {
        return if active_turn_default == ActiveTurnAction::Queue {
            DispatchMode::Steer
        } else {
            DispatchMode::Queue
        };
    }
    active_turn_default.into()
}

/// The `message.dispatch` fields a mode maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireDispatch {
    pub dispatch_mode: &'static str,
    pub delivery_intent: Option<&'static str>,
}

pub fn wire_dispatch(mode: DispatchMode) -> WireDispatch {
    match mode {
        DispatchMode::Queue => WireDispatch {
            dispatch_mode: "queue_after_active",
            delivery_intent: None,
        },
        DispatchMode::Auto => WireDispatch {
            dispatch_mode: "start_immediately",
            delivery_intent: Some("auto"),
        },
        DispatchMode::Steer => WireDispatch {
            dispatch_mode: "start_immediately",
            delivery_intent: Some("steer"),
        },
        DispatchMode::Restart => WireDispatch {
            dispatch_mode: "start_immediately",
            delivery_intent: Some("restart"),
        },
    }
}

/// The message that started the active run, as far as compaction cares.
#[derive(Debug, Clone, Copy)]
pub struct RunMessage<'a> {
    pub text: &'a str,
    pub attachments: usize,
}

/// Automatic compaction takes steers only where the provider says a steer leaves it running.
pub fn compaction_blocks_steering(
    compact_command_is_active: bool,
    compaction_running: bool,
    steers_during_compaction: bool,
    run_exists: bool,
    run_message: Option<RunMessage<'_>>,
) -> bool {
    if compact_command_is_active {
        return true;
    }
    if !compaction_running {
        return false;
    }
    if !steers_during_compaction {
        return true;
    }
    if !run_exists {
        return false;
    }
    run_message.is_some_and(|message| {
        message.attachments == 0 && super::trigger::is_compact_command(message.text)
    })
}

/// Which local commands the thread's provider and surface support.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalCommands {
    pub side_chat: bool,
    pub usage_limits: bool,
    pub codex_feedback: bool,
    pub fresh_session: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCommand {
    SideChat {
        prompt: String,
    },
    UsageLimits,
    CodexFeedback {
        reason: Option<String>,
    },
    /// `/clear`: the next send starts a fresh provider session.
    FreshSession,
}

/// The command the composer runs itself, if the draft is one. Such drafts never queue
/// for or steer a running turn.
pub fn local_command(
    text: &str,
    holds_only_text: bool,
    supported: LocalCommands,
) -> Option<LocalCommand> {
    if supported.side_chat {
        if let Some(prompt) = parse_side_chat_command(text) {
            return Some(LocalCommand::SideChat { prompt });
        }
    }
    if !holds_only_text {
        return None;
    }
    if supported.usage_limits && is_usage_limits_command(text) {
        return Some(LocalCommand::UsageLimits);
    }
    if supported.codex_feedback {
        if let Some(reason) = parse_feedback_command(text) {
            return Some(LocalCommand::CodexFeedback { reason });
        }
    }
    (supported.fresh_session && is_clear_command(text)).then_some(LocalCommand::FreshSession)
}
