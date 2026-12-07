//! What the thread view shows for a route: the thread, a wait, or why it is not there.

use crate::sync::row;
use crate::sync::shell::ShellStatus;
use crate::sync::thread::{ThreadState, ThreadStatus};

/// A route names a server thread or a draft that has not been sent yet.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ThreadRoute {
    Server {
        environment_id: String,
        thread_id: String,
    },
    Draft {
        draft_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteRenderState {
    Loading,
    Ready,
    Missing,
    Unreachable,
    Failed,
}

/// Absence from the shell means "gone" only when the shell is live.
pub fn is_shell_authoritative(status: ShellStatus) -> bool {
    status == ShellStatus::Live
}

#[derive(Debug, Clone, Copy)]
pub struct RouteInput<'a> {
    pub bootstrap_complete: bool,
    pub server_thread_exists: bool,
    pub server_thread_deleted: bool,
    /// The thread's detail, for a thread the shell does not list (yet).
    pub unlisted_detail: Option<&'a ThreadState>,
    pub draft_thread_exists: bool,
    /// No enabled connection to the thread's environment, so its shell never goes live.
    pub environment_unreachable: bool,
}

pub fn resolve_render_state(input: RouteInput<'_>) -> RouteRenderState {
    if input.draft_thread_exists || (input.server_thread_exists && !input.server_thread_deleted) {
        return RouteRenderState::Ready;
    }
    if input.environment_unreachable {
        return RouteRenderState::Unreachable;
    }
    if !input.bootstrap_complete {
        return RouteRenderState::Loading;
    }
    let detail = input.unlisted_detail;
    if input.server_thread_exists || detail.is_some_and(|d| d.status == ThreadStatus::Deleted) {
        return RouteRenderState::Missing;
    }
    // Shell membership can lag a new thread; its detail decides.
    let Some(projection) = detail.and_then(|detail| detail.projection.as_ref()) else {
        return if detail.is_some_and(|detail| detail.error.is_some()) {
            RouteRenderState::Failed
        } else {
            RouteRenderState::Loading
        };
    };
    if row::is_nullish(&projection.thread, "deletedAt")
        && row::is_nullish(&projection.thread, "archivedAt")
    {
        RouteRenderState::Ready
    } else {
        RouteRenderState::Missing
    }
}
