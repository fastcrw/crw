//! `[crawler] default_max_depth` / `default_max_pages` reach a crawl started
//! through the real router (`/v1/crawl`, `/v2/crawl` and the MCP `crw_crawl`
//! tool), and `tools/list` states those values (issue #948).
//!
//! Before the fix the crawl read hard-coded 2 / 100 and ignored the config,
//! while the `crw_crawl` schema claimed a default of 10 pages.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum_test::TestServer;
use crw_core::config::{AppConfig, RendererConfig, RendererMode, StealthConfig};
use crw_renderer::FallbackRenderer;
use crw_server::app::create_app;
use crw_server::state::AppState;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The same site as the crw-crawl integration test: `/` links to `/a` and
/// `/b`; `/a` links to `/deep` (depth 2).
async fn site() -> MockServer {
    let server = MockServer::start().await;
    let base = server.uri();
    let pages = [
        (
            "/",
            format!(
                r#"<html><body><h1>Home</h1><a href="{base}/a">A</a><a href="{base}/b">B</a></body></html>"#
            ),
        ),
        (
            "/a",
            format!(r#"<html><body><h1>A</h1><a href="{base}/deep">Deep</a></body></html>"#),
        ),
        (
            "/b",
            "<html><body><h1>B</h1><p>leaf page b</p></body></html>".to_string(),
        ),
        (
            "/deep",
            "<html><body><h1>Deep</h1><p>depth two page</p></body></html>".to_string(),
        ),
    ];
    for (p, body) in pages {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/html"))
            .mount(&server)
            .await;
    }
    server
}

/// Test app with the given `[crawler]` config appended to the base TOML.
fn app(crawler_toml: &str) -> TestServer {
    // SAFETY: every test in this file sets the same value before any request.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let toml = format!("[server]\nrate_limit_rps = 0\n{crawler_toml}");
    let config: AppConfig = toml::from_str(&toml).expect("config parses");
    let mut state = AppState::new(config).expect("AppState::new failed");
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    cfg.chrome_hedge = false;
    state.renderer = Arc::new(
        FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .expect("renderer builds"),
    );
    TestServer::new(create_app(state))
}

/// Poll a crawl job until it finishes; its documents (sorted by URL path).
async fn finished_paths(s: &TestServer, route: &str, base: &str) -> Vec<String> {
    for _ in 0..200 {
        let body: Value = s.get(route).await.json();
        if body["status"] == "completed" {
            let mut paths: Vec<String> = body["data"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|d| {
                    d["metadata"]["sourceURL"]
                        .as_str()
                        .unwrap_or_default()
                        .trim_start_matches(base)
                        .to_string()
                })
                .collect();
            paths.sort();
            return paths;
        }
        assert_ne!(body["status"], "failed", "{body}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{route} did not finish");
}

fn crawl_id(body: &Value) -> String {
    body["id"].as_str().expect("crawl id").to_string()
}

/// `POST /v1/crawl` with no `maxPages` / `maxDepth` uses the configured
/// `[crawler]` defaults (1 level, 2 pages) instead of 2 / 100: the crawl stops
/// at two pages and never reaches the depth-2 `/deep` page.
#[tokio::test]
async fn v1_crawl_omitted_limits_use_the_configured_crawler_defaults() {
    let site = site().await;
    let base = site.uri();
    let s = app("[crawler]\ndefault_max_depth = 1\ndefault_max_pages = 2\n");

    let resp = s
        .post("/v1/crawl")
        .json(&json!({"url": format!("{base}/")}))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    let id = crawl_id(&resp.json());
    let paths = finished_paths(&s, &format!("/v1/crawl/{id}"), &base).await;

    assert_eq!(
        paths.len(),
        2,
        "default_max_pages=2 must cap the crawl: {paths:?}"
    );
    assert!(
        !paths.contains(&"/deep".to_string()),
        "default_max_depth=1 must stop before depth 2: {paths:?}"
    );
}

/// A request that names its own `maxPages` / `maxDepth` still wins over the
/// configured defaults.
#[tokio::test]
async fn v1_crawl_explicit_limits_override_the_configured_crawler_defaults() {
    let site = site().await;
    let base = site.uri();
    let s = app("[crawler]\ndefault_max_depth = 1\ndefault_max_pages = 1\n");

    let resp = s
        .post("/v1/crawl")
        .json(&json!({"url": format!("{base}/"), "maxDepth": 2, "maxPages": 4}))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    let id = crawl_id(&resp.json());
    let paths = finished_paths(&s, &format!("/v1/crawl/{id}"), &base).await;

    assert_eq!(paths.len(), 4, "explicit maxPages=4 must win: {paths:?}");
    assert!(paths.contains(&"/deep".to_string()), "{paths:?}");
}

/// The Firecrawl-compatible `/v2/crawl` shape (and its `/firecrawl/v2` mount)
/// shares the same job path, so it honours the configured defaults too.
#[tokio::test]
async fn v2_crawl_omitted_limits_use_the_configured_crawler_defaults() {
    let site = site().await;
    let base = site.uri();
    let s = app("[crawler]\ndefault_max_depth = 1\ndefault_max_pages = 2\n");

    for mount in ["/v2", "/firecrawl/v2"] {
        let resp = s
            .post(&format!("{mount}/crawl"))
            .json(&json!({"url": format!("{base}/")}))
            .await;
        assert_eq!(resp.status_code(), StatusCode::OK, "{mount}");
        let id = crawl_id(&resp.json());
        let paths = finished_paths(&s, &format!("{mount}/crawl/{id}"), &base).await;
        assert_eq!(paths.len(), 2, "{mount}: {paths:?}");
        assert!(!paths.contains(&"/deep".to_string()), "{mount}: {paths:?}");
    }
}

fn mcp_request(method: &str, id: Value, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    })
}

/// `tools/list` over the MCP endpoint states the deployment's crawl defaults
/// in the `crw_crawl` schema instead of a hard-coded "default 10".
#[tokio::test]
async fn mcp_tools_list_states_the_configured_crawl_defaults() {
    let s = app("[crawler]\ndefault_max_depth = 3\ndefault_max_pages = 25\n");

    let resp = s
        .post("/mcp")
        .content_type("application/json")
        .json(&mcp_request("tools/list", json!(1), json!({})))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    let body: Value = resp.json();
    let crawl = body["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|t| t["name"] == "crw_crawl")
        .expect("crw_crawl tool");
    let props = &crawl["inputSchema"]["properties"];
    assert_eq!(
        props["maxDepth"]["description"],
        json!("Max crawl depth (default 3)")
    );
    assert_eq!(
        props["maxPages"]["description"],
        json!("Max pages (default 25)")
    );
}

/// `tools/call crw_crawl` starts a job through the same `start_crawl_job`
/// path, so a call that omits `maxPages` / `maxDepth` honours the config too.
#[tokio::test]
async fn mcp_crw_crawl_omitted_limits_use_the_configured_crawler_defaults() {
    let site = site().await;
    let base = site.uri();
    let s = app("[crawler]\ndefault_max_depth = 1\ndefault_max_pages = 2\n");

    let resp = s
        .post("/mcp")
        .content_type("application/json")
        .json(&mcp_request(
            "tools/call",
            json!(2),
            json!({"name": "crw_crawl", "arguments": {"url": format!("{base}/")}}),
        ))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    let body: Value = resp.json();
    let text = body["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result text");
    let started: Value = serde_json::from_str(text).expect("crawl start json");
    assert_eq!(started["success"], json!(true), "{text}");
    let id = crawl_id(&started);
    let paths = finished_paths(&s, &format!("/v1/crawl/{id}"), &base).await;

    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(!paths.contains(&"/deep".to_string()), "{paths:?}");
}
