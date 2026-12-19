//! `webBotAuth` in `scrape_url`: a signed scrape is dispatched to the signed
//! HTTP tier ahead of every other arm, and never reaches a JS tier.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crw_core::Deadline;
use crw_core::config::{
    ExtractionConfig, RendererConfig, RendererMode, StealthConfig, WebBotAuthConfig,
};
use crw_core::error::CrwResult;
use crw_core::types::{FetchResult, OutputFormat, ScrapeData, ScrapeRequest};
use crw_renderer::FallbackRenderer;
use crw_renderer::test_utils::StaticTier;
use crw_renderer::traits::PageFetcher;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// RFC 9421 appendix B.1.4 test key seed (public, from the RFC).
const TEST_SEED: &str = "n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcU";
/// An app shell: no text until its script runs, so the unsigned ladder
/// escalates it to a JS tier.
const SHELL: &str = "<html><head><script src=\"/app.js\"></script></head>\
    <body><div id=\"root\"></div></body></html>";

/// A JS tier that counts its calls.
struct CountingTier {
    inner: StaticTier,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl PageFetcher for CountingTier {
    async fn fetch(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        wait_for_ms: Option<u64>,
        deadline: Deadline,
    ) -> CrwResult<FetchResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.fetch(url, headers, wait_for_ms, deadline).await
    }
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn supports_js(&self) -> bool {
        true
    }
    async fn is_available(&self) -> bool {
        true
    }
}

/// An HTTP renderer with a counting JS tier behind it and the test key.
fn renderer(calls: Arc<AtomicUsize>) -> Arc<FallbackRenderer> {
    // SAFETY: every test in this file sets the same value.
    unsafe { std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1") };
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    cfg.chrome_hedge = false;
    let tier = CountingTier {
        inner: StaticTier {
            name: "chrome",
            status_code: 200,
            html: "<html><body><h1>Rendered</h1><p>The page after its script ran, with \
                   enough words to read as a document.</p></body></html>"
                .into(),
            truncated: false,
            budget_settled: false,
        },
        calls,
    };
    Arc::new(
        FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .unwrap()
            .with_js_tiers(vec![Arc::new(tier) as Arc<dyn PageFetcher>])
            .with_web_bot_auth(&WebBotAuthConfig {
                private_key: TEST_SEED.into(),
                signature_agent: "https://signature-agent.test".into(),
                ..Default::default()
            })
            .unwrap(),
    )
}

async fn origin(body: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body.to_string(), "text/html"))
        .mount(&server)
        .await;
    server
}

async fn scrape(
    renderer: &Arc<FallbackRenderer>,
    req: &ScrapeRequest,
    default_stealth: bool,
) -> CrwResult<ScrapeData> {
    crw_crawl::single::scrape_url(
        req,
        renderer,
        None,
        &ExtractionConfig::default(),
        "crw-test",
        default_stealth,
        None,
        Deadline::from_request_ms(20_000),
    )
    .await
}

fn request(url: String, signed: bool) -> ScrapeRequest {
    ScrapeRequest {
        url,
        formats: vec![OutputFormat::Markdown],
        max_age: Some(0),
        web_bot_auth: signed,
        ..Default::default()
    }
}

async fn requests(server: &MockServer) -> Vec<(String, bool)> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            (
                r.url.path().to_string(),
                r.headers.get("signature").is_some(),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_signed_js_shell_never_escalates_to_a_js_tier() {
    let calls = Arc::new(AtomicUsize::new(0));
    let r = renderer(calls.clone());
    let server = origin(SHELL).await;

    // Control: unsigned, the same shell goes to the JS tier.
    let _ = scrape(
        &r,
        &request(format!("{}/plain", server.uri()), false),
        false,
    )
    .await;
    assert!(
        calls.load(Ordering::SeqCst) > 0,
        "control: the shell escalates"
    );

    calls.store(0, Ordering::SeqCst);
    let _ = scrape(
        &r,
        &request(format!("{}/signed", server.uri()), true),
        false,
    )
    .await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a signed scrape reached a JS tier"
    );
    let signed: Vec<_> = requests(&server)
        .await
        .into_iter()
        .filter(|(p, _)| p != "/plain")
        .collect();
    assert_eq!(
        signed,
        vec![
            ("/robots.txt".to_string(), true),
            ("/signed".to_string(), true)
        ]
    );
}

/// `stealth: false` against a stealth-on default asks for a one-off
/// fetcher; the signed arm is checked first, so the request is still signed.
#[tokio::test]
async fn a_stealth_override_does_not_route_a_signed_scrape_around_the_signer() {
    let r = renderer(Arc::new(AtomicUsize::new(0)));
    let server = origin(
        "<html><body><h1>Page</h1><p>Plenty of words in this paragraph so the page \
         reads as a real document.</p></body></html>",
    )
    .await;
    let mut req = request(format!("{}/page", server.uri()), true);
    req.stealth = Some(false);
    scrape(&r, &req, true).await.unwrap();
    assert!(
        requests(&server)
            .await
            .contains(&("/page".to_string(), true)),
        "{:?}",
        requests(&server).await
    );
}
