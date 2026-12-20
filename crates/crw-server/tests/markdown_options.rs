//! `markdownIncludeLinks` / `markdownIncludeImages` and the `headings` format
//! through the real router over a real HTTP tier, against loopback pages.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum_test::TestServer;
use crw_core::config::{AppConfig, RendererConfig, RendererMode, StealthConfig};
use crw_renderer::FallbackRenderer;
use crw_server::app::create_app;
use crw_server::state::AppState;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// An article with links, a reference image and an image-only line.
const ARTICLE: &str = r#"<html><head><title>Guide</title></head><body><main>
<h1>Install guide</h1>
<p>Read the <a href="https://docs.example.com/very/long/path/install?utm_source=x">install docs</a>
and the <a href="/faq">FAQ</a> before you start. The tool works on every platform we ship.</p>
<p><img src="/hero.png" alt="hero banner"></p>
<h2 hidden>Hidden section</h2>
<h2>Next steps</h2>
<p>Then open the <a href="/dashboard">dashboard</a> and create a key for your account.</p>
</main></body></html>"#;

fn app() -> TestServer {
    // SAFETY: every test in this file sets the same value before any request.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let config: AppConfig = toml::from_str("[server]\nrate_limit_rps = 0").unwrap();
    let mut state = AppState::new(config).expect("AppState::new failed");
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    cfg.chrome_hedge = false;
    state.renderer = Arc::new(
        FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .expect("renderer builds"),
    );
    TestServer::new(create_app(state))
}

async fn origin(pages: &[(&str, u16, String)]) -> MockServer {
    let server = MockServer::start().await;
    for (p, status, body) in pages {
        Mock::given(method("GET"))
            .and(path(*p))
            .respond_with(ResponseTemplate::new(*status).set_body_raw(body.clone(), "text/html"))
            .mount(&server)
            .await;
    }
    server
}

async fn post(s: &TestServer, route: &str, body: Value) -> (StatusCode, Value) {
    let r = s.post(route).json(&body).await;
    (r.status_code(), r.json())
}

/// Poll a batch or crawl job until it finishes; its documents.
async fn finished(s: &TestServer, route: &str) -> Vec<Value> {
    for _ in 0..200 {
        let body: Value = s.get(route).await.json();
        if body["status"] == "completed" {
            return body["data"].as_array().cloned().unwrap_or_default();
        }
        assert_ne!(body["status"], "failed", "{body}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{route} did not finish");
}

/// A document without what differs between two fetches of one page (its
/// timing, the attempt log and the v2 scrape id), so runs compare byte for
/// byte.
fn untimed(mut doc: Value) -> String {
    if let Some(m) = doc.get_mut("metadata").and_then(Value::as_object_mut) {
        m.remove("elapsedMs");
        m.remove("scrapeId");
    }
    for attempt in doc["renderAttempts"].as_array_mut().into_iter().flatten() {
        attempt.as_object_mut().unwrap().remove("ms");
    }
    serde_json::to_string(&doc).unwrap()
}

const OFF: [(&str, bool); 2] = [
    ("markdownIncludeLinks", false),
    ("markdownIncludeImages", false),
];

fn with(mut body: Value, switches: &[(&str, bool)]) -> Value {
    for (k, v) in switches {
        body[*k] = json!(v);
    }
    body
}

#[tokio::test]
async fn v1_scrape_strips_links_and_images_and_default_is_unchanged() {
    let o = origin(&[("/a", 200, ARTICLE.into())]).await;
    let s = app();
    let base = json!({"url": format!("{}/a", o.uri()), "formats": ["markdown"], "maxAge": 0});

    let (_, plain) = post(&s, "/v1/scrape", base.clone()).await;
    let md = plain["data"]["markdown"].as_str().unwrap();
    assert!(md.contains("](https://docs.example.com/very/long"), "{md}");
    assert!(md.contains("![hero banner]"), "{md}");

    // `true` is the default, byte for byte.
    let (_, on) = post(
        &s,
        "/v1/scrape",
        with(
            base.clone(),
            &[
                ("markdownIncludeLinks", true),
                ("markdownIncludeImages", true),
            ],
        ),
    )
    .await;
    assert_eq!(untimed(on["data"].clone()), untimed(plain["data"].clone()));

    let (status, off) = post(&s, "/v1/scrape", with(base.clone(), &OFF)).await;
    assert_eq!(status, StatusCode::OK, "{off}");
    assert_eq!(off["success"], true, "{off}");
    let stripped = off["data"]["markdown"].as_str().unwrap();
    assert!(!stripped.contains("]("), "{stripped}");
    assert!(!stripped.contains("hero banner"), "{stripped}");
    for words in ["install docs", "FAQ", "dashboard", "create a key"] {
        assert!(stripped.contains(words), "{words}: {stripped}");
    }
    assert!(stripped.len() < md.len());
    // sourceHash fingerprints the canonical markdown, whatever is returned.
    assert_eq!(off["data"]["sourceHash"], plain["data"]["sourceHash"]);
    assert!(off["data"].get("warnings").is_none(), "{off}");

    // Links off alone keeps the image.
    let (_, links) = post(
        &s,
        "/v1/scrape",
        with(base, &[("markdownIncludeLinks", false)]),
    )
    .await;
    let links = links["data"]["markdown"].as_str().unwrap();
    assert!(links.contains("![hero banner](") && links.contains("install docs"));
    assert!(!links.contains("docs.example.com"), "{links}");
}

#[tokio::test]
async fn v1_batch_and_crawl_apply_the_switches() {
    let o = origin(&[("/a", 200, ARTICLE.into())]).await;
    let s = app();
    let url = format!("{}/a", o.uri());

    let (status, started) = post(
        &s,
        "/v1/batch/scrape",
        with(
            json!({"urls": [url], "formats": ["markdown"], "maxAge": 0}),
            &OFF,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let id = started["id"].as_str().unwrap();
    let docs = finished(&s, &format!("/v1/batch/scrape/{id}")).await;
    let md = docs[0]["markdown"].as_str().unwrap();
    assert!(md.contains("install docs") && !md.contains("](") && !md.contains("hero"));

    let (status, started) = post(
        &s,
        "/v1/crawl",
        json!({"url": url, "limit": 1, "maxDepth": 0,
               "scrapeOptions": {"formats": ["markdown"], "markdownIncludeLinks": false}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let id = started["id"].as_str().unwrap();
    let docs = finished(&s, &format!("/v1/crawl/{id}")).await;
    let md = docs[0]["markdown"].as_str().unwrap();
    assert!(
        md.contains("install docs") && !md.contains("docs.example.com"),
        "{md}"
    );
    assert!(md.contains("![hero banner]("), "{md}");
}

/// `/v2` and `/firecrawl/v2` answer exactly as without the keys.
#[tokio::test]
async fn v2_surfaces_ignore_the_switches() {
    let o = origin(&[("/a", 200, ARTICLE.into())]).await;
    let url = format!("{}/a", o.uri());
    for mount in ["/v2", "/firecrawl/v2"] {
        let s = app();
        let body = json!({"url": url, "formats": ["markdown"], "maxAge": 0});
        let (_, plain) = post(&s, &format!("{mount}/scrape"), body.clone()).await;
        let (_, keyed) = post(&s, &format!("{mount}/scrape"), with(body, &OFF)).await;
        assert!(
            plain["data"]["markdown"]
                .as_str()
                .unwrap()
                .contains("](https://docs.example.com")
        );
        assert_eq!(
            untimed(keyed["data"].clone()),
            untimed(plain["data"].clone())
        );

        let batch = json!({"urls": [url], "formats": ["markdown"], "maxAge": 0});
        let mut runs = Vec::new();
        for b in [batch.clone(), with(batch, &OFF)] {
            let (status, started) = post(&s, &format!("{mount}/batch/scrape"), b).await;
            assert_eq!(status, StatusCode::OK, "{started}");
            let id = started["id"].as_str().unwrap();
            let docs = finished(&s, &format!("{mount}/batch/scrape/{id}")).await;
            runs.push(untimed(docs[0].clone()));
        }
        assert_eq!(runs[0], runs[1], "{mount}/batch/scrape");

        let crawl = json!({"url": url, "limit": 1, "maxDiscoveryDepth": 0,
                           "scrapeOptions": {"formats": ["markdown"]}});
        let mut keyed = crawl.clone();
        keyed["scrapeOptions"]["markdownIncludeLinks"] = json!(false);
        keyed["scrapeOptions"]["markdownIncludeImages"] = json!(false);
        let mut runs = Vec::new();
        for b in [crawl, keyed] {
            let (status, started) = post(&s, &format!("{mount}/crawl"), b).await;
            assert_eq!(status, StatusCode::OK, "{started}");
            let id = started["id"].as_str().unwrap();
            let docs = finished(&s, &format!("{mount}/crawl/{id}")).await;
            runs.push(untimed(docs[0].clone()));
        }
        assert_eq!(runs[0], runs[1], "{mount}/crawl");
        assert!(
            runs[0].contains("](https://docs.example.com"),
            "{}",
            runs[0]
        );
    }
}

/// The verdict is taken on the canonical markdown: an error page over the size
/// bar only because of its link destinations answers the same with the
/// switches on and off.
#[tokio::test]
async fn a_link_heavy_404_keeps_its_verdict() {
    let links: String = (0..40)
        .map(|i| {
            format!(
                "<li><a href=\"https://example.com/archive/2026/12/some/very/long/path/segment/{i}?ref=nav\">p{i}</a></li>"
            )
        })
        .collect();
    let page = format!("<html><body><h1>Not found</h1><ul>{links}</ul></body></html>");
    let o = origin(&[("/gone", 404, page)]).await;
    let s = app();
    let base = json!({"url": format!("{}/gone", o.uri()), "formats": ["markdown"],
                      "onlyMainContent": false, "maxAge": 0});
    let (_, on) = post(&s, "/v1/scrape", base.clone()).await;
    let canonical = on["data"]["markdown"].as_str().unwrap().len();
    assert!(
        canonical >= 2_500,
        "fixture must clear the bar: {canonical}"
    );
    let (_, off) = post(&s, "/v1/scrape", with(base, &OFF)).await;
    assert!(
        off["data"]["markdown"].as_str().unwrap().len() < 2_500,
        "{off}"
    );
    assert_eq!(off["success"], on["success"], "{off}");
    assert_eq!(off["errorCode"], on["errorCode"], "{off}");
}

/// An image-only page with images off is the success it is, with empty
/// markdown: `has_no_content` read the canonical markdown.
#[tokio::test]
async fn an_image_only_page_answers_success_with_empty_markdown() {
    let page = "<html><body><main>\
        <p><img src=\"/a.png\" alt=\"first photo of the harbour at night\"></p>\
        <p><img src=\"/b.png\" alt=\"second photo of the harbour in the morning\"></p>\
        </main></body></html>";
    let o = origin(&[("/g", 200, page.into())]).await;
    let s = app();
    let base = json!({"url": format!("{}/g", o.uri()), "formats": ["markdown"], "maxAge": 0});
    let (_, on) = post(&s, "/v1/scrape", base.clone()).await;
    assert_eq!(on["success"], true, "{on}");
    let md = on["data"]["markdown"].as_str().unwrap();
    assert!(md.trim_start().starts_with("![first photo"), "{md}");
    let (status, off) = post(
        &s,
        "/v1/scrape",
        with(base, &[("markdownIncludeImages", false)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{off}");
    assert_eq!(off["success"], true, "{off}");
    assert_eq!(
        off["data"]["markdown"].as_str().unwrap().trim(),
        "",
        "{off}"
    );
}

#[tokio::test]
async fn switches_without_markdown_are_a_400_everywhere() {
    let s = app();
    let url = "https://example.com/";
    for (route, body) in [
        (
            "/v1/scrape",
            json!({"url": url, "formats": ["links"], "markdownIncludeLinks": false}),
        ),
        (
            "/v1/batch/scrape",
            json!({"urls": [url], "formats": ["html"], "markdownIncludeImages": false}),
        ),
        (
            "/v1/crawl",
            json!({"url": url, "scrapeOptions": {"formats": ["html"], "markdownIncludeLinks": false}}),
        ),
    ] {
        let (status, body) = post(&s, route, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{route}: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("add \"markdown\" to formats"),
            "{route}: {body}"
        );
    }
    // `true` without markdown is the default spelled out: accepted.
    let (status, body) = post(
        &s,
        "/v1/crawl",
        json!({"url": url, "formats": ["html"], "markdownIncludeLinks": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // MCP `crw_crawl` goes through the same validator.
    let r: Value = s
        .post("/mcp")
        .content_type("application/json")
        .json(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "crw_crawl",
            "arguments": {"url": url, "formats": ["html"], "markdownIncludeImages": false}}}),
        )
        .await
        .json();
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(
        r.to_string().contains("add \\\"markdown\\\" to formats"),
        "{r}"
    );
}

#[tokio::test]
async fn headings_on_v1_and_refused_where_they_do_not_fit() {
    let o = origin(&[("/a", 200, ARTICLE.into())]).await;
    let s = app();
    let (_, r) = post(
        &s,
        "/v1/scrape",
        json!({"url": format!("{}/a", o.uri()), "formats": ["headings"]}),
    )
    .await;
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(
        r["data"]["headings"],
        json!([{"level": 1, "text": "Install guide"}, {"level": 2, "text": "Next steps"}])
    );
    assert!(r["data"].get("markdown").is_none());

    // Absent unless asked for.
    let (_, r) = post(&s, "/v1/scrape", json!({"url": format!("{}/a", o.uri())})).await;
    assert!(r["data"].get("headings").is_none(), "{r}");

    let (status, r) = post(
        &s,
        "/v1/search",
        json!({"query": "q", "scrapeOptions": {"formats": ["headings"]}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{r}");
    assert!(r["error"].as_str().unwrap().contains("headings"), "{r}");

    // v2 keeps its unknown-format error.
    let unknown = crw_core::types::OutputFormat::parse_loose("headings").unwrap_err();
    let (status, r) = post(
        &s,
        "/v2/scrape",
        json!({"url": "https://example.com", "formats": ["headings"]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{r}");
    assert!(r["error"].as_str().unwrap().contains("'headings'"), "{r}");
    let (_, r) = post(
        &s,
        "/v2/search",
        json!({"query": "q", "scrapeOptions": {"formats": ["headings"]}}),
    )
    .await;
    assert_eq!(
        r["error"].as_str().unwrap(),
        format!("Invalid request: Invalid search request: {unknown}")
    );
}
