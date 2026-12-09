#![cfg(any(target_os = "freebsd", target_os = "openbsd"))]

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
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
    let workspace_dir = File::open(workspace_path).expect("open workspace directory");
    let workspace_fd =
        inheritable_source(workspace_dir.as_raw_fd()).expect("duplicate workspace fd");
    let (mut readiness_reader, readiness_writer) = UnixStream::pair().expect("readiness pair");
    readiness_reader
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set readiness timeout");
    let readiness_fd =
        inheritable_source(readiness_writer.as_raw_fd()).expect("duplicate readiness descriptor");
    let executable = std::env::current_exe().expect("integration test executable");
    let mut command = Command::new(executable);
    command
        .args(["--exact", "sandbox_child_probe", "--nocapture", "--test-threads=1"])
        .env("PICOGENT_BSD_SANDBOX_CHILD", "1")
        .env("NEURUST_WORKSPACE_FD", "3")
        .env_remove("NEURUST_EXTERNAL_WORKSPACE_FDS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(target_os = "freebsd")]
    command
        .env("NEURUST_CAPABILITY_MODE", "capsicum")
        .env("NEURUST_CAPSICUM_WORKSPACE_ACCESS", "read-only");
    #[cfg(target_os = "openbsd")]
    command
        .env("NEURUST_CAPABILITY_MODE", "openbsd")
        .env("NEURUST_OPENBSD_WORKSPACE_ACCESS", "read-only")
        .env("NEURUST_WORKER_NO_AMBIENT_FILESYSTEM", "1");

    let workspace_source = workspace_fd.as_raw_fd();
    let readiness_source = readiness_fd.as_raw_fd();
    // SAFETY: the pre-exec closure uses only async-signal-safe descriptor and
    // directory operations. Both source descriptors are duplicated above 9,
    // so dup2 cannot collide with the worker's fixed descriptors 3 and 4.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(workspace_source, 3) < 0 || libc::dup2(readiness_source, 4) < 0 {
                return Err(io::Error::last_os_error());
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
    assert!(
        status.success(),
        "sandbox probe failed ({status}); stdout: {}; stderr: {}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
}

#[test]
fn bsd_worker_boundary_confines_workspace_symlinks_and_host_paths() {
    let parent = tempfile::tempdir().expect("workspace parent");
    let workspace = parent.path().join("workspace");
    std::fs::create_dir(&workspace).expect("create workspace");
    seed_workspace(&workspace, &parent.path().join("outside.txt"));
    run_sandbox_probe(&workspace);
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
