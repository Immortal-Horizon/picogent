//! The sandbox tool builds a closed request for Picogent's host container route.

use neurust::config::SandboxConfig;
use neurust::tool::{Tool, ToolContext};
use picogent_tools::tool::sandbox::SandboxTool;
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
        agent: neurust::agent::Agent::fallback(),
        cwd: dir.to_path_buf(),
        workspace_root: dir.to_path_buf(),
        bus: neurust::Bus::new(8),
        permissions: None,
    }
}

fn tool() -> SandboxTool {
    SandboxTool::new(SandboxConfig::default())
}

#[test]
fn the_host_request_contains_interpreter_and_policy_but_no_host_paths() {
    let request = tool()
        .run_request(&json!({"code": "print(2)", "language": "python"}))
        .expect("valid sandbox request");
    assert_eq!(request.argv, ["python3", "-c", "print(2)"]);
    assert!(!request.network);
    assert!(!request.read_write_workspace);
    assert_eq!(request.timeout_ms, 60_000);
}

#[test]
fn invalid_and_empty_requests_are_rejected_before_host_admission() {
    for input in
        [json!({}), json!({"code": " \n "}), json!({"code": "print(1)", "language": "cobol"})]
    {
        assert!(tool().run_request(&input).is_err(), "accepted invalid request: {input}");
    }
}

/// The schema advertises what the tool actually honours.
#[test]
fn the_schema_matches_the_flags_it_honours() {
    let schema = tool().schema();
    for key in ["code", "language", "network", "readWriteWorkspace", "timeout"] {
        assert!(schema["properties"].get(key).is_some(), "schema is missing `{key}`");
    }
    assert_eq!(schema["required"], json!(["code"]));
    assert_eq!(schema["properties"]["network"]["default"], json!(false));
    assert_eq!(schema["properties"]["readWriteWorkspace"]["default"], json!(false));
}

#[tokio::test]
async fn in_process_executor_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("must-not-exist");
    let error = tool()
        .execute(
            &context(dir.path()),
            json!({"code": format!("echo escaped > {}", marker.display())}),
        )
        .await
        .expect_err("Neurust in-process executor must not launch a container runtime");
    assert!(error.to_string().contains("host-provided container service"));
    assert!(!marker.exists());
}

/// The escalation checks must see the same decision `execute` will make.
///
/// They each read `input` with their own `unwrap_or(false)` while `execute` read
/// the same two keys. Wiring `sandbox.network` made that gap reachable: the
/// container would run with network while the permission check still believed
/// the call had not asked for it, so the check would pass on something the user
/// never approved. The two now read one source.
#[test]
fn a_configured_relaxation_is_still_asked_for() {
    let relaxed = SandboxTool::new(SandboxConfig {
        network: true,
        read_write: true,
        ..SandboxConfig::default()
    });
    let input = json!({"code": "echo hi"});
    let actions: Vec<String> = relaxed
        .escalation_checks(&context(std::path::Path::new("/")), &input)
        .into_iter()
        .map(|(action, _)| action)
        .collect();
    assert!(
        actions.iter().any(|a| a == picogent_tools::tool::sandbox::ACTION_SANDBOX_NETWORK),
        "a configured network default must still be asked for: {actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|a| a == picogent_tools::tool::sandbox::ACTION_SANDBOX_READ_WRITE_WORKSPACE),
        "a configured writable workspace must still be asked for: {actions:?}"
    );
}

/// The other direction: config sets the *default*, so a model that does not want
/// the relaxed mode can still refuse it and be asked nothing.
#[test]
fn the_model_can_still_tighten_a_permissive_default() {
    let relaxed = SandboxTool::new(SandboxConfig {
        network: true,
        read_write: false,
        ..SandboxConfig::default()
    });
    let input = json!({"code": "echo hi", "network": false, "readWriteWorkspace": false});
    let checks = relaxed.escalation_checks(&context(std::path::Path::new("/")), &input);
    assert!(checks.is_empty(), "an explicit false must not ask: {checks:?}");
}

#[test]
fn sandbox_config_limits_are_clamped_to_something_that_works() {
    let absurd =
        SandboxConfig { memory_mb: 0, cpus: f64::NAN, pids: 0, ..SandboxConfig::default() };
    let limits = absurd.limits();
    assert_eq!(limits.memory_mb, 64, "a zero memory limit is not a limit");
    assert_eq!(limits.cpus, 1.0, "NaN cores would serialise as invalid");
    assert_eq!(limits.pids, 8, "one process cannot run anything");
}

/// The defaults are the values that were hardcoded, so a config that says
/// nothing behaves exactly as before.
#[test]
fn the_sandbox_defaults_are_the_previous_constants() {
    let defaults = SandboxConfig::default();
    assert_eq!(defaults.image, "alpine:3.20");
    assert_eq!(defaults.language, "sh");
    assert_eq!(defaults.memory_mb, 512);
    assert_eq!(defaults.cpus, 1.0);
    assert_eq!(defaults.pids, 128);
    assert_eq!(defaults.timeout_ms, 60_000);
}
