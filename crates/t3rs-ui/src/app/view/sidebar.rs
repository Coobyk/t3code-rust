//! Environments, their connection state, and their projects and threads.

use rune::tok::{self, radius, type_, Theme};
use rune::{col, el, row, text, El, ScrollSpec};

use super::button;
use crate::app::state::{AppState, Environment};
use crate::connection::{present, status_text, PresentedPhase};
use crate::routes::ThreadRoute;
use crate::sync::row as wire;
use crate::sync::shell::ShellStatus;

/// What a thread row says about its state, most urgent first.
pub fn thread_badge(thread: &wire::Row) -> Option<&'static str> {
    if !wire::is_nullish(thread, "pendingRuntimeRequest") {
        return Some("Needs you");
    }
    match wire::str_field(thread, "status")? {
        "preparing" | "starting" | "running" => Some("Working"),
        "waiting" => Some("Waiting"),
        "queued" => Some("Queued"),
        "failed" => Some("Failed"),
        _ if wire::bool_field(thread, "hasActionableProposedPlan") => Some("Plan ready"),
        _ => None,
    }
}

fn connection(environment: &Environment, state: &AppState, t: Theme) -> El {
    let presented = present(environment.supervisor.state());
    let dot = match presented.phase {
        PresentedPhase::Connected => tok::accent(4, state.dark),
        PresentedPhase::Connecting | PresentedPhase::Reconnecting => tok::accent(3, state.dark),
        PresentedPhase::Error | PresentedPhase::Unsupported => tok::accent(2, state.dark),
        _ => t.text_secondary,
    };
    let id = environment.id.clone();
    let mut header = row()
        .key(format!("env-{id}"))
        .w_full()
        .gap(8.0)
        .center_y()
        .child(el().size(8.0, 8.0).radius(4.0).fill(dot))
        .child(
            text(environment.label.clone())
                .font(type_::TITLE)
                .color(t.text)
                .grow(1.0)
                .truncate(),
        );
    if matches!(
        presented.phase,
        PresentedPhase::Reconnecting | PresentedPhase::Error | PresentedPhase::Offline
    ) {
        let retry = id.clone();
        header = header.child(
            button(format!("env-retry-{id}"), "Retry", t, false)
                .on_press(move |s: &mut AppState| s.retry_connection(&retry)),
        );
    }
    let mut status = status_text(&presented);
    // Rows restored from cache are shown, but say so.
    if presented.phase == PresentedPhase::Connected && environment.shell.status != ShellStatus::Live
    {
        status = "Synchronizing…".to_owned();
    }
    col().w_full().gap(2.0).child(header).child(
        text(status)
            .key(format!("env-status-{id}"))
            .font(type_::LABEL)
            .color(t.text_secondary)
            .wrap(),
    )
}

fn thread_row(
    environment_id: &str,
    thread: &wire::Row,
    selected: bool,
    state: &AppState,
    t: Theme,
) -> El {
    let thread_id = wire::id(thread).to_owned();
    let title = wire::str_field(thread, "title")
        .filter(|title| !title.is_empty())
        .unwrap_or("New thread");
    let route = ThreadRoute::Server {
        environment_id: environment_id.to_owned(),
        thread_id: thread_id.clone(),
    };
    let mut item = row()
        .key(format!("thread-{environment_id}-{thread_id}"))
        .role("button")
        .label(title.to_owned())
        .focusable(true)
        .w_full()
        .h(30.0)
        .px(8.0)
        .gap(8.0)
        .center_y()
        .radius(radius::SM)
        .fill(if selected { t.control_off } else { t.bg })
        .child(
            text(title.to_owned())
                .font(type_::BODY)
                .color(t.text)
                .grow(1.0)
                .truncate(),
        )
        .on_press(move |s: &mut AppState| s.open(route.clone()));
    if let Some(badge) = thread_badge(thread) {
        let color = if badge == "Needs you" {
            tok::accent(3, state.dark)
        } else {
            t.text_secondary
        };
        item = item.child(text(badge).font(type_::LABEL).color(color));
    }
    item
}

fn environment(environment: &Environment, state: &AppState, t: Theme) -> El {
    let mut section = col()
        .w_full()
        .gap(6.0)
        .child(connection(environment, state, t));
    let Some(snapshot) = &environment.shell.snapshot else {
        return section;
    };
    let open = state.route_thread();
    for project in &snapshot.projects {
        let project_id = wire::id(project).to_owned();
        let title = wire::str_field(project, "title")
            .or(wire::str_field(project, "workspaceRoot"))
            .unwrap_or("Project");
        let (environment_id, new_project) = (environment.id.clone(), project_id.clone());
        section = section.child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text(title.to_owned())
                        .font(type_::SECTION)
                        .color(t.text_secondary)
                        .grow(1.0)
                        .truncate(),
                )
                .child(
                    button(
                        format!("new-thread-{}-{project_id}", environment.id),
                        "New",
                        t,
                        false,
                    )
                    .on_press(move |s: &mut AppState| s.new_thread(&environment_id, &new_project)),
                ),
        );
        // Newest activity first, as the server orders a project's threads.
        let mut threads: Vec<&wire::Row> = snapshot
            .threads
            .iter()
            .filter(|thread| {
                wire::str_field(thread, "projectId") == Some(&project_id)
                    && wire::is_nullish(thread, "deletedAt")
                    && wire::is_nullish(thread, "archivedAt")
            })
            .collect();
        threads
            .sort_by(|a, b| wire::str_field(b, "updatedAt").cmp(&wire::str_field(a, "updatedAt")));
        for thread in threads {
            let selected = open.as_ref().is_some_and(|open| {
                open.environment_id == environment.id && open.thread_id == wire::id(thread)
            });
            section = section.child(thread_row(&environment.id, thread, selected, state, t));
        }
        // Threads waiting to be created list under their project until the server has them.
        for (draft_id, draft) in state.drafts.draft_threads() {
            if draft.environment_id != environment.id || draft.project_id != project_id {
                continue;
            }
            let route = ThreadRoute::Draft {
                draft_id: draft_id.clone(),
            };
            let selected = state.route.as_ref() == Some(&route);
            let label = if draft.promoted_to.is_some() {
                "Sending…"
            } else {
                "Draft"
            };
            section = section.child(
                row()
                    .key(format!("draft-{draft_id}"))
                    .role("button")
                    .label("New thread")
                    .focusable(true)
                    .w_full()
                    .h(30.0)
                    .px(8.0)
                    .gap(8.0)
                    .center_y()
                    .radius(radius::SM)
                    .fill(if selected { t.control_off } else { t.bg })
                    .child(text("New thread").font(type_::BODY).color(t.text).grow(1.0))
                    .child(text(label).font(type_::LABEL).color(t.text_secondary))
                    .on_press(move |s: &mut AppState| s.open(route.clone())),
            );
        }
    }
    section
}

pub fn view(state: &AppState, t: Theme) -> El {
    let mut list = col().key("sidebar-list").w_full().gap(16.0);
    if state.environments.is_empty() {
        list = list.child(
            text("No environments. Add a server to see its projects and threads.")
                .key("sidebar-empty")
                .font(type_::BODY)
                .color(t.text_secondary)
                .wrap(),
        );
    }
    for item in &state.environments {
        list = list.child(environment(item, state, t));
    }
    col()
        .key("sidebar")
        .w(280.0)
        .h_full()
        .padding(12.0)
        .fill(t.card)
        .child(list.scroll(ScrollSpec::default()).shrink().min_h(0.0))
}
