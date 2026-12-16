//! Session-scoped implementation plans, persisted by the daemon.

use serde::{Deserialize, Serialize};

pub const MAX_STEPS: usize = 200;
pub const MAX_STEP_CHARS: usize = 500;
pub const MAX_PLAN_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub task: String,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub approved: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub text: String,
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub depends_on: Vec<usize>,
}

impl Plan {
    pub fn validate(&self) -> Result<(), String> {
        if self.task.trim().is_empty() {
            return Err("plan task cannot be empty".into());
        }
        if self.steps.is_empty() || self.steps.len() > MAX_STEPS {
            return Err(format!("plan must contain between 1 and {MAX_STEPS} steps"));
        }
        if self
            .steps
            .iter()
            .any(|step| step.text.trim().is_empty() || step.text.chars().count() > MAX_STEP_CHARS)
        {
            return Err(format!("plan steps must contain 1 to {MAX_STEP_CHARS} characters"));
        }
        for (index, step) in self.steps.iter().enumerate() {
            let mut seen = std::collections::HashSet::new();
            for dependency in &step.depends_on {
                if *dependency == 0 || *dependency > self.steps.len() || *dependency == index + 1 {
                    return Err(format!("plan step {} has an invalid dependency", index + 1));
                }
                if !seen.insert(dependency) {
                    return Err(format!("plan step {} repeats a dependency", index + 1));
                }
                if step.complete && !self.steps[*dependency - 1].complete {
                    return Err(format!(
                        "plan step {} is complete while dependency {dependency} is incomplete",
                        index + 1
                    ));
                }
            }
        }
        let mut marks = vec![0; self.steps.len()];
        for index in 0..self.steps.len() {
            if has_cycle(index, &self.steps, &mut marks) {
                return Err("plan dependencies contain a cycle".into());
            }
        }
        let encoded = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        if encoded.len() > MAX_PLAN_BYTES {
            return Err(format!("plan exceeds the {MAX_PLAN_BYTES}-byte limit"));
        }
        Ok(())
    }
}

fn has_cycle(index: usize, steps: &[Step], marks: &mut [u8]) -> bool {
    match marks[index] {
        1 => return true,
        2 => return false,
        _ => marks[index] = 1,
    }
    for dependency in &steps[index].depends_on {
        if has_cycle(dependency - 1, steps, marks) {
            return true;
        }
    }
    marks[index] = 2;
    false
}

pub(crate) fn key(project: &str, session: &str) -> String {
    format!("picogent.coding_plan.v1:{project}:{session}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_bounded_plan_and_rejects_empty_or_oversized_steps() {
        let plan = Plan {
            task: "add a feature".into(),
            steps: vec![Step {
                text: "write code".into(),
                complete: false,
                depends_on: Vec::new(),
            }],
            approved: false,
        };
        assert!(plan.validate().is_ok());

        let empty = Plan { task: "task".into(), steps: Vec::new(), approved: false };
        assert!(empty.validate().is_err());

        let oversized = Plan {
            task: "task".into(),
            steps: vec![Step {
                text: "x".repeat(MAX_STEP_CHARS + 1),
                complete: false,
                depends_on: Vec::new(),
            }],
            approved: false,
        };
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn plans_default_to_unapproved_when_loading_older_records() {
        let plan: Plan =
            serde_json::from_str(r#"{"task":"task","steps":[{"text":"step","complete":false}]}"#)
                .expect("legacy plan fields remain readable");
        assert!(!plan.approved);
    }

    #[test]
    fn plans_reject_invalid_and_cyclic_dependencies() {
        let invalid = Plan {
            task: "task".into(),
            steps: vec![
                Step { text: "first".into(), complete: false, depends_on: vec![3] },
                Step { text: "second".into(), complete: false, depends_on: Vec::new() },
            ],
            approved: false,
        };
        assert!(invalid.validate().is_err());
        let cycle = Plan {
            task: "task".into(),
            steps: vec![
                Step { text: "first".into(), complete: false, depends_on: vec![2] },
                Step { text: "second".into(), complete: false, depends_on: vec![1] },
            ],
            approved: false,
        };
        assert!(cycle.validate().is_err());

        let incomplete_dependency = Plan {
            task: "task".into(),
            steps: vec![
                Step { text: "first".into(), complete: false, depends_on: Vec::new() },
                Step { text: "second".into(), complete: true, depends_on: vec![1] },
            ],
            approved: false,
        };
        assert!(incomplete_dependency.validate().is_err());
    }
}
