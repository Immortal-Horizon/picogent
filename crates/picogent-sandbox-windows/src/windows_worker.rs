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
    // SAFETY: GetCurrentProcess returns a valid pseudo-handle and `token` is writable HANDLE storage.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken succeeded and transferred ownership of `token` to this scope.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut storage = [0usize; 128];
    let mut length = 0;
    // SAFETY: `storage` is aligned writable memory and both output lengths are valid pointers.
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
    // SAFETY: successful TokenUser output contains a TOKEN_USER in the aligned buffer.
    let user = unsafe { (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut digest = Sha256::new();
    // SAFETY: the SID points into the successful TokenUser result and GetLengthSid gives its size.
    digest.update(unsafe {
        std::slice::from_raw_parts(user.cast::<u8>(), GetLengthSid(user) as usize)
    });
    for unit in workspace.as_os_str().encode_wide() {
        digest.update(unit.to_le_bytes());
    }
    let digest = format!("{:x}", digest.finalize());
    Ok(format!("picogent.v1.{}", &digest[..40]).encode_utf16().chain(Some(0)).collect())
}

pub fn workspace_sid(workspace: &std::path::Path) -> io::Result<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::{
        Authorization::ConvertSidToStringSidW, FreeSid,
        Isolation::DeriveAppContainerSidFromAppContainerName,
    };
    let name = profile_name(workspace)?;
    let mut sid = ptr::null_mut();
    // SAFETY: `name` is NUL-terminated UTF-16 and `sid` is writable output storage.
    let result = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
    if result < 0 {
        return Err(io::Error::other(format!("cannot derive worker SID: HRESULT {result:#x}")));
    }
    let mut string = ptr::null_mut();
    // SAFETY: `sid` is the valid SID returned by the successful derivation above.
    let converted = unsafe { ConvertSidToStringSidW(sid, &mut string) };
    let error = (converted == 0).then(io::Error::last_os_error);
    // SAFETY: `sid` was allocated by DeriveAppContainerSidFromAppContainerName.
    unsafe { FreeSid(sid) };
    if let Some(error) = error {
        return Err(error);
    }
    let mut end = 0;
    // SAFETY: ConvertSidToStringSidW returned a valid NUL-terminated UTF-16 string.
    while unsafe { *string.add(end) } != 0 {
        end += 1;
    }
    // SAFETY: `string` remains allocated through `end` UTF-16 code units, as returned by Win32.
    let value = String::from_utf16(unsafe { std::slice::from_raw_parts(string, end) });
    // SAFETY: ConvertSidToStringSidW allocates this buffer with the LocalAlloc family.
    unsafe { LocalFree(string.cast()) };
    value.map_err(io::Error::other)
}

pub fn register_profile(workspace: &std::path::Path) -> io::Result<String> {
    use windows_sys::Win32::Security::{FreeSid, Isolation::CreateAppContainerProfile};
    let name = profile_name(workspace)?;
    let mut profile_sid = ptr::null_mut();
    // SAFETY: strings are NUL-terminated UTF-16; optional capabilities are null with count zero.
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
        // SAFETY: the API returned this allocated SID through `profile_sid`.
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

pub fn create_worker_job(memory_bytes: u64, process_count: u32) -> io::Result<OwnedHandle> {
    let memory = usize::try_from(memory_bytes)
        .map_err(|_| io::Error::other("worker memory limit exceeds addressable memory"))?;
    if memory == 0 || process_count == 0 {
        return Err(io::Error::other("worker resource limits must be nonzero"));
    }
    // SAFETY: null name and security attributes request a default unnamed job object.
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateJobObjectW returned a valid owned handle.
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
    // SAFETY: `limits` is initialized and `size` matches the supplied structure.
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
    // SAFETY: `actual` and `returned` are writable outputs with the documented size.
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

pub fn verify_launch(sid: &str, workspace: &std::path::Path) -> io::Result<()> {
    use std::io::Read;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    let mut worker = spawn_worker(
        sid,
        workspace,
        neurust::tool::worker::WorkspaceAccess::ReadOnly,
        workspace,
        256 * 1024 * 1024,
        1,
    )?;
    let workspace_fs = picogent_tools::tool::open_read_only_workspace_fs(workspace)?;
    let broker = worker
        .start_workspace_broker(workspace_fs)?
        .ok_or_else(|| io::Error::other("workspace worker did not receive private broker pipes"))?;
    drop(worker.stdin.take());
    // SAFETY: `worker.process` is a live owned process handle.
    let stopped = unsafe { WaitForSingleObject(worker.process.as_raw_handle(), 5000) };
    if stopped != WAIT_OBJECT_0 {
        worker.terminate_and_reap()?;
        broker.join().map_err(|_| io::Error::other("workspace broker thread panicked"))??;
        return Err(io::Error::other(format!(
            "AppContainer worker did not stop after stdin closed: {stopped}"
        )));
    }
    let mut exit_code = 0;
    // SAFETY: the process has signalled exit and the output pointer is valid.
    if unsafe {
        windows_sys::Win32::System::Threading::GetExitCodeProcess(
            worker.process.as_raw_handle(),
            &mut exit_code,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut stdout = std::fs::File::from(worker.stdout);
    let mut stderr = std::fs::File::from(worker.stderr);
    let mut output = String::new();
    let mut errors = String::new();
    stdout.read_to_string(&mut output)?;
    stderr.read_to_string(&mut errors)?;
    if exit_code != 0 {
        return Err(io::Error::other(format!(
            "AppContainer worker exited with status {exit_code}: {errors}\n{output}"
        )));
    }
    broker.join().map_err(|_| io::Error::other("workspace broker thread panicked"))??;
    Ok(())
}

pub struct WindowsWorkerProcess {
    pub(crate) process: OwnedHandle,
    pub(crate) job: OwnedHandle,
    pub stdin: Option<OwnedHandle>,
    pub(crate) stdout: OwnedHandle,
    pub(crate) stderr: OwnedHandle,
    workspace_broker: Option<(OwnedHandle, OwnedHandle)>,
    egress_broker: Option<(OwnedHandle, OwnedHandle)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceIsolation {
    Brokered,
    DirectAcl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerSandboxMode {
    AppContainer,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerEntrypoint {
    Standard,
    Browser,
    Lsp,
}

impl WorkerEntrypoint {
    fn argument(self) -> &'static str {
        match self {
            Self::Standard => "__worker",
            Self::Browser => "__browser_worker",
            Self::Lsp => "__lsp_worker",
        }
    }
}

pub struct WindowsWorkerLaunch {
    pub sandbox_mode: WorkerSandboxMode,
    pub image: std::path::PathBuf,
    pub sid: String,
    pub workspace: std::path::PathBuf,
    pub access: neurust::tool::worker::WorkspaceAccess,
    pub scratch: std::path::PathBuf,
    pub egress_broker: bool,
    pub network_scope: Option<neurust::permission::NetworkScope>,
    pub entrypoint: WorkerEntrypoint,
    pub memory_bytes: u64,
    pub process_count: u32,
    pub workspace_isolation: WorkspaceIsolation,
}

impl WindowsWorkerProcess {
    pub fn abort(&self) -> io::Result<()> {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;

        // SAFETY: `self.job` is a live owned job handle for this worker tree.
        if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
            let error = io::Error::last_os_error();
            // A job is signaled once every process assigned to it has exited.
            // SAFETY: `self.job` remains a valid owned handle for this query.
            if unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(
                    self.job.as_raw_handle(),
                    0,
                )
            } != WAIT_OBJECT_0
            {
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn duplicate_output_handles(&self) -> io::Result<(OwnedHandle, OwnedHandle)> {
        fn duplicate(handle: &OwnedHandle) -> io::Result<OwnedHandle> {
            use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            // SAFETY: GetCurrentProcess returns a valid pseudo-handle for this process.
            let current = unsafe { GetCurrentProcess() };
            let mut copy = ptr::null_mut();
            // SAFETY: both process handles are pseudo-handles for the current
            // process and `copy` points to writable HANDLE storage.
            if unsafe {
                DuplicateHandle(
                    current,
                    handle.as_raw_handle(),
                    current,
                    &mut copy,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: DuplicateHandle returned a new owned handle.
            Ok(unsafe { OwnedHandle::from_raw_handle(copy) })
        }

        Ok((duplicate(&self.stdout)?, duplicate(&self.stderr)?))
    }

    pub fn start_workspace_broker(
        &mut self,
        filesystem: std::sync::Arc<dyn neurust::tool::WorkspaceFs>,
    ) -> io::Result<Option<std::thread::JoinHandle<io::Result<()>>>> {
        let Some((request_reader, response_writer)) = self.workspace_broker.take() else {
            return Ok(None);
        };
        let mut request_reader = std::fs::File::from(request_reader);
        let mut response_writer = std::fs::File::from(response_writer);
        Ok(Some(std::thread::spawn(move || {
            crate::workspace_broker::serve_workspace_fs(
                &mut request_reader,
                &mut response_writer,
                filesystem.as_ref(),
            )
        })))
    }

    pub fn take_egress_broker(&mut self) -> Option<(tokio::fs::File, tokio::fs::File)> {
        self.egress_broker.take().map(|(reader, writer)| {
            (
                tokio::fs::File::from_std(std::fs::File::from(reader)),
                tokio::fs::File::from_std(std::fs::File::from(writer)),
            )
        })
    }

    pub fn terminate_and_reap(self) -> io::Result<()> {
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        // SAFETY: `self.job` is a live job handle owned by this worker lease.
        if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
            let error = io::Error::last_os_error();
            // SAFETY: the same owned job handle remains valid for this status query.
            match unsafe { WaitForSingleObject(self.job.as_raw_handle(), 0) } {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT => return Err(error),
                _ => return Err(io::Error::last_os_error()),
            }
        }
        // SAFETY: the job handle remains owned and valid until this method returns.
        if unsafe { WaitForSingleObject(self.job.as_raw_handle(), 5000) } != WAIT_OBJECT_0 {
            return Err(io::Error::other("Windows worker process tree did not stop"));
        }
        // SAFETY: the process handle remains owned and valid until this method returns.
        if unsafe { WaitForSingleObject(self.process.as_raw_handle(), 5000) } != WAIT_OBJECT_0 {
            return Err(io::Error::other("Windows worker process tree did not stop"));
        }
        Ok(())
    }
}

/// Start Picogent's own worker executable suspended, attach it to a kill-on-close
/// job, and resume only after the selected isolation profile has been verified.
pub(crate) fn spawn_worker(
    sid: &str,
    workspace: &std::path::Path,
    access: neurust::tool::worker::WorkspaceAccess,
    scratch: &std::path::Path,
    memory_bytes: u64,
    process_count: u32,
) -> io::Result<WindowsWorkerProcess> {
    let image = std::env::current_exe()?.canonicalize()?;
    spawn_worker_for_image(WindowsWorkerLaunch {
        sandbox_mode: WorkerSandboxMode::AppContainer,
        image,
        sid: sid.to_owned(),
        workspace: workspace.to_path_buf(),
        access,
        scratch: scratch.to_path_buf(),
        egress_broker: false,
        network_scope: None,
        entrypoint: WorkerEntrypoint::Standard,
        memory_bytes,
        process_count,
        workspace_isolation: WorkspaceIsolation::Brokered,
    })
}

pub fn spawn_worker_for_image(mut launch: WindowsWorkerLaunch) -> io::Result<WindowsWorkerProcess> {
    launch.workspace = launch.workspace.canonicalize()?;
    launch.scratch = launch.scratch.canonicalize()?;
    launch.image = launch.image.canonicalize()?;
    if !launch.workspace.is_dir() || !launch.scratch.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worker workspace and scratch paths must be directories",
        ));
    }
    let mut command_line = quote_worker_command_line(&launch.image, launch.entrypoint);
    launch_worker_image(&launch, &mut command_line)
}

fn quote_worker_command_line(image: &std::path::Path, entrypoint: WorkerEntrypoint) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    let mut command = image.as_os_str().encode_wide().collect::<Vec<_>>();
    let mut line = Vec::with_capacity(command.len() + 20);
    line.push(u16::from(b'"'));
    line.append(&mut command);
    line.extend(['"' as u16, ' ' as u16]);
    line.extend(entrypoint.argument().encode_utf16());
    line.push(0);
    line
}

fn launch_worker_image(
    launch: &WindowsWorkerLaunch,
    command_line: &mut [u16],
) -> io::Result<WindowsWorkerProcess> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation};
    use windows_sys::Win32::Security::{
        Authorization::ConvertStringSidToSidW, SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES,
    };
    use windows_sys::Win32::System::Threading::*;

    let sid = launch.sid.as_str();
    let image = launch.image.as_path();
    let workspace = launch.workspace.as_path();
    let access = launch.access;
    let scratch = launch.scratch.as_path();
    let egress_enabled = launch.egress_broker;
    let workspace_isolation = launch.workspace_isolation;
    let appcontainer_enabled = launch.sandbox_mode == WorkerSandboxMode::AppContainer;
    let job = create_worker_job(launch.memory_bytes, launch.process_count)?;
    let job_handle = job.as_raw_handle();
    let (child_stdin, mut parent_stdin) = create_worker_pipe()?;
    let (mut parent_stdout, child_stdout) = create_worker_pipe()?;
    let (mut parent_stderr, child_stderr) = create_worker_pipe()?;
    let workspace_broker = if access == neurust::tool::worker::WorkspaceAccess::None
        || workspace_isolation == WorkspaceIsolation::DirectAcl
    {
        None
    } else {
        let (request_reader, request_writer) = create_worker_pipe()?;
        let (response_reader, response_writer) = create_worker_pipe()?;
        Some(((request_reader, request_writer), (response_reader, response_writer)))
    };
    let egress_broker = if egress_enabled {
        let (worker_to_host_reader, worker_to_host_writer) = create_worker_pipe()?;
        let (host_to_worker_reader, host_to_worker_writer) = create_worker_pipe()?;
        Some((
            (worker_to_host_reader, worker_to_host_writer),
            (host_to_worker_reader, host_to_worker_writer),
        ))
    } else {
        None
    };
    for handle in [&mut parent_stdin, &mut parent_stdout, &mut parent_stderr] {
        // SAFETY: each handle is a live owned pipe endpoint; only the parent ends must be non-inheritable.
        if unsafe { SetHandleInformation(handle.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if let Some(((request_reader, _), (_, response_writer))) = workspace_broker.as_ref()
        && ({
            // SAFETY: both are live parent-side endpoints of the private broker pipes.
            let request_denied = unsafe {
                SetHandleInformation(request_reader.as_raw_handle(), HANDLE_FLAG_INHERIT, 0)
            } == 0;
            // SAFETY: this response endpoint is also parent-owned and must not enter the worker.
            let response_denied = unsafe {
                SetHandleInformation(response_writer.as_raw_handle(), HANDLE_FLAG_INHERIT, 0)
            } == 0;
            request_denied || response_denied
        })
    {
        return Err(io::Error::last_os_error());
    }
    if let Some(((worker_to_host_reader, _), (_, host_to_worker_writer))) = egress_broker.as_ref()
        && (unsafe {
            // SAFETY: this endpoint remains daemon-owned and must not inherit into the worker.
            SetHandleInformation(worker_to_host_reader.as_raw_handle(), HANDLE_FLAG_INHERIT, 0)
        } == 0
            || unsafe {
                // SAFETY: this endpoint remains daemon-owned and must not inherit into the worker.
                SetHandleInformation(host_to_worker_writer.as_raw_handle(), HANDLE_FLAG_INHERIT, 0)
            } == 0)
    {
        return Err(io::Error::last_os_error());
    }

    let mut container = ptr::null_mut();
    if appcontainer_enabled {
        let wide_sid: Vec<_> = sid.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide_sid` is NUL-terminated UTF-16 and `container` is writable output storage.
        if unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut container) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let capability_names = if !appcontainer_enabled {
        Vec::new()
    } else {
        match launch.network_scope {
            None | Some(neurust::permission::NetworkScope::BrokeredDestinations) => Vec::new(),
            Some(neurust::permission::NetworkScope::DirectPublic) => vec!["S-1-15-3-1"],
            Some(neurust::permission::NetworkScope::PrivateOnly) => vec!["S-1-15-3-3"],
            Some(neurust::permission::NetworkScope::Unrestricted) => {
                vec!["S-1-15-3-1", "S-1-15-3-3"]
            }
        }
    };
    let mut capability_sid_ptrs = Vec::with_capacity(capability_names.len());
    let mut capability_groups = Vec::with_capacity(capability_names.len());
    for name in capability_names {
        let wide_name = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let mut capability_sid = ptr::null_mut();
        // SAFETY: `wide_name` is NUL-terminated UTF-16 and `capability_sid` is writable output storage.
        if unsafe { ConvertStringSidToSidW(wide_name.as_ptr(), &mut capability_sid) } == 0 {
            for sid in capability_sid_ptrs {
                // SAFETY: each prior SID was allocated by ConvertStringSidToSidW.
                unsafe { LocalFree(sid) };
            }
            if !container.is_null() {
                // SAFETY: the AppContainer SID was allocated by ConvertStringSidToSidW.
                unsafe { LocalFree(container) };
            }
            return Err(io::Error::last_os_error());
        }
        capability_sid_ptrs.push(capability_sid);
        capability_groups.push(SID_AND_ATTRIBUTES { Sid: capability_sid, Attributes: 4 });
    }
    let capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: container,
        Capabilities: if capability_groups.is_empty() {
            ptr::null_mut()
        } else {
            capability_groups.as_mut_ptr()
        },
        CapabilityCount: capability_groups.len() as u32,
        Reserved: 0,
    };
    let package_policy = if workspace_isolation == WorkspaceIsolation::DirectAcl {
        0
    } else {
        windows_sys::Win32::System::WindowsProgramming::PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT
    };
    let launch_result = (|| {
        let attribute_count = if appcontainer_enabled { 4 } else { 2 };
        let mut bytes = 0;
        // SAFETY: null list is the documented size-query form; `bytes` is writable output storage.
        unsafe {
            InitializeProcThreadAttributeList(ptr::null_mut(), attribute_count, 0, &mut bytes)
        };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        // SAFETY: `storage` is aligned and large enough for the byte count returned by the size query.
        if unsafe { InitializeProcThreadAttributeList(list, attribute_count, 0, &mut bytes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let process_result = (|| {
            let mut inherited_handles = vec![
                child_stdin.as_raw_handle(),
                child_stdout.as_raw_handle(),
                child_stderr.as_raw_handle(),
            ];
            if let Some(((_, request_writer), (response_reader, _))) = workspace_broker.as_ref() {
                inherited_handles.push(request_writer.as_raw_handle());
                inherited_handles.push(response_reader.as_raw_handle());
            }
            if let Some(((_, worker_to_host_writer), (host_to_worker_reader, _))) =
                egress_broker.as_ref()
            {
                inherited_handles.push(worker_to_host_writer.as_raw_handle());
                inherited_handles.push(host_to_worker_reader.as_raw_handle());
            }
            let mut attributes = vec![
                (
                    PROC_THREAD_ATTRIBUTE_JOB_LIST,
                    (&raw const job_handle).cast(),
                    size_of_val(&job_handle),
                ),
                (
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                    inherited_handles.as_ptr().cast(),
                    inherited_handles.len() * size_of::<*mut std::ffi::c_void>(),
                ),
            ];
            if appcontainer_enabled {
                attributes.push((
                    PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
                    (&raw const package_policy).cast(),
                    size_of_val(&package_policy),
                ));
                attributes.push((
                    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                    (&raw const capabilities).cast(),
                    size_of_val(&capabilities),
                ));
            }
            for (attribute, value, len) in attributes {
                // SAFETY: `list` is initialized and each value pointer/length matches its live input.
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
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = child_stdin.as_raw_handle();
            startup.StartupInfo.hStdOutput = child_stdout.as_raw_handle();
            startup.StartupInfo.hStdError = child_stderr.as_raw_handle();
            startup.lpAttributeList = list;
            let mut process_info = PROCESS_INFORMATION::default();
            let executable: Vec<_> = image.as_os_str().encode_wide().chain(Some(0)).collect();
            let workspace_handles =
                workspace_broker.as_ref().map(|((_, request), (response, _))| {
                    (request.as_raw_handle() as usize, response.as_raw_handle() as usize)
                });
            let egress_handles =
                egress_broker.as_ref().map(|((_, worker_to_host), (host_to_worker, _))| {
                    (
                        host_to_worker.as_raw_handle() as usize,
                        worker_to_host.as_raw_handle() as usize,
                    )
                });
            let worker_workspace = if appcontainer_enabled {
                appcontainer_workspace_path(workspace)
            } else {
                workspace.to_path_buf()
            };
            let working_directory =
                (workspace_isolation == WorkspaceIsolation::DirectAcl).then(|| {
                    worker_workspace.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>()
                });
            let working_directory_ptr =
                working_directory.as_ref().map_or(ptr::null(), |directory| directory.as_ptr());
            let environment = worker_environment(
                scratch,
                workspace_handles,
                egress_handles,
                (workspace_isolation == WorkspaceIsolation::DirectAcl).then_some(&worker_workspace),
                appcontainer_enabled,
            )?;
            // SAFETY: all strings, structures, handles, and the mutable command line remain alive and valid through the call.
            if unsafe {
                CreateProcessW(
                    executable.as_ptr(),
                    command_line.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    1,
                    EXTENDED_STARTUPINFO_PRESENT
                        | CREATE_NO_WINDOW
                        | CREATE_SUSPENDED
                        | CREATE_UNICODE_ENVIRONMENT,
                    environment.as_ptr().cast(),
                    working_directory_ptr,
                    &startup.StartupInfo,
                    &mut process_info,
                )
            } == 0
            {
                return Err(io::Error::other(format!(
                    "cannot create suspended Windows worker: {}",
                    io::Error::last_os_error()
                )));
            }
            // SAFETY: successful CreateProcessW returned a new owned process handle.
            let process = unsafe { OwnedHandle::from_raw_handle(process_info.hProcess) };
            // SAFETY: successful CreateProcessW returned a distinct owned primary-thread handle.
            let thread = unsafe { OwnedHandle::from_raw_handle(process_info.hThread) };
            for handle in &inherited_handles {
                // SAFETY: each listed handle is still live in the daemon process; after creation
                // only the new worker should retain an inherited copy.
                if unsafe { SetHandleInformation(*handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
                    let error = io::Error::last_os_error();
                    // SAFETY: the process was created suspended and must stop if handle cleanup fails.
                    unsafe { TerminateProcess(process.as_raw_handle(), 1) };
                    // SAFETY: `process` remains live while the suspended worker is reaped.
                    unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) };
                    return Err(error);
                }
            }
            let mut assigned = 0;
            let verification =
                // SAFETY: `process` is live and `assigned` is writable BOOL storage.
                if unsafe { IsProcessInJob(process.as_raw_handle(), job_handle, &mut assigned) }
                    == 0
                {
                    Err(io::Error::last_os_error())
                } else if assigned == 0 {
                    Err(io::Error::other("worker created outside its job"))
                } else if appcontainer_enabled {
                    verify_container_token(
                        &process,
                        container,
                        sid,
                        workspace,
                        access,
                        workspace_isolation,
                        &capability_groups,
                    )
                } else {
                    Ok(())
                };
            if let Err(error) = verification {
                // SAFETY: the process was created suspended and remains owned until reaped below.
                unsafe { TerminateProcess(process.as_raw_handle(), 1) };
                // SAFETY: `process` remains a live owned handle for this bounded wait.
                unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) };
                return Err(error);
            }
            // SAFETY: `thread` is the live primary thread created suspended by CreateProcessW.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                let error = io::Error::last_os_error();
                // SAFETY: the suspended process remains owned and must be stopped after resume failure.
                unsafe { TerminateProcess(process.as_raw_handle(), 1) };
                // SAFETY: `process` remains a live owned handle for this bounded wait.
                unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) };
                return Err(error);
            }
            drop(thread);
            drop(child_stdin);
            drop(child_stdout);
            drop(child_stderr);
            Ok(WindowsWorkerProcess {
                process,
                job,
                stdin: Some(parent_stdin),
                stdout: parent_stdout,
                stderr: parent_stderr,
                workspace_broker: workspace_broker.map(
                    |((request_reader, _), (_, response_writer))| (request_reader, response_writer),
                ),
                egress_broker: egress_broker.map(
                    |((worker_to_host_reader, _), (_, host_to_worker_writer))| {
                        (worker_to_host_reader, host_to_worker_writer)
                    },
                ),
            })
        })();
        // SAFETY: the attribute list was initialized successfully and `storage` is still alive.
        unsafe { DeleteProcThreadAttributeList(list) };
        process_result
    })();
    if !container.is_null() {
        // SAFETY: ConvertStringSidToSidW allocated `container` for LocalFree.
        unsafe { LocalFree(container) };
    }
    for sid in capability_sid_ptrs {
        // SAFETY: every capability SID was allocated by ConvertStringSidToSidW.
        unsafe { LocalFree(sid) };
    }
    launch_result
}

pub(crate) fn create_worker_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::CreatePipe;

    let mut security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    let mut read = ptr::null_mut();
    let mut write = ptr::null_mut();
    // SAFETY: both outputs point to writable HANDLE storage and the security
    // attributes remain alive for the duration of CreatePipe.
    if unsafe { CreatePipe(&mut read, &mut write, &raw mut security, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe returned two distinct owned handles, one for each end.
    Ok(unsafe { (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write)) })
}

fn worker_environment(
    scratch: &std::path::Path,
    workspace_handles: Option<(usize, usize)>,
    egress_handles: Option<(usize, usize)>,
    direct_workspace_root: Option<&std::path::Path>,
    appcontainer_enabled: bool,
) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let mut variables = vec![
        (
            "LOCALAPPDATA".to_owned(),
            std::env::var_os("LOCALAPPDATA")
                .ok_or_else(|| io::Error::other("Windows LOCALAPPDATA is unavailable"))?,
        ),
        (
            "SystemRoot".to_owned(),
            std::env::var_os("SystemRoot")
                .ok_or_else(|| io::Error::other("Windows SystemRoot is unavailable"))?,
        ),
        ("NEURUST_WORKER_SCRATCH".to_owned(), scratch.as_os_str().to_owned()),
    ];
    if let Some((request, response)) = workspace_handles {
        variables.push((
            crate::workspace_broker::REQUEST_HANDLE_ENV.to_owned(),
            request.to_string().into(),
        ));
        variables.push((
            crate::workspace_broker::RESPONSE_HANDLE_ENV.to_owned(),
            response.to_string().into(),
        ));
    }
    if let Some((read, write)) = egress_handles {
        variables.push(("PICOGENT_EGRESS_READ_HANDLE".to_owned(), read.to_string().into()));
        variables.push(("PICOGENT_EGRESS_WRITE_HANDLE".to_owned(), write.to_string().into()));
    }
    if let Some(root) = direct_workspace_root {
        variables.push(("PICOGENT_WORKER_DIRECT_WORKSPACE".to_owned(), "1".into()));
        variables.push(("NEURUST_WORKSPACE_ROOT".to_owned(), root.as_os_str().to_owned()));
        if appcontainer_enabled {
            let system_root = std::env::var_os("SystemRoot")
                .ok_or_else(|| io::Error::other("Windows SystemRoot is unavailable"))?;
            let system_root = std::path::PathBuf::from(system_root);
            let search_path = std::env::join_paths([
                system_root.join("System32"),
                system_root.join("System32").join("WindowsPowerShell").join("v1.0"),
            ])
            .map_err(|error| io::Error::other(format!("cannot construct worker PATH: {error}")))?;
            variables.push(("Path".to_owned(), search_path));
        } else if let Some(search_path) = std::env::var_os("PATH") {
            variables.push(("Path".to_owned(), search_path));
        }
    }
    variables.sort_by_key(|left| left.0.to_ascii_lowercase());
    let mut block = Vec::new();
    for (name, value) in variables {
        block.extend(name.encode_utf16().chain([u16::from(b'=')]));
        block.extend(value.encode_wide().chain([0]));
    }
    block.push(0);
    Ok(block)
}

fn appcontainer_workspace_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
    let extended_prefix = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let unc_prefix = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    if wide.starts_with(&unc_prefix) {
        let mut normalized = vec![b'\\' as u16, b'\\' as u16];
        normalized.extend_from_slice(&wide[unc_prefix.len()..]);
        return std::path::PathBuf::from(std::ffi::OsString::from_wide(&normalized));
    }
    if wide.starts_with(&extended_prefix)
        && wide.get(5) == Some(&(b':' as u16))
        && wide.get(6) == Some(&(b'\\' as u16))
    {
        return std::path::PathBuf::from(std::ffi::OsString::from_wide(&wide[4..]));
    }
    path.to_path_buf()
}

#[cfg(test)]
fn probe_suspended_image(
    sid: &str,
    image: &std::path::Path,
    workspace: &std::path::Path,
) -> io::Result<()> {
    with_verified_image(sid, image, workspace, None, |_, _| Ok(()))
}

#[cfg(test)]
fn with_verified_image(
    sid: &str,
    image: &std::path::Path,
    workspace: &std::path::Path,
    mut command_line: Option<&mut [u16]>,
    verified: impl FnOnce(&OwnedHandle, &OwnedHandle) -> io::Result<()>,
) -> io::Result<()> {
    use std::io::Read;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::{
        Authorization::ConvertStringSidToSidW, SECURITY_CAPABILITIES,
    };
    use windows_sys::Win32::System::Threading::*;

    let job = create_worker_job(256 * 1024 * 1024, 1)?;
    let job_handle = job.as_raw_handle();
    let wide_sid: Vec<_> = sid.encode_utf16().chain(Some(0)).collect();
    let mut container = ptr::null_mut();
    // SAFETY: `wide_sid` is NUL-terminated UTF-16 and `container` is writable output storage.
    if unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut container) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let capabilities = SECURITY_CAPABILITIES { AppContainerSid: container, ..Default::default() };
    let package_policy = windows_sys::Win32::System::WindowsProgramming::PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
    let result = (|| {
        // The no-console child needs valid standard handles; capture its test
        // harness output so a startup failure cannot be mistaken for a socket
        // denial.
        let null = std::fs::OpenOptions::new().read(true).write(true).open("NUL")?;
        let (output_read, output_write) = create_worker_pipe()?;
        // SAFETY: `output_read` is a live owned pipe handle that must remain private to the parent.
        if unsafe { SetHandleInformation(output_read.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the NUL handle is live and is intentionally inherited as a standard handle.
        if unsafe {
            SetHandleInformation(null.as_raw_handle(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let inherited_handles = [null.as_raw_handle(), output_write.as_raw_handle()];
        let mut bytes = 0;
        // SAFETY: null list is the documented size-query form; `bytes` is writable output storage.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 4, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        // SAFETY: `storage` is aligned and large enough for the queried attribute-list size.
        if unsafe { InitializeProcThreadAttributeList(list, 4, 0, &mut bytes) } == 0 {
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
                (
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                    inherited_handles.as_ptr().cast(),
                    size_of_val(&inherited_handles),
                ),
            ] {
                // SAFETY: `list` is initialized and each value pointer and length match its live input.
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
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = null.as_raw_handle();
            startup.StartupInfo.hStdOutput = output_write.as_raw_handle();
            startup.StartupInfo.hStdError = output_write.as_raw_handle();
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
            // SAFETY: command, environment, startup fields, inherited handles, and output storage remain valid through the call.
            if unsafe {
                CreateProcessW(
                    executable.as_ptr(),
                    command_line.as_mut().map_or(ptr::null_mut(), |line| line.as_mut_ptr()),
                    ptr::null(),
                    ptr::null(),
                    1,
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
            // SAFETY: successful CreateProcessW returned this owned process handle.
            let child = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
            // SAFETY: successful CreateProcessW returned this distinct owned primary-thread handle.
            let thread = unsafe { OwnedHandle::from_raw_handle(process.hThread) };
            drop(output_write);
            let mut assigned = 0;
            let verification =
                // SAFETY: `child` is live and `assigned` is writable BOOL storage.
                if unsafe { IsProcessInJob(child.as_raw_handle(), job_handle, &mut assigned) } == 0
                {
                    Err(io::Error::last_os_error())
                } else if assigned == 0 {
                    Err(io::Error::other("worker created outside its job"))
                } else {
                    verify_container_token(
                        &child,
                        container,
                        sid,
                        workspace,
                        neurust::tool::worker::WorkspaceAccess::None,
                        WorkspaceIsolation::Brokered,
                        &[],
                    )
                };
            let outcome = verification.and_then(|()| verified(&child, &thread));
            // SAFETY: `child` is a live owned process handle.
            if unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } != WAIT_OBJECT_0
                // SAFETY: the same owned process handle is valid for termination.
                && unsafe { TerminateProcess(child.as_raw_handle(), 0) } == 0
            {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `child` remains owned while this bounded wait checks its termination.
            if unsafe { WaitForSingleObject(child.as_raw_handle(), 5000) } != WAIT_OBJECT_0 {
                return Err(io::Error::other("worker probe did not terminate"));
            }
            let mut output = String::new();
            std::fs::File::from(output_read).read_to_string(&mut output)?;
            match outcome {
                Ok(()) => Ok(()),
                Err(error) if output.is_empty() => Err(error),
                Err(error) => Err(io::Error::other(format!("{error}; worker output: {output}"))),
            }
        })();
        // SAFETY: the attribute list was initialized and `storage` is still alive.
        unsafe { DeleteProcThreadAttributeList(list) };
        launched
    })();
    // SAFETY: ConvertStringSidToSidW allocated `container` for LocalFree.
    unsafe { LocalFree(container) };
    result
}

fn verify_container_token(
    process: &OwnedHandle,
    expected: windows_sys::Win32::Security::PSID,
    sid: &str,
    workspace: &std::path::Path,
    access: neurust::tool::worker::WorkspaceAccess,
    workspace_isolation: WorkspaceIsolation,
    expected_capabilities: &[windows_sys::Win32::Security::SID_AND_ATTRIBUTES],
) -> io::Result<()> {
    use windows_sys::Win32::Security::*;
    use windows_sys::Win32::System::Threading::OpenProcessToken;
    let mut token = ptr::null_mut();
    // SAFETY: `process` is a live owned process handle and `token` is writable output storage.
    if unsafe {
        OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut token)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken succeeded and transferred ownership of `token` to this scope.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut storage = [0usize; 128];
    for class in [TokenIsAppContainer, TokenAppContainerSid, TokenCapabilities] {
        let mut length = 0;
        // SAFETY: `storage` is aligned writable memory sized for the bounded token records queried here.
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
        // SAFETY: successful output for `class` is initialized in `storage`; the SID is checked before EqualSid.
        let valid = unsafe {
            if class == TokenAppContainerSid {
                let actual =
                    (*storage.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer;
                !actual.is_null() && EqualSid(actual, expected) != 0
            } else if class == TokenCapabilities {
                let actual = &*storage.as_ptr().cast::<TOKEN_GROUPS>();
                if actual.GroupCount as usize != expected_capabilities.len() {
                    false
                } else {
                    let actual_groups = actual.Groups.as_ptr();
                    expected_capabilities.iter().all(|expected| {
                        (0..actual.GroupCount as usize).any(|index| {
                            EqualSid((*actual_groups.add(index)).Sid, expected.Sid) != 0
                        })
                    })
                }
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
    // SAFETY: `token` is live and `duplicate` is writable output storage.
    if unsafe { DuplicateToken(token.as_raw_handle(), SecurityIdentification, &mut duplicate) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: DuplicateToken succeeded and returned a newly owned token handle.
    let duplicate = unsafe { OwnedHandle::from_raw_handle(duplicate) };
    let package_sid_access = package_read_allowed(&duplicate, sid)?;
    let all_packages_access = package_read_allowed(&duplicate, "AC")?;
    if !package_sid_access
        || (workspace_isolation == WorkspaceIsolation::Brokered && all_packages_access)
        || (workspace_isolation == WorkspaceIsolation::DirectAcl && !all_packages_access)
    {
        return Err(io::Error::other("worker token does not isolate package-specific ACL grants"));
    }
    match workspace_isolation {
        WorkspaceIsolation::Brokered => verify_no_directory_access(&duplicate, workspace)?,
        WorkspaceIsolation::DirectAcl => {
            if !matches!(
                access,
                neurust::tool::worker::WorkspaceAccess::ReadOnly
                    | neurust::tool::worker::WorkspaceAccess::ReadWrite
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "direct AppContainer workspace access requires a read-only or read-write grant",
                ));
            }
            verify_workspace_acl(&duplicate, workspace, access)?;
        }
    }
    verify_no_loopback_exemption(expected)
}

fn verify_workspace_acl(
    token: &OwnedHandle,
    workspace: &std::path::Path,
    access: neurust::tool::worker::WorkspaceAccess,
) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ, FILE_GENERIC_WRITE, READ_CONTROL,
    };

    let root = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(workspace)?;
    let mut descriptor = ptr::null_mut();
    // SAFETY: `root` is a live file handle and `descriptor` is writable output storage.
    let status = unsafe {
        GetSecurityInfo(
            root.as_raw_handle(),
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
    let allowed = descriptor_allows(token, descriptor, FILE_GENERIC_READ).and_then(|read| {
        if !read {
            return Ok(false);
        }
        if access == neurust::tool::worker::WorkspaceAccess::ReadWrite {
            descriptor_allows(token, descriptor, FILE_GENERIC_WRITE)
        } else {
            Ok(true)
        }
    });
    // SAFETY: GetSecurityInfo allocated the descriptor returned in `descriptor`.
    unsafe { LocalFree(descriptor) };
    if !allowed? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "AppContainer lacks the pre-granted workspace ACL required by the selected degraded profile",
        ));
    }
    Ok(())
}

fn verify_no_loopback_exemption(expected: windows_sys::Win32::Security::PSID) -> io::Result<()> {
    use windows_sys::Win32::NetworkManagement::WindowsFirewall::NetworkIsolationGetAppContainerConfig;
    use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapFree};

    // SAFETY: GetProcessHeap takes no pointers and returns this process's live heap handle.
    let heap = unsafe { GetProcessHeap() };
    if heap.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut count = 0;
    let mut entries = ptr::null_mut();
    // SAFETY: both outputs are writable; the API's returned entries are later freed with this heap.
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
        // SAFETY: the successful API response provides `count` initialized entries.
        let sid = unsafe { (*entries.add(index)).Sid };
        if result.is_ok() {
            result = check_exempt_sid(expected, sid);
        }
        if !sid.is_null() {
            // SAFETY: each non-null SID entry is allocated from the process heap by the API.
            unsafe { HeapFree(heap, 0, sid) };
        }
    }
    if !entries.is_null() {
        // SAFETY: `entries` is the process-heap array returned by NetworkIsolationGetAppContainerConfig.
        unsafe { HeapFree(heap, 0, entries.cast()) };
    }
    result
}

fn check_exempt_sid(
    expected: windows_sys::Win32::Security::PSID,
    exempt: windows_sys::Win32::Security::PSID,
) -> io::Result<()> {
    use windows_sys::Win32::Security::{EqualSid, IsValidSid};
    // SAFETY: null is rejected first; IsValidSid accepts the caller-supplied SID pointer for validation.
    if exempt.is_null() || unsafe { IsValidSid(exempt) } == 0 {
        return Err(io::Error::other("invalid SID in Windows loopback exemption list"));
    }
    // SAFETY: both SIDs are validated by their trusted API origins before comparison.
    if unsafe { EqualSid(exempt, expected) } != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "worker AppContainer has a Windows loopback exemption",
        ));
    }
    Ok(())
}

fn verify_no_directory_access(token: &OwnedHandle, workspace: &std::path::Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::{
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, READ_CONTROL,
    };
    const MAX_ENTRIES: usize = 250_000;
    const MAX_DEPTH: usize = 128;

    fn check_path(
        token: &OwnedHandle,
        path: &std::path::Path,
        directory: bool,
        depth: usize,
        visited: &mut usize,
    ) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "workspace ACL scan exceeds the supported directory depth",
            ));
        }
        *visited = (*visited).saturating_add(1);
        if *visited > MAX_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "workspace ACL scan exceeds the supported entry count",
            ));
        }
        let flags =
            FILE_FLAG_OPEN_REPARSE_POINT | if directory { FILE_FLAG_BACKUP_SEMANTICS } else { 0 };
        let handle =
            std::fs::OpenOptions::new().access_mode(READ_CONTROL).custom_flags(flags).open(path)?;
        if handle.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workspace reparse points require brokered resolution",
            ));
        }
        let mut descriptor = ptr::null_mut();
        // SAFETY: `handle` is live and `descriptor` is writable output storage.
        let status = unsafe {
            GetSecurityInfo(
                handle.as_raw_handle(),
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
        let read_allowed = descriptor_allows(token, descriptor, FILE_GENERIC_READ);
        let write_allowed = descriptor_allows(token, descriptor, FILE_GENERIC_WRITE);
        // SAFETY: GetSecurityInfo allocated the descriptor returned in `descriptor`.
        unsafe { LocalFree(descriptor) };
        if read_allowed? || write_allowed? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "AppContainer worker has direct workspace access; all workspace I/O must use the daemon broker",
            ));
        }
        drop(handle);
        if directory {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let entry_type = entry.file_type()?;
                check_path(token, &entry.path(), entry_type.is_dir(), depth + 1, visited)?;
            }
        }
        Ok(())
    }

    let mut visited = 0;
    check_path(token, workspace, true, 0, &mut visited)
}

fn package_read_allowed(token: &OwnedHandle, trustee: &str) -> io::Result<bool> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    let sddl: Vec<_> = format!("O:SYG:SYD:(A;;0x1;;;WD)(A;;0x1;;;{trustee})")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut descriptor = ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated UTF-16 and both output pointers are valid writable storage.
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
    // SAFETY: the conversion API allocated `descriptor` for LocalFree.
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
    // SAFETY: `descriptor` and `token` are live API-owned objects; all output structures are writable.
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
    fn worker_environment_carries_only_inherited_private_broker_handles() {
        let workspace = tempfile::tempdir().unwrap();
        let environment =
            worker_environment(workspace.path(), Some((123, 456)), Some((789, 1011)), None, true)
                .unwrap();
        let decoded = String::from_utf16_lossy(&environment);
        assert!(decoded.contains("PICOGENT_EGRESS_READ_HANDLE=789"));
        assert!(decoded.contains("PICOGENT_EGRESS_WRITE_HANDLE=1011"));
        assert!(!decoded.contains("NEURUST_WORKSPACE_ROOT="));
        assert!(!decoded.contains("NEURUST_EGRESS_PIPE="));
        assert!(decoded.contains("PICOGENT_WORKER_WORKSPACE_REQUEST_HANDLE=123"));
        assert!(decoded.contains("PICOGENT_WORKER_WORKSPACE_RESPONSE_HANDLE=456"));
    }

    #[test]
    fn worker_environment_marks_direct_workspace_paths_explicitly() {
        let scratch = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let environment =
            worker_environment(scratch.path(), None, None, Some(workspace.path()), true).unwrap();
        let decoded = String::from_utf16_lossy(&environment);
        assert!(decoded.contains("PICOGENT_WORKER_DIRECT_WORKSPACE=1"));
        assert!(
            decoded.contains(&format!("NEURUST_WORKSPACE_ROOT={}", workspace.path().display()))
        );
        let system_root = std::env::var("SystemRoot").expect("SystemRoot");
        assert!(decoded.contains(&format!(
            "Path={};{}",
            std::path::Path::new(&system_root).join("System32").display(),
            std::path::Path::new(&system_root)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .display()
        )));
        assert!(!decoded.contains("NEURUST_WORKSPACE_ROOT=\\\\?\\"));
        assert!(!decoded.contains("PICOGENT_WORKER_WORKSPACE_REQUEST_HANDLE="));
    }

    #[test]
    fn off_worker_environment_keeps_host_path_and_workspace_path() {
        let scratch = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let environment =
            worker_environment(scratch.path(), None, None, Some(workspace.path()), false).unwrap();
        let decoded = String::from_utf16_lossy(&environment);
        let path = std::env::var("PATH").expect("PATH");
        assert!(decoded.contains(&format!("Path={path}")));
        assert!(
            decoded.contains(&format!("NEURUST_WORKSPACE_ROOT={}", workspace.path().display()))
        );
    }

    #[test]
    #[ignore = "invoked inside the verified AppContainer with a live listener"]
    fn loopback_probe_child() {
        #[link(name = "Ws2_32")]
        unsafe extern "system" {
            fn WSAStartup(version: u16, data: *mut u64) -> i32;
            fn WSACleanup() -> i32;
        }

        let port: u16 =
            std::env::args().find_map(|arg| arg.strip_prefix("probe_port_")?.parse().ok()).unwrap();
        // Rust's Windows networking layer panics when Winsock initialization
        // fails. Probe it directly so AppContainer's WSAEPROVIDERFAILEDINIT
        // result is recognized as network denial rather than a test-harness
        // panic.
        let mut data = [0_u64; 64];
        // SAFETY: the aligned buffer is larger than WSADATA and remains live
        // through WSAStartup's initialization call.
        let startup = unsafe { WSAStartup(0x0202, data.as_mut_ptr()) };
        if startup == 10107 {
            std::process::exit(91);
        }
        if startup != 0 {
            std::process::exit(93);
        }
        let endpoint = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        match std::net::TcpStream::connect_timeout(&endpoint, std::time::Duration::from_secs(2)) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => std::process::exit(91),
            Ok(_) => std::process::exit(92),
            Err(_) => {
                // SAFETY: WSAStartup succeeded above and this balances the
                // explicit initialization before the process exits.
                unsafe { WSACleanup() };
                std::process::exit(93)
            }
        }
    }

    fn verify_loopback_probe(sid: &str, workspace: &std::path::Path) -> io::Result<()> {
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, ResumeThread};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let image_directory = tempfile::tempdir()?;
        let image = image_directory.path().join("worker-probe.exe");
        std::fs::copy(std::env::current_exe()?, &image)?;
        let grant = Command::new(
            std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
                .join("System32")
                .join("icacls.exe"),
        )
        .arg(&image)
        .args(["/grant", &format!("*{sid}:R")])
        .output()?;
        if !grant.status.success() {
            return Err(io::Error::other(String::from_utf8_lossy(&grant.stderr).into_owned()));
        }
        let mut command: Vec<_> = format!("worker-probe --ignored --exact windows_worker::tests::loopback_probe_child -- probe_port_{port}")
            .encode_utf16().chain(Some(0)).collect();
        with_verified_image(sid, &image, workspace, Some(&mut command), |child, thread| {
            // SAFETY: `thread` is the suspended primary thread returned by CreateProcessW.
            if unsafe { ResumeThread(thread.as_raw_handle()) } != 1 {
                return Err(io::Error::other("could not resume loopback probe"));
            }
            // SAFETY: `child` is a live owned process handle returned by CreateProcessW.
            if unsafe { WaitForSingleObject(child.as_raw_handle(), 8000) } != WAIT_OBJECT_0 {
                return Err(io::Error::other("loopback probe did not exit"));
            }
            let mut code = 0;
            // SAFETY: `child` is live and `code` is writable exit-code storage.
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
        // SAFETY: profile strings are NUL-terminated UTF-16; `sid` is writable output storage.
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
        // SAFETY: CreateAppContainerProfile returned this owned SID on success.
        unsafe { FreeSid(sid) };
        let image = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe");
        let probe = workspace_sid(workspace.path()).and_then(|sid| {
            let before = probe_suspended_image(&sid, &image, workspace.path());
            if before.is_err() {
                return Err(io::Error::other("worker was rejected without a workspace ACL"));
            }
            verify_loopback_probe(&sid, workspace.path())?;
            let grant = Command::new(image.with_file_name("icacls.exe"))
                .arg(workspace.path())
                .args(["/grant", &format!("*{sid}:(OI)(CI)(RX)")])
                .output()?;
            if !grant.status.success() {
                return Err(io::Error::other(String::from_utf8_lossy(&grant.stderr).into_owned()));
            }
            let after = probe_suspended_image(&sid, &image, workspace.path());
            if !after.is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied) {
                return Err(io::Error::other("expected nested workspace ACL rejection"));
            }
            Ok(())
        });
        // SAFETY: `name` is NUL-terminated and identifies the disposable profile created above.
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
        // SAFETY: both handles are live; the job and child are owned by this test scope.
        let assigned =
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
        // SAFETY: `child` is a live process handle and the wait is bounded.
        let running = unsafe { WaitForSingleObject(child.as_raw_handle(), 100) } == WAIT_TIMEOUT;
        drop(job);
        // SAFETY: `child` remains live while the closed job is expected to terminate it.
        let stopped = unsafe { WaitForSingleObject(child.as_raw_handle(), 3000) } == WAIT_OBJECT_0;
        if !stopped {
            let _ = child.kill();
        }
        child.wait().unwrap();
        assert_ne!(assigned, 0);
        assert!(stopped);
        assert!(running);
    }

    #[test]
    fn appcontainer_worker_starts_and_exits_after_stdio_eof() {
        use std::io::Read;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::Security::{
            FreeSid,
            Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        };
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

        let workspace = tempfile::tempdir().expect("workspace directory");
        let name = profile_name(workspace.path()).expect("profile name");
        let mut profile_sid = ptr::null_mut();
        // SAFETY: `name` is NUL-terminated UTF-16 and `profile_sid` is writable output storage.
        let created = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                ptr::null(),
                0,
                &mut profile_sid,
            )
        };
        assert_eq!(created, 0, "cannot create worker profile: {created:#x}");
        // SAFETY: the successful profile creation returned this owned SID.
        unsafe { FreeSid(profile_sid) };
        struct ProfileCleanup(Vec<u16>);
        impl Drop for ProfileCleanup {
            fn drop(&mut self) {
                // SAFETY: this NUL-terminated name belongs to the profile
                // created by the test and remains allocated for this call.
                unsafe { DeleteAppContainerProfile(self.0.as_ptr()) };
            }
        }
        let _profile_cleanup = ProfileCleanup(name.clone());
        let sid = workspace_sid(workspace.path()).expect("worker SID");
        let mut worker = spawn_worker(
            &sid,
            workspace.path(),
            neurust::tool::worker::WorkspaceAccess::ReadOnly,
            workspace.path(),
            256 * 1024 * 1024,
            1,
        )
        .expect("start suspended and verified AppContainer worker");
        let workspace_fs = picogent_tools::tool::open_read_only_workspace_fs(workspace.path())
            .expect("open daemon-side workspace capability");
        let broker = worker
            .start_workspace_broker(workspace_fs)
            .expect("start workspace broker")
            .expect("worker workspace pipes");
        let WindowsWorkerProcess { process, job, stdin, stdout, stderr, .. } = worker;
        drop(stdin);
        // SAFETY: `process` remains a live owned process handle during this bounded wait.
        let stopped = unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) };
        if stopped != WAIT_OBJECT_0 {
            // SAFETY: `job` is the verified job that owns this worker tree.
            unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
            // SAFETY: the process handle remains owned until after this wait.
            unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) };
            let mut stdout = std::fs::File::from(stdout);
            let mut stderr = std::fs::File::from(stderr);
            let mut output = String::new();
            let mut errors = String::new();
            let _ = stdout.read_to_string(&mut output);
            let _ = stderr.read_to_string(&mut errors);
            panic!(
                "AppContainer worker did not stop after stdio EOF: {stopped}; {errors}\n{output}"
            );
        }
        let mut exit_code = 0;
        // SAFETY: the process has signalled exit and `exit_code` is writable output storage.
        let exit_code_read = unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut exit_code) };
        assert_ne!(exit_code_read, 0, "cannot read worker exit code");
        let mut stdout = std::fs::File::from(stdout);
        let mut stderr = std::fs::File::from(stderr);
        let mut output = String::new();
        let mut errors = String::new();
        stdout.read_to_string(&mut output).expect("read worker stdout");
        stderr.read_to_string(&mut errors).expect("read worker stderr");
        assert_eq!(exit_code, 0, "worker failed: {errors}\n{output}");
        drop(job);
        broker.join().expect("workspace broker thread").expect("workspace broker closes cleanly");
    }

    #[test]
    fn appcontainer_worker_rejects_nested_workspace_acl() {
        use windows_sys::Win32::Security::{
            FreeSid,
            Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        };

        let workspace = tempfile::tempdir().expect("workspace directory");
        let protected_file = workspace.path().join("private.txt");
        std::fs::write(&protected_file, b"private").expect("workspace file");
        let name = profile_name(workspace.path()).expect("profile name");
        let mut profile_sid = ptr::null_mut();
        // SAFETY: `name` is NUL-terminated UTF-16 and `profile_sid` is writable output storage.
        let created = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                ptr::null(),
                0,
                &mut profile_sid,
            )
        };
        assert_eq!(created, 0, "cannot create worker profile: {created:#x}");
        // SAFETY: the successful profile creation returned this owned SID.
        unsafe { FreeSid(profile_sid) };
        struct ProfileCleanup(Vec<u16>);
        impl Drop for ProfileCleanup {
            fn drop(&mut self) {
                // SAFETY: this test owns the profile identified by this name.
                unsafe { DeleteAppContainerProfile(self.0.as_ptr()) };
            }
        }
        let _profile_cleanup = ProfileCleanup(name);
        let sid = workspace_sid(workspace.path()).expect("worker SID");
        let grant = Command::new(
            std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
                .join("System32")
                .join("icacls.exe"),
        )
        .arg(&protected_file)
        .args(["/grant", &format!("*{sid}:R")])
        .output()
        .expect("grant nested workspace access");
        assert!(grant.status.success(), "{}", String::from_utf8_lossy(&grant.stderr));

        let error = match spawn_worker(
            &sid,
            workspace.path(),
            neurust::tool::worker::WorkspaceAccess::ReadOnly,
            workspace.path(),
            256 * 1024 * 1024,
            1,
        ) {
            Ok(worker) => {
                worker.terminate_and_reap().expect("stop unsafe worker");
                panic!("worker must reject a nested direct workspace ACL");
            }
            Err(error) => error,
        };

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("direct workspace access"));
    }

    #[test]
    fn appcontainer_worker_without_workspace_access_can_be_aborted() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::Security::{
            FreeSid,
            Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        };
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        let workspace = tempfile::tempdir().expect("workspace directory");
        let name = profile_name(workspace.path()).expect("profile name");
        let mut profile_sid = ptr::null_mut();
        // SAFETY: `name` is NUL-terminated UTF-16 and `profile_sid` is writable output storage.
        let created = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                ptr::null(),
                0,
                &mut profile_sid,
            )
        };
        assert_eq!(created, 0, "cannot create worker profile: {created:#x}");
        // SAFETY: the successful profile creation returned this owned SID.
        unsafe { FreeSid(profile_sid) };
        struct ProfileCleanup(Vec<u16>);
        impl Drop for ProfileCleanup {
            fn drop(&mut self) {
                // SAFETY: this test owns the profile identified by this name.
                unsafe { DeleteAppContainerProfile(self.0.as_ptr()) };
            }
        }
        let _profile_cleanup = ProfileCleanup(name);
        let sid = workspace_sid(workspace.path()).expect("worker SID");

        let worker = spawn_worker(
            &sid,
            workspace.path(),
            neurust::tool::worker::WorkspaceAccess::None,
            workspace.path(),
            256 * 1024 * 1024,
            1,
        )
        .expect("start worker without a workspace ACL grant");
        worker.abort().expect("signal worker job to stop");
        // SAFETY: worker.process is the live process handle owned by worker.
        let exit = unsafe { WaitForSingleObject(worker.process.as_raw_handle(), 5000) };
        assert_eq!(exit, WAIT_OBJECT_0, "worker did not stop after abort");
        drop(worker);
    }

    #[test]
    fn off_worker_starts_without_an_appcontainer_profile_and_keeps_job_limits() {
        let workspace = tempfile::tempdir().expect("workspace directory");
        let worker = spawn_worker_for_image(WindowsWorkerLaunch {
            sandbox_mode: WorkerSandboxMode::Off,
            image: std::env::current_exe().expect("test executable"),
            sid: String::new(),
            workspace: workspace.path().to_path_buf(),
            access: neurust::tool::worker::WorkspaceAccess::None,
            scratch: workspace.path().to_path_buf(),
            egress_broker: false,
            network_scope: Some(neurust::permission::NetworkScope::Unrestricted),
            entrypoint: WorkerEntrypoint::Standard,
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            workspace_isolation: WorkspaceIsolation::Brokered,
        })
        .expect("start an Off worker without registering an AppContainer profile");

        worker.terminate_and_reap().expect("terminate the job-limited worker");
    }

    #[test]
    fn appcontainer_network_capabilities_match_each_selected_scope() {
        use windows_sys::Win32::Security::{
            FreeSid,
            Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        };

        let workspace = tempfile::tempdir().expect("workspace directory");
        let name = profile_name(workspace.path()).expect("profile name");
        let mut profile_sid = ptr::null_mut();
        // SAFETY: `name` is NUL-terminated UTF-16 and `profile_sid` is writable output storage.
        let created = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                ptr::null(),
                0,
                &mut profile_sid,
            )
        };
        assert_eq!(created, 0, "cannot create worker profile: {created:#x}");
        // SAFETY: the successful profile creation returned this owned SID.
        unsafe { FreeSid(profile_sid) };
        struct ProfileCleanup(Vec<u16>);
        impl Drop for ProfileCleanup {
            fn drop(&mut self) {
                // SAFETY: this test owns the profile identified by this name.
                unsafe { DeleteAppContainerProfile(self.0.as_ptr()) };
            }
        }
        let _profile_cleanup = ProfileCleanup(name);
        let sid = workspace_sid(workspace.path()).expect("worker SID");
        let image = std::env::current_exe().expect("test executable");

        for scope in [
            neurust::permission::NetworkScope::BrokeredDestinations,
            neurust::permission::NetworkScope::DirectPublic,
            neurust::permission::NetworkScope::PrivateOnly,
            neurust::permission::NetworkScope::Unrestricted,
        ] {
            let worker = spawn_worker_for_image(WindowsWorkerLaunch {
                sandbox_mode: WorkerSandboxMode::AppContainer,
                image: image.clone(),
                sid: sid.clone(),
                workspace: workspace.path().to_path_buf(),
                access: neurust::tool::worker::WorkspaceAccess::None,
                scratch: workspace.path().to_path_buf(),
                egress_broker: false,
                network_scope: Some(scope),
                entrypoint: WorkerEntrypoint::Standard,
                memory_bytes: 256 * 1024 * 1024,
                process_count: 1,
                workspace_isolation: WorkspaceIsolation::Brokered,
            })
            .unwrap_or_else(|error| {
                panic!("AppContainer token did not match {scope:?} network scope: {error}")
            });
            worker.terminate_and_reap().expect("terminate and reap worker");
        }
    }

    #[test]
    fn appcontainer_direct_acl_profile_requires_and_uses_workspace_grant() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::Security::{
            FreeSid,
            Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        };
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        let workspace = tempfile::tempdir().expect("workspace directory");
        let name = profile_name(workspace.path()).expect("profile name");
        let mut profile_sid = ptr::null_mut();
        // SAFETY: `name` is NUL-terminated UTF-16 and `profile_sid` is writable output storage.
        let created = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                name.as_ptr(),
                name.as_ptr(),
                ptr::null(),
                0,
                &mut profile_sid,
            )
        };
        assert_eq!(created, 0, "cannot create worker profile: {created:#x}");
        // SAFETY: the successful profile creation returned this owned SID.
        unsafe { FreeSid(profile_sid) };
        struct ProfileCleanup(Vec<u16>);
        impl Drop for ProfileCleanup {
            fn drop(&mut self) {
                // SAFETY: this test owns the profile identified by this name.
                unsafe { DeleteAppContainerProfile(self.0.as_ptr()) };
            }
        }
        let _profile_cleanup = ProfileCleanup(name);
        let sid = workspace_sid(workspace.path()).expect("worker SID");
        let icacls = std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
            .join("System32")
            .join("icacls.exe");
        let grant = Command::new(icacls)
            .arg(workspace.path())
            .args(["/grant", &format!("*{sid}:(OI)(CI)M")])
            .output()
            .expect("grant workspace access to the test AppContainer");
        assert!(grant.status.success(), "{}", String::from_utf8_lossy(&grant.stderr));

        let mut worker = spawn_worker_for_image(WindowsWorkerLaunch {
            sandbox_mode: WorkerSandboxMode::AppContainer,
            image: std::env::current_exe().expect("test executable"),
            sid,
            workspace: workspace.path().to_path_buf(),
            access: neurust::tool::worker::WorkspaceAccess::ReadWrite,
            scratch: workspace.path().to_path_buf(),
            egress_broker: false,
            network_scope: None,
            entrypoint: WorkerEntrypoint::Standard,
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            workspace_isolation: WorkspaceIsolation::DirectAcl,
        })
        .expect("start worker under the explicitly granted degraded profile");
        drop(worker.stdin.take());
        // SAFETY: the worker owns this live process handle while waiting for the child to exit.
        if unsafe { WaitForSingleObject(worker.process.as_raw_handle(), 5000) } != WAIT_OBJECT_0 {
            worker.terminate_and_reap().expect("terminate and reap worker");
            panic!("worker did not stop after stdin closed");
        }
        drop(worker);
    }
}
