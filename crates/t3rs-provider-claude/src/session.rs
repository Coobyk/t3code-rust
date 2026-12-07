//! One Claude provider session: a native conversation, its live query and its turns.
//!
//! A session runs at most one turn at a time. The query (the CLI process) is opened on the
//! first turn, reused while the launch-time policy is unchanged, and reopened with `--resume`
//! when it is not or when the process is gone.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use t3rs_contracts::{
    OrchestrationV2ProviderFailureClass, OrchestrationV2ProviderRetry,
    OrchestrationV2ProviderSessionStatus as SessionStatus,
    OrchestrationV2ProviderTurnStatus as TurnStatus,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::error::{ClaudeError, CLAUDE_QUERY_ENDED_BEFORE_TURN_DETAIL};
use crate::events::{
    BackgroundTask, ClaudeEvent, ItemStatus, SteerStatus, ThreadDisposition, ToolItem,
};
use crate::failure::{make_provider_failure, FailureInput};
use crate::options::{
    make_query_options, mcp_query_overrides, query_environment, CompiledModelSelection,
    McpSessionConfig, QueryOptionsInput, SdkSettings,
};
use crate::plan::{todo_steps, TaskList, TASK_TOOL_NAMES};
use crate::policy::{
    effective_query_policy_key, runtime_query_policy, sandbox_kind, BypassAvailability,
    PermissionMode, RuntimePolicy, SandboxKind,
};
use crate::query::{Query, QueryEvent, QueryOpen, QueryTimeouts};
use crate::requests::{RequestHandler, RuntimeRequests, RuntimeResponse};
use crate::result::{
    is_conversation_not_found, is_empty_task_notification_success, is_result_for_other_turn,
    provider_failure_from_api_retry, provider_failure_from_result, terminal_status_from_result,
    PromptEchoMode, ResultMessage,
};
use crate::sleep_timer::is_sleep_timer;
use crate::time::{format_iso, Clock};
use crate::tools::{
    classify_native_tool, is_tool_result_block, is_tool_result_error, summarize_tool_request,
    tool_result_text,
};
use crate::transport::Spawner;

/// An interrupt Claude has not confirmed after this long ends the turn by closing the process.
pub const STOP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);
/// A turn waits at most this long for the CLI to apply a changed model selection.
pub const LIVE_SELECTION_TIMEOUT: Duration = Duration::from_secs(10);

pub struct SessionConfig {
    pub spawner: Arc<dyn Spawner>,
    pub clock: Arc<dyn Clock>,
    /// The executable used when no binary path is configured.
    pub default_command: String,
    pub binary_path: Option<String>,
    pub timeouts: QueryTimeouts,
    pub stop_confirm_timeout: Duration,
    /// Claude's session id for this conversation.
    pub native_thread_id: String,
    /// Whether the native conversation already exists and must be resumed.
    pub resume: bool,
    pub cwd: Option<String>,
    pub launch_args: Option<String>,
    pub runtime_instructions: String,
    pub environment: Option<BTreeMap<String, String>>,
    pub mcp: Option<McpSessionConfig>,
    pub availability: BypassAvailability,
    pub title: Option<String>,
    pub prompt_suggestions: bool,
    pub is_subagent_thread: bool,
    pub subagent_prompt_cache_ttl: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TurnStart {
    pub provider_turn_id: String,
    pub run_ordinal: u64,
    /// The prompt: plain text, or Claude content blocks when it carries attachments.
    pub content: Value,
    pub selection: CompiledModelSelection,
    pub policy: RuntimePolicy,
}

enum Command {
    StartTurn(Box<TurnStart>, oneshot::Sender<Result<(), ClaudeError>>),
    Steer {
        message_id: String,
        content: Value,
        reply: oneshot::Sender<Result<(), ClaudeError>>,
    },
    Interrupt(oneshot::Sender<Result<(), ClaudeError>>),
    LiveQuery(oneshot::Sender<Option<Query>>),
    BackgroundTasks(oneshot::Sender<Vec<BackgroundTask>>),
    Close(oneshot::Sender<()>),
}

/// A cloneable handle to a running session.
#[derive(Clone)]
pub struct ClaudeSession {
    commands: mpsc::UnboundedSender<Command>,
    requests: Arc<RuntimeRequests>,
}

struct Live {
    query: Query,
    events: mpsc::UnboundedReceiver<QueryEvent>,
    policy_key: String,
    selection: CompiledModelSelection,
    /// The mode the process was launched in.
    opened_permission_mode: PermissionMode,
    /// The mode Claude last reported; a denied ExitPlanMode leaves it in plan.
    permission_mode: PermissionMode,
}

struct Steer {
    uuid: String,
    message_id: String,
    read: bool,
}

struct Active {
    id: String,
    ordinal: u64,
    prompt_uuid: String,
    steers: Vec<Steer>,
    failure_hint: Option<String>,
    usage_limited: bool,
    tools: HashMap<String, ToolItem>,
    interrupt_requested: bool,
    interrupt_deadline: Option<Instant>,
    compacting: bool,
}

struct Actor {
    config: SessionConfig,
    commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<ClaudeEvent>,
    requests: Arc<RuntimeRequests>,
    live: Option<Live>,
    active: Option<Active>,
    /// Whether Claude holds this conversation, so the next query resumes it.
    native_exists: bool,
    echo_mode: PromptEchoMode,
    background: BTreeMap<String, BackgroundTask>,
    tasks: TaskList,
    model: Option<String>,
    version: Option<String>,
    managed_ceiling: bool,
}

async fn next_query_event(live: &mut Option<Live>) -> Option<QueryEvent> {
    match live {
        Some(live) => live.events.recv().await,
        None => std::future::pending().await,
    }
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

impl ClaudeSession {
    /// Starts the session's actor. No process runs until the first turn.
    pub fn open(config: SessionConfig) -> (Self, mpsc::UnboundedReceiver<ClaudeEvent>) {
        let (events, receiver) = mpsc::unbounded_channel();
        let (commands_tx, commands) = mpsc::unbounded_channel();
        let requests = RuntimeRequests::new(events.clone(), Arc::clone(&config.clock));
        let actor = Actor {
            native_exists: config.resume,
            config,
            commands,
            events,
            requests: Arc::clone(&requests),
            live: None,
            active: None,
            echo_mode: PromptEchoMode::Unknown,
            background: BTreeMap::new(),
            tasks: TaskList::default(),
            model: None,
            version: None,
            managed_ceiling: false,
        };
        tokio::spawn(actor.run());
        (
            Self {
                commands: commands_tx,
                requests,
            },
            receiver,
        )
    }

    async fn call<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, ClaudeError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(command(reply))
            .map_err(|_| ClaudeError::SessionStopped)?;
        response.await.map_err(|_| ClaudeError::SessionStopped)
    }

    /// Starts a turn. `Ok` means the turn was accepted; its outcome arrives as events, ending
    /// with `turn.terminal`.
    pub async fn start_turn(&self, turn: TurnStart) -> Result<(), ClaudeError> {
        self.call(|reply| Command::StartTurn(Box::new(turn), reply))
            .await?
    }

    /// Sends a message into the running turn.
    pub async fn steer(&self, message_id: &str, content: Value) -> Result<(), ClaudeError> {
        self.call(|reply| Command::Steer {
            message_id: message_id.to_owned(),
            content,
            reply,
        })
        .await?
    }

    /// Asks Claude to stop the running turn. The turn ends with `turn.terminal`, by Claude's
    /// own confirmation or, failing that, by closing the process.
    pub async fn interrupt(&self) -> Result<(), ClaudeError> {
        self.call(Command::Interrupt).await?
    }

    /// Answers a pending approval, question or elicitation.
    pub fn respond(&self, request_id: &str, response: RuntimeResponse) -> Result<(), ClaudeError> {
        self.requests.respond(request_id, response)
    }

    pub fn pending_request_ids(&self) -> Vec<String> {
        self.requests.pending_ids()
    }

    /// The running query, for MCP status, sign-in, resources, tool calls and task control.
    pub async fn live_query(&self) -> Option<Query> {
        self.call(Command::LiveQuery).await.ok().flatten()
    }

    pub async fn background_tasks(&self) -> Vec<BackgroundTask> {
        self.call(Command::BackgroundTasks)
            .await
            .unwrap_or_default()
    }

    /// Stops the process and settles everything open. Idempotent.
    pub async fn close(&self) {
        let _ = self.call(Command::Close).await;
    }
}

impl Actor {
    fn now(&self) -> String {
        format_iso(self.config.clock.now())
    }

    fn emit(&self, event: ClaudeEvent) {
        let _ = self.events.send(event);
    }

    fn emit_session(
        &self,
        status: SessionStatus,
        startup_phase: Option<&'static str>,
        last_error: Option<String>,
    ) {
        self.emit(ClaudeEvent::SessionUpdated {
            status,
            startup_phase,
            model: self.model.clone(),
            claude_code_version: self.version.clone(),
            last_error,
        });
    }

    async fn run(mut self) {
        loop {
            let deadline = self
                .active
                .as_ref()
                .and_then(|turn| turn.interrupt_deadline);
            tokio::select! {
                command = self.commands.recv() => match command {
                    Some(Command::StartTurn(turn, reply)) => {
                        let result = self.start_turn(*turn).await;
                        let _ = reply.send(result);
                    }
                    Some(Command::Steer { message_id, content, reply }) => {
                        let _ = reply.send(self.steer(message_id, content));
                    }
                    Some(Command::Interrupt(reply)) => {
                        let _ = reply.send(self.interrupt());
                    }
                    Some(Command::LiveQuery(reply)) => {
                        let _ = reply.send(self.live.as_ref().map(|live| live.query.clone()));
                    }
                    Some(Command::BackgroundTasks(reply)) => {
                        let _ = reply.send(self.background.values().cloned().collect());
                    }
                    Some(Command::Close(reply)) => {
                        self.shut_down().await;
                        let _ = reply.send(());
                        return;
                    }
                    None => {
                        self.shut_down().await;
                        return;
                    }
                },
                event = next_query_event(&mut self.live) => match event {
                    Some(QueryEvent::Message(frame)) => self.on_frame(frame),
                    Some(QueryEvent::Ended(outcome)) => self.on_query_ended(outcome),
                    None => self.on_query_ended(Ok(())),
                },
                () = until(deadline) => self.on_interrupt_timeout().await,
            }
        }
    }

    async fn shut_down(&mut self) {
        if let Some(live) = self.live.take() {
            live.query.close().await;
        }
        if self.active.is_some() {
            self.finish_turn(
                TurnStatus::Interrupted,
                None,
                Some("session_closed"),
                ThreadDisposition::Reusable,
                false,
            );
        }
        self.requests.cancel_all();
        self.lose_background_work();
        self.emit_session(SessionStatus::Stopped, None, None);
    }

    fn lose_background_work(&mut self) {
        if self.background.is_empty() {
            return;
        }
        let tasks: Vec<BackgroundTask> =
            std::mem::take(&mut self.background).into_values().collect();
        self.emit(ClaudeEvent::BackgroundWorkLost { tasks });
    }

    // ---- turn start -------------------------------------------------------------------------

    async fn start_turn(&mut self, turn: TurnStart) -> Result<(), ClaudeError> {
        if self.active.is_some() {
            return Err(ClaudeError::ThreadInUse);
        }
        let query_policy = runtime_query_policy(&turn.policy, self.config.availability);
        let read_only = sandbox_kind(&turn.policy) == Some(SandboxKind::ReadOnly);
        let mcp = mcp_query_overrides(
            self.config.mcp.as_ref(),
            read_only,
            query_policy.allowed_tools.as_deref(),
        );
        let servers = mcp.mcp_servers.clone().map(Value::Object);
        let settings = mcp.sdk_settings.clone().map(Value::Object);
        let policy_key = effective_query_policy_key(
            &query_policy,
            mcp.allowed_tools.as_deref(),
            servers.as_ref(),
            settings.as_ref(),
            turn.policy.workspace.as_ref(),
        );

        // A launch-time difference needs a new process; the rest is applied to the live one.
        let replace = self.live.as_ref().is_some_and(|live| {
            live.query.is_closed()
                || live.policy_key != policy_key
                || !live.selection.can_apply_live(&turn.selection)
        });
        if replace {
            if !self.background.is_empty() {
                return Err(ClaudeError::BackgroundWorkBlocksQueryReplacement);
            }
            if let Some(live) = self.live.take() {
                live.query.close().await;
            }
        }

        let started_at = self.now();
        self.emit(ClaudeEvent::TurnUpdated {
            provider_turn_id: turn.provider_turn_id.clone(),
            status: TurnStatus::Running,
            occurred_at: started_at,
            native_thread_id: Some(self.config.native_thread_id.clone()),
            usage: None,
        });
        self.requests.set_turn(Some(&turn.provider_turn_id));
        self.managed_ceiling = turn.policy.max_runtime_mode.is_some();
        self.requests
            .set_policy(query_policy.permission_mode, self.managed_ceiling);
        self.active = Some(Active {
            id: turn.provider_turn_id.clone(),
            ordinal: turn.run_ordinal,
            prompt_uuid: uuid::Uuid::new_v4().to_string(),
            steers: Vec::new(),
            failure_hint: None,
            usage_limited: false,
            tools: HashMap::new(),
            interrupt_requested: false,
            interrupt_deadline: None,
            compacting: false,
        });

        if let Some(live) = &mut self.live {
            if let Err(error) = Self::apply_live(live, &turn.selection).await {
                // The process could not switch; a fresh one starts with the new selection.
                tracing::warn!(error = %error, "claude live selection change failed");
                if let Some(live) = self.live.take() {
                    live.query.close().await;
                }
                self.lose_background_work();
            }
        }

        if self.live.is_none() {
            self.emit_session(
                SessionStatus::Starting,
                Some(if self.config.mcp.is_some() {
                    "mcp"
                } else {
                    "boot"
                }),
                None,
            );
            let resume = self.native_exists;
            let environment = self.config.environment.clone().map(|environment| {
                query_environment(
                    environment,
                    self.config.is_subagent_thread,
                    self.config.subagent_prompt_cache_ttl.as_deref(),
                    resume,
                )
            });
            let options = make_query_options(QueryOptionsInput {
                selection: turn.selection.clone(),
                native_thread_id: &self.config.native_thread_id,
                title: self.config.title.as_deref(),
                resume,
                cwd: turn.policy.cwd.as_deref().or(self.config.cwd.as_deref()),
                workspace: turn.policy.workspace.as_ref(),
                launch_args: self.config.launch_args.as_deref(),
                binary_path: self.config.binary_path.as_deref(),
                prompt_suggestions: self.config.prompt_suggestions,
                sdk_settings: mcp.sdk_settings.map(SdkSettings::Inline),
                environment,
                mcp_servers: mcp.mcp_servers,
                tools: query_policy.tools.clone(),
                allowed_tools: mcp.allowed_tools,
                permission_mode: Some(query_policy.permission_mode),
                install_permission_callback: query_policy.install_permission_callback,
                allow_dangerously_skip_permissions: query_policy.allow_dangerously_skip_permissions,
                runtime_instructions: &self.config.runtime_instructions,
                ..Default::default()
            });
            let opened = Query::open(QueryOpen {
                spawner: Arc::clone(&self.config.spawner),
                handler: Arc::new(RequestHandler(Arc::clone(&self.requests))),
                options,
                default_command: self.config.default_command.clone(),
                timeouts: self.config.timeouts,
            })
            .await;
            match opened {
                Ok((query, events)) => {
                    self.live = Some(Live {
                        query,
                        events,
                        policy_key,
                        selection: turn.selection.clone(),
                        opened_permission_mode: query_policy.permission_mode,
                        permission_mode: query_policy.permission_mode,
                    });
                }
                Err(error) => {
                    // The prompt was never offered, so the turn failure says so.
                    self.fail_turn_with_error(&error, true);
                    self.emit_session(SessionStatus::Error, None, Some(error.to_string()));
                    return Ok(());
                }
            }
        }

        let Some(live) = &self.live else {
            return Ok(());
        };
        let prompt_uuid = self
            .active
            .as_ref()
            .map(|turn| turn.prompt_uuid.clone())
            .unwrap_or_default();
        if live.query.offer(&prompt_uuid, turn.content, None).is_err() {
            self.live = None;
            self.fail_turn_with_error(
                &ClaudeError::query("offer", CLAUDE_QUERY_ENDED_BEFORE_TURN_DETAIL),
                true,
            );
            return Ok(());
        }
        self.native_exists = true;
        self.emit_session(SessionStatus::Running, None, None);
        Ok(())
    }

    /// Moves a running process to a new selection, and back out of a plan mode it was left in.
    async fn apply_live(
        live: &mut Live,
        selection: &CompiledModelSelection,
    ) -> Result<(), ClaudeError> {
        let work = async {
            if live.selection.query_identity() != selection.query_identity() {
                if live.selection.api_model_id != selection.api_model_id {
                    live.query.set_model(&selection.api_model_id).await?;
                }
                live.query
                    .apply_flag_settings(selection.live_flag_settings())
                    .await?;
                live.selection = selection.clone();
            }
            // A denied ExitPlanMode leaves Claude in plan mode. Restore only from plan:
            // auto/default may reflect a policy restriction that forbids restoring bypass.
            let opened = live.opened_permission_mode;
            if live.permission_mode == PermissionMode::Plan && opened != PermissionMode::Plan {
                live.permission_mode = match live.query.set_permission_mode(opened).await {
                    Ok(()) => opened,
                    Err(ClaudeError::Query { .. })
                        if opened == PermissionMode::BypassPermissions =>
                    {
                        live.query
                            .set_permission_mode(PermissionMode::Default)
                            .await?;
                        PermissionMode::Default
                    }
                    Err(error) => return Err(error),
                };
            }
            Ok::<(), ClaudeError>(())
        };
        match tokio::time::timeout(LIVE_SELECTION_TIMEOUT, work).await {
            Ok(result) => result,
            Err(_) => Err(ClaudeError::query("setModel", "timed out")),
        }
    }

    // ---- steering and interruption ----------------------------------------------------------

    fn steer(&mut self, message_id: String, content: Value) -> Result<(), ClaudeError> {
        let (Some(turn), Some(live)) = (&mut self.active, &self.live) else {
            return Err(ClaudeError::NoActiveTurn);
        };
        if turn.interrupt_requested {
            return Err(ClaudeError::SteerDeclined);
        }
        let uuid = uuid::Uuid::new_v4().to_string();
        // "now" would make Claude Code cancel the tool calls in flight and report them as a
        // user refusal; "next" is read at the next step.
        live.query
            .offer(&uuid, content, Some("next"))
            .map_err(|_| ClaudeError::SteerDeclined)?;
        turn.steers.push(Steer {
            uuid,
            message_id: message_id.clone(),
            read: false,
        });
        self.emit(ClaudeEvent::SteerUpdated {
            message_id,
            status: SteerStatus::Pending,
        });
        Ok(())
    }

    fn interrupt(&mut self) -> Result<(), ClaudeError> {
        let Some(turn) = &mut self.active else {
            return Err(ClaudeError::NoActiveTurn);
        };
        if turn.interrupt_requested {
            return Ok(());
        }
        turn.interrupt_requested = true;
        turn.interrupt_deadline = Some(Instant::now() + self.config.stop_confirm_timeout);
        // An open question would otherwise hold the turn; cancelling answers Claude with an
        // interrupting refusal.
        self.requests.cancel_all();
        if let Some(live) = &self.live {
            let query = live.query.clone();
            // The answer is the turn's result frame; this reply only acknowledges receipt.
            tokio::spawn(async move {
                let _ = query.interrupt().await;
            });
        }
        Ok(())
    }

    async fn on_interrupt_timeout(&mut self) {
        if self.active.is_none() {
            return;
        }
        tracing::warn!("claude did not confirm the interrupt; closing the query");
        if let Some(live) = self.live.take() {
            live.query.close().await;
        }
        self.lose_background_work();
        self.finish_turn(
            TurnStatus::Interrupted,
            None,
            Some("interrupt_timeout"),
            ThreadDisposition::Reusable,
            false,
        );
        self.emit_session(SessionStatus::Ready, None, None);
    }

    // ---- query lifecycle --------------------------------------------------------------------

    fn on_query_ended(&mut self, outcome: Result<(), ClaudeError>) {
        self.live = None;
        self.requests.cancel_all();
        self.lose_background_work();
        let missing = outcome == Err(ClaudeError::ConversationNotFound);
        if missing {
            self.native_exists = false;
        }
        if let Some(turn) = &self.active {
            if turn.interrupt_requested && !missing {
                self.finish_turn(
                    TurnStatus::Interrupted,
                    None,
                    None,
                    ThreadDisposition::Reusable,
                    false,
                );
            } else {
                let error = outcome.clone().err().unwrap_or_else(|| {
                    ClaudeError::query("messages", "Claude Code exited before the turn ended.")
                });
                self.fail_turn_with_error(&error, false);
            }
        }
        match outcome {
            Ok(()) => self.emit_session(SessionStatus::Ready, None, None),
            Err(error) => self.emit_session(SessionStatus::Error, None, Some(error.to_string())),
        }
    }

    fn fail_turn_with_error(&mut self, error: &ClaudeError, prompt_dropped: bool) {
        use OrchestrationV2ProviderFailureClass as Class;
        let (class, retryable, disposition) = match error {
            ClaudeError::ConversationNotFound => {
                (Class::ProviderError, false, ThreadDisposition::Broken)
            }
            ClaudeError::RootRefusal
            | ClaudeError::AppendSystemPromptFile { .. }
            | ClaudeError::AppendSystemPromptMissingValue { .. }
            | ClaudeError::SettingsLaunchArg { .. } => {
                (Class::ValidationError, false, ThreadDisposition::Reusable)
            }
            ClaudeError::McpRegistrationTimeout { .. } => {
                (Class::TransportError, true, ThreadDisposition::Reusable)
            }
            _ => (Class::TransportError, true, ThreadDisposition::Reusable),
        };
        if *error == ClaudeError::ConversationNotFound {
            self.native_exists = false;
        }
        let message = error.to_string();
        let failure = make_provider_failure(FailureInput {
            message: Some(&message),
            code: Some(error.code()),
            class: Some(class),
            retryable: Some(retryable),
            ..Default::default()
        });
        self.finish_turn(
            TurnStatus::Failed,
            Some(failure),
            None,
            disposition,
            prompt_dropped,
        );
    }

    /// Settles everything the turn left open, then reports its terminal.
    fn finish_turn(
        &mut self,
        status: TurnStatus,
        failure: Option<t3rs_contracts::OrchestrationV2ProviderFailure>,
        reason: Option<&str>,
        thread_disposition: ThreadDisposition,
        prompt_dropped: bool,
    ) {
        let Some(mut turn) = self.active.take() else {
            return;
        };
        self.requests.set_turn(None);
        self.requests.cancel_all();
        for steer in turn.steers.drain(..).filter(|steer| !steer.read) {
            self.emit(ClaudeEvent::SteerUpdated {
                message_id: steer.message_id,
                status: SteerStatus::Cancelled,
            });
        }
        let open_status = if status == TurnStatus::Failed {
            ItemStatus::Failed
        } else {
            ItemStatus::Interrupted
        };
        let mut open: Vec<ToolItem> = turn
            .tools
            .into_values()
            .filter(|item| item.status == ItemStatus::Running)
            .collect();
        open.sort_by(|left, right| left.id.cmp(&right.id));
        for mut item in open {
            // Work Claude moved to the background keeps running after the turn.
            if self
                .background
                .values()
                .any(|task| task.tool_use_id.as_deref() == Some(&item.id))
            {
                continue;
            }
            item.status = open_status;
            self.emit(ClaudeEvent::ToolUpdated {
                provider_turn_id: turn.id.clone(),
                item,
            });
        }
        if turn.compacting {
            self.emit(ClaudeEvent::CompactionUpdated {
                provider_turn_id: Some(turn.id.clone()),
                running: false,
            });
        }
        self.emit(ClaudeEvent::TurnTerminal {
            provider_turn_id: turn.id,
            run_ordinal: turn.ordinal,
            status,
            failure,
            reason: reason.map(str::to_owned),
            thread_disposition,
            prompt_dropped,
            occurred_at: self.now(),
        });
    }

    // ---- frames -----------------------------------------------------------------------------

    fn on_frame(&mut self, frame: Value) {
        let text = |key: &str| frame.get(key).and_then(Value::as_str);
        match (text("type").unwrap_or(""), text("subtype").unwrap_or("")) {
            ("system", "init") => {
                self.model = text("model").map(str::to_owned).or(self.model.take());
                self.version = text("claude_code_version")
                    .map(str::to_owned)
                    .or(self.version.take());
                self.note_permission_mode(&frame);
                let status = if self.active.is_some() {
                    SessionStatus::Running
                } else {
                    SessionStatus::Ready
                };
                self.emit_session(status, None, None);
            }
            ("system", "task_started") => self.on_task_started(&frame),
            ("system", "task_notification") => self.on_task_ended(&frame),
            ("system", "api_retry") => self.on_api_retry(&frame),
            ("system", "compact_boundary") => self.on_compaction(false),
            ("system", "status") => {
                self.note_permission_mode(&frame);
                if text("status") == Some("compacting") {
                    self.on_compaction(true);
                } else if self.active.as_ref().is_some_and(|turn| turn.compacting) {
                    self.on_compaction(false);
                }
            }
            ("stream_event", _) => self.on_stream_event(&frame),
            ("assistant", _) => self.on_assistant(&frame),
            ("user", _) => self.on_user(&frame),
            ("rate_limit_event", _) => self.on_rate_limit(&frame),
            ("prompt_suggestion", _) => {
                if let Some(text) = text("suggestion").filter(|text| !text.is_empty()) {
                    self.emit(ClaudeEvent::PromptSuggestion {
                        text: text.to_owned(),
                    });
                }
            }
            ("result", _) => self.on_result(&frame),
            _ => {}
        }
    }

    fn note_permission_mode(&mut self, frame: &Value) {
        let mode = frame
            .get("permissionMode")
            .and_then(Value::as_str)
            .and_then(PermissionMode::parse);
        if let (Some(live), Some(mode)) = (&mut self.live, mode) {
            live.permission_mode = mode;
            self.requests.set_policy(mode, self.managed_ceiling);
        }
    }

    fn parent(frame: &Value) -> Option<String> {
        frame
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn on_stream_event(&mut self, frame: &Value) {
        let Some(turn) = &self.active else { return };
        let Some(delta) = frame
            .get("event")
            .filter(|event| event["type"] == "content_block_delta")
            .map(|event| &event["delta"])
        else {
            return;
        };
        let (reasoning, text) = match delta.get("type").and_then(Value::as_str) {
            Some("text_delta") => (false, delta.get("text")),
            Some("thinking_delta") => (true, delta.get("thinking")),
            _ => return,
        };
        if let Some(text) = text.and_then(Value::as_str).filter(|text| !text.is_empty()) {
            self.emit(ClaudeEvent::MessageDelta {
                provider_turn_id: turn.id.clone(),
                reasoning,
                text: text.to_owned(),
                parent_tool_use_id: Self::parent(frame),
            });
        }
    }

    fn on_assistant(&mut self, frame: &Value) {
        let Some(turn) = &mut self.active else { return };
        let turn_id = turn.id.clone();
        // An API failure arrives as an assistant frame naming it; the result that follows can
        // then report plain success.
        if let Some(error) = frame.get("error").and_then(Value::as_str) {
            turn.failure_hint = Some(error.to_owned());
        }
        let parent = Self::parent(frame);
        let message = &frame["message"];
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut events = Vec::new();
        for (index, block) in message
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let (reasoning, key) = match block.get("type").and_then(Value::as_str) {
                Some("text") => (false, "text"),
                Some("thinking") => (true, "thinking"),
                Some("tool_use") => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                    if name == "TodoWrite" {
                        events.push(ClaudeEvent::PlanUpdated {
                            provider_turn_id: turn_id.clone(),
                            steps: todo_steps(&input),
                        });
                    }
                    let item = ToolItem {
                        id: id.clone(),
                        item_type: classify_native_tool(&name).item_type.as_str(),
                        summary: summarize_tool_request(&name, &input),
                        tool_name: name,
                        input,
                        status: ItemStatus::Running,
                        output: None,
                        parent_tool_use_id: parent.clone(),
                    };
                    turn.tools.insert(id, item.clone());
                    events.push(ClaudeEvent::ToolUpdated {
                        provider_turn_id: turn_id.clone(),
                        item,
                    });
                    continue;
                }
                _ => continue,
            };
            let Some(text) = block
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            else {
                continue;
            };
            events.push(ClaudeEvent::MessageUpdated {
                provider_turn_id: turn_id.clone(),
                message_id: format!("{message_id}:{index}"),
                reasoning,
                text: text.to_owned(),
                parent_tool_use_id: parent.clone(),
            });
        }
        for event in events {
            self.emit(event);
        }
    }

    fn on_user(&mut self, frame: &Value) {
        let Some(turn) = &mut self.active else { return };
        let turn_id = turn.id.clone();
        let mut events = Vec::new();
        if frame.get("isReplay").and_then(Value::as_bool) == Some(true) {
            let uuid = frame.get("uuid").and_then(Value::as_str).unwrap_or("");
            if uuid == turn.prompt_uuid {
                self.echo_mode = PromptEchoMode::Echoes;
            } else if let Some(steer) = turn
                .steers
                .iter_mut()
                .find(|steer| steer.uuid == uuid && !steer.read)
            {
                steer.read = true;
                events.push(ClaudeEvent::SteerUpdated {
                    message_id: steer.message_id.clone(),
                    status: SteerStatus::Completed,
                });
            }
        }
        let mut task_list = None;
        for block in frame["message"]
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
            if !is_tool_result_block(kind) {
                continue;
            }
            let Some(item) = block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .and_then(|id| turn.tools.get_mut(id))
            else {
                continue;
            };
            let failed = is_tool_result_error(block);
            item.status = if failed {
                ItemStatus::Failed
            } else {
                ItemStatus::Completed
            };
            item.output = Some(tool_result_text(
                block.get("content").unwrap_or(&Value::Null),
            ));
            if !failed && TASK_TOOL_NAMES.contains(&item.tool_name.as_str()) {
                // The structured result rides beside the content block.
                let result = frame
                    .get("tool_use_result")
                    .cloned()
                    .unwrap_or_else(|| json!(item.output));
                task_list = self
                    .tasks
                    .apply_tool(&item.tool_name, &item.input, &result)
                    .or(task_list);
            }
            events.push(ClaudeEvent::ToolUpdated {
                provider_turn_id: turn_id.clone(),
                item: item.clone(),
            });
        }
        if let Some(tasks) = task_list {
            events.push(ClaudeEvent::PlanUpdated {
                provider_turn_id: turn_id,
                steps: tasks.steps(),
            });
            self.tasks = tasks;
        }
        for event in events {
            self.emit(event);
        }
    }

    fn emit_background(&self) {
        self.emit(ClaudeEvent::BackgroundWorkUpdated {
            pending: !self.background.is_empty(),
            tasks: self.background.values().cloned().collect(),
        });
    }

    fn on_task_started(&mut self, frame: &Value) {
        let text = |key: &str| frame.get(key).and_then(Value::as_str).map(str::to_owned);
        let Some(task_id) = text("task_id") else {
            return;
        };
        let tool_use_id = text("tool_use_id");
        let command = tool_use_id
            .as_deref()
            .and_then(|id| self.active.as_ref()?.tools.get(id))
            .and_then(|item| item.input.get("command"))
            .and_then(Value::as_str);
        let task = BackgroundTask {
            task_id: task_id.clone(),
            description: text("description").unwrap_or_default(),
            task_type: text("task_type"),
            is_timer: is_sleep_timer(command),
            tool_use_id,
        };
        self.background.insert(task_id, task);
        self.emit_background();
    }

    fn on_task_ended(&mut self, frame: &Value) {
        let Some(task_id) = frame.get("task_id").and_then(Value::as_str) else {
            return;
        };
        if self.background.remove(task_id).is_some() {
            self.emit_background();
        }
    }

    fn on_api_retry(&mut self, frame: &Value) {
        let Some(turn) = &self.active else { return };
        let number = |key: &str| {
            frame
                .get(key)
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .trunc()
        };
        let failure = provider_failure_from_api_retry(
            frame
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown"),
            frame.get("error_status").and_then(Value::as_f64),
        );
        self.emit(ClaudeEvent::RetryUpdated {
            provider_turn_id: turn.id.clone(),
            retry: OrchestrationV2ProviderRetry {
                attempt: number("attempt").max(1.0) as u64,
                max_attempts: Some(number("max_retries").max(1.0) as u64),
                retry_delay_ms: Some(number("retry_delay_ms").max(0.0) as u64),
            },
            failure,
        });
    }

    fn on_compaction(&mut self, running: bool) {
        let turn_id = self.active.as_mut().map(|turn| {
            turn.compacting = running;
            turn.id.clone()
        });
        self.emit(ClaudeEvent::CompactionUpdated {
            provider_turn_id: turn_id,
            running,
        });
    }

    fn on_rate_limit(&mut self, frame: &Value) {
        let (Some(turn), Some(info)) = (&mut self.active, frame.get("rate_limit_info")) else {
            return;
        };
        let overage = |key: &str, values: &[&str]| {
            info.get(key)
                .and_then(Value::as_str)
                .is_some_and(|value| values.contains(&value))
        };
        let overage_allowed = overage("overageStatus", &["allowed", "allowed_warning"])
            || info.get("isUsingOverage").and_then(Value::as_bool) == Some(true)
            || info.get("overageInUse").and_then(Value::as_bool) == Some(true);
        if overage("status", &["rejected"]) && !overage_allowed {
            turn.usage_limited = true;
        }
    }

    fn on_result(&mut self, frame: &Value) {
        let result = ResultMessage::from_value(frame);
        let Some(turn) = &self.active else { return };
        let steer_uuids: Vec<String> = turn.steers.iter().map(|steer| steer.uuid.clone()).collect();
        // A result for a task wake-up or another prompt ends no turn of ours.
        if is_empty_task_notification_success(&result)
            || is_result_for_other_turn(&result, &turn.prompt_uuid, &steer_uuids, self.echo_mode)
        {
            return;
        }
        let hint = turn.failure_hint.clone();
        let mut status = terminal_status_from_result(&result, hint.as_deref());
        let failure = (status == TurnStatus::Failed && !turn.interrupt_requested)
            .then(|| {
                provider_failure_from_result(
                    &result,
                    self.config.clock.now(),
                    hint.as_deref(),
                    turn.usage_limited,
                )
            })
            .flatten();
        // A stop the user asked for is an interruption however Claude words its result.
        if turn.interrupt_requested && status != TurnStatus::Completed {
            status = TurnStatus::Interrupted;
        } else if status == TurnStatus::Failed && failure.is_none() {
            status = TurnStatus::Completed;
        }
        let missing = is_conversation_not_found(&result);
        if missing {
            self.native_exists = false;
        }
        self.emit(ClaudeEvent::TurnUpdated {
            provider_turn_id: turn.id.clone(),
            status: status.clone(),
            occurred_at: self.now(),
            native_thread_id: result.session_id.clone(),
            usage: result.usage.clone(),
        });
        let disposition = if missing {
            ThreadDisposition::Broken
        } else {
            ThreadDisposition::Reusable
        };
        self.finish_turn(status, failure, None, disposition, false);
        self.emit_session(SessionStatus::Ready, None, None);
    }
}
