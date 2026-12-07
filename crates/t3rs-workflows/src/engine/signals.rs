//! Signals: values sent to a run's wait, straight or kept until the wait opens.

use chrono::Duration as ChronoDuration;
use serde_json::json;

use super::WorkflowEngine;
use crate::duration::{parse_duration, DurationInput, Span};
use crate::error::WorkflowError;
use crate::model::*;
use crate::schema::check_json;

const DEFAULT_SIGNAL_TTL_DAYS: i64 = 7;
/// Expiries compare as ISO text; a signal kept without end is kept until the end of year 9999.
const FOREVER: &str = "9999-12-31T23:59:59.999Z";

#[derive(Debug, Clone, Default)]
pub struct SignalOptions {
    /// One id wakes one wait, however often it is sent.
    pub id: Option<String>,
    /// How long the signal is kept for a wait that has not opened. Seven days when not given.
    pub ttl: Option<DurationInput>,
    pub sender: Option<SignalSender>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signalled {
    /// A wait was open, and has the value.
    Woke { run_id: String, wait: String },
    /// No wait was open. The signal is kept for the one that opens.
    Kept,
    /// The id had already woken a wait.
    Seen,
    /// No wait was open, and the signal was to be kept for no time at all.
    Dropped,
}

/// What is wrong with an answer its schema lets through: a choice that needs a reason, sent
/// without one.
pub fn answer_problem(request: &Json, value: &Json) -> Option<String> {
    let choice = value.get("choice")?.as_str()?;
    let details = request.get("choiceDetails")?.as_array()?;
    let needed = details.iter().any(|detail| {
        detail.get("value").and_then(Json::as_str) == Some(choice)
            && detail.get("requireReason") == Some(&Json::Bool(true))
    });
    let reason = value
        .get("reason")
        .and_then(Json::as_str)
        .unwrap_or_default();
    (needed && reason.trim().is_empty())
        .then(|| format!("\"{choice}\" needs a reason. Send one with the answer."))
}

impl WorkflowEngine {
    /// Hands a claimed wait's wake to its run.
    pub(crate) fn deliver(&self, wait: &WaitRow, woke: Woke) {
        self.inner
            .store
            .journal_woken(&wait.run_id, &wait.token, woke);
        self.kick(&wait.run_id);
    }

    pub fn signal(
        &self,
        address: &SignalAddress,
        value: Json,
        options: SignalOptions,
    ) -> Result<Signalled, WorkflowError> {
        let store = &self.inner.store;
        let id = options
            .id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let ttl = match &options.ttl {
            None => Span::Finite(std::time::Duration::from_secs(
                DEFAULT_SIGNAL_TTL_DAYS as u64 * 86_400,
            )),
            Some(ttl) => parse_duration(ttl).ok_or_else(|| {
                WorkflowError::input("A signal's ttl is a duration, such as \"1 hour\".")
            })?,
        };
        if store.signal_seen(&id) {
            return Ok(Signalled::Seen);
        }
        let woke = Woke {
            expired: false,
            value: value.clone(),
            withdrawn: None,
        };
        // On a channel, a wait another signal took first leaves the next one in line.
        while let Some(wait) = store.wait_at(address) {
            // Only its pool lets a queued step in.
            if store.queues_for_place(&wait.run_id, &wait.name) {
                break;
            }
            if store.wait_signalled(&wait.run_id, &wait.name, &woke, Some(&id)) {
                self.deliver(&wait, woke);
                return Ok(Signalled::Woke {
                    run_id: wait.run_id,
                    wait: wait.name,
                });
            }
            if store.signal_seen(&id) {
                return Ok(Signalled::Seen);
            }
        }
        let expires_at = match ttl {
            Span::Infinite => FOREVER.to_owned(),
            Span::Finite(ttl) if ttl.is_zero() => return Ok(Signalled::Dropped),
            Span::Finite(ttl) => {
                let ttl = ChronoDuration::from_std(ttl).unwrap_or(ChronoDuration::MAX);
                self.now()
                    .checked_add_signed(ttl)
                    .map(iso)
                    .unwrap_or_else(|| FOREVER.to_owned())
            }
        };
        store.mail_put(&id, address, &value, &expires_at, options.sender.as_ref());
        // The wait may have opened between the look and the keeping.
        if let Some(wait) = store.wait_at(address) {
            self.kick(&wait.run_id);
        }
        Ok(Signalled::Kept)
    }

    /// Wakes every wait open on a channel with the same value. Returns how many.
    pub fn signal_all(&self, channel: &str, workflow: Option<&str>, value: Json) -> usize {
        let store = &self.inner.store;
        let woke = Woke {
            expired: false,
            value,
            withdrawn: None,
        };
        let mut woken = 0;
        for wait in store.waits_on(channel, workflow) {
            if store.wait_signalled(&wait.run_id, &wait.name, &woke, None) {
                self.deliver(&wait, woke.clone());
                woken += 1;
            }
        }
        woken
    }

    fn open_question(&self, run_id: &str, name: &str) -> Result<WaitRow, WorkflowError> {
        if self.inner.store.run(run_id).is_none() {
            return Err(WorkflowError::RunNotFound {
                run_id: run_id.to_owned(),
            });
        }
        self.inner
            .store
            .requests(Some(&[run_id.to_owned()]))
            .into_iter()
            .find(|wait| wait.name == name)
            .ok_or_else(|| {
                WorkflowError::input(format!(
                    "\"{name}\" is not a question this run is waiting on."
                ))
            })
    }

    /// A person's answer to a question a run asked.
    pub fn answer(
        &self,
        run_id: &str,
        name: &str,
        value: Json,
        sender: Option<SignalSender>,
    ) -> Result<(), WorkflowError> {
        let wait = self.open_question(run_id, name)?;
        check_json(&wait.schema, &value).map_err(|problem| {
            WorkflowError::input(format!("The answer does not fit the question: {problem}"))
        })?;
        if let Some(problem) = wait
            .request
            .as_ref()
            .and_then(|request| answer_problem(request, &value))
        {
            return Err(WorkflowError::input(problem));
        }
        let value = match (value, sender) {
            (Json::Object(mut fields), Some(sender)) => {
                // Who answered travels with the answer, under names no answer field takes.
                if let Some(by) = sender.answered_by {
                    fields.entry("answeredBy").or_insert(json!(by));
                }
                fields
                    .entry("answeredAt")
                    .or_insert(json!(sender.answered_at));
                Json::Object(fields)
            }
            (value, _) => value,
        };
        let woke = Woke {
            expired: false,
            value,
            withdrawn: None,
        };
        if !self.inner.store.wait_signalled(run_id, name, &woke, None) {
            return Err(WorkflowError::input(format!(
                "\"{name}\" was already answered."
            )));
        }
        self.deliver(&wait, woke);
        Ok(())
    }

    /// Takes a question back, so nobody is asked it any more. Its wait ends as withdrawn.
    pub fn withdraw(
        &self,
        run_id: &str,
        name: &str,
        by: &str,
        reason: Option<&str>,
    ) -> Result<bool, WorkflowError> {
        let wait = self.open_question(run_id, name)?;
        let withdrawn = Withdrawn {
            by: by.to_owned(),
            reason: reason.map(str::to_owned),
        };
        let woke = Woke {
            expired: false,
            value: Json::Null,
            withdrawn: Some(withdrawn),
        };
        if !self.inner.store.wait_signalled(run_id, name, &woke, None) {
            return Ok(false);
        }
        self.deliver(&wait, woke);
        Ok(true)
    }

    /// Tells the run that invoked `run_id`, if one did, how it ended.
    pub(crate) fn ended(&self, run_id: &str) {
        let Some(run) = self.inner.store.run(run_id) else {
            return;
        };
        let (Some(parent), Some(wait)) = (run.parent_run_id, run.parent_wait) else {
            return;
        };
        if run.ended_at.is_none() {
            return;
        }
        let value =
            json!({ "outcome": run.status.as_str(), "detail": run.detail, "result": run.result });
        let options = SignalOptions {
            id: Some(format!("ended:{run_id}")),
            ttl: Some(DurationInput::Infinite),
            sender: None,
        };
        let _ = self.signal(
            &SignalAddress::Wait {
                run_id: parent,
                wait,
            },
            value,
            options,
        );
    }

    /// Watches the agent turn behind an open wait until it ends, then wakes the wait.
    pub(crate) fn watch_turn(&self, run_id: &str, name: &str) {
        let Some(agents) = self.inner.agents.clone() else {
            return;
        };
        let Some(wait) = self.inner.store.wait_row(run_id, name) else {
            return;
        };
        let Some(watch) = wait.watch.clone() else {
            return;
        };
        if watch.get("type").and_then(Json::as_str) != Some("turn") || wait.signalled_at.is_some() {
            return;
        }
        let engine = self.clone();
        self.beside(format!("{run_id}/watch/{name}"), async move {
            let value = match agents.settle_turn(&watch).await {
                Ok(value) => value,
                Err(reason) => json!({ "failed": reason }),
            };
            let woke = Woke {
                expired: false,
                value,
                withdrawn: None,
            };
            if engine
                .inner
                .store
                .wait_signalled(&wait.run_id, &wait.name, &woke, None)
            {
                engine.deliver(&wait, woke);
            }
        });
    }
}
