//! Administrator-owned ceilings that constrain user and workspace policy.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// A capability whose operating-system boundary can be selected independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxCapability {
    WorkspaceFs,
    Shell,
    Mcp,
    Browser,
    Webfetch,
    Websearch,
    Container,
    Lsp,
}

impl SandboxCapability {
    #[must_use]
    pub const fn as_key(self) -> &'static str {
        match self {
            Self::WorkspaceFs => "workspace_fs",
            Self::Shell => "shell",
            Self::Mcp => "mcp",
            Self::Browser => "browser",
            Self::Webfetch => "webfetch",
            Self::Websearch => "websearch",
            Self::Container => "container",
            Self::Lsp => "lsp",
        }
    }
}

/// Relative strength of the isolation requested for one capability.
/// Declaration order is used only to intersect administrator ceilings.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    #[default]
    Secure,
    Minimal,
    Off,
}

impl SandboxMode {
    #[must_use]
    pub const fn as_key(self) -> &'static str {
        match self {
            Self::Secure => "secure",
            Self::Minimal => "minimal",
            Self::Off => "off",
        }
    }

    #[must_use]
    pub const fn to_neurust(self) -> neurust::permission::SandboxMode {
        match self {
            Self::Secure => neurust::permission::SandboxMode::Secure,
            Self::Minimal => neurust::permission::SandboxMode::Minimal,
            Self::Off => neurust::permission::SandboxMode::Off,
        }
    }
}

/// Network scope selected independently of a capability's OS sandbox mode.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum NetworkScope {
    #[default]
    BrokeredDestinations,
    DirectPublic,
    PrivateOnly,
    Unrestricted,
}

impl NetworkScope {
    #[must_use]
    pub const fn as_key(self) -> &'static str {
        match self {
            Self::BrokeredDestinations => "brokered_destinations",
            Self::DirectPublic => "direct_public",
            Self::PrivateOnly => "private_only",
            Self::Unrestricted => "unrestricted",
        }
    }

    #[must_use]
    pub const fn to_neurust(self) -> neurust::permission::NetworkScope {
        match self {
            Self::BrokeredDestinations => neurust::permission::NetworkScope::BrokeredDestinations,
            Self::DirectPublic => neurust::permission::NetworkScope::DirectPublic,
            Self::PrivateOnly => neurust::permission::NetworkScope::PrivateOnly,
            Self::Unrestricted => neurust::permission::NetworkScope::Unrestricted,
        }
    }
}

/// A session or task's durable mode choice for one capability.
///
/// Weaker modes require an explicit acknowledgement at the host boundary;
/// this value alone does not grant unavailable controls to a sandbox backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxSelection {
    pub mode: SandboxMode,
    #[serde(default)]
    pub acknowledged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_scope: Option<NetworkScope>,
    #[serde(default)]
    pub network_scope_acknowledged: bool,
}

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

/// Optional security ceilings. Missing fields add no ceiling; empty allowlists
/// are explicit and deny all matching capability.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SystemSecurityPolicy {
    pub allowed_tools: Option<Vec<String>>,
    pub egress: Option<HashMap<String, Vec<EgressCeiling>>>,
    pub max_memory_bytes: Option<u64>,
    pub max_process_count: Option<u32>,
    #[serde(default)]
    pub minimum_sandbox: MinimumSandbox,
    /// Forbid scheduled use of a user's ChatGPT plan connection. User consent
    /// remains required even when the administrator does not forbid it.
    #[serde(default)]
    pub deny_chatgpt_plan_background_usage: bool,
    /// Maximum mode permitted for each capability. An omitted capability has
    /// no additional ceiling; `secure` forbids a weaker session/task choice.
    #[serde(default)]
    pub sandbox_mode_max: Option<BTreeMap<SandboxCapability, SandboxMode>>,
    /// Allowed network scopes per capability. Missing capabilities have no
    /// additional ceiling; an empty list denies every scope for that capability.
    #[serde(default)]
    pub network_scope_allow: Option<BTreeMap<SandboxCapability, Vec<NetworkScope>>>,
}

impl SystemSecurityPolicy {
    pub fn from_config(config: &toml::Value) -> Result<Self, String> {
        let Some(value) = config.get("security") else {
            return Ok(Self::default());
        };
        Self::from_value(value, "system")
    }

    /// Parses Picogent-owned user restrictions from the host extension table.
    /// User configuration uses this namespace so Neurust remains host-neutral.
    pub fn from_user_config(config: &toml::Value) -> Result<Self, String> {
        let Some(value) = config
            .get("extensions")
            .and_then(toml::Value::as_table)
            .and_then(|extensions| extensions.get("picogent"))
            .and_then(toml::Value::as_table)
            .and_then(|picogent| picogent.get("security"))
        else {
            return Ok(Self::default());
        };
        // User consent is read separately from the global layer. It is not a
        // security ceiling and must not be able to weaken an administrator's
        // policy when config layers are intersected.
        let mut policy = value.clone();
        if let Some(table) = policy.as_table_mut() {
            table.remove("allow_chatgpt_plan_background_usage");
        }
        Self::from_value(&policy, "user")
    }

    fn from_value(value: &toml::Value, scope: &str) -> Result<Self, String> {
        let policy: Self = value
            .clone()
            .try_into()
            .map_err(|error| format!("invalid {scope} security policy: {error}"))?;
        policy.validate()?;
        Ok(policy)
    }

    /// Intersects two independently scoped ceilings. `None` means a scope did
    /// not add a restriction; `Some([])` remains an explicit deny-all rule.
    #[must_use]
    pub fn intersect(&self, other: &Self) -> Self {
        let allowed_tools = match (&self.allowed_tools, &other.allowed_tools) {
            (Some(left), Some(right)) => {
                Some(left.iter().filter(|name| right.contains(name)).cloned().collect())
            }
            (Some(tools), None) | (None, Some(tools)) => Some(tools.clone()),
            (None, None) => None,
        };
        let egress = match (&self.egress, &other.egress) {
            (Some(left), Some(right)) => {
                let mut intersection = HashMap::new();
                for (tool, left_grants) in left {
                    let Some(right_grants) = right.get(tool) else { continue };
                    let mut grants = Vec::new();
                    for left_grant in left_grants {
                        for right_grant in right_grants {
                            if !left_grant.host.eq_ignore_ascii_case(&right_grant.host) {
                                continue;
                            }
                            let ports = left_grant
                                .ports
                                .iter()
                                .copied()
                                .filter(|port| right_grant.ports.contains(port))
                                .collect::<Vec<_>>();
                            if !ports.is_empty() {
                                grants.push(EgressCeiling { host: left_grant.host.clone(), ports });
                            }
                        }
                    }
                    if !grants.is_empty() {
                        intersection.insert(tool.clone(), grants);
                    }
                }
                Some(intersection)
            }
            (Some(egress), None) | (None, Some(egress)) => Some(egress.clone()),
            (None, None) => None,
        };
        Self {
            allowed_tools,
            egress,
            max_memory_bytes: min_option(self.max_memory_bytes, other.max_memory_bytes),
            max_process_count: min_option(self.max_process_count, other.max_process_count),
            minimum_sandbox: if self.minimum_sandbox == MinimumSandbox::Strong
                || other.minimum_sandbox == MinimumSandbox::Strong
            {
                MinimumSandbox::Strong
            } else {
                MinimumSandbox::None
            },
            deny_chatgpt_plan_background_usage: self.deny_chatgpt_plan_background_usage
                || other.deny_chatgpt_plan_background_usage,
            sandbox_mode_max: intersect_mode_ceilings(
                &self.sandbox_mode_max,
                &other.sandbox_mode_max,
            ),
            network_scope_allow: intersect_network_scope_allow(
                &self.network_scope_allow,
                &other.network_scope_allow,
            ),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(tools) = &self.allowed_tools {
            let mut names = std::collections::HashSet::new();
            for name in tools {
                if name.trim().is_empty() || name.chars().any(char::is_control) {
                    return Err("security.allowed_tools contains an invalid tool name".into());
                }
                if !names.insert(name) {
                    return Err(format!("security.allowed_tools repeats tool `{name}`"));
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
            return Err("security.max_memory_bytes must be greater than zero".into());
        }
        if self.max_process_count.is_some_and(|value| value == 0) {
            return Err("security.max_process_count must be greater than zero".into());
        }
        if self.minimum_sandbox == MinimumSandbox::Strong
            && self
                .sandbox_mode_max
                .as_ref()
                .is_some_and(|ceilings| ceilings.values().any(|mode| *mode != SandboxMode::Secure))
        {
            return Err(
                "security.minimum_sandbox = 'strong' conflicts with weaker sandbox mode ceilings"
                    .into(),
            );
        }
        if let Some(network_scope_allow) = &self.network_scope_allow {
            for (capability, scopes) in network_scope_allow {
                let unique = scopes.iter().copied().collect::<std::collections::HashSet<_>>();
                if unique.len() != scopes.len() {
                    return Err(format!(
                        "security.network_scope_allow for {:?} contains a duplicate scope",
                        capability
                    ));
                }
            }
        }
        Ok(())
    }

    /// Checks a session/task selection against the effective administrator and
    /// user ceilings. Weaker modes remain opt-in at the caller and are never
    /// selected implicitly by this policy.
    #[must_use]
    pub fn allows_sandbox_mode(
        &self,
        capability: SandboxCapability,
        requested: SandboxMode,
    ) -> bool {
        if self.minimum_sandbox == MinimumSandbox::Strong && requested != SandboxMode::Secure {
            return false;
        }
        self.sandbox_mode_max
            .as_ref()
            .and_then(|ceilings| ceilings.get(&capability))
            .is_none_or(|maximum| requested <= *maximum)
    }

    #[must_use]
    pub fn allows_network_scope(
        &self,
        capability: SandboxCapability,
        requested: NetworkScope,
    ) -> bool {
        self.network_scope_allow
            .as_ref()
            .and_then(|ceilings| ceilings.get(&capability))
            .is_none_or(|scopes| scopes.contains(&requested))
    }

    /// Validate a session or task mode choice against its acknowledgement and
    /// the effective system and user ceilings.
    pub fn validate_sandbox_selection(
        &self,
        capability: SandboxCapability,
        selection: SandboxSelection,
    ) -> Result<(), String> {
        if selection.mode != SandboxMode::Secure && !selection.acknowledged {
            return Err(format!(
                "selecting the {:?} sandbox mode for {:?} requires explicit acknowledgement",
                selection.mode, capability
            ));
        }
        if !self.allows_sandbox_mode(capability, selection.mode) {
            return Err(format!(
                "system or user policy does not allow the {:?} sandbox mode for {:?}",
                selection.mode, capability
            ));
        }
        if cfg!(target_os = "linux")
            && capability == SandboxCapability::Browser
            && matches!(
                selection.network_scope,
                Some(NetworkScope::DirectPublic | NetworkScope::PrivateOnly)
            )
            && selection.mode != SandboxMode::Minimal
        {
            return Err(
                "Linux direct_public and private_only browser scopes require acknowledged Minimal mode because their address filtering is enforced inside the browser process"
                    .into(),
            );
        }
        if let Some(network_scope) = selection.network_scope {
            if capability != SandboxCapability::Browser {
                return Err(format!(
                    "network scopes are currently supported only for the browser capability, not {:?}",
                    capability
                ));
            }
            if network_scope == NetworkScope::Unrestricted && !selection.network_scope_acknowledged
            {
                return Err(format!(
                    "selecting unrestricted network scope for {:?} requires explicit acknowledgement",
                    capability
                ));
            }
            if !self.allows_network_scope(capability, network_scope) {
                return Err(format!(
                    "system or user policy does not allow {:?} network scope for {:?}",
                    network_scope, capability
                ));
            }
        } else if selection.network_scope_acknowledged {
            return Err("network-scope acknowledgement has no selected scope".into());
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
            sandbox_mode_max: self.sandbox_mode_max.as_ref().map(|ceilings| {
                ceilings
                    .iter()
                    .map(|(capability, mode)| (capability.as_key().to_owned(), mode.to_neurust()))
                    .collect()
            }),
            network_scope_allow: self.network_scope_allow.as_ref().map(|ceilings| {
                ceilings
                    .iter()
                    .map(|(capability, scopes)| {
                        (
                            capability.as_key().to_owned(),
                            scopes.iter().copied().map(NetworkScope::to_neurust).collect(),
                        )
                    })
                    .collect()
            }),
        }
    }
}

fn intersect_network_scope_allow(
    left: &Option<BTreeMap<SandboxCapability, Vec<NetworkScope>>>,
    right: &Option<BTreeMap<SandboxCapability, Vec<NetworkScope>>>,
) -> Option<BTreeMap<SandboxCapability, Vec<NetworkScope>>> {
    match (left, right) {
        (Some(left), Some(right)) => {
            let mut intersection = BTreeMap::new();
            for capability in left.keys().chain(right.keys()) {
                let scopes = match (left.get(capability), right.get(capability)) {
                    (Some(left), Some(right)) => {
                        left.iter().copied().filter(|scope| right.contains(scope)).collect()
                    }
                    (Some(scopes), None) | (None, Some(scopes)) => scopes.clone(),
                    (None, None) => continue,
                };
                intersection.insert(*capability, scopes);
            }
            Some(intersection)
        }
        (Some(scopes), None) | (None, Some(scopes)) => Some(scopes.clone()),
        (None, None) => None,
    }
}

fn min_option<T: Ord + Copy>(left: Option<T>, right: Option<T>) -> Option<T> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn intersect_mode_ceilings(
    left: &Option<BTreeMap<SandboxCapability, SandboxMode>>,
    right: &Option<BTreeMap<SandboxCapability, SandboxMode>>,
) -> Option<BTreeMap<SandboxCapability, SandboxMode>> {
    match (left, right) {
        (Some(left), Some(right)) => {
            let mut result = BTreeMap::new();
            for capability in left.keys().chain(right.keys()) {
                let maximum = match (left.get(capability), right.get(capability)) {
                    (Some(left), Some(right)) => (*left).min(*right),
                    (Some(value), None) | (None, Some(value)) => *value,
                    (None, None) => continue,
                };
                result.insert(*capability, maximum);
            }
            Some(result)
        }
        (Some(ceilings), None) | (None, Some(ceilings)) => Some(ceilings.clone()),
        (None, None) => None,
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
    use super::{
        MinimumSandbox, NetworkScope, SandboxCapability, SandboxMode, SandboxSelection,
        SystemSecurityPolicy,
    };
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
            SystemSecurityPolicy::from_config(&config("[security]\nallowed_tools = []\n")).unwrap();
        assert!(!deny.allows_tool("shell"));
    }

    #[test]
    fn resource_and_egress_limits_intersect_with_requested_capabilities() {
        let policy = SystemSecurityPolicy::from_config(&config(
            "[security]\nmax_memory_bytes = 268435456\nmax_process_count = 4\nminimum_sandbox = 'strong'\n\n[[security.egress.webfetch]]\nhost = 'Docs.Example.com'\nports = [443]\n",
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
            SystemSecurityPolicy::from_config(&config("[security]\nmax_process_count = 0\n",))
                .is_err()
        );
        assert!(
            SystemSecurityPolicy::from_config(&config(
                "[security]\nallowed_tools = ['read', 'read']\n",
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

    #[test]
    fn user_extension_policy_intersects_instead_of_replacing_system_ceilings() {
        let system = SystemSecurityPolicy::from_config(&config(
            "[security]\nallowed_tools = ['read', 'shell']\nmax_memory_bytes = 1073741824\nmax_process_count = 8\n\n[[security.egress.webfetch]]\nhost = 'docs.example.com'\nports = [80, 443]\n",
        ))
        .unwrap();
        let user = SystemSecurityPolicy::from_user_config(&config(
            "[extensions.picogent.security]\nallowed_tools = ['read']\nmax_memory_bytes = 536870912\nminimum_sandbox = 'strong'\n\n[[extensions.picogent.security.egress.webfetch]]\nhost = 'DOCS.example.com'\nports = [443]\n",
        ))
        .unwrap();

        let effective = system.intersect(&user);

        assert!(effective.allows_tool("read"));
        assert!(!effective.allows_tool("shell"));
        assert_eq!(effective.resource_limits(2_147_483_648, 16), (536_870_912, 8));
        assert_eq!(effective.minimum_sandbox, MinimumSandbox::Strong);
        assert_eq!(
            effective.intersect_egress(
                "webfetch",
                &[
                    NetworkDestination { host: "docs.example.com".into(), port: 443 },
                    NetworkDestination { host: "docs.example.com".into(), port: 80 },
                ]
            ),
            [NetworkDestination { host: "docs.example.com".into(), port: 443 }]
        );
    }

    #[test]
    fn sandbox_mode_ceilings_intersect_per_capability() {
        let system = SystemSecurityPolicy::from_config(&config(
            "[security.sandbox_mode_max]\nshell = 'minimal'\nbrowser = 'secure'\n",
        ))
        .unwrap();
        let user = SystemSecurityPolicy::from_user_config(&config(
            "[extensions.picogent.security.sandbox_mode_max]\nshell = 'secure'\ncontainer = 'off'\n",
        ))
        .unwrap();
        let effective = system.intersect(&user);

        assert!(effective.allows_sandbox_mode(SandboxCapability::Shell, SandboxMode::Secure));
        assert!(!effective.allows_sandbox_mode(SandboxCapability::Shell, SandboxMode::Minimal));
        assert!(effective.allows_sandbox_mode(SandboxCapability::Browser, SandboxMode::Secure));
        assert!(!effective.allows_sandbox_mode(SandboxCapability::Browser, SandboxMode::Minimal));
        assert!(effective.allows_sandbox_mode(SandboxCapability::Container, SandboxMode::Off));
        assert!(effective.allows_sandbox_mode(SandboxCapability::Mcp, SandboxMode::Off));
    }

    #[test]
    fn strong_minimum_rejects_every_weaker_capability_mode() {
        let policy =
            SystemSecurityPolicy::from_config(&config("[security]\nminimum_sandbox = 'strong'\n"))
                .unwrap();

        for capability in [
            SandboxCapability::WorkspaceFs,
            SandboxCapability::Shell,
            SandboxCapability::Mcp,
            SandboxCapability::Browser,
            SandboxCapability::Webfetch,
            SandboxCapability::Websearch,
            SandboxCapability::Container,
        ] {
            assert!(policy.allows_sandbox_mode(capability, SandboxMode::Secure));
            assert!(!policy.allows_sandbox_mode(capability, SandboxMode::Minimal));
            assert!(!policy.allows_sandbox_mode(capability, SandboxMode::Off));
        }
    }

    #[test]
    fn weaker_selection_requires_acknowledgement_and_respects_capability_ceiling() {
        let policy = SystemSecurityPolicy::from_config(&config(
            "[security.sandbox_mode_max]\nshell = 'minimal'\nbrowser = 'secure'\n",
        ))
        .unwrap();

        assert!(
            policy
                .validate_sandbox_selection(
                    SandboxCapability::Shell,
                    SandboxSelection {
                        mode: SandboxMode::Minimal,
                        acknowledged: false,
                        ..Default::default()
                    },
                )
                .is_err()
        );
        assert!(
            policy
                .validate_sandbox_selection(
                    SandboxCapability::Shell,
                    SandboxSelection {
                        mode: SandboxMode::Minimal,
                        acknowledged: true,
                        ..Default::default()
                    },
                )
                .is_ok()
        );
        assert!(
            policy
                .validate_sandbox_selection(
                    SandboxCapability::Browser,
                    SandboxSelection {
                        mode: SandboxMode::Minimal,
                        acknowledged: true,
                        ..Default::default()
                    },
                )
                .is_err()
        );
        assert!(
            policy
                .validate_sandbox_selection(
                    SandboxCapability::Browser,
                    SandboxSelection {
                        mode: SandboxMode::Secure,
                        acknowledged: false,
                        ..Default::default()
                    },
                )
                .is_ok()
        );
    }

    #[test]
    fn browser_network_scopes_are_capped_and_unrestricted_requires_acknowledgement() {
        let policy = SystemSecurityPolicy::from_config(&config(
            "[security.network_scope_allow]\nbrowser = ['brokered_destinations', 'direct_public', 'private_only']\n",
        ))
        .unwrap();

        for scope in [
            NetworkScope::BrokeredDestinations,
            NetworkScope::DirectPublic,
            NetworkScope::PrivateOnly,
        ] {
            let direct_linux = cfg!(target_os = "linux")
                && matches!(scope, NetworkScope::DirectPublic | NetworkScope::PrivateOnly);
            assert!(
                policy
                    .validate_sandbox_selection(
                        SandboxCapability::Browser,
                        SandboxSelection {
                            mode: if direct_linux {
                                SandboxMode::Minimal
                            } else {
                                SandboxMode::Secure
                            },
                            acknowledged: direct_linux,
                            network_scope: Some(scope),
                            ..Default::default()
                        },
                    )
                    .is_ok()
            );
        }
        assert!(
            policy
                .validate_sandbox_selection(
                    SandboxCapability::Browser,
                    SandboxSelection {
                        network_scope: Some(NetworkScope::Unrestricted),
                        network_scope_acknowledged: true,
                        ..Default::default()
                    },
                )
                .is_err()
        );
        if cfg!(target_os = "linux") {
            assert!(
                policy
                    .validate_sandbox_selection(
                        SandboxCapability::Browser,
                        SandboxSelection {
                            network_scope: Some(NetworkScope::DirectPublic),
                            ..Default::default()
                        },
                    )
                    .is_err(),
                "Linux direct scopes must not be admitted under Secure mode"
            );
        }
        assert!(
            SystemSecurityPolicy::default()
                .validate_sandbox_selection(
                    SandboxCapability::Browser,
                    SandboxSelection {
                        network_scope: Some(NetworkScope::Unrestricted),
                        ..Default::default()
                    },
                )
                .is_err()
        );
        assert!(
            SystemSecurityPolicy::default()
                .validate_sandbox_selection(
                    SandboxCapability::Browser,
                    SandboxSelection {
                        network_scope: Some(NetworkScope::Unrestricted),
                        network_scope_acknowledged: true,
                        ..Default::default()
                    },
                )
                .is_ok()
        );
    }

    #[test]
    fn network_scope_ceilings_intersect_without_erasing_unmentioned_capabilities() {
        let system = SystemSecurityPolicy::from_config(&config(
            "[security.network_scope_allow]\nbrowser = ['brokered_destinations', 'direct_public']\nshell = ['brokered_destinations']\n",
        ))
        .unwrap();
        let user = SystemSecurityPolicy::from_user_config(&config(
            "[extensions.picogent.security.network_scope_allow]\nbrowser = ['brokered_destinations', 'private_only']\nmcp = ['private_only']\n",
        ))
        .unwrap();
        let effective = system.intersect(&user);

        assert!(
            effective.allows_network_scope(
                SandboxCapability::Browser,
                NetworkScope::BrokeredDestinations
            )
        );
        assert!(
            !effective.allows_network_scope(SandboxCapability::Browser, NetworkScope::DirectPublic)
        );
        assert!(
            !effective.allows_network_scope(SandboxCapability::Browser, NetworkScope::PrivateOnly)
        );
        assert!(
            effective
                .allows_network_scope(SandboxCapability::Shell, NetworkScope::BrokeredDestinations)
        );
        assert!(effective.allows_network_scope(SandboxCapability::Mcp, NetworkScope::PrivateOnly));
        assert!(
            effective.allows_network_scope(SandboxCapability::Webfetch, NetworkScope::Unrestricted)
        );
    }

    #[test]
    fn conflicting_strong_minimum_and_weaker_ceiling_is_rejected() {
        assert!(SystemSecurityPolicy::from_config(&config(
            "[security]\nminimum_sandbox = 'strong'\n[security.sandbox_mode_max]\nshell = 'minimal'\n",
        ))
        .is_err());
    }
}
