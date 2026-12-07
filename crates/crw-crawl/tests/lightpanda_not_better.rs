//! `scrape_url`'s second-chance escalation can get its body from LightPanda, which
//! the ladder accepts and `accept_js_retry` then rejects as not better than the
//! thin first fetch. The page must then reach the tier above LightPanda instead of
//! shipping the thin body: the ladder stopped at LightPanda, so nothing else ever
//! rendered it.

use std::sync::Arc;

use crw_core::Deadline;
use crw_core::config::{ExtractionConfig, RendererConfig, RendererMode, StealthConfig};
use crw_core::types::{AttemptResult, OutputFormat, RenderAttempt, ScrapeData, ScrapeRequest};
use crw_renderer::FallbackRenderer;
use crw_renderer::attempts::{AttemptRecorder, REQUEST_RENDER_ATTEMPTS};
use crw_renderer::test_utils::StaticTier;
use crw_renderer::traits::PageFetcher;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The shape of the page that motivated this (news.mingpao.com): a first fetch
/// whose markdown clears the 100-byte floor but is low quality (a menu, no
/// sentences) inside a large document, so the quality trigger escalates it. No
/// `<script>`, so the ladder keeps the HTTP body in round 1 and the escalation in
/// `scrape_url` is the one that reaches LightPanda.
fn thin_origin() -> String {
    let rows: String = (1..=24)
        .map(|i| {
            format!(
                "<tr><td>{i:02}:{:02}</td><td>HK{i}</td><td>{}</td></tr>",
                i * 2,
                i * 37
            )
        })
        .collect();
    format!(
        "<html><head><style>{}</style></head><body><main><table>{rows}</table></main></body></html>",
        ".x{color:#000}".repeat(500)
    )
}

/// Real prose, so the ladder accepts it as a rendered page, but its markdown
/// stays under the 2000-byte floor `accept_js_retry` applies to a LightPanda
/// body, so the escalation rejects it as not better.
const LIGHTPANDA_BODY: &str = "<html><body><p>The regional desk publishes its \
    morning summary here once the overnight wires have been checked. Readers \
    can find the full stories in the sections listed above, and the archive \
    keeps every edition from the last ten years.</p><p>Corrections are noted \
    at the foot of each article, with the time they were made and the reason \
    given by the editor responsible for the page.</p></body></html>";

const ARTICLE_MARKER: &str = "harbour authority confirmed";

fn chrome_body() -> String {
    let para = format!(
        "<p>The {ARTICLE_MARKER} on Tuesday that the eastern pier will reopen to \
         ferry traffic next month, after a survey found the pilings sound. Operators \
         expect the morning crossings to return first, with the full timetable \
         restored by the end of the season.</p>"
    );
    format!(
        "<html><body><article><h1>Pier to reopen</h1>{}</article></body></html>",
        para.repeat(8)
    )
}

fn renderer(hedge: bool) -> Arc<FallbackRenderer> {
    renderer_with_chrome(hedge, 200, chrome_body())
}

fn renderer_with_chrome(
    hedge: bool,
    chrome_status: u16,
    chrome_html: String,
) -> Arc<FallbackRenderer> {
    renderer_with(
        hedge,
        LIGHTPANDA_BODY.to_string(),
        chrome_status,
        chrome_html,
    )
}

fn renderer_with(
    hedge: bool,
    lightpanda_html: String,
    chrome_status: u16,
    chrome_html: String,
) -> Arc<FallbackRenderer> {
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    cfg.chrome_hedge = hedge;
    let tier = |name: &'static str, status_code: u16, html: String| {
        Arc::new(StaticTier {
            name,
            status_code,
            html,
            truncated: false,
            budget_settled: false,
        }) as Arc<dyn PageFetcher>
    };
    Arc::new(
        FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .expect("renderer builds")
            .with_js_tiers(vec![
                tier("lightpanda", 200, lightpanda_html),
                tier("chrome", chrome_status, chrome_html),
            ]),
    )
}

async fn origin() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(thin_origin(), "text/html"))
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

/// Runs the scrape inside a recorder, the way `/v1/scrape` does, so the
/// attempt chain is filled in.
async fn scrape(renderer: &Arc<FallbackRenderer>, req: &ScrapeRequest) -> ScrapeData {
    REQUEST_RENDER_ATTEMPTS
        .scope(AttemptRecorder::new(), async {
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
            .expect("scrape succeeds")
        })
        .await
}

fn attempts(data: &ScrapeData) -> &[RenderAttempt] {
    &data.render_attempts
}

fn lightpanda_rejected_not_better(data: &ScrapeData) -> bool {
    attempts(data).iter().any(|a| {
        a.tier == "lightpanda"
            && a.round == 2
            && a.result == AttemptResult::Rejected
            && a.reason.as_deref() == Some("notBetter")
    })
}

fn assert_chrome_served_the_article(data: &ScrapeData) {
    // The path under test was exercised: LightPanda answered the escalation and
    // was turned down, rather than skipped or failed.
    assert!(
        lightpanda_rejected_not_better(data),
        "precondition: LightPanda's round-2 body was rejected as notBetter: {:?}",
        attempts(data)
    );
    assert_eq!(
        data.metadata.rendered_with.as_deref(),
        Some("chrome"),
        "the page went past LightPanda: {:?}",
        attempts(data)
    );
    assert!(
        data.markdown
            .as_deref()
            .is_some_and(|m| m.contains(ARTICLE_MARKER)),
        "the article is the body shipped: {:?}",
        data.markdown
    );
    let served: Vec<_> = attempts(data).iter().filter(|a| a.served).collect();
    assert_eq!(served.len(), 1, "one served attempt: {:?}", attempts(data));
    assert_eq!(served[0].tier, "chrome");
    assert_eq!(served[0].round, 3, "{:?}", attempts(data));
}

#[tokio::test]
async fn a_lightpanda_escalation_rejected_as_not_better_reaches_chrome() {
    let server = origin().await;
    let data = scrape(&renderer(false), &request(format!("{}/", server.uri()))).await;
    assert_chrome_served_the_article(&data);
}

/// With the hedge on, LightPanda and Chrome race and an acceptable LightPanda
/// body wins even when Chrome also finished. The Chrome body the hedge dropped
/// is the one the page needed, so round 3 still has to render it.
#[tokio::test]
async fn the_page_reaches_chrome_even_when_lightpanda_won_the_hedge() {
    let server = origin().await;
    let data = scrape(&renderer(true), &request(format!("{}/", server.uri()))).await;
    assert_chrome_served_the_article(&data);
}

/// Round 3 meeting a wall changes nothing about the response: the first body
/// ships, as it does today, and no new "JS escalation failed" warning appears
/// for a retry the caller never asked for.
#[tokio::test]
async fn a_walled_chrome_retry_keeps_the_first_body_and_adds_no_warning() {
    const WALL: &str = "<html><head><title>Security Check</title></head><body>\
        <h1>Security Check</h1><p>Checking your browser before accessing the site</p>\
        </body></html>";
    let server = origin().await;
    let data = scrape(
        &renderer_with_chrome(false, 403, WALL.to_string()),
        &request(format!("{}/", server.uri())),
    )
    .await;
    assert!(
        lightpanda_rejected_not_better(&data),
        "{:?}",
        attempts(&data)
    );
    assert!(
        attempts(&data)
            .iter()
            .any(|a| a.tier == "chrome" && a.round == 3),
        "the retry ran: {:?}",
        attempts(&data)
    );
    assert_eq!(data.metadata.rendered_with.as_deref(), Some("http"));
    assert!(
        !data
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("JS escalation failed")),
        "{:?}",
        data.warning
    );
}

/// When LightPanda renders the same text the first fetch already had, the page
/// does not depend on JavaScript and Chrome has nothing to add: the first body
/// ships without a round 3 render.
#[tokio::test]
async fn a_lightpanda_render_that_adds_no_text_is_not_retried_with_chrome() {
    let server = origin().await;
    let data = scrape(
        &renderer_with(false, thin_origin(), 200, chrome_body()),
        &request(format!("{}/", server.uri())),
    )
    .await;
    assert!(
        lightpanda_rejected_not_better(&data),
        "{:?}",
        attempts(&data)
    );
    assert!(
        !attempts(&data).iter().any(|a| a.round == 3),
        "no round 3: {:?}",
        attempts(&data)
    );
    assert_eq!(data.metadata.rendered_with.as_deref(), Some("http"));
}
