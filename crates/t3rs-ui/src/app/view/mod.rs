//! The interface: a sidebar of environments, projects and threads beside the open thread.

mod composer;
mod requests;
mod sidebar;
mod thread;

use rune::tok::{self, radius, type_, Theme};
use rune::{col, el, row, text, Cx, El};

use super::state::AppState;

/// A pressable label. `key` is what tests and assistive technology address it by.
fn button(key: impl Into<String>, label: &str, t: Theme, primary: bool) -> El {
    let (fill, color) = if primary {
        (tok::accent(0, true), t.bg)
    } else {
        (t.control_off, t.text)
    };
    el().key(key.into())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .h(28.0)
        .px(10.0)
        .center()
        .radius(radius::SM)
        .fill(fill)
        .child(text(label.to_owned()).font(type_::LABEL).color(color))
}

pub fn view(state: &AppState, _: &mut Cx<AppState>) -> El {
    let t = tok::theme(state.dark);
    let mut main = col().key("main").grow(1.0).h_full().min_w(0.0);
    if let Some(notice) = &state.notice {
        main = main.child(
            row()
                .key("notice")
                .w_full()
                .px(16.0)
                .py(8.0)
                .gap(12.0)
                .center_y()
                .fill(t.card)
                .child(
                    text(notice.clone())
                        .font(type_::LABEL)
                        .color(tok::accent(2, state.dark))
                        .grow(1.0)
                        .wrap(),
                )
                .child(
                    button("notice-dismiss", "Dismiss", t, false)
                        .on_press(|s: &mut AppState| s.notice = None),
                ),
        );
    }
    main = main.child(thread::view(state, t));
    row()
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(sidebar::view(state, t))
        .child(main)
}
