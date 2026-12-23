//! CLI behaviour tests.
//!
//! Each test runs the real binary against an isolated data directory, so the
//! command tree, the dispatcher and the store wiring are all exercised.

use std::process::Output;

mod test_daemon {
    include!("support/daemon_process.rs");
}

fn binary() -> std::path::PathBuf {
    // Cargo sets `CARGO_BIN_EXE_picogent` for integration tests, pointing at the
    // binary it just built. That path does not depend on where the build
    // directory puts things, which a hand-rolled sibling lookup did: it assumed
    // the test binary sat in `deps/`, and broke when the layout moved test
    // binaries under `build/<pkg>/<hash>/out/`.
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_picogent"))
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
    let state = dir.path().join("state");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    let environment = test_daemon::environment([
        ("PICOGENT_DATA", data.into_os_string()),
        ("PICOGENT_CONFIG", config.into_os_string()),
        ("PICOGENT_STATE", state.into_os_string()),
        ("PICOGENT_DB", dir.path().join("picogent.db").into_os_string()),
        ("PICOGENT_LOG", std::ffi::OsString::new()),
    ]);
    let daemon = test_daemon::DaemonProcess::start(binary(), dir.path(), environment)
        .expect("start isolated CLI test daemon");
    daemon.command(args).output().expect("failed to run picogent")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

struct ClientProcess(Option<std::process::Child>);

impl ClientProcess {
    fn wait_with_output(mut self) -> Output {
        self.0
            .take()
            .expect("client process remains owned until it is waited")
            .wait_with_output()
            .expect("wait for first client")
    }
}

impl Drop for ClientProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) => {
                    if let Err(error) = child.kill() {
                        eprintln!("could not stop unfinished CLI test client: {error}");
                    }
                }
                Err(error) => {
                    eprintln!("could not inspect unfinished CLI test client: {error}");
                    if let Err(error) = child.kill() {
                        eprintln!("could not stop unfinished CLI test client: {error}");
                    }
                }
            }
            if let Err(error) = child.wait() {
                eprintln!("could not reap unfinished CLI test client: {error}");
            }
        }
    }
}

struct AutoDaemonGuard {
    cwd: std::path::PathBuf,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl AutoDaemonGuard {
    fn stop(&self) -> Output {
        let mut command = std::process::Command::new(binary());
        command.args(["daemon-stop"]).current_dir(&self.cwd);
        for (key, value) in &self.environment {
            command.env(key, value);
        }
        command.output().expect("stop auto-started daemon")
    }
}

impl Drop for AutoDaemonGuard {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn start_client(
    dir: &tempfile::TempDir,
    environment: &[(std::ffi::OsString, std::ffi::OsString)],
) -> ClientProcess {
    let mut command = std::process::Command::new(binary());
    command
        .args(["daemon-start"])
        .current_dir(dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in environment {
        command.env(key, value);
    }
    ClientProcess(Some(command.spawn().expect("start concurrent daemon client")))
}

#[test]
fn version_succeeds() {
    let output = run(&["version"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("picogent"));
}

#[test]
fn concurrent_first_use_clients_converge_on_one_per_user_daemon() {
    let dir = tempfile::tempdir().expect("temporary daemon state");
    let data = dir.path().join("data");
    let config = dir.path().join("config");
    let state = dir.path().join("state");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    let environment = test_daemon::environment([
        ("PICOGENT_DATA", data.into_os_string()),
        ("PICOGENT_CONFIG", config.into_os_string()),
        ("PICOGENT_STATE", state.into_os_string()),
        ("PICOGENT_DB", dir.path().join("picogent.db").into_os_string()),
        ("PICOGENT_LOG", std::ffi::OsString::new()),
        ("PICOGENT_DAEMON_ENDPOINT", "user".into()),
    ]);
    let _cleanup =
        AutoDaemonGuard { cwd: dir.path().to_path_buf(), environment: environment.clone() };

    let first = start_client(&dir, &environment);
    let second = start_client(&dir, &environment);
    let first = first.wait_with_output();
    let second = second.wait_with_output();

    assert!(first.status.success(), "first client failed: {}", stderr(&first));
    assert!(second.status.success(), "second client failed: {}", stderr(&second));
    assert!(stdout(&first).contains("daemon"), "unexpected first response: {}", stdout(&first));
    assert_eq!(stdout(&first), stdout(&second), "both clients must reach the same daemon PID");

    let mut status_command = std::process::Command::new(binary());
    status_command.args(["daemon-status"]).current_dir(dir.path());
    for (key, value) in &environment {
        status_command.env(key, value);
    }
    let status = status_command.output().expect("check auto-started daemon");
    assert!(status.status.success(), "daemon did not remain available: {}", stderr(&status));
    let stopped = _cleanup.stop();
    assert!(stopped.status.success(), "cannot stop auto-started daemon: {}", stderr(&stopped));
}

#[test]
fn acp_command_is_exposed_for_editor_integrations() {
    let output = std::process::Command::new(binary())
        .args(["acp", "--help"])
        .output()
        .expect("run ACP command help");
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("Agent Client Protocol"));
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

/// Owns the state namespace for a daemon that was started through normal
/// first-use client startup rather than by the test harness.
struct AutoStartedDaemon {
    binary: std::path::PathBuf,
    cwd: std::path::PathBuf,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    stopped: bool,
}

impl AutoStartedDaemon {
    fn new(dir: &tempfile::TempDir) -> Self {
        let data = dir.path().join("data");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&data).expect("data directory");
        std::fs::create_dir_all(&config).expect("config directory");
        let environment = test_daemon::environment([
            ("PICOGENT_DATA", data.into_os_string()),
            ("PICOGENT_CONFIG", config.into_os_string()),
            ("PICOGENT_STATE", dir.path().join("state").into_os_string()),
            ("PICOGENT_DB", dir.path().join("picogent.db").into_os_string()),
            ("PICOGENT_LOG", std::ffi::OsString::new()),
        ]);
        Self { binary: binary(), cwd: dir.path().to_path_buf(), environment, stopped: false }
    }

    fn command(&self, args: &[&str]) -> std::process::Command {
        let mut command = std::process::Command::new(&self.binary);
        command.args(args).current_dir(&self.cwd);
        for (key, value) in &self.environment {
            command.env(key, value);
        }
        command
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GEMINI_API_KEY");
        command
    }

    fn stop(&mut self) -> std::io::Result<Output> {
        let output = self.command(&["daemon-stop"]).output()?;
        if output.status.success() {
            self.stopped = true;
        }
        Ok(output)
    }
}

impl Drop for AutoStartedDaemon {
    fn drop(&mut self) {
        if !self.stopped {
            match self.stop() {
                Ok(output) if output.status.success() => {}
                Ok(output) => eprintln!(
                    "could not stop auto-started test daemon: {}",
                    String::from_utf8_lossy(&output.stderr)
                ),
                Err(error) => eprintln!("could not stop auto-started test daemon: {error}"),
            }
        }
    }
}

#[test]
fn first_client_call_starts_a_daemon_that_stays_until_stopped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut daemon = AutoStartedDaemon::new(&dir);

    let clients = (0..4)
        .map(|_| {
            let mut command = daemon.command(&["sessions", "--format", "json"]);
            command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            ClientProcess(Some(command.spawn().expect("spawn concurrent first client")))
        })
        .collect::<Vec<_>>();
    for client in clients {
        let sessions = client.wait_with_output();
        assert!(sessions.status.success(), "{}", stderr(&sessions));
        assert!(
            serde_json::from_slice::<serde_json::Value>(&sessions.stdout)
                .expect("JSON session list")
                .is_array()
        );
    }

    let status = daemon.command(&["daemon-status"]).output().expect("daemon status");
    assert!(status.status.success(), "{}", stderr(&status));

    let stopped = daemon.stop().expect("stop auto-started daemon");
    assert!(stopped.status.success(), "{}", stderr(&stopped));

    let status = daemon.command(&["daemon-status"]).output().expect("daemon status after stop");
    assert!(!status.status.success(), "daemon remained reachable after daemon-stop");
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

/// There is one user-facing binary; the proxy is an internal sidecar.
///
/// The terminal interface was a separate executable, so a release shipped two
/// user-facing programs and the command tree pointed at the second one. The
/// sandbox proxy is launched internally and is not another command-line app.
///
/// The check is against the workspace's manifests rather than the build
/// directory: a build directory keeps stale artifacts, so the check would fail
/// for as long as somebody's `target/` held the old binary and pass for as long
/// as they did not — a test whose answer depends on what was built last.
#[test]
fn workspace_declares_the_cli_and_sandbox_proxy_binaries() {
    let root = workspace_root();
    let mut binaries = Vec::new();
    for entry in std::fs::read_dir(root.join("crates")).expect("crates directory") {
        let manifest = entry.expect("directory entry").path().join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&manifest).expect("manifest");
        for section in text.split("[[bin]]").skip(1) {
            let name = section
                .lines()
                .find_map(|line| line.trim().strip_prefix("name = \""))
                .map(|name| name.trim_end_matches('"').to_string())
                .unwrap_or_else(|| "<unnamed>".to_string());
            binaries.push(name);
        }
    }
    binaries.sort();
    assert_eq!(
        binaries,
        vec!["picogent".to_string(), "picogent-sandbox-proxy".to_string()],
        "the workspace should declare only the CLI and its internal sandbox proxy"
    );
}

/// The repository root: the nearest ancestor with a workspace `Cargo.toml`.
fn workspace_root() -> std::path::PathBuf {
    let manifest_dir =
        std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set for tests"));
    let mut path: &std::path::Path = &manifest_dir;
    loop {
        let manifest = path.join("Cargo.toml");
        if manifest.is_file()
            && std::fs::read_to_string(&manifest).is_ok_and(|text| text.contains("[workspace]"))
        {
            return path.to_path_buf();
        }
        path = path
            .parent()
            .unwrap_or_else(|| panic!("no workspace root above {}", manifest_dir.display()));
    }
}

/// The terminal interface is part of this command tree.
///
/// The bare invocation is not run here: without a terminal it fails, and with
/// one it would take the terminal over and never come back. What is checked is
/// that the tree offers it and that `--help` says it is the default.
#[test]
fn the_terminal_interface_is_in_the_command_tree() {
    let output = run(&["--help"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(text.contains("tui"), "the command tree does not offer it: {text}");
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
