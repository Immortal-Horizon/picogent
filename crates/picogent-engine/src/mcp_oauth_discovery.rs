//! Validation and endpoint construction for remote MCP OAuth discovery.

use serde::Deserialize;
use url::Url;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProtectedResourceMetadata {
    pub resource: String,
    #[serde(default)]
    pub authorization_servers: Vec<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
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
pub fn authorization_server_metadata_urls(issuer: &str) -> Result<[Url; 2], String> {
    let issuer_url =
        Url::parse(issuer).map_err(|_| "authorization-server issuer is invalid".to_string())?;
    validate_https_url(issuer, "authorization server issuer")?;
    let path = issuer_url.path().trim_matches('/');
    let rfc8414_path = if path.is_empty() {
        "/.well-known/oauth-authorization-server".to_owned()
    } else {
        format!("/.well-known/oauth-authorization-server/{path}")
    };
    let mut rfc8414 = issuer_url.clone();
    rfc8414.set_path(&rfc8414_path);
    rfc8414.set_query(None);
    rfc8414.set_fragment(None);

    let oidc_path = if path.is_empty() {
        "/.well-known/openid-configuration".to_owned()
    } else {
        format!("/{path}/.well-known/openid-configuration")
    };
    let mut oidc = issuer_url;
    oidc.set_path(&oidc_path);
    oidc.set_query(None);
    oidc.set_fragment(None);
    Ok([rfc8414, oidc])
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
            urls.map(|url| url.to_string()),
            [
                "https://auth.example.test/.well-known/oauth-authorization-server/tenant",
                "https://auth.example.test/tenant/.well-known/openid-configuration",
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
}
