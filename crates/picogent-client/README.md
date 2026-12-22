# picogent-client

`picogent-client` is the Rust frontend SDK for Picogent. It provides typed
workspace and session handles over the local daemon IPC API. The daemon remains
the owner of session execution and durable state.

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
that need less common RPCs or want to manage workspace routing themselves.
The language-neutral framing and operation contract, plus a small Python wire
client fixture, live in [`protocol/daemon/v1.md`](../../protocol/daemon/v1.md).
