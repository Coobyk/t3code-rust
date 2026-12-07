//! The message field, and how the next send will be delivered.

use rune::tok::{radius, type_, Theme};
use rune::{col, row, text, text_input, El};

use super::button;
use crate::app::state::AppState;
use crate::composer::dispatch::DispatchMode;
use crate::composer::trigger::{detect_trigger, TriggerKind};

/// The send button's label for a dispatch mode.
pub fn send_label(mode: DispatchMode) -> &'static str {
    match mode {
        DispatchMode::Auto => "Send",
        DispatchMode::Queue => "Queue",
        DispatchMode::Steer => "Steer",
        DispatchMode::Restart => "Restart",
    }
}

fn hint(state: &AppState) -> Option<String> {
    if state.fresh_session_armed {
        return Some("The next message starts a fresh session.".to_owned());
    }
    let trigger = detect_trigger(&state.composer.text, state.composer.text.len())?;
    Some(match trigger.kind {
        TriggerKind::SlashCommand => format!("Command: /{}", trigger.query),
        TriggerKind::Path => format!("File: {}", trigger.query),
        TriggerKind::Skill => format!("Skill: {}", trigger.query),
        TriggerKind::PullRequest => format!("Pull request: #{}", trigger.query),
    })
}

pub fn view(state: &AppState, t: Theme) -> El {
    let mode = state.dispatch_mode();
    let running = state.running();
    let field = text_input(&state.composer, type_::BODY)
        .key("composer")
        .label("Message")
        .placeholder(
            if running {
                "Steer or queue a follow-up"
            } else {
                "Ask anything"
            },
            t.text_secondary,
        )
        .color(t.text)
        .grow(1.0)
        .min_h(44.0)
        .padding(12.0)
        .radius(radius::MD)
        .fill(t.card)
        .on_edit(|s: &mut AppState| &mut s.composer)
        .on_submit(|s: &mut AppState, _| s.send());
    let mut actions = row().gap(8.0).center_y();
    if running {
        // While a turn runs, the other delivery is one press away.
        let other = if mode == DispatchMode::Queue {
            "Steer instead"
        } else {
            "Queue instead"
        };
        actions = actions
            .child(
                button("composer-alternate", other, t, false)
                    .on_press(|s: &mut AppState| s.alternate_send = !s.alternate_send),
            )
            .child(
                button("composer-stop", "Stop", t, false)
                    .on_press(|s: &mut AppState| s.interrupt()),
            );
    }
    actions = actions.child(
        button("composer-send", send_label(mode), t, true).on_press(|s: &mut AppState| s.send()),
    );
    let mut composer = col().key("composer-area").w_full().gap(6.0).padding(16.0);
    if let Some(hint) = hint(state) {
        composer = composer.child(
            text(hint)
                .key("composer-hint")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    composer.child(row().w_full().gap(8.0).child(field).child(actions))
}
