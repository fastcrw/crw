//! The `question` format through the real router: `/v1`, `/firecrawl/v2` and
//! batch against a loopback origin and a mocked OpenAI-compatible provider, plus
//! the refusals on crawl, search and root `/v2`.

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

const PAGE: &str = "<html><body><main><h1>Pricing</h1><p>The Pro plan costs 29 USD per month \
    and includes ten seats for your whole team.</p></main></body></html>";

fn app(llm_base: Option<&str>) -> TestServer {
    app_with(llm_base, None)
}

fn app_with(llm_base: Option<&str>, byok_header: Option<&str>) -> TestServer {
    // SAFETY: every test in this file sets the same value before any request.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let mut config: AppConfig = toml::from_str("[server]\nrate_limit_rps = 0").unwrap();
    if let Some(base) = llm_base {
        config.extraction.llm = Some(crw_core::config::LlmConfig {
            provider: "openai".into(),
            api_key: "test-key".into(),
            model: "test-model".into(),
            base_url: Some(format!("{base}/v1")),
            require_byok_header: byok_header.map(str::to_string),
            ..Default::default()
        });
    }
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

/// One origin page and one provider, on the same mock server.
async fn upstream() -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(PAGE, "text/html"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": "29 USD per month"}}],
            "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
        })))
        .mount(&server)
        .await;
    let url = format!("{}/page", server.uri());
    (server, url)
}

async fn llm_calls(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/v1/chat/completions")
        .count()
}

async fn post(s: &TestServer, route: &str, body: Value) -> (StatusCode, Value) {
    let r = s.post(route).json(&body).await;
    (r.status_code(), r.json())
}

fn error_of(body: &Value) -> String {
    body["error"].as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn v1_scrape_answers_and_a_question_only_request_returns_no_markdown() {
    let (mock, url) = upstream().await;
    let s = app(Some(&mock.uri()));
    let (status, body) = post(
        &s,
        "/v1/scrape",
        json!({"url": url, "formats": ["question"], "question": "How much is Pro?"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["answer"], "29 USD per month");
    assert!(body["data"]["markdown"].is_null(), "{body}");
    assert_eq!(llm_calls(&mock).await, 1);

    // With markdown requested too, both come back.
    let (_, body) = post(
        &s,
        "/v1/scrape",
        json!({"url": url, "formats": ["markdown", "question"], "question": "How much is Pro?"}),
    )
    .await;
    assert_eq!(body["data"]["answer"], "29 USD per month");
    assert!(
        body["data"]["markdown"]
            .as_str()
            .unwrap()
            .contains("Pro plan")
    );
}

#[tokio::test]
async fn v1_scrape_refuses_a_question_without_a_model_or_a_required_byok_key() {
    let (mock, url) = upstream().await;
    let s = app(None);
    let (status, body) = post(
        &s,
        "/v1/scrape",
        json!({"url": url, "formats": ["question"], "question": "Q?"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        error_of(&body).contains("question format requires LLM config"),
        "{body}"
    );

    // A SaaS-fronted deploy demands the tenant key, as it does for summary.
    let s = app_with(Some(&mock.uri()), Some("x-tenant-key"));
    let (status, body) = post(
        &s,
        "/v1/scrape",
        json!({"url": url, "formats": ["question"], "question": "Q?"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(llm_calls(&mock).await, 0);
}

#[tokio::test]
async fn v1_scrape_validates_the_question_before_any_fetch_or_model_call() {
    let (mock, url) = upstream().await;
    let s = app(Some(&mock.uri()));
    let too_long = "q".repeat(10_001);
    for body in [
        json!({"url": url, "formats": ["question"]}),
        json!({"url": url, "formats": ["markdown"], "question": "Q?"}),
        json!({"url": url, "formats": ["question"], "question": "   "}),
        json!({"url": url, "formats": ["question"], "question": too_long}),
    ] {
        let (status, resp) = post(&s, "/v1/scrape", body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {resp}");
    }
    assert_eq!(llm_calls(&mock).await, 0);
    let fetched = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/page")
        .count();
    assert_eq!(fetched, 0, "validation must run before the fetch");
}

#[tokio::test]
async fn firecrawl_v2_accepts_question_and_the_freeform_query_object() {
    let (mock, url) = upstream().await;
    let s = app(Some(&mock.uri()));
    for formats in [
        json!([{"type": "question", "question": "How much is Pro?"}]),
        json!([{"type": "query", "prompt": "How much is Pro?", "mode": "freeform"}]),
        json!([{"type": "query", "prompt": "How much is Pro?"}]),
    ] {
        let (status, body) = post(
            &s,
            "/firecrawl/v2/scrape",
            json!({"url": url, "formats": formats}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{formats}: {body}");
        assert_eq!(body["data"]["answer"], "29 USD per month", "{formats}");
        assert!(body["data"]["markdown"].is_null(), "{formats}: {body}");
    }
    assert_eq!(llm_calls(&mock).await, 3);
}

#[tokio::test]
async fn firecrawl_v2_refuses_malformed_question_entries() {
    let (mock, url) = upstream().await;
    let s = app(Some(&mock.uri()));
    let too_long = "q".repeat(10_001);
    let cases = [
        (
            json!([{"type": "query", "prompt": "Q?", "mode": "directQuote"}]),
            "directQuote",
        ),
        (
            json!([{"type": "query", "prompt": "Q?", "mode": "other"}]),
            "mode",
        ),
        (json!([{"type": "question", "question": ""}]), "question"),
        (json!([{"type": "question", "question": too_long}]), "10000"),
        (
            json!([
                {"type": "question", "question": "A?"},
                {"type": "question", "question": "B?"}
            ]),
            "only one question",
        ),
        (json!(["question"]), "question"),
    ];
    for (formats, want) in cases {
        let (status, body) = post(
            &s,
            "/firecrawl/v2/scrape",
            json!({"url": url, "formats": formats}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{formats}: {body}");
        assert!(error_of(&body).contains(want), "{formats}: {body}");
    }
    assert_eq!(llm_calls(&mock).await, 0);
}

#[tokio::test]
async fn root_v2_never_runs_the_question_format() {
    let (mock, url) = upstream().await;
    let s = app(Some(&mock.uri()));
    let plain = post(
        &s,
        "/v2/scrape",
        json!({"url": url, "formats": ["markdown"]}),
    )
    .await;
    // The object and bare-string forms are unknown formats, exactly as before.
    for formats in [
        json!([{"type": "question", "question": "How much is Pro?"}, "markdown"]),
        json!(["question", "markdown"]),
    ] {
        let (status, body) = post(&s, "/v2/scrape", json!({"url": url, "formats": formats})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{formats}: {body}");
        assert_eq!(body["success"], false, "{body}");
        assert!(
            error_of(&body)
                .starts_with("Invalid request: Unknown format 'question'. Valid formats:"),
            "{formats}: {body}"
        );
    }
    // `query` stays an ignored, warned-about format: the page is scraped and no
    // answer comes back.
    let (status, body) = post(
        &s,
        "/v2/scrape",
        json!({"url": url, "formats": [
            {"type": "query", "prompt": "How much is Pro?", "mode": "freeform"}, "markdown"
        ]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["answer"].is_null(), "{body}");
    assert_eq!(body["data"]["markdown"], plain.1["data"]["markdown"]);
    assert!(
        body["warning"].as_str().unwrap_or_default()
            == "the following requested formats are not yet produced by this engine and were ignored: query",
        "{body}"
    );
    assert_eq!(
        llm_calls(&mock).await,
        0,
        "root /v2 must make no model call"
    );
}

#[tokio::test]
async fn batch_documents_carry_the_answer() {
    let (mock, url) = upstream().await;
    let s = app(Some(&mock.uri()));
    let (status, body) = post(
        &s,
        "/v1/batch/scrape",
        json!({"urls": [url], "formats": ["question"], "question": "How much is Pro?"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    let mut docs = Vec::new();
    for _ in 0..200 {
        let b: Value = s.get(&format!("/v1/batch/scrape/{id}")).await.json();
        if b["status"] == "completed" {
            docs = b["data"].as_array().cloned().unwrap_or_default();
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0]["answer"], "29 USD per month", "{}", docs[0]);
}

/// The billing count is `completed - blocked`, so an unanswered question has to
/// be counted blocked: the same page fails on `/v1/scrape`.
#[tokio::test]
async fn a_batch_page_whose_question_failed_is_counted_blocked() {
    let (_mock, url) = upstream().await;
    let broken_model = MockServer::start().await;
    let s = app(Some(&broken_model.uri()));
    for (formats, blocked) in [
        (json!(["question"]), 1),
        (json!(["question", "markdown"]), 0),
    ] {
        let (_, body) = post(
            &s,
            "/v1/batch/scrape",
            json!({"urls": [url], "formats": formats, "question": "How much is Pro?"}),
        )
        .await;
        let id = body["id"].as_str().unwrap().to_string();
        let mut job = Value::Null;
        for _ in 0..200 {
            job = s.get(&format!("/v1/batch/scrape/{id}")).await.json();
            if job["status"] == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(job["completed"], 1, "{job}");
        assert_eq!(job["blocked"].as_u64().unwrap_or(0), blocked, "{job}");
    }
}

#[tokio::test]
async fn crawl_and_search_refuse_the_question_format() {
    let (mock, url) = upstream().await;
    let s = app(Some(&mock.uri()));
    for (route, body) in [
        ("/v1/crawl", json!({"url": url, "formats": ["question"]})),
        (
            "/v1/search",
            json!({"query": "pricing", "scrapeOptions": {"formats": ["question"], "question": "Q?"}}),
        ),
    ] {
        let (status, resp) = post(&s, route, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{route}: {resp}");
        assert!(error_of(&resp).contains("question"), "{route}: {resp}");
    }
    assert_eq!(llm_calls(&mock).await, 0);
}
