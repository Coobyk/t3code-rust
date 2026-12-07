//! What starts runs by itself: schedules, hooks, and issues and pull requests being opened.

use chrono::Duration as ChronoDuration;
use serde_json::json;

use super::{Started, WorkflowEngine};
use crate::error::WorkflowError;
use crate::model::*;
use crate::schedule::{is_missed_fixed_time_run, next_scheduled_run_at};
use crate::services::{
    constant_time_equals, encode_uri_component, hook_id, is_settled, standing_of, IssueQuery,
    OpenedItem, PullRequestQuery,
};
use crate::triggers::{Tick, Trigger, WebhookRequest};
use t3rs_contracts::WorkflowHook;

const HOOK_RUNS_PER_MINUTE: usize = 60;
const LOOK_LIMIT: usize = 100;

fn schedule_key(workflow: &str, id: &str) -> String {
    format!("{workflow}/{id}")
}

impl WorkflowEngine {
    /// Starts the runs whose schedules have come due.
    pub fn fire_due(&self) {
        let store = &self.inner.store;
        let now = self.now().with_timezone(&self.inner.zone);
        let mut current = Vec::new();
        for definition in self.every_latest() {
            for trigger in &definition.triggers {
                let (id, schedule) = match trigger {
                    Trigger::Schedule { id, schedule } => (id, schedule),
                    Trigger::Issues { id, .. } | Trigger::PullRequests { id, .. } => {
                        current.push(schedule_key(&definition.name, id));
                        continue;
                    }
                    Trigger::Webhook { .. } => continue,
                };
                let key = schedule_key(&definition.name, id);
                current.push(key.clone());
                let next = next_scheduled_run_at(schedule, &now)
                    .map(|at| iso(at.with_timezone(&chrono::Utc)));
                let Some(due) = store.trigger_next(&key) else {
                    // A schedule first seen starts counting now.
                    if let Some(next) = next {
                        store.trigger_set(&key, &next);
                    }
                    continue;
                };
                if due > iso(self.now()) {
                    continue;
                }
                let due_at = parse_iso(&due).map(|at| at.with_timezone(&self.inner.zone));
                // A time of day long past is not made up for; the next one is waited for.
                let missed = due_at
                    .as_ref()
                    .is_some_and(|due_at| is_missed_fixed_time_run(schedule, due_at, &now));
                if !missed {
                    let payload = serde_json::to_value(Tick {
                        scheduled_at: due.clone(),
                    })
                    .unwrap_or(Json::Null);
                    if let Err(refused) =
                        self.start(&definition.name, &format!("{id}:{due}"), payload, None)
                    {
                        tracing::warn!(workflow = %definition.name, %refused, "a scheduled run did not start");
                    }
                }
                if let Some(next) = next {
                    store.trigger_set(&key, &next);
                }
            }
        }
        store.triggers_keep(&current);
    }

    /// The hooks workflows can be started through, each with its secret path.
    pub fn hooks(&self) -> Vec<WorkflowHook> {
        let mut hooks = Vec::new();
        for definition in self.every_latest() {
            for trigger in &definition.triggers {
                if let Trigger::Webhook { name, .. } = trigger {
                    let id = hook_id(&definition.name, name);
                    let token = self.hook_token(&id);
                    hooks.push(WorkflowHook {
                        workflow: definition.name.clone(),
                        name: name.clone(),
                        path: format!("/api/hooks/{}/{token}", encode_uri_component(&id)),
                    });
                }
            }
        }
        hooks
    }

    fn hook_token(&self, hook_id: &str) -> String {
        let fresh = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        self.inner.store.hook_token(hook_id, fresh)
    }

    /// A request to a hook's path: starts the hook's workflow, if the token is the hook's own.
    /// `None` when there is no such hook or the token is wrong, which a caller cannot tell apart.
    pub fn hook_called(
        &self,
        hook: &str,
        token: &str,
        request: &WebhookRequest,
    ) -> Option<Result<Started, WorkflowError>> {
        let (definition, name, key) = self.every_latest().into_iter().find_map(|definition| {
            definition
                .triggers
                .iter()
                .find_map(|trigger| match trigger {
                    Trigger::Webhook { name, key } if hook_id(&definition.name, name) == hook => {
                        Some((definition.clone(), name.clone(), key.clone()))
                    }
                    _ => None,
                })
        })?;
        if !constant_time_equals(&self.hook_token(hook), token) {
            return None;
        }
        // A key the request carries makes its retries the same run.
        let keyed = match key.as_ref().map(|key| key(request)) {
            Some(Err(problem)) => return Some(Err(WorkflowError::input(problem))),
            Some(Ok(keyed)) => keyed,
            None => None,
        };
        if let Some(keyed) = &keyed {
            if let Some(run) = self
                .inner
                .store
                .run_by_key(&definition.name, &format!("hook:{name}:{keyed}"))
            {
                return Some(Ok(Started {
                    run_id: run.run_id,
                    existing: true,
                }));
            }
        }
        {
            let now = self.now();
            let mut runs = self
                .inner
                .hook_runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let recent = runs.entry(hook.to_owned()).or_default();
            while recent
                .front()
                .is_some_and(|at| *at <= now - ChronoDuration::minutes(1))
            {
                recent.pop_front();
            }
            if recent.len() >= HOOK_RUNS_PER_MINUTE {
                return Some(Err(WorkflowError::HookBusy {
                    hook: hook.to_owned(),
                }));
            }
            recent.push_back(now);
        }
        let key = keyed.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let payload = json!({
            "method": request.method,
            "headers": request.headers,
            "query": request.query,
            "body": request.body,
        });
        Some(self.start(
            &definition.name,
            &format!("hook:{name}:{key}"),
            payload,
            None,
        ))
    }

    /// Looks for issues and pull requests opened since the trigger was first seen, and starts a
    /// run for each, once.
    pub async fn look(&self) {
        let Some(forge) = self.inner.forge.clone() else {
            return;
        };
        let store = &self.inner.store;
        for definition in self.every_latest() {
            for trigger in &definition.triggers {
                let (id, found) = match trigger {
                    Trigger::Issues {
                        id,
                        project,
                        labels,
                        query,
                    } => {
                        let query = IssueQuery {
                            project: project.clone(),
                            labels: labels.clone(),
                            query: query.clone(),
                            limit: LOOK_LIMIT,
                        };
                        (id, forge.list_issues(query).await)
                    }
                    Trigger::PullRequests { id, project, query } => {
                        let query = PullRequestQuery {
                            project: project.clone(),
                            query: query.clone(),
                            limit: LOOK_LIMIT,
                            cursors: None,
                        };
                        (
                            id,
                            forge
                                .list_pull_requests(query)
                                .await
                                .map(|page| page.entries),
                        )
                    }
                    _ => continue,
                };
                let key = schedule_key(&definition.name, id);
                let since = match store.trigger_next(&key) {
                    Some(since) => since,
                    None => {
                        // What was open before the trigger was first seen is not its to start.
                        let since = iso(self.now());
                        store.trigger_set(&key, &since);
                        since
                    }
                };
                let items: Vec<OpenedItem> = match found {
                    Ok(items) => items,
                    Err(problem) => {
                        tracing::warn!(workflow = %definition.name, %problem, "a look for opened items failed");
                        continue;
                    }
                };
                for item in items.into_iter().filter(|item| item.created_at >= since) {
                    let run_key = format!("{id}:{}", item.url);
                    if store.run_seen(&definition.name, &run_key) {
                        continue;
                    }
                    match self.start(&definition.name, &run_key, item.payload.clone(), None) {
                        Ok(started) => {
                            if let Some(reference) = &item.reference {
                                store.reference_noted(&started.run_id, None, reference);
                            }
                        }
                        Err(refused) => {
                            tracing::warn!(workflow = %definition.name, %refused, "an opened item started no run");
                        }
                    }
                }
            }
        }
    }

    /// Reads the pull requests open waits watch, and wakes the waits that are over.
    pub async fn look_at_watches(&self) {
        let store = &self.inner.store;
        for wait in store.watches() {
            let Some(watch) = wait.watch.clone() else {
                continue;
            };
            match watch.get("type").and_then(Json::as_str) {
                Some("turn") => self.watch_turn(&wait.run_id, &wait.name),
                Some("pullRequest") => {
                    let Some(forge) = self.inner.forge.clone() else {
                        continue;
                    };
                    let address = watch.get("address").cloned().unwrap_or(Json::Null);
                    let Ok(detail) = forge.read_pull_request(&address).await else {
                        continue;
                    };
                    if let Some(reference) = &detail.reference {
                        store.reference_noted(&wait.run_id, Some(&wait.name), reference);
                    }
                    let standing = standing_of(&detail);
                    // How long the host has listed no checks, counted from the first look.
                    let since_key = format!("engine/no-checks/{}/{}", wait.run_id, wait.token);
                    let without = if standing.checks == "none" {
                        let now = self.now();
                        let since = store.kv_update(&since_key, |kept| {
                            let since = kept
                                .and_then(Json::as_str)
                                .and_then(parse_iso)
                                .unwrap_or(now);
                            (Some(json!(iso(since))), since)
                        });
                        (now - since).num_milliseconds()
                    } else {
                        store.kv_delete(&since_key);
                        0
                    };
                    let until = watch
                        .get("until")
                        .and_then(Json::as_str)
                        .unwrap_or("checks");
                    if !is_settled(until, &standing, without) {
                        continue;
                    }
                    let value = serde_json::to_value(&standing).unwrap_or(Json::Null);
                    let woke = Woke {
                        expired: false,
                        value,
                        withdrawn: None,
                    };
                    if store.wait_signalled(&wait.run_id, &wait.name, &woke, None) {
                        store.kv_delete(&since_key);
                        self.deliver(&wait, woke);
                    }
                }
                _ => {}
            }
        }
    }
}
