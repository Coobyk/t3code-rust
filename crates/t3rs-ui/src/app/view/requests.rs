//! Cards for what the thread is waiting on: approvals and questions.

use rune::tok::{self, radius, type_, Theme};
use rune::{col, el, row, text, El};

use super::button;
use crate::app::state::AppState;
use crate::requests::pending::{
    escape_undrawn, ApprovalDecision, PendingApproval, PendingUserInput,
};
use crate::requests::pending_input::is_option_selected;

fn approval_title(kind: &str) -> &'static str {
    match kind {
        "command_execution" | "exec_command" => "Run this command?",
        "file_change" | "apply_patch" => "Apply these changes?",
        "permission_grant" | "permissions" => "Grant this permission?",
        _ => "Approve this action?",
    }
}

fn approval(approval: &PendingApproval, state: &AppState, t: Theme) -> El {
    let id = approval.request_id.clone();
    let mut card = col()
        .key(format!("approval-{id}"))
        .w_full()
        .gap(8.0)
        .padding(12.0)
        .radius(radius::MD)
        .fill(t.card)
        .child(
            text(approval_title(&approval.request_kind))
                .font(type_::TITLE)
                .color(t.text),
        );
    if let Some(detail) = &approval.detail {
        // Shown exactly, with characters that draw nothing made visible.
        card = card.child(
            text(escape_undrawn(detail))
                .font(type_::MONO_CAPTION)
                .color(t.text)
                .wrap(),
        );
    }
    if let Some(reason) = &approval.reason {
        card = card.child(
            text(escape_undrawn(reason))
                .font(type_::BODY)
                .color(t.text_secondary)
                .wrap(),
        );
    }
    if !approval.live {
        return card.child(
            text(
                "The provider session ended before this was answered. Send a message to continue.",
            )
            .font(type_::LABEL)
            .color(tok::accent(3, state.dark))
            .wrap(),
        );
    }
    let act = |key: &str, label: &str, decision: ApprovalDecision, primary: bool| {
        let id = id.clone();
        button(format!("approval-{key}-{id}"), label, t, primary)
            .on_press(move |s: &mut AppState| s.respond(&id, decision, None))
    };
    card.child(
        row()
            .gap(8.0)
            .child(act("accept", "Approve", ApprovalDecision::Accept, true))
            .child(act(
                "session",
                "Approve for session",
                ApprovalDecision::AcceptForSession,
                false,
            ))
            .child(act("decline", "Decline", ApprovalDecision::Decline, false)),
    )
}

fn user_input(input: &PendingUserInput, state: &AppState, t: Theme) -> El {
    let request_id = input.request_id.clone();
    let mut card = col()
        .key(format!("input-{request_id}"))
        .w_full()
        .gap(10.0)
        .padding(12.0)
        .radius(radius::MD)
        .fill(t.card);
    for question in &input.questions {
        let draft = state
            .input_drafts
            .get(&AppState::input_draft_key(&request_id, &question.id));
        let mut block = col().w_full().gap(6.0);
        if !question.header.is_empty() {
            block = block.child(
                text(question.header.clone())
                    .font(type_::SECTION)
                    .color(t.text_secondary),
            );
        }
        block = block.child(
            text(question.question.clone())
                .font(type_::BODY)
                .color(t.text)
                .wrap(),
        );
        let mut options = row().gap(6.0).wrap();
        for option in &question.options {
            let value = option.value.clone().unwrap_or_else(|| option.label.clone());
            let selected = is_option_selected(question, draft, &value);
            let (request, asked) = (request_id.clone(), question.clone());
            let role = if question.multi_select {
                "checkbox"
            } else {
                "radio"
            };
            options = options.child(
                el().key(format!(
                    "option-{request_id}-{}-{}",
                    question.id, option.label
                ))
                .role(role)
                .label(option.label.clone())
                .focusable(true)
                .h(28.0)
                .px(10.0)
                .center()
                .radius(radius::SM)
                .fill(if selected {
                    tok::accent(0, state.dark)
                } else {
                    t.control_off
                })
                .child(
                    text(option.label.clone())
                        .font(type_::LABEL)
                        .color(if selected { t.bg } else { t.text }),
                )
                .on_press(move |s: &mut AppState| s.toggle_answer(&request, &asked, &value)),
            );
        }
        card = card.child(block.child(options));
    }
    let can_submit = state.can_submit_answers(&request_id);
    let submit_id = request_id.clone();
    let mut actions = row().gap(8.0).child(
        button(
            format!("input-submit-{request_id}"),
            "Submit",
            t,
            can_submit,
        )
        .disabled(!can_submit)
        .on_press(move |s: &mut AppState| s.submit_answers(&submit_id)),
    );
    if input.dismissible {
        let dismiss_id = request_id.clone();
        actions = actions.child(
            button(format!("input-dismiss-{request_id}"), "Dismiss", t, false)
                .on_press(move |s: &mut AppState| s.dismiss_user_input(&dismiss_id)),
        );
    }
    card.child(actions)
}

pub fn view(state: &AppState, t: Theme) -> El {
    let pending = state.pending();
    let mut cards = col().key("requests").w_full().gap(8.0).px(16.0);
    for item in &pending.approvals {
        cards = cards.child(approval(item, state, t));
    }
    for item in &pending.user_inputs {
        cards = cards.child(user_input(item, state, t));
    }
    cards
}
