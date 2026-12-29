//! `[crawler] default_max_depth` / `default_max_pages` end to end through
//! `run_crawl`: a crawl request that omits `maxDepth` / `maxPages` must use the
//! configured defaults instead of the hard-coded 2 / 100 (issue #948).
//!
//! The unit tests around `effective_crawl_limits` cannot catch the wiring: if
//! `run_crawl_inner` ignored the `CrawlOptions` fields again, or if the server
//! stopped passing the config values, only a crawl with real options can see it.

use std::sync::Arc;

use crw_core::config::{RendererConfig, RendererMode, StealthConfig};
use crw_core::types::{CrawlRequest, CrawlState, CrawlStatus, OutputFormat};
use crw_crawl::crawl::{CrawlOptions, run_crawl};
use crw_renderer::FallbackRenderer;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// wiremock binds to loopback, which the SSRF guard rejects by default.
fn allow_loopback() {
    // SAFETY: set before any crawl runs; tests in this file set the same value.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
}

/// An HTTP-only renderer: these tests exercise crawl limits, not JS.
async fn renderer() -> Arc<FallbackRenderer> {
    allow_loopback();
    let cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    Arc::new(
        FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .expect("renderer builds in http-only mode"),
    )
}

/// A small site: `/` links to `/a` and `/b`; `/a` links to `/deep` (depth 2).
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

fn request(url: String, max_depth: Option<u32>, max_pages: Option<u32>) -> CrawlRequest {
    CrawlRequest {
        url,
        max_depth,
        max_pages,
        formats: vec![OutputFormat::Markdown],
        only_main_content: Some(false),
        json_schema: None,
        render_js: Some(false),
        wait_for: None,
        renderer: None,
        country: None,
        proxy_list: Vec::new(),
        proxy_rotation: None,
        headers: std::collections::HashMap::new(),
        parse_rules: None,
        markdown_include_links: None,
        markdown_include_images: None,
    }
}

async fn run_with_defaults(
    req: CrawlRequest,
    default_max_depth: u32,
    default_max_pages: u32,
) -> CrawlState {
    let id = Uuid::new_v4();
    let (state_tx, state_rx) = tokio::sync::watch::channel(CrawlState {
        id,
        success: false,
        status: CrawlStatus::InProgress,
        total: 0,
        completed: 0,
        blocked: 0,
        data: Vec::new(),
        error: None,
    });
    run_crawl(CrawlOptions {
        id,
        req,
        renderer: renderer().await,
        max_concurrency: 1,
        respect_robots: false,
        requests_per_second: 100.0,
        user_agent: "crw-test",
        state_tx,
        llm_config: None,
        proxy: None,
        jitter_factor: 0.0,
        deadline_ms_per_page: 15_000,
        per_host_max_concurrent: 1,
        normalize_tables: false,
        only_main_content_default: true,
        default_max_depth,
        default_max_pages,
        http_retry_threshold_bytes: 0,
        final_url_screen: None,
    })
    .await;
    state_rx.borrow().clone()
}

fn fetched_paths(state: &CrawlState, base: &str) -> Vec<String> {
    let mut paths: Vec<String> = state
        .data
        .iter()
        .map(|d| d.metadata.source_url.trim_start_matches(base).to_string())
        .collect();
    paths.sort();
    paths
}

/// A crawl that omits `maxDepth` / `maxPages` takes the configured defaults:
/// with depth 1 and 2 pages the seed and one depth-1 page are fetched, and the
/// depth-2 link `/deep` is never visited.
#[tokio::test]
async fn omitted_limits_use_the_configured_defaults() {
    let server = site().await;
    let base = server.uri();

    let state = run_with_defaults(request(format!("{base}/"), None, None), 1, 2).await;

    assert_eq!(state.status, CrawlStatus::Completed);
    let paths = fetched_paths(&state, &base);
    assert_eq!(
        paths.len(),
        2,
        "configured default_max_pages=2 caps the crawl: {paths:?}"
    );
    assert!(
        !paths.contains(&"/deep".to_string()),
        "configured default_max_depth=1 stops at depth 1: {paths:?}"
    );
}

/// The same site with the built-in defaults (2 / 100) reaches the depth-2
/// page, proving the test above passed because of the defaults and not because
/// the site was too small.
#[tokio::test]
async fn built_in_defaults_reach_the_depth_two_page() {
    let server = site().await;
    let base = server.uri();

    let state = run_with_defaults(request(format!("{base}/"), None, None), 2, 100).await;

    let paths = fetched_paths(&state, &base);
    assert!(
        paths.contains(&"/deep".to_string()),
        "depth-2 page must be fetched with depth 2: {paths:?}"
    );
}

/// An explicit request value still wins over the configured defaults.
#[tokio::test]
async fn explicit_request_limits_override_the_configured_defaults() {
    let server = site().await;
    let base = server.uri();

    let state = run_with_defaults(request(format!("{base}/"), Some(2), Some(4)), 1, 1).await;

    let paths = fetched_paths(&state, &base);
    assert_eq!(
        paths.len(),
        4,
        "request maxPages=4 must beat default_max_pages=1: {paths:?}"
    );
}
