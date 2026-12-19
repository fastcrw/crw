//! The signed HTTP path behind the `webBotAuth` scrape option.
//!
//! Every hop of a signed fetch is sent by [`send_following`]: redirects are
//! followed here rather than inside reqwest, so each hop is checked against
//! the SSRF policy and the origin's robots.txt and gets a fresh signature for
//! its own `@authority`. reqwest's own redirect handling would replay the
//! first hop's signature to the next host, where it cannot verify.
//!
//! robots.txt (RFC 9309) is fetched signed, direct, and cached per origin:
//! rules and a 4xx (no rules) for 5 minutes, an unreachable file (a complete
//! disallow, section 2.3.1.4) for 30 seconds.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crw_core::error::CrwError;
use crw_core::log_url::url_for_error;
use crw_core::robots::{MAX_ROBOTS_BYTES, RobotsTxt};
use crw_core::web_bot_auth::{
    SIGNATURE_AGENT_HEADER, SIGNATURE_HEADER, SIGNATURE_INPUT_HEADER, Signer,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

/// Redirects a signed page fetch follows, the same cap as
/// `url_safety::safe_redirect_policy`.
const PAGE_MAX_HOPS: usize = 10;
/// RFC 9309 section 2.3.1.2: follow at least five consecutive redirects.
const ROBOTS_MAX_HOPS: usize = 5;
/// The robots.txt fetch has its own budget, independent of the caller's
/// deadline. A caller whose deadline ends first gets its own timeout from the
/// fetch loop around this, never a robots verdict.
const ROBOTS_TIMEOUT: Duration = Duration::from_secs(5);
const ROBOTS_RULES_TTL: Duration = Duration::from_secs(300);
const ROBOTS_UNREACHABLE_TTL: Duration = Duration::from_secs(30);
const ROBOTS_CACHE_ORIGINS: u64 = 1024;

#[derive(Clone)]
enum RobotsVerdict {
    /// The rules that bind us; empty when the file is unavailable (4xx).
    Rules(Arc<RobotsTxt>),
    /// 5xx, timeout or no connection: a complete disallow.
    Unreachable,
}

struct VerdictExpiry;

impl moka::Expiry<String, RobotsVerdict> for VerdictExpiry {
    fn expire_after_create(
        &self,
        _origin: &String,
        verdict: &RobotsVerdict,
        _created_at: Instant,
    ) -> Option<Duration> {
        Some(match verdict {
            RobotsVerdict::Rules(_) => ROBOTS_RULES_TTL,
            RobotsVerdict::Unreachable => ROBOTS_UNREACHABLE_TTL,
        })
    }
}

/// The signer and the robots.txt cache, shared by every signed fetch.
pub struct SignedContext {
    signer: Arc<Signer>,
    robots: moka::future::Cache<String, RobotsVerdict>,
}

impl SignedContext {
    pub fn new(signer: Arc<Signer>) -> Self {
        Self {
            signer,
            robots: moka::future::Cache::builder()
                .max_capacity(ROBOTS_CACHE_ORIGINS)
                .expire_after(VerdictExpiry)
                .build(),
        }
    }

    pub fn signer(&self) -> &Arc<Signer> {
        &self.signer
    }

    /// Any failure is an error for the caller to stop on: a request this
    /// cannot sign is not sent.
    fn sign_into(&self, headers: &mut HeaderMap, url: &url::Url) -> Result<(), CrwError> {
        let signed = self.signer.sign_request(url).map_err(CrwError::Internal)?;
        for (name, value) in [
            (SIGNATURE_AGENT_HEADER, signed.signature_agent),
            (SIGNATURE_INPUT_HEADER, signed.signature_input),
            (SIGNATURE_HEADER, signed.signature),
        ] {
            let value = HeaderValue::from_str(&value)
                .map_err(|_| CrwError::Internal(format!("the {name} header could not be built")))?;
            headers.insert(HeaderName::from_static(name), value);
        }
        Ok(())
    }

    /// `Ok` when the origin's robots.txt lets us fetch `url`. `relaxed` is the
    /// fetcher's relaxed-TLS client, present only when
    /// `CRW_HTTP_TLS_RELAXED_FALLBACK` is on; a robots.txt that fails strict
    /// certificate checks is retried once on it, as a page fetch is.
    pub(crate) async fn check_robots(
        &self,
        client: &reqwest::Client,
        relaxed: Option<&reqwest::Client>,
        url: &url::Url,
    ) -> Result<(), CrwError> {
        let origin = url.origin().ascii_serialization();
        let verdict = self
            .robots
            .get_with(origin.clone(), self.fetch_robots(client, relaxed, &origin))
            .await;
        match verdict {
            RobotsVerdict::Rules(rules) if rules.is_url_allowed(url) => Ok(()),
            RobotsVerdict::Rules(_) => Err(CrwError::RobotsDisallowed(format!(
                "{origin}/robots.txt disallows {}",
                url_for_error(url.as_str())
            ))),
            RobotsVerdict::Unreachable => Err(CrwError::RobotsDisallowed(format!(
                "{origin}/robots.txt could not be read, and RFC 9309 treats an unreachable \
                 robots.txt as a full disallow"
            ))),
        }
    }

    /// One signed robots.txt fetch. Its own hops are not checked against
    /// robots.txt.
    async fn send_robots(
        &self,
        client: &reqwest::Client,
        origin: &str,
    ) -> Result<reqwest::Response, SendError> {
        let request = client
            .get(format!("{origin}/robots.txt"))
            .timeout(ROBOTS_TIMEOUT);
        follow_signed(client, request, self, ROBOTS_MAX_HOPS, None, |_| async {
            Ok(())
        })
        .await
    }

    async fn fetch_robots(
        &self,
        client: &reqwest::Client,
        relaxed: Option<&reqwest::Client>,
        origin: &str,
    ) -> RobotsVerdict {
        let read = async {
            let mut sent = self.send_robots(client, origin).await;
            if let (Err(SendError::Http(e)), Some(relaxed)) = (&sent, relaxed)
                && crate::http_only::is_cert_error(e)
            {
                sent = self.send_robots(relaxed, origin).await;
            }
            match sent {
                Ok(resp) if resp.status().is_success() => {
                    match crw_core::body::read_capped(resp.bytes_stream(), MAX_ROBOTS_BYTES).await {
                        Ok((bytes, truncated)) => RobotsVerdict::Rules(Arc::new(
                            RobotsTxt::from_capped_body(bytes, truncated),
                        )),
                        Err(_) => RobotsVerdict::Unreachable,
                    }
                }
                // 4xx: unavailable, no rules (RFC 9309 section 2.3.1.3).
                Ok(resp) if resp.status().is_client_error() => RobotsVerdict::Rules(Arc::default()),
                // 5xx, and anything else that is not the file or its absence
                // (a 3xx with no usable Location, a 304, a 1xx): unreachable.
                Ok(_) => RobotsVerdict::Unreachable,
                // RFC 9309 section 2.3.1.2: past the redirect cap the file is
                // unavailable, which allows.
                Err(SendError::TooManyRedirects) => RobotsVerdict::Rules(Arc::default()),
                Err(_) => RobotsVerdict::Unreachable,
            }
        };
        tokio::time::timeout(ROBOTS_TIMEOUT, read)
            .await
            .unwrap_or(RobotsVerdict::Unreachable)
    }
}

/// Why a signed send stopped without a response.
#[derive(Debug)]
pub(crate) enum SendError {
    /// The transport failed; the fetch loop's retry arms decide what next.
    Http(reqwest::Error),
    /// A policy refused the hop (robots.txt, the SSRF policy, a dead redirect).
    Policy(CrwError),
    /// More redirects than the hop cap.
    TooManyRedirects,
    /// A hop's page request sent no headers within the header timeout.
    HeaderTimeout(tokio::time::error::Elapsed),
}

/// Send a page request and follow its redirects by hand (at most
/// [`PAGE_MAX_HOPS`]), signing every hop for its own authority and checking
/// every hop's URL against its origin's robots.txt before it is sent.
/// `header_timeout` bounds each hop's wait for headers, not the robots.txt
/// check before it, which has its own timeout.
pub(crate) async fn send_following(
    client: &reqwest::Client,
    relaxed: Option<&reqwest::Client>,
    request: reqwest::RequestBuilder,
    ctx: &SignedContext,
    header_timeout: std::time::Duration,
) -> Result<reqwest::Response, SendError> {
    follow_signed(
        client,
        request,
        ctx,
        PAGE_MAX_HOPS,
        Some(header_timeout),
        |url| async move { ctx.check_robots(client, relaxed, &url).await },
    )
    .await
}

/// The hop loop under [`send_following`] and the robots.txt fetch.
/// `before_hop` runs on each hop's URL before it is sent; an error stops the
/// fetch as a policy refusal. Generic rather than a flag so the robots.txt
/// fetch, which runs inside a page fetch's check, is not the same future type
/// as the page fetch around it.
async fn follow_signed<F, Fut>(
    client: &reqwest::Client,
    request: reqwest::RequestBuilder,
    ctx: &SignedContext,
    max_hops: usize,
    header_timeout: Option<std::time::Duration>,
    mut before_hop: F,
) -> Result<reqwest::Response, SendError>
where
    F: FnMut(url::Url) -> Fut,
    Fut: Future<Output = Result<(), CrwError>>,
{
    let mut request = request.build().map_err(SendError::Http)?;
    let first = request.url().to_string();
    for hop in 0..=max_hops {
        before_hop(request.url().clone())
            .await
            .map_err(SendError::Policy)?;
        let url = request.url().clone();
        ctx.sign_into(request.headers_mut(), &url)
            .map_err(SendError::Policy)?;
        let mut headers = request.headers().clone();
        let timeout = request.timeout().copied();
        let sent = client.execute(request);
        let resp = match header_timeout {
            Some(limit) => tokio::time::timeout(limit, sent)
                .await
                .map_err(SendError::HeaderTimeout)?,
            None => sent.await,
        }
        .map_err(SendError::Http)?;
        let Some(next) = redirect_target(&resp) else {
            return Ok(resp);
        };
        if hop == max_hops {
            return Err(SendError::TooManyRedirects);
        }
        let checked = next.clone();
        let verdict = tokio::task::spawn_blocking(move || {
            crw_core::url_safety::check_redirect_target(&checked)
        })
        .await
        .map_err(|e| {
            SendError::Policy(CrwError::Internal(format!("redirect check failed: {e}")))
        })?;
        if let Err(e) = verdict {
            return Err(SendError::Policy(refused_hop(&first, e.as_ref())));
        }
        // Validation refuses credentials on a signed request; this is the
        // second line: none of them crosses to another origin.
        if next.origin() != url.origin() {
            for name in [
                reqwest::header::AUTHORIZATION,
                reqwest::header::PROXY_AUTHORIZATION,
                reqwest::header::COOKIE,
            ] {
                headers.remove(name);
            }
        }
        request = reqwest::Request::new(reqwest::Method::GET, next);
        *request.headers_mut() = headers;
        *request.timeout_mut() = timeout;
    }
    Err(SendError::TooManyRedirects)
}

/// Where a redirect response points, resolved against its URL. `None` when it
/// is not a redirect reqwest would follow, or names nowhere usable; the
/// response is then the answer, as it is with reqwest's own policy.
fn redirect_target(resp: &reqwest::Response) -> Option<url::Url> {
    if !matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)?
        .to_str()
        .ok()?;
    resp.url().join(location).ok()
}

/// The error for a hop the redirect check refused, in the classes the
/// unsigned path gives the same refusal (see `http_only::dead_redirect_reason`).
fn refused_hop(first: &str, e: &(dyn std::error::Error + Send + Sync + 'static)) -> CrwError {
    if crw_core::url_safety::refused_destination(e).is_some() {
        return crate::http_only::destination_refused(first);
    }
    match crate::http_only::dead_redirect_text(&e.to_string()) {
        Some(reason) => CrwError::TargetUnreachable(format!(
            "Could not reach {}: {reason}",
            url_for_error(first)
        )),
        None => CrwError::HttpError(format!(
            "{}: error following redirect: {e}",
            url_for_error(first)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_only::HttpFetcher;
    use crate::traits::PageFetcher;
    use axum::http::{HeaderMap as AxumHeaders, StatusCode, header};
    use axum::response::IntoResponse;
    use crw_core::Deadline;
    use std::collections::HashMap;

    /// RFC 9421 appendix B.1.4 test key, as its JWK `d` and `x`. Public.
    const TEST_SEED: &str = "n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcU";
    const TEST_X: &str = "JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs";
    const AGENT: &str = "https://signature-agent.test";
    const PAGE: &str = "<html><body><h1>Page</h1><p>Plenty of words in this paragraph so the \
                        page reads as a real document rather than an empty shell.</p></body></html>";

    /// A robots.txt body that makes the origin answer 404 after 4 seconds.
    const SLOW_ROBOTS: &str = "slow";

    /// Every request an origin saw, path and headers.
    #[derive(Default)]
    struct Seen(std::sync::Mutex<Vec<(String, AxumHeaders)>>);

    impl Seen {
        fn paths(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(p, _)| p.clone())
                .collect()
        }
        fn headers_of(&self, path: &str) -> Vec<AxumHeaders> {
            let seen = self.0.lock().unwrap();
            seen.iter()
                .filter(|(p, _)| p == path)
                .map(|(_, h)| h.clone())
                .collect()
        }
    }

    /// A loopback origin. `robots` is the robots.txt answer; `/cross`
    /// redirects to `other`'s `/landing`.
    async fn origin(robots: (u16, &'static str), other: Option<String>) -> (String, Arc<Seen>) {
        let seen = Arc::new(Seen::default());
        let log = seen.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let log = log.clone();
            let other = other.clone();
            async move {
                let path = req.uri().path().to_string();
                log.0
                    .lock()
                    .unwrap()
                    .push((path.clone(), req.headers().clone()));
                let redirect =
                    |to: String| (StatusCode::FOUND, [(header::LOCATION, to)]).into_response();
                match path.as_str() {
                    "/robots.txt" if robots.1 == SLOW_ROBOTS => {
                        tokio::time::sleep(Duration::from_secs(4)).await;
                        StatusCode::NOT_FOUND.into_response()
                    }
                    "/robots.txt" => {
                        (StatusCode::from_u16(robots.0).unwrap(), robots.1).into_response()
                    }
                    "/cross" => redirect(format!("{}/landing", other.unwrap_or_default())),
                    "/cross-slow" => redirect(format!("{}/slow-page", other.unwrap_or_default())),
                    "/download" => (
                        [(header::CONTENT_TYPE, "application/pdf")],
                        b"%PDF-1.4 signed pdf payload".to_vec(),
                    )
                        .into_response(),
                    "/to-private" => redirect("/private".into()),
                    "/slow-page" => {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        ([(header::CONTENT_TYPE, "text/html")], PAGE).into_response()
                    }
                    "/loop" => redirect("/loop".into()),
                    "/mailto" => redirect("mailto:someone@example.com".into()),
                    "/wall" => (
                        StatusCode::FORBIDDEN,
                        [(header::CONTENT_TYPE, "text/html")],
                        "<html><body><h1>403</h1><p>Our firewall is configured to block \
                         access from this region.</p></body></html>",
                    )
                        .into_response(),
                    _ => ([(header::CONTENT_TYPE, "text/html")], PAGE).into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    fn signed_fetcher() -> HttpFetcher {
        let signer = Signer::new(TEST_SEED, AGENT, 60).unwrap();
        HttpFetcher::signed(
            "crw-test",
            Duration::from_secs(5),
            Arc::new(SignedContext::new(Arc::new(signer))),
        )
        .unwrap()
    }

    async fn get(
        fetcher: &HttpFetcher,
        url: &str,
    ) -> crw_core::CrwResult<crw_core::types::FetchResult> {
        fetcher
            .fetch(
                url,
                &HashMap::new(),
                None,
                Deadline::from_request_ms(10_000),
            )
            .await
    }

    fn verifies(h: &AxumHeaders, authority: &str) -> bool {
        let v = |name: &str| {
            h.get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
        };
        crw_core::web_bot_auth::verify_request(
            TEST_X,
            authority,
            v("signature-agent"),
            v("signature-input"),
            v("signature"),
        )
    }

    fn authority_of(base: &str) -> String {
        base.trim_start_matches("http://").to_string()
    }

    /// Runs `f` with loopback allowed, under the crate's env lock.
    macro_rules! with_loopback {
        ($body:expr) => {{
            let _g = crate::TEST_ENV_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            unsafe { std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1") };
            let out = $body;
            unsafe { std::env::remove_var("CRW_ALLOW_LOOPBACK_FOR_TESTS") };
            out
        }};
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_signed_fetch_carries_a_signature_that_verifies_and_an_unsigned_one_none() {
        with_loopback!({
            let (base, seen) = origin((404, ""), None).await;
            let fetcher = signed_fetcher();
            let r = get(&fetcher, &format!("{base}/page")).await.unwrap();
            assert_eq!(r.status_code, 200);
            // One robots.txt fetch on a cold cache, then the page: nothing else.
            assert_eq!(seen.paths(), vec!["/robots.txt", "/page"]);
            for h in seen
                .headers_of("/page")
                .iter()
                .chain(&seen.headers_of("/robots.txt"))
            {
                assert_eq!(h["signature-agent"], "\"https://signature-agent.test\"");
                assert!(verifies(h, &authority_of(&base)), "{h:?}");
                assert!(!verifies(h, "127.0.0.1:1"), "authority is covered");
            }
            // A second page on the same origin reuses the robots verdict.
            get(&fetcher, &format!("{base}/other")).await.unwrap();
            assert_eq!(seen.paths(), vec!["/robots.txt", "/page", "/other"]);

            let (plain_base, plain_seen) = origin((404, ""), None).await;
            let plain = HttpFetcher::new("crw-test", None, false);
            get(&plain, &format!("{plain_base}/page")).await.unwrap();
            assert_eq!(
                plain_seen.paths(),
                vec!["/page"],
                "no robots.txt on the default path"
            );
            let h = &plain_seen.headers_of("/page")[0];
            for name in ["signature", "signature-input", "signature-agent"] {
                assert!(h.get(name).is_none(), "{name} on an unsigned request");
            }
        })
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_cross_origin_redirect_is_re_signed_for_the_new_authority() {
        with_loopback!({
            let (target, target_seen) = origin((404, ""), None).await;
            let (start, start_seen) = origin((404, ""), Some(target.clone())).await;
            let r = get(&signed_fetcher(), &format!("{start}/cross"))
                .await
                .unwrap();
            assert_eq!(r.status_code, 200);
            assert_eq!(
                r.final_url.as_deref(),
                Some(format!("{target}/landing").as_str())
            );
            let first = &start_seen.headers_of("/cross")[0];
            let landing = &target_seen.headers_of("/landing")[0];
            assert!(verifies(first, &authority_of(&start)));
            assert!(verifies(landing, &authority_of(&target)));
            assert!(
                !verifies(landing, &authority_of(&start)),
                "the second hop is not the first hop's signature replayed"
            );
            // The target origin's own robots.txt was checked before its hop.
            assert_eq!(target_seen.paths(), vec!["/robots.txt", "/landing"]);
        })
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn robots_rules_stop_the_page_and_every_redirect_hop() {
        with_loopback!({
            let (base, seen) = origin((200, "User-agent: *\nDisallow: /private\n"), None).await;
            let fetcher = signed_fetcher();
            for path in ["/private", "/to-private", "/%70rivate/x"] {
                match get(&fetcher, &format!("{base}{path}")).await {
                    Err(CrwError::RobotsDisallowed(msg)) => {
                        assert!(msg.contains("robots.txt disallows"), "{msg}")
                    }
                    other => panic!("{path}: expected RobotsDisallowed, got {other:?}"),
                }
            }
            assert!(get(&fetcher, &format!("{base}/public")).await.is_ok());
            let paths = seen.paths();
            // `/to-private` itself is allowed and sent; its redirect is not.
            assert_eq!(paths, vec!["/robots.txt", "/to-private", "/public"]);
        })
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_unreachable_robots_txt_disallows_and_a_missing_one_allows() {
        with_loopback!({
            let (down, down_seen) = origin((503, "busy"), None).await;
            match get(&signed_fetcher(), &format!("{down}/page")).await {
                Err(CrwError::RobotsDisallowed(msg)) => {
                    assert!(msg.contains("could not be read"), "{msg}")
                }
                other => panic!("expected RobotsDisallowed, got {other:?}"),
            }
            assert_eq!(down_seen.paths(), vec!["/robots.txt"]);

            let (missing, _) = origin((404, "not here"), None).await;
            assert!(
                get(&signed_fetcher(), &format!("{missing}/page"))
                    .await
                    .is_ok()
            );
        })
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn dead_redirects_keep_the_unsigned_paths_verdicts() {
        with_loopback!({
            let (base, _) = origin((404, ""), None).await;
            let fetcher = signed_fetcher();
            match get(&fetcher, &format!("{base}/loop")).await {
                Err(CrwError::TargetUnreachable(msg)) => {
                    assert!(msg.contains(crate::http_only::REDIRECT_LOOP), "{msg}")
                }
                other => panic!("expected the loop verdict, got {other:?}"),
            }
            match get(&fetcher, &format!("{base}/mailto")).await {
                Err(CrwError::TargetUnreachable(msg)) => assert!(msg.contains("non-HTTP"), "{msg}"),
                other => panic!("expected the non-HTTP verdict, got {other:?}"),
            }
        })
    }

    /// The SSRF policy still refuses a hop when loopback is not allowed.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_redirect_into_a_private_address_is_refused() {
        // Held for the whole test: the other tests set the loopback hatch.
        let _g = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A test that panicked inside `with_loopback!` leaves the hatch set.
        unsafe { std::env::remove_var("CRW_ALLOW_LOOPBACK_FOR_TESTS") };
        let (base, seen) = origin((404, ""), None).await;
        let ctx = SignedContext::new(Arc::new(Signer::new(TEST_SEED, AGENT, 60).unwrap()));
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        // Only the hop check is under test: a plain client reaches the origin,
        // whose `/to-private` answer is checked with loopback disallowed. The
        // robots check is skipped by the no-op hook.
        let sent = follow_signed(
            &client,
            client.get(format!("{base}/to-private")),
            &ctx,
            PAGE_MAX_HOPS,
            None,
            |_| async { Ok(()) },
        )
        .await;
        match sent {
            Err(SendError::Policy(CrwError::InvalidRequest(msg))) => {
                assert!(msg.contains("not allowed"), "{msg}")
            }
            other => panic!("expected the SSRF refusal, got {other:?}"),
        }
        assert_eq!(seen.paths(), vec!["/to-private"]);
    }

    /// The bot-wall latch writes egress memory for DIRECT traffic only. A
    /// signed fetch must never write it: the unsigned control on the same
    /// wall does, which is what makes the assertion mean something.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn signed_traffic_never_latches_the_egress_memory() {
        with_loopback!({
            let (base, _) = origin((404, ""), None).await;
            let port = base.rsplit(':').next().unwrap().to_string();
            let url = format!("http://localhost:{port}/wall");
            let eg = crate::egress::global();
            eg.forget("localhost").await;
            get(&signed_fetcher(), &url).await.unwrap();
            assert!(
                !eg.should_proxy("localhost").await,
                "signed traffic latched"
            );

            for k in [
                "HTTP_PROXY",
                "http_proxy",
                "HTTPS_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "all_proxy",
            ] {
                unsafe { std::env::remove_var(k) };
            }
            get(&HttpFetcher::new("crw-test", None, false), &url)
                .await
                .unwrap();
            assert!(
                eg.should_proxy("localhost").await,
                "control: direct traffic latches"
            );
            eg.forget("localhost").await;
        })
    }

    /// Credentials never follow a redirect to another origin. Validation
    /// refuses them on a signed scrape; this is the fetch layer's own line.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn credentials_do_not_cross_to_another_origin() {
        with_loopback!({
            let (target, target_seen) = origin((404, ""), None).await;
            let (start, start_seen) = origin((404, ""), Some(target.clone())).await;
            let headers = HashMap::from([
                ("Cookie".to_string(), "session=1".to_string()),
                ("Authorization".to_string(), "Bearer x".to_string()),
            ]);
            signed_fetcher()
                .fetch(
                    &format!("{start}/cross"),
                    &headers,
                    None,
                    Deadline::from_request_ms(10_000),
                )
                .await
                .unwrap();
            let first = &start_seen.headers_of("/cross")[0];
            assert!(
                first.get("cookie").is_some(),
                "control: the first hop carries it"
            );
            let landing = &target_seen.headers_of("/landing")[0];
            for name in ["cookie", "authorization", "proxy-authorization"] {
                assert!(landing.get(name).is_none(), "{name} crossed origins");
            }
        })
    }

    /// Only a 4xx (and the redirect cap) means "no rules". A 3xx with no
    /// Location, a 304 and the like are not the file: a full disallow.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_robots_answer_that_is_neither_the_file_nor_a_4xx_disallows() {
        with_loopback!({
            for status in [302, 304] {
                let (base, seen) = origin((status, ""), None).await;
                match get(&signed_fetcher(), &format!("{base}/page")).await {
                    Err(CrwError::RobotsDisallowed(msg)) => {
                        assert!(msg.contains("could not be read"), "{status}: {msg}")
                    }
                    other => panic!("{status}: expected RobotsDisallowed, got {other:?}"),
                }
                assert_eq!(seen.paths(), vec!["/robots.txt"], "{status}");
            }
        })
    }

    /// A robots.txt slower than the race's retry mark used to hold the first
    /// leg until the second one started, and both then sent the page.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_slow_robots_txt_does_not_send_the_page_twice() {
        with_loopback!({
            let (base, seen) = origin((404, SLOW_ROBOTS), None).await;
            let signer = Signer::new(TEST_SEED, AGENT, 60).unwrap();
            // A 3 s tier timeout puts the retry mark at 3.25 s, under the 4 s
            // robots.txt answer and the 5 s robots budget.
            let fetcher = HttpFetcher::signed(
                "crw-test",
                Duration::from_secs(3),
                Arc::new(SignedContext::new(Arc::new(signer))),
            )
            .unwrap();
            fetcher
                .fetch(
                    &format!("{base}/slow-page"),
                    &HashMap::new(),
                    None,
                    Deadline::from_request_ms(30_000),
                )
                .await
                .unwrap();
            // The page answers in 500 ms, so two legs released together would
            // both be seen before either finished.
            assert_eq!(seen.paths(), vec!["/robots.txt", "/slow-page"]);
        })
    }

    /// A slow robots.txt on a redirect target is read inside the send, so a
    /// slow-origin race there would hold both legs on the same robots.txt and
    /// release them together to send the page twice. Signed fetches never race.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_slow_robots_txt_on_a_redirect_target_does_not_send_the_page_twice() {
        with_loopback!({
            let (target, target_seen) = origin((404, SLOW_ROBOTS), None).await;
            let (start, start_seen) = origin((404, ""), Some(target)).await;
            let signer = Signer::new(TEST_SEED, AGENT, 60).unwrap();
            // A 3 s tier timeout puts the old retry mark at 3.25 s, under the
            // 4 s robots.txt answer and the 5 s robots budget.
            let fetcher = HttpFetcher::signed(
                "crw-test",
                Duration::from_secs(3),
                Arc::new(SignedContext::new(Arc::new(signer))),
            )
            .unwrap();
            fetcher
                .fetch(
                    &format!("{start}/cross-slow"),
                    &HashMap::new(),
                    None,
                    Deadline::from_request_ms(30_000),
                )
                .await
                .unwrap();
            assert_eq!(start_seen.paths(), vec!["/robots.txt", "/cross-slow"]);
            assert_eq!(target_seen.paths(), vec!["/robots.txt", "/slow-page"]);
        })
    }

    /// A signed fetch gets the PDF body budget up front, so a PDF behind a
    /// URL that does not end in `.pdf` is not asked for a second time.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_signed_pdf_download_is_requested_once() {
        with_loopback!({
            let (base, seen) = origin((404, ""), None).await;
            let res = get(&signed_fetcher(), &format!("{base}/download"))
                .await
                .unwrap();
            assert_eq!(res.content_type.as_deref(), Some("application/pdf"));
            assert_eq!(seen.paths(), vec!["/robots.txt", "/download"]);
        })
    }

    /// The tier timeout bounds the wait for the page's headers, not the
    /// robots.txt read before it: a robots.txt slower than the tier timeout
    /// but inside its own 5 s budget still lets the PDF through.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_robots_txt_slower_than_the_tier_timeout_does_not_time_out_the_page() {
        with_loopback!({
            let (base, seen) = origin((404, SLOW_ROBOTS), None).await;
            let signer = Signer::new(TEST_SEED, AGENT, 60).unwrap();
            let fetcher = HttpFetcher::signed(
                "crw-test",
                Duration::from_secs(3),
                Arc::new(SignedContext::new(Arc::new(signer))),
            )
            .unwrap();
            let res = fetcher
                .fetch(
                    &format!("{base}/download"),
                    &HashMap::new(),
                    None,
                    Deadline::from_request_ms(30_000),
                )
                .await
                .unwrap();
            assert_eq!(res.content_type.as_deref(), Some("application/pdf"));
            assert_eq!(seen.paths(), vec!["/robots.txt", "/download"]);
        })
    }

    /// `HTTPS_PROXY` and friends never carry a signed request. The unsigned
    /// control on the same environment does go through the recording proxy.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn proxy_environment_variables_never_carry_a_signed_request() {
        with_loopback!({
            let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
            let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = connections.clone();
            tokio::spawn(async move {
                while let Ok((socket, _)) = proxy.accept().await {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    drop(socket);
                }
            });
            const VARS: [&str; 6] = [
                "HTTP_PROXY",
                "http_proxy",
                "HTTPS_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "all_proxy",
            ];
            for k in VARS {
                unsafe { std::env::set_var(k, &proxy_url) };
            }
            unsafe { std::env::remove_var("NO_PROXY") };
            unsafe { std::env::remove_var("no_proxy") };
            let (base, seen) = origin((404, ""), None).await;
            let signed = get(&signed_fetcher(), &format!("{base}/page")).await;
            let signed_connections = connections.load(std::sync::atomic::Ordering::SeqCst);
            let _ = get(
                &HttpFetcher::new("crw-test", None, false),
                &format!("{base}/plain"),
            )
            .await;
            for k in VARS {
                unsafe { std::env::remove_var(k) };
            }
            signed.unwrap();
            assert_eq!(
                signed_connections, 0,
                "a signed request went through the proxy"
            );
            assert_eq!(seen.paths(), vec!["/robots.txt", "/page"]);
            assert!(
                connections.load(std::sync::atomic::Ordering::SeqCst) > 0,
                "control: the unsigned client uses the proxy"
            );
        })
    }

    /// Stealth may rotate the HTTP tier's User-Agent through its pool; a
    /// signed request keeps the one configured.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_signed_request_keeps_the_configured_user_agent_under_stealth() {
        with_loopback!({
            let (base, seen) = origin((404, ""), None).await;
            let stealth = crw_core::config::StealthConfig {
                enabled: true,
                user_agents: vec!["pool-ua/1".into()],
                ..Default::default()
            };
            let mut cfg = crw_core::config::RendererConfig {
                mode: crw_core::config::RendererMode::None,
                ..Default::default()
            };
            cfg.impersonated.enabled = false;
            let renderer = crate::FallbackRenderer::new(&cfg, "configured-ua/1", None, &stealth)
                .unwrap()
                .with_web_bot_auth(&crw_core::config::WebBotAuthConfig {
                    private_key: TEST_SEED.into(),
                    signature_agent: AGENT.into(),
                    ..Default::default()
                })
                .unwrap();
            renderer
                .fetch_signed(
                    &format!("{base}/page"),
                    &HashMap::new(),
                    Deadline::from_request_ms(10_000),
                )
                .await
                .unwrap();
            for h in seen
                .headers_of("/page")
                .iter()
                .chain(&seen.headers_of("/robots.txt"))
            {
                assert_eq!(h["user-agent"], "configured-ua/1");
            }
        })
    }
}
