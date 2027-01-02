//! The `question` format through `scrape_url` and the upload path, against a
//! mocked origin and a mocked OpenAI-compatible provider. Each test is marked
//! "new" (fails on a build without the format) or "guard" (passes there too and
//! must keep passing).

use std::sync::Arc;

use crw_core::Deadline;
use crw_core::config::{ExtractionConfig, LlmConfig, RendererConfig, RendererMode, StealthConfig};
use crw_core::error::{CrwError, CrwResult};
use crw_core::types::{ChunkStrategy, FilterMode, OutputFormat, ScrapeData, ScrapeRequest};
use crw_crawl::pdf::{PdfSource, apply_llm_formats, convert_pdf_bytes};
use crw_crawl::single::scrape_url;
use crw_renderer::FallbackRenderer;
use crw_renderer::test_utils::StaticTier;
use crw_renderer::traits::PageFetcher;
use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const UA: &str = "crw-test/0.0";
const SAMPLE_PDF: &[u8] = include_bytes!("fixtures/sample.pdf");
const PAGE: &str = "<html><body><h1>Pricing</h1><p>The Pro plan costs 29 USD per month.</p>\
    <p>The Team plan costs 99 USD per month.</p></body></html>";
const QUESTION_SYSTEM: &str = "You answer one question about a web page";
const SUMMARY_SYSTEM: &str = "careful page summarizer";

fn allow_loopback() {
    // SAFETY: every test in this file sets the same value before any fetch.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
}

fn http_renderer() -> Arc<FallbackRenderer> {
    allow_loopback();
    let cfg = RendererConfig::default();
    Arc::new(FallbackRenderer::new(&cfg, UA, None, &StealthConfig::default()).expect("renderer"))
}

/// An HTTP tier plus one browser tier that always lands on `rendered`.
fn js_renderer(rendered: &str) -> Arc<FallbackRenderer> {
    js_renderer_with(rendered, false)
}

fn js_renderer_with(rendered: &str, truncated: bool) -> Arc<FallbackRenderer> {
    allow_loopback();
    let mut cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    cfg.impersonated.enabled = false;
    let tier = Arc::new(StaticTier {
        name: "chrome",
        status_code: 200,
        html: rendered.to_string(),
        truncated,
        budget_settled: false,
    }) as Arc<dyn PageFetcher>;
    Arc::new(
        FallbackRenderer::new(&cfg, UA, None, &StealthConfig::default())
            .expect("renderer")
            .with_js_tiers(vec![tier]),
    )
}

async fn origin(status: u16, content_type: &str, body: &[u8]) -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(status).set_body_raw(body.to_vec(), content_type))
        .mount(&server)
        .await;
    let url = format!("{}/page", server.uri());
    (server, url)
}

fn llm_cfg(server: &MockServer) -> LlmConfig {
    LlmConfig {
        provider: "openai".into(),
        api_key: "test-key".into(),
        model: "test-model".into(),
        base_url: Some(format!("{}/v1", server.uri())),
        ..Default::default()
    }
}

fn completion(text: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "choices": [{"message": {"content": text}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}
    }))
}

/// A provider that answers question calls with `answer` and summary calls with
/// `SUMMARY TEXT`.
async fn provider(answer: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains(QUESTION_SYSTEM))
        .respond_with(completion(answer))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains(SUMMARY_SYSTEM))
        .respond_with(completion("SUMMARY TEXT"))
        .mount(&server)
        .await;
    server
}

async fn failing_provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_string("VENDOR-SECRET-BODY"))
        .mount(&server)
        .await;
    server
}

fn req(url: &str, formats: Vec<OutputFormat>, question: Option<&str>) -> ScrapeRequest {
    ScrapeRequest {
        url: url.into(),
        formats,
        question: question.map(str::to_string),
        max_age: Some(0),
        ..Default::default()
    }
}

async fn run(
    r: &ScrapeRequest,
    renderer: &Arc<FallbackRenderer>,
    llm: &LlmConfig,
) -> CrwResult<ScrapeData> {
    scrape_url(
        r,
        renderer,
        Some(llm),
        &ExtractionConfig::default(),
        UA,
        false,
        None,
        Deadline::from_request_ms(30_000),
    )
    .await
}

async fn calls(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect()
}

const Q: &str = "What does the Pro plan cost per month?";

// new
#[tokio::test]
async fn answer_is_set_and_usage_accumulated() {
    let (_o, url) = origin(200, "text/html", PAGE.as_bytes()).await;
    let llm = provider("29 USD per month.").await;
    let r = req(
        &url,
        vec![OutputFormat::Markdown, OutputFormat::Question],
        Some(Q),
    );
    let d = run(&r, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    assert_eq!(d.answer.as_deref(), Some("29 USD per month."));
    assert!(d.markdown.as_deref().unwrap().contains("Pro plan"));
    let u = d.llm_usage.expect("usage");
    assert_eq!((u.input_tokens, u.output_tokens, u.calls), (100, 10, 1));
    // The question reaches the model outside the fence, the page inside.
    let sent = calls(&llm).await.remove(0);
    assert!(sent.contains(Q) && sent.contains("Pro plan costs 29 USD"));
}

// new
#[tokio::test]
async fn question_only_strips_markdown_but_keeps_the_answer() {
    let (_o, url) = origin(200, "text/html", PAGE.as_bytes()).await;
    let llm = provider("29 USD").await;
    let r = req(&url, vec![OutputFormat::Question], Some(Q));
    let d = run(&r, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    assert!(d.markdown.is_none());
    assert_eq!(d.answer.as_deref(), Some("29 USD"));
    assert!(!d.has_no_content(&r.formats));
}

// new
#[tokio::test]
async fn summary_and_question_without_markdown_both_see_the_full_page() {
    let (_o, url) = origin(200, "text/html", PAGE.as_bytes()).await;
    let llm = provider("29 USD").await;
    let r = req(
        &url,
        vec![OutputFormat::Summary, OutputFormat::Question],
        Some(Q),
    );
    let d = run(&r, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    assert_eq!(d.summary.as_deref(), Some("SUMMARY TEXT"));
    assert_eq!(d.answer.as_deref(), Some("29 USD"));
    assert!(d.markdown.is_none(), "stripped once, after both legs");
    let sent = calls(&llm).await;
    assert_eq!(sent.len(), 2);
    for body in &sent {
        assert!(body.contains("Pro plan costs 29 USD"), "{body}");
    }
    assert_eq!(d.llm_usage.unwrap().calls, 2);
}

// guard: unusable pages never reach the model, and summary-only keeps main's output.
#[tokio::test]
async fn an_origin_error_page_gets_no_model_call_and_summary_keeps_its_markdown() {
    let body = b"<html><body><h1>Not found</h1><p>Nothing lives at this address.</p></body></html>";
    let (_o, url) = origin(404, "text/html", body).await;
    let llm = provider("x").await;
    let q = req(&url, vec![OutputFormat::Question], Some(Q));
    let _ = run(&q, &http_renderer(), &llm_cfg(&llm)).await;
    assert!(calls(&llm).await.is_empty(), "no call on a 404");

    let s = req(&url, vec![OutputFormat::Summary], None);
    let d = run(&s, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    assert!(d.http_error().is_some());
    assert!(
        d.markdown.is_some(),
        "summary-only 404 keeps markdown as on main"
    );
    assert!(calls(&llm).await.is_empty());
}

// new
#[tokio::test]
async fn a_wall_gets_no_model_call() {
    let wall = include_bytes!("fixtures/cloudflare_1020_block.html");
    let (_o, url) = origin(403, "text/html", wall).await;
    let llm = provider("x").await;
    let r = req(&url, vec![OutputFormat::Question], Some(Q));
    let _ = run(&r, &http_renderer(), &llm_cfg(&llm)).await;
    assert!(calls(&llm).await.is_empty());
}

// new
#[tokio::test]
async fn a_provider_failure_is_a_fixed_warning_and_the_scrape_succeeds() {
    let (_o, url) = origin(200, "text/html", PAGE.as_bytes()).await;
    let llm = failing_provider().await;
    let r = req(
        &url,
        vec![OutputFormat::Markdown, OutputFormat::Question],
        Some(Q),
    );
    let d = run(&r, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    assert!(d.answer.is_none());
    assert!(d.markdown.is_some());
    assert!(
        d.warnings
            .iter()
            .any(|w| w == "question failed: provider error")
    );
    let wire = serde_json::to_string(&d).unwrap();
    assert!(!wire.contains("VENDOR-SECRET-BODY") && !wire.contains("500"));
    assert!(!d.has_no_content(&r.formats), "markdown was delivered");

    let only = req(&url, vec![OutputFormat::Question], Some(Q));
    let d = run(&only, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    assert!(
        d.has_no_content(&only.formats),
        "nothing asked for came back"
    );
}

// new
#[tokio::test]
async fn the_page_is_clipped_at_the_cap_with_a_warning() {
    let tail = "ZZTAILMARKERZZ";
    let long = format!(
        "<html><body><p>{}</p><p>{tail}</p></body></html>",
        "word ".repeat(400)
    );
    let (_o, url) = origin(200, "text/html", long.as_bytes()).await;
    let llm = provider("ok").await;
    let mut r = req(&url, vec![OutputFormat::Question], Some(Q));
    r.max_content_chars = Some(300);
    let d = run(&r, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    assert_eq!(d.answer.as_deref(), Some("ok"));
    assert!(
        d.warnings
            .iter()
            .any(|w| w.starts_with("question: page truncated to 300 bytes")),
        "{:?}",
        d.warnings
    );
    let sent = calls(&llm).await.remove(0);
    assert!(!sent.contains(tail));
    assert!(
        sent.matches("word").count() <= 60,
        "page text sent is bounded"
    );
}

// new: a JS-only page escalates for a question; summary behaves as before.
#[tokio::test]
async fn question_only_escalates_to_a_browser_but_summary_does_not() {
    // The visible text sits in a footer, which main-content extraction drops:
    // the renderer calls it a page, so only the near-empty markdown asks for a
    // browser.
    let footer = "Legal notice and company details for visitors. ".repeat(12);
    let shell = format!(
        "<html><head><title>app</title><style>{}</style></head><body><main></main>\
         <footer><p>{footer}</p></footer></body></html>",
        ".x{color:#000}".repeat(500)
    );
    let rendered = format!(
        "<html><body><main><h1>Rendered</h1><p>The Pro plan costs 29 USD per month, \
         rendered by script.</p><p>{}</p></main></body></html>",
        "The Team plan adds seats, audit logs and priority support for larger groups. ".repeat(20)
    );
    let rendered = rendered.as_str();
    let (_o, url) = origin(200, "text/html", shell.as_bytes()).await;

    let llm = provider("29 USD").await;
    let q = req(&url, vec![OutputFormat::Question], Some(Q));
    let d = run(&q, &js_renderer(rendered), &llm_cfg(&llm))
        .await
        .unwrap();
    assert_eq!(d.answer.as_deref(), Some("29 USD"));
    assert!(calls(&llm).await[0].contains("rendered by script"));

    let llm = provider("x").await;
    let s = req(&url, vec![OutputFormat::Summary], None);
    let _ = run(&s, &js_renderer(rendered), &llm_cfg(&llm)).await;
    for body in calls(&llm).await {
        assert!(
            !body.contains("rendered by script"),
            "summary never escalates"
        );
    }
}

// new: ranked chunks are independent of the question, and the answer reads the
// whole page, not the chunks.
#[tokio::test]
async fn chunk_ranking_and_question_coexist() {
    let (_o, url) = origin(200, "text/html", PAGE.as_bytes()).await;
    let llm = provider("29 USD").await;
    let mut base = req(&url, vec![OutputFormat::Markdown], None);
    base.chunk_strategy = Some(ChunkStrategy::Sentence {
        max_chars: Some(60),
        overlap_chars: None,
        dedupe: None,
    });
    base.query = Some("Team plan".into());
    base.filter_mode = Some(FilterMode::Bm25);
    let without = run(&base, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    let mut with = base.clone();
    with.formats.push(OutputFormat::Question);
    with.question = Some(Q.into());
    let d = run(&with, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    assert_eq!(
        serde_json::to_value(&d.chunks).unwrap(),
        serde_json::to_value(&without.chunks).unwrap()
    );
    assert_eq!(d.answer.as_deref(), Some("29 USD"));
    let sent = calls(&llm).await.remove(0);
    assert!(sent.contains("Pro plan costs 29 USD") && sent.contains("Team plan costs 99 USD"));
}

fn pdf_source() -> PdfSource {
    PdfSource {
        source_url: "https://example.com/doc.pdf".into(),
        status_code: 200,
        elapsed_ms: 1,
        source_filename: None,
    }
}

// new
#[tokio::test]
async fn a_pdf_url_and_an_upload_both_answer() {
    let llm = provider("fastCRW PDF parsing").await;
    let (_o, url) = origin(200, "application/pdf", SAMPLE_PDF).await;
    let r = req(
        &url,
        vec![OutputFormat::Question],
        Some("What does the document greet?"),
    );
    let d = run(&r, &http_renderer(), &llm_cfg(&llm)).await.unwrap();
    assert_eq!(d.answer.as_deref(), Some("fastCRW PDF parsing"));
    assert!(calls(&llm).await[0].contains("Hello fastCRW PDF parsing"));

    let up = req("", vec![OutputFormat::Question], Some("What is greeted?"));
    let mut data = convert_pdf_bytes(SAMPLE_PDF.to_vec(), &up, pdf_source())
        .await
        .unwrap();
    apply_llm_formats(&mut data, &up, Some(&llm_cfg(&llm)))
        .await
        .unwrap();
    assert_eq!(data.answer.as_deref(), Some("fastCRW PDF parsing"));
    assert!(data.markdown.is_none());
}

// new: the upload path never passes the template check, so the leg re-validates.
#[tokio::test]
async fn upload_path_refuses_a_question_without_text() {
    let llm = provider("x").await;
    let r = req("", vec![OutputFormat::Question], None);
    let mut data = ScrapeData {
        markdown: Some("some text".into()),
        ..Default::default()
    };
    let err = apply_llm_formats(&mut data, &r, Some(&llm_cfg(&llm)))
        .await
        .unwrap_err();
    assert!(matches!(err, CrwError::InvalidRequest(_)), "{err:?}");
    assert!(calls(&llm).await.is_empty());
}

// new: the browser ran out of its navigation budget with the page already read.
// The answer is the content, so the request must not end as a timeout.
#[tokio::test]
async fn a_truncated_render_with_text_answers_the_question() {
    let (_o, url) = origin(200, "text/html", PAGE.as_bytes()).await;
    for extra in [None, Some(OutputFormat::Summary)] {
        let llm = provider("29 USD").await;
        let mut formats = vec![OutputFormat::Question];
        formats.extend(extra);
        let mut q = req(&url, formats, Some(Q));
        q.render_js = Some(true);
        let d = run(&q, &js_renderer_with(PAGE, true), &llm_cfg(&llm))
            .await
            .expect("the page was read, so this is not a timeout");
        assert_eq!(d.answer.as_deref(), Some("29 USD"));
        assert_eq!(d.markdown, None, "markdown was not asked for");
        assert!(d.truncated);
    }

    // guard: nothing read at all is still a timeout, never a billed blank.
    let llm = provider("29 USD").await;
    let mut q = req(&url, vec![OutputFormat::Question], Some(Q));
    q.render_js = Some(true);
    let blank = "<html><body></body></html>";
    let err = run(&q, &js_renderer_with(blank, true), &llm_cfg(&llm))
        .await
        .expect_err("an empty truncated render has no answer");
    assert!(matches!(err, CrwError::Timeout(_)), "got {err:?}");
}
