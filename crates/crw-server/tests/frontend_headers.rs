//! `x-crw-*` request headers carry grants only a trusted front end may make
//! (cache scope, cloak access and byte cap, paid search rescue, deadline
//! marker). `[server].trust_frontend_headers` decides whether they count.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum_test::TestServer;
use crw_core::config::AppConfig;
use crw_server::app::create_app;
use crw_server::state::AppState;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn app(trust: Option<bool>, search_backend: &str) -> TestServer {
    // SAFETY: test-only env opt-in, set before the server handles any request.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let trust = trust.map_or(String::new(), |t| format!("trust_frontend_headers = {t}"));
    let config: AppConfig = toml::from_str(&format!(
        r#"
[server]
rate_limit_rps = 0
{trust}
[renderer]
mode = "none"
[search]
enabled = true
search_backend_url = "{search_backend}"
"#
    ))
    .unwrap();
    TestServer::new(create_app(AppState::new(config).unwrap()))
}

async fn origin() -> MockServer {
    let mock = MockServer::start().await;
    let page = format!(
        "<html><body><article><p>{}</p></article></body></html>",
        "A paragraph of ordinary page text. ".repeat(30)
    );
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": "q", "number_of_results": 1, "answers": [], "corrections": [],
            "infoboxes": [], "suggestions": [], "unresponsive_engines": [],
            "results": [{"url": "https://example.com/", "title": "t", "engine": "e",
                         "content": "c", "score": 1.0, "category": "general"}]
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(page, "text/html"))
        .mount(&mock)
        .await;
    mock
}

/// Whether a scrape carrying `header` is kept apart from a plain scrape of the
/// same URL. The cache key holds the scope and both cloak bits, so a second
/// origin hit means the header reached the request.
async fn header_changes_the_scrape(trust: Option<bool>, header: (&str, &str)) -> bool {
    // The page cache is process-wide and wiremock reuses ports, so every case
    // needs a path of its own.
    static CASE: AtomicUsize = AtomicUsize::new(0);
    let page = format!("/page-{}", CASE.fetch_add(1, Ordering::Relaxed));
    let origin = origin().await;
    let server = app(trust, &origin.uri());
    let body = json!({"url": format!("{}{page}", origin.uri()), "formats": ["markdown"]});
    server
        .post("/v1/scrape")
        .json(&body)
        .await
        .assert_status_ok();
    server
        .post("/v1/scrape")
        .add_header(header.0, header.1)
        .json(&body)
        .await
        .assert_status_ok();
    let hits = origin.received_requests().await.unwrap();
    hits.iter().filter(|r| r.url.path() == page).count() == 2
}

const SCRAPE_HEADERS: [(&str, &str); 3] = [
    ("x-crw-cache-scope", "tenant-a"),
    ("x-crw-cloak-allow", "1"),
    ("x-crw-force-cloak", "1"),
];

#[tokio::test]
async fn scrape_headers_are_ignored_by_default() {
    for header in SCRAPE_HEADERS {
        assert!(
            !header_changes_the_scrape(None, header).await,
            "{header:?} was honoured without trust_frontend_headers"
        );
    }
}

#[tokio::test]
async fn scrape_headers_work_when_trusted() {
    for header in SCRAPE_HEADERS {
        assert!(
            header_changes_the_scrape(Some(true), header).await,
            "{header:?} was ignored with trust_frontend_headers on"
        );
    }
}

/// Every surface that serves search, so a route mounted elsewhere is covered.
#[tokio::test]
async fn paid_rescue_is_forwarded_only_when_trusted() {
    for (trust, expected) in [(None, false), (Some(false), false), (Some(true), true)] {
        for route in ["/v1/search", "/firecrawl/v1/search"] {
            let backend = origin().await;
            app(trust, &backend.uri())
                .post(route)
                .add_header("X-Crw-Paid-Rescue", "1")
                .json(&json!({"query": "q"}))
                .await
                .assert_status_ok();
            let sent = backend.received_requests().await.unwrap();
            assert!(!sent.is_empty());
            assert_eq!(
                sent.iter()
                    .any(|r| r.headers.contains_key("x-crw-paid-rescue")),
                expected,
                "{route} with trust {trust:?}"
            );
        }
    }
}
