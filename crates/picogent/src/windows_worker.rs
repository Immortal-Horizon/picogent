use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use windows_sys::Win32::System::JobObjects::*;

pub(crate) fn workspace_sid(workspace: &std::path::Path) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::{
        Authorization::ConvertSidToStringSidW, FreeSid, GetLengthSid, GetTokenInformation,
        Isolation::DeriveAppContainerSidFromAppContainerName, TOKEN_QUERY, TOKEN_USER, TokenUser,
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
    let name: Vec<_> =
        format!("picogent.v1.{}", &digest[..40]).encode_utf16().chain(Some(0)).collect();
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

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
