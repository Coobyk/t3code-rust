//! What the user can do. Each action changes state and queues host commands; none blocks.

use serde_json::{json, Value};

use rune::TextEdit;

use super::host::HostCommand;
use super::state::{AppState, Queued};
use crate::composer::dispatch::{
    compaction_blocks_steering, local_command, resolve_dispatch_mode, wire_dispatch, DispatchMode,
    LocalCommand, RunMessage,
};
use crate::composer::drafts::{DraftTarget, DraftThread, ThreadRef};
use crate::composer::trigger::is_compact_command;
use crate::connection::Event;
use crate::requests::pending::{
    approvals_to_decline, pending_requests, ApprovalDecision, PendingRequests,
};
use crate::requests::pending_input::{
    build_answers, set_custom_answer, toggle_option, Answer, Question,
};
use crate::routes::ThreadRoute;
use crate::sync::row;

const ACTIVE_RUN_STATUSES: [&str; 4] = ["preparing", "starting", "running", "waiting"];

impl AppState {
    /// The requests the open thread is waiting on.
    pub fn pending(&self) -> PendingRequests {
        self.route_thread()
            .and_then(|thread| {
                self.thread_state(&thread)?
                    .projection
                    .as_ref()
                    .map(pending_requests)
            })
            .unwrap_or_default()
    }

    /// Whether the open thread has a turn in progress.
    pub fn running(&self) -> bool {
        let Some(thread) = self.route_thread() else {
            return false;
        };
        let Some(environment) = self.environment(&thread.environment_id) else {
            return false;
        };
        match environment.thread_row(&thread.thread_id) {
            Some(shell_row) => {
                !row::is_nullish(shell_row, "activeRunId")
                    || row::str_field(shell_row, "status")
                        .is_some_and(|s| ACTIVE_RUN_STATUSES.contains(&s))
            }
            None => false,
        }
    }

    fn can_steer(&self, thread: &ThreadRef) -> bool {
        let Some(environment) = self.environment(&thread.environment_id) else {
            return true;
        };
        let Some(projection) = environment
            .threads
            .get(&thread.thread_id)
            .and_then(|t| t.projection.as_ref())
        else {
            return true;
        };
        let active_run_id = environment
            .thread_row(&thread.thread_id)
            .and_then(|shell_row| row::str_field(shell_row, "activeRunId"));
        let run =
            active_run_id.and_then(|id| projection.runs.iter().find(|run| row::id(run) == id));
        let message = run
            .and_then(|run| row::str_field(run, "userMessageId"))
            .and_then(|id| {
                projection
                    .messages
                    .iter()
                    .find(|message| row::id(message) == id)
            });
        let run_message = message.map(|message| RunMessage {
            text: row::str_field(message, "text").unwrap_or(""),
            attachments: message
                .get("attachments")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        });
        let compact_command_is_active =
            run_message.is_some_and(|m| m.attachments == 0 && is_compact_command(m.text));
        let compaction_running = projection.turn_items.iter().any(|item| {
            row::str_field(item, "type") == Some("compaction")
                && row::str_field(item, "status") == Some("running")
        });
        !compaction_blocks_steering(
            compact_command_is_active,
            compaction_running,
            environment.steers_during_compaction,
            run.is_some(),
            run_message,
        )
    }

    /// How the next send will reach the open thread.
    pub fn dispatch_mode(&self) -> DispatchMode {
        let Some(thread) = self.route_thread() else {
            return DispatchMode::Auto;
        };
        let running = self.running();
        // An explicit /compact waits its turn rather than steering the active one.
        if running && is_compact_command(&self.composer.text) {
            return DispatchMode::Queue;
        }
        resolve_dispatch_mode(
            running,
            self.alternate_send,
            self.active_turn_default,
            self.can_steer(&thread),
        )
    }

    pub fn new_thread(&mut self, environment_id: &str, project_id: &str) {
        let draft_id = self.ids.next("draft");
        let thread_id = self.ids.next("thread");
        self.drafts.create_draft_thread(
            &draft_id,
            DraftThread {
                environment_id: environment_id.to_owned(),
                thread_id,
                project_id: project_id.to_owned(),
                created_at: self.now_ms,
                promoted_to: None,
            },
        );
        self.open(ThreadRoute::Draft { draft_id });
    }

    fn queue(&mut self, thread: &ThreadRef, is_creation: bool, command: Value, queued: Queued) {
        let command_id = command["commandId"].as_str().unwrap_or_default().to_owned();
        self.outbox.push(
            command_id,
            thread.thread_id.clone(),
            is_creation,
            Queued { command, ..queued },
        );
        self.pump_outbox();
    }

    fn plain(environment_id: &str) -> Queued {
        Queued {
            environment_id: environment_id.to_owned(),
            command: Value::Null,
            draft: None,
            promotes: None,
        }
    }

    /// Sends the composer's text: runs a local command, creates the thread a draft
    /// stands for, or dispatches a message to the open thread.
    pub fn send(&mut self) {
        let Some(target) = self.draft_target() else {
            return;
        };
        let text = self.composer.text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        let (environment_id, thread, project_id) = match &target {
            DraftTarget::Thread(thread) => (thread.environment_id.clone(), thread.clone(), None),
            DraftTarget::Draft(draft_id) => {
                let Some(draft) = self.drafts.draft_thread(draft_id) else {
                    return;
                };
                let thread = ThreadRef {
                    environment_id: draft.environment_id.clone(),
                    thread_id: draft.thread_id.clone(),
                };
                (
                    draft.environment_id.clone(),
                    thread,
                    Some(draft.project_id.clone()),
                )
            }
        };
        let Some(environment) = self.environment(&environment_id) else {
            return;
        };
        if let Some(command) = local_command(&text, true, environment.local_commands) {
            self.run_local(command, &thread);
            self.clear_composer(&target);
            return;
        }
        // Read before the composer clears: /compact in the text forces the queue.
        let mode = self.dispatch_mode();
        let model_selection = environment.default_model_selection.clone();
        let creating = matches!(&target, DraftTarget::Draft(id) if !self.drafts.is_promoting(id));
        if mode == DispatchMode::Steer || mode == DispatchMode::Restart {
            // A redirect replaces what the agent was asking; an approval left pending
            // would block it.
            let pending = self.pending();
            for request_id in approvals_to_decline(&pending.approvals) {
                self.respond(request_id, ApprovalDecision::Decline, None);
            }
        }
        self.save_composer();
        let draft = self
            .drafts
            .take_for_send(&target)
            .map(|draft| (target.clone(), draft));
        let command_id = self.ids.next("command");
        let message_id = self.ids.next("message");
        let fresh_context = std::mem::take(&mut self.fresh_session_armed);
        if creating {
            let DraftTarget::Draft(draft_id) = &target else {
                unreachable!("creating is a draft")
            };
            self.drafts.mark_promoting(draft_id);
            let title: String = text.lines().next().unwrap_or("").chars().take(80).collect();
            let command = json!({
                "type": "thread.create",
                "commandId": command_id,
                "threadId": thread.thread_id,
                "projectId": project_id,
                "title": title,
                "modelSelection": model_selection,
                "runtimeMode": "full-access",
                "interactionMode": "default",
                "branch": null,
                "worktreePath": null,
                "createdBy": "user",
                "creationSource": "web",
                "initialMessage": {"messageId": message_id, "text": text, "attachments": []},
            });
            let queued = Queued {
                draft,
                promotes: Some(draft_id.clone()),
                ..Self::plain(&environment_id)
            };
            self.queue(&thread, true, command, queued);
        } else {
            let wire = wire_dispatch(mode);
            let mut command = json!({
                "type": "message.dispatch",
                "commandId": command_id,
                "threadId": thread.thread_id,
                "messageId": message_id,
                "text": text,
                "attachments": [],
                "createdBy": "user",
                "creationSource": "web",
                "dispatchMode": wire.dispatch_mode,
            });
            if let Some(intent) = wire.delivery_intent {
                command["deliveryIntent"] = json!(intent);
            }
            if fresh_context {
                command["freshContext"] = json!(true);
            }
            self.queue(
                &thread,
                false,
                command,
                Queued {
                    draft,
                    ..Self::plain(&environment_id)
                },
            );
        }
        self.composer = TextEdit::default();
        self.composer.focused = true;
        self.alternate_send = false;
    }

    fn clear_composer(&mut self, target: &DraftTarget) {
        self.drafts.set_prompt(target, "", self.now_ms);
        self.composer = TextEdit::default();
        self.composer.focused = true;
    }

    fn run_local(&mut self, command: LocalCommand, thread: &ThreadRef) {
        let environment_id = thread.environment_id.clone();
        let thread_id = thread.thread_id.clone();
        match command {
            LocalCommand::FreshSession => self.fresh_session_armed = true,
            LocalCommand::SideChat { prompt } => self.host.push(HostCommand::OpenSideChat {
                environment_id,
                thread_id,
                prompt,
            }),
            LocalCommand::UsageLimits => self
                .host
                .push(HostCommand::ShowUsageLimits { environment_id }),
            LocalCommand::CodexFeedback { reason } => {
                self.host.push(HostCommand::SendProviderFeedback {
                    environment_id,
                    thread_id,
                    reason,
                })
            }
        }
    }

    /// Answers an approval.
    pub fn respond(
        &mut self,
        request_id: &str,
        decision: ApprovalDecision,
        feedback: Option<&str>,
    ) {
        let Some(thread) = self.route_thread() else {
            return;
        };
        let mut command = json!({
            "type": "runtime-request.respond",
            "commandId": self.ids.next("command"),
            "threadId": thread.thread_id,
            "requestId": request_id,
            "decision": decision.wire(),
        });
        if let Some(feedback) = feedback
            .map(str::trim)
            .filter(|feedback| !feedback.is_empty())
        {
            command["feedback"] = json!(feedback);
        }
        let queued = Self::plain(&thread.environment_id);
        self.queue(&thread, false, command, queued);
    }

    pub fn input_draft_key(request_id: &str, question_id: &str) -> String {
        format!("{request_id}:{question_id}")
    }

    pub fn toggle_answer(&mut self, request_id: &str, question: &Question, value: &str) {
        let key = Self::input_draft_key(request_id, &question.id);
        let next = toggle_option(question, self.input_drafts.get(&key), value);
        self.input_drafts.insert(key, next);
    }

    pub fn type_answer(&mut self, request_id: &str, question: &Question, text: &str) {
        let key = Self::input_draft_key(request_id, &question.id);
        let next = set_custom_answer(question, self.input_drafts.get(&key), text);
        self.input_drafts.insert(key, next);
    }

    fn answers(&self, request_id: &str, questions: &[Question]) -> Option<Value> {
        let drafts = questions
            .iter()
            .filter_map(|question| {
                let key = Self::input_draft_key(request_id, &question.id);
                Some((question.id.clone(), self.input_drafts.get(&key)?.clone()))
            })
            .collect();
        let answers = build_answers(questions, &drafts)?;
        Some(Value::Object(
            answers
                .into_iter()
                .map(|(id, answer)| {
                    let value = match answer {
                        Answer::Text(text) => json!(text),
                        Answer::Selections(values) => json!(values),
                    };
                    (id, value)
                })
                .collect(),
        ))
    }

    /// Whether every question that needs an answer has one.
    pub fn can_submit_answers(&self, request_id: &str) -> bool {
        self.pending()
            .user_inputs
            .iter()
            .find(|input| input.request_id == request_id)
            .is_some_and(|input| self.answers(request_id, &input.questions).is_some())
    }

    pub fn submit_answers(&mut self, request_id: &str) {
        let Some(thread) = self.route_thread() else {
            return;
        };
        let pending = self.pending();
        let Some(input) = pending
            .user_inputs
            .iter()
            .find(|input| input.request_id == request_id)
        else {
            return;
        };
        let Some(answers) = self.answers(request_id, &input.questions) else {
            return;
        };
        let command = json!({
            "type": "runtime-request.respond",
            "commandId": self.ids.next("command"),
            "threadId": thread.thread_id,
            "requestId": request_id,
            "answers": answers,
        });
        let prefix = format!("{request_id}:");
        self.input_drafts.retain(|key, _| !key.starts_with(&prefix));
        let queued = Self::plain(&thread.environment_id);
        self.queue(&thread, false, command, queued);
    }

    /// Dismisses a question that is answered by sending a message.
    pub fn dismiss_user_input(&mut self, request_id: &str) {
        let Some(thread) = self.route_thread() else {
            return;
        };
        let command = json!({
            "type": "thread.user-input.dismiss",
            "commandId": self.ids.next("command"),
            "threadId": thread.thread_id,
            "requestId": request_id,
        });
        let queued = Self::plain(&thread.environment_id);
        self.queue(&thread, false, command, queued);
    }

    /// Stops the open thread's active turn.
    pub fn interrupt(&mut self) {
        let Some(thread) = self.route_thread() else {
            return;
        };
        let run_id = self
            .environment(&thread.environment_id)
            .and_then(|e| e.thread_row(&thread.thread_id))
            .and_then(|shell_row| shell_row.get("activeRunId").cloned())
            .unwrap_or(Value::Null);
        if run_id.is_null() {
            return;
        }
        let command = json!({
            "type": "run.interrupt",
            "commandId": self.ids.next("command"),
            "threadId": thread.thread_id,
            "runId": run_id,
        });
        let queued = Self::plain(&thread.environment_id);
        self.queue(&thread, false, command, queued);
    }

    /// The user asked a waiting or blocked connection to try again now.
    pub fn retry_connection(&mut self, environment_id: &str) {
        self.connection_event(environment_id, Event::RetryNow);
    }
}
