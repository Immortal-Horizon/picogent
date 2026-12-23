# picogent-client

`picogent-client` is the Rust frontend SDK for Picogent. It provides typed
workspace and session handles over the local daemon IPC API. The daemon remains
the owner of session execution and durable state.

The default feature set contains only the IPC transport and v1 wire contract;
it does not depend on `picogent-engine`, `neurust-store`, or sandbox backends.
Existing Picogent frontends explicitly enable `engine-compat` for remaining
engine-backed operations and legacy re-exports. An embedding application can
use the standalone client with:

```toml
picogent-client = { version = "2" }
```

It can use `IpcClient`, the engine-independent `WorkspaceRpcClient` and
`SessionRpcClient`, and `picogent_client::protocol` directly. The RPC handles
take a host-configured `Arc<IpcClient>` and caller-supplied validated config
snapshots; they do not locate local config files or start the daemon. For
example:

```rust
use std::sync::Arc;
use picogent_client::{DaemonEndpointPolicy, IpcClient, WorkspaceRpcClient};

async fn inspect(workspace: String, user_socket: String) -> Result<(), Box<dyn std::error::Error>> {
    let ipc = Arc::new(IpcClient::new(user_socket, None, DaemonEndpointPolicy::PerUser));
    let client = WorkspaceRpcClient::new(workspace, ipc);
    let session = client.create_session("interactive", Default::default(), None).await?;
    let attached = client.attach_session("interactive", &session.id);
    let _ = attached;
    Ok(())
}
```

Existing richer workspace/session helpers and legacy exports still require the
temporary compatibility feature:

```toml
picogent-client = { version = "2", features = ["engine-compat"] }
```

The compatibility layer will be migrated operation by operation; it remains
available while frontends need engine-backed config construction and Neurust
storage types.

```rust
use picogent_client::{ClientMode, PromptInput, WorkspaceClient};

async fn example() -> Result<(), String> {
    let workspace = WorkspaceClient::new("./my-project")
        .with_mode(ClientMode::Interactive);
    let session = workspace
        .create_session(Default::default())
        .await?;
    session.prompt(PromptInput::new("Inspect this project"), false).await?;
    session.follow(0, |event, payload| {
        println!("{event}: {payload}");
        true
    }).await?;
    Ok(())
}
```

`WorkspaceClient::sessions_page` provides bounded session listing. A mutable
`SessionClient` can change its durable permission mode for future turns, while
`interrupt` cancels current work and `close` releases active resources but keeps
the transcript available for later resume. Session handles also support
rename, fork, model/agent selection, transcript reads and export, and explicit
deletion. `WorkspaceClient::resume_session` verifies that a session belongs to
the workspace before returning a handle. For a retry after a lost connection,
set a stable ID on `PromptInput`
and persist it in the calling application. Session handles also expose the
durable coding task list, per-capability sandbox selections, and the interactive
shell's host/port allowlist for policy-aware clients.

The `engine-compat` feature also exposes `HeadlessRunRequest`,
`WorkspaceClient::prepare_run`, and `WorkspaceClient::run_stream`. Preparation
resolves `--continue` and assigns session/submission IDs before a request is
sent. A caller can persist and reuse the resulting `PreparedRun` after an
uncertain disconnect within the current process; streaming retries only
unavailable or transport failures and reuses the same request and IDs. For
deduplication across application restarts, callers should persist the request's
`session`, `new_session_id`, and `submission_id` and pass them back on retry.
Rendering remains the frontend's job.

Workspace clients can also reload and inspect workspace configuration. Session
handles expose durable cursors, event following, permission replies, and
question answers, event replay, pinning, rename, fork, and sharing. Cloning a
workspace or session handle shares the same pinned IPC client, which frontends
should retain for the lifetime of a logical session.

Use `UserClient` for per-user scheduled tasks. It reads the current task
generation and recent outcomes as typed status records; `reload_schedules`
explicitly activates the current `tasks.toml` snapshot, matching the daemon's
reload policy.

```rust
use picogent_client::UserClient;

async fn inspect_schedules() -> Result<(), String> {
    let user = UserClient::new();
    let status = user.schedule_status().await?;
    if status.reload_required {
        let activated = user.reload_schedules().await?;
        println!("activated generation {}", activated.generation);
    }
    Ok(())
}
```

The `daemon` module also re-exports the lower-level operations for frontends
that need less common RPCs. `WorkspaceClient` and every session handle created
from it share one IPC client; discovery selects one daemon and reconnects,
session operations, and event following remain on that daemon. Unix clients
default to `DaemonEndpointPolicy::Automatic` (system first, then per-user only
when the system endpoint is absent), and can select `PerUser` or `System`
explicitly with `with_endpoint_policy`.

The language-neutral framing and operation contract, plus a small Python wire
client fixture, live in [`protocol/daemon/v1.md`](../../protocol/daemon/v1.md).
The Rust envelope and frame types are available through
`picogent_client::protocol`, backed by the engine-independent
`picogent-protocol` crate. The generic IPC transport, streaming RPC loop, and
core typed session operations now live in `picogent-client`; lower-level
compatibility helpers and several less common typed operations still delegate
through the engine and will move in later refactoring increments. Unary and
streaming IPC calls report unavailable endpoints, OS authorization failures,
transport failures, malformed frames, and protocol mismatches as distinct
`IpcError` variants, so callers can retry transport failures without treating
authorization or protocol errors as daemon absence.

The Picogent executable owns daemon startup and endpoint discovery. Its TUI,
ACP, workspace CLI operations, and headless run paths pass one host-selected
`Arc<IpcClient>` into their workspace handles, keeping reconnects and session
operations pinned to that selection. Embedding applications can use
`WorkspaceClient::with_ipc` or the engine-independent RPC handles without
implementing Picogent's daemon command or unexpectedly starting a background
process. `WorkspaceClient::new` remains a compatibility adapter for existing
consumers and will be retired after those consumers migrate. `UiRuntime` is a
TUI-owned presentation type exported by `picogent-tui`, not this SDK.
