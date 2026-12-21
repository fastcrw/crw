//! Offline integration tests for the Firecrawl `/v2/*` surface (issue #62).
//!
//! These avoid the network: they exercise request parsing, error envelopes,
//! unknown-job 404s, auth parity, and — by constructing the router at all —
//! confirm the `/v2/crawl/active` vs `/v2/crawl/{id}` overlap doesn't panic.
//! End-to-end scrape/crawl/map content is covered by the conformance harness.

use axum::http::{HeaderValue, StatusCode};
use axum_test::TestServer;
use crw_core::config::AppConfig;
use crw_server::app::create_app;
use crw_server::state::AppState;
use serde_json::{Value, json};

fn test_app() -> TestServer {
    let config: AppConfig = toml::from_str("").unwrap();
    let state = AppState::new(config).expect("AppState::new failed");
    TestServer::new(create_app(state))
}

fn test_app_with_auth(keys: &[&str]) -> TestServer {
    let toml_str = format!("[auth]\napi_keys = {keys:?}");
    let config: AppConfig = toml::from_str(&toml_str).unwrap();
    let state = AppState::new(config).expect("AppState::new failed");
    TestServer::new(create_app(state))
}

#[tokio::test]
async fn v2_scrape_invalid_url_400() {
    let s = test_app();
    let r = s
        .post("/v2/scrape")
        .json(&json!({"url": "not-a-url", "formats": ["markdown"]}))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    assert_eq!(body["success"], false);
}

#[tokio::test]
async fn v2_scrape_object_formats_deserialize() {
    // Object-form formats (the headline v1→v2 delta) must DESERIALIZE — reaching
    // URL validation (400) rather than a body-decode 422 proves the v2 format
    // objects parsed successfully.
    let s = test_app();
    let r = s
        .post("/v2/scrape")
        .json(&json!({
            "url": "not-a-url",
            "formats": [{"type": "json", "schema": {"type": "object"}}, {"type": "summary"}]
        }))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn v2_scrape_tolerates_unknown_sdk_fields() {
    // The SDK sends fields we don't model (origin, integration, mobile, …). We
    // must NOT reject them — serde ignores unknowns (no deny_unknown_fields).
    let s = test_app();
    let r = s
        .post("/v2/scrape")
        .json(&json!({
            "url": "not-a-url",
            "origin": "api",
            "integration": "_sdk",
            "mobile": true,
            "storeInCache": true,
            "maxAge": 3600
        }))
        .await;
    // 400 from URL parse, NOT 422 from an unknown-field rejection.
    r.assert_status(StatusCode::BAD_REQUEST);
}

// maxAge and storeInCache used to be unknown-and-ignored. Typing them must not
// turn an SDK that sends the wrong shape into a 400 on a request that worked.
#[tokio::test]
async fn v2_scrape_tolerates_a_badly_typed_max_age() {
    let s = test_app();
    let r = s
        .post("/v2/scrape")
        .json(&json!({
            "url": "not-a-url",
            "maxAge": "3600000",
            "storeInCache": "false"
        }))
        .await;
    // 400 from URL parse, NOT 422 from a type rejection.
    r.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn v2_map_invalid_url_400() {
    let s = test_app();
    let r = s.post("/v2/map").json(&json!({"url": "not-a-url"})).await;
    r.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn v2_extract_requires_urls_400() {
    let s = test_app();
    let r = s
        .post("/v2/extract")
        .json(&json!({"prompt": "get the title"}))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn v2_extract_rejects_system_prompt() {
    // systemPrompt is a distinct Firecrawl feature with no slot in the engine
    // yet. It must be rejected loudly, not accepted and silently ignored.
    let s = test_app();
    let r = s
        .post("/v2/extract")
        .json(&json!({
            "urls": ["http://example.com"],
            "prompt": "get the title",
            "systemPrompt": "you are a careful extractor",
        }))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    assert!(r.text().contains("systemPrompt"), "body: {}", r.text());
}

#[tokio::test]
async fn v2_extract_blank_system_prompt_is_tolerated() {
    // An empty systemPrompt is not a real instruction — do not 400 on it, or a
    // client that always sends the key gets rejected for nothing.
    let s = test_app();
    let r = s
        .post("/v2/extract")
        .json(&json!({
            "urls": ["http://example.com"],
            "prompt": "get the title",
            "systemPrompt": "   ",
        }))
        .await;
    // Not a 400 for the systemPrompt reason (it will start a job or fail on SSRF,
    // either way not our rejection).
    assert_ne!(
        r.status_code(),
        StatusCode::BAD_REQUEST,
        "blank systemPrompt must not be rejected: {}",
        r.text()
    );
}

#[tokio::test]
async fn v2_batch_requires_urls_400() {
    let s = test_app();
    let r = s.post("/v2/batch/scrape").json(&json!({"urls": []})).await;
    r.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn v2_crawl_status_unknown_404() {
    let s = test_app();
    let r = s
        .get("/v2/crawl/00000000-0000-0000-0000-000000000000")
        .await;
    r.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v2_batch_status_unknown_404() {
    let s = test_app();
    let r = s
        .get("/v2/batch/scrape/00000000-0000-0000-0000-000000000000")
        .await;
    r.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v2_extract_status_unknown_404() {
    let s = test_app();
    let r = s
        .get("/v2/extract/00000000-0000-0000-0000-000000000000")
        .await;
    r.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v2_scrape_job_stub_404() {
    let s = test_app();
    let r = s.get("/v2/scrape/some-job-id").await;
    r.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v2_crawl_active_routes_ok() {
    // Confirms the static `/v2/crawl/active` route coexists with `/v2/crawl/{id}`
    // (router built without panic) and returns the active-jobs envelope.
    let s = test_app();
    let r = s.get("/v2/crawl/active").await;
    r.assert_status_ok();
    let body: Value = r.json();
    assert_eq!(body["success"], true);
    assert!(body["crawls"].is_array());
}

#[tokio::test]
async fn v2_scrape_requires_auth_when_keys_set() {
    let s = test_app_with_auth(&["secret-key"]);
    let r = s
        .post("/v2/scrape")
        .json(&json!({"url": "https://example.com"}))
        .await;
    r.assert_status(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn v2_scrape_auth_ok_reaches_handler() {
    let s = test_app_with_auth(&["secret-key"]);
    let r = s
        .post("/v2/scrape")
        .add_header(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-key"),
        )
        .json(&json!({"url": "not-a-url"}))
        .await;
    // Passed auth, hit the handler, which 400s on the bad URL.
    assert_ne!(r.status_code(), StatusCode::UNAUTHORIZED);
}

// --- Firecrawl-compat namespace (`/firecrawl/*`) ---
// The frozen Firecrawl drop-in surface re-mounts the same v1/v2 handlers under
// a `/firecrawl` prefix, leaving root `/v1` (native) and `/v2` (deprecated
// alias) untouched. These tests prove the prefix routes to the same handlers.

#[tokio::test]
async fn firecrawl_v2_scrape_routes_to_handler() {
    let s = test_app();
    let r = s
        .post("/firecrawl/v2/scrape")
        .json(&json!({"url": "not-a-url", "formats": ["markdown"]}))
        .await;
    // Reached the v2 handler (400 on bad URL), not a 404 from a missing route.
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    assert_eq!(body["success"], false);
}

#[tokio::test]
async fn firecrawl_v1_scrape_routes_to_handler() {
    let s = test_app();
    let r = s
        .post("/firecrawl/v1/scrape")
        .json(&json!({"url": "not-a-url"}))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn firecrawl_prefix_unknown_route_404() {
    let s = test_app();
    let r = s.post("/firecrawl/v2/nope").json(&json!({})).await;
    r.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v2_batch_url_cap_400() {
    // Sanity cap: max_batch_urls rejects oversized lists BEFORE any
    // per-URL validation work (the check is O(1) on the list length).
    let config: AppConfig = toml::from_str("[crawler]\nmax_batch_urls = 5").unwrap();
    let state = AppState::new(config).expect("AppState::new failed");
    let s = TestServer::new(create_app(state));
    let urls: Vec<String> = (0..6).map(|i| format!("https://example.com/{i}")).collect();
    let r = s
        .post("/v2/batch/scrape")
        .json(&json!({ "urls": urls }))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    assert_eq!(body["success"], false);
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("maximum of 5"),
        "error should name the cap: {body}"
    );
}

#[tokio::test]
async fn v2_batch_cancel_flips_status_to_cancelled() {
    // Cancel must move the job to a terminal "cancelled" state — previously it
    // only aborted the task, leaving polls at "scraping" until TTL eviction
    // (SDK waiters hung). Start the job at the state layer with a TEST-NET-1
    // blackhole IP so it deterministically stays InProgress until we cancel.
    let config: AppConfig = toml::from_str("").unwrap();
    let state = AppState::new(config).expect("AppState::new failed");
    let s = TestServer::new(create_app(state.clone()));

    let template = crw_core::types::ScrapeRequest::default();
    let id = state
        .start_batch_job(vec!["http://192.0.2.1/".into()], template, None)
        .await;

    // Cancel via the public route.
    let r = s.delete(&format!("/v2/batch/scrape/{id}")).await;
    r.assert_status_ok();
    let body: Value = r.json();
    assert_eq!(body["status"], "cancelled");

    // Status poll now reports the terminal state (not "scraping").
    let g = s.get(&format!("/v2/batch/scrape/{id}")).await;
    g.assert_status_ok();
    let gb: Value = g.json();
    assert_eq!(gb["status"], "cancelled");

    // Re-cancel is rejected as already finished.
    let r2 = s.delete(&format!("/v2/batch/scrape/{id}")).await;
    r2.assert_status(StatusCode::BAD_REQUEST);
}

// --- browser actions on the Firecrawl surface vs the frozen root alias ---
// Both paths share one handler. A public IP literal passes URL validation
// without DNS, and every request below is rejected before any fetch.

#[tokio::test]
async fn firecrawl_v2_scrape_runs_actions_validation() {
    let s = test_app();
    let r = s
        .post("/firecrawl/v2/scrape")
        .json(&json!({"url": "http://93.184.215.14/", "actions": [{"type": "hover"}]}))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.contains("actions[0]")),
        "got: {body}"
    );
}

#[tokio::test]
async fn root_v2_scrape_still_ignores_actions() {
    // The same invalid list, plus a contradiction the scrape itself rejects. If
    // the alias read `actions`, its error would come first; it must not.
    let s = test_app();
    let r = s
        .post("/v2/scrape")
        .json(&json!({
            "url": "http://93.184.215.14/",
            "formats": ["screenshot"],
            "renderJs": false,
            "actions": [{"type": "hover"}]
        }))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    let err = body["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("screenshot") && !err.contains("actions"),
        "got: {body}"
    );
}

#[tokio::test]
async fn firecrawl_v2_scrape_reads_dismiss_cookies() {
    // `dismissCookies` contradicts `renderJs:false`, and that is rejected before
    // any fetch: proof the Firecrawl surface read the flag.
    let s = test_app();
    let r = s
        .post("/firecrawl/v2/scrape")
        .json(&json!({
            "url": "http://93.184.215.14/",
            "renderJs": false,
            "dismissCookies": true
        }))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.contains("'dismissCookies' runs in a browser")),
        "got: {body}"
    );
}

#[tokio::test]
async fn root_v2_scrape_still_ignores_dismiss_cookies() {
    // The same contradiction plus one the scrape rejects first. If the alias
    // read `dismissCookies`, its error would name it; it must not.
    let s = test_app();
    let r = s
        .post("/v2/scrape")
        .json(&json!({
            "url": "http://93.184.215.14/",
            "formats": ["screenshot"],
            "renderJs": false,
            "dismissCookies": true
        }))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    let err = body["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("screenshot") && !err.contains("dismissCookies"),
        "got: {body}"
    );
}

#[tokio::test]
async fn root_v2_scrape_answers_a_non_bool_dismiss_cookies_like_an_absent_one() {
    // The alias never read the field, so no value of it may change the answer.
    let s = test_app();
    let base = json!({
        "url": "http://93.184.215.14/",
        "formats": ["screenshot"],
        "renderJs": false
    });
    let r = s.post("/v2/scrape").json(&base).await;
    let want_status = r.status_code();
    let want: Value = r.json();
    for odd in [json!("yes"), json!(1), json!({}), json!([true])] {
        let mut body = base.clone();
        body["dismissCookies"] = odd.clone();
        let r = s.post("/v2/scrape").json(&body).await;
        assert_eq!(r.status_code(), want_status, "dismissCookies {odd}");
        assert_eq!(r.json::<Value>(), want, "dismissCookies {odd}");
    }
}

#[tokio::test]
async fn firecrawl_v2_scrape_refuses_a_non_bool_dismiss_cookies() {
    let s = test_app();
    for odd in [json!("yes"), json!(1), json!({})] {
        let r = s
            .post("/firecrawl/v2/scrape")
            .json(&json!({"url": "http://93.184.215.14/", "dismissCookies": odd}))
            .await;
        r.assert_status(StatusCode::BAD_REQUEST);
        let body: Value = r.json();
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.contains("dismissCookies must be a boolean")),
            "dismissCookies {odd}, got: {body}"
        );
    }
}

#[tokio::test]
async fn firecrawl_v2_scrape_ignores_dismiss_popups() {
    // Firecrawl's `dismissPopups` is not read: the screenshot contradiction is
    // the only error, and nothing about cookies.
    let s = test_app();
    let r = s
        .post("/firecrawl/v2/scrape")
        .json(&json!({
            "url": "http://93.184.215.14/",
            "formats": ["screenshot"],
            "renderJs": false,
            "dismissPopups": true
        }))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    let err = body["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("screenshot") && !err.contains("ookie"),
        "got: {body}"
    );
}

#[tokio::test]
async fn v1_scrape_rejects_actions_with_render_js_false() {
    let s = test_app();
    let r = s
        .post("/v1/scrape")
        .json(&json!({
            "url": "http://93.184.215.14/",
            "renderJs": false,
            "actions": [{"type": "wait", "milliseconds": 100}]
        }))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.contains("run in a browser")),
        "got: {body}"
    );
}

#[tokio::test]
async fn v1_scrape_names_the_supported_types_for_a_firecrawl_output_action() {
    let s = test_app();
    let r = s
        .post("/v1/scrape")
        .json(&json!({"url": "http://93.184.215.14/", "actions": [{"type": "screenshot"}]}))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let body: Value = r.json();
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.contains("not supported") && e.contains("formats")),
        "got: {body}"
    );
}

/// `emails` and `phoneNumbers` are `/v1` formats. Every v2 surface, on both
/// mounts, keeps answering exactly as before they existed: the error for a
/// `/v1`-only token is the error for any unknown token, and an unrelated
/// unknown token ahead of it still wins.
#[tokio::test]
async fn v2_refuses_the_contact_formats_with_the_unknown_format_error() {
    let unknown = |t: &str| crw_core::types::OutputFormat::parse_loose(t).unwrap_err();
    for mount in ["/v2", "/firecrawl/v2"] {
        for (formats, first_bad) in [
            (json!(["emails"]), "emails"),
            (json!([{"type": "phoneNumbers"}]), "phoneNumbers"),
            (json!(["markdown", "bogus", "emails"]), "bogus"),
            (json!(["phoneNumbers", "bogus"]), "phoneNumbers"),
        ] {
            // A fresh server per case keeps the default rate limit out of it.
            let s = test_app();
            let r = s
                .post(&format!("{mount}/search"))
                .json(&json!({"query": "q", "scrapeOptions": {"formats": formats}}))
                .await;
            r.assert_status(StatusCode::BAD_REQUEST);
            let body: Value = r.json();
            assert_eq!(
                body["error"].as_str().unwrap(),
                format!(
                    "Invalid request: Invalid search request: {}",
                    unknown(first_bad)
                ),
                "{mount}/search {formats}"
            );
            let r = s
                .post(&format!("{mount}/scrape"))
                .json(&json!({"url": "https://example.com", "formats": formats}))
                .await;
            r.assert_status(StatusCode::BAD_REQUEST);
            let body: Value = r.json();
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("'{first_bad}'")),
                "{mount}/scrape {formats}: {body}"
            );
        }
    }
}

#[tokio::test]
async fn v1_search_refuses_the_contact_formats() {
    let s = test_app();
    for f in ["emails", "phoneNumbers"] {
        let r = s
            .post("/v1/search")
            .json(&json!({"query": "q", "scrapeOptions": {"formats": [f]}}))
            .await;
        r.assert_status(StatusCode::BAD_REQUEST);
        let body: Value = r.json();
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("emails or phoneNumbers"),
            "{body}"
        );
    }
}

#[tokio::test]
async fn v1_search_refuses_the_parse_formats() {
    let s = test_app();
    for f in ["parse", "linksWithText"] {
        let r = s
            .post("/v1/search")
            .json(&json!({"query": "q", "scrapeOptions": {"formats": [f]}}))
            .await;
        r.assert_status(StatusCode::BAD_REQUEST);
        let body: Value = r.json();
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("parse or linksWithText"),
            "{body}"
        );
    }
}

/// `parse` and `linksWithText` are `/v1` formats, and `parseRules` is not a v2
/// field: every v2 surface answers a body carrying them exactly as it answers
/// the same body without them, and the tokens get the unknown-format error.
/// Each body passes every check up to the parse-rules check and fails on one
/// after it, so a v2 request that kept the bad rules would get their 400.
#[tokio::test]
async fn v2_ignores_parse_rules_and_refuses_the_parse_formats() {
    let rules = json!({"title": "h1:has(p)"});
    // Only a build with the impersonated tier lets the pin reach
    // validate_scrape_template; CI runs that build too.
    let impersonated = if cfg!(feature = "impersonated") {
        "never executes JS"
    } else {
        "renderer 'impersonated-http' not available"
    };
    for mount in ["/v2", "/firecrawl/v2"] {
        let mut cases = vec![
            (
                "scrape",
                json!({"url": "https://example.com",
                       "renderer": "impersonated-http", "renderJs": true}),
                impersonated,
            ),
            // URLs are checked after the scrape template.
            (
                "batch/scrape",
                json!({"urls": ["not-a-url"]}),
                "no valid URLs to scrape",
            ),
            (
                "batch/scrape",
                json!({"urls": ["not-a-url"], "formats": ["markdown"]}),
                "no valid URLs to scrape",
            ),
            // The renderer pin is checked after the parse rules.
            (
                "crawl",
                json!({"url": "https://example.com", "renderer": "chrome"}),
                "renderer 'chrome' not available",
            ),
        ];
        if mount == "/firecrawl/v2" {
            // The signing key is checked after the scrape template.
            cases.push((
                "scrape",
                json!({"url": "https://example.com", "webBotAuth": true}),
                "webBotAuth requires a signing key",
            ));
        }
        for (path, body, want) in cases {
            let mut with_rules = body.clone();
            with_rules["parseRules"] = rules.clone();
            with_rules["parse_rules"] = rules.clone();
            let plain = test_app()
                .post(&format!("{mount}/{path}"))
                .json(&body)
                .await;
            let ruled = test_app()
                .post(&format!("{mount}/{path}"))
                .json(&with_rules)
                .await;
            plain.assert_status(StatusCode::BAD_REQUEST);
            assert!(
                plain.text().contains(want),
                "{mount}/{path}: {}",
                plain.text()
            );
            assert_eq!(plain.status_code(), ruled.status_code(), "{mount}/{path}");
            assert_eq!(plain.text(), ruled.text(), "{mount}/{path}");
        }
        for token in ["parse", "linksWithText"] {
            let r = test_app()
                .post(&format!("{mount}/scrape"))
                .json(
                    &json!({"url": "https://example.com", "formats": [token], "parseRules": rules}),
                )
                .await;
            r.assert_status(StatusCode::BAD_REQUEST);
            let body: Value = r.json();
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("'{token}'")),
                "{mount}/scrape {token}: {body}"
            );
        }
    }
}

fn app_with_state() -> (TestServer, AppState) {
    let config: AppConfig = toml::from_str("").unwrap();
    let state = AppState::new(config).expect("AppState::new failed");
    (TestServer::new(create_app(state.clone())), state)
}

#[tokio::test]
async fn v1_crawl_and_mcp_crawl_refuse_bad_parse_rules_before_a_job() {
    let bad = json!({"rows": {"selector": "tr:has(td)", "type": "list"}});
    let (s, state) = app_with_state();
    for (body, want) in [
        (
            json!({"url": "https://example.com", "formats": ["parse"], "parseRules": bad}),
            "parseRules.rows: selector 'tr:has(td)' uses ':has()'",
        ),
        (
            json!({"url": "https://example.com", "scrapeOptions": {"formats": ["parse"], "parseRules": bad}}),
            "parseRules.rows: selector 'tr:has(td)' uses ':has()'",
        ),
        (
            json!({"url": "https://example.com", "formats": ["parse"]}),
            "the parse format needs parseRules",
        ),
        (
            json!({"url": "https://example.com", "parseRules": {"t": "h1"}}),
            "parseRules needs \"parse\" in formats",
        ),
    ] {
        let r = s.post("/v1/crawl").json(&body).await;
        r.assert_status(StatusCode::BAD_REQUEST);
        let got: Value = r.json();
        assert!(
            got["error"].as_str().unwrap().contains(want),
            "{body}: {got}"
        );
    }
    let r = s
        .post("/mcp")
        .content_type("application/json")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "crw_crawl",
                "arguments": {"url": "https://example.com", "formats": ["parse"], "parseRules": bad}
            }
        }))
        .await;
    r.assert_status_ok();
    let got: Value = r.json();
    assert_eq!(got["result"]["isError"], true, "{got}");
    assert!(
        got["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("uses ':has()'"),
        "{got}"
    );
    assert!(state.crawl_jobs.read().await.is_empty());
}

#[tokio::test]
async fn v1_scrape_and_batch_refuse_bad_parse_rules() {
    let s = test_app();
    let bad = json!({"a": "h2 ~ p"});
    let r = s
        .post("/v1/scrape")
        .json(&json!({"url": "https://example.com", "formats": ["parse"], "parseRules": bad}))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let got: Value = r.json();
    assert!(
        got["error"]
            .as_str()
            .unwrap()
            .contains("parseRules.a: selector 'h2 ~ p' uses the '~' combinator"),
        "{got}"
    );
    let r = s
        .post("/v1/batch/scrape")
        .json(&json!({"urls": ["https://example.com"], "formats": ["parse"], "parseRules": bad}))
        .await;
    r.assert_status(StatusCode::BAD_REQUEST);
    let got: Value = r.json();
    assert!(
        got["error"].as_str().unwrap().contains("'~' combinator"),
        "{got}"
    );
}
