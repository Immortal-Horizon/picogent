//! Browser tools must run through the verified worker executor.

use neurust::agent::Agent;
use neurust::tool::{Tool, ToolContext};
use serde_json::json;
use std::path::Path;

fn context(dir: &Path) -> ToolContext {
    ToolContext {
        workspace_fs: None,
        identity: std::sync::Arc::new(neurust::identity::Identity::anonymous()),
        subagent: None,
        interaction: None,
        interrupt: None,
        shell: None,
        session_id: "ses_1".into(),
        message_id: "msg_1".into(),
        call_id: "call_1".into(),
        agent: Agent::fallback(),
        cwd: dir.to_path_buf(),
        workspace_root: dir.to_path_buf(),
        bus: neurust::Bus::new(8),
        permissions: None,
    }
}

/// Calling the tool directly bypasses the isolated browser worker and its
/// per-call egress fence. Keep that path closed even if Chromium is installed.
#[tokio::test]
async fn browser_refuses_direct_execution_without_the_isolated_egress_broker() {
    let dir = tempfile::tempdir().unwrap();
    let error = neurust_tools::tool::browser::BrowserTool::default()
        .execute(&context(dir.path()), json!({"action": "open", "url": "https://example.com/"}))
        .await
        .expect_err("direct browser execution must fail closed");

    match error {
        neurust::Error::Tool { tool, message } => {
            assert_eq!(tool, "browser");
            assert!(
                message.contains("require the isolated worker egress broker"),
                "unexpected browser error: {message}"
            );
        }
        error => panic!("unexpected direct-browser error: {error:?}"),
    }
}
