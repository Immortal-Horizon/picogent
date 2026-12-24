//! Engine-independent IPC and protocol client for Picogent frontends.

/// The versioned wire contract used by Picogent daemon clients.
pub use picogent_protocol as protocol;

mod ipc;
pub use ipc::{IpcClient, IpcError};
pub use protocol::DaemonEndpointPolicy;

mod workspace_rpc;
pub use workspace_rpc::{RpcError, SessionRpcClient, WorkspaceRpcClient};

mod scheduler;
pub use scheduler::{
    ScheduleReload, ScheduleRunStatus, ScheduleStatus, ScheduleTaskStatus, UserClient,
};
