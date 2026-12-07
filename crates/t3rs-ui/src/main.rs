use t3rs_ui::app::state::AppState;
use t3rs_ui::app::{fixture, spec};
use t3rs_ui::routes::ThreadRoute;

fn demo() -> AppState {
    let mut state = fixture::state();
    state.open(ThreadRoute::Server {
        environment_id: fixture::ENVIRONMENT.to_owned(),
        thread_id: "t1".to_owned(),
    });
    fixture::deliver_thread(&mut state);
    state.drain_host();
    state
}

fn main() {
    // No transport is wired in yet: `--demo` shows the interface over a recorded session.
    let demo_mode = std::env::args().any(|arg| arg == "--demo");
    rune::run(spec(if demo_mode { demo } else { AppState::default }));
}
