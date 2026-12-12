//! An Imperva/Incapsula stub (a few hundred bytes whose only content is the
//! `/_Incapsula_Resource` script) that no browser tier gets past used to end as
//! `Timeout(<request budget>)`: the browsers' partial snapshots were blank, the
//! blank snapshot was the body the scrape ended with, and the vendor marker
//! only the plain HTTP tier had seen was gone. Nothing about it is slow, so it
//! is answered as the block it is.

use std::sync::Arc;

use crw_core::Deadline;
use crw_core::config::{ExtractionConfig, RendererConfig, RendererMode, StealthConfig};
use crw_core::error::{CrwError, CrwResult};
use crw_core::types::{OutputFormat, ScrapeData, ScrapeRequest};
use crw_renderer::FallbackRenderer;
use crw_renderer::test_utils::StaticTier;
use crw_renderer::traits::PageFetcher;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// What www.apa.org answers a plain GET with: 200, 212 bytes, no content.
const INCAPSULA_STUB: &str = "<html>\n<head>\n<META NAME=\"robots\" CONTENT=\"noindex,nofollow\">\n\
    <script src=\"/_Incapsula_Resource?SWJIYLWA=5074a744e2e3d891814e9a2dace20bd4\">\n\
    </script>\n<body>\n</body></html>";

/// What Chrome serializes when the stub's script never got to render anything.
const BLANK_DOM: &str = "<html><head></head><body></body></html>";

fn renderer(browser_html: &str) -> Arc<FallbackRenderer> {
    // SAFETY: every test here sets the same value before any fetch runs.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    cfg.chrome_hedge = false;
    let tier = |name: &'static str| {
        Arc::new(StaticTier {
            name,
            status_code: 200,
            html: browser_html.to_string(),
            truncated: true,
            budget_settled: false,
        }) as Arc<dyn PageFetcher>
    };
    Arc::new(
        FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .expect("renderer builds")
            .with_js_tiers(vec![tier("lightpanda"), tier("chrome")]),
    )
}

async fn origin(body: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body.to_string(), "text/html"))
        .mount(&server)
        .await;
    server
}

async fn scrape(renderer: &Arc<FallbackRenderer>, url: String) -> CrwResult<ScrapeData> {
    let req = ScrapeRequest {
        url,
        formats: vec![OutputFormat::Markdown],
        max_age: Some(0),
        ..Default::default()
    };
    crw_crawl::single::scrape_url(
        &req,
        renderer,
        None,
        &ExtractionConfig::default(),
        "crw-test",
        false,
        None,
        Deadline::from_request_ms(30_000),
    )
    .await
}

#[tokio::test]
async fn an_imperva_stub_the_browsers_could_not_pass_is_a_block_not_a_timeout() {
    let server = origin(INCAPSULA_STUB).await;
    let data = scrape(&renderer(BLANK_DOM), format!("{}/", server.uri()))
        .await
        .unwrap_or_else(|e| panic!("answered as a blocked page, not an error: {e:?}"));
    let block = data.block.as_ref().expect("a verdict is stamped");
    assert_eq!(block.vendor, "imperva", "{}", block.message());
    assert!(data.unclearable_wall, "reported as a wall");
}

#[tokio::test]
async fn a_blank_origin_with_no_vendor_marker_keeps_the_timeout() {
    // The marker is what makes it a block. Without it nothing says why the
    // browsers came back empty, so the budget is still the honest answer.
    let server =
        origin("<html><head><script src=\"/app.js\"></script></head><body></body></html>").await;
    match scrape(&renderer(BLANK_DOM), format!("{}/", server.uri())).await {
        Err(CrwError::Timeout(ms)) => assert_eq!(ms, 30_000),
        other => panic!("expected the timeout, got {other:?}"),
    }
}
