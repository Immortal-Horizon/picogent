//! Model-facing access to the durable coding-task list for the current session.

use futures_util::future::BoxFuture;
use neurust_core::tool::{Tool, ToolContext, ToolOutput};
use neurust_store::Store;
use picogent_protocol::coding_tasks::{TaskList, TaskRunOutcome};
use serde_json::{Value, json};
use std::sync::Arc;

const MAX_OUTPUT_CHARS: usize = 32 * 1024;

#[must_use]
pub fn coding_tasks_key(project: &str, session: &str) -> String {
    format!("picogent.coding_tasks.v1:{project}:{session}")
}

/// Updates the same session task list exposed by the TUI's `/tasks` command.
pub struct TodoTool {
    store: Arc<Store>,
}

impl TodoTool {
    #[must_use]
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    fn session_key(&self, session_id: &str) -> Result<String, String> {
        let session = self
            .store
            .session(session_id)
            .map_err(|error| format!("could not load session metadata: {error}"))?
            .ok_or_else(|| "the current session no longer exists".to_owned())?;
        Ok(coding_tasks_key(&session.project_id, session_id))
    }

    fn load(&self, session_id: &str) -> Result<TaskList, String> {
        let key = self.session_key(session_id)?;
        let Some(value) = self
            .store
            .get_kv(&key)
            .map_err(|error| format!("could not load session tasks: {error}"))?
        else {
            return Ok(TaskList::default());
        };
        let tasks: TaskList = serde_json::from_str(&value)
            .map_err(|error| format!("stored session tasks are invalid: {error}"))?;
        tasks.validate()?;
        Ok(tasks)
    }

    fn save(&self, session_id: &str, tasks: &TaskList) -> Result<(), String> {
        tasks.validate()?;
        let key = self.session_key(session_id)?;
        let value = serde_json::to_string(tasks).map_err(|error| error.to_string())?;
        self.store
            .set_kv(&key, &value)
            .map_err(|error| format!("could not save session tasks: {error}"))
    }

    fn apply(&self, session_id: &str, input: &Value) -> Result<TaskList, String> {
        let operation = input
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| "todo requires an `op`".to_owned())?;
        let mut tasks = self.load(session_id)?;
        match operation {
            "list" => return Ok(tasks),
            "add" => {
                let text = input
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "todo add requires `text`".to_owned())?;
                let depends_on = input
                    .get("depends_on")
                    .map(|value| {
                        value
                            .as_array()
                            .ok_or_else(|| {
                                "todo `depends_on` must be an array of task IDs".to_owned()
                            })?
                            .iter()
                            .map(|id| {
                                id.as_u64().ok_or_else(|| {
                                    "todo dependency IDs must be unsigned integers".to_owned()
                                })
                            })
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()?
                    .unwrap_or_default();
                tasks.add(text, depends_on)?;
            }
            "complete" | "done" | "reopen" => {
                let id = task_id(input)?;
                tasks.set_complete(id, operation != "reopen")?;
            }
            "remove" => {
                let id = task_id(input)?;
                tasks.remove(id)?;
            }
            "clear" => {
                if tasks.tasks.iter().any(|task| {
                    task.last_run.as_ref().is_some_and(|run| {
                        matches!(run.outcome, TaskRunOutcome::Queued | TaskRunOutcome::Running)
                    })
                }) {
                    return Err("cannot clear tasks while one task run is active".to_owned());
                }
                tasks = TaskList::default();
            }
            _ => return Err("todo op must be list, add, complete, reopen, remove, or clear".into()),
        }
        self.save(session_id, &tasks)?;
        Ok(tasks)
    }
}

fn task_id(input: &Value) -> Result<u64, String> {
    input
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| "todo operation requires a positive numeric `id`".to_owned())
}

impl Tool for TodoTool {
    fn name(&self) -> &'static str {
        "todo"
    }

    fn description(&self) -> &'static str {
        "Manage the current session's durable coding task list."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "op": {"type": "string", "enum": ["list", "add", "complete", "reopen", "remove", "clear"]},
                "id": {"type": "integer", "minimum": 1},
                "text": {"type": "string", "minLength": 1, "maxLength": 500},
                "depends_on": {"type": "array", "maxItems": 200, "items": {"type": "integer", "minimum": 1}}
            },
            "required": ["op"]
        })
    }

    fn permission_action(&self) -> &'static str {
        "task"
    }

    fn runs_in_daemon(&self) -> bool {
        true
    }

    fn guidance(&self) -> &'static str {
        "Use todo to keep the session's implementation checklist current."
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolContext,
        input: Value,
    ) -> BoxFuture<'a, neurust_core::Result<ToolOutput>> {
        Box::pin(async move {
            let tasks = self
                .apply(&ctx.session_id, &input)
                .map_err(|error| neurust_core::Error::tool(self.name(), error))?;
            let encoded = serde_json::to_string_pretty(&tasks)
                .map_err(|error| neurust_core::Error::tool(self.name(), error.to_string()))?;
            let text = if encoded.chars().count() > MAX_OUTPUT_CHARS {
                format!("{}…", encoded.chars().take(MAX_OUTPUT_CHARS - 1).collect::<String>())
            } else {
                encoded
            };
            Ok(ToolOutput { text, attachments: Vec::new(), metadata: json!({"tasks": tasks}) })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_has_bounded_operations_and_task_fields() {
        let schema = TodoTool::new(Arc::new(Store::memory().expect("store"))).schema();
        assert_eq!(schema["properties"]["op"]["enum"][0], "list");
        assert_eq!(schema["properties"]["text"]["maxLength"], 500);
        assert_eq!(schema["properties"]["depends_on"]["maxItems"], 200);
    }
}
