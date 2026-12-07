//! The open thread: its conversation, what it is waiting on, and the composer.

use rune::tok::{self, radius, type_, Theme};
use rune::{col, row, text, El, ScrollSpec};

use super::{composer, requests};
use crate::app::state::AppState;
use crate::app::timeline::{entries, Entry, EntryKind};
use crate::routes::RouteRenderState;
use crate::sync::row as wire;
use crate::sync::thread::ThreadStatus;

fn placeholder(key: &str, title: &str, detail: &str, t: Theme) -> El {
    col()
        .key(key.to_owned())
        .grow(1.0)
        .w_full()
        .center()
        .gap(6.0)
        .padding(24.0)
        .child(text(title.to_owned()).font(type_::TITLE).color(t.text))
        .child(
            text(detail.to_owned())
                .font(type_::BODY)
                .color(t.text_secondary)
                .wrap(),
        )
}

fn entry(item: &Entry, state: &AppState, t: Theme) -> El {
    let (fill, title_color, mono) = match item.kind {
        EntryKind::User => (t.card, t.text, false),
        EntryKind::Assistant => (t.bg, t.text_secondary, false),
        EntryKind::Error => (t.bg, tok::accent(2, state.dark), false),
        EntryKind::Command | EntryKind::FileChange => (t.bg, t.text, true),
        _ => (t.bg, t.text_secondary, false),
    };
    let mut title = item.title.clone();
    if item.active {
        title.push_str(" …");
    }
    if item.inherited {
        title.push_str(" (from parent thread)");
    }
    let title_style = if mono {
        type_::MONO_CAPTION
    } else {
        type_::LABEL
    };
    let mut block = col()
        .key(format!("item-{}", item.id))
        .w_full()
        .gap(4.0)
        .px(12.0)
        .py(8.0)
        .radius(radius::MD)
        .fill(fill)
        .child(text(title).font(title_style).color(title_color).wrap());
    if !item.body.is_empty() {
        let dim = matches!(
            item.kind,
            EntryKind::Reasoning | EntryKind::Command | EntryKind::Notice
        );
        block = block.child(
            text(item.body.clone())
                .font(if item.kind == EntryKind::Command {
                    type_::MONO_CAPTION
                } else {
                    type_::BODY
                })
                .color(if dim { t.text_secondary } else { t.text })
                .wrap(),
        );
    }
    block
}

fn header(state: &AppState, t: Theme) -> El {
    let thread = state.route_thread();
    let shell_row = thread.as_ref().and_then(|thread| {
        state
            .environment(&thread.environment_id)?
            .thread_row(&thread.thread_id)
    });
    let title = shell_row
        .and_then(|shell_row| wire::str_field(shell_row, "title"))
        .filter(|title| !title.is_empty())
        .unwrap_or("New thread");
    let mut header = row()
        .key("thread-header")
        .w_full()
        .h(44.0)
        .px(16.0)
        .gap(12.0)
        .center_y()
        .child(
            text(title.to_owned())
                .key("thread-title")
                .font(type_::TITLE)
                .color(t.text)
                .grow(1.0)
                .truncate(),
        );
    if let Some(branch) = shell_row.and_then(|shell_row| wire::str_field(shell_row, "branch")) {
        header = header.child(
            text(branch.to_owned())
                .font(type_::MONO_CAPTION)
                .color(t.text_secondary),
        );
    }
    // A thread shown from cache says so until its stream catches up.
    let status = thread
        .as_ref()
        .and_then(|thread| state.thread_state(thread))
        .map(|detail| detail.status);
    let syncing = match status {
        Some(ThreadStatus::Cached) => Some("Offline copy"),
        Some(ThreadStatus::Synchronizing) => Some("Synchronizing…"),
        _ => None,
    };
    if let Some(label) = syncing {
        header = header.child(
            text(label)
                .key("thread-sync")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    header
}

pub fn view(state: &AppState, t: Theme) -> El {
    let Some(render) = state.render_state() else {
        return placeholder(
            "thread-none",
            "No thread selected",
            "Pick a thread, or start a new one in a project.",
            t,
        );
    };
    match render {
        RouteRenderState::Loading => {
            return placeholder("thread-loading", "Loading thread…", "", t)
        }
        RouteRenderState::Missing => {
            return placeholder(
                "thread-missing",
                "Thread not found",
                "It was deleted or archived.",
                t,
            )
        }
        RouteRenderState::Unreachable => {
            return placeholder(
                "thread-unreachable",
                "Environment not connected",
                "This thread lives in an environment this app has no connection to.",
                t,
            )
        }
        RouteRenderState::Failed => {
            return placeholder(
                "thread-failed",
                "Could not load thread",
                "Check the connection and try again.",
                t,
            )
        }
        RouteRenderState::Ready => {}
    }
    let detail = state
        .route_thread()
        .and_then(|thread| state.thread_state(&thread));
    let mut timeline = col().key("timeline").w_full().gap(8.0).padding(16.0);
    match detail.and_then(|detail| detail.projection.as_ref()) {
        Some(projection) => {
            if detail.is_some_and(|detail| detail.history_cursor.is_some()) {
                timeline = timeline.child(
                    text("Earlier turns are not loaded.")
                        .key("history-more")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                );
            }
            for item in entries(projection) {
                timeline = timeline.child(entry(&item, state, t));
            }
        }
        None => {
            timeline = timeline.child(
                text("Send a message to start.")
                    .key("timeline-empty")
                    .font(type_::BODY)
                    .color(t.text_secondary),
            );
        }
    }
    col()
        .key("thread")
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .child(header(state, t))
        .child(
            timeline
                .scroll(ScrollSpec::stick_bottom())
                .grow(1.0)
                .shrink()
                .min_h(0.0),
        )
        .child(requests::view(state, t))
        .child(composer::view(state, t))
}
