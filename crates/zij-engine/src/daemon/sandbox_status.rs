//! Verified worker controls and platform profile notices.

pub(super) async fn verify_worker_backend() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        crate::worker_executor::LinuxSandboxExecutor::new().verify_backend().await
    }
    #[cfg(target_os = "freebsd")]
    {
        crate::freebsd_worker::verify_kernel()
    }
    #[cfg(target_os = "openbsd")]
    {
        crate::openbsd_worker::verify_kernel()
    }
    #[cfg(windows)]
    {
        crate::windows_executor::WindowsSandboxExecutor::new().verify_backend().await
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
    {
        Err("verified worker sandbox is unavailable on this platform".to_owned())
    }
}

pub(super) fn worker_sandbox_warning() -> Option<&'static str> {
    #[cfg(target_os = "freebsd")]
    {
        Some(
            "FreeBSD is using the limited Capsicum-only profile: read, glob, grep, write, edit, and patch workers are confined to one workspace capability; hard-link writes require approval. Scheduled runs are limited to those filesystem tools. Worker-created network sockets are not blocked, brokered egress is unavailable, and per-worker PID ceilings are unavailable.",
        )
    }
    #[cfg(target_os = "openbsd")]
    {
        Some(
            "OpenBSD pledge/unveil supports workspace-only read, glob, grep, write, edit, and patch workers, including scheduled filesystem-only tasks. Hard-linked writes require approval. Network and process creation are blocked; memory is bounded with per-process RLIMIT_DATA and RLIMIT_STACK. Other worker types fail closed.",
        )
    }
    #[cfg(windows)]
    {
        Some(
            "Windows uses brokered WorkspaceFs for built-in file tools. Interactive shell uses a degraded AppContainer profile with pre-granted workspace ACLs: shell can read or change workspace secrets, and workspace path restrictions are not enforced by the broker. This profile can also access other resources whose ACL grants ALL APPLICATION PACKAGES. PowerShell may not honor the workspace as its relative location; use absolute workspace paths. Shell networking and background jobs are unavailable. Register the AppContainer profile and grant its SID only the intended workspace access.",
        )
    }
    #[cfg(not(any(windows, target_os = "freebsd", target_os = "openbsd")))]
    {
        None
    }
}
