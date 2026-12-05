//! Wire contract for the per-user credential helper.
//!
//! The system daemon cannot access a connected user's OS keyring. A helper
//! running in that user's login session registers over authenticated daemon
//! IPC and handles these bounded commands while the keyring is available.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const BROKER_PROTOCOL_VERSION: u16 = 1;
pub const MAX_BROKER_SECRET_BYTES: usize = 64 * 1024;

/// First frame sent by the user-session helper when it registers with a
/// system daemon. The daemon binds the connection to the UID from socket peer
/// credentials; this structure deliberately contains no identity fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerHandshake {
    pub protocol: u16,
}

/// A daemon-to-helper credential operation. Paths and provider identifiers
/// travel only over the authenticated local socket; keyring account names
/// remain digest-based in the helper.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerRequest {
    pub id: u64,
    pub operation: BrokerOperation,
    pub provider: String,
    pub scope: PathBuf,
    pub field: BrokerField,
    #[serde(default)]
    pub secret: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrokerOperation {
    Probe,
    Get,
    Set,
    Delete,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind", content = "name")]
pub enum BrokerField {
    ApiKey,
    Header(String),
}

/// Result frame returned by the helper. Secret values are transient payloads;
/// callers must not serialize this frame into task history, events, or logs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerResponse {
    pub id: u64,
    pub result: Result<Option<String>, String>,
}

impl BrokerRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.id == 0 {
            return Err("credential broker request ID must be nonzero".into());
        }
        if self.provider.is_empty() || self.provider.len() > 256 {
            return Err("credential broker provider ID is empty or too long".into());
        }
        if self.scope.as_os_str().is_empty() || self.scope.as_os_str().len() > 4096 {
            return Err("credential broker scope is empty or too long".into());
        }
        if let BrokerField::Header(name) = &self.field {
            crate::config_model::validate_provider_secret_header(name)?;
        }
        match (self.operation, self.secret.as_ref()) {
            (BrokerOperation::Set, Some(secret)) if secret.len() <= MAX_BROKER_SECRET_BYTES => {}
            (BrokerOperation::Set, Some(_)) => {
                return Err("credential broker secret exceeds its size limit".into());
            }
            (BrokerOperation::Set, None) => {
                return Err("credential broker set requires a secret".into());
            }
            (_, Some(_)) => {
                return Err("credential broker secret is valid only for set".into());
            }
            _ => {}
        }
        Ok(())
    }
}

impl BrokerResponse {
    pub fn validate(&self) -> Result<(), String> {
        if let Ok(Some(secret)) = &self.result
            && secret.len() > MAX_BROKER_SECRET_BYTES
        {
            return Err("credential broker response exceeds its size limit".into());
        }
        if let Err(error) = &self.result
            && error.len() > 4096
        {
            return Err("credential broker error exceeds its size limit".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(operation: BrokerOperation, secret: Option<String>) -> BrokerRequest {
        BrokerRequest {
            id: 1,
            operation,
            provider: "provider-a".into(),
            scope: PathBuf::from("/workspace/config.json"),
            field: BrokerField::Header("X-Api-Key".into()),
            secret,
        }
    }

    #[test]
    fn handshake_does_not_accept_identity_claims() {
        let error = serde_json::from_str::<BrokerHandshake>(
            r#"{"protocol":1,"uid":1000,"home":"/home/user"}"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn broker_request_validation_is_operation_specific() {
        assert!(request(BrokerOperation::Get, None).validate().is_ok());
        assert!(request(BrokerOperation::Set, Some("value".into())).validate().is_ok());
        assert!(request(BrokerOperation::Set, None).validate().is_err());
        assert!(request(BrokerOperation::Get, Some("value".into())).validate().is_err());
    }

    #[test]
    fn broker_request_rejects_invalid_headers_and_oversized_secrets() {
        let mut invalid_header = request(BrokerOperation::Get, None);
        invalid_header.field = BrokerField::Header("Bad Header".into());
        assert!(invalid_header.validate().is_err());

        let oversized =
            request(BrokerOperation::Set, Some("x".repeat(MAX_BROKER_SECRET_BYTES + 1)));
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn broker_response_bounds_secret_and_error_payloads() {
        let oversized_secret =
            BrokerResponse { id: 1, result: Ok(Some("x".repeat(MAX_BROKER_SECRET_BYTES + 1))) };
        assert!(oversized_secret.validate().is_err());

        let oversized_error = BrokerResponse { id: 1, result: Err("x".repeat(4097)) };
        assert!(oversized_error.validate().is_err());
    }
}
