use neurust::tool::ToolOutput;
use neurust::tool::worker::{
    PROTOCOL_VERSION, WorkerFailureKind, WorkerOutcome, WorkerRequest, WorkerResponse,
    WorkspaceAccess, read_request, write_response,
};
use picogent_tools::worker_runtime::WorkerBrokerConnector;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
#[cfg(any(target_os = "linux", windows))]
use std::time::Duration;
use tokio::io::{stdin, stdout};

#[cfg(windows)]
use picogent_browser::{ResourceBroker, ResourceRequest, ResourceResponse};
#[cfg(windows)]
use tokio::runtime::Handle;

const WORKER_ID: &str = "picogent.browser";
const MAX_TOOL_TEXT_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserInput {
    url: String,
    #[serde(default = "default_method")]
    method: String,
    body: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    timeout: Option<u64>,
    max_text_bytes: Option<usize>,
}

fn default_method() -> String {
    "GET".to_owned()
}

/// Runs the one-shot Servo worker over the daemon's bounded worker protocol.
pub async fn run_stdio() -> Result<(), String> {
    let mut input = stdin();
    let request = read_request(&mut input).await?;
    let response = run_request(&request).await;
    let mut output = stdout();
    write_response(&mut output, &request, &response).await
}

async fn run_request(request: &WorkerRequest) -> WorkerResponse {
    let result = run_browser_request(request).await;
    WorkerResponse {
        protocol: PROTOCOL_VERSION,
        execution_id: request.execution_id.clone(),
        fence_generation: request.fence_generation,
        call_id: request.call_id.clone(),
        outcome: match result {
            Ok(output) => WorkerOutcome::Completed { output },
            Err((kind, message)) => WorkerOutcome::Failed { kind, message },
        },
    }
}

async fn run_browser_request(
    request: &WorkerRequest,
) -> Result<ToolOutput, (WorkerFailureKind, String)> {
    if request.tool.id != WORKER_ID {
        return Err((
            WorkerFailureKind::Setup,
            "browser worker received an unknown worker ID".into(),
        ));
    }
    if !request.tool.config.is_null() {
        return Err((
            WorkerFailureKind::Setup,
            "browser worker does not accept configuration".into(),
        ));
    }
    if request.capabilities.workspace != WorkspaceAccess::None {
        return Err((
            WorkerFailureKind::Setup,
            "browser worker must not receive workspace access".into(),
        ));
    }
    if request.capabilities.sandbox_mode == neurust::permission::SandboxMode::Off {
        return Err((WorkerFailureKind::Setup, "browser worker requires an OS sandbox".into()));
    }
    let network_scope = request.capabilities.network_scope.unwrap_or_default();
    let parsed: BrowserInput = serde_json::from_value(request.input.clone()).map_err(|error| {
        (WorkerFailureKind::Setup, format!("browser input is invalid: {error}"))
    })?;
    let timeout_ms = parsed.timeout.unwrap_or(30_000.min(request.capabilities.timeout_ms));
    if timeout_ms < 1_000 || timeout_ms > request.capabilities.timeout_ms {
        return Err((
            WorkerFailureKind::Setup,
            "browser timeout exceeds the admitted worker limit".into(),
        ));
    }
    let max_text_bytes = parsed.max_text_bytes.unwrap_or(MAX_TOOL_TEXT_BYTES);
    if !(1..=MAX_TOOL_TEXT_BYTES).contains(&max_text_bytes) {
        return Err((
            WorkerFailureKind::Setup,
            format!("max_text_bytes must be between 1 and {MAX_TOOL_TEXT_BYTES}"),
        ));
    }
    let browser_request = picogent_browser::BrowserRequest {
        url: parsed.url,
        method: parsed.method.clone(),
        body: parsed.body.clone(),
        timeout_ms,
        max_text_bytes,
    };
    browser_request.validate().map_err(|error| (WorkerFailureKind::Setup, error))?;

    if parsed.method != "GET" || parsed.body.is_some() || !parsed.headers.is_empty() {
        if parsed.headers.len() > 64 {
            return Err((WorkerFailureKind::Setup, "too many browser request headers".into()));
        }
        let raw = ResourceRequest {
            url: browser_request.url.clone(),
            method: parsed.method,
            headers: parsed.headers.into_iter().collect(),
            body: browser_request.body.unwrap_or_default().into_bytes(),
            redirect_index: 0,
        };
        let response = {
            #[cfg(target_os = "linux")]
            {
                raw_request_linux(
                    raw,
                    network_scope,
                    &request.execution_id,
                    request.fence_generation,
                    timeout_ms,
                )
                .await?
            }
            #[cfg(windows)]
            {
                raw_request_windows(
                    raw,
                    network_scope,
                    &request.execution_id,
                    request.fence_generation,
                    timeout_ms,
                )
                .await?
            }
            #[cfg(not(any(target_os = "linux", windows)))]
            {
                let _ = (raw, network_scope, timeout_ms);
                return Err((
                    WorkerFailureKind::Setup,
                    "raw browser requests are unavailable on this platform".into(),
                ));
            }
        };
        let mut body = String::from_utf8_lossy(&response.body).into_owned();
        truncate_utf8(&mut body, max_text_bytes);
        return Ok(ToolOutput {
            text: format!(
                "URL: {}\nHTTP method: {}\nHTTP status: {}\n\n{}",
                browser_request.url, browser_request.method, response.status, body
            ),
            attachments: Vec::new(),
            metadata: json!({
                "url": browser_request.url,
                "method": browser_request.method,
                "status": response.status,
            }),
        });
    }

    #[cfg(target_os = "linux")]
    let snapshot = match network_scope {
        neurust::permission::NetworkScope::BrokeredDestinations => {
            retrieve_with_linux_broker(
                browser_request,
                &request.execution_id,
                request.fence_generation,
                timeout_ms,
            )
            .await?
        }
        scope @ (neurust::permission::NetworkScope::DirectPublic
        | neurust::permission::NetworkScope::PrivateOnly
        | neurust::permission::NetworkScope::Unrestricted) => {
            retrieve_with_linux_direct(browser_request, scope, timeout_ms).await?
        }
    };
    #[cfg(windows)]
    let snapshot = retrieve_with_windows_scope(
        browser_request,
        network_scope,
        &request.execution_id,
        request.fence_generation,
        timeout_ms,
    )
    .await?;
    #[cfg(not(any(target_os = "linux", windows)))]
    let snapshot = {
        let _ = (browser_request, network_scope, timeout_ms);
        return Err((
            WorkerFailureKind::Setup,
            "the browser worker has no verified sandbox backend on this platform".into(),
        ));
    };

    let title = strip_controls(&snapshot.title);
    let text = strip_controls(&snapshot.text);
    let output_text = if title.is_empty() {
        format!(
            "URL: {}\nFinal URL: {}\nHTTP status: {}\n\n{text}",
            snapshot.requested_url, snapshot.final_url, snapshot.status
        )
    } else {
        format!(
            "URL: {}\nFinal URL: {}\nHTTP status: {}\nTitle: {}\n\n{text}",
            snapshot.requested_url, snapshot.final_url, snapshot.status, title
        )
    };
    Ok(ToolOutput {
        text: output_text,
        attachments: Vec::new(),
        metadata: json!({
            "requested_url": snapshot.requested_url,
            "final_url": snapshot.final_url,
            "status": snapshot.status,
            "title": title,
            "resource_count": snapshot.resource_count,
        }),
    })
}

#[cfg(target_os = "linux")]
async fn retrieve_with_linux_broker(
    request: picogent_browser::BrowserRequest,
    execution_id: &str,
    fence_generation: u64,
    timeout_ms: u64,
) -> Result<picogent_browser::PageSnapshot, (WorkerFailureKind, String)> {
    let host = picogent_engine::LinuxWorkerRuntimeHost;
    picogent_tools::worker_runtime::WorkerRuntimeHost::prepare_broker_network(&host)
        .map_err(|error| (WorkerFailureKind::Setup, error))?;
    let connector: Arc<dyn WorkerBrokerConnector> =
        Arc::new(picogent_engine::PicogentWorkerBrokerConnector);
    let connector_for_proxy = Arc::clone(&connector);
    let proxy = neurust::tool::worker::start_socks5_proxy(
        execution_id.to_owned(),
        fence_generation,
        move || {
            let connector = Arc::clone(&connector_for_proxy);
            async move { connector.connect().await }
        },
    )
    .await
    .map_err(|error| (WorkerFailureKind::Setup, error))?;
    let address = proxy.address();
    let timeout = Duration::from_millis(timeout_ms);
    let retrieved = tokio::task::spawn_blocking(move || {
        let broker = picogent_browser::ProxyResourceBroker::new(address, timeout)?;
        picogent_browser::retrieve_with_servo(request, broker)
    })
    .await
    .map_err(|error| (WorkerFailureKind::Tool, error.to_string()))?;
    proxy.shutdown().await;
    retrieved.map_err(|error| (WorkerFailureKind::Tool, error))
}

#[cfg(target_os = "linux")]
async fn retrieve_with_linux_direct(
    request: picogent_browser::BrowserRequest,
    scope: neurust::permission::NetworkScope,
    timeout_ms: u64,
) -> Result<picogent_browser::PageSnapshot, (WorkerFailureKind, String)> {
    let scope = match scope {
        neurust::permission::NetworkScope::DirectPublic => {
            picogent_browser::NetworkScope::DirectPublic
        }
        neurust::permission::NetworkScope::PrivateOnly => {
            picogent_browser::NetworkScope::PrivateOnly
        }
        neurust::permission::NetworkScope::Unrestricted => {
            picogent_browser::NetworkScope::Unrestricted
        }
        neurust::permission::NetworkScope::BrokeredDestinations => unreachable!(),
    };
    tokio::task::spawn_blocking(move || {
        let broker =
            picogent_browser::DirectResourceBroker::new(scope, Duration::from_millis(timeout_ms))?;
        picogent_browser::retrieve_with_servo(request, broker)
    })
    .await
    .map_err(|error| (WorkerFailureKind::Tool, error.to_string()))?
    .map_err(|error| (WorkerFailureKind::Tool, error))
}

#[cfg(windows)]
async fn retrieve_with_inherited_broker(
    request: picogent_browser::BrowserRequest,
    execution_id: &str,
    fence_generation: u64,
    timeout_ms: u64,
) -> Result<picogent_browser::PageSnapshot, (WorkerFailureKind, String)> {
    let connector: Arc<dyn WorkerBrokerConnector> =
        Arc::new(picogent_engine::PicogentWorkerBrokerConnector);
    let egress = picogent_tools::worker_http::WorkerHttpEgress::new(
        connector,
        execution_id.to_owned(),
        fence_generation,
    );
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| format!("cannot start inherited egress runtime: {error}"))?;
        let broker =
            InheritedPipeResourceBroker { egress, runtime: runtime.handle().clone(), timeout_ms };
        picogent_browser::retrieve_with_servo(request, broker)
    })
    .await
    .map_err(|error| (WorkerFailureKind::Tool, error.to_string()))?
    .map_err(|error| (WorkerFailureKind::Tool, error))
}

#[cfg(target_os = "linux")]
async fn raw_request_linux(
    request: ResourceRequest,
    scope: neurust::permission::NetworkScope,
    execution_id: &str,
    fence_generation: u64,
    timeout_ms: u64,
) -> Result<ResourceResponse, (WorkerFailureKind, String)> {
    if scope == neurust::permission::NetworkScope::BrokeredDestinations {
        let host = picogent_engine::LinuxWorkerRuntimeHost;
        picogent_tools::worker_runtime::WorkerRuntimeHost::prepare_broker_network(&host)
            .map_err(|error| (WorkerFailureKind::Setup, error))?;
        let connector: Arc<dyn WorkerBrokerConnector> =
            Arc::new(picogent_engine::PicogentWorkerBrokerConnector);
        let connector_for_proxy = Arc::clone(&connector);
        let proxy = neurust::tool::worker::start_socks5_proxy(
            execution_id.to_owned(),
            fence_generation,
            move || {
                let connector = Arc::clone(&connector_for_proxy);
                async move { connector.connect().await }
            },
        )
        .await
        .map_err(|error| (WorkerFailureKind::Setup, error))?;
        let address = proxy.address();
        let result = tokio::task::spawn_blocking(move || {
            let mut broker = picogent_browser::ProxyResourceBroker::new(
                address,
                Duration::from_millis(timeout_ms),
            )?;
            picogent_browser::request_raw(request, &mut broker)
        })
        .await
        .map_err(|error| (WorkerFailureKind::Tool, error.to_string()))?;
        proxy.shutdown().await;
        return result.map_err(|error| (WorkerFailureKind::Tool, error));
    }
    let scope = match scope {
        neurust::permission::NetworkScope::DirectPublic => {
            picogent_browser::NetworkScope::DirectPublic
        }
        neurust::permission::NetworkScope::PrivateOnly => {
            picogent_browser::NetworkScope::PrivateOnly
        }
        neurust::permission::NetworkScope::Unrestricted => {
            picogent_browser::NetworkScope::Unrestricted
        }
        neurust::permission::NetworkScope::BrokeredDestinations => unreachable!(),
    };
    tokio::task::spawn_blocking(move || {
        let mut broker =
            picogent_browser::DirectResourceBroker::new(scope, Duration::from_millis(timeout_ms))?;
        picogent_browser::request_raw(request, &mut broker)
    })
    .await
    .map_err(|error| (WorkerFailureKind::Tool, error.to_string()))?
    .map_err(|error| (WorkerFailureKind::Tool, error))
}

#[cfg(windows)]
async fn retrieve_with_windows_scope(
    request: picogent_browser::BrowserRequest,
    scope: neurust::permission::NetworkScope,
    execution_id: &str,
    fence_generation: u64,
    timeout_ms: u64,
) -> Result<picogent_browser::PageSnapshot, (WorkerFailureKind, String)> {
    if scope == neurust::permission::NetworkScope::BrokeredDestinations {
        return retrieve_with_inherited_broker(request, execution_id, fence_generation, timeout_ms)
            .await;
    }
    let scope = match scope {
        neurust::permission::NetworkScope::DirectPublic => {
            picogent_browser::NetworkScope::DirectPublic
        }
        neurust::permission::NetworkScope::PrivateOnly => {
            picogent_browser::NetworkScope::PrivateOnly
        }
        neurust::permission::NetworkScope::Unrestricted => {
            picogent_browser::NetworkScope::Unrestricted
        }
        neurust::permission::NetworkScope::BrokeredDestinations => unreachable!(),
    };
    tokio::task::spawn_blocking(move || {
        let broker =
            picogent_browser::DirectResourceBroker::new(scope, Duration::from_millis(timeout_ms))?;
        picogent_browser::retrieve_with_servo(request, broker)
    })
    .await
    .map_err(|error| (WorkerFailureKind::Tool, error.to_string()))?
    .map_err(|error| (WorkerFailureKind::Tool, error))
}

#[cfg(windows)]
async fn raw_request_windows(
    request: ResourceRequest,
    scope: neurust::permission::NetworkScope,
    execution_id: &str,
    fence_generation: u64,
    timeout_ms: u64,
) -> Result<ResourceResponse, (WorkerFailureKind, String)> {
    if scope == neurust::permission::NetworkScope::BrokeredDestinations {
        let connector: Arc<dyn WorkerBrokerConnector> =
            Arc::new(picogent_engine::PicogentWorkerBrokerConnector);
        let egress = picogent_tools::worker_http::WorkerHttpEgress::new(
            connector,
            execution_id.to_owned(),
            fence_generation,
        );
        return tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .map_err(|error| format!("cannot start inherited egress runtime: {error}"))?;
            let mut broker = InheritedPipeResourceBroker {
                egress,
                runtime: runtime.handle().clone(),
                timeout_ms,
            };
            picogent_browser::request_raw(request, &mut broker)
        })
        .await
        .map_err(|error| (WorkerFailureKind::Tool, error.to_string()))?
        .map_err(|error| (WorkerFailureKind::Tool, error));
    }
    let scope = match scope {
        neurust::permission::NetworkScope::DirectPublic => {
            picogent_browser::NetworkScope::DirectPublic
        }
        neurust::permission::NetworkScope::PrivateOnly => {
            picogent_browser::NetworkScope::PrivateOnly
        }
        neurust::permission::NetworkScope::Unrestricted => {
            picogent_browser::NetworkScope::Unrestricted
        }
        neurust::permission::NetworkScope::BrokeredDestinations => unreachable!(),
    };
    tokio::task::spawn_blocking(move || {
        let mut broker =
            picogent_browser::DirectResourceBroker::new(scope, Duration::from_millis(timeout_ms))?;
        picogent_browser::request_raw(request, &mut broker)
    })
    .await
    .map_err(|error| (WorkerFailureKind::Tool, error.to_string()))?
    .map_err(|error| (WorkerFailureKind::Tool, error))
}

#[cfg(windows)]
struct InheritedPipeResourceBroker {
    egress: picogent_tools::worker_http::WorkerHttpEgress,
    runtime: Handle,
    timeout_ms: u64,
}

#[cfg(windows)]
impl ResourceBroker for InheritedPipeResourceBroker {
    fn fetch(&mut self, request: ResourceRequest) -> Result<ResourceResponse, String> {
        request.validate()?;
        let response = self.runtime.block_on(picogent_tools::worker_http::worker_http_resource(
            &self.egress,
            &request.url,
            &request.method,
            &request.headers,
            &request.body,
            self.timeout_ms,
            picogent_browser::MAX_RESPONSE_BYTES,
        ))?;
        let response = ResourceResponse {
            status: response.status,
            headers: response.headers,
            body: response.body,
        };
        response.validate(&request.method)?;
        Ok(response)
    }
}

fn strip_controls(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect()
}

fn truncate_utf8(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}
