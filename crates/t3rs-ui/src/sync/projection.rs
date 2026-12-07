//! One thread's detail projection and the reducer that keeps it current.
//!
//! Domain events carry full-row payloads, so the reducer upserts by id rather than
//! applying deltas. Text deltas append to a streaming row and return `None` when the
//! base record or offset does not match, so the caller can resynchronize.

use serde_json::Value;

use super::row::{self, Row};
use super::visibility::{is_turn_item_visible, VisibilityIndex};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ThreadProjection {
    pub thread: Row,
    pub runs: Vec<Row>,
    pub attempts: Vec<Row>,
    pub nodes: Vec<Row>,
    pub subagents: Vec<Row>,
    pub provider_sessions: Vec<Row>,
    pub provider_threads: Vec<Row>,
    pub provider_turns: Vec<Row>,
    pub runtime_requests: Vec<Row>,
    pub messages: Vec<Row>,
    pub plans: Vec<Row>,
    pub turn_items: Vec<Row>,
    pub checkpoint_scopes: Vec<Row>,
    pub checkpoints: Vec<Row>,
    pub context_handoffs: Vec<Row>,
    pub context_transfers: Vec<Row>,
    /// Timeline rows: `{position, visibility, sourceThreadId, sourceItemId, item}`.
    pub visible_turn_items: Vec<Row>,
    pub updated_at: Value,
}

/// Set while the snapshot is a window of a longer history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartialTimeline {
    pub latest_local_turn_ordinal: Option<u64>,
}

fn item_of(visible: &Row) -> Option<&Row> {
    visible.get("item").and_then(Value::as_object)
}

fn is_local(visible: &Row) -> bool {
    row::str_field(visible, "visibility") == Some("local")
}

fn ordinal(item: &Row) -> u64 {
    row::u64_field(item, "ordinal").unwrap_or(0)
}

fn utf16_len(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

fn renumber(rows: &mut [Row]) {
    for (position, visible) in rows.iter_mut().enumerate() {
        if row::u64_field(visible, "position") != Some(position as u64) {
            visible.insert("position".into(), Value::from(position as u64));
        }
    }
}

const UNFINISHED_RUN_STATUSES: [&str; 5] =
    ["preparing", "queued", "starting", "running", "waiting"];

impl ThreadProjection {
    pub fn from_wire(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let list = |key: &str| row::rows(object.get(key));
        Some(Self {
            thread: object.get("thread")?.as_object()?.clone(),
            runs: list("runs"),
            attempts: list("attempts"),
            nodes: list("nodes"),
            subagents: list("subagents"),
            provider_sessions: list("providerSessions"),
            provider_threads: list("providerThreads"),
            provider_turns: list("providerTurns"),
            runtime_requests: list("runtimeRequests"),
            messages: list("messages"),
            plans: list("plans"),
            turn_items: list("turnItems"),
            checkpoint_scopes: list("checkpointScopes"),
            checkpoints: list("checkpoints"),
            context_handoffs: list("contextHandoffs"),
            context_transfers: list("contextTransfers"),
            visible_turn_items: list("visibleTurnItems"),
            updated_at: object.get("updatedAt").cloned().unwrap_or(Value::Null),
        })
    }

    pub fn thread_id(&self) -> &str {
        row::id(&self.thread)
    }

    fn is_local_timeline_row(&self, visible: &Row) -> bool {
        is_local(visible) || row::str_field(visible, "sourceThreadId") == Some(self.thread_id())
    }

    /// Undoes the opt-in snapshot compactions: local visible items left out of `turnItems`
    /// and bodies blanked because their record already carries them.
    pub fn restore_snapshot(mut self, turn_items_omit_local_visible: bool) -> Self {
        if turn_items_omit_local_visible {
            let mut local: Vec<Row> = self
                .visible_turn_items
                .iter()
                .filter(|visible| self.is_local_timeline_row(visible))
                .filter_map(|visible| item_of(visible).cloned())
                .collect();
            local.append(&mut self.turn_items);
            self.turn_items = local;
        }
        let restored: Vec<Row> = self
            .turn_items
            .iter()
            .map(|item| self.restore_item_bodies(item.clone()))
            .collect();
        self.turn_items = restored;
        for index in 0..self.visible_turn_items.len() {
            if !self.is_local_timeline_row(&self.visible_turn_items[index]) {
                continue;
            }
            let Some(item) = item_of(&self.visible_turn_items[index]).cloned() else {
                continue;
            };
            let item = self.restore_item_bodies(item);
            self.visible_turn_items[index].insert("item".into(), Value::Object(item));
        }
        self
    }

    /// Copies a body the server blanked back from the record that carries it.
    fn restore_item_bodies(&self, mut item: Row) -> Row {
        match row::str_field(&item, "type") {
            Some("user_message" | "assistant_message") if row::bool_field(&item, "textOmitted") => {
                let message_id = row::str_field(&item, "messageId").unwrap_or("");
                let text = row::position_from_end(&self.messages, message_id)
                    .and_then(|index| self.messages[index].get("text").cloned());
                if let Some(text) = text {
                    item.remove("textOmitted");
                    item.insert("text".into(), text);
                }
            }
            Some("checkpoint") if row::bool_field(&item, "filesOmitted") => {
                let checkpoint_id = row::str_field(&item, "checkpointId").unwrap_or("");
                let files = row::position_from_end(&self.checkpoints, checkpoint_id)
                    .and_then(|index| self.checkpoints[index].get("files").cloned());
                if let Some(Value::Array(files)) = files {
                    let total = item
                        .get("filesTotal")
                        .and_then(|total| total.get("count"))
                        .and_then(Value::as_u64);
                    if files.is_empty() && total.unwrap_or(0) > 0 {
                        return item;
                    }
                    let partial = total.is_some_and(|count| (files.len() as u64) < count);
                    item.insert("files".into(), Value::Array(files));
                    if !partial {
                        item.remove("filesOmitted");
                        item.remove("filesTotal");
                    }
                }
            }
            Some("subagent")
                if row::bool_field(&item, "promptOmitted")
                    || row::bool_field(&item, "resultOmitted") =>
            {
                let subagent_id = row::str_field(&item, "subagentId").unwrap_or("");
                if let Some(index) = row::position_from_end(&self.subagents, subagent_id) {
                    restore_subagent_bodies(&mut item, &self.subagents[index]);
                }
            }
            _ => {}
        }
        item
    }

    fn show_local_item(&self, item: &Row) -> bool {
        is_turn_item_visible(item, &self.runs, &self.attempts, &self.turn_items)
    }

    /// Drops local rows the current runs and attempts hide.
    fn refresh_visible(&mut self) {
        let index = VisibilityIndex::new(&self.runs, &self.attempts, &self.turn_items);
        if index.shows_everything() {
            return;
        }
        let before = self.visible_turn_items.len();
        self.visible_turn_items.retain(|visible| {
            !is_local(visible) || item_of(visible).is_none_or(|i| index.shows(i))
        });
        if self.visible_turn_items.len() != before {
            renumber(&mut self.visible_turn_items);
        }
    }

    fn remove_visible(&mut self, source_item_id: &str) {
        let before = self.visible_turn_items.len();
        self.visible_turn_items
            .retain(|visible| row::str_field(visible, "sourceItemId") != Some(source_item_id));
        if self.visible_turn_items.len() != before {
            renumber(&mut self.visible_turn_items);
        }
    }

    fn oldest_local_ordinal(&self) -> Option<u64> {
        self.visible_turn_items
            .iter()
            .filter(|visible| is_local(visible))
            .filter_map(item_of)
            .map(ordinal)
            .min()
    }

    fn below_partial_window(&self, item: &Row, latest: Option<u64>) -> bool {
        if latest.is_some_and(|latest| ordinal(item) <= latest) {
            return true;
        }
        self.oldest_local_ordinal()
            .is_some_and(|oldest| ordinal(item) < oldest)
    }

    /// In a windowed timeline, an item never received may be unloaded history, not news.
    fn drops_missing_partial_item(&self, item: &Row, latest: Option<u64>) -> bool {
        let item_id = row::id(item);
        if self
            .visible_turn_items
            .iter()
            .any(|visible| row::str_field(visible, "sourceItemId") == Some(item_id))
        {
            return false;
        }
        let Some(run_id) = row::str_field(item, "runId") else {
            return self.below_partial_window(item, latest);
        };
        // A queued run keeps the ordinal it got when queued, so items of a run that has
        // not finished are new even below the watermark.
        if self.runs.iter().any(|run| {
            row::id(run) == run_id
                && row::str_field(run, "status")
                    .is_some_and(|s| UNFINISHED_RUN_STATUSES.contains(&s))
        }) {
            return false;
        }
        if self
            .visible_turn_items
            .iter()
            .filter(|visible| is_local(visible))
            .filter_map(item_of)
            .any(|shown| {
                row::str_field(shown, "runId") == Some(run_id) && ordinal(shown) <= ordinal(item)
            })
        {
            return false;
        }
        self.below_partial_window(item, latest)
    }

    fn upsert_visible(&mut self, item: &Row, partial: Option<PartialTimeline>) {
        let item_id = row::id(item);
        let index = self
            .visible_turn_items
            .iter()
            .rposition(|visible| row::str_field(visible, "sourceItemId") == Some(item_id));
        if let Some(index) = index {
            let previous = &self.visible_turn_items[index];
            if is_local(previous)
                && previous.get("sourceThreadId") == item.get("threadId")
                && item_of(previous).map(ordinal) == Some(ordinal(item))
            {
                self.visible_turn_items[index].insert("item".into(), Value::Object(item.clone()));
                return;
            }
        } else if let Some(partial) = partial {
            if self.drops_missing_partial_item(item, partial.latest_local_turn_ordinal) {
                return;
            }
        }
        if let Some(index) = index {
            self.visible_turn_items.remove(index);
        }
        // The item goes before the first later local row.
        let insertion = self
            .visible_turn_items
            .iter()
            .position(|visible| {
                is_local(visible)
                    && item_of(visible).is_some_and(|other| {
                        ordinal(other) > ordinal(item)
                            || (ordinal(other) == ordinal(item) && row::id(other) > item_id)
                    })
            })
            .unwrap_or(self.visible_turn_items.len());
        let mut next = Row::new();
        next.insert("position".into(), Value::from(0u64));
        next.insert("visibility".into(), Value::from("local"));
        next.insert(
            "sourceThreadId".into(),
            item.get("threadId").cloned().unwrap_or(Value::Null),
        );
        next.insert("sourceItemId".into(), Value::from(item_id));
        next.insert("item".into(), Value::Object(item.clone()));
        self.visible_turn_items.insert(insertion, next);
        renumber(&mut self.visible_turn_items);
    }

    /// A user item retained for a queued run stays hidden until the run leaves the queue.
    fn restore_queued_user_items(&mut self, run_id: Option<&str>) {
        let candidates: Vec<Row> = self
            .turn_items
            .iter()
            .filter(|item| {
                run_id.is_none_or(|run_id| row::str_field(item, "runId") == Some(run_id))
                    && row::str_field(item, "type") == Some("user_message")
                    && row::str_field(item, "inputIntent") == Some("queued_turn")
            })
            .cloned()
            .collect();
        for item in candidates {
            if self.show_local_item(&item) {
                self.upsert_visible(&item, None);
            }
        }
    }

    /// Older caches can retain delivered queued input hidden by a former visibility rule.
    pub fn restore_cached_visibility(&mut self) {
        self.refresh_visible();
        self.restore_queued_user_items(None);
    }

    /// Applies one domain event. Events for another thread change nothing.
    pub fn apply_event(&mut self, event: &Value, partial: Option<PartialTimeline>) {
        let Some(event) = event.as_object() else {
            return;
        };
        if row::str_field(event, "threadId") != Some(self.thread_id()) {
            return;
        }
        let Some(kind) = row::str_field(event, "type") else {
            return;
        };
        let occurred_at = event.get("occurredAt").cloned().unwrap_or(Value::Null);
        let payload_value = event.get("payload").cloned().unwrap_or(Value::Null);
        let Some(payload) = payload_value.as_object().cloned() else {
            return;
        };
        match kind {
            "thread.pull-request-link-updated" => {
                // The link's own merge rules live with the source-control clients; here the
                // payload's keys overwrite the thread's.
                for (key, value) in payload {
                    self.thread.insert(key, value);
                }
                return;
            }
            // Reordering and PR refreshes keep the orchestrator's activity time.
            "thread.active-reordered" | "thread.pull-request-synced" | "thread.issue-synced" => {
                self.updated_at = payload.get("updatedAt").cloned().unwrap_or(occurred_at);
                self.thread = payload;
                return;
            }
            // Visits, tags and tool overrides are not activity.
            "thread.visited"
            | "thread.tags-updated"
            | "thread.tool-overrides-updated"
            | "thread.marked-unread" => {
                self.thread = payload;
                return;
            }
            "thread.visit-recorded" => {
                if let Some(visited) = payload.get("lastVisitedAt") {
                    self.thread.insert("lastVisitedAt".into(), visited.clone());
                }
                if let Some(opens) = payload.get("opens") {
                    self.thread.insert("opens".into(), opens.clone());
                }
                return;
            }
            "turn-item.updated" => {
                self.apply_turn_item(payload, occurred_at, partial);
                return;
            }
            _ => {}
        }
        match kind {
            kind if kind.starts_with("thread.") => self.thread = payload,
            "run.created" | "run.updated" => {
                let run_id = row::id(&payload).to_owned();
                let known = self.runs.iter().find(|run| row::id(run) == run_id);
                let was_queued =
                    known.is_some_and(|run| row::str_field(run, "status") == Some("queued"));
                let mut run = payload;
                // What the run returned is written by its own event; a lifecycle update
                // without it must not take it away.
                if !run.contains_key("output") {
                    if let Some(output) = known.and_then(|run| run.get("output")) {
                        run.insert("output".into(), output.clone());
                    }
                }
                let now_queued = row::str_field(&run, "status") == Some("queued");
                row::upsert(&mut self.runs, run);
                self.refresh_visible();
                if was_queued && !now_queued {
                    self.restore_queued_user_items(Some(&run_id));
                }
            }
            "run.background-work-cancelled" => {
                let run_id = row::str_field(&payload, "runId").unwrap_or("");
                if let Some(run) = self.runs.iter_mut().find(|run| row::id(run) == run_id) {
                    run.insert(
                        "restartCancelledBackgroundWork".into(),
                        payload
                            .get("restartCancelledBackgroundWork")
                            .cloned()
                            .unwrap_or(Value::Null),
                    );
                }
            }
            "run.output-submitted" => {
                let run_id = row::str_field(&payload, "runId").unwrap_or("");
                if let Some(run) = self.runs.iter_mut().find(|run| row::id(run) == run_id) {
                    run.insert(
                        "output".into(),
                        payload.get("output").cloned().unwrap_or(Value::Null),
                    );
                }
            }
            "run-attempt.created" | "run-attempt.updated" => {
                row::upsert(&mut self.attempts, payload);
                self.refresh_visible();
            }
            "node.updated" => row::upsert(&mut self.nodes, payload),
            "subagent.updated" => {
                let mut subagent = payload;
                if let Some(previous) = self
                    .subagents
                    .iter()
                    .find(|s| row::id(s) == row::id(&subagent))
                {
                    restore_subagent_bodies(&mut subagent, previous);
                }
                row::upsert(&mut self.subagents, subagent);
            }
            "provider-session.attached" | "provider-session.updated" => {
                row::upsert(&mut self.provider_sessions, payload)
            }
            "provider-session.detached" => {
                let session_id = row::str_field(&payload, "providerSessionId").unwrap_or("");
                row::remove(&mut self.provider_sessions, session_id);
            }
            "provider-thread.updated" => {
                let placeholder = row::str_field(&payload, "status") == Some("not_loaded")
                    && row::is_nullish(&payload, "firstRunOrdinal")
                    && row::is_nullish(&payload, "nativeThreadRef")
                    && row::is_nullish(&payload, "providerSessionId");
                if row::str_field(&payload, "appThreadId") == Some(self.thread_id()) && !placeholder
                {
                    self.thread.insert(
                        "activeProviderThreadId".into(),
                        Value::from(row::id(&payload)),
                    );
                }
                row::upsert(&mut self.provider_threads, payload);
            }
            "provider-turn.updated" => {
                let mut turn = payload;
                if row::is_nullish(&turn, "tokenUsage") {
                    let known = self
                        .provider_turns
                        .iter()
                        .find(|known| row::id(known) == row::id(&turn))
                        .and_then(|known| known.get("tokenUsage"))
                        .filter(|usage| !usage.is_null());
                    if let Some(usage) = known {
                        turn.insert("tokenUsage".into(), usage.clone());
                    }
                }
                row::upsert(&mut self.provider_turns, turn);
            }
            "runtime-request.updated" => row::upsert(&mut self.runtime_requests, payload),
            "message.updated" => row::upsert(&mut self.messages, payload),
            "plan.updated" => row::upsert(&mut self.plans, payload),
            "checkpoint-scope.created" => row::upsert(&mut self.checkpoint_scopes, payload),
            "checkpoint.captured" => row::upsert(&mut self.checkpoints, payload),
            "checkpoint.rollback-requested" => {}
            "context-handoff.updated" => row::upsert(&mut self.context_handoffs, payload),
            "context-transfer.created" | "context-transfer.updated" => {
                row::upsert(&mut self.context_transfers, payload)
            }
            // An event type this client does not know changes nothing, not even the time.
            _ => return,
        }
        self.updated_at = occurred_at;
    }

    fn apply_turn_item(
        &mut self,
        payload: Row,
        occurred_at: Value,
        partial: Option<PartialTimeline>,
    ) {
        let mut payload = self.restore_item_bodies(payload);
        let index = row::position_from_end(&self.turn_items, row::id(&payload));
        let previous = index.map(|index| &self.turn_items[index]);
        if let Some(deferred) = previous.and_then(|previous| previous.get("deferredWork")) {
            payload.insert("deferredWork".into(), deferred.clone());
        }
        let previous_type = previous
            .and_then(|p| row::str_field(p, "type"))
            .map(str::to_owned);
        if row::str_field(&payload, "type") == Some("reasoning")
            && row::bool_field(&payload, "textOmitted")
            && previous_type.as_deref() == Some("reasoning")
        {
            let previous = previous.expect("previous reasoning item");
            let streamed = row::str_field(previous, "text").unwrap_or("");
            let preview = row::str_field(&payload, "text").unwrap_or("");
            // Keep streamed text on screen while the marker triggers the detail fetch.
            if !row::bool_field(previous, "textOmitted")
                && streamed.len() > preview.len()
                && reasoning_preview_matches(preview, streamed)
            {
                payload.insert("text".into(), Value::from(streamed));
            }
        }
        if index.is_none() {
            if let Some(partial) = partial {
                if self.drops_missing_partial_item(&payload, partial.latest_local_turn_ordinal) {
                    return;
                }
            }
        }
        match index {
            Some(index) => self.turn_items[index] = payload.clone(),
            None => self.turn_items.push(payload.clone()),
        }
        self.updated_at = occurred_at;
        // Only interrupt requests can change another item's visibility.
        if row::str_field(&payload, "type") == Some("run_interrupt_request")
            || previous_type.as_deref() == Some("run_interrupt_request")
        {
            self.refresh_visible();
        }
        if self.show_local_item(&payload) {
            self.upsert_visible(&payload, partial);
        } else {
            self.remove_visible(row::id(&payload));
        }
    }

    /// Appends a streamed chunk. `None` means the base record or offset did not match and
    /// the projection is unchanged: the caller must resynchronize.
    pub fn apply_text_delta(
        &mut self,
        delta: &Row,
        partial: Option<PartialTimeline>,
    ) -> Option<()> {
        let mut next = self.clone();
        next.text_delta(delta, partial)?;
        *self = next;
        Some(())
    }

    fn text_delta(&mut self, delta: &Row, partial: Option<PartialTimeline>) -> Option<()> {
        let id = row::str_field(delta, "id")?;
        let offset = row::u64_field(delta, "offset")?;
        let chunk = row::str_field(delta, "chunk")?;
        let occurred_at = delta.get("occurredAt").cloned().unwrap_or(Value::Null);
        let done = row::bool_field(delta, "done");
        let mirror = row::str_field(delta, "mirrorItemId");
        match row::str_field(delta, "target")? {
            "message" => {
                let index = row::position_from_end(&self.messages, id)?;
                let updated_at = delta
                    .get("updatedAt")
                    .cloned()
                    .unwrap_or(occurred_at.clone());
                let message = &mut self.messages[index];
                let text = row::str_field(message, "text").unwrap_or("");
                if !row::bool_field(message, "streaming") || utf16_len(text) != offset {
                    return None;
                }
                let text = format!("{text}{chunk}");
                message.insert("text".into(), Value::from(text));
                message.insert("updatedAt".into(), updated_at.clone());
                if done {
                    message.insert("streaming".into(), Value::from(false));
                }
                self.updated_at = occurred_at.clone();
                let Some(mirror) = mirror else {
                    return Some(());
                };
                let mirror_updated = delta.get("mirrorUpdatedAt").cloned().unwrap_or(updated_at);
                self.item_text_delta(
                    mirror,
                    Some(("assistant_message", "messageId", id)),
                    offset,
                    chunk,
                    occurred_at,
                    mirror_updated,
                    done,
                    partial,
                )
            }
            "turn-item" => {
                let updated_at = delta
                    .get("updatedAt")
                    .cloned()
                    .unwrap_or(occurred_at.clone());
                self.item_text_delta(
                    id,
                    None,
                    offset,
                    chunk,
                    occurred_at,
                    updated_at,
                    done,
                    partial,
                )
            }
            "plan" => {
                let index = row::position_from_end(&self.plans, id)?;
                let plan = &mut self.plans[index];
                let markdown = row::str_field(plan, "markdown").unwrap_or("");
                if row::str_field(plan, "kind") != Some("proposed_plan")
                    || !matches!(row::str_field(plan, "status"), Some("draft" | "active"))
                    || utf16_len(markdown) != offset
                {
                    return None;
                }
                let markdown = format!("{markdown}{chunk}");
                plan.insert("markdown".into(), Value::from(markdown));
                self.updated_at = occurred_at.clone();
                let Some(mirror) = mirror else {
                    return Some(());
                };
                let mirror_updated = delta
                    .get("mirrorUpdatedAt")
                    .cloned()
                    .unwrap_or(occurred_at.clone());
                self.item_text_delta(
                    mirror,
                    Some(("proposed_plan", "planId", id)),
                    offset,
                    chunk,
                    occurred_at,
                    mirror_updated,
                    false,
                    partial,
                )
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn item_text_delta(
        &mut self,
        id: &str,
        expected: Option<(&str, &str, &str)>,
        offset: u64,
        chunk: &str,
        occurred_at: Value,
        updated_at: Value,
        done: bool,
        partial: Option<PartialTimeline>,
    ) -> Option<()> {
        let index = row::position_from_end(&self.turn_items, id)?;
        let item = &mut self.turn_items[index];
        let kind = row::str_field(item, "type")?.to_owned();
        if !matches!(
            kind.as_str(),
            "assistant_message" | "reasoning" | "proposed_plan"
        ) {
            return None;
        }
        if let Some((expected_type, record_key, record_id)) = expected {
            if kind != expected_type || row::str_field(item, record_key) != Some(record_id) {
                return None;
            }
        }
        if !row::bool_field(item, "streaming") || row::str_field(item, "status") != Some("running")
        {
            return None;
        }
        let field = if kind == "proposed_plan" {
            "markdown"
        } else {
            "text"
        };
        let previous = row::str_field(item, field).unwrap_or("");
        if utf16_len(previous) != offset {
            return None;
        }
        let text = format!("{previous}{chunk}");
        item.insert(field.into(), Value::from(text));
        item.insert("updatedAt".into(), updated_at.clone());
        if done {
            item.insert("status".into(), Value::from("completed"));
            item.insert("streaming".into(), Value::from(false));
            item.insert("completedAt".into(), updated_at);
        }
        let item = item.clone();
        self.updated_at = occurred_at;
        if self.show_local_item(&item) {
            self.upsert_visible(&item, partial);
        } else {
            self.remove_visible(row::id(&item));
        }
        Some(())
    }
}

/// The server's reasoning preview is the settled text with whitespace collapsed, cut with
/// `…`. A mismatch means the provider corrected the text, so streamed text is stale.
fn reasoning_preview_matches(preview: &str, text: &str) -> bool {
    let collapse = |value: &str| value.split_whitespace().collect::<Vec<_>>().join(" ");
    collapse(text).starts_with(&collapse(preview.strip_suffix('…').unwrap_or(preview)))
}

/// A marked body whose record is missing or itself blank stays blank and marked.
fn restore_subagent_bodies(value: &mut Row, previous: &Row) {
    let previous_prompt = row::str_field(previous, "prompt").unwrap_or("");
    let restore_prompt = row::bool_field(value, "promptOmitted")
        && row::str_field(value, "prompt") == Some("")
        && !previous_prompt.is_empty();
    let restore_result = row::bool_field(value, "resultOmitted")
        && row::is_nullish(value, "result")
        && !row::is_nullish(previous, "result");
    if restore_prompt {
        value.insert("prompt".into(), Value::from(previous_prompt));
        if !row::bool_field(previous, "promptOmitted") {
            value.remove("promptOmitted");
        }
    }
    if restore_result {
        value.insert("result".into(), previous["result"].clone());
        if !row::bool_field(previous, "resultOmitted") {
            value.remove("resultOmitted");
        }
    }
}
