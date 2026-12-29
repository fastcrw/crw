//! A crawl page that redirects onto a listed host, end to end through crw-crawl.
//!
//! The HTTP tier is real: origin A answers `/` with a 302 to origin B, so the
//! page the crawl reads is B's and its `final_url` says so. The screen is a
//! stub that lists B, because the real list matches domain names and a mock
//! origin has none.

use std::sync::Arc;

use crw_core::config::{RendererConfig, RendererMode, StealthConfig};
use crw_core::types::{CrawlRequest, CrawlState, CrawlStatus, OutputFormat};
use crw_crawl::crawl::{CrawlOptions, FinalUrlScreen, run_crawl};
use crw_renderer::FallbackRenderer;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LANDING: &str = "<html><head><title>Landing</title></head><body><h1>Landing page</h1>\
    <p>This page carries enough ordinary prose that no thin-page or wall verdict applies to it, \
    so the only thing that can refuse it is the host it ended up on.</p>\
    <a href=\"/deeper\">deeper</a></body></html>";

const DEEPER: &str = "<html><head><title>Deeper</title></head><body><h1>Deeper page</h1>\
    <p>A second ordinary page, long enough that it is never mistaken for a thin or walled one, \
    so a depth-1 crawl that follows the landing page's link counts it as a real document.</p>\
    </body></html>";

fn renderer() -> Arc<FallbackRenderer> {
    // SAFETY: set before any fetch runs; every test in this file sets the same value.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    Arc::new(
        FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .expect("renderer builds"),
    )
}

/// `/` on the first origin redirects to `/landed` on the second, which links to
/// `/deeper`. Returns both so they outlive the crawl.
async fn redirecting_origins() -> (MockServer, MockServer) {
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/landed"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(LANDING, "text/html"))
        .mount(&target)
        .await;
    let entry = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/landed", target.uri())),
        )
        .mount(&entry)
        .await;
    // The crawl resolves the landing page's relative link against the URL it
    // asked for, so `/deeper` is requested from the entry origin.
    Mock::given(method("GET"))
        .and(path("/deeper"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(DEEPER, "text/html"))
        .mount(&entry)
        .await;
    (entry, target)
}

fn lists_host_of(server: &MockServer) -> FinalUrlScreen {
    let authority = server.uri();
    Arc::new(move |final_url| final_url.starts_with(&authority))
}

async fn crawl(url: String, screen: Option<FinalUrlScreen>) -> CrawlState {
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
        req: CrawlRequest {
            url,
            max_depth: Some(1),
            max_pages: Some(5),
            formats: vec![OutputFormat::Markdown],
            only_main_content: Some(false),
            json_schema: None,
            render_js: None,
            wait_for: None,
            renderer: None,
            country: None,
            proxy_list: Vec::new(),
            proxy_rotation: None,
            headers: std::collections::HashMap::new(),
            parse_rules: None,
            markdown_include_links: None,
            markdown_include_images: None,
        },
        renderer: renderer(),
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
        default_max_depth: 2,
        default_max_pages: 100,
        http_retry_threshold_bytes: 0,
        final_url_screen: screen,
    })
    .await;
    state_rx.borrow().clone()
}

/// The hole: with no screen, the redirected page is returned and billable.
/// Kept as the baseline the refusal below is measured against.
#[tokio::test]
async fn without_a_screen_the_redirected_page_is_returned_and_billable() {
    let (entry, _target) = redirecting_origins().await;
    let state = crawl(format!("{}/", entry.uri()), None).await;

    let landed = &state.data[0];
    assert!(landed.block.is_none());
    assert!(
        landed
            .markdown
            .as_deref()
            .unwrap_or("")
            .contains("Landing page")
    );
    assert_eq!(state.blocked, 0);
}

#[tokio::test]
async fn crawl_refuses_a_page_that_redirected_onto_a_listed_host() {
    let (entry, target) = redirecting_origins().await;
    let state = crawl(format!("{}/", entry.uri()), Some(lists_host_of(&target))).await;

    assert_eq!(state.status, CrawlStatus::Completed);
    assert_eq!(
        state.data.len(),
        1,
        "no link on the listed page may be followed"
    );
    assert_eq!(state.completed, 1);
    assert_eq!(state.blocked, 1, "a refused page is never billable");
    let page = &state.data[0];
    let block = page.block.as_ref().expect("the refusal is on the page");
    assert_eq!(block.vendor, crw_core::types::BLOCKLISTED_REDIRECT_VENDOR);
    assert!(
        page.markdown.is_none(),
        "the listed host's page is not returned"
    );
    let hits = entry.received_requests().await.unwrap_or_default();
    assert!(
        hits.iter().all(|r| r.url.path() != "/deeper"),
        "the listed page's link was fetched"
    );
}

#[tokio::test]
async fn crawl_keeps_a_redirect_onto_a_clean_host() {
    let (entry, _target) = redirecting_origins().await;
    // Lists only a host this crawl never reaches.
    let screen: FinalUrlScreen = Arc::new(|final_url| final_url.contains("listed.invalid"));
    let state = crawl(format!("{}/", entry.uri()), Some(screen)).await;

    assert_eq!(state.blocked, 0);
    assert!(state.data[0].block.is_none());
    assert!(state.data[0].markdown.is_some());
}
