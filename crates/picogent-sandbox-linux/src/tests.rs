mod tests {
    use super::*;
    use neurust::tool::{ApprovedExternalPath, Tool};

    #[test]
    fn cleanup_failures_are_retained_with_the_original_worker_error() {
        assert_eq!(
            append_cleanup_failure(
                "worker call timed out".into(),
                Err("cgroup remained populated".into()),
                "worker shutdown failed",
            ),
            "worker call timed out; worker shutdown failed: cgroup remained populated"
        );
        assert_eq!(
            append_cleanup_failure("worker call timed out".into(), Ok(()), "shutdown failed"),
            "worker call timed out"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bubblewrap_runtime_mountpoints_exist_before_binding() {
        let mut args = Vec::new();
        append_runtime_mounts(&mut args);

        for root in ["/usr", "/bin", "/sbin", "/lib", "/lib64"] {
            if !Path::new(root).exists() {
                continue;
            }
            let directory = args
                .windows(2)
                .position(|pair| pair[0] == "--dir" && pair[1] == root)
                .unwrap_or_else(|| panic!("Bubblewrap does not create mountpoint {root}"));
            let bind = args
                .windows(3)
                .position(|triple| {
                    triple[0] == "--ro-bind" && triple[1] == root && triple[2] == root
                })
                .unwrap_or_else(|| panic!("Bubblewrap does not bind runtime path {root}"));
            assert!(directory < bind, "Bubblewrap binds {root} before creating its mountpoint");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn repository_status_query_includes_branch_inside_the_sandbox() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        let git_path = directory.path().join("git");
        std::fs::write(&git_path, b"git").expect("Git executable");
        std::fs::set_permissions(&git_path, std::fs::Permissions::from_mode(0o700))
            .expect("Git executable mode");
        let grant = WorkspaceGrant::from_admitted_path_with_executables(
            &workspace,
            WorkspaceAccess::ReadOnly,
            &[],
            &[],
            &[git_path.canonicalize().expect("canonical Git executable")],
        )
        .expect("read-only Git workspace grant");

        let plan = bubblewrap_git_status_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &grant,
            Path::new("/workspace/project"),
        )
        .expect("sandboxed Git status plan");
        let args = plan.args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>();
        let status_args =
            args.windows(5).find(|window| window[0] == "status").expect("Git status arguments");

        assert_eq!(
            status_args,
            ["status", "--porcelain=v1", "--branch", "-z", "--untracked-files=normal"]
        );
        assert!(args.iter().any(|arg| arg == "--unshare-all"));
    }

    #[test]
    fn picogent_mcp_mount_contract_stays_in_the_linux_host_layer() {
        let mut server = McpServerSpec {
            server_id: "mcp_search".into(),
            command: vec![Path::new(crate::EXECUTABLES_DIRECTORY).join("0").display().to_string()],
            cwd: Some("/workspace/project".into()),
            environment: Default::default(),
            workspace: WorkspaceAccess::ReadWrite,
            memory_bytes: 512 * 1024 * 1024,
            process_count: 16,
            timeout_ms: 30_000,
        };
        assert!(validate_mcp_namespace_paths(&server).is_ok());

        server.command[0] = "/usr/bin/untrusted-server".into();
        assert!(validate_mcp_namespace_paths(&server).is_err());
        server.command[0] = Path::new(crate::EXECUTABLES_DIRECTORY).join("0").display().to_string();

        for cwd in [
            "/workspace/../outside",
            "/workspace//project",
            "/workspace/project/",
            "/tmp",
            "/workspacesibling",
            "/workspace\\secret",
        ] {
            server.cwd = Some(cwd.into());
            assert!(validate_mcp_namespace_paths(&server).is_err(), "accepted {cwd}");
        }
    }

    #[test]
    fn worker_wait_errors_report_unconfirmed_cgroup_cleanup() {
        let wait_error = std::io::Error::other("wait failed");

        assert_eq!(
            wait_cleanup_error(&wait_error, Ok(())),
            "cannot wait for sandbox worker: wait failed"
        );
        assert_eq!(
            wait_cleanup_error(&wait_error, Err("cgroup is still populated".into())),
            "cannot wait for sandbox worker: wait failed; cannot confirm sandbox cleanup: cgroup is still populated"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn workspace_hardlink_scan_returns_sorted_relative_paths() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        std::fs::write(workspace.join("z.txt"), "linked z").expect("first file");
        std::fs::write(workspace.join("a.txt"), "linked a").expect("second file");
        std::fs::hard_link(workspace.join("z.txt"), directory.path().join("outside-z"))
            .expect("first external hard link");
        std::fs::hard_link(workspace.join("a.txt"), directory.path().join("outside-a"))
            .expect("second external hard link");

        assert_eq!(
            workspace_hardlinks(&workspace).expect("hard-link scan"),
            vec![PathBuf::from("a.txt"), PathBuf::from("z.txt")]
        );
    }

    #[test]
    fn external_working_directories_require_an_explicit_workspace_mount() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        let external = directory.path().join("external");
        std::fs::create_dir(&workspace).expect("workspace directory");
        std::fs::create_dir_all(external.join("nested")).expect("external nested directory");
        let workdir = external.join("nested");

        assert!(admitted_worker_cwd(&workspace, &workdir, &[]).is_err());

        let approved = ApprovedExternalPath {
            host_path: external.clone(),
            tool_path: PathBuf::from("/workspace/approved-link"),
        };
        let mapped = admitted_worker_cwd(&workspace, &workdir, &[approved])
            .expect("approved external directory maps into the workspace view");
        assert_eq!(mapped, PathBuf::from("/workspace/approved-link/nested"));

        let internal = workspace.join("src");
        std::fs::create_dir(&internal).expect("internal directory");
        assert_eq!(
            admitted_worker_cwd(&workspace, &internal, &[]).expect("workspace cwd"),
            PathBuf::from("/workspace/src")
        );
    }

    struct RouteFixture {
        worker: Option<neurust::tool::worker::WorkerSpec>,
        container_service: bool,
        daemon_service: bool,
        daemon_for_flagged_input: bool,
    }

    impl Tool for RouteFixture {
        fn name(&self) -> &'static str {
            "route_fixture"
        }

        fn description(&self) -> &'static str {
            "execution route fixture"
        }

        fn worker_spec(&self) -> Option<neurust::tool::worker::WorkerSpec> {
            self.worker.clone()
        }

        fn container_run_request(
            &self,
            _input: &serde_json::Value,
        ) -> Option<Result<neurust::tool::ContainerRunRequest, String>> {
            self.container_service.then(|| {
                Ok(neurust::tool::ContainerRunRequest {
                    image:
                        "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                            .into(),
                    language: "python".into(),
                    argv: vec!["python3".into(), "-e".into(), "print(1)".into()],
                    network: false,
                    read_write_workspace: false,
                    memory_mb: 256,
                    cpu_cores: 1.0,
                    process_count: 1,
                    timeout_ms: 30_000,
                })
            })
        }

        fn runs_in_daemon(&self) -> bool {
            self.daemon_service
        }

        fn runs_in_daemon_for_input(&self, input: &serde_json::Value) -> bool {
            self.daemon_service
                || (self.daemon_for_flagged_input
                    && input.get("daemonRead").and_then(serde_json::Value::as_bool) == Some(true))
        }

        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn execute<'a>(
            &'a self,
            _context: &'a neurust::tool::ToolContext,
            _input: serde_json::Value,
        ) -> futures_util::future::BoxFuture<'a, neurust::Result<neurust::tool::ToolOutput>>
        {
            Box::pin(async { Ok(neurust::tool::ToolOutput::default()) })
        }
    }

    #[test]
    fn only_explicit_daemon_services_can_bypass_the_worker() {
        let ordinary = RouteFixture {
            worker: None,
            container_service: false,
            daemon_service: false,
            daemon_for_flagged_input: false,
        };
        let question = RouteFixture {
            worker: None,
            container_service: false,
            daemon_service: true,
            daemon_for_flagged_input: false,
        };
        let worker = RouteFixture {
            worker: Some(picogent_tools::worker::spec(
                picogent_tools::worker::READ,
                serde_json::Value::Null,
                WorkspaceAccess::ReadOnly,
                256 * 1024 * 1024,
                1,
                4 * 1024 * 1024,
                30_000,
                120_000,
            )),
            container_service: false,
            daemon_service: false,
            daemon_for_flagged_input: false,
        };
        let dynamic = RouteFixture {
            worker: Some(picogent_tools::worker::spec(
                picogent_tools::worker::READ,
                serde_json::Value::Null,
                WorkspaceAccess::ReadOnly,
                256 * 1024 * 1024,
                1,
                4 * 1024 * 1024,
                30_000,
                120_000,
            )),
            container_service: false,
            daemon_service: false,
            daemon_for_flagged_input: true,
        };
        let dual_contract = RouteFixture {
            worker: Some(picogent_tools::worker::spec(
                picogent_tools::worker::READ,
                serde_json::Value::Null,
                WorkspaceAccess::ReadOnly,
                256 * 1024 * 1024,
                1,
                4 * 1024 * 1024,
                30_000,
                120_000,
            )),
            container_service: true,
            daemon_service: false,
            daemon_for_flagged_input: true,
        };
        let websearch = RouteFixture {
            worker: Some(picogent_tools::worker::spec(
                picogent_tools::worker::WEBSEARCH,
                serde_json::to_value(picogent_tools::worker::WebSearchWorkerConfig {
                    provider: None,
                    providers: std::collections::HashMap::new(),
                    user_agent: "agent-test/1".into(),
                })
                .unwrap(),
                WorkspaceAccess::None,
                256 * 1024 * 1024,
                1,
                512 * 1024,
                30_000,
                120_000,
            )),
            container_service: false,
            daemon_service: false,
            daemon_for_flagged_input: false,
        };

        let input = serde_json::Value::Null;
        assert_eq!(execution_route(&ordinary, &input), ToolExecutionRoute::Reject);
        assert_eq!(execution_route(&question, &input), ToolExecutionRoute::DaemonService);
        assert_eq!(execution_route(&worker, &input), ToolExecutionRoute::Worker);
        assert_eq!(execution_route(&dual_contract, &input), ToolExecutionRoute::ContainerService);
        assert_eq!(
            execution_route(&dual_contract, &serde_json::json!({"daemonRead": true})),
            ToolExecutionRoute::ContainerService
        );
        assert_eq!(execution_route(&websearch, &input), ToolExecutionRoute::Worker);
        assert_eq!(
            execution_route(&dynamic, &serde_json::json!({"daemonRead": true})),
            ToolExecutionRoute::DaemonService
        );
    }

    #[test]
    fn preloaded_skill_lookup_uses_the_bounded_daemon_service_route() {
        let skill = picogent_tools::tool::skill::SkillTool::new(Vec::new());
        assert_eq!(
            execution_route(&skill, &serde_json::json!({"id": "release"})),
            ToolExecutionRoute::DaemonService
        );
    }

    #[test]
    fn container_sandbox_tool_uses_a_distinct_runtime_service_route() {
        let sandbox = picogent_tools::tool::sandbox::SandboxTool::default();
        for input in [
            serde_json::json!({"code": "print(1)"}),
            serde_json::json!({"code": "print(1)", "network": true}),
            serde_json::json!({"code": "print(1)", "readWriteWorkspace": true}),
            serde_json::Value::Null,
        ] {
            assert_eq!(
                execution_route(&sandbox, &input),
                ToolExecutionRoute::ContainerService,
                "container sandbox request must use its dedicated route: {input}"
            );
        }
    }

    #[test]
    fn worker_limits_reject_unbounded_or_zero_values() {
        let valid = WorkerLimits {
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            timeout: Duration::from_secs(30),
            output_bytes: 256 * 1024,
        };
        assert!(valid.validate().is_ok());
        assert!(WorkerLimits { process_count: 0, ..valid }.validate().is_err());
        assert!(WorkerLimits { memory_bytes: 1, ..valid }.validate().is_err());
        assert!(WorkerLimits { output_bytes: 17 * 1024 * 1024, ..valid }.validate().is_err());
    }

    #[test]
    fn cgroup_process_limit_reserves_bubblewrap_infrastructure() {
        let limits = WorkerLimits {
            memory_bytes: 256 * 1024 * 1024,
            process_count: 1,
            timeout: Duration::from_secs(30),
            output_bytes: 256 * 1024,
        };
        assert_eq!(cgroup_process_limit(limits), 3);
        assert_eq!(cgroup_process_limit(WorkerLimits { process_count: 64, ..limits }), 66);
        let maximum = WorkerLimits { process_count: MAX_PROCESS_COUNT, ..limits };
        assert_eq!(cgroup_process_limit(maximum), MAX_CGROUP_PROCESS_COUNT);
        assert!(
            WorkerLimits { process_count: MAX_PROCESS_COUNT + 1, ..limits }.validate().is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires verified Bubblewrap and delegated cgroup v2 controllers"]
    async fn bubblewrap_worker_enforces_workspace_and_cgroup_limits_and_reaps_descendants() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

        let bwrap = VerifiedBubblewrap::discover_and_verify()
            .await
            .expect("host must provide verified Bubblewrap namespaces");
        let limits = WorkerLimits {
            memory_bytes: 128 * 1024 * 1024,
            process_count: 8,
            timeout: Duration::from_secs(30),
            output_bytes: 4096,
        }
        .validate()
        .expect("integration limits are valid");
        let state_dir = tempfile::tempdir().expect("isolated cgroup state directory");
        let cgroup = CgroupLease::create(limits, state_dir.path())
            .expect("delegated memory and pids cgroup");
        let cgroup_path = cgroup.path.clone();

        let host_temp =
            tempfile::Builder::new().tempfile_in("/tmp").expect("host-only marker under host /tmp");
        let marker_name = host_temp
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("temporary file name is UTF-8");
        let host_workspace = tempfile::tempdir().expect("host workspace root");
        let workspace = host_workspace.path().join("workspace");
        std::fs::create_dir(&workspace).expect("create workspace");
        std::fs::write(workspace.join("visible.txt"), "workspace-visible")
            .expect("workspace marker");
        let outside = host_workspace.path().join("outside-secret.txt");
        std::fs::write(&outside, "outside-secret").expect("outside marker");
        std::os::unix::fs::symlink(&outside, workspace.join("escape"))
            .expect("workspace escape symlink");
        let workspace = workspace.canonicalize().expect("canonical workspace");
        let script = format!(
            r#"test ! -r /tmp/{marker_name} || exit 41
test "$(/usr/bin/cat /workspace/visible.txt)" = workspace-visible || exit 42
test ! -r /workspace/escape || exit 43
/usr/bin/touch /workspace/write-denied 2>/dev/null && exit 44
echo WORKSPACE_BOUND
/usr/bin/sleep 60 &
/usr/bin/sh -c 'i=0; while [ "$i" -lt 32 ]; do /usr/bin/sleep 60 & i=$((i + 1)); done; wait' &
wait"#
        );
        let mut args = [
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--clearenv",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
        append_runtime_mounts(&mut args);
        args.extend(["--ro-bind".into(), workspace.as_os_str().to_owned(), "/workspace".into()]);
        args.extend(["--", "/usr/bin/sh", "-c", &script].into_iter().map(std::ffi::OsString::from));

        let mut worker = spawn_gated(
            SandboxCommand {
                program: bwrap.0.clone(),
                args,
                environment: Vec::new(),
                working_directory: None,
                inherited_fds: Vec::new(),
                _pinned_files: PinnedWorkspaceFiles::default(),
            },
            cgroup,
        )
        .await
        .expect("worker must enter its delegated cgroup before starting");
        assert_eq!(
            std::fs::read_to_string(cgroup_path.join("memory.max")).unwrap().trim(),
            limits.memory_bytes.to_string()
        );
        assert_eq!(
            std::fs::read_to_string(cgroup_path.join("pids.max")).unwrap().trim(),
            cgroup_process_limit(limits).to_string()
        );

        let stdout = worker.take_stdout().expect("worker stdout pipe");
        let mut stdout = BufReader::new(stdout);
        let mut boundary_result = String::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut boundary_result))
            .await
            .expect("worker boundary check deadline")
            .expect("read worker boundary result");
        assert_eq!(boundary_result.trim(), "WORKSPACE_BOUND");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let (sleepers, denied_processes) = loop {
            let process_ids = std::fs::read_to_string(cgroup_path.join("cgroup.procs"))
                .expect("read worker cgroup membership")
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if process_ids.is_empty() {
                let status = worker.child.try_wait();
                let mut stderr = String::new();
                if let Some(mut reader) = worker.take_stderr() {
                    let _ = reader.read_to_string(&mut stderr).await;
                }
                panic!(
                    "worker cgroup is empty; events: {}; launcher status: {status:?}; stderr: {stderr}",
                    std::fs::read_to_string(cgroup_path.join("cgroup.events")).unwrap_or_default(),
                );
            }
            assert!(process_ids.len() <= cgroup_process_limit(limits) as usize);

            let sleepers = process_ids
                .iter()
                .filter(|pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/comm"))
                        .is_ok_and(|name| name.trim() == "sleep")
                })
                .cloned()
                .collect::<Vec<_>>();
            let denied_processes = std::fs::read_to_string(cgroup_path.join("pids.events"))
                .expect("read PID-limit events")
                .lines()
                .find_map(|line| {
                    let (event, count) = line.split_once(' ')?;
                    if event == "max" { count.parse::<u64>().ok() } else { None }
                })
                .unwrap_or_default();
            if !sleepers.is_empty() && denied_processes > 0 {
                break (sleepers, denied_processes);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "workers must hit the PID ceiling after starting descendants"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(denied_processes > 0, "pids.max must reject excess descendants");

        drop(stdout);
        worker.terminate_and_reap().await.expect("termination must empty and remove the cgroup");
        assert!(!cgroup_path.exists(), "the empty worker cgroup must be removed");
        assert!(!workspace.join("write-denied").exists(), "read-only workspace was modified");
        assert_eq!(
            std::fs::read_to_string(&outside).expect("outside marker remains available"),
            "outside-secret"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        for sleeper in &sleepers {
            while std::path::Path::new("/proc").join(sleeper).exists()
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                !std::path::Path::new("/proc").join(sleeper).exists(),
                "sandbox descendants must not survive lease cleanup"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires verified Bubblewrap and delegated cgroup v2 controllers"]
    async fn bubblewrap_worker_is_killed_when_memory_limit_is_exceeded() {
        let bwrap = VerifiedBubblewrap::discover_and_verify()
            .await
            .expect("host must provide verified Bubblewrap namespaces");
        let limits = WorkerLimits {
            memory_bytes: 128 * 1024 * 1024,
            process_count: 8,
            timeout: Duration::from_secs(30),
            output_bytes: 4096,
        }
        .validate()
        .expect("integration limits are valid");
        let state_dir = tempfile::tempdir().expect("isolated cgroup state directory");
        let cgroup = CgroupLease::create(limits, state_dir.path())
            .expect("delegated memory and pids cgroup");
        let cgroup_path = cgroup.path.clone();
        let mut args = [
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--clearenv",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
        append_runtime_mounts(&mut args);
        args.extend(
            ["--", "/usr/bin/dd", "if=/dev/zero", "of=/tmp/memory-pressure", "bs=1M", "count=256"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        let mut worker = spawn_gated(
            SandboxCommand {
                program: bwrap.0.clone(),
                args,
                environment: Vec::new(),
                working_directory: None,
                inherited_fds: Vec::new(),
                _pinned_files: PinnedWorkspaceFiles::default(),
            },
            cgroup,
        )
        .await
        .expect("worker must enter its delegated cgroup before starting");

        assert_eq!(
            std::fs::read_to_string(cgroup_path.join("memory.max")).unwrap().trim(),
            limits.memory_bytes.to_string()
        );
        let status = tokio::time::timeout(Duration::from_secs(10), worker.child.wait())
            .await
            .expect("memory pressure must resolve within the test deadline")
            .expect("wait for the OOM-killed worker");
        let oom_kills = std::fs::read_to_string(cgroup_path.join("memory.events"))
            .expect("read memory-limit events")
            .lines()
            .find_map(|line| {
                let (event, count) = line.split_once(' ')?;
                if event == "oom_kill" { count.parse::<u64>().ok() } else { None }
            })
            .unwrap_or_default();
        worker.terminate_and_reap().await.expect("OOM cleanup must empty and remove the cgroup");

        assert!(!status.success(), "memory pressure must terminate the worker cgroup");
        assert!(oom_kills > 0, "the kernel must record an OOM kill for the worker cgroup");
        assert!(!cgroup_path.exists(), "the empty worker cgroup must be removed");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires delegated cgroup v2 memory and pids controllers"]
    async fn orphaned_worker_cgroup_is_killed_after_owner_death() {
        use std::process::{Child, Command, Stdio};

        struct ChildGuard(Option<Child>);

        impl ChildGuard {
            fn child(&mut self) -> &mut Child {
                self.0.as_mut().expect("child remains owned until it exits")
            }

            fn kill_and_wait(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        impl Drop for ChildGuard {
            fn drop(&mut self) {
                self.kill_and_wait();
            }
        }

        struct CgroupGuard {
            root: PathBuf,
            worker: PathBuf,
            recovery_record: PathBuf,
            armed: bool,
        }

        impl Drop for CgroupGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let _ = write_cgroup_value(&self.root.join("cgroup.kill"), "1");
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !cgroup_is_empty(&self.root).unwrap_or(false)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if cgroup_is_empty(&self.root).unwrap_or(false)
                    && remove_cgroup_tree(&self.root, &self.worker).is_ok()
                {
                    let _ = std::fs::remove_file(&self.recovery_record);
                }
            }
        }

        let state_dir = tempfile::tempdir().expect("isolated state directory");
        let ready_path = state_dir.path().join("orphaned-worker-ready");
        let executable = std::env::current_exe().expect("test executable");
        let child = Command::new(executable)
            .args([
                "--ignored",
                "--exact",
                "worker_sandbox::tests::orphaned_cgroup_owner_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("PICOGENT_STATE", state_dir.path())
            .env("PICOGENT_ORPHAN_CGROUP_CHILD", "1")
            .env("PICOGENT_ORPHAN_CGROUP_READY", &ready_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start isolated daemon-owner process");
        let mut child = ChildGuard(Some(child));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let readiness = loop {
            if let Some(status) = child.child().try_wait().expect("poll child process") {
                break Err(format!("cgroup owner exited before readiness: {status}"));
            }
            match std::fs::read_to_string(&ready_path) {
                Ok(ready) => break Ok(ready),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => break Err(format!("cannot read worker readiness record: {error}")),
            }
            if tokio::time::Instant::now() >= deadline {
                break Err("cgroup owner did not publish readiness before the deadline".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let ready = match readiness {
            Ok(ready) => ready,
            Err(error) => {
                child.kill_and_wait();
                let recovery = recover_orphaned_worker_cgroups(state_dir.path())
                    .await
                    .map_err(|cleanup| format!("; recovery failed: {cleanup}"));
                panic!("{error}{}", recovery.err().unwrap_or_default());
            }
        };
        let worker_cgroup = PathBuf::from(ready.trim());
        let root_name = worker_cgroup
            .file_name()
            .expect("child publishes a cgroup directory name")
            .to_string_lossy();
        let cgroup_record_dir = state_dir.path().join("runtime/worker-cgroups");
        let mut cgroup_guard = CgroupGuard {
            root: worker_cgroup.clone(),
            worker: worker_cgroup.join("worker"),
            recovery_record: cgroup_record_dir.join(format!("{root_name}.record")),
            armed: true,
        };
        assert!(worker_cgroup.is_absolute(), "child publishes an absolute cgroup path");
        let worker_pid = std::fs::read_to_string(state_dir.path().join("orphaned-worker-pid"))
            .expect("worker PID record")
            .trim()
            .parse::<u32>()
            .expect("worker PID is numeric");
        assert!(
            Path::new("/proc").join(worker_pid.to_string()).exists(),
            "worker is alive before daemon-owner death"
        );

        child.kill_and_wait();
        assert!(
            Path::new("/proc").join(worker_pid.to_string()).exists(),
            "worker must outlive its daemon owner before recovery"
        );
        assert_eq!(
            std::fs::read_dir(state_dir.path().join("runtime/worker-cgroups"))
                .expect("worker recovery directory")
                .count(),
            1,
            "abrupt owner death must leave its durable cgroup recovery record"
        );

        let recovered = recover_orphaned_worker_cgroups(state_dir.path())
            .await
            .expect("daemon startup recovers the orphaned worker");
        cgroup_guard.armed = false;
        assert_eq!(recovered, 1);
        assert!(!worker_cgroup.exists(), "recovery removes the empty cgroup subtree");
        assert_eq!(
            std::fs::read_dir(state_dir.path().join("runtime/worker-cgroups"))
                .expect("worker recovery directory")
                .count(),
            0,
            "successful recovery removes the durable record"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "launched as a child by orphaned_worker_cgroup_is_killed_after_owner_death"]
    fn orphaned_cgroup_owner_child() {
        if std::env::var_os("PICOGENT_ORPHAN_CGROUP_CHILD").as_deref()
            != Some(std::ffi::OsStr::new("1"))
        {
            return;
        }

        struct WorkerProcess(Option<std::process::Child>);

        impl WorkerProcess {
            fn id(&self) -> u32 {
                self.0.as_ref().expect("worker remains owned").id()
            }

            fn kill_and_wait(&mut self) {
                if let Some(mut worker) = self.0.take() {
                    let _ = worker.kill();
                    let _ = worker.wait();
                }
            }
        }

        impl Drop for WorkerProcess {
            fn drop(&mut self) {
                self.kill_and_wait();
            }
        }

        let limits = WorkerLimits {
            memory_bytes: 64 * 1024 * 1024,
            process_count: 1,
            timeout: Duration::from_secs(30),
            output_bytes: 4096,
        }
        .validate()
        .expect("child limits are valid");
        let state_dir = std::env::var_os("PICOGENT_STATE")
            .map(PathBuf::from)
            .expect("parent provides isolated Picogent state directory");
        let cgroup =
            CgroupLease::create(limits, &state_dir).expect("create orphan recovery cgroup");
        let root = cgroup.root.clone();
        let worker = std::process::Command::new("/usr/bin/sleep")
            .arg("600")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start orphan worker");
        let mut worker = WorkerProcess(Some(worker));
        let worker_pid = worker.id();
        if let Err(error) = cgroup.attach_gated_pid(worker_pid) {
            worker.kill_and_wait();
            panic!("attach worker to recovery cgroup: {error}");
        }
        std::fs::write(state_dir.join("orphaned-worker-pid"), worker_pid.to_string())
            .expect("publish worker PID");
        let ready_path = std::env::var_os("PICOGENT_ORPHAN_CGROUP_READY")
            .map(PathBuf::from)
            .expect("parent provides readiness path");
        std::fs::write(ready_path, root.display().to_string()).expect("publish cgroup readiness");

        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    #[test]
    fn cgroup_mount_parser_supports_delegated_mount_roots_and_escaped_paths() {
        let mountinfo = "29 23 0:26 /user.slice/user-1000.slice /sys/fs/cgroup/user.slice/user-1000.slice rw,nosuid,nodev - cgroup2 cgroup rw";
        let (root, mount) = find_cgroup2_mount(mountinfo).expect("cgroup2 mount");
        assert_eq!(root, PathBuf::from("/user.slice/user-1000.slice"));
        assert_eq!(mount, PathBuf::from("/sys/fs/cgroup/user.slice/user-1000.slice"));

        let escaped = "29 23 0:26 / /sys/fs/cgroup/user\\040slice rw - cgroup2 cgroup rw";
        let (_, mount) = find_cgroup2_mount(escaped).expect("escaped mount path");
        assert_eq!(mount, PathBuf::from("/sys/fs/cgroup/user slice"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_cgroup_recovery_records_reject_path_traversal_and_bad_names() {
        assert!(path_from_record(b"/sys/fs/cgroup/user/picogent-run-a1-42-1").is_ok());
        assert!(path_from_record(b"/sys/fs/cgroup/../system.slice/victim").is_err());
        assert!(path_from_record(b"relative/picogent-run-a1-42-1").is_err());
        assert!(path_from_record(b"/sys/fs/cgroup/victim\n").is_err());
        assert!(path_from_record(&vec![b'a'; 4097]).is_err());

        assert!(valid_worker_cgroup_suffix("42-1"));
        assert!(!valid_worker_cgroup_suffix("42-1-extra"));
        assert!(!valid_worker_cgroup_suffix("42-x"));
    }

    #[test]
    fn worker_cgroup_recovery_path_must_be_an_exact_delegated_child() {
        let directory = tempfile::tempdir().expect("temporary cgroup mount");
        let delegated = directory.path().join("delegated");
        let other = directory.path().join("other");
        std::fs::create_dir(&delegated).expect("delegated directory");
        std::fs::create_dir(&other).expect("other directory");
        let delegated = delegated.canonicalize().expect("canonical delegated directory");
        let allowed = delegated.clone();
        let name = "picogent-run-scope-42-1";
        let root = delegated.join(name);
        std::fs::create_dir(&root).expect("recorded cgroup");

        assert_eq!(
            validate_recorded_cgroup_root(&root, name, std::slice::from_ref(&allowed))
                .expect("valid recorded cgroup"),
            Some(root.canonicalize().expect("canonical recorded cgroup"))
        );
        assert!(
            validate_recorded_cgroup_root(
                &root,
                "picogent-run-scope-43-1",
                std::slice::from_ref(&allowed)
            )
            .is_err()
        );

        let other = other.canonicalize().expect("canonical other directory");
        let outside_root = other.join(name);
        std::fs::create_dir(&outside_root).expect("outside cgroup");
        assert!(
            validate_recorded_cgroup_root(&outside_root, name, std::slice::from_ref(&allowed))
                .is_err()
        );

        #[cfg(unix)]
        {
            let alias = delegated.join("picogent-run-scope-44-1");
            std::os::unix::fs::symlink(&root, &alias).expect("cgroup alias");
            assert!(
                validate_recorded_cgroup_root(
                    &alias,
                    "picogent-run-scope-44-1",
                    std::slice::from_ref(&allowed)
                )
                .is_err()
            );
        }

        let absent = delegated.join("picogent-run-scope-45-1");
        assert_eq!(
            validate_recorded_cgroup_root(&absent, "picogent-run-scope-45-1", &[allowed])
                .expect("missing cgroup is stale"),
            None
        );
    }

    #[test]
    fn worker_cgroup_recovery_record_bytes_are_bounded_and_unambiguous() {
        assert!(validate_worker_cgroup_record_bytes(b"/sys/fs/cgroup/worker").is_ok());
        assert!(validate_worker_cgroup_record_bytes(b"").is_err());
        assert!(validate_worker_cgroup_record_bytes(&vec![b'a'; 4097]).is_err());
        assert!(validate_worker_cgroup_record_bytes(b"/sys/fs/cgroup\0/worker").is_err());
        assert!(validate_worker_cgroup_record_bytes(b"/sys/fs/cgroup\n/worker").is_err());
    }

    #[test]
    fn workspace_grant_resolves_a_real_directory_and_rejects_none() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        assert!(
            WorkspaceGrant::from_admitted_path(
                directory.path(),
                WorkspaceAccess::ReadOnly,
                &[],
                &[],
            )
            .is_ok()
        );
        assert!(
            WorkspaceGrant::from_admitted_path(directory.path(), WorkspaceAccess::None, &[], &[],)
                .expect("no-workspace capability")
                .root()
                .is_none()
        );
    }

    #[test]
    fn formatter_scratch_contains_workspace_inputs_but_masks_secrets_and_symlinks() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source_dir = directory.path().join("src");
        std::fs::create_dir(&source_dir).expect("source directory");
        let target = source_dir.join("main.rs");
        let config = directory.path().join("rustfmt.toml");
        std::fs::write(&target, "fn main(){}\n").expect("target file");
        std::fs::write(&config, "edition = \"2024\"\n").expect("formatter config");
        std::fs::write(directory.path().join(".env"), "secret=value").expect("secret file");
        std::fs::write(directory.path().join("notes.txt"), "not admitted").expect("other file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            directory.path().join(".env"),
            directory.path().join("secret-link"),
        )
        .expect("secret symlink");

        let (grant, relative, bom, _) =
            WorkspaceGrant::formatter_scratch(directory.path(), &target, &[])
                .expect("formatter scratch workspace");
        let scratch = grant.root().expect("scratch root");
        assert_eq!(grant.access(), WorkspaceAccess::TargetWrite);
        assert!(!bom);
        assert_ne!(scratch, directory.path());
        assert_eq!(relative, PathBuf::from("src/main.rs"));
        assert_eq!(std::fs::read_to_string(scratch.join(&relative)).unwrap(), "fn main(){}\n");
        assert_eq!(
            std::fs::read_to_string(scratch.join("rustfmt.toml")).unwrap(),
            "edition = \"2024\"\n"
        );
        assert!(!scratch.join(".env").exists());
        assert!(!scratch.join("secret-link").exists());
        assert_eq!(std::fs::read_to_string(scratch.join("notes.txt")).unwrap(), "not admitted");

        std::fs::write(scratch.join(&relative), "fn main() {}\n").expect("change scratch copy");
        assert_eq!(std::fs::read_to_string(target).unwrap(), "fn main(){}\n");
    }

    #[test]
    fn workspace_grant_masks_secret_files_and_allows_only_exact_approved_reads() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let env = directory.path().join(".env");
        std::fs::write(&env, "token=secret").expect("secret file");
        let ssh = directory.path().join(".ssh");
        std::fs::create_dir(&ssh).expect("private key directory");
        std::fs::write(ssh.join("id_ed25519"), "private key").expect("private key");
        let gpg = directory.path().join(".gnupg/private-keys-v1.d");
        std::fs::create_dir_all(&gpg).expect("GnuPG private key directory");
        std::fs::write(gpg.join("key"), "private key").expect("GnuPG private key");
        let azure = directory.path().join(".azure");
        std::fs::create_dir(&azure).expect("Azure credential directory");
        std::fs::write(azure.join("accessTokens.json"), "access token")
            .expect("Azure access token cache");
        let aws_sso = directory.path().join(".aws/sso/cache");
        std::fs::create_dir_all(&aws_sso).expect("AWS SSO cache directory");
        std::fs::write(aws_sso.join("token.json"), "refresh token").expect("AWS SSO token cache");
        std::fs::write(directory.path().join("notes.txt"), "ordinary file").expect("ordinary file");

        let grant = WorkspaceGrant::from_admitted_path(
            directory.path(),
            WorkspaceAccess::ReadOnly,
            &[],
            &[PathBuf::from(".env")],
        )
        .expect("exact sensitive read grant");
        let masked = grant
            .sensitive_mounts()
            .iter()
            .map(|mount| mount.path())
            .collect::<std::collections::HashSet<_>>();
        assert!(masked.contains(Path::new("/workspace/.ssh/id_ed25519")));
        assert!(masked.contains(Path::new("/workspace/.gnupg/private-keys-v1.d/key")));
        assert!(masked.contains(Path::new("/workspace/.azure/accessTokens.json")));
        assert!(masked.contains(Path::new("/workspace/.aws/sso/cache/token.json")));
        assert!(masked.contains(Path::new("/workspace/.env")));
        assert_eq!(grant.approved_sensitive_paths(), [PathBuf::from(".env")]);
        let container_plan = grant.container_plan().expect("container workspace plan");
        assert!(!container_plan.writable);
        assert!(container_plan.secret_masks.contains(&PathBuf::from("/workspace/.ssh/id_ed25519")));
        assert!(!container_plan.secret_masks.contains(&PathBuf::from("/workspace/.env")));
        assert!(
            container_plan
                .secret_masks
                .contains(&PathBuf::from("/workspace/.gnupg/private-keys-v1.d/key"))
        );
        assert!(
            container_plan
                .secret_masks
                .contains(&PathBuf::from("/workspace/.azure/accessTokens.json"))
        );
        assert!(
            container_plan
                .secret_masks
                .contains(&PathBuf::from("/workspace/.aws/sso/cache/token.json"))
        );

        let writable_plan = WorkspaceGrant::from_admitted_path(
            directory.path(),
            WorkspaceAccess::ReadWrite,
            &[],
            &[],
        )
        .expect("writable workspace grant")
        .container_plan()
        .expect("writable container workspace plan");
        assert!(writable_plan.writable);

        assert!(
            WorkspaceGrant::from_admitted_path(
                directory.path(),
                WorkspaceAccess::ReadOnly,
                &[],
                &[PathBuf::from("notes.txt")],
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn secret_symlink_approval_resolves_to_only_its_target() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("temporary workspace");
        let target = directory.path().join("settings.txt");
        std::fs::write(&target, "token=secret").expect("secret target");
        symlink("settings.txt", directory.path().join(".env")).expect("secret-named symlink");

        let grant = WorkspaceGrant::from_admitted_path(
            directory.path(),
            WorkspaceAccess::ReadOnly,
            &[],
            &[PathBuf::from(".env")],
        )
        .expect("symlink read approval");

        assert_eq!(grant.approved_sensitive_paths(), [PathBuf::from("settings.txt")]);
        assert_eq!(
            grant.sensitive_mounts().iter().map(|mount| mount.path()).collect::<Vec<_>>(),
            [Path::new("/workspace/settings.txt")]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn approved_external_directories_keep_secret_files_and_aliases_masked() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        let external = directory.path().join("external");
        std::fs::create_dir(&workspace).expect("workspace directory");
        std::fs::create_dir(&external).expect("external directory");
        let secret = external.join(".env");
        std::fs::write(&secret, "token=secret").expect("secret file");
        std::fs::hard_link(&secret, workspace.join("public-alias")).expect("workspace hard link");

        let grant = WorkspaceGrant::from_admitted_path(
            &workspace,
            WorkspaceAccess::ReadWrite,
            &[ApprovedExternalPath {
                host_path: external,
                tool_path: PathBuf::from("/workspace/approved-link"),
            }],
            &[],
        )
        .expect("explicit external directory grant");
        let masked = grant
            .sensitive_mounts()
            .iter()
            .map(|mount| mount.path())
            .collect::<std::collections::HashSet<_>>();
        assert!(masked.contains(Path::new("/workspace/approved-link/.env")));
        assert!(masked.contains(Path::new("/workspace/public-alias")));
    }

    #[test]
    fn external_mount_paths_must_be_normalized_and_avoid_reserved_mounts() {
        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        let external = directory.path().join("external.txt");
        std::fs::create_dir(&workspace).expect("workspace directory");
        std::fs::write(&external, "approved").expect("external target");
        let approved = |tool_path: &Path| ApprovedExternalPath {
            host_path: external.clone(),
            tool_path: tool_path.to_path_buf(),
        };
        assert!(WorkspaceGrant::from_admitted_path(
            &workspace,
            WorkspaceAccess::ReadOnly,
            &[approved(Path::new("/workspace/.external/file.txt"))],
            &[],
        )
        .is_ok());
        for invalid in [
            Path::new("/"),
            Path::new("workspace/file.txt"),
            Path::new("/workspace/../../etc/passwd"),
            Path::new("/tmp/worker-file"),
            Path::new(crate::WORKER_BROKER_SOCKET),
        ] {
            assert!(
                WorkspaceGrant::from_admitted_path(
                    &workspace,
                    WorkspaceAccess::ReadOnly,
                    &[approved(invalid)],
                    &[],
                )
                .is_err(),
                "accepted {}",
                invalid.display()
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn workspace_origin_mounts_reject_reserved_and_ambiguous_destinations() {
        for path in [
            Path::new("relative/workspace"),
            Path::new("/"),
            Path::new("/tmp"),
            Path::new("/workspace"),
            Path::new("/workspace/nested"),
            Path::new("/usr/local/project"),
            Path::new("/home/user/../other"),
        ] {
            assert!(validate_workspace_origin_mount(path).is_err(), "accepted {path:?}");
        }
        for path in [Path::new("/home/user/project"), Path::new("/tmp/project")] {
            assert!(validate_workspace_origin_mount(path).is_ok(), "rejected {path:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn command_plan_has_fixed_runtime_and_no_ambient_network_or_environment() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary root");
        let worker_path = directory.path().join("picogent-worker");
        std::fs::write(&worker_path, b"worker").expect("worker file");
        let worker = VerifiedWorker::for_test(&worker_path).expect("verified worker");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        std::fs::write(workspace.join(".env"), "approved secret").expect("secret file");
        std::fs::create_dir(workspace.join(".ssh")).expect("private key directory");
        std::fs::write(workspace.join(".ssh/id_ed25519"), "private key").expect("private key file");
        let socket = directory.path().join("broker.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("broker socket");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .expect("private socket mode");
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
            .expect("private socket directory");
        let grant = WorkspaceGrant::from_admitted_path(
            &workspace,
            WorkspaceAccess::ReadOnly,
            &[],
            &[PathBuf::from(".env")],
        )
        .expect("workspace grant");

        let plan = bubblewrap_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
            &BrokerSocket(socket.clone()),
        )
        .expect("fixed command plan");
        let args = plan.args;
        let args = args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();

        assert!(args.iter().any(|arg| arg == "--unshare-all"));
        assert!(args.iter().any(|arg| arg == "--clearenv"));
        assert!(!args.iter().any(|arg| arg == "--share-net"));
        assert!(args.windows(3).any(|triple| triple == ["--ro-bind", "/usr", "/usr"]));
        assert!(
            args.windows(3).any(|triple| triple[0] == "--ro-bind" && triple[2] == "/workspace")
        );
        assert!(args.windows(3).any(|triple| {
            triple == ["--ro-bind", workspace.to_str().unwrap(), workspace.to_str().unwrap()]
        }));
        assert!(
            args.windows(3).any(|triple| {
                triple == ["--ro-bind", "/dev/null", "/workspace/.ssh/id_ed25519"]
            })
        );
        assert!(args.windows(3).any(|triple| {
            triple
                == ["--ro-bind", "/dev/null", workspace.join(".ssh/id_ed25519").to_str().unwrap()]
        }));
        assert!(
            !args
                .windows(3)
                .any(|triple| { triple == ["--ro-bind", "/dev/null", "/workspace/.env"] })
        );
        assert!(
            !args
                .windows(3)
                .any(|triple| triple == ["--bind", workspace.to_str().unwrap(), "/workspace"]),
            "a read-only capability must never create a writable workspace bind"
        );
        assert!(
            args.ends_with(&[linux_runtime::WORKER_EXECUTABLE.to_owned(), "__worker".to_owned()])
        );

        let brokered_browser = bubblewrap_browser_brokered_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
            &BrokerSocket(socket.clone()),
        )
        .expect("brokered browser plan");
        let brokered_args = brokered_browser
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(!brokered_args.iter().any(|arg| arg == "--share-net"));
        assert!(brokered_args.iter().any(|arg| arg == crate::WORKER_BROKER_SOCKET));
        assert!(brokered_args.ends_with(&[
            linux_runtime::WORKER_EXECUTABLE.to_owned(),
            "__browser_worker".to_owned()
        ]));

        let direct_browser = bubblewrap_browser_direct_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
        )
        .expect("direct browser plan");
        let direct_args = direct_browser
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(direct_args.iter().any(|arg| arg == "--unshare-all"));
        assert!(direct_args.iter().any(|arg| arg == "--share-net"));
        assert!(!direct_args.iter().any(|arg| arg == crate::WORKER_BROKER_SOCKET));
        assert!(direct_args.ends_with(&[
            linux_runtime::WORKER_EXECUTABLE.to_owned(),
            "__browser_worker".to_owned()
        ]));

        let off_plan = unsandboxed_worker_arguments(
            &worker,
            "__worker",
            Some(&workspace),
            Some(&BrokerSocket(socket.clone())),
        )
        .expect("explicit Off plan");
        assert_eq!(off_plan.program, worker_path.canonicalize().unwrap());
        assert_eq!(off_plan.args, ["__worker"]);
        assert_eq!(off_plan.working_directory.as_deref(), Some(workspace.as_path()));
        assert!(off_plan.environment.iter().any(|(key, value)| {
            key == "NEURUST_WORKSPACE_ROOT" && value == workspace.as_os_str()
        }));
        assert!(off_plan.environment.iter().any(|(key, value)| {
            key == "PICOGENT_SANDBOX_MODE" && value == "off"
        }));
        assert!(!off_plan.args.iter().any(|argument| argument == "--unshare-all"));

        let job_plan = bubblewrap_shell_job_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
            &BrokerSocket(socket),
        )
        .expect("fixed shell-job command plan");
        let job_args =
            job_plan.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert!(
            job_args.ends_with(&[
                linux_runtime::WORKER_EXECUTABLE.to_owned(),
                "__shell_job".to_owned()
            ])
        );

        #[cfg(target_os = "linux")]
        {
            let git_path = directory.path().join("git");
            std::fs::write(&git_path, b"git").expect("Git executable");
            std::fs::set_permissions(&git_path, std::fs::Permissions::from_mode(0o700))
                .expect("Git executable mode");
            let git_path = git_path.canonicalize().expect("canonical Git executable");
            let checkpoint_grant = WorkspaceGrant::from_admitted_path_with_executables(
                &workspace,
                WorkspaceAccess::ReadWrite,
                &[],
                &[],
                &[git_path],
            )
            .expect("checkpoint workspace grant");
            let checkpoint_plan = bubblewrap_checkpoint_arguments(
                &VerifiedBubblewrap(directory.path().join("bwrap")),
                &worker,
                &checkpoint_grant,
            )
            .expect("network-isolated checkpoint command plan");
            let checkpoint_args = checkpoint_plan
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>();

            assert!(checkpoint_args.iter().any(|arg| arg == "--unshare-all"));
            assert!(
                checkpoint_args.windows(3).any(|triple| {
                    triple == ["--bind", workspace.to_str().unwrap(), "/workspace"]
                })
            );
            assert!(checkpoint_args.windows(3).any(|triple| {
                triple == ["--bind", workspace.to_str().unwrap(), workspace.to_str().unwrap()]
            }));
            assert!(!checkpoint_args.iter().any(|arg| { arg == crate::WORKER_BROKER_SOCKET }));
            assert!(checkpoint_args.ends_with(&[
                linux_runtime::WORKER_EXECUTABLE.to_owned(),
                "__checkpoint_worker".to_owned(),
            ]));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn external_approval_mounts_only_the_pinned_target() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary root");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        let outside = directory.path().join("outside");
        std::fs::create_dir(&outside).expect("external directory");
        let secret = outside.join("approved.txt");
        std::fs::write(&secret, "approved").expect("approved file");
        let sibling = outside.join("sibling.txt");
        std::fs::write(&sibling, "not approved").expect("unapproved sibling");

        let executable = std::env::current_exe()
            .expect("test executable path")
            .canonicalize()
            .expect("canonical test executable");
        let grant = WorkspaceGrant::from_admitted_path_with_executables(
            &workspace,
            WorkspaceAccess::ReadOnly,
            &[ApprovedExternalPath {
                host_path: secret.clone(),
                tool_path: Path::new("/workspace/.external/approved.txt").to_path_buf(),
            }],
            &[],
            std::slice::from_ref(&executable),
        )
        .expect("exact external file grant");
        let broker_dir = directory.path().join("broker");
        std::fs::create_dir(&broker_dir).expect("broker directory");
        std::fs::set_permissions(&broker_dir, std::fs::Permissions::from_mode(0o700))
            .expect("private broker directory");
        let socket = broker_dir.join("broker.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("broker socket");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .expect("private broker socket");
        let worker_path = directory.path().join("worker");
        std::fs::write(&worker_path, b"worker").expect("worker binary");
        let worker = VerifiedWorker::for_test(&worker_path).expect("verified test worker");

        let plan = bubblewrap_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
            &BrokerSocket(socket),
        )
        .expect("pinned bind plan");
        let args =
            plan.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let fd = plan.inherited_fds[0].to_string();
        assert!(args.windows(3).any(|triple| {
            triple == ["--ro-bind-fd", fd.as_str(), "/workspace/.external/approved.txt"]
        }));
        assert!(args.windows(3).any(|triple| {
            triple
                == [
                    "--ro-bind-fd",
                    fd.as_str(),
                    workspace.join(".external/approved.txt").to_str().unwrap(),
                ]
        }));
        assert!(
            args.windows(3).any(|triple| {
                triple == ["--ro-bind-fd", fd.as_str(), secret.to_str().unwrap()]
            })
        );
        let executable_fd = plan.inherited_fds[1].to_string();
        assert!(args.windows(3).any(|triple| {
            triple
                == [
                    "--ro-bind-fd",
                    executable_fd.as_str(),
                    Path::new(crate::EXECUTABLES_DIRECTORY)
                        .join("0")
                        .to_str()
                        .expect("UTF-8 executable mount path"),
                ]
        }));
        assert!(plan.inherited_fds.contains(&fd.parse().expect("external fd")));
        assert!(plan.inherited_fds.contains(&executable_fd.parse().expect("executable fd")));
        assert!(!args.iter().any(|arg| arg == sibling.to_str().unwrap()));
        assert!(args.iter().any(|arg| arg == "--dir"));
        assert!(!args.windows(3).any(|triple| {
            matches!(triple[0].as_str(), "--bind" | "--ro-bind")
                && triple[1] == outside.to_str().unwrap()
        }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linked_worktree_approval_mounts_only_the_pinned_common_directory() {
        let directory = tempfile::Builder::new()
            .prefix("picogent-checkpoint-test-")
            .tempdir_in("/var/tmp")
            .expect("temporary root outside the reserved /tmp mount");
        let workspace = directory.path().join("worktree");
        let common = directory.path().join("main-repo").join(".git");
        std::fs::create_dir_all(&workspace).expect("workspace directory");
        std::fs::create_dir_all(&common).expect("Git common directory");
        let git = directory.path().join("git");
        std::fs::write(&git, b"git").expect("Git executable");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700))
            .expect("executable Git fixture");
        let git = git.canonicalize().expect("canonical Git executable");
        let grant = WorkspaceGrant::from_admitted_path_with_executables(
            &workspace,
            WorkspaceAccess::ReadWrite,
            &[],
            &[],
            &[git],
        )
        .expect("workspace grant")
        .with_checkpoint_git_dir(Some(&common))
        .expect("explicit external Git directory grant");
        let worker_file = directory.path().join("worker");
        std::fs::write(&worker_file, b"worker").expect("worker image");
        let worker = VerifiedWorker::for_test(&worker_file).expect("verified worker");
        let plan = bubblewrap_checkpoint_arguments(
            &VerifiedBubblewrap(directory.path().join("bwrap")),
            &worker,
            &grant,
        )
        .expect("checkpoint sandbox plan");
        let args =
            plan.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let fd = plan.inherited_fds[0].to_string();
        assert!(
            args.windows(3)
                .any(|triple| { triple == ["--bind-fd", fd.as_str(), common.to_str().unwrap()] })
        );
        assert!(plan.inherited_fds.contains(&fd.parse().expect("external fd")));
    }
}
