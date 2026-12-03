//! The terminal client keeps presentation state local while the daemon owns
//! durable agent state and MCP connections.

use picogent::runtime::Runtime;

#[tokio::test]
async fn ui_runtime_does_not_open_the_user_database_or_mcp_servers() {
    let root = tempfile::tempdir().expect("temporary root");
    let workspace = root.path().join("workspace");
    let config = root.path().join("config");
    std::fs::create_dir_all(&workspace).expect("workspace directory");
    std::fs::create_dir_all(&config).expect("config directory");
    let database = root.path().join("user.db");

    // This integration binary has one test, so process environment overrides
    // are isolated from concurrent tests and cannot affect another process.
    unsafe {
        std::env::set_var("PICOGENT_CONFIG", &config);
        std::env::set_var("PICOGENT_DATA", root.path().join("data"));
        std::env::set_var("PICOGENT_STATE", root.path().join("state"));
        std::env::set_var("PICOGENT_DB", &database);
    }
    std::fs::write(
        workspace.join("picogent.json"),
        r#"{
            "mcp": {
                "must-stay-in-daemon": {
                    "command": ["picogent-command-that-must-not-start"]
                }
            }
        }"#,
    )
    .expect("workspace config");

    let runtime = Runtime::new_ui_client(workspace).await.expect("UI client runtime");
    let mcp = runtime.mcp.lock().await.clone();

    assert_eq!(mcp.server_count(), 0, "the UI attempted to own MCP connections");
    assert!(mcp.failures().is_empty(), "the UI attempted to connect to the configured MCP server");
    assert!(!database.exists(), "the UI opened the daemon's durable database");
}
