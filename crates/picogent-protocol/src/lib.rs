//! Shared wire contract for Picogent local daemon IPC.
//!
//! This crate deliberately has no dependency on the engine, store, or sandbox
//! crates. Client configuration snapshots and operation payloads stay opaque
//! JSON values at the protocol boundary.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::fmt;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_REQUEST_BYTES: usize = 3 * 1024 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Durable event names carried by daemon follow streams.
pub mod event_kind {
    pub const SESSION_EXECUTION_SUCCEEDED: &str = "session.execution.succeeded";
    pub const SESSION_EXECUTION_FAILED: &str = "session.execution.failed";
    pub const SESSION_EXECUTION_INTERRUPTED: &str = "session.execution.interrupted";
    pub const STEP_STARTED: &str = "session.step.started";
    pub const MESSAGE_PART_UPDATED: &str = "message.part.updated";
    pub const TEXT_DELTA: &str = "session.text.delta";
    pub const TOOL_CALLED: &str = "session.tool.called";
    pub const PERMISSION_ASKED: &str = "permission.asked";
    pub const QUESTION_ASKED: &str = "question.asked";
}

#[derive(Debug)]
pub enum FrameReadError {
    Transport(io::Error),
    Invalid(String),
}

impl fmt::Display for FrameReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => error.fmt(formatter),
            Self::Invalid(message) => formatter.write_str(message),
        }
    }
}

#[derive(Debug)]
pub enum FrameWriteError {
    Transport(io::Error),
    Invalid(String),
}

impl fmt::Display for FrameWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => error.fmt(formatter),
            Self::Invalid(message) => formatter.write_str(message),
        }
    }
}

/// Selects the local daemon endpoint a Picogent client uses.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DaemonEndpointPolicy {
    /// Prefer the system daemon, then use the per-user daemon if it is absent.
    #[default]
    Automatic,
    /// Connect only to the current user's daemon.
    PerUser,
    /// Connect only to the system daemon.
    System,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub protocol: u16,
    pub operation: String,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub after: Option<i64>,
    #[serde(default)]
    pub data: Value,
    #[serde(default)]
    pub client_config: Option<Value>,
    #[serde(default)]
    pub client_configs: Vec<ClientWorkspaceConfig>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientWorkspaceConfig {
    pub workspace: String,
    pub snapshot: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub protocol: u16,
    pub status: String,
    pub version: String,
    pub pid: u32,
    #[serde(default)]
    pub data: Value,
}

/// Agent metadata returned by workspace discovery operations.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentSummary {
    pub id: String,
    pub name: String,
    pub selectable: bool,
    pub tools: std::collections::HashMap<String, bool>,
}

/// A bounded transcript search match returned by the daemon.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub session_title: Option<String>,
    pub message_id: String,
    pub role: String,
    pub created_at: i64,
    pub excerpt: String,
}

/// Stable session metadata returned by list and create operations.
///
/// Daemons may include additional runtime/storage fields in v1 responses;
/// clients intentionally ignore those fields so this DTO does not depend on
/// Neurust's persistence model.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub model_ref: Option<String>,
    #[serde(default)]
    pub permission_mode: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

/// Token counters included with a delegated session result.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DelegationTokenUsage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub reasoning: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
}

/// Persisted session fields returned for a child delegation.
///
/// This intentionally mirrors the stable JSON shape without depending on
/// Neurust's storage crate.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct DelegationSessionSummary {
    pub id: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub forked_from: Option<String>,
    pub project_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub model_ref: Option<String>,
    #[serde(default)]
    pub permission_mode: String,
    #[serde(default)]
    pub policy_generation: u64,
    #[serde(default)]
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub archived_at: Option<i64>,
    #[serde(default)]
    pub tokens: DelegationTokenUsage,
    #[serde(default)]
    pub cost: f64,
}

/// A child session together with its current or most recent execution state.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct DelegationSummary {
    #[serde(flatten)]
    pub session: DelegationSessionSummary,
    pub status: DelegationStatus,
}

/// Current or most recent execution state of a child delegation.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DelegationStatus {
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Idle,
    Unknown,
}

impl DelegationStatus {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}

/// Bounded process result for a client-requested check operation.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CheckOutput {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub truncated: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Client-owned session creation fields accepted by `session.create`.
/// Permission names are validated by the daemon so this wire type stays
/// independent of Neurust's permission model.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub forked_from: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<String>,
}

/// Prompt submission envelope for `session.prompt`.
///
/// The nested value is opaque here because its attachment and policy shapes
/// are owned by the runtime; the daemon validates it before admission.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SessionPromptRequest {
    pub input: Value,
    #[serde(default)]
    pub queue: bool,
}

/// Headless interactive run request accepted by `session.run`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct RunRequest {
    pub text: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub continue_last: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub new_session_id: Option<String>,
    #[serde(default)]
    pub submission_id: Option<String>,
}

/// Terminal or active state of one daemon-owned shell job.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ShellOutcome {
    Running,
    Exited(i32),
    Killed,
    Interrupted,
}

impl ShellOutcome {
    #[must_use]
    pub const fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }
}

/// Bounded output returned for a daemon-owned shell job.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ShellChunk {
    pub text: String,
    pub cursor: u64,
    pub remaining: u64,
    pub outcome: ShellOutcome,
}

/// User response to a daemon-owned agent question.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InteractionAnswer {
    Answered { answers: Vec<String> },
    Cancelled,
}

pub fn encode_request(request: &Request) -> Result<Vec<u8>, String> {
    encode(request, MAX_REQUEST_BYTES, "request")
}

pub fn encode_response(response: &Response) -> Result<Vec<u8>, String> {
    encode(response, MAX_RESPONSE_BYTES, "response")
}

fn encode<T: Serialize>(value: &T, limit: usize, label: &str) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    if bytes.is_empty() || bytes.len() > limit {
        return Err(format!("daemon {label} exceeds the {limit} byte limit"));
    }
    Ok(bytes)
}

pub async fn read_request<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Request, String> {
    read_frame(reader, MAX_REQUEST_BYTES, "request").await
}

pub async fn read_response<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Response, String> {
    read_response_classified(reader).await.map_err(|error| error.to_string())
}

pub async fn read_response_classified<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Response, FrameReadError> {
    let mut prefix = [0_u8; 4];
    reader.read_exact(&mut prefix).await.map_err(FrameReadError::Transport)?;
    let length = u32::from_be_bytes(prefix) as usize;
    if length == 0 || length > MAX_RESPONSE_BYTES {
        return Err(FrameReadError::Invalid(format!(
            "invalid daemon response frame size {length}"
        )));
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await.map_err(FrameReadError::Transport)?;
    serde_json::from_slice(&bytes).map_err(|error| FrameReadError::Invalid(error.to_string()))
}

async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    limit: usize,
    label: &str,
) -> Result<T, String> {
    let mut prefix = [0_u8; 4];
    reader.read_exact(&mut prefix).await.map_err(|error| error.to_string())?;
    let length = u32::from_be_bytes(prefix) as usize;
    if length == 0 || length > limit {
        return Err(format!("invalid daemon {label} frame size {length}"));
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await.map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

pub async fn write_request<W: AsyncWrite + Unpin>(
    writer: &mut W,
    request: &Request,
) -> Result<(), String> {
    write_encoded(writer, encode_request(request)?).await
}

pub async fn write_request_classified<W: AsyncWrite + Unpin>(
    writer: &mut W,
    request: &Request,
) -> Result<(), FrameWriteError> {
    let bytes = encode_request(request).map_err(FrameWriteError::Invalid)?;
    write_encoded_classified(writer, bytes).await
}

pub async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &Response,
) -> Result<(), String> {
    write_encoded(writer, encode_response(response)?).await
}

async fn write_encoded<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: Vec<u8>,
) -> Result<(), String> {
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await
        .map_err(|error| error.to_string())?;
    writer.write_all(&bytes).await.map_err(|error| error.to_string())
}

async fn write_encoded_classified<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: Vec<u8>,
) -> Result<(), FrameWriteError> {
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await
        .map_err(FrameWriteError::Transport)?;
    writer.write_all(&bytes).await.map_err(FrameWriteError::Transport)
}

pub fn incompatible_response(version: &str, pid: u32, requested: u16) -> Response {
    Response {
        protocol: PROTOCOL_VERSION,
        status: "incompatible".to_owned(),
        version: version.to_owned(),
        pid,
        data: serde_json::json!({
            "requested_protocol": requested,
            "supported_protocols": [PROTOCOL_VERSION],
            "error": format!(
                "daemon protocol {requested} is unsupported; this daemon supports protocol {PROTOCOL_VERSION}"
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn request_and_response_fixtures_round_trip_with_v1_framing() {
        let request: Request = serde_json::from_str(include_str!(
            "../../../protocol/daemon/fixtures/v1/health-request.json"
        ))
        .unwrap();
        let (mut writer, mut reader) = duplex(8192);
        write_request(&mut writer, &request).await.unwrap();
        let decoded = read_request(&mut reader).await.unwrap();
        assert_eq!(decoded.operation, "health");
        assert_eq!(decoded.protocol, PROTOCOL_VERSION);

        let response: Response = serde_json::from_str(include_str!(
            "../../../protocol/daemon/fixtures/v1/health-response.json"
        ))
        .unwrap();
        let (mut writer, mut reader) = duplex(8192);
        write_response(&mut writer, &response).await.unwrap();
        let decoded = read_response(&mut reader).await.unwrap();
        assert_eq!(decoded.status, "ok");
        assert_eq!(decoded.protocol, PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn request_frame_limits_are_checked_before_body_read() {
        let (mut writer, mut reader) = duplex(4);
        writer.write_all(&((MAX_REQUEST_BYTES as u32) + 1).to_be_bytes()).await.unwrap();
        assert!(read_request(&mut reader).await.unwrap_err().contains("frame size"));
    }

    #[tokio::test]
    async fn classified_response_read_separates_transport_and_protocol_errors() {
        let (mut writer, mut reader) = duplex(8);
        writer.write_all(&[0, 0, 0, 2, b'{', b'}']).await.unwrap();
        assert!(matches!(
            read_response_classified(&mut reader).await,
            Err(FrameReadError::Invalid(_))
        ));

        let (mut writer, mut reader) = duplex(8);
        writer.write_all(&[0, 0, 0, 5, b'{']).await.unwrap();
        drop(writer);
        assert!(matches!(
            read_response_classified(&mut reader).await,
            Err(FrameReadError::Transport(_))
        ));
    }

    #[test]
    fn incompatibility_payload_matches_the_v1_contract() {
        let response = incompatible_response("2.0.0", 7, 2);
        assert_eq!(response.protocol, PROTOCOL_VERSION);
        assert_eq!(response.status, "incompatible");
        assert_eq!(response.data["supported_protocols"], serde_json::json!([1]));
    }

    #[test]
    fn shared_operation_types_round_trip_without_engine_types() {
        let agent = AgentSummary {
            id: "build".to_owned(),
            name: "Build".to_owned(),
            selectable: true,
            tools: std::collections::HashMap::from([("shell".to_owned(), true)]),
        };
        let agent_json = serde_json::to_value(&agent).unwrap();
        assert_eq!(serde_json::from_value::<AgentSummary>(agent_json).unwrap(), agent);

        let search_hit = SessionSearchHit {
            session_id: "ses_1".to_owned(),
            session_title: Some("Session".to_owned()),
            message_id: "msg_1".to_owned(),
            role: "assistant".to_owned(),
            created_at: 42,
            excerpt: "result".to_owned(),
        };
        let search_json = serde_json::to_value(&search_hit).unwrap();
        assert_eq!(serde_json::from_value::<SessionSearchHit>(search_json).unwrap(), search_hit);

        let session: SessionSummary = serde_json::from_value(serde_json::json!({
            "id": "ses_123",
            "title": "review",
            "agent_id": "build",
            "model_ref": "provider/model",
            "permission_mode": "ask",
            "pinned": true,
            "created_at": 10,
            "updated_at": 20,
            "project_id": "project-1",
            "tokens": {"input": 2, "output": 3},
            "cost": 0.01
        }))
        .expect("session summary ignores storage-specific fields");
        assert_eq!(session.id, "ses_123");
        assert_eq!(session.title.as_deref(), Some("review"));
        assert_eq!(session.permission_mode, "ask");
        assert!(session.pinned);

        let fixture_response: Response = serde_json::from_str(include_str!(
            "../../../protocol/daemon/fixtures/v1/session-list-response.json"
        ))
        .unwrap();
        let fixture: Vec<SessionSummary> =
            serde_json::from_value(fixture_response.data).expect("fixture session array");
        assert_eq!(fixture.len(), 1);
        assert_eq!(fixture[0].id, "ses_123");

        let check = CheckOutput {
            exit_code: Some(0),
            timed_out: false,
            truncated: false,
            stdout: "ok".to_owned(),
            stderr: String::new(),
        };
        let check_json = serde_json::to_value(&check).unwrap();
        assert_eq!(serde_json::from_value::<CheckOutput>(check_json).unwrap(), check);

        let create = CreateSessionRequest {
            title: Some("Review".to_owned()),
            permission_mode: Some("prompt".to_owned()),
            ..Default::default()
        };
        let create_json = serde_json::to_value(&create).unwrap();
        assert_eq!(create_json["permission_mode"], "prompt");
        assert_eq!(serde_json::from_value::<CreateSessionRequest>(create_json).unwrap(), create);

        let prompt = SessionPromptRequest {
            input: serde_json::json!({"text": "inspect", "id": "sub_1"}),
            queue: true,
        };
        let prompt_json = serde_json::to_value(&prompt).unwrap();
        assert_eq!(prompt_json["input"]["id"], "sub_1");
        assert_eq!(serde_json::from_value::<SessionPromptRequest>(prompt_json).unwrap(), prompt);

        let run = RunRequest {
            text: "inspect".to_owned(),
            session: Some("ses_1".to_owned()),
            continue_last: false,
            model: None,
            agent: Some("review".to_owned()),
            new_session_id: None,
            submission_id: Some("sub_1".to_owned()),
        };
        let run_json = serde_json::to_value(&run).unwrap();
        assert_eq!(run_json["submission_id"], "sub_1");
        assert_eq!(serde_json::from_value::<RunRequest>(run_json).unwrap(), run);

        let chunk = ShellChunk {
            text: "done\n".to_owned(),
            cursor: 5,
            remaining: 0,
            outcome: ShellOutcome::Exited(0),
        };
        let chunk_json = serde_json::to_value(&chunk).unwrap();
        assert_eq!(chunk_json["outcome"]["exited"], 0);
        assert_eq!(serde_json::from_value::<ShellChunk>(chunk_json).unwrap(), chunk);

        let answer = InteractionAnswer::Answered { answers: vec!["yes".to_owned()] };
        let answer_json = serde_json::to_value(&answer).unwrap();
        assert_eq!(answer_json["kind"], "answered");
        assert_eq!(answer_json["answers"][0], "yes");
        assert_eq!(serde_json::from_value::<InteractionAnswer>(answer_json).unwrap(), answer);
    }
}
