//! Bounded RPC for workspace operations inside a Windows AppContainer.
//!
//! The worker receives only inherited anonymous-pipe handles. The daemon binds
//! the other ends to one already-admitted `WorkspaceFs` capability.

#![allow(unsafe_code)]

use neurust::tool::{
    WorkspaceDirEntry, WorkspaceEntryKind, WorkspaceFs, WorkspaceMetadata, WorkspacePath,
};
use neurust_tools::worker_runtime::{WorkerRuntimeHost, WorkspaceFsRequest};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

const PROTOCOL_VERSION: u16 = 1;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 4096;
pub(crate) const REQUEST_HANDLE_ENV: &str = "PICOGENT_WORKER_WORKSPACE_REQUEST_HANDLE";
pub(crate) const RESPONSE_HANDLE_ENV: &str = "PICOGENT_WORKER_WORKSPACE_RESPONSE_HANDLE";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    protocol: u16,
    operation: Operation,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Metadata { path: String },
    ReadFile { path: String },
    ReadDir { path: String },
    CreateDirAll { path: String },
    WriteAtomic { path: String, bytes: Vec<u8> },
    RemoveFile { path: String },
    Rename { from: String, to: String },
    Close,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Response {
    protocol: u16,
    outcome: Outcome,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case", deny_unknown_fields)]
enum Outcome {
    Ok(ResultValue),
    Error(WireError),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case", deny_unknown_fields)]
enum ResultValue {
    Unit,
    Metadata(WireMetadata),
    Bytes(Vec<u8>),
    Entries(Vec<WireEntry>),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WireMetadata {
    kind: EntryKind,
    len: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WireEntry {
    name: String,
    metadata: WireMetadata,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WireError {
    kind: ErrorKind,
    message: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ErrorKind {
    NotFound,
    PermissionDenied,
    InvalidInput,
    AlreadyExists,
    Other,
}

struct PipeIo {
    request_writer: Box<dyn Write + Send>,
    response_reader: Box<dyn Read + Send>,
}

/// A synchronous `WorkspaceFs` client over inherited private worker handles.
pub(crate) struct BrokeredWorkspaceFs(Mutex<PipeIo>);

impl BrokeredWorkspaceFs {
    pub(crate) fn new(
        request_writer: impl Write + Send + 'static,
        response_reader: impl Read + Send + 'static,
    ) -> Self {
        Self(Mutex::new(PipeIo {
            request_writer: Box::new(request_writer),
            response_reader: Box::new(response_reader),
        }))
    }

    fn call(&self, operation: Operation) -> io::Result<ResultValue> {
        let request = Request { protocol: PROTOCOL_VERSION, operation };
        let bytes = serde_json::to_vec(&request).map_err(io::Error::other)?;
        let mut guard =
            self.0.lock().map_err(|_| io::Error::other("workspace broker lock poisoned"))?;
        write_frame(&mut *guard.request_writer, &bytes)?;
        let bytes = read_frame(&mut *guard.response_reader)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "workspace broker closed")
        })?;
        let response: Response = decode_json(&bytes)?;
        if response.protocol != PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "workspace broker protocol mismatch",
            ));
        }
        match response.outcome {
            Outcome::Ok(value) => Ok(value),
            Outcome::Error(error) => Err(io::Error::new(error.kind.into(), error.message)),
        }
    }
}

/// Worker-side host adapter backed only by the inherited workspace pipe pair.
pub struct WindowsWorkerRuntimeHost {
    scope: Mutex<Option<(WorkspaceFsRequest, Arc<dyn WorkspaceFs>)>>,
}

impl WindowsWorkerRuntimeHost {
    /// Build the host adapter used by Picogent's internal Windows worker entrypoint.
    #[must_use]
    pub fn new() -> Self {
        Self { scope: Mutex::new(None) }
    }
}

impl WorkerRuntimeHost for WindowsWorkerRuntimeHost {
    fn prepare_broker_network(&self) -> Result<(), String> {
        Ok(())
    }

    fn open_workspace_filesystem(
        &self,
        request: &WorkspaceFsRequest,
    ) -> Result<Option<std::sync::Arc<dyn WorkspaceFs>>, String> {
        let mut scope = self.scope.lock().map_err(|_| "workspace scope lock poisoned")?;
        if let Some((previous, filesystem)) = scope.as_ref() {
            if same_scope(previous, request) {
                return Ok(Some(Arc::clone(filesystem)));
            }
            return Err("Windows worker cannot change its brokered workspace scope".into());
        }
        let filesystem = unsafe { inherited_workspace_filesystem()? };
        *scope = Some((request.clone(), Arc::clone(&filesystem)));
        Ok(Some(filesystem))
    }

    fn worker_workspace_root(&self) -> Option<std::path::PathBuf> {
        Some(std::path::PathBuf::from(r"C:\picogent\workspace"))
    }

    fn worker_scratch_directory(&self) -> Option<std::path::PathBuf> {
        std::env::var_os("NEURUST_WORKER_SCRATCH").map(std::path::PathBuf::from)
    }
}

fn same_scope(left: &WorkspaceFsRequest, right: &WorkspaceFsRequest) -> bool {
    left.workspace_root == right.workspace_root
        && left.workspace_origin == right.workspace_origin
        && left.access == right.access
        && left.target == right.target
        && left.sensitive_read_paths == right.sensitive_read_paths
        && left.external_roots == right.external_roots
        && left.allow_hardlink_writes == right.allow_hardlink_writes
}

/// Adopt the two anonymous-pipe handles inserted by the trusted AppContainer
/// launcher. They are dedicated to this worker and are never reopened by name.
///
/// # Safety
/// The only caller is the internal worker entrypoint. `spawn_worker` supplies
/// both values from an explicit inherited-handle list and uses the matching
/// anonymous-pipe endpoints.
unsafe fn inherited_workspace_filesystem() -> Result<Arc<dyn WorkspaceFs>, String> {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    fn handle(name: &str) -> Result<RawHandle, String> {
        let value = std::env::var(name).map_err(|_| format!("missing private handle {name}"))?;
        let value = value.parse::<usize>().map_err(|_| format!("invalid private handle {name}"))?;
        if value == 0 || value == usize::MAX {
            return Err(format!("invalid private handle {name}"));
        }
        Ok(value as RawHandle)
    }

    let request = handle(REQUEST_HANDLE_ENV)?;
    let response = handle(RESPONSE_HANDLE_ENV)?;
    // SAFETY: the internal launcher passes unique, live pipe handles only to
    // this process and the worker entrypoint adopts them exactly once.
    let request = unsafe { std::fs::File::from_raw_handle(request) };
    // SAFETY: the internal launcher passes a distinct response pipe handle
    // through the explicit process handle list.
    let response = unsafe { std::fs::File::from_raw_handle(response) };
    for handle in [request.as_raw_handle(), response.as_raw_handle()] {
        // SAFETY: both handles were transferred through the launcher's exact
        // handle allowlist and are owned by these `File` values.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(format!(
                "cannot prevent workspace broker handle inheritance: {}",
                io::Error::last_os_error()
            ));
        }
    }
    Ok(Arc::new(BrokeredWorkspaceFs::new(request, response)))
}

impl WorkspaceFs for BrokeredWorkspaceFs {
    fn metadata(&self, path: &WorkspacePath) -> io::Result<WorkspaceMetadata> {
        match self.call(Operation::Metadata { path: path_to_string(path)? })? {
            ResultValue::Metadata(metadata) => Ok(metadata.into()),
            _ => Err(invalid_response()),
        }
    }

    fn read_file(&self, path: &WorkspacePath) -> io::Result<Vec<u8>> {
        match self.call(Operation::ReadFile { path: path_to_string(path)? })? {
            ResultValue::Bytes(bytes) => Ok(bytes),
            _ => Err(invalid_response()),
        }
    }

    fn read_dir(&self, path: &WorkspacePath) -> io::Result<Vec<WorkspaceDirEntry>> {
        match self.call(Operation::ReadDir { path: path_to_string(path)? })? {
            ResultValue::Entries(entries) => entries.into_iter().map(TryInto::try_into).collect(),
            _ => Err(invalid_response()),
        }
    }

    fn create_dir_all(&self, path: &WorkspacePath) -> io::Result<()> {
        expect_unit(self.call(Operation::CreateDirAll { path: path_to_string(path)? })?)
    }

    fn write_atomic(&self, path: &WorkspacePath, bytes: &[u8]) -> io::Result<()> {
        expect_unit(
            self.call(Operation::WriteAtomic {
                path: path_to_string(path)?,
                bytes: bytes.to_vec(),
            })?,
        )
    }

    fn remove_file(&self, path: &WorkspacePath) -> io::Result<()> {
        expect_unit(self.call(Operation::RemoveFile { path: path_to_string(path)? })?)
    }

    fn rename(&self, from: &WorkspacePath, to: &WorkspacePath) -> io::Result<()> {
        expect_unit(
            self.call(Operation::Rename { from: path_to_string(from)?, to: path_to_string(to)? })?,
        )
    }
}

/// Serve requests on the daemon ends of the private inherited pipe pair.
pub(crate) fn serve_workspace_fs<R, W>(
    request_reader: &mut R,
    response_writer: &mut W,
    filesystem: &dyn WorkspaceFs,
) -> io::Result<()>
where
    R: Read,
    W: Write,
{
    while let Some(bytes) = read_frame(request_reader)? {
        let response = match decode_json::<Request>(&bytes) {
            Ok(request) if request.protocol == PROTOCOL_VERSION => {
                let close = matches!(&request.operation, Operation::Close);
                let result = apply(filesystem, request.operation);
                let response = Response {
                    protocol: PROTOCOL_VERSION,
                    outcome: match result {
                        Ok(value) => Outcome::Ok(value),
                        Err(error) => Outcome::Error(error.into()),
                    },
                };
                write_response(response_writer, &response)?;
                if close {
                    return Ok(());
                }
                continue;
            }
            Ok(_) => Response {
                protocol: PROTOCOL_VERSION,
                outcome: Outcome::Error(WireError {
                    kind: ErrorKind::InvalidInput,
                    message: "workspace broker protocol mismatch".into(),
                }),
            },
            Err(error) => {
                Response { protocol: PROTOCOL_VERSION, outcome: Outcome::Error(error.into()) }
            }
        };
        write_response(response_writer, &response)?;
    }
    Ok(())
}

fn apply(filesystem: &dyn WorkspaceFs, operation: Operation) -> io::Result<ResultValue> {
    let path = |raw: String| WorkspacePath::new(raw);
    match operation {
        Operation::Metadata { path: raw } => {
            Ok(ResultValue::Metadata(filesystem.metadata(&path(raw)?)?.into()))
        }
        Operation::ReadFile { path: raw } => {
            let bytes = filesystem.read_file(&path(raw)?)?;
            if bytes.len() > MAX_FRAME_BYTES / 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "workspace file exceeds broker limit",
                ));
            }
            Ok(ResultValue::Bytes(bytes))
        }
        Operation::ReadDir { path: raw } => {
            let entries = filesystem.read_dir(&path(raw)?)?;
            let entries =
                entries.into_iter().map(TryInto::try_into).collect::<io::Result<Vec<_>>>()?;
            Ok(ResultValue::Entries(entries))
        }
        Operation::CreateDirAll { path: raw } => {
            filesystem.create_dir_all(&path(raw)?)?;
            Ok(ResultValue::Unit)
        }
        Operation::WriteAtomic { path: raw, bytes } => {
            if bytes.len() > MAX_FRAME_BYTES / 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "workspace write exceeds broker limit",
                ));
            }
            filesystem.write_atomic(&path(raw)?, &bytes)?;
            Ok(ResultValue::Unit)
        }
        Operation::RemoveFile { path: raw } => {
            filesystem.remove_file(&path(raw)?)?;
            Ok(ResultValue::Unit)
        }
        Operation::Rename { from, to } => {
            filesystem.rename(&path(from)?, &path(to)?)?;
            Ok(ResultValue::Unit)
        }
        Operation::Close => Ok(ResultValue::Unit),
    }
}

fn write_response<W: Write>(writer: &mut W, response: &Response) -> io::Result<()> {
    let bytes = serde_json::to_vec(response).map_err(io::Error::other)?;
    write_frame(writer, &bytes)
}

fn write_frame<W: Write + ?Sized>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "workspace broker frame exceeds limit",
        ));
    }
    let length = u32::try_from(bytes.len()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "workspace broker frame is too large")
    })?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(bytes)?;
    writer.flush()
}

fn read_frame<R: Read + ?Sized>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0_u8; 4];
    let mut read = 0;
    while read < header.len() {
        match reader.read(&mut header[read..])? {
            0 if read == 0 => return Ok(None),
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "partial workspace broker header",
                ));
            }
            count => read += count,
        }
    }
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "workspace broker frame length is invalid",
        ));
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    Ok(Some(bytes))
}

fn decode_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid workspace broker message"))
}

fn path_to_string(path: &WorkspacePath) -> io::Result<String> {
    path.as_path().to_str().map(str::to_owned).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "workspace path is not valid Unicode")
    })
}

fn invalid_response() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "workspace broker returned the wrong result type")
}

fn expect_unit(value: ResultValue) -> io::Result<()> {
    match value {
        ResultValue::Unit => Ok(()),
        _ => Err(invalid_response()),
    }
}

impl From<WorkspaceMetadata> for WireMetadata {
    fn from(metadata: WorkspaceMetadata) -> Self {
        Self { kind: metadata.kind.into(), len: metadata.len }
    }
}

impl From<WireMetadata> for WorkspaceMetadata {
    fn from(metadata: WireMetadata) -> Self {
        Self { kind: metadata.kind.into(), len: metadata.len }
    }
}

impl From<WorkspaceEntryKind> for EntryKind {
    fn from(kind: WorkspaceEntryKind) -> Self {
        match kind {
            WorkspaceEntryKind::File => Self::File,
            WorkspaceEntryKind::Directory => Self::Directory,
            WorkspaceEntryKind::Symlink => Self::Symlink,
            WorkspaceEntryKind::Other => Self::Other,
        }
    }
}

impl From<EntryKind> for WorkspaceEntryKind {
    fn from(kind: EntryKind) -> Self {
        match kind {
            EntryKind::File => Self::File,
            EntryKind::Directory => Self::Directory,
            EntryKind::Symlink => Self::Symlink,
            EntryKind::Other => Self::Other,
        }
    }
}

impl TryFrom<WorkspaceDirEntry> for WireEntry {
    type Error = io::Error;

    fn try_from(entry: WorkspaceDirEntry) -> Result<Self, Self::Error> {
        let name = entry.name.into_string().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "workspace entry name is not valid Unicode")
        })?;
        Ok(Self { name, metadata: entry.metadata.into() })
    }
}

impl TryFrom<WireEntry> for WorkspaceDirEntry {
    type Error = io::Error;

    fn try_from(entry: WireEntry) -> Result<Self, Self::Error> {
        Ok(Self { name: entry.name.into(), metadata: entry.metadata.into() })
    }
}

impl From<io::Error> for WireError {
    fn from(error: io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::NotFound => ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied => ErrorKind::PermissionDenied,
            io::ErrorKind::InvalidInput => ErrorKind::InvalidInput,
            io::ErrorKind::AlreadyExists => ErrorKind::AlreadyExists,
            _ => ErrorKind::Other,
        };
        let mut message = error.to_string();
        if message.len() > MAX_ERROR_BYTES {
            let mut end = MAX_ERROR_BYTES;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
        }
        Self { kind, message }
    }
}

impl From<ErrorKind> for io::ErrorKind {
    fn from(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::NotFound => Self::NotFound,
            ErrorKind::PermissionDenied => Self::PermissionDenied,
            ErrorKind::InvalidInput => Self::InvalidInput,
            ErrorKind::AlreadyExists => Self::AlreadyExists,
            ErrorKind::Other => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_paths_are_revalidated_at_the_broker_boundary() {
        let operation = Operation::ReadFile { path: "../outside.txt".into() };
        let error = apply(&EmptyFs, operation).expect_err("path escapes the capability root");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn frames_reject_oversized_and_partial_messages() {
        let oversized = (u32::try_from(MAX_FRAME_BYTES + 1).unwrap()).to_be_bytes().to_vec();
        assert_eq!(
            read_frame(&mut oversized.as_slice()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut partial = [0, 0, 0, 8, b'{'].as_slice();
        assert_eq!(read_frame(&mut partial).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn inherited_pipe_client_uses_the_daemon_workspace_capability() {
        let workspace = tempfile::tempdir().expect("workspace directory");
        std::fs::write(workspace.path().join("visible.txt"), b"visible")
            .expect("write workspace file");
        let filesystem = neurust_tools::tool::open_read_only_workspace_fs(workspace.path())
            .expect("open read-only workspace capability");
        let (server_request, client_request) =
            crate::windows_worker::create_worker_pipe().expect("create worker request pipe");
        let (client_response, server_response) =
            crate::windows_worker::create_worker_pipe().expect("create worker response pipe");
        let broker = std::thread::spawn(move || {
            let mut server_request = std::fs::File::from(server_request);
            let mut server_response = std::fs::File::from(server_response);
            serve_workspace_fs(&mut server_request, &mut server_response, filesystem.as_ref())
        });
        let client = BrokeredWorkspaceFs::new(
            std::fs::File::from(client_request),
            std::fs::File::from(client_response),
        );
        let visible = WorkspacePath::new("visible.txt").expect("workspace-relative path");

        assert_eq!(client.read_file(&visible).expect("read through broker"), b"visible");
        assert_eq!(
            client.write_atomic(&visible, b"changed").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        expect_unit(client.call(Operation::Close).expect("close broker")).expect("close response");
        broker.join().expect("workspace broker thread").expect("workspace broker result");
        assert_eq!(
            std::fs::read(workspace.path().join("visible.txt")).expect("read source file"),
            b"visible"
        );
    }

    struct EmptyFs;

    impl WorkspaceFs for EmptyFs {
        fn metadata(&self, _: &WorkspacePath) -> io::Result<WorkspaceMetadata> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn read_file(&self, _: &WorkspacePath) -> io::Result<Vec<u8>> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn read_dir(&self, _: &WorkspacePath) -> io::Result<Vec<WorkspaceDirEntry>> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn create_dir_all(&self, _: &WorkspacePath) -> io::Result<()> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn write_atomic(&self, _: &WorkspacePath, _: &[u8]) -> io::Result<()> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn remove_file(&self, _: &WorkspacePath) -> io::Result<()> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn rename(&self, _: &WorkspacePath, _: &WorkspacePath) -> io::Result<()> {
            Err(io::ErrorKind::NotFound.into())
        }
    }
}
