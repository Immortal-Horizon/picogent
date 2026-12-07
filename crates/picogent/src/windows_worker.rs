use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use windows_sys::Win32::System::JobObjects::*;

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
