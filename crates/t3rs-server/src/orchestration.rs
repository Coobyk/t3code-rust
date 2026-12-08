//! Project and thread shell orchestration RPCs.
//!
//! This is the first durable server composition for the orchestration surface. It keeps
//! project/thread shell state in an atomic JSON document under `T3RS_HOME` and implements
//! the command semantics that can be decided locally without provider runtime effects.
//! It is deliberately narrower than upstream's event-sourced orchestrator: provider run
//! dispatch, checkpoints, turn projections and workflow effects are composed separately.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use futures::{stream, StreamExt};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::rpc::server::{decode_payload, RpcCall, RpcError, RpcReply, RpcRouter};

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn home_dir() -> PathBuf {
    std::env::var_os("T3RS_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".t3rs")))
        .unwrap_or_else(|| PathBuf::from("/tmp/t3rs"))
}

fn orchestration_error(message: impl Into<String>) -> RpcError {
    RpcError::fail(json!({
        "_tag": "OrchestrationDispatchCommandError",
        "message": message.into(),
    }))
}

fn project_error(command_id: &str, message: impl Into<String>) -> RpcError {
    RpcError::fail(json!({
        "_tag": "ProjectMutationError",
        "commandId": command_id,
        "message": message.into(),
    }))
}

fn write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(temporary, path)
}

fn empty_state() -> Value {
    json!({
        "projects": [],
        "threads": [],
        "archivedThreads": [],
        "deletedProjects": [],
        "deletedThreads": [],
    })
}

fn project_shell(input: &Value) -> Value {
    let timestamp = now();
    json!({
        "id": input["projectId"],
        "title": input["title"],
        "hasCustomTitle": true,
        "workspaceRoot": input["workspaceRoot"],
        "repositoryIdentity": null,
        "defaultModelSelection": input.get("defaultModelSelection").cloned().unwrap_or(Value::Null),
        "defaultThreadEnvMode": null,
        "autoPull": false,
        "faviconPath": null,
        "projectIcon": null,
        "scripts": input.get("scripts").cloned().unwrap_or_else(|| json!([])),
        "trackedFolders": input.get("trackedFolders").cloned().unwrap_or_else(|| json!([])),
        "pinnedAt": null,
        "archivedAt": null,
        "createdAt": timestamp,
        "updatedAt": timestamp,
    })
}

fn thread_shell(input: &Value) -> Value {
    let timestamp = now();
    let id = input["threadId"].clone();
    json!({
        "createdBy": input.get("createdBy").cloned().unwrap_or_else(|| json!("user")),
        "creationSource": input.get("creationSource").cloned().unwrap_or_else(|| json!("web")),
        "id": id,
        "projectId": input["projectId"],
        "title": input["title"],
        "providerInstanceId": format!("provider-instance-{}", Uuid::new_v4()),
        "modelSelection": input["modelSelection"],
        "runtimeMode": input["runtimeMode"],
        "interactionMode": input["interactionMode"],
        "branch": input.get("branch").cloned().unwrap_or(Value::Null),
        "worktreePath": input.get("worktreePath").cloned().unwrap_or(Value::Null),
        "linkedPullRequest": null,
        "pullRequests": [],
        "branchPullRequest": null,
        "issues": [],
        "lineage": {"rootThreadId": input["threadId"]},
        "status": "idle",
        "hasActionableProposedPlan": false,
        "pendingBackgroundTasks": [],
        "runningSubagentCount": 0,
        "providerInstanceHistory": [],
        "itemCount": 0,
        "visibleItemCount": 0,
        "createdAt": timestamp,
        "updatedAt": timestamp,
        "archivedAt": null,
        "settledAt": null,
        "pinnedAt": null,
        "tags": input.get("tags").cloned().unwrap_or_else(|| json!([])),
        "toolOverrides": input.get("toolOverrides").cloned().unwrap_or_else(|| json!([])),
        "initialMessage": input.get("initialMessage").cloned().unwrap_or(Value::Null),
    })
}

/// Durable project/thread shell state and invalidation broadcasts.
#[derive(Clone)]
pub struct OrchestrationStore {
    path: Arc<PathBuf>,
    state: Arc<RwLock<(u64, Value)>>,
    updates: broadcast::Sender<u64>,
}

impl Default for OrchestrationStore {
    fn default() -> Self {
        Self::new(home_dir().join("orchestration.json"))
    }
}

impl OrchestrationStore {
    pub fn new(path: PathBuf) -> Self {
        let state = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(empty_state);
        let (updates, _) = broadcast::channel(256);
        Self {
            path: Arc::new(path),
            state: Arc::new(RwLock::new((0, state))),
            updates,
        }
    }

    fn snapshot_value(&self) -> (u64, Value) {
        let (sequence, state) = self.state.read().expect("orchestration state").clone();
        let threads = state
            .get("threads")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|thread| thread.get("archivedAt").and_then(Value::as_str).is_none())
            .collect::<Vec<_>>();
        let archived = state
            .get("threads")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|thread| thread.get("archivedAt").and_then(Value::as_str).is_some())
            .collect::<Vec<_>>();
        let projects = state
            .get("projects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|project| project.get("deletedAt").and_then(Value::as_str).is_none())
            .collect::<Vec<_>>();
        (
            sequence,
            json!({
                "schemaVersion": 2,
                "snapshotSequence": sequence,
                "threads": threads,
                "archivedThreads": archived,
                "projects": projects,
            }),
        )
    }

    fn mutate<R>(
        &self,
        mutate: impl FnOnce(&mut Value) -> Result<R, RpcError>,
    ) -> Result<R, RpcError> {
        let mut guard = self.state.write().expect("orchestration state");
        let result = mutate(&mut guard.1)?;
        guard.0 += 1;
        let sequence = guard.0;
        write_json(&self.path, &guard.1).map_err(|error| {
            orchestration_error(format!("Failed to persist orchestration state: {error}"))
        })?;
        drop(guard);
        let _ = self.updates.send(sequence);
        Ok(result)
    }

    fn find_project(state: &Value, project_id: &str) -> Option<usize> {
        state
            .get("projects")
            .and_then(Value::as_array)?
            .iter()
            .position(|project| {
                project.get("id").and_then(Value::as_str) == Some(project_id)
                    && project.get("deletedAt").and_then(Value::as_str).is_none()
            })
    }

    fn find_thread(state: &Value, thread_id: &str) -> Option<usize> {
        state
            .get("threads")
            .and_then(Value::as_array)?
            .iter()
            .position(|thread| thread.get("id").and_then(Value::as_str) == Some(thread_id))
    }

    fn project_by_workspace<'a>(state: &'a Value, workspace_root: &str) -> Option<&'a Value> {
        state
            .get("projects")
            .and_then(Value::as_array)?
            .iter()
            .find(|project| {
                project.get("workspaceRoot").and_then(Value::as_str) == Some(workspace_root)
                    && project.get("deletedAt").and_then(Value::as_str).is_none()
            })
    }

    fn create_project(&self, input: Value) -> Result<Value, RpcError> {
        let command_id = input
            .get("commandId")
            .and_then(Value::as_str)
            .unwrap_or("project.create")
            .to_string();
        let title = input
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let workspace_root = input
            .get("workspaceRoot")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if title.is_empty() || workspace_root.is_empty() {
            return Err(project_error(
                &command_id,
                "Project title and workspaceRoot are required.",
            ));
        }
        let root = Path::new(&workspace_root);
        if !root.exists() {
            if input.get("createWorkspaceRootIfMissing") == Some(&Value::Bool(true)) {
                std::fs::create_dir_all(root).map_err(|error| {
                    project_error(
                        &command_id,
                        format!("Could not create workspace root: {error}"),
                    )
                })?;
            } else {
                return Err(project_error(&command_id, "Workspace root does not exist."));
            }
        }
        if !root.is_dir() {
            return Err(project_error(
                &command_id,
                "Workspace root is not a directory.",
            ));
        }
        let workspace_root = std::fs::canonicalize(root)
            .unwrap_or_else(|_| root.to_path_buf())
            .to_string_lossy()
            .into_owned();
        let mut input = input;
        input["workspaceRoot"] = json!(workspace_root);
        if input.get("projectId").and_then(Value::as_str).is_none() {
            input["projectId"] = json!(Uuid::new_v4().to_string());
        }
        let project = project_shell(&input);
        self.mutate(|state| {
            if Self::project_by_workspace(state, project["workspaceRoot"].as_str().unwrap_or(""))
                .is_some()
            {
                return Err(project_error(
                    &command_id,
                    "A project already exists for this workspace root.",
                ));
            }
            if Self::find_project(state, project["id"].as_str().unwrap_or("")).is_some() {
                return Err(project_error(
                    &command_id,
                    "A project with this id already exists.",
                ));
            }
            state
                .get_mut("projects")
                .and_then(Value::as_array_mut)
                .expect("projects array")
                .push(project.clone());
            Ok(project.clone())
        })
    }

    fn update_project(&self, input: Value) -> Result<Value, RpcError> {
        let command_id = input
            .get("commandId")
            .and_then(Value::as_str)
            .unwrap_or("project.update")
            .to_string();
        let project_id = input
            .get("projectId")
            .and_then(Value::as_str)
            .ok_or_else(|| project_error(&command_id, "projectId is required."))?
            .to_string();
        self.mutate(|state| {
            let index = Self::find_project(state, &project_id)
                .ok_or_else(|| project_error(&command_id, "Project not found."))?;
            let projects = state
                .get_mut("projects")
                .and_then(Value::as_array_mut)
                .expect("projects array");
            let project = &mut projects[index];
            let object = project.as_object_mut().expect("project object");
            let scalar_fields = [
                ("title", "title"),
                ("workspaceRoot", "workspaceRoot"),
                ("defaultModelSelection", "defaultModelSelection"),
                ("autoPull", "autoPull"),
                ("projectIcon", "projectIcon"),
                ("faviconPath", "faviconPath"),
                ("defaultThreadEnvMode", "defaultThreadEnvMode"),
                ("scripts", "scripts"),
                ("trackedFolders", "trackedFolders"),
            ];
            for (input_key, output_key) in scalar_fields {
                if let Some(value) = input.get(input_key) {
                    object.insert(output_key.into(), value.clone());
                }
            }
            if let Some(pinned) = input.get("pinned").and_then(Value::as_bool) {
                object.insert(
                    "pinnedAt".into(),
                    if pinned { json!(now()) } else { Value::Null },
                );
            }
            if let Some(archived) = input.get("archived").and_then(Value::as_bool) {
                object.insert(
                    "archivedAt".into(),
                    if archived { json!(now()) } else { Value::Null },
                );
            }
            if let Some(track) = input.get("trackFolders").and_then(Value::as_array) {
                let tracked = object
                    .entry("trackedFolders".to_string())
                    .or_insert_with(|| json!([]));
                if let Some(existing) = tracked.as_array_mut() {
                    for folder in track {
                        let path = folder.get("path").and_then(Value::as_str);
                        if path.is_some()
                            && !existing
                                .iter()
                                .any(|old| old.get("path").and_then(Value::as_str) == path)
                        {
                            existing.push(folder.clone());
                        }
                    }
                }
            }
            if let Some(untrack) = input.get("untrackFolders").and_then(Value::as_array) {
                if let Some(existing) = object
                    .get_mut("trackedFolders")
                    .and_then(Value::as_array_mut)
                {
                    let paths = untrack.iter().filter_map(Value::as_str).collect::<Vec<_>>();
                    existing.retain(|folder| {
                        !paths.contains(&folder.get("path").and_then(Value::as_str).unwrap_or(""))
                    });
                }
            }
            object.insert("updatedAt".into(), json!(now()));
            Ok(project.clone())
        })
    }

    fn delete_project(&self, input: Value) -> Result<Value, RpcError> {
        let command_id = input
            .get("commandId")
            .and_then(Value::as_str)
            .unwrap_or("project.delete")
            .to_string();
        let project_id = input
            .get("projectId")
            .and_then(Value::as_str)
            .ok_or_else(|| project_error(&command_id, "projectId is required."))?
            .to_string();
        let force = input.get("force") == Some(&Value::Bool(true));
        self.mutate(|state| {
            if !force
                && state
                    .get("threads")
                    .and_then(Value::as_array)
                    .is_some_and(|threads| {
                        threads.iter().any(|thread| {
                            thread.get("projectId").and_then(Value::as_str)
                                == Some(project_id.as_str())
                                && thread.get("archivedAt").and_then(Value::as_str).is_none()
                        })
                    })
            {
                return Err(project_error(
                    &command_id,
                    "Project has active threads. Archive or delete them first, or use force.",
                ));
            }
            let index = Self::find_project(state, &project_id)
                .ok_or_else(|| project_error(&command_id, "Project not found."))?;
            let projects = state
                .get_mut("projects")
                .and_then(Value::as_array_mut)
                .expect("projects array");
            let project = &mut projects[index];
            project["deletedAt"] = json!(now());
            project["updatedAt"] = json!(now());
            Ok(project.clone())
        })
    }

    fn mutate_project(&self, payload: Value) -> Result<RpcReply, RpcError> {
        let mutation_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let project = match mutation_type {
            "project.create" => self.create_project(payload)?,
            "project.update" => self.update_project(payload)?,
            "project.delete" => self.delete_project(payload)?,
            _ => {
                return Err(project_error(
                    "unknown",
                    format!("Unsupported project mutation {mutation_type}."),
                ))
            }
        };
        RpcReply::value(project)
    }

    fn dispatch_thread_command(&self, payload: Value) -> Result<RpcReply, RpcError> {
        let command_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let sequence = self.mutate(|state| {
            match command_type {
                "thread.create" => {
                    let project_id = payload
                        .get("projectId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| orchestration_error("projectId is required."))?;
                    if Self::find_project(state, project_id).is_none() {
                        return Err(orchestration_error("Project not found."));
                    }
                    let thread_id = payload
                        .get("threadId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| orchestration_error("threadId is required."))?;
                    if Self::find_thread(state, thread_id).is_some() {
                        return Err(orchestration_error("A thread with this id already exists."));
                    }
                    let thread = thread_shell(&payload);
                    state
                        .get_mut("threads")
                        .and_then(Value::as_array_mut)
                        .expect("threads array")
                        .push(thread);
                }
                "thread.archive"
                | "thread.unarchive"
                | "thread.delete"
                | "thread.settle"
                | "thread.unsettle"
                | "thread.pin"
                | "thread.unpin"
                | "thread.snooze"
                | "thread.unsnooze"
                | "thread.tag.set"
                | "thread.metadata.update"
                | "thread.runtime-mode.set"
                | "thread.interaction-mode.set"
                | "thread.model-selection.set"
                | "thread.mark-unread"
                | "thread.visit"
                | "thread.tool-overrides.set" => {
                    let thread_id = payload
                        .get("threadId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| orchestration_error("threadId is required."))?;
                    let index = Self::find_thread(state, thread_id)
                        .ok_or_else(|| orchestration_error("Thread not found."))?;
                    let threads = state
                        .get_mut("threads")
                        .and_then(Value::as_array_mut)
                        .expect("threads array");
                    let thread = &mut threads[index];
                    let object = thread.as_object_mut().expect("thread object");
                    match command_type {
                        "thread.archive" => {
                            object.insert("archivedAt".into(), json!(now()));
                        }
                        "thread.unarchive" => {
                            object.insert("archivedAt".into(), Value::Null);
                        }
                        "thread.delete" => {
                            threads.remove(index);
                            return Ok(());
                        }
                        "thread.settle" => {
                            object.insert(
                                "settledAt".into(),
                                payload
                                    .get("settledAt")
                                    .cloned()
                                    .unwrap_or_else(|| json!(now())),
                            );
                            object.insert("unsettledAt".into(), Value::Null);
                        }
                        "thread.unsettle" => {
                            object.insert("settledAt".into(), Value::Null);
                            object.insert("unsettledAt".into(), json!(now()));
                        }
                        "thread.pin" => {
                            object.insert("pinnedAt".into(), json!(now()));
                        }
                        "thread.unpin" => {
                            object.insert("pinnedAt".into(), Value::Null);
                            object.insert("pinOrderKey".into(), Value::Null);
                        }
                        "thread.snooze" => {
                            object.insert("snoozedAt".into(), json!(now()));
                            if let Some(until) = payload.get("snoozedUntil") {
                                object.insert("snoozedUntil".into(), until.clone());
                            }
                        }
                        "thread.unsnooze" => {
                            object.insert("snoozedAt".into(), Value::Null);
                            object.insert("snoozedUntil".into(), Value::Null);
                        }
                        "thread.tag.set" => {
                            if let Some(tags) = payload.get("tags") {
                                object.insert("tags".into(), tags.clone());
                            }
                        }
                        "thread.metadata.update" => {
                            for key in ["title", "branch", "worktreePath"] {
                                if let Some(value) = payload.get(key) {
                                    object.insert(key.into(), value.clone());
                                }
                            }
                        }
                        "thread.runtime-mode.set" => {
                            if let Some(value) = payload.get("runtimeMode") {
                                object.insert("runtimeMode".into(), value.clone());
                            }
                        }
                        "thread.interaction-mode.set" => {
                            if let Some(value) = payload.get("interactionMode") {
                                object.insert("interactionMode".into(), value.clone());
                            }
                        }
                        "thread.model-selection.set" => {
                            if let Some(value) = payload.get("modelSelection") {
                                object.insert("modelSelection".into(), value.clone());
                            }
                        }
                        "thread.mark-unread" => {
                            object.insert("lastVisitedAt".into(), Value::Null);
                        }
                        "thread.visit" => {
                            object.insert("lastVisitedAt".into(), json!(now()));
                        }
                        "thread.tool-overrides.set" => {
                            if let Some(value) = payload.get("toolOverrides") {
                                object.insert("toolOverrides".into(), value.clone());
                            }
                        }
                        _ => {}
                    }
                    object.insert("updatedAt".into(), json!(now()));
                }
                _ => {
                    return Err(orchestration_error(format!(
                        "Unsupported orchestration command {command_type}."
                    )))
                }
            }
            Ok(())
        })?;
        // mutate returns the unit result, so read the sequence after the mutation.
        let _ = sequence;
        let sequence = self.state.read().expect("orchestration state").0;
        RpcReply::value(json!({"sequence": sequence}))
    }

    fn shell_stream_item(&self) -> Value {
        let (_, snapshot) = self.snapshot_value();
        json!({
            "kind": "snapshot",
            "snapshot": snapshot,
        })
    }

    fn subscribe_shell(&self) -> RpcReply {
        let initial = self.shell_stream_item();
        let mut receiver = self.updates.subscribe();
        let store = self.clone();
        let updates = stream::unfold((receiver, 0u64), move |(mut receiver, last)| {
            let store = store.clone();
            async move {
                loop {
                    match receiver.recv().await {
                        Ok(sequence) if sequence != last => {
                            let item = store.shell_stream_item();
                            return Some((Ok(item), (receiver, sequence)));
                        }
                        Ok(_) => continue,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            }
        });
        let stream = stream::once(async move { Ok(initial) }).chain(updates);
        RpcReply::Stream(Box::pin(stream))
    }

    fn ensure_scratch(&self) -> Result<RpcReply, RpcError> {
        let root = home_dir().join("scratch");
        std::fs::create_dir_all(&root).map_err(|error| {
            orchestration_error(format!("Could not create scratch folder: {error}"))
        })?;
        let workspace = root.to_string_lossy().into_owned();
        if let Some(project) = self
            .state
            .read()
            .expect("orchestration state")
            .1
            .get("projects")
            .and_then(Value::as_array)
            .and_then(|projects| {
                projects.iter().find(|project| {
                    project.get("workspaceRoot").and_then(Value::as_str) == Some(workspace.as_str())
                        && project.get("deletedAt").and_then(Value::as_str).is_none()
                })
            })
            .cloned()
        {
            return RpcReply::value(json!({"projectId": project["id"]}));
        }
        let id = Uuid::new_v4().to_string();
        let project = self.create_project(json!({
            "commandId": format!("scratch-project:{id}"),
            "projectId": id,
            "title": "No project",
            "workspaceRoot": workspace,
            "createWorkspaceRootIfMissing": true,
        }))?;
        RpcReply::value(json!({"projectId": project["id"]}))
    }

    fn folder_words(name: &str) -> String {
        let mut out = String::new();
        let mut last_dash = true;
        for ch in name.to_lowercase().chars() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch);
                last_dash = false;
            } else if !last_dash {
                out.push('-');
                last_dash = true;
            }
            if out.len() >= 48 {
                break;
            }
        }
        out.trim_end_matches('-').to_string()
    }

    fn create_new(&self, input: Value) -> Result<RpcReply, RpcError> {
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            return Err(orchestration_error("Project name is required."));
        }
        let root = home_dir().join("projects");
        std::fs::create_dir_all(&root).map_err(|error| {
            orchestration_error(format!("Could not create projects folder: {error}"))
        })?;
        let base = Self::folder_words(&name);
        let base = if base.is_empty() {
            "project".into()
        } else {
            base
        };
        let mut workspace = None;
        for attempt in 1..=100 {
            let folder = if attempt == 1 {
                base.clone()
            } else {
                format!("{base}-{attempt}")
            };
            let candidate = root.join(folder);
            match std::fs::create_dir(&candidate) {
                Ok(()) => {
                    workspace = Some(candidate);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(orchestration_error(format!(
                        "Could not create project folder: {error}"
                    )))
                }
            }
        }
        let workspace =
            workspace.ok_or_else(|| orchestration_error("Every project folder name is taken."))?;
        use std::process::Command;
        let commit_error = (|| {
            let init = Command::new("git")
                .args(["init", "--initial-branch=main"])
                .current_dir(&workspace)
                .output()
                .ok()?;
            if !init.status.success() {
                return Some(String::from_utf8_lossy(&init.stderr).trim().to_string());
            }
            std::fs::create_dir_all(workspace.join("assets")).ok()?;
            let icon = format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\"><rect width=\"64\" height=\"64\" rx=\"14\" fill=\"#2563eb\"/><text x=\"32\" y=\"32\" dy=\"0.35em\" text-anchor=\"middle\" font-family=\"sans-serif\" font-size=\"26\" font-weight=\"600\" fill=\"#fff\">{}</text></svg>\n",
                name.chars().next().unwrap_or('?').to_uppercase()
            );
            std::fs::write(workspace.join("assets/icon.svg"), icon).ok()?;
            std::fs::write(
                workspace.join("README.md"),
                format!("<img src=\"assets/icon.svg\" width=\"64\" height=\"64\" alt=\"\">\n\n# {name}\n\nCreated in T3RS, an unofficial Rust port of T3 Code.\n"),
            )
            .ok()?;
            let add = Command::new("git")
                .args([
                    "-c",
                    "core.safecrlf=false",
                    "add",
                    "--force",
                    "--",
                    "README.md",
                    "assets/icon.svg",
                ])
                .current_dir(&workspace)
                .output()
                .ok()?;
            if !add.status.success() {
                return Some(String::from_utf8_lossy(&add.stderr).trim().to_string());
            }
            let commit = Command::new("git")
                .args(["commit", "--message", "Initial commit"])
                .current_dir(&workspace)
                .output()
                .ok()?;
            (!commit.status.success()).then(|| {
                let stderr = String::from_utf8_lossy(&commit.stderr);
                stderr
                    .lines()
                    .last()
                    .unwrap_or("Git could not make the first commit.")
                    .to_string()
            })
        })();
        let id = Uuid::new_v4().to_string();
        let project = self.create_project(json!({
            "commandId": format!("named-project:{id}"),
            "projectId": id,
            "title": name,
            "workspaceRoot": workspace.to_string_lossy(),
            "createWorkspaceRootIfMissing": true,
            "scripts": input.get("scripts").cloned().unwrap_or_else(|| json!([])),
        }))?;
        let mut result = json!({
            "projectId": project["id"],
            "workspaceRoot": project["workspaceRoot"],
        });
        if let Some(error) = commit_error.filter(|error| !error.is_empty()) {
            result["commitError"] = json!(error);
        }
        RpcReply::value(result)
    }
}

async fn projects_mutate(store: OrchestrationStore, payload: Value) -> Result<RpcReply, RpcError> {
    store.mutate_project(payload)
}

async fn dispatch(store: OrchestrationStore, payload: Value) -> Result<RpcReply, RpcError> {
    store.dispatch_thread_command(payload)
}

/// Registers durable shell orchestration methods.
pub fn register(router: &mut RpcRouter<()>, store: OrchestrationStore) {
    let mutate_store = store.clone();
    router
        .register(
            "projects.mutate",
            move |_call: RpcCall<()>, payload: Value| {
                let store = mutate_store.clone();
                async move { projects_mutate(store, payload).await }
            },
        )
        .expect("projects.mutate is a declared RPC");
    let dispatch_store = store.clone();
    router
        .register(
            "orchestration.dispatchCommand",
            move |_call: RpcCall<()>, payload: Value| {
                let store = dispatch_store.clone();
                async move { dispatch(store, payload).await }
            },
        )
        .expect("orchestration.dispatchCommand is a declared RPC");
    let subscribe_store = store.clone();
    router
        .register(
            "orchestration.subscribeShell",
            move |_call: RpcCall<()>, payload: Value| {
                let store = subscribe_store.clone();
                async move {
                    let _ = decode_payload::<t3rs_contracts::OrchestrationV2SubscribeShellInput>(
                        payload,
                    )?;
                    Ok(store.subscribe_shell())
                }
            },
        )
        .expect("orchestration.subscribeShell is a declared RPC");
    let scratch_store = store.clone();
    router
        .register(
            "projects.ensureScratch",
            move |_call: RpcCall<()>, _payload: Value| {
                let store = scratch_store.clone();
                async move { store.ensure_scratch() }
            },
        )
        .expect("projects.ensureScratch is a declared RPC");
    router
        .register(
            "projects.createNew",
            move |_call: RpcCall<()>, payload: Value| {
                let store = store.clone();
                async move { store.create_new(payload) }
            },
        )
        .expect("projects.createNew is a declared RPC");
}
