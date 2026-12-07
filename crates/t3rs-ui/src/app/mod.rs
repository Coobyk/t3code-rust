//! The application: state, actions and the Rune view over them.

pub mod actions;
pub mod fixture;
pub mod host;
pub mod state;
pub mod timeline;
pub mod view;

#[cfg(test)]
mod tests;

use rune::AppSpec;

use state::AppState;

pub const TITLE: &str = "T3 Code";
pub const WINDOW_SIZE: (f32, f32) = (1180.0, 760.0);

pub fn spec(init: fn() -> AppState) -> AppSpec<AppState> {
    AppSpec::new(TITLE, WINDOW_SIZE, init, view::view)
}
