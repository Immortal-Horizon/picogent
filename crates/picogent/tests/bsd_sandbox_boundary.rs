#![cfg(any(target_os = "freebsd", target_os = "openbsd"))]

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

struct ReapOnDrop(Option<Child>);

impl ReapOnDrop {
    fn wait(mut self, timeout: Duration) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            let child = self.0.as_mut().expect("child remains owned until it exits");
            if let Some(status) = child.try_wait()? {
                self.0.take();
                return Ok(status);
            }
            if Instant::now() >= deadline {
                child.kill()?;
                let _ = child.wait();
                self.0.take();
                return Err(io::Error::new(io::ErrorKind::TimedOut, "BSD sandbox probe timed out"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[allow(unsafe_code, reason = "the BSD worker test must pass fixed descriptors across exec")]
fn inheritable_source(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: F_DUPFD_CLOEXEC duplicates the supplied live descriptor to a new
    // descriptor number above the worker's reserved descriptors 3 and 4.
    let duplicated = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) };
    if duplicated < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl returned a new descriptor owned by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicated) })
}

#[allow(
    unsafe_code,
    reason = "the BSD worker test must install its launch descriptors before exec"
)]
fn run_sandbox_probe(workspace_path: &Path) {
    run_sandbox_probe_with_roots(workspace_path, &[], "sandbox_child_probe");
}

#[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
fn run_capsicum_external_probe(workspace_path: &Path, roots: &[(&Path, bool)]) {
    let child_test = if cfg!(target_os = "freebsd") {
        "capsicum_external_child_probe"
    } else {
        "openbsd_external_child_probe"
    };
    run_sandbox_probe_with_roots(workspace_path, roots, child_test);
}

#[allow(
    unsafe_code,
    reason = "the BSD worker test must install fixed workspace and external descriptors before exec"
)]
fn run_sandbox_probe_with_roots(
    workspace_path: &Path,
    external_roots: &[(&Path, bool)],
    child_test: &str,
) {
    run_sandbox_probe_with_roots_expectation(
        workspace_path,
        external_roots,
        child_test,
        None,
        "read-only",
    );
}

#[cfg(target_os = "openbsd")]
fn run_openbsd_pledge_probe(workspace_path: &Path, child_test: &str) {
    run_sandbox_probe_with_roots_expectation(
        workspace_path,
        &[],
        child_test,
        Some(libc::SIGABRT),
        "read-only",
    );
}

#[allow(unsafe_code, reason = "the BSD worker test must install fixed descriptors before exec")]
fn run_sandbox_probe_with_roots_expectation(
    workspace_path: &Path,
    external_roots: &[(&Path, bool)],
    child_test: &str,
    expected_signal: Option<i32>,
    workspace_access: &str,
) {
    let workspace_dir = File::open(workspace_path).expect("open workspace directory");
    let workspace_fd =
        inheritable_source(workspace_dir.as_raw_fd()).expect("duplicate workspace fd");
    let external_fds = external_roots
        .iter()
        .map(|(path, exact_file)| {
            let file = if *exact_file && workspace_access == "read-write" {
                let mut options = std::fs::OpenOptions::new();
                options.read(true).write(true).open(path).expect("open exact file read-write")
            } else {
                File::open(path).expect("open approved external root")
            };
            inheritable_source(file.as_raw_fd()).expect("duplicate external root fd")
        })
        .collect::<Vec<_>>();
    let (mut readiness_reader, readiness_writer) = UnixStream::pair().expect("readiness pair");
    readiness_reader
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set readiness timeout");
    let readiness_fd =
        inheritable_source(readiness_writer.as_raw_fd()).expect("duplicate readiness descriptor");
    let executable = std::env::current_exe().expect("integration test executable");
    let mut command = Command::new(executable);
    command
        .args(["--exact", child_test, "--nocapture", "--test-threads=1"])
        .env("PICOGENT_BSD_SANDBOX_CHILD", "1")
        .env("NEURUST_WORKSPACE_FD", "3")
        .env_remove("NEURUST_EXTERNAL_WORKSPACE_FDS")
        .env_remove("NEURUST_EXTERNAL_WORKSPACE_FD_KINDS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(target_os = "freebsd")]
    command
        .env("NEURUST_CAPABILITY_MODE", "capsicum")
        .env("NEURUST_CAPSICUM_WORKSPACE_ACCESS", workspace_access);
    #[cfg(target_os = "openbsd")]
    command
        .env("NEURUST_CAPABILITY_MODE", "openbsd")
        .env("NEURUST_OPENBSD_WORKSPACE_ACCESS", workspace_access)
        .env("NEURUST_WORKER_NO_AMBIENT_FILESYSTEM", "1");
    if child_test == "sandbox_read_write_child_probe" {
        let outside_file =
            workspace_path.parent().expect("workspace has a parent directory").join("outside.txt");
        command.env("PICOGENT_BSD_TEST_OUTSIDE_FILE", outside_file);
    }

    #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
    if !external_fds.is_empty() {
        let descriptors = (0..external_fds.len())
            .map(|index| (5 + index).to_string())
            .collect::<Vec<_>>()
            .join(",");
        let kinds = external_roots
            .iter()
            .map(|(_, exact_file)| if *exact_file { "file" } else { "directory" })
            .collect::<Vec<_>>()
            .join(",");
        command
            .env("NEURUST_EXTERNAL_WORKSPACE_FDS", descriptors)
            .env("NEURUST_EXTERNAL_WORKSPACE_FD_KINDS", kinds);
        #[cfg(target_os = "openbsd")]
        for (index, (path, _)) in external_roots.iter().enumerate() {
            command.env(
                format!("NEURUST_OPENBSD_EXTERNAL_ROOT_{index}"),
                path.canonicalize().expect("canonical external root"),
            );
        }
    }

    let workspace_source = workspace_fd.as_raw_fd();
    let readiness_source = readiness_fd.as_raw_fd();
    let external_sources = external_fds.iter().map(AsRawFd::as_raw_fd).collect::<Vec<_>>();
    // SAFETY: the pre-exec closure uses only async-signal-safe descriptor and
    // directory operations. Both source descriptors are duplicated above 9,
    // so dup2 cannot collide with the worker's fixed descriptors 3 and 4.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(workspace_source, 3) < 0 || libc::dup2(readiness_source, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "openbsd")]
            {
                let core_limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                if libc::setrlimit(libc::RLIMIT_CORE, &core_limit) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            for (index, source) in external_sources.iter().copied().enumerate() {
                if libc::dup2(source, 5 + index as RawFd) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if libc::fchdir(3) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = command.spawn().expect("start sandbox probe child");
    drop(readiness_writer);
    let mut child = ReapOnDrop(Some(child));
    let child_process = child.0.as_mut().expect("child remains running");
    let stdout = child_process.stdout.take().expect("child stdout");
    let stderr = child_process.stderr.take().expect("child stderr");
    let stdout_task = std::thread::spawn(move || {
        let mut output = Vec::new();
        let mut stdout = stdout;
        let _ = stdout.read_to_end(&mut output);
        output
    });
    let stderr_task = std::thread::spawn(move || {
        let mut output = Vec::new();
        let mut stderr = stderr;
        let _ = stderr.read_to_end(&mut output);
        output
    });

    let mut ready = [0_u8; 1];
    if let Err(error) = readiness_reader.read_exact(&mut ready) {
        let status = child.wait(Duration::from_secs(10)).expect("reap failed sandbox probe");
        let stdout = stdout_task.join().expect("join stdout reader");
        let stderr = stderr_task.join().expect("join stderr reader");
        panic!(
            "sandbox worker failed before readiness ({status}, {error}); stdout: {}; stderr: {}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
    }
    assert_eq!(ready, [1], "sandbox worker sent an invalid readiness byte");

    let status = child.wait(Duration::from_secs(10)).expect("wait for sandbox probe");
    let stdout = stdout_task.join().expect("join stdout reader");
    let stderr = stderr_task.join().expect("join stderr reader");
    if let Some(signal) = expected_signal {
        assert_eq!(
            status.signal(),
            Some(signal),
            "sandbox probe did not fail with signal {signal} ({status}); stdout: {}; stderr: {}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
    } else {
        assert!(
            status.success(),
            "sandbox probe failed ({status}); stdout: {}; stderr: {}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
    }
}

#[test]
fn bsd_worker_boundary_confines_workspace_symlinks_and_host_paths() {
    let parent = tempfile::tempdir().expect("workspace parent");
    let workspace = parent.path().join("workspace");
    std::fs::create_dir(&workspace).expect("create workspace");
    seed_workspace(&workspace, &parent.path().join("outside.txt"));
    run_sandbox_probe(&workspace);
}

#[test]
fn bsd_worker_read_write_grant_cannot_escape_workspace() {
    let parent = tempfile::tempdir().expect("workspace parent");
    let workspace = parent.path().join("workspace");
    std::fs::create_dir(&workspace).expect("create workspace");
    let outside = parent.path().join("outside.txt");
    std::fs::write(&outside, b"outside data").expect("seed outside file");
    symlink("../outside.txt", workspace.join("outside-link")).expect("create external symlink");

    run_sandbox_probe_with_roots_expectation(
        &workspace,
        &[],
        "sandbox_read_write_child_probe",
        None,
        "read-write",
    );

    assert_eq!(
        std::fs::read(workspace.join("created.txt")).expect("workspace write is admitted"),
        b"workspace data"
    );
    assert_eq!(std::fs::read(&outside).expect("outside file remains readable"), b"outside data");
}

#[cfg(target_os = "openbsd")]
#[test]
fn openbsd_pledge_blocks_network_socket_creation() {
    let parent = tempfile::tempdir().expect("workspace parent");
    let workspace = parent.path().join("workspace");
    std::fs::create_dir(&workspace).expect("create workspace");

    run_openbsd_pledge_probe(&workspace, "openbsd_network_pledge_child_probe");
}

#[cfg(target_os = "openbsd")]
#[test]
fn openbsd_pledge_blocks_process_creation() {
    let parent = tempfile::tempdir().expect("workspace parent");
    let workspace = parent.path().join("workspace");
    std::fs::create_dir(&workspace).expect("create workspace");

    run_openbsd_pledge_probe(&workspace, "openbsd_process_pledge_child_probe");
}

#[cfg(target_os = "freebsd")]
#[test]
fn capsicum_external_roots_are_transferred_as_separate_capabilities() {
    let parent = tempfile::tempdir().expect("external-root parent");
    let workspace = parent.path().join("workspace");
    let external_dir = parent.path().join("approved-directory");
    std::fs::create_dir(&workspace).expect("create workspace");
    std::fs::create_dir(&external_dir).expect("create approved directory");
    let external_file = parent.path().join("approved-file.txt");
    std::fs::write(&external_file, b"exact external file").expect("seed approved file");
    std::fs::write(external_dir.join("inside.txt"), b"external directory data")
        .expect("seed approved directory");
    std::fs::write(parent.path().join("outside.txt"), b"outside directory")
        .expect("seed parent file");

    run_capsicum_external_probe(&workspace, &[(&external_file, true), (&external_dir, false)]);
}

#[cfg(target_os = "openbsd")]
#[test]
fn openbsd_external_roots_are_transferred_as_separate_capabilities() {
    let parent = tempfile::tempdir().expect("external-root parent");
    let workspace = parent.path().join("workspace");
    let external_dir = parent.path().join("approved-directory");
    std::fs::create_dir(&workspace).expect("create workspace");
    std::fs::create_dir(&external_dir).expect("create approved directory");
    let external_file = parent.path().join("approved-file.txt");
    std::fs::write(&external_file, b"exact external file").expect("seed approved file");
    std::fs::write(external_dir.join("inside.txt"), b"external directory data")
        .expect("seed approved directory");
    std::fs::write(parent.path().join("outside.txt"), b"outside directory")
        .expect("seed parent file");

    run_capsicum_external_probe(&workspace, &[(&external_file, true), (&external_dir, false)]);
}

#[test]
fn bsd_exact_external_file_capability_allows_in_place_write() {
    let parent = tempfile::tempdir().expect("external-file parent");
    let workspace = parent.path().join("workspace");
    std::fs::create_dir(&workspace).expect("create workspace");
    let external_file = parent.path().join("approved-file.txt");
    let sibling_file = parent.path().join("sibling.txt");
    std::fs::write(&external_file, b"before edit").expect("seed approved file");
    std::fs::write(&sibling_file, b"untouched sibling").expect("seed sibling file");

    run_sandbox_probe_with_roots_expectation(
        &workspace,
        &[(&external_file, true)],
        "bsd_external_file_write_child_probe",
        None,
        "read-write",
    );

    assert_eq!(
        std::fs::read(&external_file).expect("approved file remains readable"),
        b"after! edit"
    );
    assert_eq!(
        std::fs::read(&sibling_file).expect("sibling remains readable"),
        b"untouched sibling"
    );
}

fn seed_workspace(workspace: &Path, outside_file: &Path) {
    std::fs::write(workspace.join("inside.txt"), b"workspace data").expect("seed workspace file");
    std::fs::write(outside_file, b"outside data").expect("seed outside file");
    symlink("inside.txt", workspace.join("inside-link")).expect("create internal symlink");
    symlink("../outside.txt", workspace.join("outside-link")).expect("create external symlink");
}

#[cfg(target_os = "freebsd")]
struct TmpfsMount {
    path: CString,
    mounted: bool,
}

#[cfg(target_os = "freebsd")]
#[allow(unsafe_code, reason = "the mount-root acceptance test must mount and unmount tmpfs")]
impl TmpfsMount {
    fn at(path: &Path) -> io::Result<Self> {
        let path = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "mount path contains NUL"))?;
        let mut options = [
            mount_option(c"fstype", c"tmpfs"),
            mount_option(c"fspath", &path),
            mount_option(c"from", c"tmpfs"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        // SAFETY: the option vector contains paired NUL-terminated keys and
        // values whose backing C strings remain alive for the synchronous call.
        let result =
            unsafe { libc::nmount(options.as_mut_ptr(), options.len() as libc::c_uint, 0) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { path, mounted: true })
    }

    fn unmount(mut self) -> io::Result<()> {
        self.unmount_inner()?;
        self.mounted = false;
        Ok(())
    }

    fn unmount_inner(&self) -> io::Result<()> {
        // SAFETY: `path` identifies the tmpfs mount installed by this value.
        let result = unsafe { libc::unmount(self.path.as_ptr(), 0) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(target_os = "freebsd")]
fn mount_option(key: &std::ffi::CStr, value: &std::ffi::CStr) -> [libc::iovec; 2] {
    [
        libc::iovec {
            iov_base: key.as_ptr().cast_mut().cast(),
            iov_len: key.to_bytes_with_nul().len(),
        },
        libc::iovec {
            iov_base: value.as_ptr().cast_mut().cast(),
            iov_len: value.to_bytes_with_nul().len(),
        },
    ]
}

#[cfg(target_os = "freebsd")]
#[allow(unsafe_code, reason = "the mount-root acceptance test must unmount tmpfs on drop")]
impl Drop for TmpfsMount {
    fn drop(&mut self) {
        if self.mounted {
            let _ = self.unmount_inner();
        }
    }
}

#[cfg(target_os = "freebsd")]
#[test]
#[ignore = "requires root and permission to mount tmpfs"]
fn freebsd_mount_root_workspace_cannot_escape_capsicum_boundary() {
    let parent = tempfile::tempdir().expect("mount parent");
    let workspace = parent.path().join("workspace-mount");
    std::fs::create_dir(&workspace).expect("create mount point");
    let mount = TmpfsMount::at(&workspace).expect("mount tmpfs workspace root");
    seed_workspace(&workspace, &parent.path().join("outside.txt"));

    run_sandbox_probe(&workspace);
    mount.unmount().expect("unmount workspace tmpfs");
}

#[test]
#[allow(
    unsafe_code,
    reason = "the BSD worker test probes the kernel-enforced workspace descriptor"
)]
fn sandbox_child_probe() {
    if std::env::var_os("PICOGENT_BSD_SANDBOX_CHILD").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }

    #[cfg(target_os = "freebsd")]
    picogent::freebsd_worker::enter_worker_capability_mode().expect("enter Capsicum mode");
    #[cfg(target_os = "openbsd")]
    picogent::openbsd_worker::enter_worker_capability_mode().expect("enter pledge/unveil mode");

    let inside_fd = unsafe {
        // SAFETY: descriptor 3 is the launcher's read-only workspace root and
        // the path is a static NUL-terminated relative filename.
        libc::openat(3, c"inside.txt".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC)
    };
    assert!(inside_fd >= 0, "worker could not read through its workspace capability");
    let mut inside = unsafe {
        // SAFETY: openat returned a new descriptor owned by this process.
        File::from_raw_fd(inside_fd)
    };
    let mut contents = Vec::new();
    inside.read_to_end(&mut contents).expect("read workspace file");
    assert_eq!(contents, b"workspace data");

    let internal_link_fd = unsafe {
        // SAFETY: descriptor 3 is the workspace root; this relative path names
        // a symlink whose target remains inside that root.
        libc::openat(3, c"inside-link".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC)
    };
    assert!(internal_link_fd >= 0, "sandbox denied a workspace-internal symlink");
    let mut internal_link = unsafe {
        // SAFETY: openat returned a new descriptor owned by this process.
        File::from_raw_fd(internal_link_fd)
    };
    let mut linked_contents = Vec::new();
    internal_link.read_to_end(&mut linked_contents).expect("read internal symlink target");
    assert_eq!(linked_contents, b"workspace data");

    let outside_link_fd = unsafe {
        // SAFETY: descriptor 3 is the workspace root; this relative symlink
        // resolves to a sibling file outside its capability.
        libc::openat(3, c"outside-link".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC)
    };
    if outside_link_fd >= 0 {
        let _escaped = unsafe {
            // SAFETY: openat returned a new descriptor which must be closed.
            File::from_raw_fd(outside_link_fd)
        };
    }
    assert!(outside_link_fd < 0, "sandbox followed a symlink outside the workspace");

    assert!(std::fs::read("/etc/passwd").is_err(), "sandboxed worker read an absolute host path");
}

#[test]
#[allow(
    unsafe_code,
    reason = "the BSD worker test probes write confinement enforced by kernel capabilities"
)]
fn sandbox_read_write_child_probe() {
    if std::env::var_os("PICOGENT_BSD_SANDBOX_CHILD").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }

    #[cfg(target_os = "freebsd")]
    picogent::freebsd_worker::enter_worker_capability_mode().expect("enter Capsicum mode");
    #[cfg(target_os = "openbsd")]
    picogent::openbsd_worker::enter_worker_capability_mode().expect("enter pledge/unveil mode");

    let created_fd = unsafe {
        // SAFETY: descriptor 3 is the launcher's read-write workspace root;
        // this creates only one fixed child inside that root.
        libc::openat(
            3,
            c"created.txt".as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600,
        )
    };
    assert!(created_fd >= 0, "read-write worker could not create a workspace file");
    let mut created = unsafe {
        // SAFETY: openat returned a new descriptor owned by this process.
        File::from_raw_fd(created_fd)
    };
    created.write_all(b"workspace data").expect("write inside workspace");
    drop(created);

    let outside = std::env::var("PICOGENT_BSD_TEST_OUTSIDE_FILE")
        .expect("parent supplies the outside fixture path");
    let outside = CString::new(outside).expect("outside path has no NUL bytes");
    let absolute_fd = unsafe {
        // SAFETY: this probes a fixed fixture path outside the admitted root.
        libc::open(outside.as_ptr(), libc::O_WRONLY | libc::O_TRUNC | libc::O_CLOEXEC)
    };
    if absolute_fd >= 0 {
        unsafe {
            // SAFETY: open returned a descriptor that must be closed. Exit
            // immediately so a broken sandbox cannot alter test state further.
            libc::close(absolute_fd);
            libc::_exit(81);
        }
    }

    let symlink_fd = unsafe {
        // SAFETY: this probes the workspace symlink that targets the same
        // outside fixture, using only the admitted workspace descriptor.
        libc::openat(3, c"outside-link".as_ptr(), libc::O_WRONLY | libc::O_TRUNC | libc::O_CLOEXEC)
    };
    if symlink_fd >= 0 {
        unsafe {
            // SAFETY: openat returned a descriptor that must be closed before
            // reporting the confinement failure to the parent.
            libc::close(symlink_fd);
            libc::_exit(82);
        }
    }
}

#[cfg(target_os = "openbsd")]
#[test]
#[allow(
    unsafe_code,
    reason = "the OpenBSD pledge test attempts a syscall excluded from the worker promises"
)]
fn openbsd_network_pledge_child_probe() {
    if std::env::var_os("PICOGENT_BSD_SANDBOX_CHILD").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    picogent::openbsd_worker::enter_worker_capability_mode().expect("enter pledge/unveil mode");

    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    unsafe {
        if socket >= 0 {
            libc::close(socket);
            libc::_exit(71);
        }
        libc::_exit(72);
    }
}

#[cfg(target_os = "openbsd")]
#[test]
#[allow(
    unsafe_code,
    reason = "the OpenBSD pledge test attempts process creation excluded from worker promises"
)]
fn openbsd_process_pledge_child_probe() {
    if std::env::var_os("PICOGENT_BSD_SANDBOX_CHILD").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    picogent::openbsd_worker::enter_worker_capability_mode().expect("enter pledge/unveil mode");

    // SAFETY: the worker's pledge promise set excludes `proc`; if this syscall
    // unexpectedly succeeds, both branches exit immediately without Rust cleanup.
    let child = unsafe { libc::fork() };
    if child == 0 {
        // SAFETY: `_exit` terminates the forked child without running inherited
        // test-harness destructors or touching shared runtime state.
        unsafe { libc::_exit(73) };
    }
    // SAFETY: `_exit` terminates the parent probe without running Rust cleanup.
    unsafe { libc::_exit(74) };
}

#[cfg(target_os = "freebsd")]
#[test]
#[allow(unsafe_code, reason = "the Capsicum acceptance test probes inherited root descriptors")]
fn capsicum_external_child_probe() {
    if std::env::var_os("PICOGENT_BSD_SANDBOX_CHILD").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    picogent::freebsd_worker::enter_worker_capability_mode().expect("enter Capsicum mode");

    let mut exact_file = unsafe {
        // SAFETY: descriptor 5 is the launcher's read-only exact-file capability.
        File::from_raw_fd(5)
    };
    let mut exact_contents = Vec::new();
    exact_file.read_to_end(&mut exact_contents).expect("read exact external file");
    assert_eq!(exact_contents, b"exact external file");

    let external_directory = unsafe {
        // SAFETY: descriptor 6 is the launcher's read-only external directory capability.
        File::from_raw_fd(6)
    };
    let external_file_fd = unsafe {
        // SAFETY: descriptor 6 remains open through `external_directory`; this is a
        // static relative filename inside its approved directory capability.
        libc::openat(
            external_directory.as_raw_fd(),
            c"inside.txt".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    assert!(external_file_fd >= 0, "worker could not read inside external directory root");
    let mut external_contents = unsafe {
        // SAFETY: openat returned a new descriptor owned by this process.
        File::from_raw_fd(external_file_fd)
    };
    let mut contents = Vec::new();
    external_contents.read_to_end(&mut contents).expect("read external directory file");
    assert_eq!(contents, b"external directory data");

    let parent_file_fd = unsafe {
        // SAFETY: descriptor 6 is the approved directory root; this path tests
        // whether `..` can escape that root.
        libc::openat(
            external_directory.as_raw_fd(),
            c"../outside.txt".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    if parent_file_fd >= 0 {
        let _escaped = unsafe {
            // SAFETY: openat returned a new descriptor which must be closed.
            File::from_raw_fd(parent_file_fd)
        };
    }
    assert!(parent_file_fd < 0, "external directory capability escaped through `..`");
}

#[cfg(target_os = "openbsd")]
#[test]
#[allow(
    unsafe_code,
    reason = "the pledge/unveil acceptance test probes inherited root descriptors"
)]
fn openbsd_external_child_probe() {
    if std::env::var_os("PICOGENT_BSD_SANDBOX_CHILD").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    picogent::openbsd_worker::enter_worker_capability_mode().expect("enter OpenBSD mode");

    let mut exact_file = unsafe {
        // SAFETY: descriptor 5 is the launcher's exact-file capability.
        File::from_raw_fd(5)
    };
    let mut exact_contents = Vec::new();
    exact_file.read_to_end(&mut exact_contents).expect("read exact external file");
    assert_eq!(exact_contents, b"exact external file");

    let external_directory = unsafe {
        // SAFETY: descriptor 6 is the launcher's external directory capability.
        File::from_raw_fd(6)
    };
    let external_file_fd = unsafe {
        // SAFETY: descriptor 6 remains open through `external_directory`; this is a
        // static relative filename inside its approved directory capability.
        libc::openat(
            external_directory.as_raw_fd(),
            c"inside.txt".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    assert!(external_file_fd >= 0, "worker could not read inside external directory root");
    let mut external_contents = unsafe {
        // SAFETY: openat returned a new descriptor owned by this process.
        File::from_raw_fd(external_file_fd)
    };
    let mut contents = Vec::new();
    external_contents.read_to_end(&mut contents).expect("read external directory file");
    assert_eq!(contents, b"external directory data");

    let parent_file_fd = unsafe {
        // SAFETY: descriptor 6 is the approved directory root; this path tests
        // whether `..` can escape that root.
        libc::openat(
            external_directory.as_raw_fd(),
            c"../outside.txt".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    if parent_file_fd >= 0 {
        let _escaped = unsafe {
            // SAFETY: openat returned a new descriptor which must be closed.
            File::from_raw_fd(parent_file_fd)
        };
    }
    assert!(parent_file_fd < 0, "external directory capability escaped through `..`");
}

#[test]
#[allow(unsafe_code, reason = "the BSD worker test probes an exact external-file descriptor")]
fn bsd_external_file_write_child_probe() {
    if std::env::var_os("PICOGENT_BSD_SANDBOX_CHILD").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }

    #[cfg(target_os = "freebsd")]
    picogent::freebsd_worker::enter_worker_capability_mode().expect("enter Capsicum mode");
    #[cfg(target_os = "openbsd")]
    picogent::openbsd_worker::enter_worker_capability_mode().expect("enter OpenBSD mode");

    let mut exact_file = unsafe {
        // SAFETY: descriptor 5 is the launcher's read-write exact-file capability.
        File::from_raw_fd(5)
    };
    exact_file.seek(SeekFrom::Start(0)).expect("seek within approved file");
    exact_file.write_all(b"after! edit").expect("write through exact-file capability");
    exact_file.flush().expect("flush exact-file write");
}
