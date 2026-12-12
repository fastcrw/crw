//! An origin that answers 2xx with an empty body, to plain HTTP and to every
//! browser tier, used to end as `Timeout(<request budget>)` once the browser
//! tiers' partial snapshots extracted to nothing. Nothing about it is slow, so
//! `/v1/scrape` now answers it as no usable content. A page that is just slow
//! (it ships a script that could still render something) keeps the timeout, and
//! so does every surface that records no attempt chain.

use std::sync::Arc;

use crw_core::Deadline;
use crw_core::config::{ExtractionConfig, RendererConfig, RendererMode, StealthConfig};
use crw_core::error::{CrwError, CrwResult};
use crw_core::types::{
    ChangeTrackingMode, ChangeTrackingOptions, OutputFormat, STRUCTURAL_FAILURE_VENDOR, ScrapeData,
    ScrapeRequest,
};
use crw_renderer::FallbackRenderer;
use crw_renderer::attempts::{AttemptRecorder, REQUEST_RENDER_ATTEMPTS};
use crw_renderer::test_utils::StaticTier;
use crw_renderer::traits::PageFetcher;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// What Chrome serializes for an empty response body.
const EMPTY_DOM: &str = "<html><head></head><body></body></html>";

/// An app shell whose bundle had not rendered when the budget fired.
const SLOW_SHELL: &str = "<html><head><script src=\"/app.js\"></script></head><body><div id=\"root\"></div></body></html>";

/// Both browser tiers hand back `html` as a partial snapshot taken when the
/// navigation budget ran out.
fn renderer(html: &str) -> Arc<FallbackRenderer> {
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
            html: html.to_string(),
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

fn request(url: String) -> ScrapeRequest {
    ScrapeRequest {
        url,
        formats: vec![OutputFormat::Markdown],
        max_age: Some(0),
        ..Default::default()
    }
}

async fn scrape_req(
    renderer: &Arc<FallbackRenderer>,
    req: &ScrapeRequest,
) -> CrwResult<ScrapeData> {
    crw_crawl::single::scrape_url(
        req,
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

async fn scrape_inner(renderer: &Arc<FallbackRenderer>, url: String) -> CrwResult<ScrapeData> {
    scrape_req(renderer, &request(url)).await
}

/// The way `/v1/scrape` runs it: inside an attempt recorder.
async fn scrape_recorded(renderer: &Arc<FallbackRenderer>, url: String) -> CrwResult<ScrapeData> {
    REQUEST_RENDER_ATTEMPTS
        .scope(AttemptRecorder::new(), scrape_inner(renderer, url))
        .await
}

fn assert_timeout(r: CrwResult<ScrapeData>) {
    match r {
        Err(CrwError::Timeout(ms)) => assert_eq!(ms, 30_000),
        Err(e) => panic!("expected the timeout, got {e:?}"),
        Ok(d) => panic!(
            "expected the timeout, got a page: block {:?}, attempts {:?}",
            d.block, d.render_attempts
        ),
    }
}

#[tokio::test]
async fn an_empty_origin_is_no_content_not_a_timeout() {
    let server = origin("\r\n").await;
    let data = scrape_recorded(&renderer(EMPTY_DOM), format!("{}/", server.uri()))
        .await
        .expect("answered as a page with a verdict, not an error");
    let block = data.block.as_ref().expect("a verdict is stamped");
    assert_eq!(block.vendor, STRUCTURAL_FAILURE_VENDOR);
    assert!(
        block
            .message()
            .contains("empty document: HTTP 200 with no body"),
        "{}",
        block.message()
    );
    assert!(!data.unclearable_wall, "not a wall");
    assert!(data.markdown.as_deref().unwrap_or("").trim().is_empty());
    assert!(
        data.render_attempts
            .iter()
            .any(|a| a.tier == "http" && a.reason.as_deref() == Some("emptyBody")),
        "precondition: the HTTP tier saw the empty body: {:?}",
        data.render_attempts
    );
}

#[tokio::test]
async fn an_empty_origin_outside_v1_scrape_keeps_the_timeout() {
    let server = origin("").await;
    assert_timeout(scrape_inner(&renderer(EMPTY_DOM), format!("{}/", server.uri())).await);
}

#[tokio::test]
async fn a_browser_shell_still_loading_keeps_the_timeout() {
    // Plain HTTP got nothing, but the browser got a bundle that had not run
    // yet: more time could have rendered the page.
    let server = origin("").await;
    assert_timeout(scrape_recorded(&renderer(SLOW_SHELL), format!("{}/", server.uri())).await);
}

#[tokio::test]
async fn a_slow_page_with_a_body_keeps_the_timeout() {
    // The HTTP tier got a body (an app shell), so the origin is not empty and
    // the browsers simply ran out of time on it.
    let server = origin(SLOW_SHELL).await;
    assert_timeout(scrape_recorded(&renderer(EMPTY_DOM), format!("{}/", server.uri())).await);
}

#[tokio::test]
async fn an_empty_origin_runs_no_change_tracking() {
    // It used to end as an error before change tracking; a verdict with no
    // content must not start diffing (or, in json mode, calling a model) now.
    let server = origin("").await;
    let mut req = request(format!("{}/", server.uri()));
    req.formats.push(OutputFormat::ChangeTracking);
    req.change_tracking = Some(ChangeTrackingOptions {
        modes: vec![ChangeTrackingMode::GitDiff],
        ..Default::default()
    });
    let data = REQUEST_RENDER_ATTEMPTS
        .scope(
            AttemptRecorder::new(),
            scrape_req(&renderer(EMPTY_DOM), &req),
        )
        .await
        .expect("answered as a page with a verdict");
    assert!(data.block.is_some());
    assert!(data.change_tracking.is_none(), "{:?}", data.change_tracking);
}
