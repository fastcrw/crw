//! `dismissCookies` through `crw_crawl::single::scrape_url`: the real HTTP tier
//! against a mock origin and a stub Chrome tier that reports a consent outcome.
//!
//! Pins the routing around the flag, not the browser behaviour (that is the
//! Chrome-gated test in `crw-renderer`): the outcome reaches `metadata`, a
//! `failed` outcome warns, a server without a Chrome tier answers 400, a flagged
//! request is never diverted to the plain HTTP temp fetcher, and it is never
//! served from or stored in the page cache.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crw_core::Deadline;
use crw_core::config::{ExtractionConfig, RendererConfig, RendererMode, StealthConfig};
use crw_core::error::{CrwError, CrwResult};
use crw_core::types::{CookieConsent, FetchResult, ScrapeData, ScrapeRequest};
use crw_renderer::FallbackRenderer;
use crw_renderer::traits::PageFetcher;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PAGE: &str = "<html><head><title>Products</title></head><body><main>\
    <h1>Products</h1><p>Showing 36 of 85 results. Every product on this page has a long \
    description so the body is well past the thin-content floor and reads as a real page \
    rather than a placeholder or a shell.</p><ul><li>Product one</li><li>Product two</li>\
    <li>Product three</li></ul></main></body></html>";

struct CookieTier {
    consent: Option<CookieConsent>,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl PageFetcher for CookieTier {
    async fn fetch(
        &self,
        url: &str,
        _headers: &HashMap<String, String>,
        _wait_for_ms: Option<u64>,
        _deadline: Deadline,
    ) -> CrwResult<FetchResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(FetchResult {
            url: url.to_string(),
            final_url: None,
            status_code: 200,
            html: PAGE.to_string(),
            content_type: Some("text/html".to_string()),
            raw_bytes: None,
            rendered_with: Some("chrome".to_string()),
            elapsed_ms: 0,
            warning: None,
            render_decision: None,
            credit_cost: 0,
            warnings: Vec::new(),
            truncated: false,
            budget_settled: false,
            deadline_exceeded: false,
            captured_responses: Vec::new(),
            network: Vec::new(),
            screenshot: None,
            cookie_consent: self.consent,
            block: None,
            residential_bytes: None,
            actions: None,
        })
    }

    fn name(&self) -> &str {
        "chrome"
    }

    fn supports_js(&self) -> bool {
        true
    }

    async fn is_available(&self) -> bool {
        true
    }
}

fn base_renderer() -> FallbackRenderer {
    // SAFETY: set before any fetch runs; every test here sets the same value.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
        .expect("renderer builds")
}

fn renderer_with(consent: Option<CookieConsent>) -> (Arc<FallbackRenderer>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let tier = CookieTier {
        consent,
        calls: calls.clone(),
    };
    let r = base_renderer().with_js_tiers(vec![Arc::new(tier) as Arc<dyn PageFetcher>]);
    (Arc::new(r), calls)
}

async fn origin() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(PAGE.as_bytes().to_vec(), "text/html"),
        )
        .mount(&server)
        .await;
    server
}

async fn scrape(
    renderer: &Arc<FallbackRenderer>,
    req: &ScrapeRequest,
    render_js_default: Option<bool>,
) -> CrwResult<ScrapeData> {
    crw_crawl::single::scrape_url(
        req,
        renderer,
        None,
        &ExtractionConfig::default(),
        "crw-test",
        false,
        render_js_default,
        Deadline::from_request_ms(30_000),
    )
    .await
}

fn flagged(url: String) -> ScrapeRequest {
    ScrapeRequest {
        url,
        dismiss_cookies: Some(true),
        ..Default::default()
    }
}

#[tokio::test]
async fn the_tier_outcome_reaches_the_metadata() {
    for outcome in [
        CookieConsent::Rejected,
        CookieConsent::Hidden,
        CookieConsent::NotFound,
    ] {
        let server = origin().await;
        let (r, calls) = renderer_with(Some(outcome));
        let data = scrape(&r, &flagged(format!("{}/", server.uri())), None)
            .await
            .expect("a rendered page is a success");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(data.metadata.cookie_consent, Some(outcome));
        assert!(
            !data.warnings.iter().any(|w| w.contains("cookie banner")),
            "{outcome:?} must not warn: {:?}",
            data.warnings
        );
    }
}

#[tokio::test]
async fn a_failed_dismissal_warns_and_never_fails_the_scrape() {
    let server = origin().await;
    let (r, _) = renderer_with(Some(CookieConsent::Failed));
    let data = scrape(&r, &flagged(format!("{}/", server.uri())), None)
        .await
        .expect("dismissal never fails a scrape");
    assert_eq!(data.metadata.cookie_consent, Some(CookieConsent::Failed));
    assert!(
        data.warnings
            .iter()
            .any(|w| w == "cookie banner could not be dismissed"),
        "got {:?}",
        data.warnings
    );
    assert!(
        data.markdown
            .as_deref()
            .is_some_and(|m| m.contains("Product one"))
    );
}

#[tokio::test]
async fn a_server_with_no_chrome_tier_answers_400() {
    let server = origin().await;
    let r = Arc::new(base_renderer());
    let err = scrape(&r, &flagged(format!("{}/", server.uri())), None)
        .await
        .expect_err("no Chrome tier configured");
    assert!(
        matches!(&err, CrwError::InvalidRequest(m)
            if m.contains("'dismissCookies' needs a Chrome renderer tier")),
        "got {err:?}"
    );
}

/// A server with `render_js_default=false` plus a per-request stealth override
/// used to send the request to the plain HTTP temp fetcher, where the flag does
/// nothing.
#[tokio::test]
async fn a_stealth_override_does_not_divert_a_flagged_request_to_plain_http() {
    let server = origin().await;
    let (r, calls) = renderer_with(Some(CookieConsent::Rejected));
    let mut req = flagged(format!("{}/", server.uri()));
    req.stealth = Some(true);
    let data = scrape(&r, &req, Some(false)).await.expect("scrape");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the Chrome tier must have run"
    );
    assert_eq!(data.metadata.cookie_consent, Some(CookieConsent::Rejected));
    assert_eq!(data.metadata.rendered_with.as_deref(), Some("chrome"));
}

/// A dismissed render is the page a caller asked to have shaped: it is not
/// served from the cache and not stored in it.
#[tokio::test]
async fn a_flagged_render_is_never_cached() {
    let server = origin().await;
    let (r, calls) = renderer_with(Some(CookieConsent::Rejected));
    let req = flagged(format!("{}/", server.uri()));
    scrape(&r, &req, None).await.expect("first");
    scrape(&r, &req, None).await.expect("second");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the second flagged request must render again, not replay the first"
    );
}

#[tokio::test]
async fn without_the_flag_the_metadata_carries_no_consent_key() {
    let server = origin().await;
    let (r, _) = renderer_with(None);
    let mut req = flagged(format!("{}/", server.uri()));
    req.dismiss_cookies = None;
    let data = scrape(&r, &req, None).await.expect("scrape");
    assert_eq!(data.metadata.cookie_consent, None);
    let wire = serde_json::to_value(&data.metadata).unwrap();
    assert!(wire.get("cookieConsent").is_none());
}
