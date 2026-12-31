/// Discovery budget for `crw_map` over MCP, which has no request timeout of its
/// own. Matches the HTTP route's default so both surfaces behave the same.
const MCP_MAP_TIMEOUT_SECS: u64 = 120;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use crw_core::mcp::{
    JsonRpcRequest, JsonRpcResponse, ProtocolResult, handle_protocol_method, tool_result_response,
};
use crw_core::types::{CrawlRequest, MapRequest, ScrapeRequest, SearchRequest};
use crw_crawl::crawl::{DiscoverOptions, discover_urls};
use crw_crawl::single::scrape_url;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::state::{AppState, scrape_needs_llm, validate_crawl_renderer};

/// The tool error for a scrape the HTTP route answers with `anti_bot`.
///
/// Same exemption as the CLI: `structural_failure` and `parked_domain` are
/// verdicts about a page we did fetch, not walls, and they keep their body,
/// exactly as an MCP caller always got it. And the route's order: a document
/// `http_error()` claims (a small 404, a PDF answered with a hard-block status)
/// is returned as data with its body, as the route returns it.
fn wall_error(data: &crw_core::types::ScrapeData) -> Option<String> {
    if data.http_error().is_some() {
        return None;
    }
    data.block
        .as_ref()
        .filter(|b| {
            b.vendor != crw_core::types::STRUCTURAL_FAILURE_VENDOR
                && b.vendor != crw_core::types::PARKED_DOMAIN_VENDOR
        })
        .map(crw_core::types::BlockOutcome::message)
}

const SERVER_NAME: &str = "crw";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Validate URL safety for MCP tool calls (same checks as REST API routes).
pub async fn validate_url(url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|e| format!("Invalid URL: {e}"))?;
    crw_core::url_safety::validate_safe_url_resolved(&parsed).await
}

/// Dispatch an MCP `tools/call` to the matching engine operation and return its
/// result value. Extract lifecycle responses carry `success` on the shared `/v1`
/// struct itself, so no per-tool envelope patching happens here.
pub async fn call_tool(state: &AppState, tool_name: &str, args: Value) -> Result<Value, String> {
    crw_core::mcp::refuse_web_bot_auth(&args)?;
    let mut result = call_tool_inner(state, tool_name, args).await?;
    // Self-hosted operators can suppress the SaaS credit-billing fields
    // (`creditCost` / `creditsUsed`) — dead weight in the model's context when
    // no billing layer consumes them. Applied at the dispatch boundary so the
    // stripped shape reaches every consumer of this fn (the `/mcp` endpoint
    // here and the embedded backend of both `crw-mcp` and `crw mcp`), in both
    // the text block and `structuredContent`. The REST API is untouched.
    if state.config.mcp.hide_credits {
        crw_core::mcp::strip_credit_fields(&mut result);
    }
    Ok(result)
}

async fn call_tool_inner(state: &AppState, tool_name: &str, args: Value) -> Result<Value, String> {
    // Hidden from `tools/list` by `[mcp] hide_extract_without_llm`: refuse the
    // call with an error result, as a disabled `crw_search` is refused.
    if crw_core::mcp::EXTRACT_TOOLS.contains(&tool_name) && !state.config.mcp_extract_available() {
        return Err(
            "Extraction is disabled. Set [extraction.llm] in config or define \
                    CRW_EXTRACTION__LLM__API_KEY to enable the extract tools."
                .into(),
        );
    }
    match tool_name {
        "crw_scrape" => {
            let mut req: ScrapeRequest =
                serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
            // Up to 5 MB of captured bodies would land in the agent's context.
            if req
                .formats
                .contains(&crw_core::types::OutputFormat::Network)
            {
                return Err(crw_core::network::SCRAPE_ONLY_ERROR.to_string());
            }
            // No page cache on this path. The MCP dispatcher carries no tenant
            // scope, so an entry written here would sit in the bucket shared
            // across callers, and on the hosted endpoint nothing may.
            req.max_age = Some(0);
            req.store_in_cache = Some(false);
            validate_url(&req.url).await?;
            state
                .check_llm_access(scrape_needs_llm(&req), req.llm_api_key.as_deref())
                .map_err(|e| format!("{e}"))?;
            let llm_config = state.config.extraction.llm.as_ref();
            let user_agent = &state.config.crawler.user_agent;
            let default_stealth =
                state.config.crawler.stealth.enabled && state.config.crawler.stealth.inject_headers;
            let deadline = crate::routes::scrape::scrape_deadline(&state.config, &req, None);
            let data = scrape_url(
                &req,
                &state.renderer,
                llm_config,
                &state.config.extraction,
                user_agent,
                default_stealth,
                state.config.renderer.render_js_default,
                deadline,
            )
            .await
            .map_err(|e| format!("{e}"))?;
            // Mirror the HTTP route's block contract. `routes/scrape.rs` turns a
            // wall into `success: false` + `anti_bot` with the body cleared, and
            // `crw-mcp`'s PROXY backend turns that envelope into a tool error.
            // This arm serializes `ScrapeData` straight to JSON, so it carries
            // no `success` field for that guard to read, and the agent would be
            // handed the wall as `isError: false` with its text in `markdown`.
            if let Some(reason) = wall_error(&data) {
                return Err(reason);
            }
            let mut data = data;
            crw_extract::md_strip::present_markdown(
                &mut data,
                req.markdown_include_links != Some(false),
                req.markdown_include_images != Some(false),
            );
            serde_json::to_value(&data).map_err(|e| format!("serialize error: {e}"))
        }
        "crw_crawl" => {
            let req: CrawlRequest =
                serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
            validate_url(&req.url).await?;
            validate_crawl_renderer(&req, state).map_err(|e| format!("{e}"))?;
            state
                .check_llm_access(req.json_schema.is_some(), None)
                .map_err(|e| format!("{e}"))?;
            let id = state.start_crawl_job(req).await;
            Ok(json!({"success": true, "id": id.to_string()}))
        }
        "crw_check_crawl_status" => {
            let id_str = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or("missing required parameter: id")?;
            let id: Uuid = id_str
                .parse()
                .map_err(|_| format!("invalid crawl id: {id_str}"))?;
            let jobs = state.crawl_jobs.read().await;
            let job = jobs.get(&id).ok_or(format!("crawl job {id} not found"))?;
            let current = job.rx.borrow().clone();
            serde_json::to_value(&current).map_err(|e| format!("serialize error: {e}"))
        }
        "crw_map" => {
            let req: MapRequest =
                serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
            validate_url(&req.url).await?;
            let max_depth = req
                .max_depth
                .unwrap_or(state.config.crawler.default_max_depth);
            let result = discover_urls(DiscoverOptions {
                base_url: &req.url,
                max_depth,
                use_sitemap: req.use_sitemap,
                renderer: &state.renderer,
                max_concurrency: state.config.crawler.max_concurrency,
                requests_per_second: state.config.crawler.requests_per_second,
                user_agent: &state.config.crawler.user_agent,
                proxy: state.config.crawler.proxy.clone(),
                deadline_ms_per_page: state.config.effective_deadline_ms(None, None),
                per_host_max_concurrent: state.config.crawler.per_host_max_concurrent,
                crawl_fallback: req.crawl_fallback,
                url_filter: state.url_filter.clone(),
                max_urls: req
                    .limit
                    .unwrap_or(crw_crawl::crawl::DEFAULT_MAX_DISCOVERED_URLS),
                // MCP has no outer timeout of its own, so discovery would
                // otherwise be unbounded. Give it the same default budget the
                // HTTP route uses, explicitly rather than by accident.
                overall_deadline: crw_crawl::crawl::discovery_deadline(
                    std::time::Duration::from_secs(MCP_MAP_TIMEOUT_SECS),
                ),
                respect_robots: state.config.crawler.respect_robots_txt,
                filter_by_path: req.filter_by_path,
            })
            .await
            .map_err(|e| format!("{e}"))?;
            Ok(json!({
                "success": true,
                "links": result.urls,
                "droppedActionCount": result.dropped_action_count,
                "strippedTrackingCount": result.stripped_tracking_count,
                "sitemaps": result.sitemaps,
            }))
        }
        "crw_search" => {
            let req: SearchRequest =
                serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
            let resp = crate::routes::search::search_inner(state, req)
                .await
                .map_err(|e| format!("{e}"))?;
            serde_json::to_value(&resp).map_err(|e| format!("serialize error: {e}"))
        }
        "crw_enrich" => {
            let req: crate::routes::enrich::EnrichRequest =
                serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
            let resp = crate::routes::enrich::enrich_inner(state, req)
                .await
                .map_err(|e| format!("{e}"))?;
            serde_json::to_value(&resp).map_err(|e| format!("serialize error: {e}"))
        }
        "crw_extract" => {
            use crate::routes::extract::{ExtractRequest, ExtractStartResponse, prepare_extract};
            let req: ExtractRequest =
                serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
            // Same validation + SSRF preflight + template as POST /v1/extract.
            let prepared = prepare_extract(state, req)
                .await
                .map_err(|e| format!("{e}"))?;
            let urls = prepared.valid_count;
            let id = state
                .start_extract_job(prepared.entries, prepared.template)
                .await;
            // Same shape as POST /v1/extract (single source), so this in-server
            // path and the proxy pass-through can never drift from the schema.
            serde_json::to_value(ExtractStartResponse {
                success: true,
                id: id.to_string(),
                status: "processing".to_string(),
                urls,
            })
            .map_err(|e| format!("serialize error: {e}"))
        }
        "crw_check_extract_status" => {
            use crate::routes::extract::get_extract_status;
            let id_str = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or("missing required parameter: id")?;
            let id: Uuid = id_str
                .parse()
                .map_err(|_| format!("invalid extract id: {id_str}"))?;
            let response = get_extract_status(state, id)
                .await
                .map_err(|e| format!("{e}"))?;
            serde_json::to_value(response).map_err(|e| format!("serialize error: {e}"))
        }
        "crw_cancel_extract" => {
            use crate::routes::extract::cancel_extract_status;
            let id_str = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or("missing required parameter: id")?;
            let id: Uuid = id_str
                .parse()
                .map_err(|_| format!("invalid extract id: {id_str}"))?;
            let response = cancel_extract_status(state, id)
                .await
                .map_err(|e| format!("{e}"))?;
            serde_json::to_value(response).map_err(|e| format!("serialize error: {e}"))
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

            // Optional ScrapeRequest-shaped fields (formats/jsonSchema/parsers).
            let req: ScrapeRequest = serde_json::from_value(args.clone()).unwrap_or_default();
            state
                .check_llm_access(scrape_needs_llm(&req), None)
                .map_err(|e| format!("{e}"))?;
            let llm_config = state.config.extraction.llm.as_ref();
            let filename = args
                .get("filename")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let source = crw_crawl::pdf::PdfSource {
                source_url: format!("upload://{}", filename.as_deref().unwrap_or("document")),
                status_code: 200,
                elapsed_ms: 0,
                source_filename: filename,
            };
            let mut data = crw_crawl::pdf::convert_pdf_bytes_strict(bytes, &req, source)
                .await
                .map_err(|(crw_err, _)| format!("{crw_err}"))?;
            crw_crawl::pdf::apply_llm_formats(&mut data, &req, llm_config)
                .await
                .map_err(|e| format!("{e}"))?;
            serde_json::to_value(&data).map_err(|e| format!("serialize error: {e}"))
        }
        _ => Err(format!("unknown tool: {tool_name}")),
    }
}

pub async fn handle_request(state: &AppState, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
    // Handle common protocol methods via shared logic. `crw_search` is advertised
    // only when a SearXNG backend is configured, the extract tools unless
    // `[mcp] hide_extract_without_llm` hides them.
    match handle_protocol_method(
        SERVER_NAME,
        SERVER_VERSION,
        &req,
        false,
        state.searxng.is_some(),
        state.config.mcp_extract_available(),
        crw_core::mcp::ToolDefaults {
            default_max_length: state.config.mcp.default_max_length,
            crawl_max_depth: state.config.crawler.default_max_depth,
            crawl_max_pages: state.config.crawler.default_max_pages,
        },
    ) {
        ProtocolResult::Response(resp) => return Some(resp),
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
            // Unknown tool name → JSON-RPC -32602 (not an isError execution result).
            if !crw_core::mcp::is_known_tool(tool_name, false) {
                return Some(JsonRpcResponse::error(
                    id,
                    -32602,
                    format!("unknown tool: {tool_name}"),
                ));
            }

            let arguments = req.params.get("arguments").cloned().unwrap_or(json!({}));

            // Bound the result at the MCP layer (driven by the call's own
            // maxLength/limit args, else `[mcp] default_max_length`) before it
            // reaches the model's context.
            let default_max_length = state.config.mcp.default_max_length;
            let result = call_tool(state, tool_name, arguments.clone())
                .await
                .map(|v| crw_core::mcp::apply_bounds(tool_name, &arguments, default_max_length, v));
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

/// POST /mcp — Streamable HTTP MCP transport.
/// Handles JSON-RPC 2.0 requests over HTTP POST.
pub async fn mcp_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> impl IntoResponse {
    // Validate content type
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !content_type.contains("application/json") {
        return (
            StatusCode::BAD_REQUEST,
            [("content-type", "application/json")],
            serde_json::to_string(&JsonRpcResponse::error(
                Value::Null,
                -32700,
                "Content-Type must be application/json".into(),
            ))
            .unwrap(),
        );
    }

    // MCP 2025-06-18 requires clients to send `MCP-Protocol-Version` on every
    // post-initialize request. We TOLERATE it: read for observability, never
    // reject on presence, absence, or mismatch. Hard validation is deferred
    // until client adoption is confirmed. Do NOT add a reject branch here
    // without updating the header-tolerance test in tests/mcp.rs.
    let _client_protocol = headers
        .get("mcp-protocol-version")
        .and_then(|v| v.to_str().ok());

    let req: JsonRpcRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::OK,
                [("content-type", "application/json")],
                serde_json::to_string(&JsonRpcResponse::error(
                    Value::Null,
                    -32700,
                    format!("parse error: {e}"),
                ))
                .unwrap(),
            );
        }
    };

    match handle_request(&state.for_request(&headers), req).await {
        Some(resp) => (
            StatusCode::OK,
            [("content-type", "application/json")],
            serde_json::to_string(&resp).unwrap(),
        ),
        // Notification — no response body, return 202 Accepted
        None => (
            StatusCode::ACCEPTED,
            [("content-type", "application/json")],
            String::new(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crw_core::types::{BlockOutcome, ScrapeData};

    fn blocked(vendor: &str) -> ScrapeData {
        ScrapeData {
            markdown: Some("page text".into()),
            block: Some(BlockOutcome {
                vendor: vendor.into(),
                reason: "reason".into(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_wall_is_a_tool_error() {
        for vendor in ["generic_block", "cloudflare"] {
            let err = wall_error(&blocked(vendor)).expect(vendor);
            assert!(err.contains("anti-bot"), "{vendor}: {err}");
        }
    }

    /// Same exemption as the CLI: these are pages we did fetch, and an MCP
    /// caller has always received them as data.
    #[test]
    fn structural_and_parked_verdicts_stay_data() {
        for vendor in ["structural_failure", "parked_domain"] {
            assert_eq!(wall_error(&blocked(vendor)), None, "{vendor}");
        }
        assert_eq!(wall_error(&ScrapeData::default()), None);
    }

    /// A PDF the origin refused with a hard-block status is `http_error` on the
    /// route, body kept, so the tool returns it as data too.
    #[test]
    fn a_pdf_the_origin_refused_is_returned_as_data() {
        let mut data = blocked("generic_block");
        data.block = Some(BlockOutcome::unrenderable_pdf(403));
        data.metadata.status_code = 403;
        assert_eq!(wall_error(&data), None);
    }
}
