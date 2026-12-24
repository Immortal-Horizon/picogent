use std::path::PathBuf;

/// Host setup required by workers launched in Bubblewrap's private network
/// namespace. The only interface enabled here is namespace-local loopback for
/// the daemon's broker proxy; workers still have no direct network route.
#[cfg(target_os = "linux")]
pub struct LinuxWorkerRuntimeHost;

#[cfg(target_os = "linux")]
impl picogent_tools::worker_runtime::WorkerRuntimeHost for LinuxWorkerRuntimeHost {
    fn prepare_broker_network(&self) -> Result<(), String> {
        if std::env::var_os("PICOGENT_SANDBOX_MODE").as_deref() == Some(std::ffi::OsStr::new("off"))
        {
            return Ok(());
        }
        enable_worker_loopback()
    }

    fn worker_workspace_root(&self) -> Option<PathBuf> {
        Some(
            std::env::var_os("NEURUST_WORKSPACE_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/workspace")),
        )
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn enable_worker_loopback() -> Result<(), String> {
    // SAFETY: this opens a datagram socket solely for namespace-local ioctl;
    // the returned descriptor is checked and closed on all result paths.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err("cannot open a socket to configure sandbox loopback".into());
    }
    let result = (|| {
        // SAFETY: an all-zero `ifreq` is initialized before its name and flags
        // are populated for the interface ioctls below.
        let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
        let interface = c"lo";
        // SAFETY: `ifr_name` is a fixed-size array large enough for this
        // static NUL-terminated interface name; the ranges do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(
                interface.as_ptr(),
                request.ifr_name.as_mut_ptr(),
                interface.to_bytes_with_nul().len(),
            );
        }
        // SAFETY: `request` is an initialized `ifreq`; ioctl writes the
        // interface flags into that live value for the duration of this call.
        if unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut request) } < 0 {
            return Err("cannot inspect sandbox loopback interface".into());
        }
        // SAFETY: successful SIOCGIFFLAGS initialized the flags union field,
        // which we update and pass back to SIOCSIFFLAGS.
        unsafe {
            request.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        }
        // SAFETY: the request contains the interface name and initialized
        // flags and remains valid for the duration of the ioctl.
        if unsafe { libc::ioctl(fd, libc::SIOCSIFFLAGS, &request) } < 0 {
            return Err("cannot enable sandbox loopback interface".into());
        }
        Ok(())
    })();
    // SAFETY: `fd` is the live descriptor returned above and this is its
    // single close site, reached regardless of the ioctl result.
    unsafe { libc::close(fd) };
    result
}
