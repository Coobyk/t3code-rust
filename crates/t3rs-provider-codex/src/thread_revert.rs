//! Rewinds a Codex thread by paging its turn history newest-first.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::app_server::{AppServerError, CodexAppServerClient, RequestError};
use crate::schema::ThreadTurnsListResponse;

/// The one client capability the revert helpers need.
pub trait RevertClient {
    fn request(
        &self,
        method: &'static str,
        params: Value,
    ) -> impl std::future::Future<Output = Result<Value, AppServerError>> + Send;
}

impl RevertClient for CodexAppServerClient {
    async fn request(&self, method: &'static str, params: Value) -> Result<Value, AppServerError> {
        self.request_value(method, Some(params)).await
    }
}

fn history_error(message: String) -> AppServerError {
    AppServerError::Request(RequestError::internal_error(message))
}

fn repeated_cursor_error() -> AppServerError {
    history_error("Thread history pagination repeated a cursor.".to_owned())
}

async fn list_turns(
    client: &impl RevertClient,
    thread_id: &str,
    cursor: &Option<String>,
    limit: usize,
) -> Result<ThreadTurnsListResponse, AppServerError> {
    let page = client
        .request(
            "thread/turns/list",
            json!({
                "threadId": thread_id,
                "cursor": cursor,
                "limit": limit,
                "sortDirection": "desc",
                "itemsView": "summary",
            }),
        )
        .await?;
    serde_json::from_value(page)
        .map_err(|cause| history_error(format!("Invalid thread/turns/list response: {cause}")))
}

async fn finish(
    client: &impl RevertClient,
    thread_id: &str,
    before_turn_id: Option<String>,
) -> Result<Value, AppServerError> {
    match before_turn_id {
        None => {
            client
                .request(
                    "thread/read",
                    json!({ "threadId": thread_id, "includeTurns": false }),
                )
                .await
        }
        Some(before_turn_id) => {
            client
                .request(
                    "thread/revert",
                    json!({ "threadId": thread_id, "beforeTurnId": before_turn_id }),
                )
                .await
        }
    }
}

/// Reverts the newest `num_turns` turns.
pub async fn revert_codex_thread(
    client: &impl RevertClient,
    thread_id: &str,
    num_turns: usize,
) -> Result<Value, AppServerError> {
    let mut remaining = num_turns;
    let mut before_turn_id = None;
    let mut cursor: Option<String> = None;
    let mut visited = HashSet::new();
    while remaining > 0 {
        if !visited.insert(cursor.clone()) {
            return Err(repeated_cursor_error());
        }
        let page = list_turns(client, thread_id, &cursor, remaining.min(100)).await?;
        for turn in page.data {
            before_turn_id = Some(turn.id);
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    finish(client, thread_id, before_turn_id).await
}

/// Reverts every turn newer than `kept_turn_id`. Unlike a turn count, this is
/// safe to retry: once the kept turn is the newest, nothing more is reverted.
pub async fn revert_codex_thread_after_turn(
    client: &impl RevertClient,
    thread_id: &str,
    kept_turn_id: &str,
    expected_reverted_turns: usize,
) -> Result<Value, AppServerError> {
    let mut oldest_reverted = None;
    let mut cursor: Option<String> = None;
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(cursor.clone()) {
            return Err(repeated_cursor_error());
        }
        let limit = (expected_reverted_turns + 1).min(100);
        let page = list_turns(client, thread_id, &cursor, limit).await?;
        for turn in page.data {
            if turn.id == kept_turn_id {
                return finish(client, thread_id, oldest_reverted).await;
            }
            oldest_reverted = Some(turn.id);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Err(history_error(format!(
                "Turn {kept_turn_id} is not in Codex thread {thread_id}."
            )));
        }
    }
}

/// Rewinds from the oldest recorded T3 turn still present in Codex's history.
pub async fn revert_codex_thread_from_known_turns(
    client: &impl RevertClient,
    thread_id: &str,
    native_turn_ids: &[String],
) -> Result<Value, AppServerError> {
    let mut remaining: HashSet<&str> = native_turn_ids.iter().map(String::as_str).collect();
    let mut before_turn_id = None;
    let mut cursor: Option<String> = None;
    let mut visited = HashSet::new();
    while !remaining.is_empty() {
        if !visited.insert(cursor.clone()) {
            return Err(repeated_cursor_error());
        }
        let page = list_turns(client, thread_id, &cursor, 100).await?;
        for turn in page.data {
            if remaining.remove(turn.id.as_str()) {
                before_turn_id = Some(turn.id);
            }
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    finish(client, thread_id, before_turn_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serves turn pages from a newest-first id list, two per page.
    struct FakeHistory {
        turns: Vec<&'static str>,
        loop_cursor: bool,
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl FakeHistory {
        fn new(turns: Vec<&'static str>) -> Self {
            Self {
                turns,
                loop_cursor: false,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn last_call(&self) -> (String, Value) {
            self.calls.lock().unwrap().last().cloned().unwrap()
        }
    }

    impl RevertClient for FakeHistory {
        async fn request(
            &self,
            method: &'static str,
            params: Value,
        ) -> Result<Value, AppServerError> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            if method != "thread/turns/list" {
                return Ok(json!({"ok": method}));
            }
            let start: usize = params["cursor"]
                .as_str()
                .map_or(0, |cursor| cursor.parse().unwrap());
            let limit = (params["limit"].as_u64().unwrap() as usize).min(2);
            let end = (start + limit).min(self.turns.len());
            let next = if self.loop_cursor {
                json!("0")
            } else if end < self.turns.len() {
                json!(end.to_string())
            } else {
                Value::Null
            };
            Ok(json!({
                "data": self.turns[start..end].iter().map(|id| json!({"id": id})).collect::<Vec<_>>(),
                "nextCursor": next,
            }))
        }
    }

    #[tokio::test]
    async fn reverts_a_turn_count_across_pages() {
        let history = FakeHistory::new(vec!["t5", "t4", "t3", "t2", "t1"]);
        revert_codex_thread(&history, "thread", 3).await.unwrap();
        assert_eq!(
            history.last_call(),
            (
                "thread/revert".into(),
                json!({"threadId": "thread", "beforeTurnId": "t3"})
            )
        );
        let empty = FakeHistory::new(vec![]);
        revert_codex_thread(&empty, "thread", 2).await.unwrap();
        assert_eq!(empty.last_call().0, "thread/read");
    }

    #[tokio::test]
    async fn reverts_after_a_kept_turn_and_is_retry_safe() {
        let history = FakeHistory::new(vec!["t5", "t4", "t3", "t2", "t1"]);
        revert_codex_thread_after_turn(&history, "thread", "t2", 3)
            .await
            .unwrap();
        assert_eq!(history.last_call().1["beforeTurnId"], "t3");
        let done = FakeHistory::new(vec!["t2", "t1"]);
        revert_codex_thread_after_turn(&done, "thread", "t2", 3)
            .await
            .unwrap();
        assert_eq!(done.last_call().0, "thread/read");
        let missing = FakeHistory::new(vec!["t5", "t4"]);
        let error = revert_codex_thread_after_turn(&missing, "thread", "gone", 1)
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("Turn gone is not in Codex thread thread."));
    }

    #[tokio::test]
    async fn reverts_from_known_turns_and_detects_cursor_loops() {
        let history = FakeHistory::new(vec!["t5", "x", "t3", "t2", "t1"]);
        let known = vec!["t3".to_owned(), "t5".to_owned(), "pruned".to_owned()];
        revert_codex_thread_from_known_turns(&history, "thread", &known)
            .await
            .unwrap();
        assert_eq!(history.last_call().1["beforeTurnId"], "t3");

        let mut looping = FakeHistory::new(vec!["a", "b", "c"]);
        looping.loop_cursor = true;
        let error = revert_codex_thread(&looping, "thread", 9)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("repeated a cursor"));
    }
}
