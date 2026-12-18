//! OAuth authorization-code flow for the per-user ChatGPT Plan connection.
//!
//! This flow intentionally runs in the CLI process. The multi-user system
//! daemon must never proxy the user's browser authorization or provider token.

use base64::Engine as _;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

const ISSUER: &str = "https://auth.openai.com";
const RESOURCE: &str = "https://api.openai.com/v1";
const DISCOVERY: &str = "https://auth.openai.com/.well-known/openid-configuration";
const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
const CALLBACK_PATH: &str = "/auth/callback";
const PROFILE_LOCK_FILE: &str = "chatgpt-plan-profile.lock";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const CALLBACK_MAX_BYTES: usize = 16 * 1024;
const OAUTH_SCOPES: &[&str] = &[
    "openid",
    "profile",
    "email",
    "offline_access",
    "resource.invoke",
    "chatgpt.tokens.use.direct",
];
static PROFILE_REFRESH_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
    std::sync::OnceLock::new();

#[derive(Deserialize)]
struct ProviderMetadataDocument {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    revocation_endpoint: Option<String>,
}

struct ProviderMetadata {
    authorization_endpoint: Url,
    token_endpoint: Url,
    jwks_uri: Url,
    revocation_endpoint: Option<Url>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: u64,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Callback {
    code: Option<String>,
    state: Option<String>,
    client_id: Option<String>,
    scope: Option<String>,
    error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct ChatGptModel {
    pub slug: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisconnectStatus {
    NotConnected,
    RemoteRevocationConfirmed,
    RemoteRevocationUnconfirmed,
}

/// Performs the OAuth code flow and writes the verified profile to the
/// selected user credential backend. The old profile is untouched on error.
pub async fn connect(
    config_dir: &Path,
    backend: crate::credential_store::Backend,
) -> Result<crate::chatgpt_auth::ChatGptPlanProfile, String> {
    let http = reqwest::Client::builder()
        .user_agent(format!("picogent/{}", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("cannot initialize OAuth HTTP client: {error}"))?;
    let metadata = discover(&http).await?;
    let previous = crate::chatgpt_auth::load(config_dir, backend)?;
    let host_id = crate::chatgpt_auth::host_id(config_dir)?;
    if previous.as_ref().is_some_and(|profile| profile.ext_agent_host_id != host_id) {
        return Err("saved ChatGPT Plan account belongs to another host identity".into());
    }

    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .map_err(|error| format!("cannot start the local OAuth callback: {error}"))?;
    let local = listener
        .local_addr()
        .map_err(|error| format!("cannot inspect the local OAuth callback: {error}"))?;
    let redirect_uri = format!("http://127.0.0.1:{}{CALLBACK_PATH}", local.port());
    let state = random_urlsafe(32);
    let nonce = random_urlsafe(32);
    let verifier = random_urlsafe(32);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    let (authorization_url, request_client_id) = authorization_url(
        &metadata.authorization_endpoint,
        &redirect_uri,
        &state,
        &nonce,
        &challenge,
        &host_id,
        previous.as_ref(),
    )?;

    println!("Opening the system browser for ChatGPT sign-in…");
    if webbrowser::open(authorization_url.as_str()).is_err() {
        println!("Open this URL to continue sign-in:\n{authorization_url}");
    }
    let callback = tokio::time::timeout(CALLBACK_TIMEOUT, receive_callback(listener))
        .await
        .map_err(|_| "ChatGPT sign-in timed out".to_string())??;
    if callback.state.as_deref() != Some(state.as_str()) {
        return Err("ChatGPT sign-in callback state did not match".into());
    }
    if let Some(error) = callback.error.as_deref() {
        return Err(format!(
            "ChatGPT authorization was not completed ({})",
            safe_oauth_error(error)
        ));
    }
    if let Some(client_id) = callback.client_id.as_deref()
        && request_client_id != DYNAMIC_CLIENT_ID
        && client_id != request_client_id
    {
        return Err("ChatGPT sign-in returned an unexpected client ID".into());
    }
    let client_id = match callback.client_id {
        Some(client_id) if !client_id.trim().is_empty() && client_id != DYNAMIC_CLIENT_ID => {
            client_id
        }
        None if request_client_id != DYNAMIC_CLIENT_ID => request_client_id,
        _ => return Err("ChatGPT did not return an issued OAuth client ID".into()),
    };
    let authorization_code = callback
        .code
        .as_deref()
        .filter(|code| !code.is_empty())
        .ok_or_else(|| "ChatGPT callback did not contain an authorization code".to_string())?;

    let response = http
        .post(metadata.token_endpoint.clone())
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", authorization_code),
            ("redirect_uri", redirect_uri.as_str()),
            ("client_id", client_id.as_str()),
            ("code_verifier", verifier.as_str()),
            ("resource", RESOURCE),
        ])
        .send()
        .await
        .map_err(|_| "ChatGPT token exchange failed".to_string())?;
    if !response.status().is_success() {
        return Err(format!("ChatGPT token exchange returned HTTP {}", response.status()));
    }
    let tokens: TokenResponse =
        response.json().await.map_err(|_| "ChatGPT token response was invalid".to_string())?;
    if tokens.access_token.is_empty() || !tokens.token_type.eq_ignore_ascii_case("bearer") {
        return Err("ChatGPT token response did not contain a bearer access token".into());
    }
    if tokens.expires_in == 0 || tokens.expires_in > 31_536_000 {
        return Err("ChatGPT token response has an invalid expiration".into());
    }
    let id_token = tokens
        .id_token
        .as_deref()
        .ok_or_else(|| "ChatGPT token response did not include an identity token".to_string())?;
    let identity = validate_id_token(&http, &metadata, id_token, &client_id, Some(&nonce)).await?;
    if previous.as_ref().is_some_and(|profile| profile.subject != identity.subject) {
        return Err(
            "ChatGPT sign-in returned a different account; disconnect the current account before switching"
                .into(),
        );
    }
    let scopes = tokens
        .scope
        .as_deref()
        .or(callback.scope.as_deref())
        .unwrap_or_default()
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let now = now_unix()?;
    let expires_at_unix = now
        .checked_add(tokens.expires_in)
        .ok_or_else(|| "ChatGPT token expiration overflowed".to_string())?;
    let lock = PROFILE_REFRESH_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    let _file_lock = acquire_profile_lock(config_dir)?;
    let latest = crate::chatgpt_auth::load(config_dir, backend)?;
    if previous.is_some() && latest.is_none() {
        return Err("saved ChatGPT account was disconnected while sign-in was in progress".into());
    }
    if latest.as_ref().is_some_and(|profile| profile.subject != identity.subject) {
        return Err("ChatGPT account changed while sign-in was in progress".into());
    }
    let profile = crate::chatgpt_auth::ChatGptPlanProfile {
        issuer: ISSUER.to_owned(),
        ext_agent_host_id: host_id,
        client_id,
        subject: identity.subject,
        email: identity.email,
        access_token: tokens.access_token,
        refresh_token: tokens
            .refresh_token
            .or_else(|| latest.as_ref().and_then(|profile| profile.refresh_token.clone())),
        id_token: Some(id_token.to_owned()),
        token_type: "Bearer".to_owned(),
        expires_at_unix,
        saved_at_unix: now,
        scopes,
    };
    crate::chatgpt_auth::save(config_dir, backend, &profile)?;
    Ok(profile)
}

async fn discover(http: &reqwest::Client) -> Result<ProviderMetadata, String> {
    let response = http
        .get(DISCOVERY)
        .send()
        .await
        .map_err(|_| "cannot load ChatGPT OAuth discovery metadata".to_string())?;
    if !response.status().is_success() {
        return Err(format!("ChatGPT OAuth discovery returned HTTP {}", response.status()));
    }
    let document: ProviderMetadataDocument = response
        .json()
        .await
        .map_err(|_| "ChatGPT OAuth discovery metadata is invalid".to_string())?;
    if document.issuer != ISSUER {
        return Err("ChatGPT OAuth discovery returned an unexpected issuer".into());
    }
    let metadata = ProviderMetadata {
        authorization_endpoint: Url::parse(&document.authorization_endpoint)
            .map_err(|_| "ChatGPT authorization endpoint is invalid".to_string())?,
        token_endpoint: Url::parse(&document.token_endpoint)
            .map_err(|_| "ChatGPT token endpoint is invalid".to_string())?,
        jwks_uri: Url::parse(&document.jwks_uri)
            .map_err(|_| "ChatGPT signing-key endpoint is invalid".to_string())?,
        revocation_endpoint: document
            .revocation_endpoint
            .map(|endpoint| {
                Url::parse(&endpoint)
                    .map_err(|_| "ChatGPT revocation endpoint is invalid".to_string())
            })
            .transpose()?,
    };
    let mut endpoints =
        vec![&metadata.authorization_endpoint, &metadata.token_endpoint, &metadata.jwks_uri];
    if let Some(endpoint) = &metadata.revocation_endpoint {
        endpoints.push(endpoint);
    }
    for endpoint in endpoints {
        if endpoint.scheme() != "https"
            || endpoint.host_str() != Some("auth.openai.com")
            || endpoint.username() != ""
            || endpoint.password().is_some()
            || endpoint.fragment().is_some()
        {
            return Err("ChatGPT OAuth discovery returned an untrusted endpoint".into());
        }
    }
    Ok(metadata)
}

fn authorization_url(
    endpoint: &Url,
    redirect_uri: &str,
    state: &str,
    nonce: &str,
    challenge: &str,
    host_id: &str,
    previous: Option<&crate::chatgpt_auth::ChatGptPlanProfile>,
) -> Result<(Url, String), String> {
    let client_id = previous.map_or(DYNAMIC_CLIENT_ID, |profile| profile.client_id.as_str());
    let mut url = endpoint.clone();
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", &OAUTH_SCOPES.join(" "))
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", RESOURCE)
            .append_pair("ext_agent_host_id", host_id)
            .append_pair("agent_name_hint", "Picogent");
        if let Some(profile) = previous {
            if let Some(id_token) = profile.id_token.as_deref() {
                query.append_pair("id_token_hint", id_token);
            }
            if let Some(email) = profile.email.as_deref() {
                query.append_pair("login_hint", email);
            }
        }
    }
    Ok((url, client_id.to_owned()))
}

async fn receive_callback(listener: TcpListener) -> Result<Callback, String> {
    let (stream, peer) =
        listener.accept().await.map_err(|_| "cannot accept ChatGPT OAuth callback".to_string())?;
    if !peer.ip().is_loopback() {
        return Err("ChatGPT OAuth callback came from a non-loopback address".into());
    }
    read_callback(stream).await
}

async fn read_callback(mut stream: TcpStream) -> Result<Callback, String> {
    let mut request = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    loop {
        let count = tokio::time::timeout(Duration::from_secs(15), stream.read(&mut chunk))
            .await
            .map_err(|_| "ChatGPT OAuth callback request timed out".to_string())?
            .map_err(|_| "cannot read ChatGPT OAuth callback".to_string())?;
        if count == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..count]);
        if request.len() > CALLBACK_MAX_BYTES {
            return Err("ChatGPT OAuth callback request was too large".into());
        }
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let parsed = parse_callback_request(&request);
    let (status, body) = if parsed.is_ok() {
        ("200 OK", "Sign-in response received. You may return to Picogent.\n")
    } else {
        ("400 Bad Request", "Invalid OAuth callback. Return to Picogent.\n")
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    parsed
}

fn parse_callback_request(request: &[u8]) -> Result<Callback, String> {
    let text = std::str::from_utf8(request)
        .map_err(|_| "ChatGPT OAuth callback request was invalid".to_string())?;
    if text.len() > CALLBACK_MAX_BYTES {
        return Err("ChatGPT OAuth callback request was too large".into());
    }
    let first_line = text
        .split_once("\r\n")
        .map(|(line, _)| line)
        .ok_or_else(|| "ChatGPT OAuth callback request was invalid".to_string())?;
    let mut parts = first_line.split_ascii_whitespace();
    let method = parts.next();
    let target = parts.next();
    if method != Some("GET")
        || !target.is_some_and(|target| {
            target == CALLBACK_PATH || target.starts_with(&format!("{CALLBACK_PATH}?"))
        })
    {
        return Err("ChatGPT OAuth callback path was invalid".into());
    }
    let target = target.unwrap();
    let query = target.split_once('?').map(|(_, query)| query).unwrap_or_default();
    let mut code = None;
    let mut state = None;
    let mut client_id = None;
    let mut scope = None;
    let mut error = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let slot = match key.as_ref() {
            "code" => &mut code,
            "state" => &mut state,
            "client_id" => &mut client_id,
            "scope" => &mut scope,
            "error" => &mut error,
            _ => continue,
        };
        if slot.replace(value.into_owned()).is_some() {
            return Err("ChatGPT OAuth callback contains duplicate parameters".into());
        }
    }
    Ok(Callback { code, state, client_id, scope, error })
}

fn safe_oauth_error(error: &str) -> String {
    error
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '_')
        .take(80)
        .collect()
}

struct VerifiedIdentity {
    subject: String,
    email: Option<String>,
}

async fn validate_id_token(
    http: &reqwest::Client,
    metadata: &ProviderMetadata,
    compact: &str,
    client_id: &str,
    nonce: Option<&str>,
) -> Result<VerifiedIdentity, String> {
    let header =
        decode_header(compact).map_err(|_| "ChatGPT identity token is invalid".to_string())?;
    if header.alg != Algorithm::RS256 {
        return Err("ChatGPT identity token uses an unsupported signing algorithm".into());
    }
    let response = http
        .get(metadata.jwks_uri.clone())
        .send()
        .await
        .map_err(|_| "cannot retrieve ChatGPT identity signing keys".to_string())?;
    if !response.status().is_success() {
        return Err(format!("ChatGPT identity keys returned HTTP {}", response.status()));
    }
    let jwks: JwkSet = response
        .json()
        .await
        .map_err(|_| "ChatGPT identity signing keys are invalid".to_string())?;
    let kid = header.kid.ok_or("ChatGPT identity token did not identify a signing key")?;
    let jwk = jwks.find(&kid).ok_or("ChatGPT identity signing key was not found")?;
    let key = DecodingKey::from_jwk(jwk)
        .map_err(|_| "cannot initialize ChatGPT identity signing key".to_string())?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[ISSUER]);
    validation.validate_aud = false;
    validation.leeway = 30;
    let data = decode::<serde_json::Value>(compact, &key, &validation)
        .map_err(|_| "ChatGPT identity token signature or claims did not validate".to_string())?;
    let claims = data.claims;
    let issued_at = claims.get("iat").and_then(serde_json::Value::as_u64);
    if claims.get("iss").and_then(serde_json::Value::as_str) != Some(ISSUER)
        || !audience_is_valid(&claims, client_id)
        || issued_at
            .is_none_or(|issued_at| issued_at > now_unix().unwrap_or_default().saturating_add(60))
        || nonce.is_some_and(|nonce| {
            claims.get("nonce").and_then(serde_json::Value::as_str) != Some(nonce)
        })
    {
        return Err("ChatGPT identity token issuer, audience, or nonce did not match".into());
    }
    let subject = claims
        .get("sub")
        .and_then(serde_json::Value::as_str)
        .filter(|subject| !subject.is_empty())
        .ok_or("ChatGPT identity token did not contain a subject")?
        .to_owned();
    let email = if claims.get("email_verified").and_then(serde_json::Value::as_bool) == Some(true) {
        claims.get("email").and_then(serde_json::Value::as_str).map(str::to_owned)
    } else {
        None
    };
    Ok(VerifiedIdentity { subject, email })
}

/// Loads the saved profile and refreshes its access token before expiry.
/// Refresh is serialized across workspace runtimes to protect rotating tokens.
pub async fn load_usable_profile(
    config_dir: &Path,
    backend: crate::credential_store::Backend,
) -> Result<crate::chatgpt_auth::ChatGptPlanProfile, String> {
    let lock = PROFILE_REFRESH_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    let _file_lock = acquire_profile_lock(config_dir)?;
    let mut profile = crate::chatgpt_auth::load(config_dir, backend)?
        .ok_or_else(|| "ChatGPT Plan account is not connected".to_string())?;
    if !profile.can_use_chatgpt_plan() {
        return Err("ChatGPT Plan use was not granted during sign-in".into());
    }
    let now = now_unix()?;
    if profile.expires_at_unix > now.saturating_add(60) {
        return Ok(profile);
    }
    let refresh_token =
        profile.refresh_token.as_deref().filter(|token| !token.is_empty()).ok_or_else(|| {
            "ChatGPT access token expired and no refresh token is available; sign in again"
                .to_string()
        })?;
    let http = reqwest::Client::builder()
        .user_agent(format!("picogent/{}", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("cannot initialize OAuth HTTP client: {error}"))?;
    let metadata = discover(&http).await?;
    let response = http
        .post(metadata.token_endpoint.clone())
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", profile.client_id.as_str()),
            ("resource", RESOURCE),
        ])
        .send()
        .await
        .map_err(|_| "ChatGPT token refresh failed".to_string())?;
    if !response.status().is_success() {
        return Err(format!("ChatGPT token refresh returned HTTP {}", response.status()));
    }
    let tokens: TokenResponse =
        response.json().await.map_err(|_| "ChatGPT refresh response was invalid".to_string())?;
    if tokens.access_token.is_empty() || !tokens.token_type.eq_ignore_ascii_case("bearer") {
        return Err("ChatGPT refresh response did not contain a bearer access token".into());
    }
    if tokens.expires_in == 0 || tokens.expires_in > 31_536_000 {
        return Err("ChatGPT refresh response has an invalid expiration".into());
    }
    if let Some(id_token) = tokens.id_token.as_deref() {
        let identity =
            validate_id_token(&http, &metadata, id_token, &profile.client_id, None).await?;
        if identity.subject != profile.subject {
            return Err("ChatGPT refresh response belongs to a different account".into());
        }
        if identity.email.is_some() {
            profile.email = identity.email;
        }
        profile.id_token = Some(id_token.to_owned());
    }
    let now = now_unix()?;
    profile.expires_at_unix = now
        .checked_add(tokens.expires_in)
        .ok_or_else(|| "ChatGPT token expiration overflowed".to_string())?;
    profile.saved_at_unix = now;
    profile.access_token = tokens.access_token;
    if let Some(refresh_token) = tokens.refresh_token {
        profile.refresh_token = Some(refresh_token);
    }
    if let Some(scopes) = tokens.scope {
        profile.scopes = scopes.split_ascii_whitespace().map(str::to_owned).collect();
    }
    let plan_use_retained = profile.can_use_chatgpt_plan();
    crate::chatgpt_auth::save(config_dir, backend, &profile)?;
    if !plan_use_retained {
        return Err("ChatGPT token refresh no longer includes direct plan use".into());
    }
    Ok(profile)
}

/// Lists account-specific model slugs using a refreshed user-local token.
pub async fn list_models(
    config_dir: &Path,
    backend: crate::credential_store::Backend,
) -> Result<Vec<ChatGptModel>, String> {
    let profile = load_usable_profile(config_dir, backend).await?;
    if !profile.can_use_chatgpt_plan() {
        return Err("ChatGPT Plan model listing requires direct-use authorization".into());
    }
    let http = reqwest::Client::builder()
        .user_agent(format!("picogent/{}", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("cannot initialize model-list HTTP client: {error}"))?;
    let response = http
        .get(format!("{RESOURCE}/models"))
        .bearer_auth(profile.access_token)
        .send()
        .await
        .map_err(|error| format!("ChatGPT model listing failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("ChatGPT model listing returned HTTP {status}"));
    }
    let body = response
        .json::<serde_json::Value>()
        .await
        .map_err(|error| format!("ChatGPT model listing returned an invalid response: {error}"))?;
    parse_models_response(body)
}

fn parse_models_response(body: serde_json::Value) -> Result<Vec<ChatGptModel>, String> {
    let models = body
        .get("models")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "ChatGPT returned an unexpected model catalog".to_owned())?;
    let mut listed = Vec::new();
    for model in models {
        if model.get("visibility").and_then(serde_json::Value::as_str) != Some("list") {
            continue;
        }
        let slug = model.get("slug").and_then(serde_json::Value::as_str).filter(|slug| {
            !slug.trim().is_empty() && slug.len() <= 200 && !slug.chars().any(char::is_control)
        });
        let name = model.get("display_name").and_then(serde_json::Value::as_str).filter(|name| {
            !name.trim().is_empty() && name.len() <= 200 && !name.chars().any(char::is_control)
        });
        let (Some(slug), Some(name)) = (slug, name) else {
            return Err("ChatGPT returned an incomplete model listing".into());
        };
        listed.push(ChatGptModel { slug: slug.to_owned(), name: name.to_owned() });
    }
    Ok(listed)
}

/// Removes the local profile while fencing refresh attempts in this process
/// and other Picogent processes running as the same OS user.
pub async fn disconnect(
    config_dir: &Path,
    backend: crate::credential_store::Backend,
) -> Result<DisconnectStatus, String> {
    let lock = PROFILE_REFRESH_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    let _file_lock = acquire_profile_lock(config_dir)?;
    let profile = crate::chatgpt_auth::load(config_dir, backend)?;
    let Some(profile) = profile else {
        return Ok(DisconnectStatus::NotConnected);
    };
    let remote_revocation_confirmed = if let Some(refresh_token) =
        profile.refresh_token.as_deref().filter(|token| !token.is_empty())
    {
        revoke_refresh_token(&profile, refresh_token).await
    } else {
        false
    };
    crate::chatgpt_auth::delete(config_dir, backend)?;
    Ok(if remote_revocation_confirmed {
        DisconnectStatus::RemoteRevocationConfirmed
    } else {
        DisconnectStatus::RemoteRevocationUnconfirmed
    })
}

async fn revoke_refresh_token(
    profile: &crate::chatgpt_auth::ChatGptPlanProfile,
    refresh_token: &str,
) -> bool {
    let Ok(http) = reqwest::Client::builder()
        .user_agent(format!("picogent/{}", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return false;
    };
    let Ok(metadata) = discover(&http).await else {
        return false;
    };
    let Some(endpoint) = metadata.revocation_endpoint else {
        return false;
    };
    for attempt in 0..3 {
        let result = http
            .post(endpoint.clone())
            .form(&[
                ("token", refresh_token),
                ("token_type_hint", "refresh_token"),
                ("client_id", profile.client_id.as_str()),
            ])
            .send()
            .await;
        match result {
            Ok(response) if response.status().is_success() => return true,
            Ok(response) if !response.status().is_server_error() => return false,
            _ if attempt < 2 => {
                tokio::time::sleep(Duration::from_millis(250 * (1 << attempt))).await;
            }
            _ => return false,
        }
    }
    false
}

fn acquire_profile_lock(config_dir: &Path) -> Result<File, String> {
    fs::create_dir_all(config_dir)
        .map_err(|error| format!("cannot create user config directory: {error}"))?;
    let path = config_dir.join(PROFILE_LOCK_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err("ChatGPT profile lock must be a regular file".into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect ChatGPT profile lock: {error}")),
        _ => {}
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file =
        options.open(path).map_err(|error| format!("cannot open ChatGPT profile lock: {error}"))?;
    fs2::FileExt::lock_exclusive(&file)
        .map_err(|error| format!("cannot acquire ChatGPT profile lock: {error}"))?;
    Ok(file)
}

fn audience_contains(audience: Option<&serde_json::Value>, client_id: &str) -> bool {
    match audience {
        Some(serde_json::Value::String(value)) => value == client_id,
        Some(serde_json::Value::Array(values)) => {
            values.iter().any(|value| value.as_str() == Some(client_id))
        }
        _ => false,
    }
}

fn audience_is_valid(claims: &serde_json::Value, client_id: &str) -> bool {
    let audience = claims.get("aud");
    if !audience_contains(audience, client_id) {
        return false;
    }
    let audience_count = match audience {
        Some(serde_json::Value::Array(values)) => values.len(),
        _ => 1,
    };
    match claims.get("azp").and_then(serde_json::Value::as_str) {
        Some(authorized_party) => authorized_party == client_id,
        None => audience_count <= 1,
    }
}

fn random_urlsafe(length_bytes: usize) -> String {
    let mut bytes = Vec::with_capacity(length_bytes);
    while bytes.len() < length_bytes {
        bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    bytes.truncate(length_bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn now_unix() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| "system clock is earlier than Unix epoch".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_request_uses_pkce_resource_and_host_binding() {
        let endpoint = Url::parse("https://auth.openai.com/authorize").unwrap();
        let (url, client_id) = authorization_url(
            &endpoint,
            "http://127.0.0.1:12345/auth/callback",
            "state-value",
            "nonce-value",
            "challenge-value",
            "urn:uuid:host",
            None,
        )
        .unwrap();
        let query = url.query_pairs().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(client_id, DYNAMIC_CLIENT_ID);
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["resource"], RESOURCE);
        assert_eq!(query["ext_agent_host_id"], "urn:uuid:host");
        assert!(query["scope"].contains("chatgpt.tokens.use.direct"));
    }

    #[test]
    fn returning_authorization_reuses_client_and_hints_the_account() {
        let profile = crate::chatgpt_auth::ChatGptPlanProfile {
            issuer: ISSUER.into(),
            ext_agent_host_id: "urn:uuid:123e4567-e89b-42d3-a456-426614174000".into(),
            client_id: "issued-client".into(),
            subject: "subject".into(),
            email: Some("person@example.test".into()),
            access_token: "access".into(),
            refresh_token: Some("refresh".into()),
            id_token: Some("id-secret-value".into()),
            token_type: "Bearer".into(),
            expires_at_unix: 1_900_000_000,
            saved_at_unix: 1_800_000_000,
            scopes: vec!["openid".into()],
        };
        let endpoint = Url::parse("https://auth.openai.com/authorize").unwrap();
        let (url, client_id) = authorization_url(
            &endpoint,
            "http://127.0.0.1:12345/auth/callback",
            "state",
            "nonce",
            "challenge",
            &profile.ext_agent_host_id,
            Some(&profile),
        )
        .unwrap();
        let query = url.query_pairs().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(client_id, "issued-client");
        assert_eq!(query["client_id"], "issued-client");
        assert_eq!(query["id_token_hint"], "id-secret-value");
        assert_eq!(query["login_hint"], "person@example.test");
    }

    #[test]
    fn callback_parser_rejects_duplicates_and_non_callback_paths() {
        assert!(
            parse_callback_request(
                b"GET /auth/callback?code=a&code=b&state=s HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .unwrap_err()
            .contains("duplicate")
        );
        assert!(
            parse_callback_request(
                b"GET /auth/callback-extra?code=a&state=s HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .is_err()
        );
        assert_eq!(
            parse_callback_request(
                b"GET /auth/callback?code=abc&state=xyz&client_id=issued&scope=openid%20profile HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .unwrap(),
            Callback {
                code: Some("abc".into()),
                state: Some("xyz".into()),
                client_id: Some("issued".into()),
                scope: Some("openid profile".into()),
                error: None,
            }
        );
        let denied = parse_callback_request(
            b"GET /auth/callback?error=access_denied&state=xyz HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .unwrap();
        assert_eq!(denied.error.as_deref(), Some("access_denied"));
        assert_eq!(denied.state.as_deref(), Some("xyz"));
    }

    #[test]
    fn pkce_verifier_and_state_use_independent_high_entropy_values() {
        let state = random_urlsafe(32);
        let nonce = random_urlsafe(32);
        let verifier = random_urlsafe(32);
        assert_eq!(state.len(), 43);
        assert_eq!(nonce.len(), 43);
        assert_eq!(verifier.len(), 43);
        assert_ne!(state, nonce);
        assert_ne!(state, verifier);
    }

    #[test]
    fn audience_accepts_string_or_list_form() {
        assert!(audience_contains(Some(&serde_json::json!("client")), "client"));
        assert!(audience_contains(Some(&serde_json::json!(["other", "client"])), "client"));
        assert!(!audience_contains(Some(&serde_json::json!(["other"])), "client"));
        assert!(audience_is_valid(
            &serde_json::json!({"aud": ["client", "other"], "azp": "client"}),
            "client"
        ));
        assert!(!audience_is_valid(&serde_json::json!({"aud": ["client", "other"]}), "client"));
    }

    #[test]
    fn model_listing_keeps_listed_account_slugs_in_server_order() {
        let models = parse_models_response(serde_json::json!({
            "models": [
                {"slug": "gpt-account-model", "display_name": "Account model", "visibility": "list"},
                {"slug": "gpt-next-model", "display_name": "Next model", "visibility": "list"},
                {"slug": "gpt-unlisted-model", "display_name": "Unlisted", "visibility": "private"},
                {"slug": "gpt-unknown-visibility", "display_name": "Unknown"},
                {"slug": "", "display_name": "Invalid", "visibility": "private"}
            ]
        }))
        .unwrap();
        assert_eq!(
            models,
            [
                ChatGptModel { slug: "gpt-account-model".into(), name: "Account model".into() },
                ChatGptModel { slug: "gpt-next-model".into(), name: "Next model".into() }
            ]
        );
    }

    #[test]
    fn model_listing_rejects_incomplete_listed_entries_and_wrong_response_shape() {
        assert!(parse_models_response(serde_json::json!({"data": []})).is_err());
        assert!(
            parse_models_response(serde_json::json!({
                "models": [{"slug": "gpt-model", "visibility": "list"}]
            }))
            .unwrap_err()
            .contains("incomplete")
        );
    }
}
