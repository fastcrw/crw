//! Per-scrape renderer attempt recorder.
//!
//! The ladder tries tiers in many places (HTTP first, the impersonated hop,
//! cloak-first, the LightPanda/Chrome hedge, the serial loop, the recovery
//! arms, the single-page escalation round). Each of those pushes one
//! [`RenderAttempt`] here through [`record`], [`record_error`] or
//! [`record_skip`]. The recorder lives in a task-local opened by the native
//! `/v1/scrape` route, so every other caller (crawl, batch, map, search,
//! direct renderer calls in tests) records nothing and pays nothing.
//!
//! Which attempt was served is not decided where an attempt happens: a tier
//! that passes the gate can still be replaced (a recovery arm, a round-2
//! accept, a wall demoted to a ladder failure). [`AttemptRecorder::finish`]
//! decides it once, from the tier that actually produced the returned body.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crw_core::error::CrwError;
use crw_core::types::{AttemptResult, RenderAttempt};

#[derive(Debug, Default)]
struct RecorderState {
    attempts: Vec<RenderAttempt>,
    /// Round stamped on attempts pushed from now on.
    round: u8,
    /// Round whose body the scrape returned.
    served_round: u8,
}

/// The attempts of one scrape. See the module docs.
#[derive(Debug)]
pub struct AttemptRecorder {
    state: Mutex<RecorderState>,
}

tokio::task_local! {
    /// The current scrape's [`AttemptRecorder`]. Opened by the `/v1/scrape`
    /// route around `crw_crawl::single::scrape_url`. Unset = record nothing.
    pub static REQUEST_RENDER_ATTEMPTS: Arc<AttemptRecorder>;
}

impl AttemptRecorder {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(RecorderState {
                round: 1,
                served_round: 1,
                ..Default::default()
            }),
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut RecorderState) -> R) -> R {
        // A poisoned lock only means another push panicked mid-way; the Vec is
        // still a valid list, so keep recording rather than lose the scrape.
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut g)
    }

    /// Stamp every attempt pushed from now on with `round`.
    pub fn set_round(&self, round: u8) {
        self.with(|s| s.round = round);
    }

    /// The returned body came from `round`.
    pub fn set_served_round(&self, round: u8) {
        self.with(|s| s.served_round = round);
    }

    /// The JS escalation round answered, but its body was not used: turn that
    /// round's `accepted` attempts into `rejected` with `reason`, so the record
    /// does not claim a tier solved a page it did not.
    pub fn reject_accepted_in_round(&self, round: u8, reason: &str) {
        self.with(|s| {
            for a in s
                .attempts
                .iter_mut()
                .filter(|a| a.round == round && a.result == AttemptResult::Accepted)
            {
                a.result = AttemptResult::Rejected;
                a.reason = Some(reason.to_string());
            }
        });
    }

    fn push(&self, mut a: RenderAttempt) {
        self.with(|s| {
            a.round = s.round;
            s.attempts.push(a);
        });
    }

    /// Everything recorded so far, without deciding `served`. For the `Err`
    /// path, where nothing was returned.
    pub fn snapshot(&self) -> Vec<RenderAttempt> {
        self.with(|s| s.attempts.clone())
    }

    /// Mark the served attempt and hand the list over.
    ///
    /// `rendered_with` is the returned page's tier label. The served attempt is
    /// the LAST attempt of the served round whose tier produced that label; a
    /// tier that ran twice in one round always ran the kept body second (a
    /// rerun replaces, it is never replaced). No match (a cache replay that did
    /// not escalate) marks nothing.
    pub fn finish(&self, rendered_with: Option<&str>) -> Vec<RenderAttempt> {
        self.with(|s| {
            let round = s.served_round;
            if let Some(label) = rendered_with
                && let Some(a) = s
                    .attempts
                    .iter_mut()
                    .rev()
                    .filter(|a| {
                        a.round == round
                            && matches!(
                                a.result,
                                AttemptResult::Accepted
                                    | AttemptResult::Rejected
                                    | AttemptResult::Probe
                            )
                    })
                    .find(|a| tier_produces(&a.tier, label))
            {
                a.served = true;
            }
            std::mem::take(&mut s.attempts)
        })
    }
}

/// Does an attempt on `tier` produce a page labelled `rendered_with`?
fn tier_produces(tier: &str, rendered_with: &str) -> bool {
    match rendered_with {
        // Both HTTP clients label documents by kind, not by client.
        "pdf" | "document" => matches!(tier, "http" | "impersonated-http"),
        "http_only_fallback" => tier == "http",
        other => tier == other,
    }
}

fn current() -> Option<Arc<AttemptRecorder>> {
    REQUEST_RENDER_ATTEMPTS.try_with(Arc::clone).ok()
}

/// [`AttemptRecorder::set_round`] on the open recorder, if any.
pub fn set_round(round: u8) {
    if let Some(r) = current() {
        r.set_round(round);
    }
}

/// [`AttemptRecorder::set_served_round`] on the open recorder, if any.
pub fn set_served_round(round: u8) {
    if let Some(r) = current() {
        r.set_served_round(round);
    }
}

/// [`AttemptRecorder::reject_accepted_in_round`] on the open recorder, if any.
pub fn reject_accepted_in_round(round: u8, reason: &str) {
    if let Some(r) = current() {
        r.reject_accepted_in_round(round, reason);
    }
}

/// Is a recorder open for this task? Lets a site skip work it would only do to
/// build an attempt.
pub fn active() -> bool {
    REQUEST_RENDER_ATTEMPTS.try_with(|_| ()).is_ok()
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// Record one attempt that answered (accepted, rejected, probe, cancelled).
pub fn record(
    tier: &str,
    result: AttemptResult,
    reason: Option<&str>,
    status: Option<u16>,
    text_len: Option<usize>,
    started: Instant,
) {
    record_ms(tier, result, reason, status, text_len, elapsed_ms(started));
}

/// [`record`] with the duration already measured (the hedge times each leg
/// to its own completion, not to when the race is settled).
pub fn record_ms(
    tier: &str,
    result: AttemptResult,
    reason: Option<&str>,
    status: Option<u16>,
    text_len: Option<usize>,
    ms: u64,
) {
    if let Some(r) = current() {
        r.push(RenderAttempt {
            tier: tier.to_string(),
            result,
            reason: reason.map(str::to_string),
            code: None,
            status,
            text_len,
            ms,
            round: 0,
            served: false,
        });
    }
}

/// Record one attempt that errored.
pub fn record_error(tier: &str, err: &CrwError, started: Instant) {
    record_error_ms(tier, err, elapsed_ms(started));
}

/// [`record_error`] with the duration already measured.
pub fn record_error_ms(tier: &str, err: &CrwError, ms: u64) {
    if let Some(r) = current() {
        r.push(RenderAttempt {
            tier: tier.to_string(),
            result: AttemptResult::Error,
            reason: Some(error_reason(err).to_string()),
            code: navigation_error_code(err)
                .filter(|c| is_bounded_code(c))
                .map(str::to_string),
            status: None,
            text_len: None,
            ms,
            round: 0,
            served: false,
        });
    }
}

/// Record a tier that was not run, and why.
pub fn record_skip(tier: &str, reason: &str) {
    if let Some(r) = current() {
        r.push(RenderAttempt {
            tier: tier.to_string(),
            result: AttemptResult::Skipped,
            reason: Some(reason.to_string()),
            code: None,
            status: None,
            text_len: None,
            ms: 0,
            round: 0,
            served: false,
        });
    }
}

/// Error class of a failed attempt, by variant only. The message text is not
/// read here (it can carry a URL or a proxy host); the one bounded piece of it
/// worth keeping is the browser's own error code, see [`navigation_error_code`].
pub fn error_reason(err: &CrwError) -> &'static str {
    match err {
        CrwError::Timeout(_) => "timeout",
        CrwError::RendererError(_) => "rendererError",
        CrwError::TargetUnreachable(_) => "targetUnreachable",
        CrwError::HttpError(_) => "httpError",
        CrwError::InvalidRequest(_) => "policyRefused",
        CrwError::ResponseTooLarge(_) => "responseTooLarge",
        CrwError::UnsupportedContentType(_) => "unsupportedContentType",
        CrwError::ActionFailed(_) => "actionFailed",
        _ => "other",
    }
}

/// The browser's navigation error code, from a renderer error shaped
/// `Navigation failed: [net::]<CODE>`. `None` for every other error.
pub fn navigation_error_code(err: &CrwError) -> Option<&str> {
    let CrwError::RendererError(m) = err else {
        return None;
    };
    let code = m.strip_prefix("Navigation failed: ")?;
    Some(code.trim().trim_start_matches("net::"))
}

/// Codes are browser error names. Anything else (a space, a digit, a dot, a
/// slash) could be a fragment of a URL or host and is dropped.
fn is_bounded_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 40
        && code.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(tier: &str, result: AttemptResult, round: u8) -> RenderAttempt {
        RenderAttempt {
            tier: tier.into(),
            result,
            reason: None,
            code: None,
            status: None,
            text_len: None,
            ms: 0,
            round,
            served: false,
        }
    }

    fn served(v: &[RenderAttempt]) -> Vec<(String, u8)> {
        v.iter()
            .filter(|a| a.served)
            .map(|a| (a.tier.clone(), a.round))
            .collect()
    }

    fn rec_with(attempts: Vec<RenderAttempt>, served_round: u8) -> Arc<AttemptRecorder> {
        let r = AttemptRecorder::new();
        r.with(|s| {
            s.attempts = attempts;
            s.served_round = served_round;
        });
        r
    }

    #[test]
    fn served_is_the_last_matching_attempt_of_the_served_round() {
        let r = rec_with(
            vec![
                at("http", AttemptResult::Rejected, 1),
                at("lightpanda", AttemptResult::Rejected, 1),
                at("chrome", AttemptResult::Accepted, 1),
            ],
            1,
        );
        assert_eq!(
            served(&r.finish(Some("chrome"))),
            vec![("chrome".into(), 1)]
        );
    }

    #[test]
    fn round_two_accept_moves_served_off_round_one() {
        let r = rec_with(
            vec![
                at("lightpanda", AttemptResult::Accepted, 1),
                at("http", AttemptResult::Probe, 2),
                at("chrome", AttemptResult::Accepted, 2),
            ],
            2,
        );
        assert_eq!(
            served(&r.finish(Some("chrome"))),
            vec![("chrome".into(), 2)]
        );
    }

    #[test]
    fn http_body_after_js_failure_is_served_even_though_rejected() {
        let r = rec_with(
            vec![
                at("http", AttemptResult::Rejected, 1),
                at("lightpanda", AttemptResult::Error, 1),
                at("chrome", AttemptResult::Error, 1),
            ],
            1,
        );
        let out = r.finish(Some("http"));
        assert_eq!(served(&out), vec![("http".into(), 1)]);
        assert_eq!(out[0].result, AttemptResult::Rejected);
    }

    #[test]
    fn documents_match_either_http_client() {
        let r = rec_with(
            vec![
                at("http", AttemptResult::Rejected, 1),
                at("impersonated-http", AttemptResult::Accepted, 1),
            ],
            1,
        );
        assert_eq!(
            served(&r.finish(Some("pdf"))),
            vec![("impersonated-http".into(), 1)]
        );
        let r = rec_with(vec![at("http", AttemptResult::Accepted, 1)], 1);
        assert_eq!(served(&r.finish(Some("http_only_fallback"))).len(), 1);
    }

    #[test]
    fn skipped_attempts_are_never_served_and_no_match_marks_nothing() {
        let r = rec_with(vec![at("chrome", AttemptResult::Skipped, 1)], 1);
        assert!(served(&r.finish(Some("chrome"))).is_empty());
        let r = rec_with(vec![at("chrome", AttemptResult::Accepted, 2)], 1);
        assert!(served(&r.finish(Some("chrome"))).is_empty());
        let r = rec_with(vec![at("chrome", AttemptResult::Accepted, 1)], 1);
        assert!(served(&r.finish(None)).is_empty());
    }

    #[test]
    fn reject_accepted_in_round_touches_only_that_round() {
        let r = rec_with(
            vec![
                at("lightpanda", AttemptResult::Accepted, 1),
                at("chrome", AttemptResult::Accepted, 2),
            ],
            1,
        );
        r.reject_accepted_in_round(2, "notBetter");
        let out = r.finish(Some("lightpanda"));
        assert_eq!(out[0].result, AttemptResult::Accepted);
        assert_eq!(out[1].result, AttemptResult::Rejected);
        assert_eq!(out[1].reason.as_deref(), Some("notBetter"));
        assert_eq!(served(&out), vec![("lightpanda".into(), 1)]);
    }

    #[tokio::test]
    async fn pushes_carry_the_current_round_and_are_noops_outside_a_scope() {
        record(
            "http",
            AttemptResult::Accepted,
            None,
            Some(200),
            None,
            Instant::now(),
        );
        let r = AttemptRecorder::new();
        let got = REQUEST_RENDER_ATTEMPTS
            .scope(r.clone(), async {
                assert!(active());
                record(
                    "lightpanda",
                    AttemptResult::Rejected,
                    Some("placeholderContent"),
                    Some(200),
                    Some(12),
                    Instant::now(),
                );
                current().unwrap().set_round(2);
                record_skip("chrome", "budget");
                record_error(
                    "chrome",
                    &CrwError::RendererError(
                        "Navigation failed: net::ERR_CONNECTION_REFUSED".into(),
                    ),
                    Instant::now(),
                );
                r.snapshot()
            })
            .await;
        assert!(!active());
        assert_eq!(got.len(), 3);
        assert_eq!((got[0].round, got[1].round, got[2].round), (1, 2, 2));
        assert_eq!(got[2].reason.as_deref(), Some("rendererError"));
        assert_eq!(got[2].code.as_deref(), Some("ERR_CONNECTION_REFUSED"));
    }

    #[test]
    fn error_codes_are_bounded() {
        let e = |m: &str| CrwError::RendererError(m.into());
        assert_eq!(
            navigation_error_code(&e("Navigation failed: SslConnectError")),
            Some("SslConnectError")
        );
        assert_eq!(navigation_error_code(&e("boom")), None);
        assert_eq!(navigation_error_code(&CrwError::Timeout(5)), None);
        assert!(is_bounded_code("ERR_CERT_DATE_INVALID"));
        assert!(!is_bounded_code("connect to gw.example.com:823"));
        assert!(!is_bounded_code(""));
        assert_eq!(error_reason(&CrwError::Timeout(5)), "timeout");
        assert_eq!(
            error_reason(&CrwError::InvalidRequest("x".into())),
            "policyRefused"
        );
    }
}
