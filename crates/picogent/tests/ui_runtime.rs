//! The terminal client keeps presentation state local while the daemon owns
//! durable agent state and MCP connections.

#![allow(unsafe_code)]

use picogent_tui::runtime::UiRuntime;

mod test_daemon {
    include!("support/daemon_process.rs");
}

#[tokio::test]
async fn ui_runtime_uses_only_the_redacted_daemon_config_snapshot() {
    let root = tempfile::tempdir().expect("temporary root");
    let workspace = root.path().join("workspace");
    let config = root.path().join("config");
    std::fs::create_dir_all(&workspace).expect("workspace directory");
    std::fs::create_dir_all(&config).expect("config directory");
    let database = root.path().join("user.db");
    let data = root.path().join("data");
    let state = root.path().join("state");
    std::fs::create_dir_all(&data).expect("data directory");
    std::fs::create_dir_all(&state).expect("state directory");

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
        workspace.join("picogent.toml"),
        r#"model = "original/model"

[provider.original]
api = "openai-compatible"
base_url = "https://example.invalid/v1"
api_key = "never-send-this-secret"

[mcp.must-stay-in-daemon]
enabled = true
command = ["picogent-command-that-must-not-start"]"#,
    )
    .expect("workspace config");

    let mut daemon = test_daemon::DaemonProcess::start(
        env!("CARGO_BIN_EXE_picogent"),
        root.path(),
        test_daemon::environment([
            ("PICOGENT_CONFIG", config.clone().into_os_string()),
            ("PICOGENT_DATA", data.into_os_string()),
            ("PICOGENT_STATE", state.into_os_string()),
            ("PICOGENT_DB", database.clone().into_os_string()),
        ]),
    )
    .expect("spawn daemon");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let workspace_client = picogent_app_client::WorkspaceClient::new(workspace.clone());
    let snapshot = loop {
        match workspace_client.config_snapshot().await {
            Ok(snapshot) => break snapshot,
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(error) => panic!("daemon did not serve config snapshot: {error}"),
        }
    };
    assert!(!serde_json::to_string(&snapshot).unwrap().contains("never-send-this-secret"));

    // The client owns its config files and submits a fresh, redacted snapshot
    // when it opens the UI. The daemon remains the only process that owns the
    // durable database and runtime state.
    std::fs::write(
        workspace.join("picogent.toml"),
        "model = 'client-read/model'\n\n[provider.new]\napi_key = 'client-secret'",
    )
    .expect("replace source config");
    let database_before_ui = std::fs::read(&database).expect("daemon database should exist");

    let runtime = UiRuntime::new(workspace.clone()).await.expect("UI client runtime");
    assert_eq!(
        std::fs::read(&database).expect("daemon database remains available"),
        database_before_ui,
        "the UI changed the daemon's durable database"
    );
    let ui_config = runtime.config().expect("latest daemon UI config");
    assert_eq!(ui_config.model.as_deref(), Some("client-read/model"));
    assert!(!ui_config.document.to_string().contains("client-secret"));
    assert!(ui_config.provider["new"].api_key.is_none());
    assert!(
        ui_config.document["provider"]["new"]["_picogentSecretPresence"]["api_key"]
            .as_bool()
            .unwrap()
    );
    let provider_config =
        serde_json::to_value(&ui_config.document).expect("convert TOML config for provider form");
    let provider =
        picogent_tui::tui::providers::ProviderDraft::from_config("new", &provider_config);
    assert!(provider.api_key_configured, "redacted UI should know a key exists");
    assert!(provider.api_key.is_empty(), "redacted UI config must not contain the key");

    let edit = runtime
        .workspace_client()
        .set_config(
            picogent_config::config_model::ConfigArea::Project,
            "extensions.picogent.tui.theme_mode",
            serde_json::json!("light"),
        )
        .await
        .expect("persist config through daemon");
    assert_eq!(edit["snapshot"]["tree"]["extensions"]["picogent"]["tui"]["theme_mode"], "light");
    let source = std::fs::read_to_string(workspace.join("picogent.toml"))
        .expect("source config should remain available");
    assert!(
        source.contains("client-secret"),
        "daemon config edit dropped another provider's secret"
    );
    daemon.shutdown();
    assert!(
        UiRuntime::new(workspace.clone()).await.is_err(),
        "the generic UI client must not start a replacement daemon"
    );
}
