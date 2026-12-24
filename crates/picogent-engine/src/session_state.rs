//! Storage keys for session state whose serialized models live in the protocol.

pub(crate) fn coding_plan_key(project: &str, session: &str) -> String {
    format!("picogent.coding_plan.v1:{project}:{session}")
}

pub(crate) fn coding_tasks_key(project: &str, session: &str) -> String {
    format!("picogent.coding_tasks.v1:{project}:{session}")
}
