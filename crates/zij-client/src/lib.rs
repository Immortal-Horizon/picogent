//! Engine-independent IPC and protocol client for Zij Agent frontends.

/// The versioned wire contract used by Zij Agent daemon clients.
pub use zij_protocol as protocol;

mod ipc;
pub use ipc::{IpcClient, IpcError};
pub use protocol::DaemonEndpointPolicy;

mod workspace_rpc;
pub use workspace_rpc::{RpcError, SessionRpcClient, WorkspaceRpcClient};

mod scheduler;
pub use scheduler::{
    ScheduleReload, ScheduleRunStatus, ScheduleStatus, ScheduleTaskStatus, UserClient,
};
