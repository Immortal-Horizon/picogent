# picogent-client

`picogent-client` is the Rust frontend SDK for Picogent. It provides typed
workspace and session handles over the local daemon IPC API. The daemon remains
the owner of session execution and durable state.

```rust,ignore
use picogent_client::{ClientMode, WorkspaceClient};

let workspace = WorkspaceClient::new("./my-project")
    .with_mode(ClientMode::Interactive);
let session = workspace
    .create_session(Default::default())
    .await?;
session.prompt(prompt_input, false).await?;
session.follow(0, |event, payload| {
    println!("{event}: {payload}");
    true
}).await?;
```

`WorkspaceClient::sessions_page` provides bounded session listing. A mutable
`SessionClient` can change its durable permission mode for future turns, while
`interrupt` cancels current work and `close` releases active resources but keeps
the transcript available for later resume. Session handles also support
rename, fork, model/agent selection, and explicit deletion.

The `daemon` module also re-exports the lower-level operations for frontends
that need less common RPCs or want to manage workspace routing themselves.
