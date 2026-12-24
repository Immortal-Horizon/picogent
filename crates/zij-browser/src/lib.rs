//! Bounded request and response contracts for Zij Agent's one-shot browser.
//!
//! The Servo adapter routes every HTTP resource through a [`ResourceBroker`]
//! and intercepts it before Servo's built-in network path can run. The selected
//! broker may be the daemon-fenced broker or a direct broker constrained to the
//! browser's selected network scope.

use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

#[cfg(feature = "servo-engine")]
mod servo_engine;

#[cfg(feature = "servo-engine")]
pub use servo_engine::{DirectResourceBroker, ProxyResourceBroker, retrieve_with_servo};

pub const MAX_URL_BYTES: usize = 8 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_PAGE_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_RESOURCE_COUNT: u16 = 256;
pub const MAX_REDIRECTS: u8 = 12;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_TIMEOUT: Duration = Duration::from_secs(120);

/// Network boundary requested for one browser retrieval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkScope {
    /// Use the daemon's execution-fenced destination broker.
    #[default]
    BrokeredDestinations,
    /// Connect directly to globally routable destinations only.
    DirectPublic,
    /// Connect directly to loopback, private, and link-local destinations only.
    PrivateOnly,
    /// Connect directly to any destination available to the sandbox.
    Unrestricted,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserRequest {
    pub url: String,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_page_text_limit")]
    pub max_text_bytes: usize,
}

impl BrowserRequest {
    pub fn validate(&self) -> Result<Url, String> {
        let url = parse_http_url(&self.url)?;
        if self.timeout_ms == 0 || self.timeout_ms > MAX_TIMEOUT.as_millis() as u64 {
            return Err(format!("timeout_ms must be between 1 and {}", MAX_TIMEOUT.as_millis()));
        }
        if self.max_text_bytes == 0 || self.max_text_bytes > MAX_PAGE_TEXT_BYTES {
            return Err(format!("max_text_bytes must be between 1 and {MAX_PAGE_TEXT_BYTES}"));
        }
        validate_method(&self.method)?;
        if self.body.as_ref().is_some_and(|body| body.len() > MAX_REQUEST_BODY_BYTES) {
            return Err(format!("request body exceeds {MAX_REQUEST_BODY_BYTES} bytes"));
        }
        Ok(url)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceRequest {
    pub url: String,
    pub method: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: Vec<u8>,
    pub redirect_index: u8,
}

impl ResourceRequest {
    /// Validate before broker admission. Servo and raw requests share these
    /// transport bounds; the Servo adapter separately limits browser-generated
    /// requests to GET/HEAD because its embedder API does not expose bodies.
    pub fn validate(&self) -> Result<Url, String> {
        let url = parse_http_url(&self.url)?;
        validate_method(&self.method)?;
        if self.body.len() > MAX_REQUEST_BODY_BYTES {
            return Err(format!("browser request body exceeds {MAX_REQUEST_BODY_BYTES} bytes"));
        }
        if self.redirect_index > MAX_REDIRECTS {
            return Err(format!("browser exceeded the redirect limit of {MAX_REDIRECTS}"));
        }
        if self.headers.len() > 64 {
            return Err("browser resource contains too many request headers".into());
        }
        for (name, value) in &self.headers {
            if name.is_empty()
                || name.len() > 256
                || value.len() > 16 * 1024
                || name.bytes().any(|byte| !is_header_name_byte(byte))
                || value.bytes().any(|byte| byte == b'\r' || byte == b'\n' || byte == 0)
            {
                return Err("browser resource contains an invalid request header".into());
            }
        }
        Ok(url)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl ResourceResponse {
    pub fn validate(&self, method: &str) -> Result<(), String> {
        if !(100..=599).contains(&self.status) {
            return Err("broker returned an invalid HTTP status".into());
        }
        validate_method(method)?;
        if method == "HEAD" && !self.body.is_empty() {
            return Err("broker returned a body for a HEAD request".into());
        }
        if self.body.len() > MAX_RESPONSE_BYTES {
            return Err(format!("broker response exceeds {MAX_RESPONSE_BYTES} bytes"));
        }
        if self.headers.len() > 128 {
            return Err("broker response contains too many headers".into());
        }
        for (name, value) in &self.headers {
            if name.is_empty()
                || name.len() > 256
                || value.len() > 16 * 1024
                || name.bytes().any(|byte| !is_header_name_byte(byte))
                || value.bytes().any(|byte| byte == b'\r' || byte == b'\n' || byte == 0)
            {
                return Err("broker response contains an invalid HTTP header".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PageSnapshot {
    pub requested_url: String,
    pub final_url: String,
    pub status: u16,
    pub title: String,
    pub text: String,
    pub resource_count: u16,
}

impl PageSnapshot {
    pub fn validate(&self, request: &BrowserRequest) -> Result<(), String> {
        parse_http_url(&self.requested_url)?;
        parse_http_url(&self.final_url)?;
        if self.requested_url != request.url {
            return Err("browser snapshot does not match the submitted URL".into());
        }
        if !(100..=599).contains(&self.status) {
            return Err("browser snapshot has an invalid HTTP status".into());
        }
        if self.title.len() > 16 * 1024 {
            return Err("browser page title exceeds 16384 bytes".into());
        }
        if self.text.len() > request.max_text_bytes {
            return Err("browser page text exceeds the requested output limit".into());
        }
        if self.resource_count > MAX_RESOURCE_COUNT {
            return Err("browser page exceeded the resource count limit".into());
        }
        Ok(())
    }
}

/// Synchronous because Servo's resource interception callback is synchronous.
/// Implementations connect to the daemon's execution-fenced broker; they do
/// not resolve hosts or create sockets themselves.
pub trait ResourceBroker {
    fn fetch(&mut self, request: ResourceRequest) -> Result<ResourceResponse, String>;
}

/// Send one raw request without starting Servo. Use this for caller-selected
/// methods and bodies; the selected broker remains responsible for egress.
pub fn request_raw<B: ResourceBroker>(
    request: ResourceRequest,
    broker: &mut B,
) -> Result<ResourceResponse, String> {
    request.validate()?;
    let method = request.method.clone();
    let response = broker.fetch(request)?;
    response.validate(&method)?;
    Ok(response)
}

fn validate_method(method: &str) -> Result<(), String> {
    if method.is_empty() || method.len() > 32 || !method.bytes().all(is_header_name_byte) {
        return Err("HTTP method must be a valid token between 1 and 32 bytes".into());
    }
    Ok(())
}

fn parse_http_url(raw: &str) -> Result<Url, String> {
    if raw.is_empty() || raw.len() > MAX_URL_BYTES || raw.chars().any(char::is_control) {
        return Err(format!(
            "URL must be between 1 and {MAX_URL_BYTES} bytes without control characters"
        ));
    }
    let url = Url::parse(raw).map_err(|_| "browser URL is invalid".to_owned())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("browser supports only http and https URLs".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("browser URL must not contain embedded credentials".into());
    }
    if url.host().is_none() {
        return Err("browser URL must name a host".into());
    }
    Ok(url)
}

fn is_header_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT.as_millis() as u64
}

fn default_method() -> String {
    "GET".into()
}

fn default_page_text_limit() -> usize {
    MAX_PAGE_TEXT_BYTES
}

#[cfg(test)]
mod tests {
    use super::{
        BrowserRequest, MAX_PAGE_TEXT_BYTES, PageSnapshot, ResourceBroker, ResourceRequest,
        ResourceResponse, request_raw,
    };

    fn request(url: &str) -> BrowserRequest {
        BrowserRequest {
            url: url.into(),
            method: "GET".into(),
            body: None,
            timeout_ms: 30_000,
            max_text_bytes: 4096,
        }
    }

    #[test]
    fn navigation_accepts_only_http_s_and_bounded_limits() {
        assert_eq!(
            request("https://example.org/docs").validate().unwrap().host_str(),
            Some("example.org")
        );
        assert!(request("file:///etc/passwd").validate().is_err());
        assert!(request("http://user:secret@example.org/").validate().is_err());
        assert!(request("https://example.org/").validate().is_ok());
        let mut too_long = request("https://example.org/");
        too_long.timeout_ms = 120_001;
        assert!(too_long.validate().is_err());
        let mut too_much_text = request("https://example.org/");
        too_much_text.max_text_bytes = MAX_PAGE_TEXT_BYTES + 1;
        assert!(too_much_text.validate().is_err());
    }

    #[test]
    fn resources_allow_arbitrary_methods_with_bounded_bodies() {
        let get = ResourceRequest {
            url: "https://example.org/a".into(),
            method: "GET".into(),
            headers: Vec::new(),
            body: Vec::new(),
            redirect_index: 0,
        };
        assert!(get.validate().is_ok());
        let mut post = get.clone();
        post.method = "POST".into();
        assert!(post.validate().is_ok());
        post.body = vec![0; super::MAX_REQUEST_BODY_BYTES + 1];
        assert!(post.validate().is_err());
        let mut file = get;
        file.url = "file:///etc/passwd".into();
        assert!(file.validate().is_err());
    }

    #[test]
    fn public_request_accepts_arbitrary_methods_and_bounded_bodies() {
        for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
            let input = format!(r#"{{"url":"https://example.org/","method":"{method}"}}"#);
            assert!(serde_json::from_str::<BrowserRequest>(&input).is_ok());
        }

        let mut request = request("https://example.org/");
        request.method = "bad method".into();
        assert!(request.validate().is_err());
        request.method = "POST".into();
        request.body = Some("x".repeat(super::MAX_REQUEST_BODY_BYTES + 1));
        assert!(request.validate().is_err());
    }

    #[test]
    fn broker_response_and_snapshot_are_bounded() {
        let head = ResourceResponse { status: 200, headers: Vec::new(), body: Vec::new() };
        assert!(head.validate("HEAD").is_ok());
        assert!(ResourceResponse { body: vec![1], ..head }.validate("HEAD").is_err());

        let request = request("https://example.org/");
        let snapshot = PageSnapshot {
            requested_url: request.url.clone(),
            final_url: request.url.clone(),
            status: 200,
            title: "Example".into(),
            text: "bounded content".into(),
            resource_count: 2,
        };
        assert!(snapshot.validate(&request).is_ok());
        assert!(PageSnapshot { text: "x".repeat(4097), ..snapshot }.validate(&request).is_err());
    }

    #[test]
    fn raw_request_preserves_method_and_body_for_the_broker() {
        #[derive(Default)]
        struct RecordingBroker(Option<ResourceRequest>);

        impl ResourceBroker for RecordingBroker {
            fn fetch(&mut self, request: ResourceRequest) -> Result<ResourceResponse, String> {
                self.0 = Some(request);
                Ok(ResourceResponse { status: 204, headers: Vec::new(), body: Vec::new() })
            }
        }

        let mut broker = RecordingBroker::default();
        let response = request_raw(
            ResourceRequest {
                url: "https://example.org/submit".into(),
                method: "PATCH".into(),
                headers: vec![("content-type".into(), "application/json".into())],
                body: br#"{"ok":true}"#.to_vec(),
                redirect_index: 0,
            },
            &mut broker,
        )
        .expect("raw request");
        assert_eq!(response.status, 204);
        let request = broker.0.expect("broker received request");
        assert_eq!(request.method, "PATCH");
        assert_eq!(request.body, br#"{"ok":true}"#);
    }
}
