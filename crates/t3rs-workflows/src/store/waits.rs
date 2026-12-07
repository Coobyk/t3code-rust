//! Waits, the signals that wake them, and signals kept for a wait that has not opened yet.

use chrono::Duration;
use serde_json::json;

use super::{State, WorkflowStore};
use crate::model::*;

const WAKE_REDONE_AFTER_SECS: i64 = 30;
const SIGNAL_IDS_KEPT_DAYS: i64 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailOutcome {
    Delivered,
    /// Another signal took the wait first.
    Claimed,
    /// The kept copy expired, was removed, or was already delivered.
    Gone,
}

fn question_title(name: &str, request: &Json) -> String {
    match request.get("title").and_then(Json::as_str) {
        Some(title) if !title.trim().is_empty() => title.to_owned(),
        _ => name.to_owned(),
    }
}

fn open_at<'a>(state: &'a State, address: &SignalAddress) -> Option<&'a WaitRow> {
    match address {
        SignalAddress::Wait { run_id, wait } => state
            .waits
            .iter()
            .find(|row| row.run_id == *run_id && row.name == *wait && row.signalled_at.is_none()),
        SignalAddress::Channel { workflow, channel } => state
            .waits
            .iter()
            .filter(|row| {
                row.workflow == *workflow
                    && row.key.as_deref() == Some(channel)
                    && row.signalled_at.is_none()
            })
            .min_by(|a, b| (&a.opened_at, a.seq).cmp(&(&b.opened_at, b.seq))),
    }
}

impl WorkflowStore {
    pub fn wait_opened(&self, wait: WaitOpen) {
        let at = self.now();
        let run = {
            let mut state = self.lock();
            let Some(run) = state
                .runs
                .get(&wait.run_id)
                .filter(|run| run.ended_at.is_none())
                .cloned()
            else {
                return;
            };
            if state.wait_mut(&wait.run_id, &wait.name).is_some() {
                return;
            }
            let seq = state.next_seq();
            state.waits.push(WaitRow {
                seq,
                run_id: wait.run_id.clone(),
                name: wait.name.clone(),
                workflow: wait.workflow,
                token: wait.token,
                key: wait.key,
                schema: wait.schema,
                request: wait.request.clone(),
                watch: wait.watch,
                deadline: wait.deadline,
                opened_at: at.clone(),
                signalled_at: None,
                woke: None,
            });
            run
        };
        self.changed(&wait.run_id);
        if let Some(request) = &wait.request {
            let news = json!({
                "type": "workflow.needs_input",
                "step": wait.name,
                "question": question_title(&wait.name, request),
            });
            self.tell(
                Some(&run),
                &format!("{}:{}:{at}", wait.run_id, wait.name),
                &at,
                news,
            );
        }
    }

    pub fn wait_row(&self, run_id: &str, name: &str) -> Option<WaitRow> {
        self.lock()
            .waits
            .iter()
            .find(|wait| wait.run_id == run_id && wait.name == name)
            .cloned()
    }

    pub fn wait_closed(&self, run_id: &str, name: &str) {
        self.lock()
            .waits
            .retain(|wait| !(wait.run_id == run_id && wait.name == name));
        self.changed(run_id);
    }

    /// Open again under a fresh token, for a wake whose value the wait could not read.
    pub fn wait_reopened(&self, run_id: &str, name: &str, token: &str) {
        if let Some(wait) = self.lock().wait_mut(run_id, name) {
            wait.token = token.to_owned();
            wait.signalled_at = None;
            wait.woke = None;
        }
        self.changed(run_id);
    }

    fn question_claimed(&self, run: Option<&RunRow>, wait: &WaitRow, woke: &Woke, at: &str) {
        if wait.request.is_none() {
            return;
        }
        let resolution = if woke.withdrawn.is_some() {
            "withdrawn"
        } else if woke.expired {
            "expired"
        } else {
            "answered"
        };
        let news = json!({ "type": "workflow.input_resolved", "step": wait.name, "resolution": resolution });
        self.tell(
            run,
            &format!("{}:{}:{}", wait.run_id, wait.name, wait.opened_at),
            at,
            news,
        );
    }

    /// Claims an open wait for `woke`. False when it was claimed already, or when `signal_id` has
    /// already woken a wait: one signal wakes one wait.
    pub fn wait_signalled(
        &self,
        run_id: &str,
        name: &str,
        woke: &Woke,
        signal_id: Option<&str>,
    ) -> bool {
        let at = self.now();
        let keep = self.now_plus(Duration::days(SIGNAL_IDS_KEPT_DAYS));
        let (wait, run) = {
            let mut state = self.lock();
            if signal_id.is_some_and(|id| state.signals.contains_key(id)) {
                return false;
            }
            let Some(wait) = state
                .wait_mut(run_id, name)
                .filter(|wait| wait.signalled_at.is_none())
            else {
                return false;
            };
            wait.signalled_at = Some(at.clone());
            wait.woke = Some(woke.clone());
            let wait = wait.clone();
            if let Some(id) = signal_id {
                let kept = state
                    .mail
                    .iter()
                    .find(|mail| mail.signal_id == id)
                    .map(|mail| mail.expires_at.clone())
                    .unwrap_or_default();
                state.signals.insert(id.to_owned(), keep.max(kept));
            }
            (wait, state.runs.get(run_id).cloned())
        };
        self.question_claimed(run.as_ref(), &wait, woke, &at);
        // A paused run is not woken, so nothing else would tell a watcher the wait is taken.
        self.changed(run_id);
        true
    }

    /// Claims whose wake a crash may have swallowed.
    pub fn waits_to_wake(&self) -> Vec<WaitRow> {
        let before = self.now_plus(Duration::seconds(-WAKE_REDONE_AFTER_SECS));
        let state = self.lock();
        state
            .waits
            .iter()
            .filter(|wait| {
                wait.woke.is_some()
                    && wait.signalled_at.as_ref().is_some_and(|at| *at <= before)
                    && state
                        .runs
                        .get(&wait.run_id)
                        .is_some_and(|run| run.ended_at.is_none())
            })
            .cloned()
            .collect()
    }

    pub fn waits_claimed(&self, run_id: &str) -> Vec<WaitRow> {
        self.lock()
            .waits
            .iter()
            .filter(|wait| wait.run_id == run_id && wait.woke.is_some())
            .cloned()
            .collect()
    }

    /// The open wait at an address; on a channel, the one open longest.
    pub fn wait_at(&self, address: &SignalAddress) -> Option<WaitRow> {
        open_at(&self.lock(), address).cloned()
    }

    /// Every open wait on a channel, oldest first.
    pub fn waits_on(&self, key: &str, workflow: Option<&str>) -> Vec<WaitRow> {
        let mut waits: Vec<WaitRow> = self
            .lock()
            .waits
            .iter()
            .filter(|wait| {
                wait.key.as_deref() == Some(key)
                    && wait.signalled_at.is_none()
                    && workflow.is_none_or(|workflow| wait.workflow == workflow)
            })
            .cloned()
            .collect();
        waits.sort_by(|a, b| (&a.opened_at, a.seq).cmp(&(&b.opened_at, b.seq)));
        waits
    }

    pub fn waits_past_deadline(&self) -> Vec<WaitRow> {
        let at = self.now();
        self.lock()
            .waits
            .iter()
            .filter(|wait| {
                wait.signalled_at.is_none()
                    && wait
                        .deadline
                        .as_ref()
                        .is_some_and(|deadline| *deadline <= at)
            })
            .cloned()
            .collect()
    }

    /// Open waits that watch something outside: a pull request, or an agent's turn.
    pub fn watches(&self) -> Vec<WaitRow> {
        let mut waits: Vec<WaitRow> = self
            .lock()
            .waits
            .iter()
            .filter(|wait| wait.watch.is_some() && wait.signalled_at.is_none())
            .cloned()
            .collect();
        waits.sort_by(|a, b| (&a.opened_at, a.seq).cmp(&(&b.opened_at, b.seq)));
        waits
    }

    pub fn signal_seen(&self, signal_id: &str) -> bool {
        self.lock().signals.contains_key(signal_id)
    }

    /// Keeps a signal for a wait that has not opened. The first copy under an id is the one kept.
    pub fn mail_put(
        &self,
        signal_id: &str,
        address: &SignalAddress,
        value: &Json,
        expires_at: &str,
        sender: Option<&SignalSender>,
    ) {
        let mut state = self.lock();
        if !state.mail.iter().any(|mail| mail.signal_id == signal_id) {
            let seq = state.next_seq();
            state.mail.push(MailRow {
                seq,
                signal_id: signal_id.to_owned(),
                address: address.clone(),
                value: value.clone(),
                expires_at: expires_at.to_owned(),
                sender: sender.cloned(),
            });
        }
        // A copy kept by a retry that raced the first delivery outlives no receipt of it.
        if let Some(kept_until) = state.signals.get_mut(signal_id) {
            if kept_until.as_str() < expires_at {
                *kept_until = expires_at.to_owned();
            }
        }
    }

    /// The oldest kept signal to any of the addresses, apart from those passed over.
    pub fn mail_next(&self, addresses: &[SignalAddress], passed: &[String]) -> Option<MailRow> {
        let at = self.now();
        self.lock()
            .mail
            .iter()
            .filter(|mail| addresses.contains(&mail.address) && mail.expires_at > at)
            .find(|mail| !passed.contains(&mail.signal_id))
            .cloned()
    }

    pub fn mail_sender(&self, signal_id: &str) -> Option<SignalSender> {
        self.lock()
            .mail
            .iter()
            .find(|mail| mail.signal_id == signal_id)?
            .sender
            .clone()
    }

    pub fn mail_delete(&self, signal_id: &str) {
        self.lock().mail.retain(|mail| mail.signal_id != signal_id);
    }

    pub fn mail_expire(&self) {
        let at = self.now();
        let mut state = self.lock();
        state.mail.retain(|mail| mail.expires_at > at);
        state.signals.retain(|_, kept_until| *kept_until > at);
    }

    /// Hands a kept signal to a wait: the wait is claimed, the copy removed and its id noted, all
    /// or nothing.
    pub fn mail_deliver(
        &self,
        signal_id: &str,
        run_id: &str,
        name: &str,
        woke: &Woke,
    ) -> MailOutcome {
        let at = self.now();
        let keep = self.now_plus(Duration::days(SIGNAL_IDS_KEPT_DAYS));
        let (wait, run) = {
            let mut state = self.lock();
            // A kept copy of an id that already woke a wait straight is spent: it is dropped, so
            // it wakes no second wait and is not offered again.
            if state.signals.contains_key(signal_id) {
                state.mail.retain(|mail| mail.signal_id != signal_id);
                return MailOutcome::Gone;
            }
            let open = state.waits.iter().any(|wait| {
                wait.run_id == run_id && wait.name == name && wait.signalled_at.is_none()
            });
            if !open {
                return MailOutcome::Claimed;
            }
            let Some(index) = state
                .mail
                .iter()
                .position(|mail| mail.signal_id == signal_id && mail.expires_at > at)
            else {
                return MailOutcome::Gone;
            };
            let copy = state.mail.remove(index);
            state
                .signals
                .insert(signal_id.to_owned(), keep.max(copy.expires_at));
            let Some(wait) = state.wait_mut(run_id, name) else {
                return MailOutcome::Claimed;
            };
            wait.signalled_at = Some(at.clone());
            wait.woke = Some(woke.clone());
            (wait.clone(), state.runs.get(run_id).cloned())
        };
        self.question_claimed(run.as_ref(), &wait, woke, &at);
        self.changed(run_id);
        MailOutcome::Delivered
    }

    /// Open questions, oldest first.
    pub fn requests(&self, run_ids: Option<&[String]>) -> Vec<WaitRow> {
        let mut waits: Vec<WaitRow> = self
            .lock()
            .waits
            .iter()
            .filter(|wait| {
                wait.request.is_some()
                    && wait.signalled_at.is_none()
                    && run_ids.is_none_or(|ids| ids.contains(&wait.run_id))
            })
            .cloned()
            .collect();
        waits.sort_by(|a, b| {
            (&a.opened_at, &a.run_id, &a.name).cmp(&(&b.opened_at, &b.run_id, &b.name))
        });
        waits
    }

    /// Ended runs whose parent's wait is still open: the parent has not heard.
    pub fn untold(&self) -> Vec<RunRow> {
        let state = self.lock();
        state
            .runs
            .values()
            .filter(|child| {
                child.ended_at.is_some()
                    && state.waits.iter().any(|wait| {
                        wait.signalled_at.is_none()
                            && child.parent_run_id.as_deref() == Some(&wait.run_id)
                            && child.parent_wait.as_deref() == Some(&wait.name)
                    })
            })
            .cloned()
            .collect()
    }
}
