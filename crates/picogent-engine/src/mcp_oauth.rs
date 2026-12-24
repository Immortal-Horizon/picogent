//! Interactive authorization-code OAuth for remote MCP servers.
//!
//! This flow belongs to the per-user client. The shared system daemon must
//! not read a user's OAuth credentials or broker the user's browser session.

use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;
use sha2::Digest as _;
use std::collections::HashMap;
use std::io::IsTerminal;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

const CALLBACK_PATH: &str = "/oauth/callback";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const CALLBACK_MAX_BYTES: usize = 16 * 1024;
const MAX_OAUTH_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_TOKEN_LIFETIME_SECONDS: u64 = 31_536_000;
const TOKEN_REFRESH_SKEW_SECONDS: u64 = 60;
static PROFILE_REFRESH_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

/// Host-side OAuth header source attached to one workspace's HTTP MCP server.
/// The profile's token endpoint is pinned when the user approves it at connect.
pub struct McpOAuthAuthorizationProvider {
    config_dir: PathBuf,
    backend: picogent_config::credential_store::Backend,
    server: String,
    workspace: PathBuf,
    server_url: String,
}

impl McpOAuthAuthorizationProvider {
    #[must_use]
    pub fn new(
        config_dir: PathBuf,
        backend: picogent_config::credential_store::Backend,
        server: String,
        workspace: PathBuf,
        server_url: String,
    ) -> Self {
        Self { config_dir, backend, server, workspace, server_url }
    }
}

impl neurust::mcp::transport::HttpAuthorizationProvider for McpOAuthAuthorizationProvider {
    fn authorization_header(&self) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move {
            let Some(profile) = crate::mcp_oauth_profile::load(
                &self.config_dir,
                self.backend,
                &self.server,
                &self.workspace,
                &self.server_url,
            )?
            else {
                return Err(format!(
                    "MCP OAuth is enabled for `{}` but no credentials are saved for this workspace",
                    self.server
                ));
            };
            let profile =
                usable_profile(&self.config_dir, self.backend, &self.workspace, profile).await?;
            Ok(Some(format!("Bearer {}", profile.access_token)))
        })
    }
}

async fn usable_profile(
    config_dir: &Path,
    backend: picogent_config::credential_store::Backend,
    workspace: &Path,
    profile: crate::mcp_oauth_profile::McpOAuthProfile,
) -> Result<crate::mcp_oauth_profile::McpOAuthProfile, String> {
    if token_is_usable(&profile) {
        return Ok(profile);
    }
    let lock = PROFILE_REFRESH_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    let current = crate::mcp_oauth_profile::load(
        config_dir,
        backend,
        &profile.server,
        workspace,
        &profile.server_url,
    )?
    .ok_or_else(|| "MCP OAuth credentials were removed during token refresh".to_string())?;
    if token_is_usable(&current) {
        return Ok(current);
    }
    let refresh_token = current
        .refresh_token
        .as_deref()
        .ok_or_else(|| "MCP OAuth access token expired; reconnect this server".to_string())?;
    let http = crate::mcp_oauth_discovery::discovery_http_client()?;
    let response = http
        .post(&current.token_endpoint)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", current.client_id.as_str()),
            ("resource", current.resource.as_str()),
        ])
        .send()
        .await
        .map_err(|_| "MCP OAuth refresh request failed".to_string())?;
    if !response.status().is_success() {
        return Err(format!("MCP OAuth refresh returned HTTP {}", response.status()));
    }
    let tokens: TokenResponse = read_json_response(response).await?;
    if !valid_token_response(&tokens) {
        return Err("MCP OAuth refresh returned an invalid token response".into());
    }
    let now = unix_now()?;
    let mut updated = current;
    updated.access_token = tokens.access_token;
    updated.refresh_token = tokens.refresh_token.or(updated.refresh_token);
    updated.token_type = "Bearer".into();
    updated.expires_at_unix = now
        .checked_add(tokens.expires_in)
        .ok_or_else(|| "MCP OAuth token expiration overflowed".to_string())?;
    if let Some(scopes) = tokens.scope {
        updated.scopes = scopes.split_ascii_whitespace().map(str::to_owned).collect();
    }
    crate::mcp_oauth_profile::save(config_dir, backend, workspace, &updated)?;
    Ok(updated)
}

fn token_is_usable(profile: &crate::mcp_oauth_profile::McpOAuthProfile) -> bool {
    unix_now()
        .is_ok_and(|now| profile.expires_at_unix > now.saturating_add(TOKEN_REFRESH_SKEW_SECONDS))
}

fn valid_token_response(tokens: &TokenResponse) -> bool {
    !tokens.access_token.trim().is_empty()
        && tokens.access_token.len() <= 8192
        && !tokens.access_token.chars().any(char::is_control)
        && tokens.token_type.eq_ignore_ascii_case("bearer")
        && tokens.expires_in > 0
        && tokens.expires_in <= MAX_TOKEN_LIFETIME_SECONDS
        && tokens.refresh_token.as_ref().is_none_or(|refresh| {
            !refresh.trim().is_empty()
                && refresh.len() <= 8192
                && !refresh.chars().any(char::is_control)
        })
}

fn unix_now() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| "system clock is before the Unix epoch".to_string())
}

#[derive(Debug, Deserialize)]
struct ClientRegistrationResponse {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: u64,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Callback {
    code: Option<String>,
    state: Option<String>,
    issuer: Option<String>,
    error: Option<String>,
}

/// Connects a configured HTTP MCP server and stores its tokens in the
/// selected per-user credential backend.
pub async fn connect(
    config_dir: &Path,
    backend: picogent_config::credential_store::Backend,
    server: &str,
    workspace: &Path,
    server_url: &str,
    client_metadata_url: Option<&str>,
    mut confirm_origin: impl FnMut(&str) -> Result<bool, String>,
) -> Result<crate::mcp_oauth_profile::McpOAuthProfile, String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err("MCP OAuth connect requires an interactive terminal".into());
    }
    let workspace = workspace
        .canonicalize()
        .map_err(|error| format!("cannot resolve MCP OAuth workspace: {error}"))?;
    let resource =
        Url::parse(server_url).map_err(|_| "configured remote MCP URL is invalid".to_string())?;
    let mut approvals = crate::mcp_oauth_discovery::HostApprovals::default();

    let protected_resource = crate::mcp_oauth_discovery::discover_protected_resource(
        server_url,
        &mut approvals,
        &mut confirm_origin,
    )
    .await?;
    let issuer = protected_resource
        .authorization_servers
        .first()
        .ok_or_else(|| "MCP OAuth metadata did not provide an authorization server".to_string())?;
    let authorization_server = crate::mcp_oauth_discovery::discover_authorization_server(
        issuer,
        &mut approvals,
        &mut confirm_origin,
    )
    .await?;
    let registration = authorization_server.select_registration(client_metadata_url)?;
    let authorization_endpoint = Url::parse(&authorization_server.authorization_endpoint)
        .map_err(|_| "OAuth authorization endpoint is invalid".to_string())?;
    let token_endpoint = Url::parse(&authorization_server.token_endpoint)
        .map_err(|_| "OAuth token endpoint is invalid".to_string())?;
    approvals.confirm_url(&authorization_endpoint, &mut confirm_origin)?;
    approvals.confirm_url(&token_endpoint, &mut confirm_origin)?;
    match registration {
        crate::mcp_oauth_discovery::ClientRegistration::ClientIdMetadataDocument => {
            let metadata_url = client_metadata_url
                .ok_or_else(|| "OAuth Client ID Metadata URL is missing".to_string())?;
            let metadata_url = Url::parse(metadata_url)
                .map_err(|_| "OAuth Client ID Metadata URL is invalid".to_string())?;
            approvals.confirm_url(&metadata_url, &mut confirm_origin)?;
        }
        crate::mcp_oauth_discovery::ClientRegistration::DynamicClientRegistration => {
            let endpoint = authorization_server
                .registration_endpoint
                .as_deref()
                .ok_or_else(|| "OAuth server has no dynamic registration endpoint".to_string())?;
            let endpoint = Url::parse(endpoint)
                .map_err(|_| "OAuth registration endpoint is invalid".to_string())?;
            approvals.confirm_url(&endpoint, &mut confirm_origin)?;
        }
    }

    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .map_err(|error| format!("cannot start the MCP OAuth callback: {error}"))?;
    let local = listener
        .local_addr()
        .map_err(|error| format!("cannot inspect the MCP OAuth callback: {error}"))?;
    let redirect_uri = format!("http://127.0.0.1:{}{CALLBACK_PATH}", local.port());

    let http = crate::mcp_oauth_discovery::discovery_http_client()?;
    let client_id = match registration {
        crate::mcp_oauth_discovery::ClientRegistration::ClientIdMetadataDocument => {
            let metadata_url = client_metadata_url
                .ok_or_else(|| "OAuth Client ID Metadata URL is missing".to_string())?;
            let metadata_url = Url::parse(metadata_url)
                .map_err(|_| "OAuth Client ID Metadata URL is invalid".to_string())?;
            metadata_url.to_string()
        }
        crate::mcp_oauth_discovery::ClientRegistration::DynamicClientRegistration => {
            let endpoint = authorization_server
                .registration_endpoint
                .as_deref()
                .ok_or_else(|| "OAuth server has no dynamic registration endpoint".to_string())?;
            let endpoint = Url::parse(endpoint)
                .map_err(|_| "OAuth registration endpoint is invalid".to_string())?;
            let registration_document = json!({
                "application_type": "native",
                "client_name": "Picogent",
                "redirect_uris": [redirect_uri],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none"
            });
            let response = http
                .post(endpoint)
                .json(&registration_document)
                .send()
                .await
                .map_err(|_| "OAuth dynamic client registration request failed".to_string())?;
            if !response.status().is_success() {
                return Err(format!(
                    "OAuth dynamic client registration returned HTTP {}",
                    response.status()
                ));
            }
            let registered: ClientRegistrationResponse = read_json_response(response).await?;
            if !registered.is_valid_public_client() {
                return Err("OAuth server returned an invalid public client registration".into());
            }
            registered.client_id
        }
    };

    let state = random_token();
    let verifier = format!("{}{}", random_token(), random_token());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    let mut authorization_url = authorization_endpoint;
    {
        let mut query = authorization_url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", resource.as_str());
        let scopes = protected_resource.scopes_supported.join(" ");
        if !scopes.is_empty() {
            query.append_pair("scope", &scopes);
        }
    }

    println!("Opening the system browser for MCP sign-in…");
    if webbrowser::open(authorization_url.as_str()).is_err() {
        println!("Open this URL to continue sign-in:\n{authorization_url}");
    }
    let callback = tokio::time::timeout(CALLBACK_TIMEOUT, receive_callback(listener))
        .await
        .map_err(|_| "MCP sign-in timed out".to_string())??;
    if callback.state.as_deref() != Some(state.as_str()) {
        return Err("MCP OAuth callback state did not match".into());
    }
    authorization_server.validate_response_issuer(callback.issuer.as_deref())?;
    if let Some(error) = callback.error.as_deref() {
        return Err(format!("MCP authorization was not completed ({})", safe_error(error)));
    }
    let code =
        callback.code.as_deref().filter(|code| !code.is_empty()).ok_or_else(|| {
            "MCP OAuth callback did not contain an authorization code".to_string()
        })?;

    let token_response = http
        .post(token_endpoint.clone())
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri.as_str()),
            ("client_id", client_id.as_str()),
            ("code_verifier", verifier.as_str()),
            ("resource", resource.as_str()),
        ])
        .send()
        .await
        .map_err(|_| "MCP OAuth token exchange failed".to_string())?;
    if !token_response.status().is_success() {
        return Err(format!("MCP OAuth token exchange returned HTTP {}", token_response.status()));
    }
    let token: TokenResponse = read_json_response(token_response).await?;
    if !valid_token_response(&token) {
        return Err("OAuth token response contained invalid credentials or expiration".into());
    }
    let scopes = token
        .scope
        .unwrap_or_else(|| protected_resource.scopes_supported.join(" "))
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let now = unix_now()?;
    let expires_at_unix = now
        .checked_add(token.expires_in)
        .ok_or_else(|| "OAuth token expiration overflowed".to_string())?;
    let profile = crate::mcp_oauth_profile::McpOAuthProfile {
        server: server.to_owned(),
        workspace: workspace.to_string_lossy().into_owned(),
        server_url: server_url.to_owned(),
        resource: resource.to_string(),
        issuer: authorization_server.issuer,
        token_endpoint: token_endpoint.to_string(),
        client_id,
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        token_type: "Bearer".to_owned(),
        expires_at_unix,
        scopes,
    };
    crate::mcp_oauth_profile::save(config_dir, backend, &workspace, &profile)?;
    Ok(profile)
}

impl ClientRegistrationResponse {
    fn is_valid_public_client(&self) -> bool {
        !self.client_id.trim().is_empty()
            && self.client_id.len() <= 8192
            && !self.client_id.chars().any(char::is_control)
            && self.client_secret.is_none()
    }
}

async fn read_json_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, String> {
    if let Some(length) = response.content_length()
        && length > MAX_OAUTH_RESPONSE_BYTES as u64
    {
        return Err("OAuth response exceeded the 256 KiB limit".into());
    }
    use futures_util::StreamExt;
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "cannot read OAuth response".to_string())?;
        if body.len().saturating_add(chunk.len()) > MAX_OAUTH_RESPONSE_BYTES {
            return Err("OAuth response exceeded the 256 KiB limit".into());
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| "OAuth response was invalid JSON".to_string())
}

fn random_token() -> String {
    // UUID v4 is generated from the operating system's random source.
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

async fn receive_callback(listener: TcpListener) -> Result<Callback, String> {
    let (mut stream, remote) =
        listener.accept().await.map_err(|_| "cannot accept MCP OAuth callback".to_string())?;
    if !remote.ip().is_loopback() {
        return Err("MCP OAuth callback came from a non-loopback address".into());
    }
    let mut request = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    loop {
        let count = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .map_err(|_| "MCP OAuth callback request timed out".to_string())?
            .map_err(|_| "cannot read MCP OAuth callback".to_string())?;
        if count == 0 {
            break;
        }
        if request.len().saturating_add(count) > CALLBACK_MAX_BYTES {
            let _ = respond(&mut stream, false).await;
            return Err("MCP OAuth callback request was too large".into());
        }
        request.extend_from_slice(&chunk[..count]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let callback = parse_callback(&request);
    respond(&mut stream, callback.is_ok()).await?;
    callback
}

async fn respond(stream: &mut TcpStream, success: bool) -> Result<(), String> {
    let (status, body) = if success {
        ("200 OK", "Picogent sign-in completed. You may close this tab.\n")
    } else {
        ("400 Bad Request", "Invalid OAuth callback. Return to Picogent.\n")
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .map_err(|_| "cannot respond to MCP OAuth callback".to_string())
}

fn parse_callback(request: &[u8]) -> Result<Callback, String> {
    let request = std::str::from_utf8(request)
        .map_err(|_| "MCP OAuth callback request was invalid".to_string())?;
    if request.len() > CALLBACK_MAX_BYTES {
        return Err("MCP OAuth callback request was too large".into());
    }
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_ascii_whitespace().nth(1))
        .ok_or_else(|| "MCP OAuth callback request was invalid".to_string())?;
    if !request.starts_with("GET ") {
        return Err("MCP OAuth callback must use GET".into());
    }
    let url = Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|_| "MCP OAuth callback URL was invalid".to_string())?;
    if url.path() != CALLBACK_PATH || url.fragment().is_some() {
        return Err("MCP OAuth callback path was invalid".into());
    }
    let mut values = HashMap::new();
    for (key, value) in url.query_pairs() {
        if values.insert(key.to_string(), value.to_string()).is_some() {
            return Err("MCP OAuth callback contains duplicate parameters".into());
        }
    }
    let callback = Callback {
        code: values.remove("code"),
        state: values.remove("state"),
        issuer: values.remove("iss"),
        error: values.remove("error"),
    };
    if values.keys().any(|key| key.len() > 128)
        || callback
            .code
            .iter()
            .chain(callback.state.iter())
            .chain(callback.issuer.iter())
            .any(|value| value.len() > 8192 || value.chars().any(char::is_control))
    {
        return Err("MCP OAuth callback contained invalid values".into());
    }
    Ok(callback)
}

fn safe_error(value: &str) -> &str {
    if !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    {
        value
    } else {
        "authorization_error"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neurust::mcp::transport::{
        CallContext, HttpAuthorizationProvider, HttpEgressAuthorizer, HttpTransport, Transport,
    };
    use neurust::tool::NetworkDestination;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn callback_parser_rejects_wrong_path_method_and_duplicate_fields() {
        assert!(parse_callback(b"GET /other?code=x&state=s HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_callback(b"POST /oauth/callback?code=x&state=s HTTP/1.1\r\n\r\n").is_err());
        assert!(
            parse_callback(b"GET /oauth/callback?code=x&code=y&state=s HTTP/1.1\r\n\r\n").is_err()
        );
    }

    #[test]
    fn callback_parser_reads_state_code_and_issuer() {
        let callback = parse_callback(
            b"GET /oauth/callback?code=abc&state=xyz&iss=https%3A%2F%2Fauth.example.test HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .unwrap();
        assert_eq!(callback.code.as_deref(), Some("abc"));
        assert_eq!(callback.state.as_deref(), Some("xyz"));
        assert_eq!(callback.issuer.as_deref(), Some("https://auth.example.test"));
    }

    #[test]
    fn dcr_response_must_be_public_and_client_id_is_bounded() {
        let public: ClientRegistrationResponse = serde_json::from_value(json!({
            "client_id": "https://client.example.test/metadata"
        }))
        .unwrap();
        assert!(public.is_valid_public_client());
        let confidential: ClientRegistrationResponse = serde_json::from_value(json!({
            "client_id": "client",
            "client_secret": "secret"
        }))
        .unwrap();
        assert!(!confidential.client_secret.as_deref().unwrap().is_empty());
        assert!(!confidential.is_valid_public_client());
    }

    struct FixedEgressAuthorizer {
        address: SocketAddr,
    }

    impl HttpEgressAuthorizer for FixedEgressAuthorizer {
        fn authorize<'a>(
            &'a self,
            _context: &'a CallContext,
            _destination: &'a NetworkDestination,
        ) -> BoxFuture<'a, Result<Vec<SocketAddr>, String>> {
            Box::pin(async move { Ok(vec![self.address]) })
        }
    }

    async fn read_http_request(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0, "HTTP request ended before its headers");
            bytes.extend_from_slice(&chunk[..read]);
            let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let header_end = header_end + 4;
            let header_text = String::from_utf8_lossy(&bytes[..header_end]);
            let content_length = header_text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while bytes.len() < header_end + content_length {
                let read = stream.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0, "HTTP request ended before its body");
                bytes.extend_from_slice(&chunk[..read]);
            }
            break;
        }
        String::from_utf8(bytes).unwrap()
    }

    async fn write_json_response(stream: &mut TcpStream, status: &str, body: &str) {
        let wire = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(wire.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn expired_oauth_grant_refreshes_before_real_mcp_request_and_persists_recovery() {
        let token_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let token_address = token_listener.local_addr().unwrap();
        let token_task = tokio::spawn(async move {
            let (mut stream, _) = token_listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await;
            assert!(request.starts_with("POST /token "));
            assert!(request.contains("grant_type=refresh_token"));
            assert!(request.contains("refresh_token=refresh-old"));
            write_json_response(
                &mut stream,
                "200 OK",
                r#"{"access_token":"fresh-access","token_type":"Bearer","expires_in":3600,"refresh_token":"refresh-new"}"#,
            )
            .await;
        });

        let mcp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mcp_address = mcp_listener.local_addr().unwrap();
        let mcp_task = tokio::spawn(async move {
            let (mut stream, _) = mcp_listener.accept().await.unwrap();
            let request = read_http_request(&mut stream).await;
            assert!(request.contains("authorization: Bearer fresh-access"));
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "serverInfo": {"name": "oauth-fixture", "version": "1"}
                }
            })
            .to_string();
            write_json_response(&mut stream, "200 OK", &body).await;
        });

        let config_dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let server_url = format!("http://{mcp_address}/mcp");
        let token_endpoint = format!("http://{token_address}/token");
        let profile = crate::mcp_oauth_profile::McpOAuthProfile {
            server: "docs".into(),
            workspace: workspace.path().canonicalize().unwrap().to_string_lossy().into_owned(),
            server_url: server_url.clone(),
            resource: format!("http://{mcp_address}"),
            issuer: format!("http://{token_address}/issuer"),
            token_endpoint,
            client_id: "picogent-test-client".into(),
            access_token: "expired-access".into(),
            refresh_token: Some("refresh-old".into()),
            token_type: "Bearer".into(),
            expires_at_unix: 0,
            scopes: vec!["mcp:read".into()],
        };
        crate::mcp_oauth_profile::save(
            config_dir.path(),
            picogent_config::credential_store::Backend::Config,
            workspace.path(),
            &profile,
        )
        .unwrap();

        let provider = McpOAuthAuthorizationProvider::new(
            config_dir.path().to_owned(),
            picogent_config::credential_store::Backend::Config,
            "docs".into(),
            workspace.path().to_owned(),
            server_url.clone(),
        );
        let transport = HttpTransport::new_with_egress_and_authorization(
            server_url,
            HashMap::new(),
            Duration::from_secs(5),
            &[mcp_address],
            Arc::new(FixedEgressAuthorizer { address: mcp_address }),
            Some(Arc::new(provider)),
        )
        .unwrap();
        let response = transport.request(1, "initialize", None).await.unwrap();
        assert_eq!(response["protocolVersion"], "2024-11-05");

        let recovered = crate::mcp_oauth_profile::load(
            config_dir.path(),
            picogent_config::credential_store::Backend::Config,
            "docs",
            workspace.path(),
            &format!("http://{mcp_address}/mcp"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(recovered.access_token, "fresh-access");
        assert_eq!(recovered.refresh_token.as_deref(), Some("refresh-new"));
        token_task.await.unwrap();
        mcp_task.await.unwrap();
    }

    #[tokio::test]
    async fn expired_oauth_grant_without_refresh_token_reports_reconnect_recovery() {
        let config_dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::mcp_oauth_profile::McpOAuthProfile {
            server: "docs".into(),
            workspace: workspace.path().canonicalize().unwrap().to_string_lossy().into_owned(),
            server_url: "http://127.0.0.1:1/mcp".into(),
            resource: "http://127.0.0.1:1".into(),
            issuer: "http://127.0.0.1:1/issuer".into(),
            token_endpoint: "http://127.0.0.1:1/token".into(),
            client_id: "picogent-test-client".into(),
            access_token: "expired-access".into(),
            refresh_token: None,
            token_type: "Bearer".into(),
            expires_at_unix: 0,
            scopes: Vec::new(),
        };
        crate::mcp_oauth_profile::save(
            config_dir.path(),
            picogent_config::credential_store::Backend::Config,
            workspace.path(),
            &profile,
        )
        .unwrap();
        let provider = McpOAuthAuthorizationProvider::new(
            config_dir.path().to_owned(),
            picogent_config::credential_store::Backend::Config,
            "docs".into(),
            workspace.path().to_owned(),
            profile.server_url.clone(),
        );
        let error = provider.authorization_header().await.unwrap_err();
        assert!(error.contains("reconnect this server"), "unexpected recovery error: {error}");
    }
}
