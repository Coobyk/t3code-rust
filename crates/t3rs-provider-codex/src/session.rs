//! A live Codex app-server session: threads, turns, approvals and the typed
//! event stream derived from server notifications.
//!
//! Events here are Codex-native. Projecting them onto orchestration rows
//! (provider turns, turn items, runtime requests) needs the shared adapter
//! contract from `t3rs-provider-core` and happens above this layer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use t3rs_contracts::{
    ProviderApprovalDecision, ProviderApprovalOption, ProviderRequestKind,
    ProviderUsageLimitsUpdate, RuntimeMode, ServerProviderUsageLimits, TurnTokenUsage,
};
use tokio::sync::{mpsc, oneshot};

use crate::app_server::client::ClientOptions;
use crate::app_server::{AppServerError, CodexAppServerClient, RequestError, SpawnOptions};
use crate::approvals::{
    approval_response, command_approval_prompt, legacy_review_response,
    permissions_approval_prompt, permissions_response, request_kind_from_permissions,
    user_input_response,
};
use crate::failure::{
    codex_error_info_code, codex_failure_from_error, codex_terminal_error_needs_evidence,
    parse_codex_retry_progress, CodexFailure,
};
use crate::launch_args::codex_app_server_args;
use crate::mcp_elicitation::{describe_mcp_elicitation, to_mcp_elicitation_response};
use crate::policy::codex_runtime_mode_defaults;
use crate::schema::*;
use crate::thread_revert;
use crate::token_usage::TurnTokenUsageState;
use crate::usage_limits::{
    codex_rate_limits_to_limits, codex_rate_limits_to_update, codex_usage_limit_reset_at,
    merge_codex_rate_limits,
};
use crate::util::parse_semver;

pub const CODEX_CLIENT_NAME: &str = "T3 Code";
pub const CODEX_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an interrupt waits for Codex to acknowledge it.
pub const CODEX_INTERRUPT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaKind {
    AgentMessage,
    CommandOutput,
    ReasoningSummary,
    ReasoningText,
    Plan,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<ToolRequestUserInputOption>,
    pub allows_other: bool,
    pub is_secret: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CodexEvent {
    TurnStarted {
        thread_id: String,
        turn_id: String,
    },
    ItemStarted {
        thread_id: String,
        turn_id: String,
        item: ThreadItem,
    },
    ItemCompleted {
        thread_id: String,
        turn_id: String,
        item: ThreadItem,
    },
    /// Streaming text; the completed item carries the final value.
    Delta {
        kind: DeltaKind,
        thread_id: String,
        turn_id: String,
        item_id: String,
        delta: String,
    },
    PlanUpdated {
        thread_id: String,
        turn_id: String,
        explanation: Option<String>,
        steps: Vec<TurnPlanStep>,
    },
    ModelRerouted {
        thread_id: String,
        turn_id: String,
        from_model: String,
        to_model: String,
    },
    /// Codex is retrying the model request itself.
    Retrying {
        thread_id: String,
        turn_id: String,
        attempt: u32,
        max_attempts: Option<u32>,
        message: String,
        code: Option<String>,
    },
    UsageLimitsUpdated(ProviderUsageLimitsUpdate),
    ApprovalRequested {
        request_id: String,
        kind: ProviderRequestKind,
        thread_id: String,
        turn_id: Option<String>,
        item_id: Option<String>,
        prompt: Option<String>,
        reason: Option<String>,
        options: Vec<ProviderApprovalOption>,
    },
    UserInputRequested {
        request_id: String,
        thread_id: String,
        turn_id: String,
        item_id: String,
        questions: Vec<UserInputQuestion>,
    },
    /// The request is closed: answered, or dropped by Codex or the turn's end.
    RequestClosed {
        request_id: String,
        answered: bool,
    },
    TurnCompleted {
        thread_id: String,
        turn_id: String,
        outcome: TurnOutcome,
        failure: Option<CodexFailure>,
        /// When the exhausted allowance resets, for a usage-limit failure.
        reset_at: Option<String>,
        /// Codex acknowledged the turn but never recorded the user message.
        prompt_dropped: bool,
        token_usage: TurnTokenUsage,
    },
    ThreadClosed {
        thread_id: String,
    },
    /// The app-server is gone; no further events follow.
    SessionExited {
        error: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    AppServer(#[from] AppServerError),
    #[error("Codex app-server did not answer initialize within {0:?}.")]
    InitializeTimeout(Duration),
    #[error("Codex did not acknowledge the interrupt within {0:?}.")]
    InterruptTimeout(Duration),
    #[error("No pending Codex request {0}.")]
    UnknownRequest(String),
    #[error("Codex request {0} does not take that kind of answer.")]
    WrongAnswerKind(String),
    #[error("Invalid Codex response for {method}: {detail}")]
    InvalidResponse {
        method: &'static str,
        detail: String,
    },
}

enum Answer {
    Approval(ProviderApprovalDecision),
    UserInput(BTreeMap<String, Value>),
}

struct Pending {
    turn_id: Option<String>,
    is_user_input: bool,
    responder: oneshot::Sender<Answer>,
}

#[derive(Default)]
struct ThreadState {
    model: Option<String>,
    runtime_mode: Option<RuntimeMode>,
    token_usage: TurnTokenUsageState,
    /// Request kinds the user allowed for the rest of the session.
    allowances: HashSet<ProviderRequestKind>,
}

#[derive(Default)]
struct State {
    threads: HashMap<String, ThreadState>,
    /// Turn id to thread id, for turns that have not completed.
    active_turns: HashMap<String, String>,
    /// Turns whose prompt Codex has not yet echoed back as a user message.
    prompt_pending: HashSet<String>,
    interrupting: HashSet<String>,
    latest_failure: HashMap<String, CodexFailure>,
    retry_attempts: HashMap<String, u32>,
    rate_limits: Option<RateLimitSnapshot>,
    pending: HashMap<String, Pending>,
    next_request: u64,
}

struct Shared {
    state: Mutex<State>,
    events: mpsc::UnboundedSender<CodexEvent>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn emit(&self, event: CodexEvent) {
        // A dropped receiver means nobody is listening any more.
        let _ = self.events.send(event);
    }

    fn knows_thread(&self, thread_id: &str) -> bool {
        self.state().threads.contains_key(thread_id)
    }

    /// Registers a pending request and announces it with `event`.
    fn open_request(
        self: &Arc<Self>,
        native_id: &str,
        turn_id: Option<String>,
        is_user_input: bool,
        event: impl FnOnce(String) -> CodexEvent,
    ) -> (PendingGuard, oneshot::Receiver<Answer>) {
        let (responder, receiver) = oneshot::channel();
        let request_id = {
            let mut state = self.state();
            state.next_request += 1;
            let request_id = format!("{native_id}#{}", state.next_request);
            state.pending.insert(
                request_id.clone(),
                Pending {
                    turn_id,
                    is_user_input,
                    responder,
                },
            );
            request_id
        };
        self.emit(event(request_id.clone()));
        let guard = PendingGuard {
            shared: Arc::clone(self),
            request_id,
            answered: false,
        };
        (guard, receiver)
    }

    /// Drops the turn's open requests; their handlers answer Codex with a cancel.
    fn cancel_turn_requests(&self, turn_id: &str) {
        self.state()
            .pending
            .retain(|_, pending| pending.turn_id.as_deref() != Some(turn_id));
    }
}

/// Closes the request when its handler finishes or Codex abandons it
/// (`serverRequest/resolved` drops the handler future).
struct PendingGuard {
    shared: Arc<Shared>,
    request_id: String,
    answered: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.shared.state().pending.remove(&self.request_id);
        self.shared.emit(CodexEvent::RequestClosed {
            request_id: std::mem::take(&mut self.request_id),
            answered: self.answered,
        });
    }
}

fn unknown_thread(method: &str, thread_id: &str) -> AppServerError {
    AppServerError::Request(RequestError::internal_error(format!(
        "No Codex thread context for {method} on thread {thread_id}."
    )))
}

fn approval_options(decisions: &[(ProviderApprovalDecision, &str)]) -> Vec<ProviderApprovalOption> {
    decisions
        .iter()
        .map(|(decision, label)| ProviderApprovalOption {
            decision: decision.clone(),
            label: (*label).to_owned(),
            warning: None,
        })
        .collect()
}

fn standard_options() -> Vec<ProviderApprovalOption> {
    approval_options(&[
        (ProviderApprovalDecision::Accept, "Approve"),
        (
            ProviderApprovalDecision::AcceptForSession,
            "Always allow this session",
        ),
        (ProviderApprovalDecision::Decline, "Decline"),
        (ProviderApprovalDecision::Cancel, "Cancel"),
    ])
}

async fn await_decision(
    mut guard: PendingGuard,
    receiver: oneshot::Receiver<Answer>,
) -> ProviderApprovalDecision {
    match receiver.await {
        Ok(Answer::Approval(decision)) => {
            guard.answered = true;
            decision
        }
        // The turn ended or the session closed before the user answered.
        _ => ProviderApprovalDecision::Cancel,
    }
}

fn is_session_grant(decision: &ProviderApprovalDecision) -> bool {
    matches!(
        decision,
        ProviderApprovalDecision::AcceptForSession | ProviderApprovalDecision::AcceptAlways
    )
}

/// Settings for opening a thread or starting a turn.
#[derive(Debug, Clone)]
pub struct ThreadOptions {
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub runtime_mode: RuntimeMode,
    pub service_tier: Option<String>,
    /// Extra `config` overrides, such as MCP servers.
    pub config: Option<JsonMap>,
}

#[derive(Debug, Clone)]
pub struct TurnOptions {
    pub thread_id: String,
    pub input: Vec<UserInput>,
    pub cwd: Option<String>,
    pub model: String,
    pub runtime_mode: RuntimeMode,
    /// `default` or `plan`.
    pub interaction_mode: String,
    pub effort: Option<String>,
    pub reasoning_summary: Option<String>,
    pub service_tier: Option<String>,
    pub cyber_access_program: Option<String>,
    pub additional_context: Option<BTreeMap<String, AdditionalContextEntry>>,
}

#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub binary_path: String,
    pub launch_args: Option<String>,
    /// Installed CLI version, when known; gates `--strict-config` handling.
    pub cli_version: Option<String>,
    pub cwd: Option<std::path::PathBuf>,
    pub env: Option<HashMap<String, String>>,
    pub client_version: String,
}

pub struct CodexSession {
    client: CodexAppServerClient,
    shared: Arc<Shared>,
    /// Codex's own version, from the initialize user agent.
    pub codex_version: Option<String>,
}

fn decode<T: serde::de::DeserializeOwned>(
    method: &'static str,
    value: Value,
) -> Result<T, SessionError> {
    serde_json::from_value(value).map_err(|cause| SessionError::InvalidResponse {
        method,
        detail: cause.to_string(),
    })
}

impl CodexSession {
    /// Spawns `codex app-server` and completes the initialize handshake.
    pub async fn spawn(
        options: SessionOptions,
    ) -> Result<(Self, mpsc::UnboundedReceiver<CodexEvent>), SessionError> {
        let spawn = SpawnOptions {
            command: options.binary_path,
            args: codex_app_server_args(
                options.launch_args.as_deref(),
                options.cli_version.as_deref(),
            ),
            cwd: options.cwd,
            env: options.env,
            extend_env: None,
        };
        let client = CodexAppServerClient::spawn(&spawn, ClientOptions::default())?;
        Self::start(client, &options.client_version).await
    }

    /// Runs the handshake over an already connected client.
    pub async fn start(
        client: CodexAppServerClient,
        client_version: &str,
    ) -> Result<(Self, mpsc::UnboundedReceiver<CodexEvent>), SessionError> {
        let (events, receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            events,
        });
        register_notifications(&client, &shared);
        register_requests(&client, &shared);

        let params = InitializeParams {
            client_info: ClientInfo {
                name: CODEX_CLIENT_NAME.to_owned(),
                title: Some(CODEX_CLIENT_NAME.to_owned()),
                version: client_version.to_owned(),
            },
            capabilities: Some(json!({
                "experimentalApi": true,
                "optOutNotificationMethods": ["turn/diff/updated"],
            })),
        };
        // A hung app-server never answers; fail so the caller spawns a fresh one.
        let response: InitializeResponse = tokio::time::timeout(
            CODEX_INITIALIZE_TIMEOUT,
            client.request("initialize", &params),
        )
        .await
        .map_err(|_| SessionError::InitializeTimeout(CODEX_INITIALIZE_TIMEOUT))??;
        let codex_version = response
            .user_agent
            .as_deref()
            .and_then(|agent| agent.split_once('/'))
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .filter(|version| parse_semver(version).is_some())
            .map(str::to_owned);
        client.notify::<Value>("initialized", None)?;

        // Tell listeners when the process goes away, and release their requests.
        let watcher = Arc::clone(&shared);
        let termination = client.protocol().termination();
        tokio::spawn(async move {
            let error = termination.await;
            watcher.state().pending.clear();
            watcher.emit(CodexEvent::SessionExited {
                error: error.to_string(),
            });
        });

        Ok((
            Self {
                client,
                shared,
                codex_version,
            },
            receiver,
        ))
    }

    pub fn pid(&self) -> Option<u32> {
        self.client.pid()
    }

    fn open_params(options: &ThreadOptions) -> ThreadOpenParams {
        let defaults = codex_runtime_mode_defaults(&options.runtime_mode);
        ThreadOpenParams {
            cwd: options.cwd.clone(),
            model: options.model.clone(),
            config: options.config.clone(),
            approval_policy: Some(defaults.approval_policy),
            approvals_reviewer: Some(defaults.approvals_reviewer.to_owned()),
            sandbox: Some(defaults.sandbox_mode.to_owned()),
            service_tier: options.service_tier.clone(),
            ..ThreadOpenParams::default()
        }
    }

    fn register_thread(&self, response: &ThreadOpenResponse, runtime_mode: &RuntimeMode) {
        let mut state = self.shared.state();
        let thread = state.threads.entry(response.thread.id.clone()).or_default();
        thread.model = response.model.clone().or(thread.model.take());
        thread.runtime_mode = Some(runtime_mode.clone());
    }

    pub async fn start_thread(
        &self,
        options: &ThreadOptions,
    ) -> Result<ThreadOpenResponse, SessionError> {
        let response: ThreadOpenResponse = self
            .client
            .request("thread/start", &Self::open_params(options))
            .await?;
        self.register_thread(&response, &options.runtime_mode);
        Ok(response)
    }

    /// Resumes a stored thread, unarchiving it first when Codex says it must.
    pub async fn resume_thread(
        &self,
        thread_id: &str,
        options: &ThreadOptions,
    ) -> Result<ThreadOpenResponse, SessionError> {
        let params = ThreadOpenParams {
            thread_id: Some(thread_id.to_owned()),
            exclude_turns: Some(true),
            ..Self::open_params(options)
        };
        let response: ThreadOpenResponse = match self.client.request("thread/resume", &params).await
        {
            Err(AppServerError::Request(error)) if is_archived_error(&error.error_message) => {
                self.client
                    .request_value("thread/unarchive", Some(json!({ "threadId": thread_id })))
                    .await?;
                self.client.request("thread/resume", &params).await?
            }
            other => other?,
        };
        self.register_thread(&response, &options.runtime_mode);
        Ok(response)
    }

    /// Forks a thread, keeping history through `last_turn_id` when given.
    pub async fn fork_thread(
        &self,
        thread_id: &str,
        last_turn_id: Option<&str>,
        options: &ThreadOptions,
    ) -> Result<ThreadOpenResponse, SessionError> {
        let params = ThreadOpenParams {
            thread_id: Some(thread_id.to_owned()),
            last_turn_id: last_turn_id.map(str::to_owned),
            ..Self::open_params(options)
        };
        let response: ThreadOpenResponse = self.client.request("thread/fork", &params).await?;
        self.register_thread(&response, &options.runtime_mode);
        Ok(response)
    }

    pub async fn read_thread(
        &self,
        thread_id: &str,
        include_turns: bool,
    ) -> Result<Thread, SessionError> {
        let response: ThreadReadResponse = self
            .client
            .request(
                "thread/read",
                &json!({ "threadId": thread_id, "includeTurns": include_turns }),
            )
            .await?;
        Ok(response.thread)
    }

    pub async fn archive_thread(&self, thread_id: &str) -> Result<(), SessionError> {
        self.client
            .request_value("thread/archive", Some(json!({ "threadId": thread_id })))
            .await?;
        self.shared.state().threads.remove(thread_id);
        Ok(())
    }

    /// Releases the thread from this app-server without archiving it.
    pub async fn unsubscribe_thread(&self, thread_id: &str) -> Result<(), SessionError> {
        self.client
            .request_value("thread/unsubscribe", Some(json!({ "threadId": thread_id })))
            .await?;
        self.shared.state().threads.remove(thread_id);
        Ok(())
    }

    pub async fn compact_thread(&self, thread_id: &str) -> Result<(), SessionError> {
        self.client
            .request_value(
                "thread/compact/start",
                Some(json!({ "threadId": thread_id })),
            )
            .await?;
        Ok(())
    }

    /// Reverts every turn newer than `kept_turn_id`; safe to retry.
    pub async fn revert_thread_after_turn(
        &self,
        thread_id: &str,
        kept_turn_id: &str,
        expected_reverted_turns: usize,
    ) -> Result<(), SessionError> {
        thread_revert::revert_codex_thread_after_turn(
            &self.client,
            thread_id,
            kept_turn_id,
            expected_reverted_turns,
        )
        .await?;
        Ok(())
    }

    /// Reverts the newest `num_turns` turns.
    pub async fn revert_thread(
        &self,
        thread_id: &str,
        num_turns: usize,
    ) -> Result<(), SessionError> {
        thread_revert::revert_codex_thread(&self.client, thread_id, num_turns).await?;
        Ok(())
    }

    pub async fn start_turn(&self, options: TurnOptions) -> Result<Turn, SessionError> {
        let defaults = codex_runtime_mode_defaults(&options.runtime_mode);
        let params = TurnStartParams {
            thread_id: options.thread_id.clone(),
            input: options.input,
            additional_context: options.additional_context,
            cwd: options.cwd,
            model: options.model.clone(),
            // Catalogues can default summaries to "none"; some providers reject `detailed`.
            summary: options
                .reasoning_summary
                .unwrap_or_else(|| "auto".to_owned()),
            approvals_reviewer: defaults.approvals_reviewer.to_owned(),
            approval_policy: Some(defaults.approval_policy),
            sandbox_policy: Some(defaults.sandbox_policy),
            effort: options.effort.clone(),
            service_tier: options.service_tier,
            cyber_access_program: options.cyber_access_program,
            // Codex supplies its own mode instructions; send both modes to clear Plan on exit.
            collaboration_mode: CollaborationMode {
                mode: options.interaction_mode,
                settings: CollaborationModeSettings {
                    model: options.model.clone(),
                    reasoning_effort: options.effort,
                },
            },
        };
        {
            let mut state = self.shared.state();
            let thread = state.threads.entry(options.thread_id.clone()).or_default();
            thread.runtime_mode = Some(options.runtime_mode);
            thread.model = Some(options.model);
        }
        let response: TurnStartResponse = self.client.request("turn/start", &params).await?;
        let turn_id = response.turn.id.clone();
        let mut state = self.shared.state();
        // turn/completed can outrun this response; do not resurrect a finished turn.
        if response.turn.status == TurnStatus::InProgress {
            state
                .active_turns
                .insert(turn_id.clone(), options.thread_id.clone());
            state.prompt_pending.insert(turn_id.clone());
            if let Some(thread) = state.threads.get_mut(&options.thread_id) {
                thread.token_usage.active_turn_id = Some(turn_id);
            }
        }
        Ok(response.turn)
    }

    /// Adds input to the running turn. Fails if `expected_turn_id` is no longer active.
    pub async fn steer_turn(
        &self,
        thread_id: &str,
        expected_turn_id: &str,
        input: Vec<UserInput>,
    ) -> Result<String, SessionError> {
        let response: TurnSteerResponse = self
            .client
            .request(
                "turn/steer",
                &TurnSteerParams {
                    thread_id: thread_id.to_owned(),
                    expected_turn_id: expected_turn_id.to_owned(),
                    input,
                },
            )
            .await?;
        Ok(response.turn_id)
    }

    /// Asks Codex to stop the turn. The turn ends with a `TurnCompleted` event
    /// whose outcome is `Interrupted` even if Codex reports it as completed.
    pub async fn interrupt_turn(&self, thread_id: &str, turn_id: &str) -> Result<(), SessionError> {
        self.shared.state().interrupting.insert(turn_id.to_owned());
        let request = self.client.request_value(
            "turn/interrupt",
            Some(json!({ "threadId": thread_id, "turnId": turn_id })),
        );
        match tokio::time::timeout(CODEX_INTERRUPT_TIMEOUT, request).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => {
                self.shared.state().interrupting.remove(turn_id);
                Err(error.into())
            }
            Err(_) => Err(SessionError::InterruptTimeout(CODEX_INTERRUPT_TIMEOUT)),
        }
    }

    pub fn respond_to_approval(
        &self,
        request_id: &str,
        decision: ProviderApprovalDecision,
    ) -> Result<(), SessionError> {
        self.answer(request_id, false, Answer::Approval(decision))
    }

    /// `answers` is keyed by question id; values are strings or arrays of strings.
    pub fn respond_to_user_input(
        &self,
        request_id: &str,
        answers: BTreeMap<String, Value>,
    ) -> Result<(), SessionError> {
        self.answer(request_id, true, Answer::UserInput(answers))
    }

    /// Dismisses a question without answering; Codex receives no answers.
    pub fn dismiss_request(&self, request_id: &str) -> Result<(), SessionError> {
        self.shared
            .state()
            .pending
            .remove(request_id)
            .map(drop)
            .ok_or_else(|| SessionError::UnknownRequest(request_id.to_owned()))
    }

    fn answer(
        &self,
        request_id: &str,
        user_input: bool,
        answer: Answer,
    ) -> Result<(), SessionError> {
        let mut state = self.shared.state();
        match state.pending.get(request_id) {
            None => return Err(SessionError::UnknownRequest(request_id.to_owned())),
            Some(pending) if pending.is_user_input != user_input => {
                return Err(SessionError::WrongAnswerKind(request_id.to_owned()))
            }
            Some(_) => {}
        }
        let pending = state.pending.remove(request_id).expect("checked above");
        drop(state);
        // The handler is gone only if Codex abandoned the request meanwhile.
        pending
            .responder
            .send(answer)
            .map_err(|_| SessionError::UnknownRequest(request_id.to_owned()))
    }

    /// Reads account usage limits and remembers them as the merge baseline.
    pub async fn read_usage_limits(
        &self,
        checked_at: &str,
    ) -> Result<ServerProviderUsageLimits, SessionError> {
        let value = self
            .client
            .request_value("account/rateLimits/read", None)
            .await?;
        let response: GetAccountRateLimitsResponse = decode("account/rateLimits/read", value)?;
        let snapshot = response
            .rate_limits_by_limit_id
            .as_ref()
            .and_then(|by_id| by_id.get("codex"))
            .unwrap_or(&response.rate_limits)
            .clone();
        self.shared.state().rate_limits = Some(snapshot);
        Ok(codex_rate_limits_to_limits(&response, checked_at))
    }

    pub async fn list_mcp_server_status(&self) -> Result<Value, SessionError> {
        Ok(self
            .client
            .request_value("mcpServerStatus/list", Some(json!({})))
            .await?)
    }

    pub async fn reload_mcp_servers(&self) -> Result<(), SessionError> {
        self.client
            .request_value("config/mcpServer/reload", None)
            .await?;
        Ok(())
    }

    pub async fn start_mcp_oauth_login(
        &self,
        server: &str,
        thread_id: &str,
    ) -> Result<Value, SessionError> {
        Ok(self
            .client
            .request_value(
                "mcpServer/oauth/login",
                Some(json!({ "name": server, "threadId": thread_id })),
            )
            .await?)
    }

    /// Stops the app-server. Open requests are cancelled.
    pub async fn close(mut self) {
        self.shared.state().pending.clear();
        self.client.shutdown().await;
    }
}

fn is_archived_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("codex unarchive")
        || (lower.contains("session ") && lower.contains(" is archived"))
}

fn register_notifications(client: &CodexAppServerClient, shared: &Arc<Shared>) {
    let deltas = [
        ("item/agentMessage/delta", DeltaKind::AgentMessage),
        (
            "item/commandExecution/outputDelta",
            DeltaKind::CommandOutput,
        ),
        (
            "item/reasoning/summaryTextDelta",
            DeltaKind::ReasoningSummary,
        ),
        ("item/reasoning/textDelta", DeltaKind::ReasoningText),
        ("item/plan/delta", DeltaKind::Plan),
    ];
    for (method, kind) in deltas {
        let shared = Arc::clone(shared);
        client.handle_server_notification(method, move |payload: ItemDeltaNotification| {
            if !payload.delta.is_empty() && shared.knows_thread(&payload.thread_id) {
                shared.emit(CodexEvent::Delta {
                    kind: kind.clone(),
                    thread_id: payload.thread_id,
                    turn_id: payload.turn_id,
                    item_id: payload.item_id,
                    delta: payload.delta,
                });
            }
            async {}
        });
    }

    let on = Arc::clone(shared);
    client.handle_server_notification("turn/started", move |payload: TurnNotification| {
        if on.knows_thread(&payload.thread_id) {
            let mut state = on.state();
            state
                .active_turns
                .insert(payload.turn.id.clone(), payload.thread_id.clone());
            if let Some(thread) = state.threads.get_mut(&payload.thread_id) {
                thread.token_usage.active_turn_id = Some(payload.turn.id.clone());
            }
            drop(state);
            on.emit(CodexEvent::TurnStarted {
                thread_id: payload.thread_id,
                turn_id: payload.turn.id,
            });
        }
        async {}
    });

    for (method, completed) in [("item/started", false), ("item/completed", true)] {
        let on = Arc::clone(shared);
        client.handle_server_notification(method, move |payload: ItemNotification| {
            if on.knows_thread(&payload.thread_id) {
                let mut state = on.state();
                match &payload.item {
                    ThreadItem::UserMessage(_) => {
                        state.prompt_pending.remove(&payload.turn_id);
                    }
                    ThreadItem::CollabAgentToolCall(_) => {
                        if let Some(thread) = state.threads.get_mut(&payload.thread_id) {
                            thread
                                .token_usage
                                .accumulator(&payload.turn_id)
                                .has_subagents = true;
                        }
                    }
                    _ => {}
                }
                drop(state);
                on.emit(if completed {
                    CodexEvent::ItemCompleted {
                        thread_id: payload.thread_id,
                        turn_id: payload.turn_id,
                        item: payload.item,
                    }
                } else {
                    CodexEvent::ItemStarted {
                        thread_id: payload.thread_id,
                        turn_id: payload.turn_id,
                        item: payload.item,
                    }
                });
            }
            async {}
        });
    }

    let on = Arc::clone(shared);
    client.handle_server_notification(
        "turn/plan/updated",
        move |payload: TurnPlanUpdatedNotification| {
            if on.knows_thread(&payload.thread_id) {
                on.emit(CodexEvent::PlanUpdated {
                    thread_id: payload.thread_id,
                    turn_id: payload.turn_id,
                    explanation: payload.explanation,
                    steps: payload.plan,
                });
            }
            async {}
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_notification(
        "account/rateLimits/updated",
        move |payload: AccountRateLimitsUpdatedNotification| {
            let update = {
                let mut state = on.state();
                let previous = state.rate_limits.clone();
                let merged = merge_codex_rate_limits(previous.clone(), payload.rate_limits);
                let update = merged
                    .as_ref()
                    .and_then(|merged| codex_rate_limits_to_update(merged, previous.as_ref()));
                state.rate_limits = merged;
                update
            };
            if let Some(update) = update {
                on.emit(CodexEvent::UsageLimitsUpdated(update));
            }
            async {}
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_notification(
        "thread/tokenUsage/updated",
        move |payload: ThreadTokenUsageUpdatedNotification| {
            if let Some(thread) = on.state().threads.get_mut(&payload.thread_id) {
                thread
                    .token_usage
                    .accumulate(&payload.turn_id, &payload.token_usage);
            }
            async {}
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_notification(
        "model/rerouted",
        move |payload: ModelReroutedNotification| {
            let known = match on.state().threads.get_mut(&payload.thread_id) {
                Some(thread) => {
                    thread.model = Some(payload.to_model.clone());
                    true
                }
                None => false,
            };
            if known {
                on.emit(CodexEvent::ModelRerouted {
                    thread_id: payload.thread_id,
                    turn_id: payload.turn_id,
                    from_model: payload.from_model,
                    to_model: payload.to_model,
                });
            }
            async {}
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_notification("error", move |payload: ErrorNotification| {
        let mut state = on.state();
        if state.active_turns.contains_key(&payload.turn_id) {
            let code = codex_error_info_code(payload.error.codex_error_info.as_ref());
            if payload.will_retry {
                let progress = parse_codex_retry_progress(&payload.error.message);
                let previous = state
                    .retry_attempts
                    .get(&payload.turn_id)
                    .copied()
                    .unwrap_or(0);
                let attempt = progress.map_or(previous + 1, |progress| progress.attempt);
                state
                    .retry_attempts
                    .insert(payload.turn_id.clone(), attempt);
                drop(state);
                on.emit(CodexEvent::Retrying {
                    thread_id: payload.thread_id,
                    turn_id: payload.turn_id,
                    attempt,
                    // Codex drops the count once it starts waiting for the network, which has no limit.
                    max_attempts: progress.map(|progress| progress.max_attempts),
                    message: payload.error.message,
                    code,
                });
            } else {
                state
                    .latest_failure
                    .insert(payload.turn_id, codex_failure_from_error(&payload.error));
            }
        }
        async {}
    });

    let on = Arc::clone(shared);
    client.handle_server_notification("turn/completed", move |payload: TurnNotification| {
        let turn = payload.turn;
        let event = {
            let mut state = on.state();
            let known = state.active_turns.remove(&turn.id).is_some();
            let interrupting = state.interrupting.remove(&turn.id);
            let prompt_pending = state.prompt_pending.remove(&turn.id);
            let notified = state.latest_failure.remove(&turn.id);
            state.retry_attempts.remove(&turn.id);
            let outcome = match turn.status {
                TurnStatus::Failed => TurnOutcome::Failed,
                TurnStatus::Interrupted => TurnOutcome::Interrupted,
                // Codex can finish the response it was streaming when the interrupt landed.
                _ if interrupting => TurnOutcome::Interrupted,
                _ => TurnOutcome::Completed,
            };
            // Codex can acknowledge turn/start before recording the user message.
            let prompt_dropped = turn.status == TurnStatus::Interrupted
                && prompt_pending
                && !turn
                    .items
                    .iter()
                    .any(|item| matches!(item, ThreadItem::UserMessage(_)));
            let failure = (outcome == TurnOutcome::Failed).then(|| {
                let completion = turn.error.as_ref().map(codex_failure_from_error);
                let vague = turn.error.as_ref().is_none_or(|error| {
                    let info = error.codex_error_info.as_ref();
                    let code = codex_error_info_code(info);
                    code.is_none() || codex_terminal_error_needs_evidence(info, code.as_deref())
                });
                match (completion, notified) {
                    // Retry exhaustion without a status cannot replace the notification's evidence.
                    (Some(completion), Some(notified))
                        if vague && completion.native_message == notified.native_message =>
                    {
                        notified
                    }
                    (Some(completion), _) => completion,
                    (None, Some(notified)) => notified,
                    (None, None) => CodexFailure {
                        message: "Codex turn failed.".to_owned(),
                        code: None,
                        class: crate::failure::FailureClass::ProviderError,
                        native_message: String::new(),
                    },
                }
            });
            let reset_at = failure
                .as_ref()
                .filter(|failure| failure.class == crate::failure::FailureClass::UsageLimit)
                .and_then(|_| codex_usage_limit_reset_at(state.rate_limits.as_ref()));
            let thread = state.threads.get_mut(&payload.thread_id);
            let token_usage = thread.map(|thread| {
                let model = thread.model.clone();
                thread.token_usage.complete(
                    &turn.id,
                    outcome == TurnOutcome::Completed,
                    model.as_deref(),
                )
            });
            match (known, token_usage) {
                (true, Some(token_usage)) => Some(CodexEvent::TurnCompleted {
                    thread_id: payload.thread_id,
                    turn_id: turn.id.clone(),
                    outcome,
                    failure,
                    reset_at,
                    prompt_dropped,
                    token_usage,
                }),
                _ => None,
            }
        };
        if let Some(event) = event {
            // Close the turn's questions before announcing its end.
            on.cancel_turn_requests(&turn.id);
            on.emit(event);
        }
        async {}
    });

    let on = Arc::clone(shared);
    client.handle_server_notification("thread/closed", move |payload: ThreadClosedNotification| {
        let (known, turns) = {
            let mut state = on.state();
            let known = state.threads.remove(&payload.thread_id).is_some();
            let turns: Vec<String> = state
                .active_turns
                .iter()
                .filter(|(_, thread_id)| **thread_id == payload.thread_id)
                .map(|(turn_id, _)| turn_id.clone())
                .collect();
            for turn_id in &turns {
                state.active_turns.remove(turn_id);
                state.prompt_pending.remove(turn_id);
                state.interrupting.remove(turn_id);
            }
            (known, turns)
        };
        for turn_id in &turns {
            on.cancel_turn_requests(turn_id);
        }
        if known {
            on.emit(CodexEvent::ThreadClosed {
                thread_id: payload.thread_id,
            });
        }
        async {}
    });
}

fn register_requests(client: &CodexAppServerClient, shared: &Arc<Shared>) {
    let on = Arc::clone(shared);
    client.handle_server_request(
        "item/commandExecution/requestApproval",
        move |payload: CommandExecutionRequestApprovalParams| {
            let on = Arc::clone(&on);
            async move {
                let (runtime_mode, allowed) = {
                    let state = on.state();
                    let Some(thread) = state.threads.get(&payload.thread_id) else {
                        return Err(unknown_thread("command approval", &payload.thread_id));
                    };
                    (
                        thread.runtime_mode.clone(),
                        thread.allowances.contains(&ProviderRequestKind::Command),
                    )
                };
                // Full access is granular, under which Codex still asks before commands it deems
                // dangerous. Managed-network asks enforce the user's allowlist, so they still ask.
                if runtime_mode == Some(RuntimeMode::FullAccess)
                    && payload.network_approval_context.is_none()
                    && payload
                        .proposed_network_policy_amendments
                        .as_ref()
                        .is_none_or(Vec::is_empty)
                {
                    return Ok(approval_response(&ProviderApprovalDecision::Accept));
                }
                if allowed {
                    return Ok(approval_response(
                        &ProviderApprovalDecision::AcceptForSession,
                    ));
                }
                let native_id = payload
                    .approval_id
                    .clone()
                    .unwrap_or(payload.item_id.clone());
                let prompt = command_approval_prompt(&payload);
                let thread_id = payload.thread_id.clone();
                let (guard, receiver) = on.open_request(
                    &native_id,
                    Some(payload.turn_id.clone()),
                    false,
                    |request_id| CodexEvent::ApprovalRequested {
                        request_id,
                        kind: ProviderRequestKind::Command,
                        thread_id: payload.thread_id,
                        turn_id: Some(payload.turn_id),
                        item_id: Some(payload.item_id),
                        prompt,
                        reason: payload.reason,
                        options: standard_options(),
                    },
                );
                let decision = await_decision(guard, receiver).await;
                grant(&on, &thread_id, ProviderRequestKind::Command, &decision);
                Ok(approval_response(&decision))
            }
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_request(
        "item/fileChange/requestApproval",
        move |payload: FileChangeRequestApprovalParams| {
            let on = Arc::clone(&on);
            async move {
                let allowed = match on.state().threads.get(&payload.thread_id) {
                    Some(thread) => thread.allowances.contains(&ProviderRequestKind::FileChange),
                    None => return Err(unknown_thread("file change approval", &payload.thread_id)),
                };
                if allowed {
                    return Ok(approval_response(
                        &ProviderApprovalDecision::AcceptForSession,
                    ));
                }
                let thread_id = payload.thread_id.clone();
                let prompt = payload
                    .grant_root
                    .as_ref()
                    .map(|root| format!("write {root}"));
                let native_id = payload.item_id.clone();
                let (guard, receiver) = on.open_request(
                    &native_id,
                    Some(payload.turn_id.clone()),
                    false,
                    |request_id| CodexEvent::ApprovalRequested {
                        request_id,
                        kind: ProviderRequestKind::FileChange,
                        thread_id: payload.thread_id,
                        turn_id: Some(payload.turn_id),
                        item_id: Some(payload.item_id),
                        prompt,
                        reason: payload.reason,
                        options: standard_options(),
                    },
                );
                let decision = await_decision(guard, receiver).await;
                grant(&on, &thread_id, ProviderRequestKind::FileChange, &decision);
                Ok(approval_response(&decision))
            }
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_request(
        "item/permissions/requestApproval",
        move |payload: PermissionsRequestApprovalParams| {
            let on = Arc::clone(&on);
            async move {
                if !on.knows_thread(&payload.thread_id) {
                    return Err(unknown_thread("permissions approval", &payload.thread_id));
                }
                let permissions = payload.permissions.clone();
                let native_id = payload.item_id.clone();
                let (guard, receiver) = on.open_request(
                    &native_id,
                    Some(payload.turn_id.clone()),
                    false,
                    |request_id| CodexEvent::ApprovalRequested {
                        request_id,
                        kind: request_kind_from_permissions(&payload.permissions),
                        thread_id: payload.thread_id,
                        turn_id: Some(payload.turn_id),
                        item_id: Some(payload.item_id),
                        prompt: permissions_approval_prompt(&payload.permissions),
                        reason: payload.reason,
                        options: standard_options(),
                    },
                );
                let decision = await_decision(guard, receiver).await;
                Ok(permissions_response(&decision, permissions))
            }
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_request(
        "mcpServer/elicitation/request",
        move |payload: McpServerElicitationRequestParams| {
            let on = Arc::clone(&on);
            async move {
                if !on.knows_thread(&payload.thread_id) {
                    return Err(unknown_thread("MCP elicitation", &payload.thread_id));
                }
                let described = describe_mcp_elicitation(&payload);
                let native_id = payload
                    .elicitation_id
                    .clone()
                    .unwrap_or_else(|| format!("elicitation:{}", payload.server_name));
                let prompt = match &payload.url {
                    Some(url) => format!("{}\n{url}", payload.message),
                    None => payload.message.clone(),
                };
                let (guard, receiver) =
                    on.open_request(&native_id, payload.turn_id.clone(), false, |request_id| {
                        CodexEvent::ApprovalRequested {
                            request_id,
                            kind: ProviderRequestKind::McpElicitation,
                            thread_id: payload.thread_id.clone(),
                            turn_id: payload.turn_id.clone(),
                            item_id: None,
                            prompt: Some(prompt),
                            reason: Some(described.app_name),
                            options: described.options,
                        }
                    });
                let decision = await_decision(guard, receiver).await;
                Ok(to_mcp_elicitation_response(
                    &payload.mode,
                    payload.requested_schema.as_ref(),
                    decision,
                ))
            }
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_request(
        "execCommandApproval",
        move |payload: ExecCommandApprovalParams| {
            let on = Arc::clone(&on);
            async move {
                let allowed = match on.state().threads.get(&payload.conversation_id) {
                    Some(thread) => thread.allowances.contains(&ProviderRequestKind::Command),
                    None => return Err(unknown_thread("exec approval", &payload.conversation_id)),
                };
                if allowed {
                    return Ok(legacy_review_response(
                        &ProviderApprovalDecision::AcceptForSession,
                    ));
                }
                let thread_id = payload.conversation_id.clone();
                let turn_id = active_turn_of(&on, &thread_id);
                let native_id = payload
                    .approval_id
                    .clone()
                    .unwrap_or(payload.call_id.clone());
                let mut lines = Vec::new();
                if !payload.command.is_empty() {
                    lines.push(payload.command.join(" "));
                }
                if !payload.cwd.trim().is_empty() {
                    lines.push(format!("cwd {}", payload.cwd));
                }
                let (guard, receiver) =
                    on.open_request(&native_id, turn_id.clone(), false, |request_id| {
                        CodexEvent::ApprovalRequested {
                            request_id,
                            kind: ProviderRequestKind::Command,
                            thread_id: payload.conversation_id,
                            turn_id,
                            item_id: Some(payload.call_id),
                            prompt: (!lines.is_empty()).then(|| lines.join("\n")),
                            reason: payload.reason,
                            options: standard_options(),
                        }
                    });
                let decision = await_decision(guard, receiver).await;
                grant(&on, &thread_id, ProviderRequestKind::Command, &decision);
                Ok(legacy_review_response(&decision))
            }
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_request(
        "applyPatchApproval",
        move |payload: ApplyPatchApprovalParams| {
            let on = Arc::clone(&on);
            async move {
                let allowed = match on.state().threads.get(&payload.conversation_id) {
                    Some(thread) => thread.allowances.contains(&ProviderRequestKind::FileChange),
                    None => return Err(unknown_thread("patch approval", &payload.conversation_id)),
                };
                if allowed {
                    return Ok(legacy_review_response(
                        &ProviderApprovalDecision::AcceptForSession,
                    ));
                }
                let thread_id = payload.conversation_id.clone();
                let turn_id = active_turn_of(&on, &thread_id);
                let paths: Vec<&str> = payload.file_changes.keys().map(String::as_str).collect();
                let prompt = (!paths.is_empty()).then(|| paths.join("\n"));
                let native_id = payload.call_id.clone();
                let (guard, receiver) =
                    on.open_request(&native_id, turn_id.clone(), false, |request_id| {
                        CodexEvent::ApprovalRequested {
                            request_id,
                            kind: ProviderRequestKind::FileChange,
                            thread_id: payload.conversation_id,
                            turn_id,
                            item_id: Some(payload.call_id),
                            prompt,
                            reason: payload.reason,
                            options: standard_options(),
                        }
                    });
                let decision = await_decision(guard, receiver).await;
                grant(&on, &thread_id, ProviderRequestKind::FileChange, &decision);
                Ok(legacy_review_response(&decision))
            }
        },
    );

    let on = Arc::clone(shared);
    client.handle_server_request(
        "item/tool/requestUserInput",
        move |payload: ToolRequestUserInputParams| {
            let on = Arc::clone(&on);
            async move {
                if !on.knows_thread(&payload.thread_id) {
                    return Err(unknown_thread("user input", &payload.thread_id));
                }
                let question_ids: Vec<String> = payload
                    .questions
                    .iter()
                    .map(|question| question.id.clone())
                    .collect();
                let questions = payload
                    .questions
                    .into_iter()
                    .map(|question| UserInputQuestion {
                        id: question.id,
                        header: question.header,
                        question: question.question,
                        options: question.options.unwrap_or_default(),
                        allows_other: question.is_other.unwrap_or(false),
                        is_secret: question.is_secret.unwrap_or(false),
                    })
                    .collect();
                let native_id = payload.item_id.clone();
                let (mut guard, receiver) = on.open_request(
                    &native_id,
                    Some(payload.turn_id.clone()),
                    true,
                    |request_id| CodexEvent::UserInputRequested {
                        request_id,
                        thread_id: payload.thread_id,
                        turn_id: payload.turn_id,
                        item_id: payload.item_id,
                        questions,
                    },
                );
                let answers = match receiver.await {
                    Ok(Answer::UserInput(answers)) => {
                        guard.answered = true;
                        answers
                    }
                    // Dismissed or the turn ended: Codex reads no answers as "skipped".
                    _ => BTreeMap::new(),
                };
                Ok(user_input_response(&answers, &question_ids))
            }
        },
    );
}

fn grant(
    shared: &Shared,
    thread_id: &str,
    kind: ProviderRequestKind,
    decision: &ProviderApprovalDecision,
) {
    if is_session_grant(decision) {
        if let Some(thread) = shared.state().threads.get_mut(thread_id) {
            thread.allowances.insert(kind);
        }
    }
}

fn active_turn_of(shared: &Shared, thread_id: &str) -> Option<String> {
    shared
        .state()
        .active_turns
        .iter()
        .find(|(_, thread)| thread.as_str() == thread_id)
        .map(|(turn_id, _)| turn_id.clone())
}
