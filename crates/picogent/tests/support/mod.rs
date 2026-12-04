use picogent::runtime::{FrontEnd, Runtime, UiRuntime};
use picogent::tui::state::App;
use std::sync::{Mutex, OnceLock};

struct TestDaemon {
    dir: tempfile::TempDir,
}

impl TestDaemon {
    fn command(&self, args: &[&str]) -> std::process::Command {
        let root = self.dir.path();
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_picogent"));
        command
            .args(args)
            .env("PICOGENT_DATA", root.join("data"))
            .env("PICOGENT_CONFIG", root.join("config"))
            .env("PICOGENT_STATE", root.join("state"))
            .env("PICOGENT_DB", root.join("picogent.db"))
            .env("PICOGENT_LOG", "");
        command
    }
}

struct TestDaemonState {
    daemon: Option<TestDaemon>,
    leases: usize,
}

static TEST_DAEMON: OnceLock<Mutex<TestDaemonState>> = OnceLock::new();

struct DaemonLease;

impl Drop for DaemonLease {
    fn drop(&mut self) {
        let lock = TEST_DAEMON.get().expect("test daemon initialized");
        let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.leases -= 1;
        if state.leases != 0 {
            return;
        }
        let daemon = state.daemon.as_ref().expect("test daemon exists");
        let output = daemon
            .command(&["daemon-stop"])
            .output();
        if let Ok(output) = output
            && !output.status.success()
        {
            eprintln!("test daemon did not stop cleanly: {}", String::from_utf8_lossy(&output.stderr));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let stopped = daemon
                .command(&["daemon-status"])
                .output()
                .is_ok_and(|status| !status.status.success());
            if stopped {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        state.daemon.take();
    }
}

#[allow(unsafe_code)]
fn acquire_daemon() -> DaemonLease {
    let lock = TEST_DAEMON.get_or_init(|| Mutex::new(TestDaemonState { daemon: None, leases: 0 }));
    let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.daemon.is_none() {
        let dir = tempfile::tempdir().expect("test daemon directory");
        for name in ["data", "config", "state"] {
            std::fs::create_dir_all(dir.path().join(name)).expect("test daemon directory tree");
        }
        let root = dir.path();
        // SAFETY: every harness acquires this mutex before creating a runtime or
        // sending daemon requests. Initialization happens once while no harness
        // exists, and the environment paths stay fixed until the final lease
        // drops and shuts down the daemon.
        unsafe {
            std::env::set_var("PICOGENT_DATA", root.join("data"));
            std::env::set_var("PICOGENT_CONFIG", root.join("config"));
            std::env::set_var("PICOGENT_STATE", root.join("state"));
            std::env::set_var("PICOGENT_DB", root.join("picogent.db"));
            std::env::set_var("PICOGENT_LOG", "");
            std::env::remove_var("ANTHROPIC_API_KEY");
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("GEMINI_API_KEY");
        }
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_picogent"))
            .arg("daemon-start")
            .output()
            .expect("start test daemon");
        assert!(
            output.status.success(),
            "test daemon failed to start: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        state.daemon = Some(TestDaemon { dir });
    }

    state.leases += 1;
    DaemonLease
}

/// A runtime rooted in a temp directory, backed by the isolated shared test database.
pub struct Harness {
    _daemon: DaemonLease,
    pub _dir: tempfile::TempDir,
    /// UI-facing workspace view. App tests must not receive the engine runtime.
    pub runtime: UiRuntime,
    /// Daemon-owned runtime retained only for tests that seed or inspect engine state.
    #[allow(dead_code, reason = "only tests that inspect daemon state access the engine")]
    pub engine: Runtime,
    /// Kept, not built-and-dropped.
    ///
    /// Building the runtime used to be a temporary inside `harness()`, which
    /// dropped it on the way out. Anything the harness spawns — a background
    /// command's reader, its waiter — attaches to the runtime that was active
    /// when it was spawned, so those tasks died with the temporary and the
    /// command sat at "running" for ever. Multi-threaded so they also progress
    /// without something having to be `block_on`-ing.
    #[allow(dead_code, reason = "only the suites that spawn background work read it")]
    pub tokio: tokio::runtime::Runtime,
}

impl Harness {
    /// A fresh view over this harness's store and bus.
    pub fn app(&self) -> App {
        App::new(&self.runtime, self.tokio.handle().clone())
    }
}

pub fn harness() -> Harness {
    harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6"}"#)
}

pub fn harness_with_config(config: &str) -> Harness {
    harness_configured(config, |_| {})
}

/// A harness whose config file is exactly `config`, with its workspace seeded
/// before the runtime is built.
///
/// `seed` runs first on purpose: anything discovered at startup has to be on
/// disk by then, or a test is asserting against a list the runtime already
/// took. A test that wrote a `SKILL.md` after building the harness would be
/// testing nothing.
///
/// `tui.*` was dead for the life of the field, and a test that set
/// `app.settings` directly would have kept passing if the wiring were undone.
/// Those settings have to arrive the way a user's arrive: through a config file
/// read at startup.
pub fn harness_configured<F: FnOnce(&std::path::Path)>(config: &str, seed: F) -> Harness {
    let daemon = acquire_daemon();
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("picogent.json"), config).expect("config");
    seed(&root);
    let store = neurust_store::Store::open(
        std::env::var_os("PICOGENT_DB").expect("test daemon database path"),
    )
    .expect("shared test store");
    // Building a runtime contacts MCP servers, so it needs a runtime of its own.
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio");
    let engine = tokio.block_on(Runtime::with_store(root, store, FrontEnd::Terminal)).expect("runtime");
    let daemon_workspace = tokio
        .block_on(picogent::daemon::workspace_open(&engine.cwd))
        .expect("open test workspace through daemon");
    assert_eq!(
        daemon_workspace["project"].as_str(),
        Some(engine.project.as_str()),
        "local and daemon runtimes must agree on workspace identity"
    );
    let runtime = tokio.block_on(UiRuntime::new(engine.cwd.clone())).expect("UI runtime");
    Harness { _daemon: daemon, _dir: dir, runtime, engine, tokio }
}
