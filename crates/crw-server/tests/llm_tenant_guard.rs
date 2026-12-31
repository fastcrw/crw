//! `[extraction.llm].require_byok_header` through the real router: on every
//! route that can end in a model call, a request with neither the header nor
//! its own LLM key must not spend the server's key.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum_test::TestServer;
use axum_test::multipart::{MultipartForm, Part};
use crw_core::config::{AppConfig, LlmConfig, RendererConfig, RendererMode, StealthConfig};
use crw_renderer::FallbackRenderer;
use crw_server::app::create_app;
use crw_server::state::AppState;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const HEADER: &str = "x-crw-tenant";
const SERVER_KEY: &str = "server-key";
const CALLER_KEY: &str = "caller-key";
const REFUSAL: &str = "BYOK header guard active";
const PAGE: &str = "<html><body><main><h1>Pricing</h1><p>The Pro plan costs 29 USD per month \
    and includes ten seats for your whole team.</p></main></body></html>";
const SAMPLE_PDF: &[u8] = include_bytes!("fixtures/sample.pdf");

/// Origin page, search backend and model provider on one mock server.
struct Rig {
    mock: MockServer,
    app: TestServer,
    page: String,
}

impl Rig {
    async fn new(guard: Option<&str>, tweak: impl FnOnce(&mut AppConfig)) -> Self {
        // SAFETY: every test in this file sets the same value before any request.
        unsafe {
            std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
        }
        let mock = MockServer::start().await;
        let page = format!("{}/page", mock.uri());
        Mock::given(method("GET"))
            .and(path("/page"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(PAGE, "text/html"))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "pro plan price",
                "number_of_results": 1,
                "results": [{
                    "url": page, "title": "Pro plan price", "engine": "google",
                    "content": "The pro plan price is 29 USD", "score": 1.0,
                    "category": "general"
                }]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "29 USD per month [1]"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
            })))
            .mount(&mock)
            .await;

        let mut config: AppConfig = toml::from_str(&format!(
            "[server]\nrate_limit_rps = 0\ntrust_frontend_headers = true\n[search]\nenabled = true\nsearch_backend_url = \"{}\"\n",
            mock.uri()
        ))
        .unwrap();
        config.extraction.llm = Some(LlmConfig {
            provider: "openai".into(),
            api_key: SERVER_KEY.into(),
            model: "test-model".into(),
            base_url: Some(format!("{}/v1", mock.uri())),
            require_byok_header: guard.map(str::to_string),
            ..Default::default()
        });
        tweak(&mut config);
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
        let app = TestServer::new(create_app(state));
        Self { mock, app, page }
    }

    /// Sends the case, waits for the job it may have started, and returns the
    /// immediate answer.
    async fn send(&self, case: &Case, header: Option<&str>) -> (StatusCode, Value) {
        let req = self.app.post(case.route);
        let req = match &case.body {
            Body::Json(body) => req.json(body),
            Body::Upload(options) => req.multipart(
                MultipartForm::new()
                    .add_part(
                        "file",
                        Part::bytes(SAMPLE_PDF.to_vec())
                            .file_name("sample.pdf")
                            .mime_type("application/pdf"),
                    )
                    .add_text("options", options.to_string()),
            ),
        };
        let req = match header {
            Some(value) => req.add_header(HEADER, value),
            None => req,
        };
        let resp = req.await;
        let (status, body): (_, Value) = (resp.status_code(), resp.json());
        if let Some(poll) = case.poll {
            let id = body["id"]
                .as_str()
                .or_else(|| body["result"]["structuredContent"]["id"].as_str())
                .map(str::to_string)
                .or_else(|| {
                    let text = body["result"]["content"][0]["text"].as_str()?;
                    let v: Value = serde_json::from_str(text).ok()?;
                    v["id"].as_str().map(str::to_string)
                });
            if let Some(id) = id {
                self.wait_for(&format!("{poll}/{id}")).await;
            }
        }
        (status, body)
    }

    async fn wait_for(&self, status_url: &str) {
        for _ in 0..200 {
            let body: Value = self.app.get(status_url).await.json();
            if matches!(body["status"].as_str(), Some("completed" | "failed")) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{status_url} never settled");
    }

    /// The bearer token of every model call so far.
    async fn keys(&self) -> Vec<String> {
        self.mock
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/v1/chat/completions")
            .map(|r| {
                let auth = r.headers.get("authorization").expect("bearer");
                auth.to_str().unwrap().replace("Bearer ", "")
            })
            .collect()
    }
}

enum Body {
    Json(Value),
    Upload(Value),
}

struct Case {
    name: &'static str,
    route: &'static str,
    body: Body,
    /// Status route of the job this one starts.
    poll: Option<&'static str>,
    /// Whether the route can run on a key in the request.
    takes_key: bool,
}

impl Case {
    fn with_caller_key(&self) -> Self {
        let mut body = match &self.body {
            Body::Json(v) => v.clone(),
            Body::Upload(v) => v.clone(),
        };
        let target = if self.route == "/mcp" {
            &mut body["params"]["arguments"]
        } else {
            &mut body
        };
        target["llmApiKey"] = json!(CALLER_KEY);
        Self {
            body: match self.body {
                Body::Json(_) => Body::Json(body),
                Body::Upload(_) => Body::Upload(body),
            },
            ..*self
        }
    }
}

fn mcp(tool: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments }
    })
}

/// Every request shape that ends in a model call.
fn cases(page: &str) -> Vec<Case> {
    use base64::Engine;
    let pdf = base64::engine::general_purpose::STANDARD.encode(SAMPLE_PDF);
    let schema = json!({"type": "object", "properties": {"price": {"type": "string"}}});
    let json_v2 = json!([{"type": "json", "schema": schema}]);
    let answer = json!({
        "query": "pro plan price", "answer": true, "scrapeOptions": {"formats": ["markdown"]}
    });
    let summaries = json!({
        "query": "pro plan price", "summarizeResults": true,
        "scrapeOptions": {"formats": ["markdown"]}
    });
    let page_summaries = json!({
        "query": "pro plan price", "scrapeOptions": {"formats": ["summary"]}
    });
    let enrich = json!({
        "rows": [{"company": "Acme", "website": page}],
        "columns": [{"name": "price", "description": "Pro plan price", "type": "text"}]
    });
    let judge = json!({
        "url": page, "formats": ["markdown", "changeTracking"],
        "changeTracking": {"modes": ["gitDiff"], "previous": {"markdown": "old", "contentHash": "x"}},
        "goal": "price changes", "judgeEnabled": true
    });
    let tracking_json = json!({
        "url": page, "formats": ["changeTracking"],
        "changeTracking": {"modes": ["json"], "schema": schema}
    });

    let mut out = Vec::new();
    let mut add = |name, route, body, poll, takes_key| {
        out.push(Case {
            name,
            route,
            body,
            poll,
            takes_key,
        });
    };
    let j = Body::Json;
    let summary = json!({"url": page, "formats": ["summary"]});
    let with_schema = json!({"url": page, "formats": ["json"], "jsonSchema": schema});
    add("summary", "/v1/scrape", j(summary.clone()), None, true);
    add("json", "/v1/scrape", j(with_schema.clone()), None, true);
    let question = json!({"url": page, "formats": ["question"], "question": "Price?"});
    add("question", "/v1/scrape", j(question), None, true);
    add("tracking json", "/v1/scrape", j(tracking_json), None, true);
    add("judge", "/v1/scrape", j(judge.clone()), None, true);
    add(
        "v1 alias",
        "/firecrawl/v1/scrape",
        j(summary.clone()),
        None,
        true,
    );
    for route in ["/v2/scrape", "/firecrawl/v2/scrape"] {
        add("summary", route, j(summary.clone()), None, true);
        add(
            "json",
            route,
            j(json!({"url": page, "formats": json_v2})),
            None,
            true,
        );
        let tracking = json!({"url": page, "formats": [
            {"type": "changeTracking", "modes": ["json"], "schema": schema}
        ]});
        add("tracking json", route, j(tracking), None, true);
    }
    let batch = json!({"urls": [page], "formats": ["summary"]});
    for (route, poll) in [
        ("/v1/batch/scrape", "/v1/batch/scrape"),
        ("/v2/batch/scrape", "/v2/batch/scrape"),
        ("/firecrawl/v2/batch/scrape", "/v2/batch/scrape"),
    ] {
        add("batch", route, j(batch.clone()), Some(poll), true);
    }
    let crawl = json!({"url": page, "maxPages": 1, "formats": ["json"], "jsonSchema": schema});
    add(
        "crawl",
        "/v1/crawl",
        j(crawl.clone()),
        Some("/v1/crawl"),
        false,
    );
    let nested = json!({"url": page, "limit": 1, "scrapeOptions": {"formats": json_v2}});
    for route in ["/v2/crawl", "/firecrawl/v2/crawl"] {
        add("crawl", route, j(nested.clone()), Some("/v2/crawl"), false);
    }
    for route in ["/v1/search", "/v2/search", "/firecrawl/v2/search"] {
        add("answer", route, j(answer.clone()), None, true);
        add("summaries", route, j(summaries.clone()), None, true);
        add(
            "page summaries",
            route,
            j(page_summaries.clone()),
            None,
            false,
        );
    }
    for route in ["/v2/parse", "/firecrawl/v2/parse"] {
        add(
            "summary",
            route,
            Body::Upload(json!({"formats": ["summary"]})),
            None,
            false,
        );
        add(
            "json",
            route,
            Body::Upload(json!({"formats": json_v2})),
            None,
            false,
        );
    }
    let extract = json!({"urls": [page], "prompt": "the price", "schema": schema});
    add(
        "extract",
        "/v1/extract",
        j(extract.clone()),
        Some("/v1/extract"),
        true,
    );
    for route in ["/v2/extract", "/firecrawl/v2/extract"] {
        add(
            "extract",
            route,
            j(extract.clone()),
            Some("/v2/extract"),
            false,
        );
    }
    add("enrich", "/v1/enrich", j(enrich.clone()), None, true);

    let tool = |name: &str, args: &Value| j(mcp(name, args.clone()));
    add(
        "mcp scrape",
        "/mcp",
        tool("crw_scrape", &summary),
        None,
        true,
    );
    add("mcp judge", "/mcp", tool("crw_scrape", &judge), None, true);
    add(
        "mcp crawl",
        "/mcp",
        tool("crw_crawl", &crawl),
        Some("/v1/crawl"),
        false,
    );
    add(
        "mcp answer",
        "/mcp",
        tool("crw_search", &answer),
        None,
        true,
    );
    add(
        "mcp extract",
        "/mcp",
        tool("crw_extract", &extract),
        Some("/v1/extract"),
        true,
    );
    add(
        "mcp enrich",
        "/mcp",
        tool("crw_enrich", &enrich),
        None,
        true,
    );
    // The tool reads its options only when the arguments also carry a `url`.
    let upload = json!({"url": page, "contentBase64": pdf, "formats": ["summary"]});
    add(
        "mcp parse",
        "/mcp",
        tool("crw_parse_file", &upload),
        None,
        false,
    );
    out
}

fn assert_refused(case: &Case, status: StatusCode, body: &Value) {
    let (name, route) = (case.name, case.route);
    if route == "/mcp" {
        assert_eq!(body["result"]["isError"], json!(true), "{name}: {body}");
    } else {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{route} {name}: {body}");
    }
    assert!(body.to_string().contains(REFUSAL), "{route} {name}: {body}");
}

#[tokio::test]
async fn without_the_header_or_a_key_no_route_spends_the_server_key() {
    let rig = Rig::new(Some(HEADER), |_| {}).await;
    let mut spent = Vec::new();
    let mut answers = Vec::new();
    // An empty header value is what a proxy that blanks the header sends on.
    for header in [None, Some("")] {
        for case in cases(&rig.page) {
            let before = rig.keys().await.len();
            let (status, body) = rig.send(&case, header).await;
            let calls = rig.keys().await.len() - before;
            if calls > 0 {
                spent.push(format!("{} {}: {calls}", case.route, case.name));
            }
            answers.push((case, status, body));
        }
    }
    assert!(spent.is_empty(), "model calls on: {spent:#?}");
    for (case, status, body) in &answers {
        assert_refused(case, *status, body);
    }
}

#[tokio::test]
async fn with_the_header_every_route_runs_on_the_server_key() {
    let rig = Rig::new(Some("X-CRW-Tenant"), |_| {}).await;
    for case in cases(&rig.page) {
        let before = rig.keys().await.len();
        let (_, body) = rig.send(&case, Some("acme")).await;
        let keys = rig.keys().await.split_off(before);
        let at = format!("{} {}: {body}", case.route, case.name);
        assert!(!keys.is_empty(), "no model call, {at}");
        assert!(keys.iter().all(|k| k == SERVER_KEY), "{keys:?}, {at}");
    }
}

#[tokio::test]
async fn a_callers_own_key_is_used_alone_or_refused() {
    let rig = Rig::new(Some(HEADER), |_| {}).await;
    for case in cases(&rig.page) {
        let case = case.with_caller_key();
        let before = rig.keys().await.len();
        let (status, body) = rig.send(&case, None).await;
        let keys = rig.keys().await.split_off(before);
        let at = format!("{} {}: {body}", case.route, case.name);
        if case.takes_key {
            assert!(!keys.is_empty(), "no model call, {at}");
            assert!(keys.iter().all(|k| k == CALLER_KEY), "{keys:?}, {at}");
        } else {
            assert!(keys.is_empty(), "{keys:?}, {at}");
            assert_refused(&case, status, &body);
        }
    }
}

#[tokio::test]
async fn without_the_setting_nothing_is_refused() {
    let rig = Rig::new(None, |_| {}).await;
    for case in cases(&rig.page) {
        let before = rig.keys().await.len();
        let (_, body) = rig.send(&case, None).await;
        let keys = rig.keys().await.split_off(before);
        let at = format!("{} {}: {body}", case.route, case.name);
        assert!(!keys.is_empty(), "no model call, {at}");
        assert!(keys.iter().all(|k| k == SERVER_KEY), "{keys:?}, {at}");
    }
}

/// A request that asks for no model output works without the header, and the
/// operator's quality fallback, which would call the model on it, stays off.
#[tokio::test]
async fn a_plain_request_works_and_skips_the_quality_fallback() {
    let rig = Rig::new(Some(HEADER), |c| {
        c.extraction.llm_fallback.enable = true;
        c.extraction.llm_fallback.always_run = true;
    })
    .await;
    let plain = json!({"url": rig.page, "formats": ["markdown"]});
    let batch = json!({"urls": [rig.page], "formats": ["markdown"]});
    let search = json!({"query": "pro plan price", "scrapeOptions": {"formats": ["markdown"]}});
    let case = |route, body, poll| Case {
        name: "plain",
        route,
        body: Body::Json(body),
        poll,
        takes_key: false,
    };
    let all = [
        case("/v1/scrape", plain.clone(), None),
        case("/v2/scrape", plain.clone(), None),
        case("/v1/batch/scrape", batch, Some("/v1/batch/scrape")),
        case(
            "/v1/crawl",
            json!({"url": rig.page, "maxPages": 1}),
            Some("/v1/crawl"),
        ),
        case("/v1/search", search, None),
        case(
            "/kimi/search",
            json!({"text_query": "pro plan price"}),
            None,
        ),
        case("/mcp", mcp("crw_scrape", plain.clone()), None),
    ];
    for case in &all {
        let (status, body) = rig.send(case, None).await;
        assert_eq!(status, StatusCode::OK, "{}: {body}", case.route);
        assert_ne!(body["result"]["isError"], json!(true), "{body}");
        assert!(rig.keys().await.is_empty(), "{}", case.route);
    }
    let fetch = rig
        .app
        .post("/kimi/fetch")
        .json(&json!({"url": rig.page}))
        .await;
    fetch.assert_status_ok();
    assert!(fetch.text().contains("Pro plan"));
    assert!(rig.keys().await.is_empty());

    rig.send(&all[0], Some("acme")).await;
    assert_eq!(rig.keys().await, [SERVER_KEY]);
    rig.app
        .post("/kimi/fetch")
        .add_header(HEADER, "acme")
        .json(&json!({"url": rig.page}))
        .await
        .assert_status_ok();
    assert_eq!(rig.keys().await.len(), 2);
}

#[tokio::test]
async fn capabilities_say_what_this_caller_can_use() {
    let rig = Rig::new(Some(HEADER), |_| {}).await;
    for (header, usable) in [(None, false), (Some("acme"), true)] {
        let req = rig.app.get("/v1/capabilities");
        let req = match header {
            Some(v) => req.add_header(HEADER, v),
            None => req,
        };
        let body: Value = req.await.json();
        assert_eq!(body["llm"]["serverKeyConfigured"], json!(true));
        assert_eq!(body["llm"]["requireByokHeader"], json!(HEADER));
        assert_eq!(body["extract"]["supported"], json!(usable));
        assert_eq!(body["enrich"]["supported"], json!(usable));
        assert_eq!(body["search"]["answer"], json!(usable));
        assert_eq!(body["search"]["summarizeResults"], json!(usable));
    }
}

/// The tenant header may carry the `x-crw-` prefix, which the engine drops from
/// every caller by default: then it is a missing header, not a way in.
#[tokio::test]
async fn an_x_crw_tenant_header_needs_the_front_end_to_be_trusted() {
    let rig = Rig::new(Some("X-CRW-Tenant"), |c| {
        c.server.trust_frontend_headers = false
    })
    .await;
    for case in cases(&rig.page) {
        let (status, body) = rig.send(&case, Some("acme")).await;
        assert_refused(&case, status, &body);
    }
    assert!(rig.keys().await.is_empty());
}
