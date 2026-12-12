//! Two origin-side failures through the real router, each of which used to
//! leave as the wrong class: a redirect loop (a 502 `http_error`, as if our
//! gateway failed) and an Imperva block page no browser got past (a 504
//! `timeout`, telling the caller to raise a budget that cannot help). Only the browser
//! tier is stubbed.

use std::sync::Arc;

use axum::http::StatusCode;
use axum_test::TestServer;
use crw_core::config::{AppConfig, RendererConfig, RendererMode, StealthConfig};
use crw_renderer::FallbackRenderer;
use crw_renderer::test_utils::StaticTier;
use crw_renderer::traits::PageFetcher;
use crw_server::app::create_app;
use crw_server::state::AppState;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// What www.apa.org answers a plain GET with.
const INCAPSULA_STUB: &str = "<html>\n<head>\n<META NAME=\"robots\" CONTENT=\"noindex,nofollow\">\n\
    <script src=\"/_Incapsula_Resource?SWJIYLWA=5074a744e2e3d891814e9a2dace20bd4\">\n\
    </script>\n<body>\n</body></html>";

/// What the browsers serialize on the live site: Imperva's own block page.
const INCAPSULA_BLOCK_DOM: &str = "<html><head></head><body><iframe id=\"main-iframe\" \
    src=\"/_Incapsula_Resource?CWUDNSAI=24&incident_id=575000300123456789\">Request unsuccessful. \
    Incapsula incident ID: 575000300123456789-123456789012345678</iframe></body></html>";

/// The real router over a real HTTP tier, plus browser tiers that hand back a
/// budget-cut snapshot of Imperva's block page when `walled_browser` is set.
fn app(walled_browser: bool) -> TestServer {
    // SAFETY: every test in this file sets the same value before any request.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let config: AppConfig = toml::from_str("").unwrap();
    let mut state = AppState::new(config).expect("AppState::new failed");
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    cfg.chrome_hedge = false;
    let mut renderer = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
        .expect("renderer builds");
    if walled_browser {
        let tier = |name: &'static str| {
            Arc::new(StaticTier {
                name,
                status_code: 200,
                html: INCAPSULA_BLOCK_DOM.to_string(),
                truncated: true,
                budget_settled: false,
            }) as Arc<dyn PageFetcher>
        };
        renderer = renderer.with_js_tiers(vec![tier("lightpanda"), tier("chrome")]);
    }
    state.renderer = Arc::new(renderer);
    TestServer::new(create_app(state))
}

async fn scrape(s: &TestServer, url: &str) -> (StatusCode, Value) {
    let r = s
        .post("/v1/scrape")
        .json(&json!({"url": url, "formats": ["markdown"]}))
        .await;
    (r.status_code(), r.json())
}

#[tokio::test]
async fn a_redirect_loop_is_a_422_target_unreachable_not_a_502() {
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/loop"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
        .mount(&origin)
        .await;

    let (status, body) = scrape(&app(false), &format!("{}/loop", origin.uri())).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["errorCode"], "target_unreachable", "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.contains("redirects in a loop")),
        "{body}"
    );
}

#[tokio::test]
async fn an_imperva_block_page_is_a_200_anti_bot_block_not_a_504_timeout() {
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(INCAPSULA_STUB, "text/html"))
        .mount(&origin)
        .await;

    let (status, body) = scrape(&app(true), &format!("{}/", origin.uri())).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["errorCode"], "anti_bot", "{body}");
    assert_eq!(body["data"]["block"]["vendor"], "imperva", "{body}");
}
