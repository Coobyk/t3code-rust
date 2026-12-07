//! One live Claude Code query: the process, its control requests and its message stream.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

use crate::error::{process_exit_guidance, ClaudeError, StartupPhase, CLAUDE_ROOT_REFUSAL};
use crate::options::QueryOptions;
use crate::policy::PermissionMode;
use crate::protocol::{cli_arguments, decode_line, initialize_request, Incoming, Outgoing};
use crate::transport::{SpawnSpec, Spawner, Transport, TransportError};

/// Claude Code's answer to a --resume whose session store is gone, as a result error and on stderr.
pub const CLAUDE_CONVERSATION_NOT_FOUND: &str = "No conversation found with session ID:";

#[derive(Debug, Clone, Copy)]
pub struct QueryTimeouts {
    /// Boot takes about a minute on a heavily oversubscribed host, so it gets a long deadline.
    pub boot: Duration,
    /// The CLI waits up to 30 s per MCP server.
    pub mcp_registration: Duration,
}

impl Default for QueryTimeouts {
    fn default() -> Self {
        Self {
            boot: Duration::from_secs(5 * 60),
            mcp_registration: Duration::from_secs(90),
        }
    }
}

/// Answers the requests Claude Code sends to its host.
#[async_trait]
pub trait ControlHandler: Send + Sync {
    /// `Ok` is the response body; `Err` is the error text Claude is given. The future is
    /// dropped if Claude withdraws the request.
    async fn handle(&self, subtype: &str, request: Value) -> Result<Value, String>;
}

/// What a query yields besides answers to control requests.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryEvent {
    Message(Value),
    /// The CLI's output ended. `Ok` is a clean exit after a close; nothing follows either way.
    Ended(Result<(), ClaudeError>),
}

enum Command {
    Send(Outgoing),
    Request {
        request: Value,
        reply: oneshot::Sender<Result<Value, ClaudeError>>,
    },
    Close {
        reply: oneshot::Sender<()>,
    },
}

/// A cloneable handle; the query closes when [`Query::close`] is called or the process exits.
#[derive(Clone)]
pub struct Query {
    commands: mpsc::UnboundedSender<Command>,
    initialization: Arc<Value>,
    session_id: Arc<str>,
    /// Servers `mcp_set_servers` could not register, by name only.
    failed_mcp_servers: Arc<Vec<String>>,
}

struct Actor {
    transport: Box<dyn Transport>,
    commands: mpsc::UnboundedReceiver<Command>,
    /// Answers to Claude's requests. Kept apart from `commands` so that channel closes once
    /// every [`Query`] handle is dropped, which stops the process.
    answers: mpsc::UnboundedReceiver<Outgoing>,
    loopback: mpsc::UnboundedSender<Outgoing>,
    events: mpsc::UnboundedSender<QueryEvent>,
    handler: Arc<dyn ControlHandler>,
    pending: HashMap<String, oneshot::Sender<Result<Value, ClaudeError>>>,
    inbound: HashMap<String, AbortHandle>,
    next_request: u64,
    /// Whether the CLI has produced any frame; before that its stderr explains a failed start.
    answered: bool,
    conversation_missing: bool,
    closing: Option<oneshot::Sender<()>>,
}

impl Actor {
    async fn run(mut self) {
        let outcome = loop {
            tokio::select! {
                command = self.commands.recv() => match command {
                    Some(Command::Send(frame)) => {
                        if self.transport.send(&frame.encode()).await.is_err() {
                            break self.finish().await;
                        }
                    }
                    Some(Command::Request { request, reply }) => {
                        self.next_request += 1;
                        let request_id = format!("t3-{}", self.next_request);
                        let frame = Outgoing::ControlRequest { request_id: request_id.clone(), request };
                        match self.transport.send(&frame.encode()).await {
                            Ok(()) => {
                                self.pending.insert(request_id, reply);
                            }
                            Err(_) => {
                                let _ = reply.send(Err(ClaudeError::SessionStopped));
                                break self.finish().await;
                            }
                        }
                    }
                    Some(Command::Close { reply }) => {
                        self.closing = Some(reply);
                        break self.finish().await;
                    }
                    // Every handle is gone: nothing can use the process any more.
                    None => break self.finish().await,
                },
                Some(frame) = self.answers.recv() => {
                    let (Outgoing::ControlSuccess { request_id, .. } | Outgoing::ControlError { request_id, .. }) = &frame else {
                        continue;
                    };
                    // A withdrawn request gets no answer.
                    if self.inbound.remove(request_id).is_none() {
                        continue;
                    }
                    if self.transport.send(&frame.encode()).await.is_err() {
                        break self.finish().await;
                    }
                }
                line = self.transport.recv() => match line {
                    Ok(Some(line)) => {
                        if let Err(error) = self.incoming(&line) {
                            let _ = self.finish().await;
                            break Err(error);
                        }
                    }
                    Ok(None) => break self.finish().await,
                    Err(TransportError::Frame(error)) => {
                        let _ = self.finish().await;
                        break Err(ClaudeError::Protocol { detail: format!("{error:?}") });
                    }
                    Err(_) => break self.finish().await,
                },
            }
        };
        for (_, handle) in self.inbound.drain() {
            handle.abort();
        }
        for (_, reply) in self.pending.drain() {
            let _ = reply.send(Err(ClaudeError::SessionStopped));
        }
        let _ = self.events.send(QueryEvent::Ended(outcome));
        if let Some(reply) = self.closing.take() {
            let _ = reply.send(());
        }
    }

    fn incoming(&mut self, line: &str) -> Result<(), ClaudeError> {
        let frame = match decode_line(line) {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(()),
            // The CLI prints the odd non-JSON diagnostic line; it is not part of the protocol.
            Err(crate::protocol::DecodeError::NotJson) => return Ok(()),
            Err(error) => {
                return Err(ClaudeError::Protocol {
                    detail: format!("{error:?}"),
                })
            }
        };
        if !self.answered {
            self.answered = true;
            self.transport.discard_stderr();
        }
        match frame {
            Incoming::ControlResponse { request_id, result } => {
                if let Some(reply) = self.pending.remove(&request_id) {
                    // Claude's error text can echo request payloads, so it stays in `detail`.
                    let _ =
                        reply.send(result.map_err(|detail| ClaudeError::query("control", detail)));
                }
            }
            Incoming::ControlRequest {
                request_id,
                subtype,
                request,
            } => {
                let handler = Arc::clone(&self.handler);
                let loopback = self.loopback.clone();
                let id = request_id.clone();
                let task = tokio::spawn(async move {
                    let frame = match handler.handle(&subtype, request).await {
                        Ok(response) => Outgoing::ControlSuccess {
                            request_id: id,
                            response,
                        },
                        Err(error) => Outgoing::ControlError {
                            request_id: id,
                            error,
                        },
                    };
                    let _ = loopback.send(frame);
                });
                self.inbound.insert(request_id, task.abort_handle());
            }
            Incoming::ControlCancel { request_id } => {
                if let Some(handle) = self.inbound.remove(&request_id) {
                    handle.abort();
                }
            }
            Incoming::Message { kind, frame } => {
                if kind == "result"
                    && crate::result::is_conversation_not_found(
                        &crate::result::ResultMessage::from_value(&frame),
                    )
                {
                    self.conversation_missing = true;
                }
                let _ = self.events.send(QueryEvent::Message(frame));
            }
        }
        Ok(())
    }

    /// Stops the process and turns its exit into the query's outcome.
    async fn finish(&mut self) -> Result<(), ClaudeError> {
        let exit = self.transport.shutdown().await;
        let stderr = self.transport.stderr_tail();
        if !self.answered && stderr.contains(CLAUDE_ROOT_REFUSAL) {
            return Err(ClaudeError::RootRefusal);
        }
        if self.conversation_missing
            || (!self.answered && stderr.contains(CLAUDE_CONVERSATION_NOT_FOUND))
        {
            return Err(ClaudeError::ConversationNotFound);
        }
        if self.closing.is_some() {
            return Ok(());
        }
        match exit.describe() {
            Some((status, code)) if !self.answered => {
                // The turn failure omits this output, so the log is the only place it is kept.
                tracing::warn!(status = %status, stderr = %stderr, "claude start-up exit");
                Err(ClaudeError::StartupExit {
                    status,
                    guidance: process_exit_guidance(&stderr).to_owned(),
                    code: code.to_owned(),
                })
            }
            Some((status, _)) => Err(ClaudeError::query("messages", status)),
            None if self.answered => Ok(()),
            None => Err(ClaudeError::query(
                "messages",
                "Claude Code exited before it started.",
            )),
        }
    }
}

/// What [`Query::open`] needs beyond the options.
pub struct QueryOpen {
    pub spawner: Arc<dyn Spawner>,
    pub handler: Arc<dyn ControlHandler>,
    pub options: QueryOptions,
    /// The executable used when the options name none.
    pub default_command: String,
    pub timeouts: QueryTimeouts,
}

impl Query {
    /// Starts Claude Code, initializes it and registers its MCP servers.
    ///
    /// A failed open stops the process before returning, so a retry never races the old CLI
    /// for the prompt.
    pub async fn open(
        input: QueryOpen,
    ) -> Result<(Query, mpsc::UnboundedReceiver<QueryEvent>), ClaudeError> {
        let options = input.options;
        let spec = SpawnSpec {
            command: options.binary_path.clone().unwrap_or(input.default_command),
            args: cli_arguments(&options),
            cwd: options.cwd.clone(),
            env: options.environment.clone(),
        };
        let transport = input
            .spawner
            .spawn(spec)
            .await
            .map_err(|error| ClaudeError::query("query", format!("{error:?}")))?;
        let (commands_tx, commands) = mpsc::unbounded_channel();
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let (loopback, answers) = mpsc::unbounded_channel();
        let actor = Actor {
            transport,
            commands,
            answers,
            loopback,
            events: events_tx,
            handler: input.handler,
            pending: HashMap::new(),
            inbound: HashMap::new(),
            next_request: 0,
            answered: false,
            conversation_missing: false,
            closing: None,
        };
        tokio::spawn(actor.run());
        let mut query = Query {
            commands: commands_tx,
            initialization: Arc::new(Value::Null),
            session_id: Arc::from(
                options
                    .session_id
                    .as_deref()
                    .or(options.resume.as_deref())
                    .unwrap_or(""),
            ),
            failed_mcp_servers: Arc::new(Vec::new()),
        };

        let boot = tokio::time::timeout(
            input.timeouts.boot,
            query.request_raw(initialize_request(&options)),
        )
        .await;
        let initialization = match boot {
            Ok(Ok(value)) => value,
            Ok(Err(_)) => {
                // The process ended first; its exit says why.
                query.close().await;
                return Err(Self::startup_failure(&mut events));
            }
            Err(_) => {
                tracing::warn!(phase = "initialize", "claude mcp registration timeout");
                query.close().await;
                return Err(ClaudeError::McpRegistrationTimeout {
                    phase: StartupPhase::Initialize,
                });
            }
        };
        query.initialization = Arc::new(initialization);

        if let Some(servers) = &options.mcp_servers {
            // Credentials go over stdin, never argv. Errors and mcp_status can echo headers,
            // so only server names are kept.
            let request = json!({ "subtype": "mcp_set_servers", "servers": servers });
            match tokio::time::timeout(input.timeouts.mcp_registration, query.request_raw(request))
                .await
            {
                Ok(Ok(result)) => {
                    let failed: Vec<String> = result
                        .get("errors")
                        .and_then(Value::as_object)
                        .map(|errors| errors.keys().cloned().collect())
                        .unwrap_or_default();
                    query.failed_mcp_servers = Arc::new(failed);
                }
                Ok(Err(ClaudeError::SessionStopped)) => {
                    query.close().await;
                    return Err(Self::startup_failure(&mut events));
                }
                Ok(Err(_)) => {
                    query.failed_mcp_servers = Arc::new(servers.keys().cloned().collect())
                }
                Err(_) => {
                    tracing::warn!(phase = "setMcpServers", "claude mcp registration timeout");
                    query.close().await;
                    return Err(ClaudeError::McpRegistrationTimeout {
                        phase: StartupPhase::SetMcpServers,
                    });
                }
            }
            if !query.failed_mcp_servers.is_empty() {
                tracing::warn!(servers = ?query.failed_mcp_servers, "claude mcp servers unavailable");
            }
        }
        Ok((query, events))
    }

    fn startup_failure(events: &mut mpsc::UnboundedReceiver<QueryEvent>) -> ClaudeError {
        while let Ok(event) = events.try_recv() {
            if let QueryEvent::Ended(Err(error)) = event {
                return error;
            }
        }
        ClaudeError::query("initialize", "Claude Code ended before it initialized.")
    }

    /// What Claude reported at start-up: commands, models, account and the like.
    pub fn initialization(&self) -> &Value {
        &self.initialization
    }

    pub fn failed_mcp_servers(&self) -> &[String] {
        &self.failed_mcp_servers
    }

    async fn request_raw(&self, request: Value) -> Result<Value, ClaudeError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(Command::Request { request, reply })
            .map_err(|_| ClaudeError::SessionStopped)?;
        response.await.map_err(|_| ClaudeError::SessionStopped)?
    }

    async fn request(&self, method: &str, request: Value) -> Result<Value, ClaudeError> {
        self.request_raw(request)
            .await
            .map_err(|error| match error {
                ClaudeError::Query { detail, .. } => ClaudeError::query(method, detail),
                other => other,
            })
    }

    /// Offers a user message. `priority` "now" interrupts the model's current step to read it.
    pub fn offer(
        &self,
        uuid: &str,
        content: Value,
        priority: Option<&'static str>,
    ) -> Result<(), ClaudeError> {
        self.commands
            .send(Command::Send(Outgoing::User {
                uuid: uuid.to_owned(),
                content,
                session_id: self.session_id.to_string(),
                priority,
            }))
            .map_err(|_| ClaudeError::SessionStopped)
    }

    pub async fn set_model(&self, model: &str) -> Result<(), ClaudeError> {
        self.request(
            "setModel",
            json!({ "subtype": "set_model", "model": model }),
        )
        .await
        .map(drop)
    }

    pub async fn apply_flag_settings(&self, settings: Value) -> Result<(), ClaudeError> {
        self.request(
            "applyFlagSettings",
            json!({ "subtype": "apply_flag_settings", "settings": settings }),
        )
        .await
        .map(drop)
    }

    pub async fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), ClaudeError> {
        self.request(
            "setPermissionMode",
            json!({ "subtype": "set_permission_mode", "mode": mode.as_str() }),
        )
        .await
        .map(drop)
    }

    pub async fn rename_session(&self, title: &str) -> Result<(), ClaudeError> {
        self.request(
            "renameSession",
            json!({ "subtype": "rename_session", "title": title, "source": "host" }),
        )
        .await
        .map(drop)
    }

    pub async fn stop_task(&self, task_id: &str) -> Result<(), ClaudeError> {
        self.request(
            "stopTask",
            json!({ "subtype": "stop_task", "task_id": task_id }),
        )
        .await
        .map(drop)
    }

    /// Moves foreground work to the background; with a tool call id, only that call's.
    pub async fn background_tasks(&self, tool_use_id: Option<&str>) -> Result<bool, ClaudeError> {
        let mut request = json!({ "subtype": "background_tasks" });
        if let Some(id) = tool_use_id {
            request["tool_use_id"] = json!(id);
        }
        let reply = self.request("backgroundTasks", request).await?;
        Ok(reply
            .get("backgrounded")
            .and_then(Value::as_bool)
            .unwrap_or(true))
    }

    pub async fn mcp_server_status(&self) -> Result<Vec<Value>, ClaudeError> {
        let reply = self
            .request("mcpServerStatus", json!({ "subtype": "mcp_status" }))
            .await?;
        Ok(reply
            .get("mcpServers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn read_mcp_resource(
        &self,
        server: &str,
        uri: &str,
    ) -> Result<Vec<Value>, ClaudeError> {
        let reply = self
            .request(
                "readMcpResource",
                json!({ "subtype": "mcp_read_resource", "serverName": server, "uri": uri }),
            )
            .await?;
        Ok(reply
            .get("contents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Starts an MCP server's sign-in; the URL the user must open, if one is needed.
    pub async fn mcp_authenticate(&self, server: &str) -> Result<Option<String>, ClaudeError> {
        let reply = self
            .request(
                "mcpAuthenticate",
                json!({ "subtype": "mcp_authenticate", "serverName": server }),
            )
            .await?;
        let needs_user = reply.get("requiresUserAction").and_then(Value::as_bool) == Some(true);
        Ok(reply
            .get("authUrl")
            .and_then(Value::as_str)
            .filter(|_| needs_user)
            .map(str::to_owned))
    }

    pub async fn mcp_submit_oauth_callback_url(
        &self,
        server: &str,
        callback_url: &str,
    ) -> Result<(), ClaudeError> {
        self.request(
            "mcpSubmitOAuthCallbackUrl",
            json!({ "subtype": "mcp_oauth_callback_url", "serverName": server, "callbackUrl": callback_url }),
        )
        .await
        .map(drop)
    }

    pub async fn reconnect_mcp_server(&self, server: &str) -> Result<(), ClaudeError> {
        self.request(
            "reconnectMcpServer",
            json!({ "subtype": "mcp_reconnect", "serverName": server }),
        )
        .await
        .map(drop)
    }

    /// Calls an MCP tool on the app's behalf; the result is kept out of the model's context.
    pub async fn call_mcp_tool(
        &self,
        tool: &str,
        arguments: Map<String, Value>,
    ) -> Result<Value, ClaudeError> {
        self.request(
            "callMcpTool",
            json!({ "subtype": "mcp_call", "tool": tool, "arguments": arguments, "result_not_for_model": true }),
        )
        .await
    }

    /// The permission rules in effect. Fails when Claude skipped a settings file it could not
    /// parse, because that file's rules are then missing from the list.
    pub async fn list_permission_rules(&self) -> Result<Vec<PermissionRule>, ClaudeError> {
        let method = "listPermissionRules";
        let reply = self
            .request(method, json!({ "subtype": "list_permission_rules" }))
            .await?;
        let state = reply
            .get("state")
            .ok_or_else(|| ClaudeError::query(method, "missing state"))?;
        let skipped = state
            .get("errors")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if skipped > 0 {
            return Err(ClaudeError::query(
                method,
                format!("Claude skipped {skipped} settings file(s)"),
            ));
        }
        let rules = state
            .get("rules")
            .and_then(Value::as_array)
            .ok_or_else(|| ClaudeError::query(method, "missing rules"))?;
        rules
            .iter()
            .map(|rule| {
                let behavior = match rule.get("behavior").and_then(Value::as_str) {
                    Some("allow") => RuleBehavior::Allow,
                    Some("deny") => RuleBehavior::Deny,
                    Some("ask") => RuleBehavior::Ask,
                    _ => return Err(ClaudeError::query(method, "unknown rule behavior")),
                };
                let text = rule
                    .get("rule")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ClaudeError::query(method, "rule without text"))?;
                Ok(PermissionRule {
                    behavior,
                    rule: text.to_owned(),
                    not_in_effect: rule.get("notInEffect").and_then(Value::as_bool) == Some(true),
                })
            })
            .collect()
    }

    pub async fn interrupt(&self) -> Result<(), ClaudeError> {
        self.request("interrupt", json!({ "subtype": "interrupt" }))
            .await
            .map(drop)
    }

    /// Stops the process and waits until it and its process group are gone.
    pub async fn close(&self) {
        let (reply, done) = oneshot::channel();
        if self.commands.send(Command::Close { reply }).is_ok() {
            let _ = done.await;
        }
    }

    pub fn is_closed(&self) -> bool {
        self.commands.is_closed()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleBehavior {
    Allow,
    Deny,
    Ask,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRule {
    pub behavior: RuleBehavior,
    pub rule: String,
    pub not_in_effect: bool,
}
