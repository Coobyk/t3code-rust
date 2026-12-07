//! Owns live provider sessions: one process per provider session id, opened on demand,
//! kept while turns run and released when idle. Port of the lifecycle core of upstream
//! `ProviderSessionManager.ts`. Persistence goes through [`SessionLifecycleSink`], so
//! this crate stays free of storage.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use t3rs_contracts::{
    OrchestrationV2ProviderSession, OrchestrationV2ProviderSessionStatus,
    OrchestrationV2RuntimeRequestStatus, ProviderDriverKind, ProviderInstanceId, ProviderSessionId,
    ProviderThreadId, ThreadId,
};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::adapter_registry::{ProviderAdapterRegistry, ProviderAdapterRegistryError};
use super::installation_gate::ProviderInstallationGate;
use crate::adapter::{
    LiveFlag, ModelSelection, OpenSessionInput, ProviderAdapterError, ProviderSessionRuntime,
    RuntimePolicy,
};
use crate::cause::ErrorCause;

pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// A runtime that cannot restore its session comes back as a summary of the thread, so it stays longer.
pub const NO_RESUME_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const DEFAULT_MAX_IDLE_PIN: Duration = Duration::from_secs(4 * 60 * 60);
pub const RELEASE_CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
/// Past adapters' own 10 s stop fallbacks, so they settle first when the provider answers at all.
pub const PROVIDER_INTERRUPT_TIMEOUT: Duration = Duration::from_secs(15);
pub const UNLOAD_THREAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Providers can announce a retry and never resume. Longer than any adapter's own stall handling.
pub const PROVIDER_RETRY_STALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderSessionReleaseReason {
    IdleTimeout,
    RuntimeError,
    ManualShutdown,
    ServerShutdown,
}

impl ProviderSessionReleaseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IdleTimeout => "idle_timeout",
            Self::RuntimeError => "runtime_error",
            Self::ManualShutdown => "manual_shutdown",
            Self::ServerShutdown => "server_shutdown",
        }
    }

    /// The status the session row takes when released for this reason.
    pub fn session_status(self) -> OrchestrationV2ProviderSessionStatus {
        match self {
            Self::RuntimeError => OrchestrationV2ProviderSessionStatus::Error,
            _ => OrchestrationV2ProviderSessionStatus::Stopped,
        }
    }

    /// What becomes of requests that only the released process could answer.
    pub fn runtime_request_status(self) -> OrchestrationV2RuntimeRequestStatus {
        match self {
            Self::ManualShutdown | Self::ServerShutdown => {
                OrchestrationV2RuntimeRequestStatus::Cancelled
            }
            _ => OrchestrationV2RuntimeRequestStatus::Expired,
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ProviderSessionManagerError {
    #[error("Failed to open provider instance {instance_id} session {provider_session_id}.")]
    Open {
        instance_id: ProviderInstanceId,
        provider_session_id: ProviderSessionId,
        cause: Option<ErrorCause>,
    },
    #[error("Failed to release provider session {provider_session_id}.")]
    Release {
        provider_session_id: ProviderSessionId,
        reason: ProviderSessionReleaseReason,
        cause: Option<ErrorCause>,
    },
}

impl ProviderSessionManagerError {
    pub fn to_cause(&self) -> ErrorCause {
        match self {
            Self::Open { cause, .. } => {
                ErrorCause::tagged("ProviderSessionOpenError").with_optional_cause(cause.clone())
            }
            Self::Release { cause, .. } => {
                ErrorCause::tagged("ProviderSessionReleaseError").with_optional_cause(cause.clone())
            }
        }
    }

    /// True when the provider refused because another process holds the native thread. The
    /// caller must not fall back to a fresh native thread.
    pub fn is_thread_in_use(&self) -> bool {
        match self {
            Self::Open { cause, .. } | Self::Release { cause, .. } => cause
                .as_ref()
                .is_some_and(|cause| cause.has_tag("ProviderAdapterThreadInUseError")),
        }
    }
}

/// A session that left the manager.
#[derive(Debug, Clone, PartialEq)]
pub struct ReleasedSession {
    pub provider_session: OrchestrationV2ProviderSession,
    pub attached_thread_ids: Vec<ThreadId>,
    pub reason: ProviderSessionReleaseReason,
    pub detail: Option<String>,
    /// Turns that were still busy; their runs need terminal states.
    pub busy_turns: Vec<BusyTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BusyTurn {
    pub provider_thread_id: ProviderThreadId,
    pub run_ordinal: u64,
}

/// Persists session lifecycle changes. Failures are logged; the process state has
/// already changed and recovery reconciles projections on the next start.
#[async_trait]
pub trait SessionLifecycleSink: Send + Sync {
    async fn session_attached(
        &self,
        _provider_session: &OrchestrationV2ProviderSession,
        _thread_id: &ThreadId,
    ) -> Result<(), ErrorCause> {
        Ok(())
    }

    async fn session_detached(
        &self,
        _provider_session_id: &ProviderSessionId,
        _thread_id: &ThreadId,
        _detail: Option<&str>,
    ) -> Result<(), ErrorCause> {
        Ok(())
    }

    /// Called after the runtime is out of the manager and before it finishes closing.
    async fn session_released(&self, _released: &ReleasedSession) -> Result<(), ErrorCause> {
        Ok(())
    }
}

/// A sink that persists nothing.
pub struct NoopSessionLifecycleSink;

#[async_trait]
impl SessionLifecycleSink for NoopSessionLifecycleSink {}

/// Work outside the runtime that closing its process would kill.
#[async_trait]
pub trait IdlePinProbe: Send + Sync {
    /// True while an agent of one of these threads has a listening server, e.g. a dev server.
    async fn has_listening_agent_server(&self, _thread_ids: &[ThreadId]) -> bool {
        false
    }
}

pub struct NoIdlePins;

#[async_trait]
impl IdlePinProbe for NoIdlePins {}

#[derive(Clone)]
pub struct ProviderSessionManagerOptions {
    /// Overrides both idle timeouts.
    pub idle_timeout: Option<Duration>,
    pub max_idle_pin: Duration,
    pub prompt_suggestions: bool,
}

impl Default for ProviderSessionManagerOptions {
    fn default() -> Self {
        Self {
            idle_timeout: None,
            max_idle_pin: DEFAULT_MAX_IDLE_PIN,
            prompt_suggestions: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenProviderSession {
    pub thread_id: ThreadId,
    pub provider_session_id: ProviderSessionId,
    pub instance_id: ProviderInstanceId,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub expected_driver: Option<ProviderDriverKind>,
    pub resume_from_session: Option<OrchestrationV2ProviderSession>,
    pub initial_native_thread_id: Option<String>,
    pub initial_provider_item_identity_version: Option<u8>,
}

/// Evaluated atomically with removal; `true` keeps the session.
pub type KeepIf = Pin<Box<dyn Future<Output = bool> + Send>>;

pub struct ReleaseUnlessBusy {
    pub provider_session_id: ProviderSessionId,
    pub own_provider_thread_ids: Vec<ProviderThreadId>,
    pub through_run_ordinal: u64,
    pub keep_if: Option<KeepIf>,
    pub reason: ProviderSessionReleaseReason,
    pub detail: Option<String>,
}

struct Entry {
    runtime: Arc<dyn ProviderSessionRuntime>,
    attached_thread_ids: BTreeSet<ThreadId>,
    supports_multiple_provider_threads: bool,
    /// Increases with every open, so a late release can tell a replacement took its session id.
    open_generation: u64,
    idle_generation: u64,
    busy_turns: HashSet<BusyTurn>,
    idle_task: Option<JoinHandle<()>>,
    pinned_since: Option<Instant>,
}

#[derive(Default)]
struct ReleaseGuard {
    only_if_idle_generation: Option<u64>,
    only_if_open_generation: Option<u64>,
    keep_if_busy_other_than: Option<(Vec<ProviderThreadId>, u64)>,
    keep_if: Option<KeepIf>,
    /// The idle task releases itself; aborting it would cancel the release.
    from_idle_task: bool,
}

struct Inner {
    registry: Arc<dyn ProviderAdapterRegistry>,
    sink: Arc<dyn SessionLifecycleSink>,
    pins: Arc<dyn IdlePinProbe>,
    gate: Arc<ProviderInstallationGate>,
    options: ProviderSessionManagerOptions,
    sessions: Mutex<HashMap<String, Entry>>,
    open_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    open_generations: AtomicU64,
}

#[derive(Clone)]
pub struct ProviderSessionManager {
    inner: Arc<Inner>,
}

fn is_own(turn: &BusyTurn, own: &(Vec<ProviderThreadId>, u64)) -> bool {
    turn.run_ordinal <= own.1 && own.0.contains(&turn.provider_thread_id)
}

impl ProviderSessionManager {
    pub fn new(
        registry: Arc<dyn ProviderAdapterRegistry>,
        sink: Arc<dyn SessionLifecycleSink>,
        options: ProviderSessionManagerOptions,
    ) -> Self {
        Self::with_parts(
            registry,
            sink,
            Arc::new(NoIdlePins),
            Arc::new(ProviderInstallationGate::new()),
            options,
        )
    }

    pub fn with_parts(
        registry: Arc<dyn ProviderAdapterRegistry>,
        sink: Arc<dyn SessionLifecycleSink>,
        pins: Arc<dyn IdlePinProbe>,
        gate: Arc<ProviderInstallationGate>,
        options: ProviderSessionManagerOptions,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                registry,
                sink,
                pins,
                gate,
                options,
                sessions: Mutex::new(HashMap::new()),
                open_locks: Mutex::new(HashMap::new()),
                open_generations: AtomicU64::new(0),
            }),
        }
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.inner.sessions.lock().expect("sessions lock")
    }

    fn idle_timeout_for(&self, runtime: &dyn ProviderSessionRuntime) -> Duration {
        self.inner
            .options
            .idle_timeout
            .unwrap_or(if runtime.can_resume_after_restart() {
                DEFAULT_IDLE_TIMEOUT
            } else {
                NO_RESUME_IDLE_TIMEOUT
            })
    }

    fn open_error(input: &OpenProviderSession, cause: ErrorCause) -> ProviderSessionManagerError {
        ProviderSessionManagerError::Open {
            instance_id: input.instance_id.clone(),
            provider_session_id: input.provider_session_id.clone(),
            cause: Some(cause),
        }
    }

    fn check_driver(
        input: &OpenProviderSession,
        actual: &ProviderDriverKind,
    ) -> Result<(), ProviderSessionManagerError> {
        match &input.expected_driver {
            Some(expected) if expected != actual => Err(Self::open_error(
                input,
                ErrorCause::opaque(format!(
                    "Provider instance {} is driven by {actual}, but this conversation belongs to {expected}.",
                    input.instance_id
                )),
            )),
            _ => Ok(()),
        }
    }

    /// Refuses, before any workspace change, a session `open` would refuse for its driver.
    pub async fn check_compatible(
        &self,
        input: &OpenProviderSession,
    ) -> Result<(), ProviderSessionManagerError> {
        let live_driver = self
            .sessions()
            .get(input.provider_session_id.as_str())
            .map(|entry| entry.runtime.driver().clone());
        let driver = match live_driver {
            Some(driver) => driver,
            None => self
                .inner
                .registry
                .get(&input.instance_id)
                .await
                .map_err(|error| Self::open_error(input, error.to_cause()))?
                .driver()
                .clone(),
        };
        Self::check_driver(input, &driver)
    }

    /// Returns the live runtime of the session, opening its provider if needed. Concurrent
    /// opens of one session id share a single provider process.
    pub async fn open(
        &self,
        input: OpenProviderSession,
    ) -> Result<Arc<dyn ProviderSessionRuntime>, ProviderSessionManagerError> {
        let key = input.provider_session_id.as_str().to_owned();
        let lock = Arc::clone(
            self.inner
                .open_locks
                .lock()
                .expect("open locks")
                .entry(key.clone())
                .or_default(),
        );
        let _opening = lock.lock().await;

        let existing = {
            let sessions = self.sessions();
            sessions.get(&key).map(|entry| {
                (
                    Arc::clone(&entry.runtime),
                    entry.attached_thread_ids.contains(&input.thread_id),
                    entry.supports_multiple_provider_threads,
                )
            })
        };
        if let Some((runtime, attached, supports_multiple)) = existing {
            Self::check_driver(&input, runtime.driver())?;
            if !attached && !supports_multiple {
                return Err(Self::open_error(
                    &input,
                    ErrorCause::opaque(format!(
                        "Provider {} does not support attaching multiple app threads to one session.",
                        runtime.driver()
                    )),
                ));
            }
            if !attached {
                if let Some(entry) = self.sessions().get_mut(&key) {
                    entry.attached_thread_ids.insert(input.thread_id.clone());
                }
                self.attached(&runtime.provider_session(), &input.thread_id)
                    .await;
            }
            self.touch_activity(&input.provider_session_id, false);
            return Ok(runtime);
        }

        let adapter = self.inner.registry.get(&input.instance_id).await.map_err(
            |error: ProviderAdapterRegistryError| Self::open_error(&input, error.to_cause()),
        )?;
        Self::check_driver(&input, adapter.driver())?;
        let open_input = OpenSessionInput {
            thread_id: input.thread_id.clone(),
            provider_session_id: input.provider_session_id.clone(),
            model_selection: input.model_selection.clone(),
            runtime_policy: input.runtime_policy.clone(),
            prompt_suggestions: self
                .inner
                .options
                .prompt_suggestions
                .then(|| -> LiveFlag { Arc::new(|| true) }),
            resume_from_session: input.resume_from_session.clone(),
            initial_native_thread_id: input.initial_native_thread_id.clone(),
            initial_provider_item_identity_version: input.initial_provider_item_identity_version,
        };
        let runtime = self
            .inner
            .gate
            .execute(&input.instance_id, adapter.open_session(open_input))
            .await
            .map_err(|error: ProviderAdapterError| Self::open_error(&input, error.to_cause()))?;
        let provider_session = runtime.provider_session();
        let entry = Entry {
            supports_multiple_provider_threads: provider_session
                .capabilities
                .sessions
                .supports_multiple_provider_threads_per_session,
            runtime: Arc::clone(&runtime),
            attached_thread_ids: BTreeSet::from([input.thread_id.clone()]),
            open_generation: self.inner.open_generations.fetch_add(1, Ordering::SeqCst) + 1,
            idle_generation: 0,
            busy_turns: HashSet::new(),
            idle_task: None,
            pinned_since: None,
        };
        self.sessions().insert(key, entry);
        self.attached(&provider_session, &input.thread_id).await;
        self.touch_activity(&input.provider_session_id, false);
        Ok(runtime)
    }

    async fn attached(&self, session: &OrchestrationV2ProviderSession, thread_id: &ThreadId) {
        if let Err(cause) = self.inner.sink.session_attached(session, thread_id).await {
            tracing::warn!(provider_session_id = %session.id, %cause, "provider session attach was not persisted");
        }
    }

    pub fn get(
        &self,
        provider_session_id: &ProviderSessionId,
    ) -> Option<Arc<dyn ProviderSessionRuntime>> {
        self.sessions()
            .get(provider_session_id.as_str())
            .map(|entry| Arc::clone(&entry.runtime))
    }

    pub fn is_live(&self, provider_session_id: &ProviderSessionId) -> bool {
        self.sessions().contains_key(provider_session_id.as_str())
    }

    pub fn live_session_ids(&self) -> Vec<ProviderSessionId> {
        let mut ids: Vec<_> = self
            .sessions()
            .values()
            .map(|entry| entry.runtime.provider_session_id().clone())
            .collect();
        ids.sort();
        ids
    }

    /// The session's open generation, for a later [`Self::release_generation`].
    pub fn open_generation(&self, provider_session_id: &ProviderSessionId) -> Option<u64> {
        self.sessions()
            .get(provider_session_id.as_str())
            .map(|entry| entry.open_generation)
    }

    pub fn attached_thread_ids(&self, provider_session_id: &ProviderSessionId) -> Vec<ThreadId> {
        self.sessions()
            .get(provider_session_id.as_str())
            .map(|entry| entry.attached_thread_ids.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Marks only the entry this runtime belongs to: a released or replaced session must not
    /// gain a busy turn that never ends. Returns whether the turn was marked.
    pub fn mark_busy(
        &self,
        provider_session_id: &ProviderSessionId,
        turn: BusyTurn,
        runtime: &Arc<dyn ProviderSessionRuntime>,
    ) -> bool {
        let mut sessions = self.sessions();
        let Some(entry) = sessions.get_mut(provider_session_id.as_str()) else {
            return false;
        };
        if !Arc::ptr_eq(&entry.runtime, runtime) {
            return false;
        }
        entry.busy_turns.insert(turn);
        entry.pinned_since = None;
        if let Some(task) = entry.idle_task.take() {
            task.abort();
        }
        true
    }

    /// Ends a busy turn and starts the idle countdown when it was the last.
    pub fn mark_idle(&self, provider_session_id: &ProviderSessionId, turn: &BusyTurn) {
        if let Some(entry) = self.sessions().get_mut(provider_session_id.as_str()) {
            entry.busy_turns.remove(turn);
        }
        self.touch_activity(provider_session_id, false);
    }

    pub fn has_busy_turn(
        &self,
        provider_session_id: &ProviderSessionId,
        provider_thread_id: &ProviderThreadId,
    ) -> bool {
        self.sessions()
            .get(provider_session_id.as_str())
            .is_some_and(|entry| {
                entry
                    .busy_turns
                    .iter()
                    .any(|turn| &turn.provider_thread_id == provider_thread_id)
            })
    }

    /// Restarts the idle countdown of a session with no busy turn. Provider activity also
    /// restarts the pin budget, so background work that keeps reporting progress is never cut
    /// off; only work that went silent for the whole budget is released.
    pub fn touch_activity(&self, provider_session_id: &ProviderSessionId, provider_activity: bool) {
        let mut sessions = self.sessions();
        let Some(entry) = sessions.get_mut(provider_session_id.as_str()) else {
            return;
        };
        if !entry.busy_turns.is_empty() {
            return;
        }
        if let Some(task) = entry.idle_task.take() {
            task.abort();
        }
        entry.idle_generation += 1;
        if provider_activity {
            entry.pinned_since = None;
        }
        let generation = entry.idle_generation;
        let timeout = self.idle_timeout_for(entry.runtime.as_ref());
        let manager = self.clone();
        let id = provider_session_id.clone();
        entry.idle_task = Some(tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            manager.release_if_still_idle(id, generation, timeout).await;
        }));
    }

    async fn release_if_still_idle(
        &self,
        id: ProviderSessionId,
        generation: u64,
        timeout: Duration,
    ) {
        loop {
            // Capture runtime identity before yielding; replacements can reuse the session id.
            let probed = {
                let sessions = self.sessions();
                match sessions.get(id.as_str()) {
                    Some(entry)
                        if entry.busy_turns.is_empty() && entry.idle_generation == generation =>
                    {
                        (
                            Arc::clone(&entry.runtime),
                            entry
                                .attached_thread_ids
                                .iter()
                                .cloned()
                                .collect::<Vec<_>>(),
                        )
                    }
                    _ => return,
                }
            };
            let (runtime, thread_ids) = probed;
            let pending_runtime_work = runtime.has_pending_background_work().await;
            let runtime_process_bound =
                pending_runtime_work && runtime.features().background_tasks_end_with_process;
            // Closing a session stops its agent scope, which would kill a dev server the agent
            // started while its thread is still active.
            let listening_agent_server = !runtime_process_bound
                && self
                    .inner
                    .pins
                    .has_listening_agent_server(&thread_ids)
                    .await;
            if !(pending_runtime_work || listening_agent_server) {
                break;
            }
            let now = Instant::now();
            let pinned_since = {
                let mut sessions = self.sessions();
                match sessions.get_mut(id.as_str()) {
                    Some(entry)
                        if entry.busy_turns.is_empty()
                            && entry.idle_generation == generation
                            && Arc::ptr_eq(&entry.runtime, &runtime) =>
                    {
                        *entry.pinned_since.get_or_insert(now)
                    }
                    _ => return,
                }
            };
            // Closing the process would kill work that ends with it, so only cap pins it would survive.
            let process_bound = runtime_process_bound || listening_agent_server;
            if !process_bound && now.duration_since(pinned_since) >= self.inner.options.max_idle_pin
            {
                tracing::warn!(provider_session_id = %id, "idle release pin expired");
                break;
            }
            tracing::info!(provider_session_id = %id, "idle release deferred for background work");
            tokio::time::sleep(timeout).await;
        }
        // Probes yield; busy turns and the idle generation are rechecked when removing the entry.
        let guard = ReleaseGuard {
            only_if_idle_generation: Some(generation),
            from_idle_task: true,
            ..ReleaseGuard::default()
        };
        if let Err(error) = self
            .release_entry(&id, ProviderSessionReleaseReason::IdleTimeout, None, guard)
            .await
        {
            tracing::warn!(provider_session_id = %id, %error, "idle release failed");
        }
    }

    async fn release_entry(
        &self,
        id: &ProviderSessionId,
        reason: ProviderSessionReleaseReason,
        detail: Option<String>,
        mut guard: ReleaseGuard,
    ) -> Result<bool, ProviderSessionManagerError> {
        let candidate = self
            .sessions()
            .get(id.as_str())
            .map(|entry| entry.open_generation);
        let Some(candidate) = candidate else {
            return Ok(false);
        };
        let keep_requested = match guard.keep_if.take() {
            Some(keep_if) => keep_if.await,
            None => false,
        };
        let removed = {
            let mut sessions = self.sessions();
            let Some(existing) = sessions.get_mut(id.as_str()) else {
                return Ok(false);
            };
            // A replacement opened while `keep_if` ran is not the session the caller meant.
            if existing.open_generation != candidate
                || guard
                    .only_if_open_generation
                    .is_some_and(|generation| generation != existing.open_generation)
            {
                return Ok(false);
            }
            if let Some(generation) = guard.only_if_idle_generation {
                if !existing.busy_turns.is_empty() || existing.idle_generation != generation {
                    return Ok(false);
                }
            }
            let own = guard.keep_if_busy_other_than.as_ref();
            let busy_elsewhere =
                own.is_some_and(|own| existing.busy_turns.iter().any(|turn| !is_own(turn, own)));
            if keep_requested || busy_elsewhere {
                // The caller settled its own turns; one whose end never arrives must not keep
                // the session from going idle once the turn it was kept for ends.
                if let Some(own) = own {
                    existing.busy_turns.retain(|turn| !is_own(turn, own));
                }
                return Ok(false);
            }
            sessions.remove(id.as_str()).expect("entry present")
        };
        if let Some(task) = removed.idle_task {
            if !guard.from_idle_task {
                task.abort();
            }
        }
        let mut busy_turns: Vec<BusyTurn> = removed.busy_turns.into_iter().collect();
        busy_turns.sort();
        let mut provider_session = removed.runtime.provider_session();
        provider_session.status = reason.session_status();
        if reason == ProviderSessionReleaseReason::RuntimeError {
            provider_session.last_error = detail.clone();
        }
        let released = ReleasedSession {
            provider_session,
            attached_thread_ids: removed.attached_thread_ids.into_iter().collect(),
            reason,
            detail,
            busy_turns,
        };
        let persisted = self.inner.sink.session_released(&released).await;

        // Closing can wedge on a provider process that never yields its message stream.
        let runtime = removed.runtime;
        let mut closing = tokio::spawn(async move { runtime.close().await });
        let closed = tokio::time::timeout(RELEASE_CLOSE_TIMEOUT, &mut closing).await;
        let close_error = match closed {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(error))) => Some(error.to_cause()),
            Ok(Err(join)) => Some(ErrorCause::opaque(join.to_string())),
            Err(_) => {
                tracing::warn!(provider_session_id = %id, reason = reason.as_str(), "provider session close timed out");
                let id = id.clone();
                tokio::spawn(async move {
                    match closing.await {
                        Ok(Ok(())) => {
                            tracing::info!(provider_session_id = %id, "provider session close completed late")
                        }
                        _ => {
                            tracing::warn!(provider_session_id = %id, "provider session close failed")
                        }
                    }
                });
                None
            }
        };
        match persisted.err().or(close_error) {
            Some(cause) => Err(ProviderSessionManagerError::Release {
                provider_session_id: id.clone(),
                reason,
                cause: Some(cause),
            }),
            None => Ok(true),
        }
    }

    /// Releases the session whatever it is doing. A session that is not live is a no-op.
    pub async fn release(
        &self,
        provider_session_id: &ProviderSessionId,
        reason: ProviderSessionReleaseReason,
        detail: Option<String>,
    ) -> Result<(), ProviderSessionManagerError> {
        self.release_entry(provider_session_id, reason, detail, ReleaseGuard::default())
            .await
            .map(|_| ())
    }

    /// Releases only the session opened at `open_generation`, so a late release (e.g. from an
    /// event pump that saw its stream fail) cannot kill a replacement that took the session id.
    pub async fn release_generation(
        &self,
        provider_session_id: &ProviderSessionId,
        open_generation: u64,
        reason: ProviderSessionReleaseReason,
        detail: Option<String>,
    ) -> Result<bool, ProviderSessionManagerError> {
        let guard = ReleaseGuard {
            only_if_open_generation: Some(open_generation),
            ..ReleaseGuard::default()
        };
        self.release_entry(provider_session_id, reason, detail, guard)
            .await
    }

    /// Releases the session unless, at the moment of removal, a turn is busy on it other than
    /// one of the caller's own provider threads from a run up to `through_run_ordinal`.
    /// Returns whether it was released.
    pub async fn release_unless_busy(
        &self,
        input: ReleaseUnlessBusy,
    ) -> Result<bool, ProviderSessionManagerError> {
        let guard = ReleaseGuard {
            keep_if_busy_other_than: Some((
                input.own_provider_thread_ids,
                input.through_run_ordinal,
            )),
            keep_if: input.keep_if,
            ..ReleaseGuard::default()
        };
        self.release_entry(
            &input.provider_session_id,
            input.reason,
            input.detail,
            guard,
        )
        .await
    }

    pub async fn close(
        &self,
        provider_session_id: &ProviderSessionId,
    ) -> Result<(), ProviderSessionManagerError> {
        self.release(
            provider_session_id,
            ProviderSessionReleaseReason::ManualShutdown,
            None,
        )
        .await
    }

    /// Closes every session of one provider instance, e.g. before its credentials change.
    pub async fn close_instance(
        &self,
        instance_id: &ProviderInstanceId,
    ) -> Result<(), ProviderSessionManagerError> {
        let ids: Vec<ProviderSessionId> = self
            .sessions()
            .values()
            .filter(|entry| entry.runtime.instance_id() == instance_id)
            .map(|entry| entry.runtime.provider_session_id().clone())
            .collect();
        let mut first_error = None;
        for id in ids {
            if let Err(error) = self.close(&id).await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Detaches one app thread. The session keeps running for the threads still attached and
    /// is released when none is left.
    pub async fn detach(
        &self,
        provider_session_id: &ProviderSessionId,
        thread_id: &ThreadId,
        detail: Option<String>,
    ) -> Result<(), ProviderSessionManagerError> {
        let remaining = {
            let mut sessions = self.sessions();
            let Some(entry) = sessions.get_mut(provider_session_id.as_str()) else {
                return Ok(());
            };
            if !entry.attached_thread_ids.remove(thread_id) {
                return Ok(());
            }
            entry.attached_thread_ids.len()
        };
        if let Err(cause) = self
            .inner
            .sink
            .session_detached(provider_session_id, thread_id, detail.as_deref())
            .await
        {
            tracing::warn!(%provider_session_id, %cause, "provider session detach was not persisted");
        }
        if remaining == 0 {
            return self
                .release(
                    provider_session_id,
                    ProviderSessionReleaseReason::ManualShutdown,
                    detail,
                )
                .await;
        }
        Ok(())
    }

    /// Releases every session for server shutdown.
    pub async fn shutdown(&self) {
        for id in self.live_session_ids() {
            if let Err(error) = self
                .release(&id, ProviderSessionReleaseReason::ServerShutdown, None)
                .await
            {
                tracing::warn!(provider_session_id = %id, %error, "provider session shutdown failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration::StaticAdapterRegistry;
    use crate::testing::{FakeAdapter, FakeCall};
    use std::sync::atomic::Ordering;
    use t3rs_contracts::{ProviderInteractionMode, RuntimeMode};

    #[derive(Default)]
    struct RecordingSink {
        released: Mutex<Vec<ReleasedSession>>,
        attached: Mutex<Vec<ThreadId>>,
    }

    #[async_trait]
    impl SessionLifecycleSink for RecordingSink {
        async fn session_attached(
            &self,
            _session: &OrchestrationV2ProviderSession,
            thread_id: &ThreadId,
        ) -> Result<(), ErrorCause> {
            self.attached.lock().unwrap().push(thread_id.clone());
            Ok(())
        }
        async fn session_released(&self, released: &ReleasedSession) -> Result<(), ErrorCause> {
            self.released.lock().unwrap().push(released.clone());
            Ok(())
        }
    }

    struct Harness {
        adapter: Arc<FakeAdapter>,
        sink: Arc<RecordingSink>,
        manager: ProviderSessionManager,
    }

    fn harness(options: ProviderSessionManagerOptions) -> Harness {
        let adapter = FakeAdapter::new("codex", "codex");
        let sink = Arc::new(RecordingSink::default());
        let manager = ProviderSessionManager::new(
            Arc::new(StaticAdapterRegistry::single(adapter.clone())),
            sink.clone(),
            options,
        );
        Harness {
            adapter,
            sink,
            manager,
        }
    }

    fn open_input(thread: &str, session: &str) -> OpenProviderSession {
        OpenProviderSession {
            thread_id: ThreadId::new(thread),
            provider_session_id: ProviderSessionId::new(session),
            instance_id: ProviderInstanceId::new("codex"),
            model_selection: serde_json::from_value(
                serde_json::json!({ "instanceId": "codex", "model": "gpt-5" }),
            )
            .unwrap(),
            runtime_policy: RuntimePolicy {
                runtime_mode: RuntimeMode::FullAccess,
                interaction_mode: ProviderInteractionMode::Default,
                cwd: Some("/workspace".into()),
                approval_policy: None,
                sandbox_policy: None,
                max_runtime_mode: None,
                workspace: None,
            },
            expected_driver: None,
            resume_from_session: None,
            initial_native_thread_id: None,
            initial_provider_item_identity_version: None,
        }
    }

    fn session() -> ProviderSessionId {
        ProviderSessionId::new("session:1")
    }

    fn turn(ordinal: u64) -> BusyTurn {
        BusyTurn {
            provider_thread_id: ProviderThreadId::new("provider-thread:1"),
            run_ordinal: ordinal,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reuses_the_live_session_and_releases_it_when_idle() {
        let h = harness(ProviderSessionManagerOptions::default());
        let first = h
            .manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        let again = h
            .manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(h.adapter.opened().len(), 1);
        assert_eq!(
            *h.sink.attached.lock().unwrap(),
            vec![ThreadId::new("thread:1")]
        );

        tokio::time::sleep(DEFAULT_IDLE_TIMEOUT - Duration::from_secs(1)).await;
        assert!(h.manager.is_live(&session()));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!h.manager.is_live(&session()));
        assert_eq!(h.adapter.last_opened().close_count(), 1);
        let released = h.sink.released.lock().unwrap().clone();
        assert_eq!(released.len(), 1);
        assert_eq!(
            released[0].reason,
            ProviderSessionReleaseReason::IdleTimeout
        );
        assert_eq!(
            released[0].provider_session.status,
            OrchestrationV2ProviderSessionStatus::Stopped
        );
    }

    #[tokio::test(start_paused = true)]
    async fn busy_turns_hold_the_session_and_idle_restarts_after_them() {
        let h = harness(ProviderSessionManagerOptions::default());
        let runtime = h
            .manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        assert!(h.manager.mark_busy(&session(), turn(1), &runtime));
        assert!(h
            .manager
            .has_busy_turn(&session(), &turn(1).provider_thread_id));
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert!(h.manager.is_live(&session()));
        h.manager.mark_idle(&session(), &turn(1));
        tokio::time::sleep(DEFAULT_IDLE_TIMEOUT + Duration::from_secs(1)).await;
        assert!(!h.manager.is_live(&session()));
    }

    #[tokio::test(start_paused = true)]
    async fn runtimes_that_cannot_resume_stay_thirty_minutes() {
        let h = harness(ProviderSessionManagerOptions::default());
        h.adapter
            .can_resume_after_restart
            .store(false, Ordering::SeqCst);
        h.manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(29 * 60)).await;
        assert!(h.manager.is_live(&session()));
        tokio::time::sleep(Duration::from_secs(2 * 60)).await;
        assert!(!h.manager.is_live(&session()));
    }

    #[tokio::test(start_paused = true)]
    async fn background_work_pins_until_the_budget_runs_out() {
        let h = harness(ProviderSessionManagerOptions {
            max_idle_pin: Duration::from_secs(10 * 60),
            ..Default::default()
        });
        h.manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        let runtime = h.adapter.last_opened();
        runtime
            .pending_background_work
            .store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(9 * 60)).await;
        assert!(h.manager.is_live(&session()));
        // Provider activity restarts the pin budget.
        h.manager.touch_activity(&session(), true);
        tokio::time::sleep(Duration::from_secs(9 * 60)).await;
        assert!(h.manager.is_live(&session()));
        tokio::time::sleep(Duration::from_secs(6 * 60)).await;
        assert!(!h.manager.is_live(&session()));
    }

    #[tokio::test(start_paused = true)]
    async fn finished_background_work_lets_the_session_go() {
        let h = harness(ProviderSessionManagerOptions::default());
        h.manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        let runtime = h.adapter.last_opened();
        runtime
            .pending_background_work
            .store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5 * 60)).await;
        assert!(h.manager.is_live(&session()));
        runtime
            .pending_background_work
            .store(false, Ordering::SeqCst);
        tokio::time::sleep(DEFAULT_IDLE_TIMEOUT + Duration::from_secs(1)).await;
        assert!(!h.manager.is_live(&session()));
    }

    #[tokio::test(start_paused = true)]
    async fn release_reasons_map_to_session_and_request_statuses() {
        let h = harness(ProviderSessionManagerOptions::default());
        let runtime = h
            .manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        h.manager.mark_busy(&session(), turn(2), &runtime);
        h.manager
            .release(
                &session(),
                ProviderSessionReleaseReason::RuntimeError,
                Some("stream closed".into()),
            )
            .await
            .unwrap();
        let released = h.sink.released.lock().unwrap()[0].clone();
        assert_eq!(
            released.provider_session.status,
            OrchestrationV2ProviderSessionStatus::Error
        );
        assert_eq!(
            released.provider_session.last_error.as_deref(),
            Some("stream closed")
        );
        assert_eq!(released.busy_turns, vec![turn(2)]);
        use OrchestrationV2RuntimeRequestStatus::{Cancelled, Expired};
        use ProviderSessionReleaseReason::*;
        assert_eq!(IdleTimeout.runtime_request_status(), Expired);
        assert_eq!(RuntimeError.runtime_request_status(), Expired);
        assert_eq!(ManualShutdown.runtime_request_status(), Cancelled);
        assert_eq!(ServerShutdown.runtime_request_status(), Cancelled);
        // Releasing again is a no-op.
        h.manager.close(&session()).await.unwrap();
        assert_eq!(h.sink.released.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_release_cannot_kill_the_replacement() {
        let h = harness(ProviderSessionManagerOptions::default());
        h.manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        let old_generation = h.manager.open_generation(&session()).unwrap();
        h.manager.close(&session()).await.unwrap();
        let replacement = h
            .manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        let released = h
            .manager
            .release_generation(
                &session(),
                old_generation,
                ProviderSessionReleaseReason::RuntimeError,
                None,
            )
            .await
            .unwrap();
        assert!(!released);
        assert!(Arc::ptr_eq(
            &h.manager.get(&session()).unwrap(),
            &replacement
        ));
        // A turn started on the replaced runtime is not marked on the replacement.
        let stale: Arc<dyn ProviderSessionRuntime> = h.adapter.opened()[0].clone();
        assert!(!h.manager.mark_busy(&session(), turn(1), &stale));
    }

    #[tokio::test(start_paused = true)]
    async fn release_unless_busy_keeps_sessions_other_turns_use() {
        let h = harness(ProviderSessionManagerOptions::default());
        let runtime = h
            .manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        let other = BusyTurn {
            provider_thread_id: ProviderThreadId::new("provider-thread:other"),
            run_ordinal: 1,
        };
        h.manager.mark_busy(&session(), turn(1), &runtime);
        h.manager.mark_busy(&session(), other.clone(), &runtime);
        let request = |keep_if: Option<KeepIf>| ReleaseUnlessBusy {
            provider_session_id: session(),
            own_provider_thread_ids: vec![turn(1).provider_thread_id],
            through_run_ordinal: 1,
            keep_if,
            reason: ProviderSessionReleaseReason::ManualShutdown,
            detail: None,
        };
        assert!(!h.manager.release_unless_busy(request(None)).await.unwrap());
        // The caller's own turn was settled even though the session was kept.
        assert!(!h
            .manager
            .has_busy_turn(&session(), &turn(1).provider_thread_id));
        h.manager.mark_idle(&session(), &other);
        assert!(!h
            .manager
            .release_unless_busy(request(Some(Box::pin(async { true }))))
            .await
            .unwrap());
        assert!(h.manager.is_live(&session()));
        assert!(h.manager.release_unless_busy(request(None)).await.unwrap());
        assert!(!h.manager.is_live(&session()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wedged_close_does_not_block_release() {
        let h = harness(ProviderSessionManagerOptions::default());
        h.manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        h.adapter
            .last_opened()
            .hang_on_close
            .store(true, Ordering::SeqCst);
        let started = Instant::now();
        h.manager.close(&session()).await.unwrap();
        assert_eq!(started.elapsed(), RELEASE_CLOSE_TIMEOUT);
        assert!(!h.manager.is_live(&session()));
        assert_eq!(h.adapter.last_opened().calls(), vec![FakeCall::Close]);
    }

    #[tokio::test(start_paused = true)]
    async fn refuses_wrong_drivers_second_threads_and_failed_opens() {
        let h = harness(ProviderSessionManagerOptions::default());
        let mut wrong = open_input("thread:1", "session:1");
        wrong.expected_driver = Some(ProviderDriverKind::new("claudeAgent"));
        assert!(h.manager.check_compatible(&wrong).await.is_err());
        assert!(h.manager.open(wrong).await.is_err());
        assert!(h.adapter.opened().is_empty());

        *h.adapter.fail_next_open.lock().unwrap() = Some(ProviderAdapterError::ThreadInUse {
            driver: ProviderDriverKind::new("codex"),
            provider_thread_id: ProviderThreadId::new("provider-thread:1"),
            detail: "Another Codex process is using this conversation.".into(),
            cause: ErrorCause::opaque("locked"),
        });
        let error = h
            .manager
            .open(open_input("thread:1", "session:1"))
            .await
            .err()
            .unwrap();
        assert!(error.is_thread_in_use());
        assert_eq!(
            error.to_string(),
            "Failed to open provider instance codex session session:1."
        );
        assert!(!h.manager.is_live(&session()));

        h.manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        let second = h.manager.open(open_input("thread:2", "session:1")).await;
        assert!(second.is_err());
        assert_eq!(
            h.manager.attached_thread_ids(&session()),
            vec![ThreadId::new("thread:1")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shared_sessions_survive_until_the_last_thread_detaches() {
        let h = harness(ProviderSessionManagerOptions::default());
        h.adapter
            .capabilities
            .lock()
            .unwrap()
            .sessions
            .supports_multiple_provider_threads_per_session = true;
        h.manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        h.manager
            .open(open_input("thread:2", "session:1"))
            .await
            .unwrap();
        assert_eq!(h.adapter.opened().len(), 1);
        h.manager
            .detach(&session(), &ThreadId::new("thread:1"), None)
            .await
            .unwrap();
        assert!(h.manager.is_live(&session()));
        h.manager
            .detach(&session(), &ThreadId::new("thread:2"), None)
            .await
            .unwrap();
        assert!(!h.manager.is_live(&session()));

        h.manager
            .open(open_input("thread:1", "session:1"))
            .await
            .unwrap();
        h.manager
            .open(open_input("thread:3", "session:2"))
            .await
            .unwrap();
        h.manager.shutdown().await;
        assert!(h.manager.live_session_ids().is_empty());
        let reasons: Vec<_> = h
            .sink
            .released
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.reason)
            .collect();
        assert_eq!(
            &reasons[1..],
            [ProviderSessionReleaseReason::ServerShutdown; 2]
        );
    }
}
