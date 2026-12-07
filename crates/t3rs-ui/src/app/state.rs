//! Everything the interface knows, and how host events change it.

use std::collections::BTreeMap;

use rune::TextEdit;
use serde_json::Value;

use super::host::{HostCommand, HostEvent};
use crate::composer::dispatch::{ActiveTurnAction, LocalCommands};
use crate::composer::drafts::{ComposerDraft, DraftStore, DraftTarget, ThreadRef};
use crate::connection::{Effect, Event, Phase, Supervisor, TargetKind};
use crate::requests::pending_input::DraftAnswer;
use crate::routes::{resolve_render_state, RouteInput, RouteRenderState, ThreadRoute};
use crate::sync::outbox::{delivery_action, DeliveryAction, Outbox};
use crate::sync::row::{self, Row};
use crate::sync::shell::{
    ShellChange, ShellEvent, ShellFollowUp, ShellState, ShellStatus, ShellStreamItem,
};
use crate::sync::thread::{
    ThreadFollowUp, ThreadRetention, ThreadState, ThreadStatus, ThreadStreamItem,
};

/// Thread details kept without a viewer.
pub const MAX_IDLE_THREADS: usize = 24;

pub struct Environment {
    pub id: String,
    pub label: String,
    pub supervisor: Supervisor,
    pub shell: ShellState,
    pub threads: BTreeMap<String, ThreadState>,
    /// The model a new thread starts with, from the server's configuration.
    pub default_model_selection: Value,
    pub local_commands: LocalCommands,
    /// The provider keeps an automatic compaction running when steered.
    pub steers_during_compaction: bool,
}

impl Environment {
    pub fn new(id: &str, label: &str, target: TargetKind) -> Self {
        Self {
            id: id.to_owned(),
            label: label.to_owned(),
            supervisor: Supervisor::new(target),
            shell: ShellState::default(),
            threads: BTreeMap::new(),
            default_model_selection: Value::Null,
            local_commands: LocalCommands {
                fresh_session: true,
                ..LocalCommands::default()
            },
            steers_during_compaction: false,
        }
    }

    pub fn connected(&self) -> bool {
        self.supervisor.state().phase == Phase::Connected
    }

    pub fn thread_row(&self, thread_id: &str) -> Option<&Row> {
        self.shell.snapshot.as_ref()?.thread(thread_id)
    }
}

/// What a queued command needs to undo itself if the server refuses it.
#[derive(Debug, Clone, PartialEq)]
pub struct Queued {
    pub environment_id: String,
    pub command: Value,
    /// The draft the command was sent from, restored on a final failure.
    pub draft: Option<(DraftTarget, ComposerDraft)>,
    /// The draft thread this creation promotes.
    pub promotes: Option<String>,
}

/// Where ids come from: random in the app, counted in tests.
pub enum IdSource {
    Random,
    Counter(u64),
}

impl IdSource {
    pub fn next(&mut self, prefix: &str) -> String {
        match self {
            Self::Random => uuid::Uuid::new_v4().to_string(),
            Self::Counter(next) => {
                *next += 1;
                format!("{prefix}-{next}")
            }
        }
    }
}

pub struct AppState {
    pub environments: Vec<Environment>,
    pub route: Option<ThreadRoute>,
    pub drafts: DraftStore,
    pub composer: TextEdit,
    /// Answers being edited, keyed by `request:question`.
    pub input_drafts: BTreeMap<String, DraftAnswer>,
    pub outbox: Outbox<Queued>,
    /// Commands waiting for the host to take them.
    pub host: Vec<HostCommand>,
    pub ids: IdSource,
    pub now_ms: u64,
    pub retention: ThreadRetention,
    pub active_turn_default: ActiveTurnAction,
    /// The alternate send: queue where the default steers, and the reverse.
    pub alternate_send: bool,
    /// `/clear` was run: the next send starts a fresh provider session.
    pub fresh_session_armed: bool,
    /// The last thing that went wrong, shown until dismissed.
    pub notice: Option<String>,
    pub dark: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            environments: Vec::new(),
            route: None,
            drafts: DraftStore::default(),
            composer: TextEdit::default(),
            input_drafts: BTreeMap::new(),
            outbox: Outbox::default(),
            host: Vec::new(),
            ids: IdSource::Random,
            now_ms: 0,
            retention: ThreadRetention::new(MAX_IDLE_THREADS),
            active_turn_default: ActiveTurnAction::default(),
            alternate_send: false,
            fresh_session_armed: false,
            notice: None,
            dark: true,
        }
    }
}

impl AppState {
    pub fn environment(&self, id: &str) -> Option<&Environment> {
        self.environments
            .iter()
            .find(|environment| environment.id == id)
    }

    pub fn environment_mut(&mut self, id: &str) -> Option<&mut Environment> {
        self.environments
            .iter_mut()
            .find(|environment| environment.id == id)
    }

    /// Takes the commands queued since the last call.
    pub fn drain_host(&mut self) -> Vec<HostCommand> {
        if self.drafts.take_dirty() {
            if let Ok(json) = serde_json::to_string(&self.drafts) {
                self.host.push(HostCommand::PersistDrafts { json });
            }
        }
        std::mem::take(&mut self.host)
    }

    /// The server thread the route shows: the route's own, or the one a promoting draft
    /// is becoming.
    pub fn route_thread(&self) -> Option<ThreadRef> {
        match self.route.as_ref()? {
            ThreadRoute::Server {
                environment_id,
                thread_id,
            } => Some(ThreadRef {
                environment_id: environment_id.clone(),
                thread_id: thread_id.clone(),
            }),
            ThreadRoute::Draft { draft_id } => {
                self.drafts.draft_thread(draft_id)?.promoted_to.clone()
            }
        }
    }

    pub fn draft_target(&self) -> Option<DraftTarget> {
        Some(match self.route.as_ref()? {
            ThreadRoute::Server {
                environment_id,
                thread_id,
            } => DraftTarget::Thread(ThreadRef {
                environment_id: environment_id.clone(),
                thread_id: thread_id.clone(),
            }),
            ThreadRoute::Draft { draft_id } => DraftTarget::Draft(draft_id.clone()),
        })
    }

    pub fn thread_state(&self, thread: &ThreadRef) -> Option<&ThreadState> {
        self.environment(&thread.environment_id)?
            .threads
            .get(&thread.thread_id)
    }

    pub fn render_state(&self) -> Option<RouteRenderState> {
        let route = self.route.as_ref()?;
        let draft_thread_exists = match route {
            ThreadRoute::Draft { draft_id } => self.drafts.draft_thread(draft_id).is_some(),
            ThreadRoute::Server { .. } => false,
        };
        let thread = self.route_thread();
        let environment = thread
            .as_ref()
            .and_then(|t| self.environment(&t.environment_id));
        let listed = thread
            .as_ref()
            .and_then(|t| environment?.thread_row(&t.thread_id));
        Some(resolve_render_state(RouteInput {
            // Absence from the shell means "gone" only once the shell is live.
            bootstrap_complete: environment.is_some_and(|e| e.shell.status == ShellStatus::Live),
            server_thread_exists: listed.is_some(),
            server_thread_deleted: listed.is_some_and(|row| !row::is_nullish(row, "deletedAt")),
            unlisted_detail: thread.as_ref().and_then(|t| self.thread_state(t)),
            draft_thread_exists,
            environment_unreachable: thread.is_some() && environment.is_none(),
        }))
    }

    fn push_connection_effects(&mut self, environment_id: &str, effects: Vec<Effect>) {
        for effect in effects {
            if let Effect::Resubscribe { .. } = effect {
                self.subscribe_all(environment_id);
                continue;
            }
            self.host.push(HostCommand::Connection {
                environment_id: environment_id.to_owned(),
                effect,
            });
        }
    }

    /// Durable subscriptions follow the session: every open stream resumes from its cursor.
    fn subscribe_all(&mut self, environment_id: &str) {
        let Some(environment) = self.environment_mut(environment_id) else {
            return;
        };
        environment.shell.begin_sync();
        let mut commands = vec![HostCommand::SubscribeShell {
            environment_id: environment_id.to_owned(),
            after_sequence: environment
                .shell
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.sequence),
        }];
        for (thread_id, thread) in &mut environment.threads {
            thread.begin_sync();
            commands.push(HostCommand::SubscribeThread {
                environment_id: environment_id.to_owned(),
                thread_id: thread_id.clone(),
                after_sequence: thread.projection.is_some().then_some(thread.sequence),
            });
        }
        self.host.extend(commands);
    }

    pub fn connection_event(&mut self, environment_id: &str, event: Event) {
        let now = self.now_ms;
        let Some(environment) = self.environment_mut(environment_id) else {
            return;
        };
        let was_connected = environment.connected();
        let effects = environment.supervisor.step(now, event);
        let connected = environment.connected();
        if was_connected && !connected {
            // Rows stay on screen; they are no longer authoritative.
            environment.shell.disconnect();
            environment
                .threads
                .values_mut()
                .for_each(ThreadState::disconnect);
        }
        self.push_connection_effects(environment_id, effects);
        if !was_connected && connected {
            self.subscribe_all(environment_id);
        }
        self.pump_outbox();
    }

    /// Opens a route, releasing the thread the previous one held.
    pub fn open(&mut self, route: ThreadRoute) {
        if self.route.as_ref() == Some(&route) {
            return;
        }
        self.save_composer();
        if let Some(previous) = self.route_thread() {
            let key = format!("{}:{}", previous.environment_id, previous.thread_id);
            let dropped = self.retention.release(&key, self.now_ms);
            self.drop_threads(dropped);
        }
        self.route = Some(route);
        self.input_drafts.clear();
        self.alternate_send = false;
        let prompt = self
            .draft_target()
            .map(|t| self.drafts.prompt(&t).to_owned())
            .unwrap_or_default();
        self.composer = TextEdit::new(prompt);
        self.composer.focused = true;
        if let Some(thread) = self.route_thread() {
            self.retain_thread(&thread);
        }
    }

    fn retain_thread(&mut self, thread: &ThreadRef) {
        self.retention
            .retain(&format!("{}:{}", thread.environment_id, thread.thread_id));
        let Some(environment) = self.environment_mut(&thread.environment_id) else {
            return;
        };
        let connected = environment.connected();
        let state = environment
            .threads
            .entry(thread.thread_id.clone())
            .or_default();
        if state.status == ThreadStatus::Live || !connected {
            return;
        }
        state.begin_sync();
        let after_sequence = state.projection.is_some().then_some(state.sequence);
        self.host.push(HostCommand::SubscribeThread {
            environment_id: thread.environment_id.clone(),
            thread_id: thread.thread_id.clone(),
            after_sequence,
        });
    }

    fn drop_threads(&mut self, keys: Vec<String>) {
        for key in keys {
            let Some((environment_id, thread_id)) = key.split_once(':') else {
                continue;
            };
            if let Some(environment) = self.environment_mut(environment_id) {
                environment.threads.remove(thread_id);
            }
            self.host.push(HostCommand::UnsubscribeThread {
                environment_id: environment_id.to_owned(),
                thread_id: thread_id.to_owned(),
            });
        }
    }

    /// Copies the composer's text into the draft store.
    pub fn save_composer(&mut self) {
        if let Some(target) = self.draft_target() {
            let text = self.composer.text.clone();
            self.drafts.set_prompt(&target, &text, self.now_ms);
        }
    }

    pub fn apply(&mut self, event: HostEvent) {
        match event {
            HostEvent::Tick { now_ms } => {
                self.now_ms = now_ms;
                let expired = self.retention.expire(now_ms);
                self.drop_threads(expired);
                self.pump_outbox();
            }
            HostEvent::Connection {
                environment_id,
                event,
            } => self.connection_event(&environment_id, event),
            HostEvent::ShellItem {
                environment_id,
                item,
            } => {
                let Some(item) = ShellStreamItem::from_wire(&item) else {
                    // A frame that does not decode means the stream cannot be trusted.
                    self.resubscribe_shell(&environment_id);
                    return;
                };
                let Some(environment) = self.environment_mut(&environment_id) else {
                    return;
                };
                // A deleted thread's open detail says so instead of waiting for a stream.
                if let ShellStreamItem::Event(ShellEvent {
                    change: ShellChange::ThreadRemoved { thread_id },
                    ..
                }) = &item
                {
                    if let Some(thread) = environment.threads.get_mut(thread_id) {
                        thread.mark_deleted();
                    }
                }
                if environment.shell.apply(item) == ShellFollowUp::Resubscribe {
                    self.resubscribe_shell(&environment_id);
                }
                self.finish_promotions();
                self.pump_outbox();
            }
            HostEvent::ShellFailed {
                environment_id,
                message,
            } => {
                if let Some(environment) = self.environment_mut(&environment_id) {
                    environment.shell.fail(message);
                }
            }
            HostEvent::ThreadItem {
                environment_id,
                thread_id,
                item,
            } => {
                let Some(environment) = self.environment_mut(&environment_id) else {
                    return;
                };
                // A late frame for a thread nobody holds any more is dropped.
                let Some(thread) = environment.threads.get_mut(&thread_id) else {
                    return;
                };
                let follow_up = match ThreadStreamItem::from_wire(&item) {
                    Some(item) => thread.apply(item),
                    None => ThreadFollowUp::Resubscribe,
                };
                if follow_up == ThreadFollowUp::Resubscribe {
                    thread.begin_sync();
                    let after_sequence = thread.projection.is_some().then_some(thread.sequence);
                    self.host.push(HostCommand::SubscribeThread {
                        environment_id,
                        thread_id,
                        after_sequence,
                    });
                }
            }
            HostEvent::ThreadFailed {
                environment_id,
                thread_id,
                message,
            } => {
                if let Some(thread) = self
                    .environment_mut(&environment_id)
                    .and_then(|e| e.threads.get_mut(&thread_id))
                {
                    thread.error = Some(message);
                    thread.disconnect();
                }
            }
            HostEvent::CommandDelivered { command_id } => {
                self.outbox.delivered(&command_id);
                self.pump_outbox();
            }
            HostEvent::CommandFailed {
                command_id,
                error,
                message,
            } => {
                if let Some(entry) = self
                    .outbox
                    .failed(&command_id, &error, &message, self.now_ms)
                {
                    // A refusal is final: give the text back rather than lose it.
                    if let Some(draft_id) = &entry.payload.promotes {
                        self.drafts.cancel_promotion(draft_id);
                    }
                    if let Some((target, draft)) = entry.payload.draft {
                        self.drafts.restore_after_failed_send(&target, draft);
                        if self.draft_target().as_ref() == Some(&target)
                            && self.composer.text.is_empty()
                        {
                            self.composer = TextEdit::new(self.drafts.prompt(&target).to_owned());
                        }
                    }
                    self.notice = Some(message);
                }
                self.pump_outbox();
            }
        }
    }

    fn resubscribe_shell(&mut self, environment_id: &str) {
        self.host.push(HostCommand::SubscribeShell {
            environment_id: environment_id.to_owned(),
            after_sequence: None,
        });
    }

    /// A promoting draft is done once the shell lists its thread.
    fn finish_promotions(&mut self) {
        let arrived: Vec<String> = self
            .drafts
            .draft_threads()
            .filter(|(_, thread)| {
                thread.promoted_to.as_ref().is_some_and(|promoted| {
                    self.environment(&promoted.environment_id)
                        .is_some_and(|e| e.thread_row(&promoted.thread_id).is_some())
                })
            })
            .map(|(draft_id, _)| draft_id.clone())
            .collect();
        for draft_id in arrived {
            let Some(promoted) = self.drafts.finalize_promotion(&draft_id) else {
                continue;
            };
            // The open view moves to the server route without losing what is typed.
            if self.route == Some(ThreadRoute::Draft { draft_id }) {
                self.route = Some(ThreadRoute::Server {
                    environment_id: promoted.environment_id.clone(),
                    thread_id: promoted.thread_id.clone(),
                });
                self.retain_thread(&promoted);
            }
        }
    }

    /// Sends what the outbox allows now.
    pub fn pump_outbox(&mut self) {
        let environments = &self.environments;
        // A message queued behind its thread's creation waits for it, not for the shell.
        let creating: Vec<String> = self
            .outbox
            .entries()
            .iter()
            .filter(|entry| entry.is_creation)
            .map(|entry| entry.thread_id.clone())
            .collect();
        // A created thread is absent from the shell until its row arrives; that is not deletion.
        let promoting: Vec<String> = self
            .drafts
            .draft_threads()
            .filter_map(|(_, draft)| {
                draft
                    .promoted_to
                    .as_ref()
                    .map(|thread| thread.thread_id.clone())
            })
            .collect();
        let next = self.outbox.next(self.now_ms, |entry| {
            if !entry.is_creation
                && (creating.contains(&entry.thread_id) || promoting.contains(&entry.thread_id))
            {
                return DeliveryAction::Wait;
            }
            let Some(environment) = environments
                .iter()
                .find(|e| e.id == entry.payload.environment_id)
            else {
                return DeliveryAction::Remove;
            };
            delivery_action(
                entry.is_creation,
                environment.thread_row(&entry.thread_id).is_some(),
                environment.shell.status,
                environment.connected(),
                None,
            )
        });
        if let Some(entry) = next {
            self.host.push(HostCommand::Dispatch {
                environment_id: entry.payload.environment_id.clone(),
                command_id: entry.command_id.clone(),
                command: entry.payload.command.clone(),
            });
        }
    }
}
