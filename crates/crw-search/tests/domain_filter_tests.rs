//! `includeDomains` / `excludeDomains`: `SearxngClient::fetch` sends the lists
//! as `site:` operators and drops any row outside them, whatever `q` a caller
//! rewrote on its clone of the params.

use crw_search::{SearxngClient, SearxngParams};
use std::sync::Arc;
use std::time::Duration;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn row(url: &str) -> serde_json::Value {
    serde_json::json!({"url": url, "title": "t", "engine": "e", "content": "c", "score": 1.0})
}

/// Answers only when the sent `q` is exactly `expected_q`, so a missing or
/// wrong operator fails the fetch instead of passing silently.
async fn upstream(expected_q: &str, rows: Vec<serde_json::Value>, degraded: bool) -> MockServer {
    let server = MockServer::start().await;
    let unresponsive = if degraded {
        serde_json::json!([["brave", "timeout"]])
    } else {
        serde_json::json!([])
    };
    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("q", expected_q))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": expected_q, "results": rows, "unresponsive_engines": unresponsive,
            "infoboxes": [{"infobox": "Wikipedia"}], "answers": ["42"]
        })))
        .mount(&server)
        .await;
    server
}

fn client(server: &MockServer) -> SearxngClient {
    SearxngClient::new(
        Arc::new(reqwest::Client::new()),
        server.uri(),
        Duration::from_secs(5),
    )
}

fn params(q: &str, include: &[&str], exclude: &[&str]) -> SearxngParams {
    SearxngParams {
        q: q.into(),
        include_domains: include.iter().map(|s| s.to_string()).collect(),
        exclude_domains: exclude.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

#[tokio::test]
async fn include_sends_operators_and_keeps_only_matching_hosts() {
    let server = upstream(
        "tokio spawn (site:docs.rs OR site:tokio.rs)",
        vec![
            row("https://docs.rs/tokio/latest/tokio/fn.spawn.html"),
            row("http:///go/v1/AbC"),
            row("https://stackoverflow.com/q/1"),
            row("https://www.tokio.rs/tokio/tutorial/spawning"),
        ],
        false,
    )
    .await;
    let resp = client(&server)
        .fetch(&params("tokio spawn", &["docs.rs", "tokio.rs"], &[]))
        .await
        .expect("fetch");
    let urls: Vec<_> = resp.results.iter().filter_map(|r| r.url.clone()).collect();
    assert_eq!(
        urls,
        vec![
            "https://docs.rs/tokio/latest/tokio/fn.spawn.html",
            "https://www.tokio.rs/tokio/tutorial/spawning"
        ]
    );
    assert!(resp.infoboxes.is_empty() && resp.answers.is_empty());
}

#[tokio::test]
async fn exclude_sends_operators_and_drops_hosts_and_subdomains() {
    let server = upstream(
        "rust book -site:reddit.com",
        vec![
            row("https://old.reddit.com/r/rust"),
            row("https://doc.rust-lang.org/book/"),
        ],
        false,
    )
    .await;
    let resp = client(&server)
        .fetch(&params("rust book", &[], &["reddit.com"]))
        .await
        .expect("fetch");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(
        resp.results[0].url.as_deref(),
        Some("https://doc.rust-lang.org/book/")
    );
}

#[tokio::test]
async fn a_path_entry_keeps_only_that_section_and_a_suffix_every_host_under_it() {
    let server = upstream(
        "rust developer (site:linkedin.com/in OR site:.gov)",
        vec![
            row("https://de.linkedin.com/in/someone"),
            row("https://www.linkedin.com/jobs/view/1"),
            row("https://www.linkedin.com/insights"),
            row("https://www.usajobs.gov/job/1"),
            row("https://gov.uk/jobs"),
        ],
        false,
    )
    .await;
    let resp = client(&server)
        .fetch(&params("rust developer", &["linkedin.com/in", ".gov"], &[]))
        .await
        .expect("fetch");
    let urls: Vec<_> = resp.results.iter().filter_map(|r| r.url.clone()).collect();
    assert_eq!(
        urls,
        vec![
            "https://de.linkedin.com/in/someone",
            "https://www.usajobs.gov/job/1"
        ]
    );
}

#[tokio::test]
async fn a_set_emptied_by_the_filter_is_a_zero_result_not_degraded() {
    let server = upstream(
        "x site:docs.rs",
        vec![row("https://elsewhere.example/a")],
        true,
    )
    .await;
    let resp = client(&server)
        .fetch(&params("x", &["docs.rs"], &[]))
        .await
        .expect("fetch");
    assert!(resp.results.is_empty());
    assert!(!resp.is_degraded(), "an emptied set must not become a 503");
}

#[tokio::test]
async fn no_lists_sends_the_query_unchanged() {
    let server = upstream("plain query", vec![row("https://a.example/")], false).await;
    let resp = client(&server)
        .fetch(&params("plain query", &[], &[]))
        .await
        .expect("fetch");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.infoboxes.len(), 1, "untouched without a filter");
}

#[tokio::test]
async fn curated_engines_get_the_plain_query_and_the_row_filter() {
    let server = upstream(
        "transformers",
        vec![
            row("https://arxiv.org/abs/1706.03762"),
            row("https://www.reddit.com/r/ml/1"),
        ],
        false,
    )
    .await;
    let mut p = params("transformers", &[], &["reddit.com"]);
    p.engines = Some("arxiv".into());
    let resp = client(&server).fetch(&p).await.expect("fetch");
    let urls: Vec<_> = resp.results.iter().filter_map(|r| r.url.clone()).collect();
    assert_eq!(urls, vec!["https://arxiv.org/abs/1706.03762"]);
}
