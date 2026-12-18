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

The `daemon` module also re-exports the lower-level operations for frontends
that need less common RPCs or want to manage workspace routing themselves.
