//! The terminal client keeps presentation state local while the daemon owns
//! durable agent state and MCP connections.

use picogent::runtime::Runtime;

struct DaemonChild(std::process::Child);

impl Drop for DaemonChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn ui_runtime_uses_only_the_redacted_daemon_config_snapshot() {
    let root = tempfile::tempdir().expect("temporary root");
    let workspace = root.path().join("workspace");
    let config = root.path().join("config");
    std::fs::create_dir_all(&workspace).expect("workspace directory");
    std::fs::create_dir_all(&config).expect("config directory");
    let database = root.path().join("user.db");

    // This integration binary has one test, so process environment overrides
    // are isolated from concurrent tests and cannot affect another process.
    // SAFETY: these process-local overrides are set before the daemon is spawned.
    unsafe {
        std::env::set_var("PICOGENT_CONFIG", &config);
        std::env::set_var("PICOGENT_DATA", root.path().join("data"));
        std::env::set_var("PICOGENT_STATE", root.path().join("state"));
        std::env::set_var("PICOGENT_DB", &database);
    }
    std::fs::write(
        workspace.join("picogent.json"),
        r#"{
            "model": "original/model",
            "provider": {
                "original": {
                    "api": "openai-compatible",
                    "baseURL": "https://example.invalid/v1",
                    "apiKey": "never-send-this-secret"
                }
            },
            "mcp": {
                "must-stay-in-daemon": {
                    "command": ["picogent-command-that-must-not-start"]
                }
            }
        }"#,
    )
    .expect("workspace config");

    let daemon = std::process::Command::new(env!("CARGO_BIN_EXE_picogent"))
        .arg("__daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn daemon");
    let mut daemon = DaemonChild(daemon);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let snapshot = loop {
        match picogent::daemon::workspace_config_snapshot(&workspace).await {
            Ok(snapshot) => break snapshot,
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(error) => panic!("daemon did not serve config snapshot: {error}"),
        }
    };
    assert!(!serde_json::to_string(&snapshot).unwrap().contains("never-send-this-secret"));

    // Change the source after the daemon loaded it. A client-side config load
    // would observe this new value instead of the daemon's cached generation.
    std::fs::write(
        workspace.join("picogent.json"),
        r#"{"model":"client-read/model","provider":{"new":{"apiKey":"client-secret"}}}"#,
    )
    .expect("replace source config");
    let database_before_ui = std::fs::read(&database).expect("daemon database should exist");

    let runtime = Runtime::new_ui_client(workspace.clone()).await.expect("UI client runtime");
    let mcp = runtime.mcp.lock().await.clone();

    assert_eq!(mcp.server_count(), 0, "the UI attempted to own MCP connections");
    assert!(mcp.failures().is_empty(), "the UI attempted to connect to the configured MCP server");
    assert_eq!(
        std::fs::read(&database).expect("daemon database remains available"),
        database_before_ui,
        "the UI changed the daemon's durable database"
    );
    assert_eq!(runtime.config.model.as_deref(), Some("original/model"));
    assert!(!runtime.config.document.to_string().contains("client-secret"));
    let provider =
        picogent::tui::providers::ProviderDraft::from_config("original", &runtime.config.document);
    assert!(provider.api_key_configured, "redacted UI should know a key exists");
    assert!(provider.api_key.is_empty(), "redacted UI config must not contain the key");

    let edit = picogent::daemon::workspace_config_set(
        &runtime.cwd,
        picogent::config_model::ConfigArea::Project,
        "tui.themeMode",
        serde_json::json!("light"),
    )
    .await
    .expect("persist config through daemon");
    assert_eq!(edit["snapshot"]["tree"]["tui"]["themeMode"], "light");
    let source = std::fs::read_to_string(workspace.join("picogent.json"))
        .expect("source config should remain available");
    assert!(
        source.contains("client-secret"),
        "daemon config edit dropped another provider's secret"
    );
    picogent::daemon::stop().await.expect("stop test daemon");
    daemon.0.wait().expect("wait for daemon shutdown");
}
