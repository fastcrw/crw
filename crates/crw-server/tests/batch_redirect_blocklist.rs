//! A batch page that redirects onto a listed host is refused like a direct
//! block (block stamped, no body, counted in `blocked`); a redirect onto a clean
//! host is untouched. The HTTP tier is real: three mock origins, with the listed
//! one stood in for by a stub screen because the real list matches domain names.

use std::sync::{Arc, Once};
use std::time::Duration;

use crw_core::config::AppConfig;
use crw_core::types::{CrawlStatus, ScrapeRequest};
use crw_crawl::crawl::FinalUrlScreen;
use crw_server::state::AppState;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

static INIT_TEST_ENV: Once = Once::new();
fn allow_loopback_for_tests() {
    INIT_TEST_ENV.call_once(|| {
        // SAFETY: every test in this binary wants the same opt-in, set once
        // before any fetch runs.
        unsafe {
            std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
        }
    });
}

const PAGE: &str = "<html><head><title>Landing</title></head><body><h1>Landing page</h1>\
    <p>Ordinary prose, long enough that no thin-page or wall verdict applies, so only \
    the host the page ended on can refuse it.</p></body></html>";

async fn landing_origin() -> MockServer {
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/landed"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(PAGE, "text/html"))
        .mount(&origin)
        .await;
    origin
}

#[tokio::test]
async fn batch_refuses_a_redirect_onto_a_listed_host_and_keeps_a_clean_one() {
    allow_loopback_for_tests();
    let listed = landing_origin().await;
    let clean = landing_origin().await;
    let entry = MockServer::start().await;
    for (from, to) in [("/listed", &listed), ("/clean", &clean)] {
        Mock::given(method("GET"))
            .and(path(from))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/landed", to.uri())),
            )
            .mount(&entry)
            .await;
    }

    let config: AppConfig =
        toml::from_str("[renderer]\nmode = \"none\"\n[renderer.impersonated]\nenabled = false\n")
            .unwrap();
    let state = AppState::new(config).unwrap();
    let listed_origin = listed.uri();
    let screen: FinalUrlScreen = Arc::new(move |url| url.starts_with(&listed_origin));
    let urls = vec![
        format!("{}/listed", entry.uri()),
        format!("{}/clean", entry.uri()),
    ];
    let id = state
        .start_batch_job_screened(urls, ScrapeRequest::default(), None, screen)
        .await;

    let mut settled = None;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let jobs = state.crawl_jobs.read().await;
        let job = jobs.get(&id).unwrap().rx.borrow().clone();
        if job.status != CrawlStatus::InProgress {
            settled = Some(job);
            break;
        }
    }
    let job = settled.expect("batch job did not settle");
    assert_eq!(job.completed, 2);
    assert_eq!(job.blocked, 1, "only the listed redirect is refused");
    let by_source = |suffix: &str| {
        job.data
            .iter()
            .find(|d| d.metadata.source_url.ends_with(suffix))
            .unwrap_or_else(|| panic!("no document for {suffix}"))
    };
    let refused = by_source("/listed");
    let block = refused.block.as_ref().expect("the refusal is on the page");
    assert_eq!(block.vendor, crw_core::types::BLOCKLISTED_REDIRECT_VENDOR);
    assert!(
        refused.markdown.is_none(),
        "the listed host's page is not returned"
    );
    let kept = by_source("/clean");
    assert!(kept.block.is_none());
    assert!(
        kept.markdown
            .as_deref()
            .unwrap_or("")
            .contains("Landing page")
    );
}
