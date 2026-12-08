//! `/map` must resolve a page's relative links against the URL the page was
//! served from. Discovery fetches normalized URLs (`/blog`, no trailing slash);
//! the server redirects to `/blog/`, and `post.html` on that page is
//! `/blog/post.html`, not `/post.html`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crw_core::config::{RendererConfig, RendererMode, StealthConfig};
use crw_crawl::crawl::{DiscoverOptions, discover_urls};
use crw_renderer::FallbackRenderer;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn html(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("Content-Type", "text/html")
        .set_body_string(format!("<html><body>{body}</body></html>"))
}

#[tokio::test]
async fn relative_links_resolve_against_the_directory_page() {
    // SAFETY: set before any discovery runs in this binary.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(html(r#"<a href="blog/">Blog</a>"#))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/blog"))
        .respond_with(
            ResponseTemplate::new(301).insert_header("Location", format!("{}/blog/", server.uri())),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/blog/"))
        .respond_with(html(r#"<a href="post.html">Post</a>"#))
        .mount(&server)
        .await;

    let cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    let r =
        Arc::new(FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap());
    let base = format!("{}/", server.uri());
    let result = discover_urls(DiscoverOptions {
        base_url: &base,
        max_depth: 2,
        use_sitemap: false,
        crawl_fallback: true,
        renderer: &r,
        max_concurrency: 5,
        requests_per_second: 100.0,
        user_agent: "crw-test",
        proxy: None,
        deadline_ms_per_page: 10_000,
        per_host_max_concurrent: 4,
        url_filter: None,
        max_urls: 100,
        overall_deadline: Instant::now() + Duration::from_secs(20),
        respect_robots: false,
        filter_by_path: true,
    })
    .await
    .unwrap();

    let post = format!("{}/blog/post.html", server.uri());
    assert!(
        result.urls.contains(&post),
        "missing {post}: {:?}",
        result.urls
    );
    assert!(
        !result.urls.contains(&format!("{}/post.html", server.uri())),
        "resolved against /blog instead of /blog/: {:?}",
        result.urls
    );
}

#[tokio::test]
async fn cross_origin_redirect_keeps_the_requested_url_as_base() {
    // SAFETY: set before any discovery runs in this binary.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    // The seed redirects to another origin (apex to www, http to https). Links
    // resolved against that origin would all fail map's same-origin filter, so
    // the requested URL stays the base and the page's links are still listed.
    let seed = MockServer::start().await;
    let other = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(301).insert_header("Location", format!("{}/", other.uri())),
        )
        .mount(&seed)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(html(r#"<a href="page.html">Page</a>"#))
        .mount(&other)
        .await;

    let cfg = RendererConfig {
        mode: RendererMode::None,
        ..Default::default()
    };
    let r =
        Arc::new(FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap());
    let base = format!("{}/", seed.uri());
    let result = discover_urls(DiscoverOptions {
        base_url: &base,
        max_depth: 1,
        use_sitemap: false,
        crawl_fallback: true,
        renderer: &r,
        max_concurrency: 5,
        requests_per_second: 100.0,
        user_agent: "crw-test",
        proxy: None,
        deadline_ms_per_page: 10_000,
        per_host_max_concurrent: 4,
        url_filter: None,
        max_urls: 100,
        overall_deadline: Instant::now() + Duration::from_secs(20),
        respect_robots: false,
        filter_by_path: true,
    })
    .await
    .unwrap();

    let page = format!("{}/page.html", seed.uri());
    assert!(
        result.urls.contains(&page),
        "missing {page}: {:?}",
        result.urls
    );
}
