//! Ownership and bounded shutdown for daemon-owned long-lived tasks.

#[cfg(any(unix, windows))]
use super::scheduler::{MAX_CONCURRENT_TASK_RUNS_PER_USER_DAEMON, Scheduler};
use std::future::Future;
#[cfg(any(unix, test))]
use std::path::PathBuf;
#[cfg(any(unix, windows))]
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::{JoinError, JoinSet};

const CONNECTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const SCHEDULER_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const SCHEDULER_RESTART_INITIAL_DELAY: Duration = Duration::from_millis(250);
const SCHEDULER_RESTART_MAX_DELAY: Duration = Duration::from_secs(10);
const MAX_CONNECTION_TASKS: usize = 256;

#[cfg(unix)]
async fn handle_unix_connection(
    stream: tokio::net::UnixStream,
    socket_owner: u32,
    shutdown: watch::Sender<bool>,
    state: Arc<super::user_host::UserHost>,
) -> Result<(), String> {
    let peer = stream
        .peer_cred()
        .map_err(|err| format!("cannot verify daemon peer credentials: {err}"))?;
    verify_unix_peer_uid(peer.uid(), socket_owner)?;
    super::rpc::handle_connection(stream, shutdown, state, true, Some(peer.uid())).await
}

#[cfg(unix)]
pub(super) fn verify_unix_peer_uid(peer_uid: u32, socket_owner: u32) -> Result<(), String> {
    if peer_uid == socket_owner {
        Ok(())
    } else {
        Err(format!("daemon peer uid {peer_uid} does not match socket owner uid {socket_owner}"))
    }
}

pub(super) struct DaemonSupervisor {
    shutdown: watch::Sender<bool>,
    connections: JoinSet<()>,
    schedulers: JoinSet<()>,
}

impl DaemonSupervisor {
    pub(super) fn new() -> (Self, watch::Receiver<bool>) {
        let (shutdown, receiver) = watch::channel(false);
        (Self { shutdown, connections: JoinSet::new(), schedulers: JoinSet::new() }, receiver)
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub(super) fn shutdown_sender(&self) -> watch::Sender<bool> {
        self.shutdown.clone()
    }

    pub(super) fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    pub(super) fn spawn_connection<F>(&mut self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.connections.len() >= MAX_CONNECTION_TASKS {
            tracing::warn!(
                target: "picogent::daemon",
                limit = MAX_CONNECTION_TASKS,
                "daemon connection limit reached; closing accepted connection"
            );
            return;
        }
        self.connections.spawn(task);
    }

    pub(super) fn spawn_scheduler<F, Fut>(&mut self, factory: F)
    where
        F: Fn(watch::Receiver<bool>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut shutdown = self.subscribe();
        self.schedulers.spawn(async move {
            let mut restart_delay = SCHEDULER_RESTART_INITIAL_DELAY;
            loop {
                if *shutdown.borrow() {
                    return;
                }

                let future = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    factory(shutdown.clone())
                }));
                let mut task = match future {
                    Ok(future) => tokio::spawn(future),
                    Err(payload) => {
                        let message = payload
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("scheduler factory panicked");
                        tracing::error!(
                            target: "picogent::scheduler",
                            error = message,
                            "scheduler factory failed; restarting it"
                        );
                        tokio::select! {
                            _ = tokio::time::sleep(restart_delay) => {}
                            changed = shutdown.changed() => {
                                if changed.is_err() || *shutdown.borrow() {
                                    return;
                                }
                            }
                        }
                        restart_delay =
                            restart_delay.saturating_mul(2).min(SCHEDULER_RESTART_MAX_DELAY);
                        continue;
                    }
                };
                tokio::select! {
                    result = &mut task => match result {
                        Ok(()) => tracing::warn!(
                            target: "picogent::scheduler",
                            "scheduler task exited unexpectedly; restarting it"
                        ),
                        Err(error) => tracing::error!(
                            target: "picogent::scheduler",
                            %error,
                            "scheduler task failed; restarting it"
                        ),
                    },
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            // The child has the same shutdown receiver and may need
                            // to stop active runs and persist their outcomes. Give it
                            // the scheduler drain window before forcefully aborting.
                            match tokio::time::timeout(SCHEDULER_DRAIN_TIMEOUT, &mut task).await {
                                Ok(result) => log_task_result(
                                    "scheduler task failed during shutdown",
                                    result,
                                ),
                                Err(_) => {
                                    tracing::warn!(
                                        target: "picogent::scheduler",
                                        "scheduler task exceeded shutdown deadline; aborting it"
                                    );
                                    task.abort();
                                    let _ = task.await;
                                }
                            }
                            return;
                        }
                    }
                }

                if *shutdown.borrow() {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(restart_delay) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            return;
                        }
                    }
                }
                restart_delay = restart_delay.saturating_mul(2).min(SCHEDULER_RESTART_MAX_DELAY);
            }
        });
    }

    pub(super) async fn wait_for_completion(&mut self) {
        tokio::select! {
            Some(result) = self.connections.join_next(), if !self.connections.is_empty() => {
                log_task_result("daemon connection task failed", result);
            }
            Some(result) = self.schedulers.join_next(), if !self.schedulers.is_empty() => {
                log_task_result("scheduler task failed", result);
            }
            else => std::future::pending::<()>().await,
        }
    }

    pub(super) async fn drain(&mut self) {
        drain_set(
            &mut self.schedulers,
            SCHEDULER_DRAIN_TIMEOUT,
            "schedulers exceeded shutdown deadline; aborting remaining tasks",
        )
        .await;
        drain_set(
            &mut self.connections,
            CONNECTION_DRAIN_TIMEOUT,
            "daemon connections exceeded shutdown deadline; aborting remaining tasks",
        )
        .await;
    }
}

#[cfg(any(unix, test))]
pub(super) fn startup_admitted_uids(
    members: &[(u32, PathBuf)],
    service_uid: u32,
) -> std::collections::HashSet<u32> {
    let mut uids = members.iter().map(|(uid, _)| *uid).collect::<std::collections::HashSet<_>>();
    uids.insert(service_uid);
    uids.insert(0);
    uids
}

#[cfg(unix)]
fn prepare_system_socket_directory(path: &std::path::Path, gid: libc::gid_t) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        format!("cannot inspect system socket directory {}: {error}", path.display())
    })?;
    // SAFETY: `geteuid` takes no pointers and returns this daemon's effective UID.
    let service_uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_dir()
        || metadata.uid() != service_uid
        || metadata.gid() != gid
        || metadata.mode() & 0o022 != 0
        || metadata.mode() & 0o7777 != 0o2710
    {
        return Err(format!("refusing unsafe system socket directory {}", path.display()));
    }
    Ok(())
}

#[cfg(unix)]
fn home_for_uid(uid: u32) -> Result<PathBuf, String> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;

    let mut record = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0_u8; 16 * 1024];
    // SAFETY: record, result, and buffer are writable and live for the call;
    // getpwuid_r initializes result only on success.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            record.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return Err(format!("cannot resolve authenticated OS user {uid}"));
    }
    // SAFETY: successful getpwuid_r initialized `record` and returned its address.
    let record = unsafe { record.assume_init() };
    if record.pw_dir.is_null() {
        return Err(format!("OS user {uid} has no home directory"));
    }
    // SAFETY: pw_dir is a NUL-terminated field in the live account record.
    let home = PathBuf::from(std::ffi::OsStr::from_bytes(unsafe {
        CStr::from_ptr(record.pw_dir).to_bytes()
    }));
    if !home.is_absolute() {
        return Err(format!("OS user {uid} has a non-absolute home directory"));
    }
    Ok(home)
}

#[cfg(any(unix, test))]
pub(super) fn try_exclusive_file_lock(
    file: &std::fs::File,
    path: &std::path::Path,
) -> Result<(), String> {
    use fs2::FileExt;

    file.try_lock_exclusive().map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            "another Picogent daemon owns the startup lock".to_owned()
        } else {
            format!("cannot acquire daemon lock {}: {error}", path.display())
        }
    })
}

#[cfg(unix)]
pub(super) fn acquire_daemon_lock(directory: &std::path::Path) -> Result<std::fs::File, String> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let path = directory.join("daemon.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|error| format!("cannot open daemon lock {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect daemon lock {}: {error}", path.display()))?;
    // SAFETY: `geteuid` takes no pointers and returns the effective UID of this process.
    let effective_uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_file() || metadata.uid() != effective_uid || metadata.nlink() != 1 {
        return Err(format!("refusing unsafe daemon lock file {}", path.display()));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("cannot protect daemon lock {}: {error}", path.display()))?;
    try_exclusive_file_lock(&file, &path)?;
    Ok(file)
}

#[cfg(any(unix, windows))]
pub(super) fn watch_owner_pipe(shutdown: tokio::sync::watch::Sender<bool>) -> Result<(), String> {
    std::thread::Builder::new()
        .name("daemon-owner".into())
        .spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            let _ = shutdown.send(true);
        })
        .map(|_| ())
        .map_err(|error| format!("cannot watch daemon owner: {error}"))
}

#[cfg(unix)]
/// Runs a daemon child that exits when its owning launcher disconnects.
pub(super) async fn serve_owned(exit_on_stdin_close: bool) -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use tokio::net::UnixListener;

    let path = picogent_config::paths::user_socket_path();
    let parent =
        path.parent().ok_or_else(|| "daemon socket has no parent directory".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|err| format!("cannot create daemon directory {}: {err}", parent.display()))?;
    let parent_metadata = std::fs::symlink_metadata(parent).map_err(|error| {
        format!("cannot inspect daemon directory {}: {error}", parent.display())
    })?;
    // SAFETY: `geteuid` takes no pointers and returns the effective UID of this process.
    let effective_uid = unsafe { libc::geteuid() };
    if !parent_metadata.file_type().is_dir() || parent_metadata.uid() != effective_uid {
        return Err(format!("refusing unsafe daemon directory {}", parent.display()));
    }
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("cannot protect daemon directory {}: {err}", parent.display()))?;
    let _daemon_lock = acquire_daemon_lock(parent)?;
    #[cfg(target_os = "linux")]
    {
        let recovered = crate::worker_sandbox::recover_orphaned_worker_cgroups(
            &picogent_config::paths::state_dir(),
        )
        .await?;
        if recovered > 0 {
            tracing::warn!(
                target: "picogent::sandbox",
                count = recovered,
                "stopped worker cgroups left by a previous daemon run"
            );
        }
        let recovered =
            crate::container_sandbox::recover_orphaned_containers(&picogent_config::paths::home())
                .await?;
        if recovered > 0 {
            tracing::warn!(
                target: "picogent::sandbox",
                count = recovered,
                "stopped containers left by a previous daemon run"
            );
        }
    }
    let state = Arc::new(super::user_host::UserHost::new()?);

    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            if metadata.uid() != effective_uid {
                return Err(format!(
                    "refusing daemon socket owned by another uid: {}",
                    path.display()
                ));
            }
            match tokio::net::UnixStream::connect(&path).await {
                Ok(_) => return Err("picogent daemon is already accepting connections".to_string()),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    std::fs::remove_file(&path).map_err(|remove_err| {
                        format!("cannot remove stale daemon socket: {remove_err}")
                    })?;
                }
                Err(err) => {
                    return Err(format!("cannot determine whether daemon is running: {err}"));
                }
            }
        }
        Ok(_) => {
            return Err(format!("refusing to replace non-socket daemon path {}", path.display()));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("cannot inspect daemon socket {}: {err}", path.display())),
    }

    let listener = UnixListener::bind(&path)
        .map_err(|err| format!("cannot bind daemon socket {}: {err}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|err| format!("cannot protect daemon socket {}: {err}", path.display()))?;
    let socket_metadata = std::fs::symlink_metadata(&path)
        .map_err(|err| format!("cannot inspect daemon socket owner: {err}"))?;
    if !socket_metadata.file_type().is_socket() || socket_metadata.uid() != effective_uid {
        return Err(format!("daemon socket identity changed during startup: {}", path.display()));
    }
    let socket_owner = socket_metadata.uid();
    let socket_identity = (socket_metadata.dev(), socket_metadata.ino());
    tracing::info!(socket = %path.display(), "daemon listening");

    let (mut supervisor, mut stopped) = DaemonSupervisor::new();
    let global_slots =
        Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TASK_RUNS_PER_USER_DAEMON));
    let scheduler_state = Arc::clone(&state);
    supervisor.spawn_scheduler(move |shutdown| {
        Scheduler::new(Arc::clone(&scheduler_state), Arc::clone(&global_slots)).run(shutdown)
    });
    if exit_on_stdin_close {
        watch_owner_pipe(supervisor.shutdown_sender())?;
    }
    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|error| format!("cannot listen for service-manager shutdown: {error}"))?;
    loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break;
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal.map_err(|error| format!("cannot listen for daemon shutdown: {error}"))?;
                supervisor.request_shutdown();
                break;
            }
            _ = terminate.recv() => {
                supervisor.request_shutdown();
                break;
            }
            _ = supervisor.wait_for_completion() => {}
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(|err| format!("daemon accept failed: {err}"))?;
                let shutdown = supervisor.shutdown_sender();
                let state = Arc::clone(&state);
                supervisor.spawn_connection(async move {
                    if let Err(err) = handle_unix_connection(stream, socket_owner, shutdown, state).await {
                        tracing::debug!(error = %err, "daemon client disconnected with an error");
                    }
                });
            }
        }
    }
    supervisor.drain().await;
    state.shutdown_workspaces().await;
    drop(listener);
    let current_socket = std::fs::symlink_metadata(&path)
        .map_err(|err| format!("cannot inspect daemon socket during shutdown: {err}"))?;
    if !current_socket.file_type().is_socket()
        || (current_socket.dev(), current_socket.ino()) != socket_identity
    {
        return Err(format!("refusing to remove replaced daemon socket {}", path.display()));
    }
    std::fs::remove_file(&path)
        .map_err(|err| format!("cannot remove daemon socket {}: {err}", path.display()))?;
    Ok(())
}

/// Runs the administrator-installed multi-user daemon. The service manager
/// owns this process; ordinary TUI startup never invokes it.
#[cfg(unix)]
pub(super) async fn serve_system() -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use tokio::net::UnixListener;

    let policy = crate::system_daemon::SystemDaemonConfig::load(
        &picogent_config::paths::system_config_dir(),
    )?;
    let (allowed_gid, members) = crate::system_daemon::group_members(&policy.allowed_group)?;
    let path = picogent_config::paths::system_socket_path();
    let parent =
        path.parent().ok_or_else(|| "system daemon socket has no parent directory".to_string())?;
    prepare_system_socket_directory(parent, allowed_gid)?;
    let _daemon_lock = acquire_daemon_lock(parent)?;

    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            // SAFETY: geteuid reads the effective UID of this service process.
            let service_uid = unsafe { libc::geteuid() };
            if metadata.uid() != service_uid || metadata.gid() != allowed_gid {
                return Err(format!("refusing foreign system daemon socket {}", path.display()));
            }
            match tokio::net::UnixStream::connect(&path).await {
                Ok(_) => {
                    return Err(
                        "system Picogent daemon is already accepting connections".to_owned()
                    );
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) => {}
                Err(error) => return Err(format!("cannot probe system daemon socket: {error}")),
            }
            std::fs::remove_file(&path)
                .map_err(|error| format!("cannot remove stale system socket: {error}"))?;
        }
        Ok(_) => {
            return Err(format!("refusing to replace non-socket system path {}", path.display()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot inspect system socket {}: {error}", path.display()));
        }
    }

    let listener = UnixListener::bind(&path)
        .map_err(|error| format!("cannot bind system daemon socket {}: {error}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660))
        .map_err(|error| format!("cannot protect system daemon socket: {error}"))?;
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(|error| format!("cannot verify system daemon socket: {error}"))?;
    // SAFETY: geteuid reads the effective UID of this service process.
    let service_uid = unsafe { libc::geteuid() };
    let admitted_uids = startup_admitted_uids(&members, service_uid);
    if !metadata.file_type().is_socket()
        || metadata.uid() != service_uid
        || metadata.gid() != allowed_gid
        || metadata.mode() & 0o777 != 0o660
    {
        return Err(format!(
            "system daemon socket failed ownership verification: {}",
            path.display()
        ));
    }
    let socket_identity = (metadata.dev(), metadata.ino());
    tracing::info!(socket = %path.display(), group = %policy.allowed_group, "multi-user daemon listening");

    let state_root = picogent_config::paths::system_data_dir();
    let registry = Arc::new(super::user_host::UserHostRegistry::new(state_root));
    #[cfg(target_os = "linux")]
    {
        let recovered = crate::worker_sandbox::recover_orphaned_worker_cgroups(
            &picogent_config::paths::state_dir(),
        )
        .await?;
        if recovered > 0 {
            tracing::warn!(target: "picogent::sandbox", count = recovered, "stopped worker cgroups left by a previous daemon run");
        }
    }
    let (mut supervisor, mut stopped) = DaemonSupervisor::new();
    let global_slots = Arc::new(tokio::sync::Semaphore::new(policy.max_scheduled_runs));
    // Restore every listed group member so schedules run without attached TUIs.
    for (uid, home) in members {
        let (state, created) = match registry
            .state_for(super::user_host::PrincipalId(uid), home.clone())
            .await
        {
            Ok(value) => value,
            Err(error) => {
                tracing::error!(uid, %error, "cannot initialize scheduled-task state for group member");
                continue;
            }
        };
        if created {
            #[cfg(target_os = "linux")]
            if let Err(error) = crate::container_sandbox::recover_orphaned_containers(&home).await {
                tracing::warn!(target: "picogent::sandbox", uid, %error, "container recovery failed for user");
            }
            let scheduler_state = Arc::clone(&state);
            let scheduler_slots = Arc::clone(&global_slots);
            supervisor.spawn_scheduler(move |shutdown| {
                Scheduler::new(Arc::clone(&scheduler_state), Arc::clone(&scheduler_slots))
                    .run(shutdown)
            });
        }
    }
    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|error| format!("cannot listen for service-manager shutdown: {error}"))?;

    loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break;
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal.map_err(|error| format!("cannot listen for daemon shutdown: {error}"))?;
                supervisor.request_shutdown();
                break;
            }
            _ = terminate.recv() => {
                supervisor.request_shutdown();
                break;
            }
            _ = supervisor.wait_for_completion() => {}
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(|error| format!("system daemon accept failed: {error}"))?;
                let peer = match stream.peer_cred() {
                    Ok(peer) => peer,
                    Err(error) => {
                        tracing::warn!(%error, "cannot authenticate system daemon peer");
                        continue;
                    }
                };
                let uid = peer.uid();
                if !admitted_uids.contains(&uid) {
                    tracing::warn!(uid, "system daemon peer was not admitted at service startup");
                    continue;
                }
                let home = match home_for_uid(uid) {
                    Ok(home) => home,
                    Err(error) => {
                        tracing::warn!(uid, %error, "cannot resolve system daemon peer account");
                        continue;
                    }
                };
                let (state, created) = match registry.state_for(super::user_host::PrincipalId(uid), home.clone()).await {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::error!(uid, %error, "cannot initialize per-user daemon state");
                        continue;
                    }
                };
                if created {
                    #[cfg(target_os = "linux")]
                    if let Err(error) = crate::container_sandbox::recover_orphaned_containers(&home).await {
                        tracing::warn!(target: "picogent::sandbox", uid, %error, "container recovery failed for user");
                    }
                    supervisor.spawn_scheduler({
                        let state = Arc::clone(&state);
                        let global_slots = Arc::clone(&global_slots);
                        move |shutdown| {
                            Scheduler::new(Arc::clone(&state), Arc::clone(&global_slots))
                                .run(shutdown)
                        }
                    });
                }
                let shutdown_for_client = supervisor.shutdown_sender();
                let can_shutdown = uid == service_uid || uid == 0;
                supervisor.spawn_connection(async move {
                if let Err(error) = super::rpc::handle_connection(stream, shutdown_for_client, state, can_shutdown, Some(uid)).await {
                        tracing::debug!(uid, %error, "system daemon client disconnected with an error");
                    }
                });
            }
        }
    }

    supervisor.drain().await;
    super::user_host::shutdown_user_hosts(registry.all().await).await;
    drop(listener);
    let current = std::fs::symlink_metadata(&path)
        .map_err(|error| format!("cannot inspect system socket during shutdown: {error}"))?;
    if !current.file_type().is_socket() || (current.dev(), current.ino()) != socket_identity {
        return Err(format!("refusing to remove replaced system socket {}", path.display()));
    }
    std::fs::remove_file(&path)
        .map_err(|error| format!("cannot remove system socket {}: {error}", path.display()))?;
    Ok(())
}

#[cfg(not(unix))]
pub(super) async fn serve_system() -> Result<(), String> {
    Err("multi-user system daemon transport is not available on this platform".to_owned())
}

#[cfg(windows)]
pub(super) async fn serve_owned(exit_on_stdin_close: bool) -> Result<(), String> {
    let name = super::pipe_name();
    let state = Arc::new(super::user_host::UserHost::new()?);
    let mut server = create_user_pipe(&name, true)?;
    tracing::info!(pipe = %name, "daemon listening");
    let (mut supervisor, mut stopped) = DaemonSupervisor::new();
    let global_slots =
        Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TASK_RUNS_PER_USER_DAEMON));
    let scheduler_state = Arc::clone(&state);
    supervisor.spawn_scheduler(move |shutdown| {
        Scheduler::new(Arc::clone(&scheduler_state), Arc::clone(&global_slots)).run(shutdown)
    });
    if exit_on_stdin_close {
        watch_owner_pipe(supervisor.shutdown_sender())?;
    }
    loop {
        tokio::select! {
            changed = stopped.changed() => {
                if changed.is_err() || *stopped.borrow() {
                    break;
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal.map_err(|error| format!("cannot listen for daemon shutdown: {error}"))?;
                supervisor.request_shutdown();
                break;
            }
            _ = supervisor.wait_for_completion() => {}
            connected = server.connect() => {
                connected.map_err(|err| format!("daemon pipe accept failed: {err}"))?;
                let shutdown = supervisor.shutdown_sender();
                let state = Arc::clone(&state);
                let connected = server;
                supervisor.spawn_connection(async move {
                    if let Err(err) = super::rpc::handle_connection(connected, shutdown, state, true, None).await {
                        tracing::debug!(error = %err, "daemon client disconnected with an error");
                    }
                });
                server = create_user_pipe(&name, false)?;
            }
        }
    }
    supervisor.drain().await;
    state.shutdown_workspaces().await;
    Ok(())
}

#[cfg(windows)]
pub(super) fn create_user_pipe(
    name: &str,
    first_instance: bool,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer, String> {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::{self, NonNull};
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

    struct SecurityDescriptor(NonNull<c_void>);

    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            // SAFETY: ConvertStringSecurityDescriptorToSecurityDescriptorW allocated this
            // descriptor with LocalAlloc, and this owner frees it exactly once after pipe
            // creation has synchronously consumed the SECURITY_ATTRIBUTES pointer.
            unsafe { LocalFree(self.0.as_ptr()) };
        }
    }

    // A protected DACL granting generic access only to the pipe object's owner.
    // The pipe owner is the daemon's token owner, so other OS users have no ACE.
    let sddl: Vec<u16> = "D:P(A;;GA;;;OW)\0".encode_utf16().collect();
    let mut descriptor_ptr = ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated and remains alive for the call; the API
    // writes an allocated security descriptor pointer to `descriptor_ptr`.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor_ptr,
            ptr::null_mut(),
        )
    };
    if converted == 0 {
        return Err(format!(
            "cannot build daemon pipe security descriptor: {}",
            std::io::Error::last_os_error()
        ));
    }
    let descriptor = NonNull::new(descriptor_ptr)
        .map(SecurityDescriptor)
        .ok_or_else(|| "Windows returned an empty daemon pipe security descriptor".to_string())?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.as_ptr(),
        bInheritHandle: 0,
    };
    let mut options = ServerOptions::new();
    options.first_pipe_instance(first_instance).reject_remote_clients(true);
    // SAFETY: `attributes` and its descriptor remain valid through the synchronous
    // CreateNamedPipe call made by Tokio; neither pointer escapes this function.
    unsafe {
        options
            .create_with_security_attributes_raw(
                name,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            )
            .map_err(|err| format!("cannot create user-restricted daemon pipe: {err}"))
    }
}

#[cfg(not(any(unix, windows)))]
pub(super) async fn serve_owned(_exit_on_stdin_close: bool) -> Result<(), String> {
    Err("the daemon server is not implemented for this platform yet".to_string())
}

async fn drain_set(tasks: &mut JoinSet<()>, timeout: Duration, timeout_message: &'static str) {
    if tokio::time::timeout(timeout, async {
        while let Some(result) = tasks.join_next().await {
            log_task_result("daemon task failed during shutdown", result);
        }
    })
    .await
    .is_err()
    {
        tracing::warn!(target: "picogent::daemon", "{timeout_message}");
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
}

fn log_task_result(message: &'static str, result: Result<(), JoinError>) {
    if let Err(error) = result {
        tracing::warn!(target: "picogent::daemon", %error, "{message}");
    }
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_reaps_completed_connection_tasks() {
    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    supervisor.spawn_connection(async {});

    tokio::time::timeout(Duration::from_secs(1), supervisor.wait_for_completion())
        .await
        .expect("completion notification");

    assert!(supervisor.connections.is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_aborts_connection_tasks_after_shutdown_deadline() {
    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    supervisor.spawn_connection(async {
        std::future::pending::<()>().await;
    });
    // Keep the test fast while exercising the same drain path as daemon shutdown.
    drain_set(
        &mut supervisor.connections,
        Duration::from_millis(10),
        "test task exceeded its deadline",
    )
    .await;
    assert!(supervisor.connections.is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_bounds_slow_connection_tasks() {
    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    for _ in 0..MAX_CONNECTION_TASKS + 1 {
        supervisor.spawn_connection(async {
            std::future::pending::<()>().await;
        });
    }

    assert_eq!(supervisor.connections.len(), MAX_CONNECTION_TASKS);
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_restarts_a_panicked_scheduler_and_stops_it_on_shutdown() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let observed_starts = Arc::clone(&starts);
    supervisor.spawn_scheduler(move |mut shutdown| {
        let attempt = observed_starts.fetch_add(1, Ordering::AcqRel);
        async move {
            if attempt == 0 {
                panic!("exercise scheduler restart");
            }
            let _ = shutdown.changed().await;
        }
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        while starts.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("scheduler restarted after a panic");

    supervisor.request_shutdown();
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain())
        .await
        .expect("scheduler supervisor stopped within the deadline");
    assert!(supervisor.schedulers.is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_restarts_a_scheduler_factory_that_panics_synchronously() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let observed_starts = Arc::clone(&starts);
    supervisor.spawn_scheduler(move |mut shutdown| {
        let attempt = observed_starts.fetch_add(1, Ordering::AcqRel);
        assert_ne!(attempt, 0, "exercise synchronous scheduler factory panic");
        async move {
            let _ = shutdown.changed().await;
        }
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        while starts.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("scheduler factory restarted after a synchronous panic");

    supervisor.request_shutdown();
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain())
        .await
        .expect("scheduler supervisor stopped within the deadline");
    assert!(supervisor.schedulers.is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn supervisor_waits_for_scheduler_cleanup_after_shutdown_signal() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (mut supervisor, _receiver) = DaemonSupervisor::new();
    let cleanup_finished = Arc::new(AtomicBool::new(false));
    let observed_cleanup = Arc::clone(&cleanup_finished);
    supervisor.spawn_scheduler(move |mut shutdown| {
        let cleanup_finished = Arc::clone(&observed_cleanup);
        async move {
            if shutdown.changed().await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
                cleanup_finished.store(true, Ordering::Release);
            }
        }
    });

    tokio::task::yield_now().await;
    supervisor.request_shutdown();
    tokio::time::timeout(Duration::from_secs(1), supervisor.drain())
        .await
        .expect("scheduler cleanup completes within its deadline");

    assert!(cleanup_finished.load(Ordering::Acquire));
    assert!(supervisor.schedulers.is_empty());
}
