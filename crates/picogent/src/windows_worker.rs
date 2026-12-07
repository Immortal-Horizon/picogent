use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use windows_sys::Win32::System::JobObjects::*;

fn profile_name(workspace: &std::path::Path) -> io::Result<Vec<u16>> {
    use sha2::{Digest, Sha256};
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::{
        GetLengthSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let workspace = workspace.canonicalize()?;
    if !workspace.is_dir() {
        return Err(io::Error::other("worker workspace must be a directory"));
    }
    let mut token = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut storage = [0usize; 128];
    let mut length = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            size_of_val(&storage) as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut digest = Sha256::new();
    digest.update(unsafe {
        std::slice::from_raw_parts(user.cast::<u8>(), GetLengthSid(user) as usize)
    });
    for unit in workspace.as_os_str().encode_wide() {
        digest.update(unit.to_le_bytes());
    }
    let digest = format!("{:x}", digest.finalize());
    Ok(format!("picogent.v1.{}", &digest[..40]).encode_utf16().chain(Some(0)).collect())
}

pub(crate) fn workspace_sid(workspace: &std::path::Path) -> io::Result<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::{
        Authorization::ConvertSidToStringSidW, FreeSid,
        Isolation::DeriveAppContainerSidFromAppContainerName,
    };
    let name = profile_name(workspace)?;
    let mut sid = ptr::null_mut();
    let result = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
    if result < 0 {
        return Err(io::Error::other(format!("cannot derive worker SID: HRESULT {result:#x}")));
    }
    let mut string = ptr::null_mut();
    let converted = unsafe { ConvertSidToStringSidW(sid, &mut string) };
    let error = (converted == 0).then(io::Error::last_os_error);
    unsafe { FreeSid(sid) };
    if let Some(error) = error {
        return Err(error);
    }
    let mut end = 0;
    while unsafe { *string.add(end) } != 0 {
        end += 1;
    }
    let value = String::from_utf16(unsafe { std::slice::from_raw_parts(string, end) });
    unsafe { LocalFree(string.cast()) };
    value.map_err(io::Error::other)
}

pub(crate) fn register_profile(workspace: &std::path::Path) -> io::Result<String> {
    use windows_sys::Win32::Security::{FreeSid, Isolation::CreateAppContainerProfile};
    let name = profile_name(workspace)?;
    let mut profile_sid = ptr::null_mut();
    let result = unsafe {
        CreateAppContainerProfile(
            name.as_ptr(),
            name.as_ptr(),
            name.as_ptr(),
            ptr::null(),
            0,
            &mut profile_sid,
        )
    };
    if !profile_sid.is_null() {
        unsafe { FreeSid(profile_sid) };
    }
    // HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS): this profile was registered
    // earlier. Registration is per-user and does not alter workspace ACLs.
    if result < 0 && result as u32 != 0x8007_00b7 {
        return Err(io::Error::other(format!(
            "cannot register AppContainer profile: HRESULT {result:#x}"
        )));
    }
    workspace_sid(workspace)
}

pub(crate) fn create_worker_job(memory_bytes: u64, process_count: u32) -> io::Result<OwnedHandle> {
    let memory = usize::try_from(memory_bytes)
        .map_err(|_| io::Error::other("worker memory limit exceeds addressable memory"))?;
    if memory == 0 || process_count == 0 {
        return Err(io::Error::other("worker resource limits must be nonzero"));
    }
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_JOB_MEMORY;
    let limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: flags,
            ActiveProcessLimit: process_count,
            ..Default::default()
        },
        JobMemoryLimit: memory,
        ..Default::default()
    };
    let size = size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut actual = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let mut returned = 0;
    if unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw mut actual).cast(),
            size,
            &mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if returned != size
        || actual.BasicLimitInformation.LimitFlags != flags
        || actual.BasicLimitInformation.ActiveProcessLimit != process_count
        || actual.JobMemoryLimit != memory
    {
        return Err(io::Error::other("Windows did not install the requested worker job limits"));
    }
    Ok(job)
}

pub(crate) fn verify_launch(sid: &str, workspace: &std::path::Path) -> io::Result<()> {
    probe_suspended_image(sid, &std::env::current_exe()?, workspace)
}

fn probe_suspended_image(
    sid: &str,
    image: &std::path::Path,
    workspace: &std::path::Path,
) -> io::Result<()> {
    with_verified_image(sid, image, workspace, None, |_, _| Ok(()))
}

fn with_verified_image(
    sid: &str,
    image: &std::path::Path,
    workspace: &std::path::Path,
    mut command_line: Option<&mut [u16]>,
    verified: impl FnOnce(&OwnedHandle, &OwnedHandle) -> io::Result<()>,
) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{LocalFree, WAIT_OBJECT_0};
    use windows_sys::Win32::Security::{
        Authorization::ConvertStringSidToSidW, SECURITY_CAPABILITIES,
    };
    use windows_sys::Win32::System::Threading::*;

    let job = create_worker_job(256 * 1024 * 1024, 1)?;
    let job_handle = job.as_raw_handle();
    let wide_sid: Vec<_> = sid.encode_utf16().chain(Some(0)).collect();
    let mut container = ptr::null_mut();
    if unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut container) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let capabilities = SECURITY_CAPABILITIES { AppContainerSid: container, ..Default::default() };
    let package_policy = windows_sys::Win32::System::WindowsProgramming::PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
    let result = (|| {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 3, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        if unsafe { InitializeProcThreadAttributeList(list, 3, 0, &mut bytes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let launched = (|| {
            for (attribute, value, len) in [
                (
                    PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
                    (&raw const package_policy).cast(),
                    size_of_val(&package_policy),
                ),
                (
                    PROC_THREAD_ATTRIBUTE_JOB_LIST,
                    (&raw const job_handle).cast(),
                    size_of_val(&job_handle),
                ),
                (
                    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                    (&raw const capabilities).cast(),
                    size_of_val(&capabilities),
                ),
            ] {
                if unsafe {
                    UpdateProcThreadAttribute(
                        list,
                        0,
                        attribute as usize,
                        value,
                        len,
                        ptr::null_mut(),
                        ptr::null(),
                    )
                } == 0
                {
                    return Err(io::Error::other(format!(
                        "cannot set Windows worker attribute {attribute:#x}: {}",
                        io::Error::last_os_error()
                    )));
                }
            }
            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.lpAttributeList = list;
            let mut process = PROCESS_INFORMATION::default();
            let executable: Vec<_> = image.as_os_str().encode_wide().chain(Some(0)).collect();
            let mut environment = Vec::new();
            for key in ["LOCALAPPDATA", "SystemRoot"] {
                let value = std::env::var_os(key)
                    .ok_or_else(|| io::Error::other(format!("Windows {key} is unavailable")))?;
                environment
                    .extend(key.encode_utf16().chain([61]).chain(value.encode_wide()).chain([0]));
            }
            environment.push(0);
            if unsafe {
                CreateProcessW(
                    executable.as_ptr(),
                    command_line.as_mut().map_or(ptr::null_mut(), |line| line.as_mut_ptr()),
                    ptr::null(),
                    ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT
                        | CREATE_NO_WINDOW
                        | CREATE_SUSPENDED
                        | CREATE_UNICODE_ENVIRONMENT,
                    environment.as_ptr().cast(),
                    ptr::null(),
                    &startup.StartupInfo,
                    &mut process,
                )
            } == 0
            {
                return Err(io::Error::other(format!(
                    "cannot create suspended AppContainer process: {}",
                    io::Error::last_os_error()
                )));
            }
            let child = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
            let thread = unsafe { OwnedHandle::from_raw_handle(process.hThread) };
            let mut assigned = 0;
            let verification =
                if unsafe { IsProcessInJob(child.as_raw_handle(), job_handle, &mut assigned) } == 0
                {
                    Err(io::Error::last_os_error())
                } else if assigned == 0 {
                    Err(io::Error::other("worker created outside its job"))
                } else {
                    verify_container_token(&child, container, sid, workspace)
                };
            let outcome = verification.and_then(|()| verified(&child, &thread));
            if unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } != WAIT_OBJECT_0
                && unsafe { TerminateProcess(child.as_raw_handle(), 0) } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if unsafe { WaitForSingleObject(child.as_raw_handle(), 5000) } != WAIT_OBJECT_0 {
                return Err(io::Error::other("worker probe did not terminate"));
            }
            outcome
        })();
        unsafe { DeleteProcThreadAttributeList(list) };
        launched
    })();
    unsafe { LocalFree(container) };
    result
}

fn verify_container_token(
    process: &OwnedHandle,
    expected: windows_sys::Win32::Security::PSID,
    sid: &str,
    workspace: &std::path::Path,
) -> io::Result<()> {
    use windows_sys::Win32::Security::*;
    use windows_sys::Win32::System::Threading::OpenProcessToken;
    let mut token = ptr::null_mut();
    if unsafe {
        OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut token)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut storage = [0usize; 128];
    for class in [TokenIsAppContainer, TokenAppContainerSid, TokenCapabilities] {
        let mut length = 0;
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                class,
                storage.as_mut_ptr().cast(),
                size_of_val(&storage) as u32,
                &mut length,
            )
        } == 0
        {
            return Err(io::Error::other(format!(
                "cannot query worker token class {class}: {}",
                io::Error::last_os_error()
            )));
        }
        let valid = unsafe {
            if class == TokenAppContainerSid {
                let actual =
                    (*storage.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer;
                !actual.is_null() && EqualSid(actual, expected) != 0
            } else if class == TokenCapabilities {
                (*storage.as_ptr().cast::<TOKEN_GROUPS>()).GroupCount == 0
            } else {
                *storage.as_ptr().cast::<u32>() == 1
            }
        };
        if !valid {
            return Err(io::Error::other(
                "worker AppContainer token differs from the requested profile",
            ));
        }
    }
    let mut duplicate = ptr::null_mut();
    if unsafe { DuplicateToken(token.as_raw_handle(), SecurityIdentification, &mut duplicate) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let duplicate = unsafe { OwnedHandle::from_raw_handle(duplicate) };
    if !package_read_allowed(&duplicate, sid)? || package_read_allowed(&duplicate, "AC")? {
        return Err(io::Error::other("worker token does not isolate package-specific ACL grants"));
    }
    verify_directory_read(&duplicate, workspace)?;
    verify_no_loopback_exemption(expected)
}

fn verify_no_loopback_exemption(expected: windows_sys::Win32::Security::PSID) -> io::Result<()> {
    use windows_sys::Win32::NetworkManagement::WindowsFirewall::NetworkIsolationGetAppContainerConfig;
    use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapFree};

    let heap = unsafe { GetProcessHeap() };
    if heap.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut count = 0;
    let mut entries = ptr::null_mut();
    let status = unsafe { NetworkIsolationGetAppContainerConfig(&mut count, &mut entries) };
    if status != 0 {
        return Err(io::Error::other(format!(
            "cannot verify Windows loopback exemptions: {}",
            io::Error::from_raw_os_error(status as i32)
        )));
    }
    if entries.is_null() && count != 0 {
        return Err(io::Error::other("missing Windows loopback exemption list"));
    }
    let mut result = Ok(());
    for index in 0..count as usize {
        let sid = unsafe { (*entries.add(index)).Sid };
        if result.is_ok() {
            result = check_exempt_sid(expected, sid);
        }
        if !sid.is_null() {
            unsafe { HeapFree(heap, 0, sid) };
        }
    }
    if !entries.is_null() {
        unsafe { HeapFree(heap, 0, entries.cast()) };
    }
    result
}

fn check_exempt_sid(
    expected: windows_sys::Win32::Security::PSID,
    exempt: windows_sys::Win32::Security::PSID,
) -> io::Result<()> {
    use windows_sys::Win32::Security::{EqualSid, IsValidSid};
    if exempt.is_null() || unsafe { IsValidSid(exempt) } == 0 {
        return Err(io::Error::other("invalid SID in Windows loopback exemption list"));
    }
    if unsafe { EqualSid(exempt, expected) } != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "worker AppContainer has a Windows loopback exemption",
        ));
    }
    Ok(())
}

fn verify_directory_read(token: &OwnedHandle, workspace: &std::path::Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::{
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ, READ_CONTROL,
    };
    let directory = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(workspace)?;
    let mut descriptor = ptr::null_mut();
    let status = unsafe {
        GetSecurityInfo(
            directory.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let allowed = descriptor_allows(token, descriptor, FILE_GENERIC_READ);
    unsafe { LocalFree(descriptor) };
    if !allowed? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "workspace directory ACL does not grant read access to the worker",
        ));
    }
    Ok(())
}

fn package_read_allowed(token: &OwnedHandle, trustee: &str) -> io::Result<bool> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    let sddl: Vec<_> = format!("O:SYG:SYD:(A;;0x1;;;WD)(A;;0x1;;;{trustee})")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut descriptor = ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let allowed = descriptor_allows(token, descriptor, 1);
    unsafe { LocalFree(descriptor) };
    allowed
}

fn descriptor_allows(
    token: &OwnedHandle,
    descriptor: windows_sys::Win32::Security::PSECURITY_DESCRIPTOR,
    desired: u32,
) -> io::Result<bool> {
    use windows_sys::Win32::Security::{AccessCheck, GENERIC_MAPPING, PRIVILEGE_SET};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ALL_ACCESS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    };
    let mut granted = 0;
    let mut allowed = 0;
    let mut privileges = PRIVILEGE_SET::default();
    let mut length = size_of_val(&privileges) as u32;
    let mapping = GENERIC_MAPPING {
        GenericRead: FILE_GENERIC_READ,
        GenericWrite: FILE_GENERIC_WRITE,
        GenericExecute: FILE_GENERIC_EXECUTE,
        GenericAll: FILE_ALL_ACCESS,
    };
    let ok = unsafe {
        AccessCheck(
            descriptor,
            token.as_raw_handle(),
            desired,
            &mapping,
            &mut privileges,
            &mut length,
            &mut granted,
            &mut allowed,
        )
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(allowed != 0 && granted == desired) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    #[test]
    #[ignore = "invoked inside the verified AppContainer with a live listener"]
    fn loopback_probe_child() {
        let port: u16 =
            std::env::args().find_map(|arg| arg.strip_prefix("probe_port_")?.parse().ok()).unwrap();
        let endpoint = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        match std::net::TcpStream::connect_timeout(&endpoint, std::time::Duration::from_secs(2)) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => std::process::exit(91),
            Ok(_) => std::process::exit(92),
            Err(_) => std::process::exit(93),
        }
    }

    fn verify_loopback_probe(sid: &str, workspace: &std::path::Path) -> io::Result<()> {
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, ResumeThread};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let image = workspace.join("worker-probe.exe");
        std::fs::copy(std::env::current_exe()?, &image)?;
        let mut command: Vec<_> = format!("worker-probe --ignored --exact windows_worker::tests::loopback_probe_child -- probe_port_{port}")
            .encode_utf16().chain(Some(0)).collect();
        with_verified_image(sid, &image, workspace, Some(&mut command), |child, thread| {
            if unsafe { ResumeThread(thread.as_raw_handle()) } != 1 {
                return Err(io::Error::other("could not resume loopback probe"));
            }
            if unsafe { WaitForSingleObject(child.as_raw_handle(), 8000) } != WAIT_OBJECT_0 {
                return Err(io::Error::other("loopback probe did not exit"));
            }
            let mut code = 0;
            if unsafe { GetExitCodeProcess(child.as_raw_handle(), &mut code) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if code != 91 {
                return Err(io::Error::other(format!(
                    "expected loopback permission denial; probe exited {code:#x}"
                )));
            }
            Ok(())
        })
    }

    #[test]
    fn suspended_launch_uses_workspace_token_and_job() {
        use windows_sys::Win32::Security::{
            FreeSid,
            Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        };
        let workspace = tempfile::tempdir().unwrap();
        let name = profile_name(workspace.path()).unwrap();
        let mut sid = ptr::null_mut();
        let result = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                ptr::null(),
                0,
                &mut sid,
            )
        };
        assert_eq!(result, 0, "cannot create disposable profile: {result:#x}");
        let exempt = check_exempt_sid(sid, sid);
        unsafe { FreeSid(sid) };
        let image = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe");
        let probe = workspace_sid(workspace.path()).and_then(|sid| {
            let before = probe_suspended_image(&sid, &image, workspace.path());
            if !before.is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied) {
                return Err(io::Error::other("expected ungranted workspace read denial"));
            }
            let grant = Command::new(image.with_file_name("icacls.exe"))
                .arg(workspace.path())
                .args(["/grant", &format!("*{sid}:(OI)(CI)(RX)")])
                .output()?;
            if !grant.status.success() {
                return Err(io::Error::other(String::from_utf8_lossy(&grant.stderr).into_owned()));
            }
            probe_suspended_image(&sid, &image, workspace.path())?;
            verify_loopback_probe(&sid, workspace.path())
        });
        let removed = unsafe { DeleteAppContainerProfile(name.as_ptr()) };
        assert_eq!(removed, 0, "cannot remove disposable profile: {removed:#x}");
        assert_eq!(exempt.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        probe.unwrap();
    }

    #[test]
    fn workspace_identity_is_stable_and_separate() {
        let root = tempfile::tempdir().unwrap();
        let second = root.path().join("second");
        std::fs::create_dir(&second).unwrap();
        let first = workspace_sid(root.path()).unwrap();
        assert!(first.starts_with("S-1-15-2-"));
        assert_eq!(first, workspace_sid(&second.join("..")).unwrap());
        assert_ne!(first, workspace_sid(&second).unwrap());
    }

    #[test]
    fn closing_verified_job_terminates_its_process() {
        let job = create_worker_job(128 * 1024 * 1024, 1).unwrap();
        let mut child = Command::new("cmd.exe")
            .args(["/D", "/Q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let assigned =
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
        let running = unsafe { WaitForSingleObject(child.as_raw_handle(), 100) } == WAIT_TIMEOUT;
        drop(job);
        let stopped = unsafe { WaitForSingleObject(child.as_raw_handle(), 3000) } == WAIT_OBJECT_0;
        if !stopped {
            let _ = child.kill();
        }
        child.wait().unwrap();
        assert_ne!(assigned, 0);
        assert!(stopped);
        assert!(running);
    }
}
