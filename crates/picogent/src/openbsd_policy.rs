#![cfg_attr(not(target_os = "openbsd"), allow(dead_code))]

use neurust::tool::worker::WorkspaceAccess;
use std::ffi::CStr;

pub(crate) const WORKSPACE_ACCESS_ENV: &str = "NEURUST_OPENBSD_WORKSPACE_ACCESS";
pub(crate) const READ_ONLY_PROMISES: &CStr = c"stdio rpath";
pub(crate) const READ_WRITE_PROMISES: &CStr = c"stdio rpath wpath cpath";
pub(crate) const READ_ONLY_UNVEIL: &CStr = c"r";
pub(crate) const READ_WRITE_UNVEIL: &CStr = c"rwc";
pub(crate) const SUPPORTED_WORKERS: [&str; 6] = [
    neurust_tools::worker::READ,
    neurust_tools::worker::GLOB,
    neurust_tools::worker::GREP,
    neurust_tools::worker::WRITE,
    neurust_tools::worker::EDIT,
    neurust_tools::worker::PATCH,
];

pub(crate) fn parse_workspace_access(value: Option<&str>) -> Result<WorkspaceAccess, String> {
    match value {
        Some("read-only") => Ok(WorkspaceAccess::ReadOnly),
        Some("read-write") => Ok(WorkspaceAccess::ReadWrite),
        _ => Err("OpenBSD worker workspace access declaration is invalid".into()),
    }
}

pub(crate) fn workspace_access_value(access: WorkspaceAccess) -> Result<&'static str, String> {
    match access {
        WorkspaceAccess::ReadOnly => Ok("read-only"),
        WorkspaceAccess::ReadWrite => Ok("read-write"),
        WorkspaceAccess::None | WorkspaceAccess::TargetWrite => {
            Err("OpenBSD workers require read-only or read-write workspace access".into())
        }
    }
}

pub(crate) fn call_access_matches_launch(
    launch_access: WorkspaceAccess,
    call_access: WorkspaceAccess,
) -> bool {
    launch_access == call_access && workspace_access_value(launch_access).is_ok()
}

pub(crate) fn policy_for(
    access: WorkspaceAccess,
) -> Result<(&'static CStr, &'static CStr), String> {
    match access {
        WorkspaceAccess::ReadOnly => Ok((READ_ONLY_PROMISES, READ_ONLY_UNVEIL)),
        WorkspaceAccess::ReadWrite => Ok((READ_WRITE_PROMISES, READ_WRITE_UNVEIL)),
        WorkspaceAccess::None | WorkspaceAccess::TargetWrite => {
            Err("OpenBSD workers require read-only or read-write workspace access".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        READ_ONLY_PROMISES, READ_WRITE_PROMISES, SUPPORTED_WORKERS, call_access_matches_launch,
        parse_workspace_access, policy_for, workspace_access_value,
    };
    use neurust::tool::worker::WorkspaceAccess;

    #[test]
    fn workspace_access_environment_is_explicit_and_closed() {
        assert_eq!(parse_workspace_access(Some("read-only")), Ok(WorkspaceAccess::ReadOnly));
        assert_eq!(parse_workspace_access(Some("read-write")), Ok(WorkspaceAccess::ReadWrite));
        assert!(parse_workspace_access(None).is_err());
        assert!(parse_workspace_access(Some("")).is_err());
        assert!(parse_workspace_access(Some("write-anywhere")).is_err());
    }

    #[test]
    fn read_write_profile_only_adds_workspace_path_promises() {
        let read_write = READ_WRITE_PROMISES.to_str().expect("UTF-8 pledge promises");
        for required in ["stdio", "rpath", "wpath", "cpath"] {
            assert!(read_write.split_ascii_whitespace().any(|promise| promise == required));
        }
        for forbidden in ["inet", "unix", "proc", "exec"] {
            assert!(!read_write.split_ascii_whitespace().any(|promise| promise == forbidden));
        }
        assert_eq!(READ_ONLY_PROMISES.to_bytes(), b"stdio rpath");
        let (promises, unveil) = policy_for(WorkspaceAccess::ReadWrite).expect("read-write policy");
        assert_eq!(promises, READ_WRITE_PROMISES);
        assert_eq!(unveil.to_bytes(), b"rwc");
        assert_eq!(workspace_access_value(WorkspaceAccess::ReadWrite), Ok("read-write"));
        assert!(policy_for(WorkspaceAccess::None).is_err());
        assert!(policy_for(WorkspaceAccess::TargetWrite).is_err());
        assert!(workspace_access_value(WorkspaceAccess::None).is_err());
        assert!(call_access_matches_launch(WorkspaceAccess::ReadWrite, WorkspaceAccess::ReadWrite));
        assert!(!call_access_matches_launch(WorkspaceAccess::ReadOnly, WorkspaceAccess::ReadWrite));
        assert!(!call_access_matches_launch(WorkspaceAccess::None, WorkspaceAccess::None));
    }

    #[test]
    fn worker_allowlist_contains_only_workspace_file_tools() {
        assert_eq!(
            SUPPORTED_WORKERS,
            [
                neurust_tools::worker::READ,
                neurust_tools::worker::GLOB,
                neurust_tools::worker::GREP,
                neurust_tools::worker::WRITE,
                neurust_tools::worker::EDIT,
                neurust_tools::worker::PATCH,
            ]
        );
    }
}
