use futures_util::future::BoxFuture;
use neurust_core::error::{Error, Result};
use neurust_core::tool::worker::{DefaultResourceLimits, WorkerSpec, WorkspaceAccess};
use neurust_core::tool::{
    EgressPolicyScope, NetworkAccess, Tool, ToolContext, ToolOutput, object_schema,
};
use serde_json::{Value, json};

pub const WORKER_ID: &str = "picogent.browser";
const MAX_TOOL_TEXT_BYTES: usize = 1024 * 1024;

pub struct BrowserTool;

impl Tool for BrowserTool {
    fn name(&self) -> &'static str {
        "browser"
    }

    fn description(&self) -> &'static str {
        "Retrieve one web page with Servo and return its title and readable text."
    }

    fn guidance(&self) -> &'static str {
        "Use browser for JavaScript-rendered GET/HEAD pages, or send one bounded raw HTTP request with any method. Raw requests do not render pages or follow redirects."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "url": {"type": "string", "description": "HTTP(S) page URL to retrieve."},
                "method": {"type": "string", "pattern": "^[!#$%&'*+.^_`|~0-9A-Za-z-]{1,32}$", "default": "GET"},
                "body": {"type": "string", "maxLength": 1048576, "description": "Optional UTF-8 request body. Supplying a body uses raw HTTP mode."},
                "headers": {"type": "object", "maxProperties": 64, "additionalProperties": {"type": "string", "maxLength": 16384}},
                "timeout": {"type": "integer", "minimum": 1000, "maximum": 120000, "default": 30000},
                "max_text_bytes": {"type": "integer", "minimum": 1, "maximum": MAX_TOOL_TEXT_BYTES, "default": MAX_TOOL_TEXT_BYTES}
            }),
            &["url"],
        )
    }

    fn worker_spec(&self) -> Option<WorkerSpec> {
        Some(
            WorkerSpec::new(
                WORKER_ID,
                Value::Null,
                WorkspaceAccess::None,
                DefaultResourceLimits {
                    memory_bytes: 1024 * 1024 * 1024,
                    process_count: 1,
                    output_bytes: 3 * 1024 * 1024,
                },
                30_000,
                120_000,
            )
            .with_sandbox_capability("browser"),
        )
    }

    fn network_access(&self, _context: &ToolContext, _input: &Value) -> NetworkAccess {
        NetworkAccess::Unrestricted
    }

    fn egress_policy_scope(&self) -> EgressPolicyScope {
        EgressPolicyScope::BrokerAllowlist
    }

    fn permission_resources(&self, _context: &ToolContext, input: &Value) -> Vec<String> {
        input.get("url").and_then(Value::as_str).map(str::to_owned).into_iter().collect()
    }

    fn execute<'a>(
        &'a self,
        _context: &'a ToolContext,
        _input: Value,
    ) -> BoxFuture<'a, Result<ToolOutput>> {
        Box::pin(async { Err(Error::tool("browser", "requires the verified Servo worker route")) })
    }
}
