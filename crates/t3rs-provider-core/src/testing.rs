//! Deterministic fakes for the provider boundary. Used by this crate's tests and by
//! provider crates and services that need a provider without a real CLI.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::json;
use t3rs_contracts::{
    OrchestrationV2ProviderCapabilities, OrchestrationV2ProviderSession,
    OrchestrationV2ProviderThread, ProviderDriverKind, ProviderInstanceId, ProviderSessionId,
    ProviderThreadId, ThreadId,
};
use tokio::sync::mpsc;

use crate::adapter::*;

/// Capabilities with every optional ability off.
pub fn minimal_capabilities() -> OrchestrationV2ProviderCapabilities {
    serde_json::from_value(json!({
        "sessions": {
            "supportsMultipleProviderThreadsPerSession": false,
            "supportsModelSwitchInSession": false,
            "supportsProviderSwitchingViaHandoff": false,
            "supportsRuntimeModeSwitchInSession": false,
            "pendingRequestsSurviveRestart": false,
        },
        "threads": {
            "canCreateEmptyThread": true,
            "canReadThreadSnapshot": false,
            "canRollbackThread": false,
            "canForkThread": false,
            "canForkFromTurn": false,
            "canForkFromSubagentThread": false,
            "exposesNativeThreadId": true,
        },
        "turns": {
            "exposesNativeTurnId": true,
            "emitsTurnStarted": true,
            "emitsTurnCompleted": true,
            "supportsInterrupt": true,
            "supportsActiveSteering": false,
            "supportsSteeringByInterruptRestart": false,
            "supportsQueuedMessages": false,
            "terminalStatusQuality": "strong",
        },
        "streaming": {
            "streamsAssistantText": true,
            "streamsReasoning": false,
            "streamsToolOutput": false,
            "streamsPlanText": false,
            "emitsMessageCompleted": true,
        },
        "tools": {
            "exposesToolItemIds": false,
            "emitsToolStarted": false,
            "emitsToolCompleted": false,
            "emitsToolOutput": false,
            "supportsMcpTools": false,
            "supportsDynamicToolCallbacks": false,
        },
        "approvals": {
            "supportsCommandApproval": false,
            "supportsFileReadApproval": false,
            "supportsFileChangeApproval": false,
            "supportsApplyPatchApproval": false,
            "approvalsHaveNativeRequestIds": false,
            "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": false,
        },
        "planning": {
            "emitsPlanUpdated": false,
            "emitsTodoList": false,
            "emitsProposedPlan": false,
            "supportsStructuredQuestions": false,
            "planDeltasHaveItemIds": false,
        },
        "subagents": {
            "supportsSubagents": false,
            "exposesSubagentThreadIds": false,
            "emitsSubagentLifecycle": false,
            "canWaitForSubagents": false,
            "canCloseSubagents": false,
            "canForkSubagentThread": false,
        },
        "context": {
            "acceptsSystemContext": false,
            "acceptsDeveloperContext": false,
            "acceptsSyntheticUserContext": true,
            "canGenerateSummaries": false,
            "canConsumeHandoffSummaries": true,
            "supportsDeltaHandoff": false,
            "supportsFullThreadHandoff": true,
        },
        "checkpointing": {
            "appCanCheckpointFilesystem": true,
            "supportsNestedCheckpointScopes": false,
            "providerCanRollbackConversation": false,
            "providerRollbackReturnsSnapshot": false,
            "providerCanReadConversationSnapshot": false,
        },
        "identity": {
            "nativeThreadIds": "strong",
            "nativeTurnIds": "strong",
            "nativeItemIds": "weak",
            "nativeRequestIds": "none",
        },
    }))
    .expect("minimal capabilities decode")
}

pub fn provider_session(
    id: &ProviderSessionId,
    driver: &ProviderDriverKind,
    instance_id: &ProviderInstanceId,
    capabilities: &OrchestrationV2ProviderCapabilities,
) -> OrchestrationV2ProviderSession {
    serde_json::from_value(json!({
        "id": id,
        "driver": driver,
        "providerInstanceId": instance_id,
        "status": "ready",
        "cwd": "/workspace",
        "model": null,
        "capabilities": capabilities,
        "createdAt": "2026-01-01T00:00:00.000Z",
        "updatedAt": "2026-01-01T00:00:00.000Z",
        "lastError": null,
    }))
    .expect("provider session decodes")
}

pub fn provider_thread(
    id: &str,
    driver: &ProviderDriverKind,
    instance_id: &ProviderInstanceId,
    session_id: Option<&ProviderSessionId>,
    app_thread_id: Option<&ThreadId>,
) -> OrchestrationV2ProviderThread {
    serde_json::from_value(json!({
        "id": id,
        "driver": driver,
        "providerInstanceId": instance_id,
        "providerSessionId": session_id,
        "appThreadId": app_thread_id,
        "ownerNodeId": null,
        "nativeThreadRef": null,
        "nativeConversationHeadRef": null,
        "status": "idle",
        "firstRunOrdinal": null,
        "lastRunOrdinal": null,
        "handoffIds": [],
        "forkedFrom": null,
        "createdAt": "2026-01-01T00:00:00.000Z",
        "updatedAt": "2026-01-01T00:00:00.000Z",
    }))
    .expect("provider thread decodes")
}

/// What a [`FakeRuntime`] was asked to do, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum FakeCall {
    EnsureThread(ThreadId),
    ResumeThread(ProviderThreadId),
    StartTurn(ProviderThreadId),
    SteerTurn(ProviderThreadId),
    InterruptTurn(ProviderThreadId),
    RespondToRuntimeRequest,
    Close,
}

/// A scriptable session runtime. Events are pushed with [`FakeRuntime::emit`].
pub struct FakeRuntime {
    pub session: OrchestrationV2ProviderSession,
    pub features: RuntimeFeatures,
    pub can_resume_after_restart: bool,
    pub pending_background_work: AtomicBool,
    /// When set, `close` never completes, like a provider that will not yield its stream.
    pub hang_on_close: AtomicBool,
    /// The next `start_turn` fails with this error.
    pub fail_next_start: Mutex<Option<ProviderAdapterError>>,
    calls: Mutex<Vec<FakeCall>>,
    close_count: AtomicUsize,
    events: mpsc::UnboundedSender<AdapterResult<ProviderAdapterEvent>>,
    stream: Mutex<Option<mpsc::UnboundedReceiver<AdapterResult<ProviderAdapterEvent>>>>,
}

impl FakeRuntime {
    pub fn new(session: OrchestrationV2ProviderSession) -> Self {
        let (events, stream) = mpsc::unbounded_channel();
        Self {
            session,
            features: RuntimeFeatures {
                pending_background_work: true,
                ..RuntimeFeatures::default()
            },
            can_resume_after_restart: true,
            pending_background_work: AtomicBool::new(false),
            hang_on_close: AtomicBool::new(false),
            fail_next_start: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
            close_count: AtomicUsize::new(0),
            events,
            stream: Mutex::new(Some(stream)),
        }
    }

    pub fn emit(&self, event: ProviderAdapterEvent) {
        let _ = self.events.send(Ok(event));
    }

    pub fn fail_stream(&self, error: ProviderAdapterError) {
        let _ = self.events.send(Err(error));
    }

    pub fn calls(&self) -> Vec<FakeCall> {
        self.calls.lock().expect("calls lock").clone()
    }

    pub fn close_count(&self) -> usize {
        self.close_count.load(Ordering::SeqCst)
    }

    fn record(&self, call: FakeCall) {
        self.calls.lock().expect("calls lock").push(call);
    }

    fn thread(&self, id: &str, app_thread_id: Option<&ThreadId>) -> OrchestrationV2ProviderThread {
        provider_thread(
            id,
            &self.session.driver,
            &self.session.provider_instance_id,
            Some(&self.session.id),
            app_thread_id,
        )
    }
}

#[async_trait]
impl ProviderSessionRuntime for FakeRuntime {
    fn instance_id(&self) -> &ProviderInstanceId {
        &self.session.provider_instance_id
    }
    fn driver(&self) -> &ProviderDriverKind {
        &self.session.driver
    }
    fn provider_session_id(&self) -> &ProviderSessionId {
        &self.session.id
    }
    fn provider_session(&self) -> OrchestrationV2ProviderSession {
        self.session.clone()
    }
    fn features(&self) -> RuntimeFeatures {
        self.features
    }
    fn can_resume_after_restart(&self) -> bool {
        self.can_resume_after_restart
    }
    fn take_events(&self) -> Option<EventStream> {
        let stream = self.stream.lock().expect("stream lock").take()?;
        Some(
            futures::stream::unfold(stream, |mut stream| async move {
                stream.recv().await.map(|event| (event, stream))
            })
            .boxed(),
        )
    }
    async fn has_pending_background_work(&self) -> bool {
        self.pending_background_work.load(Ordering::SeqCst)
    }
    async fn ensure_thread(
        &self,
        input: EnsureThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread> {
        self.record(FakeCall::EnsureThread(input.thread_id.clone()));
        Ok(input.existing_provider_thread.unwrap_or_else(|| {
            self.thread(
                &format!("provider-thread:{}", input.thread_id),
                Some(&input.thread_id),
            )
        }))
    }
    async fn resume_thread(
        &self,
        input: ResumeThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread> {
        self.record(FakeCall::ResumeThread(input.provider_thread.id.clone()));
        Ok(input.provider_thread)
    }
    async fn start_turn(&self, input: TurnInput) -> AdapterResult<()> {
        self.record(FakeCall::StartTurn(input.provider_thread.id.clone()));
        match self.fail_next_start.lock().expect("fail lock").take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    async fn steer_turn(&self, input: SteerInput) -> AdapterResult<()> {
        self.record(FakeCall::SteerTurn(input.provider_thread.id.clone()));
        Ok(())
    }
    async fn interrupt_turn(&self, input: InterruptInput) -> AdapterResult<()> {
        self.record(FakeCall::InterruptTurn(input.provider_thread.id.clone()));
        Ok(())
    }
    async fn respond_to_runtime_request(
        &self,
        _input: RuntimeRequestResponseInput,
    ) -> AdapterResult<()> {
        self.record(FakeCall::RespondToRuntimeRequest);
        Ok(())
    }
    async fn read_thread_snapshot(
        &self,
        provider_thread: &OrchestrationV2ProviderThread,
    ) -> AdapterResult<ThreadSnapshot> {
        Ok(ThreadSnapshot {
            provider_thread: provider_thread.clone(),
            messages: Vec::new(),
            reasoning_message_ids: Vec::new(),
            runtime_requests: Vec::new(),
            provider_payload: None,
        })
    }
    async fn rollback_thread(&self, input: RollbackThreadInput) -> AdapterResult<ThreadSnapshot> {
        self.read_thread_snapshot(&input.provider_thread).await
    }
    async fn fork_thread(
        &self,
        input: ForkThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread> {
        Ok(input.source_provider_thread)
    }
    async fn close(&self) -> AdapterResult<()> {
        self.record(FakeCall::Close);
        self.close_count.fetch_add(1, Ordering::SeqCst);
        if self.hang_on_close.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

/// An adapter whose sessions are [`FakeRuntime`]s. Keeps every runtime it opened.
pub struct FakeAdapter {
    pub instance_id: ProviderInstanceId,
    pub driver: ProviderDriverKind,
    pub capabilities: Mutex<OrchestrationV2ProviderCapabilities>,
    pub can_resume_after_restart: AtomicBool,
    pub checks_version_at_handshake: bool,
    /// The next `open_session` fails with this error.
    pub fail_next_open: Mutex<Option<ProviderAdapterError>>,
    opened: Mutex<Vec<Arc<FakeRuntime>>>,
}

impl FakeAdapter {
    pub fn new(instance_id: &str, driver: &str) -> Arc<Self> {
        Arc::new(Self {
            instance_id: ProviderInstanceId::new(instance_id),
            driver: ProviderDriverKind::new(driver),
            capabilities: Mutex::new(minimal_capabilities()),
            can_resume_after_restart: AtomicBool::new(true),
            checks_version_at_handshake: false,
            fail_next_open: Mutex::new(None),
            opened: Mutex::new(Vec::new()),
        })
    }

    pub fn opened(&self) -> Vec<Arc<FakeRuntime>> {
        self.opened.lock().expect("opened lock").clone()
    }

    pub fn last_opened(&self) -> Arc<FakeRuntime> {
        self.opened().last().cloned().expect("a session was opened")
    }
}

#[async_trait]
impl ProviderAdapter for FakeAdapter {
    fn instance_id(&self) -> &ProviderInstanceId {
        &self.instance_id
    }
    fn driver(&self) -> &ProviderDriverKind {
        &self.driver
    }
    fn checks_version_at_handshake(&self) -> bool {
        self.checks_version_at_handshake
    }
    async fn capabilities(&self) -> AdapterResult<OrchestrationV2ProviderCapabilities> {
        Ok(self.capabilities.lock().expect("capabilities lock").clone())
    }
    async fn plan_selection_transition(
        &self,
        _input: SelectionTransitionInput,
    ) -> AdapterResult<SelectionTransitionPlan> {
        Ok(turn_scoped_selection_transition())
    }
    async fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> AdapterResult<Arc<dyn ProviderSessionRuntime>> {
        if let Some(error) = self.fail_next_open.lock().expect("fail lock").take() {
            return Err(error);
        }
        let capabilities = self.capabilities.lock().expect("capabilities lock").clone();
        let mut runtime = FakeRuntime::new(provider_session(
            &input.provider_session_id,
            &self.driver,
            &self.instance_id,
            &capabilities,
        ));
        runtime.can_resume_after_restart = self.can_resume_after_restart.load(Ordering::SeqCst);
        let runtime = Arc::new(runtime);
        self.opened
            .lock()
            .expect("opened lock")
            .push(Arc::clone(&runtime));
        Ok(runtime)
    }
}
