//! Host-owned command tools configured under `extensions.picogent`.
//!
//! Each tool invokes one pinned executable with fixed arguments and appends
//! the model's JSON object as a single argv element. The call is adapted to the
//! existing structured shell worker, so the command does not pass through a
//! shell parser.

use neurust_core::permission::CommandInvocation;
use neurust_core::tool::worker::{DefaultResourceLimits, WorkerSpec, WorkspaceAccess};
use neurust_core::tool::{EgressPolicyScope, NetworkAccess, NetworkDestination, Tool, ToolContext};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_TOOLS: usize = 64;
const MAX_ARGS: usize = 128;
const MAX_ARG_BYTES: usize = 4096;
const MAX_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_VALIDATION_ERROR_CHARS: usize = 512;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfiguredTool {
    id: String,
    description: String,
    executable: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    input_schema: Value,
    #[serde(default)]
    destinations: Vec<NetworkDestination>,
}

struct CommandTool {
    name: &'static str,
    description: &'static str,
    executable: PathBuf,
    args: Vec<String>,
    input_schema: Value,
    input_validator: jsonschema::Validator,
    destinations: Vec<NetworkDestination>,
}

/// Load and validate configured command tools for one workspace runtime.
pub fn load(
    config: &neurust_core::config::Config,
) -> Result<Vec<std::sync::Arc<dyn Tool>>, String> {
    let mut entries =
        match config.extension("picogent").and_then(|extension| extension.get("command_tools")) {
            Some(entries) => entries
                .as_array()
                .ok_or_else(|| {
                    "extensions.picogent.command_tools must be an array of tables".to_owned()
                })?
                .clone(),
            None => Vec::new(),
        };
    for directory in &config.dirs {
        if !directory.components().any(|component| {
            matches!(component, std::path::Component::Normal(name) if name == "workspace-config-assets")
        }) {
            continue;
        }
        let root = directory.join("command_tools");
        match fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!("unsafe bundled command tool directory: {}", root.display()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "cannot inspect bundled command tools {}: {error}",
                    root.display()
                ));
            }
        }
        let mut files = fs::read_dir(&root)
            .map_err(|error| {
                format!("cannot read bundled command tools {}: {error}", root.display())
            })?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read bundled command tool entry: {error}"))?;
        files.sort();
        for path in files {
            if path.extension().and_then(std::ffi::OsStr::to_str) != Some("toml") {
                continue;
            }
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                format!("cannot inspect bundled command tool {}: {error}", path.display())
            })?;
            if !metadata.file_type().is_file() || metadata.len() > MAX_SCHEMA_BYTES as u64 {
                return Err(format!("invalid bundled command tool file: {}", path.display()));
            }
            let source = fs::read_to_string(&path).map_err(|error| {
                format!("cannot read bundled command tool {}: {error}", path.display())
            })?;
            let parsed: toml::Value = toml::from_str(&source).map_err(|error| {
                format!("invalid bundled command tool {}: {error}", path.display())
            })?;
            entries.push(parsed);
        }
    }
    if entries.len() > MAX_TOOLS {
        return Err(format!("at most {MAX_TOOLS} command tools may be configured"));
    }

    let mut ids = HashSet::with_capacity(entries.len());
    let mut tools: Vec<std::sync::Arc<dyn Tool>> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let configured: ConfiguredTool =
            entry.clone().try_into().map_err(|error| format!("command tool #{index}: {error}"))?;
        validate_id(&configured.id)?;
        if !ids.insert(configured.id.clone()) {
            return Err(format!("duplicate command tool id `{}`", configured.id));
        }
        if configured.description.trim().is_empty() || configured.description.len() > 2048 {
            return Err(format!(
                "command tool `{}` needs a 1–2048 byte description",
                configured.id
            ));
        }
        if configured.args.len() > MAX_ARGS
            || configured.args.iter().any(|arg| arg.len() > MAX_ARG_BYTES || arg.contains('\0'))
        {
            return Err(format!("command tool `{}` has invalid fixed arguments", configured.id));
        }
        let input_validator = compile_schema(&configured.id, &configured.input_schema)?;
        validate_destinations(&configured.id, &configured.destinations)?;
        let executable = canonical_executable(&configured.id, &configured.executable)?;
        let name = intern(format!("command_{}", configured.id));
        let description = intern(configured.description);
        tools.push(std::sync::Arc::new(CommandTool {
            name,
            description,
            executable,
            args: configured.args,
            input_schema: configured.input_schema,
            input_validator,
            destinations: configured.destinations,
        }));
    }
    Ok(tools)
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 48
        || !id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
    {
        return Err(format!(
            "invalid command tool id `{id}`; use 1–48 lowercase letters, digits, `_` or `-`"
        ));
    }
    Ok(())
}

fn compile_schema(id: &str, schema: &Value) -> Result<jsonschema::Validator, String> {
    if !schema.is_object() || schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err(format!("command tool `{id}` input_schema must be a JSON Schema object"));
    }
    let encoded = serde_json::to_vec(schema)
        .map_err(|error| format!("command tool `{id}` input_schema cannot be encoded: {error}"))?;
    if encoded.len() > MAX_SCHEMA_BYTES {
        return Err(format!("command tool `{id}` input_schema exceeds {MAX_SCHEMA_BYTES} bytes"));
    }
    jsonschema::options()
        .with_pattern_options(jsonschema::PatternOptions::fancy_regex().backtrack_limit(20_000))
        .build(schema)
        .map_err(|error| format!("command tool `{id}` has an invalid input_schema: {error}"))
}

fn validate_destinations(id: &str, destinations: &[NetworkDestination]) -> Result<(), String> {
    for destination in destinations {
        if destination.host.is_empty()
            || destination.host.len() > 253
            || destination.host.contains(['/', '\\', ':', '@'])
            || destination.port == 0
        {
            return Err(format!("command tool `{id}` has an invalid network destination"));
        }
    }
    Ok(())
}

fn canonical_executable(id: &str, executable: &Path) -> Result<PathBuf, String> {
    if !executable.is_absolute() {
        return Err(format!("command tool `{id}` executable must be an absolute path"));
    }
    let canonical = executable
        .canonicalize()
        .map_err(|error| format!("cannot resolve command tool `{id}` executable: {error}"))?;
    if !canonical.is_file() {
        return Err(format!("command tool `{id}` executable is not a file"));
    }
    Ok(canonical)
}

fn intern(value: String) -> &'static str {
    static VALUES: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let values = VALUES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut values = values.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = values.get(&value) {
        return existing;
    }
    let stable: &'static str = Box::leak(value.clone().into_boxed_str());
    values.insert(value, stable);
    stable
}

impl CommandTool {
    fn validate_input(&self, input: &Value) -> Result<(), String> {
        if !input.is_object() {
            return Err("command tool input must be a JSON object".to_owned());
        }
        self.input_validator.validate(input).map_err(|error| {
            let message = error.to_string();
            let bounded = message.chars().take(MAX_VALIDATION_ERROR_CHARS).collect::<String>();
            format!("command tool input does not match input_schema: {bounded}")
        })
    }

    fn invocation(&self, input: &Value) -> Result<CommandInvocation, String> {
        self.validate_input(input)?;
        let encoded = serde_json::to_string(input)
            .map_err(|error| format!("cannot encode command tool input: {error}"))?;
        let mut args = self.args.clone();
        args.push(encoded);
        Ok(CommandInvocation { executable: self.executable.to_string_lossy().into_owned(), args })
    }
}

impl Tool for CommandTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        self.description
    }

    fn worker_spec(&self) -> Option<WorkerSpec> {
        Some(WorkerSpec::new(
            crate::worker::SHELL,
            json!({"config": neurust_core::config::ShellConfig::default()}),
            WorkspaceAccess::ReadWrite,
            DefaultResourceLimits {
                memory_bytes: 512 * 1024 * 1024,
                process_count: 16,
                output_bytes: 64 * 1024,
            },
            30_000,
            600_000,
        ))
    }

    fn worker_input(&self, input: &Value) -> Result<Value, String> {
        let invocation = self.invocation(input)?;
        if invocation.args.last().is_some_and(|arg| arg.len() > 1024 * 1024) {
            return Err("command tool input exceeds 1 MiB".to_owned());
        }
        Ok(json!({"executable": invocation.executable, "args": invocation.args}))
    }

    fn schema(&self) -> Value {
        self.input_schema.clone()
    }

    fn command_invocation(&self, _ctx: &ToolContext, input: &Value) -> Option<CommandInvocation> {
        self.invocation(input).ok()
    }

    fn permission_resources(&self, _ctx: &ToolContext, _input: &Value) -> Vec<String> {
        vec![self.executable.to_string_lossy().into_owned()]
    }

    fn task_resources(&self, ctx: &ToolContext, _input: &Value) -> Vec<String> {
        vec![ctx.workspace_root.to_string_lossy().into_owned()]
    }

    fn boundary_path(&self, ctx: &ToolContext, _input: &Value) -> Option<PathBuf> {
        Some(ctx.workspace_root.clone())
    }

    fn may_write_workspace(&self, _input: &Value) -> bool {
        true
    }

    fn network_access(&self, _ctx: &ToolContext, _input: &Value) -> NetworkAccess {
        if self.destinations.is_empty() {
            NetworkAccess::None
        } else {
            NetworkAccess::Destinations(self.destinations.clone())
        }
    }

    fn egress_policy_scope(&self) -> EgressPolicyScope {
        EgressPolicyScope::Call
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolContext,
        _input: Value,
    ) -> futures_util::future::BoxFuture<'a, neurust_core::Result<neurust_core::tool::ToolOutput>>
    {
        Box::pin(async move {
            Err(neurust_core::Error::tool(
                self.name,
                "command tools require the configured worker executor",
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_invocation_keeps_json_input_in_one_argument() {
        let tool = CommandTool {
            name: "command_example",
            description: "example command",
            executable: PathBuf::from("/usr/bin/tool"),
            args: vec!["--json".into()],
            input_schema: json!({"type": "object"}),
            input_validator: compile_schema("example", &json!({"type": "object"})).unwrap(),
            destinations: Vec::new(),
        };
        let call = tool.invocation(&json!({"value": "$(touch nope)"})).unwrap();
        assert_eq!(call.args.len(), 2);
        assert_eq!(call.args[0], "--json");
        assert_eq!(
            serde_json::from_str::<Value>(&call.args[1]).unwrap(),
            json!({"value": "$(touch nope)"})
        );
    }

    #[test]
    fn rejects_relative_executables_and_non_object_schemas() {
        assert!(canonical_executable("test", Path::new("tool")).is_err());
        assert!(compile_schema("test", &json!({"type": "string"})).is_err());
    }

    #[test]
    fn command_inputs_must_satisfy_the_configured_schema() {
        let schema = json!({
            "type": "object",
            "properties": {"count": {"type": "integer", "minimum": 1}},
            "required": ["count"],
            "additionalProperties": false
        });
        let tool = CommandTool {
            name: "command_example",
            description: "example command",
            executable: PathBuf::from("/usr/bin/tool"),
            args: Vec::new(),
            input_schema: schema.clone(),
            input_validator: compile_schema("example", &schema).unwrap(),
            destinations: Vec::new(),
        };

        assert!(tool.invocation(&json!({"count": 2})).is_ok());
        assert!(tool.invocation(&json!({"count": 0})).unwrap_err().contains("input_schema"));
        assert!(tool.invocation(&json!({"count": 2, "extra": true})).is_err());
        assert!(tool.invocation(&json!({})).is_err());
    }

    #[test]
    fn schema_validation_accepts_inline_defs_and_rejects_external_references() {
        let inline = json!({
            "type": "object",
            "$defs": {"name": {"type": "string", "minLength": 2}},
            "properties": {"name": {"$ref": "#/$defs/name"}}
        });
        let validator = compile_schema("inline", &inline).unwrap();
        assert!(validator.is_valid(&json!({"name": "Ada"})));
        assert!(!validator.is_valid(&json!({"name": "A"})));

        let external = json!({
            "type": "object",
            "properties": {"value": {"$ref": "https://example.invalid/schema.json"}}
        });
        assert!(compile_schema("external", &external).is_err());
    }

    #[test]
    fn loads_command_tools_from_picogent_extension_config() {
        let executable = std::env::current_exe().unwrap();
        let config_text = format!(
            "[[extensions.picogent.command_tools]]\nid = 'echo_json'\ndescription = 'Echo structured input'\nexecutable = {:?}\nargs = ['--json']\ninput_schema = {{ type = 'object', properties = {{ value = {{ type = 'string' }} }}, required = ['value'] }}\n",
            executable
        );
        let config: neurust_core::config::Config = toml::from_str(&config_text).unwrap();
        let tools = load(&config).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "command_echo_json");
        assert_eq!(tools[0].worker_spec().unwrap().id, crate::worker::SHELL);
        assert_eq!(tools[0].schema()["required"], json!(["value"]));
        assert!(tools[0].worker_input(&json!({"value": "ok"})).is_ok());
        assert!(tools[0].worker_input(&json!({"value": 4})).is_err());
    }

    #[test]
    fn loads_bundled_command_tools_from_snapshot_assets() {
        let root = tempfile::tempdir().unwrap();
        let bundle_dir = root.path().join("workspace-config-assets/session/command_tools");
        fs::create_dir_all(&bundle_dir).unwrap();
        let executable = std::env::current_exe().unwrap();
        fs::write(
            bundle_dir.join("review-kit__echo.toml"),
            format!(
                "id = 'review-kit-echo'\ndescription = 'Echo structured input'\nexecutable = {:?}\nargs = ['--json']\ninput_schema = {{ type = 'object', properties = {{ value = {{ type = 'string' }} }}, required = ['value'] }}\n",
                executable
            ),
        )
        .unwrap();
        let mut config: neurust_core::config::Config = toml::from_str("").unwrap();
        config.dirs.push(root.path().join("workspace-config-assets/session"));

        let tools = load(&config).unwrap();

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "command_review-kit-echo");
    }
}
