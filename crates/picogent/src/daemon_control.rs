//! User-facing output for daemon lifecycle commands.

use picogent_client::IpcClient;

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
