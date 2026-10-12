use picogent_tui::runtime::Runtime;
use picogent_tui::state::App;

/// A runtime rooted in a temp directory, backed by an in-memory store.
pub struct Harness {
    pub _dir: tempfile::TempDir,
    pub runtime: Runtime,
}

impl Harness {
    /// A fresh view over this harness's store and bus.
    pub fn app(&self) -> App {
        App::new(&self.runtime)
    }
}

pub fn harness() -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    std::fs::write(
        root.join("picogent.json"),
        r#"{"model":"anthropic/claude-sonnet-4-6"}"#,
    )
    .expect("config");
    let store = picogent_store::Store::memory().expect("store");
    let runtime = Runtime::with_store(root, store).expect("runtime");
    Harness { _dir: dir, runtime }
}