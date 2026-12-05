//! `renderAttempts` through the real router: `/v1/scrape` carries the chain of
//! renderer tiers it tried, and no other surface does.
//!
//! The origin is a mock serving an empty SPA shell, so the scrape needs a
//! browser. LightPanda returns a near-empty body and Chrome a real article,
//! which is the "LightPanda failed, Chrome solved it" case the field exists
//! to record.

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

const SPA_SHELL: &str = "<!doctype html><html><head><title>app</title></head>\
    <body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>";

fn tier(name: &'static str, html: String) -> Arc<dyn PageFetcher> {
    Arc::new(StaticTier {
        name,
        status_code: 200,
        html,
        truncated: false,
        budget_settled: false,
    })
}

/// The real router over a real HTTP tier, with a LightPanda that returns a
/// thin body and a Chrome that returns the article.
fn app() -> TestServer {
    // SAFETY: set before any request runs; wiremock binds to loopback, which
    // the SSRF guard rejects by default. Every test here sets the same value.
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
    let article = format!(
        "<html><head><title>Story</title></head><body><article><h1>Solved by chrome</h1><p>{}</p></article></body></html>",
        "The full story text rendered by the browser. ".repeat(20)
    );
    let renderer = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
        .expect("renderer builds")
        .with_js_tiers(vec![
            tier(
                "lightpanda",
                "<html><body><p>Loading</p></body></html>".to_string(),
            ),
            tier("chrome", article),
        ]);
    state.renderer = Arc::new(renderer);
    TestServer::new(create_app(state))
}

async fn spa_origin() -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SPA_SHELL, "text/html"))
        .mount(&server)
        .await;
    let url = format!("{}/app", server.uri());
    (server, url)
}

fn scrape_body(url: &str) -> Value {
    json!({"url": url, "formats": ["markdown"], "renderJs": true})
}

#[tokio::test]
async fn v1_scrape_records_lightpanda_failing_and_chrome_serving() {
    let (_origin, url) = spa_origin().await;
    let s = app();
    let r = s.post("/v1/scrape").json(&scrape_body(&url)).await;
    r.assert_status(StatusCode::OK);
    let body: Value = r.json();
    let data = &body["data"];
    assert_eq!(data["metadata"]["renderedWith"], "chrome", "{body}");
    assert!(
        data["markdown"]
            .as_str()
            .is_some_and(|m| m.contains("Solved by chrome")),
        "{body}"
    );

    let attempts = data["renderAttempts"]
        .as_array()
        .unwrap_or_else(|| panic!("no renderAttempts on /v1/scrape: {body}"));
    let lp = attempts
        .iter()
        .find(|a| a["tier"] == "lightpanda")
        .unwrap_or_else(|| panic!("lightpanda not recorded: {attempts:?}"));
    assert_eq!(lp["result"], "rejected", "{attempts:?}");
    assert!(lp["reason"].is_string(), "a rejection says why: {lp}");
    assert!(lp.get("served").is_none(), "{lp}");

    let served: Vec<&Value> = attempts.iter().filter(|a| a["served"] == true).collect();
    assert_eq!(served.len(), 1, "exactly one served attempt: {attempts:?}");
    assert_eq!(served[0]["tier"], "chrome");
    assert_eq!(served[0]["result"], "accepted");
    for a in attempts {
        assert_eq!(a["round"], 1, "{a}");
        assert!(a["ms"].is_u64(), "{a}");
    }
}

/// Only `/v1/scrape` opens the recorder, so batch pages and the Firecrawl
/// compatible surface keep the shape they had.
#[tokio::test]
async fn no_other_surface_carries_render_attempts() {
    let (_origin, url) = spa_origin().await;
    let s = app();

    let v2: Value = s.post("/v2/scrape").json(&scrape_body(&url)).await.json();
    assert!(v2["data"].is_object(), "{v2}");
    assert!(v2["data"].get("renderAttempts").is_none(), "{v2}");

    for prefix in ["/v1", "/v2"] {
        let started: Value = s
            .post(&format!("{prefix}/batch/scrape"))
            .json(&json!({"urls": [url], "formats": ["markdown"], "renderJs": true}))
            .await
            .json();
        let id = started["id"].as_str().expect("a batch id").to_string();
        let status = format!("{prefix}/batch/scrape/{id}");
        let mut done = Value::Null;
        for _ in 0..300 {
            let b: Value = s.get(&status).await.json();
            if b["status"] == "completed" {
                done = b;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let doc = &done["data"][0];
        assert!(doc.is_object(), "{prefix} batch did not finish: {done}");
        assert!(doc.get("renderAttempts").is_none(), "{prefix}: {doc}");
    }
}
