//! The per-user local daemon endpoint.
//!
//! The per-user local RPC endpoint. Requests and responses use length-prefixed
//! JSON frames so later operations can share the same transport.

#[cfg(test)]
use std::sync::Arc;

mod config_operations;
mod execution;
mod policy;
mod rpc;
mod sandbox_status;
mod scheduler;
mod session_operations;
mod supervisor;
mod user_host;
mod workspace;
mod workspace_operations;

#[cfg(windows)]
fn pipe_name() -> String {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    picogent_config::paths::state_dir().hash(&mut hasher);
    format!(r"\\.\pipe\picogent-{:016x}", hasher.finish())
}

pub async fn serve() -> Result<(), String> {
    serve_owned(false).await
}

/// Runs the per-user daemon listener on the current platform.
pub async fn serve_owned(exit_on_stdin_close: bool) -> Result<(), String> {
    supervisor::serve_owned(exit_on_stdin_close).await
}

/// Runs the administrator-installed multi-user daemon.
pub async fn serve_system() -> Result<(), String> {
    supervisor::serve_system().await
}

/// Runs the per-user login-session credential helper.
pub async fn serve_credential_broker() -> Result<(), String> {
    crate::credential_broker::serve_user_helper().await
}

#[cfg(test)]
mod tests {
    use super::config_operations::*;
    use super::execution::*;
    use super::scheduler::*;
    use super::session_operations::*;
    use super::user_host::UserHost;
    #[cfg(unix)]
    use super::user_host::{PrincipalId, UserHostRegistry};
    use super::workspace::WorkspaceHostRegistry;
    use super::workspace_operations::*;
    use super::*;
    #[cfg(unix)]
    use picogent_protocol::ClientWorkspaceConfig;
    use picogent_protocol::MAX_RESPONSE_BYTES;
    use picogent_protocol::{
        CreateSessionRequest, DelegationStatus, DelegationSummary, InteractionAnswer,
        PROTOCOL_VERSION, Request, Response, SessionPromptRequest, SessionSummary,
    };
    use std::path::PathBuf;

    fn stored_task_config_json(value: serde_json::Value) -> String {
        let task = serde_json::from_value::<crate::scheduled_tasks::TaskDefinition>(value)
            .expect("valid task fixture");
        serde_json::to_string(&crate::scheduled_tasks::StoredTask {
            task,
            instruction_files: Vec::new(),
        })
        .expect("serialize current stored task envelope")
    }

    fn on_daemon_sized_stack(run: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .name("picogent-daemon-test".to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(run)
            .expect("spawn daemon-sized test thread")
            .join()
            .expect("daemon-sized test thread");
    }

    #[test]
    fn incompatible_protocol_response_advertises_supported_versions() {
        let data = super::rpc::incompatible_protocol_data(2);
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../protocol/daemon/fixtures/v1/incompatible-response.json"
        ))
        .expect("versioned incompatibility fixture");

        assert_eq!(data["requested_protocol"], 2);
        assert_eq!(data["supported_protocols"], serde_json::json!([PROTOCOL_VERSION]));
        assert_eq!(fixture["protocol"], PROTOCOL_VERSION);
        assert_eq!(fixture["status"], "incompatible");
        assert_eq!(fixture["data"], data);
        assert_eq!(
            data["error"],
            format!(
                "daemon protocol 2 is unsupported; this daemon supports protocol {PROTOCOL_VERSION}"
            )
        );
    }

    #[test]
    fn delegation_status_uses_live_state_and_latest_execution_event() {
        let succeeded = neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED.to_owned();
        let failed = neurust::bus::kind::SESSION_EXECUTION_FAILED.to_owned();
        let interrupted = neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED.to_owned();
        let started = neurust::bus::kind::SESSION_EXECUTION_STARTED.to_owned();

        assert_eq!(
            delegation_status_from_event_kinds(true, std::slice::from_ref(&succeeded)),
            DelegationStatus::Running
        );
        assert_eq!(
            delegation_status_from_event_kinds(false, &[succeeded.clone(), failed.clone()]),
            DelegationStatus::Failed
        );
        assert_eq!(
            delegation_status_from_event_kinds(false, &[interrupted]),
            DelegationStatus::Interrupted
        );
        assert_eq!(
            delegation_status_from_event_kinds(false, &[succeeded, started]),
            DelegationStatus::Unknown,
            "a stale success must not hide a later execution with no recorded outcome"
        );
        assert_eq!(delegation_status_from_event_kinds(false, &[]), DelegationStatus::Idle);
    }

    #[test]
    fn delegation_summary_nests_session_fields_and_serializes_status_tags() {
        let summary = DelegationSummary {
            session: SessionSummary {
                id: "ses_child".into(),
                parent_id: Some("ses_parent".into()),
                forked_from: None,
                project_id: "prj_test".into(),
                title: Some("inspect".into()),
                agent_id: Some("general".into()),
                model_ref: None,
                permission_mode: "deny_all".into(),
                policy_generation: 0,
                pinned: false,
                created_at: 1,
                updated_at: 2,
                archived_at: None,
                tokens: Default::default(),
                cost: 0.0,
            },
            status: DelegationStatus::Succeeded,
        };
        let encoded = serde_json::to_value(summary).expect("delegation JSON");
        assert_eq!(encoded["status"], "succeeded");
        assert_eq!(encoded["session"]["id"], "ses_child");
        assert_eq!(encoded["session"]["permission_mode"], "deny_all");
        assert_eq!(encoded["session"]["tokens"]["input"], 0);
        let decoded: DelegationSummary =
            serde_json::from_value(encoded).expect("delegation JSON round trip");
        assert_eq!(decoded.session.id, "ses_child");
        assert_eq!(decoded.status, DelegationStatus::Succeeded);
    }

    #[test]
    fn mcp_status_distinguishes_disabled_connected_failed_and_unavailable_servers() {
        let config = toml::from_str::<neurust::config::Config>(
            "[mcp.disabled]\nenabled = false\n\n[mcp.connected]\nenabled = true\n\n[mcp.failed]\nenabled = true\n\n[mcp.unavailable]\nenabled = true\n",
        )
        .expect("MCP fixture config")
        .mcp;
        let status = configured_mcp_server_status(
            &config,
            &std::collections::HashSet::from(["connected".to_owned()]),
            &std::collections::HashMap::from([("failed".to_owned(), "refused".to_owned())]),
        );
        let by_name = status
            .iter()
            .map(|entry| (entry["name"].as_str().unwrap(), entry))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(by_name["disabled"]["status"], "disabled");
        assert_eq!(by_name["connected"]["status"], "connected");
        assert_eq!(by_name["failed"]["status"], "failed");
        assert_eq!(by_name["failed"]["failure"], "refused");
        assert_eq!(by_name["unavailable"]["status"], "unavailable");
    }

    #[test]
    fn mcp_tool_status_groups_namespaced_tools_by_server() {
        let status = mcp_server_tool_status(
            &["docs".to_owned(), "db".to_owned()],
            &["mcp__docs__search", "mcp__docs__resources_list", "mcp__db__lookup"],
        );

        assert_eq!(status[0]["server"], "docs");
        assert_eq!(status[0]["tools"], serde_json::json!(["resources_list", "search"]));
        assert_eq!(status[1]["server"], "db");
        assert_eq!(status[1]["tools"], serde_json::json!(["lookup"]));
    }

    #[test]
    fn mcp_policy_status_keeps_action_matched_rules_and_sources_in_order() {
        let status = mcp_server_tool_policy_status(
            &["docs".to_owned(), "db".to_owned()],
            &[
                ("mcp__docs__search", "mcp__docs__search"),
                ("mcp__docs__resources_list", "mcp__docs__resources_list"),
                ("mcp__db__lookup", "mcp__db__lookup"),
            ],
            &[
                ("*".to_owned(), "*".to_owned(), "ask".to_owned(), "active config"),
                (
                    "mcp__docs__search".to_owned(),
                    "network:docs.example:443".to_owned(),
                    "allow".to_owned(),
                    "saved",
                ),
            ],
        );

        let search = &status[0]["tools"][1];
        assert_eq!(search["name"], "search");
        assert_eq!(search["rules"][0]["effect"], "ask");
        assert_eq!(search["rules"][1]["source"], "saved");
        let lookup = &status[1]["tools"][0];
        assert_eq!(lookup["name"], "lookup");
        assert_eq!(lookup["rules"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn mcp_grant_revoke_accepts_only_exact_bounded_targets() {
        assert!(is_exact_mcp_permission_action("mcp__docs__search"));
        assert!(!is_exact_mcp_permission_action("shell"));
        assert!(!is_exact_mcp_permission_action("mcp__docs__*"));
        assert!(is_exact_mcp_permission_resource("network:docs.example:443"));
        assert!(is_exact_mcp_permission_resource("*"));
        assert!(!is_exact_mcp_permission_resource(""));
        assert!(!is_exact_mcp_permission_resource("bad\nresource"));
    }

    #[test]
    fn check_output_preserves_exit_status_streams_and_limits() {
        let output = check_output_from_metadata(&serde_json::json!({
            "exitCode": 2,
            "timedOut": false,
            "truncated": true,
            "stdout": "build output",
            "stderr": "src/main.rs:4: error: broken",
        }));
        assert_eq!(output.exit_code, Some(2));
        assert!(!output.timed_out);
        assert!(output.truncated);
        assert_eq!(output.stdout, "build output");
        assert_eq!(output.stderr, "src/main.rs:4: error: broken");
    }

    #[tokio::test]
    async fn session_check_rejects_empty_and_oversized_commands_before_runtime_lookup() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = UserHost::new_with_identity(identity).expect("daemon state");
        let workspace = "unused workspace";
        assert!(
            session_check_in_daemon(
                &state,
                workspace,
                "terminal",
                "unused-session",
                serde_json::json!({"command": "  "}),
            )
            .await
            .is_err()
        );
        assert!(
            session_check_in_daemon(
                &state,
                workspace,
                "terminal",
                "unused-session",
                serde_json::json!({"command": "x".repeat(8_193)}),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn session_tool_preflight_rejects_missing_and_oversized_inputs() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = UserHost::new_with_identity(identity).expect("daemon state");
        assert!(
            session_tool_preflight_in_daemon(
                &state,
                "unused workspace",
                "terminal",
                "unused-session",
                serde_json::json!({"name": "edit"}),
            )
            .await
            .is_err()
        );
        assert!(
            session_tool_preflight_in_daemon(
                &state,
                "unused workspace",
                "terminal",
                "unused-session",
                serde_json::json!({"name": "edit", "input": "x".repeat(1024 * 1024 + 1)}),
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn session_search_rpc_returns_case_insensitive_matches() {
        on_daemon_sized_stack(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("RPC test runtime")
                .block_on(session_search_rpc_returns_case_insensitive_matches_inner());
        });
    }

    async fn session_search_rpc_returns_case_insensitive_matches_inner() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = Arc::new(UserHost::new_with_identity(identity).expect("daemon state"));
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");
        let message_id = "msg_search_test";
        runtime
            .store
            .insert_message(&neurust_store::Message {
                id: message_id.to_owned(),
                session_id: session.id.clone(),
                role: neurust_store::Role::User,
                created_at: 1,
                completed_at: None,
                agent_id: None,
                model_ref: None,
                finish: None,
                error: None,
                tokens: Default::default(),
                cost: 0.0,
            })
            .expect("insert message");
        runtime
            .store
            .insert_part(&neurust_store::Part {
                id: "part_search_test".to_owned(),
                message_id: message_id.to_owned(),
                session_id: session.id.clone(),
                ordinal: 0,
                kind: neurust_store::PartKind::Text,
                text: Some("needle in workspace transcript".to_owned()),
                tool_call_id: None,
                tool_name: None,
                tool_input: None,
                tool_output: None,
                tool_error: None,
                tool_status: None,
                tool_metadata: None,
                created_at: 1,
                completed_at: None,
            })
            .expect("insert part");

        let response = daemon_rpc(
            Arc::clone(&state),
            Request {
                protocol: PROTOCOL_VERSION,
                operation: "sessions.search".to_owned(),
                workspace: Some(workspace.path().to_string_lossy().into_owned()),
                mode: Some("terminal".to_owned()),
                limit: Some(20),
                session: None,
                after: None,
                data: serde_json::json!({"query": "NEEDLE"}),
                client_config: None,
                client_configs: Vec::new(),
            },
        )
        .await;
        assert_eq!(response.status, "ok");
        assert_eq!(response.data.as_array().unwrap().len(), 1);
        assert_eq!(response.data[0]["session_id"], session.id);
        assert_eq!(response.data[0]["message_id"], message_id);
    }

    #[test]
    fn system_peer_admission_uses_the_startup_membership_snapshot() {
        let members =
            vec![(1001, PathBuf::from("/home/alice")), (1002, PathBuf::from("/home/bob"))];
        let admitted = supervisor::startup_admitted_uids(&members, 995);

        assert!(admitted.contains(&1001));
        assert!(admitted.contains(&1002));
        assert!(admitted.contains(&995));
        assert!(admitted.contains(&0));
        assert!(!admitted.contains(&1003));
    }

    #[test]
    fn credential_broker_requires_matching_authenticated_uid() {
        assert!(verify_broker_principal(Some(1001), Some(1001)).is_ok());
        assert!(verify_broker_principal(Some(1001), Some(1002)).is_err());
        assert!(verify_broker_principal(Some(1001), None).is_err());
        assert!(verify_broker_principal(None, Some(1001)).is_err());
    }

    #[tokio::test]
    async fn task_reload_activates_client_snapshot_without_reading_config_directory() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = UserHost::new_with_identity(identity).expect("daemon state");

        let (generation, enabled, _) = state.reload_tasks("").await.expect("empty task config");

        assert_eq!(generation, 1);
        assert_eq!(enabled, 0);
        assert!(!state.identity.paths().config_dir.join("tasks.toml").exists());
        assert_eq!(state.store.active_task_generation().expect("active generation").0, 1);
    }

    #[tokio::test]
    async fn workspace_revoke_stops_runtime_and_requires_explicit_restore() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = UserHost::new_with_identity(identity).expect("daemon state");
        let path = workspace.path().to_string_lossy().into_owned();
        let original = {
            let lease = state.runtime(&path, "terminal").await.expect("runtime");
            lease
                .manager
                .create(neurust::session::CreateOptions::default())
                .await
                .expect("session");
            state
                .workspace_hosts
                .get(workspace.path())
                .await
                .expect("workspace host")
                .runtime
                .get()
                .expect("initialized runtime")
                .clone()
        };

        state.revoke_workspace(&path).await.expect("stop workspace workers");
        assert!(original.manager.create(neurust::session::CreateOptions::default()).await.is_err());
        let reload_error = original.reload().await.expect_err("revoked runtime cannot reload");
        assert!(reload_error.contains("shutting down"), "unexpected reload error: {reload_error}");
        assert!(state.runtime(&path, "terminal").await.is_err());

        state.restore_workspace(&path).await.expect("restore after ACL grant");
        let restored = state.runtime(&path, "terminal").await.expect("new runtime");
        assert_eq!(restored.cwd.as_path(), workspace.path());
        assert!(!Arc::ptr_eq(
            &original,
            state
                .workspace_hosts
                .get(workspace.path())
                .await
                .expect("restored host")
                .runtime
                .get()
                .unwrap()
        ));
    }

    #[tokio::test]
    async fn revoked_workspace_rejects_config_snapshot_reads_and_updates() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = UserHost::new_with_identity(identity).expect("daemon state");
        let workspace_path = workspace.path().to_string_lossy().into_owned();
        state.revoke_workspace(&workspace_path).await.expect("revoke workspace");

        let snapshot = picogent_config::config_model::ConfigWalk::client_snapshot(
            &state.identity,
            workspace.path(),
        )
        .expect("client config snapshot");
        assert!(
            state
                .cache_workspace_config_snapshot(&workspace_path, snapshot)
                .await
                .expect_err("revoked workspace must reject config updates")
                .contains("workspace access is revoked")
        );
        assert!(
            state
                .client_config_snapshot(workspace.path())
                .await
                .expect_err("revoked workspace must reject config reads")
                .contains("workspace access is revoked")
        );
        assert!(
            state.workspace_hosts.get(workspace.path()).await.is_none(),
            "config access must not recreate the removed workspace host"
        );
    }

    #[tokio::test]
    async fn concurrent_workspace_initialization_finishes_before_revoke_and_cannot_restore_access()
    {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = Arc::new(UserHost::new_with_identity(identity).expect("daemon state"));
        let workspace_string = workspace.path().to_string_lossy().into_owned();

        let (first, second) = tokio::join!(
            state.runtime(&workspace_string, "terminal"),
            state.runtime(&workspace_string, "terminal"),
        );
        let first = first.expect("first runtime initialization");
        let second = second.expect("second runtime initialization");
        assert!(first.shares_runtime_with(&second), "runtime initialization must be single-flight");

        let revoking_state = Arc::clone(&state);
        let revoking_workspace = workspace_string.clone();
        let revocation =
            tokio::spawn(async move { revoking_state.revoke_workspace(&revoking_workspace).await });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!revocation.is_finished(), "revocation waits for active workspace leases");
        drop(first);
        drop(second);
        revocation.await.expect("revocation task").expect("workspace revoke");

        assert!(
            state.runtime(&workspace_string, "terminal").await.is_err(),
            "a runtime request after revocation cannot restore workspace access"
        );
    }

    #[tokio::test]
    async fn run_service_rejects_a_session_from_another_workspace() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let first_workspace = tempfile::tempdir().expect("first workspace");
        let second_workspace = tempfile::tempdir().expect("second workspace");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = UserHost::new_with_identity(identity).expect("daemon state");
        let first_path = first_workspace.path().to_string_lossy().into_owned();
        let second_path = second_workspace.path().to_string_lossy().into_owned();
        let first = state.runtime(&first_path, "terminal").await.expect("first runtime");
        let second = state.runtime(&second_path, "terminal").await.expect("second runtime");
        let session = first
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session in first workspace");

        let run_service = crate::run_service::RunService::new(&second);
        for selection in [
            crate::run_service::SessionSelection::Existing(&session.id),
            crate::run_service::SessionSelection::Create { id: Some(&session.id) },
        ] {
            let error = run_service
                .resolve_session(crate::run_service::SessionRequest {
                    selection,
                    agent: None,
                    model: None,
                    permission_mode: neurust::permission::Mode::DenyAll,
                })
                .await
                .expect_err("a run must not cross workspace boundaries");

            assert!(error.contains("not found in this workspace"), "unexpected error: {error}");
        }
        let unchanged =
            first.store.session(&session.id).expect("session remains readable").unwrap();
        assert_eq!(unchanged.permission_mode, neurust::permission::Mode::Prompt);
        state.shutdown_workspaces().await;
    }

    #[test]
    fn session_permission_mode_rpc_persists_future_turn_mode() {
        on_daemon_sized_stack(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .expect("concurrent RPC test runtime")
                .block_on(session_permission_mode_rpc_persists_future_turn_mode_inner());
        });
    }

    async fn session_permission_mode_rpc_persists_future_turn_mode_inner() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = Arc::new(UserHost::new_with_identity(identity).expect("daemon state"));
        let workspace_path = workspace.path().to_string_lossy().into_owned();
        let created = daemon_rpc(
            Arc::clone(&state),
            Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.create".into(),
                workspace: Some(workspace_path.clone()),
                mode: Some("terminal".into()),
                limit: None,
                session: None,
                after: None,
                data: serde_json::to_value(CreateSessionRequest::default()).unwrap(),
                client_config: None,
                client_configs: Vec::new(),
            },
        )
        .await;
        assert_eq!(created.status, "ok", "{}", created.data);
        let session_id = created.data["id"].as_str().expect("session ID").to_owned();
        let response = daemon_rpc(
            Arc::clone(&state),
            Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.permission_mode.set".into(),
                workspace: Some(workspace_path),
                mode: Some("terminal".into()),
                limit: None,
                session: Some(session_id.clone()),
                after: None,
                data: serde_json::json!({"permission_mode": "auto"}),
                client_config: None,
                client_configs: Vec::new(),
            },
        )
        .await;
        assert_eq!(response.status, "ok", "{}", response.data);
        let session =
            state.store.session(&session_id).expect("read session").expect("session exists");
        assert_eq!(session.permission_mode, neurust::permission::Mode::AutoAccept);
        assert_eq!(response.data["permission_mode"], "auto_accept");
        state.shutdown_workspaces().await;
    }

    #[test]
    fn concurrent_prompt_rpc_keeps_each_requests_selected_mode() {
        on_daemon_sized_stack(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .expect("concurrent RPC test runtime")
                .block_on(concurrent_prompt_rpc_keeps_each_requests_selected_mode_inner());
        });
    }

    async fn concurrent_prompt_rpc_keeps_each_requests_selected_mode_inner() {
        use neurust::permission::Mode;
        use tokio::task::JoinSet;

        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let state = Arc::new(UserHost::new_with_identity(identity).expect("daemon state"));
        let workspace_path = workspace.path().to_string_lossy().into_owned();

        let created = daemon_rpc(
            Arc::clone(&state),
            Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.create".into(),
                workspace: Some(workspace_path.clone()),
                mode: Some("terminal".into()),
                limit: None,
                session: None,
                after: None,
                data: serde_json::to_value(CreateSessionRequest::default()).unwrap(),
                client_config: None,
                client_configs: Vec::new(),
            },
        )
        .await;
        assert_eq!(created.status, "ok");
        let session_id = created.data["id"].as_str().expect("created session id").to_owned();

        let mut calls = JoinSet::new();
        for (mode, prefix) in [("terminal", "terminal"), ("auto", "auto"), ("deny", "deny")] {
            for sequence in 0..8 {
                let state = Arc::clone(&state);
                let workspace = workspace_path.clone();
                let session_id = session_id.clone();
                let input = neurust::session::PromptInput {
                    id: Some(format!("rpc_{prefix}_{sequence}")),
                    text: format!("prompt {sequence}"),
                    ..Default::default()
                };
                let data = serde_json::to_value(SessionPromptRequest {
                    input: serde_json::to_value(input).expect("prompt input data"),
                    queue: true,
                })
                .expect("prompt request data");
                let request = Request {
                    protocol: PROTOCOL_VERSION,
                    operation: "session.prompt".into(),
                    workspace: Some(workspace),
                    mode: Some(mode.into()),
                    limit: None,
                    session: Some(session_id),
                    after: None,
                    data,
                    client_config: None,
                    client_configs: Vec::new(),
                };
                calls.spawn(async move { daemon_rpc(state, request).await });
            }
        }
        while let Some(result) = calls.join_next().await {
            let response = result.expect("prompt RPC task");
            assert_eq!(response.status, "ok", "{}", response.data);
        }

        let items = state.store.inbox_items(&session_id).expect("persisted prompt inbox");
        assert_eq!(items.len(), 24);
        let mut newest_snapshot = None;
        for item in items {
            let prompt: neurust::session::PromptInput =
                serde_json::from_str(&item.payload).expect("persisted prompt");
            let id = prompt.id.as_deref().expect("prompt id");
            let expected_mode = if id.starts_with("rpc_terminal_") {
                Mode::Prompt
            } else if id.starts_with("rpc_auto_") {
                Mode::AutoAccept
            } else if id.starts_with("rpc_deny_") {
                Mode::DenyAll
            } else {
                panic!("unexpected prompt id {id}");
            };
            let mode = prompt.permission_mode.expect("admitted permission mode");
            let generation = prompt.policy_generation.expect("admitted policy generation");
            assert_eq!(mode, expected_mode, "concurrent RPCs crossed permission modes");
            if newest_snapshot.is_none_or(|(newest, _)| generation > newest) {
                newest_snapshot = Some((generation, mode));
            }
        }
        let final_session = state.store.session(&session_id).unwrap().unwrap();
        assert_eq!(
            newest_snapshot,
            Some((final_session.policy_generation, final_session.permission_mode))
        );
        state.shutdown_workspaces().await;
    }

    #[tokio::test]
    async fn client_config_snapshot_survives_daemon_state_reconstruction() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let config_dir = home.path().join(".config/picogent");
        std::fs::create_dir_all(config_dir.join("agents")).expect("user config directory");
        std::fs::write(
            config_dir.join("picogent.toml"),
            "model = 'provider/model'\ninstructions = ['notes.md']",
        )
        .expect("user config");
        std::fs::write(
            config_dir.join("agents/reviewer.md"),
            "+++\nname = 'Reviewer'\n+++\nReview.",
        )
        .expect("user agent asset");
        std::fs::write(config_dir.join("notes.md"), "User-level instructions.")
            .expect("user instruction asset");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let submitted =
            picogent_config::config_model::ConfigWalk::client_snapshot(&identity, workspace.path())
                .expect("client snapshot");
        std::fs::remove_file(config_dir.join("picogent.toml"))
            .expect("daemon must not need the user's config file");
        std::fs::remove_dir_all(config_dir.join("agents"))
            .expect("daemon must not need the user's agent files");
        std::fs::remove_file(config_dir.join("notes.md"))
            .expect("daemon must not need the user's instruction files");
        let first = UserHost::new_with_identity(Arc::clone(&identity)).expect("first daemon state");
        let path = workspace.path().to_string_lossy().into_owned();
        first
            .cache_workspace_config_snapshot(&path, submitted.clone())
            .await
            .expect("persist client snapshot");

        let restarted =
            UserHost::new_with_identity(Arc::clone(&identity)).expect("restarted daemon state");
        let restored = restarted
            .client_config_snapshot(workspace.path())
            .await
            .expect("load persisted snapshot")
            .expect("snapshot is present after restart");
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(submitted).unwrap()
        );
        let runtime_config = picogent_config::config_model::ConfigWalk::from_client_snapshot(
            restored,
            &identity,
            workspace.path(),
        )
        .expect("restore runtime config assets");
        let user_assets = runtime_config.structured.dirs.get(1).expect("user asset dir");
        assert!(user_assets.join("agents/reviewer.md").is_file());
        assert_eq!(
            std::fs::read_to_string(user_assets.join("notes.md")).unwrap(),
            "User-level instructions."
        );
    }

    #[tokio::test]
    async fn system_daemon_rejects_chatgpt_auth_snapshots_and_legacy_cache() {
        let home = tempfile::tempdir().expect("user home");
        let data = tempfile::tempdir().expect("daemon state");
        let workspace = tempfile::tempdir().expect("workspace");
        let config_dir = home.path().join(".config/picogent");
        std::fs::create_dir_all(&config_dir).expect("user config directory");
        std::fs::write(
            config_dir.join("picogent.toml"),
            "[extensions.picogent.auth]\nopenai = 'chatgpt'\n",
        )
        .expect("user ChatGPT auth config");
        let identity = Arc::new(picogent_config::identity::system_user_identity_at(
            home.path().to_path_buf(),
            data.path().to_path_buf(),
        ));
        let snapshot =
            picogent_config::config_model::ConfigWalk::client_snapshot(&identity, workspace.path())
                .expect("client snapshot");
        let workspace_path = workspace.path().to_string_lossy().into_owned();

        let per_user =
            UserHost::new_with_identity(Arc::clone(&identity)).expect("per-user daemon state");
        per_user
            .cache_workspace_config_snapshot(&workspace_path, snapshot.clone())
            .await
            .expect("legacy per-user mode snapshot");

        #[cfg(unix)]
        let owner_uid = {
            // SAFETY: geteuid has no pointer arguments and returns the test process UID.
            unsafe { libc::geteuid() }
        };
        #[cfg(not(unix))]
        let owner_uid = 7;
        let system = UserHost::new_with_principal(Arc::clone(&identity), Some(owner_uid))
            .expect("system daemon user state");
        let error = system
            .cache_workspace_config_snapshot(&workspace_path, snapshot)
            .await
            .expect_err("system daemon must reject newly submitted ChatGPT Plan auth");
        assert!(error.contains("disabled in multi-user system-daemon mode"));

        let error = system
            .client_config_snapshot(workspace.path())
            .await
            .expect_err("system daemon must reject legacy persisted ChatGPT Plan auth");
        assert!(error.contains("disabled in multi-user system-daemon mode"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn system_user_registry_separates_stores_by_authenticated_uid() {
        use std::os::unix::fs::MetadataExt;

        let state_root = tempfile::tempdir().expect("system state root");
        let first_home = tempfile::tempdir().expect("first user home");
        let second_home = tempfile::tempdir().expect("second user home");
        // SAFETY: geteuid takes no pointers and returns the current test user's UID.
        let first_uid = unsafe { libc::geteuid() };
        let second_uid = first_uid.wrapping_add(1);
        let registry = UserHostRegistry::new(state_root.path().to_path_buf());

        let (first, created) = registry
            .state_for(PrincipalId(first_uid), first_home.path().to_path_buf())
            .await
            .expect("first user state");
        assert!(created);
        let (same_first, created) = registry
            .state_for(PrincipalId(first_uid), second_home.path().to_path_buf())
            .await
            .expect("existing state");
        assert!(!created);
        assert!(Arc::ptr_eq(&first, &same_first));

        let (second, created) = registry
            .state_for(PrincipalId(second_uid), second_home.path().to_path_buf())
            .await
            .expect("second user state");
        assert!(created);
        assert_ne!(first.identity.paths().database, second.identity.paths().database);
        assert!(!Arc::ptr_eq(&first.store, &second.store));
        assert_eq!(
            std::fs::metadata(first.identity.paths().data_dir.as_path())
                .expect("first private state directory")
                .mode()
                & 0o777,
            0o700
        );

        let first_project = first
            .store
            .ensure_project(first_home.path().to_str().expect("first home is UTF-8"))
            .expect("first project");
        let second_project = second
            .store
            .ensure_project(second_home.path().to_str().expect("second home is UTF-8"))
            .expect("second project");
        let shared_session_id = "ses_shared";
        let session = |project_id: String, title: &str| neurust_store::Session {
            id: shared_session_id.to_owned(),
            parent_id: None,
            forked_from: None,
            project_id,
            title: Some(title.to_owned()),
            agent_id: None,
            model_ref: None,
            permission_mode: neurust::permission::Mode::DenyAll,
            policy_generation: 0,
            pinned: false,
            created_at: 1,
            updated_at: 1,
            archived_at: None,
            tokens: neurust_store::TokenUsage::default(),
            cost: 0.0,
        };
        first
            .store
            .create_session(&session(first_project, "first user's session"))
            .expect("create first user's session");
        assert!(
            second.store.session(shared_session_id).expect("query second user's store").is_none(),
            "first user's session ID must not resolve in the second user's database"
        );
        second
            .store
            .create_session(&session(second_project, "second user's session"))
            .expect("create second user's session with the same ID");
        assert_eq!(
            first.store.session(shared_session_id).unwrap().unwrap().title.as_deref(),
            Some("first user's session")
        );
        assert_eq!(
            second.store.session(shared_session_id).unwrap().unwrap().title.as_deref(),
            Some("second user's session")
        );

        let definition = |owner: &str| neurust_store::scheduled_tasks::Definition {
            id: "task_shared".to_owned(),
            enabled: true,
            config_json: format!(r#"{{"owner":"{owner}"}}"#),
            next_fire_utc: Some(100),
        };
        first
            .store
            .activate_task_generation(1, vec![definition("first")], 1)
            .expect("activate first user's task generation");
        second
            .store
            .activate_task_generation(1, vec![definition("second")], 1)
            .expect("activate second user's task generation");
        let first_task = first.store.active_task_generation().unwrap().1.remove(0);
        let second_task = second.store.active_task_generation().unwrap().1.remove(0);
        assert_ne!(first_task.config_json, second_task.config_json);

        let run = |owner: &str| neurust_store::scheduled_tasks::Run {
            id: "run_shared".to_owned(),
            task_id: "task_shared".to_owned(),
            generation: 1,
            occurrence_utc: 100,
            state: neurust_store::scheduled_tasks::RunState::Queued,
            created_at: 1,
            session_id: None,
            effective_policy_json: Some(format!(r#"{{"owner":"{owner}"}}"#)),
            error: None,
        };
        assert!(
            first.store.record_task_occurrence(run("first"), Some(200)).unwrap(),
            "first user's scheduled run is stored"
        );
        assert!(
            second.store.task_run("run_shared").unwrap().is_none(),
            "first user's run ID must not resolve in the second user's database"
        );
        assert!(
            second.store.record_task_occurrence(run("second"), Some(200)).unwrap(),
            "second user can use the same run ID"
        );
        assert_ne!(
            first.store.task_run("run_shared").unwrap().unwrap().effective_policy_json,
            second.store.task_run("run_shared").unwrap().unwrap().effective_policy_json
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_user_host_initialization_is_single_flight() {
        // SAFETY: geteuid takes no pointers and returns the current test user's UID.
        let uid = unsafe { libc::geteuid() };
        let state_root = tempfile::tempdir().expect("system state root");
        let first_home = tempfile::tempdir().expect("first user home");
        let second_home = tempfile::tempdir().expect("second user home");
        let registry = Arc::new(UserHostRegistry::new(state_root.path().to_path_buf()));

        let (first, second) = tokio::join!(
            registry.state_for(PrincipalId(uid), first_home.path().to_path_buf()),
            registry.state_for(PrincipalId(uid), second_home.path().to_path_buf()),
        );
        let (first, first_created) = first.expect("first user host");
        let (second, second_created) = second.expect("second user host");

        assert_ne!(first_created, second_created);
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[cfg(unix)]
    #[test]
    fn system_workspace_access_requires_the_authenticated_owner() {
        let workspace = tempfile::tempdir().expect("workspace");
        // SAFETY: geteuid takes no pointers and returns the current test user's UID.
        let uid = unsafe { libc::geteuid() };
        assert!(user_host::verify_workspace_owner(workspace.path(), uid).is_ok());
        assert!(user_host::verify_workspace_owner(workspace.path(), uid.wrapping_add(1)).is_err());
    }

    async fn read_response<R>(reader: &mut R) -> Response
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        use tokio::io::AsyncReadExt;

        let mut length = [0_u8; 4];
        reader.read_exact(&mut length).await.expect("response length");
        let length = u32::from_be_bytes(length) as usize;
        assert!(length <= MAX_RESPONSE_BYTES, "test response is bounded");
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).await.expect("response body");
        serde_json::from_slice(&bytes).expect("valid daemon response")
    }

    async fn daemon_rpc(state: Arc<UserHost>, request: Request) -> Response {
        daemon_rpc_authenticated(state, request, None).await.expect("daemon RPC")
    }

    async fn daemon_rpc_authenticated(
        state: Arc<UserHost>,
        request: Request,
        peer_uid: Option<u32>,
    ) -> Result<Response, String> {
        use tokio::io::AsyncWriteExt;

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let server_task =
            tokio::spawn(super::rpc::handle_connection(server, shutdown, state, false, peer_uid));
        let bytes = picogent_protocol::encode_request(&request).expect("encode request");
        client.write_all(&(bytes.len() as u32).to_be_bytes()).await.expect("write request length");
        client.write_all(&bytes).await.expect("write request body");
        let response = read_response(&mut client).await;
        server_task.await.expect("daemon RPC task")?;
        Ok(response)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn system_user_rpc_requires_peer_to_match_selected_user_state() {
        let state_root = tempfile::tempdir().expect("system state root");
        let first_home = tempfile::tempdir().expect("first user home");
        let second_home = tempfile::tempdir().expect("second user home");
        let workspace = tempfile::tempdir().expect("first user's workspace");
        // SAFETY: geteuid takes no pointers and returns the current test user's UID.
        let first_uid = unsafe { libc::geteuid() };
        let second_uid = first_uid.wrapping_add(1);
        let registry = UserHostRegistry::new(state_root.path().to_path_buf());
        let (first, _) = registry
            .state_for(PrincipalId(first_uid), first_home.path().to_path_buf())
            .await
            .expect("first user's state");
        let (second, _) = registry
            .state_for(PrincipalId(second_uid), second_home.path().to_path_buf())
            .await
            .expect("second user's state");
        let health = |client_configs| Request {
            protocol: PROTOCOL_VERSION,
            operation: "health".to_owned(),
            workspace: None,
            mode: None,
            limit: None,
            session: None,
            after: None,
            data: serde_json::Value::Null,
            client_config: None,
            client_configs,
        };

        for (state, uid) in [(first.clone(), first_uid), (second.clone(), second_uid)] {
            let response = daemon_rpc_authenticated(state, health(Vec::new()), Some(uid))
                .await
                .expect("authenticated user RPC");
            assert_eq!(response.status, "ok");
            assert_eq!(response.data["system_service"], true);
        }

        let workspace_path = workspace.path().to_string_lossy().into_owned();
        let snapshot = picogent_config::config_model::ConfigWalk::client_snapshot(
            &first.identity,
            workspace.path(),
        )
        .expect("first user's client config snapshot");
        let request = health(vec![ClientWorkspaceConfig {
            workspace: workspace_path.clone(),
            snapshot: serde_json::to_value(snapshot.clone()).unwrap(),
        }]);
        let response = daemon_rpc_authenticated(first.clone(), request, Some(first_uid))
            .await
            .expect("first user's config snapshot RPC");
        assert_eq!(response.status, "ok");
        assert_eq!(
            serde_json::to_value(first.client_config_snapshot(workspace.path()).await.unwrap())
                .unwrap(),
            serde_json::to_value(Some(snapshot.clone())).unwrap()
        );
        assert!(
            second.client_config_snapshot(workspace.path()).await.unwrap().is_none(),
            "a user's config snapshot must not appear in another user's state"
        );

        let request = health(vec![ClientWorkspaceConfig {
            workspace: workspace_path,
            snapshot: serde_json::to_value(snapshot).unwrap(),
        }]);
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let bytes =
            picogent_protocol::encode_request(&request).expect("encode cross-user config request");
        use tokio::io::AsyncWriteExt;
        client
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .await
            .expect("write cross-user request length");
        client.write_all(&bytes).await.expect("write cross-user request");
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let mismatch =
            super::rpc::handle_connection(server, shutdown, second.clone(), false, Some(first_uid))
                .await
                .expect_err("a peer must not use another user's state");
        assert!(mismatch.contains("peer does not match per-user state"));
        assert!(
            second.client_config_snapshot(workspace.path()).await.unwrap().is_none(),
            "rejected cross-user config must not be cached"
        );
    }

    #[test]
    fn daemon_file_lock_is_exclusive_and_released_with_its_handle() {
        let directory = tempfile::tempdir().expect("temporary lock directory");
        let path = directory.path().join("daemon.lock");
        let first = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .expect("first lock handle");
        supervisor::try_exclusive_file_lock(&first, &path).expect("first owner acquires lock");

        let second = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("second lock handle");
        assert!(supervisor::try_exclusive_file_lock(&second, &path).is_err());

        drop(first);
        supervisor::try_exclusive_file_lock(&second, &path)
            .expect("lock releases when owner exits");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_lock_file_is_private_and_refuses_a_second_owner() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary lock directory");
        let first =
            supervisor::acquire_daemon_lock(directory.path()).expect("first daemon owns lock");
        let metadata = first.metadata().expect("lock metadata");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert!(supervisor::acquire_daemon_lock(directory.path()).is_err());
    }

    #[test]
    fn interrupted_scheduled_execution_recovers_as_outcome_unknown() {
        use neurust_store::scheduled_tasks::RunState;

        assert_eq!(
            recovered_task_outcome(neurust::bus::kind::SESSION_EXECUTION_SUCCEEDED),
            RunState::Succeeded,
        );
        assert_eq!(
            recovered_task_outcome(neurust::bus::kind::SESSION_EXECUTION_FAILED),
            RunState::Failed,
        );
        assert_eq!(
            recovered_task_outcome(neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED),
            RunState::OutcomeUnknown,
        );
        assert_eq!(
            task_terminal_result(
                neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED,
                &serde_json::json!({}),
            )
            .0,
            RunState::OutcomeUnknown,
            "live observation must keep the same no-automatic-retry rule as recovery",
        );
    }

    #[tokio::test]
    async fn run_service_reconciles_a_terminal_event_from_the_durable_log() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        };
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");
        let service = crate::run_service::RunService::new(&runtime);
        let mut cursor = runtime.manager.replay_cursor(&session.id).expect("initial cursor");
        let mut live_events = service.subscribe();
        runtime.bus.publish(
            neurust::bus::kind::STEP_STARTED,
            Some(&session.id),
            serde_json::json!({"step": 1}),
        );
        let live = service
            .observe_next(&session.id, &mut live_events, &mut cursor)
            .await
            .expect("live event observation");
        assert!(matches!(
            live,
            crate::run_service::ExecutionObservation::Live(event)
                if event.kind == neurust::bus::kind::STEP_STARTED
        ));

        runtime.bus.publish(
            neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED,
            Some(&session.id),
            serde_json::json!({"reason": "simulated lost broadcast"}),
        );

        // Attach after publication to model a lost broadcast. The observer
        // must use the durable event log to discover terminal completion even
        // while unrelated workspace events keep the broadcast channel active.
        let mut late_events = service.subscribe();
        runtime.bus.publish(
            neurust::bus::kind::STEP_STARTED,
            Some("another-session"),
            serde_json::json!({"step": 1}),
        );
        let terminal = service
            .observe_next(&session.id, &mut late_events, &mut cursor)
            .await
            .expect("durable terminal reconciliation");
        let crate::run_service::ExecutionObservation::DurableTerminal(terminal) = terminal else {
            panic!("terminal event must be recovered from the durable log");
        };
        assert_eq!(terminal.kind, neurust::bus::kind::SESSION_EXECUTION_INTERRUPTED);
        assert!(cursor > 0);
        assert_eq!(terminal.data["reason"], "simulated lost broadcast");
    }

    #[tokio::test]
    async fn run_service_rejects_reused_submission_ids_with_different_owners_or_input() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        };
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let first = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("first session");
        let second = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("second session");
        let service = crate::run_service::RunService::new(&runtime);
        let prompt = |text: &str| neurust::session::PromptInput {
            id: Some("sub_stable".to_owned()),
            text: text.to_owned(),
            ..Default::default()
        };

        service
            .admit(&first.id, prompt("original"), Some(neurust::permission::Mode::DenyAll))
            .await
            .expect("original admission");
        service
            .admit(&first.id, prompt("original"), Some(neurust::permission::Mode::DenyAll))
            .await
            .expect("same submission is a safe retry");
        let changed = service
            .admit(&first.id, prompt("changed"), Some(neurust::permission::Mode::DenyAll))
            .await;
        assert!(matches!(changed, Err(error) if error.contains("different prompt input")));
        let cross_session = service
            .admit(&second.id, prompt("original"), Some(neurust::permission::Mode::DenyAll))
            .await;
        assert!(
            matches!(cross_session, Err(error) if error.contains("another session or operation"))
        );
        assert!(!runtime.manager.is_running(&second.id));

        let preflight_id = "sub_preflight_owner";
        runtime
            .store
            .kv_set(
                &crate::run_service::command_preflight_key(&runtime, preflight_id),
                &serde_json::json!({
                    "state": "started",
                    "session_id": first.id,
                    "input_sha256": "already-recorded"
                }),
            )
            .expect("record durable preflight owner");
        let before_mode =
            runtime.manager.get(&second.id).await.expect("second session").permission_mode;
        let preflight = service
            .expand_command_preflight(
                &second.id,
                preflight_id,
                "!echo should-not-run",
                neurust::permission::Mode::Bypass,
            )
            .await;
        assert!(matches!(preflight, Err(error) if error.contains("already bound to session")));
        assert_eq!(
            runtime
                .manager
                .get(&second.id)
                .await
                .expect("second session after rejection")
                .permission_mode,
            before_mode
        );
    }

    #[test]
    fn clean_shutdown_cancels_scheduled_occurrence_for_manual_retry() {
        use neurust_store::scheduled_tasks::RunState;

        let (stopped_state, stopped_reason) = shutdown_task_outcome(true);
        assert_eq!(stopped_state, RunState::Cancelled);
        assert!(stopped_reason.unwrap().contains("retry it manually"));

        let (uncertain_state, uncertain_reason) = shutdown_task_outcome(false);
        assert_eq!(uncertain_state, RunState::Cancelled);
        assert!(uncertain_reason.unwrap().contains("requires inspection"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shutdown_before_workspace_runtime_cancels_the_claimed_occurrence() {
        use neurust_store::scheduled_tasks::RunState;

        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = Arc::new(scheduler_store(workspace.path()));
        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("due occurrence"), 1);
        let claim = store
            .claim_task_run(
                "task_nightly_g1_60000",
                "shutdown-test",
                60_000,
                TASK_RUN_LEASE_SECONDS,
            )
            .expect("claim occurrence")
            .expect("occurrence is claimable");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::clone(&store),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 1,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        shutdown_tx.send(true).expect("shutdown receiver is attached");

        let (terminal, error) = execute_claimed_task(&state, &claim, shutdown_rx)
            .await
            .expect("clean shutdown returns a terminal outcome");
        assert_eq!(terminal, RunState::Cancelled);
        assert!(error.expect("cancellation reason").contains("retry it manually"));
        assert!(
            store
                .finish_task_run(&claim, terminal, 60_001, Some("clean shutdown"))
                .expect("persist cancellation")
        );
        assert_eq!(store.task_run(&claim.run.id).unwrap().unwrap().state, RunState::Cancelled);
        assert!(store.claimable_task_runs(60_001, TASK_RUN_LEASE_SECONDS, 10).unwrap().is_empty());
    }

    fn scheduler_store(workspace: &std::path::Path) -> neurust_store::Store {
        scheduler_store_with_ids(workspace, &["nightly"])
    }

    fn scheduler_store_with_ids(
        workspace: &std::path::Path,
        task_ids: &[&str],
    ) -> neurust_store::Store {
        let definitions = task_ids
            .iter()
            .map(|id| {
                let task = stored_task_config_json(serde_json::json!({
                    "id": id,
                    "enabled": true,
                    "workspace": workspace,
                    "prompt": "Review the project.",
                    "agent": null,
                    "model": null,
                    "session": "new_per_run",
                    "overlap": "skip",
                    "timeout_seconds": 60,
                    "sandbox": "strong",
                    "schedule": {"cron": "* * * * *", "timezone": "UTC"},
                    "policy": {"default": "deny", "network_default": "deny", "tools": []},
                    "misfire": {"policy": "run_once", "grace_seconds": 3600}
                }));
                neurust_store::scheduled_tasks::Definition {
                    id: (*id).to_owned(),
                    enabled: true,
                    config_json: task,
                    next_fire_utc: Some(0),
                }
            })
            .collect();
        let store = neurust_store::Store::memory().expect("in-memory scheduler store");
        store.activate_task_generation(1, definitions, 0).expect("activate test task");
        store
    }

    #[tokio::test]
    async fn system_scheduler_honors_global_cap_above_per_user_default() {
        use neurust_store::scheduled_tasks::RunState;

        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = Arc::new(scheduler_store_with_ids(
            workspace.path(),
            &["review-one", "review-two", "review-three"],
        ));
        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("queue runs"), 3);
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::clone(&store),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 1,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let global_slots = Arc::new(tokio::sync::Semaphore::new(3));
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let mut workers = tokio::task::JoinSet::new();

        launch_claimable_task_runs(&state, &mut workers, &shutdown, &global_slots);

        assert_eq!(workers.len(), 3, "one user's runs may fill the global cap");
        for id in ["review-one", "review-two", "review-three"] {
            assert_eq!(
                store
                    .task_run(&task_occurrence_id(id, 1, 60_000))
                    .expect("read run")
                    .expect("claimed run")
                    .state,
                RunState::Running
            );
        }
        workers.abort_all();
    }

    #[tokio::test]
    async fn separate_user_schedulers_share_the_system_run_cap() {
        use neurust_store::scheduled_tasks::RunState;

        let first_workspace = tempfile::tempdir().expect("first workspace");
        let second_workspace = tempfile::tempdir().expect("second workspace");
        let first_store = Arc::new(scheduler_store(first_workspace.path()));
        let second_store = Arc::new(scheduler_store(second_workspace.path()));
        record_due_task_occurrences(&first_store, 60_000).expect("queue first user's run");
        record_due_task_occurrences(&second_store, 60_000).expect("queue second user's run");

        let make_state = |store: Arc<neurust_store::Store>| {
            Arc::new(UserHost {
                identity: Arc::new(picogent_config::identity::identity()),
                owner_uid: None,
                store,
                workspace_hosts: WorkspaceHostRegistry::default(),
                credential_broker: tokio::sync::Mutex::default(),
                tasks: tokio::sync::RwLock::new(TaskSnapshot {
                    generation: 1,
                    config: crate::scheduled_tasks::TaskFile::default(),
                    last_error: None,
                }),
            })
        };
        let first = make_state(Arc::clone(&first_store));
        let second = make_state(Arc::clone(&second_store));
        let global_slots = Arc::new(tokio::sync::Semaphore::new(1));
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let mut workers = tokio::task::JoinSet::new();

        launch_claimable_task_runs(&first, &mut workers, &shutdown, &global_slots);
        launch_claimable_task_runs(&second, &mut workers, &shutdown, &global_slots);

        assert_eq!(workers.len(), 1, "the shared cap admits only one user's run");
        assert_eq!(
            first_store.task_run("task_nightly_g1_60000").unwrap().unwrap().state,
            RunState::Running
        );
        assert_eq!(
            second_store.task_run("task_nightly_g1_60000").unwrap().unwrap().state,
            RunState::Queued
        );
        workers.abort_all();
    }

    #[test]
    fn scheduler_records_due_occurrence_once_and_advances_cursor() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = scheduler_store(workspace.path());

        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("scheduler tick"), 1);
        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("repeated tick"), 0);
        let (_, definitions) = store.active_task_generation().expect("active task config");
        assert_eq!(definitions[0].next_fire_utc, Some(120_000));
        let runs = store.claimable_task_runs(60_000, 30, 10).expect("queued runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].state, neurust_store::scheduled_tasks::RunState::Queued);
        let policy: neurust::permission::ToolAccessPolicy = serde_json::from_str(
            runs[0].effective_policy_json.as_deref().expect("persisted run policy"),
        )
        .expect("valid effective run policy");
        assert!(policy.tools.is_empty());
        assert!(policy.egress.is_empty());
        assert!(!policy.allow_hardlink_writes);
    }

    #[test]
    fn scheduler_marks_overlapping_occurrence_skipped() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = scheduler_store(workspace.path());

        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("first tick"), 1);
        assert_eq!(record_due_task_occurrences(&store, 120_000).expect("overlap tick"), 1);
        let runs = store.claimable_task_runs(120_000, 30, 10).expect("queued runs");
        assert_eq!(runs.len(), 1, "the skipped overlap is not claimable");
        assert_eq!(runs[0].state, neurust_store::scheduled_tasks::RunState::Queued);
        let skipped = store
            .task_run("task_nightly_g1_120000")
            .expect("read overlap record")
            .expect("overlap occurrence persisted");
        assert_eq!(skipped.state, neurust_store::scheduled_tasks::RunState::Skipped);
        assert_eq!(skipped.error.as_deref(), Some("overlap policy skipped this occurrence"));
        let (_, definitions) = store.active_task_generation().expect("active task config");
        assert_eq!(definitions[0].next_fire_utc, Some(180_000));
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn scheduled_runs_fail_closed_without_the_linux_worker_backend() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let store = Arc::new(scheduler_store(workspace.path()));
        assert_eq!(record_due_task_occurrences(&store, 60_000).expect("queue occurrence"), 1);
        let claim = store
            .claim_task_run("task_nightly_g1_60000", "test-worker", 60_000, TASK_RUN_LEASE_SECONDS)
            .expect("claim queued task")
            .expect("task was claimable");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store,
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 1,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);

        let outcome =
            execute_claimed_task(&state, &claim, shutdown).await.expect("terminal result");
        assert_eq!(outcome.0, neurust_store::scheduled_tasks::RunState::Failed);
        assert!(outcome.1.unwrap().contains("scheduled execution is available only"));
    }

    #[tokio::test]
    async fn usage_report_uses_the_daemon_workspace_project_scope() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });

        let report = usage_report_in_daemon(
            &state,
            Some(&workspace.path().to_string_lossy()),
            "terminal",
            30,
            false,
        )
        .await
        .expect("workspace usage report");
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");

        assert_eq!(report["scope"], runtime.project);
        assert_eq!(report["sessions"], 0);
        assert_eq!(report["input"], 0);
    }

    #[tokio::test]
    async fn session_inbox_rejects_sessions_outside_the_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        let inbox = session_inbox_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
        )
        .await
        .expect("workspace inbox");
        assert_eq!(inbox, serde_json::json!([]));
        assert!(
            session_inbox_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn session_revert_state_is_workspace_scoped_and_reports_empty_state() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        let inspected = session_revert_state_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            Some("missing-message"),
        )
        .await
        .expect("revert state");
        assert_eq!(inspected["revert_guard"]["undoable"], true);
        assert_eq!(inspected["revert_guard"]["previous_reverts"], 0);
        assert!(inspected["undoable_revert"].is_null());
        assert_eq!(inspected["removed_counts"]["messages"], 0);
        assert_eq!(inspected["removed_counts"]["parts"], 0);
        assert!(
            session_revert_state_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
                None,
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn closing_an_idle_session_releases_resources_without_deleting_history() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_stack_size(8 * 1024 * 1024)
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            let workspace = tempfile::tempdir().expect("temporary workspace");
            let other_workspace = tempfile::tempdir().expect("other workspace");
            let state = Arc::new(UserHost {
                identity: Arc::new(picogent_config::identity::identity()),
                owner_uid: None,
                store: Arc::new(neurust_store::Store::memory().expect("shared store")),
                workspace_hosts: WorkspaceHostRegistry::default(),
                credential_broker: tokio::sync::Mutex::default(),
                tasks: tokio::sync::RwLock::new(TaskSnapshot {
                    generation: 0,
                    config: crate::scheduled_tasks::TaskFile::default(),
                    last_error: None,
                }),
            });
            let workspace_path = workspace.path().to_string_lossy();
            let runtime = state.runtime(&workspace_path, "terminal").await.expect("runtime");
            let session = runtime
                .manager
                .create(neurust::session::CreateOptions::default())
                .await
                .expect("session");

            let close_request = |workspace: &std::path::Path| Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.close".into(),
                workspace: Some(workspace.to_string_lossy().into_owned()),
                mode: Some("terminal".into()),
                limit: None,
                session: Some(session.id.clone()),
                after: None,
                data: serde_json::Value::Null,
                client_config: None,
                client_configs: Vec::new(),
            };
            let response = daemon_rpc(state.clone(), close_request(workspace.path())).await;
            assert_eq!(response.status, "ok");
            assert_eq!(response.data["closed"], true);
            assert!(
                runtime.store.session(&session.id).expect("session lookup").is_some(),
                "closing releases attached resources but keeps the durable session"
            );
            let rejected = daemon_rpc(state, close_request(other_workspace.path())).await;
            assert_eq!(rejected.status, "error", "closing remains workspace-scoped");
        });
    }

    #[tokio::test]
    async fn coding_plan_is_durable_bounded_and_workspace_scoped() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let workspace_path = workspace.path().to_string_lossy();
        let runtime = state.runtime(&workspace_path, "terminal").await.expect("runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");
        let plan = picogent_protocol::coding_plan::Plan {
            task: "implement persistent plans".into(),
            steps: vec![picogent_protocol::coding_plan::Step {
                text: "persist the task list".into(),
                complete: true,
                depends_on: Vec::new(),
            }],
            approved: false,
        };
        session_plan_in_daemon(
            &state,
            &workspace_path,
            "terminal",
            &session.id,
            Some(serde_json::to_value(&plan).unwrap()),
        )
        .await
        .expect("save plan");
        assert_eq!(
            session_plan_in_daemon(&state, &workspace_path, "terminal", &session.id, None)
                .await
                .expect("load plan"),
            serde_json::to_value(&plan).unwrap()
        );
        let mut tasks = picogent_protocol::coding_tasks::TaskList::default();
        let first = tasks.add("inspect the change", Vec::new()).expect("add task");
        tasks.add("implement it", vec![first]).expect("add dependent task");
        session_tasks_in_daemon(
            &state,
            &workspace_path,
            "terminal",
            &session.id,
            Some(serde_json::to_value(&tasks).unwrap()),
        )
        .await
        .expect("save tasks");
        assert_eq!(
            session_tasks_in_daemon(&state, &workspace_path, "terminal", &session.id, None)
                .await
                .expect("load tasks"),
            serde_json::to_value(&tasks).unwrap()
        );
        assert!(
            session_plan_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
                None,
            )
            .await
            .is_err()
        );
        assert!(
            session_plan_in_daemon(
                &state,
                &workspace_path,
                "terminal",
                &session.id,
                Some(serde_json::json!({"task": "empty plan", "steps": []})),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn session_sandbox_modes_are_durable_acknowledged_and_ceiling_checked() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let workspace = workspace.path().to_string_lossy().into_owned();
        let runtime = state.runtime(&workspace, "terminal").await.expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");
        let modes = serde_json::json!({
            "modes": {
                "shell": {"mode": "minimal", "acknowledged": true}
            }
        });

        let stored = session_sandbox_modes_in_daemon(
            &state,
            &workspace,
            "terminal",
            &session.id,
            Some(modes),
        )
        .await
        .expect("acknowledged session mode is accepted");
        assert_eq!(stored["shell"]["mode"], "minimal");
        assert_eq!(stored["shell"]["acknowledged"], true);
        assert_eq!(runtime.store.session(&session.id).unwrap().unwrap().policy_generation, 1);

        let error = session_sandbox_modes_in_daemon(
            &state,
            &workspace,
            "terminal",
            &session.id,
            Some(serde_json::json!({
                "modes": {
                    "shell": {"mode": "off", "acknowledged": false}
                }
            })),
        )
        .await
        .expect_err("unacknowledged weaker mode must be rejected");
        assert!(error.contains("acknowledgement"));
        assert_eq!(
            runtime.store.session_sandbox_modes(&session.id).unwrap()["shell"].mode,
            neurust::permission::SandboxMode::Minimal
        );

        runtime.config_walk.lock().unwrap().effective_security_policy.sandbox_mode_max =
            Some(std::collections::BTreeMap::from([(
                picogent_config::security_policy::SandboxCapability::Shell,
                picogent_config::security_policy::SandboxMode::Secure,
            )]));
        let error = session_sandbox_modes_in_daemon(
            &state,
            &workspace,
            "terminal",
            &session.id,
            Some(serde_json::json!({
                "modes": {
                    "shell": {"mode": "minimal", "acknowledged": true}
                }
            })),
        )
        .await
        .expect_err("administrator secure ceiling must reject a weaker choice");
        assert!(error.contains("policy does not allow"), "unexpected ceiling error: {error}");
    }

    #[tokio::test]
    async fn session_mutations_run_on_the_daemon_workspace_manager() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        let renamed = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "rename", "value": {"title": "Review"}}),
        )
        .await
        .expect("rename through daemon");
        assert_eq!(renamed["title"], "Review");

        let pinned = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "set_pinned", "value": true}),
        )
        .await
        .expect("pin through daemon");
        assert_eq!(pinned["pinned"], true);
        assert!(runtime.store.session(&session.id).expect("read pinned session").unwrap().pinned);

        let unpinned = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "set_pinned", "value": false}),
        )
        .await
        .expect("unpin through daemon");
        assert_eq!(unpinned["pinned"], false);

        let fork = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "fork", "value": {}}),
        )
        .await
        .expect("fork through daemon");
        assert_eq!(fork["forked_from"], session.id);

        let reverted = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "revert", "value": {}}),
        )
        .await
        .expect("revert through daemon");
        assert_eq!(reverted["session"], session.id);
        assert_eq!(reverted["undoable"], true);

        let undone = mutate_session_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
            serde_json::json!({"action": "undo_revert", "value": null}),
        )
        .await
        .expect("undo through daemon");
        assert_eq!(undone["session"], session.id);
    }

    #[tokio::test]
    async fn session_cursor_is_workspace_scoped() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        assert_eq!(
            session_cursor_in_daemon(
                &state,
                &workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
            )
            .await
            .expect("cursor"),
            1
        );
        assert!(
            session_cursor_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn shell_jobs_require_a_session_in_the_requested_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let other_workspace = tempfile::tempdir().expect("other workspace");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let runtime = state
            .runtime(&workspace.path().to_string_lossy(), "terminal")
            .await
            .expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");

        let jobs = session_shell_jobs_in_daemon(
            &state,
            &workspace.path().to_string_lossy(),
            "terminal",
            &session.id,
        )
        .await
        .expect("session jobs");
        assert!(jobs.is_empty());
        assert!(
            session_shell_jobs_in_daemon(
                &state,
                &other_workspace.path().to_string_lossy(),
                "terminal",
                &session.id,
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn task_status_lists_schedule_without_exposing_prompt_or_grants() {
        let definition = neurust_store::scheduled_tasks::Definition {
            id: "nightly".into(),
            enabled: true,
            config_json: stored_task_config_json(serde_json::json!({
                "id": "nightly",
                "enabled": true,
                "workspace": "C:/work/project",
                "prompt": "private task prompt",
                "session": "new_per_run",
                "overlap": "skip",
                "timeout_seconds": 600,
                "sandbox": "strong",
                "schedule": {"cron": "0 9 * * 1-5", "timezone": "UTC"},
                "policy": {"default": "deny", "network_default": "deny"},
                "misfire": {"policy": "run_once", "grace_seconds": 300}
            })),
            next_fire_utc: Some(1_800_000_000_000),
        };

        let rows = task_status_rows(&[definition]).expect("valid stored task");
        assert_eq!(rows[0]["id"], "nightly");
        assert_eq!(rows[0]["next_fire_utc_ms"], 1_800_000_000_000_i64);
        assert_eq!(rows[0]["cron"], "0 9 * * 1-5");
        assert!(rows[0].get("prompt").is_none());
        assert!(rows[0].get("policy").is_none());
    }

    #[test]
    fn task_generation_persists_exact_paths_and_runs_read_live_contents() {
        let workspace = tempfile::tempdir().expect("workspace");
        let file = tempfile::NamedTempFile::new().expect("instruction file");
        std::fs::write(file.path(), "initial task instructions").expect("write initial file");
        let path = workspace::canonical_workspace_path(&file.path().to_string_lossy())
            .expect("canonical path");
        let path_text = path.to_string_lossy().replace('\\', "/");
        let task = crate::scheduled_tasks::TaskDefinition {
            id: "daily".into(),
            enabled: true,
            workspace: workspace.path().to_string_lossy().into_owned(),
            prompt: "Summarize changes".into(),
            agent: None,
            model: None,
            session: crate::scheduled_tasks::SessionMode::NewPerRun,
            overlap: crate::scheduled_tasks::OverlapPolicy::Skip,
            timeout_seconds: 60,
            sandbox: crate::scheduled_tasks::SandboxProfile::Strong,
            schedule: crate::scheduled_tasks::Schedule {
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
            },
            policy: crate::scheduled_tasks::TaskPolicy {
                default: crate::scheduled_tasks::DefaultPolicy::Deny,
                network_default: crate::scheduled_tasks::DefaultPolicy::Deny,
                allow_hardlink_writes: false,
                instruction_files: vec![path_text.clone()],
                sandbox_modes: Default::default(),
                tools: Vec::new(),
            },
            misfire: crate::scheduled_tasks::MisfirePolicy {
                policy: crate::scheduled_tasks::MisfireMode::RunOnce,
                grace_seconds: 60,
                overdue: crate::scheduled_tasks::SkipOverduePolicy::WithinGrace,
            },
        };
        let config = crate::scheduled_tasks::TaskFile { tasks: vec![task] };
        let definitions = task_definitions(&config, 0).expect("definitions have daemon access");
        let stored = stored_task_from_json(&definitions[0].config_json).expect("stored task");
        assert_eq!(stored.task.policy.instruction_files, vec![path_text]);
        assert!(stored.instruction_files.is_empty());

        std::fs::write(file.path(), "updated instructions are read at run time")
            .expect("update live file");
        let instructions = load_live_task_instructions(&stored.task).expect("read live file");
        assert_eq!(instructions[0].content, "updated instructions are read at run time");
    }

    #[test]
    fn task_storage_requires_the_current_stored_task_envelope() {
        let task_definition = serde_json::json!({
            "id": "daily",
            "enabled": true,
            "workspace": "/workspace/project",
            "prompt": "Summarize changes",
        });
        assert!(stored_task_from_json(&task_definition.to_string()).is_err());
    }

    #[test]
    fn live_task_instruction_read_fails_when_a_granted_path_disappears() {
        let workspace = tempfile::tempdir().expect("workspace");
        let instructions = tempfile::tempdir().expect("instructions");
        let file = instructions.path().join("rules.md");
        std::fs::write(&file, "Task rules from reload.").expect("write file");
        let canonical =
            workspace::canonical_workspace_path(&file.to_string_lossy()).expect("canonical file");
        let task = crate::scheduled_tasks::TaskDefinition {
            id: "daily".into(),
            enabled: true,
            workspace: workspace.path().to_string_lossy().into_owned(),
            prompt: "Summarize changes".into(),
            agent: None,
            model: None,
            session: crate::scheduled_tasks::SessionMode::NewPerRun,
            overlap: crate::scheduled_tasks::OverlapPolicy::Skip,
            timeout_seconds: 60,
            sandbox: crate::scheduled_tasks::SandboxProfile::Strong,
            schedule: crate::scheduled_tasks::Schedule {
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
            },
            policy: crate::scheduled_tasks::TaskPolicy {
                default: crate::scheduled_tasks::DefaultPolicy::Deny,
                network_default: crate::scheduled_tasks::DefaultPolicy::Deny,
                allow_hardlink_writes: false,
                instruction_files: vec![canonical.to_string_lossy().replace('\\', "/")],
                sandbox_modes: Default::default(),
                tools: Vec::new(),
            },
            misfire: crate::scheduled_tasks::MisfirePolicy {
                policy: crate::scheduled_tasks::MisfireMode::RunOnce,
                grace_seconds: 60,
                overdue: crate::scheduled_tasks::SkipOverduePolicy::WithinGrace,
            },
        };
        std::fs::remove_file(&file).expect("remove granted file");
        assert!(load_live_task_instructions(&task).is_err());
    }

    #[test]
    fn task_run_status_rows_omit_session_and_policy_details() {
        let rows = task_run_status_rows(vec![neurust_store::scheduled_tasks::Run {
            id: "task_daily_g1_100".into(),
            task_id: "daily".into(),
            generation: 1,
            occurrence_utc: 100,
            state: neurust_store::scheduled_tasks::RunState::Failed,
            created_at: 101,
            session_id: Some("ses_private".into()),
            effective_policy_json: Some("secret grants".into()),
            error: Some("worker failed".into()),
        }]);

        assert_eq!(rows[0]["state"], "failed");
        assert_eq!(rows[0]["error"], "worker failed");
        assert!(rows[0].get("session_id").is_none());
        assert!(rows[0].get("effective_policy_json").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_peer_uid_must_match_the_socket_owner() {
        let (server, client) = tokio::net::UnixStream::pair().expect("socket pair");
        let server_peer = server.peer_cred().expect("server peer credentials");
        let client_peer = client.peer_cred().expect("client peer credentials");

        assert_eq!(server_peer.uid(), client_peer.uid());
        supervisor::verify_unix_peer_uid(server_peer.uid(), client_peer.uid())
            .expect("matching uid accepted");
        assert!(
            supervisor::verify_unix_peer_uid(server_peer.uid(), client_peer.uid().wrapping_add(1))
                .is_err()
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn user_restricted_pipe_accepts_the_current_user() {
        use tokio::net::windows::named_pipe::ClientOptions;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let name = format!(r"\\.\pipe\picogent-test-{}-{nonce}", std::process::id());
        let server = supervisor::create_user_pipe(&name, true).expect("restricted pipe");
        assert!(
            supervisor::create_user_pipe(&name, true).is_err(),
            "a second daemon cannot claim first-instance ownership"
        );
        let _concurrent_instance = supervisor::create_user_pipe(&name, false)
            .expect("the owning daemon may create additional concurrent instances");
        let _client = ClientOptions::new().open(&name).expect("same-user pipe client");
        server.connect().await.expect("client connects");
    }

    #[tokio::test]
    async fn every_attached_follower_sees_and_can_answer_the_pending_question() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let state = Arc::new(UserHost {
            identity: Arc::new(picogent_config::identity::identity()),
            owner_uid: None,
            store: Arc::new(neurust_store::Store::memory().expect("shared store")),
            workspace_hosts: WorkspaceHostRegistry::default(),
            credential_broker: tokio::sync::Mutex::default(),
            tasks: tokio::sync::RwLock::new(TaskSnapshot {
                generation: 0,
                config: crate::scheduled_tasks::TaskFile::default(),
                last_error: None,
            }),
        });
        let workspace_path = workspace.path().to_string_lossy().into_owned();
        let runtime = state.runtime(&workspace_path, "terminal").await.expect("workspace runtime");
        let session = runtime
            .manager
            .create(neurust::session::CreateOptions::default())
            .await
            .expect("session");
        let interaction = runtime.manager.interaction.clone();
        interaction.set_answerable(true);
        let asker = {
            let interaction = interaction.clone();
            let session_id = session.id.clone();
            tokio::spawn(async move {
                interaction
                    .ask(
                        neurust::interaction::Asked {
                            id: "question_shared".into(),
                            session_id,
                            call_id: "call_shared".into(),
                            message_id: "message_shared".into(),
                            questions: vec![neurust::interaction::Prompt {
                                question: "Choose a deployment target".into(),
                                header: None,
                                options: Vec::new(),
                                multiple: false,
                            }],
                            metadata: None,
                        },
                        None,
                    )
                    .await
            })
        };
        for _ in 0..50 {
            if !interaction.list().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(interaction.list().await.len(), 1, "question should be pending");

        let mut followers = Vec::new();
        for _ in 0..2 {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            let request = Request {
                protocol: PROTOCOL_VERSION,
                operation: "session.follow".into(),
                workspace: Some(workspace_path.clone()),
                mode: Some("terminal".into()),
                limit: None,
                session: Some(session.id.clone()),
                after: Some(0),
                data: serde_json::Value::Null,
                client_config: None,
                client_configs: Vec::new(),
            };
            let follower = tokio::spawn(super::rpc::stream::handle_follow_connection(
                server,
                request,
                Arc::clone(&state),
            ));
            let attached = read_response(&mut client).await;
            assert_eq!(attached.status, "attached");
            assert!(
                attached.data["questions"]
                    .as_array()
                    .expect("attached question list")
                    .iter()
                    .any(|question| question["id"] == "question_shared")
            );
            followers.push(follower);
        }
        for follower in followers {
            follower.abort();
        }

        let (first, second) = tokio::join!(
            interaction_answer(
                &state,
                &workspace_path,
                serde_json::json!({
                    "id": "question_shared",
                    "outcome": { "kind": "answered", "answers": ["first UI"] }
                }),
            ),
            interaction_answer(
                &state,
                &workspace_path,
                serde_json::json!({
                    "id": "question_shared",
                    "outcome": { "kind": "answered", "answers": ["second UI"] }
                }),
            ),
        );
        let first = first.expect("first UI answer");
        let second = second.expect("second UI answer");
        assert_ne!(first, second, "exactly one UI answer is accepted");
        let winning_answer = if first { "first UI" } else { "second UI" };
        assert_eq!(
            asker.await.expect("waiting question"),
            neurust::interaction::Outcome::Answered(vec![winning_answer.into()]),
        );
    }

    #[test]
    fn request_frames_preserve_interaction_payloads() {
        let payload = serde_json::json!({
            "id": "question-1",
            "outcome": InteractionAnswer::Answered { answers: vec!["yes".to_string()] },
        });
        let bytes = picogent_protocol::encode_request(&Request {
            protocol: PROTOCOL_VERSION,
            operation: "interaction.answer".into(),
            workspace: Some("/workspace".into()),
            mode: None,
            limit: None,
            session: None,
            after: None,
            data: payload.clone(),
            client_config: None,
            client_configs: Vec::new(),
        })
        .unwrap();
        let request: Request = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(request.operation, "interaction.answer");
        assert_eq!(request.workspace.as_deref(), Some("/workspace"));
        assert_eq!(request.data, payload);
    }

    #[test]
    fn requests_cannot_supply_an_os_principal() {
        let request = serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "operation": "health",
            "uid": 0,
            "user_id": 0,
            "home": "/root"
        });
        assert!(serde_json::from_value::<Request>(request).is_err());
    }

    #[test]
    fn interaction_answers_reject_unrecognized_outcomes() {
        let result = serde_json::from_value::<InteractionAnswer>(serde_json::json!({
            "kind": "unanswered",
            "reason": "no UI attached",
        }));

        assert!(result.is_err());
    }

    #[test]
    fn session_mutations_reject_ids_from_another_workspace() {
        let session = neurust_store::Session {
            id: "ses_other".to_string(),
            parent_id: None,
            forked_from: None,
            project_id: "project_other".to_string(),
            title: None,
            agent_id: None,
            model_ref: None,
            permission_mode: neurust::permission::Mode::DenyAll,
            policy_generation: 0,
            pinned: false,
            created_at: 0,
            updated_at: 0,
            archived_at: None,
            tokens: neurust_store::TokenUsage::default(),
            cost: 0.0,
        };

        let result = project_session(Some(session), "project_current", "ses_other");

        assert!(result.is_err());
    }

    #[test]
    fn daemon_task_snapshot_uses_only_the_activated_generation() {
        let definition = neurust_store::scheduled_tasks::Definition {
            id: "approved".to_string(),
            enabled: false,
            config_json: stored_task_config_json(serde_json::json!({
                "id": "approved",
                "enabled": false,
                "workspace": "/tmp/workspace",
                "prompt": "summarize",
                "agent": null,
                "model": null,
                "session": "new_per_run",
                "overlap": "skip",
                "timeout_seconds": 1800,
                "sandbox": "strong",
                "schedule": { "cron": "0 9 * * 1-5", "timezone": "UTC" },
                "policy": { "default": "deny", "network_default": "deny", "tools": [] },
                "misfire": { "policy": "run_once", "grace_seconds": 3600 }
            })),
            next_fire_utc: None,
        };

        let snapshot = task_snapshot_from_generation(7, vec![definition]);

        assert_eq!(snapshot.generation, 7);
        assert_eq!(snapshot.config.tasks.len(), 1);
        assert_eq!(snapshot.config.tasks[0].id, "approved");
        assert!(snapshot.last_error.is_none());
    }

    #[test]
    fn task_configuration_comparison_ignores_the_schedule_cursor() {
        let active = neurust_store::scheduled_tasks::Definition {
            id: "daily".to_string(),
            enabled: true,
            config_json: stored_task_config_json(serde_json::json!({
                "id": "daily",
                "enabled": true,
                "workspace": "/workspace/project",
                "prompt": "Review the project.",
                "session": "new_per_run",
                "overlap": "skip",
                "timeout_seconds": 60,
                "sandbox": "strong",
                "schedule": {"cron": "* * * * *", "timezone": "UTC"},
                "policy": {"default": "deny", "network_default": "deny"},
                "misfire": {"policy": "run_once", "grace_seconds": 3600}
            })),
            next_fire_utc: Some(10),
        };
        let candidate = neurust_store::scheduled_tasks::Definition {
            next_fire_utc: Some(20),
            ..active.clone()
        };

        assert!(same_task_configuration(&[active], &[candidate]));
    }

    #[test]
    fn invalid_stored_task_generation_disables_restored_tasks() {
        let definition = neurust_store::scheduled_tasks::Definition {
            id: "corrupt".to_string(),
            enabled: true,
            config_json: "not json".to_string(),
            next_fire_utc: Some(10),
        };

        let snapshot = task_snapshot_from_generation(3, vec![definition]);

        assert_eq!(snapshot.generation, 3);
        assert!(snapshot.config.tasks.is_empty());
        assert!(snapshot.last_error.as_deref().unwrap().contains("stored task"));
    }

    #[test]
    fn session_mutation_inputs_round_trip_over_the_wire() {
        let create = CreateSessionRequest {
            title: Some("Review".to_string()),
            agent: Some("build".to_string()),
            model: Some("provider/model".to_string()),
            parent_id: None,
            forked_from: None,
            permission_mode: Some("prompt".to_owned()),
        };
        let create =
            serde_json::from_value::<CreateSessionRequest>(serde_json::to_value(create).unwrap())
                .unwrap();
        assert_eq!(create.title.as_deref(), Some("Review"));
        assert_eq!(create.agent.as_deref(), Some("build"));
        assert_eq!(create.permission_mode.as_deref(), Some("prompt"));
        assert_eq!(
            super::policy::session_mode(create.permission_mode.as_deref().unwrap()).unwrap(),
            neurust::permission::Mode::Prompt
        );
        assert!(super::policy::session_mode("unexpected").is_err());

        let prompt = SessionPromptRequest {
            input: serde_json::to_value(neurust::session::PromptInput::new("inspect the changes"))
                .unwrap(),
            queue: true,
        };
        let prompt =
            serde_json::from_value::<SessionPromptRequest>(serde_json::to_value(prompt).unwrap())
                .unwrap();
        let input: neurust::session::PromptInput = serde_json::from_value(prompt.input).unwrap();
        assert_eq!(input.text, "inspect the changes");
        assert!(prompt.queue);

        let bytes = picogent_protocol::encode_request(&Request {
            protocol: PROTOCOL_VERSION,
            operation: "session.mutate".into(),
            workspace: Some("/workspace".into()),
            mode: Some("terminal".into()),
            limit: None,
            session: Some("ses_1".into()),
            after: None,
            data: serde_json::json!({"action": "rename", "value": {"title": "Review"}}),
            client_config: None,
            client_configs: Vec::new(),
        })
        .unwrap();
        let request: Request = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request.operation, "session.mutate");
        assert_eq!(request.session.as_deref(), Some("ses_1"));
        assert_eq!(request.data["action"], "rename");
        assert_eq!(request.data["value"]["title"], "Review");
    }

    #[test]
    fn shell_outcome_protocol_preserves_neurust_wire_values() {
        for (wire, neurust) in [
            (picogent_protocol::ShellOutcome::Running, neurust::shell::Outcome::Running),
            (picogent_protocol::ShellOutcome::Exited(7), neurust::shell::Outcome::Exited(7)),
            (picogent_protocol::ShellOutcome::Killed, neurust::shell::Outcome::Killed),
            (picogent_protocol::ShellOutcome::Interrupted, neurust::shell::Outcome::Interrupted),
        ] {
            assert_eq!(serde_json::to_value(wire).unwrap(), serde_json::to_value(neurust).unwrap());
        }
    }
}
