use crw_core::error::{CrwError, CrwResult};
use crw_core::robots::MAX_ROBOTS_BYTES;
pub use crw_core::robots::RobotsTxt;

/// Fetch and parse an origin's `/robots.txt`.
///
/// A 4xx is a site that simply has no robots.txt, which is no rules rather
/// than a problem, so it comes back as an empty rule set. A 5xx or a
/// transport failure comes back as an error, but only so the caller can log
/// which origin went dark: every caller proceeds with no rules either way.
/// Failing a job on an unreadable robots.txt would hand any origin that
/// 503s the file a way to stop a crawl outright, and the pages it never
/// asked us to withhold would go unfetched.
pub async fn fetch_robots(base_url: &str, client: &reqwest::Client) -> CrwResult<RobotsTxt> {
    let url = format!("{}/robots.txt", base_url.trim_end_matches('/'));

    let resp = client.get(&url).send().await.map_err(|e| {
        CrwError::TargetUnreachable(format!(
            "robots.txt request failed: {}",
            crw_core::error::reqwest_message(e)
        ))
    })?;

    if resp.status().is_client_error() {
        return Ok(RobotsTxt::default());
    }
    if !resp.status().is_success() {
        return Err(CrwError::TargetUnreachable(format!(
            "robots.txt returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    let (bytes, truncated) = crw_core::body::read_capped(resp.bytes_stream(), MAX_ROBOTS_BYTES)
        .await
        .map_err(|e| {
            CrwError::TargetUnreachable(format!(
                "robots.txt body failed: {}",
                crw_core::error::reqwest_message(e)
            ))
        })?;
    Ok(RobotsTxt::from_capped_body(bytes, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    /// A site with no robots.txt forbids nothing; an origin that cannot serve
    /// the file reports an error the caller logs and then ignores. Both end up
    /// crawling, which is what the callers assert.
    async fn fetch_classifies_unavailable_and_unreachable_statuses() {
        let unavailable = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/robots.txt"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&unavailable)
            .await;
        let absent = fetch_robots(&unavailable.uri(), &reqwest::Client::new())
            .await
            .expect("a missing robots.txt is not an error");
        assert!(absent.is_allowed("/anything"), "no file means no rules");

        let unreachable = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/robots.txt"))
            .respond_with(wiremock::ResponseTemplate::new(503))
            .mount(&unreachable)
            .await;
        assert!(matches!(
            fetch_robots(&unreachable.uri(), &reqwest::Client::new()).await,
            Err(CrwError::TargetUnreachable(_))
        ));

        let slow = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/robots.txt"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_millis(200)),
            )
            .mount(&slow)
            .await;
        let short_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(10))
            .build()
            .unwrap();
        assert!(matches!(
            fetch_robots(&slow.uri(), &short_client).await,
            Err(CrwError::TargetUnreachable(_))
        ));
    }

    #[tokio::test]
    async fn fetch_caps_the_decoded_gzip_body() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;

        let mut text = "User-agent: crw\nDisallow: /blocked\n".to_string();
        text.push_str(&"x".repeat(MAX_ROBOTS_BYTES - text.len()));
        text.push_str("\nAllow: /blocked\n");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/robots.txt"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .set_body_bytes(compressed),
            )
            .mount(&server)
            .await;

        let robots = fetch_robots(&server.uri(), &reqwest::Client::new())
            .await
            .unwrap();
        assert!(!robots.is_allowed("/blocked"));
    }
}
