//! A scrape of a URL that serves an office document goes through the whole
//! pipeline (HTTP tier, document branch, parser) and comes back as markdown.
//! A plain archive behind a URL is still refused, as before office parsing.

use std::sync::Arc;

use crw_core::Deadline;
use crw_core::config::{ExtractionConfig, RendererConfig, RendererMode, StealthConfig};
use crw_core::error::{CrwError, CrwResult};
use crw_core::types::{OutputFormat, ScrapeData, ScrapeRequest};
use crw_renderer::FallbackRenderer;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const DOCX: &[u8] = include_bytes!("../../crw-extract/tests/fixtures/sample.docx");
const PLAIN_ZIP: &[u8] = include_bytes!("../../crw-extract/tests/fixtures/plain.zip");
const DOCX_MIME: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

async fn scrape_body(body: &[u8], content_type: &str) -> CrwResult<ScrapeData> {
    // SAFETY: one process per tests/*.rs file; every test sets the same value.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(body.to_vec())
                .insert_header("content-type", content_type),
        )
        .mount(&origin)
        .await;
    let cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    let renderer = Arc::new(
        FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .expect("http-only renderer"),
    );
    let req = ScrapeRequest {
        url: format!("{}/report.docx", origin.uri()),
        formats: vec![OutputFormat::Markdown],
        ..Default::default()
    };
    crw_crawl::single::scrape_url(
        &req,
        &renderer,
        None,
        &ExtractionConfig::default(),
        "crw-test",
        false,
        None,
        Deadline::from_request_ms(30_000),
    )
    .await
}

#[tokio::test]
async fn a_docx_url_scrapes_to_markdown() {
    // Served as octet-stream, as S3 and download handlers do: the bytes decide.
    let data = scrape_body(DOCX, "application/octet-stream")
        .await
        .expect("docx scrapes");
    let md = data.markdown.unwrap_or_default();
    assert!(md.contains("Quarterly Report"), "{md}");
    assert!(md.contains("Europe"), "{md}");
    assert_eq!(data.content_type.as_deref(), Some(DOCX_MIME));
    assert_eq!(data.metadata.rendered_with.as_deref(), Some("document"));
    assert_eq!(data.metadata.page_count, None);
    assert_eq!(data.credit_cost, 1, "one credit per office file");
    assert!(data.block.is_none(), "a document is not a block page");
}

#[tokio::test]
async fn a_plain_zip_url_is_still_refused() {
    let err = scrape_body(PLAIN_ZIP, "application/zip")
        .await
        .expect_err("a plain archive has nothing to extract");
    assert!(
        matches!(err, CrwError::UnsupportedContentType(_)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_broken_docx_is_an_error_not_an_empty_success() {
    // A real docx cut short: the package signature is there, the parts are not.
    let err = scrape_body(&DOCX[..400], DOCX_MIME)
        .await
        .expect_err("a broken office file must not bill as an empty success");
    assert!(
        matches!(
            err,
            CrwError::UnsupportedContentType(_) | CrwError::ExtractionError(_)
        ),
        "got {err:?}"
    );
}
