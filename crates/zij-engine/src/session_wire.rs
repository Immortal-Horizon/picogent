//! Stable session fields returned in daemon RPC payloads.

#[must_use]
pub fn session_json(session: &neurust_store::Session) -> serde_json::Value {
    serde_json::json!({
        "id": session.id,
        "title": session.title,
        "agent": session.agent_id,
        "model": session.model_ref,
        "pinned": session.pinned,
        "created": session.created_at,
        "updated": session.updated_at,
        "tokens": session.tokens,
        "cost": session.cost,
    })
}

#[must_use]
pub fn age(created: i64, updated: i64) -> String {
    let seconds = ((updated - created) / 1000).max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}
