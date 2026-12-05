//! Markdown carries absolute link and image URLs, the same ones the `links`
//! and `images` formats report (crw#836). Bodies whose markdown a later verdict
//! still measures, or that never went through the HTML converter, are untouched.

use std::sync::Arc;

use crw_core::config::{ExtractionConfig, RendererConfig, StealthConfig};
use crw_core::types::{ScrapeData, ScrapeRequest};
use crw_crawl::single::scrape_url;
use crw_renderer::FallbackRenderer;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const UA: &str = "crw-test/0.0";

fn page() -> String {
    let para = "Lume Roasters sources single origin coffee from smallholder farms. ";
    format!(
        "<html><head><title>Lume</title></head><body><main><article>\
         <h1>Guide</h1><p>{}</p>\
         <p>Start with the <a href=\"docs/page.html\">install page</a>, then read the \
         <a href=\"/abs.html\">reference</a> or <a href=\"#setup\">setup</a>.</p>\
         <p><img src=\"img/cat.png\" alt=\"A cat\"></p>\
         <pre><code>[x](demo)\n</code></pre>\
         </article></main></body></html>",
        para.repeat(12)
    )
}

/// One mock server and path per test: the page cache is process-global.
async fn serve(name: &str, status: u16, body: String, content_type: &str) -> (MockServer, String) {
    let server = MockServer::start().await;
    let route = format!("/abs-{name}/index.html");
    Mock::given(method("GET"))
        .and(path(route.clone()))
        .respond_with(ResponseTemplate::new(status).set_body_raw(body, content_type))
        .mount(&server)
        .await;
    let url = format!("{}{}", server.uri(), route);
    (server, url)
}

async fn scrape(json: serde_json::Value) -> ScrapeData {
    let req: ScrapeRequest = serde_json::from_value(json).expect("request");
    let renderer = Arc::new(
        FallbackRenderer::new(
            &RendererConfig::default(),
            UA,
            None,
            &StealthConfig::default(),
        )
        .expect("renderer"),
    );
    scrape_url(
        &req,
        &renderer,
        None,
        &ExtractionConfig::default(),
        UA,
        false,
        Some(false),
        crw_core::deadline::Deadline::from_request_ms(60_000),
    )
    .await
    .expect("scrape")
}

#[tokio::test]
async fn markdown_links_match_the_links_and_images_formats() {
    let (_server, url) = serve("html", 200, page(), "text/html; charset=utf-8").await;
    let data = scrape(serde_json::json!({
        "url": url, "formats": ["markdown", "links", "images"]
    }))
    .await;
    let md = data.markdown.as_deref().unwrap();
    let dir = url.trim_end_matches("index.html");
    let origin = dir.trim_end_matches("abs-html/");

    let page_link = format!("{dir}docs/page.html");
    let abs_link = format!("{origin}abs.html");
    let image = format!("{dir}img/cat.png");
    assert!(md.contains(&format!("[install page]({page_link})")), "{md}");
    assert!(md.contains(&format!("[reference]({abs_link})")), "{md}");
    assert!(md.contains(&format!("[setup]({url}#setup)")), "{md}");
    assert!(md.contains(&format!("![A cat]({image})")), "{md}");
    assert!(
        md.contains("[x](demo)"),
        "code block must stay verbatim: {md}"
    );

    let links = data.links.as_ref().unwrap();
    assert!(
        links.contains(&page_link) && links.contains(&abs_link),
        "{links:?}"
    );
    let images = data.images.as_ref().unwrap();
    assert!(images.iter().any(|i| i.url == image), "{images:?}");
}

#[tokio::test]
async fn chunks_are_cut_from_the_rewritten_markdown() {
    let (_server, url) = serve("chunks", 200, page(), "text/html; charset=utf-8").await;
    let data = scrape(serde_json::json!({
        "url": url, "formats": ["markdown"], "chunkStrategy": { "type": "sentence" }
    }))
    .await;
    let chunks = data.chunks.as_ref().expect("chunks");
    let joined: String = chunks.iter().map(|c| c.content.as_str()).collect();
    assert!(joined.contains("](http://"), "{joined}");
    assert!(!joined.contains("](docs/page.html)"), "{joined}");
}

#[tokio::test]
async fn plain_text_bodies_are_left_verbatim() {
    let body = "See [the guide](docs/guide.md) for details.\n".repeat(8);
    let (_server, url) = serve("plain", 200, body.clone(), "text/plain; charset=utf-8").await;
    let data = scrape(serde_json::json!({ "url": url, "formats": ["markdown"] })).await;
    let md = data.markdown.as_deref().unwrap();
    assert!(md.contains("[the guide](docs/guide.md)"), "{md}");
}

#[tokio::test]
async fn error_status_pages_are_left_untouched() {
    // `http_error()` measures the markdown of a >= 400 page after the scrape,
    // so its links must not grow it across the error-page bar.
    let (_server, url) = serve("404", 404, page(), "text/html; charset=utf-8").await;
    let data = scrape(serde_json::json!({ "url": url, "formats": ["markdown"] })).await;
    let md = data.markdown.as_deref().unwrap_or_default();
    assert!(md.contains("](docs/page.html)"), "{md}");
}
