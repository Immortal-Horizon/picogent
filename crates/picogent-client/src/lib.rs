//! Client-facing Picogent API for terminal and future non-terminal frontends.
//!
//! The daemon engine owns sessions and tools. The default build exposes the
//! engine-independent IPC and protocol surface. The opt-in `engine-compat`
//! feature adds legacy engine-backed workspace/session operations and UI state
//! while frontends migrate to standalone client APIs.

#[cfg(feature = "engine-compat")]
pub use picogent_engine::{
    checkpoints, coding_plan, coding_tasks, config_model, paths, prompt_layers, security_policy,
    settings, theme,
};
/// The versioned, engine-independent wire contract used by Picogent daemon clients.
pub use picogent_protocol as protocol;

#[cfg(feature = "engine-compat")]
mod client;
#[cfg(feature = "engine-compat")]
pub use client::{
    ClientMode, HeadlessRunRequest, PreparedRun, SessionClient, ShareFormat, WorkspaceClient,
};
mod ipc;
pub use ipc::{IpcClient, IpcError};
pub use protocol::DaemonEndpointPolicy;
mod workspace_rpc;
pub use workspace_rpc::{RpcError, SessionRpcClient, WorkspaceRpcClient};
mod scheduler;
#[cfg(feature = "engine-compat")]
pub use neurust::session::PromptInput;
pub use scheduler::{
    ScheduleReload, ScheduleRunStatus, ScheduleStatus, ScheduleTaskStatus, UserClient,
};

/// The RPC calls and response types exposed to interactive frontends.
#[cfg(feature = "engine-compat")]
pub mod daemon {
    pub use picogent_engine::daemon::{
        DelegationStatus, DelegationSummary, answer_interaction, checkpoint_apply,
        checkpoint_create, checkpoint_list, close_session, configured_agents, create_session,
        expand_command, expand_command_with_id, follow, interrupt_session, mutate_session,
        project_manifest, prompt_session, provider_secrets_set, reply_permission,
        reset_session_prompt_layers, run_check, search_sessions, session_children, session_cursor,
        session_delegations, session_export, session_inbox, session_plan, session_prompt_layers,
        session_revert_state, session_sandbox_modes, session_share, session_shell_egress,
        session_shell_jobs, session_shell_kill, session_shell_output, session_tasks,
        session_tool_preflight, session_transcript, session_transcript_page, sessions,
        sessions_page, set_session_permission_mode, set_session_plan, set_session_prompt_layers,
        set_session_sandbox_modes, set_session_shell_egress, set_session_tasks, usage_report,
        workspace_agents, workspace_catalog_refresh, workspace_chatgpt_models,
        workspace_command_tool_permission, workspace_config_remove, workspace_config_restore,
        workspace_config_set, workspace_config_set_many, workspace_config_snapshot,
        workspace_local_models, workspace_lsp_status, workspace_lsp_status_for_session,
        workspace_mcp_add_http, workspace_mcp_add_stdio, workspace_mcp_permission_revoke,
        workspace_mcp_reconnect, workspace_mcp_remove, workspace_mcp_set_enabled,
        workspace_mcp_status, workspace_mcp_status_for_session, workspace_mcp_tool_egress_set,
        workspace_prompt_layers, workspace_provider_health, workspace_reload,
    };
    pub use picogent_protocol::{
        AgentSummary, CheckOutput, CreateSessionRequest, InteractionAnswer, SessionSearchHit,
        ShellChunk, ShellOutcome,
    };

    #[cfg(any(unix, windows))]
    pub use picogent_engine::daemon::{schedule_reload_data, schedule_status_data};
}

/// Frontend-only workspace state. It does not open the daemon's session store.
#[cfg(feature = "engine-compat")]
pub mod runtime {
    mod ui;
    pub use ui::UiRuntime;
}
