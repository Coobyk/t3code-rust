//! Questions, todo lists, task lists and proposed plans read from Claude tool calls.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use t3rs_contracts::{
    OrchestrationV2PlanStep, OrchestrationV2PlanStepStatus, OrchestrationV2UserInputQuestion,
    OrchestrationV2UserInputQuestionOptionsItem,
};

fn trimmed<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The questions of an `AskUserQuestion` call; malformed entries are dropped.
pub fn user_input_questions(input: &Value) -> Vec<OrchestrationV2UserInputQuestion> {
    let Some(questions) = input.get("questions").and_then(Value::as_array) else {
        return Vec::new();
    };
    questions
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let question = trimmed(entry, "question")?;
            let header = trimmed(entry, "header")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Question {}", index + 1));
            let options = entry
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|option| {
                            let label = trimmed(option, "label")?;
                            Some(OrchestrationV2UserInputQuestionOptionsItem {
                                label: label.to_owned(),
                                description: trimmed(option, "description")
                                    .unwrap_or(label)
                                    .to_owned(),
                                value: None,
                                preview: option
                                    .get("preview")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(OrchestrationV2UserInputQuestion {
                // Claude keys answers by the question text.
                id: question.to_owned(),
                header,
                question: question.to_owned(),
                options,
                multi_select: Some(entry.get("multiSelect").and_then(Value::as_bool) == Some(true)),
                min_selections: None,
                allow_custom_answer: None,
                initial_answer: None,
                required: None,
            })
        })
        .collect()
}

/// Answers in the shape `AskUserQuestion` expects: one string per question.
pub fn user_input_answers(answers: &Map<String, Value>) -> Map<String, Value> {
    answers
        .iter()
        .map(|(question, answer)| {
            let text = match answer {
                Value::Array(values) => values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            (question.clone(), Value::String(text))
        })
        .collect()
}

fn step(
    id: String,
    text: String,
    status: OrchestrationV2PlanStepStatus,
) -> OrchestrationV2PlanStep {
    OrchestrationV2PlanStep {
        id,
        text,
        status,
        duration_anchor_at: None,
        duration_ms: None,
    }
}

fn task_status(value: Option<&Value>) -> Option<OrchestrationV2PlanStepStatus> {
    match value?.as_str()? {
        "pending" => Some(OrchestrationV2PlanStepStatus::Pending),
        "in_progress" => Some(OrchestrationV2PlanStepStatus::Running),
        "completed" => Some(OrchestrationV2PlanStepStatus::Completed),
        _ => None,
    }
}

/// The steps of a `TodoWrite` call.
pub fn todo_steps(input: &Value) -> Vec<OrchestrationV2PlanStep> {
    let Some(todos) = input.get("todos").and_then(Value::as_array) else {
        return Vec::new();
    };
    todos
        .iter()
        .enumerate()
        .filter_map(|(index, todo)| {
            let text = trimmed(todo, "content")?;
            let status =
                task_status(todo.get("status")).unwrap_or(OrchestrationV2PlanStepStatus::Pending);
            Some(step(format!("todo-{index}"), text.to_owned(), status))
        })
        .collect()
}

/// The plan text of an `ExitPlanMode` call.
pub fn proposed_plan(input: &Value) -> Option<String> {
    trimmed(input, "plan").map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEntry {
    pub text: String,
    pub status: OrchestrationV2PlanStepStatus,
}

/// Claude's task list in creation order, keyed by native task id.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskList(Vec<(String, TaskEntry)>);

pub const TASK_TOOL_NAMES: [&str; 3] = ["TaskCreate", "TaskUpdate", "TaskList"];

impl TaskList {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&TaskEntry> {
        self.0
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, entry)| entry)
    }

    fn set(&mut self, id: &str, entry: TaskEntry) {
        match self.0.iter_mut().find(|(key, _)| key == id) {
            Some((_, existing)) => *existing = entry,
            None => self.0.push((id.to_owned(), entry)),
        }
    }

    pub fn steps(&self) -> Vec<OrchestrationV2PlanStep> {
        self.0
            .iter()
            .map(|(id, task)| step(format!("task-{id}"), task.text.clone(), task.status.clone()))
            .collect()
    }

    /// The list after a task tool call, or `None` when the call changed nothing.
    pub fn apply_tool(&self, tool_name: &str, input: &Value, result: &Value) -> Option<TaskList> {
        match tool_name {
            "TaskList" => {
                let listed = result.get("tasks")?.as_array()?;
                let mut next = TaskList::default();
                for task in listed {
                    if let (Some(id), Some(text), Some(status)) = (
                        trimmed(task, "id"),
                        trimmed(task, "subject"),
                        task_status(task.get("status")),
                    ) {
                        next.set(
                            id,
                            TaskEntry {
                                text: text.to_owned(),
                                status,
                            },
                        );
                    }
                }
                (!(next.is_empty() && self.is_empty())).then_some(next)
            }
            "TaskCreate" => {
                let created = result.get("task");
                let from_text = created_task_from_text(result);
                let id = created
                    .and_then(|task| trimmed(task, "id"))
                    .map(str::to_owned)
                    .or_else(|| from_text.as_ref().map(|(id, _)| id.clone()))?;
                let text = created
                    .and_then(|task| trimmed(task, "subject"))
                    .map(str::to_owned)
                    .or_else(|| from_text.map(|(_, subject)| subject))
                    .or_else(|| trimmed(input, "subject").map(str::to_owned))?;
                let mut next = self.clone();
                next.set(
                    &id,
                    TaskEntry {
                        text,
                        status: OrchestrationV2PlanStepStatus::Pending,
                    },
                );
                Some(next)
            }
            "TaskUpdate" => {
                if result.get("success").and_then(Value::as_bool) == Some(false)
                    || result
                        .as_str()
                        .is_some_and(|text| !text.starts_with("Updated task #"))
                {
                    return None;
                }
                let id = trimmed(input, "taskId").or_else(|| trimmed(result, "taskId"))?;
                let task = self.get(id)?;
                let native_status = input.get("status");
                if native_status.and_then(Value::as_str) == Some("deleted") {
                    let mut next = self.clone();
                    next.0.retain(|(key, _)| key != id);
                    return Some(next);
                }
                let entry = TaskEntry {
                    text: trimmed(input, "subject").unwrap_or(&task.text).to_owned(),
                    status: task_status(native_status).unwrap_or_else(|| task.status.clone()),
                };
                if entry == *task {
                    return None;
                }
                let mut next = self.clone();
                next.set(id, entry);
                Some(next)
            }
            _ => None,
        }
    }
}

/// Subagent results carry only the text "Task #3 created successfully: <subject>".
fn created_task_from_text(result: &Value) -> Option<(String, String)> {
    let rest = result.as_str()?.strip_prefix("Task #")?;
    let (id, subject) = rest.split_once(" created successfully: ")?;
    let subject = subject.trim();
    (!id.is_empty() && !id.contains(char::is_whitespace) && !subject.is_empty())
        .then(|| (id.to_owned(), subject.to_owned()))
}

/// The id Claude Code files this thread's tasks under.
pub fn task_list_id(configured: Option<&str>, thread_id: &str) -> String {
    configured
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or(thread_id)
        .to_owned()
}

pub fn task_list_directory(config_dir: &Path, list_id: &str) -> PathBuf {
    let safe: String = list_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    config_dir.join("tasks").join(safe)
}

/// Reads the task files Claude Code keeps on disk; `None` when the directory is unreadable.
pub async fn read_task_list(directory: &Path) -> Option<TaskList> {
    let mut entries = tokio::fs::read_dir(directory).await.ok()?;
    let mut names: Vec<(u64, PathBuf)> = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        if !stem.is_empty() && stem.bytes().all(|byte| byte.is_ascii_digit()) {
            if let Ok(number) = stem.parse() {
                names.push((number, entry.path()));
            }
        }
    }
    names.sort();
    let mut tasks = TaskList::default();
    for (_, path) in names {
        let Ok(contents) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let Ok(task) = serde_json::from_str::<Value>(&contents) else {
            continue;
        };
        let internal = task
            .get("metadata")
            .and_then(|metadata| metadata.get("_internal"))
            .is_some_and(|flag| !matches!(flag, Value::Null | Value::Bool(false)));
        if internal {
            continue;
        }
        if let (Some(id), Some(subject), Some(status)) = (
            trimmed(&task, "id"),
            trimmed(&task, "subject"),
            task_status(task.get("status")),
        ) {
            tasks.set(
                id,
                TaskEntry {
                    text: subject.to_owned(),
                    status,
                },
            );
        }
    }
    Some(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use OrchestrationV2PlanStepStatus as Status;

    #[test]
    fn reads_questions_and_formats_answers() {
        let questions = user_input_questions(&json!({"questions": [
            {"question": " Which db? ", "options": [{"label": "pg"}, {"label": " "}, {"label": "sqlite", "description": "file", "preview": "x"}], "multiSelect": true},
            {"question": ""},
            {"question": "Why?", "header": "Reason"}
        ]}));
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].header, "Question 1");
        assert_eq!(questions[0].options.len(), 2);
        assert_eq!(questions[0].options[0].description, "pg");
        assert_eq!(questions[0].multi_select, Some(true));
        assert_eq!(questions[1].header, "Reason");
        let answers = user_input_answers(
            json!({"Which db?": ["pg", "sqlite"], "Why?": "speed", "n": 3, "none": null})
                .as_object()
                .unwrap(),
        );
        assert_eq!(answers["Which db?"], "pg, sqlite");
        assert_eq!(answers["n"], "3");
        assert_eq!(answers["none"], "");
    }

    #[test]
    fn reads_todos_and_plans() {
        let steps = todo_steps(&json!({"todos": [
            {"content": "a", "status": "completed"},
            {"content": " "},
            {"content": "b", "status": "in_progress"},
            {"content": "c", "status": "weird"}
        ]}));
        assert_eq!(
            steps
                .iter()
                .map(|s| (s.id.as_str(), s.status.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("todo-0", Status::Completed),
                ("todo-2", Status::Running),
                ("todo-3", Status::Pending)
            ]
        );
        assert_eq!(
            proposed_plan(&json!({"plan": "  do it "})).as_deref(),
            Some("do it")
        );
        assert_eq!(proposed_plan(&json!({"plan": " "})), None);
    }

    #[test]
    fn task_tools_update_the_list() {
        let empty = TaskList::default();
        assert_eq!(
            empty.apply_tool("TaskList", &json!({}), &json!({"tasks": []})),
            None
        );
        let created = empty
            .apply_tool(
                "TaskCreate",
                &json!({"subject": "fallback"}),
                &json!("Task #3 created successfully: Write tests"),
            )
            .unwrap();
        assert_eq!(created.get("3").unwrap().text, "Write tests");
        let structured = created
            .apply_tool(
                "TaskCreate",
                &json!({}),
                &json!({"task": {"id": "4", "subject": "Ship"}}),
            )
            .unwrap();
        assert_eq!(structured.steps().len(), 2);
        let running = structured
            .apply_tool(
                "TaskUpdate",
                &json!({"taskId": "3", "status": "in_progress"}),
                &json!({"success": true}),
            )
            .unwrap();
        assert_eq!(running.get("3").unwrap().status, Status::Running);
        assert_eq!(
            running.apply_tool(
                "TaskUpdate",
                &json!({"taskId": "3", "status": "in_progress"}),
                &json!({})
            ),
            None
        );
        assert_eq!(
            running.apply_tool(
                "TaskUpdate",
                &json!({"taskId": "3", "status": "completed"}),
                &json!("Task not found")
            ),
            None
        );
        assert_eq!(
            running.apply_tool(
                "TaskUpdate",
                &json!({"taskId": "9", "status": "completed"}),
                &json!({})
            ),
            None
        );
        let deleted = running
            .apply_tool(
                "TaskUpdate",
                &json!({"taskId": "3", "status": "deleted"}),
                &json!({}),
            )
            .unwrap();
        assert_eq!(deleted.steps()[0].id, "task-4");
        let listed = deleted
            .apply_tool(
                "TaskList",
                &json!({}),
                &json!({"tasks": [{"id": "7", "subject": "x", "status": "pending"}, {"id": "8"}]}),
            )
            .unwrap();
        assert_eq!(listed.steps().len(), 1);
    }

    #[tokio::test]
    async fn reads_task_files_in_numeric_order() {
        let dir = std::env::temp_dir().join(format!("t3rs-claude-tasks-{}", uuid::Uuid::new_v4()));
        let tasks = task_list_directory(&dir, "thread/1");
        assert!(tasks.ends_with("tasks/thread-1"));
        tokio::fs::create_dir_all(&tasks).await.unwrap();
        for (name, body) in [
            (
                "10.json",
                json!({"id": "10", "subject": "later", "status": "pending"}),
            ),
            (
                "2.json",
                json!({"id": "2", "subject": "first", "status": "in_progress"}),
            ),
            (
                "3.json",
                json!({"id": "3", "subject": "hidden", "status": "pending", "metadata": {"_internal": true}}),
            ),
            (
                "notes.json",
                json!({"id": "x", "subject": "skip", "status": "pending"}),
            ),
        ] {
            tokio::fs::write(tasks.join(name), body.to_string())
                .await
                .unwrap();
        }
        tokio::fs::write(tasks.join("4.json"), "not json")
            .await
            .unwrap();
        let list = read_task_list(&tasks).await.unwrap();
        let steps = list.steps();
        assert_eq!(
            steps.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["task-2", "task-10"]
        );
        assert_eq!(steps[0].status, Status::Running);
        assert!(read_task_list(&dir.join("missing")).await.is_none());
        tokio::fs::remove_dir_all(&dir).await.unwrap();
        assert_eq!(task_list_id(Some("  "), "t1"), "t1");
        assert_eq!(task_list_id(Some("shared"), "t1"), "shared");
    }
}
