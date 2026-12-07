//! Startup sequencing: the command gate and the ordered startup phases.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use tokio::sync::{mpsc, oneshot, watch};

use crate::lifecycle::{LifecycleEventInput, ServerLifecycleEvents};

/// Why commands can never be accepted: startup failed, or the server is shutting down.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Server runtime startup failed before command readiness.")]
pub struct ServerRuntimeStartupError {
    pub mode: String,
    pub host: Option<String>,
    pub port: u16,
    pub cause: String,
}

/// A command's outcome: its own error, or the startup failure that kept it from running.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatedError<E> {
    #[error(transparent)]
    Startup(ServerRuntimeStartupError),
    #[error("{0}")]
    Command(E),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Readiness {
    Pending,
    Ready,
    Failed(ServerRuntimeStartupError),
}

type QueuedCommand = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Holds commands that arrive before startup finishes and runs them, one at a
/// time in arrival order, once the server is ready. After readiness commands
/// run directly on the caller.
pub struct CommandGate {
    readiness: watch::Sender<Readiness>,
    queue: mpsc::UnboundedSender<QueuedCommand>,
    worker: tokio::task::JoinHandle<()>,
    transition: Mutex<()>,
}

impl Drop for CommandGate {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Default for CommandGate {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandGate {
    /// Must be called inside a Tokio runtime: it spawns the queue worker.
    pub fn new() -> Self {
        let (queue, mut queued) = mpsc::unbounded_channel::<QueuedCommand>();
        let worker = tokio::spawn(async move {
            while let Some(command) = queued.recv().await {
                command.await;
            }
        });
        Self {
            readiness: watch::channel(Readiness::Pending).0,
            queue,
            worker,
            transition: Mutex::new(()),
        }
    }

    pub async fn await_command_ready(&self) -> Result<(), ServerRuntimeStartupError> {
        wait_ready(self.readiness.subscribe()).await
    }

    pub fn is_ready(&self) -> bool {
        *self.readiness.borrow() == Readiness::Ready
    }

    /// The first settlement wins, as with a one-shot promise.
    pub fn signal_command_ready(&self) {
        self.settle(Readiness::Ready);
    }

    pub fn fail_command_ready(&self, error: ServerRuntimeStartupError) {
        self.settle(Readiness::Failed(error));
    }

    fn settle(&self, next: Readiness) {
        let _guard = self.transition.lock().unwrap_or_else(|e| e.into_inner());
        self.readiness.send_if_modified(|current| {
            let pending = *current == Readiness::Pending;
            if pending {
                *current = next;
            }
            pending
        });
    }

    pub async fn enqueue_command<A, E, F>(&self, command: F) -> Result<A, GatedError<E>>
    where
        F: Future<Output = Result<A, E>> + Send + 'static,
        A: Send + 'static,
        E: Send + 'static,
    {
        let readiness = self.readiness.borrow().clone();
        match readiness {
            Readiness::Ready => return command.await.map_err(GatedError::Command),
            Readiness::Failed(error) => return Err(GatedError::Startup(error)),
            Readiness::Pending => {}
        }
        let (result, settled) = oneshot::channel();
        let ready = self.readiness.subscribe();
        let queued: QueuedCommand = Box::pin(async move {
            let outcome = match wait_ready(ready).await {
                Ok(()) => command.await.map_err(GatedError::Command),
                Err(error) => Err(GatedError::Startup(error)),
            };
            let _ = result.send(outcome);
        });
        if self.queue.send(queued).is_err() {
            return Err(GatedError::Startup(gate_closed()));
        }
        settled
            .await
            .unwrap_or_else(|_| Err(GatedError::Startup(gate_closed())))
    }
}

fn gate_closed() -> ServerRuntimeStartupError {
    ServerRuntimeStartupError {
        mode: String::new(),
        host: None,
        port: 0,
        cause: "Server runtime is shutting down.".into(),
    }
}

async fn wait_ready(
    mut readiness: watch::Receiver<Readiness>,
) -> Result<(), ServerRuntimeStartupError> {
    match readiness
        .wait_for(|state| *state != Readiness::Pending)
        .await
    {
        Ok(state) => match &*state {
            Readiness::Failed(error) => Err(error.clone()),
            _ => Ok(()),
        },
        Err(_) => Err(gate_closed()),
    }
}

pub type PhaseError = Box<dyn std::error::Error + Send + Sync>;

/// The services startup drives, in the order it drives them. The owning
/// crates implement the phases; the server only sequences them.
#[async_trait::async_trait]
pub trait StartupPhases: Send + Sync + 'static {
    /// Starts the keybindings and settings runtimes. Failures are logged by
    /// the implementation and never block startup.
    async fn start_configuration(&self) {}

    /// Number of legacy threads awaiting migration.
    async fn pending_legacy_thread_count(&self) -> u64 {
        0
    }

    async fn import_legacy_shells(&self) -> Result<(), PhaseError> {
        Ok(())
    }

    /// Process-loss recovery. Must finish before the effect worker starts.
    async fn recover(&self) -> Result<(), PhaseError>;

    async fn recover_delegated_tasks(&self) -> Result<(), PhaseError> {
        Ok(())
    }

    /// Starts the effect worker daemon; it keeps running after this returns.
    async fn start_effect_worker(&self) -> Result<(), PhaseError>;

    /// The welcome payload, including any auto-bootstrapped project/thread.
    async fn resolve_welcome(
        &self,
    ) -> Result<t3rs_contracts::ServerLifecycleWelcomePayload, PhaseError>;

    /// The ready payload, stamped at the moment commands are accepted.
    async fn resolve_ready(
        &self,
    ) -> Result<t3rs_contracts::ServerLifecycleReadyPayload, PhaseError>;

    /// Hydrates legacy transcripts; runs in the background after activation.
    async fn import_pending_transcripts(&self) -> Result<(), PhaseError> {
        Ok(())
    }

    /// Background work that must not delay readiness: automatic pulls, the
    /// startup heartbeat, pairing URL output and browser open.
    async fn run_background(&self) {}

    /// Runs when the runtime is torn down: stop sessions, reconcile.
    async fn shutdown(&self) {}
}

#[derive(Debug, Clone, Default)]
pub struct StartupConfig {
    pub mode: String,
    pub host: Option<String>,
    pub port: u16,
}

/// Owns startup for one server runtime.
pub struct ServerRuntimeStartup {
    gate: Arc<CommandGate>,
    http_listening: watch::Sender<bool>,
    config: StartupConfig,
    phases: Arc<dyn StartupPhases>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl ServerRuntimeStartup {
    /// Forks startup. Commands queue until it signals readiness; a failure
    /// fails every queued and later command with the startup error and calls
    /// `abort`.
    pub fn start(
        config: StartupConfig,
        phases: Arc<dyn StartupPhases>,
        lifecycle: Arc<ServerLifecycleEvents>,
        abort: Option<Box<dyn FnOnce(ServerRuntimeStartupError) + Send>>,
    ) -> Arc<Self> {
        let this = Arc::new(Self {
            gate: Arc::new(CommandGate::new()),
            http_listening: watch::channel(false).0,
            config,
            phases,
            tasks: Mutex::new(Vec::new()),
        });
        let runtime = Arc::clone(&this);
        let main = tokio::spawn(async move {
            if let Err(cause) = runtime.run(&lifecycle).await {
                tracing::error!(%cause, "server runtime startup failed");
                let error = runtime.error(cause.to_string());
                runtime.gate.fail_command_ready(error.clone());
                if let Some(abort) = abort {
                    abort(error);
                }
            }
        });
        this.track(main);
        this
    }

    fn error(&self, cause: String) -> ServerRuntimeStartupError {
        ServerRuntimeStartupError {
            mode: self.config.mode.clone(),
            host: self.config.host.clone(),
            port: self.config.port,
            cause,
        }
    }

    fn track(&self, task: tokio::task::JoinHandle<()>) {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(task);
    }

    async fn run(self: &Arc<Self>, lifecycle: &ServerLifecycleEvents) -> Result<(), PhaseError> {
        use t3rs_contracts::{
            ServerLifecycleLegacyThreadMigrationPayload as Migration,
            ServerLifecycleLegacyThreadMigrationPayloadStatus as MigrationStatus,
        };
        let phases = &self.phases;
        phases.start_configuration().await;

        let legacy_threads = phases.pending_legacy_thread_count().await;
        if legacy_threads > 0 {
            lifecycle.publish(LifecycleEventInput::LegacyThreadMigration(Migration {
                status: MigrationStatus::Running,
                total_thread_count: legacy_threads,
            }));
        }

        // Order matters: recovery reconciles projections and drains the
        // outbox before the worker may claim anything.
        phases.import_legacy_shells().await?;
        phases.recover().await?;
        phases.recover_delegated_tasks().await?;
        phases.start_effect_worker().await?;
        let welcome = phases.resolve_welcome().await?;

        // Background work is parked until activation so it cannot race the
        // phases above or delay readiness.
        let mut activated = self.gate.readiness.subscribe();
        let background = Arc::clone(phases);
        let transcripts_imported = Arc::new(tokio::sync::Notify::new());
        let notify_imported = Arc::clone(&transcripts_imported);
        self.track(tokio::spawn(async move {
            let ready = activated
                .wait_for(|state| *state != Readiness::Pending)
                .await
                .is_ok_and(|state| *state == Readiness::Ready);
            if !ready {
                return;
            }
            let transcripts = async {
                match background.import_pending_transcripts().await {
                    Ok(()) => notify_imported.notify_one(),
                    Err(cause) => tracing::warn!(%cause, "legacy transcript import failed"),
                }
            };
            tokio::join!(transcripts, background.run_background());
        }));

        let mut listening = self.http_listening.subscribe();
        listening
            .wait_for(|listening| *listening)
            .await
            .map_err(|_| "http listener was dropped before it started")?;

        lifecycle.publish(LifecycleEventInput::Welcome(welcome));
        tracing::debug!("Accepting commands");
        self.gate.signal_command_ready();
        let ready = phases.resolve_ready().await?;
        lifecycle.publish(LifecycleEventInput::Ready(ready));

        if legacy_threads > 0 {
            transcripts_imported.notified().await;
            lifecycle.publish(LifecycleEventInput::LegacyThreadMigration(Migration {
                status: MigrationStatus::Complete,
                total_thread_count: legacy_threads,
            }));
        }
        Ok(())
    }

    pub async fn await_command_ready(&self) -> Result<(), ServerRuntimeStartupError> {
        self.gate.await_command_ready().await
    }

    /// Called by the host once the listener accepts connections.
    pub fn mark_http_listening(&self) {
        self.http_listening.send_replace(true);
    }

    pub async fn enqueue_command<A, E, F>(&self, command: F) -> Result<A, GatedError<E>>
    where
        F: Future<Output = Result<A, E>> + Send + 'static,
        A: Send + 'static,
        E: Send + 'static,
    {
        self.gate.enqueue_command(command).await
    }

    /// Fails pending commands, stops startup and background tasks, then runs
    /// the shutdown phase.
    pub async fn shutdown(&self) {
        self.gate
            .fail_command_ready(self.error("Server runtime is shutting down.".into()));
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for task in tasks {
            task.abort();
        }
        self.phases.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn startup_error() -> ServerRuntimeStartupError {
        ServerRuntimeStartupError {
            mode: "web".into(),
            host: None,
            port: 3773,
            cause: "boom".into(),
        }
    }

    #[tokio::test]
    async fn queued_commands_run_in_order_after_readiness() {
        let gate = Arc::new(CommandGate::new());
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for index in 0..3 {
            let gate = Arc::clone(&gate);
            let log = Arc::clone(&log);
            handles.push(tokio::spawn(async move {
                gate.enqueue_command(async move {
                    // A later command must not start while an earlier one is suspended.
                    tokio::time::sleep(Duration::from_millis(5 * (3 - index))).await;
                    log.lock().unwrap().push(index);
                    Ok::<_, ()>(index)
                })
                .await
            }));
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(log.lock().unwrap().is_empty());
        assert!(!gate.is_ready());
        gate.signal_command_ready();
        for (index, handle) in handles.into_iter().enumerate() {
            assert_eq!(handle.await.unwrap(), Ok(index as u64));
        }
        assert_eq!(*log.lock().unwrap(), vec![0, 1, 2]);
        gate.await_command_ready().await.unwrap();
    }

    #[tokio::test]
    async fn ready_gate_runs_commands_directly_and_keeps_their_errors() {
        let gate = CommandGate::new();
        gate.signal_command_ready();
        assert_eq!(gate.enqueue_command(async { Ok::<_, ()>(7) }).await, Ok(7));
        assert_eq!(
            gate.enqueue_command(async { Err::<(), _>("bad") }).await,
            Err(GatedError::Command("bad"))
        );
    }

    #[tokio::test]
    async fn failure_fails_queued_and_later_commands() {
        let gate = Arc::new(CommandGate::new());
        let ran = Arc::new(Mutex::new(false));
        let queued = {
            let (gate, ran) = (Arc::clone(&gate), Arc::clone(&ran));
            tokio::spawn(async move {
                gate.enqueue_command(async move {
                    *ran.lock().unwrap() = true;
                    Ok::<_, ()>(())
                })
                .await
            })
        };
        tokio::task::yield_now().await;
        gate.fail_command_ready(startup_error());
        assert_eq!(
            queued.await.unwrap(),
            Err(GatedError::Startup(startup_error()))
        );
        assert!(!*ran.lock().unwrap());
        assert_eq!(
            gate.enqueue_command(async { Ok::<_, ()>(()) }).await,
            Err(GatedError::Startup(startup_error()))
        );
        assert_eq!(gate.await_command_ready().await, Err(startup_error()));
        // The first settlement wins.
        gate.signal_command_ready();
        assert!(!gate.is_ready());
    }

    #[derive(Default)]
    struct Phases {
        log: Mutex<Vec<&'static str>>,
        fail_recovery: bool,
    }

    impl Phases {
        fn push(&self, entry: &'static str) {
            self.log.lock().unwrap().push(entry);
        }
    }

    #[async_trait::async_trait]
    impl StartupPhases for Phases {
        async fn start_configuration(&self) {
            self.push("configuration");
        }
        async fn import_legacy_shells(&self) -> Result<(), PhaseError> {
            self.push("legacy-shells");
            Ok(())
        }
        async fn recover(&self) -> Result<(), PhaseError> {
            self.push("recover");
            if self.fail_recovery {
                return Err("recovery exploded".into());
            }
            Ok(())
        }
        async fn recover_delegated_tasks(&self) -> Result<(), PhaseError> {
            self.push("delegated");
            Ok(())
        }
        async fn start_effect_worker(&self) -> Result<(), PhaseError> {
            self.push("worker");
            Ok(())
        }
        async fn resolve_welcome(
            &self,
        ) -> Result<t3rs_contracts::ServerLifecycleWelcomePayload, PhaseError> {
            self.push("welcome");
            Err("no environment in this test".into())
        }
        async fn resolve_ready(
            &self,
        ) -> Result<t3rs_contracts::ServerLifecycleReadyPayload, PhaseError> {
            Err("no environment in this test".into())
        }
        async fn shutdown(&self) {
            self.push("shutdown");
        }
    }

    #[tokio::test]
    async fn phases_run_in_order_and_failure_fails_the_gate() {
        let phases = Arc::new(Phases::default());
        let (aborted, abort_rx) = oneshot::channel();
        let startup = ServerRuntimeStartup::start(
            StartupConfig {
                mode: "web".into(),
                host: None,
                port: 1,
            },
            phases.clone(),
            Arc::new(ServerLifecycleEvents::new()),
            Some(Box::new(move |error| {
                let _ = aborted.send(error);
            })),
        );
        let error = startup.await_command_ready().await.unwrap_err();
        assert_eq!(error.cause, "no environment in this test");
        assert_eq!(abort_rx.await.unwrap(), error);
        assert_eq!(
            *phases.log.lock().unwrap(),
            vec![
                "configuration",
                "legacy-shells",
                "recover",
                "delegated",
                "worker",
                "welcome"
            ]
        );
        assert_eq!(
            startup.enqueue_command(async { Ok::<_, ()>(()) }).await,
            Err(GatedError::Startup(error))
        );
    }

    #[tokio::test]
    async fn recovery_failure_never_starts_the_worker() {
        let phases = Arc::new(Phases {
            fail_recovery: true,
            ..Default::default()
        });
        let startup = ServerRuntimeStartup::start(
            StartupConfig::default(),
            phases.clone(),
            Arc::new(ServerLifecycleEvents::new()),
            None,
        );
        assert_eq!(
            startup.await_command_ready().await.unwrap_err().cause,
            "recovery exploded"
        );
        assert!(!phases.log.lock().unwrap().contains(&"worker"));
        startup.shutdown().await;
        assert_eq!(phases.log.lock().unwrap().last(), Some(&"shutdown"));
    }
}
