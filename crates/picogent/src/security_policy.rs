//! Administrator-owned ceilings that constrain user and workspace policy.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EgressCeiling {
    pub host: String,
    pub ports: Vec<u16>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MinimumSandbox {
    #[default]
    None,
    Strong,
}

/// Optional system-wide limits. Missing fields add no ceiling; empty allowlists
/// are explicit and deny all matching capability.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SystemSecurityPolicy {
    pub allowed_tools: Option<Vec<String>>,
    pub egress: Option<HashMap<String, Vec<EgressCeiling>>>,
    pub max_memory_bytes: Option<u64>,
    pub max_process_count: Option<u32>,
    #[serde(default)]
    pub minimum_sandbox: MinimumSandbox,
}

impl SystemSecurityPolicy {
    pub fn from_config(config: &toml::Value) -> Result<Self, String> {
        let Some(value) = config.get("security") else {
            return Ok(Self::default());
        };
        let policy: Self = value
            .clone()
            .try_into()
            .map_err(|error| format!("invalid system security policy: {error}"))?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(tools) = &self.allowed_tools {
            let mut names = std::collections::HashSet::new();
            for name in tools {
                if name.trim().is_empty() || name.chars().any(char::is_control) {
                    return Err("security.allowedTools contains an invalid tool name".into());
                }
                if !names.insert(name) {
                    return Err(format!("security.allowedTools repeats tool `{name}`"));
                }
            }
        }
        if let Some(egress) = &self.egress {
            for (tool, destinations) in egress {
                if tool.trim().is_empty() || tool.chars().any(char::is_control) {
                    return Err("security.egress contains an invalid tool name".into());
                }
                let mut unique = std::collections::HashSet::new();
                for destination in destinations {
                    let host = destination.host.trim();
                    if host.is_empty() || host != destination.host || !valid_host(host) {
                        return Err(format!(
                            "security.egress for `{tool}` contains an invalid host"
                        ));
                    }
                    if destination.ports.is_empty() || destination.ports.contains(&0) {
                        return Err(format!(
                            "security.egress for `{tool}` contains an invalid port list"
                        ));
                    }
                    for port in &destination.ports {
                        let key = (host.to_ascii_lowercase(), *port);
                        if !unique.insert(key) {
                            return Err(format!(
                                "security.egress for `{tool}` repeats a host/port destination"
                            ));
                        }
                    }
                }
            }
        }
        if self.max_memory_bytes.is_some_and(|value| value == 0) {
            return Err("security.maxMemoryBytes must be greater than zero".into());
        }
        if self.max_process_count.is_some_and(|value| value == 0) {
            return Err("security.maxProcessCount must be greater than zero".into());
        }
        Ok(())
    }

    #[must_use]
    pub fn allows_tool(&self, name: &str) -> bool {
        self.allowed_tools.as_ref().is_none_or(|tools| tools.iter().any(|allowed| allowed == name))
    }

    #[must_use]
    pub fn resource_limits(&self, memory_bytes: u64, process_count: u32) -> (u64, u32) {
        (
            self.max_memory_bytes.map_or(memory_bytes, |maximum| memory_bytes.min(maximum)),
            self.max_process_count.map_or(process_count, |maximum| process_count.min(maximum)),
        )
    }

    #[must_use]
    pub fn intersect_egress(
        &self,
        tool: &str,
        requested: &[neurust::tool::NetworkDestination],
    ) -> Vec<neurust::tool::NetworkDestination> {
        let Some(ceiling) = &self.egress else {
            return requested.to_vec();
        };
        let allowed = ceiling.get(tool);
        requested
            .iter()
            .filter(|destination| {
                allowed.is_some_and(|grants| {
                    grants.iter().any(|grant| {
                        grant.host.eq_ignore_ascii_case(&destination.host)
                            && grant.ports.contains(&destination.port)
                    })
                })
            })
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn neurust_ceiling(&self) -> neurust::permission::SystemToolCeiling {
        neurust::permission::SystemToolCeiling {
            allowed_tools: self.allowed_tools.clone(),
            egress: self.egress.as_ref().map(|by_tool| {
                by_tool
                    .iter()
                    .flat_map(|(tool, grants)| {
                        grants.iter().map(|grant| neurust::permission::EgressGrant {
                            tool: tool.clone(),
                            host: grant.host.clone(),
                            ports: grant.ports.clone(),
                        })
                    })
                    .collect()
            }),
            max_memory_bytes: self.max_memory_bytes,
            max_process_count: self.max_process_count,
            require_strong_sandbox: self.minimum_sandbox == MinimumSandbox::Strong,
        }
    }
}

fn valid_host(host: &str) -> bool {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::{MinimumSandbox, SystemSecurityPolicy};
    use neurust::tool::NetworkDestination;

    fn config(source: &str) -> toml::Value {
        toml::from_str(source).expect("valid TOML test document")
    }

    #[test]
    fn missing_fields_do_not_add_ceilings_but_empty_tool_list_denies_all() {
        let open = SystemSecurityPolicy::from_config(&config("")).unwrap();
        assert!(open.allows_tool("shell"));
        assert!(!open.neurust_ceiling().require_strong_sandbox);
        let deny =
            SystemSecurityPolicy::from_config(&config("[security]\nallowedTools = []\n")).unwrap();
        assert!(!deny.allows_tool("shell"));
    }

    #[test]
    fn resource_and_egress_limits_intersect_with_requested_capabilities() {
        let policy = SystemSecurityPolicy::from_config(&config(
            "[security]\nmaxMemoryBytes = 268435456\nmaxProcessCount = 4\nminimumSandbox = 'strong'\n\n[[security.egress.webfetch]]\nhost = 'Docs.Example.com'\nports = [443]\n",
        ))
        .unwrap();
        assert_eq!(policy.minimum_sandbox, MinimumSandbox::Strong);
        assert!(policy.neurust_ceiling().require_strong_sandbox);
        assert_eq!(policy.resource_limits(512 * 1024 * 1024, 8), (268435456, 4));
        assert_eq!(
            policy.intersect_egress(
                "webfetch",
                &[
                    NetworkDestination { host: "docs.example.com".into(), port: 443 },
                    NetworkDestination { host: "other.example.com".into(), port: 443 },
                ]
            ),
            [NetworkDestination { host: "docs.example.com".into(), port: 443 }]
        );
        assert!(
            policy
                .intersect_egress(
                    "shell",
                    &[NetworkDestination { host: "docs.example.com".into(), port: 443 }]
                )
                .is_empty()
        );
    }

    #[test]
    fn malformed_or_duplicate_ceiling_entries_fail_closed() {
        assert!(
            SystemSecurityPolicy::from_config(&config("[security]\nmaxProcessCount = 0\n",))
                .is_err()
        );
        assert!(
            SystemSecurityPolicy::from_config(&config(
                "[security]\nallowedTools = ['read', 'read']\n",
            ))
            .is_err()
        );
        assert!(
            SystemSecurityPolicy::from_config(&config(
                "[[security.egress.webfetch]]\nhost = 'https://example.com'\nports = [443]\n",
            ))
            .is_err()
        );
    }
}
