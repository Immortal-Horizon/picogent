//! Bounded, source-attributed workspace context bundles.

use futures_util::future::BoxFuture;
use neurust_core::error::Result;
use neurust_core::tool::{Tool, ToolContext, ToolOutput, WorkspacePath, object_schema};
use serde_json::{Value, json};
use std::path::PathBuf;

const MAX_FILES: usize = 32;
const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_TOTAL_BYTES: usize = 256 * 1024;
const MAX_INSTRUCTION_BYTES: usize = 16 * 1024;
const MAX_DIAGNOSTICS: usize = 128;

pub struct ContextBundleTool;

impl Tool for ContextBundleTool {
    fn name(&self) -> &'static str {
        "context_bundle"
    }

    fn description(&self) -> &'static str {
        "Build a bounded, source-attributed context bundle from workspace files and the project manifest."
    }

    fn guidance(&self) -> &'static str {
        "Use workspace-relative paths. The bundle is read-only, bounded, and preserves source paths and truncation notices."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "paths": {"type": "array", "minItems": 1, "maxItems": MAX_FILES, "items": {"type": "string", "maxLength": 4096}},
                "include_manifest": {"type": "boolean", "default": true},
                "include_instructions": {"type": "boolean", "default": true},
                "diagnostics": {
                    "type": "array", "maxItems": MAX_DIAGNOSTICS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "file": {"type": "string", "maxLength": 4096},
                            "line": {"type": "integer", "minimum": 1},
                            "column": {"type": "integer", "minimum": 1},
                            "severity": {"type": "string", "maxLength": 32},
                            "code": {"type": "string", "maxLength": 128},
                            "message": {"type": "string", "maxLength": 4096}
                        },
                        "required": ["message"],
                        "additionalProperties": false
                    }
                }
            }),
            &["paths"],
        )
    }

    fn runs_in_daemon(&self) -> bool {
        true
    }

    fn permission_resources(&self, _context: &ToolContext, input: &Value) -> Vec<String> {
        input
            .get("paths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    }

    fn task_resources(&self, context: &ToolContext, input: &Value) -> Vec<String> {
        self.permission_resources(context, input)
    }

    fn worker_input(&self, input: &Value) -> std::result::Result<Value, String> {
        validate_input(input)?;
        Ok(input.clone())
    }

    fn boundary_path(&self, _context: &ToolContext, _input: &Value) -> Option<PathBuf> {
        None
    }

    fn execute<'a>(
        &'a self,
        context: &'a ToolContext,
        input: Value,
    ) -> BoxFuture<'a, Result<ToolOutput>> {
        Box::pin(async move {
            validate_input(&input)
                .map_err(|error| neurust_core::error::Error::tool("context_bundle", error))?;
            let fs = context.workspace_fs.as_ref().ok_or_else(|| {
                neurust_core::error::Error::tool(
                    "context_bundle",
                    "workspace capability is unavailable",
                )
            })?;
            let paths = input["paths"].as_array().expect("validated paths array");
            let mut text = String::new();
            let mut sources = Vec::new();
            let mut total = 0usize;
            for value in paths {
                let relative = value.as_str().expect("validated path string");
                let path = WorkspacePath::new(relative).map_err(|error| {
                    neurust_core::error::Error::tool(
                        "context_bundle",
                        format!("invalid path `{relative}`: {error}"),
                    )
                })?;
                let bytes = fs.read_file(&path).map_err(|error| {
                    neurust_core::error::Error::tool(
                        "context_bundle",
                        format!("cannot read `{relative}`: {error}"),
                    )
                })?;
                let remaining = MAX_TOTAL_BYTES.saturating_sub(total);
                let take = bytes.len().min(MAX_FILE_BYTES).min(remaining);
                let content = String::from_utf8_lossy(&bytes[..take]);
                text.push_str(&format!(
                    "\n--- {relative}{} ---\n{content}\n",
                    if take < bytes.len() { " (truncated)" } else { "" }
                ));
                total = total.saturating_add(take);
                sources.push(
                    json!({"path": relative, "bytes": take, "truncated": take < bytes.len()}),
                );
                if total >= MAX_TOTAL_BYTES {
                    break;
                }
            }
            if input.get("include_instructions").and_then(Value::as_bool).unwrap_or(true) {
                let manifest = crate::project_manifest::scan_manifest(&context.workspace_root)
                    .map_err(|error| neurust_core::error::Error::tool("context_bundle", error))?;
                let mut instruction_sources = Vec::new();
                for relative in manifest.instruction_files.iter().take(MAX_FILES) {
                    let remaining = MAX_TOTAL_BYTES.saturating_sub(total);
                    if remaining == 0 {
                        break;
                    }
                    let path = WorkspacePath::new(relative).map_err(|error| {
                        neurust_core::error::Error::tool(
                            "context_bundle",
                            format!("invalid instruction path `{relative}`: {error}"),
                        )
                    })?;
                    let bytes = fs.read_file(&path).map_err(|error| {
                        neurust_core::error::Error::tool(
                            "context_bundle",
                            format!("cannot read instruction `{relative}`: {error}"),
                        )
                    })?;
                    let take = bytes.len().min(MAX_INSTRUCTION_BYTES).min(remaining);
                    let content = String::from_utf8_lossy(&bytes[..take]);
                    text.push_str(&format!(
                        "\n--- instruction:{relative}{} ---\n{content}\n",
                        if take < bytes.len() { " (truncated)" } else { "" }
                    ));
                    instruction_sources.push(json!({
                        "path": relative,
                        "bytes": take,
                        "truncated": take < bytes.len()
                    }));
                }
                sources.extend(instruction_sources);
            }
            if let Some(diagnostics) = input.get("diagnostics").and_then(Value::as_array) {
                text.push_str("\n--- diagnostics ---\n");
                let mut diagnostic_bytes = 0usize;
                for diagnostic in diagnostics {
                    let file =
                        diagnostic.get("file").and_then(Value::as_str).unwrap_or("<unknown>");
                    let line = diagnostic
                        .get("line")
                        .and_then(Value::as_u64)
                        .map_or_else(String::new, |line| format!(":{line}"));
                    let column = diagnostic
                        .get("column")
                        .and_then(Value::as_u64)
                        .map_or_else(String::new, |column| format!(":{column}"));
                    let severity =
                        diagnostic.get("severity").and_then(Value::as_str).unwrap_or("diagnostic");
                    let code = diagnostic
                        .get("code")
                        .and_then(Value::as_str)
                        .map_or_else(String::new, |code| format!(" [{code}]"));
                    let message = diagnostic.get("message").and_then(Value::as_str).unwrap_or("");
                    let line = format!("{severity}{code} {file}{line}{column}: {message}\n");
                    let remaining = MAX_TOTAL_BYTES.saturating_sub(total + diagnostic_bytes);
                    if remaining == 0 {
                        text.push_str("[diagnostics truncated]\n");
                        break;
                    }
                    if line.len() > remaining {
                        text.push_str("[diagnostics truncated]\n");
                        break;
                    }
                    text.push_str(&line);
                    diagnostic_bytes = diagnostic_bytes.saturating_add(line.len());
                }
                total = total.saturating_add(diagnostic_bytes);
            }
            if input.get("include_manifest").and_then(Value::as_bool).unwrap_or(true) {
                let manifest = crate::project_manifest::scan_manifest(&context.workspace_root)
                    .map_err(|error| neurust_core::error::Error::tool("context_bundle", error))?;
                let manifest_text = serde_json::to_string_pretty(&manifest).map_err(|error| {
                    neurust_core::error::Error::tool(
                        "context_bundle",
                        format!("cannot encode project manifest: {error}"),
                    )
                })?;
                let remaining = MAX_TOTAL_BYTES.saturating_sub(total);
                if remaining > 0 {
                    let take = manifest_text.len().min(remaining);
                    let content = String::from_utf8_lossy(&manifest_text.as_bytes()[..take]);
                    text.push_str("\n--- project-manifest.json");
                    if take < manifest_text.len() {
                        text.push_str(" (truncated)");
                    }
                    text.push_str(" ---\n");
                    text.push_str(&content);
                    text.push('\n');
                }
            }
            Ok(ToolOutput {
                text,
                attachments: Vec::new(),
                metadata: json!({
                    "sources": sources,
                    "diagnostic_count": input.get("diagnostics").and_then(Value::as_array).map_or(0, Vec::len),
                    "max_file_bytes": MAX_FILE_BYTES,
                    "max_total_bytes": MAX_TOTAL_BYTES,
                    "max_instruction_bytes": MAX_INSTRUCTION_BYTES
                }),
            })
        })
    }
}

fn validate_input(input: &Value) -> std::result::Result<(), String> {
    let object = input.as_object().ok_or("context bundle input must be an object")?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "paths" | "include_manifest" | "include_instructions" | "diagnostics"
        )
    }) {
        return Err("context bundle input contains an unsupported field".into());
    }
    let paths = input.get("paths").and_then(Value::as_array).ok_or("paths must be an array")?;
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(format!("paths must contain between 1 and {MAX_FILES} entries"));
    }
    for path in paths {
        let path = path.as_str().ok_or("each context path must be a string")?;
        if path.is_empty() || path.len() > 4096 || WorkspacePath::new(path).is_err() {
            return Err(format!("invalid workspace-relative context path `{path}`"));
        }
    }
    if input.get("include_manifest").is_some() && input["include_manifest"].as_bool().is_none() {
        return Err("include_manifest must be boolean".into());
    }
    if input.get("include_instructions").is_some()
        && input["include_instructions"].as_bool().is_none()
    {
        return Err("include_instructions must be boolean".into());
    }
    if let Some(diagnostics) = input.get("diagnostics") {
        let diagnostics = diagnostics.as_array().ok_or("diagnostics must be an array")?;
        if diagnostics.len() > MAX_DIAGNOSTICS {
            return Err(format!("diagnostics cannot contain more than {MAX_DIAGNOSTICS} entries"));
        }
        for diagnostic in diagnostics {
            let object = diagnostic.as_object().ok_or("each diagnostic must be an object")?;
            if object.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "file" | "line" | "column" | "severity" | "code" | "message"
                )
            }) {
                return Err("diagnostic contains an unsupported field".into());
            }
            let message = diagnostic
                .get("message")
                .and_then(Value::as_str)
                .ok_or("each diagnostic requires a message")?;
            if message.is_empty() || message.len() > 4096 {
                return Err("diagnostic messages must be between 1 and 4096 bytes".into());
            }
            for key in ["file", "severity", "code"] {
                if let Some(value) = diagnostic.get(key)
                    && (value.as_str().is_none()
                        || value.as_str().is_some_and(|value| value.len() > 4096))
                {
                    return Err(format!("diagnostic {key} must be a bounded string"));
                }
            }
            for key in ["line", "column"] {
                if let Some(value) = diagnostic.get(key)
                    && value.as_u64().is_none()
                {
                    return Err(format!("diagnostic {key} must be a positive integer"));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_input;
    use serde_json::json;

    #[test]
    fn validates_bounded_relative_paths() {
        assert!(validate_input(&json!({"paths": ["src/lib.rs"]})).is_ok());
        assert!(validate_input(&json!({"paths": ["../secret"]})).is_err());
        assert!(validate_input(&json!({"paths": []})).is_err());
        assert!(
            validate_input(&json!({"paths": ["src/lib.rs"], "include_manifest": "yes"})).is_err()
        );
        assert!(
            validate_input(&json!({
                "paths": ["src/lib.rs"],
                "diagnostics": [{"file": "src/lib.rs", "line": 3, "message": "error"}]
            }))
            .is_ok()
        );
        assert!(
            validate_input(&json!({
                "paths": ["src/lib.rs"],
                "diagnostics": [{"message": ""}]
            }))
            .is_err()
        );
    }
}
