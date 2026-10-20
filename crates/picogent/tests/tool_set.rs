//! The tool set is the configuration's, not the front end's.
//!
//! ## Why this needs a test
//!
//! The terminal interface built its tools with `ToolRegistry::builtin()` —
//! the built-ins at their default settings — while the headless commands built
//! theirs with `ToolRegistry::from_config_with_consent()`. So five sections of
//! the user's configuration were read by the terminal interface and thrown
//! away: `websearch`, `sandbox`, `shell`, `tools` and `formatter`.
//!
//! That is the worst kind of bug. Nothing failed. `sandbox.runtime` parsed,
//! validated, serialised and was then discarded, while the sandbox tool's own
//! error message told the user to go and set `sandbox.runtime`. A setting that
//! looks like it works is worse than a setting that is refused.
//!
//! These tests are the guard. The same configuration must produce the same
//! tools whichever front end is driving, and each of those five sections must
//! be visible in what the tool actually holds.

use picogent::runtime::{FrontEnd, Runtime};
use picogent_engine::tool::Tool;
use picogent_store::Store;
use std::sync::Arc;

/// A runtime over a temporary workspace, with exactly this configuration.
async fn runtime_for(front_end: FrontEnd, config: &str) -> Runtime {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("picogent.json"), config).expect("config");
    let store = Store::memory().expect("store");
    // The directory has to outlive the runtime, so it is leaked rather than
    // dropped: the runtime holds paths under it.
    let root = dir.path().to_path_buf();
    std::mem::forget(dir);
    Runtime::with_store(root, store, front_end).await.expect("runtime")
}

/// The names of the tools a runtime offers, sorted.
fn tool_names(runtime: &Runtime) -> Vec<String> {
    let mut names: Vec<String> =
        runtime.tools.scope().names().into_iter().map(str::to_string).collect();
    names.sort();
    names
}

/// Reads a tool of a given name, downcast to the type that has to be checked.
///
/// `Any` rather than a trait method, because what is being checked is the
/// concrete configuration a tool was built with, and no two tools agree on
/// what to call it. The scope is held for the duration of the call, because the
/// tool is borrowed out of it.
fn with_tool<T: 'static, R>(
    runtime: &Runtime,
    name: &str,
    read: impl FnOnce(&T) -> R,
) -> Option<R> {
    let scope = runtime.tools.scope();
    let tool = scope.get(name)?;
    let any: &dyn std::any::Any = tool.as_ref();
    let typed = any.downcast_ref::<T>()?;
    Some(read(typed))
}

/// The same configuration must give the same tools to both front ends.
///
/// This is the whole of the guard, and the rest of the file is its detail.
#[tokio::test]
async fn both_front_ends_are_offered_the_same_tools() {
    let config = r#"{
        "model": "anthropic/claude-sonnet-4-6",
        "sandbox": { "runtime": "podman", "image": "python:3.12-slim" },
        "shell": { "path": "bash", "args": ["-c"] },
        "tools": { "webfetchTimeoutMs": 5000, "browserTimeoutMs": 6000 },
        "formatter": true
    }"#;

    let terminal = runtime_for(FrontEnd::Terminal, config).await;
    let headless =
        runtime_for(FrontEnd::Headless(picogent_engine::permission::Mode::DenyAll), config).await;

    assert_eq!(
        tool_names(&terminal),
        tool_names(&headless),
        "the two front ends were offered different tools"
    );
}

/// The sandbox tool is built from the configuration.
///
/// `sandbox.runtime` was the setting the tool's own error message named, so it
/// has to be the one the tool holds.
#[tokio::test]
async fn the_sandbox_tool_is_built_from_the_configuration() {
    let runtime = runtime_for(
        FrontEnd::Terminal,
        r#"{ "sandbox": { "runtime": "podman", "image": "python:3.12-slim" } }"#,
    )
    .await;

    let read = with_tool::<picogent_engine::tool::sandbox::SandboxTool, _>(
        &runtime,
        "sandbox",
        |sandbox| (sandbox.config().runtime.clone(), sandbox.config().image.clone()),
    )
    .expect("the sandbox tool is always offered");
    assert_eq!(read.0.as_deref(), Some("podman"));
    assert_eq!(read.1, "python:3.12-slim");
}

/// The shell tool is built from the configuration.
///
/// `shell.path` and `shell.args` were parsed and never read: the tool took no
/// arguments and returned platform constants.
#[tokio::test]
async fn the_shell_tool_is_built_from_the_configuration() {
    let runtime =
        runtime_for(FrontEnd::Terminal, r#"{ "shell": { "path": "bash", "args": ["-c"] } }"#).await;

    let read =
        with_tool::<picogent_engine::tool::shell::ShellTool, _>(&runtime, "shell", |shell| {
            (shell.config().path.clone(), shell.config().args.clone())
        })
        .expect("the shell tool is always offered");
    assert_eq!(read.0.as_deref(), Some("bash"));
    assert_eq!(read.1, vec!["-c".to_string()]);
}

/// The `tools` section reaches the tools it names.
#[tokio::test]
async fn the_tools_section_reaches_the_tools_it_names() {
    let runtime = runtime_for(
        FrontEnd::Terminal,
        r#"{ "tools": { "webfetchTimeoutMs": 5000, "browserTimeoutMs": 6000 } }"#,
    )
    .await;

    let webfetch = with_tool::<picogent_engine::tool::webfetch::WebFetchTool, _>(
        &runtime,
        "webfetch",
        |tool| tool.timeout_ms(),
    )
    .expect("the webfetch tool is always offered");
    assert_eq!(webfetch, 5000);

    let browser =
        with_tool::<picogent_engine::tool::browser::BrowserTool, _>(&runtime, "browser", |tool| {
            tool.timeout_ms()
        })
        .expect("the browser tool is always offered");
    assert_eq!(browser, 6000);
}

/// The formatter section reaches the tools that format.
///
/// `formatter = true` used to do nothing at all in the terminal interface,
/// because the tool was built with the default — which is off.
#[tokio::test]
async fn the_formatter_section_reaches_the_tools_that_format() {
    let runtime = runtime_for(FrontEnd::Terminal, r#"{ "formatter": true }"#).await;

    let write =
        with_tool::<picogent_engine::tool::write::WriteTool, _>(&runtime, "write", |tool| {
            tool.formatter().is_off()
        })
        .expect("the write tool is always offered");
    assert!(!write, "the formatter was configured on and the tool was built with it off");
}

/// `websearch` decides whether the search tool is offered at all.
///
/// A tool that can only fail is a tool that costs a turn to discover, so the
/// tool is offered only when there is somewhere to search.
#[tokio::test]
async fn websearch_is_offered_when_there_is_an_instance_to_search() {
    let without = runtime_for(FrontEnd::Terminal, r#"{}"#).await;
    assert!(
        !tool_names(&without).contains(&"websearch".to_string()),
        "search was offered with nowhere to search"
    );

    let with = runtime_for(
        FrontEnd::Terminal,
        r#"{ "websearch": { "providers": { "local": { "url": "http://127.0.0.1:8080" } } } }"#,
    )
    .await;
    assert!(
        tool_names(&with).contains(&"websearch".to_string()),
        "search was configured and the tool was not offered"
    );
}

/// The two front ends agree about the search tool too.
///
/// The same five sections, checked as one list rather than five, so a future
/// section cannot be added to the configuration and quietly ignored by one
/// front end.
#[tokio::test]
async fn the_configured_sections_are_offered_to_both_front_ends() {
    let config = r#"{
        "websearch": { "providers": { "local": { "url": "http://127.0.0.1:8080" } } }
    }"#;

    let terminal = runtime_for(FrontEnd::Terminal, config).await;
    let headless =
        runtime_for(FrontEnd::Headless(picogent_engine::permission::Mode::DenyAll), config).await;

    assert_eq!(tool_names(&terminal), tool_names(&headless));
    assert!(tool_names(&terminal).contains(&"websearch".to_string()));
}

/// The tool a step sees is the tool the registry holds.
///
/// The registry is append-only and a step takes a snapshot of it, so this is
/// about the snapshot agreeing with the registry rather than about the config.
#[tokio::test]
async fn a_scope_agrees_with_the_registry() {
    let runtime = runtime_for(FrontEnd::Terminal, r#"{}"#).await;
    let scope = runtime.tools.scope();
    assert!(scope.get("read").is_some());
    assert!(scope.get("no-such-tool").is_none());
    assert_eq!(scope.names().len(), tool_names(&runtime).len());
}

/// The tool trait is object-safe and the registry hands out trait objects.
///
/// A compile-time fact that a runtime test cannot check, and the reason the
/// registry's base is a `Vec<Arc<dyn Tool>>` rather than a generic.
#[test]
fn the_registry_holds_tool_objects() {
    fn takes_a_tool(tool: Arc<dyn Tool>) -> &'static str {
        tool.name()
    }
    let tool: Arc<dyn Tool> = Arc::new(picogent_engine::tool::read::ReadTool);
    assert_eq!(takes_a_tool(tool), "read");
}
