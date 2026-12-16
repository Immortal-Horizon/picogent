use futures_util::future::BoxFuture;
use neurust::error::{Error, Result};
use neurust::tool::worker::{DefaultResourceLimits, WorkerSpec, WorkspaceAccess};
use neurust::tool::{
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
        "Use browser for JavaScript-rendered pages. It supports GET and HEAD only; page resources follow the session's selected browser network scope, and forms are not submitted."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "url": {"type": "string", "description": "HTTP(S) page URL to retrieve."},
                "method": {"type": "string", "enum": ["GET", "HEAD"], "default": "GET"},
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
        input.get("url").and_then(Value::as_str).map(|url| vec![url.to_owned()]).unwrap_or_default()
    }

    fn execute<'a>(
        &'a self,
        _context: &'a ToolContext,
        _input: Value,
    ) -> BoxFuture<'a, Result<ToolOutput>> {
        Box::pin(async { Err(Error::tool("browser", "requires the verified Servo worker route")) })
    }
}
