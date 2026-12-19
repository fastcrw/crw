//! `webBotAuth`: the request validation on every surface, the signed scrape
//! end to end over the real router, and the public key directory.

use std::sync::Arc;

use axum::http::{HeaderValue, StatusCode, header};
use axum_test::TestServer;
use crw_core::config::{AppConfig, RendererConfig, RendererMode, StealthConfig, WebBotAuthConfig};
use crw_server::app::create_app;
use crw_server::state::AppState;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// RFC 9421 appendix B.1.4 test key (public, from the RFC): seed and `x`.
const TEST_SEED: &str = "n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcU";
const TEST_X: &str = "JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs";
const AGENT: &str = "https://signature-agent.test";
const PAGE: &str = "<html><head><title>Fixture</title></head><body><h1>Fixture page</h1>\
    <p>Enough words in this paragraph for the page to read as a real document \
    rather than an empty application shell.</p></body></html>";

fn key() -> WebBotAuthConfig {
    WebBotAuthConfig {
        private_key: TEST_SEED.into(),
        signature_agent: AGENT.into(),
        ..Default::default()
    }
}

/// The real router over an HTTP-only renderer, signing with `key` when set.
fn app(key: Option<WebBotAuthConfig>) -> TestServer {
    // SAFETY: every test in this file sets the same value before any request.
    unsafe { std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1") };
    // No rate limit: one test sends a dozen requests back to back.
    let mut config: AppConfig = toml::from_str("[server]\nrate_limit_rps = 0").unwrap();
    if let Some(k) = &key {
        config.web_bot_auth = k.clone();
    }
    let mut state = AppState::new(config).expect("AppState::new failed");
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    cfg.chrome_hedge = false;
    let mut renderer =
        crw_renderer::FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .expect("renderer builds");
    if let Some(k) = &key {
        renderer = renderer.with_web_bot_auth(k).expect("test key loads");
    }
    state.renderer = Arc::new(renderer);
    TestServer::new(create_app(state))
}

async fn origin(robots: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string(robots))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(PAGE, "text/html"))
        .mount(&server)
        .await;
    server
}

async fn post(s: &TestServer, route: &str, body: Value) -> (StatusCode, Value) {
    let r = s.post(route).json(&body).await;
    (r.status_code(), r.json())
}

fn assert_400(status: StatusCode, body: &Value, needle: &str) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().is_some_and(|e| e.contains(needle)),
        "expected {needle:?} in {body}"
    );
}

#[tokio::test]
async fn v1_scrape_refuses_what_signing_cannot_honour() {
    let s = app(Some(key()));
    let url = "https://example.com/";
    let cases: Vec<(Value, &str)> = vec![
        (json!({"renderJs": true}), "remove renderJs:true"),
        (json!({"waitFor": 500}), "remove waitFor"),
        (
            json!({"formats": ["screenshot"]}),
            "remove the screenshot format",
        ),
        (
            json!({"actions": [{"type": "wait", "milliseconds": 10}]}),
            "remove actions",
        ),
        (
            json!({"proxy": "http://127.0.0.1:9"}),
            "combined with proxy",
        ),
        (
            json!({"proxyList": ["http://127.0.0.1:9"]}),
            "combined with proxyList",
        ),
        (json!({"country": "de"}), "combined with country"),
        (json!({"stealth": true}), "combined with stealth"),
        (json!({"headers": {"Cookie": "a=b"}}), "the Cookie header"),
        (
            json!({"headers": {"User-Agent": "other-bot/1"}}),
            "the User-Agent header",
        ),
        (
            json!({"headers": {"authorization": "Bearer x"}}),
            "the authorization header",
        ),
        (
            json!({"headers": {"Signature-Agent": "\"https://x.test\""}}),
            "the Signature-Agent header",
        ),
    ];
    for (extra, needle) in cases {
        let mut body = json!({"url": url, "webBotAuth": true});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, out) = post(&s, "/v1/scrape", body).await;
        assert_400(status, &out, needle);
    }
    // A non-boolean is a 400 on v1 too (plain serde), never an unsigned scrape.
    for bad in [json!(null), json!(1), json!("true")] {
        let (status, out) = post(&s, "/v1/scrape", json!({"url": url, "webBotAuth": bad})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {out}");
    }
}

#[tokio::test]
async fn webbotauth_without_a_configured_key_is_a_400_on_scrape_and_batch() {
    let s = app(None);
    let (status, out) = post(
        &s,
        "/v1/scrape",
        json!({"url": "https://example.com/", "webBotAuth": true}),
    )
    .await;
    assert_400(status, &out, "requires a signing key");
    let (status, out) = post(
        &s,
        "/v1/batch/scrape",
        json!({"urls": ["https://example.com/"], "webBotAuth": true}),
    )
    .await;
    assert_400(status, &out, "requires a signing key");
    let (status, out) = post(
        &s,
        "/firecrawl/v2/batch/scrape",
        json!({"urls": ["https://example.com/"], "webBotAuth": true}),
    )
    .await;
    assert_400(status, &out, "requires a signing key");
}

#[tokio::test]
async fn firecrawl_v2_reads_a_strict_boolean_and_root_v2_ignores_it() {
    let s = app(Some(key()));
    let url = "https://example.com/";
    for bad in [json!(null), json!(1), json!("true")] {
        for route in ["/firecrawl/v2/scrape", "/firecrawl/v2/batch/scrape"] {
            let body = if route.contains("batch") {
                json!({"urls": [url], "webBotAuth": bad})
            } else {
                json!({"url": url, "webBotAuth": bad})
            };
            let (status, out) = post(&s, route, body).await;
            assert_400(status, &out, "must be a boolean");
        }
    }
    for (proxy, needle) in [
        ("stealth", "proxy \"stealth\""),
        ("enhanced", "proxy \"enhanced\""),
    ] {
        let (status, out) = post(
            &s,
            "/firecrawl/v2/scrape",
            json!({"url": url, "webBotAuth": true, "proxy": proxy}),
        )
        .await;
        assert_400(status, &out, needle);
    }
    let (status, out) = post(
        &s,
        "/firecrawl/v2/scrape",
        json!({"url": url, "webBotAuth": true, "actions": [{"type": "wait", "milliseconds": 10}]}),
    )
    .await;
    assert_400(status, &out, "remove actions");
    // `/firecrawl/v1` is the v1 handler: plain serde, same refusals.
    let (status, out) = post(
        &s,
        "/firecrawl/v1/scrape",
        json!({"url": url, "webBotAuth": true, "stealth": true}),
    )
    .await;
    assert_400(status, &out, "combined with stealth");

    // Root /v2 never reads it: a signed-only refusal does not fire there.
    let origin = origin("").await;
    let (status, out) = post(
        &s,
        "/v2/scrape",
        json!({"url": format!("{}/page", origin.uri()), "webBotAuth": "yes"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (status, out) = post(
        &s,
        "/v2/scrape",
        json!({"url": format!("{}/root-true", origin.uri()), "webBotAuth": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let seen = origin.received_requests().await.unwrap();
    assert!(seen.iter().any(|r| r.url.path() == "/root-true"));
    assert!(
        seen.iter().all(|r| r.headers.get("signature").is_none()),
        "root /v2 signed"
    );
}

#[tokio::test]
async fn a_signed_scrape_carries_a_verifiable_signature_and_honours_robots() {
    let s = app(Some(key()));
    let origin = origin("User-agent: *\nDisallow: /private\n").await;
    let authority = origin.uri().trim_start_matches("http://").to_string();

    let page = format!("{}/page", origin.uri());
    for (route, body) in [
        ("/v1/scrape", json!({"url": page, "webBotAuth": true})),
        // `auto` is the v2 default and leaves egress alone: accepted.
        (
            "/firecrawl/v2/scrape",
            json!({"url": page, "webBotAuth": true, "proxy": "auto"}),
        ),
    ] {
        let (status, out) = post(&s, route, body).await;
        assert_eq!(status, StatusCode::OK, "{route}: {out}");
        assert!(
            out["data"]["markdown"]
                .as_str()
                .is_some_and(|m| m.contains("Fixture page")),
            "{out}"
        );
    }
    let seen = origin.received_requests().await.unwrap();
    let pages: Vec<_> = seen.iter().filter(|r| r.url.path() == "/page").collect();
    assert_eq!(pages.len(), 2);
    for r in &pages {
        let h = |n: &str| {
            r.headers
                .get(n)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        };
        assert!(crw_core::web_bot_auth::verify_request(
            TEST_X,
            &authority,
            &h("signature-agent"),
            &h("signature-input"),
            &h("signature"),
        ));
        assert!(h("cookie").is_empty());
    }

    let (status, out) = post(
        &s,
        "/v1/scrape",
        json!({"url": format!("{}/private/x", origin.uri()), "webBotAuth": true}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["errorCode"], "robots_disallowed", "{out}");
    assert!(
        !origin
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path().starts_with("/private")),
        "the disallowed page was fetched"
    );
}

/// A signed scrape neither reads nor fills the page cache: the unsigned
/// control proves the cache is live in this harness.
#[tokio::test]
async fn a_signed_scrape_bypasses_the_page_cache() {
    let s = app(Some(key()));
    let origin = origin("").await;
    let hits = |p: &'static str| {
        let origin = &origin;
        async move {
            origin
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path() == p)
                .count()
        }
    };
    // `/control`: unsigned twice. `/read`: unsigned fills, signed must not
    // read. `/write`: signed first, which must not fill for the unsigned one.
    for (p, signed) in [
        ("/control", false),
        ("/control", false),
        ("/read", false),
        ("/read", true),
        ("/write", true),
        ("/write", false),
    ] {
        let (status, out) = post(
            &s,
            "/v1/scrape",
            json!({"url": format!("{}{p}", origin.uri()), "webBotAuth": signed}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
    }
    assert_eq!(
        hits("/control").await,
        1,
        "control: the second scrape is a cache hit"
    );
    assert_eq!(hits("/read").await, 2, "a signed scrape read the cache");
    assert_eq!(hits("/write").await, 2, "a signed scrape filled the cache");
}

/// The default path, unsigned: no robots.txt fetch, no signature header.
#[tokio::test]
async fn the_unsigned_path_is_untouched_on_a_server_with_a_key() {
    let s = app(Some(key()));
    let origin = origin("User-agent: *\nDisallow: /\n").await;
    let (status, out) = post(
        &s,
        "/v1/scrape",
        json!({"url": format!("{}/page", origin.uri()), "formats": ["markdown"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let seen = origin.received_requests().await.unwrap();
    assert!(seen.iter().all(|r| r.url.path() != "/robots.txt"));
    for r in &seen {
        for n in ["signature", "signature-input", "signature-agent"] {
            assert!(r.headers.get(n).is_none(), "{n} on an unsigned scrape");
        }
    }
}

#[tokio::test]
async fn mcp_scrape_and_crawl_refuse_webbotauth() {
    let s = app(Some(key()));
    for (tool, args) in [
        (
            "crw_scrape",
            json!({"url": "https://example.com/", "webBotAuth": true}),
        ),
        (
            "crw_crawl",
            json!({"url": "https://example.com/", "webBotAuth": true}),
        ),
        (
            "crw_crawl",
            json!({"url": "https://example.com/", "scrapeOptions": {"webBotAuth": true}}),
        ),
        (
            "crw_search",
            json!({"query": "q", "scrapeOptions": {"webBotAuth": true}}),
        ),
        ("crw_enrich", json!({"rows": [], "webBotAuth": true})),
        (
            "crw_map",
            json!({"url": "https://example.com/", "webBotAuth": true}),
        ),
    ] {
        let (status, out) = post(
            &s,
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": tool, "arguments": args}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        assert_eq!(out["result"]["isError"], true, "{tool}: {out}");
        assert!(
            out["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("not supported on MCP yet")),
            "{tool}: {out}"
        );
    }
}

/// Every route that takes a JSON body, other than the signing scrape routes
/// and the frozen root `/v2` alias.
const NON_SIGNING_JSON_ROUTES: [&str; 18] = [
    "/v1/crawl",
    "/v1/map",
    "/v1/search",
    "/v1/search/screen",
    "/v1/extract",
    "/v1/enrich",
    "/v1/change-tracking/diff",
    "/firecrawl/v1/crawl",
    "/firecrawl/v1/map",
    "/firecrawl/v1/search",
    "/firecrawl/v1/extract",
    "/firecrawl/v1/enrich",
    "/firecrawl/v2/crawl",
    "/firecrawl/v2/map",
    "/firecrawl/v2/search",
    "/firecrawl/v2/extract",
    "/kimi/search",
    "/kimi/fetch",
];

/// A body no handler can act on, so a request that gets past the guard ends
/// in the handler's own error without any network fetch.
fn inert(extra: Value) -> Value {
    let mut body = json!({"url": "not a url", "urls": ["not a url"], "query": ""});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    body
}

#[tokio::test]
async fn webbotauth_is_refused_on_every_route_that_does_not_sign() {
    let s = app(Some(key()));
    let asks = [
        json!({"webBotAuth": true}),
        json!({"web_bot_auth": true}),
        json!({"scrapeOptions": {"webBotAuth": true}}),
        json!({"scrapeOptions": {"web_bot_auth": true}}),
        json!({"scrape_options": {"webBotAuth": true}}),
        json!({"webBotAuth": false, "scrapeOptions": {"webBotAuth": true}}),
        json!({"webBotAuth": null}),
        json!({"webBotAuth": "yes"}),
    ];
    for route in NON_SIGNING_JSON_ROUTES {
        let refusal = format!("webBotAuth is not supported on {route} yet");
        for extra in &asks {
            let (status, out) = post(&s, route, inert(extra.clone())).await;
            assert_400(status, &out, &refusal);
        }
        // No ask: the handler answers with its own outcome.
        for extra in [
            json!({}),
            json!({"webBotAuth": false}),
            json!({"scrapeOptions": {"web_bot_auth": false}}),
        ] {
            let (_, out) = post(&s, route, inert(extra.clone())).await;
            assert!(
                !out.to_string().contains("webBotAuth is not supported"),
                "{route} {extra}: {out}"
            );
        }
    }
}

/// The Firecrawl v2 scrape routes read only `webBotAuth`; the snake_case name
/// is refused there instead of being dropped. Root `/v2` keeps ignoring it.
#[tokio::test]
async fn firecrawl_v2_scrape_routes_refuse_the_snake_case_name() {
    let s = app(Some(key()));
    let body = |route: &str, extra: Value| {
        let mut body = json!({"url": "not a url", "urls": ["not a url"]});
        if route.contains("batch") {
            body.as_object_mut().unwrap().remove("url");
        }
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    for route in ["/firecrawl/v2/scrape", "/firecrawl/v2/batch/scrape"] {
        for extra in [
            json!({"web_bot_auth": true}),
            json!({"web_bot_auth": null}),
            json!({"webBotAuth": false, "web_bot_auth": true}),
        ] {
            let (status, out) = post(&s, route, body(route, extra)).await;
            assert_400(
                status,
                &out,
                "use webBotAuth (camelCase) on the Firecrawl API",
            );
        }
        // `false` passes, and the camelCase name stays with the handler.
        let (_, out) = post(
            &s,
            route,
            body(route, json!({"web_bot_auth": false, "webBotAuth": "yes"})),
        )
        .await;
        assert!(
            out.to_string().contains("must be a boolean"),
            "{route}: {out}"
        );
    }
    for route in ["/v2/scrape", "/v2/batch/scrape"] {
        let (_, out) = post(&s, route, body(route, json!({"web_bot_auth": true}))).await;
        assert!(!out.to_string().contains("camelCase"), "{route}: {out}");
    }
}

/// A signing route reads the flag at the top level only, so a nested one is
/// refused rather than dropped. Root `/v2` keeps ignoring it.
#[tokio::test]
async fn a_nested_webbotauth_on_a_signing_route_is_refused() {
    let s = app(Some(key()));
    let body = |route: &str, extra: Value| {
        let mut body = if route.contains("batch") {
            json!({"urls": ["not a url"]})
        } else {
            json!({"url": "not a url"})
        };
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    for route in [
        "/v1/scrape",
        "/v1/batch/scrape",
        "/firecrawl/v1/scrape",
        "/firecrawl/v1/batch/scrape",
        "/firecrawl/v2/scrape",
        "/firecrawl/v2/batch/scrape",
    ] {
        for extra in [
            json!({"scrapeOptions": {"webBotAuth": true}}),
            json!({"scrapeOptions": {"web_bot_auth": true}}),
            json!({"scrape_options": {"web_bot_auth": "yes"}}),
            json!({"webBotAuth": false, "scrapeOptions": {"webBotAuth": true}}),
        ] {
            let (status, out) = post(&s, route, body(route, extra)).await;
            assert_400(status, &out, "webBotAuth goes at the top level");
            if route.starts_with("/firecrawl/v2/") {
                assert_eq!(out["code"], "BAD_REQUEST", "v2 error shape: {out}");
            }
        }
        let (_, out) = post(
            &s,
            route,
            body(route, json!({"scrapeOptions": {"webBotAuth": false}})),
        )
        .await;
        assert!(!out.to_string().contains("top level"), "{route}: {out}");
    }
    for route in ["/v2/scrape", "/v2/batch/scrape"] {
        let (_, out) = post(
            &s,
            route,
            body(route, json!({"scrapeOptions": {"webBotAuth": true}})),
        )
        .await;
        assert!(!out.to_string().contains("top level"), "{route}: {out}");
    }
}

/// A batch body is read up to the batch route's own cap, not the 1 MB one,
/// so padding past 1 MB does not carry the flag past the check.
#[tokio::test]
async fn a_batch_body_over_one_megabyte_is_still_checked() {
    let s = app(Some(key()));
    let pad = "a".repeat(1_200_000);
    for (route, extra, refusal) in [
        (
            "/firecrawl/v2/batch/scrape",
            json!({"web_bot_auth": true}),
            "use webBotAuth (camelCase) on the Firecrawl API",
        ),
        (
            "/v1/batch/scrape",
            json!({"scrapeOptions": {"webBotAuth": true}}),
            "webBotAuth goes at the top level",
        ),
    ] {
        let mut body = json!({"urls": ["not a url"], "pad": pad});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, out) = post(&s, route, body).await;
        assert_400(status, &out, refusal);
    }
}

/// The frozen root alias reads the body as main does: both spellings at once
/// reach the handler (search is off in this server) instead of a 400.
#[tokio::test]
async fn root_v2_ignores_webbotauth_in_any_spelling() {
    let s = app(Some(key()));
    for body in [
        json!({"query": "q", "webBotAuth": true, "web_bot_auth": false}),
        json!({"query": "q", "scrapeOptions": {"webBotAuth": true, "web_bot_auth": false}}),
    ] {
        let (_, out) = post(&s, "/v2/search", body).await;
        assert_eq!(out["errorCode"], "search_disabled", "{out}");
    }
    let (status, out) = post(
        &s,
        "/v2/crawl",
        json!({"url": "https://example.com/", "webBotAuth": true, "limit": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
}

#[tokio::test]
async fn url_credentials_are_refused_and_empty_actions_accepted() {
    let s = app(Some(key()));
    let (status, out) = post(
        &s,
        "/v1/scrape",
        json!({"url": "https://user:pass@example.com/", "webBotAuth": true}),
    )
    .await;
    assert_400(status, &out, "credentials in the URL");
    // A signed batch refuses it up front too, before any job is created, even
    // when invalid URLs would otherwise be skipped.
    for route in [
        "/v1/batch/scrape",
        "/firecrawl/v1/batch/scrape",
        "/firecrawl/v2/batch/scrape",
    ] {
        // Each surface's own spelling of the flag, so both modes really run.
        let ignore_key = if route.starts_with("/firecrawl/v2/") {
            "ignoreInvalidURLs"
        } else {
            "ignoreInvalidUrls"
        };
        for ignore in [false, true] {
            let mut body = json!({"urls": ["https://example.com/", "https://user:pass@example.com/"],
                                  "webBotAuth": true});
            body[ignore_key] = json!(ignore);
            let (status, out) = post(&s, route, body).await;
            assert_400(
                status,
                &out,
                "webBotAuth cannot be combined with credentials in the URL",
            );
        }
    }
    let origin = origin("").await;
    for route in ["/v1/scrape", "/firecrawl/v2/scrape"] {
        let (status, out) = post(
            &s,
            route,
            json!({"url": format!("{}/page", origin.uri()), "webBotAuth": true,
                   "actions": [], "waitFor": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{route}: {out}");
    }
}

#[tokio::test]
async fn the_directory_is_signed_public_and_served_for_its_own_host_only() {
    let s = app(Some(key()));
    let r = s
        .get(crw_core::web_bot_auth::DIRECTORY_PATH)
        .add_header(
            header::HOST,
            HeaderValue::from_static("signature-agent.test"),
        )
        .await;
    r.assert_status_ok();
    let h = r.headers();
    let get = |n: &str| {
        h.get(n)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(
        get("content-type"),
        crw_core::web_bot_auth::DIRECTORY_MEDIA_TYPE
    );
    assert_eq!(get("access-control-allow-origin"), "*");
    assert_eq!(
        get("access-control-expose-headers"),
        "Signature, Signature-Input, Content-Digest"
    );
    assert!(get("cache-control").contains("max-age=3600"));
    let body = r.text();
    let jwks: Value = serde_json::from_str(&body).unwrap();
    let jwk = &jwks["keys"][0];
    assert_eq!(jwk["x"], TEST_X);
    assert_eq!(jwk["kty"], "OKP");
    assert!(
        jwk.get("d").is_none(),
        "the private key must never be served"
    );
    assert!(!body.contains(TEST_SEED));

    // Content-Digest covers the body; the signature covers the digest and the
    // authority, under the published key.
    let digest = ring::digest::digest(&ring::digest::SHA256, body.as_bytes());
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
    assert_eq!(get("content-digest"), format!("sha-256=:{b64}:"));
    let input = get("signature-input");
    let params = input.strip_prefix("binding=").expect("binding label");
    assert!(
        params.contains("tag=\"http-message-signatures-directory\""),
        "{input}"
    );
    let base = format!(
        "\"@authority\";req: signature-agent.test\n\"content-digest\": sha-256=:{b64}:\n\"@signature-params\": {params}"
    );
    let sig = get("signature");
    let sig = sig
        .strip_prefix("binding=:")
        .and_then(|v| v.strip_suffix(':'))
        .expect("binding signature");
    let sig = base64::engine::general_purpose::STANDARD
        .decode(sig)
        .unwrap();
    let x = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(TEST_X)
        .unwrap();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, x)
        .verify(base.as_bytes(), &sig)
        .expect("the directory signature verifies");

    for host in ["other.test", "signature-agent.test.evil.test"] {
        let r = s
            .get(crw_core::web_bot_auth::DIRECTORY_PATH)
            .add_header(header::HOST, HeaderValue::from_static(host))
            .await;
        r.assert_status(StatusCode::NOT_FOUND);
    }
    let r = app(None)
        .get(crw_core::web_bot_auth::DIRECTORY_PATH)
        .add_header(
            header::HOST,
            HeaderValue::from_static("signature-agent.test"),
        )
        .await;
    r.assert_status(StatusCode::NOT_FOUND);
}

/// Verifiers fetch the directory anonymously: no API key, even on a server
/// that requires one everywhere else.
#[tokio::test]
async fn the_directory_needs_no_api_key() {
    let mut config: AppConfig = toml::from_str("[auth]\napi_keys = [\"secret\"]").unwrap();
    config.web_bot_auth = key();
    let state = AppState::new(config).expect("AppState::new failed");
    let s = TestServer::new(create_app(state));
    let r = s
        .get(crw_core::web_bot_auth::DIRECTORY_PATH)
        .add_header(
            header::HOST,
            HeaderValue::from_static("signature-agent.test"),
        )
        .await;
    r.assert_status_ok();
    s.post("/v1/scrape")
        .json(&json!({"url": "https://example.com/"}))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

/// The body check runs inside the auth layer: no key is a 401 before any body
/// is read, and a valid key reaches the refusal.
#[tokio::test]
async fn auth_is_checked_before_the_webbotauth_refusal() {
    let mut config: AppConfig =
        toml::from_str("[auth]\napi_keys = [\"secret\"]\n[server]\nrate_limit_rps = 0").unwrap();
    config.web_bot_auth = key();
    let s = TestServer::new(create_app(
        AppState::new(config).expect("AppState::new failed"),
    ));
    let body = json!({"url": "https://example.com/", "webBotAuth": true});
    s.post("/v1/crawl")
        .json(&body)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    let r = s
        .post("/v1/crawl")
        .add_header(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        )
        .json(&body)
        .await;
    assert_400(
        r.status_code(),
        &r.json(),
        "webBotAuth is not supported on /v1/crawl yet",
    );
}
