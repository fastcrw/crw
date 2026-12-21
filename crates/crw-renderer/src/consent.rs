//! Cookie banner rejection for `dismissCookies` renders (Chrome tiers only).
//!
//! The page-side work is done by a vendored, unmodified consent-management
//! bundle plus its rule set (`data/autoconsent/`, MPL-2.0, see its README).
//! Everything in this file is ours (AGPL-3.0): the bootstrap that configures the
//! bundle and reports back, the strict parser of the one string it exposes, and
//! the bounded wait that turns it into a [`CookieConsent`].
//!
//! Never-accept guarantee, in one place:
//! - the bootstrap's `CONFIG` sets `autoAction: 'optOut'` and
//!   `heuristicMode: 'off'` (a unit test pins both literals);
//! - the bootstrap never sends an `optIn` message;
//! - the flagged request skips the default accept clicker (`cdp.rs`).

use std::io::Read;
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use crw_core::types::CookieConsent;

use crate::cdp_conn::CdpConnection;

/// The consent step follows the bundle's progress instead of one fixed wait.
/// The bundle reports "nothing here" only after 20 detection rounds that each
/// wait for a DOM mutation, so on a quiet page it never reports it: absence is
/// decided by time. Windows, counted from the start of the step (the `load`
/// event), each measured on live sites in a fresh browser context:
/// - [`DETECT_WINDOW`]: no rule matched by then, so the answer is `notFound`.
///   The latest match seen was 1.22 s after `load` (a CMP that loads its own
///   config first); everything else matched by 0.9 s.
/// - [`POPUP_WINDOW`] after a rule matched, for its dialog to show. The bundle
///   checks every 500 ms; the longest gap seen was 2.3 s (a dialog served from
///   a frame that loads after the CMP script).
/// - [`FINISH_WINDOW`] after the dialog showed, for the reject to finish. The
///   Cookiebot rule alone waits 1.5 s by design; 1.64 s was the longest seen.
///
/// [`CAP`] bounds the whole step whatever the page does.
pub const DETECT_WINDOW: Duration = Duration::from_millis(1_500);
/// See [`DETECT_WINDOW`].
pub const POPUP_WINDOW: Duration = Duration::from_millis(2_500);
/// See [`DETECT_WINDOW`].
pub const FINISH_WINDOW: Duration = Duration::from_millis(3_000);
/// Hard cap on the consent step: the latest finish seen (1.86 s after `load`)
/// with room for a slower render, and still a fraction of a render's budget.
pub const CAP: Duration = Duration::from_millis(5_000);
/// Gap between two polls of the page.
const POLL_EVERY: Duration = Duration::from_millis(100);
/// Longest a single poll may take, so a page whose main thread is busy costs
/// at most the cap and never a hung call.
const POLL_MAX: Duration = Duration::from_millis(250);

static AUTOCONSENT_JS_GZ: &[u8] =
    include_bytes!("../data/autoconsent/autoconsent.playwright.js.gz");
static RULES_JSON_GZ: &[u8] = include_bytes!("../data/autoconsent/compact-rules.json.gz");

/// Frames that received [`script`] through the child-attach path of the
/// interception pump. Read by the cross-site frame test; never by product code.
#[doc(hidden)]
pub static CHILD_INJECTIONS: AtomicUsize = AtomicUsize::new(0);

/// Our bootstrap. Runs first in every document (the page-level new-document
/// script, and out-of-process iframe children through the pump). `__CRW_RULES__`
/// is replaced with the rule set when the script is built.
pub const BOOTSTRAP_JS: &str = r#"// crw cookie consent bootstrap (AGPL-3.0)
(function () {
  'use strict';
  if (window.top !== window && location.protocol === 'about:') return;
  if (Object.prototype.hasOwnProperty.call(window, '__crwConsent')) return;
  var RULES = __CRW_RULES__;
  var CONFIG = {enabled:true,autoAction:'optOut',heuristicMode:'off',enableHeuristicDetection:false,enablePrehide:true,prehideTimeout:2000,enableCosmeticRules:true,enableGeneratedRules:true,enablePopupMutationObserver:false,detectRetries:20,isMainWorld:true,detectMultipleCmps:false,logs:{lifecycle:false,rulesteps:false,detectionsteps:false,evals:false,errors:false,messages:false,waits:false}};
  var RANK = {pending:0,none:1,cmp:2,popup:3,running:4,failed:5,hidden:6,rejected:7};
  var MERGE = ['rejected','hidden','running','failed','popup','cmp','none','pending'];
  var FRAME_PHASES = ['rejected','hidden','running','failed','popup','cmp'];
  var rand = function () { return Math.random().toString(36).slice(2, 10).padEnd(8, '0'); };
  var docId = rand();
  var own = 'pending';
  var frames = {};
  var frameCount = 0;
  var isTop = window.top === window;
  function advance(phase) {
    if (own === 'rejected' || own === 'hidden') return;
    if (RANK[phase] <= RANK[own]) return;
    own = phase;
    if (!isTop) {
      try { window.top.postMessage({crwConsent: phase, f: docId}, '*'); } catch (e) {}
    }
  }
  function merged() {
    var seen = [own];
    for (var k in frames) seen.push(frames[k]);
    for (var i = 0; i < MERGE.length; i++) if (seen.indexOf(MERGE[i]) >= 0) return MERGE[i];
    return 'pending';
  }
  if (isTop) {
    window.addEventListener('message', function (e) {
      try {
        if (e.source === window) return;
        var d = e.data;
        if (!d || typeof d !== 'object' || Object.keys(d).length !== 2) return;
        if (typeof d.crwConsent !== 'string' || FRAME_PHASES.indexOf(d.crwConsent) < 0) return;
        if (typeof d.f !== 'string' || !/^[a-z0-9]{8}$/.test(d.f)) return;
        if (!(d.f in frames)) {
          if (frameCount >= 16) return;
          frameCount++;
          frames[d.f] = 'pending';
        }
        if (RANK[d.crwConsent] > RANK[frames[d.f]]) frames[d.f] = d.crwConsent;
      } catch (err) {}
    }, false);
  }
  Object.defineProperty(window, '__crwConsent', {
    value: function () { return docId + ':' + merged(); },
    writable: false, configurable: false, enumerable: false
  });
  window.autoconsentSendMessage = function (msg) {
    try {
      if (!msg || typeof msg.type !== 'string') return;
      switch (msg.type) {
        case 'init':
          Promise.resolve().then(function () {
            window.autoconsentReceiveMessage({
              type: 'initResp',
              config: JSON.parse(JSON.stringify(CONFIG)),
              rules: {autoconsent: [], compact: RULES}
            });
          });
          break;
        case 'cmpDetected': advance('cmp'); break;
        case 'popupFound': advance('popup'); break;
        case 'report': {
          var lc = msg.state && msg.state.lifecycle;
          if (lc === 'runningOptOut') advance('running');
          else if (lc === 'nothingDetected') advance('none');
          break;
        }
        case 'optOutResult': if (msg.result === false) advance('failed'); break;
        case 'autoconsentDone': advance(msg.isCosmetic ? 'hidden' : 'rejected'); break;
        default: break;
      }
    } catch (e) {}
  };
})();
"#;

fn inflate(gz: &[u8]) -> String {
    let mut out = String::new();
    if let Err(e) = flate2::read::GzDecoder::new(gz).read_to_string(&mut out) {
        tracing::warn!(error = %e, "bundled consent data unreadable; cookie dismissal stays off");
        out.clear();
    }
    out
}

/// The script injected into every document of a flagged render: our bootstrap
/// (with the rule set) followed by the vendored bundle. Inflated once per
/// process, on the first flagged request. Empty when the bundled data cannot be
/// read, in which case injecting it is a harmless no-op.
pub fn script() -> &'static str {
    static SCRIPT: OnceLock<String> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let rules = inflate(RULES_JSON_GZ);
        let bundle = inflate(AUTOCONSENT_JS_GZ);
        if rules.is_empty() || bundle.is_empty() {
            return String::new();
        }
        let mut out = BOOTSTRAP_JS.replace("__CRW_RULES__", rules.trim());
        out.push('\n');
        out.push_str(&bundle);
        out
    })
}

/// How far a document got, as the page reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Pending,
    /// The top frame finished detection and found no banner.
    Absent,
    /// A rule matched. Says nothing about a banner being on screen.
    Cmp,
    Popup,
    Running,
    Failed,
    Hidden,
    Rejected,
}

impl Phase {
    fn from_wire(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => Self::Pending,
            "none" => Self::Absent,
            "cmp" => Self::Cmp,
            "popup" => Self::Popup,
            "running" => Self::Running,
            "failed" => Self::Failed,
            "hidden" => Self::Hidden,
            "rejected" => Self::Rejected,
            _ => return None,
        })
    }

    /// A banner was on screen at some point.
    fn banner_seen(self) -> bool {
        matches!(self, Self::Popup | Self::Running | Self::Failed)
    }
}

/// Parse the page's reply, `^[a-z0-9]{8}:<phase>$`, and nothing else. Anything
/// the page could forge beyond that shape (JSON, extra text, a wrong id length)
/// is rejected.
pub fn parse_reply(s: &str) -> Option<(&str, Phase)> {
    let (id, phase) = s.split_once(':')?;
    let id_ok = id.len() == 8
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !id_ok {
        return None;
    }
    Some((id, Phase::from_wire(phase)?))
}

/// A document that replaced one that was mid-rejection.
#[derive(Debug)]
struct Reload {
    doc: String,
    /// The new document got to `cmp` or `none` without a banner.
    calm: bool,
    /// The banner came back.
    banner: bool,
}

/// Everything the polls have seen so far. Owned by the caller, outside the
/// timed future, so a cancelled wait still leaves an answer.
#[derive(Debug, Default)]
pub struct ConsentSeen {
    doc: Option<String>,
    phase: Option<Phase>,
    rejected: bool,
    hidden: bool,
    banner: bool,
    reload: Option<Reload>,
}

impl ConsentSeen {
    /// Record one poll. Returns `true` when the wait can stop early: the
    /// outcome is final (`rejected`, `hidden`, `failed`) or detection ended
    /// with nothing to do (`none`).
    pub fn observe(&mut self, doc: &str, phase: Phase) -> bool {
        if self.doc.as_deref() != Some(doc) {
            if self.phase == Some(Phase::Running) {
                self.reload = Some(Reload {
                    doc: doc.to_string(),
                    calm: false,
                    banner: false,
                });
            }
            self.doc = Some(doc.to_string());
        }
        self.phase = Some(phase);
        if let Some(r) = self.reload.as_mut().filter(|r| r.doc == doc) {
            match phase {
                Phase::Cmp | Phase::Absent => r.calm = true,
                p if p.banner_seen() => r.banner = true,
                _ => {}
            }
        }
        match phase {
            Phase::Rejected => self.rejected = true,
            Phase::Hidden => self.hidden = true,
            p if p.banner_seen() => self.banner = true,
            _ => {}
        }
        matches!(
            phase,
            Phase::Rejected | Phase::Hidden | Phase::Failed | Phase::Absent
        )
    }

    /// The outcome for what has been seen so far.
    pub fn outcome(&self) -> CookieConsent {
        if self.rejected {
            CookieConsent::Rejected
        } else if self.hidden {
            CookieConsent::Hidden
        } else if self.reload.as_ref().is_some_and(|r| r.calm && !r.banner) {
            // The reject clicks ran, the page reloaded to save the choice, and
            // the banner did not come back.
            CookieConsent::Rejected
        } else if self.banner {
            CookieConsent::Failed
        } else {
            CookieConsent::NotFound
        }
    }
}

/// One poll of the page. `None` on an evaluate error, a timeout or a reply that
/// does not match the fixed shape: all count as a missed poll.
async fn poll_once(
    conn: &CdpConnection,
    session_id: &str,
    budget: Duration,
) -> Option<(String, Phase)> {
    let res = conn
        .send_recv(
            "Runtime.evaluate",
            serde_json::json!({
                "expression": "typeof window.__crwConsent === 'function' ? window.__crwConsent() : ''",
                "returnByValue": true,
            }),
            Some(session_id),
            budget,
        )
        .await;
    let v = match res {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!(error = %e, "consent poll missed");
            return None;
        }
    };
    let text = v
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    match parse_reply(text) {
        Some((id, phase)) => Some((id.to_string(), phase)),
        None => {
            tracing::debug!("consent poll returned an unexpected reply");
            None
        }
    }
}

/// How long the step may still run, given what the page has shown so far.
#[derive(Debug, Default, Clone, Copy)]
pub struct Budget {
    matched_at: Option<Duration>,
    banner_at: Option<Duration>,
}

impl Budget {
    /// Record a poll's phase, taken `at` after the step started.
    pub fn note(&mut self, phase: Phase, at: Duration) {
        if !matches!(phase, Phase::Pending | Phase::Absent) {
            self.matched_at.get_or_insert(at);
        }
        if phase.banner_seen() {
            self.banner_at.get_or_insert(at);
        }
    }

    /// When the step ends, counted from its start, never past `cap`.
    pub fn until(&self, cap: Duration) -> Duration {
        let mut end = DETECT_WINDOW;
        if let Some(at) = self.matched_at {
            end = end.max(at + POPUP_WINDOW);
        }
        if let Some(at) = self.banner_at {
            end = end.max(at + FINISH_WINDOW);
        }
        end.min(cap)
    }
}

/// Poll until the outcome is final or the [`Budget`] runs out, recording into
/// `seen`. The whole wait also sits inside `tokio::time::timeout(cap)`, so a
/// page that blocks its main thread costs at most `cap`.
pub async fn await_outcome(
    conn: &CdpConnection,
    session_id: &str,
    seen: &mut ConsentSeen,
    cap: Duration,
) {
    let started = Instant::now();
    let mut budget = Budget::default();
    let _ = tokio::time::timeout(cap, async {
        loop {
            let left = budget.until(cap).saturating_sub(started.elapsed());
            if left.is_zero() {
                return;
            }
            if let Some((doc, phase)) = poll_once(conn, session_id, left.min(POLL_MAX)).await {
                budget.note(phase, started.elapsed());
                if seen.observe(&doc, phase) {
                    return;
                }
            }
            tokio::time::sleep(POLL_EVERY.min(left)).await;
        }
    })
    .await;
    tracing::debug!(
        ms = started.elapsed().as_millis() as u64,
        outcome = ?seen.outcome(),
        "consent step done"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha(s: &str) -> String {
        hex::encode(Sha256::digest(s.as_bytes()))
    }

    const README: &str = include_str!("../data/autoconsent/README.md");

    #[test]
    fn vendored_files_inflate_and_match_the_readme_hashes() {
        let js = inflate(AUTOCONSENT_JS_GZ);
        let rules = inflate(RULES_JSON_GZ);
        assert!(!js.is_empty() && !rules.is_empty());
        assert!(
            README.contains(&sha(&js)),
            "bundle sha256 is not the one the README records"
        );
        assert!(
            README.contains(&sha(&rules)),
            "rules sha256 is not the one the README records"
        );
        assert!(js.contains("autoconsentReceiveMessage"));
        assert!(serde_json::from_str::<serde_json::Value>(&rules).is_ok());
    }

    #[test]
    fn combined_script_starts_with_the_bootstrap_and_ends_with_the_bundle() {
        let s = script();
        assert!(s.starts_with("// crw cookie consent bootstrap (AGPL-3.0)"));
        assert!(!s.contains("__CRW_RULES__"), "rules placeholder left in");
        assert!(s.ends_with(inflate(AUTOCONSENT_JS_GZ).as_str()));
        // Resolved once per process.
        assert!(std::ptr::eq(s, script()));
    }

    #[test]
    fn config_never_opts_in_and_never_uses_text_heuristics() {
        assert!(BOOTSTRAP_JS.contains("autoAction:'optOut'"));
        assert!(BOOTSTRAP_JS.contains("heuristicMode:'off'"));
        assert!(BOOTSTRAP_JS.contains("enableHeuristicDetection:false"));
        assert!(BOOTSTRAP_JS.contains("isMainWorld:true"));
        for forbidden in [
            "autoAction:'optIn'",
            "'tier1'",
            "'tier2'",
            "heuristicMode:'reject'",
            "type: 'optIn'",
            "type:'optIn'",
            "'optIn'",
        ] {
            assert!(
                !BOOTSTRAP_JS.contains(forbidden),
                "bootstrap must not contain {forbidden}"
            );
        }
    }

    #[test]
    fn parser_accepts_each_phase() {
        for (wire, phase) in [
            ("pending", Phase::Pending),
            ("none", Phase::Absent),
            ("cmp", Phase::Cmp),
            ("popup", Phase::Popup),
            ("running", Phase::Running),
            ("failed", Phase::Failed),
            ("hidden", Phase::Hidden),
            ("rejected", Phase::Rejected),
        ] {
            assert_eq!(
                parse_reply(&format!("a1b2c3d4:{wire}")),
                Some(("a1b2c3d4", phase))
            );
        }
    }

    #[test]
    fn parser_rejects_malformed_replies() {
        for bad in [
            "",
            "rejected",
            ":rejected",
            "a1b2c3d:rejected",
            "a1b2c3d45:rejected",
            "A1B2C3D4:rejected",
            "a1b2c3d4:accepted",
            "a1b2c3d4:rejected ",
            "a1b2c3d4:rejected:extra",
            " a1b2c3d4:rejected",
            "a1b2c3d4:",
            "{\"a1b2c3d4\":\"rejected\"}",
            "a1b2-3d4:rejected",
        ] {
            assert_eq!(parse_reply(bad), None, "{bad:?} must be rejected");
        }
    }

    fn run(steps: &[(&str, Phase)]) -> (CookieConsent, bool) {
        let mut seen = ConsentSeen::default();
        let mut stopped = false;
        for (doc, phase) in steps {
            stopped = seen.observe(doc, *phase);
            if stopped {
                break;
            }
        }
        (seen.outcome(), stopped)
    }

    #[test]
    fn outcome_table() {
        use CookieConsent as C;
        use Phase::*;
        type Case<'a> = (&'a str, &'a [(&'a str, Phase)], CookieConsent, bool);
        let cases: &[Case] = &[
            ("nothing seen", &[], C::NotFound, false),
            (
                "pending to the cap",
                &[("aaaaaaaa", Pending)],
                C::NotFound,
                false,
            ),
            (
                "a rule matched, no banner, then the cap",
                &[("aaaaaaaa", Pending), ("aaaaaaaa", Cmp)],
                C::NotFound,
                false,
            ),
            (
                "detection ended with nothing",
                &[("aaaaaaaa", Pending), ("aaaaaaaa", Absent)],
                C::NotFound,
                true,
            ),
            (
                "popup seen, then the cap",
                &[("aaaaaaaa", Cmp), ("aaaaaaaa", Popup)],
                C::Failed,
                false,
            ),
            (
                "popup then running, then the cap",
                &[("aaaaaaaa", Popup), ("aaaaaaaa", Running)],
                C::Failed,
                false,
            ),
            (
                "reject path failed",
                &[
                    ("aaaaaaaa", Popup),
                    ("aaaaaaaa", Running),
                    ("aaaaaaaa", Failed),
                ],
                C::Failed,
                true,
            ),
            (
                "reject path finished",
                &[
                    ("aaaaaaaa", Popup),
                    ("aaaaaaaa", Running),
                    ("aaaaaaaa", Rejected),
                ],
                C::Rejected,
                true,
            ),
            (
                "cosmetic hide",
                &[("aaaaaaaa", Popup), ("aaaaaaaa", Hidden)],
                C::Hidden,
                true,
            ),
            (
                "running, reload, new document calm",
                &[
                    ("aaaaaaaa", Popup),
                    ("aaaaaaaa", Running),
                    ("bbbbbbbb", Pending),
                    ("bbbbbbbb", Cmp),
                ],
                C::Rejected,
                false,
            ),
            (
                "running, reload, new document has no banner",
                &[
                    ("aaaaaaaa", Running),
                    ("bbbbbbbb", Pending),
                    ("bbbbbbbb", Absent),
                ],
                C::Rejected,
                true,
            ),
            (
                "running, reload, new document still pending at the cap",
                &[("aaaaaaaa", Running), ("bbbbbbbb", Pending)],
                C::Failed,
                false,
            ),
            (
                "running, reload, banner came back",
                &[
                    ("aaaaaaaa", Running),
                    ("bbbbbbbb", Cmp),
                    ("bbbbbbbb", Popup),
                ],
                C::Failed,
                false,
            ),
            (
                "a reload that was not mid-rejection",
                &[("aaaaaaaa", Cmp), ("bbbbbbbb", Cmp)],
                C::NotFound,
                false,
            ),
            (
                "a reload after a bare popup is not a rejection",
                &[("aaaaaaaa", Popup), ("bbbbbbbb", Cmp)],
                C::Failed,
                false,
            ),
        ];
        for (name, steps, want, stop) in cases {
            let (got, stopped) = run(steps);
            assert_eq!(got, *want, "{name}");
            assert_eq!(stopped, *stop, "{name}: early stop");
        }
    }

    #[test]
    fn budget_follows_the_page_and_never_passes_the_cap() {
        use Phase::*;
        let ms = Duration::from_millis;
        type Case<'a> = (&'a str, &'a [(Phase, u64)], u64);
        let cases: &[Case] = &[
            ("nothing ever matches: the detection window", &[], 1_500),
            (
                "pending polls only",
                &[(Pending, 100), (Pending, 1_400)],
                1_500,
            ),
            ("a rule matched early", &[(Pending, 100), (Cmp, 200)], 2_700),
            (
                "a rule matched late",
                &[(Pending, 100), (Cmp, 1_300)],
                3_800,
            ),
            (
                "the dialog showed: room to finish the reject",
                &[(Cmp, 0), (Popup, 1_000)],
                4_000,
            ),
            (
                "a reject still running near the end",
                &[(Cmp, 0), (Running, 2_400)],
                5_000,
            ),
            (
                "the first match counts, not a later one",
                &[(Cmp, 0), (Cmp, 2_000)],
                2_500,
            ),
            ("an absent report is no match", &[(Absent, 300)], 1_500),
        ];
        for (name, notes, want) in cases {
            let mut b = Budget::default();
            for (phase, at) in *notes {
                b.note(*phase, ms(*at));
            }
            assert_eq!(b.until(CAP), ms(*want), "{name}");
        }
        let mut b = Budget::default();
        b.note(Popup, ms(100));
        assert_eq!(b.until(ms(2_000)), ms(2_000), "a smaller cap still wins");
    }

    #[test]
    fn popup_seen_late_still_maps_to_failed_with_the_state_kept_outside_the_wait() {
        let mut seen = ConsentSeen::default();
        seen.observe("aaaaaaaa", Phase::Cmp);
        assert_eq!(seen.outcome(), CookieConsent::NotFound);
        seen.observe("aaaaaaaa", Phase::Popup);
        // The wait is cut here (cap or navigation budget): the answer survives.
        assert_eq!(seen.outcome(), CookieConsent::Failed);
    }
}
