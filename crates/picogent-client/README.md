# picogent-client

`picogent-client` is the engine-independent Rust client for Picogent's local
daemon protocol. It owns IPC connection selection, framing integration,
reconnection, typed workspace/session RPC, and the user-scoped scheduling RPC.
It does not load Picogent configuration, start the daemon, open the database,
or depend on the agent engine and sandbox backends.

```toml
picogent-client = { version = "2" }
```

Hosts construct and inject an `IpcClient`; workspace configuration snapshots
are supplied by the host with each operation that needs them.

```rust
use std::sync::Arc;
use picogent_client::{DaemonEndpointPolicy, IpcClient, WorkspaceRpcClient};

async fn inspect(workspace: String, user_socket: String) -> Result<(), Box<dyn std::error::Error>> {
    let ipc = Arc::new(IpcClient::new(user_socket, None, DaemonEndpointPolicy::PerUser));
    let client = WorkspaceRpcClient::new(workspace, ipc);
    let session = client.create_session("interactive", Default::default(), None).await?;
    let _session = client.attach_session("interactive", &session.id);
    Ok(())
}
```

Use `WorkspaceRpcClient` and `SessionRpcClient` for workspace and conversation
operations. Use `UserClient` for scheduling operations, passing the caller-read
`tasks.toml` source explicitly. The endpoint policy is selected once per
`IpcClient`; all requests and reconnects through that client stay pinned to the
same daemon.

The language-neutral wire contract and fixtures live in
[`protocol/daemon/v1.md`](../../protocol/daemon/v1.md). The Rust wire types are
available as `picogent_client::protocol`.
