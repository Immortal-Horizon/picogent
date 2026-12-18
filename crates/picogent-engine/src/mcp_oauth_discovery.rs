//! Validation and endpoint construction for remote MCP OAuth discovery.

use futures_util::StreamExt;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::HashSet;
use std::time::Duration;
use url::Url;

const MAX_DISCOVERY_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_DISCOVERY_REDIRECTS: usize = 5;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ProtectedResourceMetadata {
    pub resource: String,
    #[serde(default)]
    pub authorization_servers: Vec<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct AuthorizationServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub client_id_metadata_document_supported: bool,
    #[serde(default)]
    pub code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    pub authorization_response_iss_parameter_supported: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientRegistration {
    ClientIdMetadataDocument,
    DynamicClientRegistration,
}

/// Tracks origins approved by the user during one interactive OAuth connect.
/// A different scheme or port is a different origin and needs its own approval.
#[derive(Clone, Debug, Default)]
pub struct HostApprovals {
    approved_origins: HashSet<String>,
}

impl HostApprovals {
    /// Asks for approval the first time an OAuth request targets an origin.
    ///
    /// The callback receives a credential-free origin such as
    /// `https://auth.example.test:8443`, suitable for display in a prompt.
    /// Redirect handling must call this again for every redirect target.
    pub fn confirm_url(
        &mut self,
        url: &Url,
        mut confirm: impl FnMut(&str) -> Result<bool, String>,
    ) -> Result<(), String> {
        let origin = origin_for_confirmation(url)?;
        if self.approved_origins.contains(&origin) {
            return Ok(());
        }
        if !confirm(&origin)? {
            return Err(format!("OAuth connection declined host {origin}"));
        }
        self.approved_origins.insert(origin);
        Ok(())
    }

    #[must_use]
    pub fn approved_origins(&self) -> Vec<&str> {
        let mut origins = self.approved_origins.iter().map(String::as_str).collect::<Vec<_>>();
        origins.sort_unstable();
        origins
    }
}

/// Returns the origin shown to the user before an OAuth network request.
pub fn origin_for_confirmation(url: &Url) -> Result<String, String> {
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("OAuth endpoint must be an HTTP(S) URL without user info".into());
    }
    Ok(url.origin().ascii_serialization())
}

/// Fetches a JSON discovery document after approving every request origin.
/// Redirects are followed manually so a new origin cannot bypass confirmation.
pub async fn fetch_json<T: DeserializeOwned>(
    start_url: Url,
    approvals: &mut HostApprovals,
    confirm: impl FnMut(&str) -> Result<bool, String>,
) -> Result<T, String> {
    fetch_json_optional(start_url, approvals, confirm)
        .await?
        .ok_or_else(|| "OAuth discovery endpoint returned HTTP 404".into())
}

async fn fetch_json_optional<T: DeserializeOwned>(
    start_url: Url,
    approvals: &mut HostApprovals,
    mut confirm: impl FnMut(&str) -> Result<bool, String>,
) -> Result<Option<T>, String> {
    let client = discovery_http_client()?;
    let mut current = start_url;
    for redirect_count in 0..=MAX_DISCOVERY_REDIRECTS {
        approvals.confirm_url(&current, &mut confirm)?;
        let display_origin = origin_for_confirmation(&current)?;
        let response =
            client.get(current.clone()).send().await.map_err(|_| {
                format!("cannot fetch OAuth discovery document from {display_origin}")
            })?;
        if response.status().is_redirection() {
            if redirect_count == MAX_DISCOVERY_REDIRECTS {
                return Err("OAuth discovery exceeded the redirect limit".into());
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .ok_or_else(|| "OAuth discovery redirect omitted its location".to_string())?
                .to_str()
                .map_err(|_| "OAuth discovery redirect location was invalid".to_string())?;
            let next = current
                .join(location)
                .map_err(|_| "OAuth discovery redirect URL was invalid".to_string())?;
            origin_for_confirmation(&next)?;
            if current.scheme() == "https" && next.scheme() != "https" {
                return Err("OAuth discovery refused an HTTPS-to-HTTP redirect".into());
            }
            current = next;
            continue;
        }
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(format!("OAuth discovery returned HTTP {}", response.status()));
        }
        if let Some(length) = response.content_length()
            && length > MAX_DISCOVERY_RESPONSE_BYTES as u64
        {
            return Err("OAuth discovery response exceeds the 1 MiB limit".into());
        }
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| "cannot read OAuth discovery response".to_string())?;
            if body.len().saturating_add(chunk.len()) > MAX_DISCOVERY_RESPONSE_BYTES {
                return Err("OAuth discovery response exceeds the 1 MiB limit".into());
            }
            body.extend_from_slice(&chunk);
        }
        let value = serde_json::from_slice(&body)
            .map_err(|_| "OAuth discovery document was invalid JSON".to_string())?;
        return Ok(Some(value));
    }
    Err("OAuth discovery exceeded the redirect limit".into())
}

/// Discovers and validates the configured remote MCP resource's OAuth metadata.
/// A 404 advances to the next standardized well-known URL; other failures stop
/// the flow so an approval refusal or server error cannot be hidden.
pub async fn discover_protected_resource(
    resource: &str,
    approvals: &mut HostApprovals,
    mut confirm: impl FnMut(&str) -> Result<bool, String>,
) -> Result<ProtectedResourceMetadata, String> {
    for url in protected_resource_metadata_urls(resource)? {
        if let Some(metadata) =
            fetch_json_optional::<ProtectedResourceMetadata>(url, approvals, &mut confirm).await?
        {
            metadata.validate_for(resource)?;
            return Ok(metadata);
        }
    }
    Err("remote MCP server did not publish OAuth protected-resource metadata".into())
}

/// Discovers and validates an authorization server for a previously validated
/// protected resource. RFC 8414 is tried before the OpenID Connect variants.
pub async fn discover_authorization_server(
    issuer: &str,
    approvals: &mut HostApprovals,
    mut confirm: impl FnMut(&str) -> Result<bool, String>,
) -> Result<AuthorizationServerMetadata, String> {
    for url in authorization_server_metadata_urls(issuer)? {
        if let Some(metadata) =
            fetch_json_optional::<AuthorizationServerMetadata>(url, approvals, &mut confirm).await?
        {
            metadata.validate_for(issuer)?;
            return Ok(metadata);
        }
    }
    Err("authorization server did not publish supported OAuth metadata".into())
}

/// Creates an HTTP client that does not follow redirects behind the approval
/// layer's back and bounds discovery requests with a short timeout.
pub fn discovery_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(format!("picogent/{}", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| "cannot initialize OAuth discovery HTTP client".to_string())
}

impl ProtectedResourceMetadata {
    pub fn validate_for(&self, resource: &str) -> Result<(), String> {
        if self.resource != resource {
            return Err(
                "protected-resource metadata does not identify the configured MCP URL".into()
            );
        }
        if self.authorization_servers.is_empty() || self.authorization_servers.len() > 16 {
            return Err("protected-resource metadata has no valid authorization server list".into());
        }
        for issuer in &self.authorization_servers {
            validate_https_url(issuer, "authorization server issuer")?;
        }
        if self.scopes_supported.len() > 128
            || self.scopes_supported.iter().any(|scope| {
                scope.is_empty() || scope.len() > 256 || scope.chars().any(char::is_control)
            })
        {
            return Err("protected-resource metadata has invalid scopes".into());
        }
        Ok(())
    }
}

impl AuthorizationServerMetadata {
    pub fn validate_for(&self, expected_issuer: &str) -> Result<(), String> {
        if self.issuer != expected_issuer {
            return Err("authorization-server metadata issuer does not match discovery".into());
        }
        validate_https_url(&self.authorization_endpoint, "authorization endpoint")?;
        validate_https_url(&self.token_endpoint, "token endpoint")?;
        if let Some(endpoint) = &self.registration_endpoint {
            validate_https_url(endpoint, "client registration endpoint")?;
        }
        if !self.code_challenge_methods_supported.iter().any(|method| method == "S256") {
            return Err("authorization server does not advertise PKCE S256 support".into());
        }
        Ok(())
    }

    /// Validates the RFC 9207 issuer parameter before an authorization code is
    /// sent to the token endpoint. A present value is always compared exactly;
    /// when the server advertises support, absence is also rejected.
    pub fn validate_response_issuer(&self, response_issuer: Option<&str>) -> Result<(), String> {
        match response_issuer {
            Some(issuer) if issuer == self.issuer => Ok(()),
            Some(_) => Err("OAuth authorization response issuer did not match metadata".into()),
            None if self.authorization_response_iss_parameter_supported => {
                Err("OAuth authorization response omitted its required issuer".into())
            }
            None => Ok(()),
        }
    }

    pub fn select_registration(
        &self,
        client_metadata_url: Option<&str>,
    ) -> Result<ClientRegistration, String> {
        if client_metadata_url.is_some() && self.client_id_metadata_document_supported {
            return Ok(ClientRegistration::ClientIdMetadataDocument);
        }
        if self.registration_endpoint.is_some() {
            return Ok(ClientRegistration::DynamicClientRegistration);
        }
        if client_metadata_url.is_some() {
            Err("authorization server supports neither the configured client metadata document nor dynamic registration".into())
        } else {
            Err("authorization server requires a client metadata URL or dynamic registration"
                .into())
        }
    }
}

/// Produces Protected Resource Metadata URLs in the required path-specific,
/// then origin-wide order.
pub fn protected_resource_metadata_urls(resource: &str) -> Result<Vec<Url>, String> {
    let resource_url =
        Url::parse(resource).map_err(|_| "configured MCP resource URL is invalid".to_string())?;
    if !matches!(resource_url.scheme(), "https" | "http")
        || resource_url.host_str().is_none()
        || !resource_url.username().is_empty()
        || resource_url.password().is_some()
        || resource_url.fragment().is_some()
    {
        return Err("configured MCP resource URL is invalid for OAuth discovery".into());
    }
    let path = resource_url.path().trim_start_matches('/');
    let mut path_specific = resource_url.clone();
    path_specific.set_path(&format!("/.well-known/oauth-protected-resource/{path}"));
    path_specific.set_query(None);
    path_specific.set_fragment(None);
    let mut origin_wide = resource_url;
    origin_wide.set_path("/.well-known/oauth-protected-resource");
    origin_wide.set_query(None);
    origin_wide.set_fragment(None);
    Ok(vec![path_specific, origin_wide])
}

/// Returns the RFC 8414 and OpenID Connect discovery URLs in protocol order.
/// Issuers with a path require both OIDC path-insertion and path-appending
/// forms; issuers without a path only have two distinct discovery URLs.
pub fn authorization_server_metadata_urls(issuer: &str) -> Result<Vec<Url>, String> {
    let issuer_url =
        Url::parse(issuer).map_err(|_| "authorization-server issuer is invalid".to_string())?;
    validate_https_url(issuer, "authorization server issuer")?;
    let path = issuer_url.path().trim_matches('/').to_owned();
    let rfc8414_path = if path.is_empty() {
        "/.well-known/oauth-authorization-server".to_owned()
    } else {
        format!("/.well-known/oauth-authorization-server/{path}")
    };
    let mut rfc8414 = issuer_url.clone();
    rfc8414.set_path(&rfc8414_path);
    rfc8414.set_query(None);
    rfc8414.set_fragment(None);

    let mut urls = vec![rfc8414];
    let mut oidc_path_insertion = issuer_url.clone();
    let oidc_insertion_path = if path.is_empty() {
        "/.well-known/openid-configuration".to_owned()
    } else {
        // RFC 8414's well-known path insertion form is also used for OIDC
        // compatibility by the MCP authorization discovery requirements.
        format!("/.well-known/openid-configuration/{path}")
    };
    oidc_path_insertion.set_path(&oidc_insertion_path);
    oidc_path_insertion.set_query(None);
    oidc_path_insertion.set_fragment(None);
    urls.push(oidc_path_insertion);
    if !path.is_empty() {
        let mut oidc_path_appending = issuer_url;
        oidc_path_appending.set_path(&format!("/{path}/.well-known/openid-configuration"));
        oidc_path_appending.set_query(None);
        oidc_path_appending.set_fragment(None);
        urls.push(oidc_path_appending);
    }
    Ok(urls)
}

fn validate_https_url(value: &str, name: &str) -> Result<(), String> {
    let url = Url::parse(value).map_err(|_| format!("{name} URL is invalid"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(format!("{name} must be an HTTPS URL without user info or fragment"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_once(listener: TcpListener, response: String) {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 4096];
        let _ = stream.read(&mut request).await.unwrap();
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    async fn serve_resource_metadata_fallback(listener: TcpListener, resource: String) {
        for (status, body) in [
            ("404 Not Found", String::new()),
            (
                "200 OK",
                serde_json::json!({
                    "resource": resource,
                    "authorization_servers": ["https://auth.example.test"],
                    "scopes_supported": ["mcp:tools"],
                    "resource_name": "test server"
                })
                .to_string(),
            ),
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    }

    #[test]
    fn protected_resource_discovery_prefers_path_specific_metadata() {
        let urls =
            protected_resource_metadata_urls("https://mcp.example.test/tenant/tools?x=1").unwrap();
        assert_eq!(
            urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            [
                "https://mcp.example.test/.well-known/oauth-protected-resource/tenant/tools",
                "https://mcp.example.test/.well-known/oauth-protected-resource",
            ]
        );
    }

    #[test]
    fn issuer_discovery_checks_rfc8414_then_oidc_urls() {
        let urls = authorization_server_metadata_urls("https://auth.example.test/tenant").unwrap();
        assert_eq!(
            urls.into_iter().map(|url| url.to_string()).collect::<Vec<_>>(),
            [
                "https://auth.example.test/.well-known/oauth-authorization-server/tenant",
                "https://auth.example.test/.well-known/openid-configuration/tenant",
                "https://auth.example.test/tenant/.well-known/openid-configuration",
            ]
        );
    }

    #[test]
    fn issuer_without_path_has_two_discovery_urls() {
        let urls = authorization_server_metadata_urls("https://auth.example.test").unwrap();
        assert_eq!(
            urls.into_iter().map(|url| url.to_string()).collect::<Vec<_>>(),
            [
                "https://auth.example.test/.well-known/oauth-authorization-server",
                "https://auth.example.test/.well-known/openid-configuration",
            ]
        );
    }

    #[test]
    fn metadata_requires_exact_resource_issuer_and_pkce_s256() {
        let resource = ProtectedResourceMetadata {
            resource: "https://mcp.example.test/mcp".into(),
            authorization_servers: vec!["https://auth.example.test".into()],
            scopes_supported: vec!["mcp:tools".into()],
        };
        resource.validate_for("https://mcp.example.test/mcp").unwrap();
        assert!(resource.validate_for("https://mcp.example.test/other").is_err());

        let server = AuthorizationServerMetadata {
            issuer: "https://auth.example.test".into(),
            authorization_endpoint: "https://auth.example.test/authorize".into(),
            token_endpoint: "https://auth.example.test/token".into(),
            registration_endpoint: Some("https://auth.example.test/register".into()),
            client_id_metadata_document_supported: true,
            code_challenge_methods_supported: vec!["S256".into()],
            authorization_response_iss_parameter_supported: true,
        };
        server.validate_for("https://auth.example.test").unwrap();
        assert!(server.validate_for("https://other.example.test").is_err());
        let mut no_pkce = server.clone();
        no_pkce.code_challenge_methods_supported.clear();
        assert!(no_pkce.validate_for("https://auth.example.test").is_err());
    }

    #[test]
    fn response_issuer_is_exact_and_required_when_advertised() {
        let mut server = AuthorizationServerMetadata {
            issuer: "https://auth.example.test/tenant".into(),
            authorization_endpoint: "https://auth.example.test/authorize".into(),
            token_endpoint: "https://auth.example.test/token".into(),
            registration_endpoint: None,
            client_id_metadata_document_supported: false,
            code_challenge_methods_supported: vec!["S256".into()],
            authorization_response_iss_parameter_supported: false,
        };
        server.validate_response_issuer(None).unwrap();
        server.validate_response_issuer(Some(&server.issuer)).unwrap();
        assert!(server.validate_response_issuer(Some("https://AUTH.example.test/tenant")).is_err());

        server.authorization_response_iss_parameter_supported = true;
        assert!(server.validate_response_issuer(None).is_err());
        server.validate_response_issuer(Some(&server.issuer)).unwrap();
    }

    #[test]
    fn cimd_is_preferred_when_supported_and_dcr_is_the_fallback() {
        let mut server = AuthorizationServerMetadata {
            issuer: "https://auth.example.test".into(),
            authorization_endpoint: "https://auth.example.test/authorize".into(),
            token_endpoint: "https://auth.example.test/token".into(),
            registration_endpoint: Some("https://auth.example.test/register".into()),
            client_id_metadata_document_supported: true,
            code_challenge_methods_supported: vec!["S256".into()],
            authorization_response_iss_parameter_supported: false,
        };
        assert_eq!(
            server.select_registration(Some("https://client.example.test/metadata")),
            Ok(ClientRegistration::ClientIdMetadataDocument)
        );
        server.client_id_metadata_document_supported = false;
        assert_eq!(
            server.select_registration(Some("https://client.example.test/metadata")),
            Ok(ClientRegistration::DynamicClientRegistration)
        );
        server.registration_endpoint = None;
        assert!(server.select_registration(Some("https://client.example.test/metadata")).is_err());
    }

    #[test]
    fn host_approvals_are_per_origin_and_refusal_does_not_persist() {
        let mut approvals = HostApprovals::default();
        let metadata = Url::parse("https://auth.example.test/metadata").unwrap();
        let token = Url::parse("https://auth.example.test:8443/token").unwrap();
        let redirect = Url::parse("https://other.example.test/callback").unwrap();
        let mut prompts = Vec::new();

        approvals
            .confirm_url(&metadata, |origin| {
                prompts.push(origin.to_owned());
                Ok(true)
            })
            .unwrap();
        approvals.confirm_url(&metadata, |_| panic!("same origin must not prompt twice")).unwrap();
        assert!(
            approvals
                .confirm_url(&token, |origin| {
                    prompts.push(origin.to_owned());
                    Ok(false)
                })
                .is_err()
        );
        assert!(
            approvals
                .confirm_url(&redirect, |origin| {
                    prompts.push(origin.to_owned());
                    Ok(true)
                })
                .is_ok()
        );

        assert_eq!(
            prompts,
            [
                "https://auth.example.test",
                "https://auth.example.test:8443",
                "https://other.example.test",
            ]
        );
        assert_eq!(
            approvals.approved_origins(),
            ["https://auth.example.test", "https://other.example.test"]
        );
    }

    #[test]
    fn host_approval_display_rejects_credentials_and_non_http_schemes() {
        for url in ["https://user:secret@auth.example.test/token", "file:///etc/passwd"] {
            let parsed = Url::parse(url).unwrap();
            assert!(origin_for_confirmation(&parsed).is_err());
        }
    }

    #[tokio::test]
    async fn discovery_fetch_confirms_each_redirect_origin_before_request() {
        let first_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first_addr = first_listener.local_addr().unwrap();
        let second_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second_addr = second_listener.local_addr().unwrap();
        let redirect_response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{second_addr}/metadata\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let redirect = tokio::spawn(serve_once(first_listener, redirect_response));
        let body = r#"{"resource":"x"}"#;
        let metadata = tokio::spawn(serve_once(
            second_listener,
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        ));
        let start = Url::parse(&format!("http://{first_addr}/metadata")).unwrap();
        let mut approvals = HostApprovals::default();
        let mut prompts = Vec::new();
        let result: serde_json::Value = fetch_json(start, &mut approvals, |origin| {
            prompts.push(origin.to_owned());
            Ok(true)
        })
        .await
        .unwrap();
        redirect.await.unwrap();
        metadata.await.unwrap();
        assert_eq!(result["resource"], "x");
        assert_eq!(prompts, [format!("http://{first_addr}"), format!("http://{second_addr}"),]);
    }

    #[tokio::test]
    async fn discovery_fetch_does_not_contact_unapproved_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let start = Url::parse(&format!("http://{addr}/metadata")).unwrap();
        let mut approvals = HostApprovals::default();
        let result: Result<serde_json::Value, _> =
            fetch_json(start, &mut approvals, |_| Ok(false)).await;
        assert!(result.is_err());
        assert!(tokio::time::timeout(Duration::from_millis(20), listener.accept()).await.is_err());
    }

    #[tokio::test]
    async fn protected_resource_discovery_uses_origin_fallback_after_404() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let resource = format!("http://{addr}/mcp");
        let server = tokio::spawn(serve_resource_metadata_fallback(listener, resource.clone()));
        let mut approvals = HostApprovals::default();
        let mut prompts = Vec::new();
        let metadata = discover_protected_resource(&resource, &mut approvals, |origin| {
            prompts.push(origin.to_owned());
            Ok(true)
        })
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(metadata.resource, resource);
        assert_eq!(metadata.authorization_servers, ["https://auth.example.test"]);
        assert_eq!(prompts, [format!("http://{addr}")]);
    }
}
