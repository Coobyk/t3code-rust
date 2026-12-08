//! Terminal session RPC service.
//!
//! This composes the terminal crate's PTY, shell, history and wire types into the websocket
//! server. It intentionally keeps the first composition smaller than upstream: history is
//! in-memory rather than persisted across server restarts, split-write ownership and shared
//! viewer grid arbitration are not implemented yet, and subprocess activity labels are not
//! polled. The process, output, resize, clear, close and attach/observe semantics are real.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::stream;
use serde_json::Value;
use t3rs_terminal::terminal::errors::TerminalError;
use t3rs_terminal::terminal::history::{
    BoundedTerminalHistory, DEFAULT_HISTORY_BYTE_LIMIT, DEFAULT_HISTORY_LINE_LIMIT,
};
use t3rs_terminal::terminal::pty::{
    pty_input, NativePtyAdapter, PtyAdapter, PtyEvent, PtyExit, PtySignal, PtySpawnInput,
};
use t3rs_terminal::terminal::sanitize::snapshot_history;
use t3rs_terminal::terminal::sequence::retain_terminal_snapshot_history;
use t3rs_terminal::terminal::shell::{
    create_terminal_spawn_env, default_shell, resolve_shell_candidates, Env, Platform,
    SpawnEnvInput,
};
use t3rs_terminal::terminal::types::{
    terminal_label, TerminalAttachEvent, TerminalAttachInput, TerminalClearInput,
    TerminalCloseInput, TerminalEvent, TerminalMetadataEvent, TerminalObserveInput,
    TerminalOpenInput, TerminalResizeInput, TerminalSnapshot, TerminalStatus, TerminalSummary,
    TerminalWriteInput,
};
use tokio::sync::broadcast;

use crate::rpc::server::{decode_payload, RpcCall, RpcError, RpcReply, RpcRouter};

const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 30;
const EVENT_CAPACITY: usize = 512;

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn fail(error: TerminalError) -> RpcError {
    RpcError::fail(error.to_wire())
}

fn lookup(thread_id: &str, terminal_id: &str) -> TerminalError {
    TerminalError::SessionLookup {
        thread_id: thread_id.to_owned(),
        terminal_id: terminal_id.to_owned(),
    }
}

fn validate_cwd(cwd: &str) -> Result<(), TerminalError> {
    match std::fs::metadata(cwd) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(TerminalError::CwdNotDirectory {
            cwd: cwd.to_owned(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(TerminalError::CwdNotFound {
                cwd: cwd.to_owned(),
            })
        }
        Err(error) => Err(TerminalError::CwdStat {
            cwd: cwd.to_owned(),
            cause: error.to_string(),
        }),
    }
}

struct SessionMutable {
    cwd: String,
    worktree_path: Option<String>,
    status: TerminalStatus,
    pid: Option<u32>,
    history: BoundedTerminalHistory,
    pending_control_sequence: String,
    exit_code: Option<i32>,
    exit_signal: Option<i32>,
    updated_at: String,
    cols: u16,
    rows: u16,
    process: Option<Arc<dyn t3rs_terminal::terminal::pty::PtyProcess>>,
    shell: Option<String>,
    error: Option<String>,
    runtime_env: Option<Env>,
    stop_on_settle: bool,
}

struct TerminalSession {
    thread_id: String,
    terminal_id: String,
    inner: Mutex<SessionMutable>,
    sequence: AtomicU64,
    generation: Mutex<String>,
    events: broadcast::Sender<TerminalEvent>,
}

impl TerminalSession {
    fn new(input: &TerminalOpenInput) -> Self {
        Self {
            thread_id: input.thread_id.clone(),
            terminal_id: input.terminal_id.clone(),
            inner: Mutex::new(SessionMutable {
                cwd: input.cwd.clone(),
                worktree_path: input.worktree_path.clone().flatten(),
                status: TerminalStatus::Starting,
                pid: None,
                history: BoundedTerminalHistory::new(
                    DEFAULT_HISTORY_LINE_LIMIT,
                    "",
                    DEFAULT_HISTORY_BYTE_LIMIT,
                ),
                pending_control_sequence: String::new(),
                exit_code: None,
                exit_signal: None,
                updated_at: now(),
                cols: input.cols.unwrap_or(DEFAULT_COLS),
                rows: input.rows.unwrap_or(DEFAULT_ROWS),
                process: None,
                shell: None,
                error: None,
                runtime_env: input.env.clone(),
                stop_on_settle: input.stop_on_settle.unwrap_or(false),
            }),
            sequence: AtomicU64::new(0),
            generation: Mutex::new(uuid::Uuid::new_v4().to_string()),
            events: broadcast::channel(EVENT_CAPACITY).0,
        }
    }

    fn next_sequence(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn reset_generation(&self) {
        *self.generation.lock().expect("terminal generation lock") =
            uuid::Uuid::new_v4().to_string();
    }

    fn publish(&self, event: TerminalEvent) {
        let _ = self.events.send(event);
    }

    fn summary(&self) -> TerminalSummary {
        let inner = self.inner.lock().expect("terminal session lock");
        TerminalSummary {
            thread_id: self.thread_id.clone(),
            terminal_id: self.terminal_id.clone(),
            cwd: inner.cwd.clone(),
            worktree_path: inner.worktree_path.clone(),
            status: inner.status,
            pid: inner.pid,
            exit_code: inner.exit_code,
            exit_signal: inner.exit_signal,
            has_running_subprocess: false,
            label: terminal_label(&self.terminal_id),
            updated_at: inner.updated_at.clone(),
        }
    }

    fn snapshot(
        &self,
        supports_sequence_state: bool,
        max_history_bytes: Option<usize>,
    ) -> TerminalSnapshot {
        let inner = self.inner.lock().expect("terminal session lock");
        let mut history = inner.history.value();
        let mut retained_sequence_state = None;
        if let Some(max_bytes) = max_history_bytes {
            let retained = retain_terminal_snapshot_history(&history, max_bytes);
            history = retained.history;
            retained_sequence_state = retained.history_sequence_state;
        }
        let replay = snapshot_history(
            history,
            &inner.pending_control_sequence,
            supports_sequence_state,
        );
        TerminalSnapshot {
            thread_id: self.thread_id.clone(),
            terminal_id: self.terminal_id.clone(),
            cwd: inner.cwd.clone(),
            worktree_path: inner.worktree_path.clone(),
            status: inner.status,
            pid: inner.pid,
            supports_conditional_writes: true,
            history: replay.history,
            history_sequence_state: if supports_sequence_state {
                replay.history_sequence_state.or(retained_sequence_state)
            } else {
                None
            },
            exit_code: inner.exit_code,
            exit_signal: inner.exit_signal,
            label: terminal_label(&self.terminal_id),
            updated_at: inner.updated_at.clone(),
            sequence: self.sequence.load(Ordering::SeqCst),
            session_generation: self
                .generation
                .lock()
                .expect("terminal generation lock")
                .clone(),
            incremental: false,
            cols: inner.cols,
            rows: inner.rows,
            error: inner.error.clone(),
        }
    }

    fn stop_process(&self) {
        let process = {
            let mut inner = self.inner.lock().expect("terminal session lock");
            inner.process.take()
        };
        if let Some(process) = process {
            let _ = process.kill(PtySignal::Kill);
        }
    }

    fn handle_output(&self, data: String) {
        let visible = {
            let mut inner = self.inner.lock().expect("terminal session lock");
            let sanitized = t3rs_terminal::terminal::sanitize::sanitize_terminal_history_chunk(
                &inner.pending_control_sequence,
                &data,
            );
            inner.pending_control_sequence = sanitized.pending_control_sequence;
            inner.history.append(&sanitized.visible_text);
            inner.updated_at = now();
            sanitized.visible_text
        };
        let sequence = self.next_sequence();
        self.publish(TerminalEvent::Output {
            thread_id: self.thread_id.clone(),
            terminal_id: self.terminal_id.clone(),
            sequence,
            data,
        });
        let _ = visible;
    }

    fn handle_exit(&self, exit: PtyExit) {
        {
            let mut inner = self.inner.lock().expect("terminal session lock");
            inner.status = TerminalStatus::Exited;
            inner.exit_code = Some(exit.exit_code);
            inner.exit_signal = exit.signal;
            inner.process = None;
            inner.pid = None;
            inner.updated_at = now();
        }
        let sequence = self.next_sequence();
        self.publish(TerminalEvent::Exited {
            thread_id: self.thread_id.clone(),
            terminal_id: self.terminal_id.clone(),
            sequence,
            exit_code: Some(exit.exit_code),
            exit_signal: exit.signal,
        });
    }
}

struct ManagerState {
    sessions: HashMap<(String, String), Arc<TerminalSession>>,
}

/// The server's terminal sessions.
#[derive(Clone)]
pub struct TerminalManager {
    state: Arc<Mutex<ManagerState>>,
    metadata_events: broadcast::Sender<TerminalMetadataEvent>,
    manager_id: String,
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalManager {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ManagerState {
                sessions: HashMap::new(),
            })),
            metadata_events: broadcast::channel(EVENT_CAPACITY).0,
            manager_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    fn key(input_thread: &str, input_terminal: &str) -> (String, String) {
        (input_thread.to_owned(), input_terminal.to_owned())
    }

    fn session(&self, thread_id: &str, terminal_id: &str) -> Option<Arc<TerminalSession>> {
        self.state
            .lock()
            .expect("terminal manager lock")
            .sessions
            .get(&Self::key(thread_id, terminal_id))
            .cloned()
    }

    fn watch_session_metadata(&self, session: &Arc<TerminalSession>) {
        let mut receiver = session.events.subscribe();
        let sender = self.metadata_events.clone();
        let session = session.clone();
        tokio::spawn(async move {
            while let Ok(event) = receiver.recv().await {
                if matches!(event, TerminalEvent::Closed { .. }) {
                    break;
                }
                if matches!(
                    event,
                    TerminalEvent::Started { .. }
                        | TerminalEvent::Restarted { .. }
                        | TerminalEvent::Exited { .. }
                        | TerminalEvent::Error { .. }
                        | TerminalEvent::Activity { .. }
                ) {
                    let _ = sender.send(TerminalMetadataEvent::Upsert {
                        terminal: session.summary(),
                    });
                }
            }
        });
    }

    fn start_session(&self, session: &Arc<TerminalSession>, cols: u16, rows: u16) {
        let (cwd, runtime_env, thread_id) = {
            let mut inner = session.inner.lock().expect("terminal session lock");
            inner.status = TerminalStatus::Starting;
            inner.error = None;
            inner.shell = None;
            inner.exit_code = None;
            inner.exit_signal = None;
            inner.pid = None;
            inner.cols = cols;
            inner.rows = rows;
            inner.updated_at = now();
            (
                inner.cwd.clone(),
                inner.runtime_env.clone(),
                session.thread_id.clone(),
            )
        };
        let platform = Platform::current();
        let base_env: Env = std::env::vars().collect();
        let spawn_env = create_terminal_spawn_env(SpawnEnvInput {
            base_env: &base_env,
            runtime_env: runtime_env.as_ref(),
            runtime_unset_env: &[],
            platform,
            home: &std::env::var("HOME").unwrap_or_else(|_| "/".into()),
            thread_id: &thread_id,
            app_version: env!("CARGO_PKG_VERSION"),
        });
        let requested = default_shell(platform, &base_env);
        let configured = runtime_env
            .as_ref()
            .and_then(|env| env.get("T3CODE_TERMINAL_SHELL"))
            .or_else(|| base_env.get("T3CODE_TERMINAL_SHELL"))
            .map(String::as_str);
        let candidates =
            resolve_shell_candidates(&requested, platform, &base_env, configured, &|path| {
                Path::new(path).is_file()
            });
        let adapter = NativePtyAdapter;
        let mut errors = Vec::new();
        let mut spawned = None;
        for candidate in candidates {
            match adapter.spawn(PtySpawnInput {
                shell: candidate.shell.clone(),
                args: candidate.args.clone(),
                cwd: cwd.clone(),
                cols,
                rows,
                env: spawn_env.clone(),
            }) {
                Ok(result) => {
                    spawned = Some((candidate, result));
                    break;
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        let Some((candidate, (process, events))) = spawned else {
            let message = if errors.is_empty() {
                "No shell candidates are available".to_owned()
            } else {
                errors.join("; ")
            };
            {
                let mut inner = session.inner.lock().expect("terminal session lock");
                inner.status = TerminalStatus::Error;
                inner.error = Some(message.clone());
                inner.updated_at = now();
            }
            session.reset_generation();
            let sequence = session.next_sequence();
            session.publish(TerminalEvent::Error {
                thread_id: session.thread_id.clone(),
                terminal_id: session.terminal_id.clone(),
                sequence,
                message,
            });
            return;
        };

        let pid = process.pid();
        {
            let mut inner = session.inner.lock().expect("terminal session lock");
            inner.process = Some(process.clone());
            inner.shell = Some(candidate.format());
            inner.pid = Some(pid);
            inner.status = TerminalStatus::Running;
            inner.updated_at = now();
        }
        session.reset_generation();
        let sequence = session.next_sequence();
        let snapshot = session.snapshot(true, None);
        session.publish(TerminalEvent::Started {
            thread_id: session.thread_id.clone(),
            terminal_id: session.terminal_id.clone(),
            sequence,
            snapshot: Box::new(snapshot),
        });
        let reader_session = session.clone();
        tokio::spawn(async move {
            let mut events = events;
            while let Some(event) = events.recv().await {
                match event {
                    PtyEvent::Data(data) => reader_session.handle_output(data),
                    PtyEvent::Exit(exit) => {
                        reader_session.handle_exit(exit);
                        break;
                    }
                }
            }
        });
    }

    /// Opens or reuses a terminal, following upstream's restart-on-launch-context-change rule.
    pub fn open(&self, input: TerminalOpenInput) -> Result<TerminalSnapshot, TerminalError> {
        validate_cwd(&input.cwd)?;
        if let Some(provider_instance_id) = input.provider_instance_id.as_deref() {
            return Err(TerminalError::ProviderInstanceNotFound {
                provider_instance_id: provider_instance_id.to_owned(),
            });
        }
        let key = Self::key(&input.thread_id, &input.terminal_id);
        let existing = {
            self.state
                .lock()
                .expect("terminal manager lock")
                .sessions
                .get(&key)
                .cloned()
        };
        let session = if let Some(session) = existing {
            let (launch_changed, inactive, current_cols, current_rows) = {
                let inner = session.inner.lock().expect("terminal session lock");
                let next_worktree = match input.worktree_path.clone() {
                    Some(value) => value,
                    None => inner.worktree_path.clone(),
                };
                (
                    inner.cwd != input.cwd
                        || inner.worktree_path != next_worktree
                        || inner.runtime_env != input.env,
                    matches!(inner.status, TerminalStatus::Exited | TerminalStatus::Error),
                    inner.cols,
                    inner.rows,
                )
            };
            {
                let mut inner = session.inner.lock().expect("terminal session lock");
                if let Some(stop) = input.stop_on_settle {
                    inner.stop_on_settle = stop;
                }
                inner.runtime_env = input.env.clone();
                if let Some(worktree) = input.worktree_path.clone() {
                    inner.worktree_path = worktree;
                }
            }
            if launch_changed || inactive {
                session.stop_process();
                let mut inner = session.inner.lock().expect("terminal session lock");
                inner.cwd = input.cwd.clone();
                inner.history.clear();
                inner.pending_control_sequence.clear();
                inner.status = TerminalStatus::Starting;
                inner.process = None;
                inner.pid = None;
                inner.updated_at = now();
                drop(inner);
                self.start_session(
                    &session,
                    input.cols.unwrap_or(current_cols),
                    input.rows.unwrap_or(current_rows),
                );
            } else {
                let target_cols = input.cols.unwrap_or(current_cols);
                let target_rows = input.rows.unwrap_or(current_rows);
                if target_cols != current_cols || target_rows != current_rows {
                    let _ = self.resize(TerminalResizeInput {
                        thread_id: input.thread_id.clone(),
                        terminal_id: input.terminal_id.clone(),
                        cols: target_cols,
                        rows: target_rows,
                    });
                }
            }
            session
        } else {
            let session = Arc::new(TerminalSession::new(&input));
            self.watch_session_metadata(&session);
            self.state
                .lock()
                .expect("terminal manager lock")
                .sessions
                .insert(key, session.clone());
            let (cols, rows) = {
                let inner = session.inner.lock().expect("terminal session lock");
                (inner.cols, inner.rows)
            };
            self.start_session(&session, cols, rows);
            session
        };
        Ok(session.snapshot(true, None))
    }

    pub fn write(&self, input: TerminalWriteInput) -> Result<(), TerminalError> {
        let session = self
            .session(&input.thread_id, &input.terminal_id)
            .ok_or_else(|| lookup(&input.thread_id, &input.terminal_id))?;
        let (process, status, pid) = {
            let inner = session.inner.lock().expect("terminal session lock");
            (inner.process.clone(), inner.status, inner.pid)
        };
        if input.expected_pid.is_some()
            && (input.expected_pid != pid || status != TerminalStatus::Running)
        {
            return Err(TerminalError::ProcessChanged);
        }
        let Some(process) = process else {
            if status == TerminalStatus::Exited {
                return Ok(());
            }
            return Err(TerminalError::NotRunning {
                thread_id: input.thread_id,
                terminal_id: input.terminal_id,
            });
        };
        if status != TerminalStatus::Running {
            return Err(TerminalError::NotRunning {
                thread_id: input.thread_id,
                terminal_id: input.terminal_id,
            });
        }
        process
            .write(&pty_input(&input.data, input.binary.unwrap_or(false)))
            .map_err(|error| TerminalError::Write {
                thread_id: input.thread_id,
                terminal_id: input.terminal_id,
                terminal_pid: process.pid(),
                cause: error.to_string(),
            })
    }

    pub fn resize(&self, input: TerminalResizeInput) -> Result<(), TerminalError> {
        let Some(session) = self.session(&input.thread_id, &input.terminal_id) else {
            return Ok(());
        };
        let process = {
            let inner = session.inner.lock().expect("terminal session lock");
            if inner.status != TerminalStatus::Running
                || (inner.cols == input.cols && inner.rows == input.rows)
            {
                return Ok(());
            }
            inner.process.clone()
        };
        let Some(process) = process else {
            return Ok(());
        };
        process
            .resize(input.cols, input.rows)
            .map_err(|error| TerminalError::Resize {
                thread_id: input.thread_id.clone(),
                terminal_id: input.terminal_id.clone(),
                terminal_pid: process.pid(),
                cols: input.cols,
                rows: input.rows,
                cause: error.to_string(),
            })?;
        let mut inner = session.inner.lock().expect("terminal session lock");
        inner.cols = input.cols;
        inner.rows = input.rows;
        inner.updated_at = now();
        Ok(())
    }

    pub fn clear(&self, input: TerminalClearInput) -> Result<(), TerminalError> {
        let session = self
            .session(&input.thread_id, &input.terminal_id)
            .ok_or_else(|| lookup(&input.thread_id, &input.terminal_id))?;
        let pending = {
            let mut inner = session.inner.lock().expect("terminal session lock");
            inner.history.clear();
            let pending = if inner.pending_control_sequence.is_empty() {
                None
            } else {
                Some(
                    t3rs_terminal::terminal::sanitize::unfinished_sequence_replay(
                        &inner.pending_control_sequence,
                    ),
                )
            };
            inner.updated_at = now();
            pending
        };
        session.reset_generation();
        let sequence = session.next_sequence();
        session.publish(TerminalEvent::Cleared {
            thread_id: input.thread_id,
            terminal_id: input.terminal_id,
            sequence,
            pending_control_sequence: pending,
        });
        Ok(())
    }

    fn close_one(&self, thread_id: &str, terminal_id: &str) {
        let key = Self::key(thread_id, terminal_id);
        let session = self
            .state
            .lock()
            .expect("terminal manager lock")
            .sessions
            .remove(&key);
        if let Some(session) = session {
            session.stop_process();
            let sequence = session.next_sequence();
            session.publish(TerminalEvent::Closed {
                thread_id: thread_id.to_owned(),
                terminal_id: terminal_id.to_owned(),
                sequence: Some(sequence),
            });
            let _ = self.metadata_events.send(TerminalMetadataEvent::Remove {
                thread_id: thread_id.to_owned(),
                terminal_id: terminal_id.to_owned(),
            });
        }
    }

    pub fn close(&self, input: TerminalCloseInput) {
        if let Some(terminal_id) = input.terminal_id {
            self.close_one(&input.thread_id, &terminal_id);
            return;
        }
        let keys = {
            self.state
                .lock()
                .expect("terminal manager lock")
                .sessions
                .keys()
                .filter(|(thread, _)| *thread == input.thread_id)
                .cloned()
                .collect::<Vec<_>>()
        };
        for (_, terminal_id) in keys {
            self.close_one(&input.thread_id, &terminal_id);
        }
    }

    fn attach_event_value(event: TerminalAttachEvent) -> Result<Value, RpcError> {
        serde_json::to_value(event)
            .map_err(|error| RpcError::die(format!("failed to encode terminal event: {error}")))
    }

    fn stream_for(&self, session: Arc<TerminalSession>, input: TerminalObserveInput) -> RpcReply {
        let initial = TerminalAttachEvent::Snapshot(Box::new(session.snapshot(
            input.supports_snapshot_sequence_state.unwrap_or(false),
            input.max_history_bytes,
        )));
        let receiver = session.events.subscribe();
        let stream = stream::unfold(
            (Some(initial), receiver, session, false),
            |(initial, mut receiver, session, ended)| async move {
                if ended {
                    return None;
                }
                if let Some(initial) = initial {
                    let value = Self::attach_event_value(initial);
                    return Some((value, (None, receiver, session, false)));
                }
                loop {
                    match receiver.recv().await {
                        Ok(event) => {
                            let closes = matches!(event, TerminalEvent::Closed { .. });
                            let value = Self::attach_event_value(TerminalAttachEvent::from(event));
                            return Some((value, (None, receiver, session, closes)));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let snapshot = TerminalAttachEvent::Snapshot(Box::new(
                                session.snapshot(true, None),
                            ));
                            let value = Self::attach_event_value(snapshot);
                            return Some((value, (None, receiver, session, false)));
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            },
        );
        RpcReply::Stream(Box::pin(stream))
    }

    pub fn observe(&self, input: TerminalObserveInput) -> Result<RpcReply, TerminalError> {
        let session = self
            .session(&input.thread_id, &input.terminal_id)
            .ok_or_else(|| lookup(&input.thread_id, &input.terminal_id))?;
        Ok(self.stream_for(session, input))
    }

    pub fn attach(&self, input: TerminalAttachInput) -> Result<RpcReply, TerminalError> {
        let observe = input.observe.clone();
        let existing = self.session(&input.observe.thread_id, &input.observe.terminal_id);
        let session = if let Some(session) = existing {
            let inactive = matches!(
                session.inner.lock().expect("terminal session lock").status,
                TerminalStatus::Exited | TerminalStatus::Error
            );
            if inactive && input.restart_if_not_running.unwrap_or(false) {
                let open_input = TerminalOpenInput {
                    thread_id: input.observe.thread_id.clone(),
                    terminal_id: input.observe.terminal_id.clone(),
                    cwd: input.cwd.clone().unwrap_or_else(|| {
                        session
                            .inner
                            .lock()
                            .expect("terminal session lock")
                            .cwd
                            .clone()
                    }),
                    worktree_path: input.worktree_path.clone(),
                    cols: input.cols,
                    rows: input.rows,
                    env: input.env.clone(),
                    provider_instance_id: input.provider_instance_id.clone(),
                    stop_on_settle: input.stop_on_settle,
                };
                self.open(open_input)?;
            }
            session
        } else {
            let Some(cwd) = input.cwd.clone() else {
                return Err(lookup(&input.observe.thread_id, &input.observe.terminal_id));
            };
            self.open(TerminalOpenInput {
                thread_id: input.observe.thread_id.clone(),
                terminal_id: input.observe.terminal_id.clone(),
                cwd,
                worktree_path: input.worktree_path.clone(),
                cols: input.cols,
                rows: input.rows,
                env: input.env.clone(),
                provider_instance_id: input.provider_instance_id.clone(),
                stop_on_settle: input.stop_on_settle,
            })?;
            self.session(&input.observe.thread_id, &input.observe.terminal_id)
                .ok_or_else(|| lookup(&input.observe.thread_id, &input.observe.terminal_id))?
        };
        Ok(self.stream_for(session, observe))
    }

    pub fn metadata_stream(&self) -> RpcReply {
        let terminals = {
            self.state
                .lock()
                .expect("terminal manager lock")
                .sessions
                .values()
                .map(|session| session.summary())
                .collect::<Vec<_>>()
        };
        let initial = TerminalMetadataEvent::Snapshot {
            terminals,
            manager_id: self.manager_id.clone(),
        };
        let receiver = self.metadata_events.subscribe();
        let stream = stream::unfold(
            (Some(initial), receiver),
            |(initial, mut receiver)| async move {
                if let Some(initial) = initial {
                    let value = serde_json::to_value(initial).map_err(|error| {
                        RpcError::die(format!("failed to encode terminal metadata: {error}"))
                    });
                    return Some((value, (None, receiver)));
                }
                loop {
                    match receiver.recv().await {
                        Ok(event) => {
                            let value = serde_json::to_value(event).map_err(|error| {
                                RpcError::die(format!(
                                    "failed to encode terminal metadata: {error}"
                                ))
                            });
                            return Some((value, (None, receiver)));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            },
        );
        RpcReply::Stream(Box::pin(stream))
    }
}

/// Registers terminal RPC methods.
pub fn register(router: &mut RpcRouter<()>, manager: TerminalManager) {
    {
        let manager = manager.clone();
        router
            .register(
                "terminal.open",
                move |_call: RpcCall<()>, payload: Value| {
                    let manager = manager.clone();
                    async move {
                        let input = decode_payload::<TerminalOpenInput>(payload)?;
                        let snapshot = manager.open(input).map_err(fail)?;
                        RpcReply::value(snapshot)
                    }
                },
            )
            .expect("terminal.open is a declared RPC");
    }
    {
        let manager = manager.clone();
        router
            .register(
                "terminal.write",
                move |_call: RpcCall<()>, payload: Value| {
                    let manager = manager.clone();
                    async move {
                        let input = decode_payload::<TerminalWriteInput>(payload)?;
                        manager.write(input).map_err(fail)?;
                        Ok(RpcReply::Void)
                    }
                },
            )
            .expect("terminal.write is a declared RPC");
    }
    {
        let manager = manager.clone();
        router
            .register(
                "terminal.resize",
                move |_call: RpcCall<()>, payload: Value| {
                    let manager = manager.clone();
                    async move {
                        let input = decode_payload::<TerminalResizeInput>(payload)?;
                        manager.resize(input).map_err(fail)?;
                        Ok(RpcReply::Void)
                    }
                },
            )
            .expect("terminal.resize is a declared RPC");
    }
    {
        let manager = manager.clone();
        router
            .register(
                "terminal.clear",
                move |_call: RpcCall<()>, payload: Value| {
                    let manager = manager.clone();
                    async move {
                        let input = decode_payload::<TerminalClearInput>(payload)?;
                        manager.clear(input).map_err(fail)?;
                        Ok(RpcReply::Void)
                    }
                },
            )
            .expect("terminal.clear is a declared RPC");
    }
    {
        let manager = manager.clone();
        router
            .register(
                "terminal.close",
                move |_call: RpcCall<()>, payload: Value| {
                    let manager = manager.clone();
                    async move {
                        let input = decode_payload::<TerminalCloseInput>(payload)?;
                        manager.close(input);
                        Ok(RpcReply::Void)
                    }
                },
            )
            .expect("terminal.close is a declared RPC");
    }
    {
        let manager = manager.clone();
        router
            .register(
                "terminal.observe",
                move |_call: RpcCall<()>, payload: Value| {
                    let manager = manager.clone();
                    async move {
                        let input = decode_payload::<TerminalObserveInput>(payload)?;
                        manager.observe(input).map_err(fail)
                    }
                },
            )
            .expect("terminal.observe is a declared RPC");
    }
    {
        let manager = manager.clone();
        router
            .register(
                "terminal.attach",
                move |_call: RpcCall<()>, payload: Value| {
                    let manager = manager.clone();
                    async move {
                        let input = decode_payload::<TerminalAttachInput>(payload)?;
                        manager.attach(input).map_err(fail)
                    }
                },
            )
            .expect("terminal.attach is a declared RPC");
    }
    router
        .register(
            "subscribeTerminalMetadata",
            move |_call: RpcCall<()>, _payload: Value| {
                let manager = manager.clone();
                async move { Ok(manager.metadata_stream()) }
            },
        )
        .expect("subscribeTerminalMetadata is a declared RPC");
}
