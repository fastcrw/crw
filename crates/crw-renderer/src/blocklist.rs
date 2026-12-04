//! Resource blocklist for CDP `Fetch.requestPaused` interception.
//!
//! Three axes: resource type (image / media / font / manifest / websocket /
//! stylesheet / beacons), host substring (analytics / ads / session-replay
//! vendors), and, with the `cdp` feature, the bundled EasyPrivacy list applied
//! to third-party script, XHR and fetch requests. `should_block` is the
//! decision used by the interception pump.

/// Resource types blocked by default. `stylesheet` is intentionally NOT in v1 —
/// it's behind a separate config flag because dropping CSS routinely breaks
/// truth_recall on JS-driven sites that gate hydration on stylesheet load.
/// `Ping` (`navigator.sendBeacon`, `<a ping>`) and `CSPViolationReport` carry
/// telemetry out of the page and never anything back into it.
pub const DEFAULT_BLOCKED_RESOURCE_TYPES: &[&str] = &[
    "Image",
    "Media",
    "Font",
    "Manifest",
    "WebSocket",
    "Ping",
    "CSPViolationReport",
];

/// Host substrings (case-insensitive). Match if the request URL's host contains
/// any entry. Covers the analytics / ads / session-replay vendors that account
/// for the bulk of third-party request volume on most pages.
pub const DEFAULT_BLOCKED_HOSTS: &[&str] = &[
    "google-analytics.com",
    "googletagmanager.com",
    "doubleclick.net",
    "googleadservices.com",
    "googlesyndication.com",
    "hotjar.com",
    "segment.io",
    "segment.com",
    "amplitude.com",
    "mixpanel.com",
    "clarity.ms",
    "onetrust.com",
    "cookielaw.org",
    "criteo.com",
    "criteo.net",
    "taboola.com",
    "outbrain.com",
    "adsystem.com",
    "adservice.google.com",
    "scorecardresearch.com",
    "quantserve.com",
    "chartbeat.com",
    "nr-data.net",
    "newrelic.com",
    // Monitoring, consent and overlay vendors that render no page content but
    // keep the network busy before and after `load` (tomatina.com, a Toast
    // site, spent seconds on each). Entries name the vendors' script and
    // ingest hosts only, so their own marketing sites stay scrapeable.
    "datadoghq-browser-agent.com",
    "browser-intake-datadoghq",
    // Regional intakes put the site between the two words
    // (browser-intake-us5-datadoghq.com); docs.datadoghq.com has no hyphen.
    "-datadoghq.com",
    "ingest.sentry.io",
    "ingest.us.sentry.io",
    "ingest.de.sentry.io",
    "fides-cdn.ethyca.com",
    "cdn.userway.org",
    "api.userway.org",
];

/// Outcome of a blocklist check. Mirrors the metric label set so the pump can
/// emit `chrome_blocked_requests_total{reason}` directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    ResourceType,
    Host,
    /// Matched a network rule of the bundled EasyPrivacy list.
    List,
}

#[derive(Debug, Clone)]
pub struct Blocklist {
    resource_types: Vec<String>,
    host_substrings: Vec<String>,
    block_stylesheets: bool,
    /// Consult the bundled EasyPrivacy list. Off in [`Blocklist::empty`] so the
    /// per-host opt-out still turns every block off.
    use_list: bool,
}

impl Blocklist {
    /// Default blocklist: resource types + host substrings, no stylesheets.
    pub fn defaults() -> Self {
        Self {
            resource_types: DEFAULT_BLOCKED_RESOURCE_TYPES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            host_substrings: DEFAULT_BLOCKED_HOSTS
                .iter()
                .map(|s| s.to_lowercase())
                .collect(),
            block_stylesheets: false,
            use_list: true,
        }
    }

    /// Toggle stylesheet blocking. Off by default — see module docs.
    pub fn with_stylesheets(mut self, on: bool) -> Self {
        self.block_stylesheets = on;
        self
    }

    /// Empty blocklist — every request gets `continueRequest`. Used when the
    /// host is on the per-host opt-out list.
    pub fn empty() -> Self {
        Self {
            resource_types: Vec::new(),
            host_substrings: Vec::new(),
            block_stylesheets: false,
            use_list: false,
        }
    }

    /// Screenshot-safe variant: drop resource-type blocking (Image/Media/Font
    /// etc.) so the capture renders images, web fonts, and video posters —
    /// blocking them is fine for markdown extraction but leaves broken-image
    /// placeholders in a screenshot. Keeps host_substrings (analytics/tracker
    /// hosts serve no visible pixels) and never blocks stylesheets.
    pub fn for_screenshot(&self) -> Self {
        Self {
            resource_types: Vec::new(),
            host_substrings: self.host_substrings.clone(),
            block_stylesheets: false,
            use_list: self.use_list,
        }
    }

    /// Decide whether a request should be blocked. `resource_type` and `url`
    /// are the values reported by `Fetch.requestPaused`; `page_url` is the URL
    /// of the top-level document the request belongs to, which decides whether
    /// the request is third-party for the list.
    pub fn should_block(
        &self,
        resource_type: &str,
        url: &str,
        page_url: &str,
    ) -> Option<BlockReason> {
        if self.resource_types.iter().any(|t| t == resource_type) {
            return Some(BlockReason::ResourceType);
        }
        if self.block_stylesheets && resource_type == "Stylesheet" {
            return Some(BlockReason::ResourceType);
        }
        if !self.host_substrings.is_empty()
            && let Ok(parsed) = url::Url::parse(url)
            && let Some(host) = parsed.host_str()
        {
            let host_lc = host.to_lowercase();
            if self.host_substrings.iter().any(|h| host_lc.contains(h)) {
                return Some(BlockReason::Host);
            }
        }
        if self.use_list && list::blocks(resource_type, url, page_url) {
            return Some(BlockReason::List);
        }
        None
    }
}

/// Hosts (and their subdomains) the list never decides. EasyPrivacy lists them
/// as trackers, but a page can depend on them to serve or show its content,
/// and the list itself carries per-site exceptions where blocking them broke
/// sites:
/// - bot-protection, captcha and fraud vendors, whose scripts solve the
///   challenge or set the clearance cookie a page needs before it serves
///   content;
/// - tag managers, whose rules can inject content or load the scripts that do;
/// - feature-flag and personalization vendors, which decide which sections
///   render or hide the page until they answer.
pub const LIST_EXEMPT_HOSTS: &[&str] = &[
    // bot protection, captcha, fraud
    "awswaf.com",
    "castle.io",
    "cheqzone.com",
    "distiltag.com",
    "fingerprint.com",
    "fpcdn.io",
    "fpjs.io",
    "fpjscdn.net",
    "openfpcdn.io",
    "sardine.ai",
    "seon.io",
    "signifyd.com",
    "datadome.co",
    "captcha-delivery.com",
    "perimeterx.net",
    "px-cdn.net",
    "px-cloud.net",
    "pxchk.net",
    "hcaptcha.com",
    "arkoselabs.com",
    "funcaptcha.com",
    "challenges.cloudflare.com",
    "geetest.com",
    "perfdrive.com",
    "forter.com",
    "sift.com",
    "siftscience.com",
    "riskified.com",
    "iovation.com",
    "online-metrix.net",
    // tag managers
    "adobedtm.com",
    "ensighten.com",
    "tiqcdn.com",
    // feature flags, personalization and A/B testing: their scripts deliver
    // page content, and some hide the page until they answer
    "abtasty.com",
    "adobetarget.com",
    "conductrics.com",
    "conductrics.net",
    "convertexperiments.com",
    "dynamicyield.com",
    "evergage.com",
    "intellimize.co",
    "intellimizeio.com",
    "kameleoon.com",
    "kameleoon.eu",
    "kameleoon.io",
    "monetate.net",
    "mutinycdn.com",
    "mutinyhq.com",
    "mutinyhq.io",
    "nelioabtesting.com",
    "omniconvert.com",
    "omtrdc.net",
    "qubitproducts.com",
    "statsig.com",
    "statsigapi.net",
    "webtrends-optimize.com",
];

/// Start building the EasyPrivacy engine on a background thread, once per
/// process. Until it is ready the list allows every request, so no request
/// waits on the build.
pub fn warm_list() {
    list::warm();
}

#[cfg(feature = "cdp")]
mod list {
    use adblock::Engine;
    use adblock::lists::{FilterSet, ParseOptions, RuleTypes};
    use adblock::request::Request;
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Once, OnceLock};

    /// EasyPrivacy, GPLv3-or-later; see `data/README.md`.
    static EASYPRIVACY_GZ: &[u8] = include_bytes!("../data/easyprivacy.txt.gz");
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    /// Set if a list check ever panics (the crate unwraps an internal lock):
    /// the list then stays off for the life of the process instead of failing
    /// every later request.
    static BROKEN: AtomicBool = AtomicBool::new(false);

    pub(super) fn build() -> Engine {
        let mut text = String::new();
        if let Err(e) = flate2::read::GzDecoder::new(EASYPRIVACY_GZ).read_to_string(&mut text) {
            tracing::warn!(error = %e, "bundled privacy list unreadable; list blocking stays off");
            text.clear();
        }
        let rules: Vec<&str> = text.lines().filter(|l| keep_rule(l)).collect();
        let mut set = FilterSet::new(false);
        set.add_filter_list(
            rules.join("\n"),
            ParseOptions {
                rule_types: RuleTypes::NetworkOnly,
                ..ParseOptions::default()
            },
        );
        Engine::new_with_filter_set(set)
    }

    /// Hosting platforms whose tenants are unrelated sites but which are not
    /// public suffixes themselves (`*.run.app` is listed, `run.app` is not).
    const SHARED_PLATFORM_HOSTS: &[&str] = &["amazonaws.com", "run.app"];

    /// Which list lines the engine loads: exceptions (`@@`), and block rules
    /// that name one vendor's host (`||host...`). Dropped:
    /// - bare path rules (`/api/v1/metrics`): they match by URL shape on any
    ///   host, including a site's own content API on a third-party domain;
    /// - host rules on a hosting platform (`||cloudfront.net/...`,
    ///   `||appspot.com/api/track/`) or with a wildcard host (`||umami.*/`):
    ///   they cover every tenant, so they act like path rules;
    /// - `$redirect=` / `$rewrite=` rules: the list meant a stub the page can
    ///   call into; without one the request fails and the page's code throws.
    pub(super) fn keep_rule(line: &str) -> bool {
        if line.starts_with("@@") {
            return true;
        }
        let Some(rest) = line.strip_prefix("||") else {
            return false;
        };
        if let Some((_, opts)) = line.rsplit_once('$')
            && (opts.contains("redirect") || opts.contains("rewrite="))
        {
            return false;
        }
        let host = rest
            .split(['/', '^', '$', '|', ':'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if host.is_empty() || host.contains('*') || SHARED_PLATFORM_HOSTS.contains(&host.as_str()) {
            return false;
        }
        use publicsuffix::Psl;
        crate::preference::psl()
            .suffix(host.as_bytes())
            .is_none_or(|s| s.as_bytes() != host.as_bytes())
    }

    pub(super) fn warm() {
        static STARTED: Once = Once::new();
        STARTED.call_once(|| {
            let spawned = std::thread::Builder::new()
                .name("crw-privacy-list".into())
                .spawn(|| {
                    let t0 = std::time::Instant::now();
                    ENGINE.get_or_init(build);
                    tracing::info!(ms = t0.elapsed().as_millis() as u64, "privacy list ready");
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "privacy list thread not started; list blocking stays off");
            }
        });
    }

    /// The list decides only third-party script, XHR and fetch requests: the
    /// page's own document and first-party requests are never refused by it,
    /// and images and media are already covered by resource type.
    fn request_type(resource_type: &str) -> Option<&'static str> {
        match resource_type {
            "Script" => Some("script"),
            "XHR" | "Fetch" => Some("xmlhttprequest"),
            _ => None,
        }
    }

    pub(super) fn blocks(resource_type: &str, url: &str, page_url: &str) -> bool {
        let (Some(kind), Some(engine)) = (request_type(resource_type), ENGINE.get()) else {
            return false;
        };
        if page_url.is_empty() || BROKEN.load(Ordering::Relaxed) || exempt(url) {
            return false;
        }
        let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decide(engine, kind, url, page_url)
        }));
        match verdict {
            Ok(true) => {
                if let Ok(u) = url::Url::parse(url) {
                    tracing::debug!(
                        host = u.host_str().unwrap_or(""),
                        "privacy list blocked a request"
                    );
                }
                true
            }
            Ok(false) => false,
            Err(_) => {
                BROKEN.store(true, Ordering::Relaxed);
                tracing::warn!("privacy list check panicked; list blocking off until restart");
                false
            }
        }
    }

    pub(super) fn exempt(url: &str) -> bool {
        url::Url::parse(url)
            .ok()
            .and_then(|u| {
                u.host_str()
                    .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            })
            .is_some_and(|h| {
                super::LIST_EXEMPT_HOSTS.iter().any(|e| {
                    h == *e || (h.ends_with(e) && h.as_bytes()[h.len() - e.len() - 1] == b'.')
                })
            })
    }

    /// Build the engine on the calling thread (tests only).
    #[cfg(test)]
    pub(super) fn ready() {
        ENGINE.get_or_init(build);
    }

    pub(super) fn decide(engine: &Engine, kind: &str, url: &str, page_url: &str) -> bool {
        match Request::new(url, page_url, kind, "") {
            Ok(req) => req.is_third_party && engine.check_network_request(&req).should_block(),
            Err(_) => false,
        }
    }
}

#[cfg(not(feature = "cdp"))]
mod list {
    pub(super) fn warm() {}
    pub(super) fn blocks(_: &str, _: &str, _: &str) -> bool {
        false
    }
}

impl Default for Blocklist {
    fn default() -> Self {
        Self::defaults()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "https://example.com/";

    #[test]
    fn blocks_image_resource_type() {
        let bl = Blocklist::defaults();
        assert_eq!(
            bl.should_block("Image", "https://example.com/cat.jpg", PAGE),
            Some(BlockReason::ResourceType),
        );
    }

    #[test]
    fn blocks_font_resource_type() {
        let bl = Blocklist::defaults();
        assert_eq!(
            bl.should_block("Font", "https://example.com/x.woff2", PAGE),
            Some(BlockReason::ResourceType),
        );
    }

    #[test]
    fn for_screenshot_allows_images_but_keeps_host_blocks() {
        let bl = Blocklist::defaults().for_screenshot();
        // Visual resources must load so the capture isn't full of broken images.
        assert_eq!(
            bl.should_block("Image", "https://example.com/cat.jpg", PAGE),
            None
        );
        assert_eq!(
            bl.should_block("Font", "https://example.com/x.woff2", PAGE),
            None
        );
        assert_eq!(
            bl.should_block("Media", "https://example.com/v.mp4", PAGE),
            None
        );
        // Tracker hosts still get blocked (they render nothing visible).
        assert_eq!(
            bl.should_block("Script", "https://www.google-analytics.com/g/collect", PAGE),
            Some(BlockReason::Host),
        );
    }

    #[test]
    fn blocks_monitoring_consent_and_overlay_hosts_but_not_their_sites() {
        let bl = Blocklist::defaults();
        for url in [
            "https://www.datadoghq-browser-agent.com/us1/v5/datadog-rum.js",
            "https://browser-intake-datadoghq.com/api/v2/rum",
            "https://browser-intake-datadoghq.eu/api/v2/logs",
            "https://o37442.ingest.sentry.io/api/6180756/envelope/",
            "https://o1.ingest.us.sentry.io/api/2/envelope/",
            "https://o1.ingest.de.sentry.io/api/2/envelope/",
            "https://browser-intake-us5-datadoghq.com/api/v2/rum",
            "https://browser-intake-ap1-datadoghq.com/api/v2/rum",
            "https://toast.fides-cdn.ethyca.com/fides.js",
            "https://cdn.userway.org/widgetapp/widget_app_base.js",
            "https://api.userway.org/api/v1/tunings/x",
        ] {
            assert_eq!(
                bl.should_block("Script", url, PAGE),
                Some(BlockReason::Host),
                "{url}"
            );
        }
        // Host entries apply to every resource type, so these pass only because
        // the vendors' own sites match no entry.
        for url in [
            "https://www.datadoghq.com/blog/",
            "https://docs.datadoghq.com/real_user_monitoring/",
            "https://sentry.io/welcome/",
            "https://docs.sentry.io/platforms/",
            "https://ethyca.com/",
            "https://userway.org/",
        ] {
            assert_eq!(bl.should_block("Document", url, PAGE), None, "{url}");
        }
    }

    #[test]
    fn allows_document_resource_type() {
        let bl = Blocklist::defaults();
        assert_eq!(
            bl.should_block("Document", "https://example.com/", PAGE),
            None
        );
    }

    #[test]
    fn allows_stylesheet_by_default() {
        let bl = Blocklist::defaults();
        assert_eq!(
            bl.should_block("Stylesheet", "https://example.com/x.css", PAGE),
            None
        );
    }

    #[test]
    fn blocks_stylesheet_when_enabled() {
        let bl = Blocklist::defaults().with_stylesheets(true);
        assert_eq!(
            bl.should_block("Stylesheet", "https://example.com/x.css", PAGE),
            Some(BlockReason::ResourceType),
        );
    }

    #[test]
    fn blocks_google_analytics_host() {
        let bl = Blocklist::defaults();
        assert_eq!(
            bl.should_block("XHR", "https://www.google-analytics.com/g/collect", PAGE),
            Some(BlockReason::Host),
        );
    }

    #[test]
    fn blocks_doubleclick_host_case_insensitive() {
        let bl = Blocklist::defaults();
        assert_eq!(
            bl.should_block("Script", "https://AD.DOUBLECLICK.NET/track", PAGE),
            Some(BlockReason::Host),
        );
    }

    #[test]
    fn empty_blocklist_allows_everything() {
        let bl = Blocklist::empty();
        assert_eq!(
            bl.should_block("Image", "https://example.com/x.jpg", PAGE),
            None
        );
        assert_eq!(
            bl.should_block("Script", "https://google-analytics.com/g", PAGE),
            None,
        );
    }

    #[test]
    fn malformed_url_does_not_panic() {
        let bl = Blocklist::defaults();
        // Resource-type check still fires.
        assert_eq!(
            bl.should_block("Image", "not a url", PAGE),
            Some(BlockReason::ResourceType)
        );
        // Host check no-ops on parse failure.
        assert_eq!(bl.should_block("Script", "not a url", PAGE), None);
    }

    #[cfg(feature = "cdp")]
    #[test]
    fn list_blocks_third_party_trackers_only() {
        super::list::ready();
        let bl = Blocklist::defaults();
        // Third-party tracker script and beacon endpoint: list hit.
        assert_eq!(
            bl.should_block("Script", "https://plausible.io/js/plausible.js", PAGE),
            Some(BlockReason::List)
        );
        assert_eq!(
            bl.should_block("Fetch", "https://stats.wp.com/g.gif", PAGE),
            Some(BlockReason::List)
        );
        // The same script on its own site is first-party: never the list's call.
        assert_eq!(
            bl.should_block(
                "Script",
                "https://plausible.io/js/plausible.js",
                "https://plausible.io/docs"
            ),
            None
        );
        // Documents are never decided by the list, nor are ordinary libraries.
        assert_eq!(
            bl.should_block("Document", "https://plausible.io/", PAGE),
            None
        );
        assert_eq!(
            bl.should_block(
                "Script",
                "https://cdn.jsdelivr.net/npm/react@18/umd/react.production.min.js",
                PAGE
            ),
            None
        );
        // A first-party subdomain is the same site.
        assert_eq!(
            bl.should_block(
                "Script",
                "https://plausible.io/js/plausible.js",
                "https://www.plausible.io/"
            ),
            None
        );
        // Bare path rules (`/api/v1/metrics`) are not loaded: a content API on a
        // third-party host with a tracker-like path stays allowed.
        assert_eq!(
            bl.should_block("Fetch", "https://api.example.net/api/v1/metrics", PAGE),
            None
        );
        // Unknown page: the list stays out.
        assert_eq!(
            bl.should_block("Script", "https://plausible.io/js/plausible.js", ""),
            None
        );
        // Exempt vendors stay allowed although EasyPrivacy lists their hosts
        // (bot protection, tag manager, feature flags, fingerprinting).
        for (kind, url) in [
            ("Script", "https://js.datadome.co/tags.js"),
            ("Script", "https://client.perimeterx.net/PXabc/main.min.js"),
            ("Script", "https://a.hcaptcha.com/x"),
            (
                "Script",
                "https://assets.adobedtm.com/abc/launch-EN1.min.js",
            ),
            ("Fetch", "https://api.statsig.com/v1/initialize"),
            ("Script", "https://fpjs.io/agent.js"),
            // Personalization and A/B testing: the bundled list names these
            // hosts, so these lines fail if the exemption stops applying.
            (
                "Script",
                "https://client.mutinycdn.com/personalize/client/x.js",
            ),
            ("Fetch", "https://acme.tt.omtrdc.net/rest/v1/delivery"),
            ("Script", "https://try.abtasty.com/abc.js"),
        ] {
            assert_eq!(bl.should_block(kind, url, PAGE), None, "{url}");
        }
        // Exemption is by host or subdomain, not substring.
        assert!(super::list::exempt("https://api.statsig.com/x"));
        assert!(super::list::exempt("https://statsig.com/x"));
        assert!(!super::list::exempt("https://notstatsig.com/x"));
        assert!(!super::list::exempt("https://microsift.com/x"));
        // The per-host opt-out turns the list off too.
        assert_eq!(
            Blocklist::empty().should_block("Script", "https://plausible.io/js/plausible.js", PAGE),
            None
        );
    }

    #[cfg(feature = "cdp")]
    #[test]
    fn list_loads_vendor_host_rules_only() {
        use super::list::keep_rule;
        for kept in [
            "||plausible.io^$third-party",
            "||stats.wp.com^",
            "@@||example.com/analytics.js$script",
        ] {
            assert!(keep_rule(kept), "{kept}");
        }
        for dropped in [
            "/api/v1/metrics",
            "! comment",
            "||appspot.com/api/track/",
            "||cloudfront.net*/tracker.js",
            "||amazonaws.com/v1/apps/*/events",
            "||umami.*/script.js|",
            "||metrics.streaks.jp^$redirect=noop.txt,xmlhttprequest",
        ] {
            assert!(!keep_rule(dropped), "{dropped}");
        }
    }

    #[test]
    fn blocks_beacons_by_resource_type() {
        let bl = Blocklist::defaults();
        for t in ["Ping", "CSPViolationReport"] {
            assert_eq!(
                bl.should_block(t, "https://example.com/report", PAGE),
                Some(BlockReason::ResourceType),
                "{t}"
            );
        }
    }
}
