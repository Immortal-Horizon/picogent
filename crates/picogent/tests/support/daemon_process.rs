use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Owns a test daemon process and stops it before the test's isolated state is removed.
pub struct DaemonProcess {
    binary: PathBuf,
    cwd: PathBuf,
    environment: Vec<(OsString, OsString)>,
    child: Option<Child>,
}

impl DaemonProcess {
    pub fn start(
        binary: impl Into<PathBuf>,
        cwd: impl Into<PathBuf>,
        environment: Vec<(OsString, OsString)>,
    ) -> Result<Self, String> {
        let mut process = Self { binary: binary.into(), cwd: cwd.into(), environment, child: None };
        let mut command = process.command(&["__daemon"]);
        isolate_process_tree(&mut command);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        process.child =
            Some(command.spawn().map_err(|error| format!("cannot start test daemon: {error}"))?);
        process.wait_until_ready()?;
        Ok(process)
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.binary);
        command.args(args).current_dir(&self.cwd);
        for (key, value) in &self.environment {
            command.env(key, value);
        }
        command
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GEMINI_API_KEY");
        command
    }

    fn wait_until_ready(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(child) = self.child.as_mut()
                && let Some(status) = child
                    .try_wait()
                    .map_err(|error| format!("cannot inspect test daemon: {error}"))?
            {
                return Err(format!("test daemon exited before becoming ready: {status}"));
            }

            if self
                .control_command(&["daemon-status"], Duration::from_secs(1))
                .is_ok_and(|status| status.is_some_and(|status| status.success()))
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("test daemon did not become ready within 10 seconds".to_string());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Requests normal shutdown, then kills and reaps the owned process if it stalls.
    pub fn shutdown(&mut self) {
        if self.child.is_none() {
            return;
        }
        let exited = match self.child.as_mut().expect("checked above").try_wait() {
            Ok(status) => status.is_some(),
            Err(error) => {
                eprintln!("cannot inspect test daemon before shutdown: {error}");
                false
            }
        };
        if exited {
            if let Some(mut child) = self.child.take() {
                let _ = child.wait();
            }
            return;
        }

        match self.control_command(&["daemon-stop"], Duration::from_secs(1)) {
            Ok(Some(status)) if !status.success() => {
                eprintln!("test daemon refused shutdown: {status}");
            }
            Ok(None) => eprintln!("test daemon stop request timed out"),
            Err(error) => eprintln!("cannot request test daemon shutdown: {error}"),
            Ok(Some(_)) => {}
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status =
                self.child.as_mut().expect("test daemon remains owned until shutdown").try_wait();
            match status {
                Ok(Some(_)) => {
                    if let Some(mut child) = self.child.take() {
                        let _ = child.wait();
                    }
                    return;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Ok(None) => break,
                Err(error) => {
                    eprintln!("cannot wait for test daemon shutdown: {error}");
                    break;
                }
            }
        }

        if let Some(mut child) = self.child.take() {
            if let Err(error) = kill_process_tree(child.id()) {
                eprintln!("cannot stop test daemon process tree: {error}");
            }
            if let Err(error) = child.kill() {
                eprintln!("cannot kill stalled test daemon: {error}");
            }
            if let Err(error) = child.wait() {
                eprintln!("cannot reap test daemon: {error}");
            }
        }
    }

    fn control_command(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<Option<ExitStatus>, String> {
        let mut command = self.command(args);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = command.spawn().map_err(|error| error.to_string())?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(Some(status)),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    if let Err(error) = child.kill() {
                        eprintln!("cannot stop timed-out test daemon control command: {error}");
                    }
                    if let Err(error) = child.wait() {
                        return Err(format!("cannot reap timed-out control command: {error}"));
                    }
                    return Ok(None);
                }
                Err(error) => {
                    if let Err(kill_error) = child.kill() {
                        eprintln!("cannot stop failed test daemon control command: {kill_error}");
                    }
                    if let Err(wait_error) = child.wait() {
                        eprintln!("cannot reap failed daemon control command: {wait_error}");
                    }
                    return Err(format!("cannot wait for daemon control command: {error}"));
                }
            }
        }
    }
}

#[cfg(unix)]
fn isolate_process_tree(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(windows)]
fn isolate_process_tree(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(
        windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP
            | windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
    );
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn kill_process_tree(process_id: u32) -> std::io::Result<()> {
    let process_group = i32::try_from(process_id).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid test process ID")
    })?;
    // SAFETY: a negative process-group ID targets only the group assigned to
    // this test daemon at spawn time; it cannot target the test runner group.
    let result = unsafe { libc::kill(-process_group, libc::SIGKILL) };
    if result == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(error) }
}

#[cfg(windows)]
fn kill_process_tree(process_id: u32) -> std::io::Result<()> {
    let status = Command::new("taskkill")
        .args(["/PID", &process_id.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("taskkill exited with {status}")))
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn environment(
    entries: impl IntoIterator<Item = (&'static str, OsString)>,
) -> Vec<(OsString, OsString)> {
    entries.into_iter().map(|(key, value)| (OsString::from(key), value)).collect()
}
