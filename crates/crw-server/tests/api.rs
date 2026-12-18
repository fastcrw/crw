use axum_test::TestServer;
use crw_core::config::AppConfig;
use crw_server::app::create_app;
use crw_server::state::AppState;
use serde_json::json;

fn test_app() -> TestServer {
    let config: AppConfig = toml::from_str("").unwrap();
    let state = AppState::new(config).expect("AppState::new failed");
    let app = create_app(state);
    TestServer::new(app)
}

#[tokio::test]
async fn health_endpoint_returns_ok() {
    let server = test_app();
    let resp = server.get("/health").await;
    resp.assert_status_ok();
    let json: serde_json::Value = resp.json();
    assert_eq!(json["status"], "ok");
    assert!(json["version"].is_string());
    assert!(json.get("active_crawl_jobs").is_some());
}

#[tokio::test]
async fn ready_endpoint_returns_renderers() {
    let server = test_app();
    let resp = server.get("/ready").await;
    // Status may be 200 or 503 depending on whether renderers reachable in
    // test env; we only assert the body shape carries renderer state.
    let json: serde_json::Value = resp.json();
    assert!(json["renderers"].is_object());
    assert!(json["status"].is_string());
}

#[tokio::test]
async fn scrape_endpoint_invalid_url() {
    let server = test_app();
    let resp = server
        .post("/v1/scrape")
        .json(&json!({"url": "not-a-valid-url"}))
        .await;
    resp.assert_status(axum::http::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = resp.json();
    assert_eq!(json["success"], false);
}

#[tokio::test]
async fn scrape_endpoint_ftp_url_rejected() {
    let server = test_app();
    let resp = server
        .post("/v1/scrape")
        .json(&json!({"url": "ftp://example.com/file"}))
        .await;
    resp.assert_status(axum::http::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = resp.json();
    assert_eq!(json["success"], false);
    let error = json["error"].as_str().unwrap();
    assert!(
        error.contains("http") || error.contains("https"),
        "Error should mention allowed schemes. Got: {error}"
    );
}

#[tokio::test]
async fn crawl_start_returns_job_id() {
    let server = test_app();
    let resp = server
        .post("/v1/crawl")
        .json(&json!({"url": "https://example.com"}))
        .await;
    resp.assert_status_ok();
    let json: serde_json::Value = resp.json();
    assert_eq!(json["success"], true);
    let id = json["id"].as_str().unwrap();
    // Should be a valid UUID
    assert!(
        uuid::Uuid::parse_str(id).is_ok(),
        "ID should be valid UUID: {id}"
    );
}

#[tokio::test]
async fn crawl_status_not_found() {
    let server = test_app();
    let random_uuid = uuid::Uuid::new_v4();
    let resp = server.get(&format!("/v1/crawl/{random_uuid}")).await;
    resp.assert_status(axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn crawl_start_invalid_url() {
    let server = test_app();
    let resp = server
        .post("/v1/crawl")
        .json(&json!({"url": "not-valid"}))
        .await;
    resp.assert_status(axum::http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn scrape_with_renderer_unavailable_returns_400() {
    // test_app uses default config (mode=auto with no CDP endpoints) → empty
    // JS pool. Pinning a specific renderer should fail-fast with 400 before
    // any network activity.
    let server = test_app();
    let resp = server
        .post("/v1/scrape")
        .json(&json!({"url": "https://example.com", "renderer": "chrome"}))
        .await;
    resp.assert_status(axum::http::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = resp.json();
    assert_eq!(json["success"], false);
    let error = json["error"].as_str().unwrap();
    assert!(
        error.contains("renderer 'chrome' not available"),
        "expected pinned-renderer error, got: {error}"
    );
}

#[tokio::test]
async fn scrape_with_impersonated_pin_400s_on_absent_tier_or_contradiction() {
    // The impersonated-http pin has two possible 400s here, and which one
    // fires proves a different thing:
    //   * feature-off (or config-disabled) build: the tier is not in the pin
    //     vocabulary, so validate_renderer_pin 400s with "not available";
    //   * feature-on build (the CI `--features impersonated` run): the pin
    //     VALIDATES (the tier is constructed by the default config), and the
    //     contradictory renderJs:true is then rejected by
    //     validate_scrape_template BEFORE any fetch. Both branches are
    //     network-free.
    let server = test_app();
    let resp = server
        .post("/v1/scrape")
        .json(&json!({
            "url": "https://example.com",
            "renderer": "impersonated-http",
            "renderJs": true
        }))
        .await;
    resp.assert_status(axum::http::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = resp.json();
    assert_eq!(json["success"], false);
    let error = json["error"].as_str().unwrap();
    #[cfg(not(feature = "impersonated"))]
    assert!(
        error.contains("renderer 'impersonated-http' not available"),
        "expected the absent-tier 400, got: {error}"
    );
    #[cfg(feature = "impersonated")]
    assert!(
        error.contains("never executes JS"),
        "expected the pin to validate and the renderJs contradiction to 400, got: {error}"
    );
}

#[tokio::test]
async fn crawl_with_renderer_unavailable_returns_400() {
    // Crawl validates the pinned renderer before accepting the job — the
    // user gets HTTP 400 immediately rather than a queued-then-failed job.
    let server = test_app();
    let resp = server
        .post("/v1/crawl")
        .json(&json!({"url": "https://example.com", "renderer": "chrome"}))
        .await;
    resp.assert_status(axum::http::StatusCode::BAD_REQUEST);
    let json: serde_json::Value = resp.json();
    assert_eq!(json["success"], false);
    let error = json["error"].as_str().unwrap();
    assert!(
        error.contains("renderer 'chrome' not available"),
        "expected pinned-renderer error, got: {error}"
    );
}

#[tokio::test]
async fn crawl_with_renderer_auto_accepted() {
    // renderer:"auto" is the explicit-equivalent of omitting the field; should
    // not trigger availability validation.
    let server = test_app();
    let resp = server
        .post("/v1/crawl")
        .json(&json!({"url": "https://example.com", "renderer": "auto"}))
        .await;
    resp.assert_status_ok();
}

#[tokio::test]
async fn map_endpoint_invalid_url() {
    let server = test_app();
    let resp = server
        .post("/v1/map")
        .json(&json!({"url": "ftp://bad.com"}))
        .await;
    resp.assert_status(axum::http::StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------------------
// Native /v1/batch/scrape — offline guards + cancel-terminal flow.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v1_batch_requires_urls_400() {
    let s = test_app();
    let r = s.post("/v1/batch/scrape").json(&json!({"urls": []})).await;
    r.assert_status(axum::http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn v1_batch_missing_urls_400() {
    let s = test_app();
    let r = s
        .post("/v1/batch/scrape")
        .json(&json!({"formats": ["markdown"]}))
        .await;
    r.assert_status(axum::http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn v1_batch_all_invalid_urls_400() {
    // Unparseable URLs are rejected before any DNS lookup, so this stays offline.
    let s = test_app();
    let r = s
        .post("/v1/batch/scrape")
        .json(&json!({"urls": ["not-a-url", "also bad"]}))
        .await;
    r.assert_status(axum::http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn screenshot_options_400_on_scrape_and_batch() {
    // validate_scrape_template runs before any URL check or fetch, so every
    // case is offline: the batch URL is unparseable and never looked up.
    let s = test_app();
    let cases = [
        (
            json!({"formats": ["markdown"], "screenshotSelector": "#a"}),
            "need 'screenshot' in formats",
        ),
        (
            json!({"formats": ["markdown"], "screenshotFormat": "png"}),
            "need 'screenshot' in formats",
        ),
        (
            json!({"formats": ["screenshot"], "screenshotSelector": "#a", "screenshotFullPage": true}),
            "screenshotFullPage",
        ),
        (
            json!({"formats": ["screenshot"], "screenshotSelector": ""}),
            "screenshotSelector must not be empty",
        ),
        (
            json!({"formats": ["screenshot"], "screenshotSelector": "a".repeat(2049)}),
            "2048",
        ),
        (
            json!({"formats": ["screenshot"], "screenshotFormat": "jpeg", "screenshotQuality": 0}),
            "between 1 and 100",
        ),
        (
            json!({"formats": ["screenshot"], "screenshotQuality": 80}),
            "jpeg and webp only",
        ),
    ];
    for (body, needle) in cases {
        let mut batch = body.clone();
        batch["urls"] = json!(["not-a-url"]);
        let r = s.post("/v1/batch/scrape").json(&batch).await;
        r.assert_status(axum::http::StatusCode::BAD_REQUEST);
        let err = r.json::<serde_json::Value>()["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            err.contains(needle),
            "batch {body}: {err:?} lacks {needle:?}"
        );
    }
}

#[tokio::test]
async fn v1_batch_exceeds_cap_400() {
    let config: AppConfig = toml::from_str("[crawler]\nmax_batch_urls = 2\n").unwrap();
    let state = AppState::new(config).expect("AppState::new failed");
    let s = TestServer::new(create_app(state));
    let r = s
        .post("/v1/batch/scrape")
        .json(&json!({"urls": ["not-a-url", "not-a-url", "not-a-url"]}))
        .await;
    r.assert_status(axum::http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn v1_batch_status_unknown_404() {
    let s = test_app();
    let r = s
        .get("/v1/batch/scrape/00000000-0000-0000-0000-000000000000")
        .await;
    r.assert_status(axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v1_batch_cancel_unknown_404() {
    let s = test_app();
    let r = s
        .delete("/v1/batch/scrape/00000000-0000-0000-0000-000000000000")
        .await;
    r.assert_status(axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v1_batch_wrong_method_405() {
    let s = test_app();
    let r = s.get("/v1/batch/scrape").await;
    r.assert_status(axum::http::StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn v1_batch_cancel_flips_status_to_cancelled() {
    // Start the job at the state layer with a TEST-NET-1 blackhole IP so it
    // deterministically stays in progress until we cancel it.
    let config: AppConfig = toml::from_str("").unwrap();
    let state = AppState::new(config).expect("AppState::new failed");
    let s = TestServer::new(create_app(state.clone()));

    let template = crw_core::types::ScrapeRequest::default();
    let id = state
        .start_batch_job(vec!["http://192.0.2.1/".into()], template, None)
        .await;

    let r = s.delete(&format!("/v1/batch/scrape/{id}")).await;
    r.assert_status_ok();
    let body: serde_json::Value = r.json();
    assert_eq!(body["success"], true);

    // Status poll reports the terminal state, not "scraping".
    let g = s.get(&format!("/v1/batch/scrape/{id}")).await;
    g.assert_status_ok();
    let st: serde_json::Value = g.json();
    assert_eq!(st["status"], "cancelled");

    // Re-cancelling a finished job is rejected.
    let again = s.delete(&format!("/v1/batch/scrape/{id}")).await;
    again.assert_status(axum::http::StatusCode::BAD_REQUEST);
}

/// The `network` format is `/v1/scrape` only: its field pairing is checked on
/// scrape, and crawl, batch and search refuse it up front with one 400.
#[tokio::test]
async fn network_format_is_scrape_only_and_paired_with_network_urls() {
    let s = test_app();
    let err = |resp: axum_test::TestResponse| {
        resp.assert_status(axum::http::StatusCode::BAD_REQUEST);
        resp.json::<serde_json::Value>()["error"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let url = "https://example.com/";
    let pat = json!(["https://api.example.com/*"]);

    let e = err(s
        .post("/v1/scrape")
        .json(&json!({"url": url, "formats": ["network"]}))
        .await);
    assert!(e.contains("networkUrls must hold"), "{e}");
    let e = err(s
        .post("/v1/scrape")
        .json(&json!({"url": url, "networkUrls": pat}))
        .await);
    assert!(e.contains("needs \"network\" in formats"), "{e}");
    let e = err(s
        .post("/v1/scrape")
        .json(&json!({"url": url, "formats": ["network"], "networkUrls": ["ftp://x/*"]}))
        .await);
    assert!(e.contains("must start with http://"), "{e}");
    let e = err(s
        .post("/v1/scrape")
        .json(&json!({"url": url, "formats": ["network"], "networkUrls": pat, "renderJs": false}))
        .await);
    assert!(e.contains("remove renderJs:false"), "{e}");

    let scrape_only = "available on /v1/scrape only";
    let e = err(s
        .post("/v1/crawl")
        .json(&json!({"url": url, "formats": ["network"]}))
        .await);
    assert!(e.contains(scrape_only), "{e}");
    let e = err(s
        .post("/v1/batch/scrape")
        .json(&json!({"urls": [url], "formats": ["network"], "networkUrls": pat}))
        .await);
    assert!(e.contains(scrape_only), "{e}");
    let e = err(s
        .post("/v1/search")
        .json(&json!({"query": "q", "scrapeOptions": {"formats": ["network"]}}))
        .await);
    assert!(e.contains(scrape_only), "{e}");
}

/// v2 never learned the token: its search keeps the unknown-format error.
#[tokio::test]
async fn v2_search_still_rejects_network_as_unknown_format() {
    let s = test_app();
    for path in ["/v2/search", "/firecrawl/v2/search"] {
        let resp = s
            .post(path)
            .json(&json!({"query": "q", "scrapeOptions": {"formats": [{"type": "network"}]}}))
            .await;
        resp.assert_status(axum::http::StatusCode::BAD_REQUEST);
        let body = resp.text();
        assert!(body.contains("Unknown format 'network'"), "{path}: {body}");
    }
}
