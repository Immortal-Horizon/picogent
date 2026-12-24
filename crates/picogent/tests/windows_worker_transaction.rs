#![cfg(windows)]
#![allow(unsafe_code)]

use neurust::tool::{ToolContext, ToolExecutionCapabilities, ToolExecutor};
use picogent_tools::tool::read::ReadTool;
use picogent_tools::tool::shell::ShellTool;
use picogent_tools::tool::write::WriteTool;
use sha2::{Digest, Sha256};
use std::mem::size_of_val;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::process::Command;
use std::ptr;
use std::sync::Arc;
use windows_sys::Win32::Security::Isolation::DeleteAppContainerProfile;
use windows_sys::Win32::Security::{
    GetLengthSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

struct RegisteredProfile(Vec<u16>);

impl Drop for RegisteredProfile {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the nul-terminated name of this test's registered profile.
        unsafe { DeleteAppContainerProfile(self.0.as_ptr()) };
    }
}

fn register_workspace_profile(workspace: &Path, executable: &Path) -> RegisteredProfile {
    let workspace = workspace.canonicalize().unwrap();
    let mut token = ptr::null_mut();
    // SAFETY: the current process pseudo-handle is valid and `token` is writable.
    let token_opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    assert_ne!(token_opened, 0);
    // SAFETY: OpenProcessToken returned an owned token handle on success.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut storage = [0usize; 128];
    let mut length = 0;
    // SAFETY: storage is writable and large enough for TOKEN_USER; the API reports its size.
    let token_information_read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            size_of_val(&storage) as u32,
            &mut length,
        )
    };
    assert_ne!(token_information_read, 0);
    // SAFETY: GetTokenInformation populated storage with a valid TOKEN_USER record.
    let user = unsafe { (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut digest = Sha256::new();
    // SAFETY: the SID pointer is owned by the live token and GetLengthSid returns its byte size.
    digest.update(unsafe {
        std::slice::from_raw_parts(user.cast::<u8>(), GetLengthSid(user) as usize)
    });
    for unit in workspace.as_os_str().encode_wide() {
        digest.update(unit.to_le_bytes());
    }
    let digest = format!("{:x}", digest.finalize());
    let name: Vec<u16> =
        format!("picogent.v1.{}", &digest[..40]).encode_utf16().chain(Some(0)).collect();

    let output = Command::new(executable)
        .arg("worker-register")
        .current_dir(&workspace)
        .output()
        .expect("run AppContainer profile registration command");
    assert!(
        output.status.success(),
        "profile registration failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    RegisteredProfile(name)
}

#[tokio::test]
async fn real_worker_reads_only_through_the_workspace_broker() {
    const SECRET: &str = "integration-secret-must-not-be-readable";
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("visible.txt"), "brokered Windows read").unwrap();
    std::fs::write(workspace.join(".env"), SECRET).unwrap();
    let executable = Path::new(env!("CARGO_BIN_EXE_picogent"));
    let _profile = register_workspace_profile(&workspace, executable);

    let identity = Arc::new(neurust::identity::Identity::anonymous());
    let mut context = ToolContext {
        workspace_fs: None,
        identity: identity.clone(),
        subagent: None,
        interaction: None,
        interrupt: None,
        shell: None,
        session_id: "ses_windows_integration".into(),
        message_id: "msg_windows_integration".into(),
        call_id: "call_windows_integration".into(),
        agent: neurust::agent::Agent::fallback(),
        cwd: workspace.clone(),
        workspace_root: workspace.clone(),
        bus: neurust::bus::Bus::new(8),
        permissions: None,
    };
    let executor =
        picogent_engine::WindowsSandboxExecutor::new().with_worker_executable(executable);
    let output = executor
        .execute(
            Arc::new(ReadTool),
            &context,
            serde_json::json!({"path": "visible.txt"}),
            ToolExecutionCapabilities::default(),
        )
        .await
        .expect("execute the real Picogent worker and WorkspaceFs transaction");

    assert!(output.text.contains("brokered Windows read"), "unexpected worker output: {output:?}");

    context.call_id = "call_windows_secret_denial".into();
    let error = executor
        .execute(
            Arc::new(ReadTool),
            &context,
            serde_json::json!({"path": ".env"}),
            ToolExecutionCapabilities::default(),
        )
        .await
        .expect_err("the broker must hide common secret files from the worker");
    assert!(
        !format!("{error:?}").contains(SECRET),
        "secret contents appeared in the denied result: {error:?}"
    );

    context.call_id = "call_windows_brokered_write".into();
    executor
        .execute(
            Arc::new(WriteTool::new(Default::default())),
            &context,
            serde_json::json!({"path": "created.txt", "content": "brokered write"}),
            ToolExecutionCapabilities::default(),
        )
        .await
        .expect("the read-write capability must permit workspace writes");
    assert_eq!(std::fs::read_to_string(workspace.join("created.txt")).unwrap(), "brokered write");

    let sibling = workspace.parent().unwrap().join("outside.txt");
    std::fs::write(&sibling, "outside remains unchanged").unwrap();
    context.call_id = "call_windows_workspace_escape".into();
    let error = executor
        .execute(
            Arc::new(WriteTool::new(Default::default())),
            &context,
            serde_json::json!({"path": "../outside.txt", "content": "escaped"}),
            ToolExecutionCapabilities::default(),
        )
        .await
        .expect_err("the broker must reject writes outside the selected workspace");
    assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "outside remains unchanged");
    let _ = std::fs::remove_file(sibling);
    assert!(
        !format!("{error:?}").contains("escaped"),
        "rejected workspace escape disclosed the write payload: {error:?}"
    );
}

#[tokio::test]
async fn degraded_shell_worker_uses_only_its_pregranted_workspace_acl() {
    const SECRET: &str = "degraded-shell-can-read-workspace-secret";
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join(".env"), SECRET).unwrap();
    let executable = Path::new(env!("CARGO_BIN_EXE_picogent"));
    let _profile = register_workspace_profile(&workspace, executable);

    let sid = Command::new(executable)
        .arg("worker-sid")
        .current_dir(&workspace)
        .output()
        .expect("read the registered AppContainer SID");
    assert!(sid.status.success(), "{}", String::from_utf8_lossy(&sid.stderr));
    let sid = String::from_utf8(sid.stdout).unwrap().trim().to_owned();
    let icacls = std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
        .join("System32")
        .join("icacls.exe");
    let grant = Command::new(icacls)
        .arg(&workspace)
        .args(["/grant", &format!("*{sid}:(OI)(CI)M")])
        .output()
        .expect("pre-grant the AppContainer workspace ACL");
    assert!(grant.status.success(), "{}", String::from_utf8_lossy(&grant.stderr));

    let identity = Arc::new(neurust::identity::Identity::anonymous());
    let context = ToolContext {
        workspace_fs: None,
        identity: identity.clone(),
        subagent: None,
        interaction: None,
        interrupt: None,
        shell: None,
        session_id: "ses_windows_degraded_shell".into(),
        message_id: "msg_windows_degraded_shell".into(),
        call_id: "call_windows_degraded_shell".into(),
        agent: neurust::agent::Agent::fallback(),
        cwd: workspace.clone(),
        workspace_root: workspace.clone(),
        bus: neurust::bus::Bus::new(8),
        permissions: None,
    };
    let executor =
        picogent_engine::WindowsSandboxExecutor::new().with_worker_executable(executable);
    let shell = neurust::config::ShellConfig::default();
    let mut capabilities = ToolExecutionCapabilities::default();
    capabilities.sandbox_modes.insert(
        "shell".into(),
        neurust::permission::SandboxSelection {
            mode: neurust::permission::SandboxMode::Minimal,
            acknowledged: true,
            ..Default::default()
        },
    );
    let output = executor
        .execute(
            Arc::new(ShellTool::new(shell)),
            &context,
            serde_json::json!({
                "command": "Get-Content -Raw (Join-Path $env:NEURUST_WORKSPACE_ROOT '.env')",
            }),
            capabilities,
        )
        .await
        .expect("execute a foreground command inside the degraded AppContainer");

    assert!(output.text.contains(SECRET), "unexpected shell output: {output:?}");
}
