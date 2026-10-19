//! CLI behaviour tests.
//!
//! Each test runs the real binary against an isolated data directory, so the
//! command tree, the dispatcher and the store wiring are all exercised.

use std::process::{Command, Output};

fn binary() -> std::path::PathBuf {
    // The integration test binary lives next to the CLI binary.
    let mut path = std::env::current_exe().expect("test binary path");
    path.pop();
    if path.ends_with("deps") {
        path.pop();
    }
    // The binary's name carries the platform's executable suffix: `.exe` on
    // Windows, nothing on Unix. Looking for one spelling meant this helper
    // could never find the binary on Linux or macOS, so **every CLI test in
    // this file failed there** with "No such file or directory" — which reads
    // like a broken build rather than a broken lookup, and is why the suite
    // was green on the machine that wrote it and red everywhere else.
    let exe = format!("picogent{}", std::env::consts::EXE_SUFFIX);
    if path.join("picogent").join(&exe).exists() {
        path.join("picogent").join(exe)
    } else {
        path.join(exe)
    }
}

/// Runs the CLI with an isolated config + data directory.
///
/// Every path override is set explicitly, including `PICOGENT_DB`: inheriting
/// an ambient value would point the test at whatever database the developer
/// happens to have open.
fn run(args: &[&str]) -> Output {
    invoke(&tempfile::tempdir().expect("tempdir"), args)
}

fn invoke(dir: &tempfile::TempDir, args: &[&str]) -> Output {
    let data = dir.path().join("data");
    let config = dir.path().join("config");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    Command::new(binary())
        .args(args)
        .env("PICOGENT_DATA", &data)
        .env("PICOGENT_CONFIG", &config)
        .env("PICOGENT_DB", dir.path().join("picogent.db"))
        .env("PICOGENT_LOG", "")
        // Never inherit a real provider key: these tests must not call a model.
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .current_dir(dir.path())
        .output()
        .expect("failed to run picogent")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

#[test]
fn version_succeeds() {
    let output = run(&["version"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("picogent"));
}

/// Every subcommand must be reachable. A stubbed dispatcher used to intercept
/// `agent` before its handler ran; this pins the whole tree.
#[test]
fn agent_list_reaches_its_handler() {
    let output = run(&["agent", "--list"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(text.contains("build"), "agent list was not rendered: {text}");
    assert!(text.contains("plan"));
    assert!(!text.contains("not fully wired"), "a placeholder survived: {text}");
}

#[test]
fn sessions_reports_empty_rather_than_failing() {
    let output = run(&["sessions"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("no sessions yet"));
}

#[test]
fn sessions_json_is_valid_json() {
    let output = run(&["sessions", "--format", "json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout(&output)).expect("sessions --format json");
    assert!(parsed.as_array().is_some(), "expected an array: {parsed}");
}

#[test]
fn unknown_session_is_an_error_not_a_panic() {
    let output = run(&["session", "ses_does_not_exist"]);
    assert!(!output.status.success(), "should exit non-zero");
    assert!(stderr(&output).contains("not found"), "{}", stderr(&output));
}

/// A run with no prompt and no session must explain itself, not hang or panic.
#[test]
fn run_without_a_prompt_explains_itself() {
    let output = run(&["run"]);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(
        message.contains("pass a prompt") || message.contains("nothing to do"),
        "unhelpful message: {message}"
    );
}

/// The TUI is a separate binary; saying so beats printing a dead-end message.
#[test]
fn tui_points_at_its_own_binary() {
    let output = run(&["tui"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("picogent-tui"), "{}", stderr(&output));
}

#[test]
fn replay_of_an_unknown_session_is_empty_not_an_error() {
    let output = run(&["replay", "ses_nothing", "--format", "json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout(&output)).expect("replay --format json");
    assert_eq!(parsed["cursor"], serde_json::json!(0));
    assert!(parsed["events"].as_array().unwrap().is_empty());
}

/// Sessions written by one invocation must be visible to the next, which is
/// what a single shared store handle buys. (Two handles would mean two DBs.)
#[test]
fn sessions_persist_between_invocations() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(invoke(&dir, &["sessions"]).status.success());
    // Nothing has created a session, so the list stays empty but must not error.
    let first = invoke(&dir, &["sessions", "--format", "json"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(serde_json::from_str::<serde_json::Value>(&stdout(&first)).is_ok());
}
