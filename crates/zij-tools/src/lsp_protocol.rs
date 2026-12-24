//! Bounded Content-Length framing for language-server JSON-RPC messages.

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::{Duration, Instant};
use url::Url;

const MAX_HEADER_BYTES: usize = 8 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_DOCUMENT_BYTES: u64 = 2 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const PUSH_DIAGNOSTICS_GRACE: Duration = Duration::from_secs(5);

/// A read-only operation supported by the first LSP integration slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Diagnostics,
    Definition,
    References,
    Hover,
    Symbols,
    Rename,
    CodeActions,
}

/// Inputs for one read-only request to a configured language server.
pub struct Query<'a> {
    pub workspace: &'a Path,
    pub document: &'a Path,
    pub language_id: &'a str,
    pub operation: Operation,
    pub line: Option<u32>,
    pub character: Option<u32>,
    pub new_name: Option<&'a str>,
    pub initialization_options: &'a Value,
}

impl Operation {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "diagnostics" => Ok(Self::Diagnostics),
            "definition" => Ok(Self::Definition),
            "references" => Ok(Self::References),
            "hover" => Ok(Self::Hover),
            "symbols" => Ok(Self::Symbols),
            "rename" => Ok(Self::Rename),
            "code_actions" => Ok(Self::CodeActions),
            _ => {
                Err("operation must be diagnostics, definition, references, hover, symbols, rename, or code_actions"
                    .into())
            }
        }
    }
}

/// Starts one configured language server, performs one read-only request, and
/// shuts the process down. The caller must run this inside its selected worker
/// boundary; this function deliberately does not create a separate sandbox.
pub async fn query_server(
    executable: &Path,
    args: &[String],
    query: Query<'_>,
) -> Result<Value, String> {
    query_server_with_timeouts(executable, args, query, REQUEST_TIMEOUT, SHUTDOWN_TIMEOUT).await
}

/// Extracts a selected workspace edit from a rename or code-action response.
/// Code actions must be selected explicitly when the server returns more than
/// one actionable edit. The edit remains JSON until the guarded host path
/// applies it.
pub fn workspace_edit_from_result(
    operation: Operation,
    result: &Value,
    action_index: Option<u64>,
) -> (Option<Value>, usize) {
    match operation {
        Operation::Rename => {
            (result.is_object().then(|| result.clone()), if result.is_object() { 1 } else { 0 })
        }
        Operation::CodeActions => {
            let Some(actions) = result.as_array() else { return (None, 0) };
            let edits = actions
                .iter()
                .filter_map(|action| action.get("edit").filter(|value| value.is_object()))
                .collect::<Vec<_>>();
            let selected = match (action_index, edits.len()) {
                (Some(index), _) => actions
                    .get(index as usize)
                    .and_then(|action| action.get("edit"))
                    .filter(|value| value.is_object())
                    .cloned(),
                (None, 1) => edits.first().cloned().cloned(),
                _ => None,
            };
            (selected, edits.len())
        }
        _ => (None, 0),
    }
}

/// Applies a bounded LSP workspace edit after the caller has created its
/// guarded checkpoint. Only file URIs inside `workspace` are accepted.
pub fn apply_workspace_edit(workspace: &Path, edit: &Value) -> Result<Vec<PathBuf>, String> {
    const MAX_FILES: usize = 64;
    const MAX_EDITS: usize = 512;
    const MAX_BYTES: usize = 8 * 1024 * 1024;
    let changes = edit
        .get("changes")
        .and_then(Value::as_object)
        .ok_or_else(|| "LSP workspace edit must contain a `changes` map".to_owned())?;
    if changes.len() > MAX_FILES {
        return Err("LSP workspace edit changes too many files".into());
    }
    let workspace = workspace
        .canonicalize()
        .map_err(|error| format!("cannot resolve LSP edit workspace: {error}"))?;
    if !workspace.is_dir() {
        return Err("LSP edit workspace is not a directory".into());
    }
    struct PreparedEdit {
        path: PathBuf,
        original: String,
        updated: String,
    }
    let mut prepared = Vec::with_capacity(changes.len());
    let mut applied = Vec::new();
    let mut total_edits = 0usize;
    let mut total_bytes = 0usize;
    for (uri, edits) in changes {
        let url = Url::parse(uri).map_err(|error| format!("invalid LSP edit URI: {error}"))?;
        let path = url
            .to_file_path()
            .map_err(|()| "LSP workspace edit URI is not a local file".to_owned())?
            .canonicalize()
            .map_err(|error| format!("cannot resolve LSP edit target: {error}"))?;
        if !path.starts_with(&workspace) || !path.is_file() {
            return Err("LSP workspace edit target is outside the workspace".into());
        }
        let metadata = std::fs::metadata(&path).map_err(|error| {
            format!("cannot inspect LSP edit target {}: {error}", path.display())
        })?;
        if metadata.len() > MAX_BYTES as u64 {
            return Err("LSP workspace edit target exceeds the 8 MiB limit".into());
        }
        let entries = edits.as_array().ok_or_else(|| "LSP file edits must be arrays".to_owned())?;
        total_edits = total_edits.saturating_add(entries.len());
        if total_edits > MAX_EDITS {
            return Err("LSP workspace edit contains too many edits".into());
        }
        let original = std::fs::read_to_string(&path)
            .map_err(|error| format!("cannot read LSP edit target {}: {error}", path.display()))?;
        total_bytes = total_bytes.saturating_add(original.len());
        if total_bytes > MAX_BYTES {
            return Err("LSP workspace edit exceeds the 8 MiB limit".into());
        }
        let mut replacements = Vec::with_capacity(entries.len());
        for entry in entries {
            let range =
                entry.get("range").ok_or_else(|| "LSP text edit has no range".to_owned())?;
            let start = position_to_byte(&original, range.get("start"))?;
            let end = position_to_byte(&original, range.get("end"))?;
            if end < start {
                return Err("LSP text edit range ends before it starts".into());
            }
            let text = entry
                .get("newText")
                .and_then(Value::as_str)
                .ok_or_else(|| "LSP text edit has no newText".to_owned())?;
            total_bytes = total_bytes.saturating_add(text.len());
            replacements.push((start, end, text.to_owned()));
        }
        replacements.sort_by(|left, right| right.0.cmp(&left.0).then(right.1.cmp(&left.1)));
        for pair in replacements.windows(2) {
            if pair[1].1 > pair[0].0 {
                return Err("LSP workspace edit contains overlapping text ranges".into());
            }
        }
        let mut updated = original.clone();
        for (start, end, text) in replacements {
            updated.replace_range(start..end, &text);
        }
        total_bytes = total_bytes.saturating_add(updated.len());
        if total_bytes > MAX_BYTES {
            return Err("LSP workspace edit exceeds the 8 MiB limit".into());
        }
        prepared.push(PreparedEdit { path, original, updated });
    }
    let rollback_written = |written: &PreparedEdit| -> Result<(), String> {
        let current_path = written.path.canonicalize().map_err(|error| error.to_string())?;
        if current_path != written.path || !current_path.starts_with(&workspace) {
            return Err("target changed outside the workspace during rollback".to_owned());
        }
        let current = std::fs::read_to_string(&current_path).map_err(|error| error.to_string())?;
        if current != written.updated {
            return Err("target changed during rollback".to_owned());
        }
        std::fs::write(&current_path, &written.original).map_err(|error| error.to_string())
    };
    for edit in &prepared {
        let current_path = edit.path.canonicalize().map_err(|error| {
            format!("cannot revalidate LSP edit target {}: {error}", edit.path.display())
        })?;
        if current_path != edit.path || !current_path.starts_with(&workspace) {
            return Err("LSP edit target changed outside the workspace before writing".into());
        }
        let current = std::fs::read_to_string(&current_path).map_err(|error| {
            format!("cannot re-read LSP edit target {}: {error}", edit.path.display())
        })?;
        if current != edit.original {
            return Err(format!("LSP edit target changed while preparing {}", edit.path.display()));
        }
    }
    for edit in &prepared {
        let current_path = edit.path.canonicalize().map_err(|error| {
            format!("cannot revalidate LSP edit target {}: {error}", edit.path.display())
        })?;
        if current_path != edit.path || !current_path.starts_with(&workspace) {
            return Err("LSP edit target changed outside the workspace before writing".into());
        }
        let current = std::fs::read_to_string(&current_path).map_err(|error| {
            format!("cannot re-read LSP edit target {}: {error}", edit.path.display())
        })?;
        if current != edit.original {
            let mut rollback_errors = Vec::new();
            for written in &prepared[..applied.len()] {
                if let Err(rollback) = rollback_written(written) {
                    rollback_errors.push(format!("{}: {rollback}", written.path.display()));
                }
            }
            let suffix = if rollback_errors.is_empty() {
                String::new()
            } else {
                format!("; rollback failed for {}", rollback_errors.join(", "))
            };
            return Err(format!(
                "LSP edit target changed before writing {}{suffix}",
                edit.path.display()
            ));
        }
        if let Err(error) = std::fs::write(&current_path, &edit.updated) {
            let mut rollback_errors = Vec::new();
            for written in &prepared[..applied.len()] {
                if let Err(rollback) = rollback_written(written) {
                    rollback_errors.push(format!("{}: {rollback}", written.path.display()));
                }
            }
            let suffix = if rollback_errors.is_empty() {
                String::new()
            } else {
                format!("; rollback failed for {}", rollback_errors.join(", "))
            };
            return Err(format!(
                "cannot write LSP edit target {}: {error}{suffix}",
                edit.path.display()
            ));
        }
        applied.push(current_path);
    }
    Ok(applied)
}

fn position_to_byte(text: &str, value: Option<&Value>) -> Result<usize, String> {
    let position = value.ok_or_else(|| "LSP text edit has no position".to_owned())?;
    let line = position
        .get("line")
        .and_then(Value::as_u64)
        .ok_or_else(|| "LSP text edit line is invalid".to_owned())?;
    let line = usize::try_from(line).map_err(|_| "LSP text edit line is too large".to_owned())?;
    let character = position
        .get("character")
        .and_then(Value::as_u64)
        .ok_or_else(|| "LSP text edit character is invalid".to_owned())?;
    let character = usize::try_from(character)
        .map_err(|_| "LSP text edit character is too large".to_owned())?;
    let mut offset = 0usize;
    for (index, line_text) in text.split_inclusive('\n').enumerate() {
        if index == line {
            let mut units = 0usize;
            for (byte, character_text) in line_text.char_indices() {
                if units == character {
                    return Ok(offset + byte);
                }
                units += character_text.len_utf16();
                if units > character {
                    return Err("LSP character is not on a UTF-16 boundary".into());
                }
            }
            if units == character {
                return Ok(offset + line_text.len());
            }
            return Err("LSP character is outside the line".into());
        }
        offset += line_text.len();
    }
    if line == text.lines().count() && character == 0 {
        return Ok(text.len());
    }
    Err("LSP line is outside the document".into())
}

async fn query_server_with_timeouts(
    executable: &Path,
    args: &[String],
    query: Query<'_>,
    request_timeout: Duration,
    shutdown_timeout: Duration,
) -> Result<Value, String> {
    let Query {
        workspace,
        document,
        language_id,
        operation,
        line,
        character,
        new_name,
        initialization_options,
    } = query;
    if !executable.is_absolute() || !workspace.is_absolute() || !document.is_absolute() {
        return Err("language-server paths must be absolute".into());
    }
    let canonical_workspace = workspace
        .canonicalize()
        .map_err(|error| format!("cannot resolve language-server workspace: {error}"))?;
    let canonical_document = document
        .canonicalize()
        .map_err(|error| format!("cannot resolve language-server document: {error}"))?;
    if !canonical_document.starts_with(&canonical_workspace) || !canonical_document.is_file() {
        return Err("language-server document must be a file inside the workspace".into());
    }
    let metadata = tokio::fs::metadata(&canonical_document)
        .await
        .map_err(|error| format!("cannot inspect language-server document: {error}"))?;
    if metadata.len() > MAX_DOCUMENT_BYTES {
        return Err("language-server document exceeds the 2 MiB limit".into());
    }
    let text = tokio::fs::read_to_string(&canonical_document)
        .await
        .map_err(|error| format!("cannot read language-server document as UTF-8: {error}"))?;
    let root_uri = Url::from_directory_path(&canonical_workspace)
        .map_err(|()| "cannot convert language-server workspace to a file URI".to_owned())?
        .to_string();
    let document_uri = Url::from_file_path(&canonical_document)
        .map_err(|()| "cannot convert language-server document to a file URI".to_owned())?
        .to_string();

    let mut child = Command::new(executable)
        .args(args)
        // Keep provider credentials and other daemon environment state out of
        // language-server processes that inspect untrusted workspace content.
        .env_clear()
        .current_dir(&canonical_workspace)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("cannot start configured language server: {error}"))?;
    let stdin =
        child.stdin.take().ok_or_else(|| "language-server stdin was not created".to_owned())?;
    let stdout =
        child.stdout.take().ok_or_else(|| "language-server stdout was not created".to_owned())?;
    let mut rpc = RpcProcess::new(child, stdin, stdout, request_timeout, shutdown_timeout);

    let result = async {
        rpc.request(
            "initialize",
            serde_json::json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "workspaceFolders": [{"uri": root_uri, "name": "workspace"}],
                "initializationOptions": initialization_options,
                "capabilities": {
                    "general": {"positionEncodings": ["utf-16"]},
                    "textDocument": {
                        "definition": {"dynamicRegistration": false, "linkSupport": true},
                        "references": {"dynamicRegistration": false},
                        "hover": {"dynamicRegistration": false, "contentFormat": ["markdown", "plaintext"]},
                        "documentSymbol": {"dynamicRegistration": false, "hierarchicalDocumentSymbolSupport": true},
                        "rename": {"dynamicRegistration": false, "prepareSupport": false},
                        "codeAction": {"dynamicRegistration": false, "codeActionLiteralSupport": {"codeActionKind": {"valueSet": ["quickfix", "refactor", "source"]}}},
                        "publishDiagnostics": {"relatedInformation": true},
                        "diagnostic": {"dynamicRegistration": false, "relatedDocumentSupport": false}
                    },
                    "workspace": {"workspaceFolders": true, "configuration": false}
                }
            }),
        )
        .await?;
        rpc.track_document(&document_uri);
        rpc.notify("initialized", serde_json::json!({})).await?;
        rpc.notify(
            "textDocument/didOpen",
            serde_json::json!({
                "textDocument": {
                    "uri": document_uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": text
                }
            }),
        )
        .await?;
        let text_document = serde_json::json!({"textDocument": {"uri": document_uri}});
        let params = match operation {
            Operation::Diagnostics => text_document,
            Operation::Definition | Operation::Hover | Operation::References | Operation::Rename | Operation::CodeActions => {
                let (Some(line), Some(character)) = (line, character) else {
                    return Err("this LSP operation requires a zero-based line and UTF-16 character".into());
                };
                let mut params = serde_json::json!({
                    "textDocument": {"uri": document_uri},
                    "position": {"line": line, "character": character}
                });
                if operation == Operation::References {
                    params["context"] = serde_json::json!({"includeDeclaration": true});
                }
                if operation == Operation::Rename {
                    let Some(new_name) = new_name.filter(|name| !name.is_empty()) else {
                        return Err("rename requires a nonempty new_name".into());
                    };
                    params["newName"] = Value::String(new_name.to_owned());
                }
                if operation == Operation::CodeActions {
                    params["range"] = serde_json::json!({
                        "start": {"line": line, "character": character},
                        "end": {"line": line, "character": character}
                    });
                    params["context"] = serde_json::json!({"diagnostics": []});
                }
                params
            }
            Operation::Symbols => text_document,
        };
        let method = match operation {
            Operation::Diagnostics => "textDocument/diagnostic",
            Operation::Definition => "textDocument/definition",
            Operation::References => "textDocument/references",
            Operation::Hover => "textDocument/hover",
            Operation::Symbols => "textDocument/documentSymbol",
            Operation::Rename => "textDocument/rename",
            Operation::CodeActions => "textDocument/codeAction",
        };
        match rpc.request(method, params).await {
            Err(error) if operation == Operation::Diagnostics && error.contains("-32601") => {
                rpc.push_diagnostics(&document_uri).await
            }
            result => result,
        }
    }
    .await;

    let shutdown = if result.is_ok() { rpc.shutdown().await } else { rpc.terminate().await };
    match (result, shutdown) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}

/// A language-server process kept alive for the lifetime of one Zij Agent LSP
/// worker lease. The worker owns one instance per workspace and discovered
/// server; this type only owns the child JSON-RPC process and open documents.
pub struct PersistentServer {
    workspace: PathBuf,
    language_id: String,
    rpc: RpcProcess,
    opened: HashSet<String>,
    versions: HashMap<String, i32>,
    capabilities: Value,
}

impl PersistentServer {
    pub async fn start(
        executable: &Path,
        args: &[String],
        workspace: &Path,
        language_id: &str,
        initialization_options: &Value,
    ) -> Result<Self, String> {
        if !executable.is_absolute() || !workspace.is_absolute() {
            return Err("language-server paths must be absolute".into());
        }
        let workspace = workspace
            .canonicalize()
            .map_err(|error| format!("cannot resolve language-server workspace: {error}"))?;
        let root_uri = Url::from_directory_path(&workspace)
            .map_err(|()| "cannot convert language-server workspace to a file URI".to_owned())?
            .to_string();
        let mut command = Command::new(executable);
        command
            .args(args)
            // Language servers process untrusted workspace content. Do not
            // hand them provider keys or other daemon environment state.
            .env_clear()
            .current_dir(&workspace)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = command
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("cannot start configured language server: {error}"))?;
        let stdin =
            child.stdin.take().ok_or_else(|| "language-server stdin was not created".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "language-server stdout was not created".to_owned())?;
        let mut rpc = RpcProcess::new(child, stdin, stdout, REQUEST_TIMEOUT, SHUTDOWN_TIMEOUT);
        let capabilities = rpc
            .request(
            "initialize",
            serde_json::json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "workspaceFolders": [{"uri": root_uri, "name": "workspace"}],
                "initializationOptions": initialization_options,
                "capabilities": {
                    "general": {"positionEncodings": ["utf-16"]},
                    "textDocument": {
                        "definition": {"dynamicRegistration": false, "linkSupport": true},
                        "references": {"dynamicRegistration": false},
                        "hover": {"dynamicRegistration": false, "contentFormat": ["markdown", "plaintext"]},
                        "documentSymbol": {"dynamicRegistration": false, "hierarchicalDocumentSymbolSupport": true},
                        "rename": {"dynamicRegistration": false, "prepareSupport": false},
                        "codeAction": {"dynamicRegistration": false, "codeActionLiteralSupport": {"codeActionKind": {"valueSet": ["quickfix", "refactor", "source"]}}},
                        "publishDiagnostics": {"relatedInformation": true},
                        "diagnostic": {"dynamicRegistration": false, "relatedDocumentSupport": false}
                    },
                    "workspace": {"workspaceFolders": true, "configuration": false}
                }
            }),
            )
            .await?;
        rpc.notify("initialized", serde_json::json!({})).await?;
        Ok(Self {
            workspace,
            language_id: language_id.to_owned(),
            rpc,
            opened: HashSet::new(),
            versions: HashMap::new(),
            capabilities: capabilities.get("capabilities").cloned().unwrap_or(Value::Null),
        })
    }

    #[must_use]
    pub fn capabilities(&self) -> &Value {
        &self.capabilities
    }

    pub async fn query(&mut self, query: Query<'_>) -> Result<Value, String> {
        if query.workspace.canonicalize().map_err(|error| error.to_string())? != self.workspace {
            return Err("persistent language-server workspace changed".into());
        }
        let document = query
            .document
            .canonicalize()
            .map_err(|error| format!("cannot resolve language-server document: {error}"))?;
        if !document.starts_with(&self.workspace) || !document.is_file() {
            return Err("language-server document must be a file inside the workspace".into());
        }
        let metadata = tokio::fs::metadata(&document)
            .await
            .map_err(|error| format!("cannot inspect language-server document: {error}"))?;
        if metadata.len() > MAX_DOCUMENT_BYTES {
            return Err("language-server document exceeds the 2 MiB limit".into());
        }
        let text = tokio::fs::read_to_string(&document)
            .await
            .map_err(|error| format!("cannot read language-server document as UTF-8: {error}"))?;
        let uri = Url::from_file_path(&document)
            .map_err(|()| "cannot convert language-server document to a file URI".to_owned())?
            .to_string();
        let version = self.versions.entry(uri.clone()).or_insert(0);
        *version = version.saturating_add(1);
        self.rpc.track_document(&uri);
        if self.opened.insert(uri.clone()) {
            self.rpc
                .notify(
                    "textDocument/didOpen",
                    serde_json::json!({"textDocument": {"uri": uri, "languageId": self.language_id, "version": *version, "text": text}}),
                )
                .await?;
        } else {
            self.rpc
                .notify(
                    "textDocument/didChange",
                    serde_json::json!({"textDocument": {"uri": uri, "version": *version}, "contentChanges": [{"text": text}]}),
                )
                .await?;
        }
        let params =
            query_params(query.operation, &uri, query.line, query.character, query.new_name)?;
        let method = operation_method(query.operation);
        match self.rpc.request(method, params).await {
            Err(error) if query.operation == Operation::Diagnostics && error.contains("-32601") => {
                self.rpc.push_diagnostics(&uri).await
            }
            result => result,
        }
    }

    pub async fn shutdown(mut self) -> Result<(), String> {
        self.rpc.shutdown().await
    }
}

fn operation_method(operation: Operation) -> &'static str {
    match operation {
        Operation::Diagnostics => "textDocument/diagnostic",
        Operation::Definition => "textDocument/definition",
        Operation::References => "textDocument/references",
        Operation::Hover => "textDocument/hover",
        Operation::Symbols => "textDocument/documentSymbol",
        Operation::Rename => "textDocument/rename",
        Operation::CodeActions => "textDocument/codeAction",
    }
}

fn query_params(
    operation: Operation,
    uri: &str,
    line: Option<u32>,
    character: Option<u32>,
    new_name: Option<&str>,
) -> Result<Value, String> {
    let text_document = serde_json::json!({"textDocument": {"uri": uri}});
    match operation {
        Operation::Diagnostics | Operation::Symbols => Ok(text_document),
        Operation::Definition
        | Operation::Hover
        | Operation::References
        | Operation::Rename
        | Operation::CodeActions => {
            let (Some(line), Some(character)) = (line, character) else {
                return Err(
                    "this LSP operation requires a zero-based line and UTF-16 character".into()
                );
            };
            let mut params = serde_json::json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": character}
            });
            if operation == Operation::References {
                params["context"] = serde_json::json!({"includeDeclaration": true});
            }
            if operation == Operation::Rename {
                let Some(new_name) = new_name.filter(|name| !name.is_empty()) else {
                    return Err("rename requires a nonempty new_name".into());
                };
                params["newName"] = Value::String(new_name.to_owned());
            }
            if operation == Operation::CodeActions {
                params["range"] = serde_json::json!({
                    "start": {"line": line, "character": character},
                    "end": {"line": line, "character": character}
                });
                params["context"] = serde_json::json!({"diagnostics": []});
            }
            Ok(params)
        }
    }
}

struct RpcProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    tracked_document_uri: Option<String>,
    pending_diagnostics: Option<(String, Value)>,
    request_timeout: Duration,
    shutdown_timeout: Duration,
}

impl RpcProcess {
    fn new(
        child: Child,
        stdin: ChildStdin,
        stdout: ChildStdout,
        request_timeout: Duration,
        shutdown_timeout: Duration,
    ) -> Self {
        Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            tracked_document_uri: None,
            pending_diagnostics: None,
            request_timeout,
            shutdown_timeout,
        }
    }

    fn track_document(&mut self, uri: &str) {
        self.tracked_document_uri = Some(uri.to_owned());
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let deadline = Instant::now()
            + if method == "shutdown" { self.shutdown_timeout } else { self.request_timeout };
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or("LSP request ID overflowed")?;
        write_message(
            &mut self.stdin,
            &serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .await?;
        loop {
            let message = tokio::time::timeout_at(deadline, read_message(&mut self.stdout))
                .await
                .map_err(|_| format!("language server timed out while handling {method}"))??;
            if message.get("id") == Some(&Value::from(id)) && message.get("method").is_none() {
                if let Some(error) = message.get("error") {
                    return Err(format!("language server rejected {method}: {error}"));
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
            self.handle_unsolicited(&message).await?;
        }
    }

    async fn push_diagnostics(&mut self, uri: &str) -> Result<Value, String> {
        let deadline = Instant::now() + PUSH_DIAGNOSTICS_GRACE;
        while self.pending_diagnostics.is_none() {
            match tokio::time::timeout_at(deadline, read_message(&mut self.stdout)).await {
                Ok(Ok(message)) => self.handle_unsolicited(&message).await?,
                Ok(Err(_)) | Err(_) => break,
            }
        }
        let items = self
            .pending_diagnostics
            .take()
            .filter(|(diagnostics_uri, _)| diagnostics_uri == uri)
            .map(|(_, diagnostics)| diagnostics)
            .unwrap_or_else(|| Value::Array(Vec::new()));
        Ok(serde_json::json!({"kind": "full", "items": items}))
    }

    async fn handle_unsolicited(&mut self, message: &Value) -> Result<(), String> {
        if message.get("method").is_some() && message.get("id").is_some() {
            let server_id = message.get("id").cloned().unwrap_or(Value::Null);
            write_message(
                &mut self.stdin,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": server_id,
                    "error": {"code": -32601, "message": "Zij Agent does not support server requests"}
                }),
            )
            .await?;
        } else if message.get("method").and_then(Value::as_str)
            == Some("textDocument/publishDiagnostics")
        {
            let params = &message["params"];
            if self.tracked_document_uri.as_deref() == params["uri"].as_str() {
                self.pending_diagnostics = Some((
                    params["uri"].as_str().unwrap_or_default().to_owned(),
                    params["diagnostics"]
                        .as_array()
                        .cloned()
                        .map(Value::Array)
                        .unwrap_or_else(|| Value::Array(Vec::new())),
                ));
            }
        }
        Ok(())
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        write_message(
            &mut self.stdin,
            &serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params}),
        )
        .await
    }

    async fn shutdown(&mut self) -> Result<(), String> {
        let shutdown_result = self.request("shutdown", Value::Null).await;
        let exit_result = self.notify("exit", Value::Null).await;
        if shutdown_result.is_err() || exit_result.is_err() {
            return self.terminate().await;
        }
        match tokio::time::timeout(self.shutdown_timeout, self.child.wait()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(format!("cannot reap language server: {error}")),
            Err(_) => {
                self.child.kill().await.map_err(|error| {
                    format!("cannot stop language server after shutdown: {error}")
                })?;
                self.child.wait().await.map_err(|error| {
                    format!("cannot reap language server after shutdown: {error}")
                })?;
                Ok(())
            }
        }
    }

    async fn terminate(&mut self) -> Result<(), String> {
        let _ = self.child.start_kill();
        match tokio::time::timeout(self.shutdown_timeout, self.child.wait()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(format!("cannot reap language server: {error}")),
            Err(_) => {
                self.child.kill().await.map_err(|error| {
                    format!("cannot stop language server after request failure: {error}")
                })?;
                self.child.wait().await.map_err(|error| {
                    format!("cannot reap language server after request failure: {error}")
                })?;
                Ok(())
            }
        }
    }
}

/// Read one language-server protocol message.
///
/// # Errors
///
/// Returns an error for malformed headers, missing or duplicate lengths,
/// oversized messages, truncated bodies, or invalid JSON.
pub async fn read_message<R>(reader: &mut R) -> Result<Value, String>
where
    R: AsyncBufRead + Unpin,
{
    let mut header_bytes = 0usize;
    let mut content_length = None;
    loop {
        let mut line = Vec::new();
        let read = reader
            .read_until(b'\n', &mut line)
            .await
            .map_err(|error| format!("cannot read language-server header: {error}"))?;
        if read == 0 {
            return Err("language server closed its output before a complete message".into());
        }
        header_bytes = header_bytes
            .checked_add(read)
            .filter(|size| *size <= MAX_HEADER_BYTES)
            .ok_or_else(|| "language-server header exceeds the 8 KiB limit".to_owned())?;
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        let line = std::str::from_utf8(&line)
            .map_err(|_| "language-server header is not valid UTF-8".to_owned())?;
        let (name, value) = line
            .trim_end_matches(['\r', '\n'])
            .split_once(':')
            .ok_or_else(|| "language-server header is malformed".to_owned())?;
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err("language-server message has duplicate Content-Length headers".into());
            }
            let length = value
                .trim()
                .parse::<usize>()
                .map_err(|_| "language-server Content-Length is invalid".to_owned())?;
            if length > MAX_MESSAGE_BYTES {
                return Err("language-server message exceeds the 8 MiB limit".into());
            }
            content_length = Some(length);
        }
    }
    let content_length = content_length
        .ok_or_else(|| "language-server message has no Content-Length header".to_owned())?;
    let mut body = vec![0; content_length];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|error| format!("cannot read language-server message body: {error}"))?;
    serde_json::from_slice(&body)
        .map_err(|_| "language-server message body is invalid JSON".to_owned())
}

/// Write one JSON-RPC message using LSP Content-Length framing.
///
/// # Errors
///
/// Returns an error if the serialized message exceeds the protocol limit or
/// the destination cannot be written.
pub async fn write_message<W>(writer: &mut W, message: &Value) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let body = serde_json::to_vec(message)
        .map_err(|error| format!("cannot encode language-server message: {error}"))?;
    if body.len() > MAX_MESSAGE_BYTES {
        return Err("language-server message exceeds the 8 MiB limit".into());
    }
    writer
        .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
        .await
        .map_err(|error| format!("cannot write language-server header: {error}"))?;
    writer
        .write_all(&body)
        .await
        .map_err(|error| format!("cannot write language-server message: {error}"))?;
    writer.flush().await.map_err(|error| format!("cannot flush language-server message: {error}"))
}

#[cfg(test)]
const FIXTURE_SERVER_SOURCE: &str = r#"
use std::io::{self, BufRead, Read, Write};

fn send(output: &mut impl Write, value: &str) {
    write!(output, "Content-Length: {}\r\n\r\n{}", value.len(), value).unwrap();
    output.flush().unwrap();
}

fn main() {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let mut initialized = false;
    let mut opened = false;
    let mut document_uri = String::new();
    let mut initialization_id: Option<String> = None;
    loop {
        let mut length = None;
        loop {
            let mut line = String::new();
            if input.read_line(&mut line).unwrap() == 0 { return; }
            if line == "\r\n" || line == "\n" { break; }
            if let Some(value) = line.strip_prefix("Content-Length:") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut bytes = vec![0; length.expect("Content-Length")];
        input.read_exact(&mut bytes).unwrap();
        let message = String::from_utf8(bytes).unwrap();
        if let Some(id) = initialization_id.take() {
            assert!(message.contains("\"error\":"), "server request was not answered");
            let response = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"capabilities\":{{\"definitionProvider\":true}}}}}}");
            send(&mut output, &response);
            continue;
        }
        let method = if message.contains("\"method\":\"initialize\"") {
            "initialize"
        } else if message.contains("\"method\":\"textDocument/didOpen\"") {
            "didOpen"
        } else if message.contains("\"method\":\"textDocument/definition\"") {
            "definition"
        } else if message.contains("\"method\":\"textDocument/diagnostic\"") {
            "diagnostics"
        } else if message.contains("\"method\":\"shutdown\"") {
            "shutdown"
        } else if message.contains("\"method\":\"exit\"") {
            let _ = std::fs::write(".lsp-fixture-exited", b"exited");
            return;
        } else {
            continue;
        };
        if method == "didOpen" {
            opened = initialized && message.contains("fn main() {}\\n");
            let uri = message
                .split_once("\"uri\":\"")
                .unwrap()
                .1
                .split('"')
                .next()
                .unwrap();
            document_uri = uri.to_owned();
            let notification = format!(
                "{{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{{\"uri\":\"{}\",\"diagnostics\":[{{\"message\":\"fixture diagnostic\",\"severity\":1}}]}}}}",
                document_uri
            );
            send(&mut output, &notification);
            continue;
        }
        let id = message.split_once("\"id\":").unwrap().1
            .chars().take_while(|character| character.is_ascii_digit()).collect::<String>();
        if method == "initialize" {
            initialized = message.contains("\"rootUri\":\"")
                && message.contains("\"diagnostic\":");
            let server_request = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"workspace/configuration\",\"params\":{{\"items\":[]}}}}"
            );
            send(&mut output, &server_request);
            initialization_id = Some(id);
            continue;
        }
        if method == "definition" && std::env::args().any(|argument| argument == "--hang") {
            let _ = std::fs::write(".lsp-fixture-hung", b"waiting");
            loop { std::thread::sleep(std::time::Duration::from_secs(60)); }
        }
        let response = match method {
            "definition" if initialized && opened => format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":[{{\"uri\":\"file:///fixture.rs\",\"range\":{{\"start\":{{\"line\":0,\"character\":0}},\"end\":{{\"line\":0,\"character\":8}}}}}}]}}"),
            "diagnostics" => format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32601,\"message\":\"pull diagnostics not supported\"}}}}"),
            "shutdown" => format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":null}}"),
            _ => format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32603,\"message\":\"fixture initialization failed\"}}}}"),
        };
        send(&mut output, &response);
    }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{BufReader, duplex};

    #[tokio::test]
    async fn reads_lsp_message_with_optional_headers() {
        let body = br#"{"jsonrpc":"2.0","id":1}"#;
        let mut bytes = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        bytes.extend_from_slice(body);
        let mut reader = BufReader::new(bytes.as_slice());
        let value = read_message(&mut reader).await.expect("message is valid");
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["id"], 1);
    }

    #[tokio::test]
    async fn rejects_missing_and_duplicate_content_lengths() {
        for bytes in [
            &b"Content-Type: application/json\r\n\r\n{}"[..],
            &b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}"[..],
        ] {
            let mut reader = BufReader::new(bytes);
            assert!(read_message(&mut reader).await.is_err());
        }
    }

    #[tokio::test]
    async fn rejects_oversized_message_before_allocating_body() {
        let bytes = format!("Content-Length: {}\r\n\r\n", MAX_MESSAGE_BYTES + 1);
        let mut reader = BufReader::new(bytes.as_bytes());
        assert!(read_message(&mut reader).await.unwrap_err().contains("8 MiB"));
    }

    #[tokio::test]
    async fn writes_a_round_trip_frame() {
        let (mut writer, stream) = duplex(1024);
        let mut reader = BufReader::new(stream);
        let expected = serde_json::json!({"jsonrpc": "2.0", "method": "initialized"});
        let write = write_message(&mut writer, &expected);
        let read = read_message(&mut reader);
        let (sent, received) = tokio::join!(write, read);
        sent.expect("frame writes");
        assert_eq!(received.expect("frame reads"), expected);
    }

    #[test]
    fn applies_utf16_workspace_edits_inside_the_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let document = workspace.path().join("main.rs");
        std::fs::write(&document, "let café = 1;\n").expect("write test document");
        let uri = Url::from_file_path(&document).expect("file URI").to_string();
        let edit = serde_json::json!({
            "changes": {
                uri: [{
                    "range": {
                        "start": {"line": 0, "character": 4},
                        "end": {"line": 0, "character": 8}
                    },
                    "newText": "tea"
                }]
            }
        });
        let changed = apply_workspace_edit(workspace.path(), &edit).expect("edit applies");
        assert_eq!(changed, vec![document.canonicalize().unwrap()]);
        assert_eq!(std::fs::read_to_string(&changed[0]).unwrap(), "let tea = 1;\n");
    }

    #[test]
    fn rejects_workspace_edits_outside_the_workspace() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let outside = tempfile::NamedTempFile::new().expect("outside file");
        let uri = Url::from_file_path(outside.path()).expect("file URI").to_string();
        let edit = serde_json::json!({
            "changes": {uri: [{
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
                "newText": "blocked"
            }]}
        });
        assert!(apply_workspace_edit(workspace.path(), &edit).is_err());
    }

    #[test]
    fn rejects_overlapping_workspace_edits_without_modifying_the_file() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let document = workspace.path().join("main.rs");
        let original = "abcdef\n";
        std::fs::write(&document, original).expect("write test document");
        let uri = Url::from_file_path(&document).expect("file URI").to_string();
        let edit = serde_json::json!({
            "changes": {uri: [
                {"range": {"start": {"line": 0, "character": 1}, "end": {"line": 0, "character": 4}}, "newText": "x"},
                {"range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 5}}, "newText": "y"}
            ]}
        });
        assert!(apply_workspace_edit(workspace.path(), &edit).is_err());
        assert_eq!(std::fs::read_to_string(&document).unwrap(), original);
    }

    #[test]
    fn validates_all_workspace_edit_files_before_writing_any() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let first = workspace.path().join("first.rs");
        let second = workspace.path().join("second.rs");
        std::fs::write(&first, "first\n").expect("write first document");
        std::fs::write(&second, "second\n").expect("write second document");
        let first_uri = Url::from_file_path(&first).expect("first URI").to_string();
        let second_uri = Url::from_file_path(&second).expect("second URI").to_string();
        let edit = serde_json::json!({
            "changes": {
                first_uri: [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 5}}, "newText": "changed"}],
                second_uri: [{"range": {"start": {"line": 99, "character": 0}, "end": {"line": 99, "character": 1}}, "newText": "blocked"}]
            }
        });
        assert!(apply_workspace_edit(workspace.path(), &edit).is_err());
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first\n");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second\n");
    }

    #[test]
    fn code_action_workspace_edits_require_selection_when_ambiguous() {
        let result = serde_json::json!([
            {"title": "command only", "command": {"title": "run", "command": "test"}},
            {"title": "one", "edit": {"changes": {}}},
            {"title": "two", "edit": {"changes": {}}}
        ]);
        let (edit, count) = workspace_edit_from_result(Operation::CodeActions, &result, None);
        assert!(edit.is_none());
        assert_eq!(count, 2);
        let (edit, count) = workspace_edit_from_result(Operation::CodeActions, &result, Some(1));
        assert!(edit.is_some());
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn one_shot_client_initializes_queries_and_reaps_the_server() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let document = workspace.path().join("main.rs");
        tokio::fs::write(&document, "fn main() {}\n").await.expect("write test document");
        let executable = compile_fixture_server(workspace.path()).await;

        let result = query_server(
            &executable,
            &[],
            Query {
                workspace: workspace.path(),
                document: &document,
                language_id: "rust",
                operation: Operation::Definition,
                line: Some(0),
                character: Some(3),
                new_name: None,
                initialization_options: &Value::Null,
            },
        )
        .await
        .expect("fixture server completes the one-shot query");

        assert_eq!(result[0]["range"]["start"]["line"], 0);
        assert!(workspace.path().join(".lsp-fixture-exited").is_file());

        let diagnostics = query_server(
            &executable,
            &[],
            Query {
                workspace: workspace.path(),
                document: &document,
                language_id: "rust",
                operation: Operation::Diagnostics,
                line: None,
                character: None,
                new_name: None,
                initialization_options: &Value::Null,
            },
        )
        .await
        .expect("push-only fixture diagnostics are collected");
        assert_eq!(diagnostics["items"][0]["message"], "fixture diagnostic");
        assert!(workspace.path().join(".lsp-fixture-exited").is_file());
    }

    #[tokio::test]
    async fn persistent_client_reuses_one_language_server_process() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let document = workspace.path().join("main.rs");
        tokio::fs::write(&document, "fn main() {}\n").await.expect("write test document");
        let executable = compile_fixture_server(workspace.path()).await;
        let mut server =
            PersistentServer::start(&executable, &[], workspace.path(), "rust", &Value::Null)
                .await
                .expect("start persistent fixture server");
        let query = |operation| Query {
            workspace: workspace.path(),
            document: &document,
            language_id: "rust",
            operation,
            line: Some(0),
            character: Some(3),
            new_name: None,
            initialization_options: &Value::Null,
        };
        let first = server.query(query(Operation::Definition)).await.expect("first query");
        let second = server.query(query(Operation::Definition)).await.expect("second query");
        assert_eq!(first[0]["range"]["start"]["line"], 0);
        assert_eq!(second[0]["range"]["start"]["line"], 0);
        assert!(!workspace.path().join(".lsp-fixture-exited").is_file());
        server.shutdown().await.expect("shutdown persistent fixture server");
        assert!(workspace.path().join(".lsp-fixture-exited").is_file());
    }

    #[tokio::test]
    async fn timed_out_server_is_killed_and_reaped() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let document = workspace.path().join("main.rs");
        tokio::fs::write(&document, "fn main() {}\n").await.expect("write test document");
        let executable = compile_fixture_server(workspace.path()).await;
        let started = Instant::now();
        let error = query_server_with_timeouts(
            &executable,
            &["--hang".to_owned()],
            Query {
                workspace: workspace.path(),
                document: &document,
                language_id: "rust",
                operation: Operation::Definition,
                line: Some(0),
                character: Some(3),
                new_name: None,
                initialization_options: &Value::Null,
            },
            Duration::from_millis(100),
            Duration::from_secs(1),
        )
        .await
        .expect_err("nonresponsive server times out");

        assert!(error.contains("timed out while handling textDocument/definition"));
        assert!(workspace.path().join(".lsp-fixture-hung").is_file());
        // The RPC and child-shutdown phases each have one-second deadlines.
        // Leave room for Windows process scheduling under the full parallel suite.
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    async fn compile_fixture_server(workspace: &Path) -> std::path::PathBuf {
        let source = workspace.join("fixture.rs");
        let executable =
            workspace.join(if cfg!(windows) { "fixture-server.exe" } else { "fixture-server" });
        tokio::fs::write(&source, FIXTURE_SERVER_SOURCE)
            .await
            .expect("write fixture server source");
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let compilation = tokio::process::Command::new(compiler)
            .arg("--edition=2021")
            .arg(&source)
            .arg("-o")
            .arg(&executable)
            .output()
            .await
            .expect("compile fixture server");
        assert!(
            compilation.status.success(),
            "fixture server compilation failed: {}",
            String::from_utf8_lossy(&compilation.stderr)
        );
        executable
    }
}
