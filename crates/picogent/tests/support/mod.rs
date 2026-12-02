use picogent::runtime::{FrontEnd, Runtime};
use picogent::tui::state::App;

/// A runtime rooted in a temp directory, backed by an in-memory store.
pub struct Harness {
    pub _dir: tempfile::TempDir,
    pub runtime: Runtime,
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
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("picogent.json"), config).expect("config");
    seed(&root);
    let store = neurust_store::Store::memory().expect("store");
    // Building a runtime contacts MCP servers, so it needs a runtime of its own.
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio");
    let runtime = tokio.block_on(Runtime::with_store(root, store, FrontEnd::Terminal)).expect("runtime");
    Harness { _dir: dir, runtime, tokio }
}
