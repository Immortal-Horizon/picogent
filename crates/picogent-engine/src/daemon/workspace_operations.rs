//! Workspace-scoped model, agent, MCP, LSP, and prompt-layer RPC operations.

use super::user_host::UserHost;
use picogent_protocol::AgentSummary;
pub(super) async fn workspace_catalog_refresh_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let catalog = neurust::catalog::Catalog::fetch(neurust::catalog::DEFAULT_SOURCE)
        .await
        .map_err(|error| error.to_string())?;
    let providers = catalog.providers.len();
    let models = catalog.all_models().len();
    let generated = catalog.generated.clone();
    let catalog_bytes = serde_json::to_vec(&catalog).map_err(|error| error.to_string())?;
    const MAX_CATALOG_RPC_BYTES: usize = 2 * 1024 * 1024;
    if catalog_bytes.len() > MAX_CATALOG_RPC_BYTES {
        return Err(format!(
            "refreshed model catalog exceeds the {}-byte IPC limit",
            MAX_CATALOG_RPC_BYTES
        ));
    }
    let cache_dir = runtime.identity.paths().cache_dir.join("models");
    catalog.write_cache(&cache_dir).map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "generated": generated,
        "providers": providers,
        "models": models,
        "catalog": catalog,
    }))
}

pub(super) async fn workspace_local_models_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    provider: Option<&str>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let config = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .structured
        .clone();
    crate::local_models::discover(&config, provider).await
}

pub(super) async fn workspace_provider_health_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let config = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .structured
        .clone();
    Ok(crate::provider_health::report(&config).await)
}

pub(super) async fn workspace_chatgpt_models_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
) -> Result<serde_json::Value, String> {
    require_per_user_chatgpt_model_service(state.owner_uid)?;
    let runtime = state.runtime(workspace, mode).await?;
    let config_walk = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .clone();
    if !config_walk.uses_chatgpt_plan_auth("openai") {
        return Err("ChatGPT Plan authentication is not enabled for this workspace".into());
    }
    let config_dir = runtime.identity.paths().config_dir.clone();
    let backend = picogent_config::credential_store::backend(&config_dir)?;
    let models = crate::chatgpt_oauth::list_models(&config_dir, backend).await?;
    serde_json::to_value(models).map_err(|error| error.to_string())
}

fn require_per_user_chatgpt_model_service(owner_uid: Option<u32>) -> Result<(), String> {
    if owner_uid.is_some() {
        Err("ChatGPT Plan model discovery is unavailable in shared system-daemon mode".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod chatgpt_model_service_tests {
    use super::require_per_user_chatgpt_model_service;

    #[test]
    fn only_per_user_daemons_may_access_account_model_listing() {
        assert!(require_per_user_chatgpt_model_service(None).is_ok());
        assert!(
            require_per_user_chatgpt_model_service(Some(1000))
                .unwrap_err()
                .contains("shared system-daemon")
        );
    }
}

pub(super) async fn workspace_mcp_reconnect_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    server: &str,
) -> Result<serde_json::Value, String> {
    state.runtime(workspace, mode).await?.reconnect_mcp_server(server).await
}

pub(super) async fn workspace_mcp_permission_revoke_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    action: &str,
    resource: &str,
) -> Result<serde_json::Value, String> {
    if !is_exact_mcp_permission_action(action) {
        return Err("MCP grant revocation requires one exact MCP tool action".into());
    }
    if !is_exact_mcp_permission_resource(resource) {
        return Err("MCP grant revocation requires one exact, bounded resource".into());
    }
    let runtime = state.runtime(workspace, mode).await?;
    let revoked = runtime
        .permissions
        .revoke_saved_permission(action, resource)
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"revoked": revoked, "action": action, "resource": resource}))
}

pub(super) async fn workspace_command_tool_permission_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    tool_name: &str,
    grant: bool,
) -> Result<serde_json::Value, String> {
    if !tool_name.starts_with("command_")
        || tool_name.len() > 128
        || !tool_name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
    {
        return Err("command-tool permissions require one exact registered tool name".into());
    }
    let runtime = state.runtime(workspace, mode).await?;
    let (action, resource) = runtime.command_tool_permission_target(tool_name)?;
    let changed = if grant {
        runtime
            .permissions
            .grant_saved_permission(&action, &resource)
            .map_err(|error| error.to_string())?
    } else {
        runtime
            .permissions
            .revoke_saved_permission(&action, &resource)
            .map_err(|error| error.to_string())?
    };
    Ok(serde_json::json!({
        "tool": tool_name,
        "action": action,
        "resource": resource,
        "grant": grant,
        "changed": changed,
    }))
}

pub(super) fn is_exact_mcp_permission_action(action: &str) -> bool {
    action.starts_with("mcp__")
        && action.len() > "mcp__".len()
        && action.len() <= 512
        && !action.chars().any(|character| character.is_control() || matches!(character, '*' | '?'))
}

pub(super) fn is_exact_mcp_permission_resource(resource: &str) -> bool {
    !resource.is_empty() && resource.len() <= 2048 && !resource.chars().any(char::is_control)
}

pub(super) async fn workspace_mcp_status_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: Option<&str>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let config = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .structured
        .clone();
    let session = session_id
        .map(|id| {
            runtime
                .store
                .session(id)
                .map_err(|error| error.to_string())?
                .filter(|session| session.project_id == runtime.project)
                .ok_or_else(|| "MCP status session is not in this workspace".to_owned())
        })
        .transpose()?;
    let registry = runtime.mcp.lock().await.clone();
    let server_names = registry.server_names();
    let connected = server_names.iter().cloned().collect::<std::collections::HashSet<_>>();
    let failures = registry
        .failures()
        .iter()
        .map(|failure| (failure.server.clone(), failure.reason.clone()))
        .collect::<std::collections::HashMap<_, _>>();
    let configured_servers = configured_mcp_server_status(&config.mcp, &connected, &failures);
    let exposed_tool_names = registry.tools().iter().map(|tool| tool.name()).collect::<Vec<_>>();
    let server_tools = mcp_server_tool_status(&server_names, &exposed_tool_names);
    let server_egress = mcp_server_egress_status(&config.mcp);
    let saved_rules = runtime
        .store
        .saved_permissions(&runtime.project)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|rule| (rule.action, rule.resource, "allow".to_owned(), "saved"))
        .collect::<Vec<_>>();
    let mut permission_rules = saved_rules;
    permission_rules.extend(config.permissions.rules().iter().map(|rule| {
        (
            rule.action.clone(),
            rule.resource.clone(),
            rule.effect.as_str().to_owned(),
            "active config",
        )
    }));
    if let Some(agent_id) = session
        .as_ref()
        .and_then(|session| session.agent_id.as_deref())
        .or(config.default_agent.as_deref())
        && let Some(agent) = config.agent.get(agent_id)
        && let Some(rules) = &agent.permissions
    {
        permission_rules.extend(rules.rules().iter().map(|rule| {
            (
                rule.action.clone(),
                rule.resource.clone(),
                rule.effect.as_str().to_owned(),
                "agent config",
            )
        }));
    }
    let tool_actions = registry
        .tools()
        .iter()
        .map(|tool| (tool.name(), tool.permission_action()))
        .collect::<Vec<_>>();
    let server_tool_policies =
        mcp_server_tool_policy_status(&server_names, &tool_actions, &permission_rules);
    #[cfg(target_os = "linux")]
    let resource_limits = server_names
        .iter()
        .filter_map(|name| {
            let config = config.mcp.get(name)?;
            config.command.as_ref()?;
            Some(serde_json::json!({
                "server": name,
                "memory_bytes": config
                    .memory_bytes
                    .unwrap_or(neurust::config::DEFAULT_MCP_MEMORY_BYTES),
                "process_count": config
                    .process_count
                    .unwrap_or(neurust::config::DEFAULT_MCP_PROCESS_COUNT),
            }))
        })
        .collect::<Vec<_>>();
    #[cfg(not(target_os = "linux"))]
    let resource_limits: Vec<serde_json::Value> = Vec::new();
    #[cfg(target_os = "linux")]
    let hardlink_status = crate::worker_sandbox::first_workspace_hardlink(&runtime.cwd);
    #[cfg(target_os = "linux")]
    let warnings = config
        .mcp
        .iter()
        .filter(|(_, server)| server.is_enabled() && server.allow_hardlink_writes)
        .filter_map(|(name, _)| {
            match &hardlink_status {
                Ok(Some(path)) => Some(serde_json::json!({
                    "server": name,
                    "reason": format!(
                        "writes can follow workspace hard links and may change data outside this workspace ({})",
                        path.display()
                    ),
                })),
                Ok(None) => None,
                Err(error) => Some(serde_json::json!({
                    "server": name,
                    "reason": format!("workspace hard-link status could not be verified: {error}"),
                })),
            }
        })
        .collect::<Vec<_>>();
    #[cfg(not(target_os = "linux"))]
    let warnings: Vec<serde_json::Value> = Vec::new();
    Ok(serde_json::json!({
        "servers": server_names,
        "configured_servers": configured_servers,
        "server_tools": server_tools,
        "server_egress": server_egress,
        "server_tool_policies": server_tool_policies,
        "permission_mode": session.as_ref().map(|session| session.permission_mode.as_str()),
        "resource_limits": resource_limits,
        "failures": registry.failures().iter().map(|failure| {
            serde_json::json!({ "server": failure.server, "reason": failure.reason })
        }).collect::<Vec<_>>(),
        "warnings": warnings,
        "tool_count": registry.tools().len(),
    }))
}

pub(super) async fn workspace_lsp_status_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
    session_id: Option<&str>,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    Ok(serde_json::json!({"servers": runtime.lsp_health(session_id).await}))
}

pub(super) async fn workspace_prompt_layers_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
) -> Result<serde_json::Value, String> {
    let runtime = state.runtime(workspace, mode).await?;
    let config = runtime
        .config_walk
        .lock()
        .map_err(|_| "workspace config is unavailable".to_string())?
        .clone();
    let effective = picogent_config::prompt_layers::from_config(&config.structured)?;
    Ok(picogent_config::prompt_layers::layered_view(&config, &effective))
}

pub(super) fn mcp_server_tool_status(
    server_names: &[String],
    tool_names: &[&str],
) -> Vec<serde_json::Value> {
    server_names
        .iter()
        .map(|server| {
            let prefix = format!("mcp__{server}__");
            let mut tools = tool_names
                .iter()
                .filter_map(|name| name.strip_prefix(&prefix))
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            tools.sort();
            serde_json::json!({ "server": server, "tools": tools })
        })
        .collect()
}

pub(super) fn mcp_server_tool_policy_status(
    server_names: &[String],
    tools: &[(&str, &str)],
    rules: &[(String, String, String, &'static str)],
) -> Vec<serde_json::Value> {
    server_names
        .iter()
        .map(|server| {
            let prefix = format!("mcp__{server}__");
            let mut tools = tools
                .iter()
                .filter_map(|(name, action)| {
                    let short_name = name.strip_prefix(&prefix)?;
                    if short_name.is_empty() {
                        return None;
                    }
                    let mut matching = rules
                        .iter()
                        .filter(|(pattern, _, _, _)| neurust::util::wildcard_match(action, pattern))
                        .map(|(_, resource, effect, source)| {
                            serde_json::json!({
                                "resource": resource,
                                "effect": effect,
                                "source": source,
                            })
                        })
                        .collect::<Vec<_>>();
                    let total = matching.len();
                    matching.truncate(16);
                    Some(serde_json::json!({
                        "name": short_name,
                        "action": action,
                        "default": "ask",
                        "rules": matching,
                        "omitted_rules": total.saturating_sub(16),
                    }))
                })
                .collect::<Vec<_>>();
            tools.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
            let total = tools.len();
            tools.truncate(12);
            serde_json::json!({
                "server": server,
                "tools": tools,
                "omitted_tools": total.saturating_sub(12),
            })
        })
        .collect()
}

fn mcp_server_egress_status(
    config: &std::collections::HashMap<String, neurust::config::McpServerConfig>,
) -> Vec<serde_json::Value> {
    let mut servers = config.keys().collect::<Vec<_>>();
    servers.sort();
    servers
        .into_iter()
        .map(|server| {
            let mut tools = config[server].tool_egress.iter().collect::<Vec<_>>();
            tools.sort_by(|left, right| left.0.cmp(right.0));
            serde_json::json!({
                "server": server,
                "tools": tools.into_iter().map(|(tool, destinations)| serde_json::json!({
                    "name": tool,
                    "destinations": destinations,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

pub(super) fn configured_mcp_server_status(
    config: &std::collections::HashMap<String, neurust::config::McpServerConfig>,
    connected: &std::collections::HashSet<String>,
    failures: &std::collections::HashMap<String, String>,
) -> Vec<serde_json::Value> {
    let mut names = config.keys().collect::<Vec<_>>();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let enabled = config[name].is_enabled();
            let status = if !enabled {
                "disabled"
            } else if connected.contains(name) {
                "connected"
            } else if failures.contains_key(name) {
                "failed"
            } else {
                "unavailable"
            };
            serde_json::json!({
                "name": name,
                "enabled": enabled,
                "status": status,
                "failure": failures.get(name),
            })
        })
        .collect()
}

pub(super) async fn workspace_agents_in_daemon(
    state: &UserHost,
    workspace: &str,
    mode: &str,
) -> Result<Vec<AgentSummary>, String> {
    let runtime = state.runtime(workspace, mode).await?;
    Ok(runtime
        .manager
        .agents()
        .into_iter()
        .map(|agent| {
            let selectable = agent.is_selectable();
            AgentSummary { id: agent.id, name: agent.name, selectable, tools: agent.tools }
        })
        .collect())
}
