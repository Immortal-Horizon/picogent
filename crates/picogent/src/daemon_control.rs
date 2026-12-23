//! User-facing output for daemon lifecycle commands.

use picogent_client::IpcClient;
use picogent_client::{DaemonEndpointPolicy, IpcError};
use std::process::{Command, Stdio};
use std::time::Duration;

pub async fn status(ipc: IpcClient) -> Result<(), String> {
    let response = ipc.health().await?;
    print_capability_notice(&response);
    println!("picogent daemon {} is running (pid {})", response.version, response.pid);
    Ok(())
}

pub async fn stop(ipc: IpcClient) -> Result<(), String> {
    let response = ipc.shutdown().await?;
    println!("picogent daemon is stopping (pid {})", response.pid);
    Ok(())
}

pub async fn start() -> Result<(), String> {
    let policy = ensure_running_endpoint_policy().await?;
    status(super::daemon_ipc(policy)).await
}

/// Connects to the selected daemon, starting the per-user service when the
/// configured policy permits it and no daemon is available.
pub async fn ensure_running_endpoint_policy() -> Result<DaemonEndpointPolicy, String> {
    let configured = super::daemon_endpoint_policy_from_env()?;
    let ipc = super::daemon_ipc(configured);
    match ipc.request(&health_request()).await {
        Ok(response) => return selected_policy(configured, &response),
        Err(error) if should_start_per_user(configured, &error) => {}
        Err(error) => return Err(error.to_string()),
    }

    start_per_user_daemon()?;
    let per_user = super::daemon_ipc(DaemonEndpointPolicy::PerUser);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match per_user.request(&health_request()).await {
            Ok(response) => return selected_policy(DaemonEndpointPolicy::PerUser, &response),
            Err(IpcError::Unavailable(_)) if tokio::time::Instant::now() >= deadline => {
                return Err(
                    "picogent per-user daemon did not become ready within 10 seconds".into()
                );
            }
            Err(IpcError::Unavailable(_)) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn should_start_per_user(policy: DaemonEndpointPolicy, error: &IpcError) -> bool {
    policy != DaemonEndpointPolicy::System && matches!(error, IpcError::Unavailable(_))
}

fn health_request() -> picogent_client::protocol::Request {
    picogent_client::protocol::Request {
        protocol: picogent_client::protocol::PROTOCOL_VERSION,
        operation: "health".to_owned(),
        workspace: None,
        mode: None,
        limit: None,
        session: None,
        after: None,
        data: serde_json::Value::Null,
        client_config: None,
        client_configs: Vec::new(),
    }
}

fn selected_policy(
    requested: DaemonEndpointPolicy,
    response: &picogent_client::protocol::Response,
) -> Result<DaemonEndpointPolicy, String> {
    if response.status != "ok" {
        return Err(format!("Picogent daemon health check failed: {}", response.status));
    }
    let system_service =
        response
            .data
            .get("system_service")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| "daemon health response omitted system_service".to_owned())?;
    let selected =
        if system_service { DaemonEndpointPolicy::System } else { DaemonEndpointPolicy::PerUser };
    if requested != DaemonEndpointPolicy::Automatic && requested != selected {
        return Err(format!(
            "daemon endpoint policy selected {requested:?}, but the connected daemon reported {selected:?}"
        ));
    }
    print_capability_notice(response);
    Ok(selected)
}

fn start_per_user_daemon() -> Result<(), String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("cannot find the picogent executable: {error}"))?;
    let mut command = Command::new(executable);
    command.arg("__daemon").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());

    #[cfg(windows)]
    let inherited_handles = prevent_inheriting_standard_handles()?;

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `pre_exec` runs in the child immediately before exec. `setsid`
        // has no pointer arguments and reports failure through errno.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(
            windows_sys::Win32::System::Threading::CREATE_NO_WINDOW
                | windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
        );
    }

    let child = command.spawn().map_err(|error| format!("cannot start picogent daemon: {error}"));
    #[cfg(windows)]
    drop(inherited_handles);
    child.map(|_child| ())
}

#[cfg(windows)]
struct StandardHandleInheritance(Vec<(windows_sys::Win32::Foundation::HANDLE, u32)>);

#[cfg(windows)]
#[allow(unsafe_code)]
impl Drop for StandardHandleInheritance {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

        for &(handle, flags) in &self.0 {
            // SAFETY: each handle was returned by GetStdHandle and its original
            // inheritance flags were recorded before the guard was created.
            unsafe {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags & HANDLE_FLAG_INHERIT);
            }
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn prevent_inheriting_standard_handles() -> Result<StandardHandleInheritance, String> {
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    let mut changed = StandardHandleInheritance(Vec::new());
    for standard in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle accepts these documented standard-handle IDs.
        let handle = unsafe { GetStdHandle(standard) };
        if handle.is_null() || handle as isize == -1 {
            continue;
        }

        let mut flags = 0;
        // SAFETY: `handle` is a non-null standard handle and `flags` is writable.
        if unsafe { GetHandleInformation(handle, &mut flags) } == 0 {
            return Err(format!(
                "cannot inspect a standard handle before daemon startup: {}",
                std::io::Error::last_os_error()
            ));
        }
        if flags & HANDLE_FLAG_INHERIT == 0 {
            continue;
        }

        // SAFETY: this only changes the inheritance bit on the current process's
        // standard handle. The guard restores its original bit after spawn.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(format!(
                "cannot prevent a standard handle from reaching the daemon: {}",
                std::io::Error::last_os_error()
            ));
        }
        changed.0.push((handle, flags));
    }
    Ok(changed)
}

fn print_capability_notice(response: &picogent_client::protocol::Response) {
    #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
    if response.data.get("worker_sandbox_available").and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        let system_service = response
            .data
            .get("system_service")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        #[cfg(target_os = "freebsd")]
        let platform_profile = "FreeBSD Capsicum";
        #[cfg(target_os = "openbsd")]
        let platform_profile = "OpenBSD pledge/unveil";
        if system_service {
            eprintln!(
                "warning: the system daemon is active, but this Picogent build has no verified {platform_profile} worker backend; tools and scheduled tasks requiring OS sandboxing are unavailable"
            );
        } else {
            eprintln!(
                "warning: using the per-user daemon; this Picogent build has no verified {platform_profile} worker backend, so tools and scheduled tasks requiring OS sandboxing are unavailable"
            );
        }
    }

    #[cfg(any(target_os = "freebsd", target_os = "openbsd", windows))]
    if let Some(warning) =
        response.data.get("worker_sandbox_warning").and_then(serde_json::Value::as_str)
    {
        eprintln!("warning: {warning}");
    }

    #[cfg(not(any(target_os = "freebsd", target_os = "openbsd", windows)))]
    let _ = response;
}

#[cfg(test)]
mod tests {
    use super::*;
    use picogent_client::protocol::PROTOCOL_VERSION;

    fn health(
        system_service: serde_json::Value,
        status: &str,
    ) -> picogent_client::protocol::Response {
        picogent_client::protocol::Response {
            protocol: PROTOCOL_VERSION,
            status: status.to_owned(),
            version: "test".to_owned(),
            pid: 1,
            data: serde_json::json!({"system_service": system_service}),
        }
    }

    #[test]
    fn automatic_selection_returns_the_connected_daemon_kind() {
        assert_eq!(
            selected_policy(
                DaemonEndpointPolicy::Automatic,
                &health(serde_json::json!(true), "ok")
            )
            .unwrap(),
            DaemonEndpointPolicy::System
        );
        assert_eq!(
            selected_policy(
                DaemonEndpointPolicy::Automatic,
                &health(serde_json::json!(false), "ok")
            )
            .unwrap(),
            DaemonEndpointPolicy::PerUser
        );
    }

    #[test]
    fn explicit_selection_rejects_a_different_daemon_kind() {
        assert!(
            selected_policy(DaemonEndpointPolicy::PerUser, &health(serde_json::json!(true), "ok"))
                .is_err()
        );
    }

    #[test]
    fn unhealthy_or_unclassified_daemons_are_not_accepted() {
        assert!(
            selected_policy(
                DaemonEndpointPolicy::Automatic,
                &health(serde_json::json!(false), "error")
            )
            .is_err()
        );
        assert!(
            selected_policy(
                DaemonEndpointPolicy::Automatic,
                &health(serde_json::Value::Null, "ok")
            )
            .is_err()
        );
    }

    #[test]
    fn only_missing_allowed_endpoints_start_a_private_daemon() {
        assert!(should_start_per_user(
            DaemonEndpointPolicy::Automatic,
            &IpcError::Unavailable("missing".to_owned())
        ));
        assert!(should_start_per_user(
            DaemonEndpointPolicy::PerUser,
            &IpcError::Unavailable("missing".to_owned())
        ));
        assert!(!should_start_per_user(
            DaemonEndpointPolicy::System,
            &IpcError::Unavailable("missing".to_owned())
        ));
        assert!(!should_start_per_user(
            DaemonEndpointPolicy::Automatic,
            &IpcError::Authorization("denied".to_owned())
        ));
        assert!(!should_start_per_user(
            DaemonEndpointPolicy::Automatic,
            &IpcError::IncompatibleProtocol { server: 99, client: 1 }
        ));
    }
}
