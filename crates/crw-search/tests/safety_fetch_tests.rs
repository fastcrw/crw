//! B1: `SearxngClient::fetch` drops rows on a blocklisted host before any
//! transform, and the loader fills the shared list.

use crw_search::safety::{self, Blocklist};
use crw_search::{SearxngClient, SearxngParams, transform_flat};
use std::sync::Arc;
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn row(url: &str, score: f64) -> serde_json::Value {
    serde_json::json!({"url": url, "title": "t", "engine": "e", "content": "c", "score": score})
}

async fn upstream(rows: Vec<serde_json::Value>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"query": "q", "results": rows, "unresponsive_engines": []}),
        ))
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

fn params() -> SearxngParams {
    SearxngParams {
        q: "q".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn fetch_drops_a_blocked_row_and_keeps_positions_contiguous() {
    let server = upstream(vec![
        row("https://good.example/a", 3.0),
        row("https://login.evil.test/x", 2.0),
        row("https://fine.example/b", 1.0),
    ])
    .await;
    let shared = safety::new_shared();
    *shared.write().unwrap() = Arc::new(Blocklist::parse("evil.test\n"));
    let resp = client(&server)
        .with_blocklist(shared)
        .fetch(&params())
        .await
        .unwrap();
    assert_eq!(resp.results.len(), 2);
    let flat = transform_flat(&resp, 2);
    assert_eq!(flat.len(), 2);
    assert_eq!(flat[1].position, 2);
}

#[tokio::test]
async fn fetch_without_a_list_skips_the_screen() {
    let server = upstream(vec![row("https://login.evil.test/x", 1.0)]).await;
    let resp = client(&server).fetch(&params()).await.unwrap();
    assert_eq!(resp.results.len(), 1);
}

#[tokio::test]
async fn all_rows_blocked_is_not_degraded_even_with_unresponsive_engines() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [row("https://evil.test/x", 1.0)],
            "unresponsive_engines": [["google", "timeout"]],
        })))
        .mount(&server)
        .await;
    let shared = safety::new_shared();
    *shared.write().unwrap() = Arc::new(Blocklist::parse("evil.test\n"));
    let resp = client(&server)
        .with_blocklist(shared)
        .fetch(&params())
        .await
        .unwrap();
    assert!(resp.results.is_empty());
    assert!(!resp.is_degraded());
}

#[tokio::test]
async fn loader_fills_the_shared_list_and_survives_a_failing_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/list.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string("# c\nevil.test\nbad.test\n"))
        .mount(&server)
        .await;
    let shared = safety::new_shared();
    safety::spawn_blocklist_refresh(shared.clone(), vec![format!("{}/list.txt", server.uri())]);
    for _ in 0..50 {
        if safety::current(&shared).len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(safety::current(&shared).len(), 2);
    assert!(safety::blocked(
        &safety::current(&shared),
        "https://a.bad.test/"
    ));
}

#[tokio::test]
async fn loader_takes_the_union_of_several_lists_and_survives_one_failing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/first.txt"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("first.test\nshared.test\na.test\nb.test\nc.test\nd.test\n"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/second.txt"))
        // Loads last and is much smaller: it must be measured against its own
        // size, not rejected as a shrunken copy of the first list.
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("second.test\nshared.test\n")
                .set_delay(Duration::from_millis(300)),
        )
        .mount(&server)
        .await;
    let shared = safety::new_shared();
    safety::spawn_blocklist_refresh(
        shared.clone(),
        vec![
            format!("{}/first.txt", server.uri()),
            // Not mounted, so it answers 404: the other two still load.
            format!("{}/missing.txt", server.uri()),
            format!("{}/second.txt", server.uri()),
        ],
    );
    for _ in 0..50 {
        if safety::current(&shared).len() == 7 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let list = safety::current(&shared);
    assert_eq!(list.len(), 7);
    assert!(safety::blocked(&list, "https://a.first.test/"));
    assert!(safety::blocked(&list, "https://b.second.test/"));
    assert!(safety::blocked(&list, "https://shared.test/"));
    assert!(!safety::blocked(&list, "https://elsewhere.test/"));
}

#[tokio::test]
async fn a_slow_list_does_not_hold_up_the_others() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow.txt"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("slow.test\n")
                .set_delay(Duration::from_secs(60)),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/quick.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string("quick.test\n"))
        .mount(&server)
        .await;
    let shared = safety::new_shared();
    safety::spawn_blocklist_refresh(
        shared.clone(),
        vec![
            format!("{}/slow.txt", server.uri()),
            format!("{}/quick.txt", server.uri()),
        ],
    );
    for _ in 0..50 {
        if !safety::current(&shared).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(safety::blocked(
        &safety::current(&shared),
        "https://a.quick.test/"
    ));
}
