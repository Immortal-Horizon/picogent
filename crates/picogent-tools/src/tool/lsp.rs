//! Read-only language-server tools and their one-shot worker entry point.

use futures_util::future::BoxFuture;
use neurust_core::error::Error;
use neurust_core::error::Result as NeurustResult;
use neurust_core::tool::worker::{
    DefaultResourceLimits, PROTOCOL_VERSION, WorkerFailureKind, WorkerOutcome, WorkerRequest,
    WorkerResponse, WorkerSpec, WorkspaceAccess, read_request_or_eof, write_response,
};
use neurust_core::tool::{Tool, ToolContext, ToolOutput};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{stdin, stdout};

pub const WORKER_ID: &str = "picogent.lsp";
const MAX_SERVERS: usize = 16;
const MAX_ARGUMENTS: usize = 64;
const MAX_ARGUMENT_BYTES: usize = 2048;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ServerConfig {
    id: String,
    name: String,
    executable: PathBuf,
    args: Vec<String>,
    language_id: String,
    extensions: Vec<String>,
}

struct KnownServer {
    id: &'static str,
    name: &'static str,
    executable: &'static str,
    args: &'static [&'static str],
    language_id: &'static str,
    extensions: &'static [&'static str],
}

const KNOWN_SERVERS: &[KnownServer] = &[
    KnownServer {
        id: "rust_analyzer",
        name: "rust-analyzer",
        executable: "rust-analyzer",
        args: &[],
        language_id: "rust",
        extensions: &["rs"],
    },
    KnownServer {
        id: "clangd",
        name: "clangd",
        executable: "clangd",
        args: &[],
        language_id: "c",
        extensions: &["c", "h", "cc", "cpp", "cxx", "hpp", "hxx"],
    },
    KnownServer {
        id: "gopls",
        name: "gopls",
        executable: "gopls",
        args: &["serve"],
        language_id: "go",
        extensions: &["go"],
    },
    KnownServer {
        id: "pyright",
        name: "pyright",
        executable: "pyright-langserver",
        args: &["--stdio"],
        language_id: "python",
        extensions: &["py", "pyi"],
    },
    KnownServer {
        id: "typescript",
        name: "typescript-language-server",
        executable: "typescript-language-server",
        args: &["--stdio"],
        language_id: "typescript",
        extensions: &["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"],
    },
];

/// Finds supported language-server executables on the daemon's inherited PATH.
/// No binary is downloaded and no server starts until the model calls its tool.
pub fn discover() -> std::result::Result<Vec<Arc<dyn Tool>>, String> {
    #[cfg(any(target_os = "linux", windows))]
    {
        discover_in_path(&std::env::var_os("PATH").unwrap_or_default())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Ok(Vec::new())
    }
}

#[cfg(any(target_os = "linux", windows, test))]
fn discover_in_path(
    path_value: &std::ffi::OsStr,
) -> std::result::Result<Vec<Arc<dyn Tool>>, String> {
    let directories = std::env::split_paths(path_value).collect::<Vec<_>>();
    let mut discovered = Vec::new();
    for known in KNOWN_SERVERS {
        let executable = find_executable(known.executable, &directories);
        let Some(executable) = executable else { continue };
        let config = ServerConfig {
            id: known.id.to_owned(),
            name: known.name.to_owned(),
            executable,
            args: known.args.iter().map(|arg| (*arg).to_owned()).collect(),
            language_id: known.language_id.to_owned(),
            extensions: known.extensions.iter().map(|extension| (*extension).to_owned()).collect(),
        };
        discovered.push(Arc::new(LspTool::new(config)) as Arc<dyn Tool>);
        if discovered.len() > MAX_SERVERS {
            return Err(format!("more than {MAX_SERVERS} language servers were discovered"));
        }
    }
    Ok(discovered)
}

#[cfg(any(target_os = "linux", windows, test))]
fn find_executable(name: &str, directories: &[PathBuf]) -> Option<PathBuf> {
    #[cfg(windows)]
    let candidates = [format!("{name}.exe"), format!("{name}.com")];
    #[cfg(not(windows))]
    let candidates = [name.to_owned()];
    directories.iter().find_map(|directory| {
        candidates.iter().find_map(|candidate| {
            let path = directory.join(candidate);
            let canonical = path.canonicalize().ok()?;
            let metadata = canonical.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o111 == 0 {
                    return None;
                }
            }
            Some(canonical)
        })
    })
}

struct LspTool {
    config: ServerConfig,
    tool_name: &'static str,
}

impl LspTool {
    fn new(config: ServerConfig) -> Self {
        let tool_name = intern(format!("lsp_{}", config.id));
        Self { config, tool_name }
    }
}

impl Tool for LspTool {
    fn name(&self) -> &'static str {
        self.tool_name
    }

    fn description(&self) -> &'static str {
        intern(format!(
            "Query the installed {} language server for diagnostics, navigation, symbols, rename edits, or code actions.",
            self.config.name
        ))
    }

    fn guidance(&self) -> &'static str {
        "Use zero-based line and UTF-16 character positions for definition, references, and hover. Language-server calls are read-only and use files inside the workspace."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "operation": {"type": "string", "enum": ["diagnostics", "definition", "references", "hover", "symbols", "rename", "code_actions"]},
                "path": {"type": "string", "description": "Workspace-relative source file path."},
                "line": {"type": "integer", "minimum": 0},
                "character": {"type": "integer", "minimum": 0},
                "new_name": {"type": "string", "minLength": 1, "maxLength": 256},
                "apply": {"type": "boolean", "description": "For rename or code_actions, create a checkpoint and apply a returned workspace edit."},
                "action_index": {"type": "integer", "minimum": 0, "maximum": 255, "description": "For code_actions, select the returned action to apply."}
            },
            "required": ["operation", "path"],
            "additionalProperties": false
        })
    }

    fn worker_spec(&self) -> Option<WorkerSpec> {
        Some(
            WorkerSpec::new(
                WORKER_ID,
                serde_json::to_value(&self.config).unwrap_or(Value::Null),
                WorkspaceAccess::ReadOnly,
                DefaultResourceLimits {
                    memory_bytes: 1024 * 1024 * 1024,
                    process_count: 8,
                    output_bytes: MAX_OUTPUT_BYTES as u32,
                },
                90_000,
                120_000,
            )
            .with_sandbox_capability("lsp"),
        )
    }

    fn permission_resources(&self, context: &ToolContext, input: &Value) -> Vec<String> {
        let mut resources = vec![self.config.executable.to_string_lossy().into_owned()];
        if let Some(path) = input.get("path").and_then(Value::as_str) {
            resources.push(path.to_owned());
            if let Ok(relative) = safe_relative(path) {
                resources
                    .push(context.workspace_root.join(relative).to_string_lossy().into_owned());
            }
        }
        if input.get("apply").and_then(Value::as_bool).unwrap_or(false) {
            resources.push(context.workspace_root.to_string_lossy().into_owned());
        }
        resources
    }

    fn task_resources(&self, context: &ToolContext, input: &Value) -> Vec<String> {
        self.permission_resources(context, input)
    }

    fn boundary_path(&self, context: &ToolContext, input: &Value) -> Option<PathBuf> {
        let relative = safe_relative(input.get("path")?.as_str()?).ok()?;
        Some(context.workspace_root.join(relative))
    }

    fn network_access(
        &self,
        _context: &ToolContext,
        _input: &Value,
    ) -> neurust_core::tool::NetworkAccess {
        neurust_core::tool::NetworkAccess::None
    }

    fn worker_input(&self, input: &Value) -> std::result::Result<Value, String> {
        validate_input(input)?;
        Ok(input.clone())
    }

    fn workspace_write_paths(&self, context: &ToolContext, input: &Value) -> Vec<PathBuf> {
        if !input.get("apply").and_then(Value::as_bool).unwrap_or(false) {
            return Vec::new();
        }
        input
            .get("path")
            .and_then(Value::as_str)
            .and_then(|path| safe_relative(path).ok())
            .map(|path| vec![context.workspace_root.join(path)])
            .unwrap_or_default()
    }

    fn may_write_workspace(&self, input: &Value) -> bool {
        input.get("apply").and_then(Value::as_bool).unwrap_or(false)
    }

    fn escalation_checks(
        &self,
        context: &ToolContext,
        input: &Value,
    ) -> Vec<(String, Vec<String>)> {
        if !input.get("apply").and_then(Value::as_bool).unwrap_or(false) {
            return Vec::new();
        }
        vec![("lsp_write".to_owned(), self.permission_resources(context, input))]
    }

    fn execute<'a>(
        &'a self,
        _context: &'a ToolContext,
        _input: Value,
    ) -> BoxFuture<'a, NeurustResult<ToolOutput>> {
        Box::pin(async { Err(Error::tool("lsp", "requires the isolated LSP worker route")) })
    }
}

fn validate_input(input: &Value) -> std::result::Result<(), String> {
    let object = input.as_object().ok_or("LSP input must be an object")?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "operation" | "path" | "line" | "character" | "new_name" | "apply" | "action_index"
        )
    }) {
        return Err("LSP input contains an unsupported field".into());
    }
    let operation =
        input.get("operation").and_then(Value::as_str).ok_or("LSP operation is required")?;
    crate::lsp_protocol::Operation::parse(operation)?;
    let path = input.get("path").and_then(Value::as_str).ok_or("LSP path is required")?;
    safe_relative(path)?;
    let needs_position =
        matches!(operation, "definition" | "references" | "hover" | "rename" | "code_actions");
    if needs_position
        && (input.get("line").and_then(Value::as_u64).is_none()
            || input.get("character").and_then(Value::as_u64).is_none())
    {
        return Err("this LSP operation requires nonnegative line and character values".into());
    }
    if !needs_position && (input.get("line").is_some() || input.get("character").is_some()) {
        return Err("line and character are only valid for position-based LSP operations".into());
    }
    if operation == "rename" {
        let new_name = input.get("new_name").and_then(Value::as_str).unwrap_or_default();
        if new_name.is_empty() || new_name.len() > 256 || new_name.contains('\0') {
            return Err("rename requires a nonempty new_name of at most 256 bytes".into());
        }
    } else if input.get("new_name").is_some() {
        return Err("new_name is only valid for rename".into());
    }
    if input.get("apply").and_then(Value::as_bool).unwrap_or(false)
        && !matches!(operation, "rename" | "code_actions")
    {
        return Err("apply is only valid for rename or code_actions".into());
    }
    if let Some(action_index) = input.get("action_index")
        && (operation != "code_actions"
            || action_index.as_u64().is_none()
            || action_index.as_u64().is_some_and(|index| index > 255))
    {
        return Err(
            "action_index is only valid for code_actions and must be between 0 and 255".into()
        );
    }
    Ok(())
}

fn safe_relative(path: &str) -> std::result::Result<PathBuf, String> {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return Err("LSP path is empty or too long".into());
    }
    let path = Path::new(path);
    if path.is_absolute()
        || path.components().any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("LSP path must be a normalized workspace-relative path".into());
    }
    Ok(path.to_path_buf())
}

fn intern(value: String) -> &'static str {
    static VALUES: OnceLock<Mutex<std::collections::HashMap<String, &'static str>>> =
        OnceLock::new();
    let values = VALUES.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut values = values.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = values.get(&value) {
        return existing;
    }
    let stable: &'static str = Box::leak(value.clone().into_boxed_str());
    values.insert(value, stable);
    stable
}

/// Runs the LSP worker protocol on standard input and output.
pub async fn run_stdio() -> std::result::Result<(), String> {
    let mut input = stdin();
    let mut output = stdout();
    let mut server = None;
    while let Some(request) = read_request_or_eof(&mut input).await? {
        let result = run_request(&request, &mut server).await;
        if result.is_err()
            && let Some(server) = server.take()
        {
            let _ = server.shutdown().await;
        }
        let response = WorkerResponse {
            protocol: PROTOCOL_VERSION,
            execution_id: request.execution_id.clone(),
            fence_generation: request.fence_generation,
            call_id: request.call_id.clone(),
            outcome: match result {
                Ok(output) => WorkerOutcome::Completed { output },
                Err((kind, message)) => WorkerOutcome::Failed { kind, message },
            },
        };
        write_response(&mut output, &request, &response)
            .await
            .map_err(|error| error.to_string())?;
    }
    if let Some(server) = server {
        let _ = server.shutdown().await;
    }
    Ok(())
}

async fn run_request(
    request: &WorkerRequest,
    server: &mut Option<crate::lsp_protocol::PersistentServer>,
) -> std::result::Result<ToolOutput, (WorkerFailureKind, String)> {
    let fail_setup = |message: String| (WorkerFailureKind::Setup, message);
    if request.tool.id != WORKER_ID {
        return Err(fail_setup("LSP worker received an unknown worker ID".into()));
    }
    if request.capabilities.workspace != WorkspaceAccess::ReadOnly {
        return Err(fail_setup("LSP worker requires read-only workspace access".into()));
    }
    if !request.capabilities.egress.is_empty() {
        return Err(fail_setup("LSP worker does not support network access".into()));
    }
    validate_input(&request.input).map_err(fail_setup)?;
    let config: ServerConfig = serde_json::from_value(request.tool.config.clone())
        .map_err(|error| fail_setup(format!("LSP server configuration is invalid: {error}")))?;
    if config.args.len() > MAX_ARGUMENTS
        || config.args.iter().any(|arg| arg.len() > MAX_ARGUMENT_BYTES || arg.contains('\0'))
    {
        return Err(fail_setup("LSP server arguments exceed their limits".into()));
    }
    let workspace = request
        .capabilities
        .workspace_origin
        .as_deref()
        .ok_or_else(|| fail_setup("LSP worker has no workspace root".into()))?;
    let relative =
        safe_relative(request.input["path"].as_str().unwrap_or_default()).map_err(fail_setup)?;
    let document = workspace.join(relative);
    let extension = document.extension().and_then(std::ffi::OsStr::to_str).unwrap_or_default();
    if !config.extensions.iter().any(|candidate| candidate == extension) {
        return Err(fail_setup(format!("{} does not support .{extension} files", config.name)));
    }
    let operation = crate::lsp_protocol::Operation::parse(
        request.input["operation"].as_str().unwrap_or_default(),
    )
    .map_err(fail_setup)?;
    let line = request
        .input
        .get("line")
        .and_then(Value::as_u64)
        .map(u64::try_into)
        .transpose()
        .map_err(|_| fail_setup("LSP line is too large".into()))?;
    let character = request
        .input
        .get("character")
        .and_then(Value::as_u64)
        .map(u64::try_into)
        .transpose()
        .map_err(|_| fail_setup("LSP character is too large".into()))?;
    let new_name = request.input.get("new_name").and_then(Value::as_str);
    if server.is_none() {
        *server = Some(
            crate::lsp_protocol::PersistentServer::start(
                &config.executable,
                &config.args,
                workspace,
                &config.language_id,
                &Value::Null,
            )
            .await
            .map_err(fail_setup)?,
        );
    }
    let result = server
        .as_mut()
        .expect("persistent LSP server initialized")
        .query(crate::lsp_protocol::Query {
            workspace,
            document: &document,
            language_id: &config.language_id,
            operation,
            line,
            character,
            new_name,
            initialization_options: &Value::Null,
        })
        .await
        .map_err(|error| (WorkerFailureKind::Tool, error))?;
    let text = serde_json::to_string_pretty(&result)
        .map_err(|error| (WorkerFailureKind::Tool, error.to_string()))?;
    if text.len() > MAX_OUTPUT_BYTES {
        return Err((
            WorkerFailureKind::Tool,
            "LSP result exceeds the 256 KiB output limit".into(),
        ));
    }
    let action_index = request.input.get("action_index").and_then(Value::as_u64);
    let (workspace_edit, workspace_edit_count) =
        crate::lsp_protocol::workspace_edit_from_result(operation, &result, action_index);
    let capabilities =
        server.as_ref().map(|server| server.capabilities().clone()).unwrap_or(Value::Null);
    Ok(ToolOutput {
        text,
        attachments: Vec::new(),
        metadata: json!({
            "server": config.name,
            "operation": request.input["operation"],
            "workspace_edit": workspace_edit,
            "workspace_edit_count": workspace_edit_count,
            "capabilities": capabilities,
            "checkpoint_required": request.input.get("apply").and_then(Value::as_bool).unwrap_or(false),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_only_supported_servers_already_on_path() {
        let directory = tempfile::tempdir().expect("temporary PATH directory");
        #[cfg(windows)]
        let server_name = "rust-analyzer.exe";
        #[cfg(not(windows))]
        let server_name = "rust-analyzer";
        std::fs::write(directory.path().join(server_name), b"fixture")
            .expect("create discovered executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                directory.path().join(server_name),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("mark fixture executable");
        }

        let path = std::env::join_paths([directory.path()]).expect("fixture PATH");
        let tools = discover_in_path(&path).expect("discover supported server");

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "lsp_rust_analyzer");
        assert!(tools[0].worker_spec().is_some());
    }

    #[test]
    fn rejects_non_normalized_workspace_paths() {
        for path in ["", "../outside.rs", "sub/../source.rs", "/etc/passwd"] {
            assert!(safe_relative(path).is_err(), "accepted {path:?}");
        }
        assert_eq!(safe_relative("src/main.rs").unwrap(), PathBuf::from("src/main.rs"));
    }
}
