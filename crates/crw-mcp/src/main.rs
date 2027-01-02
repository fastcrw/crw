//! MCP (Model Context Protocol) server for the CRW web scraper.
//!
//! Supports two modes:
//!
//! - **Embedded (default)** — Self-contained scraping engine. No external server needed.
//! - **Proxy** — Forwards tool calls to a remote CRW server over HTTP.
//!
//! Mode selection: a truthy `CRW_LOCAL` forces embedded mode, whatever else is
//! configured. Otherwise proxy mode is used when an API URL resolves from
//! `--api-url`, `CRW_API_URL`, `CRW_CLIENT__API_URL` or `client.api_url` in the
//! config file; failing that, embedded mode (requires the `embedded` feature,
//! on by default).
//!
//! # Tools
//!
//! - `crw_scrape` — scrape a single URL
//! - `crw_crawl` — start an async BFS crawl
//! - `crw_check_crawl_status` — poll crawl job status
//! - `crw_map` — discover URLs on a website
//! - `crw_search` — web search (embedded: only when a search backend is configured; proxy: forwards to the remote API)
//! - `crw_extract` — start an async multi-URL structured extraction job
//! - `crw_check_extract_status` — poll extract job status
//! - `crw_cancel_extract` — idempotently cancel an extract job
//! - `crw_parse_file` — parse a local PDF (base64) to markdown
//! - `crw_find_data` / `crw_get_data` (proxy mode only): find and call structured
//!   data sources; some run on this machine with the user's own key
//!
//! # Usage
//!
//! ```bash
//! # Embedded mode (default — no server needed)
//! crw-mcp
//!
//! # Proxy mode — connect to a remote server
//! crw-mcp --api-url https://api.fastcrw.com --api-key crw_live_xxx
//!
//! # Store your own key for a data source that runs on this machine
//! crw-mcp connectors set-key <provider>
//! ```

mod teardown;

use clap::Parser;
use crw_core::mcp::{
    JsonRpcRequest, JsonRpcResponse, ProtocolResult, handle_protocol_method, tool_result_response,
};
use serde_json::{Value, json};
use teardown::{CmdError, finish, install_signal_teardown};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[cfg(feature = "embedded")]
use crw_renderer::browser;

const SERVER_NAME: &str = "crw-mcp";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

// --- CLI ---

#[derive(Parser)]
#[command(
    name = "crw-mcp",
    version,
    about = "MCP server for the CRW web scraper"
)]
struct Cli {
    /// Remote CRW server URL. Enables proxy mode.
    /// Without this flag, runs in embedded mode (self-contained).
    /// A truthy `CRW_LOCAL` overrides this and forces embedded mode.
    #[arg(long, env = "CRW_API_URL", global = true)]
    api_url: Option<String>,

    /// API key for remote server authentication.
    #[arg(long, env = "CRW_API_KEY", global = true)]
    api_key: Option<String>,

    /// Config file path, overriding config.local.toml. Read in both modes:
    /// proxy mode uses its `client.*` and `[mcp]` keys too.
    #[arg(long, env = "CRW_CONFIG")]
    config: Option<String>,

    /// Hide credit-billing fields (`creditCost`/`creditsUsed`) from tool
    /// responses. Saves context tokens for self-hosted deployments, where
    /// credits are unused bookkeeping. Equivalent to setting `[mcp]`
    /// `hide_credits = true` in the config file, which works in both modes;
    /// this flag is the one-off override. In proxy mode the strip runs
    /// client-side, since a remote's REST body is not shaped by local config.
    #[arg(long, env = "CRW_MCP__HIDE_CREDITS")]
    hide_credits: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Data sources that run on this machine: list them, store your own keys
    Connectors(crw_core::connectors::cli::ConnectorsArgs),
}

// --- Backend ---

enum Backend {
    Proxy {
        client: reqwest::Client,
        base_url: String,
        api_key: Option<String>,
        hide_credits: bool,
        /// `[mcp] default_max_length` from the local config: bounds run
        /// client-side in proxy mode, like the credit strip.
        default_max_length: usize,
        /// State for `crw_find_data` / `crw_get_data` (manifest, pacing).
        data: Box<crw_core::connectors::DataToolContext>,
        /// Whether the API serves data sources at all (see
        /// [`data_tools_available`]); off, the two data tools are not listed.
        data_tools: bool,
    },
    #[cfg(feature = "embedded")]
    Embedded { state: crw_server::state::AppState },
}

impl Backend {
    async fn call_tool(&self, tool_name: &str, args: Value) -> Result<Value, String> {
        // Before either backend: the proxy would otherwise forward the field
        // to a server that may sign.
        crw_core::mcp::refuse_web_bot_auth(&args)?;
        match self {
            Backend::Proxy { data, .. } if crw_core::connectors::is_data_tool(tool_name) => {
                crw_core::connectors::call_data_tool(tool_name, args, data).await
            }
            Backend::Proxy {
                client,
                base_url,
                api_key,
                ..
            } => proxy_call_tool(client, base_url, api_key, tool_name, args).await,
            #[cfg(feature = "embedded")]
            Backend::Embedded { state } => {
                crw_server::routes::mcp::call_tool(state, tool_name, args).await
            }
        }
    }

    fn is_proxy(&self) -> bool {
        matches!(self, Backend::Proxy { .. })
    }

    /// Whether `crw_find_data` / `crw_get_data` should be advertised.
    fn data_tools_listed(&self) -> bool {
        match self {
            Backend::Proxy { data_tools, .. } => *data_tools,
            #[cfg(feature = "embedded")]
            Backend::Embedded { .. } => false,
        }
    }

    /// Whether `crw_search` should be advertised. Proxy: yes (the remote decides).
    /// Embedded: only if a SearXNG backend is configured, so a no-backend install
    /// doesn't advertise a tool that only returns `search_disabled`.
    fn search_available(&self) -> bool {
        match self {
            Backend::Proxy { .. } => true,
            #[cfg(feature = "embedded")]
            Backend::Embedded { state } => state.searxng.is_some(),
        }
    }

    /// The cap for a call with no `maxLength` (`[mcp] default_max_length`).
    fn default_max_length(&self) -> usize {
        match self {
            Backend::Proxy {
                default_max_length, ..
            } => *default_max_length,
            #[cfg(feature = "embedded")]
            Backend::Embedded { state } => state.config.mcp.default_max_length,
        }
    }

    /// Defaults stated in the `tools/list` descriptions: `[mcp]
    /// default_max_length` and the `[crawler]` crawl defaults. Proxy mode
    /// cannot know the remote's crawler settings, so it states the built-in
    /// crawl defaults (the remote enforces its own when a field is omitted).
    fn tool_defaults(&self) -> crw_core::mcp::ToolDefaults {
        match self {
            Backend::Proxy {
                default_max_length, ..
            } => crw_core::mcp::ToolDefaults::from(*default_max_length),
            #[cfg(feature = "embedded")]
            Backend::Embedded { state } => crw_core::mcp::ToolDefaults {
                default_max_length: state.config.mcp.default_max_length,
                crawl_max_depth: state.config.crawler.default_max_depth,
                crawl_max_pages: state.config.crawler.default_max_pages,
            },
        }
    }

    /// Whether the extract tools should be advertised. Proxy: yes (the remote
    /// decides). Embedded: unless `[mcp] hide_extract_without_llm` hides them.
    fn extract_available(&self) -> bool {
        match self {
            Backend::Proxy { .. } => true,
            #[cfg(feature = "embedded")]
            Backend::Embedded { state } => state.config.mcp_extract_available(),
        }
    }

    /// Whether to strip credit fields at this dispatch layer. Proxy mode only:
    /// the embedded backend strips inside `call_tool` (driven by server
    /// config), and re-stripping here would be a wasted no-op walk.
    fn hide_credits(&self) -> bool {
        match self {
            Backend::Proxy { hide_credits, .. } => *hide_credits,
            #[cfg(feature = "embedded")]
            Backend::Embedded { .. } => false,
        }
    }

    async fn handle_request(&self, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
        // Handle common protocol methods via shared logic.
        match handle_protocol_method(
            SERVER_NAME,
            SERVER_VERSION,
            &req,
            self.is_proxy(),
            self.search_available(),
            self.extract_available(),
            self.tool_defaults(),
        ) {
            ProtocolResult::Response(mut resp) => {
                if !self.data_tools_listed() {
                    hide_data_tools(&req.method, &mut resp);
                }
                return Some(resp);
            }
            ProtocolResult::Notification => return None,
            ProtocolResult::NotHandled => {}
        }

        // Only remaining method: tools/call
        match req.method.as_str() {
            "tools/call" => {
                let id = req.id.unwrap_or(Value::Null);
                let tool_name = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                // Unknown tool name → JSON-RPC -32602 (not an isError result).
                if !crw_core::mcp::is_known_tool(tool_name, self.is_proxy())
                    || (!self.data_tools_listed() && crw_core::connectors::is_data_tool(tool_name))
                {
                    return Some(JsonRpcResponse::error(
                        id,
                        -32602,
                        format!("unknown tool: {tool_name}"),
                    ));
                }

                let arguments = req.params.get("arguments").cloned().unwrap_or(json!({}));

                // Bound the result at the MCP layer before it reaches context.
                // Works for both embedded and proxy backends.
                let hide_credits = self.hide_credits();
                let default_max_length = self.default_max_length();
                let result = self.call_tool(tool_name, arguments.clone()).await.map(|v| {
                    let mut v =
                        crw_core::mcp::apply_bounds(tool_name, &arguments, default_max_length, v);
                    if hide_credits {
                        crw_core::mcp::strip_tool_credit_fields(tool_name, &mut v);
                    }
                    v
                });
                Some(tool_result_response(id, tool_name, result))
            }

            _ => {
                if let Some(id) = req.id {
                    Some(JsonRpcResponse::error(
                        id,
                        -32601,
                        format!("method not found: {}", req.method),
                    ))
                } else {
                    None
                }
            }
        }
    }
}

/// The client for every call to the API. Per-request timeouts are applied in
/// `proxy_call_tool`: a global one here would cap long endpoints like /map.
fn proxy_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("crw-mcp/", env!("CARGO_PKG_VERSION")))
        .redirect(crw_core::url_safety::safe_redirect_policy())
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("reqwest client build failed")
}

/// Whether the API serves data sources. A crw server built from source has no
/// `/v1/data` routes, so a proxy to it would list `crw_find_data` and
/// `crw_get_data` and answer every call with `data_sources_unavailable`. Only
/// a 404 for the manifest hides them: an API that is down, slow or asking for
/// a key keeps them, as before.
async fn data_tools_available(client: &reqwest::Client, api_url: &str) -> bool {
    let url = format!("{}/v1/data/manifest", api_url.trim_end_matches('/'));
    match client
        .get(&url)
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await
    {
        Ok(resp) => resp.status() != reqwest::StatusCode::NOT_FOUND,
        Err(_) => true,
    }
}

/// Take the data tools out of a `tools/list` answer and their sentence out of
/// an `initialize` answer.
fn hide_data_tools(method: &str, resp: &mut JsonRpcResponse) {
    let Some(result) = resp.result.as_mut() else {
        return;
    };
    match method {
        "tools/list" => {
            if let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) {
                tools.retain(|t| {
                    !t["name"]
                        .as_str()
                        .is_some_and(crw_core::connectors::is_data_tool)
                });
            }
        }
        "initialize" => {
            if let Some(text) = result.get("instructions").and_then(Value::as_str) {
                let kept = text
                    .strip_suffix(crw_core::mcp::DATA_TOOLS_INSTRUCTION)
                    .map(str::trim_end)
                    .unwrap_or(text)
                    .to_string();
                result["instructions"] = Value::String(kept);
            }
        }
        _ => {}
    }
}

// --- Proxy mode HTTP dispatch ---

// Per-endpoint timeouts. /map and /crawl can take longer because the engine
// fetches sitemaps and discovers links across many pages; scrape/search are
// single-page and capped lower. status is a cheap polling GET.
//
// Keep these aligned with crw-saas/src/lib/crw-client.ts so a saas-fronted
// MCP doesn't trip its own client before the upstream responds.
const TIMEOUT_SCRAPE: std::time::Duration = std::time::Duration::from_secs(120);
const TIMEOUT_CRAWL_KICKOFF: std::time::Duration = std::time::Duration::from_secs(120);
const TIMEOUT_CRAWL_STATUS: std::time::Duration = std::time::Duration::from_secs(30);
const TIMEOUT_MAP: std::time::Duration = std::time::Duration::from_secs(180);
const TIMEOUT_SEARCH: std::time::Duration = std::time::Duration::from_secs(120);

async fn proxy_call_tool(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &Option<String>,
    tool_name: &str,
    args: Value,
) -> Result<Value, String> {
    // Strip MCP-only control args (maxLength, crw_map's limit) so a strict upstream
    // doesn't reject unknown body fields; bounds are applied locally to the response
    // by apply_bounds in the dispatch layer.
    let args = crw_core::mcp::strip_mcp_only_args(tool_name, args);

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("content-type", "application/json".parse().unwrap());
    if let Some(key) = api_key {
        headers.insert(
            "authorization",
            format!("Bearer {key}")
                .parse()
                .map_err(|e| format!("invalid api key: {e}"))?,
        );
    }

    match tool_name {
        "crw_scrape" => {
            let resp = client
                .post(format!("{base_url}/v1/scrape"))
                .headers(headers)
                .timeout(TIMEOUT_SCRAPE)
                .json(&args)
                .send()
                .await
                .map_err(|e| {
                    format!(
                        "HTTP request failed: {}",
                        crw_core::error::reqwest_message(e)
                    )
                })?;
            let parsed = parse_response(resp).await?;
            // Only a scrape's failure envelope means "there is nothing to
            // return". The other tools' 200 bodies (a failed crawl's or
            // extract's status, with its per-URL results) are data.
            match failed_envelope(&parsed) {
                Some(reason) => Err(reason),
                None => Ok(parsed),
            }
        }
        "crw_crawl" => {
            let resp = client
                .post(format!("{base_url}/v1/crawl"))
                .headers(headers)
                .timeout(TIMEOUT_CRAWL_KICKOFF)
                .json(&args)
                .send()
                .await
                .map_err(|e| {
                    format!(
                        "HTTP request failed: {}",
                        crw_core::error::reqwest_message(e)
                    )
                })?;
            parse_response(resp).await
        }
        "crw_check_crawl_status" => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or("missing required parameter: id")?;
            let resp = client
                .get(format!("{base_url}/v1/crawl/{id}"))
                .headers(headers)
                .timeout(TIMEOUT_CRAWL_STATUS)
                .send()
                .await
                .map_err(|e| {
                    format!(
                        "HTTP request failed: {}",
                        crw_core::error::reqwest_message(e)
                    )
                })?;
            parse_response(resp).await
        }
        "crw_map" => {
            let resp = client
                .post(format!("{base_url}/v1/map"))
                .headers(headers)
                .timeout(TIMEOUT_MAP)
                .json(&args)
                .send()
                .await
                .map_err(|e| {
                    format!(
                        "HTTP request failed: {}",
                        crw_core::error::reqwest_message(e)
                    )
                })?;
            parse_response(resp).await
        }
        "crw_search" => {
            let resp = client
                .post(format!("{base_url}/v1/search"))
                .headers(headers)
                .timeout(TIMEOUT_SEARCH)
                .json(&args)
                .send()
                .await
                .map_err(|e| {
                    format!(
                        "HTTP request failed: {}",
                        crw_core::error::reqwest_message(e)
                    )
                })?;
            parse_response(resp).await
        }
        "crw_extract" => {
            let mut headers = headers;
            headers.insert("prefer", "respond-async".parse().unwrap());
            let resp = client
                .post(format!("{base_url}/v1/extract"))
                .headers(headers)
                .timeout(TIMEOUT_CRAWL_KICKOFF)
                .json(&args)
                .send()
                .await
                .map_err(|e| {
                    format!(
                        "HTTP request failed: {}",
                        crw_core::error::reqwest_message(e)
                    )
                })?;
            parse_response(resp).await
        }
        "crw_check_extract_status" => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or("missing required parameter: id")?;
            let resp = client
                .get(format!("{base_url}/v1/extract/{id}"))
                .headers(headers)
                .timeout(TIMEOUT_CRAWL_STATUS)
                .send()
                .await
                .map_err(|e| {
                    format!(
                        "HTTP request failed: {}",
                        crw_core::error::reqwest_message(e)
                    )
                })?;
            parse_response(resp).await
        }
        "crw_cancel_extract" => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or("missing required parameter: id")?;
            let resp = client
                .delete(format!("{base_url}/v1/extract/{id}"))
                .headers(headers)
                .timeout(TIMEOUT_CRAWL_STATUS)
                .send()
                .await
                .map_err(|e| {
                    format!(
                        "HTTP request failed: {}",
                        crw_core::error::reqwest_message(e)
                    )
                })?;
            parse_response(resp).await
        }
        "crw_parse_file" => {
            use base64::Engine;
            let b64 = args
                .get("contentBase64")
                .and_then(|v| v.as_str())
                .ok_or("missing required parameter: contentBase64")?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|e| format!("invalid base64 in contentBase64: {e}"))?;
            let filename = args
                .get("filename")
                .and_then(|v| v.as_str())
                .unwrap_or("document")
                .to_string();
            // Forward the remaining fields (formats/jsonSchema/parsers/…) as the
            // multipart `options` JSON.
            let mut options = args.clone();
            if let Some(obj) = options.as_object_mut() {
                obj.remove("contentBase64");
                obj.remove("filename");
            }
            let part = reqwest::multipart::Part::bytes(bytes)
                .file_name(filename)
                .mime_str("application/octet-stream")
                .map_err(|e| format!("invalid part: {e}"))?;
            let form = reqwest::multipart::Form::new()
                .part("file", part)
                .text("options", options.to_string());
            // Multipart sets its own content-type/boundary — use auth-only headers.
            let mut mp_headers = reqwest::header::HeaderMap::new();
            if let Some(key) = api_key {
                mp_headers.insert(
                    "authorization",
                    format!("Bearer {key}")
                        .parse()
                        .map_err(|e| format!("invalid api key: {e}"))?,
                );
            }
            let resp = client
                .post(format!("{base_url}/v2/parse"))
                .headers(mp_headers)
                .timeout(TIMEOUT_SCRAPE)
                .multipart(form)
                .send()
                .await
                .map_err(|e| {
                    format!(
                        "HTTP request failed: {}",
                        crw_core::error::reqwest_message(e)
                    )
                })?;
            parse_response(resp).await
        }
        _ => Err(format!("unknown tool: {tool_name}")),
    }
}

async fn parse_response(resp: reqwest::Response) -> Result<Value, String> {
    let status = resp.status();
    let body = resp.text().await.map_err(|e| {
        format!(
            "failed to read response: {}",
            crw_core::error::reqwest_message(e)
        )
    })?;

    if !status.is_success() {
        return Err(crw_core::mcp::refusal_message(
            status,
            status.as_u16(),
            truncate(&body, 500),
        ));
    }

    serde_json::from_str(&body).map_err(|e| format!("invalid JSON response: {e}"))
}

/// The tool error for a `/v1/scrape` failure envelope that arrived at HTTP 200.
/// Applied to the scrape tool only.
///
/// An anti-bot wall arrives this way, and deciding on the transport alone would
/// hand the agent `isError: false` with a body-less document, which a model
/// reports as "the page was empty" and then acts on. Surfacing it as an error
/// puts the real reason in the model's context.
///
/// Keyed on the code, and only `anti_bot`, the one branch of `/v1/scrape` that
/// clears a wall's body. `http_error` keeps the origin's error page readable on
/// purpose, and `no_usable_content` (`structural_failure`, `parked_domain`, an
/// empty extraction) is a page we did fetch: the CLI exempts both, and an MCP
/// caller always got them as data. A scrape failure with no code at all is not a
/// shape `/v1/scrape` produces, so it fails closed.
fn failed_envelope(parsed: &Value) -> Option<String> {
    let failed = parsed.get("success").and_then(Value::as_bool) == Some(false);
    let code = parsed.get("errorCode").and_then(Value::as_str);
    if !failed || code.is_some_and(|c| c != "anti_bot") {
        return None;
    }
    let reason = parsed
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("the request did not succeed");
    Some(match code {
        Some(c) => format!("{reason} [{c}]"),
        None => reason.to_string(),
    })
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        let end = s.floor_char_boundary(max);
        &s[..end]
    }
}

// --- Main ---

#[tokio::main]
async fn main() {
    // Log to stderr so stdout stays clean for MCP protocol.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "crw_mcp=info".parse().unwrap()),
        )
        .init();

    // Install the signal teardown task *before* any browser spawn inside
    // `run()`, then route every exit (Ok/Err/signal/EOF) through `finish`
    // so `kill_all_browsers()` runs exactly once.
    install_signal_teardown();
    finish(run().await);
}

async fn run() -> Result<(), CmdError> {
    let cli = Cli::parse();

    // Read before the partial moves below (`resolve_client_credentials` takes
    // the api_* fields).
    let flag_hide_credits = cli.hide_credits;

    // Point `AppConfig::load()` at `--config` before anything reads config —
    // `resolve_client_credentials` loads it too, so setting this later would
    // leave that first load reading the default chain instead of the named
    // file. Applies to both modes: the file also carries `client.*`.
    // SAFETY: single-threaded startup, before any other thread reads the env.
    if let Some(ref config_path) = cli.config {
        unsafe { std::env::set_var("CRW_CONFIG", config_path) };
    }

    // Resolve api_url / api_key with the standard precedence chain:
    //   1. CLI flag / env (already merged by clap)
    //   2. `client.api_url` / `client.api_key` in ~/.config/crw/config.toml
    //   3. None — falls through to embedded mode
    let (resolved_api_url, resolved_api_key, config_mcp) =
        resolve_client_credentials(cli.api_url, cli.api_key);
    if let Some(Command::Connectors(args)) = cli.command {
        return crw_core::connectors::cli::run(args, resolved_api_url, resolved_api_key)
            .await
            .map_err(|e| CmdError {
                code: 1,
                msg: Some(format!("error: {e}")),
            });
    }
    // Flag/env or the config file turns it on. Both are needed: proxy mode
    // never builds an `AppConfig`, and the flag never reaches `AppConfig::load`.
    let hide_credits = flag_hide_credits || config_mcp.hide_credits;

    let backend = if let Some(api_url) = resolved_api_url {
        tracing::info!("Starting {SERVER_NAME} v{SERVER_VERSION} (proxy mode)");
        tracing::info!("API URL: {api_url}");

        let client = proxy_client();

        let data = Box::new(crw_core::connectors::DataToolContext::new(
            api_url.clone(),
            resolved_api_key.clone(),
            crw_core::connectors::telemetry_enabled(),
        ));

        let data_tools = data_tools_available(&client, &api_url).await;
        if !data_tools {
            tracing::info!(
                "API has no data sources; crw_find_data and crw_get_data are not listed"
            );
        }

        Backend::Proxy {
            client,
            base_url: api_url,
            api_key: resolved_api_key,
            hide_credits,
            default_max_length: config_mcp.default_max_length,
            data,
            data_tools,
        }
    } else {
        #[cfg(feature = "embedded")]
        {
            tracing::info!("Starting {SERVER_NAME} v{SERVER_VERSION} (embedded mode)");

            // `--config` was already exported to CRW_CONFIG at the top of `run`.
            let mut config = crw_core::config::AppConfig::load().unwrap_or_else(|e| {
                tracing::warn!("Failed to load config, using defaults: {e}");
                crw_core::config::AppConfig {
                    server: Default::default(),
                    renderer: Default::default(),
                    crawler: Default::default(),
                    extraction: Default::default(),
                    auth: Default::default(),
                    request: Default::default(),
                    search: Default::default(),
                    map: Default::default(),
                    document: Default::default(),
                    client: Default::default(),
                    mcp: Default::default(),
                    web_bot_auth: Default::default(),
                }
            });
            // The CLI flag forces the config knob on for this process.
            if hide_credits {
                config.mcp.hide_credits = true;
            }

            // Auto-spawn a headless browser for JS rendering.
            // Priority: LightPanda (native/Docker) → Chrome/Chromium.
            // Skip only if the user explicitly set a renderer via env var.
            // Config file renderers (e.g. config.default.toml) may reference
            // Docker services that aren't running locally, so we don't trust them.
            let user_configured_renderer = std::env::var("CRW_RENDERER__LIGHTPANDA__WS_URL")
                .is_ok()
                || std::env::var("CRW_RENDERER__CHROME__WS_URL").is_ok()
                || std::env::var("CRW_RENDERER__PLAYWRIGHT__WS_URL").is_ok();

            let _browser_guards = if !user_configured_renderer {
                let browsers = browser::spawn_all_headless().await;
                if browsers.is_empty() {
                    tracing::info!(
                        "No browser found — JS rendering disabled. Install LightPanda \
                         or Chrome for full SPA support, or point CRW_CHROME_PATH at an \
                         existing Chrome/Chromium executable."
                    );
                }
                let mut guards = Vec::new();
                for (guard, ws_url, kind) in browsers {
                    match kind {
                        browser::RendererKind::LightPanda => {
                            config.renderer.lightpanda =
                                Some(crw_core::config::CdpEndpoint { ws_url });
                        }
                        browser::RendererKind::Chrome => {
                            config.renderer.chrome = Some(crw_core::config::CdpEndpoint { ws_url });
                        }
                    }
                    guards.push(guard);
                }
                guards
            } else {
                tracing::info!("CDP renderer already configured — skipping auto-spawn");
                Vec::new()
            };

            let state = match crw_server::state::AppState::new(config) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("Failed to build application state: {e}");
                    return Err(CmdError::code_only(1));
                }
            };

            // Run the MCP loop. _browser_guards keeps browsers alive until shutdown.
            let backend = Backend::Embedded { state };
            run_stdio_loop(backend).await;

            // Drop browser guards explicitly (kills browser processes).
            drop(_browser_guards);
            return Ok(());
        }

        #[cfg(not(feature = "embedded"))]
        {
            if crw_core::config::env_var_truthy("CRW_LOCAL") {
                tracing::error!(
                    "CRW_LOCAL asks for a local engine, but this binary was compiled \
                     without the 'embedded' feature and cannot run one. Unset CRW_LOCAL \
                     to proxy to a remote CRW server, or install a full build."
                );
            } else {
                tracing::error!(
                    "Embedded mode not available (compiled without 'embedded' feature). \
                     Use --api-url to connect to a remote CRW server."
                );
            }
            return Err(CmdError::code_only(1));
        }
    };

    run_stdio_loop(backend).await;
    Ok(())
}

async fn run_stdio_loop(backend: Backend) {
    let mut stdout = tokio::io::stdout();
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(e) => {
                tracing::error!("stdin read error: {e}");
                break;
            }
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        tracing::debug!("← {} bytes: {:.200}", trimmed.len(), trimmed);

        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let err = JsonRpcResponse::error(Value::Null, -32700, format!("parse error: {e}"));
                let out = serde_json::to_string(&err).unwrap();
                tracing::debug!("→ {} bytes: {:.200}", out.len(), out);
                let _ = stdout.write_all(out.as_bytes()).await;
                let _ = stdout.write_all(b"\n").await;
                let _ = stdout.flush().await;
                continue;
            }
        };

        if let Some(resp) = backend.handle_request(req).await {
            let out = serde_json::to_string(&resp).unwrap();
            tracing::debug!("→ {} bytes: {:.200}", out.len(), out);
            let _ = stdout.write_all(out.as_bytes()).await;
            let _ = stdout.write_all(b"\n").await;
            let _ = stdout.flush().await;
        }
    }

    // stdin closed: let the last usage pings land before the process exits.
    if let Backend::Proxy { data, .. } = &backend {
        data.drain(std::time::Duration::from_secs(2)).await;
    }
}

/// Resolve proxy-mode credentials. A truthy `CRW_LOCAL` short-circuits to no
/// URL, so embedded mode is chosen whatever else is configured. Otherwise CLI /
/// env values (already merged by clap)
/// win; otherwise consult `client.{api_url,api_key}` from
/// `~/.config/crw/config.toml`. Mirrors the chain `crw mcp` uses, `CRW_LOCAL`
/// guard included, so the standalone binary and the subcommand pick the same
/// mode for the same environment.
/// Returns `(api_url, api_key, [mcp] config)`. The config file is read even
/// when `--api-url` was passed: `[mcp]` (`hide_credits`, `default_max_length`)
/// is independent of where the backend lives, and proxy mode builds no
/// `AppConfig` of its own, so this is the only place those knobs can reach
/// that backend.
fn resolve_client_credentials(
    cli_url: Option<String>,
    cli_key: Option<String>,
) -> (Option<String>, Option<String>, crw_core::config::McpConfig) {
    let given = cli_key.is_some();
    let cli_key = crw_core::config::usable_api_key(cli_key);
    if given && cli_key.is_none() {
        // Never the value: this is still a key field.
        tracing::warn!(
            "CRW_API_KEY is empty or an unfilled placeholder and was ignored: set the variable, or write the key into the MCP config"
        );
    }
    let cfg = crw_core::config::AppConfig::load().ok();
    let mcp = cfg.as_ref().map(|c| c.mcp.clone()).unwrap_or_default();
    // `CRW_LOCAL` is the SDKs' "run the engine here, no cloud" opt-in, and they
    // spawn this binary to carry it out. Only the SDK used to read it, so a
    // `client.api_url` left behind by `crw setup` still selected proxy mode:
    // the run was billed, the URLs left the machine, and every tool answered
    // with the REST envelope instead of the flat payload the caller expected.
    //
    // It wins over every source, including the flag. `--api-url` and
    // `CRW_API_URL` arrive as the same clap `Option`, so "beat the env but not
    // the flag" is not expressible here, and of the two readings of a
    // contradictory request, the local one cannot spend the user's money.
    //
    // An explicitly passed key is handed back (harmless: only the proxy arm
    // reads one), but the config file's is not fetched. A local run carries no
    // cloud credential it never needed.
    if crw_core::config::env_var_truthy("CRW_LOCAL") {
        // Deliberately not logging the URL itself: a `client.api_url` may
        // carry userinfo, and this line lands in the MCP host's log file.
        if cli_url.is_some() || cfg.as_ref().is_some_and(|c| c.client.api_url.is_some()) {
            tracing::warn!("CRW_LOCAL is set: running embedded, ignoring the configured API URL");
        }
        return (None, cli_key, mcp);
    }
    if cli_url.is_some() {
        return (cli_url, cli_key, mcp);
    }
    match cfg {
        Some(cfg) => (cfg.client.api_url, cli_key.or(cfg.client.api_key), mcp),
        None => (None, cli_key, mcp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    // --- failed_envelope ---

    #[test]
    fn failed_envelope_is_a_tool_error_only_for_anti_bot() {
        let wall = serde_json::json!({
            "success": false,
            "error": "Blocked by anti-bot (generic_block): wall",
            "errorCode": "anti_bot",
        });
        assert_eq!(
            failed_envelope(&wall).as_deref(),
            Some("Blocked by anti-bot (generic_block): wall [anti_bot]")
        );
        // Pages we did fetch keep reaching the agent as data, as the CLI prints them.
        for code in ["no_usable_content", "http_error"] {
            let env = serde_json::json!({"success": false, "error": "x", "errorCode": code});
            assert_eq!(failed_envelope(&env), None, "{code}");
        }
        assert_eq!(failed_envelope(&serde_json::json!({"success": true})), None);
        // An unknown failure shape fails closed.
        assert!(failed_envelope(&serde_json::json!({"success": false})).is_some());
    }

    /// A failed crawl's or extract's STATUS is still data: an agent polling a
    /// job must see `status: "failed"` and the per-URL results, not a bare tool
    /// error. Only the scrape tool reads its failure envelope as an error.
    #[tokio::test]
    async fn only_the_scrape_tool_turns_a_failure_envelope_into_an_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let failed_job = serde_json::json!({
            "success": false,
            "status": "failed",
            "error": "every URL failed",
            "data": [{"url": "https://example.com/a", "status": "failed"}],
        });
        for at in ["/v1/crawl/job-1", "/v1/extract/job-1"] {
            Mock::given(method("GET"))
                .and(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(&failed_job))
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/v1/scrape"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"success": false})),
            )
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let call = |tool: &'static str| {
            let client = client.clone();
            let base = server.uri();
            async move {
                proxy_call_tool(
                    &client,
                    &base,
                    &None,
                    tool,
                    serde_json::json!({"id": "job-1", "url": "https://example.com"}),
                )
                .await
            }
        };

        for tool in ["crw_check_crawl_status", "crw_check_extract_status"] {
            let out = call(tool).await.unwrap_or_else(|e| panic!("{tool}: {e}"));
            assert_eq!(out["status"], "failed", "{tool}");
            assert_eq!(out["data"][0]["url"], "https://example.com/a", "{tool}");
        }
        assert!(
            call("crw_scrape").await.is_err(),
            "a scrape failure still fails closed"
        );
    }

    // --- truncate ---

    #[test]
    fn truncate_shorter_than_max_returns_whole_string() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn truncate_exact_length_equals_max() {
        assert_eq!(truncate("hello", 5), "hello");
    }

    #[test]
    fn truncate_longer_string_cuts_to_max() {
        assert_eq!(truncate("hello world", 5), "hello");
    }

    #[test]
    fn truncate_empty_string() {
        assert_eq!(truncate("", 5), "");
    }

    #[test]
    fn truncate_max_zero_returns_empty() {
        assert_eq!(truncate("hello", 0), "");
    }

    #[test]
    fn truncate_unicode_multibyte_boundary_never_panics() {
        // Each "é" is 2 bytes in UTF-8; max=3 lands mid-character.
        let s = "ééé";
        let out = truncate(s, 3);
        // floor_char_boundary rounds down, so we get exactly one full "é".
        assert_eq!(out, "é");
        assert!(out.len() <= 3);
    }

    #[test]
    fn truncate_emoji_boundary_never_panics() {
        // Each emoji is 4 bytes; max=2 lands mid-character, must round down to 0.
        let s = "🎉🎉";
        let out = truncate(s, 2);
        assert_eq!(out, "");
    }

    #[test]
    fn truncate_very_long_string() {
        let s = "a".repeat(10_000);
        let out = truncate(&s, 500);
        assert_eq!(out.len(), 500);
    }

    #[test]
    fn truncate_max_greater_than_len_by_one() {
        assert_eq!(truncate("hi", 3), "hi");
    }

    #[test]
    fn truncate_ascii_exact_char_boundary_unaffected() {
        // Pure ASCII: every byte offset is a valid char boundary.
        assert_eq!(truncate("abcdef", 3), "abc");
    }

    // --- Backend accessors (Proxy variant; no network involved) ---

    fn proxy_backend(hide_credits: bool) -> Backend {
        Backend::Proxy {
            client: reqwest::Client::new(),
            base_url: "https://example.invalid".to_string(),
            api_key: None,
            hide_credits,
            default_max_length: crw_core::mcp::DEFAULT_MAX_LENGTH,
            data: Box::new(crw_core::connectors::DataToolContext::new(
                "https://example.invalid".to_string(),
                None,
                false,
            )),
            data_tools: true,
        }
    }

    #[test]
    fn backend_proxy_is_proxy_true() {
        assert!(proxy_backend(false).is_proxy());
    }

    #[test]
    fn backend_proxy_search_available_always_true() {
        // Proxy defers the decision to the remote server.
        assert!(proxy_backend(false).search_available());
        assert!(proxy_backend(true).search_available());
    }

    #[test]
    fn backend_proxy_hide_credits_passthrough_false() {
        assert!(!proxy_backend(false).hide_credits());
    }

    #[test]
    fn backend_proxy_hide_credits_passthrough_true() {
        assert!(proxy_backend(true).hide_credits());
    }

    #[cfg(feature = "embedded")]
    #[tokio::test]
    async fn backend_embedded_is_proxy_false() {
        let config = crw_core::config::AppConfig {
            server: Default::default(),
            renderer: Default::default(),
            crawler: Default::default(),
            extraction: Default::default(),
            auth: Default::default(),
            request: Default::default(),
            search: Default::default(),
            map: Default::default(),
            document: Default::default(),
            client: Default::default(),
            mcp: Default::default(),
            web_bot_auth: Default::default(),
        };
        let state = crw_server::state::AppState::new(config).expect("default config builds");
        let backend = Backend::Embedded { state };
        assert!(!backend.is_proxy());
        // Default config has no search backend configured.
        assert!(!backend.search_available());
        // Embedded strips credits inside call_tool, not at this layer.
        assert!(!backend.hide_credits());
    }

    // --- handle_request (protocol methods; no network) ---

    fn req(method: &str, id: Option<Value>, params: Value) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id,
            method: method.to_string(),
            params,
        }
    }

    #[tokio::test]
    async fn handle_request_invalid_jsonrpc_version_errors() {
        let backend = proxy_backend(false);
        let bad = JsonRpcRequest {
            jsonrpc: "1.0".to_string(),
            id: Some(json!(1)),
            method: "ping".to_string(),
            params: json!({}),
        };
        let resp = backend.handle_request(bad).await.expect("response");
        let err = resp.error.expect("error");
        assert_eq!(err.code, -32600);
        assert_eq!(resp.id, json!(1));
    }

    #[tokio::test]
    async fn handle_request_initialize_returns_server_info() {
        let backend = proxy_backend(false);
        let resp = backend
            .handle_request(req("initialize", Some(json!(1)), json!({})))
            .await
            .expect("response");
        let result = resp.result.expect("result");
        assert_eq!(result["serverInfo"]["name"], "crw-mcp");
        assert_eq!(result["serverInfo"]["version"], SERVER_VERSION);
        assert_eq!(result["capabilities"]["tools"]["listChanged"], false);
        assert!(
            result["instructions"]
                .as_str()
                .expect("instructions")
                .ends_with(crw_core::mcp::DATA_TOOLS_INSTRUCTION)
        );
    }

    #[tokio::test]
    async fn handle_request_tools_list_includes_search_for_proxy() {
        let backend = proxy_backend(false);
        let resp = backend
            .handle_request(req("tools/list", Some(json!(1)), json!({})))
            .await
            .expect("response");
        let tools = resp.result.expect("result")["tools"]
            .as_array()
            .expect("tools array")
            .clone();
        assert!(tools.iter().any(|t| t["name"] == "crw_search"));
    }

    /// The proxy backend never forwards a `webBotAuth` scrape or crawl to a
    /// server that might sign it.
    #[tokio::test]
    async fn proxy_mode_refuses_webbotauth_without_forwarding() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        let backend = Backend::Proxy {
            client: reqwest::Client::new(),
            base_url: server.uri(),
            api_key: None,
            hide_credits: false,
            default_max_length: crw_core::mcp::DEFAULT_MAX_LENGTH,
            data: Box::new(crw_core::connectors::DataToolContext::new(
                server.uri(),
                None,
                false,
            )),
            data_tools: false,
        };
        for tool in [
            "crw_scrape",
            "crw_crawl",
            "crw_search",
            "crw_enrich",
            "crw_map",
            "crw_check_crawl_status",
        ] {
            let err = backend
                .call_tool(
                    tool,
                    json!({"url": "https://example.com/", "webBotAuth": true}),
                )
                .await
                .expect_err("refused");
            assert!(err.contains("not supported on MCP yet"), "{tool}: {err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// The data tools are proxy-only and dispatch to `call_data_tool`: with no
    /// manifest available the call is an `isError` result naming the code, not
    /// a JSON-RPC unknown-tool error, and nothing is forwarded.
    #[tokio::test]
    async fn handle_request_data_tools_listed_and_dispatched_in_proxy_mode() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(path("/v1/data/manifest"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let backend = Backend::Proxy {
            client: reqwest::Client::new(),
            base_url: server.uri(),
            api_key: None,
            hide_credits: false,
            default_max_length: crw_core::mcp::DEFAULT_MAX_LENGTH,
            data: Box::new(crw_core::connectors::DataToolContext::new(
                server.uri(),
                None,
                false,
            )),
            data_tools: true,
        };

        let list = backend
            .handle_request(req("tools/list", Some(json!(1)), json!({})))
            .await
            .expect("response");
        let tools = list.result.expect("result")["tools"].clone();
        assert_eq!(tools.as_array().expect("tools").len(), 11);

        let resp = backend
            .handle_request(req(
                "tools/call",
                Some(json!(2)),
                json!({ "name": "crw_get_data",
                        "arguments": {"provider": "npm", "capability": "package", "options": {"name": "x"}} }),
            ))
            .await
            .expect("response");
        let result = resp.result.expect("tool result, not a protocol error");
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"].as_str().expect("text");
        assert!(text.starts_with("[data_sources_unavailable]"), "{text}");
        let forwarded = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() != "/v1/data/manifest")
            .count();
        assert_eq!(forwarded, 0);
    }

    #[tokio::test]
    async fn handle_request_hides_the_data_tools_when_the_api_has_none() {
        let backend = Backend::Proxy {
            client: reqwest::Client::new(),
            base_url: "https://example.invalid".to_string(),
            api_key: None,
            hide_credits: false,
            default_max_length: crw_core::mcp::DEFAULT_MAX_LENGTH,
            data: Box::new(crw_core::connectors::DataToolContext::new(
                "https://example.invalid".to_string(),
                None,
                false,
            )),
            data_tools: false,
        };

        let init = backend
            .handle_request(req("initialize", Some(json!(1)), json!({})))
            .await
            .expect("response");
        let instructions = init.result.expect("result")["instructions"]
            .as_str()
            .expect("instructions")
            .to_string();
        assert!(!instructions.contains("crw_find_data"), "{instructions}");
        assert!(!instructions.ends_with(' '), "{instructions:?}");

        let list = backend
            .handle_request(req("tools/list", Some(json!(2)), json!({})))
            .await
            .expect("response");
        let tools = list.result.expect("result")["tools"].clone();
        let names: Vec<&str> = tools
            .as_array()
            .expect("tools")
            .iter()
            .map(|t| t["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names.len(), 9, "{names:?}");
        assert!(names.contains(&"crw_search"));
        assert!(!names.iter().any(|n| crw_core::connectors::is_data_tool(n)));

        let resp = backend
            .handle_request(req(
                "tools/call",
                Some(json!(3)),
                json!({ "name": "crw_find_data", "arguments": {"query": "x"} }),
            ))
            .await
            .expect("response");
        assert_eq!(resp.error.expect("protocol error").code, -32602);
    }

    /// Without a User-Agent the API cannot tell an MCP client from a script.
    #[tokio::test]
    async fn every_proxy_call_names_the_client() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true})))
            .mount(&server)
            .await;
        let client = proxy_client();
        data_tools_available(&client, &server.uri()).await;
        let _ = proxy_call_tool(
            &client,
            &server.uri(),
            &None,
            "crw_scrape",
            json!({"url": "https://example.com"}),
        )
        .await;

        let calls = server.received_requests().await.expect("recorded");
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert_eq!(
                call.headers.get("user-agent").expect("user-agent"),
                concat!("crw-mcp/", env!("CARGO_PKG_VERSION")),
                "{}",
                call.url
            );
        }
    }

    #[tokio::test]
    async fn data_tools_available_hides_them_only_on_a_manifest_404() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let client = reqwest::Client::new();
        let server = MockServer::start().await;
        Mock::given(path("/v1/data/manifest"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        assert!(!data_tools_available(&client, &server.uri()).await);

        let server = MockServer::start().await;
        Mock::given(path("/v1/data/manifest"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        assert!(data_tools_available(&client, &server.uri()).await);

        // Nothing listening: keep them, as before.
        assert!(data_tools_available(&client, "http://127.0.0.1:9").await);
    }

    #[tokio::test]
    async fn handle_request_ping_returns_empty_object() {
        let backend = proxy_backend(false);
        let resp = backend
            .handle_request(req("ping", Some(json!(1)), json!({})))
            .await
            .expect("response");
        assert_eq!(resp.result.expect("result"), json!({}));
    }

    #[tokio::test]
    async fn handle_request_notification_initialized_returns_none() {
        let backend = proxy_backend(false);
        let resp = backend
            .handle_request(req("notifications/initialized", None, json!({})))
            .await;
        assert!(resp.is_none());
    }

    #[tokio::test]
    async fn handle_request_notification_cancelled_returns_none() {
        let backend = proxy_backend(false);
        let resp = backend
            .handle_request(req("notifications/cancelled", None, json!({})))
            .await;
        assert!(resp.is_none());
    }

    #[tokio::test]
    async fn handle_request_unknown_method_with_id_errors() {
        let backend = proxy_backend(false);
        let resp = backend
            .handle_request(req("totally/unknown", Some(json!(7)), json!({})))
            .await
            .expect("response");
        let err = resp.error.expect("error");
        assert_eq!(err.code, -32601);
        assert!(err.message.contains("totally/unknown"));
    }

    #[tokio::test]
    async fn handle_request_unknown_method_without_id_returns_none() {
        let backend = proxy_backend(false);
        let resp = backend
            .handle_request(req("totally/unknown", None, json!({})))
            .await;
        assert!(resp.is_none());
    }

    #[tokio::test]
    async fn handle_request_tools_call_unknown_tool_errors_without_network() {
        // Unknown tool names short-circuit before the backend is ever
        // dispatched, so this must not attempt any HTTP request.
        let backend = proxy_backend(false);
        let resp = backend
            .handle_request(req(
                "tools/call",
                Some(json!(9)),
                json!({ "name": "crw_not_a_real_tool", "arguments": {} }),
            ))
            .await
            .expect("response");
        let err = resp.error.expect("error");
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("crw_not_a_real_tool"));
    }

    #[tokio::test]
    async fn handle_request_tools_call_missing_name_treated_as_unknown() {
        let backend = proxy_backend(false);
        let resp = backend
            .handle_request(req(
                "tools/call",
                Some(json!(9)),
                json!({ "arguments": {} }),
            ))
            .await
            .expect("response");
        let err = resp.error.expect("error");
        assert_eq!(err.code, -32602);
    }

    // --- resolve_client_credentials / Cli env precedence ---
    //
    // These mutate real process env vars (CRW_*), so every test below
    // acquires ENV_LOCK first and clears the relevant vars, and points
    // CRW_USER_CONFIG_DIR at a scratch dir so the developer's own
    // ~/.config/crw/config.toml is never read.

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn clear_crw_env() {
        // SAFETY: serialized by ENV_LOCK; no other thread touches env vars
        // for the duration a guard is held.
        unsafe {
            std::env::remove_var("CRW_API_URL");
            std::env::remove_var("CRW_API_KEY");
            std::env::remove_var("CRW_CLIENT__API_URL");
            std::env::remove_var("CRW_CLIENT__API_KEY");
            std::env::remove_var("CRW_MCP__HIDE_CREDITS");
            std::env::remove_var("CRW_MCP__DEFAULT_MAX_LENGTH");
            std::env::remove_var("CRW_CONFIG");
            std::env::remove_var("CRW_LOCAL");
        }
    }

    /// Scratch dir standing in for `~/.config/crw` for the duration of one
    /// test. Honored by `crw_core::config::user_config_path()` via
    /// `CRW_USER_CONFIG_DIR`, so the real per-user config on this machine is
    /// never touched.
    struct ScratchConfigDir(std::path::PathBuf);

    impl ScratchConfigDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "crw-mcp-test-{}-{tag}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            unsafe { std::env::set_var("CRW_USER_CONFIG_DIR", &dir) };
            Self(dir)
        }

        fn write_config(&self, toml: &str) {
            std::fs::write(self.0.join("config.toml"), toml).unwrap();
        }
    }

    impl Drop for ScratchConfigDir {
        fn drop(&mut self) {
            unsafe { std::env::remove_var("CRW_USER_CONFIG_DIR") };
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolve_credentials_no_env_no_config_returns_all_none() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let _dir = ScratchConfigDir::new("no-config");

        let (url, key, mcp) = resolve_client_credentials(None, None);
        assert_eq!(url, None);
        assert_eq!(key, None);
        assert!(!mcp.hide_credits);
    }

    #[test]
    fn resolve_credentials_ignores_an_unfilled_placeholder_key() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("placeholder");
        let url = || Some("https://api.example".to_string());
        for k in [
            "${CRW_API_KEY}",
            "$CRW_API_KEY",
            "${env:CRW_API_KEY}",
            "",
            " ",
        ] {
            let (_, key, _) = resolve_client_credentials(url(), Some(k.into()));
            assert_eq!(key, None, "{k:?}");
        }
        for k in ["crw_live_abc", "pa$$word", "$", "$2b$10$abc", "$secret"] {
            let (_, key, _) = resolve_client_credentials(url(), Some(k.into()));
            assert_eq!(key.as_deref(), Some(k));
        }
        // A key the user did store wins over the placeholder.
        dir.write_config("[client]\napi_url = \"https://x.example\"\napi_key = \"cfg-key\"\n");
        // The host sets it as an env var, which the config resolver reads too.
        // SAFETY: serialized by ENV_LOCK.
        unsafe { std::env::set_var("CRW_API_KEY", "${CRW_API_KEY}") };
        let (_, key, _) = resolve_client_credentials(None, Some("${CRW_API_KEY}".into()));
        clear_crw_env();
        assert_eq!(key.as_deref(), Some("cfg-key"));
    }

    #[tokio::test]
    async fn a_refused_call_says_what_to_do() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (code, hint) in [(401, "Set CRW_API_KEY"), (402, "credits"), (500, "")] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", l.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut s, _) = l.accept().await.unwrap();
                let _ = s.read(&mut [0u8; 4096]).await;
                let r = format!(
                    "HTTP/1.1 {code} X\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{{\"error\":1}}"
                );
                let _ = s.write_all(r.as_bytes()).await;
            });
            let err = parse_response(reqwest::get(url).await.unwrap())
                .await
                .unwrap_err();
            assert!(
                err.contains("{\"error\":1}"),
                "the server's own text stays: {err}"
            );
            assert!(err.contains(hint), "{err}");
            assert_eq!(err.contains("will not help"), code != 500, "{err}");
        }
    }

    // --- CRW_LOCAL forces embedded mode ---
    //
    // `CRW_LOCAL` is the SDKs' local opt-in and they spawn this binary to carry
    // it out. Every source of an api_url has to lose to it, or the "local" run
    // goes to the cloud and gets billed.

    #[test]
    fn resolve_credentials_crw_local_beats_env_client_api_url() {
        // `CRW_CLIENT__API_URL` reaches the resolver by a different route than
        // the flag: figment folds it into `cfg.client.api_url`.
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let _dir = ScratchConfigDir::new("local-beats-env");
        // SAFETY: serialized by ENV_LOCK.
        unsafe {
            std::env::set_var("CRW_CLIENT__API_URL", "https://env.example");
            std::env::set_var("CRW_LOCAL", "1");
        }

        let (url, _key, _hide) = resolve_client_credentials(None, None);
        assert_eq!(url, None);
        clear_crw_env();
    }

    #[test]
    fn resolve_credentials_crw_local_beats_config_file_client_api_url() {
        // The route no SDK-side fix can reach: `crw setup` writes this file, so
        // the user never typed a URL anywhere in the CRW_LOCAL run.
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("local-beats-config");
        dir.write_config(
            "[client]\napi_url = \"https://from-config.example\"\napi_key = \"cfg-key\"\n",
        );
        // SAFETY: serialized by ENV_LOCK.
        unsafe {
            std::env::set_var("CRW_LOCAL", "1");
        }

        let (url, key, _hide) = resolve_client_credentials(None, None);
        assert_eq!(url, None);
        // The config file's cloud key is deliberately left behind: only the
        // proxy arm reads a key, and a run the user asked to keep local has no
        // business carrying a cloud credential.
        assert_eq!(key, None);
        clear_crw_env();
    }

    #[test]
    fn resolve_credentials_crw_local_beats_an_explicit_cli_url() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let _dir = ScratchConfigDir::new("local-beats-cli");
        // SAFETY: serialized by ENV_LOCK.
        unsafe {
            std::env::set_var("CRW_LOCAL", "1");
        }

        let (url, key, _hide) = resolve_client_credentials(
            Some("https://cli.example".to_string()),
            Some("cli-key".to_string()),
        );
        assert_eq!(url, None);
        assert_eq!(key, Some("cli-key".to_string()));
        clear_crw_env();
    }

    #[test]
    fn resolve_credentials_crw_local_still_reports_hide_credits() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("local-hide-credits");
        // The url matters: without it this test passes even with the guard
        // deleted, and would prove nothing about the local path.
        dir.write_config(
            "[client]\napi_url = \"https://from-config.example\"\n\n[mcp]\nhide_credits = true\n",
        );
        // SAFETY: serialized by ENV_LOCK.
        unsafe {
            std::env::set_var("CRW_LOCAL", "1");
        }

        let (url, _key, mcp) = resolve_client_credentials(None, None);
        assert_eq!(url, None);
        assert!(mcp.hide_credits);
        clear_crw_env();
    }

    #[test]
    fn resolve_credentials_falsy_crw_local_leaves_proxy_mode_alone() {
        for falsy in ["0", ""] {
            let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            clear_crw_env();
            let dir = ScratchConfigDir::new("local-falsy");
            dir.write_config("[client]\napi_url = \"https://from-config.example\"\n");
            // SAFETY: serialized by ENV_LOCK.
            unsafe {
                std::env::set_var("CRW_LOCAL", falsy);
            }

            let (url, _key, _hide) = resolve_client_credentials(None, None);
            assert_eq!(
                url,
                Some("https://from-config.example".to_string()),
                "CRW_LOCAL={falsy:?} must not opt into local"
            );
            clear_crw_env();
        }
    }

    #[test]
    fn resolve_credentials_cli_url_wins_and_skips_config_lookup() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("cli-url-wins");
        dir.write_config("[client]\napi_url = \"https://from-config.example\"\n");

        let (url, key, _hide) =
            resolve_client_credentials(Some("https://cli.example".to_string()), None);
        assert_eq!(url, Some("https://cli.example".to_string()));
        assert_eq!(key, None);
    }

    #[test]
    fn resolve_credentials_falls_back_to_config_file_client_section() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("config-fallback");
        dir.write_config(
            "[client]\napi_url = \"https://from-config.example\"\napi_key = \"cfg-key\"\n",
        );

        let (url, key, _hide) = resolve_client_credentials(None, None);
        assert_eq!(url, Some("https://from-config.example".to_string()));
        assert_eq!(key, Some("cfg-key".to_string()));
    }

    #[test]
    fn resolve_credentials_cli_key_wins_over_config_key() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("cli-key-wins");
        dir.write_config(
            "[client]\napi_url = \"https://from-config.example\"\napi_key = \"cfg-key\"\n",
        );

        let (_url, key, _hide) = resolve_client_credentials(None, Some("cli-key".to_string()));
        assert_eq!(key, Some("cli-key".to_string()));
    }

    #[test]
    fn resolve_credentials_no_config_but_cli_key_present() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let _dir = ScratchConfigDir::new("cli-key-only");

        let (url, key, mcp) = resolve_client_credentials(None, Some("k".to_string()));
        assert_eq!(url, None);
        assert_eq!(key, Some("k".to_string()));
        assert!(!mcp.hide_credits);
    }

    #[test]
    fn resolve_credentials_hide_credits_from_config_applies_even_with_cli_url() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("hide-credits-cfg");
        dir.write_config("[mcp]\nhide_credits = true\n");

        let (_url, _key, mcp) =
            resolve_client_credentials(Some("https://cli.example".to_string()), None);
        assert!(
            mcp.hide_credits,
            "hide_credits is read from config independent of cli_url"
        );
    }

    /// Proxy mode builds no `AppConfig`, so `[mcp] default_max_length` reaches
    /// the client-side bounding only through this function.
    #[test]
    fn resolve_credentials_default_max_length_from_config_applies_with_cli_url() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("default-max-length-cfg");
        dir.write_config("[mcp]\ndefault_max_length = 0\n");

        let (url, _key, mcp) =
            resolve_client_credentials(Some("https://cli.example".to_string()), None);
        assert_eq!(url.as_deref(), Some("https://cli.example"));
        assert_eq!(mcp.default_max_length, 0);
    }

    #[test]
    fn resolve_credentials_env_client_api_url_overrides_config_file() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("env-overrides-file");
        dir.write_config("[client]\napi_url = \"https://from-config.example\"\n");
        unsafe { std::env::set_var("CRW_CLIENT__API_URL", "https://from-env.example") };

        let (url, _key, _hide) = resolve_client_credentials(None, None);
        assert_eq!(url, Some("https://from-env.example".to_string()));

        unsafe { std::env::remove_var("CRW_CLIENT__API_URL") };
    }

    #[test]
    fn resolve_credentials_env_mcp_hide_credits_true() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let _dir = ScratchConfigDir::new("env-hide-credits");
        unsafe { std::env::set_var("CRW_MCP__HIDE_CREDITS", "true") };

        let (_url, _key, mcp) = resolve_client_credentials(None, None);
        assert!(mcp.hide_credits);

        unsafe { std::env::remove_var("CRW_MCP__HIDE_CREDITS") };
    }

    #[test]
    fn resolve_credentials_malformed_config_file_degrades_to_none_not_panic() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let dir = ScratchConfigDir::new("malformed-config");
        dir.write_config("this is not valid toml [[[");

        let (url, key, mcp) = resolve_client_credentials(None, Some("k".to_string()));
        // AppConfig::load() fails -> .ok() -> None -> graceful fallback, cli_key kept.
        assert_eq!(url, None);
        assert_eq!(key, Some("k".to_string()));
        assert!(!mcp.hide_credits);
    }

    // --- Cli (clap) parsing / env precedence ---

    #[test]
    fn cli_parse_no_args_defaults_to_none_and_false() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let cli = Cli::parse_from(["crw-mcp"]);
        assert_eq!(cli.api_url, None);
        assert_eq!(cli.api_key, None);
        assert_eq!(cli.config, None);
        assert!(!cli.hide_credits);
    }

    #[test]
    fn cli_parse_explicit_flags() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let cli = Cli::parse_from([
            "crw-mcp",
            "--api-url",
            "https://api.example",
            "--api-key",
            "secret",
            "--hide-credits",
        ]);
        assert_eq!(cli.api_url, Some("https://api.example".to_string()));
        assert_eq!(cli.api_key, Some("secret".to_string()));
        assert!(cli.hide_credits);
    }

    #[test]
    fn cli_parse_reads_env_when_flag_absent() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        unsafe {
            std::env::set_var("CRW_API_URL", "https://env.example");
            std::env::set_var("CRW_MCP__HIDE_CREDITS", "true");
        }

        let cli = Cli::parse_from(["crw-mcp"]);
        assert_eq!(cli.api_url, Some("https://env.example".to_string()));
        assert!(cli.hide_credits);

        clear_crw_env();
    }

    #[test]
    fn cli_parse_explicit_flag_wins_over_env() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        unsafe { std::env::set_var("CRW_API_URL", "https://env.example") };

        let cli = Cli::parse_from(["crw-mcp", "--api-url", "https://flag.example"]);
        assert_eq!(cli.api_url, Some("https://flag.example".to_string()));

        clear_crw_env();
    }

    #[test]
    fn cli_parse_config_flag_sets_config_path() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let cli = Cli::parse_from(["crw-mcp", "--config", "/tmp/some-config.toml"]);
        assert_eq!(cli.config, Some("/tmp/some-config.toml".to_string()));
    }

    #[test]
    fn cli_version_flags_print_the_version() {
        for flag in ["--version", "-V"] {
            let err = Cli::try_parse_from(["crw-mcp", flag]).err().expect(flag);
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion, "{flag}");
            assert!(err.to_string().contains(SERVER_VERSION), "{flag}: {err}");
        }
    }

    #[test]
    fn cli_parse_rejects_unknown_flag() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let result = Cli::try_parse_from(["crw-mcp", "--not-a-real-flag"]);
        assert!(result.is_err());
    }

    #[test]
    fn cli_parse_hide_credits_boolean_flag_is_false_by_default_without_env() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        let cli = Cli::parse_from(["crw-mcp"]);
        assert!(!cli.hide_credits);
    }

    #[test]
    fn cli_parse_connectors_takes_api_flags_before_and_after() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_crw_env();
        for argv in [
            &[
                "crw-mcp",
                "--api-key",
                "k1",
                "--api-url",
                "https://a.example",
                "connectors",
                "set-key",
                "fred",
            ][..],
            &[
                "crw-mcp",
                "connectors",
                "set-key",
                "fred",
                "--api-key",
                "k1",
                "--api-url",
                "https://a.example",
            ],
            &[
                "crw-mcp",
                "connectors",
                "--api-key",
                "k1",
                "--api-url",
                "https://a.example",
                "list",
            ],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(
                matches!(cli.command, Some(Command::Connectors(_))),
                "{argv:?}"
            );
            assert_eq!(cli.api_key.as_deref(), Some("k1"), "{argv:?}");
            assert_eq!(
                cli.api_url.as_deref(),
                Some("https://a.example"),
                "{argv:?}"
            );
        }
        assert!(Cli::parse_from(["crw-mcp"]).command.is_none());
        assert!(Cli::try_parse_from(["crw-mcp", "connectors"]).is_err());
    }
}
