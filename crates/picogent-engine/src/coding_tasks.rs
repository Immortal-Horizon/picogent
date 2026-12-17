//! Durable session task lists, separate from scheduled daemon tasks.

use serde::{Deserialize, Serialize};

pub const MAX_TASKS: usize = 200;
pub const MAX_TASK_CHARS: usize = 500;
pub const MAX_TASKS_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskList {
    pub next_id: u64,
    pub tasks: Vec<Task>,
}

impl Default for TaskList {
    fn default() -> Self {
        Self { next_id: 1, tasks: Vec::new() }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: u64,
    pub text: String,
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub depends_on: Vec<u64>,
}

impl TaskList {
    pub fn validate(&self) -> Result<(), String> {
        if self.tasks.len() > MAX_TASKS {
            return Err(format!("task list exceeds {MAX_TASKS} items"));
        }
        let mut ids = std::collections::HashSet::new();
        if self.tasks.iter().any(|task| {
            task.id == 0
                || task.text.trim().is_empty()
                || task.text.chars().count() > MAX_TASK_CHARS
                || !ids.insert(task.id)
        }) {
            return Err(format!(
                "task IDs must be unique and task text must contain 1 to {MAX_TASK_CHARS} characters"
            ));
        }
        if self.next_id == 0 || self.tasks.iter().any(|task| task.id >= self.next_id) {
            return Err("next task ID must be greater than every saved task ID".into());
        }
        let by_id = self
            .tasks
            .iter()
            .map(|task| (task.id, task))
            .collect::<std::collections::HashMap<_, _>>();
        for task in &self.tasks {
            let mut seen = std::collections::HashSet::new();
            for dependency in &task.depends_on {
                if *dependency == task.id
                    || !by_id.contains_key(dependency)
                    || !seen.insert(dependency)
                {
                    return Err(format!("task {} has an invalid dependency", task.id));
                }
                if task.complete && !by_id[dependency].complete {
                    return Err(format!(
                        "task {} is complete while a dependency is incomplete",
                        task.id
                    ));
                }
            }
        }
        let mut marks = std::collections::HashMap::new();
        for task in &self.tasks {
            if task_has_cycle(task.id, &by_id, &mut marks) {
                return Err("task dependencies contain a cycle".into());
            }
        }
        let encoded = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        if encoded.len() > MAX_TASKS_BYTES {
            return Err(format!("task list exceeds the {MAX_TASKS_BYTES}-byte limit"));
        }
        Ok(())
    }

    pub fn add(&mut self, text: &str, depends_on: Vec<u64>) -> Result<u64, String> {
        let id = self.next_id;
        let next_id = id.checked_add(1).ok_or("task ID space exhausted")?;
        let mut candidate = self.clone();
        candidate.next_id = next_id;
        candidate.tasks.push(Task {
            id,
            text: text.trim().to_owned(),
            complete: false,
            depends_on,
        });
        candidate.validate()?;
        *self = candidate;
        Ok(id)
    }

    pub fn set_complete(&mut self, id: u64, complete: bool) -> Result<(), String> {
        let index = self
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| format!("task {id} does not exist"))?;
        if complete
            && self.tasks[index].depends_on.iter().any(|dependency| {
                self.tasks
                    .iter()
                    .find(|task| task.id == *dependency)
                    .is_none_or(|task| !task.complete)
            })
        {
            return Err(format!("complete task {id}'s dependencies first"));
        }
        if !complete && self.tasks.iter().any(|task| task.complete && task.depends_on.contains(&id))
        {
            return Err(format!("reopen completed tasks that depend on {id} first"));
        }
        let mut candidate = self.clone();
        candidate.tasks[index].complete = complete;
        candidate.validate()?;
        *self = candidate;
        Ok(())
    }

    pub fn remove(&mut self, id: u64) -> Result<(), String> {
        if self.tasks.iter().any(|task| task.depends_on.contains(&id)) {
            return Err(format!("remove tasks that depend on {id} first"));
        }
        let index = self
            .tasks
            .iter()
            .position(|task| task.id == id)
            .ok_or_else(|| format!("task {id} does not exist"))?;
        let mut candidate = self.clone();
        candidate.tasks.remove(index);
        candidate.validate()?;
        *self = candidate;
        Ok(())
    }
}

fn task_has_cycle(
    id: u64,
    tasks: &std::collections::HashMap<u64, &Task>,
    marks: &mut std::collections::HashMap<u64, u8>,
) -> bool {
    match marks.get(&id).copied().unwrap_or_default() {
        1 => return true,
        2 => return false,
        _ => {
            marks.insert(id, 1);
        }
    }
    let Some(task) = tasks.get(&id) else { return true };
    for dependency in &task.depends_on {
        if task_has_cycle(*dependency, tasks, marks) {
            return true;
        }
    }
    marks.insert(id, 2);
    false
}

pub(crate) fn key(project: &str, session: &str) -> String {
    format!("picogent.coding_tasks.v1:{project}:{session}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_persist_stable_ids_and_gate_completion_on_dependencies() {
        let mut tasks = TaskList { next_id: 1, tasks: Vec::new() };
        let first = tasks.add("inspect", Vec::new()).unwrap();
        let second = tasks.add("implement", vec![first]).unwrap();
        assert!(tasks.set_complete(second, true).is_err());
        tasks.set_complete(first, true).unwrap();
        tasks.set_complete(second, true).unwrap();
        assert!(tasks.set_complete(first, false).is_err());
        assert_eq!(tasks.tasks[1].id, second);
        assert!(tasks.validate().is_ok());
    }

    #[test]
    fn task_list_rejects_missing_dependencies_and_oversized_text() {
        let list = TaskList {
            next_id: 2,
            tasks: vec![Task { id: 1, text: "valid".into(), complete: false, depends_on: vec![9] }],
        };
        assert!(list.validate().is_err());
        list.tasks[0].depends_on.clear();
        list.tasks[0].text = "x".repeat(MAX_TASK_CHARS + 1);
        assert!(list.validate().is_err());
    }

    #[test]
    fn task_list_rejects_dependency_cycles_without_mutating_on_failed_add() {
        let list = TaskList {
            next_id: 3,
            tasks: vec![
                Task { id: 1, text: "first".into(), complete: false, depends_on: vec![2] },
                Task { id: 2, text: "second".into(), complete: false, depends_on: vec![1] },
            ],
        };
        assert!(list.validate().is_err());
        let mut empty = TaskList::default();
        assert!(empty.add("", Vec::new()).is_err());
        assert_eq!(empty, TaskList::default());
    }
}
