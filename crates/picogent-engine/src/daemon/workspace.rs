//! Per-workspace runtime, event, and lifecycle ownership.

use std::path::PathBuf;
use std::sync::Arc;
/// Per-workspace ownership boundary inside a user host. It keeps event
/// distribution and the single-flight runtime cell together with the
/// canonical workspace. The registry serializes initialization and revocation
/// with a narrow per-path lifecycle gate.
pub(super) struct WorkspaceHost {
    pub(super) path: PathBuf,
    pub(super) bus: neurust::bus::Bus,
    pub(super) runtime: tokio::sync::OnceCell<Arc<crate::runtime::Runtime>>,
}

#[derive(Default)]
pub(super) struct WorkspaceHostRegistry {
    entries: tokio::sync::Mutex<std::collections::HashMap<PathBuf, Arc<WorkspaceHost>>>,
    gates: WorkspaceGates,
}

impl WorkspaceHostRegistry {
    pub(super) async fn gate_for(
        &self,
        workspace: &std::path::Path,
    ) -> Arc<tokio::sync::RwLock<()>> {
        self.gates.for_path(workspace).await
    }

    pub(super) async fn get_or_create(
        &self,
        workspace: &PathBuf,
        store: &Arc<neurust_store::Store>,
    ) -> Arc<WorkspaceHost> {
        if let Some(host) = self.entries.lock().await.get(workspace).cloned() {
            return host;
        }
        let storage = neurust_store::ports::storage(store);
        let candidate = Arc::new(WorkspaceHost {
            path: workspace.clone(),
            bus: neurust::bus::Bus::with_log(4096, storage.log().clone()),
            runtime: tokio::sync::OnceCell::new(),
        });
        let mut entries = self.entries.lock().await;
        Arc::clone(entries.entry(workspace.clone()).or_insert(candidate))
    }

    pub(super) async fn get(&self, workspace: &std::path::Path) -> Option<Arc<WorkspaceHost>> {
        self.entries.lock().await.get(workspace).cloned()
    }

    pub(super) async fn remove(&self, workspace: &std::path::Path) {
        self.entries.lock().await.remove(workspace);
    }

    pub(super) async fn all(&self) -> Vec<Arc<WorkspaceHost>> {
        self.entries.lock().await.values().cloned().collect()
    }
}

#[derive(Default)]
pub(super) struct WorkspaceGates {
    entries: tokio::sync::Mutex<
        std::collections::HashMap<PathBuf, std::sync::Weak<tokio::sync::RwLock<()>>>,
    >,
}

impl WorkspaceGates {
    pub(super) async fn for_path(
        &self,
        workspace: &std::path::Path,
    ) -> Arc<tokio::sync::RwLock<()>> {
        let mut entries = self.entries.lock().await;
        if let Some(gate) = entries.get(workspace).and_then(std::sync::Weak::upgrade) {
            return gate;
        }
        entries.retain(|_, gate| gate.strong_count() > 0);
        let gate = Arc::new(tokio::sync::RwLock::new(()));
        entries.insert(workspace.to_path_buf(), Arc::downgrade(&gate));
        gate
    }
}

#[cfg(test)]
#[tokio::test]
async fn workspace_lifecycle_gates_are_scoped_to_canonical_workspace_paths() {
    let gates = WorkspaceGates::default();
    let first_path = PathBuf::from("/workspace/first");
    let second_path = PathBuf::from("/workspace/second");
    let first = gates.for_path(&first_path).await;
    let same_first = gates.for_path(&first_path).await;
    let second = gates.for_path(&second_path).await;
    assert!(Arc::ptr_eq(&first, &same_first));
    assert!(!Arc::ptr_eq(&first, &second));

    let first_read = first.read().await;
    let second_write =
        tokio::time::timeout(std::time::Duration::from_millis(20), second.write()).await;
    assert!(second_write.is_ok(), "another workspace must not wait on this lifecycle gate");

    let same_workspace_write =
        tokio::time::timeout(std::time::Duration::from_millis(20), same_first.write()).await;
    assert!(same_workspace_write.is_err(), "revocation must wait for active same-workspace access");
    drop(first_read);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), same_first.write())
            .await
            .is_ok(),
        "revocation must proceed after the active workspace operation releases its gate"
    );
}

#[cfg(test)]
#[tokio::test]
async fn workspace_host_registry_is_single_flight_per_canonical_path() {
    let registry = Arc::new(WorkspaceHostRegistry::default());
    let store = Arc::new(neurust_store::Store::memory().expect("shared store"));
    let path = PathBuf::from("/workspace/shared");
    let (first, second) =
        tokio::join!(async { registry.get_or_create(&path, &store).await }, async {
            registry.get_or_create(&path, &store).await
        },);
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.path, path);
}
