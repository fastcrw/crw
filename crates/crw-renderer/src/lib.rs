//! HTTP and headless-browser rendering engine for the CRW web scraper.
//!
//! Provides a [`FallbackRenderer`] that fetches pages via plain HTTP and optionally
//! re-renders them through a CDP-based headless browser when SPA content is detected.
//!
//! - [`http_only`] — Simple HTTP fetcher using `reqwest`
//! - [`detector`] — Heuristic SPA shell detection (empty body, framework markers)
//! - `cdp` — Chrome DevTools Protocol renderer (LightPanda, Playwright, Chrome) *(requires `cdp` feature)*
//! - [`traits`] — [`PageFetcher`] trait for pluggable backends
//!
//! # Feature flags
//!
//! | Flag  | Description |
//! |-------|-------------|
//! | `cdp` | Enables CDP WebSocket rendering via `tokio-tungstenite` |
//!
//! # Example
//!
//! ```rust,no_run
//! use crw_core::config::RendererConfig;
//! use crw_renderer::FallbackRenderer;
//! use std::collections::HashMap;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use crw_core::config::StealthConfig;
//! let config = RendererConfig::default();
//! let stealth = StealthConfig::default();
//! let renderer = FallbackRenderer::new(&config, "crw/0.1", None, &stealth)?;
//! let deadline = crw_core::Deadline::from_request_ms(8000);
//! let result = renderer.fetch("https://example.com", &HashMap::new(), None, None, None, deadline).await?;
//! println!("status: {}", result.status_code);
//! # Ok(())
//! # }
//! ```

/// One lock for every test that mutates process-wide env vars in this
/// crate's unit-test binary (http_only's and impersonated's loopback escape
/// hatch flips). Without a SHARED lock, two modules flipping the same var
/// concurrently race each other into flaky failures.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(feature = "cdp")]
pub mod actions;
pub mod attempts;
pub mod blocklist;
pub mod breaker;
#[cfg(feature = "auto-browser")]
pub mod browser;
#[cfg(feature = "cdp")]
pub mod browser_pool;
#[cfg(feature = "camoufox")]
pub mod camoufox;
#[cfg(feature = "cdp")]
pub mod cdp;
#[cfg(feature = "cdp")]
pub mod cdp_conn;
pub mod clearance;
#[cfg(feature = "cloak")]
pub mod cloak;
#[cfg(feature = "cdp")]
pub mod consent;
pub mod detector;
pub mod egress;
#[cfg(feature = "cdp")]
pub mod health_telemetry;
pub mod host_limiter;
pub mod http_only;
#[cfg(feature = "impersonated")]
pub mod impersonated;
pub mod lightpanda_release;
pub mod locale;
pub mod preference;
#[cfg(feature = "test-utils")]
pub mod test_utils;
pub mod traits;
pub mod web_bot_auth;

use crate::breaker::{
    AttemptContext, BreakerOutcome, BreakerRegistry, Permit, ProbeGuard, classify_outcome,
};
use crate::preference::HostPreferences;
use crw_core::config::{BUILTIN_UA_POOL, RendererConfig, RendererMode, StealthConfig};
use crw_core::error::{CrwError, CrwResult};
use crw_core::log_url::{LogErr, LogUrl};
use crw_core::metrics::metrics;
use crw_core::types::{
    AttemptResult, FailoverErrorKind, FetchResult, RenderDecision, RendererKind, resolve_render_js,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use traits::PageFetcher;

tokio::task_local! {
    /// Per-request country code (ISO 3166-1 alpha-2, lowercase) for the
    /// chrome_proxy tier's CDP auth pump. Set by `FallbackRenderer::fetch`
    /// when a `ScrapeRequest.country` is present; read in `cdp.rs` while
    /// composing DataImpulse credentials. Task-local so child tasks
    /// spawned by the pool inherit it without trait-signature churn.
    pub static REQUEST_COUNTRY: Option<String>;
}

tokio::task_local! {
    /// Resolved proxy entry for the current request, picked from the active
    /// rotator by host. Set by the scrape/crawl entry points (via
    /// [`FallbackRenderer::pick_proxy`]); read in `cdp.rs` to drive the
    /// per-request Chrome `proxyServer` (a fresh proxied browser context) and
    /// the `Fetch.authRequired` pump. `None` = no proxy → existing behaviour.
    pub static REQUEST_PROXY: Option<Arc<crw_core::ProxyEntry>>;
}

tokio::task_local! {
    /// Sticky residential session id for the chrome_proxy tier's credentials
    /// (`ProxyUsernameFormat::compose`'s `session`). Set by the recovery arm and
    /// the residential-first attempt so a host keeps the exit that served it;
    /// read in `cdp.rs` next to [`REQUEST_COUNTRY`]. `None` = a fresh exit.
    pub static REQUEST_PROXY_SESSION: Option<String>;
}

tokio::task_local! {
    /// Navigation budget override for one CDP call. Only the residential-first
    /// attempt sets it, so the larger budget it needs never reaches a pinned,
    /// proxied or screenshot chrome_proxy request, nor the recovery arm.
    pub static REQUEST_NAV_BUDGET: Option<Duration>;
}

/// Per-request screenshot capture parameters. Carried via a task-local rather
/// than the `PageFetcher::fetch` signature (mirrors [`REQUEST_PROXY`]) so the
/// trait + its ~30 call sites stay untouched. `Some` ⇒ capture via CDP
/// `Page.captureScreenshot` after the wait window; `None` ⇒ no screenshot.
#[derive(Debug, Clone, Default)]
pub struct ScreenshotReq {
    /// Capture the full scrollable page (`captureBeyondViewport`) vs. just the
    /// current viewport.
    pub full_page: bool,
    /// Capture the first element matching this CSS selector instead.
    pub selector: Option<Arc<str>>,
    pub format: crw_core::types::ScreenshotFormat,
    /// jpeg/webp quality, 1 to 100.
    pub quality: Option<u8>,
}

/// Warning when `screenshotSelector` found no element with a visible box.
pub const SCREENSHOT_SELECTOR_NO_MATCH: &str = "screenshotSelector matched no visible element";
/// Warning when the page's `querySelector` refused `screenshotSelector`.
pub const SCREENSHOT_SELECTOR_INVALID: &str = "screenshotSelector is not a valid CSS selector";

tokio::task_local! {
    /// Resolved screenshot request for the current scrape. Set by the
    /// scrape/crawl entry point ([`crw_crawl::single::scrape_url`]) when
    /// `formats` contains `Screenshot`; read in `cdp.rs` to drive
    /// `Page.captureScreenshot` and in [`FallbackRenderer::fetch`] to force the
    /// vanilla-Chrome CDP path. `None` = no screenshot → existing behaviour.
    pub static REQUEST_SCREENSHOT: Option<ScreenshotReq>;
}

tokio::task_local! {
    /// The current scrape's browser actions, already validated. Set by
    /// [`crw_crawl::single::scrape_url`] when the request carries any; read in
    /// `cdp.rs` to run them and by the routing below to keep the request on a
    /// tier that can. `None` = no actions, existing behaviour.
    pub static REQUEST_ACTIONS: Option<Arc<[crw_core::actions::ScrapeAction]>>;
}

tokio::task_local! {
    /// The current scrape's normalized `networkUrls` patterns. Set by
    /// [`crw_crawl::single::scrape_url`] when `formats` contains `Network`;
    /// read in `cdp.rs` to capture matching responses and by the routing
    /// below to keep the request on a Chrome tier. `None` = no capture.
    pub static REQUEST_NETWORK: Option<Arc<[String]>>;
}

tokio::task_local! {
    /// Whether the current scrape asked for cookie banners to be rejected
    /// (`dismissCookies`). Set by [`crw_crawl::single::scrape_url`]; read in
    /// `cdp.rs` to inject the consent script and by the routing below to keep
    /// the request on a Chrome tier. Unset or `false` = existing behaviour.
    pub static REQUEST_DISMISS_COOKIES: bool;
}

/// What every cloak call of one scrape shares. The ladder can reach the cloak
/// tier more than once for a page (cloak-first, then again on escalation), so
/// the page, not the call, owns these:
/// - one sidecar request id, so the sidecar keeps one byte ledger and one byte
///   budget per page however many calls it takes;
/// - the byte ceiling the caller set (`ScrapeRequest.cloak_max_bytes`);
/// - every residential byte the sidecar reported for the page, whichever call
///   reported it and whether or not that call's body was the one kept.
#[derive(Debug)]
pub struct CloakPage {
    pub request_id: String,
    pub max_bytes: Option<u64>,
    reported: std::sync::Mutex<Option<u64>>,
}

impl CloakPage {
    pub fn new(max_bytes: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            request_id: format!("crq{:016x}", rand::random::<u64>()),
            max_bytes,
            reported: std::sync::Mutex::new(None),
        })
    }

    /// Add what one sidecar answer reported for this page.
    pub fn record(&self, bytes: u64) {
        let mut r = self.reported.lock().expect("cloak page poisoned");
        *r = Some(r.unwrap_or(0).saturating_add(bytes));
    }

    /// Everything the sidecar reported for this page, `None` if nothing was.
    pub fn reported(&self) -> Option<u64> {
        *self.reported.lock().expect("cloak page poisoned")
    }
}

tokio::task_local! {
    /// The current scrape's [`CloakPage`]. Set by
    /// [`crw_crawl::single::scrape_url`]; read in `cloak.rs` and by the cloak
    /// gate. Unset (a direct renderer call) = a fresh request id per call and
    /// no ceiling of our own.
    pub static REQUEST_CLOAK_PAGE: Arc<CloakPage>;
}

/// Attach the browser-context pool to a CDP tier, when enabled and supported.
///
/// Every pooled tier gets its own pool, sized from the shared
/// `[renderer.chrome_pool]` block. Beyond amortizing the handshake, the pool is
/// what puts each render in its own browser context: the legacy path only
/// builds a context when the request carries its own proxy, so an unpooled tier
/// opens targets in the *default* context, which cannot be disposed and so
/// cannot be reaped when a render is cancelled.
///
/// Gated off on browserless v2 per plan §"Out of scope". The backend is set
/// explicitly in config; never URL-sniffed.
#[cfg(feature = "cdp")]
fn maybe_with_pool(
    renderer: cdp::CdpRenderer,
    config: &crw_core::config::RendererConfig,
    tier: &'static str,
) -> cdp::CdpRenderer {
    if !config.chrome_context_pool_enabled {
        return renderer;
    }
    match config.chrome_backend {
        crw_core::config::ChromeBackend::Vanilla => {
            let pcfg = &config.chrome_pool;
            let size = pcfg.size.unwrap_or_else(|| {
                let n = std::thread::available_parallelism()
                    .map(|p| p.get())
                    .unwrap_or(2);
                std::cmp::max(2, n / 2)
            });
            tracing::info!(tier, pool_size = size, "browser-context pool enabled");
            renderer.with_pool(browser_pool::PoolCfg {
                size,
                reserved_interactive_renders: pcfg.reserved_interactive_renders,
                recycle_after_navs: pcfg.recycle_after_navs,
                idle_timeout: std::time::Duration::from_secs(pcfg.idle_timeout_secs),
                health_check_after: std::time::Duration::from_secs(pcfg.health_check_secs),
                shutdown_drain: std::time::Duration::from_secs(pcfg.shutdown_drain_secs),
                close_target_timeout: std::time::Duration::from_secs(2),
                dispose_ctx_timeout: std::time::Duration::from_secs(1),
                create_ctx_timeout: std::time::Duration::from_secs(1),
            })
        }
        crw_core::config::ChromeBackend::Browserless => {
            tracing::warn!(
                tier,
                "chrome_context_pool_enabled = true but chrome_backend = browserless — \
                 pool unsupported on this backend in v1, falling back to legacy path"
            );
            renderer
        }
    }
}

/// Whether the named renderer tier can capture a screenshot.
///
/// Screenshot capture is CDP `Page.captureScreenshot` on vanilla Chrome
/// (`chrome`, `chrome_proxy`, `playwright`). LightPanda's CdpRenderer returns a
/// ~30-byte stub and Camoufox is an HTTP sidecar that doesn't speak CDP —
/// neither can capture.
///
/// An ALLOWLIST, so it fails closed: a tier added later is treated as unable to
/// capture until it is listed here. A denylist would silently advertise
/// `screenshot.supported: true` for a new non-CDP tier and then hand back an
/// empty capture.
///
/// SINGLE SOURCE OF TRUTH: used both by the request-time renderer filter in
/// `FallbackRenderer::fetch_with_js` and by
/// [`FallbackRenderer::supports_screenshot`] (which `/v1/capabilities` reports),
/// so the advertised capability and the runtime behaviour cannot drift apart.
pub fn renderer_can_screenshot(name: &str) -> bool {
    matches!(name, "chrome" | "chrome_proxy" | "playwright")
}

/// Whether a screenshot was requested for the current task (reads the
/// [`REQUEST_SCREENSHOT`] task-local). `false` when unset / outside a scope.
pub fn screenshot_requested() -> bool {
    REQUEST_SCREENSHOT
        .try_with(|s| s.is_some())
        .unwrap_or(false)
}

/// Whether the current task carries browser actions (reads [`REQUEST_ACTIONS`]).
pub fn actions_requested() -> bool {
    REQUEST_ACTIONS.try_with(|a| a.is_some()).unwrap_or(false)
}

/// Whether the current task asked for the `network` format.
pub fn network_requested() -> bool {
    REQUEST_NETWORK.try_with(|n| n.is_some()).unwrap_or(false)
}

/// Whether the current task asked for cookie banners to be rejected (reads
/// [`REQUEST_DISMISS_COOKIES`]). `false` when unset / outside a scope.
pub fn dismiss_cookies_requested() -> bool {
    REQUEST_DISMISS_COOKIES.try_with(|d| *d).unwrap_or(false)
}

/// The current scrape's `networkUrls` patterns, if any.
pub fn current_network_patterns() -> Option<Arc<[String]>> {
    REQUEST_NETWORK.try_with(Clone::clone).ok().flatten()
}

/// The current scrape's actions, if any.
pub fn current_actions() -> Option<Arc<[crw_core::actions::ScrapeAction]>> {
    REQUEST_ACTIONS.try_with(Clone::clone).ok().flatten()
}

/// Whether this request must be served by a tier that drives a full Chrome
/// page ([`renderer_can_screenshot`]): a screenshot to capture, actions to
/// run, network responses to capture or a cookie banner to reject. Every ROUTING decision the screenshot format used to make reads this
/// instead, so the two can never disagree about which tiers may serve them;
/// capture-only decisions keep reading [`current_screenshot_req`].
pub fn page_session_required() -> bool {
    screenshot_requested()
        || actions_requested()
        || network_requested()
        || dismiss_cookies_requested()
}

/// The start of a fail-closed message for [`page_session_required`].
fn page_session_reason() -> &'static str {
    if actions_requested() {
        "browser actions were requested"
    } else if network_requested() {
        "network capture was requested"
    } else if dismiss_cookies_requested() {
        "cookie dismissal was requested"
    } else {
        "a screenshot was requested"
    }
}

/// The current scrape's [`CloakPage`], if one is in scope.
pub fn current_cloak_page() -> Option<Arc<CloakPage>> {
    REQUEST_CLOAK_PAGE.try_with(Arc::clone).ok()
}

/// The resolved screenshot params for the current task, if any.
pub fn current_screenshot_req() -> Option<ScreenshotReq> {
    REQUEST_SCREENSHOT.try_with(Clone::clone).ok().flatten()
}

/// Map a renderer's name string to the closed `RendererKind` enum.
/// Returns `None` for unknown names (e.g. "playwright" — treated as a
/// JS renderer but not tracked in metrics/preferences).
fn renderer_kind_for(name: &str) -> Option<RendererKind> {
    match name {
        "http" | "http_only_fallback" => Some(RendererKind::Http),
        "lightpanda" => Some(RendererKind::Lightpanda),
        "chrome" => Some(RendererKind::Chrome),
        "chrome_proxy" => Some(RendererKind::ChromeProxy),
        "camoufox" => Some(RendererKind::Camoufox),
        "cloak" => Some(RendererKind::Cloak),
        "impersonated-http" => Some(RendererKind::ImpersonatedHttp),
        _ => None,
    }
}

/// Classify a renderer-side error into a `FailoverErrorKind` for the
/// preference learner. Match on `CrwError` variants (not error strings),
/// so renaming or rewording the human-readable message can't silently
/// reclassify failures and over-promote hosts.
///
/// Only LightPanda-specific failures drive promotion (see
/// [`FailoverErrorKind::counts_for_promotion`]); transport / unreachable
/// errors stay in `NetworkError` so a flaky upstream doesn't push hosts
/// to Chrome.
fn classify_renderer_error(err: &CrwError) -> FailoverErrorKind {
    match err {
        CrwError::Timeout(_) => FailoverErrorKind::LightpandaTimeout,
        CrwError::TargetUnreachable(_) => FailoverErrorKind::NetworkError,
        CrwError::HttpError(_) => FailoverErrorKind::NetworkError,
        // RendererError covers WS disconnects, CDP frame errors, render
        // pipeline crashes — these are LightPanda-attributable.
        CrwError::RendererError(_) => FailoverErrorKind::LightpandaCrash,
        _ => FailoverErrorKind::Other,
    }
}

/// Build a per-tier timeout map from the renderer config. Used by the
/// breaker layer for pre-flight skip and clamp detection.
fn tier_timeouts_from(
    config: &RendererConfig,
) -> std::collections::HashMap<RendererKind, std::time::Duration> {
    let mut m = std::collections::HashMap::new();
    m.insert(
        RendererKind::Http,
        std::time::Duration::from_millis(config.http_timeout()),
    );
    m.insert(
        RendererKind::Lightpanda,
        std::time::Duration::from_millis(config.lightpanda_timeout()),
    );
    m.insert(
        RendererKind::Chrome,
        std::time::Duration::from_millis(config.chrome_timeout()),
    );
    m.insert(
        RendererKind::ChromeProxy,
        std::time::Duration::from_millis(config.chrome_proxy_timeout()),
    );
    // Unconditional: `camoufox_timeout()` exists regardless of feature. The map
    // entry is consulted only when a camoufox renderer is actually in the pool,
    // so an unused entry in lean builds is harmless and keeps this function
    // feature-free.
    m.insert(
        RendererKind::Camoufox,
        std::time::Duration::from_millis(config.camoufox_timeout()),
    );
    // Unconditional, same rationale as camoufox: `cloak_timeout()` exists in
    // every build; the entry is consulted only when a cloak renderer is in the
    // pool, so it is harmless dead capacity in lean.
    m.insert(
        RendererKind::Cloak,
        std::time::Duration::from_millis(config.cloak_timeout()),
    );
    // No `ImpersonatedHttp` entry: the only two readers of this map walk the
    // JS ladder, and the impersonated tier sits outside it by design. Its
    // budget lives in `FallbackRenderer::impersonated_timeout_ms`, the value
    // the per-proxy cache and the hop actually use.
    m
}

/// Credit cost per fetched page. Flat 1 for every renderer: the SaaS bills 1
/// credit per scrape regardless of renderer, and `data.credit_cost` is the
/// field docs tell users to audit their charge against — so it must equal that
/// charge. ponytail: per-renderer pricing removed; re-add a `match kind` here
/// (e.g. `Chrome => 2`) if a renderer ever needs to cost more than the base.
fn credit_for(_kind: RendererKind) -> u32 {
    1
}

/// Stamp `render_decision` and `credit_cost` for an HTTP-only result.
/// `requested_renderer` is taken into account: if the user explicitly
/// pinned `"http"` we mark it as `UserPinned`, otherwise `AutoDefault`.
fn stamp_http_decision(result: &mut FetchResult, requested_renderer: Option<&str>) {
    if result.render_decision.is_some() {
        return;
    }
    let kind = RendererKind::Http;
    result.credit_cost = credit_for(kind);
    result.render_decision = Some(match requested_renderer {
        Some("http") => RenderDecision::UserPinned { renderer: kind },
        _ => RenderDecision::AutoDefault { chosen: kind },
    });
    // Mirror the JS-renderer metric so dashboards see HTTP routing too.
    metrics()
        .render_route_decision_total
        .with_label_values(&[kind.as_str(), "success"])
        .inc();
}

/// Extract the host from a URL string, returning an empty string on failure.
fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default()
}

/// Pick a user-agent: rotate from stealth pool when stealth is enabled.
fn pick_ua<'a>(default_ua: &'a str, stealth: &'a StealthConfig) -> String {
    if stealth.enabled {
        let pool: &[&str] = if stealth.user_agents.is_empty() {
            BUILTIN_UA_POOL
        } else {
            // Safe: user_agents is non-empty in this branch.
            return stealth.user_agents[rand::random_range(0..stealth.user_agents.len())].clone();
        };
        pool[rand::random_range(0..pool.len())].to_string()
    } else {
        default_ua.to_string()
    }
}

/// Pure classification of a JS-renderer result (no side-effects). Produced by
/// `FallbackRenderer::classify_js_attempt`; consumed by the serial loop and the
/// conditional hedge to apply the identical accept-gate.
#[allow(dead_code)] // full classification kept for completeness; hedge uses a subset
struct JsAttemptClass {
    text_len: usize,
    is_placeholder: bool,
    failed_render: Option<detector::FailedRenderReason>,
    is_bot_wall: bool,
    vendor_block: Option<&'static str>,
    is_status_blocked: bool,
    antibot: crw_extract::antibot::AntibotResult,
    antibot_blocked: bool,
    /// Egress-recoverable hard-block (drives the gated chrome_proxy recovery arm).
    hard_block: bool,
    /// A fingerprint-vendor wall chrome_proxy cannot clear (suppresses the arm).
    unrecoverable_wall: bool,
    /// The non-Cloudflare part of `unrecoverable_wall`: a wall the arm must not
    /// even probe (see `is_non_cf_vendor_wall`).
    non_cf_wall: bool,
    /// Passes the success accept-gate (return as-is, don't escalate).
    acceptable: bool,
}

impl JsAttemptClass {
    /// Why an attempt failed the accept gate, in the failover taxonomy. The
    /// same precedence the serial loop's soft-failure arm applies.
    fn rejection(&self) -> FailoverErrorKind {
        match self.failed_render {
            Some(detector::FailedRenderReason::NextJsClientError)
            | Some(detector::FailedRenderReason::ReactMinifiedError) => {
                FailoverErrorKind::NextJsClientError
            }
            Some(detector::FailedRenderReason::EmptyNextRoot) => FailoverErrorKind::EmptyNextRoot,
            None if self.vendor_block.is_some() => FailoverErrorKind::VendorBlock,
            None if self.is_status_blocked => FailoverErrorKind::StatusBlocked,
            None if self.is_placeholder || self.is_bot_wall => {
                FailoverErrorKind::PlaceholderContent
            }
            None if self.antibot_blocked => FailoverErrorKind::AntibotBlock,
            None => FailoverErrorKind::PlaceholderContent,
        }
    }
}

/// A fingerprint-vendor wall that chrome_proxy's default Chrome fingerprint
/// cannot clear (it needs the camoufox/cloak stealth tier): a Cloudflare managed
/// challenge, DataDome, PerimeterX, Kasada, Akamai, or Imperva. Firing the slow
/// residential tier on one just burns the deadline (the p90 regression the arm
/// was tuned against), so it suppresses the arm. Distinct from IP-reputation
/// blocks (429 / IP-ban 403 / generic bot walls / CF error-1020) that a
/// residential egress DOES recover — those still fire the arm. The `vendor_block`
/// "cloudflare" arm is deliberately excluded (CF is matched via `cf_challenge`)
/// so a CF error-1020 IP block is NOT wrongly suppressed.
/// See [`FallbackRenderer::has_recovery_tier`]. True when SOME tier can plausibly
/// clear an IP-reputation block: residential CDP egress, a stealth tier that the
/// auto path can actually reach, or a usable fallback HTTP proxy.
///
/// Every input is the REAL constructed thing, never a config flag or an env var:
///   * a `chrome_proxy` / `camoufox` entry present in `js_renderers` — camoufox
///     with `include_in_auto = false` is filtered out of the auto chain per
///     request, so it is excluded here too or a self-hoster who configured it
///     for pinned use only would silently lose the breaker's brake;
///   * `cloak_arm`, which is stored OUTSIDE `js_renderers` and would otherwise
///     read as "no recovery" while a perfectly good recovery tier exists;
///   * the concrete fetcher's `has_ratelimit_proxy()`, not the env var — a malformed
///     `CRW_HTTP_RATELIMIT_PROXY_URL` leaves the client `None`, and a typo must
///     not be mistaken for a recovery egress.
fn has_recovery_tier(
    config: &crw_core::config::RendererConfig,
    js_renderers: &[Arc<dyn PageFetcher>],
    cloak_arm_present: bool,
    http_fallback_proxy_ready: bool,
) -> bool {
    let auto_reachable = |name: &str| {
        js_renderers.iter().any(|r| r.name() == name)
            && match name {
                "camoufox" => config
                    .camoufox
                    .as_ref()
                    .is_some_and(|cf| cf.include_in_auto),
                _ => true,
            }
    };
    auto_reachable("chrome_proxy")
        || auto_reachable("camoufox")
        || cloak_arm_present
        || http_fallback_proxy_ready
}

/// Is this response an HTML document, or an unknown type we must assume is one?
///
/// Three callers now, one question. A browser render can only add to an HTML
/// document, the HTML structural heuristics in `antibot::classify` are only
/// meaningful on one (`crw_crawl::single::classify_block`), and `crw_extract`
/// uses it to decide whether running an HTML parser / HTML-to-markdown
/// converter over the body is even meaningful. Defined in `crw-core` (shared
/// by extract and renderer, which cannot depend on each other) and
/// re-exported here for existing callers.
pub use crw_core::is_html_like_content_type;

fn is_fingerprint_vendor_wall(
    cf_challenge: bool,
    vendor_block: Option<&str>,
    antibot_signal: crw_extract::antibot::AntibotSignal,
) -> bool {
    cf_challenge
        || matches!(
            antibot_signal,
            crw_extract::antibot::AntibotSignal::Cloudflare
        )
        || is_non_cf_vendor_wall(vendor_block, antibot_signal)
}

/// True for a proxy-egress CONNECT/tunnel failure — the class of error Chrome
/// raises when the upstream proxy refuses to establish the HTTPS tunnel (e.g.
/// DataImpulse returning `503 NO_RAY` on CONNECT for a dead country exit).
///
/// Deliberately narrow: matches only the two `net::ERR_*` proxy-connect codes
/// where a *different egress* (a different country exit) could plausibly
/// succeed. It never matches target HTTP statuses, DNS/name errors, or
/// timeouts — those don't indicate a dead country exit, so retrying the country
/// would be pointless (or, worse, mask a genuine target failure).
pub(crate) fn is_proxy_tunnel_error(err: &CrwError) -> bool {
    let msg = match err {
        CrwError::RendererError(m) => m.as_str(),
        _ => return false,
    };
    msg.contains("ERR_TUNNEL_CONNECTION_FAILED") || msg.contains("ERR_PROXY_CONNECTION_FAILED")
}

/// The fingerprint-vendor walls other than Cloudflare: DataDome, PerimeterX,
/// Kasada, Akamai, Imperva. The post-ladder chrome_proxy arm stays suppressed on
/// these. A Cloudflare managed challenge is split out because chrome_proxy DOES
/// clear it on some hosts (diyfpv.com, manuals.plus, getfpv.com in prod,
/// 2026-11-16) and not on others (robotshop.com, robu.in), so the arm probes it
/// once per host instead (see `cf_walled_hosts`).
fn is_non_cf_vendor_wall(
    vendor_block: Option<&str>,
    antibot_signal: crw_extract::antibot::AntibotSignal,
) -> bool {
    use crw_extract::antibot::AntibotSignal;
    matches!(
        vendor_block,
        Some("datadome" | "perimeterx" | "kasada" | "akamai" | "imperva")
    )
        // `antibot::classify` recognises these vendors from visible text alone
        // (a PerimeterX/Imperva page without its SDK marker) that
        // `looks_like_vendor_block` misses — yet those feed `saw_hard_block` via
        // `antibot.signal.is_blocked()`, so without this arm the residential tier
        // would fire on a wall it can't clear. Sucuri / NetworkSecurity /
        // GenericBlock / RateLimited / StructuralFailure stay OUT (IP-reputation
        // blocks a residential egress recovers).
        || matches!(
            antibot_signal,
            AntibotSignal::Datadome
                | AntibotSignal::PerimeterX
                | AntibotSignal::Akamai
                | AntibotSignal::Imperva
                | AntibotSignal::Kasada
        )
}

/// Result of the conditional hedge (race lightpanda+chrome).
enum HedgeOutcome {
    /// A tier passed the accept-gate — return as-is (terminal).
    Accepted(FetchResult),
    /// Both tiers thin/failed — best-thin result, whether a hard-block was seen
    /// (so the caller can fire the gated auto-egress recovery arm), and whether
    /// any attempt was a fingerprint-vendor wall (so the arm is suppressed even
    /// if the size-race stitch dropped that attempt's HTML). Mirrors the serial
    /// loop's `thin_result` + `saw_hard_block` + `saw_unrecoverable_wall` +
    /// `saw_non_cf_wall`.
    Thin(FetchResult, bool, bool, bool),
    /// Both tiers errored. Each leg's error is kept so the serial loop can replay
    /// one an immediate rerun would only repeat (see [`hedge_error_repeats`])
    /// instead of fetching the same tier again.
    BothErrored {
        lightpanda: CrwError,
        chrome: CrwError,
    },
}

/// Is this hedge-leg error one that rerunning the same tier straight away only
/// repeats?
///
/// Measured on production hedges where both legs errored: none of these codes
/// was ever rescued by the serial rerun, which returned the same error each
/// time. The `ERR_CERT_` family is included for the same reason a certificate
/// that is expired or names another host does not fix itself a second later.
///
/// Left out on purpose, so they still rerun: `Timeout` (a rerun on the remaining
/// budget did rescue a few requests), our own faults such as CDP discovery or a
/// proxy tunnel, and transient network codes (reset, closed, DNS) the data does
/// not cover.
fn hedge_error_repeats(e: &CrwError) -> bool {
    const REPEATS: &[&str] = &[
        "PeerFailedVerification",
        "SslConnectError",
        "CouldntConnect",
        "ERR_SSL_PROTOCOL_ERROR",
        "ERR_CONNECTION_REFUSED",
        "ERR_ABORTED",
        "ERR_HTTP2_PROTOCOL_ERROR",
    ];
    let Some(code) = attempts::navigation_error_code(e) else {
        return false;
    };
    code.starts_with("ERR_CERT_") || REPEATS.contains(&code)
}

/// Did this renderer error come from failing to reach/navigate the ORIGIN, as
/// opposed to a fault on our side (CDP pool exhausted, browser discovery failed,
/// a pinned renderer that does not exist)?
///
/// Only used to decide whether an unreachable origin should outrank a JS-tier error
/// when both fail. Getting it wrong in the permissive direction (treating our fault as
/// the origin's) would blame the caller for our outage, so the match is deliberately
/// narrow.
fn is_origin_navigation_failure(e: &CrwError) -> bool {
    match e {
        CrwError::TargetUnreachable(_) => true,
        // Chrome/LightPanda report a failure to reach the origin as a navigation error
        // with a `net::ERR_*` code. Internal faults (pool exhausted, CDP discovery)
        // carry different messages and keep their own error.
        CrwError::RendererError(msg) => {
            let m = msg.to_ascii_lowercase();
            m.contains("navigation failed")
                || m.contains("net::err_")
                // "we could not confirm where this origin points" — the CDP
                // destination re-check collapses NXDOMAIN and a resolver
                // brown-out into one `Unresolved`. Same reasoning as the
                // `Timeout` arm below: absence of evidence, not evidence
                // against the HTTP tier's independent finding. Without this a
                // dead host exits as 500 `renderer_error` ("the page could not
                // be rendered") instead of 422 `target_unreachable`, which was
                // 10,107 requests over 14 days in prod.
                || m.contains("outbound destination check unavailable")
        }
        // A JS-tier timeout does not refute the HTTP tier's positive finding. Both
        // callers only consult this when the HTTP error was already
        // `TargetUnreachable`, i.e. two independent egresses failed to connect; a
        // browser that then also gets no answer is absence of evidence, not evidence
        // against. A host that blackholes SYNs hangs every tier, so chrome/lightpanda
        // report a plain timeout and never a `net::ERR_*`, which is why the arm above
        // alone never fired for this class. Safe because the pairing is required: an
        // `http=Timeout` (slow origin) or `HttpError` (our proxy) is not
        // `TargetUnreachable`, so a CDP-pool outage of ours can never be laundered
        // into a caller-blaming 422 on its own. It also does not matter if THIS
        // `js` timeout happens to be our own CDP connect (e.g. `cdp_conn.rs`'s
        // websocket handshake) rather than a hung navigation: the 422 verdict
        // rests on the HTTP tier's independent, already-verified
        // `TargetUnreachable` finding, not on why the browser failed. The JS
        // failure only ever needs to not contradict that finding.
        CrwError::Timeout(_) => true,
        _ => false,
    }
}

/// A browser that gave up on a redirect loop (`net::ERR_TOO_MANY_REDIRECTS`)
/// is reporting the origin, exactly as the HTTP tier does for the same loop
/// (`http_only::REDIRECT_LOOP`): `TargetUnreachable` (422), not a 500
/// `renderer_error`. Applied once at the ladder tail so a pinned renderer, which
/// has no HTTP finding to defer to, gets the same answer as the auto ladder.
fn redirect_loop_is_target_unreachable(url: &str, e: CrwError) -> CrwError {
    if attempts::navigation_error_code(&e) == Some("ERR_TOO_MANY_REDIRECTS") {
        return CrwError::TargetUnreachable(format!(
            "Could not reach {}: {}",
            crw_core::log_url::url_for_error(url),
            http_only::REDIRECT_LOOP
        ));
    }
    e
}

/// A ladder result that is nothing but a wall loses to a usable fallback body.
///
/// While the wall verdict was an error this preference was automatic: the ladder
/// "failed", and the fallback arm substituted the HTTP body whenever that body
/// was not itself a wall. Now that the verdict travels as data the preference
/// has to be stated, or a wall every tier already rejected would displace a page
/// we can actually serve. That is a recall regression, and recall is the one
/// thing this change may not cost.
///
/// Demoting re-enters the existing substitution arm unchanged, so the fallback
/// keeps its warning, its timing and its metric. `may_substitute` is false for a
/// screenshot request or a hard renderer pin, where there is no substitution to
/// prefer and the caller is better served by the verdict itself.
fn demote_wall_to_ladder_failure(
    js: CrwResult<FetchResult>,
    fallback: &FetchResult,
    may_substitute: bool,
) -> CrwResult<FetchResult> {
    match js {
        Ok(r)
            if may_substitute
                && r.block.is_some()
                && !detector::looks_like_generic_bot_wall(&fallback.html, fallback.truncated) =>
        {
            Err(CrwError::RendererError(
                r.block
                    .map(|b| b.reason)
                    .unwrap_or_else(|| "anti-bot wall".to_string()),
            ))
        }
        other => other,
    }
}

/// The verdict for a wall no browser tier could clear: every tier the ladder
/// ran came back with it, or the PDF gate skipped the ladder and the HTTP body
/// is that same generic wall. (A PDF with a hard-block status and any other
/// body gets `BlockOutcome::unrenderable_pdf` instead.)
///
/// The ladder tail used to express it as `Err(CrwError::HttpError(..))`, which
/// `crw-server` maps to 502. A target refusing us is not our gateway failing,
/// so the verdict now travels on the `FetchResult` and `crw_crawl::single`
/// stamps it at the shared scrape choke.
///
/// `generic_block` is load-bearing rather than cosmetic: `ScrapeData::http_error()`
/// yields to any NON-structural block, so this vendor is what routes a wall
/// served with a 4xx into the `anti_bot` branch of `routes/scrape.rs` instead of
/// its `http_error` branch.
fn unclearable_wall_verdict() -> crw_core::types::BlockOutcome {
    crw_core::types::BlockOutcome {
        vendor: "generic_block".to_string(),
        reason: "anti-bot wall that no renderer tier could clear".to_string(),
    }
}

/// Prefix of the error a cloak fetch ends with when the page's own byte budget
/// stopped it (the sidecar's `x-cloak-cut: budget`).
#[cfg_attr(not(feature = "cloak"), allow(dead_code))]
pub(crate) const CLOAK_BUDGET_CUT: &str = "cloak: page byte budget reached";

/// A cloak fetch stopped by the page's own byte budget: the customer's limit,
/// so no breaker outcome is booked for it, scoped or global. Otherwise one
/// customer's tight budget on a hard host would close cloak there for everyone.
#[cfg_attr(not(feature = "cloak"), allow(dead_code))]
fn is_cloak_budget_cut(e: &CrwError) -> bool {
    matches!(e, CrwError::RendererError(m) if m.starts_with(CLOAK_BUDGET_CUT))
}

/// Is this failure the ORIGIN's fault, for breaker-scoping purposes only?
///
/// Deliberately narrower than [`is_origin_navigation_failure`], which exists to
/// decide error ATTRIBUTION and is generous about `net::ERR_*` on purpose. The
/// breaker asks a different question: does this failure say anything about the
/// TIER's own health? Chromium reports a proxy tunnel that will not open, and a
/// box that lost its network, with the same `net::ERR_` shape as a dead origin,
/// but those are ours and must keep reaching the global window or nothing ever
/// concludes the tier is sick. `is_proxy_tunnel_error` already draws
/// this exact line for its country-retry, with the same reasoning.
///
/// `ERR_NAME_NOT_RESOLVED` stays on the origin side. A resolver brown-out would
/// produce it on every host, but so does a dead domain on one host, and the
/// customer workloads that drive this code are full of the latter. The HTTP
/// tier sees the same failure independently and reports `TargetUnreachable`, so
/// a genuine resolver fault is not invisible.
/// Did the cloak tier reject a body on CONTENT grounds rather than fail?
///
/// `cloak.rs` answers `Err` for two different things. A transport failure
/// reaching the sidecar is a genuine tier fault and must keep tripping the
/// global breaker. But a body it read and rejected, a still-challenged page or
/// the sidecar's empty fail-open, is a verdict about the page, and a customer
/// batch of dead origins produces a stream of them.
///
/// Without this split, the length floor added to `cloak.rs`'s accept arm would
/// have MOVED the dead-origin case off the `Ok`-but-thin path, which is
/// host-scoped, onto the `Err` path, which was not, and roughly 50 dead hosts
/// would take the cloak tier out globally. That is the exact class this change
/// exists to remove, so it would have been self-defeating.
fn is_cloak_content_verdict(e: &CrwError) -> bool {
    matches!(e, CrwError::RendererError(m)
        if m.starts_with("cloak: still challenged")
            || m.starts_with("cloak: empty or unusably thin body"))
}

fn is_origin_fault_for_breaker(e: &CrwError) -> bool {
    if let CrwError::RendererError(m) = e {
        let u = m.to_ascii_uppercase();
        if u.contains("ERR_TUNNEL_CONNECTION_FAILED")
            || u.contains("ERR_PROXY_CONNECTION_FAILED")
            || u.contains("ERR_NETWORK_CHANGED")
            || u.contains("ERR_INTERNET_DISCONNECTED")
        {
            return false;
        }
    }
    is_origin_navigation_failure(e)
}

/// Prefix of the `warning` set when a JS escalation failed and the HTTP body was
/// returned in its place. Public because it is BOTH the caller-facing
/// explanation and the signal `crw_crawl::single` reads to skip a second
/// escalation round that would re-run a ladder this request already exhausted.
/// A shared constant so the producer and that consumer cannot drift.
pub const JS_ESCALATION_FAILED: &str = "js_escalation_failed:";

/// The 400 a `webBotAuth` request gets when the server has no signing key.
pub const WEB_BOT_AUTH_NOT_CONFIGURED: &str =
    "webBotAuth requires a signing key configured on the server (web_bot_auth.private_key)";

/// Soft-block / soft-error status codes where the body often contains real
/// content despite the status header. Sources:
///   - UA/header-based bot filters: 401, 403, 405, 406, 409, 412. 409 is
///     Varnish's proof-of-work verdict on rcgroups.com: plain HTTP gets it
///     about 10 s in, and only a browser gets the thread (2026-11-27)
///   - Rate limits: 429
///   - Geo gates: 451
///   - Origin overload: 503
///   - "Not found" SPAs that 404 the route but render content via JS
///     hydration: 404, 410 — but only when there is something to hydrate;
///     see `soft_block_warrants_js`
///   - Origin error that still serves a usable page: 500
///
/// Firecrawl-comparison (April 2026 bench): the JS render path recovered
/// content in ~25/99 such cases that HTTP alone could not. Shared by the auto
/// and forced-JS arms of `fetch_inner`, which must agree on what counts as a
/// body worth warning about, and by the JS-attempt classifiers in
/// `classify_js_attempt` and `fetch_with_js`, so a status the HTTP tier
/// escalates on is also one a browser answer is judged blocked by.
fn is_soft_block_status(status_code: u16) -> bool {
    matches!(
        status_code,
        401 | 403 | 404 | 405 | 406 | 409 | 410 | 412 | 429 | 451 | 500 | 503
    )
}

/// Does a soft-block status justify spending the JS ladder on this body?
///
/// Split the set above by WHY each code is in it. For 401/403/405/406/409/412/429/
/// 451/503 the status itself is the wall, and a browser is a different enough
/// client to be handed a different answer — the ladder can change the outcome,
/// so it always runs. For 404/410/500 the listed reason is about the BODY
/// instead: a route that 404s and then hydrates, or an origin error that still
/// serves a usable page. A browser cannot conjure either one; it can only
/// execute what the body already carries.
///
/// So gate exactly those three on whether there is anything to execute.
/// `warrants_browser_retry` is the existing test for that: meta-refresh,
/// external script, or a non-trivial inline block. The SPA shell has one by
/// construction and keeps its ladder; a bare body has nothing to hydrate, so
/// the ladder can only rediscover the status it started from.
///
/// Measured before this gate, against bare fixtures: a 404 cost ~20s and a 500
/// ~21s, each burning two browser sessions to reach
/// `structural_failure: minimal_text on small page` — or, for the 500,
/// "chrome returned HTTP 500 (treated as blocked); lightpanda returned HTTP 500
/// (treated as blocked)" — before handing back the status the first fetch had.
///
/// The other escalation terms are deliberately left alone and still fire
/// independently, so this narrows nothing else: a 404 that IS a Cloudflare or
/// generic bot wall escalates via `is_blocked`, and `is_thin_content` /
/// `is_empty_2xx` are gated on 2xx so they never saw these codes at all.
fn soft_block_warrants_js(status_code: u16, html: &str) -> bool {
    status_is_wall(status_code)
        || (is_soft_block_status(status_code) && detector::warrants_browser_retry(html))
}

/// The soft-block codes where the status itself is the wall (see
/// `soft_block_warrants_js`): every soft-block status but 404/410/500, whose
/// reason is about the body.
pub fn status_is_wall(status_code: u16) -> bool {
    is_soft_block_status(status_code) && !matches!(status_code, 404 | 410 | 500)
}

/// Hard-block status set: egress-recoverable blocks only, NOT the softer
/// 404/405/406/410/412/451/500 shapes that often carry real bodies. Single
/// owner for the set the serial ladder derives `saw_hard_block` /
/// `site_blocked` from (previously spelled inline at each site) and the
/// impersonated hop's trigger.
fn is_hard_block_status(status_code: u16) -> bool {
    matches!(status_code, 401 | 403 | 429 | 503) || (520..=530).contains(&status_code)
}

/// A 404 or 410 that the antibot classifier does not call a block: the page
/// is not there, and that is the answer. Escalating it only renders the same
/// page in the next tier, and Camoufox, which reported every page as a 200,
/// turned a dead link into a successful scrape. Only the status gate is
/// waived: a wall, a placeholder, a failed render or a near-empty body (a JS
/// app shell some hosts serve as 404) still escalates. (The classifier's
/// structural verdict is about a thin page, which a missing page often is.)
fn is_missing_page(status_code: u16, antibot_signal: crw_extract::antibot::AntibotSignal) -> bool {
    use crw_extract::antibot::AntibotSignal;
    matches!(status_code, 404 | 410)
        && matches!(
            antibot_signal,
            AntibotSignal::None | AntibotSignal::StructuralFailure
        )
}

/// Does this URL's path name a PDF? Only the lower-cased path is read, so a
/// query string or fragment (`?download=1`, `#page=3`) neither hides nor fakes
/// the extension. A URL that does not parse is not treated as one.
pub(crate) fn url_path_is_pdf(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.path().to_ascii_lowercase().ends_with(".pdf"))
}

/// An HTTP-tier error that says the body is a document no other client can turn
/// into a page: not a web page at all (`UnsupportedContentType`: a .docx ZIP, an
/// image), or over the size cap (`ResponseTooLarge`). Single owner for the set the JS escalation arms and
/// the impersonated hop all exclude. Escalating one costs a full browser climb
/// that still fails: the ladder re-downloads the same document in a tier that
/// cannot render it. Measured over 14 days of prod: 59 oversize escalations,
/// every one a PDF, every one ending in `net::ERR_ABORTED` or empty markdown.
fn is_unrenderable_body_error(e: &CrwError) -> bool {
    matches!(
        e,
        CrwError::UnsupportedContentType(_) | CrwError::ResponseTooLarge(_)
    )
}

/// The SSRF policy refused where the fetch was going: a connect-time DNS answer,
/// a redirect hop, a browser main-frame request or a landing URL
/// (`http_only::destination_refused`, `check_landing`). No tier may retry it:
/// the next one would ask for the same destination, usually with weaker guards
/// (Camoufox has none of its own). Nothing else in the renderer returns
/// `InvalidRequest`.
/// Record an HTTP-client fetch: `Ok` as `result` (with `reason` when the body
/// failed a gate), `Err` as an error.
fn att_fetch(
    tier: &str,
    fetched: &CrwResult<FetchResult>,
    result: AttemptResult,
    reason: Option<&str>,
    started: std::time::Instant,
) {
    match fetched {
        Ok(r) => attempts::record(
            tier,
            result,
            reason,
            Some(r.status_code),
            att_text_len(&r.html),
            started,
        ),
        Err(e) => attempts::record_error(tier, e, started),
    }
}

/// Visible text length for an attempt record; computed only when a recorder is
/// open, so the scrape paths that record nothing pay nothing.
fn att_text_len(html: &str) -> Option<usize> {
    attempts::active().then(|| html_body_text_len(html))
}

fn is_policy_refusal(e: &CrwError) -> bool {
    matches!(e, CrwError::InvalidRequest(_))
}

/// Refuse a browser tier's page when the browser landed on a destination the
/// SSRF policy refuses: a public URL that redirected (HTTP, meta refresh or
/// script) into loopback, a private range or a metadata address.
///
/// Browser tiers navigate on their own, so the per-hop redirect check of the
/// HTTP tiers never sees their hops. Chrome also checks every request through
/// `Fetch.requestPaused`; Camoufox has no such surface, and whether a
/// LightPanda build emits those events is not guaranteed, so this is the check
/// every browser tier shares before its page is accepted. It sees only where
/// the page ended up, not requests made on the way.
///
/// Skipped for the requested host itself (validated before the fetch) and for
/// non-http(s) landings (`about:blank`, error pages). A landing we cannot
/// resolve fails this attempt only: the next tier still gets its own.
#[cfg(any(feature = "cdp", feature = "camoufox"))]
const LANDING_CHECK_MIN_BUDGET: Duration = Duration::from_millis(500);

#[cfg(any(feature = "cdp", feature = "camoufox"))]
pub(crate) async fn check_landing(
    requested: &str,
    landed: Option<&str>,
    deadline: &crw_core::Deadline,
) -> CrwResult<()> {
    use crw_core::url_safety::HostRejection;
    let Some(landed_url) = landed.and_then(|l| url::Url::parse(l).ok()) else {
        return Ok(());
    };
    if !matches!(landed_url.scheme(), "http" | "https") {
        return Ok(());
    }
    let host_of = |u: &url::Url| u.host_str().map(str::to_ascii_lowercase);
    if url::Url::parse(requested).ok().as_ref().and_then(host_of) == host_of(&landed_url) {
        return Ok(());
    }
    // Floor: a render may finish with its deadline already spent, and a zero
    // budget would drop a page that is fine.
    let budget = deadline.remaining().max(LANDING_CHECK_MIN_BUDGET);
    let verdict = tokio::time::timeout(
        budget,
        crw_core::url_safety::classify_safe_host_resolved(&landed_url),
    )
    .await;
    match verdict {
        Ok(Ok(())) => Ok(()),
        Ok(Err(HostRejection::Policy(reason))) => {
            tracing::warn!(
                url = %LogUrl(&requested),
                landed = %LogUrl(&landed_url.as_str()),
                reason = %reason,
                "SSRF policy refused where the browser landed",
            );
            Err(http_only::destination_refused(requested))
        }
        Ok(Err(HostRejection::Unresolved(_))) | Err(_) => Err(CrwError::RendererError(
            "could not verify where the page landed".into(),
        )),
    }
}

/// An error no other tier can turn into a page: an unrenderable body or a
/// policy refusal.
fn is_terminal_fetch_error(e: &CrwError) -> bool {
    is_unrenderable_body_error(e) || is_policy_refusal(e)
}

/// A plain-HTTP failure the Chrome-impersonating client may get past: the
/// origin turned reqwest's TLS handshake or headers away. Not a body no
/// client turns into a page, not a dead origin (`TargetUnreachable`: DNS,
/// refused, blackholed), and not a stall (`Timeout`): a slow origin is slow
/// to every client, and a second request would only re-learn that. The auto
/// arm's comment at its call site has the measurements.
fn is_fingerprint_shaped_transport_error(e: &CrwError) -> bool {
    !is_terminal_fetch_error(e)
        && !matches!(e, CrwError::TargetUnreachable(_))
        && !matches!(e, CrwError::Timeout(_))
}

/// The plain-HTTP failures the impersonated hop is tried on: the
/// fingerprint-shaped ones, plus a stall on a PDF path. A stall is excluded
/// above because the ladder could use the time, but no browser tier can fetch
/// a PDF (chrome turns the navigation into a download and aborts it), so the
/// hop costs a PDF nothing. And a PDF host may answer only a Chrome TLS
/// fingerprint and leave any other client waiting for headers after the
/// handshake: industrial.panasonic.com sent curl 0 bytes in 25 s and the
/// whole 739 KB PDF in 0.5 s to a Chrome fingerprint (2026-11-26).
fn impersonated_hop_may_recover(e: &CrwError, url: &str) -> bool {
    is_fingerprint_shaped_transport_error(e)
        || (matches!(e, CrwError::Timeout(_)) && url_path_is_pdf(url))
}

/// Did plain HTTP get a wall: a block page or a challenge, by body or by
/// header, or a hard-block status? The auto arm's trigger for the
/// impersonated hop, as one predicate for the `renderJs: false` arm, which
/// has no `needs_js` or thin-page business of its own to fold it into.
#[cfg(feature = "impersonated")]
fn plain_http_was_walled(r: &FetchResult) -> bool {
    matches!(
        r.warning.as_deref(),
        Some("cloudflare_mitigated") | Some("waf_challenge")
    ) || detector::looks_like_cloudflare_challenge(&r.html)
        || detector::looks_like_generic_bot_wall(&r.html, r.truncated)
        || is_hard_block_status(r.status_code)
}

/// Cap on the warm per-proxy fetcher caches (see
/// `cached_per_proxy_fetcher`): bound growth under arbitrary BYOP proxies,
/// where config pools are small but the space of raw proxy URLs is not.
const PROXY_CLIENT_CACHE_CAP: usize = 512;

/// Builds the use-once fetcher for one hop attempt. The argument is the
/// resolved REQUEST_PROXY raw URL, if any (None fetches direct).
#[cfg(feature = "impersonated")]
type ImpersonatedHopFactory =
    Arc<dyn Fn(Option<&crw_core::ProxyEntry>) -> CrwResult<Arc<dyn PageFetcher>> + Send + Sync>;

/// Why the impersonated hop fired; label for logs and the route-decision
/// metric. Kept as an enum (not a bool) so the Failover reason mapping cannot
/// conflate a wall with a transport failure.
#[cfg(feature = "impersonated")]
#[derive(Clone, Copy)]
enum ImpersonatedTrigger {
    /// Body/header wall on the plain HTTP response (the Amazon shape).
    Wall,
    /// The plain HTTP fetch itself failed at the transport layer
    /// (fingerprint-shaped TLS rejection).
    Transport,
}

#[cfg(feature = "impersonated")]
impl ImpersonatedTrigger {
    fn as_str(self) -> &'static str {
        match self {
            ImpersonatedTrigger::Wall => "wall",
            ImpersonatedTrigger::Transport => "transport",
        }
    }
}

/// Minimum remaining request budget for a network attempt to be worth making.
/// Below this a CDP tier cannot complete its handshake and returns a fabricated
/// `Timeout after Nms` (single-digit N) while still consuming a pool slot.
/// Guards the main ladder loop, the hedge dispatch, the breaker leak-through arm,
/// and the HTTP tier's proxy retry (`http_only`).
pub const MIN_TIER_BUDGET: Duration = Duration::from_millis(500);

/// Fresh render budget the `chrome_proxy` auto-egress recovery arm gets when it
/// fires, instead of the shared request deadline. The HTTP/LightPanda/Chrome
/// ladder routinely burns a ~15s scrape deadline down to ~2s before the arm, far
/// below what a residential connect and nav need — so gating the arm on
/// `deadline.remaining()` (any floor) kept it permanently inert on real scrapes
/// (prod-measured: remaining ~2s). The arm's fetch is dispatched with a fresh
/// `Deadline::now_plus(this)` so recovery is actually attempted; only
/// hard-blocked scrapes (which would otherwise fail) pay the extra time, and the
/// SaaS→engine fetch tolerates up to 120s (`crw-client.ts TIMEOUT_MS`). That
/// holds for a deadline chosen for the caller; under one the caller set itself
/// the arm ends with it instead (see [`chrome_proxy_arm_budget`]).
///
/// Sized from a live measurement (2026-09-08, `www.carfax.ca` behind Azure Front
/// Door): a residential Chrome render of the page takes 12.3 to 16.3 s end to
/// end, so the previous 12_000 ms let the arm finish on 2 of 11 attempts while a
/// pinned `chrome_proxy` with a larger budget cleared the wall 6 of 6 times.
/// 20 s covers the measured worst case with headroom. Only the hard-blocked
/// tail pays for it: the arm never runs on a scrape the ladder already served.
///
/// ponytail: the EFFECTIVE render budget is `min(this, nav_budget)` (cdp.rs
/// `nav_budget = self.nav_budget.min(deadline.remaining())`), which is why the
/// chrome_proxy tier is built with `chrome_nav_budget_ms.max(this)` below.
/// Raising this alone does nothing; raising `chrome_nav_budget_ms` would also
/// slow the direct chrome tier on the hot path, so the max is applied to the
/// proxy tier only.
pub(crate) const CHROME_PROXY_ARM_BUDGET_MS: u64 = 20_000;

/// Least budget worth a residential attempt under a caller's own deadline.
/// The fastest residential serves measured from this box were 1.9 to 2.7 s
/// (4 of 70, 2026-11-25), so below this the arm practically never serves and
/// is skipped instead of started.
const CHROME_PROXY_ARM_MIN: Duration = Duration::from_secs(3);

/// Budget for one post-ladder chrome_proxy arm run. A deadline chosen for the
/// caller (engine default, the SaaS's own default, crawl and batch pages) gets
/// the fresh [`CHROME_PROXY_ARM_BUDGET_MS`], as the ladder has burned it down
/// (see there). A deadline the caller set itself ([`crw_core::Deadline::is_hard`])
/// gets only what is left of it, capped at the same budget, and the arm does
/// not run when that is under [`CHROME_PROXY_ARM_MIN`]. Such a caller has
/// stopped waiting once its deadline passes, so a recovery that lands later is
/// residential bandwidth and a pool slot spent on an answer nobody reads (prod
/// 2026-11-24: 32 scrapes at `deadlineMs` 15 or 18 s answered at 33 to 38 s,
/// 22 of them failed anyway). No grace is added on top: building the response
/// after the arm already takes up to ~0.6 s (bench 2026-11-26).
fn chrome_proxy_arm_budget(deadline: &crw_core::Deadline) -> Duration {
    let full = Duration::from_millis(CHROME_PROXY_ARM_BUDGET_MS);
    if !deadline.is_hard() {
        return full;
    }
    deadline.remaining().min(full)
}

/// Budget a residential-first attempt always leaves for lightpanda/chrome to
/// run after it if chrome_proxy fails.
const RESIDENTIAL_FIRST_RESERVE: Duration = Duration::from_secs(10);

/// Most a residential-first attempt may take. Larger than the post-ladder
/// arm's [`CHROME_PROXY_ARM_BUDGET_MS`]: it runs at the start of the request,
/// on a host the ladder is known to fail, so the time is better spent there.
/// rcgroups.com's proof-of-work page took 16 to 24 s through residential exits
/// on the 2026-11-16 bench, and the 20 s arm cut most of them off. The attempt
/// raises its own nav budget through `REQUEST_NAV_BUDGET` (the tier's stays at
/// the arm's), since the effective render budget is `min(nav budget, deadline)`.
const RESIDENTIAL_FIRST_MAX_MS: u64 = 40_000;

/// Smallest request budget for which a host in `residential_hosts` tries
/// chrome_proxy FIRST: the arm's own budget plus [`RESIDENTIAL_FIRST_RESERVE`].
/// Below this the request keeps the normal order (ladder, then the post-ladder
/// arm on a fresh budget), so a short-deadline caller never loses the ladder to
/// a slow first tier.
const RESIDENTIAL_FIRST_MIN_BUDGET: Duration =
    Duration::from_millis(CHROME_PROXY_ARM_BUDGET_MS).saturating_add(RESIDENTIAL_FIRST_RESERVE);

// Concurrency permits for the chrome_proxy auto-egress recovery arm are sized to
// `config.chrome_proxy_pool_size()` at construction (see `chrome_proxy_arm_sem`) —
// falls back to `pool_size` when unset, but can be raised independently so a burst
// of hard-blocks doesn't compete with the main chrome/lightpanda tiers' pool. The
// residential chrome_proxy pool blocking-acquires a small (~pool_size) slot set; without a
// non-blocking load-shed a burst of datacenter-blocked URLs (batch/crawl) would
// queue every page on it for up to the SaaS 120s timeout, collapsing throughput
// for co-tenant traffic. The arm `try_acquire_owned`s a permit and skips recovery
// (returns the block) when none is free — best-effort recovery that never queues.

/// Concurrency permits for the cloak recovery arm — sized to the sidecar's
/// cold-solve browser cap (`CLOAK_CONCURRENCY`, default 4) so the engine sheds
/// excess with a fast clean block instead of queuing headed Turnstile solves
/// that hold the request budget. This is the historical default; the effective
/// value is `config.cloak_pool_size()`, so an operator can raise the tier's
/// box-wide throughput ceiling (it is ~0.8 pages/s at 4 permits) together with
/// the sidecar's own concurrency and memory. `pub const` so it never trips
/// `dead_code` in a lean build (referenced only under `#[cfg(feature="cloak")]`).
#[cfg(feature = "cloak")]
pub const CLOAK_SEM_PERMITS: usize = crw_core::config::CLOAK_DEFAULT_POOL_SIZE;

/// Composite renderer that tries multiple backends in order.
pub struct FallbackRenderer {
    http: Arc<dyn PageFetcher>,
    js_renderers: Vec<Arc<dyn PageFetcher>>,
    /// Global default for `render_js` when a request doesn't specify one.
    render_js_default: Option<bool>,
    /// Phase 0 (latency-qn): emit per-fetch structured timing for bench runs.
    latency_breakdown: bool,
    /// Phase 2 (latency-qn): gate chrome_proxy as a hard-block-only recovery arm
    /// (removed from the normal ladder) instead of an always-on tier.
    auto_egress_escalation: bool,
    /// Give the post-ladder cloak CF-recovery arm a fresh, decoupled budget
    /// (`CLOAK_ARM_RECOVER_BUDGET_MS`) instead of skipping it when the shared
    /// deadline is below `CLOAK_ARM_FLOOR_MS`. Unconditional field (like
    /// `auto_egress_escalation`) — inert in a lean (no-`cloak`) build since
    /// `route_to_cloak` folds to `false` there. Default off.
    cloak_recover_on_cf: bool,
    /// Let the cloak arm fire on a Cloudflare challenge the auto-egress arm
    /// uncovered, not only on one the ladder itself saw. See
    /// `RendererConfig::cloak_after_egress`. Default off; inert in a lean
    /// (no-`cloak`) build, where the flag that reads it folds to `false`.
    cloak_after_egress: bool,
    /// Every cloak entry requires the per-request allow bit. See
    /// `RendererConfig::cloak_opt_in_only`. Default off.
    cloak_opt_in_only: bool,
    /// latency-qn: conditional hedge — race lightpanda+chrome concurrently.
    chrome_hedge: bool,
    /// Headroom gate for the hedge: bounds concurrent hedges to pool_size/2 so the
    /// 2-contexts-per-request hedge can never deadlock the context pool. Acquired
    /// with `try_acquire` (no permit → serial fallback; blocking would defeat the
    /// latency win).
    hedge_sem: Arc<tokio::sync::Semaphore>,
    /// Load-shed for the chrome_proxy auto-egress recovery arm — non-blocking
    /// `try_acquire_owned` so a burst of datacenter-blocked URLs never queues on
    /// the residential pool (see [`CHROME_PROXY_ARM_BUDGET_MS`]). Sized to
    /// `pool_size` so at most a poolful of arms run and none blocks.
    chrome_proxy_arm_sem: Arc<tokio::sync::Semaphore>,
    /// Is there any tier that could actually clear an IP-reputation block —
    /// residential CDP egress, the stealth tier, or a fallback HTTP proxy?
    ///
    /// Gates the `SiteBlocked` breaker classification. Ignoring a site block in
    /// the failure window only pays off when something downstream can recover
    /// the page. Where nothing can (the common self-host build: no
    /// `chrome_proxy`, no cloak, no `CRW_HTTP_RATELIMIT_PROXY_URL`), every tier
    /// egresses from the same banned IP, so suppressing the breaker would make a
    /// permanently blocked host re-walk the whole serial ladder on every request
    /// — measured ~3-6s/page against ~0.5s once the breaker opens, i.e. a 6-12x
    /// slowdown on a crawl, buying exactly zero recall. There, the breaker keeps
    /// its brake and behaviour is unchanged.
    has_recovery_tier: bool,
    /// Per-host renderer preference learning (auto-mode only).
    preferences: Arc<HostPreferences>,
    /// Hosts the post-ladder chrome_proxy arm recently served usable content
    /// for. While a host is held, a request with at least
    /// [`RESIDENTIAL_FIRST_MIN_BUDGET`] tries chrome_proxy first instead of
    /// re-climbing a ladder the datacenter IP cannot pass. Per instance like
    /// `preferences` (prod runs one renderer per process). `EgressMemory` is
    /// reused as a plain host TTL set: TTL expiry re-probes the normal order.
    residential_hosts: crate::egress::StickySessions,
    /// Hosts where the arm, fired as a Cloudflare-challenge probe, did not get
    /// usable content. Holds the probe off for the TTL, so a CF host chrome_proxy
    /// cannot clear pays the slow residential attempt once per TTL, not per URL.
    cf_walled_hosts: crate::egress::EgressMemory,
    /// Hosts that showed a Cloudflare challenge in the last TTL. The probe only
    /// fires on a host's SECOND challenge: on traffic where hosts rarely repeat,
    /// a probe per first sighting cost +45 % p90 on the bench (2026-11-16) and
    /// never paid back, while a batch on one host pays it once from URL 2 on.
    cf_seen_hosts: crate::egress::EgressMemory,
    /// Failed residential attempts per host in the TTL window, and the time of
    /// the host's last residential success. A residential exit is scored per
    /// IP, so one failure proves little: the host is held off after
    /// `EXIT_FAILURES` (2), or `EXIT_FAILURES_AFTER_WIN` (4) when residential
    /// served it in the last window. See `note_exit_failure`, the one place
    /// the rule lives.
    exit_strikes: crate::egress::HostStrikes,
    /// Hosts that dropped out of `residential_hosts` because the remembered exit
    /// was walled or failed. The post-ladder arm skips them for the TTL.
    /// Without this a host residential serves only intermittently loops: the
    /// arm serves it (remembered), residential-first is challenged (forgotten),
    /// the next challenge probes again through a fresh exit and serves it, and
    /// each success clears the CF failure count. Measured on robu.in
    /// (2026-11-16): 8 residential attempts in 6 minutes, same success as no
    /// arm at all, twice the p50.
    residential_held_hosts: crate::egress::EgressMemory,
    /// Per-host + global circuit breakers per renderer.
    breakers: Arc<BreakerRegistry>,
    /// Per-tier configured timeouts (Duration). Used by the breaker layer
    /// for pre-flight deadline-skip and clamp detection in
    /// `AttemptContext::capture`.
    tier_timeouts: std::collections::HashMap<RendererKind, std::time::Duration>,
    /// Process-wide per-eTLD+1 rate (req/sec). `0.0` disables the interval
    /// floor; the concurrency cap below still applies. Configured via
    /// [`Self::with_host_limits`].
    requests_per_second: f64,
    /// Process-wide per-eTLD+1 in-flight cap for batch/crawl. `1` enforces strict
    /// politeness. Interactive gets `per_host_interactive_reserve` extra slots.
    per_host_max_concurrent: u32,
    /// Extra per-host in-flight slots reserved for interactive traffic (the A
    /// reserved lane). Total per-host in-flight is bounded by
    /// `per_host_max_concurrent + this`.
    per_host_interactive_reserve: u32,
    /// Anti-bot classifier policy. Drives the in-loop `classify()` call that
    /// decides whether a 200-status block page is a soft failure (escalate
    /// toward `chrome_proxy`) or a genuine success.
    antibot: crw_core::config::AntibotConfig,
    /// Active proxy rotator. Drives the HTTP fetcher pool and (with the `cdp`
    /// feature) per-request CDP `proxyServer` selection. `None` = no proxy
    /// configured → direct connections, byte-identical to prior behavior.
    proxy_rotator: Option<Arc<crw_core::ProxyRotator>>,
    /// Saved HTTP-fetcher construction inputs so a per-request proxied client
    /// can be built on demand (when `REQUEST_PROXY` is set) without re-picking.
    http_ua: String,
    /// The configured user agent, before stealth may swap in a pool UA. A
    /// signed request names one bot; it must not rotate its User-Agent.
    configured_ua: String,
    http_inject_stealth: bool,
    http_timeout_ms: u64,
    /// The `webBotAuth` signer and its own direct, manual-redirect HTTP fetcher
    /// (see [`Self::with_web_bot_auth`]). `None` = no key configured.
    web_bot_auth: Option<(
        Arc<web_bot_auth::SignedContext>,
        Arc<http_only::HttpFetcher>,
    )>,
    /// Warm per-proxy HTTP fetchers keyed by `ProxyEntry::raw()`, so repeated
    /// requests to the same proxy reuse a connection pool instead of rebuilding
    /// a client each time. Bounded — cleared past a cap to avoid unbounded
    /// growth under arbitrary BYOP proxies.
    proxy_client_cache: std::sync::Mutex<std::collections::HashMap<String, Arc<dyn PageFetcher>>>,
    /// Browser-context pool handles for graceful drain on shutdown, one per
    /// pooled CDP tier (`chrome`, `chrome_proxy`). Empty when the pool is
    /// disabled or no CDP tier is configured.
    #[cfg(feature = "cdp")]
    chrome_pools: Vec<Arc<browser_pool::BrowserContextPool<cdp_conn::CdpConnection>>>,
    /// Whether the (constructed) camoufox tier participates in the auto ladder
    /// for this instance's mode. Drives the non-pinned pool filter in
    /// `fetch_with_js`: when false, a configured camoufox renderer is reachable
    /// only by an explicit `renderer = "camoufox"` pin, never the auto chain.
    #[cfg(feature = "camoufox")]
    camoufox_in_auto: bool,
    /// Cloak Turnstile-solver recovery arm, held OUT of the normal ladder and
    /// fired only on a detected CF challenge. `None` when unconfigured. Gated so
    /// a lean build has no such field (byte-identical).
    #[cfg(feature = "cloak")]
    cloak_arm: Option<Arc<dyn PageFetcher>>,
    /// Concurrency shed for the cloak arm — sized to the sidecar's cold-solve
    /// browser cap so the engine returns a fast clean block instead of queuing
    /// headed-Chromium solves. Acquired non-blocking (`try_acquire_owned`).
    #[cfg(feature = "cloak")]
    cloak_sem: Arc<tokio::sync::Semaphore>,
    /// Chrome-impersonating HTTP tier (wreq): the auto-chain hop between the
    /// plain HTTP tier and the browser ladder, and the pin target for
    /// `renderer = "impersonated-http"`. cfg-gated like `cloak_arm` so the
    /// lean build is byte-identical. `None` when the config disables it.
    #[cfg(feature = "impersonated")]
    impersonated: Option<Arc<dyn PageFetcher>>,
    /// Warm per-proxy impersonated clients, mirroring `proxy_client_cache`
    /// (same 512 bound), used by the pin arm only (the hop builds a use-once
    /// client via `impersonated_hop_factory`): a set REQUEST_PROXY is honored
    /// by both, never bypassed. wreq reads no env proxies implicitly, so nothing
    /// implicit is wired either way.
    #[cfg(feature = "impersonated")]
    impersonated_client_cache:
        std::sync::Mutex<std::collections::HashMap<String, Arc<dyn PageFetcher>>>,
    /// Saved impersonated-tier timeout for the per-proxy cache.
    #[cfg(feature = "impersonated")]
    impersonated_timeout_ms: u64,
    /// Builds a FRESH use-once fetcher for each hop attempt: a new connection
    /// and TLS session, no pooled state carried from one walled page to the
    /// next. The preset is the same, so the fingerprint itself does not
    /// change; this is insurance against per-session reputation, after
    /// eifinger/pywaze#111 (which paired a fresh session per fallback with a
    /// floating preset). The pin arm keeps the warm pooled client: bulk
    /// deliberate use is where pooling pays. A field rather than a method so
    /// tests can inject a mock.
    #[cfg(feature = "impersonated")]
    impersonated_hop_factory: ImpersonatedHopFactory,
}

impl std::fmt::Debug for FallbackRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackRenderer")
            .field("http", &self.http.name())
            .field(
                "js_renderers",
                &self
                    .js_renderers
                    .iter()
                    .map(|r| r.name())
                    .collect::<Vec<_>>(),
            )
            .field("render_js_default", &self.render_js_default)
            .finish()
    }
}

/// How much of the request deadline the camoufox challenge poll must leave for
/// the cloak recovery arm, or `None` when that arm cannot fire after it.
///
/// The arm exists whenever a cloak endpoint is configured (it is a recovery
/// arm, not a ladder tier, so its own `include_in_auto` does not decide this),
/// and it is gated on `CLOAK_ARM_FLOOR_MS` of remaining deadline only while
/// `cloak_recover_on_cf` is off. With that flag on it fires on its own fresh
/// budget, so reserving for it would only shorten the poll for nothing.
///
/// It also only fires when an earlier tier left a Cloudflare challenge body
/// behind, and camoufox reports a challenge as an error, never as a body. So
/// the reserve pays off in exactly one shape: `mode = "auto"` (or `"chrome"`,
/// which runs camoufox after chrome the same way) with camoufox in
/// the ladder, where chrome ran first. A camoufox pin or `mode = "camoufox"`
/// runs nothing before it, the arm is unreachable, and holding time back would
/// only cut the poll short. A pin issued on a deployment that also has
/// camoufox in auto still carries the reserve; that is a per-instance ceiling
/// worth knowing, not worth plumbing.
///
/// The floor is what the arm checks AFTER this tier has returned, so the
/// reserve also covers the last poll evaluate and the awaited session
/// teardown that sit between the end of the poll and that check. The tier
/// honours the reserve only while more than the reserve remains; with less,
/// it prefers its own poll to an arm that may not fire.
#[cfg(all(feature = "camoufox", feature = "cloak"))]
fn camoufox_challenge_reserve_ms(config: &RendererConfig) -> Option<u64> {
    let cloak_configured = config
        .cloak
        .as_ref()
        .is_some_and(|c| !c.base_url.trim().is_empty());
    let camoufox_after_a_ladder = matches!(config.mode, RendererMode::Auto | RendererMode::Chrome)
        && config.camoufox_in_ladder();
    (camoufox_after_a_ladder && cloak_configured && !config.cloak_recover_on_cf)
        .then_some(crw_core::config::CLOAK_ARM_FLOOR_MS + camoufox::POLL_HANDOFF_MS)
}

impl FallbackRenderer {
    pub fn new(
        config: &RendererConfig,
        user_agent: &str,
        proxy: Option<&str>,
        stealth: &StealthConfig,
    ) -> CrwResult<Self> {
        let effective_ua = pick_ua(user_agent, stealth);
        let inject_headers = stealth.enabled && stealth.inject_headers;
        let http_timeout_ms = config.http_timeout();
        // Fail closed: a malformed single `proxy` (e.g. CLI `--proxy htp://...`)
        // is a hard error, never a silent direct connection (real-IP leak).
        if let Some(p) = proxy {
            crw_core::ProxyEntry::parse(p).map_err(CrwError::ConfigError)?;
        }
        let http_concrete = http_only::HttpFetcher::with_timeout(
            &effective_ua,
            proxy,
            inject_headers,
            std::time::Duration::from_millis(http_timeout_ms),
        );
        // Read off the CONCRETE fetcher: once coerced to `Arc<dyn PageFetcher>` the
        // proxy-availability question is no longer askable, and asking the env var
        // instead would call a malformed URL a working recovery egress.
        let http_fallback_proxy_ready = http_concrete.has_ratelimit_proxy();
        let http = Arc::new(http_concrete) as Arc<dyn PageFetcher>;

        // Chrome-impersonation HTTP tier (wreq). Constructed BEFORE the
        // mode=none early return below: it is an HTTP tier, so `mode = "none"`
        // ("no JS") keeps it; only the `impersonated.enabled = false` kill
        // switch or a feature-less build leaves it out. Build failure is a
        // hard error, never a silent fall-through to a non-impersonating
        // client (see `ImpersonatedFetcher::new`).
        #[cfg(feature = "impersonated")]
        let impersonated: Option<Arc<dyn PageFetcher>> = if config.impersonated_in_chain() {
            let tier = impersonated::ImpersonatedFetcher::new(std::time::Duration::from_millis(
                config.impersonated_timeout(),
            ))?;
            tracing::info!(
                timeout_ms = config.impersonated_timeout(),
                "impersonated-http tier enabled"
            );
            Some(Arc::new(tier) as Arc<dyn PageFetcher>)
        } else {
            None
        };

        // The hop's use-once client builder (see the field's doc).
        #[cfg(feature = "impersonated")]
        let impersonated_hop_factory: ImpersonatedHopFactory = {
            let timeout = std::time::Duration::from_millis(config.impersonated_timeout());
            Arc::new(move |proxy| {
                let fetcher = match proxy {
                    // Fail-closed like the warm path: a bad proxy URL is a hard
                    // error, never a silent direct connection.
                    Some(entry) => impersonated::ImpersonatedFetcher::with_proxy(
                        entry.raw(),
                        !entry.is_caller_supplied(),
                        timeout,
                    )?,
                    None => impersonated::ImpersonatedFetcher::new(timeout)?,
                };
                Ok(Arc::new(fetcher) as Arc<dyn PageFetcher>)
            })
        };

        // A pinned backend (Lightpanda/Chrome/Playwright) must have CDP compiled in
        // AND its matching endpoint configured. `Auto` and `None` remain functional
        // without CDP — they just won't spawn any JS renderer.
        #[cfg(not(feature = "cdp"))]
        if matches!(
            config.mode,
            RendererMode::Lightpanda | RendererMode::Chrome | RendererMode::Playwright
        ) {
            return Err(CrwError::ConfigError(format!(
                "renderer.mode = {:?} requires the 'cdp' feature, but this build was \
                 compiled without it. Rebuild with --features cdp or set mode = \"auto\"/\"none\".",
                config.mode
            )));
        }

        // Camoufox is REST, not CDP — it requires the `camoufox` feature
        // independently of `cdp`. Separate top-level guard (never nested in the
        // cdp block above) so a camoufox-less build rejects the pin cleanly.
        #[cfg(not(feature = "camoufox"))]
        if matches!(config.mode, RendererMode::Camoufox) {
            return Err(CrwError::ConfigError(
                "renderer.mode = \"camoufox\" requires the 'camoufox' feature, but this build \
                 was compiled without it. Rebuild with --features camoufox or set mode = \
                 \"auto\"/\"none\"."
                    .into(),
            ));
        }

        #[cfg(not(feature = "cloak"))]
        if matches!(config.mode, RendererMode::Cloak) {
            return Err(CrwError::ConfigError(
                "renderer.mode = \"cloak\" requires the 'cloak' feature, but this build \
                 was compiled without it. Rebuild with --features cloak or set mode = \
                 \"auto\"/\"none\"."
                    .into(),
            ));
        }

        #[allow(unused_mut)]
        let mut js_renderers: Vec<Arc<dyn PageFetcher>> = Vec::new();

        if matches!(config.mode, RendererMode::None) {
            if config.render_js_default == Some(true) {
                tracing::warn!(
                    "render_js_default=true has no effect with mode=none; \
                     requests will fall back to HTTP via http_only_fallback"
                );
            }
            return Ok(Self {
                http,
                js_renderers,
                render_js_default: config.render_js_default,
                latency_breakdown: config.latency_breakdown,
                auto_egress_escalation: config.auto_egress_escalation,
                cloak_recover_on_cf: config.cloak_recover_on_cf,
                cloak_after_egress: config.cloak_after_egress,
                cloak_opt_in_only: config.cloak_opt_in_only,
                chrome_hedge: config.chrome_hedge,
                hedge_sem: Arc::new(tokio::sync::Semaphore::new((config.pool_size / 2).max(1))),
                chrome_proxy_arm_sem: Arc::new(tokio::sync::Semaphore::new(
                    config.chrome_proxy_pool_size(),
                )),
                // `mode = none` builds no JS tier at all, so the only possible
                // recovery is the HTTP fallback proxy.
                has_recovery_tier: http_fallback_proxy_ready,
                preferences: Arc::new(HostPreferences::with_defaults()),
                residential_hosts: crate::egress::StickySessions::with_defaults(),
                cf_walled_hosts: crate::egress::EgressMemory::with_defaults(),
                cf_seen_hosts: crate::egress::EgressMemory::with_defaults(),
                exit_strikes: crate::egress::HostStrikes::with_defaults(),
                residential_held_hosts: crate::egress::EgressMemory::with_defaults(),
                breakers: Arc::new(BreakerRegistry::with_defaults()),
                tier_timeouts: tier_timeouts_from(config),
                requests_per_second: 0.0,
                per_host_max_concurrent: 1,
                per_host_interactive_reserve: 1,
                antibot: config.antibot.clone(),
                proxy_rotator: None,
                http_ua: effective_ua.clone(),
                configured_ua: user_agent.to_string(),
                http_inject_stealth: inject_headers,
                http_timeout_ms,
                web_bot_auth: None,
                proxy_client_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
                #[cfg(feature = "cdp")]
                chrome_pools: Vec::new(),
                // mode=none constructs no renderers, so camoufox is never in
                // the (empty) ladder.
                #[cfg(feature = "camoufox")]
                camoufox_in_auto: false,
                // mode=none never recovers — no cloak arm.
                #[cfg(feature = "cloak")]
                cloak_arm: None,
                #[cfg(feature = "cloak")]
                cloak_sem: Arc::new(tokio::sync::Semaphore::new(CLOAK_SEM_PERMITS)),
                #[cfg(feature = "impersonated")]
                impersonated,
                #[cfg(feature = "impersonated")]
                impersonated_client_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
                #[cfg(feature = "impersonated")]
                impersonated_timeout_ms: config.impersonated_timeout(),
                #[cfg(feature = "impersonated")]
                impersonated_hop_factory,
            });
        }

        #[cfg(feature = "cdp")]
        let mut chrome_pools: Vec<
            Arc<browser_pool::BrowserContextPool<cdp_conn::CdpConnection>>,
        > = Vec::new();

        #[cfg(feature = "cdp")]
        {
            let want = |m: RendererMode| -> bool {
                matches!(config.mode, RendererMode::Auto) || config.mode == m
            };

            if want(RendererMode::Lightpanda) {
                if let Some(lp) = &config.lightpanda {
                    js_renderers.push(Arc::new(
                        cdp::CdpRenderer::new(
                            "lightpanda",
                            &lp.ws_url,
                            config.lightpanda_timeout(),
                            config.pool_size,
                        )
                        .with_user_agent(&effective_ua)
                        .with_fast_ready(config.lightpanda_fast_ready),
                    ));
                } else if matches!(config.mode, RendererMode::Lightpanda) {
                    return Err(CrwError::ConfigError(
                        "renderer.mode = \"lightpanda\" but [renderer.lightpanda] ws_url is not \
                         configured"
                            .into(),
                    ));
                }
            }
            if want(RendererMode::Playwright) {
                if let Some(pw) = &config.playwright {
                    // Playwright is treated as a "chrome-equivalent" tier —
                    // same timeout budget, same kind of work.
                    js_renderers.push(Arc::new(
                        cdp::CdpRenderer::new(
                            "playwright",
                            &pw.ws_url,
                            config.chrome_timeout(),
                            config.pool_size,
                        )
                        .with_user_agent(&effective_ua),
                    ));
                } else if matches!(config.mode, RendererMode::Playwright) {
                    return Err(CrwError::ConfigError(
                        "renderer.mode = \"playwright\" but [renderer.playwright] ws_url is not \
                         configured"
                            .into(),
                    ));
                }
            }
            if want(RendererMode::Chrome) {
                if let Some(ch) = &config.chrome {
                    let blocklist = blocklist::Blocklist::defaults()
                        .with_stylesheets(config.chrome_intercept_stylesheets);
                    let mut renderer = cdp::CdpRenderer::new(
                        "chrome",
                        &ch.ws_url,
                        config.chrome_timeout(),
                        config.pool_size,
                    )
                    .with_user_agent(&effective_ua)
                    .with_nav_budget(config.chrome_nav_budget_ms)
                    .with_challenge_retries(
                        config
                            .chrome_challenge_max_retries
                            .unwrap_or(cdp::CHALLENGE_MAX_RETRIES),
                    )
                    .with_spa_selector_max(
                        config
                            .chrome_spa_selector_max_ms
                            .unwrap_or(cdp::SPA_SELECTOR_MAX_MS),
                    )
                    .with_fast_ready(config.chrome_fast_ready)
                    .with_interception(
                        config.chrome_intercept_resources,
                        blocklist,
                        config.chrome_host_intercept_disable.clone(),
                    );

                    renderer = maybe_with_pool(renderer, config, "chrome");
                    chrome_pools.extend(renderer.pool());
                    js_renderers.push(Arc::new(renderer));
                } else if matches!(config.mode, RendererMode::Chrome) {
                    return Err(CrwError::ConfigError(
                        "renderer.mode = \"chrome\" but [renderer.chrome] ws_url is not configured"
                            .into(),
                    ));
                }
                // Residential-proxy Chrome tier: opt-in 4th renderer. Pushed
                // after `chrome` so the existing in-request fallback loop
                // (`for renderer in renderers` in fetch_with_js) tries Chrome
                // direct first and falls through to chrome_proxy on failure.
                // Skipped when [renderer.chrome_proxy] is unset OR when
                // `ws_url` is empty (docker-compose passes empty env vars
                // even when --profile proxy is inactive).
                if let Some(cp) = config
                    .chrome_proxy
                    .as_ref()
                    .filter(|c| !c.ws_url.trim().is_empty())
                {
                    let blocklist = blocklist::Blocklist::defaults()
                        .with_stylesheets(config.chrome_intercept_stylesheets);
                    let mut renderer = cdp::CdpRenderer::new(
                        "chrome_proxy",
                        &cp.ws_url,
                        config.chrome_proxy_timeout(),
                        config.chrome_proxy_pool_size(),
                    )
                    .with_user_agent(&effective_ua)
                    .with_nav_budget(config.chrome_nav_budget_ms.max(CHROME_PROXY_ARM_BUDGET_MS))
                    .with_challenge_retries(
                        config
                            .chrome_challenge_max_retries
                            .unwrap_or(cdp::CHALLENGE_MAX_RETRIES),
                    )
                    .with_spa_selector_max(
                        config
                            .chrome_spa_selector_max_ms
                            .unwrap_or(cdp::SPA_SELECTOR_MAX_MS),
                    )
                    .with_fast_ready(config.chrome_fast_ready)
                    .with_interception(
                        config.chrome_intercept_resources,
                        blocklist,
                        config.chrome_host_intercept_disable.clone(),
                    );
                    // Wire DataImpulse base creds when configured. The renderer
                    // composes `{base_user}__cr.{country}` per request and replies
                    // to Chrome's `Fetch.authRequired` via CDP — replacing the
                    // removed gost forwarder.
                    if let (Some(u), Some(p)) = (&config.proxy_base_user, &config.proxy_base_pass) {
                        renderer = renderer
                            .with_proxy_auth_base(
                                u.clone(),
                                p.clone(),
                                config.proxy_default_country.clone(),
                            )
                            .with_proxy_username_format(config.proxy_username_format);
                    }
                    tracing::info!(
                        ws_url = %cp.ws_url,
                        proxy_auth = config.proxy_base_user.is_some(),
                        default_country = ?config.proxy_default_country,
                        "chrome_proxy tier enabled"
                    );
                    // Same browser-context pool as the chrome tier. Without it
                    // this tier takes the legacy path, and because its egress
                    // proxy comes from the container's own `--proxy-server`
                    // (not a per-request one), it never builds a browser
                    // context — so its targets land in the *default* context,
                    // which cannot be disposed and therefore cannot be reaped
                    // when a render is cancelled. Prod, 2026-07-29: chrome held
                    // 0 stray targets while chrome_proxy held 42.
                    renderer = maybe_with_pool(renderer, config, "chrome_proxy");
                    chrome_pools.extend(renderer.pool());
                    js_renderers.push(Arc::new(renderer));
                }
            }
        }

        // Camoufox REST tier — a TOP-LEVEL block, NOT nested in the cdp guard
        // above (camoufox is REST, not CDP). The renderer is constructed
        // whenever an endpoint is configured, so an explicit per-request
        // `renderer = "camoufox"` pin can always reach it. Whether it
        // participates in the *auto* (non-pinned) chain is decided at request
        // time in `fetch_with_js` via `camoufox_in_auto` — a configured
        // endpoint with `include_in_auto = false` stays out of the auto ladder.
        #[cfg(feature = "camoufox")]
        {
            if let Some(cf) = config
                .camoufox
                .as_ref()
                .filter(|c| !c.base_url.trim().is_empty())
            {
                let camoufox_tier = camoufox::CamoufoxRenderer::new(
                    "camoufox",
                    &cf.base_url,
                    &cf.api_key,
                    config.camoufox_timeout(),
                )
                .with_challenge_wait(config.camoufox_challenge_wait());
                #[cfg(feature = "cloak")]
                let camoufox_tier = match camoufox_challenge_reserve_ms(config) {
                    Some(reserve) => camoufox_tier.with_challenge_reserve(reserve),
                    None => camoufox_tier,
                };
                js_renderers.push(Arc::new(camoufox_tier) as Arc<dyn PageFetcher>);
                tracing::info!(
                    base_url = %cf.base_url,
                    include_in_auto = cf.include_in_auto,
                    "camoufox tier enabled"
                );
            } else if matches!(config.mode, RendererMode::Camoufox) {
                return Err(CrwError::ConfigError(
                    "renderer.mode = \"camoufox\" but [renderer.camoufox] base_url is not configured"
                        .into(),
                ));
            }
        }

        // Cloak Turnstile-solver recovery tier — held OUT of `js_renderers` (it
        // is a CF-challenge recovery arm, not a ladder tier). Constructed with
        // the DataImpulse base creds + default country threaded from config, so
        // it can mint per-request sticky-sessid proxy URLs itself.
        #[cfg(feature = "cloak")]
        let cloak_arm: Option<Arc<dyn PageFetcher>> = {
            if let Some(ck) = config
                .cloak
                .as_ref()
                .filter(|c| !c.base_url.trim().is_empty())
            {
                let proxy_base = config
                    .proxy_base_user
                    .clone()
                    .zip(config.proxy_base_pass.clone());
                tracing::info!(
                    base_url = %ck.base_url,
                    proxy_auth = proxy_base.is_some(),
                    "cloak recovery tier enabled"
                );
                Some(Arc::new(
                    cloak::CloakRenderer::new(
                        "cloak",
                        &ck.base_url,
                        &ck.api_key,
                        config.cloak_timeout(),
                        proxy_base,
                        config.proxy_default_country.clone(),
                        config.cloak_proxy_host.clone(),
                    )
                    .with_proxy_username_format(config.proxy_username_format),
                ) as Arc<dyn PageFetcher>)
            } else if matches!(config.mode, RendererMode::Cloak) {
                return Err(CrwError::ConfigError(
                    "renderer.mode = \"cloak\" but [renderer.cloak] base_url is not configured"
                        .into(),
                ));
            } else {
                None
            }
        };

        // Spawn the process-wide CDP telemetry sampler. Idempotent —
        // OnceLock guarantees a single task across all FallbackRenderer
        // instances. No-op on the `mode = none` early-return path above.
        #[cfg(feature = "cdp")]
        health_telemetry::spawn_once();

        if config.render_js_default == Some(true) && js_renderers.is_empty() {
            tracing::warn!(
                "render_js_default=true but no JS renderer is available; \
                 requests will fall back to HTTP via http_only_fallback"
            );
        }

        // The cloak arm is feature-gated and lives outside `js_renderers`, so its
        // presence has to be reduced to a bool here — a lean build has no such
        // binding at all.
        #[cfg(feature = "cloak")]
        let cloak_arm_present = cloak_arm.is_some();
        #[cfg(not(feature = "cloak"))]
        let cloak_arm_present = false;
        let recovery_tier_available = has_recovery_tier(
            config,
            &js_renderers,
            cloak_arm_present,
            http_fallback_proxy_ready,
        );
        Ok(Self {
            http,
            js_renderers,
            render_js_default: config.render_js_default,
            latency_breakdown: config.latency_breakdown,
            auto_egress_escalation: config.auto_egress_escalation,
            cloak_recover_on_cf: config.cloak_recover_on_cf,
            cloak_after_egress: config.cloak_after_egress,
            cloak_opt_in_only: config.cloak_opt_in_only,
            chrome_hedge: config.chrome_hedge,
            hedge_sem: Arc::new(tokio::sync::Semaphore::new((config.pool_size / 2).max(1))),
            chrome_proxy_arm_sem: Arc::new(tokio::sync::Semaphore::new(
                config.chrome_proxy_pool_size(),
            )),
            has_recovery_tier: recovery_tier_available,
            preferences: Arc::new(HostPreferences::with_defaults()),
            residential_hosts: crate::egress::StickySessions::with_defaults(),
            cf_walled_hosts: crate::egress::EgressMemory::with_defaults(),
            cf_seen_hosts: crate::egress::EgressMemory::with_defaults(),
            exit_strikes: crate::egress::HostStrikes::with_defaults(),
            residential_held_hosts: crate::egress::EgressMemory::with_defaults(),
            breakers: Arc::new(BreakerRegistry::with_defaults()),
            tier_timeouts: tier_timeouts_from(config),
            requests_per_second: 0.0,
            per_host_max_concurrent: 1,
            per_host_interactive_reserve: 1,
            antibot: config.antibot.clone(),
            proxy_rotator: None,
            http_ua: effective_ua.clone(),
            configured_ua: user_agent.to_string(),
            http_inject_stealth: inject_headers,
            http_timeout_ms,
            web_bot_auth: None,
            proxy_client_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            #[cfg(feature = "cdp")]
            chrome_pools,
            // Single source of truth for the opt-in policy: true only when
            // mode=camoufox (pinned) or mode=auto + include_in_auto. A
            // configured-but-not-opted-in endpoint stays out of the auto chain.
            #[cfg(feature = "camoufox")]
            camoufox_in_auto: config.camoufox_in_ladder(),
            #[cfg(feature = "cloak")]
            cloak_arm,
            #[cfg(feature = "cloak")]
            cloak_sem: Arc::new(tokio::sync::Semaphore::new(config.cloak_pool_size())),
            #[cfg(feature = "impersonated")]
            impersonated,
            #[cfg(feature = "impersonated")]
            impersonated_client_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            #[cfg(feature = "impersonated")]
            impersonated_timeout_ms: config.impersonated_timeout(),
            #[cfg(feature = "impersonated")]
            impersonated_hop_factory,
        })
    }

    /// Attach the config proxy rotator. Retained so scrape/crawl entry points
    /// can resolve a per-request proxy (via [`Self::pick_proxy_for_url`]) into
    /// the [`REQUEST_PROXY`] task-local; the HTTP and CDP paths then both consume
    /// that single resolved entry — no second pick. `None` is a no-op. Builder
    /// style so `new()`'s signature stays stable.
    pub fn with_proxy_rotator(
        mut self,
        rotator: Option<Arc<crw_core::ProxyRotator>>,
    ) -> CrwResult<Self> {
        self.proxy_rotator = rotator;
        Ok(self)
    }

    /// Arm `webBotAuth` signing from `[web_bot_auth]`. No key configured
    /// leaves it off. A key that does not parse or a bad `signature_agent` is
    /// a startup error, never a silently unsigned request later.
    pub fn with_web_bot_auth(
        mut self,
        cfg: &crw_core::config::WebBotAuthConfig,
    ) -> CrwResult<Self> {
        let Some(signer) =
            crw_core::web_bot_auth::Signer::from_config(cfg).map_err(CrwError::ConfigError)?
        else {
            return Ok(self);
        };
        let ctx = Arc::new(web_bot_auth::SignedContext::new(Arc::new(signer)));
        let http = http_only::HttpFetcher::signed(
            &self.configured_ua,
            std::time::Duration::from_millis(self.http_timeout_ms),
            ctx.clone(),
        )?;
        tracing::info!(
            keyid = ctx.signer().keyid(),
            signature_agent = ctx.signer().signature_agent(),
            "webBotAuth signing enabled"
        );
        self.web_bot_auth = Some((ctx, Arc::new(http)));
        Ok(self)
    }

    /// The `webBotAuth` signer, when a key is configured.
    pub fn web_bot_auth(&self) -> Option<&Arc<crw_core::web_bot_auth::Signer>> {
        self.web_bot_auth.as_ref().map(|(ctx, _)| ctx.signer())
    }

    /// The one fetch a `webBotAuth` scrape makes: the signed HTTP tier only.
    /// No other tier, no proxy, no escalation, so nothing can carry the
    /// request unsigned. Same per-host limits, attempt record and render
    /// decision the HTTP tier gets on the auto path.
    pub async fn fetch_signed(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        deadline: crw_core::Deadline,
    ) -> CrwResult<FetchResult> {
        let Some((_, http)) = &self.web_bot_auth else {
            return Err(CrwError::InvalidRequest(WEB_BOT_AUTH_NOT_CONFIGURED.into()));
        };
        let _host_permit = self.acquire_host_permit(url, deadline).await?;
        let att_t0 = std::time::Instant::now();
        let fetched = http.fetch(url, headers, None, deadline).await;
        att_fetch("http", &fetched, AttemptResult::Accepted, None, att_t0);
        let mut r = fetched?;
        stamp_http_decision(&mut r, None);
        Ok(r)
    }

    /// The per-eTLD+1 rate-limit and concurrency permit for one fetch, held by
    /// the caller for the whole fetch. `None` for a URL with no host.
    async fn acquire_host_permit(
        &self,
        url: &str,
        deadline: crw_core::Deadline,
    ) -> CrwResult<Option<crw_core::LanePermit>> {
        let host_key = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(crate::preference::normalize_host));
        let Some(key) = host_key.as_deref() else {
            return Ok(None);
        };
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(CrwError::Timeout(deadline.requested_ms()));
        }
        match tokio::time::timeout(
            remaining,
            crate::host_limiter::acquire(
                key,
                self.requests_per_second,
                self.per_host_max_concurrent as usize,
                self.per_host_interactive_reserve as usize,
            ),
        )
        .await
        {
            Ok((permit, sleep)) => {
                if !sleep.is_zero() {
                    let budget = deadline.remaining();
                    if sleep > budget {
                        return Err(CrwError::Timeout(sleep.as_millis().max(1) as u64));
                    }
                    tokio::time::sleep(sleep).await;
                }
                // Reserved per-host lane permit (interactive gets a dedicated
                // slot, batch a bounded one).
                Ok(Some(permit))
            }
            Err(_) => Err(CrwError::Timeout(deadline.requested_ms())),
        }
    }

    /// The HTTP fetcher to use for the current request. When `REQUEST_PROXY` is
    /// set (resolved once by the caller, honoring BYOP > config precedence),
    /// build a client bound to THAT exact proxy so the HTTP path egresses
    /// through the same proxy the CDP path uses. Hard-fails on a bad proxy
    /// (never a silent direct connection). When unset, use the shared
    /// (no-proxy or single-proxy) fetcher from `new()`.
    fn http_fetcher_for_request(&self) -> CrwResult<Arc<dyn PageFetcher>> {
        let Some(entry) = REQUEST_PROXY.try_with(|p| p.clone()).ok().flatten() else {
            return Ok(self.http.clone());
        };
        Self::cached_per_proxy_fetcher(&self.proxy_client_cache, &entry, || {
            Ok(Arc::new(http_only::HttpFetcher::with_proxy(
                &self.http_ua,
                entry.raw(),
                !entry.is_caller_supplied(),
                self.http_inject_stealth,
                std::time::Duration::from_millis(self.http_timeout_ms),
            )?) as Arc<dyn PageFetcher>)
        })
    }

    /// Warm per-proxy fetcher cache shared by the two HTTP-shaped tiers: reuse
    /// a client previously bound to the same `REQUEST_PROXY` entry, else build
    /// one via `build` (fail-closed) and remember it. The build runs OUTSIDE
    /// the lock; the insert re-locks, so concurrent misses may build twice and
    /// last-write-wins, which is harmless for a connection-pool cache.
    fn cached_per_proxy_fetcher(
        cache: &std::sync::Mutex<std::collections::HashMap<String, Arc<dyn PageFetcher>>>,
        entry: &crw_core::ProxyEntry,
        build: impl FnOnce() -> CrwResult<Arc<dyn PageFetcher>>,
    ) -> CrwResult<Arc<dyn PageFetcher>> {
        // Provenance is part of the key: a caller-supplied entry gets a client
        // whose resolver checks the proxy host, an operator one does not.
        let key = format!("{}{}", entry.is_caller_supplied(), entry.raw());
        if let Some(f) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
        {
            return Ok(f);
        }
        let fetcher = build()?;
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        // Bound growth under arbitrary BYOP proxies (config pools are small).
        if cache.len() >= PROXY_CLIENT_CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, fetcher.clone());
        Ok(fetcher)
    }

    /// REQUEST_PROXY-aware impersonated fetcher lookup for the PIN arm,
    /// mirroring [`Self::http_fetcher_for_request`]: shared tier when no proxy is set,
    /// warm per-proxy client built with `ImpersonatedFetcher::with_proxy`
    /// (fail-closed) when one is. When no REQUEST_PROXY is set the shared
    /// client falls back to wreq's system-proxy matcher, which reads
    /// `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` exactly as reqwest
    /// does for the plain tier. That parity is deliberate: a self-host behind
    /// a corporate proxy must not have this one tier bypass it.
    #[cfg(feature = "impersonated")]
    fn impersonated_fetcher_for_request(&self) -> CrwResult<Arc<dyn PageFetcher>> {
        // Tier-present check FIRST, before the proxy branch: a config-disabled
        // tier must stay disabled even when REQUEST_PROXY is set, or the pin
        // would build a per-proxy client and fetch past the kill switch.
        let Some(shared) = self.impersonated.as_ref() else {
            return Err(CrwError::RendererError(
                "the impersonated-http tier is not available in this build or config".into(),
            ));
        };
        let Some(entry) = REQUEST_PROXY.try_with(|p| p.clone()).ok().flatten() else {
            return Ok(shared.clone());
        };
        Self::cached_per_proxy_fetcher(&self.impersonated_client_cache, &entry, || {
            Ok(Arc::new(impersonated::ImpersonatedFetcher::with_proxy(
                entry.raw(),
                !entry.is_caller_supplied(),
                std::time::Duration::from_millis(self.impersonated_timeout_ms),
            )?) as Arc<dyn PageFetcher>)
        })
    }

    /// Did the impersonated tier come back holding a WALL? This is the pin's
    /// verdict, and the first half of the hop's.
    ///
    /// NOT `classify_js_attempt(..).acceptable`: that predicate also fails on
    /// a body under [`Self::MIN_RENDERED_TEXT_LEN`] and on the soft
    /// 404/410/500 statuses, so a pinned crawl would report every dead link as
    /// "the response carries an anti-bot block", a false verdict on the wire.
    ///
    /// Nor the full `hard_block`: that includes
    /// [`crw_extract::antibot::AntibotSignal::StructuralFailure`], which means
    /// "thin or empty body", not "a vendor said no". It fires on every PDF
    /// (this arm runs ahead of both PDF short-circuits, so `html` is empty by
    /// construction) and on any sparse page. A hard BROWSER pin does not error
    /// on those either: it returns the body with an actionable hint and errors
    /// only on a real wall. This mirrors that contract, so the two pin kinds
    /// answer the same shape the same way.
    #[cfg(feature = "impersonated")]
    fn impersonation_blocked(&self, result: &FetchResult) -> bool {
        use crw_extract::antibot::AntibotSignal;
        if matches!(
            result.warning.as_deref(),
            Some("cloudflare_mitigated") | Some("waf_challenge")
        ) {
            return true;
        }
        let class = self.classify_js_attempt(result);
        is_hard_block_status(result.status_code)
            || class.is_bot_wall
            || class.vendor_block.is_some()
            || detector::looks_like_cloudflare_challenge(&result.html)
            || (class.antibot.signal.is_blocked()
                && class.antibot.signal != AntibotSignal::StructuralFailure)
    }

    /// Accept predicate for the AUTO-CHAIN hop: may this response end the
    /// chain here, with no browser tier ever running?
    ///
    /// Stricter than [`Self::impersonation_blocked`] on purpose, and stricter
    /// than `acceptable` alone. `acceptable` was calibrated for POST-render
    /// output from a browser tier; the hop feeds it PRE-render HTML, so on its
    /// own it accepts any body with 50+ characters of visible text. A
    /// TLS-gated SPA answers the impersonated client with its real server
    /// HTML, which is a shell plus a nav and a cookie banner: comfortably past
    /// 50 characters, carrying none of the content the page is about. Today
    /// that URL reaches Chrome (the plain tier's wall triggers the ladder);
    /// accepting it here would end the chain on a shell and bill it as a
    /// success.
    ///
    /// So the hop additionally applies the auto arm's OWN JS-escalation
    /// triggers to the hop body: if `needs_js_rendering` or the
    /// thin-plus-executable-JS pair would have escalated this HTML, the hop is
    /// a miss and the ladder runs exactly as it does today. The hop can
    /// therefore only ever end a chain the ladder would also have ended.
    #[cfg(feature = "impersonated")]
    fn impersonation_accepted(&self, result: &FetchResult) -> bool {
        if self.impersonation_blocked(result) || !self.classify_js_attempt(result).acceptable {
            return false;
        }
        !detector::needs_js_rendering(&result.html)
            && !(detector::looks_like_thin_html(&result.html)
                && detector::warrants_browser_retry(&result.html))
    }

    /// `antibot::classify` behind the configured gate: the real classifier
    /// when `[renderer.antibot]` is enabled, `none()` otherwise, so callers do
    /// not each spell the conditional.
    fn antibot_result(&self, status_code: u16, html: &str) -> crw_extract::antibot::AntibotResult {
        if self.antibot.enabled {
            crw_extract::antibot::classify(Some(status_code), html)
        } else {
            crw_extract::antibot::AntibotResult::none()
        }
    }

    /// One Chrome-impersonated retry between the plain-HTTP tier and the
    /// browser ladder. The caller fires it ONLY on wall-shaped triggers
    /// (block body/headers or a hard status) or a transport error, never on
    /// SPA/thin/empty shapes, and never when `is_fingerprint_vendor_wall`
    /// says the wall needs JS. Returns the accepted result, or `None` to
    /// continue exactly as today (ladder, then today's fallbacks).
    ///
    /// `ladder_follows` says what runs when the hop does not accept: the
    /// browser ladder, for the auto arm, which holds half the budget back for
    /// it and accepts only a page no browser would improve on; or nothing,
    /// for `renderJs: false`, which hands the hop the whole budget and takes
    /// any answer that is not a wall.
    #[cfg(feature = "impersonated")]
    async fn try_impersonated_hop(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        deadline: crw_core::Deadline,
        trigger: ImpersonatedTrigger,
        ladder_follows: bool,
    ) -> CrwResult<Option<FetchResult>> {
        if self.impersonated.is_none() {
            return Ok(None);
        }
        // Budget split, mirroring the cloak-first arm's
        // `CLOAK_FIRST_LADDER_RESERVE_MS`: the hop runs BEFORE the ladder on
        // the SHARED request deadline, so without a cap a slow or futile hop
        // (a tarpitting wall host is exactly this tier's population) drains
        // the budget the browser tiers needed and turns a request that
        // succeeds today into a Timeout. That is a scrape-success debit, and
        // the success line is not negotiable. Half is the split: the hop is
        // one HTTP request against the ladder's several, so half is generous
        // to the hop and still leaves the ladder a real attempt.
        //
        // A reserve is only owed when there IS a ladder to protect. An
        // HTTP-only deployment has nothing to fall through to, so it hands
        // the hop the whole remaining budget (this is the deployment the
        // tier helps most: it gets the wall fix with zero browsers). So does
        // a `renderJs: false` request, which runs no ladder either.
        let remaining = deadline.remaining();
        if remaining < MIN_TIER_BUDGET {
            attempts::record_skip(RendererKind::ImpersonatedHttp.as_str(), "budget");
            return Ok(None);
        }
        let deadline = if self.js_renderers.is_empty() || !ladder_follows {
            deadline
        } else {
            let share = remaining / 2;
            if share < MIN_TIER_BUDGET {
                attempts::record_skip(RendererKind::ImpersonatedHttp.as_str(), "budget");
                return Ok(None);
            }
            crw_core::Deadline::now_plus(share)
        };
        // Every metric site in this function shares this label source, so a
        // typo'd literal cannot fork the series.
        let kind = RendererKind::ImpersonatedHttp;
        // Fresh, use-once client for this attempt (see the factory field's
        // doc). REQUEST_PROXY stays fail-closed through `with_proxy`.
        let proxy = REQUEST_PROXY.try_with(|p| p.clone()).ok().flatten();
        let fetcher = match (self.impersonated_hop_factory)(proxy.as_deref()) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(
                    url = %LogUrl(&url),
                    trigger = trigger.as_str(),
                    "impersonated hop skipped: {e}",
                    e = LogErr(&e),
                );
                metrics()
                    .render_route_decision_total
                    .with_label_values(&[kind.as_str(), "error"])
                    .inc();
                return Ok(None);
            }
        };
        let att_t0 = std::time::Instant::now();
        let hop = fetcher.fetch(url, headers, None, deadline).await;
        if let Err(e) = &hop {
            attempts::record_error(kind.as_str(), e, att_t0);
        }
        match hop {
            Ok(mut r) => {
                // With nothing after the hop, any answer that is not a wall
                // beats the wall plain HTTP got, a JavaScript shell included:
                // `renderJs: false` asked for exactly that.
                // A PDF has no HTML for the page predicates to read (its
                // `html` is empty), and no later tier can fetch one, so any
                // PDF that is not a block status ends the chain here.
                // Only a 2xx, or a page that is genuinely not there, replaces
                // the plain answer. A 409 or a 5xx from the hop is the origin
                // refusing this client, not a page: Varnish answers rcgroups.com
                // threads that way, and only a browser through the residential
                // arm gets the thread. A 404 or 410 the classifier does not call
                // a block is the answer itself (`is_missing_page`, the HTTP
                // tier's own rule): Shopify sends plain HTTP a 429 and the hop
                // the product's real 404, and sending that up the ladder ends in
                // a "rate limited" verdict about a page that no longer exists.
                let answered = (200..300).contains(&r.status_code)
                    || is_missing_page(
                        r.status_code,
                        self.antibot_result(r.status_code, &r.html).signal,
                    );
                let accepted = answered
                    && if crw_extract::pdf::is_document_content_type(r.content_type.as_deref()) {
                        !self.impersonation_blocked(&r)
                    } else if ladder_follows {
                        self.impersonation_accepted(&r)
                    } else {
                        !self.impersonation_blocked(&r)
                    };
                attempts::record(
                    kind.as_str(),
                    if accepted {
                        AttemptResult::Accepted
                    } else {
                        AttemptResult::Rejected
                    },
                    (!accepted).then_some("blocked"),
                    Some(r.status_code),
                    att_text_len(&r.html),
                    att_t0,
                );
                if accepted {
                    tracing::info!(
                        url = %LogUrl(&url),
                        trigger = trigger.as_str(),
                        status_code = r.status_code,
                        "impersonated hop accepted",
                    );
                    r.credit_cost = credit_for(kind);
                    r.render_decision = Some(RenderDecision::Failover {
                        chain: vec![RendererKind::Http, kind],
                        reason: match trigger {
                            // Wall-shaped trigger maps to VendorBlock, the
                            // ladder's convention for an anti-bot verdict;
                            // `counts_for_promotion()` correctly excludes it.
                            ImpersonatedTrigger::Wall => FailoverErrorKind::VendorBlock,
                            ImpersonatedTrigger::Transport => FailoverErrorKind::NetworkError,
                        },
                    });
                    metrics()
                        .render_route_decision_total
                        .with_label_values(&[kind.as_str(), "success"])
                        .inc();
                    Ok(Some(r))
                } else {
                    tracing::info!(
                        url = %LogUrl(&url),
                        trigger = trigger.as_str(),
                        status_code = r.status_code,
                        "impersonated hop still blocked; continuing to the ladder",
                    );
                    metrics()
                        .render_route_decision_total
                        .with_label_values(&[kind.as_str(), "blocked"])
                        .inc();
                    Ok(None)
                }
            }
            // The SSRF policy refused the destination: terminal, the ladder must
            // not hand it to a browser tier.
            Err(e) if is_policy_refusal(&e) => Err(e),
            Err(e) => {
                tracing::info!(
                    url = %LogUrl(&url),
                    trigger = trigger.as_str(),
                    "impersonated hop failed: {e}",
                    e = LogErr(&e),
                );
                metrics()
                    .render_route_decision_total
                    .with_label_values(&[kind.as_str(), "error"])
                    .inc();
                Ok(None)
            }
        }
    }

    /// Pick a proxy from the configured rotator for `host` (honoring the
    /// rotation strategy). `None` when no proxy is configured. Scrape/crawl
    /// entry points call this and scope the result into the [`REQUEST_PROXY`]
    /// task-local so the CDP/JS path egresses through the chosen proxy.
    pub fn pick_proxy(&self, host: Option<&str>) -> Option<Arc<crw_core::ProxyEntry>> {
        self.proxy_rotator
            .as_ref()
            .map(|r| Arc::new(r.pick(host).clone()))
    }

    /// True when a JS renderer (chrome / lightpanda / chrome_proxy) is wired in,
    /// so a `render_js` request can actually execute a page. The sitemap
    /// escalation arm uses this to skip pointless re-fetches of a challenged
    /// sitemap when no renderer could clear the wall anyway.
    pub fn js_capable(&self) -> bool {
        !self.js_renderers.is_empty() || self.auto_egress_escalation
    }

    /// Like [`Self::pick_proxy`] but derives the host key from a URL using the
    /// same normalization the HTTP fetcher and host limiter use — so the CDP
    /// `proxyServer` and the HTTP client land on the SAME sticky proxy.
    pub fn pick_proxy_for_url(&self, url: &str) -> Option<Arc<crw_core::ProxyEntry>> {
        self.proxy_rotator.as_ref()?;
        let host = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(crate::preference::normalize_host));
        self.pick_proxy(host.as_deref())
    }

    /// Drain every chrome browser-context pool. Idempotent and a no-op when
    /// the pool is disabled. Call from the server's SIGTERM handler after
    /// the HTTP server has finished serving in-flight requests.
    #[cfg(feature = "cdp")]
    pub async fn shutdown_chrome_pool(&self, drain: std::time::Duration) {
        for pool in self.chrome_pools.clone() {
            tracing::info!(
                drain_secs = drain.as_secs(),
                "draining chrome browser-context pool"
            );
            pool.shutdown(drain).await;
        }
    }

    /// No-op when the `cdp` feature is disabled — keeps caller code simple.
    #[cfg(not(feature = "cdp"))]
    pub async fn shutdown_chrome_pool(&self, _drain: std::time::Duration) {}

    /// Configure the process-wide per-host limiter (eTLD+1 keyed). Call once
    /// at startup with values from `CrawlerConfig`. Defaults: rps=0.0 (no
    /// interval floor), per-host cap=1 (strict politeness).
    pub fn with_host_limits(
        mut self,
        requests_per_second: f64,
        per_host_max_concurrent: u32,
        per_host_interactive_reserve: u32,
    ) -> Self {
        self.requests_per_second = requests_per_second;
        self.per_host_max_concurrent = per_host_max_concurrent;
        self.per_host_interactive_reserve = per_host_interactive_reserve;
        self
    }

    /// Access the host preferences cache (for admin endpoints, tests).
    pub fn preferences(&self) -> Arc<HostPreferences> {
        Arc::clone(&self.preferences)
    }

    /// Access the breaker registry (for tests).
    pub fn breakers(&self) -> Arc<BreakerRegistry> {
        Arc::clone(&self.breakers)
    }

    /// Names of the configured JS renderers in fallback order.
    /// Used for startup logs and tests — does not leak internal types.
    /// Is some tier configured that could actually clear an IP-reputation block?
    /// Exposed for the integration test that pins the self-host trade-off; see
    /// the field docs.
    pub fn has_recovery_tier(&self) -> bool {
        self.has_recovery_tier
    }

    pub fn js_renderer_names(&self) -> Vec<&str> {
        self.js_renderers.iter().map(|r| r.name()).collect()
    }

    /// Does the impersonated tier exist in THIS instance (feature + config)?
    /// The pin-validation surfaces ask this; `js_renderer_names()` cannot
    /// answer it, because the tier lives outside `js_renderers` by design.
    /// Const false in a lean build.
    pub fn has_impersonated_tier(&self) -> bool {
        #[cfg(feature = "impersonated")]
        {
            self.impersonated.is_some()
        }
        #[cfg(not(feature = "impersonated"))]
        {
            false
        }
    }

    /// The renderer names a request may pin on this instance: the JS ladder
    /// plus, when present, the impersonated HTTP tier prepended. The single
    /// vocabulary both pin-validation surfaces (crw-server `state.rs`,
    /// crw-crawl `single.rs`) check against, so their 400 messages list the
    /// real capability set uniformly instead of a special-case branch.
    pub fn available_renderer_names(&self) -> Vec<&str> {
        // No with_capacity(len + 1): the vec holds at most a handful of names,
        // and an explicit size derived from `js_renderers.len()` trips CodeQL's
        // uncontrolled-allocation query (the length is operator config, not
        // request input, but the plain push/extend needs no hint at this size).
        let mut names = Vec::new();
        if self.has_impersonated_tier() {
            names.push("impersonated-http");
        }
        names.extend(self.js_renderer_names());
        names
    }

    /// The JS tiers the auto chain may enter on its own, in construction order.
    ///
    /// Drops the two tiers a name-pin would otherwise smuggle past a gate
    /// `fetch_with_js` applies:
    ///
    /// * camoufox held out by `include_in_auto = false`: an internally chosen
    ///   escalation must not override a deliberate opt-out;
    /// * chrome_proxy under `auto_egress_escalation`, where the chain lifts it
    ///   out of the ladder and holds it as a hard-block-gated, load-shed
    ///   recovery arm. Pinning it by name skips that gate and puts a paid
    ///   residential render on every page instead of the blocked ones.
    ///
    /// This is construction order, not the per-request order: `fetch_with_js`
    /// reorders for a host the preference learner has promoted, and filters for
    /// a screenshot. Callers that need one tier should express which one they
    /// want rather than trusting position alone.
    pub fn auto_ladder_names(&self) -> Vec<&str> {
        self.js_renderers
            .iter()
            .map(|r| r.name())
            .filter(|name| *name != "chrome_proxy" || !self.auto_egress_escalation)
            .filter(|name| {
                #[cfg(feature = "camoufox")]
                {
                    *name != "camoufox" || self.camoufox_in_auto
                }
                #[cfg(not(feature = "camoufox"))]
                {
                    let _ = name;
                    true
                }
            })
            .collect()
    }

    /// Which tier a post-LightPanda escalation should aim at, or `None` when
    /// this pool has nothing above lightpanda and the escalation should be
    /// skipped rather than dispatched.
    ///
    /// chrome first, so a pool that holds it behaves exactly as the old
    /// hardcoded target did, including for a host the preference learner has
    /// promoted to chrome. Otherwise the next tier in [`Self::auto_ladder_names`],
    /// which is what makes the escalation work on a deployment that runs no
    /// Chrome sidecar instead of failing on a pin the pool cannot satisfy.
    ///
    /// playwright is never chosen: it has no `RendererKind`, so a render on it
    /// carries no breaker, no `renderDecision` and no `creditCost`. It stays
    /// reachable through the auto chain and an explicit pin, as before.
    pub fn lightpanda_escalation_target(&self) -> Option<&str> {
        let ladder = self.auto_ladder_names();
        ladder
            .iter()
            .copied()
            .find(|name| *name == "chrome")
            .or_else(|| {
                ladder
                    .iter()
                    .copied()
                    .find(|name| *name != "lightpanda" && *name != "playwright")
            })
    }

    /// Whether this instance can actually capture a screenshot: at least one
    /// constructed JS renderer speaks CDP `Page.captureScreenshot`. Both the
    /// build features (no CDP feature ⇒ no tier is constructable) and the
    /// operator config (no `ws_url` ⇒ no tier) are reflected, because
    /// `js_renderers` is only populated when both hold.
    ///
    /// Shares [`renderer_can_screenshot`] with the request-time filter in
    /// [`Self::fetch_with_js`], so `/v1/capabilities` and the runtime can never
    /// disagree about which tiers can capture.
    pub fn supports_screenshot(&self) -> bool {
        self.js_renderer_names()
            .iter()
            .any(|name| renderer_can_screenshot(name))
    }

    /// Fetch a URL with smart mode: HTTP first, then JS if needed.
    ///
    /// When `render_js` is `None` (auto-detect), the renderer also escalates to
    /// JS rendering if the HTTP response looks like an anti-bot challenge page
    /// (Cloudflare "Just a moment...", etc.). The CDP renderer has built-in
    /// challenge retry logic that waits for non-interactive JS challenges to
    /// auto-resolve.
    pub async fn fetch(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        render_js: Option<bool>,
        wait_for_ms: Option<u64>,
        requested_renderer: Option<&str>,
        deadline: crw_core::Deadline,
    ) -> CrwResult<FetchResult> {
        self.fetch_hinted(
            url,
            headers,
            render_js,
            wait_for_ms,
            requested_renderer,
            false,
            false,
            deadline,
        )
        .await
    }

    /// `fetch` plus the server-injected `force_cloak` routing hint. Kept separate
    /// so the ~dozen existing `fetch` callers (crawl, discovery, tests) stay
    /// unchanged and pass `force_cloak = false` implicitly; only the scrape path
    /// that carries a per-request verdict opts in.
    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_hinted(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        render_js: Option<bool>,
        wait_for_ms: Option<u64>,
        requested_renderer: Option<&str>,
        force_cloak: bool,
        cloak_allowed: bool,
        deadline: crw_core::Deadline,
    ) -> CrwResult<FetchResult> {
        // Phase 0 (latency-qn): time the whole fetch and emit a structured
        // breakdown event so bench runs can attribute p90 to a tier. The flag
        // is off by default, so the only cost on the hot path is one cheap
        // `Instant::now()` + a branch. The accepted tier is `rendered_with`,
        // which already distinguishes the HTTP fast-path from each JS renderer.
        if !self.latency_breakdown {
            return self
                .fetch_inner(
                    url,
                    headers,
                    render_js,
                    wait_for_ms,
                    requested_renderer,
                    force_cloak,
                    cloak_allowed,
                    deadline,
                )
                .await;
        }
        let t0 = std::time::Instant::now();
        let out = self
            .fetch_inner(
                url,
                headers,
                render_js,
                wait_for_ms,
                requested_renderer,
                force_cloak,
                cloak_allowed,
                deadline,
            )
            .await;
        let total_ms = t0.elapsed().as_millis() as u64;
        match &out {
            Ok(r) => tracing::info!(
                target: "latency_breakdown",
                url = %LogUrl(&url),
                total_ms,
                rendered_with = r.rendered_with.as_deref().unwrap_or("unknown"),
                content_len = r.html.len(),
                "scrape latency breakdown",
            ),
            Err(e) => tracing::info!(
                target: "latency_breakdown",
                url = %LogUrl(&url),
                total_ms,
                error = %LogErr(&e),
                "scrape latency breakdown (error)",
            ),
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_inner(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        render_js: Option<bool>,
        wait_for_ms: Option<u64>,
        requested_renderer: Option<&str>,
        force_cloak: bool,
        cloak_allowed: bool,
        deadline: crw_core::Deadline,
    ) -> CrwResult<FetchResult> {
        // One decision for every cloak entry below: with `cloak_opt_in_only`
        // set, a request reaches cloak only when the front end allowed it.
        // A page allowed no residential bytes cannot use it either.
        let cloak_permitted = (!self.cloak_opt_in_only || cloak_allowed)
            && current_cloak_page().and_then(|p| p.max_bytes) != Some(0);
        // Per-eTLD+1 rate-limit + concurrency cap. Held across the entire
        // fetch (including any escalation to a JS renderer) so a host that
        // rate-limits HTTP doesn't get hammered by Chrome on retry.
        let _host_permit = self.acquire_host_permit(url, deadline).await?;

        let mut effective = resolve_render_js(render_js, self.render_js_default);
        // A screenshot is captured via CDP — it can only happen on the JS/CDP
        // path. Force `render_js = Some(true)` so the `Some(false)` / auto
        // (`None`) branches below don't return an HTTP-only result that never
        // reaches `fetch_with_js` (where the capture occurs). The HTTP-only,
        // camoufox and lightpanda renderers are also filtered out downstream.
        if effective != Some(true) && page_session_required() {
            effective = Some(true);
        }
        tracing::debug!(
            url = %LogUrl(&url),
            request_render_js = ?render_js,
            default_render_js = ?self.render_js_default,
            effective_render_js = ?effective,
            requested_renderer,
            "FallbackRenderer::fetch dispatching",
        );
        // Cloak-first routing hint: for a domain the SaaS registry learned is
        // Cloudflare-managed, try the cloak Turnstile arm BEFORE the ladder with
        // the FULL deadline, so the ~39s cold solve fits in-band on request #1
        // instead of the ladder (lightpanda->chrome, which cannot clear CF)
        // burning the budget first. Reuses the recovery arm's floor+breaker+sem
        // guards verbatim; on ANY miss (floor not cleared / breaker open / no
        // permit / thin / challenge / error) it falls through to the normal
        // dispatch below, so a mis-flag can only cost time, never content (the
        // recall invariant). Screenshot requests skip it (cloak replays HTTP and
        // has no DOM to capture). `cloak_attempted` is threaded to
        // `fetch_with_js` so the post-ladder recovery arm is suppressed and one
        // page never burns two `cloak_sem` permits.
        let cloak_attempted: bool = {
            #[cfg(feature = "cloak")]
            {
                let mut attempted = false;
                // Eligible only for auto/unpinned requests that allow JS: a hard
                // renderer pin or `renderJs:false` is an explicit caller contract
                // ("no silent fallback" / "HTTP only") that cloak-first must not
                // silently break. Screenshots also skip it (cloak replays HTTP and
                // has no DOM to capture).
                let cloak_first_eligible = force_cloak
                    && cloak_permitted
                    && !page_session_required()
                    && effective != Some(false)
                    && !matches!(requested_renderer, Some(name) if name != "auto");
                if cloak_first_eligible && let Some(arm) = &self.cloak_arm {
                    let host = host_of(url);
                    let kind = RendererKind::Cloak;
                    let floor =
                        std::time::Duration::from_millis(crw_core::config::CLOAK_ARM_FLOOR_MS);
                    // Reserve budget for the ladder: cloak-first runs on the SHARED
                    // deadline, so a slow/failed solve on a mis-flagged non-CF domain
                    // would otherwise starve the ladder into a Timeout (recall
                    // regression). Fire only with room for a full solve AND the
                    // reserve, and cap the cloak call at `remaining - reserve`.
                    let reserve = std::time::Duration::from_millis(
                        crw_core::config::CLOAK_FIRST_LADDER_RESERVE_MS,
                    );
                    let budget_ok = deadline.remaining() >= floor + reserve;
                    let breaker_open =
                        budget_ok && self.breakers.host_for(&host, kind).await.is_open();
                    let permit = if budget_ok && !breaker_open {
                        self.cloak_sem.clone().try_acquire_owned().ok()
                    } else {
                        None
                    };
                    if permit.is_none() {
                        attempts::record_skip(
                            kind.as_str(),
                            if !budget_ok {
                                "budget"
                            } else if breaker_open {
                                "breakerOpen"
                            } else {
                                "noPermit"
                            },
                        );
                    }
                    if let Some(_permit) = permit {
                        attempted = true;
                        let att_t0 = std::time::Instant::now();
                        let cloak_deadline = crw_core::Deadline::now_plus(
                            deadline.remaining().saturating_sub(reserve),
                        );
                        let entry = self.pick_proxy_for_url(url);
                        let attempt = REQUEST_PROXY
                            .scope(entry, arm.fetch(url, headers, wait_for_ms, cloak_deadline))
                            .await;
                        match attempt {
                            Ok(mut r) => {
                                // `arm_ok` = the recovery arm's exact content gate;
                                // it drives the breaker outcome so a body that only
                                // the stricter ship gate rejects cannot skew the
                                // shared Cloak breaker toward open (which would
                                // suppress BOTH cloak paths for the host).
                                let arm_ok = html_body_text_len(&r.html)
                                    >= Self::MIN_RENDERED_TEXT_LEN
                                    && detector::looks_like_failed_render(&r.html).is_none()
                                    && !detector::looks_like_loading_placeholder(&r.html)
                                    && !detector::looks_like_cloudflare_challenge(&r.html)
                                    // See the recovery arms: CF alone is not the
                                    // only wall this tier can fail to clear.
                                    && !detector::looks_like_generic_bot_wall(&r.html, r.truncated)
                                    && detector::looks_like_vendor_block(&r.html).is_none();
                                // Ship only a fully-rendered body: a curl_cffi shell
                                // that passes `arm_ok` but is thin still falls
                                // through to chrome (RED-2).
                                let ship_ok = arm_ok && !detector::looks_like_thin_html(&r.html);
                                attempts::record(
                                    kind.as_str(),
                                    if ship_ok {
                                        AttemptResult::Accepted
                                    } else {
                                        AttemptResult::Rejected
                                    },
                                    (!ship_ok).then_some("armRejected"),
                                    Some(r.status_code),
                                    att_text_len(&r.html),
                                    att_t0,
                                );
                                if !host.is_empty() {
                                    // A tier that returned an HTTP response we
                                    // could inspect is not broken; the judgement
                                    // below is about the PAGE, so it belongs to
                                    // the page's host. `record_scoped_outcome`
                                    // exists for exactly this and its doc says so,
                                    // but only the leak-through arm used it: the
                                    // other call sites wrote content verdicts into
                                    // the global window, where `min_calls: 50` is
                                    // reachable by one busy domain. Measured: after
                                    // the correct SiteBlocked suppression only ~214
                                    // lightpanda outcomes reached any window in 6h,
                                    // and github.com alone contributed 38 of them,
                                    // all failures. Success still records globally,
                                    // so the ratio keeps an honest denominator.
                                    if arm_ok {
                                        self.breakers
                                            .record_outcome(&host, kind, BreakerOutcome::Success)
                                            .await;
                                    } else {
                                        self.breakers
                                            .record_scoped_outcome(
                                                &host,
                                                kind,
                                                None,
                                                Some(BreakerOutcome::RenderError),
                                            )
                                            .await;
                                    }
                                }
                                if self.latency_breakdown {
                                    tracing::info!(
                                        target: "latency_breakdown",
                                        url = %LogUrl(&url),
                                        tier = "cloak",
                                        ok = ship_ok,
                                        consumed = ship_ok,
                                        "cloak-first fired",
                                    );
                                }
                                if ship_ok {
                                    // Stamp the routing metadata + flat page credit
                                    // the recovery-arm accept path also stamps
                                    // (cloak.rs emits credit_cost:0 / decision:None).
                                    r.credit_cost = credit_for(kind);
                                    r.render_decision = Some(RenderDecision::Failover {
                                        chain: vec![kind],
                                        reason: FailoverErrorKind::Other,
                                    });
                                    return Ok(r);
                                }
                                // thin -> fall through to the ladder.
                            }
                            Err(_e) => {
                                attempts::record_error(kind.as_str(), &_e, att_t0);
                                if !host.is_empty() && !is_cloak_budget_cut(&_e) {
                                    // A body the sidecar returned and we rejected
                                    // is a page verdict, not a dead tier.
                                    let global = (!is_cloak_content_verdict(&_e))
                                        .then_some(BreakerOutcome::ConnectionError);
                                    self.breakers
                                        .record_scoped_outcome(
                                            &host,
                                            kind,
                                            global,
                                            Some(BreakerOutcome::ConnectionError),
                                        )
                                        .await;
                                }
                                if self.latency_breakdown {
                                    tracing::info!(
                                        target: "latency_breakdown",
                                        url = %LogUrl(&url),
                                        tier = "cloak",
                                        error = %LogErr(&_e),
                                        "cloak-first fired (error)",
                                    );
                                }
                                // error -> fall through to the ladder.
                            }
                        }
                    }
                }
                attempted
            }
            #[cfg(not(feature = "cloak"))]
            {
                let _ = force_cloak;
                false
            }
        };

        // Early pin arm for the impersonated HTTP tier: it must run BEFORE the
        // `match effective` dispatch so an impersonated pin works whatever
        // `renderJs` resolution says (the pin chooses a transport, not a JS
        // render), and it never reaches `fetch_with_js`'s name filter.
        // REQUEST_PROXY is honored via the warm per-proxy cache.
        //
        // The pin still runs the WALL verdict: a pinned result that carries a
        // block surfaces as an error (the hard-pin "failures must surface"
        // contract), never as a billed `userPinned` success, and the
        // route-decision metric records "blocked", not "success". It does NOT
        // run the auto-chain hop's accept gate: the pin has no ladder to fall
        // through to, so a PDF, a 404 or a thin page must come back as the
        // result it is, exactly as a hard browser pin returns its body.
        if requested_renderer == Some("impersonated-http") {
            #[cfg(feature = "impersonated")]
            {
                let kind = RendererKind::ImpersonatedHttp;
                // Counted here because this arm returns ahead of
                // `fetch_with_js`, which owns the metric for every other pin.
                metrics()
                    .user_pin_total
                    .with_label_values(&[kind.as_str()])
                    .inc();
                let fetcher = match self.impersonated_fetcher_for_request() {
                    Ok(f) => f,
                    Err(e) => {
                        metrics()
                            .render_route_decision_total
                            .with_label_values(&[kind.as_str(), "error"])
                            .inc();
                        return Err(e);
                    }
                };
                let att_t0 = std::time::Instant::now();
                let r = match fetcher.fetch(url, headers, wait_for_ms, deadline).await {
                    Ok(r) => r,
                    Err(e) => {
                        attempts::record_error(kind.as_str(), &e, att_t0);
                        metrics()
                            .render_route_decision_total
                            .with_label_values(&[kind.as_str(), "error"])
                            .inc();
                        return Err(e);
                    }
                };
                let pin_blocked = self.impersonation_blocked(&r);
                let pin_thin = !pin_blocked
                    && !crw_extract::pdf::is_document_content_type(r.content_type.as_deref())
                    && !self.classify_js_attempt(&r).acceptable;
                attempts::record(
                    kind.as_str(),
                    if pin_blocked || pin_thin {
                        AttemptResult::Rejected
                    } else {
                        AttemptResult::Accepted
                    },
                    if pin_blocked {
                        Some("blocked")
                    } else if pin_thin {
                        Some(FailoverErrorKind::PlaceholderContent.as_str())
                    } else {
                        None
                    },
                    Some(r.status_code),
                    att_text_len(&r.html),
                    att_t0,
                );
                if pin_blocked {
                    tracing::warn!(
                        url = %LogUrl(&url),
                        status_code = r.status_code,
                        "pinned impersonated-http result looks blocked; surfacing as an error",
                    );
                    metrics()
                        .render_route_decision_total
                        .with_label_values(&[kind.as_str(), "blocked"])
                        .inc();
                    return Err(CrwError::RendererError(
                        "impersonated-http: the response carries an anti-bot block \
                         (vendor wall class); the pinned tier refuses to bill it as a success"
                            .into(),
                    ));
                }
                let mut r = r;
                // Same courtesy the hard BROWSER pin extends when its single
                // tier comes back thin: the pin had no failover to run, so say
                // so instead of returning sparse markdown under `success:true`
                // with no explanation.
                if pin_thin {
                    r.warnings.push(format!(
                        "Pinned renderer '{}' returned little or no content. It executes no \
                         JavaScript, so a client-rendered page will look empty here. Retry with \
                         renderer=\"chrome\" or omit the renderer field for auto-failover.",
                        kind.as_str(),
                    ));
                }
                r.credit_cost = credit_for(kind);
                r.render_decision = Some(RenderDecision::UserPinned { renderer: kind });
                metrics()
                    .render_route_decision_total
                    .with_label_values(&[kind.as_str(), "success"])
                    .inc();
                return Ok(r);
            }
            #[cfg(not(feature = "impersonated"))]
            {
                return Err(CrwError::RendererError(
                    "renderer \"impersonated-http\" requires the 'impersonated' feature, \
                     but this build was compiled without it"
                        .into(),
                ));
            }
        }

        // A non-"auto" pinned renderer is a hard pin — failures must surface.
        let is_hard_pinned = matches!(requested_renderer, Some(name) if name != "auto");
        match effective {
            Some(false) => {
                // Plain HTTP, and when its answer is a wall, the hop the auto
                // arm makes: one more request through the Chrome-impersonating
                // client. That is still no browser, which is what
                // `renderJs: false` asks for. Without it, a site that turns
                // reqwest's handshake away answered every `renderJs: false`
                // scrape with its block (JB Hi-Fi: a 429 to reqwest, a 200 to
                // the impersonating client, every time). Unlike the auto arm,
                // this one hops on a vendor's challenge page too: auto skips
                // those because Chrome follows and clears them, but nothing
                // follows here, and Cloudflare serves JB Hi-Fi's product pages
                // with a challenge to reqwest and without one to the
                // impersonating client. A hard renderer pin asked for one
                // tier, as the other arms read it, and gets no hop.
                let att_t0 = std::time::Instant::now();
                let fetched = self
                    .http_fetcher_for_request()?
                    .fetch(url, headers, None, deadline)
                    .await;
                #[cfg(feature = "impersonated")]
                let walled = matches!(&fetched, Ok(r) if plain_http_was_walled(r));
                #[cfg(not(feature = "impersonated"))]
                let walled = false;
                att_fetch(
                    "http",
                    &fetched,
                    if walled {
                        AttemptResult::Rejected
                    } else {
                        AttemptResult::Accepted
                    },
                    walled.then_some("blocked"),
                    att_t0,
                );
                #[cfg(feature = "impersonated")]
                if !is_hard_pinned && self.impersonated.is_some() {
                    let trigger = match &fetched {
                        Ok(r) if plain_http_was_walled(r) => Some(ImpersonatedTrigger::Wall),
                        Err(e) if impersonated_hop_may_recover(e, url) => {
                            Some(ImpersonatedTrigger::Transport)
                        }
                        _ => None,
                    };
                    if let Some(trigger) = trigger
                        && let Some(hop) = self
                            .try_impersonated_hop(url, headers, deadline, trigger, false)
                            .await?
                    {
                        return Ok(hop);
                    }
                    // Still walled, or the hop failed: the plain answer
                    // stands, block and all, as before.
                }
                let mut r = fetched?;
                stamp_http_decision(&mut r, requested_renderer);
                Ok(r)
            }
            Some(true) => {
                // Fetch via HTTP first to check content type — PDFs can't be JS-rendered.
                // An HTTP-layer failure is not terminal here either: the auto arm
                // escalates on it (bench: 10/147 false "unreachable" + 5/147
                // "http_502" recover via a real Chromium navigation), and a
                // caller who explicitly asked for JS must not get LESS recall
                // than one who asked for nothing. Without this, `renderJs:true`
                // — and every screenshot request, which :1242 forces down this
                // arm — never reached the browser on an origin that rejects
                // reqwest's TLS fingerprint.
                let att_t0 = std::time::Instant::now();
                let probe = self
                    .http_fetcher_for_request()?
                    .fetch(url, headers, None, deadline)
                    .await;
                att_fetch("http", &probe, AttemptResult::Probe, None, att_t0);
                let mut http_result = match probe {
                    Ok(r) => r,
                    // `is_unrenderable_body_error` is excluded on purpose: the
                    // body is not a web page at all (a .docx ZIP, an image) or is
                    // over the size cap, which no renderer can fix. Escalating one
                    // costs a full lightpanda -> chrome -> camoufox climb (measured
                    // ~23s and a Camoufox session) and still fails, with the
                    // precise cause lost behind the ladder's generic "no usable
                    // content".
                    Err(e) if !self.js_renderers.is_empty() && !is_terminal_fetch_error(&e) => {
                        tracing::info!(
                            url = %LogUrl(&url),
                            error = %LogErr(&e),
                            "HTTP fetch failed, escalating to JS renderer",
                        );
                        return self
                            .fetch_with_js(
                                url,
                                headers,
                                wait_for_ms,
                                requested_renderer,
                                cloak_attempted,
                                cloak_permitted,
                                deadline,
                            )
                            .await
                            .map_err(|js_err| {
                                tracing::warn!(
                                    "Both HTTP and JS failed: http={e}, js={js_err}",
                                    e = LogErr(&e),
                                    js_err = LogErr(&js_err),
                                );
                                // Same attribution rule as the auto arm: a dead
                                // origin is the caller's target (422), not our
                                // renderer breaking (500).
                                match (&e, &js_err) {
                                    (CrwError::TargetUnreachable(_), js)
                                        if is_origin_navigation_failure(js) =>
                                    {
                                        e
                                    }
                                    _ => js_err,
                                }
                            });
                    }
                    Err(e) => return Err(e),
                };
                if crw_extract::pdf::is_document_content_type(http_result.content_type.as_deref()) {
                    // A PDF has no rendered DOM to capture. A screenshot request
                    // on a PDF returns the parsed document with no `screenshot`
                    // field (ponytail: honest null — PDFs genuinely can't be
                    // screenshotted; not worth a warning the PDF parse path drops).
                    stamp_http_decision(&mut http_result, requested_renderer);
                    return Ok(http_result);
                }

                if self.js_renderers.is_empty() {
                    // A screenshot needs CDP — there is no HTTP fallback that can
                    // satisfy it. Fail closed rather than return a 200 with a null
                    // screenshot the caller explicitly asked for.
                    if page_session_required() {
                        return Err(CrwError::RendererError(format!(
                            "{} but no JS renderer is available; \
                             configure a chrome/chrome_proxy tier",
                            page_session_reason()
                        )));
                    }
                    tracing::warn!(
                        url = %LogUrl(&url),
                        "JS rendering requested but no renderer available — falling back to HTTP",
                    );
                    let mut result = http_result;
                    result.rendered_with = Some("http_only_fallback".to_string());
                    result.warning = Some("JS rendering was requested but no renderer is available. Content was fetched via HTTP only.".to_string());
                    result.warnings.push(
                        "JS rendering requested but no renderer available; HTTP fallback used"
                            .into(),
                    );
                    stamp_http_decision(&mut result, requested_renderer);
                    Ok(result)
                } else {
                    // The HTTP body was already fetched above for the
                    // content-type check, so when the JS ladder fails there is a
                    // valid document sitting in hand — returning `Err` and a 504
                    // instead of that body is a straight recall loss, and the
                    // auto arm below has never done it.
                    //
                    // Unlike auto, the fallback here is ALWAYS announced. Auto
                    // can swap silently because the caller expressed no
                    // preference; a `renderJs:true` caller asked for a browser
                    // and must be able to tell they did not get one, both to
                    // debug and because the request is billed either way.
                    let is_auth_blocked =
                        soft_block_warrants_js(http_result.status_code, &http_result.html);
                    let started_at = std::time::Instant::now();
                    let js_outcome = self
                        .fetch_with_js(
                            url,
                            headers,
                            wait_for_ms,
                            requested_renderer,
                            cloak_attempted,
                            cloak_permitted,
                            deadline,
                        )
                        .await;
                    // A ladder result that is nothing but a wall must not
                    // displace a usable HTTP body. This is the preference the
                    // old error carried implicitly; see the helper.
                    let js_outcome = demote_wall_to_ladder_failure(
                        js_outcome,
                        &http_result,
                        !page_session_required() && !is_hard_pinned,
                    );
                    match js_outcome {
                        Ok(js_result) => Ok(js_result),
                        // A capture has no HTTP substitute (the caller asked for
                        // pixels), and an explicit renderer pin is a caller
                        // contract that forbids silent substitution. Both fail
                        // closed, matching the no-renderer arm directly above.
                        // The HTTP shell substitutes for a failed ladder so the
                        // caller gets content instead of nothing. But when that
                        // shell IS a wall, returning it hands back a wall as a
                        // billed success. Fail with the ladder's own error
                        // instead; a shell that is not a wall still substitutes
                        // as before.
                        //
                        // A ladder that ran into the wall does not land here:
                        // its tail answers `Ok` carrying the verdict, which the
                        // arm above passes through. An `Err` means no tier
                        // produced a body at all (a timeout, a full pool, every
                        // breaker open), so the failure is ours and keeps its
                        // 504/500, visible to 5xx alerting, not `anti_bot`.
                        Err(e)
                            if page_session_required()
                                || is_hard_pinned
                                || detector::looks_like_generic_bot_wall(
                                    &http_result.html,
                                    http_result.truncated,
                                ) =>
                        {
                            Err(e)
                        }
                        Err(e) => {
                            if is_auth_blocked {
                                tracing::error!(
                                    url = %LogUrl(&url),
                                    status_code = http_result.status_code,
                                    "JS escalation failed for soft-block status; surfacing HTTP shell with warning: {e}",
                                    e = LogErr(&e),
                                );
                            } else {
                                tracing::warn!(
                                    "JS rendering failed, falling back to HTTP result: {e}",
                                    e = LogErr(&e),
                                );
                            }
                            let warning = format!("{JS_ESCALATION_FAILED} {e}");
                            http_result.warning = Some(match http_result.warning.take() {
                                Some(prev) => format!("{warning}; {prev}"),
                                None => warning,
                            });
                            // `elapsed_ms` came from the HTTP fetch alone, so it
                            // would report a few hundred ms for a request that
                            // spent the whole deadline in the ladder.
                            http_result.elapsed_ms = http_result
                                .elapsed_ms
                                .saturating_add(started_at.elapsed().as_millis() as u64);
                            // `stamp_http_decision` below records this as a plain
                            // `http`/`success` route, which is what an operator
                            // would read as "no browser was needed". Emit the
                            // real story first so forced-JS fallbacks are
                            // separable from ordinary HTTP traffic; without it
                            // the whole failure class is invisible in metrics.
                            metrics()
                                .render_route_decision_total
                                .with_label_values(&[
                                    RendererKind::Http.as_str(),
                                    "jsLadderExhausted",
                                ])
                                .inc();
                            stamp_http_decision(&mut http_result, requested_renderer);
                            Ok(http_result)
                        }
                    }
                }
            }
            None => {
                // In auto mode, an HTTP-layer failure (TargetUnreachable, body
                // decode mid-stream, transient network) is not terminal: if a JS
                // renderer is available, escalate. An oversize or non-page body
                // is the exception (`is_unrenderable_body_error`). Many
                // sites that reject reqwest's TLS/UA fingerprint succeed via a
                // real Chromium navigation. Bench analysis: 10/147 false
                // "unreachable" + 5/147 "http_502" map to this branch.
                let att_t0 = std::time::Instant::now();
                let fetched = self
                    .http_fetcher_for_request()?
                    .fetch(url, headers, None, deadline)
                    .await;
                if let Err(e) = &fetched {
                    attempts::record_error("http", e, att_t0);
                }
                // Chrome-impersonation hop on a TRANSPORT failure
                // (fingerprint-shaped TLS rejection: the origin talks to
                // browsers, not to reqwest), BEFORE the JS escalation below.
                // When it returns None the match that follows is
                // byte-identical to the pre-hop ladder. Suppressed for
                // `UnsupportedContentType` for the same reason the escalation
                // arm excludes it: no client turns a .docx into a page.
                // `TargetUnreachable` (DNS / refused / blackholed connect) and
                // the >50MB size-cap verdict are also excluded: a Chrome TLS
                // fingerprint cannot fix either, and retrying would double the
                // connect timeout or re-download the whole oversize body under
                // a second client (possibly through a paid proxy).
                // `Timeout` is excluded for the same reason: a stalled or
                // tarpitting origin is slow to every client, so a second
                // request under a Chrome fingerprint cannot make it fast. It
                // would only spend the ladder's remaining budget re-learning
                // that the origin is slow. A PDF path is the exception, see
                // `impersonated_hop_may_recover`.
                let fetched = match fetched {
                    Err(e) if impersonated_hop_may_recover(&e, url) => {
                        #[cfg(feature = "impersonated")]
                        if let Some(r) = self
                            .try_impersonated_hop(
                                url,
                                headers,
                                deadline,
                                ImpersonatedTrigger::Transport,
                                true,
                            )
                            .await?
                        {
                            return Ok(r);
                        }
                        Err(e)
                    }
                    other => other,
                };
                let mut result = match fetched {
                    Ok(r) => r,
                    // `is_unrenderable_body_error` is excluded on purpose, for the
                    // same reason as the `renderJs:true` arm above: a body that is
                    // not a web page, or one over the size cap, is one no renderer
                    // can fix, and the climb only hides the precise cause.
                    Err(e) if !self.js_renderers.is_empty() && !is_terminal_fetch_error(&e) => {
                        tracing::info!(
                            url = %LogUrl(&url),
                            error = %LogErr(&e),
                            "HTTP fetch failed, escalating to JS renderer",
                        );
                        return self
                            .fetch_with_js(
                                url,
                                headers,
                                wait_for_ms,
                                requested_renderer,
                                cloak_attempted,
                                cloak_permitted,
                                deadline,
                            )
                            .await
                            .map_err(|js_err| {
                                tracing::warn!(
                                    "Both HTTP and JS failed: http={e}, js={js_err}",
                                    e = LogErr(&e),
                                    js_err = LogErr(&js_err),
                                );
                                // When the HTTP tier could not reach the origin AND the JS tier
                                // failed navigating to that same origin, the origin is the root
                                // cause: surface TargetUnreachable (422 — the caller handed us a
                                // dead target) instead of the JS tier's RendererError, which
                                // falls through to a 500 and reads as "our server broke".
                                //
                                // A JS failure can also be OUR fault (pool exhausted, CDP
                                // discovery failed, pinned renderer missing). Those keep their
                                // own error, or we would blame the caller for our outage.
                                match (&e, &js_err) {
                                    (CrwError::TargetUnreachable(_), js)
                                        if is_origin_navigation_failure(js) =>
                                    {
                                        e
                                    }
                                    _ => js_err,
                                }
                            });
                    }
                    Err(e) => return Err(e),
                };

                // PDFs don't need JS rendering — return immediately.
                if crw_extract::pdf::is_document_content_type(result.content_type.as_deref()) {
                    attempts::record(
                        "http",
                        AttemptResult::Accepted,
                        None,
                        Some(result.status_code),
                        None,
                        att_t0,
                    );
                    stamp_http_decision(&mut result, requested_renderer);
                    return Ok(result);
                }

                let needs_js = detector::needs_js_rendering(&result.html);
                // Either header-announced vendor challenge (`cf-mitigated` or
                // `x-amzn-waf-action`). Independent of status and body, so it
                // catches the AWS-WAF shape that carries NO body to inspect:
                // HTTP 202 + content-length 0, which every body detector misses.
                //
                // The AWS half is additionally gated on `!is_hard_pinned`. The
                // pinned path surfaces a JS failure as an error instead of falling
                // back to the HTTP body (`Err(e) if is_hard_pinned`), so letting
                // the new signal escalate a pinned request would convert today's
                // `Ok`-with-an-empty-202 into a 5xx — the same debit the
                // `!is_hard_pinned` term on `is_empty_2xx` exists to prevent, one
                // line over. `cloudflare_mitigated` keeps its pre-existing
                // behaviour untouched; this change adds no new pinned failure.
                let challenge_header_signal = match result.warning.as_deref() {
                    Some("cloudflare_mitigated") => true,
                    Some("waf_challenge") => !is_hard_pinned,
                    _ => false,
                };
                let is_generic_bot_wall =
                    detector::looks_like_generic_bot_wall(&result.html, result.truncated);
                let is_cf_challenge = detector::looks_like_cloudflare_challenge(&result.html);
                let is_blocked = challenge_header_signal || is_cf_challenge || is_generic_bot_wall;
                let is_auth_blocked = soft_block_warrants_js(result.status_code, &result.html);
                // Post-fetch thin-content trigger: HTTP returned 2xx but the
                // body has effectively no extractable text. Catches sites whose
                // SPA marker we don't recognize (no `id="root"`, no
                // `__next_data__`) yet still return a near-empty HTML shell.
                // Bench analysis showed 23/147 failures fall in this bucket
                // (seattletimes, espn, ionos, huduser, …).
                // Escalate a thin 2xx body ONLY when a browser would plausibly
                // reveal more (executable JS, or a meta-refresh redirect). A
                // script-less static doc (e.g. example.com) is already complete,
                // so a headless render just adds seconds for nothing. The
                // recognized-shell sites this bucket targets (seattletimes, espn,
                // …) all ship script bundles, so they still escalate.
                let is_2xx = (200..300).contains(&result.status_code);
                let is_thin_content = is_2xx
                    && detector::looks_like_thin_html(&result.html)
                    && detector::warrants_browser_retry(&result.html);
                // A 2xx with a literally empty body carries no content by
                // definition, and `warrants_browser_retry` structurally cannot
                // fire on it (there is no markup to find a script tag in), so the
                // thin-content path above misses it entirely and the empty
                // response is returned to the caller as a success. Observed on
                // AWS-WAF hosts that answer 202 + content-length 0.
                //
                // Narrow on purpose:
                //   * 204/205/206 legitimately carry no (full) body;
                //   * non-HTML content types (empty JSON, plain text, images,
                //     archives) gain nothing from a browser — and this matters
                //     because the HTTP tier decodes EVERY non-PDF response as
                //     HTML, so without the check they would all escalate;
                //   * a hard-pinned renderer surfaces JS failures as an error
                //     rather than falling back to the HTTP body, so escalating
                //     here would turn today's empty-but-Ok into a hard 5xx.
                //   * PDFs already returned earlier.
                let is_empty_2xx = is_2xx
                    && !is_hard_pinned
                    && !matches!(result.status_code, 204..=206)
                    && is_html_like_content_type(result.content_type.as_deref())
                    && result.html.trim().is_empty();
                // The HTTP verdict, named by the first escalation trigger that
                // fired (the order the log lines below report them in).
                let http_escalation = if is_auth_blocked {
                    Some("authBlocked")
                } else if is_blocked {
                    Some("blocked")
                } else if needs_js {
                    Some("needsJs")
                } else if is_thin_content {
                    Some("thinContent")
                } else if is_empty_2xx {
                    Some("emptyBody")
                } else {
                    None
                };
                attempts::record(
                    "http",
                    if http_escalation.is_some() {
                        AttemptResult::Rejected
                    } else {
                        AttemptResult::Accepted
                    },
                    http_escalation,
                    Some(result.status_code),
                    att_text_len(&result.html),
                    att_t0,
                );

                // Chrome-impersonation hop (feature-gated): between the plain
                // HTTP tier and the browser ladder, on WALL-shaped triggers
                // only. Tier presence is the FIRST conjunct so a config-disabled
                // tier pays none of the vendor-wall scans below. Never fires on
                // needs_js / thin / empty shapes (impersonation cannot execute
                // JS) and never when the wall is a fingerprint-vendor wall
                // (Cloudflare managed challenge, DataDome, PerimeterX, Kasada,
                // Imperva: those need JS no HTTP client can fake, so firing only
                // burns budget before the ladder). Independent of js_renderers
                // emptiness: an HTTP-only deployment gets the Amazon fix with
                // zero browsers.
                #[cfg(feature = "impersonated")]
                if self.impersonated.is_some()
                    && (is_blocked || is_hard_block_status(result.status_code))
                    // `challenge_header_signal` joins the body-derived CF
                    // check here: `cf-mitigated` / `x-amzn-waf-action` announce
                    // a vendor challenge that needs JS, and the hop's own accept
                    // gate rejects exactly those two markers, so firing on them
                    // is a round trip that is rejected by construction.
                    && !is_fingerprint_vendor_wall(
                        is_cf_challenge || challenge_header_signal,
                        detector::looks_like_vendor_block(&result.html),
                        self.antibot_result(result.status_code, &result.html).signal,
                    )
                    && let Some(r) = self
                        .try_impersonated_hop(
                            url,
                            headers,
                            deadline,
                            ImpersonatedTrigger::Wall,
                            true,
                        )
                        .await?
                {
                    return Ok(r);
                }

                // A 4xx/5xx from a URL whose path names a PDF is the origin's
                // verdict on a document, and no browser tier renders a PDF:
                // chrome aborts the navigation as a download (`net::ERR_ABORTED`),
                // and a browser result carries `content_type: None`, so the PDF
                // parser never sees one either. Measured over 14 days of prod: 164
                // such escalations, 138 of them one host's 403 on its document CDN
                // that each ran both browsers into a ~54s 504, and one of the two
                // global chrome_proxy breaker trips of that window.
                //
                // Exception: a JS challenge in front of a path that only LOOKS
                // like a PDF. academia.edu answers `/download/<id>/<name>.pdf`
                // with a Cloudflare challenge, and chrome cleared it into the
                // paper's HTML page, the one real success among those 164. So a
                // Cloudflare challenge body or a challenge header keeps the
                // ladder. The URL judged is the one the status came from, so a
                // `.pdf` link redirected to an HTML page is judged as that page.
                // A hard pin keeps its own contract and is left untouched.
                let is_document_verdict = !is_hard_pinned
                    && result.status_code >= 400
                    && url_path_is_pdf(result.final_url.as_deref().unwrap_or(url))
                    && !is_cf_challenge
                    && !challenge_header_signal;
                let would_escalate =
                    needs_js || is_blocked || is_auth_blocked || is_thin_content || is_empty_2xx;
                if is_document_verdict && would_escalate && !self.js_renderers.is_empty() {
                    tracing::info!(
                        url = %LogUrl(&url),
                        status_code = result.status_code,
                        "HTTP {} on a PDF URL, returning it without JS escalation",
                        result.status_code,
                    );
                    // Skipping the ladder must not change what the caller is
                    // charged. A hard-block status (in practice 401, 403, 429
                    // or 503; a 52x seldom escalates, and `scrape_url` answers
                    // 520 to 527 as an unreachable origin whatever this sets)
                    // used to send this request up the whole ladder, where no
                    // browser could render the PDF; in prod it ended as a
                    // refunded 504 when the deadline ran out (hyatt's 403s,
                    // measured), which nothing in the code guaranteed. So it is
                    // still answered as a failure, refunded on every surface.
                    //
                    // Its verdict says only what is known: the origin's status
                    // on a PDF URL. Keyed on the status, not on body phrases, so
                    // an Akamai "Your browser did something unexpected" page, an
                    // expired presigned link and a login page all qualify; `/v1`
                    // answers them as `http_error` with the body, as main did.
                    // A body that IS the generic wall the ladder tail condemns
                    // gets the tail's own verdict, under any 4xx/5xx status, as
                    // it did when the ladder ran. Anything else (a site's 404 or
                    // 410 page, a 500) is returned exactly as main returns it.
                    if is_generic_bot_wall {
                        result.block = Some(unclearable_wall_verdict());
                    } else if is_hard_block_status(result.status_code) {
                        result.block = Some(crw_core::types::BlockOutcome::unrenderable_pdf(
                            result.status_code,
                        ));
                    }
                }

                if !self.js_renderers.is_empty() && !is_document_verdict && would_escalate {
                    if is_auth_blocked {
                        tracing::info!(
                            url = %LogUrl(&url),
                            status_code = result.status_code,
                            "HTTP {} received, escalating to JS renderer",
                            result.status_code,
                        );
                    } else if is_blocked {
                        tracing::info!(
                            url = %LogUrl(&url),
                            "Anti-bot challenge detected in HTTP response, escalating to JS renderer",
                        );
                        if is_generic_bot_wall {
                            tracing::info!(
                                url = %LogUrl(&url),
                                "Generic anti-bot interstitial detected, escalating to JS renderer",
                            );
                        }
                    } else if needs_js {
                        tracing::info!(
                            url = %LogUrl(&url),
                            "SPA shell detected, retrying with JS renderer",
                        );
                    } else {
                        tracing::info!(
                            url = %LogUrl(&url),
                            html_len = result.html.len(),
                            "HTTP 2xx but body is thin, escalating to JS renderer",
                        );
                    }
                    let js_outcome = self
                        .fetch_with_js(
                            url,
                            headers,
                            wait_for_ms,
                            requested_renderer,
                            cloak_attempted,
                            cloak_permitted,
                            deadline,
                        )
                        .await;
                    // Same preference as the sibling arm above.
                    let js_outcome =
                        demote_wall_to_ladder_failure(js_outcome, &result, !is_hard_pinned);
                    match js_outcome {
                        Ok(js_result) => Ok(js_result),
                        Err(e)
                            if is_hard_pinned
                                || detector::looks_like_generic_bot_wall(
                                    &result.html,
                                    result.truncated,
                                ) =>
                        {
                            // Pinned: the caller's contract forbids substitution.
                            // Wall: see the sibling arm. The shell is not a
                            // fallback, and an `Err` here is our own failure,
                            // not the ladder's verdict on the wall.
                            Err(e)
                        }
                        Err(e) => {
                            // For `is_auth_blocked` (4xx/5xx soft-block status codes), the
                            // HTTP body is almost certainly an error shell — falling back
                            // to it silently misleads the caller. For `needs_js` /
                            // `is_blocked` / `is_thin_content`, the HTTP body still has
                            // *some* useful content, so the fallback itself stays silent
                            // and only the log level differs.
                            //
                            // The warning tag does NOT differ. `JS_ESCALATION_FAILED` is
                            // how `crw_crawl::single` learns the ladder is spent
                            // (`js_ladder_exhausted`); tagging only the soft-block arm let
                            // a body-detected block on a plain 200 — the canonical
                            // Turnstile-over-200 shape — re-run the ENTIRE ladder against
                            // a site that had just failed it, doubling the wall clock for
                            // a result that cannot differ. The sibling `render_js:true`
                            // arm above has always tagged unconditionally; this matches it.
                            if is_auth_blocked {
                                tracing::error!(
                                    url = %LogUrl(&url),
                                    status_code = result.status_code,
                                    "JS escalation failed for soft-block status; surfacing HTTP shell with warning: {e}",
                                    e = LogErr(&e),
                                );
                            } else {
                                tracing::warn!(
                                    "JS rendering failed, falling back to HTTP result: {e}",
                                    e = LogErr(&e),
                                );
                            }
                            let warning = format!("{JS_ESCALATION_FAILED} {e}");
                            result.warning = Some(match result.warning.take() {
                                Some(prev) => format!("{warning}; {prev}"),
                                None => warning,
                            });
                            stamp_http_decision(&mut result, requested_renderer);
                            Ok(result)
                        }
                    }
                } else {
                    stamp_http_decision(&mut result, requested_renderer);
                    Ok(result)
                }
            }
        }
    }

    /// Minimum body text length for a JS-rendered result to be considered
    /// successful. If the rendered page has less visible text than this, the
    /// next renderer in the chain is tried.
    const MIN_RENDERED_TEXT_LEN: usize = 50;

    /// Whether a kept result is content, by the strictest of the recovery
    /// arms' verdicts (the cloak arm's: no wall, no challenge, no failed or
    /// placeholder render, enough text).
    fn keeper_is_content(r: &FetchResult) -> bool {
        html_body_text_len(&r.html) >= Self::MIN_RENDERED_TEXT_LEN
            && detector::looks_like_failed_render(&r.html).is_none()
            && !detector::looks_like_loading_placeholder(&r.html)
            && !detector::looks_like_cloudflare_challenge(&r.html)
            && !detector::looks_like_generic_bot_wall(&r.html, r.truncated)
            && detector::looks_like_vendor_block(&r.html).is_none()
    }

    /// Best-result-wins between a recovery arm's content-OK result and what
    /// the ladder kept. The larger HTML wins only between two pages of content:
    /// a kept wall or challenge loses to any content. Comparing sizes alone
    /// threw away cleared pages smaller than the Cloudflare interstitial they
    /// replaced (zmenu: about 30 KB of menu against a script-heavy challenge),
    /// after the residential bytes to clear them were spent.
    fn arm_result_replaces_keeper(
        r_ok: bool,
        r: &FetchResult,
        keeper: Option<&FetchResult>,
    ) -> bool {
        r_ok && keeper
            .is_none_or(|prev| !Self::keeper_is_content(prev) || r.html.len() > prev.html.len())
    }

    /// Pure classification of a JS-renderer result: the accept-gate + thin/block
    /// signals, NO side-effects. Shared by the serial escalation loop and the
    /// conditional hedge so both apply the identical accept criteria (the red
    /// line: hedge must be provably ≡ serial on success/recall).
    /// Record a JS-tier body: accepted, or rejected with its failover reason.
    /// `lost` = it passed the gate but another hedge leg was served.
    /// Classifies only when a recorder is open.
    fn att_js_body(&self, tier: &str, r: &FetchResult, lost: bool, ms: u64) {
        if !attempts::active() {
            return;
        }
        let c = self.classify_js_attempt(r);
        let (result, reason) = if c.acceptable {
            (AttemptResult::Accepted, lost.then_some("hedgeLost"))
        } else {
            (AttemptResult::Rejected, Some(c.rejection().as_str()))
        };
        attempts::record_ms(
            tier,
            result,
            reason,
            Some(r.status_code),
            Some(c.text_len),
            ms,
        );
    }

    fn classify_js_attempt(&self, result: &FetchResult) -> JsAttemptClass {
        let text_len = html_body_text_len(&result.html);
        let is_placeholder = detector::looks_like_loading_placeholder(&result.html);
        let failed_render = detector::looks_like_failed_render(&result.html);
        let is_bot_wall = detector::looks_like_generic_bot_wall(&result.html, result.truncated);
        let vendor_block = detector::looks_like_vendor_block(&result.html);
        // Size-independent Cloudflare interstitial check: modern managed
        // challenges are 100-300KB with the challenge marker deep in the body,
        // which the size-capped `vendor_block`/`bot_wall`/`antibot` detectors all
        // miss. Without this a CF challenge slips through as "thin" (not a hard
        // block), so the chrome_proxy egress-recovery arm never fires.
        let cf_challenge = detector::looks_like_cloudflare_challenge(&result.html);
        let is_status_blocked = is_soft_block_status(result.status_code);
        let antibot = self.antibot_result(result.status_code, &result.html);
        let antibot_blocked = self.antibot.escalate_in_failover && antibot.signal.is_blocked();
        // Egress-recoverable hard-block subset (drives the gated chrome_proxy arm).
        let hard_block = is_hard_block_status(result.status_code)
            || is_bot_wall
            || vendor_block.is_some()
            || cf_challenge
            || antibot.signal.is_blocked();
        let acceptable = text_len >= Self::MIN_RENDERED_TEXT_LEN
            && !is_placeholder
            && failed_render.is_none()
            && !is_bot_wall
            && vendor_block.is_none()
            && !cf_challenge
            && (is_missing_page(result.status_code, antibot.signal)
                || (!is_status_blocked && !antibot_blocked));
        let unrecoverable_wall =
            is_fingerprint_vendor_wall(cf_challenge, vendor_block, antibot.signal);
        let non_cf_wall = is_non_cf_vendor_wall(vendor_block, antibot.signal);
        JsAttemptClass {
            text_len,
            is_placeholder,
            failed_render,
            is_bot_wall,
            vendor_block,
            is_status_blocked,
            antibot,
            antibot_blocked,
            hard_block,
            unrecoverable_wall,
            non_cf_wall,
            acceptable,
        }
    }

    /// The chrome_proxy arm's body gate (minus the Cloudflare check, which the
    /// arm keeps separately because the cloak route reads it): enough text and
    /// no failed-render, placeholder, bot-wall or vendor-block shape.
    fn residential_body_ok(r: &FetchResult) -> bool {
        html_body_text_len(&r.html) >= Self::MIN_RENDERED_TEXT_LEN
            && detector::looks_like_failed_render(&r.html).is_none()
            && !detector::looks_like_loading_placeholder(&r.html)
            && !detector::looks_like_generic_bot_wall(&r.html, r.truncated)
            && detector::looks_like_vendor_block(&r.html).is_none()
    }

    /// Whether a residential body is itself a wall (challenge, bot wall, vendor
    /// block, a bare 403). Narrower than
    /// `!residential_body_ok`: a thin 404 or a failed render says the URL is
    /// bad, not that the exit lost the host, and must not hold the host.
    /// Same wall verdict the ladder reads (`classify_js_attempt`), plus the
    /// Cloudflare and placeholder shapes it scores separately.
    fn residential_body_walled(&self, r: &FetchResult) -> bool {
        let c = self.classify_js_attempt(r);
        // The body half of `hard_block`, without its status half (antibot is
        // read at 200 for that reason): a 404 or a 500 alone is the URL, not
        // the host. A structural failure (thin or broken page) is the URL too,
        // and a rate limit is transient (see `ladder_failure_persists`).
        use crw_extract::antibot::AntibotSignal;
        c.is_bot_wall
            || c.vendor_block.is_some()
            || c.unrecoverable_wall
            || detector::looks_like_cloudflare_challenge(&r.html)
            // A bare 403 is a wall even with no phrase to match; one that
            // carries the page passes the body gate. 429/503/52x are transient
            // and 401 belongs to the URL, as in `ladder_failure_persists`.
            || (r.status_code == 403 && !Self::residential_body_ok(r))
            || !matches!(
                self.antibot_result(200, &r.html).signal,
                AntibotSignal::None | AntibotSignal::StructuralFailure | AntibotSignal::RateLimited
            )
    }

    /// Whether the ladder's failure is worth sending later URLs on the host to
    /// chrome_proxy first. The ladder failed and the residential tier served
    /// the page, which is itself the signal (a wall, a challenge stuck on its
    /// placeholder like rcgroups.com's proof-of-work, a connection our IP is
    /// refused). The exception is a 429, 503 or 52x keeper with no named wall:
    /// often
    /// transient, and pinning a whole domain to the slow metered tier for the
    /// TTL on one would cost every later URL its fast path.
    fn ladder_failure_persists(&self, keeper: Option<&FetchResult>) -> bool {
        keeper.is_none_or(|t| {
            let c = self.classify_js_attempt(t);
            !matches!(t.status_code, 429 | 503 | 520..=530)
                || c.is_bot_wall
                || c.vendor_block.is_some()
                || c.unrecoverable_wall
        })
    }

    /// A residential attempt that failed for the exit's own reasons. The one
    /// place the hold rule lives: a host is held off after `EXIT_FAILURES` (2)
    /// failures in the window, or `EXIT_FAILURES_AFTER_WIN` (4) when
    /// residential served it in the last window (it wins often enough that one
    /// bad exit must not cost it the arm). Returns the strike count and
    /// whether the host is now held. A hold also drops the remembered exit so
    /// residential-first stops firing on it; each caller applies the hold it
    /// already owns (`residential_held_hosts`, or the CF claim).
    async fn note_exit_failure(&self, host: &str) -> (u32, bool) {
        let limit = self.exit_strikes.limit(host).await;
        let strikes = self.exit_strikes.strike(host).await;
        let held = strikes >= limit;
        if held {
            self.residential_hosts.forget(host).await;
        }
        (strikes, held)
    }

    /// A Cloudflare probe that did not serve the page. Until the host is held
    /// the claim is released, so its next challenge probes again through a
    /// fresh exit; once held the claim stays for the TTL.
    async fn note_cf_probe_failure(&self, host: &str) {
        if !self.note_exit_failure(host).await.1 {
            self.cf_walled_hosts.forget(host).await;
        }
    }

    /// Conditional hedge: race lightpanda + chrome CONCURRENTLY (chrome's render
    /// clock starts immediately instead of after lightpanda fails) and take the
    /// best result by tier priority. Returns `None` if a breaker was open or the
    /// budget drained while waiting for a permit (caller falls back to serial),
    /// and `BothErrored` when both legs failed. Success/recall ≡ serial:
    ///   * Rule A: among gate-passing results, lightpanda wins (serial accepts
    ///     lightpanda when it passes, never seeing chrome); a faster-arriving
    ///     chrome only wins if lightpanda is NOT acceptable.
    ///   * Rule B: if neither passes, return the richest-HTML thin (== serial's
    ///     thin stitch).
    ///   * Rule C: record breaker/preference side-effects only for tiers that
    ///     actually COMPLETED (the cancelled loser — dropped on the other's
    ///     accept — records nothing); its in-flight render is reaped by the
    ///     PoolGuard Drop reaper.
    #[allow(clippy::too_many_arguments)] // url/headers/wait/deadline/host mirror fetch_with_js
    async fn try_hedge(
        &self,
        lp: &Arc<dyn PageFetcher>,
        chrome: &Arc<dyn PageFetcher>,
        url: &str,
        headers: &HashMap<String, String>,
        wait_for_ms: Option<u64>,
        deadline: crw_core::Deadline,
        host: &str,
    ) -> CrwResult<Option<HedgeOutcome>> {
        // Breaker gates (mirror serial). If either tier's breaker is open, bail to
        // serial so its skip/leak-through handling applies.
        let (lp_permit, lp_guard) = self
            .breakers
            .acquire_with_guard(host, RendererKind::Lightpanda)
            .await;
        if lp_permit == Permit::Rejected {
            drop(lp_guard);
            return Ok(None);
        }
        let (ch_permit, ch_guard) = self
            .breakers
            .acquire_with_guard(host, RendererKind::Chrome)
            .await;
        if ch_permit == Permit::Rejected {
            drop(lp_guard);
            drop(ch_guard);
            return Ok(None);
        }
        // Both `acquire_with_guard` calls above await, so the budget may have drained
        // since the caller's floor check. Re-check before dispatching, or the floor is
        // only advisory here. Bail to the serial loop, which applies its own floor and
        // records the skip.
        if deadline.remaining() < MIN_TIER_BUDGET {
            drop(lp_guard);
            drop(ch_guard);
            return Ok(None);
        }

        let mut lp_guard = Some(lp_guard);
        let mut ch_guard = Some(ch_guard);

        // Race both on the CURRENT task (select!, not spawn) so REQUEST_PROXY /
        // REQUEST_COUNTRY task-locals propagate into each fetch.
        let lp_fut = lp.fetch(url, headers, wait_for_ms, deadline);
        let chrome_fut = chrome.fetch(url, headers, wait_for_ms, deadline);
        tokio::pin!(lp_fut, chrome_fut);
        let (mut lp_done, mut ch_done) = (false, false);
        let mut lp_res: Option<CrwResult<FetchResult>> = None;
        let mut ch_res: Option<CrwResult<FetchResult>> = None;
        // Each leg is timed to its own completion; both start on the first poll.
        let hedge_t0 = std::time::Instant::now();
        let (mut lp_ms, mut ch_ms) = (0u64, 0u64);
        while !(lp_done && ch_done) {
            tokio::select! {
                biased;
                r = &mut lp_fut, if !lp_done => {
                    lp_done = true;
                    lp_ms = hedge_t0.elapsed().as_millis() as u64;
                    let accept = matches!(&r, Ok(res) if self.classify_js_attempt(res).acceptable);
                    lp_res = Some(r);
                    // Rule A: lightpanda authoritative — accept now, drop chrome.
                    if accept {
                        break;
                    }
                }
                r = &mut chrome_fut, if !ch_done => {
                    ch_done = true;
                    ch_ms = hedge_t0.elapsed().as_millis() as u64;
                    let ch_accept = matches!(&r, Ok(res) if self.classify_js_attempt(res).acceptable);
                    ch_res = Some(r);
                    // chrome may finish first; only accept it early once lightpanda
                    // is known NOT acceptable (else wait for lightpanda — Rule A).
                    if lp_done {
                        let lp_accept = matches!(&lp_res, Some(Ok(res)) if self.classify_js_attempt(res).acceptable);
                        if !lp_accept && ch_accept {
                            break;
                        }
                    }
                }
            }
        }
        // The still-pending future (if any) drops at scope end → PoolGuard reaper.

        // One attempt per leg. A leg still pending was dropped because the other
        // was accepted; a leg that passed the gate but was not served lost to
        // lightpanda under Rule A. `BothErrored` legs are recorded here and the
        // serial loop's replay of them is not recorded again.
        if attempts::active() {
            let lp_won =
                matches!(&lp_res, Some(Ok(res)) if self.classify_js_attempt(res).acceptable);
            for (kind, res, ms) in [
                (RendererKind::Lightpanda, &lp_res, lp_ms),
                (RendererKind::Chrome, &ch_res, ch_ms),
            ] {
                match res {
                    None => attempts::record_ms(
                        kind.as_str(),
                        AttemptResult::Cancelled,
                        Some("hedgeLost"),
                        None,
                        None,
                        hedge_t0.elapsed().as_millis() as u64,
                    ),
                    Some(Ok(r)) => {
                        let lost = kind == RendererKind::Chrome && lp_won;
                        self.att_js_body(kind.as_str(), r, lost, ms);
                    }
                    Some(Err(e)) => attempts::record_error_ms(kind.as_str(), e, ms),
                }
            }
        }

        // A leg the SSRF policy refused decides the request: the destination is
        // refused whichever tier asked for it, so the other leg's page is not used.
        if matches!(&lp_res, Some(Err(e)) if is_policy_refusal(e)) {
            return Err(lp_res.and_then(Result::err).expect("matched above"));
        }
        if matches!(&ch_res, Some(Err(e)) if is_policy_refusal(e)) {
            return Err(ch_res.and_then(Result::err).expect("matched above"));
        }

        // Finalize. Record side-effects only for COMPLETED tiers (Some result).
        let lp_accept =
            matches!(&lp_res, Some(Ok(res)) if self.classify_js_attempt(res).acceptable);
        let ch_accept =
            matches!(&ch_res, Some(Ok(res)) if self.classify_js_attempt(res).acceptable);

        // Rule A: lightpanda wins if acceptable.
        if lp_accept {
            let mut r = lp_res.unwrap().unwrap();
            self.record_hedge_success(host, RendererKind::Lightpanda, &r, &mut lp_guard)
                .await;
            // chrome cancelled or thin → no record (Rule C).
            r.credit_cost = credit_for(RendererKind::Lightpanda);
            r.render_decision = Some(RenderDecision::AutoDefault {
                chosen: RendererKind::Lightpanda,
            });
            return Ok(Some(HedgeOutcome::Accepted(r)));
        }
        // lightpanda completed thin → record it (serial would have).
        let mut saw_hard_block = false;
        let mut saw_unrecoverable_wall = false;
        let mut saw_non_cf_wall = false;
        if let Some(Ok(res)) = &lp_res {
            let cls = self.classify_js_attempt(res);
            saw_hard_block |= cls.hard_block;
            saw_unrecoverable_wall |= cls.unrecoverable_wall;
            saw_non_cf_wall |= cls.non_cf_wall;
            self.record_hedge_thin(host, RendererKind::Lightpanda, &cls, &mut lp_guard)
                .await;
        }
        if ch_accept {
            let mut r = ch_res.unwrap().unwrap();
            self.record_hedge_success(host, RendererKind::Chrome, &r, &mut ch_guard)
                .await;
            r.credit_cost = credit_for(RendererKind::Chrome);
            r.render_decision = Some(RenderDecision::Failover {
                chain: vec![RendererKind::Lightpanda, RendererKind::Chrome],
                reason: FailoverErrorKind::Other,
            });
            return Ok(Some(HedgeOutcome::Accepted(r)));
        }
        // chrome completed thin → record it.
        if let Some(Ok(res)) = &ch_res {
            let cls = self.classify_js_attempt(res);
            saw_hard_block |= cls.hard_block;
            saw_unrecoverable_wall |= cls.unrecoverable_wall;
            saw_non_cf_wall |= cls.non_cf_wall;
            self.record_hedge_thin(host, RendererKind::Chrome, &cls, &mut ch_guard)
                .await;
        }

        // Log the errored legs on the path where NEITHER leg was accepted. Both
        // accept branches above return before reaching here, so a leg that
        // errored while the other won is still not logged; that case is covered
        // by neither this nor the serial loop, and is left alone deliberately
        // because it does not affect the request's outcome.
        //
        // This function emitted no tracing at all, which is why a hedge that
        // lost both legs was invisible: 12h of production held 190 budget-skip
        // errors against only 104 `JS renderer failed` lines, so most failures
        // had no tier logged anywhere. The serial loop cannot cover for it. By
        // the time control returns, the hedge has spent the shared deadline and
        // every serial tier is skipped on the budget floor.
        for (kind, res) in [
            (RendererKind::Lightpanda, &lp_res),
            (RendererKind::Chrome, &ch_res),
        ] {
            if let Some(Err(e)) = res {
                // WARN to match the serial loop's `JS renderer failed`, which is
                // the identical event. At INFO an operator filtering on WARN
                // would see serial tier failures and not hedge ones, which is
                // the same blind spot one level up.
                tracing::warn!(
                    renderer = kind.as_str(),
                    "hedge leg failed: {e}",
                    e = LogErr(&e),
                );
            }
        }

        // Both tiers errored. The caller falls back to the serial loop with the
        // budget that is left, which is most of it when the legs failed fast (a
        // certificate or refused connect fails in well under a second). The
        // serial loop replays the errors a rerun would only repeat and reruns
        // the rest, so each leg still gets the breaker and preference
        // bookkeeping exactly once.
        let (lp_res, ch_res) = match (lp_res, ch_res) {
            (Some(Err(lightpanda)), Some(Err(chrome))) => {
                return Ok(Some(HedgeOutcome::BothErrored { lightpanda, chrome }));
            }
            other => other,
        };

        // Rule B: best-thin = richest HTML among completed Ok results.
        let thin = [lp_res, ch_res]
            .into_iter()
            .flatten()
            .filter_map(|r| r.ok())
            .max_by_key(|r| r.html.len());
        match thin {
            Some(r) => Ok(Some(HedgeOutcome::Thin(
                r,
                saw_hard_block,
                saw_unrecoverable_wall,
                saw_non_cf_wall,
            ))),
            None => Ok(None),
        }
    }

    /// Record a hedge winner's success side-effects (breaker + preference + guard).
    async fn record_hedge_success(
        &self,
        host: &str,
        k: RendererKind,
        result: &FetchResult,
        guard: &mut Option<ProbeGuard>,
    ) {
        if !host.is_empty() {
            let outcome = if result.truncated {
                BreakerOutcome::Truncated
            } else {
                BreakerOutcome::Success
            };
            self.breakers.record_outcome(host, k, outcome).await;
            self.preferences.record_success(host).await;
        }
        if let Some(g) = guard.take() {
            g.disarm();
        }
    }

    /// Record a hedge thin/blocked tier's failure side-effects.
    async fn record_hedge_thin(
        &self,
        host: &str,
        k: RendererKind,
        cls: &JsAttemptClass,
        guard: &mut Option<ProbeGuard>,
    ) {
        if !host.is_empty() {
            // Identical rule to the serial loop (`classify_outcome`'s
            // `site_blocked`): the hedge must be provably equivalent to serial,
            // and `cls.hard_block` is the same expression the serial arm derives.
            let outcome = if cls.hard_block && self.has_recovery_tier {
                BreakerOutcome::SiteBlocked
            } else {
                BreakerOutcome::RenderError
            };
            // Host-scoped: this whole function is the thin/blocked verdict, i.e.
            // a judgement about the page rather than about the tier. Same rule
            // the serial thin arm now applies, which is what keeps the hedge
            // provably equivalent to serial.
            self.breakers
                .record_scoped_outcome(host, k, None, Some(outcome))
                .await;
            if k == RendererKind::Lightpanda {
                let err_kind = if cls.is_status_blocked || cls.is_bot_wall || cls.antibot_blocked {
                    FailoverErrorKind::AntibotBlock
                } else {
                    FailoverErrorKind::PlaceholderContent
                };
                let _ = self.preferences.record_failure(host, &err_kind).await;
            }
        }
        // Thin attempt: leave the probe guard armed. Its Drop calls
        // `cancel_probe`, and `record_scoped_outcome` above already cancelled the
        // global probe for the tier it was handed `None` for, so the global side
        // is cancelled twice. Safe (`saturating_sub`, and `lazy_evaluate` clamps
        // `admitted` to `max_probes`) but not the no-op this comment used to
        // claim: the worst case is a half-open tier admitting one extra probe.
        let _ = guard;
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_with_js(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        wait_for_ms: Option<u64>,
        requested_renderer: Option<&str>,
        // True when the pre-ladder cloak-first hint already fired a cloak attempt
        // this request; suppresses the post-ladder recovery arm so one page never
        // burns two `cloak_sem` permits.
        cloak_attempted: bool,
        // False when `cloak_opt_in_only` is set and this request did not carry
        // the allow bit: neither the recovery arm nor the after-egress arm may
        // fire, and a challenge uncovered by chrome_proxy is booked as a plain
        // render error so its host breaker behaves exactly as without cloak.
        cloak_permitted: bool,
        deadline: crw_core::Deadline,
    ) -> CrwResult<FetchResult> {
        let host = host_of(url);
        let is_user_pinned = matches!(requested_renderer, Some(name) if name != "auto");
        if let Some(pinned) = requested_renderer
            && let Some(kind) = renderer_kind_for(pinned)
        {
            metrics()
                .user_pin_total
                .with_label_values(&[kind.as_str()])
                .inc();
        }

        // Filter the JS pool down to a hard-pinned renderer when one was named.
        // "auto" or `None` means "use the configured chain".
        //
        // A pinned request (`Some(name)` where name != "auto") is matched by
        // exact name and BYPASSES the camoufox auto-exclusion — an explicit
        // `renderer = "camoufox"` pin always reaches the (constructed) tier even
        // when `include_in_auto = false`. The exclusion applies ONLY to the
        // non-pinned auto chain.
        let mut renderers: Vec<&Arc<dyn PageFetcher>> = match requested_renderer {
            Some(name) if name != "auto" => self
                .js_renderers
                .iter()
                .filter(|r| r.name() == name)
                .collect(),
            _ => {
                #[cfg(feature = "camoufox")]
                {
                    let in_auto = self.camoufox_in_auto;
                    self.js_renderers
                        .iter()
                        .filter(|r| in_auto || r.name() != "camoufox")
                        .collect()
                }
                #[cfg(not(feature = "camoufox"))]
                {
                    self.js_renderers.iter().collect()
                }
            }
        };

        // LightPanda has no upstream-proxy support: when a proxy is active for
        // this request, drop it so the rotated/sticky egress IP is honored
        // (vanilla Chrome applies it via a per-context `proxyServer`). Fail
        // CLOSED — if filtering leaves no proxy-capable JS renderer, return a
        // hard error rather than silently navigating direct through LightPanda
        // and leaking the host's real IP.
        let proxy_active = REQUEST_PROXY.try_with(|p| p.is_some()).unwrap_or(false);
        if proxy_active {
            renderers.retain(|r| r.name() != "lightpanda");
            if renderers.is_empty() {
                return Err(CrwError::RendererError(
                    "a proxy is required for this request but the only available JS \
                     renderer (lightpanda) cannot route through a proxy; configure a \
                     chrome/chrome_proxy tier to use proxies with JS rendering"
                        .into(),
                ));
            }
        }

        // Drop the tiers that cannot capture (see `renderer_can_screenshot` —
        // the same predicate `/v1/capabilities` reports) and fail CLOSED if that
        // empties the chain, rather than returning a screenshot-less result the
        // caller asked for (mirrors the proxy retain above). Applies even to a
        // hard pin: pinning camoufox/lightpanda + requesting a screenshot is
        // unsatisfiable.
        if page_session_required() {
            renderers.retain(|r| renderer_can_screenshot(r.name()));
            if renderers.is_empty() {
                return Err(CrwError::RendererError(format!(
                    "{} but no CDP-capable Chrome renderer is available; lightpanda \
                     and camoufox cannot drive a full page, configure a chrome/chrome_proxy \
                     tier",
                    page_session_reason()
                )));
            }
        }
        // Phase 2 (latency-qn): gated auto-egress. Pull chrome_proxy OUT of the
        // normal ladder and hold it as a hard-block-only recovery arm fired ONCE
        // after the ladder (below), with a reserved deadline budget. A naive
        // always-on chrome_proxy ladder tier is net-negative (bench: success
        // −2pp, p90 +69%) because the slow residential tier burns the deadline
        // on every escalation; gating it to genuine hard-blocks keeps the
        // recovery without the regression. Only in auto mode and when the
        // request isn't already proxied (that path wants chrome_proxy in-ladder).
        //
        // NOT when a screenshot was requested: the retain above already dropped
        // every tier that cannot capture, so on an instance whose only capable
        // tier is chrome_proxy this hold-out would empty the ladder and fail a
        // capture that `/v1/capabilities` correctly advertised as supported.
        // Keep it in-ladder for a capture (same as the already-proxied path) and
        // let the latency gating apply to the ordinary, screenshot-less traffic
        // it was measured on.
        //
        // Browser actions DO get the hold-out (with or without a screenshot) while
        // another tier can run them: in-ladder, a merely thin Chrome result would
        // replay the caller's list on the residential tier (a form submitted twice).
        // Held out, chrome_proxy still recovers a genuine hard block.
        //
        // Cookie dismissal gets the same hold-out, for cost: a flagged request is a
        // Chrome-only request, and keeping chrome_proxy in the main ladder is the
        // configuration measured above (success -2pp, p90 +69%, residential GB on
        // plans without proxy access).
        let auto_egress_arm: Option<Arc<dyn PageFetcher>> = if self.auto_egress_escalation
            && !is_user_pinned
            && !proxy_active
            && (!page_session_required()
                || ((actions_requested() || dismiss_cookies_requested())
                    && renderers.iter().any(|r| r.name() != "chrome_proxy")))
        {
            let arm = self
                .js_renderers
                .iter()
                .find(|r| r.name() == "chrome_proxy")
                .cloned();
            renderers.retain(|r| r.name() != "chrome_proxy");
            arm
        } else {
            None
        };

        // Auto mode: if this host has been promoted, try Chrome first.
        if !is_user_pinned
            && let Some(RendererKind::Chrome) = self.preferences.preferred(&host).await
        {
            // 3-tier rank: chrome first, then the residential chrome_proxy,
            // then everything lighter. A stable binary key would yield
            // `[chrome, lightpanda, chrome_proxy]` — escalating a chrome
            // block to lightpanda (same WAF, lighter fingerprint) before
            // ever reaching the residential tier.
            renderers.sort_by_key(|r| match r.name() {
                "chrome" => 0,
                "chrome_proxy" => 1,
                _ => 2,
            });
            tracing::debug!(host = %host, "host promoted to chrome by preference learner");
            // LightPanda loses its first-try slot (it may still run after
            // chrome, and then records its own attempt).
            if renderers.iter().any(|r| r.name() == "lightpanda") {
                attempts::record_skip(RendererKind::Lightpanda.as_str(), "promoted");
            }
        }
        if renderers.is_empty() {
            let available = self.js_renderer_names();
            return Err(CrwError::RendererError(format!(
                "requested renderer '{}' not in pool [{}]",
                requested_renderer.unwrap_or("auto"),
                available.join(", ")
            )));
        }

        // Track the chain we attempted so we can populate
        // `RenderDecision::Failover` when nothing succeeded outright.
        let mut chain: Vec<RendererKind> = Vec::new();
        let mut breaker_skipped: Vec<RendererKind> = Vec::new();
        let mut last_error = None;
        let mut last_failover_reason: Option<FailoverErrorKind> = None;
        let mut thin_result: Option<FetchResult> = None;
        // Phase 2: did any ladder attempt end in a hard block (egress-recoverable
        // subset: 401/403/429/503/520-530 or a bot-wall/vendor/antibot wall)?
        // Drives the gated chrome_proxy recovery arm below. Excludes
        // 404/410/412/451/500 (a different egress IP won't fix those).
        let mut saw_hard_block = false;
        // Was any attempt a fingerprint-vendor wall chrome_proxy can't clear?
        // Tracked at detection time (not re-detected from the stitched
        // `thin_result`, whose largest-HTML keeper can drop a small vendor shell
        // in a multi-hop chain) so the arm is reliably suppressed on those.
        let mut saw_unrecoverable_wall = false;
        // The non-Cloudflare part of the above: a vendor wall the arm must not
        // even probe. A CF challenge alone lets the arm probe the host once.
        let mut saw_non_cf_wall = false;
        // Snapshot for the leak-through fallback below. The main loop
        // consumes `renderers`; we keep a parallel reference list so a
        // single skipped renderer can still get a shot when its host
        // breaker is closed.
        let renderers_snapshot: Vec<&Arc<dyn PageFetcher>> = renderers.clone();

        // Residential-first: the arm recently served this host after the ladder
        // failed from our IP, so that ladder is known to fail. Fire the arm once
        // BEFORE the ladder, through the same sticky exit that served the host,
        // on up to RESIDENTIAL_FIRST_MAX_MS (a proof-of-work wall like
        // rcgroups.com needs 16 to 24 s there); a usable page returns,
        // anything else forgets the host and runs the ladder exactly as today
        // (hedge and leak-through included) on the time left. Needs a free arm
        // permit (non-blocking, released when the attempt returns) and a
        // deadline that still leaves RESIDENTIAL_FIRST_RESERVE for the ladder, so
        // short-deadline callers keep today's order. `chain` then holds
        // ChromeProxy, which keeps the post-ladder arm from a second attempt.
        // A residential body that missed the accept gate (a 403 that carries the
        // real page, a thin page) is weighed against the ladder's keeper after
        // the ladder, exactly as the post-ladder arm's body would be.
        let mut residential_fallback: Option<FetchResult> = None;
        // Not with browser actions: a residential body that missed the accept gate
        // would be followed by the ladder running the same list again on Chrome.
        // Their one recovery run is the post-ladder arm, on a wall Chrome skipped.
        if let Some(arm) = auto_egress_arm.as_ref()
            && !actions_requested()
            && !cloak_attempted
            && !host.is_empty()
            && deadline.remaining() >= RESIDENTIAL_FIRST_MIN_BUDGET
            && let Some(sessid) = self.residential_hosts.get(&host).await
            && !self
                .breakers
                .host_for(&host, RendererKind::ChromeProxy)
                .await
                .is_open()
            && let Ok(_permit) = self.chrome_proxy_arm_sem.clone().try_acquire_owned()
        {
            let kind = RendererKind::ChromeProxy;
            chain.push(kind);
            metrics()
                .render_route_decision_total
                .with_label_values(&[kind.as_str(), "residentialFirst"])
                .inc();
            let budget = deadline
                .remaining()
                .saturating_sub(RESIDENTIAL_FIRST_RESERVE)
                .min(Duration::from_millis(RESIDENTIAL_FIRST_MAX_MS));
            let att_t0 = std::time::Instant::now();
            let attempt = REQUEST_NAV_BUDGET
                .scope(
                    Some(budget),
                    REQUEST_PROXY_SESSION.scope(
                        Some(sessid),
                        REQUEST_PROXY.scope(
                            self.pick_proxy_for_url(url),
                            arm.fetch(
                                url,
                                headers,
                                wait_for_ms,
                                crw_core::Deadline::now_plus(budget),
                            ),
                        ),
                    ),
                )
                .await;
            match attempt {
                Ok(mut r) if self.classify_js_attempt(&r).acceptable => {
                    attempts::record(
                        kind.as_str(),
                        AttemptResult::Accepted,
                        None,
                        Some(r.status_code),
                        att_text_len(&r.html),
                        att_t0,
                    );
                    self.record_hedge_success(&host, kind, &r, &mut None).await;
                    self.exit_strikes.note_win(&host).await;
                    r.credit_cost = credit_for(kind);
                    r.render_decision = Some(RenderDecision::AutoPromoted {
                        chosen: kind,
                        from: renderers
                            .first()
                            .and_then(|f| renderer_kind_for(f.name()))
                            .unwrap_or(RendererKind::Chrome),
                        reason: "host served by chrome_proxy recently".into(),
                    });
                    return Ok(r);
                }
                // The remembered exit missed. A wall through the exit, or the
                // exit itself failing (rate limit, truncated body, timeout,
                // dead tunnel: residential exits churn), spends the exit and
                // strikes the host (`note_exit_failure`): the next attempt
                // draws a fresh exit, and the host is held off the arm for
                // the TTL once it reaches its limit (see `residential_held_hosts`).
                // A miss that belongs to the URL (thin 404, a 403 that carries
                // the page, a DNS error) keeps the host remembered and unstruck.
                Ok(r) => {
                    // A rate-limited exit (429/503/52x with no named wall) or a
                    // body cut off by the budget is the exit failing, not the
                    // URL: keeping it would retry it on every long request.
                    let outcome = if self.residential_body_walled(&r) {
                        "wall"
                    } else if matches!(r.status_code, 429 | 503 | 520..=530) || r.truncated {
                        "exitFailed"
                    } else {
                        "badUrl"
                    };
                    attempts::record(
                        kind.as_str(),
                        AttemptResult::Rejected,
                        Some(outcome),
                        Some(r.status_code),
                        att_text_len(&r.html),
                        att_t0,
                    );
                    let mut strikes = 0;
                    let mut held = false;
                    if outcome != "badUrl" {
                        // The exit is spent: the next attempt draws a fresh one.
                        self.residential_hosts.forget(&host).await;
                        (strikes, held) = self.note_exit_failure(&host).await;
                        if held {
                            self.residential_held_hosts.note_block(&host).await;
                        }
                    }
                    tracing::info!(host = %host, outcome, held, strikes, "residential-first missed");
                    residential_fallback = Some(r);
                }
                Err(e) => {
                    attempts::record_error(kind.as_str(), &e, att_t0);
                    // Only the exit's own failures (a timeout, a dead tunnel)
                    // drop the host. A DNS, abort or refused-connection error
                    // belongs to the URL, and holding would switch recovery off
                    // for the whole domain over one dead subdomain.
                    let exit_failed =
                        matches!(e, CrwError::Timeout(_)) || is_proxy_tunnel_error(&e);
                    let mut strikes = 0;
                    let mut held = false;
                    if exit_failed {
                        self.residential_hosts.forget(&host).await;
                        (strikes, held) = self.note_exit_failure(&host).await;
                        if held {
                            self.residential_held_hosts.note_block(&host).await;
                        }
                    }
                    tracing::info!(
                        host = %host,
                        outcome = if exit_failed { "exitFailed" } else { "urlError" },
                        held,
                        strikes,
                        error = %e,
                        "residential-first missed",
                    );
                }
            }
        }

        // latency-qn conditional hedge: when lightpanda is first (cheap-first, not
        // promoted to chrome) and chrome is present, race them concurrently so
        // chrome's render clock starts immediately instead of after lightpanda
        // fails. Headroom-gated (try_acquire) so it can't deadlock the pool; on no
        // permit / open breaker / both-errored it falls through to the serial loop.
        let mut hedge_done = false;
        // Hedge-leg errors the serial loop replays instead of rerunning the tier.
        let mut hedge_replay: Vec<(RendererKind, CrwError)> = Vec::new();
        if self.chrome_hedge
            && !is_user_pinned
            && !proxy_active
            // Same degenerate-budget guard as the serial loop: the hedge dispatches
            // both CDP tiers directly, bypassing that check. Prod runs with
            // CRW_CHROME_HEDGE=true, so this is load-bearing, not defensive.
            && deadline.remaining() >= MIN_TIER_BUDGET
            && renderers.first().map(|r| r.name()) == Some("lightpanda")
            && renderers.iter().any(|r| r.name() == "chrome")
            && let Ok(_permit) = self.hedge_sem.clone().try_acquire_owned()
        {
            let lp = renderers
                .iter()
                .find(|r| r.name() == "lightpanda")
                .expect("checked above");
            let chrome = renderers
                .iter()
                .find(|r| r.name() == "chrome")
                .expect("checked above");
            match self
                .try_hedge(lp, chrome, url, headers, wait_for_ms, deadline, &host)
                .await
            {
                Ok(Some(HedgeOutcome::Accepted(r))) => return Ok(r),
                Ok(Some(HedgeOutcome::Thin(r, hb, uw, ncf))) => {
                    thin_result = Some(r);
                    saw_hard_block |= hb;
                    saw_unrecoverable_wall |= uw;
                    saw_non_cf_wall |= ncf;
                    chain.push(RendererKind::Lightpanda);
                    chain.push(RendererKind::Chrome);
                    hedge_done = true;
                }
                Ok(Some(HedgeOutcome::BothErrored { lightpanda, chrome })) => {
                    hedge_replay = [
                        (RendererKind::Lightpanda, lightpanda),
                        (RendererKind::Chrome, chrome),
                    ]
                    .into_iter()
                    .filter(|(_, e)| hedge_error_repeats(e))
                    .collect();
                }
                // breaker open / no permit → fall back to the serial loop.
                Ok(None) => {}
                Err(e) if is_policy_refusal(&e) => return Err(e),
                Err(e) => last_error = Some(e),
            }
        }

        for renderer in renderers {
            if hedge_done {
                break;
            }
            let kind = renderer_kind_for(renderer.name());

            // Skip empty hosts: don't pollute breaker/preference caches
            // with the "" key when URL parsing failed.
            let trackable = kind.filter(|_| !host.is_empty());

            // A promoted host runs `[chrome, lightpanda]`. When Chrome itself just hit
            // a fingerprint-vendor wall, LightPanda (same egress IP, weaker
            // fingerprint) cannot clear it: prod traces of 2026-11-15 show 756 such
            // LightPanda runs and 0 usable pages, each costing its full budget. Chrome
            // failing for any other reason (timeout, crash, thin) leaves the flag false.
            if kind == Some(RendererKind::Lightpanda)
                && saw_unrecoverable_wall
                && chain.iter().any(|k| *k != RendererKind::Lightpanda)
            {
                tracing::info!(host = %host, "earlier tier hit a vendor anti-bot wall, skipping lightpanda");
                attempts::record_skip(renderer.name(), "vendorWall");
                metrics()
                    .render_route_decision_total
                    .with_label_values(&["lightpanda", "wallSkipped"])
                    .inc();
                continue;
            }

            // A tier-side skip on a *partial* budget stays removed (86dd10f): letting
            // chrome attempt with a partial-DOM budget beats aborting pre-flight on
            // legitimately-slow tail URLs, and classify_outcome ignores DeadlineClamped
            // so the breaker isn't poisoned. What is reinstated here is narrower: a
            // *degenerate* budget. A CDP attempt cannot even finish its handshake in
            // single-digit milliseconds, so it returns a fabricated `Timeout after 5ms`
            // that pollutes logs and burns a pool slot. Measured in prod: 432 of 536
            // escalations ran with <50ms of budget. Skip those, and only those.
            //
            // Note this is skip-*without*-attempting, distinct from the post-hoc
            // DeadlineClamped classification, which still only applies to tiers that
            // were actually invoked.
            let remaining = deadline.remaining();
            if remaining < MIN_TIER_BUDGET {
                tracing::info!(
                    renderer = renderer.name(),
                    remaining_ms = remaining.as_millis() as u64,
                    "budget below minimum tier budget, skipping renderer"
                );
                attempts::record_skip(renderer.name(), "budget");
                if let Some(k) = kind {
                    // Deliberately NOT `breaker_skipped`: that vec means "the circuit
                    // breaker rejected this tier" and gates the leak-through arm.
                    metrics()
                        .render_route_decision_total
                        .with_label_values(&[k.as_str(), "budgetSkipped"])
                        .inc();
                }
                // Preserve the status code a starved request returns today. The tier we
                // are skipping would have been invoked with `remaining`, timed out, and
                // written `CrwError::Timeout` here — overwriting any earlier error, as
                // every other `last_error` assignment in this function does. Assign
                // unconditionally for the same reason: `get_or_insert_with` would let an
                // earlier tier's `RendererError` survive and map to 500 instead of 504.
                //
                // Report the REQUESTED budget, not `remaining`. `remaining` is by
                // definition below MIN_TIER_BUDGET on this branch, and in production it
                // is ~0, so it rendered as the literal `Timeout after 1ms`: 190 times
                // in 12h against 104 tiers that actually ran. That number described no
                // real event, because the preceding CDP tier clamps to `deadline.remaining()`
                // with no reserve, so it had already spent the budget (observed clamps:
                // 19239ms, 23348ms, 27932ms, 29335ms). A caller given 30s was told its
                // request timed out after 1ms, which is what `Deadline::requested_ms`
                // exists to prevent.
                last_error = Some(CrwError::Timeout(deadline.requested_ms()));
                continue;
            }

            // Consult breaker for tracked renderers. Untracked names (e.g.
            // "playwright") bypass the breaker for now.
            let mut probe_guard: Option<ProbeGuard> = None;
            if let Some(k) = trackable {
                let (permit, guard) = self.breakers.acquire_with_guard(&host, k).await;
                if permit == Permit::Rejected {
                    tracing::info!(
                        renderer = renderer.name(),
                        host = %host,
                        "circuit breaker open, skipping renderer"
                    );
                    attempts::record_skip(renderer.name(), "breakerOpen");
                    metrics()
                        .render_route_decision_total
                        .with_label_values(&[k.as_str(), "breakerSkipped"])
                        .inc();
                    breaker_skipped.push(k);
                    drop(guard); // not Probe — drop is a no-op
                    continue;
                }
                probe_guard = Some(guard);
            }

            // `acquire_with_guard` awaits, so the budget may have drained while we
            // waited for a breaker permit. Re-check before dispatching, or the floor
            // above is only advisory. Dropping `probe_guard` here cancels the probe
            // (see `ProbeGuard::drop`), so the breaker is left as we found it.
            let remaining = deadline.remaining();
            if remaining < MIN_TIER_BUDGET {
                tracing::info!(
                    renderer = renderer.name(),
                    remaining_ms = remaining.as_millis() as u64,
                    "budget drained while acquiring breaker permit, skipping renderer"
                );
                attempts::record_skip(renderer.name(), "budget");
                if let Some(k) = kind {
                    metrics()
                        .render_route_decision_total
                        .with_label_values(&[k.as_str(), "budgetSkipped"])
                        .inc();
                }
                // Same reasoning as the floor above: report the requested budget,
                // never the sub-minimum remainder.
                last_error = Some(CrwError::Timeout(deadline.requested_ms()));
                continue;
            }

            if let Some(k) = kind {
                chain.push(k);
            }

            // Capture pre-call context so post-await classification is
            // race-free against deadline drift.
            let attempt_ctx = {
                let remaining = deadline.remaining();
                let tier_budget = kind
                    .and_then(|k| self.tier_timeouts.get(&k).copied())
                    .unwrap_or(remaining);
                AttemptContext::capture(remaining, tier_budget)
            };
            // Phase 1 (latency-qn): per-attempt timing. The whole-fetch wrapper
            // only records total + accepted tier; this records each tier's
            // wall time + outcome so a bench run can tell whether the p90 tail
            // is stacked failed-tier time (a hedge would cut it) or the final
            // accepted render itself (a hedge would NOT). Feeds the Phase 1.5
            // kill-gate. Off in prod (gated by `latency_breakdown`).
            let attempt_start = std::time::Instant::now();
            // This tier already failed in the hedge with an error a rerun only
            // repeats: replay it through the arms below so the bookkeeping is the
            // same as a real attempt, without spending a pool slot on it.
            let replayed = kind.and_then(|k| {
                let i = hedge_replay.iter().position(|(rk, _)| *rk == k)?;
                Some(hedge_replay.swap_remove(i).1)
            });
            let was_replayed = replayed.is_some();
            let attempt_outcome = match replayed {
                Some(e) => {
                    tracing::info!(
                        renderer = renderer.name(),
                        "hedge leg already failed with an error a rerun repeats, not rerunning: {e}",
                        e = LogErr(&e),
                    );
                    Err(e)
                }
                None => renderer.fetch(url, headers, wait_for_ms, deadline).await,
            };
            if self.latency_breakdown {
                let attempt_ms = attempt_start.elapsed().as_millis() as u64;
                let tier = renderer.name();
                match &attempt_outcome {
                    Ok(r) => tracing::info!(
                        target: "latency_breakdown",
                        url = %LogUrl(&url),
                        tier,
                        attempt_ms,
                        status = r.status_code,
                        html_len = r.html.len(),
                        "hedge attempt",
                    ),
                    Err(e) => tracing::info!(
                        target: "latency_breakdown",
                        url = %LogUrl(&url),
                        tier,
                        attempt_ms,
                        replayed = was_replayed,
                        error = %LogErr(&e),
                        "hedge attempt (error)",
                    ),
                }
            }
            match attempt_outcome {
                Ok(mut result) => {
                    let text_len = html_body_text_len(&result.html);
                    let is_placeholder = detector::looks_like_loading_placeholder(&result.html);
                    let failed_render = detector::looks_like_failed_render(&result.html);
                    let is_bot_wall =
                        detector::looks_like_generic_bot_wall(&result.html, result.truncated);
                    let vendor_block = detector::looks_like_vendor_block(&result.html);
                    // Size-independent Cloudflare interstitial check (see
                    // `classify_js_attempt`): large managed-challenge pages evade
                    // the size-capped detectors above, so a CF challenge would
                    // otherwise slip through as "thin" and never arm chrome_proxy.
                    let cf_challenge = detector::looks_like_cloudflare_challenge(&result.html);
                    // Mirrors the HTTP-tier escalation set (`is_soft_block_status`). A JS
                    // renderer can return 200 with bot HTML or 403 with content
                    // — without this check, both slip through as "valid".
                    let is_status_blocked = is_soft_block_status(result.status_code);
                    // The comprehensive 3-tier antibot classifier. The
                    // `detector` heuristics above only know a fixed phrase
                    // list + 8 named vendors; `classify()` additionally
                    // recognises Reddit-class WAF pages ("blocked by network
                    // security") served with HTTP 200 that otherwise slip
                    // through as success. Always runs for telemetry when
                    // `enabled`; only forces escalation when
                    // `escalate_in_failover` is on (the kill switch).
                    let antibot = if self.antibot.enabled {
                        crw_extract::antibot::classify(Some(result.status_code), &result.html)
                    } else {
                        crw_extract::antibot::AntibotResult::none()
                    };
                    let antibot_blocked =
                        self.antibot.escalate_in_failover && antibot.signal.is_blocked();
                    // Phase 2: track hard-block (egress-recoverable) outcomes for
                    // the gated chrome_proxy arm. Hard-block status subset only
                    // (not 404/410/412/451/500) + interstitial walls.
                    if is_fingerprint_vendor_wall(cf_challenge, vendor_block, antibot.signal) {
                        saw_unrecoverable_wall = true;
                    }
                    if is_non_cf_vendor_wall(vendor_block, antibot.signal) {
                        saw_non_cf_wall = true;
                    }
                    if is_hard_block_status(result.status_code)
                        || is_bot_wall
                        || vendor_block.is_some()
                        || cf_challenge
                        || antibot.signal.is_blocked()
                    {
                        saw_hard_block = true;
                    }
                    if text_len >= Self::MIN_RENDERED_TEXT_LEN
                        && !is_placeholder
                        && failed_render.is_none()
                        && !is_bot_wall
                        && vendor_block.is_none()
                        && !cf_challenge
                        && (is_missing_page(result.status_code, antibot.signal)
                            || (!is_status_blocked && !antibot_blocked))
                    {
                        attempts::record(
                            renderer.name(),
                            AttemptResult::Accepted,
                            None,
                            Some(result.status_code),
                            Some(text_len),
                            attempt_start,
                        );
                        // Capture the promotion state BEFORE record_success
                        // clears the latch — otherwise AutoPromoted decisions
                        // race against the success path and downgrade to AutoDefault.
                        let was_promoted = matches!(
                            self.preferences.preferred(&host).await,
                            Some(RendererKind::Chrome)
                        );
                        if let Some(k) = trackable {
                            // Treat truncated-but-valid as Truncated (ignored
                            // by default per BreakerConfig.count_truncated_as_failure).
                            let outcome = if result.truncated {
                                BreakerOutcome::Truncated
                            } else {
                                BreakerOutcome::Success
                            };
                            self.breakers.record_outcome(&host, k, outcome).await;
                            self.preferences.record_success(&host).await;
                            metrics()
                                .render_route_decision_total
                                .with_label_values(&[k.as_str(), "success"])
                                .inc();
                            metrics()
                                .host_preferences_size
                                .set(self.preferences.size() as i64);
                        }
                        if let Some(g) = probe_guard.take() {
                            g.disarm();
                        }
                        // Populate routing metadata + per-renderer credit.
                        if let Some(k) = kind {
                            result.credit_cost = credit_for(k);
                            result.render_decision = Some(if is_user_pinned {
                                RenderDecision::UserPinned { renderer: k }
                            } else if !breaker_skipped.is_empty() {
                                RenderDecision::BreakerSkipped {
                                    skipped: breaker_skipped[0],
                                    chosen: k,
                                }
                            } else if chain.len() > 1 {
                                RenderDecision::Failover {
                                    chain: chain.clone(),
                                    reason: last_failover_reason
                                        .clone()
                                        .unwrap_or(FailoverErrorKind::Other),
                                }
                            } else if was_promoted && k == RendererKind::Chrome {
                                RenderDecision::AutoPromoted {
                                    chosen: k,
                                    from: RendererKind::Lightpanda,
                                    reason: "host preference learner".into(),
                                }
                            } else {
                                RenderDecision::AutoDefault { chosen: k }
                            });
                        }
                        return Ok(result);
                    }
                    // Treat thin/placeholder/failed as a soft failure for
                    // breaker + preference purposes.
                    let err_kind = match failed_render {
                        Some(detector::FailedRenderReason::NextJsClientError) => {
                            FailoverErrorKind::NextJsClientError
                        }
                        Some(detector::FailedRenderReason::ReactMinifiedError) => {
                            FailoverErrorKind::NextJsClientError
                        }
                        Some(detector::FailedRenderReason::EmptyNextRoot) => {
                            FailoverErrorKind::EmptyNextRoot
                        }
                        None if vendor_block.is_some() => FailoverErrorKind::VendorBlock,
                        None if is_status_blocked => FailoverErrorKind::StatusBlocked,
                        None if is_placeholder => FailoverErrorKind::PlaceholderContent,
                        None if is_bot_wall => FailoverErrorKind::PlaceholderContent,
                        // The classifier caught a block the detector missed.
                        None if antibot_blocked => FailoverErrorKind::AntibotBlock,
                        None => FailoverErrorKind::PlaceholderContent,
                    };
                    attempts::record(
                        renderer.name(),
                        AttemptResult::Rejected,
                        Some(err_kind.as_str()),
                        Some(result.status_code),
                        Some(text_len),
                        attempt_start,
                    );
                    last_failover_reason = Some(err_kind.clone());
                    if let Some(k) = trackable {
                        // Thin/placeholder/failed render → classify against
                        // attempt context so deadline-clamped attempts don't
                        // poison the breaker.
                        //
                        // A site-side block is not a tier failure: every tier
                        // egressing from this IP sees the same wall, so counting
                        // it tripped the per-host breaker for lightpanda AND
                        // chrome and left the ladder with nothing to run.
                        //
                        // Computed FRESH here, never from `saw_hard_block` — that
                        // flag is cumulative across ladder iterations, so reading
                        // it would let lightpanda's block mask a genuine chrome
                        // render failure on the same host.
                        //
                        // Derived from the raw signals rather than `err_kind`:
                        // that mapping is lossy (`is_bot_wall` lands on
                        // `PlaceholderContent` and `cf_challenge` is absent), and
                        // the bot-wall case is exactly how Wikimedia serves its
                        // HTTP-200 datacenter ban. Mirrors `JsAttemptClass::
                        // hard_block`, which deliberately omits 404/405/406/410/
                        // 412/451/500 — those are not site-side blocks.
                        let site_blocked = is_hard_block_status(result.status_code)
                            || is_bot_wall
                            || vendor_block.is_some()
                            || cf_challenge
                            || antibot.signal.is_blocked();
                        let outcome = classify_outcome(
                            false,
                            false,
                            false,
                            site_blocked && self.has_recovery_tier,
                            &attempt_ctx,
                        );
                        // Host-scoped: the tier answered, and this is a verdict on
                        // the body it returned. `SiteBlocked` was already ignored
                        // globally; a thin body that is NOT blocked was not, and
                        // that gap is what a single hard domain filled.
                        //
                        // Not when the caller's actions shaped the body: a list
                        // that empties the page is the caller's doing, and
                        // recording it would turn Chrome off this host for every
                        // other caller. A wall is still a verdict on the site.
                        if site_blocked || !actions_requested() {
                            self.breakers
                                .record_scoped_outcome(&host, k, None, Some(outcome))
                                .await;
                        }
                        if k == RendererKind::Lightpanda
                            && let Some(target) =
                                self.preferences.record_failure(&host, &err_kind).await
                        {
                            metrics()
                                .host_preferences_promotions_total
                                .with_label_values(&[k.as_str(), target.as_str()])
                                .inc();
                            tracing::info!(
                                host = %host,
                                "host promoted by preference learner: {} -> {}",
                                k.as_str(),
                                target.as_str()
                            );
                        }
                    }
                    if let Some(g) = probe_guard.take() {
                        g.disarm();
                    }
                    if let Some(vendor) = vendor_block {
                        metrics()
                            .vendor_block_total
                            .with_label_values(&[vendor])
                            .inc();
                        tracing::warn!(
                            renderer = renderer.name(),
                            url = %LogUrl(&url),
                            vendor,
                            "vendor anti-bot block detected",
                        );
                    }
                    // Emit the antibot signal regardless of `escalate_in_failover`
                    // — a pre-flip dashboard of escalation pressure.
                    if antibot.signal.is_blocked() {
                        metrics()
                            .antibot_escalation_total
                            .with_label_values(&[antibot.signal.class_name()])
                            .inc();
                        tracing::warn!(
                            renderer = renderer.name(),
                            url = %LogUrl(&url),
                            signal = antibot.signal.class_name(),
                            reason = %antibot.reason,
                            status_code = result.status_code,
                            text_len,
                            escalated = antibot_blocked,
                            "antibot classifier flagged a block",
                        );
                    }
                    tracing::info!(
                        renderer = renderer.name(),
                        text_len,
                        is_placeholder,
                        is_bot_wall,
                        vendor_block,
                        is_status_blocked,
                        antibot_signal = antibot.signal.class_name(),
                        antibot_blocked,
                        status_code = result.status_code,
                        failed_render = ?failed_render,
                        "JS renderer returned thin/placeholder/failed content, trying next renderer"
                    );
                    // Annotate the result so it can surface through `thin_result`
                    // if no later renderer succeeds. Preserves any warning the
                    // renderer set, but adds the failover reason. We keep the
                    // first thin result as the body to return (no point in
                    // accumulating bodies), but stitch later renderers'
                    // warnings onto it so debug output reflects every attempt.
                    let mut annotated = result;
                    let attempt_warning = if let Some(reason) = failed_render {
                        format!(
                            "{} returned a failed render ({})",
                            renderer.name(),
                            reason.as_str()
                        )
                    } else if is_placeholder {
                        format!("{} returned a loading placeholder", renderer.name())
                    } else if let Some(vendor) = vendor_block {
                        format!(
                            "{} returned a vendor anti-bot block ({vendor})",
                            renderer.name()
                        )
                    } else if is_bot_wall {
                        format!(
                            "{} returned a generic anti-bot interstitial",
                            renderer.name()
                        )
                    } else if is_status_blocked {
                        format!(
                            "{} returned HTTP {} (treated as blocked)",
                            renderer.name(),
                            annotated.status_code
                        )
                    } else if antibot_blocked {
                        format!(
                            "{} returned an anti-bot block ({}: {})",
                            renderer.name(),
                            antibot.signal.class_name(),
                            antibot.reason
                        )
                    } else {
                        format!(
                            "{} returned thin content (text_len={text_len})",
                            renderer.name()
                        )
                    };
                    if is_bot_wall || vendor_block.is_some() || is_status_blocked || antibot_blocked
                    {
                        // Surface bot-wall as a RendererError so, if every
                        // renderer in the chain hits a wall, the final error
                        // (line ~1052) carries an actionable message.
                        // RendererError maps to FailoverErrorKind::LightpandaCrash
                        // via classify_renderer_error — that's intentional:
                        // bot-wall hosts SHOULD be promoted to Chrome by the
                        // host preference learner, since LightPanda lacks the
                        // TLS/header fingerprint to clear them.
                        let msg = if let Some(v) = vendor_block {
                            format!("{} returned a vendor anti-bot block ({v})", renderer.name())
                        } else if is_status_blocked {
                            format!(
                                "{} returned HTTP {} (treated as blocked)",
                                renderer.name(),
                                annotated.status_code
                            )
                        } else if is_bot_wall {
                            format!(
                                "{} returned a generic anti-bot interstitial",
                                renderer.name()
                            )
                        } else {
                            format!(
                                "{} returned an anti-bot block ({}: {})",
                                renderer.name(),
                                antibot.signal.class_name(),
                                antibot.reason
                            )
                        };
                        last_error = Some(CrwError::RendererError(msg));
                    }
                    annotated.warnings.push(attempt_warning.clone());
                    annotated.warning = Some(match annotated.warning {
                        Some(prev) => format!("{prev}; {attempt_warning}"),
                        None => attempt_warning.clone(),
                    });
                    thin_result = Some(match thin_result {
                        None => annotated,
                        Some(existing) => {
                            // Prefer the larger HTML when stitching thin
                            // results — a later renderer (e.g. chrome) often
                            // returns a CAPTCHA shell that, while small,
                            // contains anti-bot markers absent from an even
                            // smaller earlier shell. Diagnostics & block
                            // detection then have something to match on.
                            let (mut keeper, dropped) =
                                if annotated.html.len() > existing.html.len() {
                                    (annotated, existing)
                                } else {
                                    (existing, annotated)
                                };
                            keeper.warnings.push(attempt_warning.clone());
                            keeper.warning = Some(match keeper.warning {
                                Some(prev) => format!("{prev}; {attempt_warning}"),
                                None => attempt_warning,
                            });
                            // Carry over any extra warnings from the dropped
                            // attempt so debug output stays complete.
                            for w in dropped.warnings {
                                if !keeper.warnings.contains(&w) {
                                    keeper.warnings.push(w);
                                }
                            }
                            keeper
                        }
                    });
                }
                // The SSRF policy refused the destination (main-frame block or landing
                // check): no later tier may retry it, and it is no tier's fault.
                Err(e) if is_policy_refusal(&e) => {
                    attempts::record_error(renderer.name(), &e, attempt_start);
                    if let Some(g) = probe_guard.take() {
                        g.disarm();
                    }
                    return Err(e);
                }
                Err(e) => {
                    // A replayed hedge leg was already logged as `hedge leg failed`,
                    // and already recorded as an attempt by the hedge.
                    if !was_replayed {
                        attempts::record_error(renderer.name(), &e, attempt_start);
                        tracing::warn!(
                            renderer = renderer.name(),
                            "JS renderer failed: {e}",
                            e = LogErr(&e),
                        );
                    }
                    let err_kind = classify_renderer_error(&e);
                    last_failover_reason = Some(err_kind.clone());
                    if let Some(k) = trackable {
                        let was_timeout = matches!(e, CrwError::Timeout(_));
                        // Reaching this arm means the renderer errored with no
                        // response to inspect. That used to be read as proof the
                        // TIER is sick, and the outcome went to the global window
                        // as well as the host one. It is not proof: a dead origin
                        // produces exactly the same shape. Six hours of production
                        // held 24 net::ERR_ABORTED, 10 PeerFailedVerification,
                        // 5 ERR_CERT_DATE_INVALID, 3 ERR_CONNECTION_RESET,
                        // 2 ERR_CONNECTION_REFUSED and 2 CouldntConnect, every one
                        // of them the target's fault and every one advancing the
                        // global window. Two of the four observed global trips came
                        // from here, with the cause logged 0.6ms and 0.2ms earlier.
                        //
                        // An origin failure says nothing about this tier, because
                        // every tier egressing from this box sees the same thing.
                        // That is the same reasoning `SiteBlocked` already rests
                        // on, and `record_scoped_outcome` exists for exactly it.
                        //
                        // The Timeout arm is excluded deliberately: a hung CDP pool
                        // also times out, and that IS a tier signal. It is what
                        // still catches a renderer that is genuinely down.
                        let outcome =
                            classify_outcome(false, false, was_timeout, false, &attempt_ctx);
                        let global =
                            (!(is_origin_fault_for_breaker(&e) && !was_timeout)).then_some(outcome);
                        self.breakers
                            .record_scoped_outcome(&host, k, global, Some(outcome))
                            .await;
                        if k == RendererKind::Lightpanda {
                            let _ = self.preferences.record_failure(&host, &err_kind).await;
                        }
                    }
                    if let Some(g) = probe_guard.take() {
                        g.disarm();
                    }
                    last_error = Some(e);
                    continue;
                }
            }
        }
        // Leak-through fallback: every renderer was rejected by the global
        // breaker, but the host itself has no failures recorded. Rather
        // than fail the request outright (which is what made the bench
        // shed ~12% on broad lightpanda outages), give one renderer a
        // single attempt without recording its outcome to the global
        // window. The host tier still records, so a host that's actually
        // broken trips its own breaker on the next attempt.
        // Trigger when every chain attempt failed outright (no thin_result,
        // no Ok return) AND at least one renderer was skipped by the global
        // breaker. Common case: lightpanda runs and errors, chrome gets
        // globally rejected → without leak we'd return error even though
        // chrome's host breaker is clean and would likely succeed.
        //
        // Skip when the request deadline is already (near-)exhausted:
        // entering a renderer with <500ms budget produced 37/128 of the
        // first leak run's failures as "Timeout after 1-2ms" — the
        // attempt cannot succeed and just consumes a CDP connection.
        // (Same reasoning now guards the main ladder loop; see MIN_TIER_BUDGET.)
        if thin_result.is_none()
            && !breaker_skipped.is_empty()
            && !is_user_pinned
            && deadline.remaining() >= MIN_TIER_BUDGET
        {
            for renderer in &renderers_snapshot {
                let kind = renderer_kind_for(renderer.name());
                let trackable = kind.filter(|_| !host.is_empty());
                let Some(k) = trackable else { continue };
                if !breaker_skipped.contains(&k) {
                    continue;
                }
                let permit = self.breakers.try_acquire_host_only(&host, k).await;
                if permit == Permit::Rejected {
                    continue;
                }
                // That acquire awaits; re-check the budget before dispatching so the
                // floor above is not merely advisory (same TOCTOU as the serial loop).
                if deadline.remaining() < MIN_TIER_BUDGET {
                    continue;
                }
                tracing::info!(
                    renderer = renderer.name(),
                    host = %host,
                    "global breaker open, host clean — leaking through one attempt"
                );
                metrics()
                    .render_route_decision_total
                    .with_label_values(&[k.as_str(), "leakThrough"])
                    .inc();
                let attempt_ctx = {
                    let remaining = deadline.remaining();
                    let tier_budget = self.tier_timeouts.get(&k).copied().unwrap_or(remaining);
                    AttemptContext::capture(remaining, tier_budget)
                };
                let att_t0 = std::time::Instant::now();
                let res = renderer.fetch(url, headers, wait_for_ms, deadline).await;
                match res {
                    Ok(mut result) => {
                        // One shared classification instead of four hand-rolled
                        // detector calls: it feeds the accept gate, the breaker
                        // outcome, and the recovery-arm flags below.
                        let cls = self.classify_js_attempt(&result);
                        let text_len = cls.text_len;
                        let truncated = result.truncated;
                        // The ladder ran nothing, so the recovery arm's flags are
                        // still false and it could not fire even though this
                        // attempt just proved the page is walled. Seed BOTH — a
                        // lone `hard_block` would fire the slow residential tier
                        // on a fingerprint wall it cannot clear (the regression
                        // ff09f30 was tuned against: success -2pp, p90 +69%).
                        saw_hard_block |= cls.hard_block;
                        saw_unrecoverable_wall |= cls.unrecoverable_wall;
                        saw_non_cf_wall |= cls.non_cf_wall;
                        // A large CF challenge shell has body text > 50 and no
                        // placeholder/failed marker, so guard it explicitly or it
                        // would leak through this path as success. Same for a
                        // generic bot wall (a Wikimedia ban shell clears the text
                        // threshold) and a vendor block.
                        //
                        // Body detectors only — deliberately NOT `cls.acceptable`,
                        // which also rejects `is_status_blocked` and would discard
                        // a 403 that carries the real page. That behaviour is
                        // intentional (see `crw_crawl::single`).
                        let content_ok = text_len >= Self::MIN_RENDERED_TEXT_LEN
                            && !cls.is_placeholder
                            && cls.failed_render.is_none()
                            && !cls.is_bot_wall
                            && cls.vendor_block.is_none()
                            // Covers the CF interstitial AND the vendor walls that
                            // `classify` recognises from visible text alone (a
                            // PerimeterX/Imperva page with no SDK marker), which
                            // clear the 50-char threshold and evade the two lighter
                            // detectors above.
                            //
                            // Deliberately NOT the broader `cls.antibot_blocked`:
                            // `classify` returns GenericBlock for ANY 403 with a
                            // non-data body regardless of how substantial it is
                            // (`antibot.rs`), so gating on it would discard a 403
                            // that carries the real page — which is accepted on
                            // purpose (see `crw_crawl::single`).
                            && !cls.unrecoverable_wall;
                        attempts::record(
                            renderer.name(),
                            if content_ok {
                                AttemptResult::Accepted
                            } else {
                                AttemptResult::Rejected
                            },
                            (!content_ok).then(|| cls.rejection().as_str()),
                            Some(result.status_code),
                            Some(text_len),
                            att_t0,
                        );
                        // Same rule as the serial loop: a wall is not this tier's
                        // fault. Without it the leak arm — which runs precisely
                        // when breakers are already stressed — keeps advancing the
                        // host window that F1 exists to protect.
                        let outcome = classify_outcome(
                            content_ok,
                            truncated,
                            false,
                            cls.hard_block && self.has_recovery_tier,
                            &attempt_ctx,
                        );
                        // Record host only — global stays untouched so the
                        // existing trip can finish its cooldown naturally.
                        self.breakers
                            .record_scoped_outcome(&host, k, None, Some(outcome))
                            .await;
                        if content_ok {
                            result.credit_cost = credit_for(k);
                            result.render_decision =
                                Some(RenderDecision::AutoDefault { chosen: k });
                            return Ok(result);
                        }
                        // Thin/placeholder/blocked on the leak path → fall through
                        // to the normal "no JS renderer" return below.
                        //
                        // Keep the body as the thin candidate rather than dropping
                        // it. The tail returns `Err(last_error)` when `thin_result`
                        // is None, and the `render_js = true` branch propagates that
                        // straight to the caller — it has no "JS failed, fall back to
                        // the HTTP body" net, unlike the auto branch. Dropping a
                        // rejected body would therefore turn a response this path
                        // used to return as `Ok` into a 5xx; `classify_block`
                        // downstream still surfaces it as blocked and suppresses
                        // billing, which is the pre-existing contract.
                        // `best-result-wins` is unaffected: the leak arm only runs
                        // when `thin_result` is None.
                        last_error = Some(CrwError::RendererError(format!(
                            "leak attempt on {} returned thin content (text_len={text_len})",
                            renderer.name()
                        )));
                        thin_result = Some(result);
                        break;
                    }
                    Err(e) => {
                        attempts::record_error(renderer.name(), &e, att_t0);
                        let was_timeout = matches!(e, CrwError::Timeout(_));
                        // No response body to inspect → a genuine tier signal.
                        let outcome =
                            classify_outcome(false, false, was_timeout, false, &attempt_ctx);
                        self.breakers
                            .record_scoped_outcome(&host, k, None, Some(outcome))
                            .await;
                        last_error = Some(e);
                        break;
                    }
                }
            }
        }

        // Phase 2 (latency-qn): gated auto-egress recovery. chrome_proxy was held
        // out of the ladder; fire it ONCE iff the ladder hit a hard block AND the
        // deadline can still absorb a full chrome_proxy attempt (so it never
        // causes a timeout the baseline wouldn't have — the failure mode the
        // naive always-on ladder tier showed: success −2pp, p90 +69%).
        // best-result-wins: never replace usable content with an empty retry.
        //
        // CF-challenge routing: a managed Turnstile challenge cannot be cleared
        // by chrome_proxy (default Chrome fingerprint), so route it STRAIGHT to
        // the cloak recovery arm and suppress chrome_proxy for it. Re-detect the
        // signal once from `thin_result` (the richest-HTML thin body; a CF
        // challenge is 100-300KB so it wins the size race) — this covers both
        // the serial and hedge paths without threading a new bool. `route_to_cloak`
        // is a cfg-const that folds to `false` in a lean build → chrome_proxy
        // firing is byte-identical there.
        #[cfg(feature = "cloak")]
        let saw_cf_challenge = thin_result
            .as_ref()
            .map(|r| detector::looks_like_cloudflare_challenge(&r.html))
            .unwrap_or(false);
        let route_to_cloak = {
            #[cfg(feature = "cloak")]
            {
                // `!cloak_attempted`: if the pre-ladder cloak-first hint already
                // fired a cloak attempt this request, do NOT fire the recovery arm
                // again (one page, one cloak permit).
                saw_cf_challenge && cloak_permitted && self.cloak_arm.is_some() && !cloak_attempted
            }
            #[cfg(not(feature = "cloak"))]
            {
                let _ = cloak_attempted;
                let _ = cloak_permitted;
                let _ = self.cloak_opt_in_only;
                let _ = self.cloak_recover_on_cf;
                let _ = self.cloak_after_egress;
                false
            }
        };
        // Set by the auto-egress arm when its OWN body is a Cloudflare
        // challenge. That is the case `route_to_cloak` structurally cannot see:
        // it is decided from the ladder's body, above, and on an origin that
        // WAF-blocks datacenter IPs the challenge only appears once the request
        // comes from a residential exit.
        #[cfg(feature = "cloak")]
        let mut arm_uncovered_cf = false;
        if let Some(r) = residential_fallback.take() {
            let r_ok = !detector::looks_like_cloudflare_challenge(&r.html)
                && Self::residential_body_ok(&r);
            if Self::arm_result_replaces_keeper(r_ok, &r, thin_result.as_ref()) {
                thin_result = Some(r);
            }
        }
        if let Some(arm) = auto_egress_arm {
            let kind = RendererKind::ChromeProxy;
            // chrome_proxy is default-Chrome + residential IP: it recovers
            // IP-reputation blocks (429 / IP-ban 403 / generic bot walls / CF
            // error-1020 / Wikimedia origin bans) but CANNOT clear a
            // fingerprint-vendor challenge — CF managed challenge, DataDome,
            // PerimeterX, Kasada, Akamai, Imperva — which needs the stealth
            // (camoufox/cloak) tier. Firing the slow residential tier on those
            // just burns the deadline (the p90 regression this arm was tuned
            // against: success −2pp, p90 +69%), so suppress it there.
            // `saw_unrecoverable_wall` is tracked at detection time across the
            // serial and hedge paths (see `is_fingerprint_vendor_wall`); it works
            // in a lean (no-cloak) build where `route_to_cloak` is always false,
            // and unlike re-detecting from `thin_result` it can't miss a small
            // vendor shell that the largest-HTML stitch dropped mid-chain.
            //
            // Load-shed (non-blocking, mirrors the cloak arm): the residential
            // pool blocking-acquires ~pool_size slots, so a burst of
            // datacenter-blocked URLs (batch/crawl) would otherwise queue every
            // page on it for up to the SaaS 120s timeout and collapse co-tenant
            // throughput. No permit → skip recovery and return the block. There is
            // deliberately NO `deadline.remaining()` gate: the ladder leaves the
            // shared deadline near-exhausted (~2s of a 15s scrape deadline), which
            // starved the arm below any floor and is exactly why it never fired.
            //
            // The `arm_sem == chrome_proxy conn_semaphore == chrome_proxy_pool_size()`
            // sizing (decoupled from the general `pool_size`, see
            // `Config::chrome_proxy_pool_size`) makes
            // "a permit implies a free pool slot" hold on the managed prod path,
            // where `chrome_proxy` is arm-EXCLUSIVE (`!proxy_active` retained it out
            // of the ladder). In a mixed self-host config that ALSO runs
            // `chrome_proxy` in-ladder (a per-request proxy / pin / screenshot), an
            // arm can win a permit yet briefly wait on `conn_semaphore` behind
            // in-ladder traffic — still bounded by the arm's own ~12s fetch timeout,
            // never a deadlock or a 120s queue.
            // A request that opted into the metered tier is not held back by a
            // host breaker that traffic without the opt-in opened: under the
            // opt-in gate those requests book a wall as RenderError (they may
            // not continue to cloak), and letting that close the arm would
            // stop the paying request from ever uncovering the challenge.
            #[cfg(feature = "cloak")]
            let opted_after_egress = self.cloak_opt_in_only
                && cloak_permitted
                && self.cloak_after_egress
                && self.cloak_arm.is_some();
            #[cfg(not(feature = "cloak"))]
            let opted_after_egress = false;
            // A Cloudflare challenge with no other vendor wall is probed on the
            // host's second challenge within the TTL (`cf_seen_hosts`), at most
            // twice per host per TTL through two different exits; a host neither
            // clears lands in `cf_walled_hosts` so later URLs skip it. Measured from the
            // prod IP (2026-11-16): chrome_proxy cleared diyfpv.com, manuals.plus
            // and getfpv.com, not robotshop.com or robu.in.
            // Unlike the rest of the arm, the probe is deadline-gated: on a short
            // deadline it would run ~20 s past the caller for a wall it often
            // cannot clear.
            let cf_probe = saw_unrecoverable_wall && !saw_non_cf_wall;
            let cf_seen_before =
                cf_probe && !host.is_empty() && self.cf_seen_hosts.should_proxy(&host).await;
            if cf_probe && !host.is_empty() && !cf_seen_before {
                self.cf_seen_hosts.note_block(&host).await;
            }
            let wall_allows_arm = !saw_unrecoverable_wall
                || (cf_seen_before
                    && deadline.remaining() >= Duration::from_millis(CHROME_PROXY_ARM_BUDGET_MS)
                    && !self.cf_walled_hosts.should_proxy(&host).await);
            // Never a second run of the caller's actions: if Chrome's body is one they
            // already ran on, replaying them on the residential exit could submit a
            // form twice. A wall Chrome skipped them on (`actions: None`) still gets
            // the arm, where they run once.
            let actions_already_ran =
                actions_requested() && thin_result.as_ref().is_some_and(|r| r.actions.is_some());
            let arm_has_time =
                !deadline.is_hard() || chrome_proxy_arm_budget(&deadline) >= CHROME_PROXY_ARM_MIN;
            let arm_wanted = saw_hard_block
                && !actions_already_ran
                && !chain.contains(&kind)
                && !route_to_cloak
                && wall_allows_arm
                // Same exemption as the breaker: an opted-in cloak request still
                // needs the arm to uncover the challenge that opens cloak.
                && (opted_after_egress || !self.residential_held_hosts.should_proxy(&host).await)
                && (opted_after_egress || !self.breakers.host_for(&host, kind).await.is_open());
            // Wanted, but the caller's own deadline leaves too little for a
            // residential attempt: no permit, no probe claim, no traffic.
            if arm_wanted && !arm_has_time {
                metrics()
                    .render_route_decision_total
                    .with_label_values(&[kind.as_str(), "armDeadline"])
                    .inc();
                tracing::info!(
                    host = %host,
                    remaining_ms = deadline.remaining().as_millis() as u64,
                    "chrome_proxy arm skipped: caller deadline",
                );
                attempts::record_skip(kind.as_str(), "budget");
            }
            let arm_wanted = arm_wanted && arm_has_time;
            let arm_permit = if arm_wanted {
                self.chrome_proxy_arm_sem.clone().try_acquire_owned().ok()
            } else {
                None
            };
            if arm_wanted && arm_permit.is_none() {
                // Wanted to recover but the residential pool was saturated — shed
                // (return the block) rather than queue. Counted so the shed rate is
                // observable: a rising `armShed` is the signal the chrome_proxy pool
                // is undersized under sustained hard-block load.
                metrics()
                    .render_route_decision_total
                    .with_label_values(&[kind.as_str(), "armShed"])
                    .inc();
                attempts::record_skip(kind.as_str(), "shed");
            }
            if let Some(_permit) = arm_permit {
                chain.push(kind);
                if cf_probe {
                    metrics()
                        .render_route_decision_total
                        .with_label_values(&[kind.as_str(), "cfProbe"])
                        .inc();
                    // Claim before firing: concurrent requests on the same host
                    // see the claim and skip the probe, so a batch pays one probe
                    // per host per TTL, not a poolful. Released on success below.
                    if !host.is_empty() {
                        self.cf_walled_hosts.note_block(&host).await;
                    }
                }
                let entry = self.pick_proxy_for_url(url);
                // Its own budget (not the exhausted shared deadline) so the
                // residential connect + nav + render can actually complete;
                // under a deadline the caller set itself it ends with that
                // deadline (`chrome_proxy_arm_budget`). Effective
                // render budget is min(this, chrome_nav_budget_ms). Read again
                // here, after the lookups above, so their wait is not added on
                // top of the grace.
                let arm_budget = chrome_proxy_arm_budget(&deadline);
                let arm_deadline = crw_core::Deadline::now_plus(arm_budget);
                let arm_started = std::time::Instant::now();
                // The caller's own deadline cut this run short of the full
                // budget. A failure it ran out of time on then says nothing
                // about the host or the exit (a cut-off render of a page that
                // clears in 12 s looks like a wall), so it must not hold the
                // host, strike its exit or count on its breakers: those verdicts
                // apply to every later request, default deadlines included. A
                // wall that rendered in full, and every success, still count.
                // The second of slack keeps a run that got all but a few
                // milliseconds of its budget counted as the tier's.
                let arm_clamped = arm_budget + Duration::from_secs(1)
                    < Duration::from_millis(CHROME_PROXY_ARM_BUDGET_MS);
                // A fresh sticky exit, remembered for the host if it serves the
                // page (see `residential_hosts`).
                let sessid = format!("crp{:016x}", rand::random::<u64>());
                let attempt = REQUEST_PROXY_SESSION
                    .scope(
                        Some(sessid.clone()),
                        REQUEST_PROXY
                            .scope(entry, arm.fetch(url, headers, wait_for_ms, arm_deadline)),
                    )
                    .await;
                match attempt {
                    Ok(r) => {
                        // Block detection is load-bearing here, not defensive: a
                        // residential exit can land in the SAME ban range as the
                        // box (or be challenged on its own), and this gate drives
                        // both the ChromeProxy breaker outcome and `better` below.
                        // Without it a ban shell is recorded Success — so the arm
                        // keeps firing on a host it provably cannot serve — and,
                        // being larger than the ladder's thin result, replaces it.
                        // CF is checked too: a managed challenge is 100-300KB and
                        // evades the size-capped vendor detector.
                        // Hoisted out of the `&&` chain below rather than read
                        // off it: `r_ok` short-circuits, and the CF check was
                        // its LAST term, so a small challenge shell (which
                        // carries "Enable JavaScript and cookies to continue",
                        // verbatim in the generic-wall phrase list) exits at
                        // `looks_like_generic_bot_wall` and never reaches it.
                        // Reading the verdict off `!r_ok` instead would be
                        // worse: that is true for a DataDome shell, a vendor
                        // wall, a placeholder and anything under the text
                        // floor, and would buy every one of them a cold
                        // interactive solve.
                        let r_cf_challenge = detector::looks_like_cloudflare_challenge(&r.html);
                        let r_ok = !r_cf_challenge && Self::residential_body_ok(&r);
                        attempts::record(
                            kind.as_str(),
                            if r_ok {
                                AttemptResult::Accepted
                            } else {
                                AttemptResult::Rejected
                            },
                            (!r_ok).then_some(if r_cf_challenge {
                                FailoverErrorKind::CloudflareChallenge.as_str()
                            } else {
                                "armRejected"
                            }),
                            Some(r.status_code),
                            att_text_len(&r.html),
                            arm_started,
                        );
                        // A body the caller's deadline cut off before it settled
                        // (`arm_clamped` and the nav budget fired): a rendered
                        // wall is still a verdict, a half-loaded page is not.
                        let cut_off = arm_clamped && r.truncated;
                        tracing::info!(
                            host = %host,
                            budget_ms = arm_budget.as_millis() as u64,
                            hard = deadline.is_hard(),
                            elapsed_ms = arm_started.elapsed().as_millis() as u64,
                            ok = r_ok,
                            truncated = r.truncated,
                            cf_probe,
                            "chrome_proxy arm",
                        );
                        // The challenge this arm uncovered is the ONLY thing
                        // that can open the cloak gate below. Set under cfg so
                        // the lean build neither binds nor assigns it.
                        #[cfg(feature = "cloak")]
                        {
                            if r_cf_challenge {
                                arm_uncovered_cf = true;
                                // Counted whether or not the flag is on, so the
                                // prod-wide arrival rate of this shape is readable
                                // on real traffic BEFORE the route is enabled.
                                metrics()
                                    .render_route_decision_total
                                    .with_label_values(&[
                                        RendererKind::Cloak.as_str(),
                                        "afterEgressEligible",
                                    ])
                                    .inc();
                            }
                        }
                        if r_ok && !host.is_empty() {
                            // Status-aware: a 401/403 login page with text is
                            // `r_ok` but not a page worth remembering the tier for.
                            // Not while the host is held: an arm let through the
                            // hold (opted-in cloak, or one already in flight when
                            // the hold landed) must not re-arm residential-first
                            // and restart the loop the hold exists to break.
                            let acceptable = self.classify_js_attempt(&r).acceptable;
                            // Any acceptable residential serve is a win, remembered
                            // or not (a status-only recovery is never remembered):
                            // it raises the host's hold limit, nothing else.
                            if acceptable {
                                self.exit_strikes.note_win(&host).await;
                            }
                            if self.ladder_failure_persists(thin_result.as_ref())
                                && acceptable
                                && !self.residential_held_hosts.should_proxy(&host).await
                            {
                                self.residential_hosts.remember(&host, sessid).await;
                            }
                            if cf_probe {
                                // Failures are NOT reset by a win: they expire
                                // with the window, so a host that alternates win
                                // and miss still reaches its hold.
                                self.cf_walled_hosts.forget(&host).await;
                            }
                        } else if cf_probe && !host.is_empty() {
                            self.note_cf_probe_failure(&host).await;
                        } else if !host.is_empty() && !cut_off && self.residential_body_walled(&r) {
                            // A non-Cloudflare wall the exit could not clear. Only
                            // a wall body counts: a thin page, a failed render or
                            // a 404 is the URL, and a timeout or tunnel error is
                            // the provider, never a reason to hold the host.
                            if self.note_exit_failure(&host).await.1 {
                                self.residential_held_hosts.note_block(&host).await;
                            }
                        }
                        if !host.is_empty() {
                            // Same split as the other content verdicts: success
                            // globally, the page judgement host-only. This arm had
                            // no SiteBlocked path at all, so a wall it could not
                            // clear was booked as a renderer fault unconditionally.
                            if r_ok {
                                self.breakers
                                    .record_outcome(&host, kind, BreakerOutcome::Success)
                                    .await;
                            } else {
                                // A wall is not a renderer fault. `SiteBlocked`
                                // exists for exactly this (see `breaker.rs`: an
                                // anti-bot wall, a vendor block or a Cloudflare
                                // interstitial "says nothing about tier
                                // health") and is the one outcome that neither
                                // fails nor advances the window.
                                //
                                // Load-bearing rather than tidiness: now that
                                // the challenge this arm uncovers opens the
                                // cloak gate, booking it `RenderError` would
                                // open the ChromeProxy host breaker after ~50
                                // walled pages (min_calls 50, failure rate
                                // 0.80). `arm_wanted` would go false, the arm
                                // would stop firing, and the challenge would
                                // stop being uncovered: the recovery would
                                // switch itself off on exactly the hosts it
                                // exists for, and the better it worked the
                                // faster it would happen.
                                // Only the CF-challenge shape, and only while the
                                // flag routes it onward: a DataDome or PerimeterX
                                // wall must still open the ChromeProxy host breaker
                                // after 50 calls (cloak never fires for those), or a
                                // crawl of such a host pays ladder + 20s residential
                                // Chrome on every page instead of 50. With the flag
                                // off this is the same RenderError call as before.
                                let cf_routed_onward = {
                                    #[cfg(feature = "cloak")]
                                    {
                                        r_cf_challenge
                                            && self.cloak_after_egress
                                            && cloak_permitted
                                            && self.cloak_arm.is_some()
                                    }
                                    #[cfg(not(feature = "cloak"))]
                                    {
                                        false
                                    }
                                };
                                let verdict = if cf_routed_onward {
                                    BreakerOutcome::SiteBlocked
                                } else if cut_off {
                                    BreakerOutcome::DeadlineClamped
                                } else {
                                    BreakerOutcome::RenderError
                                };
                                self.breakers
                                    .record_scoped_outcome(&host, kind, None, Some(verdict))
                                    .await;
                            }
                        }
                        // best-result-wins vs the ladder's thin_result: ONLY take
                        // the proxy result if it is content-OK (red line: a thin/
                        // empty proxy result must never turn a baseline Err into an
                        // Ok(empty), nor replace a usable thin_result). The `None`
                        // case is gated on r_ok too, else an all-tiers-errored run
                        // would ship an empty proxy body as success.
                        let better =
                            Self::arm_result_replaces_keeper(r_ok, &r, thin_result.as_ref());
                        if self.latency_breakdown {
                            tracing::info!(
                                target: "latency_breakdown",
                                url = %LogUrl(&url),
                                tier = "chrome_proxy",
                                ok = r_ok,
                                consumed = better,
                                "auto_egress fired",
                            );
                        }
                        if better {
                            thin_result = Some(r);
                        }
                    }
                    Err(e) => {
                        attempts::record_error(kind.as_str(), &e, arm_started);
                        tracing::info!(
                            host = %host,
                            budget_ms = arm_budget.as_millis() as u64,
                            hard = deadline.is_hard(),
                            elapsed_ms = arm_started.elapsed().as_millis() as u64,
                            ok = false,
                            cf_probe,
                            error = %LogErr(&e),
                            "chrome_proxy arm",
                        );
                        if cf_probe && !host.is_empty() {
                            // Every probe that did not serve the page spends one
                            // of the host's two probes per TTL, an error too. A
                            // tunnel error used to release the claim without
                            // counting, so robotshop.com took a third probe 60 s
                            // after its second (bench 2026-11-18).
                            self.note_cf_probe_failure(&host).await;
                            tracing::info!(
                                host = %host,
                                error = %e,
                                "cloudflare probe failed",
                            );
                        }
                        if !host.is_empty() {
                            // Same split as the cloak-first arm: a body the tier
                            // returned and we rejected is the page's verdict, an
                            // unreachable sidecar or proxy is ours. The predicate
                            // matches only cloak's own content messages, so this
                            // arm keeps recording a real transport failure
                            // globally.
                            //
                            // A timeout inside a budget the caller's own deadline
                            // cut (`arm_clamped`) is that deadline's doing, not the
                            // tier's (the ladder books it the same way). Counted,
                            // short-deadline callers could switch the arm off for
                            // the host, or globally for every host. Runs on the
                            // full budget still feed both breakers.
                            let outcome = if arm_clamped && matches!(e, CrwError::Timeout(_)) {
                                BreakerOutcome::DeadlineClamped
                            } else {
                                BreakerOutcome::ConnectionError
                            };
                            let global = (!is_cloak_content_verdict(&e)).then_some(outcome);
                            self.breakers
                                .record_scoped_outcome(&host, kind, global, Some(outcome))
                                .await;
                        }
                        if self.latency_breakdown {
                            tracing::info!(
                                target: "latency_breakdown",
                                url = %LogUrl(&url),
                                tier = "chrome_proxy",
                                error = %LogErr(&e),
                                "auto_egress fired (error)",
                            );
                        }
                    }
                }
            }
        }

        // Cloak Turnstile recovery arm — fired ONLY on a detected CF challenge,
        // with a DECOUPLED floor (`CLOAK_ARM_FLOOR_MS`, one cold solve) so it can
        // arm even though the per-attempt budget is larger. Load-shed via
        // `cloak_sem` (non-blocking); pre-fire read-only breaker check; and
        // best-result-wins IDENTICAL to the chrome_proxy arm above so an Err/thin
        // cloak result never turns the baseline CF-block into Ok(empty).
        //
        // Second entry (`cloak_after_egress`, default off): the auto-egress arm
        // uncovered a challenge the ladder could not see, because the origin
        // WAF-blocks datacenter IPs and only serves the challenge to the
        // residential exit. `!cloak_attempted` is repeated here deliberately: it
        // is a conjunct INSIDE `route_to_cloak`, so an `||` that omitted it would
        // let a cloak-first request fire a second permit and a second cold solve
        // on the same page.
        #[cfg(feature = "cloak")]
        let cloak_after_egress_route = arm_uncovered_cf
            && self.cloak_after_egress
            && cloak_permitted
            && self.cloak_arm.is_some()
            && !cloak_attempted;
        #[cfg(feature = "cloak")]
        // Never for browser actions: cloak replays the page over HTTP, so its body
        // would come back with the caller's list silently not applied. Nor for
        // `network`: cloak captures no responses, so the result would read as
        // "nothing matched". Nor for `dismissCookies`: the banner would come back
        // with no reject attempted.
        if (route_to_cloak || cloak_after_egress_route)
            && !actions_requested()
            && !network_requested()
            && !dismiss_cookies_requested()
            && let Some(arm) = &self.cloak_arm
        {
            let kind = RendererKind::Cloak;
            let floor = std::time::Duration::from_millis(crw_core::config::CLOAK_ARM_FLOOR_MS);
            let deadline_ok = deadline.remaining() >= floor;
            // `cloak_recover_on_cf` relaxes the entry gate itself (not just the
            // `Deadline` passed to `.fetch()` below) — reproducing the original
            // starvation bug is exactly "permit gated on `deadline_ok`, fetch
            // deadline relaxed": the permit would still never be acquired under
            // a small SaaS deadline. `cloak_sem` load-shed and the per-host
            // breaker check are unchanged either way (mirrors `arm_wanted` in
            // the chrome_proxy arm above, breaker-open excluded from "wanted"
            // so it isn't double-counted against `armShed`).
            let budget_ok = self.cloak_recover_on_cf || deadline_ok;
            let breaker_open = budget_ok && self.breakers.host_for(&host, kind).await.is_open();
            let wanted = budget_ok && !breaker_open;
            if !wanted {
                attempts::record_skip(
                    kind.as_str(),
                    if breaker_open {
                        "breakerOpen"
                    } else {
                        "budget"
                    },
                );
            }
            let permit = if wanted {
                self.cloak_sem.clone().try_acquire_owned().ok()
            } else {
                None
            };
            if wanted && permit.is_none() {
                // Wanted to recover but the cloak pool was saturated — shed
                // rather than queue. Mirrors the chrome_proxy arm's `armShed`
                // so the A/B is measurable.
                metrics()
                    .render_route_decision_total
                    .with_label_values(&[kind.as_str(), "armShed"])
                    .inc();
                attempts::record_skip(kind.as_str(), "shed");
            }
            if let Some(_permit) = permit {
                chain.push(kind);
                // Fresh, decoupled budget when the shared deadline can't clear
                // the floor and the caller opted in: a cold Turnstile solve
                // needs ~21-40s regardless of how little of the shared deadline
                // is left. Reuses the shared deadline unchanged otherwise (byte
                // identical to today when it still clears the floor).
                // The fresh budget is the larger of the constant and the
                // configured cloak tier timeout, so `CLOAK_TIMEOUT_MS` is a
                // real knob here. And it is taken whenever the SHARED
                // remainder cannot fit a whole mint, not only under the 24s
                // floor: the sidecar refuses to start a mint it cannot finish
                // (its guard is sized to echo + launch + solve + close), so a
                // shared remainder in the band between the floor and a full
                // mint would hand it a budget it declines, where a remainder
                // under the floor already gets a full fresh one. That band
                // would be strictly worse than being under the floor.
                let fresh_budget =
                    std::time::Duration::from_millis(crw_core::config::CLOAK_ARM_RECOVER_BUDGET_MS)
                        .max(
                            self.tier_timeouts
                                .get(&RendererKind::Cloak)
                                .copied()
                                .unwrap_or_default(),
                        );
                let arm_deadline = if deadline.remaining() >= fresh_budget {
                    deadline
                } else {
                    crw_core::Deadline::now_plus(fresh_budget)
                };
                metrics()
                    .render_route_decision_total
                    .with_label_values(&[
                        kind.as_str(),
                        // Split so the new entry is measurable on its own: the
                        // whole reason this change exists is that a "cloak
                        // fired" counter could not tell anyone WHICH route fired,
                        // and production had been serving zero cloak requests
                        // without that being visible.
                        if cloak_after_egress_route {
                            "firedAfterEgress"
                        } else {
                            "fired"
                        },
                    ])
                    .inc();
                let entry = self.pick_proxy_for_url(url);
                let att_t0 = std::time::Instant::now();
                let attempt = REQUEST_PROXY
                    .scope(entry, arm.fetch(url, headers, wait_for_ms, arm_deadline))
                    .await;
                match attempt {
                    Ok(r) => {
                        let r_ok = html_body_text_len(&r.html) >= Self::MIN_RENDERED_TEXT_LEN
                            && detector::looks_like_failed_render(&r.html).is_none()
                            && !detector::looks_like_loading_placeholder(&r.html)
                            && !detector::looks_like_cloudflare_challenge(&r.html)
                            // Same gap as the chrome_proxy arm: the stealth tier
                            // clears CF, but a DataDome / generic ban shell it
                            // cannot clear would otherwise ship as content.
                            && !detector::looks_like_generic_bot_wall(&r.html, r.truncated)
                            && detector::looks_like_vendor_block(&r.html).is_none();
                        attempts::record(
                            kind.as_str(),
                            if r_ok {
                                AttemptResult::Accepted
                            } else {
                                AttemptResult::Rejected
                            },
                            (!r_ok).then_some("armRejected"),
                            Some(r.status_code),
                            att_text_len(&r.html),
                            att_t0,
                        );
                        if !host.is_empty() {
                            // Same split as the other content verdicts: success
                            // globally, the page judgement host-only. This arm had
                            // no SiteBlocked path at all, so a wall it could not
                            // clear was booked as a renderer fault unconditionally.
                            if r_ok {
                                self.breakers
                                    .record_outcome(&host, kind, BreakerOutcome::Success)
                                    .await;
                            } else {
                                self.breakers
                                    .record_scoped_outcome(
                                        &host,
                                        kind,
                                        None,
                                        Some(BreakerOutcome::RenderError),
                                    )
                                    .await;
                            }
                        }
                        if r_ok {
                            metrics()
                                .render_route_decision_total
                                .with_label_values(&[kind.as_str(), "success"])
                                .inc();
                        }
                        let better =
                            Self::arm_result_replaces_keeper(r_ok, &r, thin_result.as_ref());
                        // Ungated, host-only (these paths can be person names
                        // and stdout leaves the box): the one line `docker logs`
                        // needs to tell WHICH route fired and whether it won.
                        // The metric above cannot say that per request.
                        tracing::info!(
                            host = %host,
                            route = if cloak_after_egress_route { "afterEgress" } else { "ladder" },
                            ok = r_ok,
                            consumed = better,
                            "cloak arm result"
                        );
                        if self.latency_breakdown {
                            tracing::info!(
                                target: "latency_breakdown",
                                url = %LogUrl(&url),
                                tier = "cloak",
                                ok = r_ok,
                                consumed = better,
                                "cloak recovery fired",
                            );
                        }
                        if better {
                            thin_result = Some(r);
                        }
                    }
                    Err(e) => {
                        attempts::record_error(kind.as_str(), &e, att_t0);
                        if !host.is_empty() && !is_cloak_budget_cut(&e) {
                            // Same split as the cloak-first arm: a body the tier
                            // returned and we rejected is the page's verdict, an
                            // unreachable sidecar or proxy is ours. The predicate
                            // matches only cloak's own content messages, so this
                            // arm keeps recording a real transport failure
                            // globally.
                            let global = (!is_cloak_content_verdict(&e))
                                .then_some(BreakerOutcome::ConnectionError);
                            self.breakers
                                .record_scoped_outcome(
                                    &host,
                                    kind,
                                    global,
                                    Some(BreakerOutcome::ConnectionError),
                                )
                                .await;
                        }
                        tracing::info!(
                            host = %host,
                            route = if cloak_after_egress_route { "afterEgress" } else { "ladder" },
                            error = %LogErr(&e),
                            "cloak arm result (error)",
                        );
                        if self.latency_breakdown {
                            tracing::info!(
                                target: "latency_breakdown",
                                url = %LogUrl(&url),
                                tier = "cloak",
                                error = %LogErr(&e),
                                "cloak recovery fired (error)",
                            );
                        }
                    }
                }
            }
        }

        // Return the best thin result if we have one, otherwise the last error.
        if let Some(mut result) = thin_result {
            // Stamp routing metadata on the soft-failure result too — callers
            // need to know which chain was attempted for debugging.
            if let Some(last) = chain.last().copied() {
                result.credit_cost = credit_for(last);
                result.render_decision = Some(RenderDecision::Failover {
                    chain: chain.clone(),
                    reason: last_failover_reason
                        .clone()
                        .unwrap_or(FailoverErrorKind::Other),
                });
            }
            // When the user hard-pinned a single renderer and it failed thin,
            // failover never ran — surface an actionable hint so callers (SaaS
            // playground, CLI, MCP) can show a banner instead of silently
            // returning broken markdown with `success: true`.
            if is_user_pinned
                && chain.len() == 1
                && let Some(pinned) = chain.first().copied()
            {
                let reason = last_failover_reason
                    .as_ref()
                    .map(|r| r.as_str())
                    .unwrap_or("unknown");
                let hint = format!(
                    "Pinned renderer '{}' returned a failed render ({}). Content may be unreliable. Retry with renderer=\"chrome\" or omit the renderer field for auto-failover.",
                    pinned.as_str(),
                    reason,
                );
                result.warnings.push(hint);
            }
            // A wall no tier could clear is not content. Every tier already
            // classified it — that verdict is exactly why the result landed in
            // `thin_result` instead of being accepted — and this was the one
            // place that discarded it: the interstitial went back stamped with a
            // page credit under `success: true`, so the caller paid for
            // "Checking your browser" and an agent read it as the page.
            //
            // Scoped deliberately to the generic phrase-list wall. A CF
            // challenge or a named vendor shell keeps shipping as a thin result:
            // those have their own recovery arms (cloak, chrome_proxy) that read
            // the body back, and `cloak_recover_on_cf_false_skips_arm_on_exhausted_deadline`
            // pins that shape. A genuinely thin but real page still ships too,
            // because returning the best available body is the point of this
            // tail; the recall invariant depends on that staying true.
            //
            // The verdict travels as DATA now, not as an error. It used to be
            // `CrwError::HttpError`, which `crw-server` maps to 502, so a target
            // refusing us was reported as our own gateway failing: the caller saw
            // "Bad Gateway", the SaaS booked `upstream_5xx`, and the watchdog
            // paged for a platform incident that was not happening.
            //
            // Returning `Ok` here does NOT mean the wall wins over a better body.
            // Every caller that has a fallback body demotes a walled ladder
            // result back to a ladder failure first (see
            // `demote_wall_to_ladder_failure`), which is the same preference the
            // error carried implicitly. Callers with no fallback, where the HTTP
            // tier failed outright, now get the verdict instead of a 502.
            if detector::looks_like_generic_bot_wall(&result.html, result.truncated) {
                result.block = Some(unclearable_wall_verdict());
            }
            Ok(result)
        } else {
            Err(redirect_loop_is_target_unreachable(
                url,
                last_error.unwrap_or_else(|| {
                    CrwError::RendererError("No JS renderer available".to_string())
                }),
            ))
        }
    }

    /// Check availability of all renderers.
    pub async fn check_health(&self) -> HashMap<String, bool> {
        let mut health = HashMap::new();
        health.insert("http".to_string(), self.http.is_available().await);
        for r in &self.js_renderers {
            health.insert(r.name().to_string(), r.is_available().await);
        }
        health
    }
}

/// Byte offset of the document's real `<body` opening tag, or `None` when it
/// has none. Skips comments and the content of raw-text elements, where a
/// literal `<body` is data, not markup.
fn find_body_open(html: &str) -> Option<usize> {
    const SKIPPED: [&str; 4] = ["script", "style", "template", "textarea"];
    let b = html.as_bytes();
    // `name` at `b[at..]`, case-insensitive, followed by a tag-name boundary.
    let tag_at = |at: usize, name: &str| {
        b.get(at..at + name.len())
            .is_some_and(|w| w.eq_ignore_ascii_case(name.as_bytes()))
            && matches!(
                b.get(at + name.len()),
                None | Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
            )
    };
    let find_from = |from: usize, needle: &[u8]| {
        b[from..]
            .windows(needle.len())
            .position(|w| w.eq_ignore_ascii_case(needle))
            .map(|i| from + i)
    };
    let mut i = 0;
    while let Some(off) = b[i..].iter().position(|&c| c == b'<') {
        let at = i + off;
        if b[at..].starts_with(b"<!--") {
            // From `at + 2` so the empty comments `<!-->` and `<!--->` close too.
            i = find_from(at + 2, b"-->")? + 3;
        } else if tag_at(at + 1, "body") {
            return Some(at);
        } else if let Some(name) = SKIPPED.iter().find(|n| tag_at(at + 1, n)) {
            // An unterminated raw-text element swallows the rest of the document.
            i = find_from(at + 1 + name.len(), format!("</{name}").as_bytes())? + 2;
        } else if b.get(at + 1).is_some_and(u8::is_ascii_alphabetic) {
            // Step over the whole tag: a `<script` or `<!--` inside a quoted
            // attribute value (`content="use the <script> tag"`) is text.
            let mut quote = None;
            let mut j = at + 1;
            while let Some(&c) = b.get(j) {
                match (quote, c) {
                    (None, b'>') => break,
                    (None, b'"' | b'\'') => quote = Some(c),
                    (Some(q), _) if c == q => quote = None,
                    _ => {}
                }
                j += 1;
            }
            i = (j + 1).min(b.len());
        } else {
            i = at + 1;
        }
    }
    None
}

/// Rough estimate of visible text length in an HTML document.
/// Strips tags and collapses whitespace. Used to detect "thin" renders
/// where a renderer returned HTML but failed to execute JavaScript.
pub fn html_body_text_len(html: &str) -> usize {
    // Extract body content if present, otherwise use entire HTML.
    //
    // The closing tag is searched from `start`, not from 0. Searching the whole
    // document finds the FIRST `</body>` anywhere, which on a page that mentions
    // the literal string before its real body — a script writing markup, an
    // escaped snippet in a docs page, plain malformed HTML — lands BEFORE the
    // opening tag. `&html[start..end]` then panics with
    // "byte range starts at 198294 but ends at 197897" and kills the request.
    // Seen in production 2026-08-11, 9 times in 30 minutes.
    //
    // The opening tag comes from `find_body_open`, which skips a `<body` inside
    // `<script>`, `<style>`, `<template>`, `<textarea>` or a comment. A plain
    // `find("<body")` lands on the first such mention: an ad or video loader in
    // `<head>` that writes `<body><script ...></script></body>` into an iframe
    // made the real body measure 0 characters, so a fully loaded page was
    // classified as a thin render and escalated to the next tier.
    //
    // When the scan finds nothing (an unterminated comment or raw-text element
    // swallowed the rest of the document) it falls back to the plain find, which
    // is what this function did before.
    let body = if let Some(start) = find_body_open(html).or_else(|| html.find("<body")) {
        let start = html[start..].find('>').map(|i| start + i + 1).unwrap_or(0);
        let end = html[start..]
            .find("</body>")
            .map(|i| start + i)
            .unwrap_or(html.len());
        &html[start..end]
    } else {
        html
    };
    // Strip tags crudely.
    let mut in_tag = false;
    let mut text_len = 0;
    let mut prev_ws = true;
    for ch in body.chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            if ch.is_whitespace() {
                if !prev_ws {
                    text_len += 1;
                    prev_ws = true;
                }
            } else {
                text_len += 1;
                prev_ws = false;
            }
        }
    }
    text_len
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::breaker::BreakerConfig;
    #[cfg(feature = "camoufox")]
    use crw_core::config::CamoufoxEndpoint;
    #[cfg(feature = "cdp")]
    use crw_core::config::CdpEndpoint;
    use std::time::Duration;

    fn page(html: String) -> FetchResult {
        FetchResult {
            cookie_consent: None,
            url: "https://www.zmenu.com/".to_string(),
            final_url: None,
            status_code: 200,
            html,
            content_type: Some("text/html".to_string()),
            raw_bytes: None,
            rendered_with: Some("cloak".to_string()),
            elapsed_ms: 0,
            warning: None,
            render_decision: None,
            credit_cost: 0,
            warnings: Vec::new(),
            truncated: false,
            budget_settled: false,
            deadline_exceeded: false,
            captured_responses: Vec::new(),
            network: Vec::new(),
            screenshot: None,
            block: None,
            residential_bytes: None,
            actions: None,
        }
    }

    fn menu_page(items: usize) -> FetchResult {
        let rows: String = (0..items)
            .map(|i| format!("<li>Dish number {i} with tomato, basil and mozzarella, 12.50</li>"))
            .collect();
        page(format!(
            "<html><body><main><h1>Zizzi menu</h1><ul>{rows}</ul></main></body></html>"
        ))
    }

    fn cloudflare_challenge() -> FetchResult {
        let script = "var a=1;".repeat(6_000);
        page(format!(
            r#"<html><head><title>Just a moment...</title><script>{script}</script></head><body><div id="cf-browser-verification">Just a moment...</div><script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1"></script></body></html>"#
        ))
    }

    #[test]
    fn a_cleared_page_replaces_a_larger_challenge_the_ladder_kept() {
        let cleared = menu_page(20);
        let wall = cloudflare_challenge();
        assert!(cleared.html.len() < wall.html.len());
        assert!(FallbackRenderer::arm_result_replaces_keeper(
            true,
            &cleared,
            Some(&wall)
        ));
    }

    #[test]
    fn between_two_pages_of_content_the_larger_one_stays() {
        let small = menu_page(5);
        let large = menu_page(40);
        assert!(!FallbackRenderer::arm_result_replaces_keeper(
            true,
            &small,
            Some(&large)
        ));
        assert!(FallbackRenderer::arm_result_replaces_keeper(
            true,
            &large,
            Some(&small)
        ));
    }

    #[test]
    fn a_rejected_arm_result_never_replaces_anything() {
        let wall = cloudflare_challenge();
        assert!(!FallbackRenderer::arm_result_replaces_keeper(
            false,
            &menu_page(20),
            Some(&wall)
        ));
        assert!(!FallbackRenderer::arm_result_replaces_keeper(
            false,
            &menu_page(20),
            None
        ));
        assert!(FallbackRenderer::arm_result_replaces_keeper(
            true,
            &menu_page(20),
            None
        ));
    }

    /// Generous deadline used by tests that don't care about budget enforcement.
    fn tdl() -> crw_core::Deadline {
        crw_core::Deadline::now_plus(Duration::from_secs(60))
    }

    #[test]
    fn body_text_len_survives_a_closing_tag_before_the_opening_one() {
        // A page that prints the literal "</body>" before its real body — a script
        // writing markup, an escaped snippet in documentation, or plain malformed
        // HTML. Searching the whole document for the closing tag found this one,
        // producing end < start and panicking on the slice. Production hit it 9
        // times in 30 minutes on 2026-08-11.
        let html = concat!(
            "<html><head><script>var tpl = \"</body>\";</script></head>",
            "<body><p>real content here</p></body></html>"
        );
        assert!(html.find("</body>").unwrap() < html.find("<body").unwrap());
        assert!(html_body_text_len(html) > 0);
    }

    #[test]
    fn body_text_len_ignores_a_body_tag_inside_a_head_script() {
        // An iframe-writing loader in <head> carries a literal `<body>...</body>`
        // pair. Locating the opening tag with a plain find measured the 0
        // characters between that pair instead of the real body.
        let html = concat!(
            "<html><head><script>createIFrame(`<body><script src=x><\\/script></body>`);</script></head>",
            "<body><p>real content here</p></body></html>"
        );
        assert_eq!(html_body_text_len(html), 17);
    }

    #[test]
    fn find_body_open_skips_raw_text_and_comments() {
        let real = "<body class=\"a\"><p>x</p></body>";
        for skipped in [
            "<script>var a = '<body>';</script>",
            "<SCRIPT type=x>var a = '<body>';</SCRIPT>",
            "<style>/* <body> */</style>",
            "<template><body></template>",
            "<textarea><body></textarea>",
            "<!-- <body> -->",
        ] {
            let html = format!("<html><head>{skipped}</head>{real}</html>");
            assert_eq!(find_body_open(&html), html.find("<body class"), "{skipped}");
        }
    }

    #[test]
    fn find_body_open_matches_the_tag_not_a_longer_name() {
        let html = "<bodyguard>x</bodyguard><BODY>y</BODY>";
        assert_eq!(find_body_open(html), html.find("<BODY>"));
    }

    #[test]
    fn find_body_open_gives_up_on_an_unterminated_raw_text_element() {
        // Nothing after an unclosed <script> is markup, so the scan finds no body
        // tag; `html_body_text_len` then falls back to the plain find.
        assert_eq!(find_body_open("<script>var a = '<body>';"), None);
        assert_eq!(find_body_open("<!-- <body>"), None);
        assert_eq!(find_body_open("<div class=\"x"), None);
        assert_eq!(html_body_text_len("<!-- x<body>real text</body>"), 9);
    }

    #[test]
    fn find_body_open_ignores_markup_lookalikes_in_attribute_values() {
        // `<` is legal in an attribute value in raw HTTP HTML. A `<script` or
        // `<!--` there must not be read as the start of a raw-text region that
        // swallows the real body.
        let html = concat!(
            "<head><meta name=\"description\" content=\"Use the <script> tag, or <!-- x\">",
            "</head><body><p>lots of real text</p><script src=a.js></script></body>"
        );
        assert_eq!(find_body_open(html), html.find("<body"));
        assert_eq!(html_body_text_len(html), 17);
    }

    #[test]
    fn find_body_open_closes_the_empty_comments() {
        for empty in ["<!-->", "<!--->"] {
            let html = format!("{empty}<body>x</body>");
            assert_eq!(find_body_open(&html), html.find("<body"), "{empty}");
        }
    }

    #[test]
    fn body_text_len_measures_only_the_body() {
        let html = "<html><head><title>ignored</title></head><body>hello there</body></html>";
        // "hello there" collapses to 11 visible characters; the head must not count.
        assert_eq!(html_body_text_len(html), 11);
    }

    #[test]
    fn body_text_len_handles_a_missing_closing_tag() {
        let html = "<html><body><p>unclosed document";
        assert!(html_body_text_len(html) > 0);
    }

    #[test]
    fn body_text_len_handles_no_body_at_all() {
        assert!(html_body_text_len("<html><p>fragment</p></html>") > 0);
    }

    fn base_cfg(mode: RendererMode) -> RendererConfig {
        let mut cfg = RendererConfig {
            mode,
            ..Default::default()
        };
        // Unit tests override `r.impersonated` with mocks anyway; building a
        // REAL wreq client per make_renderer_with_mocks call (the default is
        // enabled=true) multiplied btls clients across the parallel suite and
        // made the plain-tier loopback fetches flake with transient connect
        // errors under load. The tier-present default is asserted separately
        // in `new_default_config_constructs_impersonated_tier`.
        cfg.impersonated.enabled = false;
        cfg
    }

    #[cfg(feature = "impersonated")]
    #[test]
    fn new_default_config_constructs_impersonated_tier() {
        // Production default: the tier is ON in any feature-on build, no
        // config section needed.
        let r = FallbackRenderer::new(
            &RendererConfig::default(),
            "crw-test",
            None,
            &StealthConfig::default(),
        )
        .unwrap();
        assert!(r.has_impersonated_tier());
        assert_eq!(
            r.available_renderer_names().first(),
            Some(&"impersonated-http")
        );
    }

    #[cfg(feature = "impersonated")]
    #[test]
    fn impersonated_disabled_by_config_leaves_no_tier() {
        let mut cfg = RendererConfig::default();
        cfg.impersonated.enabled = false;
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(!r.has_impersonated_tier());
        assert!(!r.available_renderer_names().contains(&"impersonated-http"));
    }

    #[test]
    fn new_mode_none_ok_no_js_renderers() {
        let cfg = base_cfg(RendererMode::None);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(r.js_renderer_names().is_empty());
        assert_eq!(r.render_js_default, None);
    }

    #[test]
    fn new_mode_auto_no_endpoints_ok_http_only() {
        let cfg = base_cfg(RendererMode::Auto);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(r.js_renderer_names().is_empty());
    }

    #[cfg(feature = "cdp")]
    #[test]
    fn new_mode_chrome_without_endpoint_errors() {
        let cfg = base_cfg(RendererMode::Chrome);
        let err =
            FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap_err();
        let msg = err.to_string().to_lowercase();
        assert!(msg.contains("chrome"), "expected chrome in error: {msg}");
        assert!(
            msg.contains("ws_url") || msg.contains("not configured"),
            "expected ws_url hint in error: {msg}"
        );
    }

    #[cfg(feature = "cdp")]
    #[test]
    fn new_mode_chrome_with_endpoint_ok_only_chrome() {
        let cfg = RendererConfig {
            mode: RendererMode::Chrome,
            chrome: Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9222/".into(),
            }),
            lightpanda: Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9223/".into(),
            }),
            ..Default::default()
        };
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert_eq!(r.js_renderer_names(), vec!["chrome"]);
    }

    #[cfg(feature = "cdp")]
    #[test]
    fn new_mode_lightpanda_without_endpoint_errors() {
        let cfg = base_cfg(RendererMode::Lightpanda);
        let err =
            FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("lightpanda"));
    }

    #[cfg(feature = "cdp")]
    #[test]
    fn new_mode_auto_with_both_endpoints_preserves_order() {
        let cfg = RendererConfig {
            mode: RendererMode::Auto,
            lightpanda: Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9222/".into(),
            }),
            chrome: Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9223/".into(),
            }),
            ..Default::default()
        };
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert_eq!(r.js_renderer_names(), vec!["lightpanda", "chrome"]);
    }

    #[cfg(feature = "cdp")]
    #[test]
    fn ladder_includes_chrome_proxy_when_configured() {
        let cfg = RendererConfig {
            mode: RendererMode::Auto,
            lightpanda: Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9222/".into(),
            }),
            chrome: Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9223/".into(),
            }),
            chrome_proxy: Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9224/".into(),
            }),
            ..Default::default()
        };
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        // chrome_proxy must be the LAST tier — fallback chain tries Chrome
        // direct first and only falls through to the proxy on Chrome failure.
        assert_eq!(
            r.js_renderer_names(),
            vec!["lightpanda", "chrome", "chrome_proxy"]
        );
    }

    /// The escalation after a thin LightPanda body picks the first non-lightpanda
    /// entry of `auto_ladder_names`. Pinning a fixed name instead dead-ends on any
    /// pool that does not hold it, so these four shapes are what that choice has
    /// to get right.
    #[cfg(feature = "cdp")]
    #[test]
    fn lightpanda_escalation_target_picks_a_tier_the_pool_actually_holds() {
        let ladder = |cfg: &RendererConfig| {
            let r =
                FallbackRenderer::new(cfg, "crw-test", None, &StealthConfig::default()).unwrap();
            r.lightpanda_escalation_target().map(str::to_string)
        };
        let lp = || {
            Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9222/".into(),
            })
        };
        let ep = |p: &str| {
            Some(CdpEndpoint {
                ws_url: format!("ws://127.0.0.1:{p}/"),
            })
        };

        // Production shape: chrome present, so the target is unchanged.
        assert_eq!(
            ladder(&RendererConfig {
                mode: RendererMode::Auto,
                lightpanda: lp(),
                chrome: ep("9223"),
                chrome_proxy: ep("9224"),
                ..Default::default()
            }),
            Some("chrome".to_string())
        );

        // No chrome sidecar: the escalation must reach the tier that IS configured
        // instead of failing on a pin the pool cannot satisfy.
        assert_eq!(
            ladder(&RendererConfig {
                mode: RendererMode::Auto,
                lightpanda: lp(),
                chrome_proxy: ep("9224"),
                ..Default::default()
            }),
            Some("chrome_proxy".to_string())
        );
        // playwright is untracked (no `RendererKind`), so it is not a target.
        assert_eq!(
            ladder(&RendererConfig {
                mode: RendererMode::Auto,
                lightpanda: lp(),
                playwright: ep("9225"),
                ..Default::default()
            }),
            None
        );

        // Nothing stronger than lightpanda: no target, so no unsatisfiable pin.
        assert_eq!(
            ladder(&RendererConfig {
                mode: RendererMode::Auto,
                lightpanda: lp(),
                ..Default::default()
            }),
            None
        );

        // chrome stays the first choice even when it is not first in construction
        // order, so a pool that already reached chrome keeps reaching chrome.
        assert_eq!(
            ladder(&RendererConfig {
                mode: RendererMode::Auto,
                lightpanda: lp(),
                playwright: ep("9225"),
                chrome: ep("9223"),
                ..Default::default()
            }),
            Some("chrome".to_string())
        );

        // Under auto_egress_escalation the chain lifts chrome_proxy out of the
        // ladder and gates it behind a hard block, so it must not become the
        // escalation target: pinning it by name would skip that gate and put a
        // paid residential render on every thin page.
        assert_eq!(
            ladder(&RendererConfig {
                mode: RendererMode::Auto,
                lightpanda: lp(),
                chrome_proxy: ep("9224"),
                auto_egress_escalation: true,
                ..Default::default()
            }),
            None
        );
    }

    /// A camoufox held out of the auto chain is constructed and pinnable, but an
    /// internally chosen escalation must not reach it: naming it bypasses the
    /// exclusion, which would override a deliberate `include_in_auto = false`.
    #[cfg(all(feature = "cdp", feature = "camoufox"))]
    #[test]
    fn auto_ladder_names_respects_the_camoufox_opt_out() {
        let with_lp = |include_in_auto: bool| {
            let mut cfg = camoufox_cfg(RendererMode::Auto, include_in_auto);
            cfg.lightpanda = Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9222/".into(),
            });
            FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap()
        };

        let held_out = with_lp(false);
        assert!(
            held_out.js_renderer_names().contains(&"camoufox"),
            "the tier is still constructed so an explicit pin can reach it"
        );
        assert_eq!(held_out.auto_ladder_names(), vec!["lightpanda"]);

        let in_chain = with_lp(true);
        assert_eq!(in_chain.auto_ladder_names(), vec!["lightpanda", "camoufox"]);
    }

    /// The HTTP tier decodes every non-PDF body as HTML regardless of its
    /// declared type, so without this gate an empty `application/json` or
    /// `image/*` 2xx would buy a full browser render for nothing.
    #[test]
    fn empty_2xx_escalation_is_limited_to_htmlish_bodies() {
        for ct in [
            None,
            Some(""),
            Some("text/html"),
            Some("application/xhtml+xml"),
        ] {
            assert!(is_html_like_content_type(ct), "{ct:?} should stay eligible");
        }
        for ct in [
            "application/json",
            "text/plain",
            "image/png",
            "application/zip",
            "text/csv",
        ] {
            assert!(
                !is_html_like_content_type(Some(ct)),
                "{ct} cannot be improved by a browser"
            );
        }
    }

    #[cfg(feature = "cdp")]
    #[test]
    fn ladder_omits_chrome_proxy_when_not_configured() {
        let cfg = RendererConfig {
            mode: RendererMode::Auto,
            chrome: Some(CdpEndpoint {
                ws_url: "ws://127.0.0.1:9223/".into(),
            }),
            chrome_proxy: None,
            ..Default::default()
        };
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(!r.js_renderer_names().contains(&"chrome_proxy"));
    }

    #[cfg(not(feature = "cdp"))]
    #[test]
    fn new_mode_chrome_errors_without_cdp_feature() {
        let cfg = base_cfg(RendererMode::Chrome);
        let err =
            FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap_err();
        let msg = err.to_string().to_lowercase();
        assert!(msg.contains("cdp"), "expected cdp in error: {msg}");
    }

    #[cfg(feature = "camoufox")]
    fn camoufox_cfg(mode: RendererMode, include_in_auto: bool) -> RendererConfig {
        RendererConfig {
            mode,
            camoufox: Some(CamoufoxEndpoint {
                base_url: "http://127.0.0.1:9377".into(),
                api_key: String::new(),
                include_in_auto,
            }),
            ..Default::default()
        }
    }

    /// Opt-in default: a configured endpoint is CONSTRUCTED (so an explicit
    /// `renderer = "camoufox"` pin can reach it) but does NOT join the auto
    /// ladder when `include_in_auto = false`.
    #[cfg(feature = "camoufox")]
    #[test]
    fn camoufox_constructed_for_pin_but_excluded_from_auto() {
        let cfg = camoufox_cfg(RendererMode::Auto, false);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(
            r.js_renderer_names().contains(&"camoufox"),
            "configured camoufox must be constructed for pin-reachability"
        );
        assert!(
            !r.camoufox_in_auto,
            "include_in_auto=false must keep camoufox out of the auto ladder"
        );
    }

    #[cfg(feature = "camoufox")]
    #[test]
    fn camoufox_joins_auto_when_include_in_auto_true() {
        let cfg = camoufox_cfg(RendererMode::Auto, true);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(r.js_renderer_names().contains(&"camoufox"));
        assert!(r.camoufox_in_auto);
    }

    /// `mode = "camoufox"` pins to ONLY camoufox, and must mark it in-auto so a
    /// non-pinned request is not left with zero renderers.
    #[cfg(feature = "camoufox")]
    #[test]
    fn camoufox_pinned_mode_uses_only_camoufox() {
        let cfg = camoufox_cfg(RendererMode::Camoufox, false);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert_eq!(r.js_renderer_names(), vec!["camoufox"]);
        assert!(r.camoufox_in_auto);
    }

    #[cfg(feature = "camoufox")]
    #[test]
    fn camoufox_pinned_mode_without_base_url_errors() {
        let cfg = RendererConfig {
            mode: RendererMode::Camoufox,
            camoufox: Some(CamoufoxEndpoint::default()), // empty base_url
            ..Default::default()
        };
        let err =
            FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("camoufox"));
    }

    #[cfg(feature = "camoufox")]
    #[test]
    fn camoufox_absent_when_not_configured() {
        let cfg = base_cfg(RendererMode::Auto);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(!r.js_renderer_names().contains(&"camoufox"));
        assert!(!r.camoufox_in_auto);
    }

    #[test]
    fn new_render_js_default_stored() {
        let cfg = RendererConfig {
            mode: RendererMode::None,
            render_js_default: Some(true),
            ..Default::default()
        };
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert_eq!(r.render_js_default, Some(true));
    }

    /// Mock fetcher for unit-testing dispatch logic without real CDP/HTTP.
    struct MockFetcher {
        name: &'static str,
        behavior: MockBehavior,
    }

    #[derive(Clone)]
    enum MockBehavior {
        Ok(String),
        OkStatus(u16, String),
        /// A 200 the nav budget cut off (`FetchResult::truncated`).
        OkTruncated(String),
        Err(String),
        Timeout,
        /// Panics if fetched: proves a tier was NEVER consulted. Only the
        /// `impersonated` routing tests use it, so allow dead code in the
        /// lean build where those tests are cfg'd out.
        #[cfg_attr(not(feature = "impersonated"), allow(dead_code))]
        Panic(&'static str),
    }

    #[async_trait::async_trait]
    impl PageFetcher for MockFetcher {
        async fn fetch(
            &self,
            url: &str,
            _headers: &HashMap<String, String>,
            _wait_for_ms: Option<u64>,
            _deadline: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            let truncated = matches!(self.behavior, MockBehavior::OkTruncated(_));
            let (status, html) = match &self.behavior {
                MockBehavior::Ok(html) | MockBehavior::OkTruncated(html) => (200u16, html.clone()),
                MockBehavior::OkStatus(s, html) => (*s, html.clone()),
                MockBehavior::Err(msg) => return Err(CrwError::RendererError(msg.clone())),
                MockBehavior::Timeout => return Err(CrwError::Timeout(1)),
                MockBehavior::Panic(msg) => panic!("{msg}"),
            };
            Ok(FetchResult {
                cookie_consent: None,
                url: url.to_string(),
                final_url: None,
                status_code: status,
                html,
                content_type: Some("text/html".to_string()),
                raw_bytes: None,
                rendered_with: Some(self.name.to_string()),
                elapsed_ms: 0,
                warning: None,
                render_decision: None,
                credit_cost: 0,
                warnings: Vec::new(),
                truncated,
                budget_settled: false,
                deadline_exceeded: false,
                captured_responses: Vec::new(),
                network: Vec::new(),
                screenshot: None,
                block: None,
                residential_bytes: None,
                actions: None,
            })
        }

        fn name(&self) -> &str {
            self.name
        }
        fn supports_js(&self) -> bool {
            true
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    fn rich_html(marker: &str) -> String {
        format!(
            "<html><body><article>{}{}</article></body></html>",
            marker,
            "x".repeat(200)
        )
    }

    /// Wikimedia's HTTP-200 datacenter-IP block shell (no <body>, scriptless).
    fn wikimedia_block_html() -> String {
        String::from(
            r#"<!DOCTYPE html>
<html lang="en">
<title>Wikimedia Error</title>
<div class="content" role="main">
<h1>Error</h1>
<p>Contabo networks are forbidden due to abuse. Contact noc@wikimedia.org for assistance.</p>
</div>
<div class="footer">
<p>If you report this error to the Wikimedia System Administrators, please include the details below.</p>
</div>
</html>"#,
        )
    }

    /// Mock that records whether it was invoked. Separate from `MockFetcher` so the
    /// ~12 existing constructor sites stay untouched.
    struct CountingFetcher {
        name: &'static str,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl PageFetcher for CountingFetcher {
        async fn fetch(
            &self,
            url: &str,
            _headers: &HashMap<String, String>,
            _wait_for_ms: Option<u64>,
            _deadline: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(FetchResult {
                cookie_consent: None,
                url: url.to_string(),
                final_url: None,
                status_code: 200,
                html: rich_html("rendered"),
                content_type: Some("text/html".to_string()),
                raw_bytes: None,
                rendered_with: Some(self.name.to_string()),
                elapsed_ms: 0,
                warning: None,
                render_decision: None,
                credit_cost: 0,
                warnings: Vec::new(),
                truncated: false,
                budget_settled: false,
                deadline_exceeded: false,
                captured_responses: Vec::new(),
                network: Vec::new(),
                screenshot: None,
                block: None,
                residential_bytes: None,
                actions: None,
            })
        }
        fn name(&self) -> &str {
            self.name
        }
        fn supports_js(&self) -> bool {
            true
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    /// A degenerate budget must not invoke a JS tier at all (prod: 432 of 536
    /// escalations ran with <50ms, returning a fabricated `Timeout after 5ms`),
    /// and the request must still surface `CrwError::Timeout` so the server keeps
    /// mapping it to 504 rather than a 500 from the `RendererError` tail.
    #[tokio::test]
    async fn degenerate_budget_skips_js_tier_and_preserves_timeout() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mock = Arc::new(CountingFetcher {
            name: "chrome",
            calls: calls.clone(),
        });
        let r = make_renderer_with_mocks(vec![mock]);

        let err = r
            .fetch_with_js(
                "https://example.com",
                &HashMap::new(),
                None,
                None,
                false,
                true,
                crw_core::Deadline::from_request_ms(0),
            )
            .await
            .expect_err("an exhausted budget must not produce a rendered page");

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "renderer must be skipped, not invoked with a few milliseconds"
        );
        assert!(
            matches!(err, CrwError::Timeout(_)),
            "must stay a Timeout (504), not RendererError (500); got {err:?}"
        );
    }

    /// Burns most of the budget, then fails — so the NEXT tier lands below the floor.
    struct SlowFailingFetcher {
        name: &'static str,
        burn: Duration,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl PageFetcher for SlowFailingFetcher {
        async fn fetch(
            &self,
            _url: &str,
            _headers: &HashMap<String, String>,
            _wait_for_ms: Option<u64>,
            _deadline: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(self.burn).await;
            Err(CrwError::RendererError("anti-bot wall".to_string()))
        }
        fn name(&self) -> &str {
            self.name
        }
        fn supports_js(&self) -> bool {
            true
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    /// A tier that fails for a real reason, followed by a tier skipped for lack of
    /// budget, must still report Timeout (504) — not the earlier RendererError (500).
    /// The skipped tier would have been invoked, timed out, and overwritten
    /// `last_error`; skipping must not change the status the caller sees. Guards
    /// against reintroducing `get_or_insert_with` here.
    #[tokio::test]
    async fn budget_skip_overrides_an_earlier_renderer_error() {
        let slow_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slow = Arc::new(SlowFailingFetcher {
            name: "lightpanda",
            burn: Duration::from_millis(1_200),
            calls: slow_calls.clone(),
        });
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chrome = Arc::new(CountingFetcher {
            name: "chrome",
            calls: calls.clone(),
        });
        let r = make_renderer_with_mocks(vec![slow, chrome]);

        // 1500ms budget: lightpanda is comfortably above the 500ms floor even under
        // CI scheduling jitter, burns 1200ms and errors, leaving ~300ms — chrome is
        // then below the floor and is skipped.
        let err = r
            .fetch_with_js(
                "https://example.com",
                &HashMap::new(),
                None,
                None,
                false,
                true,
                crw_core::Deadline::from_request_ms(1_500),
            )
            .await
            .expect_err("both tiers must fail");

        assert_eq!(
            slow_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the first tier must actually run, or this test proves nothing"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "chrome must be skipped for lack of budget"
        );
        assert!(
            matches!(err, CrwError::Timeout(_)),
            "a budget skip must overwrite the earlier RendererError so the server \
             still maps this to 504; got {err:?}"
        );
    }

    /// The cloak tier's own `Err` messages must split into page verdicts and tier
    /// faults, or the length floor on its accept arm quietly relocates the
    /// dead-origin case from a host-scoped path onto a global one.
    ///
    /// Chained with `empty_fail_open_body_is_an_error_not_a_thin_ok` in
    /// `cloak.rs`, which pins that the fail-open error actually carries this
    /// wording: together they cover the whole path from sidecar to breaker.
    #[test]
    fn cloak_content_verdicts_are_not_tier_faults() {
        assert!(is_cloak_content_verdict(&CrwError::RendererError(
            "cloak: empty or unusably thin body (sidecar fail-open) (HTTP 200) for a.example"
                .into()
        )));
        assert!(is_cloak_content_verdict(&CrwError::RendererError(
            "cloak: still challenged (HTTP 403) for a.example".into()
        )));
        // A sidecar we could not reach at all IS a tier fault and must keep
        // reaching the global window, or a dead sidecar is never concluded dead.
        assert!(!is_cloak_content_verdict(&CrwError::RendererError(
            "error sending request for url (http://cloak-sidecar:8000/)".into()
        )));
        assert!(!is_cloak_content_verdict(&CrwError::Timeout(40_000)));
        // Not anchored loosely: a message that merely mentions cloak is not a
        // verdict.
        assert!(!is_cloak_content_verdict(&CrwError::RendererError(
            "chrome failed while cloak: still challenged was logged".into()
        )));
    }

    /// A tier that keeps returning THIN content must not be disabled for every
    /// host, and this pins it at the call site rather than at the registry.
    ///
    /// The registry-level tests only prove `record_scoped_outcome` behaves; they
    /// pass whether or not the ladder actually calls it. A mutation reverting the
    /// serial thin arm to `record_outcome` left all 995 other tests green, which
    /// is the gap this closes. A thin body is a verdict about the PAGE, so it
    /// belongs to the host tier: the 1000-URL bench traced roughly 12% of
    /// failures to false global trips from exactly this.
    #[tokio::test]
    async fn thin_content_does_not_open_the_global_tier() {
        // Under MIN_RENDERED_TEXT_LEN (50), so every attempt classifies as thin
        // rather than acceptable, and nothing here is a wall or a hard block.
        let thin = "<html><body>tiny</body></html>";
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(thin.to_string()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(thin.to_string()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome]);
        r.breakers = Arc::new(BreakerRegistry::new(BreakerConfig {
            base_cooldown: Duration::from_secs(300),
            max_cooldown: Duration::from_secs(300),
            ..BreakerConfig::default()
        }));

        for _ in 0..80 {
            let _ = r
                .fetch(
                    "https://thin-host.example/page",
                    &HashMap::new(),
                    Some(true),
                    None,
                    None,
                    tdl(),
                )
                .await;
        }

        assert_eq!(
            r.breakers
                .global_for(RendererKind::Lightpanda)
                .snapshot()
                .state,
            "closed",
            "a thin body is a judgement about the page, so it must not disable \
             the tier for every other host"
        );
        assert_eq!(
            r.breakers
                .host_for("thin-host.example", RendererKind::Lightpanda)
                .await
                .snapshot()
                .state,
            "open",
            "the host tier must still learn this host renders thin"
        );
    }

    /// The other half of the origin carve-out, and the one a mutation test showed
    /// nothing was guarding.
    ///
    /// `is_origin_fault_for_breaker` returns true for `CrwError::Timeout(_)`,
    /// because it is shared with the error-attribution path where that arm is
    /// correct. The breaker path must undo it with `&& !was_timeout`, or a hung
    /// CDP pool, which times out on every host, would stop reaching the global
    /// window and nothing would ever conclude the tier is sick. Dropping that
    /// clause is a one-token mutation that left all 995 other tests green, which
    /// is exactly why this test exists.
    #[tokio::test]
    async fn tier_timeouts_still_open_the_global_tier() {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Timeout,
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Timeout,
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome]);
        r.breakers = Arc::new(BreakerRegistry::new(BreakerConfig {
            base_cooldown: Duration::from_secs(300),
            max_cooldown: Duration::from_secs(300),
            ..BreakerConfig::default()
        }));

        // Spread across distinct hosts, which is what a genuinely sick tier looks
        // like and what a single dead origin does not.
        for i in 0..80 {
            let _ = r
                .fetch(
                    &format!("https://host{i}.example/page"),
                    &HashMap::new(),
                    Some(true),
                    None,
                    None,
                    tdl(),
                )
                .await;
        }

        assert_eq!(
            r.breakers
                .global_for(RendererKind::Lightpanda)
                .snapshot()
                .state,
            "open",
            "a tier timing out on every host must still trip globally, or a hung \
             pool is never caught"
        );
    }

    /// A dead ORIGIN must not disable a renderer tier for every other host.
    ///
    /// The serial error arm used to write its outcome to the global window as
    /// well as the host one, on the stated premise that "the renderer itself
    /// errored (no response to inspect), which is a genuine tier signal". A dead
    /// origin produces exactly that shape: six hours of production held 24
    /// net::ERR_ABORTED, 10 PeerFailedVerification, 5 ERR_CERT_DATE_INVALID and
    /// more, every one the target's fault and every one advancing the global
    /// window. Two of the four observed global trips came from here.
    ///
    /// Eighty such failures across eighty DISTINCT hosts is far past
    /// `min_calls: 50` at `failure_rate_threshold: 0.80`, so this test fails
    /// against the old code and passes only once the outcome is host-scoped.
    #[tokio::test]
    async fn origin_navigation_failures_do_not_open_the_global_tier() {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Err(
                "Renderer error: Navigation failed: net::ERR_CONNECTION_REFUSED".into(),
            ),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-OK")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome]);
        // Long cooldown so a half-open transition cannot mask the verdict under
        // parallel test load, matching the sibling breaker test above.
        r.breakers = Arc::new(BreakerRegistry::new(BreakerConfig {
            base_cooldown: Duration::from_secs(300),
            max_cooldown: Duration::from_secs(300),
            ..BreakerConfig::default()
        }));

        // One dead origin, hammered. 80 failures is past `min_calls: 50` at
        // `failure_rate_threshold: 0.80`, so this is exactly the shape that used
        // to take the tier out for everyone: in production one domain
        // contributed 38 of the ~214 lightpanda outcomes that reached any window
        // in six hours.
        for _ in 0..80 {
            let _ = r
                .fetch(
                    "https://dead-origin.example/page",
                    &HashMap::new(),
                    Some(true),
                    None,
                    None,
                    tdl(),
                )
                .await;
        }

        assert_eq!(
            r.breakers
                .global_for(RendererKind::Lightpanda)
                .snapshot()
                .state,
            "closed",
            "one dead origin must not disable lightpanda for every other host"
        );
        assert_eq!(
            r.breakers
                .host_for("dead-origin.example", RendererKind::Lightpanda)
                .await
                .snapshot()
                .state,
            "open",
            "the host tier must still learn that this origin is unreachable"
        );
    }

    /// A skipped tier must report the budget the CALLER was given, never the
    /// sub-minimum remainder that is left when the skip fires.
    ///
    /// Regression guard for the production bug this pairs with: `remaining` is by
    /// definition below MIN_TIER_BUDGET on that branch and in production is ~0, so
    /// it rendered as the literal `Timeout after 1ms` on requests that had been
    /// granted 30s and had spent ~25s of it walking the ladder. The sibling test
    /// above only asserts the Timeout *variant*, so without this the exact bug can
    /// come back without failing anything.
    #[tokio::test]
    async fn budget_skip_reports_the_requested_budget_not_the_remainder() {
        let slow_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slow = Arc::new(SlowFailingFetcher {
            name: "lightpanda",
            burn: Duration::from_millis(1_200),
            calls: slow_calls.clone(),
        });
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chrome = Arc::new(CountingFetcher {
            name: "chrome",
            calls: calls.clone(),
        });
        let r = make_renderer_with_mocks(vec![slow, chrome]);

        let err = r
            .fetch_with_js(
                "https://example.com",
                &HashMap::new(),
                None,
                None,
                false,
                true,
                crw_core::Deadline::from_request_ms(1_500),
            )
            .await
            .expect_err("both tiers must fail");

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "chrome must be skipped for lack of budget, or this test proves nothing"
        );
        match err {
            CrwError::Timeout(ms) => assert_eq!(
                ms, 1_500,
                "a budget skip must report the requested budget (1500ms), not the \
                 sub-minimum remainder; got {ms}ms"
            ),
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    /// An HTTP tier that cannot reach the origin at all, for the two attribution tests
    /// below.
    struct Unreachable;
    #[async_trait::async_trait]
    impl PageFetcher for Unreachable {
        async fn fetch(
            &self,
            url: &str,
            _h: &HashMap<String, String>,
            _w: Option<u64>,
            _d: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            Err(CrwError::TargetUnreachable(format!(
                "Could not reach {url}"
            )))
        }
        fn name(&self) -> &str {
            "http"
        }
        fn supports_js(&self) -> bool {
            false
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    /// When the HTTP tier could not reach the origin at all, that error must win over
    /// the JS tier's generic RendererError. `TargetUnreachable` maps to 422 (the caller
    /// gave us a dead target); `RendererError` falls through to a 500 and reads as "our
    /// server broke". Production emitted 11 such 500s that should have been 422s.
    #[tokio::test]
    async fn unreachable_origin_beats_js_renderer_error() {
        let js = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Err("Navigation failed: net::ERR_SSL".to_string()),
        });
        let mut r = make_renderer_with_mocks(vec![js]);
        r.http = Arc::new(Unreachable);
        r.render_js_default = None; // auto branch

        let err = r
            .fetch(
                "https://dead.example",
                &HashMap::new(),
                None, // render_js: auto
                None, // wait_for_ms
                None, // requested_renderer
                tdl(),
            )
            .await
            .expect_err("both tiers fail");

        assert!(
            matches!(err, CrwError::TargetUnreachable(_)),
            "an unreachable origin must surface as TargetUnreachable (422), not the JS \
             tier's RendererError (500); got {err:?}"
        );
    }

    /// The same rule when the JS tier TIMES OUT instead of reporting a navigation
    /// error. A host that blackholes SYNs hangs the browser rather than producing a
    /// `net::ERR_*`, so this is the shape the class actually takes in production: it
    /// surfaced as a 504 that paged the 5xx watchdog, told the caller to raise a
    /// `timeout` no host would ever answer, and billed them for it.
    #[tokio::test]
    async fn unreachable_origin_beats_js_timeout() {
        let js = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Timeout,
        });
        let mut r = make_renderer_with_mocks(vec![js]);
        r.http = Arc::new(Unreachable);
        r.render_js_default = None; // auto branch

        let err = r
            .fetch(
                "https://dead.example",
                &HashMap::new(),
                None, // render_js: auto
                None, // wait_for_ms
                None, // requested_renderer
                tdl(),
            )
            .await
            .expect_err("both tiers fail");

        assert!(
            matches!(err, CrwError::TargetUnreachable(_)),
            "a dead origin that hangs the browser must surface as TargetUnreachable \
             (422, refunded), not Timeout (504, billed); got {err:?}"
        );
    }

    /// A page that redirects to itself is the origin's doing, in the browser as
    /// in plain HTTP. With a pinned browser (no HTTP body to fall back to) the
    /// chrome error used to leave as a 500 `renderer_error`; it is the same 422
    /// a dead redirect host gets.
    #[tokio::test]
    async fn a_browser_redirect_loop_is_target_unreachable() {
        let js = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Err("Navigation failed: net::ERR_TOO_MANY_REDIRECTS".into()),
        });
        let mut r = make_renderer_with_mocks(vec![js]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(rich_html("HTTP-OK")),
        });

        let err = r
            .fetch(
                "https://loop.example/",
                &HashMap::new(),
                Some(true), // render_js: on
                None,
                Some("chrome"), // hard pin: no HTTP body to fall back to
                tdl(),
            )
            .await
            .expect_err("the browser cannot load a redirect loop");

        match err {
            CrwError::TargetUnreachable(m) => {
                assert!(m.contains("redirects in a loop"), "got: {m}")
            }
            other => panic!("expected TargetUnreachable, got {other:?}"),
        }
    }

    /// An HTTP tier whose origin answered with a body that is not a web page.
    struct BinaryBody;
    #[async_trait::async_trait]
    impl PageFetcher for BinaryBody {
        async fn fetch(
            &self,
            _url: &str,
            _h: &HashMap<String, String>,
            _w: Option<u64>,
            _d: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            Err(CrwError::UnsupportedContentType(
                "application/zip (1200 bytes): the body is binary".to_string(),
            ))
        }
        fn name(&self) -> &str {
            "http"
        }
        fn supports_js(&self) -> bool {
            false
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    /// A body that is not a web page must NOT climb the ladder. No browser turns
    /// a .docx into a page, so escalating one only spends a Chromium/Camoufox
    /// session before failing anyway, and the ladder's generic "no usable
    /// content" replaces the content type the caller needs to see.
    ///
    /// The call COUNT is the assertion that matters: the error variant alone
    /// would survive deleting the guard, since the JS tier's own failure loses
    /// to nothing here.
    #[tokio::test]
    async fn unsupported_content_type_does_not_climb_the_ladder_in_auto() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let js = Arc::new(CountingFetcher {
            name: "chrome",
            calls: calls.clone(),
        });
        let mut r = make_renderer_with_mocks(vec![js]);
        r.http = Arc::new(BinaryBody);
        r.render_js_default = None; // auto branch

        let err = r
            .fetch(
                "https://example.com/spec.docx",
                &HashMap::new(),
                None, // render_js: auto
                None,
                None,
                tdl(),
            )
            .await
            .expect_err("a binary body has nothing to extract");

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the JS renderer must never be invoked for a binary body"
        );
        assert!(
            matches!(err, CrwError::UnsupportedContentType(_)),
            "the content type must reach the caller, not the ladder's generic \
             failure; got {err:?}"
        );
    }

    /// Same rule on the forced-JS arm. `renderJs: true` (and every screenshot
    /// request, which is routed down this arm) fetches over HTTP first for the
    /// content-type check, so it hits the identical guard.
    #[tokio::test]
    async fn unsupported_content_type_does_not_climb_the_ladder_when_js_is_forced() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let js = Arc::new(CountingFetcher {
            name: "chrome",
            calls: calls.clone(),
        });
        let mut r = make_renderer_with_mocks(vec![js]);
        r.http = Arc::new(BinaryBody);

        let err = r
            .fetch(
                "https://example.com/spec.docx",
                &HashMap::new(),
                Some(true), // render_js: on
                None,
                None,
                tdl(),
            )
            .await
            .expect_err("a binary body has nothing to extract");

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an explicit renderJs:true must not spend a browser on a binary body"
        );
        assert!(
            matches!(err, CrwError::UnsupportedContentType(_)),
            "got {err:?}"
        );
    }

    /// `renderJs: false` is plain HTTP, and when that answer is a wall, a
    /// hard-block status or a fingerprint-shaped transport failure, the
    /// impersonated hop, with any answer that is not a wall accepted, a
    /// JavaScript shell included. A clean answer and a hard renderer pin stay
    /// on plain HTTP, and a hop that is walled too leaves plain HTTP's answer
    /// standing. No browser runs in any case.
    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn render_js_false_hops_to_impersonated_on_a_wall() {
        let rate_limited = MockBehavior::OkStatus(
            429,
            "<html><body><h1>Too Many Requests</h1></body></html>".to_string(),
        );
        // Cloudflare's interstitial, as JB Hi-Fi's product pages answer
        // reqwest (and not the impersonating client).
        let cf_challenge = MockBehavior::Ok(
            "<html><head><title>Just a moment...</title>\
             <script>window._cf_chl_opt={cvId:'3'};</script></head>\
             <body><div id=\"cf-browser-verification\"></div></body></html>"
                .to_string(),
        );
        let refused = MockBehavior::Err("tls handshake eof".to_string());
        let hop_wins = MockBehavior::Ok(rich_html("IMP-"));
        let no_hop = |why: &'static str| MockBehavior::Panic(why);
        // (plain HTTP's answer, the hop's answer, renderer pin, who answered,
        // a marker the body carries)
        let cases: Vec<(MockBehavior, MockBehavior, Option<&str>, &str, &str)> = vec![
            (
                rate_limited.clone(),
                hop_wins.clone(),
                None,
                "impersonated-http",
                "IMP-",
            ),
            (
                rate_limited.clone(),
                hop_wins.clone(),
                Some("auto"),
                "impersonated-http",
                "IMP-",
            ),
            (refused, hop_wins.clone(), None, "impersonated-http", "IMP-"),
            (
                cf_challenge.clone(),
                hop_wins,
                None,
                "impersonated-http",
                "IMP-",
            ),
            (
                rate_limited.clone(),
                MockBehavior::Ok(spa_shell_html()),
                None,
                "impersonated-http",
                "id=\"root\"",
            ),
            (
                rate_limited.clone(),
                rate_limited.clone(),
                None,
                "http",
                "Too Many Requests",
            ),
            (
                rate_limited.clone(),
                cf_challenge,
                None,
                "http",
                "Too Many Requests",
            ),
            (
                MockBehavior::Ok(rich_html("PLAIN-")),
                no_hop("a clean answer stays on plain HTTP"),
                None,
                "http",
                "PLAIN-",
            ),
            (
                rate_limited,
                no_hop("a hard renderer pin gets no hop"),
                Some("http"),
                "http",
                "Too Many Requests",
            ),
        ];
        for (plain, hop, pin, want_tier, want_text) in cases {
            let chrome = Arc::new(MockFetcher {
                name: "chrome",
                behavior: MockBehavior::Panic("renderJs: false must not run a browser"),
            }) as Arc<dyn PageFetcher>;
            let mut r = make_renderer_with_mocks(vec![chrome]);
            r.http = Arc::new(MockFetcher {
                name: "http",
                behavior: plain,
            }) as Arc<dyn PageFetcher>;
            inject_impersonated(
                &mut r,
                Arc::new(MockFetcher {
                    name: "impersonated-http",
                    behavior: hop,
                }),
            );
            let out = r
                .fetch(
                    "https://example.com/collections/tvs",
                    &HashMap::new(),
                    Some(false),
                    None,
                    pin,
                    tdl(),
                )
                .await
                .expect(want_text);
            assert_eq!(out.rendered_with.as_deref(), Some(want_tier), "{want_text}");
            assert!(out.html.contains(want_text), "{want_text}: {}", out.html);
            if want_tier == "impersonated-http" {
                assert!(
                    matches!(
                        &out.render_decision,
                        Some(RenderDecision::Failover { chain, .. })
                            if *chain == vec![RendererKind::Http, RendererKind::ImpersonatedHttp]
                    ),
                    "{want_text}: {:?}",
                    out.render_decision
                );
            } else {
                let want = match pin {
                    Some("http") => RenderDecision::UserPinned {
                        renderer: RendererKind::Http,
                    },
                    _ => RenderDecision::AutoDefault {
                        chosen: RendererKind::Http,
                    },
                };
                assert_eq!(out.render_decision, Some(want), "{want_text}");
            }
        }
    }

    /// An HTTP tier whose origin refused a body over the size cap.
    struct OversizeBody;
    #[async_trait::async_trait]
    impl PageFetcher for OversizeBody {
        async fn fetch(
            &self,
            _url: &str,
            _h: &HashMap<String, String>,
            _w: Option<u64>,
            _d: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            Err(CrwError::ResponseTooLarge(
                "62914560 bytes (max 52428800)".to_string(),
            ))
        }
        fn name(&self) -> &str {
            "http"
        }
        fn supports_js(&self) -> bool {
            false
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    /// Same rule as the binary body, for the size cap: the prod shape is a
    /// 52 to 78 MB PDF, which chrome aborts as a download (`net::ERR_ABORTED`)
    /// after the whole ladder has run. Both arms share the guard.
    #[tokio::test]
    async fn oversize_body_does_not_climb_the_ladder() {
        for render_js in [None, Some(true)] {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let js = Arc::new(CountingFetcher {
                name: "chrome",
                calls: calls.clone(),
            });
            let mut r = make_renderer_with_mocks(vec![js]);
            r.http = Arc::new(OversizeBody);
            r.render_js_default = None;

            let err = r
                .fetch(
                    "https://example.com/files/report",
                    &HashMap::new(),
                    render_js,
                    None,
                    None,
                    tdl(),
                )
                .await
                .expect_err("an oversize body has nothing to extract");

            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "render_js={render_js:?}: no browser may be spent on an oversize body"
            );
            assert!(
                matches!(&err, CrwError::ResponseTooLarge(_)),
                "render_js={render_js:?}: the size verdict must reach the caller; got {err:?}"
            );
        }
    }

    /// An HTTP tier that answered with a caller-chosen status, body, challenge
    /// header marker and post-redirect URL.
    struct HttpAnswer {
        status: u16,
        html: String,
        warning: Option<&'static str>,
        final_url: Option<&'static str>,
    }
    #[async_trait::async_trait]
    impl PageFetcher for HttpAnswer {
        async fn fetch(
            &self,
            url: &str,
            _h: &HashMap<String, String>,
            _w: Option<u64>,
            _d: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            Ok(FetchResult {
                cookie_consent: None,
                url: url.to_string(),
                final_url: self.final_url.map(str::to_string),
                status_code: self.status,
                html: self.html.clone(),
                content_type: Some("text/html".to_string()),
                raw_bytes: None,
                rendered_with: Some("http".to_string()),
                elapsed_ms: 0,
                warning: self.warning.map(str::to_string),
                render_decision: None,
                credit_cost: 0,
                warnings: Vec::new(),
                truncated: false,
                budget_settled: false,
                deadline_exceeded: false,
                captured_responses: Vec::new(),
                network: Vec::new(),
                screenshot: None,
                block: None,
                residential_bytes: None,
                actions: None,
            })
        }
        fn name(&self) -> &str {
            "http"
        }
        fn supports_js(&self) -> bool {
            false
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    /// Auto-mode fetch of `url` against a stubbed HTTP answer and one counting
    /// browser tier. Returns the result and how many times the browser ran.
    async fn auto_fetch_counting_js(
        url: &str,
        answer: HttpAnswer,
        requested_renderer: Option<&str>,
    ) -> (FetchResult, usize) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let js = Arc::new(CountingFetcher {
            name: "chrome",
            calls: calls.clone(),
        });
        let mut r = make_renderer_with_mocks(vec![js]);
        r.http = Arc::new(answer);
        r.render_js_default = None;
        let res = r
            .fetch(url, &HashMap::new(), None, None, requested_renderer, tdl())
            .await
            .expect("both outcomes are an Ok result");
        (res, calls.load(std::sync::atomic::Ordering::SeqCst))
    }

    const DENIED_HTML: &str = "<html><body><h1>Access Denied</h1>\
        <p>You don't have permission to access this resource.</p></body></html>";

    /// The prod shape: a `.pdf` URL answered 4xx/5xx, which no browser can turn
    /// into a document. Every soft-block status that used to escalate, including
    /// a wall body and a hydratable 404, now returns the HTTP verdict as is.
    #[tokio::test]
    async fn pdf_url_error_status_returns_the_http_verdict_without_a_browser() {
        let cases: [(u16, String); 5] = [
            (
                401,
                "<html><body><h1>401 Authorization Required</h1></body></html>".into(),
            ),
            (403, DENIED_HTML.into()),
            (
                404,
                r#"<html><body><div id="x"></div><script src="/app.js"></script></body></html>"#
                    .into(),
            ),
            (429, "<html><body>Too Many Requests</body></html>".into()),
            (503, DENIED_HTML.into()),
        ];
        for (status, html) in cases {
            let answer = HttpAnswer {
                status,
                html: html.clone(),
                warning: None,
                final_url: None,
            };
            let (res, calls) = auto_fetch_counting_js(
                "https://example.com/menus/Dinner-Menu.PDF?v=2",
                answer,
                None,
            )
            .await;
            assert_eq!(
                calls, 0,
                "HTTP {status} on a PDF URL must not reach a browser"
            );
            assert_eq!(res.status_code, status);
            assert_eq!(res.html, html);
            assert!(
                matches!(
                    res.render_decision,
                    Some(RenderDecision::AutoDefault {
                        chosen: RendererKind::Http
                    })
                ),
                "HTTP {status}: got {:?}",
                res.render_decision
            );
        }
    }

    /// Controls: the exceptions that keep the ladder. A non-PDF URL, a Cloudflare
    /// challenge (body or `cf-mitigated` header) in front of a path that only
    /// looks like a PDF (the academia.edu shape, which chrome cleared into a real
    /// page), a `.pdf` link that redirected to an HTML page, and a hard pin.
    #[tokio::test]
    async fn pdf_url_error_status_still_escalates_where_a_browser_can_help() {
        let cf_challenge = "<html><head><title>Just a moment...</title></head><body>\
            <script>window._cf_chl_opt={cvId:'3'};</script></body></html>";
        let pdf = "https://example.com/download/88637472/paper.pdf";
        let cases: [(&str, &str, HttpAnswer, Option<&str>); 5] = [
            (
                "non-PDF URL",
                "https://example.com/docs/menu",
                HttpAnswer {
                    status: 403,
                    html: DENIED_HTML.into(),
                    warning: None,
                    final_url: None,
                },
                None,
            ),
            (
                "Cloudflare challenge body",
                pdf,
                HttpAnswer {
                    status: 403,
                    html: cf_challenge.into(),
                    warning: None,
                    final_url: None,
                },
                None,
            ),
            (
                "cf-mitigated header",
                pdf,
                HttpAnswer {
                    status: 403,
                    html: DENIED_HTML.into(),
                    warning: Some("cloudflare_mitigated"),
                    final_url: None,
                },
                None,
            ),
            (
                "redirected to an HTML page",
                pdf,
                HttpAnswer {
                    status: 403,
                    html: DENIED_HTML.into(),
                    warning: None,
                    final_url: Some("https://example.com/login?next=paper"),
                },
                None,
            ),
            (
                "hard pin",
                pdf,
                HttpAnswer {
                    status: 403,
                    html: DENIED_HTML.into(),
                    warning: None,
                    final_url: None,
                },
                Some("chrome"),
            ),
        ];
        for (label, url, answer, pin) in cases {
            let (res, calls) = auto_fetch_counting_js(url, answer, pin).await;
            assert_eq!(calls, 1, "{label}: the browser tier must still be tried");
            assert!(
                res.html.contains("rendered"),
                "{label}: the browser's page must win; got {}",
                res.html
            );
        }
    }

    /// A dead link is a 404, not a block: the ladder takes the browser's 404 as
    /// the answer instead of asking Camoufox, which reported it as a 200. A
    /// block page served with a 404 still goes to Camoufox.
    #[cfg(feature = "camoufox")]
    #[tokio::test]
    async fn missing_page_is_the_answer_not_a_block() {
        let missing = "<html><body><h1>Error: 404 Page not found</h1>\
                       <p>Oops! The page you asked for is not here.</p></body></html>";
        let wall = "<html><body><script src=\"https://captcha-delivery.com/c.js\"></script>\
                    </body></html>";
        let shell = "<html><body><div id=\"__next\"></div></body></html>";
        let page = format!(
            "<html><body><article><h1>Real page</h1><p>{}</p></article></body></html>",
            "Genuine prose that no detector could mistake for an interstitial. ".repeat(20)
        );
        for (status, chrome_body, want_status, want_camoufox_calls) in [
            (404, missing, 404, 0),
            (410, missing, 410, 0),
            (404, wall, 200, 1),
            // An empty JS app shell served as 404 is not an answer.
            (404, shell, 200, 1),
        ] {
            let chrome = SeqFetcher::new(
                "chrome",
                vec![MockBehavior::OkStatus(status, chrome_body.to_string())],
            );
            let camoufox = SeqFetcher::new("camoufox", vec![MockBehavior::Ok(page.clone())]);
            let mut r = make_renderer_with_mocks(vec![
                chrome.clone() as Arc<dyn PageFetcher>,
                camoufox.clone() as Arc<dyn PageFetcher>,
            ]);
            r.camoufox_in_auto = true;
            // renderJs: true fetches over HTTP first for the content type.
            // An HTTP failure goes straight to the browsers, and any later
            // HTTP fallback would fail too, so the answer is a browser's.
            r.http = Arc::new(MockFetcher {
                name: "http",
                behavior: MockBehavior::Err("tls handshake eof".to_string()),
            });
            let out = r
                .fetch(
                    "https://example.com/land-notes/the-good",
                    &HashMap::new(),
                    Some(true),
                    None,
                    None,
                    tdl(),
                )
                .await
                .expect("a page either way");
            assert_eq!(out.status_code, want_status, "chrome {status}");
            assert_eq!(camoufox.calls(), want_camoufox_calls, "chrome {status}");
            let want_tier = if want_camoufox_calls == 0 {
                "chrome"
            } else {
                "camoufox"
            };
            assert_eq!(
                out.rendered_with.as_deref(),
                Some(want_tier),
                "chrome {status}"
            );
            assert!(out.block.is_none(), "{:?}", out.block);
        }
    }

    #[test]
    fn url_path_is_pdf_reads_the_lowercased_path_only() {
        for url in [
            "https://example.com/a/b.pdf",
            "https://example.com/A/B.PDF",
            "https://example.com/doc.Pdf?download=1#page=2",
            "https://data.example.org/api/views/5ztz/rows.pdf",
            "https://example.com/files/V27%20April%201911.pdf",
        ] {
            assert!(url_path_is_pdf(url), "{url} names a PDF");
        }
        for url in [
            "https://example.com/view?file=doc.pdf",
            "https://example.com/page#doc.pdf",
            "https://example.com/doc.pdf/",
            "https://example.com/doc.pdfx",
            "https://example.com/pdf",
            "https://example.com/",
            "not a url.pdf",
        ] {
            assert!(!url_path_is_pdf(url), "{url} does not name a PDF");
        }
    }

    #[test]
    fn unrenderable_body_error_covers_binary_bodies_and_the_size_cap() {
        for e in [
            CrwError::UnsupportedContentType("application/zip".into()),
            CrwError::ResponseTooLarge("62914560 bytes (max 52428800)".into()),
        ] {
            assert!(is_unrenderable_body_error(&e), "{e:?}");
        }
        for e in [
            CrwError::HttpError("https://example.com: error decoding response body".into()),
            CrwError::TargetUnreachable("Could not reach https://example.com".into()),
            CrwError::Timeout(5000),
            CrwError::RendererError("Response too large".into()),
            CrwError::HttpError("Response too large: 62914560 bytes (max 52428800)".into()),
        ] {
            assert!(!is_unrenderable_body_error(&e), "{e:?}");
        }
    }

    /// Control: with a healthy budget the same tier IS invoked. Guards against the
    /// floor silently disabling the ladder.
    #[tokio::test]
    async fn healthy_budget_still_invokes_js_tier() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mock = Arc::new(CountingFetcher {
            name: "chrome",
            calls: calls.clone(),
        });
        let r = make_renderer_with_mocks(vec![mock]);

        let res = r
            .fetch_with_js(
                "https://example.com",
                &HashMap::new(),
                None,
                None,
                false,
                true,
                tdl(),
            )
            .await
            .expect("healthy budget must render");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(res.html.contains("rendered"));
    }

    /// Inject a mock impersonated tier the way the routing tests need: the
    /// presence/pin path reads `impersonated`, the hop takes its fetcher from
    /// the factory, so the mock must sit in both. Returns how many hop
    /// clients the factory built.
    #[cfg(feature = "impersonated")]
    fn inject_impersonated(
        r: &mut FallbackRenderer,
        tier: Arc<dyn PageFetcher>,
    ) -> Arc<std::sync::atomic::AtomicUsize> {
        let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = built.clone();
        r.impersonated = Some(tier.clone());
        r.impersonated_hop_factory = Arc::new(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(tier.clone())
        });
        built
    }

    fn make_renderer_with_mocks(mocks: Vec<Arc<dyn PageFetcher>>) -> FallbackRenderer {
        // Builds a REAL HTTP fetcher. The forced-JS arm fetches HTTP before the
        // ladder (content-type check), so any test that exercises it should
        // override `r.http` rather than reach the network.
        let cfg = base_cfg(RendererMode::None);
        let mut r =
            FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        r.js_renderers = mocks;
        r
    }

    /// A JS tier that plays `script` one entry per call (the last entry repeats)
    /// and counts how often it was actually fetched.
    struct SeqFetcher {
        name: &'static str,
        script: Vec<MockBehavior>,
        calls: std::sync::atomic::AtomicUsize,
        /// `Deadline::remaining()` of the latest call.
        last_budget: std::sync::Mutex<Option<Duration>>,
        /// `REQUEST_PROXY_SESSION` of every call, in order.
        sessions: std::sync::Mutex<Vec<Option<String>>>,
        /// `REQUEST_NAV_BUDGET` of every call, in order.
        nav_budgets: std::sync::Mutex<Vec<Option<Duration>>>,
    }

    impl SeqFetcher {
        fn new(name: &'static str, script: Vec<MockBehavior>) -> Arc<Self> {
            Arc::new(Self {
                name,
                script,
                calls: std::sync::atomic::AtomicUsize::new(0),
                last_budget: std::sync::Mutex::new(None),
                sessions: std::sync::Mutex::new(Vec::new()),
                nav_budgets: std::sync::Mutex::new(Vec::new()),
            })
        }
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn last_budget(&self) -> Option<Duration> {
            *self.last_budget.lock().unwrap()
        }
    }

    #[async_trait::async_trait]
    impl PageFetcher for SeqFetcher {
        async fn fetch(
            &self,
            url: &str,
            headers: &HashMap<String, String>,
            wait_for_ms: Option<u64>,
            deadline: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            let i = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self.last_budget.lock().unwrap() = Some(deadline.remaining());
            self.nav_budgets
                .lock()
                .unwrap()
                .push(crate::REQUEST_NAV_BUDGET.try_with(|b| *b).ok().flatten());
            self.sessions.lock().unwrap().push(
                crate::REQUEST_PROXY_SESSION
                    .try_with(|s| s.clone())
                    .ok()
                    .flatten(),
            );
            let behavior = self.script[i.min(self.script.len() - 1)].clone();
            MockFetcher {
                name: self.name,
                behavior,
            }
            .fetch(url, headers, wait_for_ms, deadline)
            .await
        }
        fn name(&self) -> &str {
            self.name
        }
        fn supports_js(&self) -> bool {
            true
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    async fn hedged_fetch(lp: Arc<SeqFetcher>, chrome: Arc<SeqFetcher>) -> CrwResult<FetchResult> {
        let mut r = make_renderer_with_mocks(vec![
            lp as Arc<dyn PageFetcher>,
            chrome as Arc<dyn PageFetcher>,
        ]);
        r.chrome_hedge = true;
        r.fetch_with_js(
            "https://example.com",
            &HashMap::new(),
            None,
            None,
            false,
            true,
            crw_core::Deadline::from_request_ms(30_000),
        )
        .await
    }

    #[test]
    fn hedge_error_repeats_only_for_the_measured_origin_codes() {
        let e = |m: &str| CrwError::RendererError(m.to_string());
        for m in [
            "Navigation failed: PeerFailedVerification",
            "Navigation failed: SslConnectError",
            "Navigation failed: CouldntConnect",
            "Navigation failed: net::ERR_CERT_COMMON_NAME_INVALID",
            "Navigation failed: net::ERR_CERT_DATE_INVALID",
            "Navigation failed: net::ERR_SSL_PROTOCOL_ERROR",
            "Navigation failed: net::ERR_CONNECTION_REFUSED",
            "Navigation failed: net::ERR_ABORTED",
            "Navigation failed: net::ERR_HTTP2_PROTOCOL_ERROR",
        ] {
            assert!(hedge_error_repeats(&e(m)), "{m} should be replayed");
        }
        for m in [
            "Navigation failed: net::ERR_CONNECTION_RESET",
            "Navigation failed: net::ERR_NAME_NOT_RESOLVED",
            "Navigation failed: net::ERR_TUNNEL_CONNECTION_FAILED",
            "Navigation failed: Abort",
            "CDP discovery failed: connection refused",
            "Empty HTML from CDP renderer",
        ] {
            assert!(!hedge_error_repeats(&e(m)), "{m} must still rerun");
        }
        assert!(!hedge_error_repeats(&CrwError::Timeout(30_000)));
    }

    #[tokio::test]
    async fn hedge_both_origin_fault_does_not_rerun_either_tier() {
        let lp = SeqFetcher::new(
            "lightpanda",
            vec![MockBehavior::Err(
                "Navigation failed: PeerFailedVerification".into(),
            )],
        );
        let chrome = SeqFetcher::new(
            "chrome",
            vec![MockBehavior::Err(
                "Navigation failed: net::ERR_CERT_COMMON_NAME_INVALID".into(),
            )],
        );
        let res = hedged_fetch(lp.clone(), chrome.clone()).await;
        assert_eq!(lp.calls(), 1, "lightpanda must not be rerun");
        assert_eq!(chrome.calls(), 1, "chrome must not be rerun");
        match res {
            Err(CrwError::RendererError(m)) => {
                assert!(m.contains("ERR_CERT_COMMON_NAME_INVALID"), "{m}")
            }
            other => panic!("expected chrome's error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn hedge_both_timeout_still_reruns_and_can_be_rescued() {
        let lp = SeqFetcher::new("lightpanda", vec![MockBehavior::Timeout]);
        let chrome = SeqFetcher::new(
            "chrome",
            vec![
                MockBehavior::Timeout,
                MockBehavior::Ok(rich_html("CHROME-")),
            ],
        );
        let res = hedged_fetch(lp.clone(), chrome.clone()).await;
        assert_eq!(lp.calls(), 2, "a timed-out lightpanda leg is rerun");
        assert_eq!(chrome.calls(), 2, "a timed-out chrome leg is rerun");
        let r = res.expect("the chrome rerun rescues the request");
        assert!(r.html.contains("CHROME-"));
    }

    #[tokio::test]
    async fn hedge_mixed_timeout_and_origin_fault_reruns_only_the_timeout() {
        let lp = SeqFetcher::new("lightpanda", vec![MockBehavior::Timeout]);
        let chrome = SeqFetcher::new(
            "chrome",
            vec![MockBehavior::Err(
                "Navigation failed: net::ERR_CONNECTION_REFUSED".into(),
            )],
        );
        let res = hedged_fetch(lp.clone(), chrome.clone()).await;
        assert_eq!(lp.calls(), 2, "the timed-out leg is rerun");
        assert_eq!(chrome.calls(), 1, "the refused leg is replayed, not rerun");
        match res {
            Err(CrwError::RendererError(m)) => assert!(m.contains("ERR_CONNECTION_REFUSED"), "{m}"),
            other => panic!("expected chrome's error last, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn hedge_internal_fault_still_reruns() {
        let lp = SeqFetcher::new(
            "lightpanda",
            vec![MockBehavior::Err(
                "Navigation failed: SslConnectError".into(),
            )],
        );
        let chrome = SeqFetcher::new(
            "chrome",
            vec![
                MockBehavior::Err("CDP discovery failed: connection refused".into()),
                MockBehavior::Ok(rich_html("CHROME-")),
            ],
        );
        let res = hedged_fetch(lp.clone(), chrome.clone()).await;
        assert_eq!(lp.calls(), 1, "lightpanda's origin fault is replayed");
        assert_eq!(chrome.calls(), 2, "our own CDP fault is rerun");
        assert!(
            res.expect("rescued by the chrome rerun")
                .html
                .contains("CHROME-")
        );
    }

    #[tokio::test]
    async fn proxy_active_lightpanda_only_fails_closed() {
        // When a proxy is active but the only JS renderer is lightpanda (which
        // cannot proxy), fetch_with_js must hard-error, never egress direct.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp]);
        let entry = Arc::new(crw_core::ProxyEntry::parse("http://p:8080").unwrap());
        // Call fetch_with_js directly to isolate the lightpanda guard from the
        // HTTP pre-fetch (which would otherwise fail against the fake proxy).
        let res = REQUEST_PROXY
            .scope(Some(entry), async {
                r.fetch_with_js(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    false,
                    true,
                    crw_core::Deadline::from_request_ms(5000),
                )
                .await
            })
            .await;
        assert!(
            res.is_err(),
            "lightpanda-only + proxy active must fail closed, got {res:?}"
        );
    }

    #[tokio::test]
    async fn proxy_active_prefers_chrome_over_lightpanda() {
        // With a proxy active, lightpanda is skipped and chrome (proxy-capable)
        // serves the request.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);
        let entry = Arc::new(crw_core::ProxyEntry::parse("http://p:8080").unwrap());
        let res = REQUEST_PROXY
            .scope(Some(entry), async {
                r.fetch_with_js(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    false,
                    true,
                    crw_core::Deadline::from_request_ms(5000),
                )
                .await
            })
            .await
            .unwrap();
        assert_eq!(res.rendered_with.as_deref(), Some("chrome"));
    }

    #[tokio::test]
    async fn fetch_with_pinned_renderer_filters_pool() {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("chrome"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(result.html.contains("CHROME-"), "expected chrome output");
        assert_eq!(result.rendered_with.as_deref(), Some("chrome"));
    }

    #[tokio::test]
    async fn fetch_with_pinned_renderer_unknown_returns_error() {
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![chrome]);

        let err = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("lightpanda"),
                tdl(),
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("lightpanda") && msg.contains("chrome"),
            "expected error to name pinned + available: {msg}"
        );
    }

    // -- impersonated-http tier routing ----------------------------------

    /// The Amazon interstitial fixture: HTTP 200, small body, the full IT
    /// sentence. Anything serving this shape must escalate.
    #[cfg(feature = "impersonated")]
    fn amazon_interstitial_html() -> String {
        "<html><body><p>Fai clic sul pulsante qui sotto per continuare a fare \
         acquisti.</p></body></html>"
            .to_string()
    }

    /// A recognizable SPA shell (no wall markers, `needs_js_rendering` true).
    #[cfg(feature = "impersonated")]
    fn spa_shell_html() -> String {
        r#"<html><body><div id="root"></div><script src="/app.js"></script></body></html>"#
            .to_string()
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_auto_wall_falls_through_impersonated_before_js() {
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::OkStatus(200, amazon_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::Ok(rich_html("IMP-")),
        }) as Arc<dyn PageFetcher>;
        // The ladder must never be consulted: a fetch here fails the test.
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Panic(
                "the JS ladder must not run when the impersonated hop accepts",
            ),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = http;
        inject_impersonated(&mut r, impersonated);

        let result = r
            .fetch(
                "https://www.amazon.it/dp/B0FHQGLXBP",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.rendered_with.as_deref(),
            Some("impersonated-http"),
            "the hop must win the wall shape"
        );
        assert!(result.html.contains("IMP-"));
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::Failover {
                chain: vec![RendererKind::Http, RendererKind::ImpersonatedHttp],
                reason: FailoverErrorKind::VendorBlock,
            })
        );
    }

    /// Serves a PDF, the shape the impersonated client got from
    /// industrial.panasonic.com while plain HTTP stalled.
    #[cfg(feature = "impersonated")]
    struct PdfFetcher;

    #[cfg(feature = "impersonated")]
    #[async_trait::async_trait]
    impl PageFetcher for PdfFetcher {
        async fn fetch(
            &self,
            url: &str,
            _headers: &HashMap<String, String>,
            _wait_for_ms: Option<u64>,
            _deadline: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            let mut r = MockFetcher {
                name: "impersonated-http",
                behavior: MockBehavior::Ok(String::new()),
            }
            .fetch(url, &HashMap::new(), None, tdl())
            .await?;
            r.content_type = Some("application/pdf".into());
            r.raw_bytes = Some(b"%PDF-1.7\n%%EOF\n".to_vec());
            Ok(r)
        }
        fn name(&self) -> &str {
            "impersonated-http"
        }
        fn supports_js(&self) -> bool {
            false
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    /// Plain HTTP stalls on a `.pdf` URL: the hop runs (no browser tier can
    /// fetch a PDF) and its PDF ends the chain, although a PDF has no HTML for
    /// the page predicates. Off a PDF path a stall still skips the hop.
    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_auto_pdf_stall_takes_the_impersonated_hop() {
        for render_js in [None, Some(false)] {
            let http = Arc::new(MockFetcher {
                name: "http",
                behavior: MockBehavior::Timeout,
            }) as Arc<dyn PageFetcher>;
            let chrome = Arc::new(MockFetcher {
                name: "chrome",
                behavior: MockBehavior::Panic("the ladder must not run once the hop has the PDF"),
            }) as Arc<dyn PageFetcher>;
            let mut r = make_renderer_with_mocks(vec![chrome]);
            r.http = http;
            let built = inject_impersonated(&mut r, Arc::new(PdfFetcher));
            let result = r
                .fetch(
                    "https://industrial.panasonic.com/cdbs/www-data/pdf/RDF0000/ABA0000C1018.pdf",
                    &HashMap::new(),
                    render_js,
                    None,
                    None,
                    tdl(),
                )
                .await
                .unwrap_or_else(|e| panic!("render_js={render_js:?}: {e:?}"));
            assert_eq!(result.content_type.as_deref(), Some("application/pdf"));
            assert_eq!(result.rendered_with.as_deref(), Some("impersonated-http"));
            assert_eq!(built.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_auto_html_stall_still_skips_the_impersonated_hop() {
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Timeout,
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = http;
        let built = inject_impersonated(
            &mut r,
            Arc::new(MockFetcher {
                name: "impersonated-http",
                behavior: MockBehavior::Panic("a stalled HTML origin is slow to every client"),
            }),
        );
        let result = r
            .fetch(
                "https://slow.example/page",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(result.rendered_with.as_deref(), Some("chrome"));
        assert_eq!(built.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_auto_clean_site_never_consults_impersonated() {
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(rich_html("CLEAN-")),
        }) as Arc<dyn PageFetcher>;
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::Panic("clean sites must stay on the plain HTTP tier"),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(Vec::new());
        r.http = http;
        inject_impersonated(&mut r, impersonated);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(result.rendered_with.as_deref(), Some("http"));
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::AutoDefault {
                chosen: RendererKind::Http
            })
        );
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_auto_impersonated_still_blocked_continues_to_ladder() {
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::OkStatus(200, amazon_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::OkStatus(200, amazon_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = http;
        let built = inject_impersonated(&mut r, impersonated);

        let result = r
            .fetch(
                "https://walled.example/product",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.rendered_with.as_deref(),
            Some("chrome"),
            "a hop that stays blocked must fall through to the ladder"
        );
        assert_eq!(
            built.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "exactly one fresh hop client per walled fetch"
        );
    }

    /// rcgroups.com's thread pages: plain HTTP gets Varnish's 202 proof-of-work
    /// page (or its body stalls), the impersonated client a 409, and only a
    /// browser gets the thread. The hop's 409 must not end the chain: before
    /// the 2xx gate prod answered "Target returned 409 Error" at 11 s where the
    /// ladder had served it.
    #[cfg(feature = "impersonated")]
    fn rcgroups_pow_html() -> String {
        "<!DOCTYPE html><html><head><script>window.POW_CHALLENGE_DATA={\
         challenge_nonce:'59d5a335f14ce951c89b812db6f283f7',difficulty:'4',\
         headless_check:'1'};(async()=>{location.reload()})()</script></head>\
         <body><noscript><h1>JavaScript Required</h1>\
         <p>Please enable JavaScript to continue.</p></noscript></body></html>"
            .to_string()
    }

    fn conflict_html() -> String {
        "<html><head><title>409 Conflict</title></head><body><h1>Error 409 Conflict</h1>\
         <p>Conflict. The request could not be completed with the state of the \
         target resource. Guru Meditation: XID 128371923.</p><hr><p>Varnish cache \
         server</p></body></html>"
            .to_string()
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_auto_impersonated_4xx_keeps_the_ladder_going() {
        let plain_shapes = [
            // The slow-body cut is a fingerprint-shaped transport error: the
            // shape that fires the hop.
            MockBehavior::Err("the body did not arrive within the tier timeout".into()),
            MockBehavior::OkStatus(202, rcgroups_pow_html()),
        ];
        for (i, plain) in plain_shapes.into_iter().enumerate() {
            for (hop_name, hop) in [
                ("409", MockBehavior::OkStatus(409, conflict_html())),
                ("502", MockBehavior::OkStatus(502, conflict_html())),
                ("202 PoW", MockBehavior::OkStatus(202, rcgroups_pow_html())),
            ] {
                let http = Arc::new(MockFetcher {
                    name: "http",
                    behavior: plain.clone(),
                }) as Arc<dyn PageFetcher>;
                let chrome = Arc::new(MockFetcher {
                    name: "chrome",
                    behavior: MockBehavior::Ok(rich_html("THREAD-")),
                }) as Arc<dyn PageFetcher>;
                let mut r = make_renderer_with_mocks(vec![chrome]);
                r.http = http;
                let built = inject_impersonated(
                    &mut r,
                    Arc::new(MockFetcher {
                        name: "impersonated-http",
                        behavior: hop,
                    }),
                );
                let result = r
                    .fetch(
                        "https://www.rcgroups.com/forums/showthread.php?4821483",
                        &HashMap::new(),
                        None,
                        None,
                        None,
                        tdl(),
                    )
                    .await
                    .unwrap_or_else(|e| panic!("plain #{i}, hop {hop_name}: {e:?}"));
                assert_eq!(
                    result.rendered_with.as_deref(),
                    Some("chrome"),
                    "plain #{i}, hop {hop_name}: the browser must answer"
                );
                assert_eq!(result.status_code, 200);
                assert!(result.html.contains("THREAD-"));
                if i == 0 {
                    assert_eq!(built.load(std::sync::atomic::Ordering::SeqCst), 1);
                }
            }
        }
    }

    /// The plain-HTTP half of the rcgroups.com shape, no impersonated tier:
    /// Varnish answers the plain client a 409 about 10 s in. That is its bot
    /// verdict, so auto escalates exactly as on a 403, and the browser answers.
    #[tokio::test]
    async fn fetch_auto_plain_409_escalates_to_the_browser() {
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::OkStatus(409, conflict_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("THREAD-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = http;
        let result = r
            .fetch(
                "https://www.rcgroups.com/forums/showthread.php?4821483",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(result.rendered_with.as_deref(), Some("chrome"));
        assert_eq!(result.status_code, 200);
        assert!(result.html.contains("THREAD-"));
    }

    /// Shopify's product pages: plain HTTP gets a 429, the hop the product's
    /// real 404. That 404 is the answer (the page is gone), as on the HTTP
    /// tier, not a reason to run the ladder into a "rate limited" verdict.
    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_auto_impersonated_missing_page_is_the_answer() {
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::OkStatus(
                429,
                "<html><body><h1>Too Many Requests</h1></body></html>".to_string(),
            ),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Panic("a real 404 from the hop ends the chain"),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = http;
        inject_impersonated(
            &mut r,
            Arc::new(MockFetcher {
                name: "impersonated-http",
                behavior: MockBehavior::OkStatus(
                    404,
                    format!(
                        "<html><body><h1>404 Not Found</h1><p>This page no longer \
                         exists but we think you'll love these.</p>{}</body></html>",
                        rich_html("SHOP-")
                    ),
                ),
            }),
        );
        let result = r
            .fetch(
                "https://shop.example/products/gone",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(result.rendered_with.as_deref(), Some("impersonated-http"));
        assert_eq!(result.status_code, 404);
    }

    /// `renderJs: false` has no ladder after the hop, and still takes only a
    /// 2xx (or a missing page) from it: a 409 is not a better answer than the
    /// wall plain HTTP got.
    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn render_js_false_keeps_the_plain_answer_over_an_impersonated_4xx() {
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::OkStatus(
                429,
                "<html><body><h1>Too Many Requests</h1></body></html>".to_string(),
            ),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(Vec::new());
        r.http = http;
        let built = inject_impersonated(
            &mut r,
            Arc::new(MockFetcher {
                name: "impersonated-http",
                behavior: MockBehavior::OkStatus(409, conflict_html()),
            }),
        );
        let result = r
            .fetch(
                "https://www.rcgroups.com/forums/showthread.php?4821483",
                &HashMap::new(),
                Some(false),
                None,
                None,
                tdl(),
            )
            .await;
        assert_eq!(built.load(std::sync::atomic::Ordering::SeqCst), 1);
        match result {
            Ok(r) => {
                assert_ne!(r.rendered_with.as_deref(), Some("impersonated-http"));
                assert_eq!(r.status_code, 429);
            }
            Err(e) => assert!(!format!("{e:?}").contains("409"), "{e:?}"),
        }
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_auto_spa_shell_skips_impersonated() {
        // An SPA shell needs JS; impersonation cannot execute it, so the hop
        // must not fire and the ladder serves directly.
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(spa_shell_html()),
        }) as Arc<dyn PageFetcher>;
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::Panic("the hop must not fire on SPA shapes"),
        }) as Arc<dyn PageFetcher>;
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp]);
        r.http = http;
        inject_impersonated(&mut r, impersonated);

        let result = r
            .fetch(
                "https://spa.example/page",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(result.rendered_with.as_deref(), Some("lightpanda"));
    }

    /// A JS shell served BY THE HOP: the impersonated client cleared the TLS
    /// gate and got the origin's real server HTML, but that HTML is a
    /// client-rendered shell. It carries well over `MIN_RENDERED_TEXT_LEN`
    /// characters of nav/banner text, so the bare `acceptable` gate would take
    /// it and end the chain. The ladder must still run.
    #[cfg(feature = "impersonated")]
    fn hydrated_shell_html() -> String {
        format!(
            r#"<html><body><nav>{}</nav><div id="root"></div><script src="/app.js"></script></body></html>"#,
            "Home Shop Account Cart Help Sign in Cookies "
        )
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_auto_impersonated_js_shell_continues_to_ladder() {
        // The hop clears the wall but comes back with a client-rendered shell.
        // Accepting it would bill a shell as a success and skip the browser
        // that renders the actual page, which is the recall regression the
        // hop's accept gate exists to prevent.
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::OkStatus(200, amazon_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::OkStatus(200, hydrated_shell_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = http;
        inject_impersonated(&mut r, impersonated);

        let result = r
            .fetch(
                "https://shop.example.it/p/123",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.rendered_with.as_deref(),
            Some("chrome"),
            "a hop body the ladder would escalate must not end the chain"
        );
        assert!(result.html.contains("CHROME-"));
    }

    /// The pin has no ladder to fall through to, so it must return ordinary
    /// non-wall shapes as results. A thin body is not a wall: it gets an
    /// actionable hint, exactly as a hard browser pin's thin render does.
    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_pinned_impersonated_http_thin_body_warns_instead_of_erroring() {
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::OkStatus(
                200,
                "<html><body><p>Short.</p></body></html>".to_string(),
            ),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(Vec::new());
        inject_impersonated(&mut r, impersonated);

        let result = r
            .fetch(
                "https://example.com/tiny",
                &HashMap::new(),
                None,
                None,
                Some("impersonated-http"),
                tdl(),
            )
            .await
            .expect("a thin but unwalled body must come back as a result");
        assert_eq!(result.rendered_with.as_deref(), Some("impersonated-http"));
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::UserPinned {
                renderer: RendererKind::ImpersonatedHttp
            })
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("little or no content")),
            "a thin pinned result must carry the hint, got {:?}",
            result.warnings
        );
    }

    /// A PDF reaches the pin arm with an EMPTY `html` (the bytes live in
    /// `raw_bytes`), which every body-shaped detector reads as a structural
    /// failure. It is not a wall, and the pin must hand it back so the
    /// downstream PDF parser sees it.
    #[cfg(feature = "impersonated")]
    #[test]
    fn impersonated_pdf_result_is_not_a_wall() {
        let r = make_renderer_with_mocks(Vec::new());
        let mut res = fr(200, "");
        res.content_type = Some("application/pdf".to_string());
        res.raw_bytes = Some(b"%PDF-1.4".to_vec());
        res.rendered_with = Some("pdf".to_string());
        assert!(
            !r.impersonation_blocked(&res),
            "a PDF must not be reported as an anti-bot wall"
        );
        // The auto-chain hop is stricter on purpose: an empty body is not
        // content, so the ladder still gets its turn.
        assert!(!r.impersonation_accepted(&res));
    }

    /// A 404 is a real answer from the origin, not an anti-bot block. Pinning
    /// the tier on a crawl must not turn every dead link into a fabricated
    /// wall verdict.
    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_pinned_impersonated_http_404_is_not_a_wall() {
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::OkStatus(404, rich_html("GONE-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(Vec::new());
        inject_impersonated(&mut r, impersonated);

        let result = r
            .fetch(
                "https://example.com/missing",
                &HashMap::new(),
                None,
                None,
                Some("impersonated-http"),
                tdl(),
            )
            .await
            .expect("a 404 body must come back as a result, not a wall error");
        assert_eq!(result.status_code, 404);
        assert_eq!(result.rendered_with.as_deref(), Some("impersonated-http"));
    }

    /// A 403 IS a wall, and the hard-pin contract says failures surface.
    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_pinned_impersonated_http_hard_block_status_errors() {
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::OkStatus(403, rich_html("DENIED-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(Vec::new());
        inject_impersonated(&mut r, impersonated);

        let res = r
            .fetch(
                "https://walled.example/denied",
                &HashMap::new(),
                None,
                None,
                Some("impersonated-http"),
                tdl(),
            )
            .await;
        assert!(
            res.is_err(),
            "a pinned 403 must surface as an error, got {res:?}"
        );
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_pinned_impersonated_http_uses_tier() {
        // The pin runs BEFORE any plain HTTP fetch (no forced renderJs, no
        // HTTP prefetch), so the http mock panicking proves the ordering.
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Panic("an impersonated pin must not fetch plain HTTP first"),
        }) as Arc<dyn PageFetcher>;
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::Ok(rich_html("PIN-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(Vec::new());
        r.http = http;
        inject_impersonated(&mut r, impersonated);

        let result = r
            .fetch(
                "https://www.amazon.it/dp/B0FHQGLXBP",
                &HashMap::new(),
                None,
                None,
                Some("impersonated-http"),
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(result.rendered_with.as_deref(), Some("impersonated-http"));
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::UserPinned {
                renderer: RendererKind::ImpersonatedHttp
            })
        );
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_pinned_impersonated_http_without_tier_errors() {
        // Tier disabled (config kill switch leaves the field None): the pin is
        // a hard contract, so it errors instead of silently falling back.
        let http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Panic("a missing impersonated tier must error, not fetch HTTP"),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(Vec::new());
        r.http = http;
        r.impersonated = None;

        let res = r
            .fetch(
                "https://www.amazon.it/dp/B0FHQGLXBP",
                &HashMap::new(),
                None,
                None,
                Some("impersonated-http"),
                tdl(),
            )
            .await;
        assert!(res.is_err(), "expected an error, got {res:?}");
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn pinned_impersonated_with_bad_request_proxy_fails_closed() {
        // REQUEST_PROXY is honored via `ImpersonatedFetcher::with_proxy`, which
        // is fail-closed: a malformed proxy URL must surface as an error, never
        // as a silent direct egress (real-IP leak) from the pinned tier.
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::Panic("a set proxy must route the pin, never the shared tier"),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(Vec::new());
        inject_impersonated(&mut r, impersonated);
        // A syntactically valid but unreachable proxy (loopback port 1):
        // the pin must error on the dead proxy rather than fall back to a
        // direct egress. The malformed-URL case is covered by the module's
        // `client_build_is_fail_closed_with_bad_proxy` unit test.
        let entry = Arc::new(crw_core::ProxyEntry::parse("http://127.0.0.1:1").unwrap());
        let res = REQUEST_PROXY
            .scope(Some(entry), async {
                r.fetch(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    Some("impersonated-http"),
                    tdl(),
                )
                .await
            })
            .await;
        assert!(
            res.is_err(),
            "a pinned impersonated request with a dead proxy must error, got {res:?}"
        );
    }

    #[cfg(feature = "impersonated")]
    #[tokio::test]
    async fn fetch_pinned_impersonated_http_wall_shaped_result_errors() {
        // The pin runs the accept gate: a wall-shaped result surfaces as an
        // error, never as a billed userPinned success.
        let impersonated = Arc::new(MockFetcher {
            name: "impersonated-http",
            behavior: MockBehavior::OkStatus(200, amazon_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(Vec::new());
        inject_impersonated(&mut r, impersonated);

        let res = r
            .fetch(
                "https://walled.example/product",
                &HashMap::new(),
                None,
                None,
                Some("impersonated-http"),
                tdl(),
            )
            .await;
        match res {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("anti-bot block"),
                    "expected the wall verdict in the error, got: {msg}"
                );
            }
            Ok(r) => panic!(
                "a wall-shaped pinned result must error, got Ok {:?}",
                r.rendered_with
            ),
        }
    }

    #[tokio::test]
    async fn fetch_pinned_impersonated_http_without_feature_errors() {
        // A pin naming a tier the instance cannot construct must error, never
        // silently fall back. Runs in both builds; with the feature on, the
        // tier is explicitly disabled to reach the same absent-tier state.
        #[cfg(feature = "impersonated")]
        {
            let mut r = make_renderer_with_mocks(Vec::new());
            r.impersonated = None;
            let res = r
                .fetch(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    Some("impersonated-http"),
                    tdl(),
                )
                .await;
            assert!(res.is_err());
            return;
        }
        #[cfg(not(feature = "impersonated"))]
        {
            let r = make_renderer_with_mocks(Vec::new());
            let res = r
                .fetch(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    Some("impersonated-http"),
                    tdl(),
                )
                .await;
            match res {
                Err(e) => assert!(
                    e.to_string().contains("impersonated"),
                    "expected the missing-tier error, got: {e}"
                ),
                Ok(r) => panic!("lean build must not serve an impersonated pin: {r:?}"),
            }
        }
    }

    #[tokio::test]
    async fn fetch_with_renderer_auto_uses_full_chain() {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        // First renderer in the chain wins when both succeed.
        assert!(result.html.contains("LP-"), "expected lightpanda first");
    }

    #[tokio::test]
    async fn failover_skips_renderer_that_returns_failed_render() {
        // LightPanda returns HTML with a Next.js error boundary marker.
        // The chain must skip it and use Chrome's healthy result.
        let bad_lp_html = format!(
            "<html><body><div id=\"__next-error-0\">{}</div></body></html>",
            "x".repeat(200)
        );
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(bad_lp_html),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-OK")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert!(result.html.contains("CHROME-OK"));
        assert_eq!(result.rendered_with.as_deref(), Some("chrome"));
    }

    #[tokio::test]
    async fn failover_surfaces_warning_when_only_failed_render_available() {
        // Only LightPanda is configured and it returns a failed render. The
        // call must succeed (best-effort thin_result fallback) but the warning
        // must name the failure so callers can surface it to the user.
        let bad_lp_html = format!(
            "<html><body><div id=\"__next-error-0\">{}</div></body></html>",
            "x".repeat(200)
        );
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(bad_lp_html),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        let warning = result.warning.expect("expected warning to be set");
        assert!(
            warning.contains("lightpanda") && warning.contains("nextjs_client_error"),
            "warning should name renderer + reason: {warning}"
        );
    }

    #[tokio::test]
    async fn failover_concats_warnings_across_two_failed_renderers() {
        // Both renderers return failed-render HTML. The fallback `thin_result`
        // should carry warnings from BOTH attempts so debugging captures the
        // full chain, not just the first failure.
        let bad_lp_html = format!(
            "<html><body><div id=\"__next-error-0\">{}</div></body></html>",
            "x".repeat(200)
        );
        let bad_chrome_html = format!(
            "<html><body><div id=\"__next_error__\">{}</div></body></html>",
            "y".repeat(200)
        );
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(bad_lp_html),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(bad_chrome_html),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        let warning = result.warning.expect("expected warning to be set");
        assert!(
            warning.contains("lightpanda") && warning.contains("chrome"),
            "warning should mention both renderers: {warning}"
        );
    }

    #[tokio::test]
    async fn fetch_pinned_renderer_failure_propagates() {
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Err("boom".into()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        // Stub the HTTP tier: the forced-JS arm fetches it before the ladder, so
        // without this the assertion depends on reaching example.com over the
        // network — and now that a JS failure can fall back to the HTTP body,
        // this test is the only thing pinning the hard-pin exclusion.
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(rich_html("HTTP-")),
        });

        let err = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("chrome"),
                tdl(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("boom"));
    }

    /// `renderJs:true` used to be the only arm that threw away a perfectly good
    /// HTTP body when the JS ladder failed, so a forced-JS scrape returned a 504
    /// while holding the document.
    #[tokio::test]
    async fn forced_js_failure_falls_back_to_http_body() {
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Err("Timeout after 1ms".into()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(rich_html("HTTP-")),
        });

        let res = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true), // forced JS
                None,
                None, // unpinned
                tdl(),
            )
            .await
            .expect("a failed JS ladder must not discard a valid HTTP body");
        assert!(res.html.contains("HTTP-"));
        // A 2xx fallback is the motivating case and the one most at risk of
        // going out silently: the caller asked for a browser, is billed either
        // way, and has nothing else in the response to tell them they got HTTP.
        assert!(
            res.warning
                .as_deref()
                .is_some_and(|w| w.contains("js_escalation_failed")),
            "every forced-JS fallback must be announced; got {:?}",
            res.warning
        );
        assert!(
            res.warning
                .as_deref()
                .is_some_and(|w| w.contains(JS_ESCALATION_FAILED)),
            "single.rs reads this exact prefix to skip re-escalation: {:?}",
            res.warning
        );
    }

    /// A 4xx/5xx body is usually an error shell, so the swap is surfaced rather
    /// than made silently — same rule the auto arm applies.
    #[tokio::test]
    async fn forced_js_failure_on_soft_block_warns() {
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Err("Timeout after 1ms".into()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::OkStatus(403, rich_html("SHELL-")),
        });

        let res = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .expect("soft-block bodies still ship, with a warning");
        assert!(
            res.warning
                .as_deref()
                .is_some_and(|w| w.contains("js_escalation_failed")),
            "the caller must be able to tell the JS tier failed; got {:?}",
            res.warning
        );
    }

    /// A capture has no HTTP substitute: returning a body with no `screenshot`
    /// field would silently drop the thing the caller actually asked for.
    #[tokio::test]
    async fn forced_js_failure_with_screenshot_fails_closed() {
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Err("Timeout after 1ms".into()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(rich_html("HTTP-")),
        });

        // `render_js: None`, not `Some(true)`: a real caller just sends
        // `formats: ["screenshot"]`, and :1242 is what forces them onto this
        // arm. Passing None exercises that promotion together with the guard.
        let err = REQUEST_SCREENSHOT
            .scope(
                Some(ScreenshotReq::default()),
                r.fetch(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    None,
                    tdl(),
                ),
            )
            .await
            .expect_err("a screenshot request cannot be satisfied by an HTTP body");
        assert!(err.to_string().contains("Timeout"), "got {err:?}");
    }

    fn one_wait() -> Option<Arc<[crw_core::actions::ScrapeAction]>> {
        Some(Arc::from(vec![crw_core::actions::ScrapeAction::Wait {
            milliseconds: Some(10),
            selector: None,
            optional: false,
        }]))
    }

    /// Browser actions have no HTTP substitute either: an HTTP body would come
    /// back as the first page the caller asked us to get past (issue #658).
    #[tokio::test]
    async fn forced_js_failure_with_actions_fails_closed() {
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Err("Timeout after 1ms".into()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(rich_html("HTTP-")),
        });
        let err = REQUEST_ACTIONS
            .scope(
                one_wait(),
                r.fetch(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    None,
                    tdl(),
                ),
            )
            .await
            .expect_err("actions cannot be satisfied by an HTTP body");
        assert!(err.to_string().contains("Timeout"), "got {err:?}");
    }

    /// LightPanda cannot drive a page the way actions need, so a request with
    /// actions skips it and lands on Chrome, exactly like a screenshot.
    #[tokio::test]
    async fn actions_skip_lightpanda_for_chrome() {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);
        let res = REQUEST_ACTIONS
            .scope(one_wait(), async {
                r.fetch_with_js(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    false,
                    true,
                    crw_core::Deadline::from_request_ms(5000),
                )
                .await
            })
            .await
            .unwrap();
        assert_eq!(res.rendered_with.as_deref(), Some("chrome"));
    }

    /// With only LightPanda configured, actions fail closed with a message that
    /// names them, not a screenshot.
    #[tokio::test]
    async fn actions_with_only_lightpanda_fail_closed() {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp]);
        let err = REQUEST_ACTIONS
            .scope(one_wait(), async {
                r.fetch_with_js(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    false,
                    true,
                    crw_core::Deadline::from_request_ms(5000),
                )
                .await
            })
            .await
            .expect_err("no tier can run the actions");
        assert!(err.to_string().contains("browser actions"), "got {err:?}");
    }

    #[test]
    fn dismiss_cookies_scope_makes_a_page_session_required() {
        assert!(!dismiss_cookies_requested());
        assert!(!page_session_required());
        REQUEST_DISMISS_COOKIES.sync_scope(true, || {
            assert!(dismiss_cookies_requested());
            assert!(page_session_required());
            assert_eq!(page_session_reason(), "cookie dismissal was requested");
        });
        REQUEST_DISMISS_COOKIES.sync_scope(false, || {
            assert!(!dismiss_cookies_requested());
            assert!(!page_session_required());
        });
    }

    /// Cookie dismissal runs on a live Chrome page: LightPanda is skipped for
    /// Chrome, exactly like a screenshot or actions.
    #[tokio::test]
    async fn dismiss_cookies_skips_lightpanda_for_chrome() {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);
        let res = REQUEST_DISMISS_COOKIES
            .scope(true, async {
                r.fetch_with_js(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    false,
                    true,
                    crw_core::Deadline::from_request_ms(5000),
                )
                .await
            })
            .await
            .unwrap();
        assert_eq!(res.rendered_with.as_deref(), Some("chrome"));
    }

    /// The forced-JS arm: a flagged request with no `renderJs` still reaches the
    /// JS ladder, and a failure there is not papered over with an HTTP body.
    #[tokio::test]
    async fn dismiss_cookies_forces_js_and_fails_closed() {
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Err("Timeout after 1ms".into()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(rich_html("HTTP-")),
        });
        let err = REQUEST_DISMISS_COOKIES
            .scope(
                true,
                r.fetch(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    None,
                    tdl(),
                ),
            )
            .await
            .expect_err("a flagged request cannot be satisfied by an HTTP body");
        assert!(err.to_string().contains("Timeout"), "got {err:?}");
    }

    /// With only LightPanda configured the request fails closed and says why.
    #[tokio::test]
    async fn dismiss_cookies_with_only_lightpanda_names_the_flag() {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp]);
        let err = REQUEST_DISMISS_COOKIES
            .scope(true, async {
                r.fetch_with_js(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    false,
                    true,
                    crw_core::Deadline::from_request_ms(5000),
                )
                .await
            })
            .await
            .expect_err("no tier can serve it");
        assert!(err.to_string().contains("cookie dismissal"), "got {err:?}");
    }

    type BoxedUnit = std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;

    /// chrome_proxy calls for one failed Chrome attempt. In the main ladder the
    /// failure escalates to it; held out as the hard-block arm it is never asked.
    async fn proxy_calls_for_thin_chrome<F>(scope: F) -> usize
    where
        F: FnOnce(BoxedUnit) -> BoxedUnit,
    {
        let chrome = SeqFetcher::new(
            "chrome",
            vec![MockBehavior::Err(
                "Navigation failed: net::ERR_FAILED".into(),
            )],
        );
        let proxy = SeqFetcher::new("chrome_proxy", vec![MockBehavior::Ok(rich_html("PROXY-"))]);
        let mut r = make_renderer_with_mocks(vec![
            chrome as Arc<dyn PageFetcher>,
            proxy.clone() as Arc<dyn PageFetcher>,
        ]);
        r.auto_egress_escalation = true;
        let r = Arc::new(r);
        let r2 = r.clone();
        let fut = async move {
            let _ = r2
                .fetch(
                    "https://example.com",
                    &HashMap::new(),
                    Some(true),
                    None,
                    Some("auto"),
                    crw_core::Deadline::from_request_ms(20_000),
                )
                .await;
        };
        scope(Box::pin(fut)).await;
        proxy.calls()
    }

    #[tokio::test]
    async fn dismiss_cookies_holds_chrome_proxy_out_of_the_main_ladder() {
        // Control: a screenshot keeps chrome_proxy in the ladder, so a thin Chrome
        // answer escalates to it. Proves the probe tells the two arms apart.
        let in_ladder = proxy_calls_for_thin_chrome(|f| {
            Box::pin(REQUEST_SCREENSHOT.scope(Some(ScreenshotReq::default()), f))
        })
        .await;
        assert!(
            in_ladder >= 1,
            "control: screenshot keeps chrome_proxy in-ladder"
        );
        // Actions are the reference behaviour for the hold-out.
        let actions =
            proxy_calls_for_thin_chrome(|f| Box::pin(REQUEST_ACTIONS.scope(one_wait(), f))).await;
        assert_eq!(actions, 0, "actions hold chrome_proxy out");
        let flagged =
            proxy_calls_for_thin_chrome(|f| Box::pin(REQUEST_DISMISS_COOKIES.scope(true, f))).await;
        assert_eq!(
            flagged, 0,
            "cookie dismissal holds chrome_proxy out like actions"
        );
    }

    /// When chrome_proxy is the only Chrome tier there is nothing to hold it out
    /// for: it stays in the ladder, or the flagged request would have no tier.
    #[tokio::test]
    async fn dismiss_cookies_keeps_chrome_proxy_when_it_is_the_only_chrome() {
        let proxy = SeqFetcher::new("chrome_proxy", vec![MockBehavior::Ok(rich_html("PROXY-"))]);
        let mut r = make_renderer_with_mocks(vec![proxy.clone() as Arc<dyn PageFetcher>]);
        r.auto_egress_escalation = true;
        let res = REQUEST_DISMISS_COOKIES
            .scope(true, async {
                r.fetch(
                    "https://example.com",
                    &HashMap::new(),
                    Some(true),
                    None,
                    Some("auto"),
                    crw_core::Deadline::from_request_ms(20_000),
                )
                .await
            })
            .await
            .unwrap();
        assert_eq!(proxy.calls(), 1);
        assert_eq!(res.rendered_with.as_deref(), Some("chrome_proxy"));
    }

    /// The real production failure is a deadline, and `MockBehavior::Err` can
    /// only build a `RendererError` — so the timeout shape gets its own fetcher.
    #[tokio::test]
    async fn forced_js_timeout_falls_back_to_http_body() {
        struct TimesOut;
        #[async_trait::async_trait]
        impl PageFetcher for TimesOut {
            async fn fetch(
                &self,
                _u: &str,
                _h: &HashMap<String, String>,
                _w: Option<u64>,
                _d: crw_core::Deadline,
            ) -> CrwResult<FetchResult> {
                Err(CrwError::Timeout(1))
            }
            fn name(&self) -> &str {
                "chrome"
            }
            fn supports_js(&self) -> bool {
                true
            }
            async fn is_available(&self) -> bool {
                true
            }
        }

        let mut r = make_renderer_with_mocks(vec![Arc::new(TimesOut)]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(rich_html("HTTP-")),
        });

        let res = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .expect("a ladder timeout must not discard a valid HTTP body");
        assert!(res.html.contains("HTTP-"));
        assert_eq!(res.rendered_with.as_deref(), Some("http"));
    }

    /// An HTTP-layer failure under `renderJs:true` must still reach the browser.
    /// It did not before: the arm used `?`, so a caller who explicitly asked for
    /// JS got LESS recall than one who asked for nothing.
    #[tokio::test]
    async fn forced_js_escalates_when_http_tier_fails() {
        struct Unreachable;
        #[async_trait::async_trait]
        impl PageFetcher for Unreachable {
            async fn fetch(
                &self,
                url: &str,
                _h: &HashMap<String, String>,
                _w: Option<u64>,
                _d: crw_core::Deadline,
            ) -> CrwResult<FetchResult> {
                Err(CrwError::TargetUnreachable(format!(
                    "Could not reach {url}"
                )))
            }
            fn name(&self) -> &str {
                "http"
            }
            fn supports_js(&self) -> bool {
                false
            }
            async fn is_available(&self) -> bool {
                true
            }
        }

        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![chrome]);
        r.http = Arc::new(Unreachable);

        let res = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .expect("a dead HTTP tier must escalate, not abort the request");
        assert!(res.html.contains("CHROME-"));
    }

    /// A destination the SSRF policy refused (connect-time DNS answer, redirect
    /// hop, browser main frame, landing URL) is terminal: no later tier may
    /// fetch it. Before, the ladder treated the HTTP tier's refused redirect as
    /// an ordinary failure and handed the URL to a browser tier, which followed
    /// the same redirect into the internal address.
    #[tokio::test]
    async fn a_policy_refusal_is_never_retried_by_another_tier() {
        struct Refused(&'static str);
        #[async_trait::async_trait]
        impl PageFetcher for Refused {
            async fn fetch(
                &self,
                url: &str,
                _h: &HashMap<String, String>,
                _w: Option<u64>,
                _d: crw_core::Deadline,
            ) -> CrwResult<FetchResult> {
                Err(http_only::destination_refused(url))
            }
            fn name(&self) -> &str {
                self.0
            }
            fn supports_js(&self) -> bool {
                self.0 != "http"
            }
            async fn is_available(&self) -> bool {
                true
            }
        }

        // HTTP tier refuses: neither the forced-JS arm nor the auto arm escalates.
        for render_js in [Some(true), None] {
            let chrome = Arc::new(MockFetcher {
                name: "chrome",
                behavior: MockBehavior::Panic("a refused destination reached chrome"),
            }) as Arc<dyn PageFetcher>;
            let mut r = make_renderer_with_mocks(vec![chrome]);
            r.http = Arc::new(Refused("http"));
            let err = r
                .fetch(
                    "https://example.com",
                    &HashMap::new(),
                    render_js,
                    None,
                    None,
                    tdl(),
                )
                .await
                .expect_err("a refused destination must fail the request");
            assert!(
                matches!(err, CrwError::InvalidRequest(_)),
                "{render_js:?}: {err:?}"
            );
        }

        // A browser tier refuses: the next browser tier is not tried either (the
        // `Panic` mock proves chrome is never consulted). The request may still
        // answer with the HTTP tier's own body: that came from the public URL.
        let lightpanda = Arc::new(Refused("lightpanda")) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Panic("a refused destination reached chrome"),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lightpanda, chrome]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(rich_html("HTTP-")),
        });
        let res = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .expect("the forced-JS arm keeps the public HTTP body");
        assert_eq!(res.rendered_with.as_deref(), Some("http"));
        assert!(
            res.warning
                .as_deref()
                .is_some_and(|w| w.contains("not allowed")),
            "{:?}",
            res.warning
        );
    }

    /// Where a browser landed is checked before its page is accepted.
    #[cfg(any(feature = "cdp", feature = "camoufox"))]
    #[tokio::test]
    // Holds TEST_ENV_LOCK across awaits on purpose: serialises against the
    // tests that flip the loopback escape hatch.
    #[allow(clippy::await_holding_lock)]
    async fn landing_check_refuses_a_private_landing_and_skips_the_rest() {
        let _g = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::remove_var("CRW_ALLOW_LOOPBACK_FOR_TESTS") };
        let d = crw_core::Deadline::from_request_ms(5_000);
        let req = "https://example.com/";
        for landed in [
            "http://127.0.0.1:8321/",
            "http://169.254.169.254/latest",
            "http://[::1]/",
        ] {
            assert!(
                matches!(
                    check_landing(req, Some(landed), &d).await,
                    Err(CrwError::InvalidRequest(_))
                ),
                "{landed}"
            );
        }
        // The requested host (validated before the fetch), non-http landings
        // and no landing at all pass; so does a public address.
        for landed in [
            Some("https://EXAMPLE.com/en/"),
            Some("about:blank"),
            None,
            Some("https://93.184.215.14/"),
        ] {
            assert!(check_landing(req, landed, &d).await.is_ok(), "{landed:?}");
        }
        // A landing we cannot resolve fails this attempt only (not terminal).
        assert!(matches!(
            check_landing(req, Some("https://nonexistent.invalid/"), &d).await,
            Err(CrwError::RendererError(_))
        ));
        // A spent deadline still gets the floor.
        let spent = crw_core::Deadline::now_plus(Duration::ZERO);
        assert!(
            check_landing(req, Some("https://93.184.215.14/"), &spent)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn auto_promoted_host_tries_chrome_first() {
        // Pre-promote example.com via the preference learner so the loop
        // sorts chrome ahead of lightpanda even though lightpanda was
        // declared first. The first renderer in the executed order wins.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        // Force-promote "example.com" by reaching the failure threshold.
        for _ in 0..3 {
            r.preferences
                .record_failure("example.com", &FailoverErrorKind::NextJsClientError)
                .await;
        }

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            result.html.contains("CHROME-"),
            "promoted host should hit chrome first, got: {}",
            &result.html[..80.min(result.html.len())]
        );
        assert_eq!(result.credit_cost, 1, "every renderer costs 1 credit");
        assert!(matches!(
            result.render_decision,
            Some(RenderDecision::AutoPromoted {
                chosen: RendererKind::Chrome,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn breaker_skipped_renderer_falls_through_to_next() {
        // Trip the per-host breaker for lightpanda, then verify the loop
        // skips it and uses chrome — without ever calling lightpanda.fetch.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Err("would fire if reached".into()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-OK")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome]);

        // Use a custom breaker config: long cooldown so the breaker can't
        // transition to half-open under parallel test load (the default
        // 5s cooldown was racing against scheduler latency on workspace runs).
        // Threshold/window stay tuned to default: 80 consecutive failures
        // satisfies min_calls=50 and far exceeds failure_rate=0.80.
        let breaker_cfg = BreakerConfig {
            base_cooldown: Duration::from_secs(300),
            max_cooldown: Duration::from_secs(300),
            ..BreakerConfig::default()
        };
        r.breakers = Arc::new(BreakerRegistry::new(breaker_cfg));
        for _ in 0..80 {
            r.breakers
                .record_result("example.com", RendererKind::Lightpanda, false)
                .await;
        }

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert!(result.html.contains("CHROME-OK"));
        assert!(matches!(
            result.render_decision,
            Some(RenderDecision::BreakerSkipped {
                skipped: RendererKind::Lightpanda,
                chosen: RendererKind::Chrome
            })
        ));
    }

    /// The ladder correctly refuses a wall, and then the HTTP-shell fallback
    /// hands the same wall back anyway. Prod log, 2026-09-03: "JS escalation
    /// failed for soft-block status; surfacing HTTP shell with warning: ...
    /// blocked by an anti-bot wall that none of the 3 renderer tier(s)
    /// attempted could clear". The ladder's verdict has to survive that
    /// substitution, or rejecting the wall upstream buys nothing.
    #[tokio::test]
    async fn http_shell_fallback_does_not_resurrect_a_wall() {
        let wall = "<html><body><h1>Security Check</h1>\
                    <p>Checking your browser before accessing the site</p></body></html>";
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(wall.to_string()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(wall.to_string()),
        });

        let out = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await;
        let out = out.expect("a wall is a verdict about the page, not a transport failure");
        assert_eq!(
            out.block.as_ref().map(|b| b.vendor.as_str()),
            Some("generic_block"),
            "the wall must come back carrying its verdict, not as content: {:?}",
            (out.rendered_with.as_deref(), out.html.len())
        );
    }

    /// The same substitution, with a shell that is NOT a wall. This is the
    /// recall half of the pair: the HTTP body is real content the ladder simply
    /// failed to improve on, and it must still be handed back clean, with no
    /// verdict stamped on it. Getting this wrong turns every failed escalation
    /// into a block.
    #[tokio::test]
    async fn http_shell_fallback_still_substitutes_a_real_page() {
        let wall = "<html><body><h1>Security Check</h1>\
                    <p>Checking your browser before accessing the site</p></body></html>";
        let real = "<html><body><article><h1>Real page</h1><p>\
                    Enough prose here that nothing could mistake this for an \
                    interstitial shell of any kind whatsoever.</p></article></body></html>";
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(wall.to_string()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(real.to_string()),
        });

        let out = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .expect("a real HTTP body must still substitute for a failed ladder");
        assert!(out.html.contains("Real page"));
        assert!(
            out.block.is_none(),
            "a real page must not carry a wall verdict: {:?}",
            out.block
        );
    }

    /// Prod shipped an anti-bot interstitial to a paying customer as
    /// `success: true` with `creditCost: 1`, because the ladder tail returned
    /// the best thin result without re-reading the verdict every tier had
    /// already reached. Live case: https://www.prlib.ru/en/history/619410 on
    /// 2026-09-03, "Security Check / Checking your browser", 95 chars.
    #[tokio::test]
    async fn wall_the_whole_ladder_failed_to_clear_is_not_a_success() {
        let wall = "<html><body><h1>Security Check</h1>\
                    <p>Checking your browser before accessing the site</p></body></html>";
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(wall.to_string()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(wall.to_string()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome]);
        // The HTTP tier cannot reach the origin, so the JS ladder actually runs
        // — the real shape of the prod case, where HTTP escalated and every JS
        // tier then hit the same wall.
        r.http = Arc::new(Unreachable);

        let out = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await;

        // The judgement is unchanged: a wall no tier could clear is not content.
        // Only its carrier moved. It used to be `CrwError::HttpError`, which the
        // server maps to 502 and which told the caller our gateway had broken
        // when in fact the target refused us. It now rides on the result, so the
        // scrape choke can turn it into `success: false` + `anti_bot` at 200.
        let out = out.expect("a wall is a verdict about the page, not a transport failure");
        let block = out
            .block
            .as_ref()
            .expect("a wall no tier could clear must carry its verdict");
        assert_eq!(block.vendor, "generic_block");
        assert!(
            block.reason.contains("anti-bot wall"),
            "expected the wall to be named, got: {}",
            block.reason
        );
    }

    /// The other half of the same gate: a page that is merely thin, with no
    /// wall phrasing, must still ship. Returning the best available body is the
    /// point of the ladder tail and the recall invariant rests on it.
    #[tokio::test]
    async fn thin_but_real_page_still_ships_from_the_ladder_tail() {
        let thin = "<html><body><h1>Notice</h1><p>Short but genuine page.</p></body></html>";
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(thin.to_string()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(thin.to_string()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome]);
        // The forced-JS arm fetches HTTP first for the content-type check, so
        // the real fetcher would answer before the ladder ever runs.
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::Ok(thin.to_string()),
        });

        let out = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await;
        let out = out.expect("a thin but wall-free body must still be returned");
        assert!(
            out.block.is_none(),
            "a thin page with no wall phrasing must not carry a verdict: {:?}",
            out.block
        );
    }

    /// A walled HTTP shell behind a ladder that failed for OUR reasons: no tier
    /// produced a body at all (a timeout, a full pool, every breaker open). That
    /// is not a verdict on the wall, so it must not become `anti_bot`; it keeps
    /// the ladder's own error, a 504 or 500 that 5xx alerting still sees.
    /// Covers both fallback arms: forced JS, and the auto arm a 403 escalates
    /// through.
    #[tokio::test]
    async fn a_ladder_that_never_reached_the_wall_keeps_its_own_error() {
        let wall = "<html><body><h1>Security Check</h1>\
                    <p>Checking your browser before accessing the site</p></body></html>";
        for (render_js, http) in [
            (Some(true), MockBehavior::Ok(wall.to_string())),
            (None, MockBehavior::OkStatus(403, wall.to_string())),
        ] {
            for (tier, expect_timeout) in [
                (MockBehavior::Timeout, true),
                (MockBehavior::Err("cdp pool exhausted".into()), false),
            ] {
                let chrome = Arc::new(MockFetcher {
                    name: "chrome",
                    behavior: tier,
                }) as Arc<dyn PageFetcher>;
                let mut r = make_renderer_with_mocks(vec![chrome]);
                r.http = Arc::new(MockFetcher {
                    name: "http",
                    behavior: http.clone(),
                });

                let out = r
                    .fetch(
                        "https://example.com",
                        &HashMap::new(),
                        render_js,
                        None,
                        None,
                        tdl(),
                    )
                    .await;

                match out {
                    Err(CrwError::Timeout(_)) if expect_timeout => {}
                    Err(CrwError::RendererError(_)) if !expect_timeout => {}
                    other => panic!(
                        "render_js={render_js:?}: expected the ladder's own error, got {:?}",
                        other.map(|r| r.block)
                    ),
                }
            }
        }
    }

    /// The production default path: no `renderJs`, a 403 that still serves the
    /// real page, and a ladder that only ever meets a wall. The walled ladder
    /// result must lose to the real HTTP body, which ships with no verdict.
    /// This is the recall guard (`demote_wall_to_ladder_failure`) on the arm
    /// most traffic takes.
    #[tokio::test]
    async fn auto_mode_403_with_real_content_beats_a_walled_ladder() {
        let wall = "<html><body><h1>Security Check</h1>\
                    <p>Checking your browser before accessing the site</p></body></html>";
        let article = format!(
            "<html><body><article><h1>Real page</h1><p>{}</p></article></body></html>",
            "Genuine prose that no detector could mistake for an interstitial. ".repeat(20)
        );
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(wall.to_string()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(wall.to_string()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome]);
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::OkStatus(403, article.clone()),
        });

        let out = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .expect("the real HTTP body must ship");

        assert!(
            out.html.contains("Real page"),
            "the wall displaced the page"
        );
        assert_eq!(out.status_code, 403);
        assert!(
            out.block.is_none(),
            "a real page carries no verdict: {:?}",
            out.block
        );
        assert!(
            out.warning
                .as_deref()
                .is_some_and(|w| w.contains(JS_ESCALATION_FAILED)),
            "precondition: the ladder ran and lost, warning={:?}",
            out.warning
        );
    }

    #[tokio::test]
    async fn user_pinned_failed_render_emits_warning() {
        // Pin lightpanda. It returns failed-render HTML (Next.js error
        // boundary). Because the user hard-pinned, no failover happens.
        // The thin result must carry an actionable warning so callers can
        // surface it instead of silently returning broken markdown.
        let bad_html = format!(
            "<html><body><div id=\"__next-error-0\">{}</div></body></html>",
            "x".repeat(200)
        );
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(bad_html),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("lightpanda"),
                tdl(),
            )
            .await
            .unwrap();
        let pin_hint = result
            .warnings
            .iter()
            .find(|w| w.starts_with("Pinned renderer 'lightpanda'"));
        assert!(
            pin_hint.is_some(),
            "expected pin-failure hint in warnings, got: {:?}",
            result.warnings
        );
        let hint = pin_hint.unwrap();
        assert!(
            hint.contains("nextJsClientError"),
            "hint should name camelCase reason: {hint}"
        );
        assert!(
            hint.contains("renderer=\"chrome\""),
            "hint should suggest a fix: {hint}"
        );
        // chain stays single-element because user pinned → no chrome attempt
        assert!(matches!(
            result.render_decision,
            Some(RenderDecision::Failover { ref chain, .. }) if chain.len() == 1
        ));
    }

    #[tokio::test]
    async fn user_pinned_decision_records_credit_and_kind() {
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![chrome]);
        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("chrome"),
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(result.credit_cost, 1);
        assert!(matches!(
            result.render_decision,
            Some(RenderDecision::UserPinned {
                renderer: RendererKind::Chrome
            })
        ));
    }

    #[tokio::test]
    async fn js_tier_escalates_on_403_status() {
        // LightPanda returns 403 with content (e.g. WAF block masked as content).
        // The chain must escalate to Chrome instead of accepting the 403 body.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::OkStatus(403, rich_html("BLOCKED-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            result.html.contains("CHROME-"),
            "expected chrome output after lightpanda 403"
        );
        assert_eq!(result.status_code, 200);
    }

    #[tokio::test]
    async fn js_tier_escalates_on_vendor_block_with_200() {
        // LightPanda returns 200 with a Cloudflare challenge page. The chain
        // must escalate even though the status code is "successful".
        let cf_html = format!(
            "<html><head><script src=\"/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1\"></script></head><body>{}</body></html>",
            "x".repeat(200)
        );
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(cf_html),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            result.html.contains("CHROME-"),
            "expected chrome output after lightpanda vendor block"
        );
    }

    #[tokio::test]
    async fn js_tier_escalates_on_wikimedia_block_with_200() {
        // Wikimedia serves its datacenter-IP ban as an HTTP-200 scriptless error
        // shell with NO <body> tag. The chain must escalate off it instead of
        // returning the shell as a successful render.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(wikimedia_block_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://en.wikipedia.org/wiki/Radcliffe_College",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            result.html.contains("CHROME-"),
            "expected chrome output after lightpanda wikimedia block, got: {}",
            result.html
        );
    }

    #[tokio::test]
    async fn js_tier_accepts_200_clean_response() {
        // Regression: a clean 200 from the first renderer must still be
        // accepted — no false escalation triggered by the new gates.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-CLEAN-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(result.html.contains("LP-CLEAN-"));
        assert_eq!(result.status_code, 200);
    }

    /// A page the lightweight `detector` heuristics pass but the
    /// `crw_extract::antibot` classifier flags — a Reddit-class WAF block
    /// ("blocked by network security") served with HTTP 200.
    fn network_security_block_html() -> String {
        format!(
            "<html><body><article>You've been blocked by network security.{}</article></body></html>",
            "x".repeat(200)
        )
    }

    /// A 200-status vendor wall must tag the ladder as exhausted, exactly like a
    /// 403 one does.
    ///
    /// `crw_crawl::single` reads `JS_ESCALATION_FAILED` off the warning to decide
    /// whether the ladder is spent (`js_ladder_exhausted`). The tag used to be
    /// attached only on the `is_auth_blocked` arm, so a wall served under HTTP
    /// 200 — the canonical Turnstile shape — came back untagged and the whole
    /// ladder ran a SECOND time against a site that had just failed it, on a
    /// deadline it had already spent.
    #[tokio::test]
    async fn js_escalation_failure_tags_exhaustion_on_a_200_wall() {
        let js = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Err("Timeout after 5000ms".to_string()),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![js]);
        // HTTP 200 carrying a challenge shell: escalation fires via `is_blocked`,
        // NOT `is_auth_blocked` — the arm that never tagged.
        r.http = Arc::new(MockFetcher {
            name: "http",
            behavior: MockBehavior::OkStatus(
                200,
                "<html><head><title>Just a moment...</title></head><body>\
                 <div id=\"cf-browser-verification\"></div></body></html>"
                    .to_string(),
            ),
        });
        r.render_js_default = None; // auto branch

        let result = r
            .fetch(
                "https://walled.example",
                &HashMap::new(),
                None,
                None,
                None,
                tdl(),
            )
            .await
            .expect("falls back to the HTTP shell");

        let warning = result.warning.unwrap_or_default();
        assert!(
            warning.contains(JS_ESCALATION_FAILED),
            "a 200-status wall must report the ladder as exhausted so the caller \
             does not re-run it; got {warning:?}"
        );
    }

    #[tokio::test]
    async fn js_tier_escalates_to_chrome_proxy_on_antibot_block() {
        // lightpanda + chrome both return a 200 WAF block the detector
        // misses; only the residential chrome_proxy tier clears it.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(network_security_block_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(network_security_block_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome_proxy = Arc::new(MockFetcher {
            name: "chrome_proxy",
            behavior: MockBehavior::Ok(rich_html("PROXY-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome, chrome_proxy]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            result.html.contains("PROXY-"),
            "expected chrome_proxy output after antibot block"
        );
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::Failover {
                chain: vec![
                    RendererKind::Lightpanda,
                    RendererKind::Chrome,
                    RendererKind::ChromeProxy,
                ],
                reason: FailoverErrorKind::AntibotBlock,
            })
        );
    }

    #[tokio::test]
    async fn chrome_proxy_arm_fires_below_old_floor() {
        // Regression lock for the budget-STARVATION bug: a non-CF hard block with
        // only a sliver of request deadline left (real prod: the ladder burns a
        // 15s scrape deadline down to ~2s before the arm) must STILL fire
        // chrome_proxy. The arm now runs on a fresh `Deadline::now_plus(ARM_BUDGET)`,
        // so any floor against `deadline.remaining()` is gone. Old 8s-floor code
        // fails here — the budget below only has to stay under that floor, so it
        // carries enough headroom to survive a loaded machine (a 2s budget made
        // this flake ~1 run in 3 when the whole suite runs in parallel).
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(network_security_block_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(network_security_block_html()),
        }) as Arc<dyn PageFetcher>;
        // Recovered content must out-size the thin block for best-result-wins.
        let chrome_proxy = Arc::new(MockFetcher {
            name: "chrome_proxy",
            behavior: MockBehavior::Ok(format!(
                "<html><body><article>PROXY-RECOVERED{}</article></body></html>",
                "y".repeat(400)
            )),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome, chrome_proxy]);
        r.auto_egress_escalation = true; // pull chrome_proxy into the gated arm

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                crw_core::Deadline::from_request_ms(6_000),
            )
            .await
            .unwrap();
        assert!(
            result.html.contains("PROXY-"),
            "chrome_proxy must fire well below the old 8s floor (fresh arm budget), got: {}",
            result.html
        );
    }

    #[tokio::test]
    async fn chrome_proxy_arm_load_shed_when_pool_saturated() {
        // Load-shed: when the arm's permits are all held (a burst of
        // datacenter-blocked URLs already saturating the residential pool), the
        // arm must NOT fire — a blocking acquire would queue the request for up
        // to the SaaS 120s timeout and collapse co-tenant throughput. No permit →
        // return the block, no chrome_proxy in the chain.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(network_security_block_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(network_security_block_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome_proxy = Arc::new(MockFetcher {
            name: "chrome_proxy",
            behavior: MockBehavior::Ok(rich_html("PROXY-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome, chrome_proxy]);
        r.auto_egress_escalation = true;
        // Drain every arm permit so try_acquire_owned() returns None.
        let held: Vec<_> = (0..r.chrome_proxy_arm_sem.available_permits())
            .map(|_| {
                r.chrome_proxy_arm_sem
                    .clone()
                    .try_acquire_owned()
                    .expect("permit")
            })
            .collect();
        assert_eq!(r.chrome_proxy_arm_sem.available_permits(), 0);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        drop(held);
        assert!(
            !result.html.contains("PROXY-"),
            "arm must be load-shed (skipped) when no permit is free"
        );
        if let Some(RenderDecision::Failover { chain, .. }) = &result.render_decision {
            assert!(
                !chain.contains(&RendererKind::ChromeProxy),
                "chain must not include chrome_proxy when load-shed: {chain:?}"
            );
        }
    }

    fn cf_interstitial_html() -> String {
        format!(
            "<html><body><div id=\"cf-browser-verification\">Just a moment...</div>{}</body></html>",
            "x".repeat(200)
        )
    }

    /// The tier that produced an accepted result.
    fn chosen_tier(result: &FetchResult) -> RendererKind {
        match &result.render_decision {
            Some(RenderDecision::AutoDefault { chosen }) => *chosen,
            Some(RenderDecision::Failover { chain, .. }) => *chain.last().expect("chain"),
            Some(RenderDecision::AutoPromoted { chosen, .. }) => *chosen,
            other => panic!("unexpected decision {other:?}"),
        }
    }

    fn chain_of(result: &FetchResult) -> Vec<RendererKind> {
        match &result.render_decision {
            Some(RenderDecision::Failover { chain, .. }) => chain.clone(),
            other => panic!("expected a failover decision, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn chrome_proxy_probes_a_cloudflare_challenge_on_the_second_sighting() {
        // A CF managed challenge used to suppress the arm outright. From the prod
        // IP chrome_proxy clears it on some hosts (diyfpv.com, getfpv.com). The
        // first challenge on a host only marks it seen (one-off hosts must not
        // pay a probe); the second one probes, and a host it clears is
        // remembered.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let proxy = SeqFetcher::new("chrome_proxy", vec![MockBehavior::Ok(recovered_html())]);
        let mut r =
            make_renderer_with_mocks(vec![lp, chrome, proxy.clone() as Arc<dyn PageFetcher>]);
        r.auto_egress_escalation = true;

        let first = r
            .fetch(
                "https://example.com/1",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(!first.html.contains("PROXY-"));
        assert_eq!(proxy.calls(), 0, "no probe on a host's first challenge");
        assert!(r.cf_seen_hosts.should_proxy("example.com").await);

        let second = r
            .fetch(
                "https://example.com/2",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            second.html.contains("PROXY-"),
            "the arm must probe the second CF challenge, got: {}",
            second.html
        );
        assert!(chain_of(&second).contains(&RendererKind::ChromeProxy));
        assert!(r.residential_hosts.get("example.com").await.is_some());
        assert!(!r.cf_walled_hosts.should_proxy("example.com").await);
    }

    #[tokio::test]
    async fn failed_cf_probe_is_not_repeated_for_the_host() {
        // robotshop.com class: every residential exit gets the same challenge.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome_proxy = SeqFetcher::new(
            "chrome_proxy",
            vec![MockBehavior::Ok(cf_interstitial_html())],
        );
        let mut r = make_renderer_with_mocks(vec![
            lp,
            chrome,
            chrome_proxy.clone() as Arc<dyn PageFetcher>,
        ]);
        r.auto_egress_escalation = true;

        for _ in 0..4 {
            r.fetch(
                "https://example.com/a",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        }
        // Request 1 only marks the host seen, 2 and 3 probe through two
        // different exits, 4 is held off.
        assert_eq!(
            chrome_proxy.calls(),
            2,
            "at most two probes per host per TTL"
        );
        assert!(r.cf_walled_hosts.should_proxy("example.com").await);
        assert!(r.residential_hosts.get("example.com").await.is_none());
    }

    #[tokio::test]
    async fn cf_probe_error_counts_toward_the_two_probes() {
        // A probe that errors (dead tunnel) spends a probe like one that is
        // challenged: two per host per TTL, whatever the mix.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome_proxy = SeqFetcher::new(
            "chrome_proxy",
            vec![
                MockBehavior::Ok(cf_interstitial_html()),
                MockBehavior::Err("net::ERR_TUNNEL_CONNECTION_FAILED".into()),
                MockBehavior::Ok(cf_interstitial_html()),
            ],
        );
        let mut r = make_renderer_with_mocks(vec![
            lp,
            chrome,
            chrome_proxy.clone() as Arc<dyn PageFetcher>,
        ]);
        r.auto_egress_escalation = true;
        fetch_example(&r, 6).await;
        assert_eq!(
            chrome_proxy.calls(),
            2,
            "at most two probes per host per TTL"
        );
        assert!(r.cf_walled_hosts.should_proxy("example.com").await);
    }

    #[tokio::test]
    async fn cf_probe_needs_the_arm_budget_left() {
        // A short-deadline caller must not wait ~20 s past its deadline for a
        // probe that often fails: no probe, no claim.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let proxy = SeqFetcher::new("chrome_proxy", vec![MockBehavior::Ok(recovered_html())]);
        let mut r =
            make_renderer_with_mocks(vec![lp, chrome, proxy.clone() as Arc<dyn PageFetcher>]);
        r.auto_egress_escalation = true;
        // Seen before, so only the deadline holds the probe back.
        r.cf_seen_hosts.note_block("example.com").await;
        r.fetch(
            "https://example.com",
            &HashMap::new(),
            Some(true),
            None,
            Some("auto"),
            crw_core::Deadline::from_request_ms(15_000),
        )
        .await
        .unwrap();
        assert_eq!(proxy.calls(), 0);
        assert!(!r.cf_walled_hosts.should_proxy("example.com").await);
    }

    #[tokio::test]
    async fn placeholder_wall_recovered_by_the_arm_is_remembered() {
        // rcgroups.com shape: from our IP the page never leaves its challenge
        // placeholder, the residential tier serves it. That host must go
        // residential-first, or every URL re-climbs the ~33 s ladder.
        // A proof-of-work page stuck before its redirect: short visible text
        // with a loading marker.
        let pow_placeholder_html = || {
            "<html><body><script>window.POW_CHALLENGE_DATA={d:1};</script>\
             <p>Please wait...</p></body></html>"
                .to_string()
        };
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(pow_placeholder_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(pow_placeholder_html()),
        }) as Arc<dyn PageFetcher>;
        let proxy = SeqFetcher::new("chrome_proxy", vec![MockBehavior::Ok(recovered_html())]);
        let mut r =
            make_renderer_with_mocks(vec![lp, chrome, proxy.clone() as Arc<dyn PageFetcher>]);
        r.auto_egress_escalation = true;
        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(result.html.contains("PROXY-"));
        assert!(r.residential_hosts.get("example.com").await.is_some());
    }

    #[tokio::test]
    async fn status_only_block_recovered_by_the_arm_is_not_remembered() {
        // A 429, 503 or 52x is often transient: the arm may serve the page, but the
        // domain must not be pinned to the slow metered tier for the TTL.
        let unavailable = format!(
            "<html><body><h1>Service Unavailable</h1>{}</body></html>",
            "x".repeat(200)
        );
        let wait_page = "<html><body><p>Please wait...</p></body></html>".to_string();
        for (status, body) in [
            (429, String::new()),
            (503, unavailable),
            (503, wait_page),
            (522, String::new()),
        ] {
            let lp = Arc::new(MockFetcher {
                name: "lightpanda",
                behavior: MockBehavior::OkStatus(status, body.clone()),
            }) as Arc<dyn PageFetcher>;
            let chrome = Arc::new(MockFetcher {
                name: "chrome",
                behavior: MockBehavior::OkStatus(status, body),
            }) as Arc<dyn PageFetcher>;
            let proxy = SeqFetcher::new("chrome_proxy", vec![MockBehavior::Ok(recovered_html())]);
            let mut r =
                make_renderer_with_mocks(vec![lp, chrome, proxy.clone() as Arc<dyn PageFetcher>]);
            r.auto_egress_escalation = true;
            let result = r
                .fetch(
                    "https://example.com",
                    &HashMap::new(),
                    Some(true),
                    None,
                    Some("auto"),
                    tdl(),
                )
                .await
                .unwrap();
            assert!(
                result.html.contains("PROXY-"),
                "{status}: the arm still recovers it"
            );
            assert!(
                r.residential_hosts.get("example.com").await.is_none(),
                "{status} must not pin the host"
            );
        }
    }

    /// A residential body larger than the thin wall it replaces
    /// (best-result-wins only takes a bigger usable body).
    fn recovered_html() -> String {
        format!(
            "<html><body><article>PROXY-{}</article></body></html>",
            "y".repeat(400)
        )
    }

    /// Ladder tiers that fail with a network-security wall (IP reputation, the
    /// rcgroups shape) and a residential tier that serves the page.
    fn walled_ladder_with_proxy(
        proxy_script: Vec<MockBehavior>,
    ) -> (
        Arc<SeqFetcher>,
        Arc<SeqFetcher>,
        Arc<SeqFetcher>,
        FallbackRenderer,
    ) {
        let lp = SeqFetcher::new(
            "lightpanda",
            vec![MockBehavior::Ok(network_security_block_html())],
        );
        let chrome = SeqFetcher::new(
            "chrome",
            vec![MockBehavior::Ok(network_security_block_html())],
        );
        let proxy = SeqFetcher::new("chrome_proxy", proxy_script);
        let mut r = make_renderer_with_mocks(vec![
            lp.clone() as Arc<dyn PageFetcher>,
            chrome.clone() as Arc<dyn PageFetcher>,
            proxy.clone() as Arc<dyn PageFetcher>,
        ]);
        r.auto_egress_escalation = true;
        (lp, chrome, proxy, r)
    }

    /// Runs one walled scrape through the post-ladder arm under `deadline` and
    /// returns the chrome_proxy mock plus the chrome mock. Fresh renderer each
    /// time: a served arm remembers the host and the next call would go
    /// residential-first instead.
    async fn walled_scrape_under(
        deadline: crw_core::Deadline,
    ) -> (Arc<SeqFetcher>, Arc<SeqFetcher>) {
        let (_lp, chrome, proxy, r) =
            walled_ladder_with_proxy(vec![MockBehavior::Ok(recovered_html())]);
        let _ = r
            .fetch(
                "https://example.com/1",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                deadline,
            )
            .await;
        (proxy, chrome)
    }

    #[tokio::test]
    async fn chrome_proxy_arm_ends_with_the_callers_own_deadline() {
        // The caller set 12 s itself: the arm ends with it (main
        // gave it a fresh 20 s past it). Upper bound only, so a slow ladder on a
        // loaded box cannot flake it.
        let (proxy, _) = walled_scrape_under(crw_core::Deadline::hard_ms(12_000)).await;
        assert_eq!(proxy.calls(), 1, "the arm must fire with 12 s left");
        let budget = proxy.last_budget().expect("arm budget recorded");
        assert!(
            budget <= Duration::from_millis(12_000),
            "arm outran the caller's deadline: {budget:?}"
        );
        assert!(budget >= CHROME_PROXY_ARM_MIN, "{budget:?}");
    }

    #[tokio::test]
    async fn chrome_proxy_arm_is_skipped_when_the_callers_deadline_is_spent() {
        // 2.9 s is under CHROME_PROXY_ARM_MIN: no residential attempt. Not
        // lower: at 1.5 s a slow runner drained it before the tiers ran, so no
        // wall was seen and the ladder assert failed instead.
        let (proxy, chrome) = walled_scrape_under(crw_core::Deadline::hard_ms(2_900)).await;
        assert!(
            chrome.calls() >= 1,
            "the ladder must have run and hit the wall"
        );
        assert_eq!(proxy.calls(), 0, "the arm ran past a spent caller deadline");
    }

    #[tokio::test]
    async fn chrome_proxy_arm_keeps_its_fresh_budget_on_a_chosen_deadline() {
        // A deadline chosen for the caller (engine default, the SaaS default,
        // crawl) is unchanged, however little of it is left. 2.9 s is under
        // CHROME_PROXY_ARM_MIN yet leaves the ladder ample time above
        // MIN_TIER_BUDGET: at 1.5 s a slow runner drained it before the tiers
        // ran, no wall was seen and the arm was never reached.
        for d in [
            crw_core::Deadline::from_request_ms(2_900),
            crw_core::Deadline::from_request_ms(6_000),
        ] {
            let (proxy, _) = walled_scrape_under(d).await;
            assert_eq!(proxy.calls(), 1);
            let budget = proxy.last_budget().expect("arm budget recorded");
            assert!(
                budget > Duration::from_millis(CHROME_PROXY_ARM_BUDGET_MS - 4_000),
                "{budget:?}"
            );
        }
    }

    /// Drives `n` walled scrapes on one host whose arm always times out.
    async fn arm_timeouts_on_one_host(
        n: usize,
        deadline: impl Fn() -> crw_core::Deadline,
    ) -> (Arc<SeqFetcher>, FallbackRenderer) {
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(vec![MockBehavior::Timeout]);
        for i in 0..n {
            let _ = r
                .fetch(
                    &format!("https://example.com/{i}"),
                    &HashMap::new(),
                    Some(true),
                    None,
                    Some("auto"),
                    deadline(),
                )
                .await;
        }
        (proxy, r)
    }

    #[tokio::test]
    async fn a_clamped_arm_timeout_does_not_open_the_global_breaker() {
        // Past the breaker's min_calls (50): the caller's own short deadline cut
        // the arm's budget, so its timeouts are the deadline's, not the tier's.
        // Counted they would switch the arm off for the host, globally for every
        // host, and with it for requests on a full budget. Those still feed both
        // breakers (see the next test).
        let (proxy, r) = arm_timeouts_on_one_host(60, || crw_core::Deadline::hard_ms(8_000)).await;
        assert!(proxy.calls() >= 50, "arm ran {} times", proxy.calls());
        assert!(!r.breakers.global_for(RendererKind::ChromeProxy).is_open());
        assert!(
            !r.breakers
                .host_for("example.com", RendererKind::ChromeProxy)
                .await
                .is_open()
        );
    }

    /// Four walled arm runs on one host under a caller's own 8 s deadline (so
    /// every arm budget is clamped), with the proxy answering `behavior`.
    async fn clamped_walled_arms(behavior: MockBehavior) -> (Arc<SeqFetcher>, FallbackRenderer) {
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(vec![behavior]);
        for i in 0..4 {
            let _ = r
                .fetch(
                    &format!("https://example.com/{i}"),
                    &HashMap::new(),
                    Some(true),
                    None,
                    Some("auto"),
                    crw_core::Deadline::hard_ms(8_000),
                )
                .await;
        }
        (proxy, r)
    }

    #[tokio::test]
    async fn cut_off_arm_walls_never_hold_a_host_for_default_traffic() {
        // Two walled arms hold the host (see the tests below), and a hold stops
        // the arm for every request on it. A wall the caller's own short deadline
        // cut off before it settled says nothing about the host: requests on a
        // chosen deadline must still get the arm afterwards.
        let (proxy, r) = clamped_walled_arms(MockBehavior::OkTruncated(arm_wall_html())).await;
        assert_eq!(proxy.calls(), 4, "every clamped arm ran");
        assert!(!r.residential_held_hosts.should_proxy("example.com").await);
        fetch_example(&r, 1).await;
        assert_eq!(proxy.calls(), 5, "the default request still got the arm");
    }

    #[tokio::test]
    async fn a_wall_that_rendered_in_full_still_holds_under_a_short_deadline() {
        // A short budget does not excuse a wall the exit fully rendered: the
        // host is held after two, as on a full budget, so a caller looping short
        // deadlines on a banned host cannot keep the residential pool busy.
        let (proxy, r) = clamped_walled_arms(MockBehavior::Ok(arm_wall_html())).await;
        assert_eq!(proxy.calls(), 2, "two walled arms, then held");
        assert!(r.residential_held_hosts.should_proxy("example.com").await);
    }

    #[tokio::test]
    async fn an_unclamped_arm_timeout_still_counts() {
        // On its full budget a timeout is the tier's: it counts globally too.
        let (proxy, r) = arm_timeouts_on_one_host(60, tdl).await;
        assert!(proxy.calls() >= 50, "arm ran {} times", proxy.calls());
        assert!(r.breakers.global_for(RendererKind::ChromeProxy).is_open());
    }

    #[tokio::test]
    async fn host_the_arm_served_goes_residential_first() {
        let (lp, chrome, proxy, r) =
            walled_ladder_with_proxy(vec![MockBehavior::Ok(recovered_html())]);
        let first = r
            .fetch(
                "https://example.com/1",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(first.html.contains("PROXY-"));
        let (lp_before, chrome_before) = (lp.calls(), chrome.calls());

        let second = r
            .fetch(
                "https://example.com/2",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(second.html.contains("PROXY-"));
        assert_eq!(proxy.calls(), 2);
        assert_eq!(
            lp.calls(),
            lp_before,
            "ladder must not run before chrome_proxy"
        );
        assert_eq!(chrome.calls(), chrome_before);
        assert_eq!(chosen_tier(&second), RendererKind::ChromeProxy);
        // Capped at RESIDENTIAL_FIRST_MAX_MS, never the whole 60 s deadline.
        let budget = proxy.last_budget().expect("chrome_proxy called");
        assert!(
            budget <= Duration::from_millis(RESIDENTIAL_FIRST_MAX_MS),
            "residential-first must leave the ladder its reserve, got {budget:?}"
        );
        assert!(budget > Duration::from_millis(CHROME_PROXY_ARM_BUDGET_MS));
        // Through the same sticky exit that served the host the first time.
        let sessions = proxy.sessions.lock().unwrap().clone();
        assert_eq!(sessions.len(), 2);
        assert!(sessions[0].is_some());
        assert_eq!(sessions[0], sessions[1]);
        // Only the residential-first call raises its nav budget; the arm keeps
        // the tier's.
        let navs = proxy.nav_budgets.lock().unwrap().clone();
        assert_eq!(navs[0], None);
        assert!(navs[1].is_some_and(|b| b > Duration::from_millis(CHROME_PROXY_ARM_BUDGET_MS)));
    }

    #[tokio::test]
    async fn wrong_residential_memory_falls_back_and_is_forgotten() {
        // The residential IP got walled too: the ladder still runs after it,
        // the post-ladder arm does not fire a second time, and the host leaves
        // the memory so the next URL climbs the normal order.
        let (lp, _chrome, proxy, r) =
            walled_ladder_with_proxy(vec![MockBehavior::Ok(network_security_block_html())]);
        r.residential_hosts
            .remember("example.com", "crptest".into())
            .await;
        r.fetch(
            "https://example.com/1",
            &HashMap::new(),
            Some(true),
            None,
            Some("auto"),
            tdl(),
        )
        .await
        .unwrap();
        assert_eq!(
            proxy.calls(),
            1,
            "no second residential attempt in one request"
        );
        assert!(
            lp.calls() >= 1,
            "the ladder runs after a failed residential-first"
        );
        assert!(r.residential_hosts.get("example.com").await.is_none());
    }

    async fn fetch_example(r: &FallbackRenderer, n: usize) {
        for i in 0..n {
            r.fetch(
                &format!("https://example.com/{i}"),
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        }
    }

    /// A host residential served (remembered, with a recent win) whose exit
    /// keeps missing: the first three misses leave it open, the fourth holds it.
    /// A remembered exit is spent by a miss, so each request re-seeds it.
    async fn assert_held_on_fourth_exit_miss(miss: impl Fn() -> MockBehavior) {
        let mut script: Vec<MockBehavior> = (0..4).map(|_| miss()).collect();
        script.push(MockBehavior::Ok(recovered_html()));
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(script);
        r.exit_strikes.note_win("example.com").await;
        for i in 0..4 {
            r.residential_hosts
                .remember("example.com", format!("crptest{i}"))
                .await;
            fetch_example(&r, 1).await;
            assert_eq!(
                r.residential_held_hosts.should_proxy("example.com").await,
                i == 3,
                "held only at miss 4, checked after miss {}",
                i + 1
            );
        }
        assert!(r.residential_hosts.get("example.com").await.is_none());
        fetch_example(&r, 1).await;
        assert_eq!(
            proxy.calls(),
            4,
            "held: neither residential-first nor the arm fires"
        );
    }

    #[tokio::test]
    async fn alternating_win_and_miss_host_is_held_after_four_misses() {
        // robu.in class (bench 2026-11-16): residential serves the host only
        // sometimes. A win must not reset the failure count, or the host loops
        // on paid attempts forever (8 in 6 minutes before the hold). With a
        // recent win it earns four misses, then the hold.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let mut script = Vec::new();
        for _ in 0..4 {
            script.push(MockBehavior::Ok(recovered_html()));
            script.push(MockBehavior::Ok(cf_interstitial_html()));
        }
        script.push(MockBehavior::Ok(recovered_html()));
        let proxy = SeqFetcher::new("chrome_proxy", script);
        let mut r =
            make_renderer_with_mocks(vec![lp, chrome, proxy.clone() as Arc<dyn PageFetcher>]);
        r.auto_egress_escalation = true;

        // 1 marks the host seen; then probe (served), residential-first
        // (challenged) four times over; the fourth miss holds.
        fetch_example(&r, 10).await;
        assert_eq!(proxy.calls(), 8, "four wins and four misses, then held");
        assert!(r.residential_hosts.get("example.com").await.is_none());
        assert!(r.residential_held_hosts.should_proxy("example.com").await);
        fetch_example(&r, 3).await;
        assert_eq!(proxy.calls(), 8, "a held host stays off the arm");
    }

    #[tokio::test]
    async fn non_cf_alternating_host_is_held_after_four_misses() {
        // Same loop on a non-CF wall: the arm fires on any hard block, so the
        // hold has to gate the whole arm, not only the CF probe.
        let mut script = Vec::new();
        for _ in 0..4 {
            script.push(MockBehavior::Ok(recovered_html()));
            script.push(MockBehavior::Ok(network_security_block_html()));
        }
        script.push(MockBehavior::Ok(recovered_html()));
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(script);
        fetch_example(&r, 10).await;
        assert_eq!(proxy.calls(), 8, "four wins and four misses, then held");
        assert!(r.residential_held_hosts.should_proxy("example.com").await);
    }

    #[tokio::test]
    async fn cf_probe_failures_after_a_win_hold_at_four() {
        // A host residential served in the last window earns four failed
        // probes, not two. The hold is the CF claim only: the non-CF arm and
        // residential-first keep their own gates.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_interstitial_html()),
        }) as Arc<dyn PageFetcher>;
        let proxy = SeqFetcher::new(
            "chrome_proxy",
            vec![MockBehavior::Ok(cf_interstitial_html())],
        );
        let mut r =
            make_renderer_with_mocks(vec![lp, chrome, proxy.clone() as Arc<dyn PageFetcher>]);
        r.auto_egress_escalation = true;
        r.exit_strikes.note_win("example.com").await;

        fetch_example(&r, 7).await;
        assert_eq!(proxy.calls(), 4, "four probes with a recent win, then held");
        assert!(r.cf_walled_hosts.should_proxy("example.com").await);
        assert!(!r.residential_held_hosts.should_proxy("example.com").await);
    }

    /// A short generic bot wall: the arm's own body gate rejects it (unlike
    /// `network_security_block_html`, which only the antibot classifier reads),
    /// and `residential_body_walled` counts it as a wall.
    fn arm_wall_html() -> String {
        "<html><body><p>Performing security verification</p></body></html>".to_string()
    }

    #[tokio::test]
    async fn non_cf_arm_walls_hold_a_host_without_a_win_after_two() {
        let (_lp, _chrome, proxy, r) =
            walled_ladder_with_proxy(vec![MockBehavior::Ok(arm_wall_html())]);
        fetch_example(&r, 5).await;
        assert_eq!(proxy.calls(), 2, "two walled arms, then held");
        assert!(r.residential_held_hosts.should_proxy("example.com").await);
    }

    #[tokio::test]
    async fn non_cf_arm_walls_hold_a_host_with_a_win_after_four() {
        let (_lp, _chrome, proxy, r) =
            walled_ladder_with_proxy(vec![MockBehavior::Ok(arm_wall_html())]);
        r.exit_strikes.note_win("example.com").await;
        fetch_example(&r, 7).await;
        assert_eq!(proxy.calls(), 4, "four walled arms, then held");
        assert!(r.residential_held_hosts.should_proxy("example.com").await);
    }

    #[tokio::test]
    async fn non_cf_arm_timeouts_and_tunnel_errors_never_hold_a_host() {
        // A provider blip or a slow exit is not a verdict on the host: only a
        // wall body strikes on the arm path.
        for miss in [
            MockBehavior::Timeout,
            MockBehavior::Err("net::ERR_TUNNEL_CONNECTION_FAILED".into()),
        ] {
            let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(vec![miss]);
            fetch_example(&r, 5).await;
            assert_eq!(proxy.calls(), 5, "the arm keeps firing");
            assert!(!r.residential_held_hosts.should_proxy("example.com").await);
        }
    }

    #[tokio::test]
    async fn broken_urls_do_not_hold_a_host_without_a_win() {
        // A thin 404 through the exit is the URL's verdict, not the host's.
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(vec![MockBehavior::OkStatus(
            404,
            "<html><body>Not found</body></html>".into(),
        )]);
        fetch_example(&r, 5).await;
        assert_eq!(proxy.calls(), 5);
        assert!(!r.residential_held_hosts.should_proxy("example.com").await);
    }

    #[tokio::test]
    async fn status_only_arm_recovery_earns_the_win_credit() {
        // A 429 recovery served by the arm is never remembered, but it is a
        // residential success: the host earns the limit of four, so two walls
        // after it do not hold the host.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::OkStatus(429, String::new()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::OkStatus(429, String::new()),
        }) as Arc<dyn PageFetcher>;
        let proxy = SeqFetcher::new(
            "chrome_proxy",
            vec![
                MockBehavior::Ok(recovered_html()),
                MockBehavior::Ok(arm_wall_html()),
                MockBehavior::Ok(arm_wall_html()),
                MockBehavior::Ok(recovered_html()),
            ],
        );
        let mut r =
            make_renderer_with_mocks(vec![lp, chrome, proxy.clone() as Arc<dyn PageFetcher>]);
        r.auto_egress_escalation = true;
        fetch_example(&r, 3).await;
        assert_eq!(proxy.calls(), 3);
        assert!(r.exit_strikes.has_won("example.com").await);
        assert!(r.residential_hosts.get("example.com").await.is_none());
        assert!(!r.residential_held_hosts.should_proxy("example.com").await);
    }

    #[tokio::test]
    async fn stale_win_gives_the_base_limit_through_the_renderer() {
        // Driven through `note_exit_failure` directly: two strikes land within
        // microseconds, so the strike window never races the test clock.
        let window = Duration::from_millis(300);
        let mut r = make_renderer_with_mocks(vec![]);
        r.exit_strikes = crate::egress::HostStrikes::new(window);
        r.exit_strikes.note_win("example.com").await;
        tokio::time::sleep(window * 2).await;
        assert_eq!(r.note_exit_failure("example.com").await, (1, false));
        assert_eq!(
            r.note_exit_failure("example.com").await,
            (2, true),
            "an expired win leaves the limit at two"
        );
    }

    #[tokio::test]
    async fn bad_url_miss_does_not_strike() {
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(vec![MockBehavior::OkStatus(
            404,
            "<html><body>Not found</body></html>".into(),
        )]);
        r.exit_strikes.note_win("example.com").await;
        r.residential_hosts
            .remember("example.com", "crptest".into())
            .await;
        fetch_example(&r, 6).await;
        assert_eq!(proxy.calls(), 6, "a bad URL keeps the host remembered");
        assert_eq!(
            r.exit_strikes.strike("example.com").await,
            1,
            "six bad-URL misses left no strike behind"
        );
    }

    #[tokio::test]
    async fn broken_urls_then_a_real_wall_still_reach_the_arm() {
        // Two thin 404s through the arm are the URLs' verdict. The host keeps
        // its recovery for a real wall afterwards.
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(vec![
            MockBehavior::OkStatus(404, "<html><body>Not found</body></html>".into()),
            MockBehavior::OkStatus(404, "<html><body>Not found</body></html>".into()),
            MockBehavior::Ok(recovered_html()),
        ]);
        fetch_example(&r, 3).await;
        assert_eq!(proxy.calls(), 3);
        assert!(!r.residential_held_hosts.should_proxy("example.com").await);
        assert!(r.residential_hosts.get("example.com").await.is_some());
    }

    #[tokio::test]
    async fn a_hold_drops_the_remembered_exit() {
        let r = make_renderer_with_mocks(vec![]);
        r.residential_hosts
            .remember("example.com", "crptest".into())
            .await;
        assert_eq!(r.note_exit_failure("example.com").await, (1, false));
        assert!(r.residential_hosts.get("example.com").await.is_some());
        assert_eq!(r.note_exit_failure("example.com").await, (2, true));
        assert!(r.residential_hosts.get("example.com").await.is_none());
    }

    #[tokio::test]
    async fn cf_probe_hold_does_not_shut_the_non_cf_arm() {
        // Two failed CF probes hold the CF claim only. A later non-CF wall on
        // the same host still gets its arm recovery.
        let lp = SeqFetcher::new(
            "lightpanda",
            vec![
                MockBehavior::Ok(cf_interstitial_html()),
                MockBehavior::Ok(cf_interstitial_html()),
                MockBehavior::Ok(cf_interstitial_html()),
                MockBehavior::Ok(network_security_block_html()),
            ],
        );
        let chrome = SeqFetcher::new(
            "chrome",
            vec![
                MockBehavior::Ok(cf_interstitial_html()),
                MockBehavior::Ok(cf_interstitial_html()),
                MockBehavior::Ok(cf_interstitial_html()),
                MockBehavior::Ok(network_security_block_html()),
            ],
        );
        let proxy = SeqFetcher::new(
            "chrome_proxy",
            vec![
                MockBehavior::Ok(cf_interstitial_html()),
                MockBehavior::Ok(cf_interstitial_html()),
                MockBehavior::Ok(recovered_html()),
            ],
        );
        let mut r = make_renderer_with_mocks(vec![
            lp as Arc<dyn PageFetcher>,
            chrome as Arc<dyn PageFetcher>,
            proxy.clone() as Arc<dyn PageFetcher>,
        ]);
        r.auto_egress_escalation = true;
        fetch_example(&r, 3).await;
        assert!(r.cf_walled_hosts.should_proxy("example.com").await);
        assert!(!r.residential_held_hosts.should_proxy("example.com").await);
        let before = proxy.calls();
        fetch_example(&r, 1).await;
        assert_eq!(proxy.calls(), before + 1, "the non-CF arm still fires");
    }

    #[tokio::test]
    async fn residential_first_timeout_holds_the_host_after_four() {
        assert_held_on_fourth_exit_miss(|| MockBehavior::Timeout).await;
    }

    #[tokio::test]
    async fn residential_first_bare_403_holds_the_host_after_four() {
        // An exit banned with an empty 403 has no phrase to match, but it is
        // the same wall the ladder reads off the status.
        assert_held_on_fourth_exit_miss(|| MockBehavior::OkStatus(403, String::new())).await;
    }

    #[tokio::test]
    async fn residential_first_rate_limited_exit_holds_the_host_after_four() {
        // A 429 through the remembered exit is the exit, not the URL.
        assert_held_on_fourth_exit_miss(|| MockBehavior::OkStatus(429, recovered_html())).await;
    }

    #[tokio::test]
    async fn residential_first_exit_error_holds_the_host_after_four() {
        // A sticky exit that went away (tunnel or proxy error) is spent, and
        // after four of them the host is held (bench 2026-11-18, manuals.plus:
        // re-probed 23 s after the exit failed, now bounded by the strike count).
        assert_held_on_fourth_exit_miss(|| {
            MockBehavior::Err("net::ERR_TUNNEL_CONNECTION_FAILED".into())
        })
        .await;
    }

    #[tokio::test]
    async fn residential_first_miss_without_a_win_holds_after_two() {
        // Unit check of the base limit: a remembered host with no recorded
        // win (not reachable in production, where remembering follows a win)
        // keeps the limit of two.
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(vec![
            MockBehavior::Timeout,
            MockBehavior::Timeout,
            MockBehavior::Ok(recovered_html()),
        ]);
        for i in 0..2 {
            r.residential_hosts
                .remember("example.com", format!("crptest{i}"))
                .await;
            fetch_example(&r, 1).await;
            assert_eq!(
                r.residential_held_hosts.should_proxy("example.com").await,
                i == 1
            );
        }
        assert_eq!(proxy.calls(), 2);
    }

    #[tokio::test]
    async fn residential_first_dns_error_keeps_the_host() {
        // A dead subdomain fails DNS through any exit: it must not switch
        // residential recovery off for the whole domain.
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(vec![
            MockBehavior::Err("net::ERR_NAME_NOT_RESOLVED".into()),
            MockBehavior::Ok(recovered_html()),
        ]);
        r.residential_hosts
            .remember("example.com", "crptest".into())
            .await;
        fetch_example(&r, 2).await;
        assert_eq!(
            proxy.calls(),
            2,
            "residential-first runs again on the next URL"
        );
        assert!(!r.residential_held_hosts.should_proxy("example.com").await);
        assert!(r.residential_hosts.get("example.com").await.is_some());
    }

    #[tokio::test]
    async fn residential_first_bad_url_does_not_hold_the_host() {
        // A dead link through a good exit is a thin 404, not a wall: the host
        // stays remembered and the next URL still goes residential-first.
        let (_lp, _chrome, proxy, r) = walled_ladder_with_proxy(vec![
            MockBehavior::OkStatus(404, "<html><body>Not found</body></html>".into()),
            MockBehavior::Ok(recovered_html()),
        ]);
        r.residential_hosts
            .remember("example.com", "crptest".into())
            .await;
        fetch_example(&r, 2).await;
        assert_eq!(
            proxy.calls(),
            2,
            "residential-first runs again on the next URL"
        );
        assert!(!r.residential_held_hosts.should_proxy("example.com").await);
        assert!(
            r.residential_hosts.get("example.com").await.is_some(),
            "a bad URL through a good exit keeps the host remembered"
        );
    }

    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn held_host_still_arms_for_an_opted_in_cloak_request() {
        // The arm is what uncovers the challenge that opens cloak; the hold
        // must not close that door for a request entitled to cloak.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: calls.clone(),
            html: solved_html(),
            fail: false,
        }) as Arc<dyn PageFetcher>;
        let mut r = renderer_with_egress_and_cloak(cf_challenge_html(), cloak);
        r.cloak_after_egress = true;
        r.cloak_opt_in_only = true;
        r.residential_held_hosts.note_block("example.com").await;
        let res = r
            .fetch_hinted(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                false,
                true,
                crw_core::Deadline::from_request_ms(6_000),
            )
            .await
            .unwrap();
        assert!(res.html.contains("SOLVED"), "got: {}", res.html);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn arm_let_through_the_hold_does_not_rearm_residential_first() {
        // An opted-in request passes the hold and the arm serves the page.
        // Remembering it would send the next long request residential-first
        // again and restart the loop the hold breaks.
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            html: solved_html(),
            fail: false,
        }) as Arc<dyn PageFetcher>;
        let mut r = renderer_with_egress_and_cloak(recovered_html(), cloak);
        r.cloak_after_egress = true;
        r.cloak_opt_in_only = true;
        r.residential_held_hosts.note_block("example.com").await;
        let res = r
            .fetch_hinted(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                false,
                true,
                crw_core::Deadline::from_request_ms(60_000),
            )
            .await
            .unwrap();
        assert!(
            res.html.contains("PROXY-"),
            "the arm served it, got: {}",
            res.html
        );
        assert!(
            r.residential_hosts.get("example.com").await.is_none(),
            "a held host must not be remembered"
        );
    }

    #[tokio::test]
    async fn residential_first_body_that_misses_the_gate_still_beats_a_wall() {
        // A 403 that carries the real page fails `acceptable`, but the old
        // post-ladder arm would have served it over the ladder's wall. So must
        // the residential-first attempt, without a second residential call.
        let (_lp, _chrome, proxy, r) =
            walled_ladder_with_proxy(vec![MockBehavior::OkStatus(403, recovered_html())]);
        r.residential_hosts
            .remember("example.com", "crptest".into())
            .await;
        let result = r
            .fetch(
                "https://example.com/1",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(result.html.contains("PROXY-"), "got: {}", result.html);
        assert_eq!(proxy.calls(), 1);
        assert!(
            !r.residential_held_hosts.should_proxy("example.com").await,
            "a 403 that carries the page is not a wall: do not hold the host"
        );
    }

    #[tokio::test]
    async fn residential_first_needs_a_budget_for_the_fallback_ladder() {
        let (lp, _chrome, proxy, r) =
            walled_ladder_with_proxy(vec![MockBehavior::Ok(rich_html("PROXY-"))]);
        r.residential_hosts
            .remember("example.com", "crptest".into())
            .await;
        // Under RESIDENTIAL_FIRST_MIN_BUDGET (30 s): today's order, ladder first.
        r.fetch(
            "https://example.com/1",
            &HashMap::new(),
            Some(true),
            None,
            Some("auto"),
            crw_core::Deadline::from_request_ms(25_000),
        )
        .await
        .unwrap();
        assert!(lp.calls() >= 1, "short deadline keeps the ladder first");
        assert_eq!(proxy.calls(), 1, "and the arm still recovers after it");
    }

    #[tokio::test]
    async fn residential_first_without_a_free_permit_keeps_the_ladder_first() {
        let (lp, _chrome, proxy, r) =
            walled_ladder_with_proxy(vec![MockBehavior::Ok(rich_html("PROXY-"))]);
        r.residential_hosts
            .remember("example.com", "crptest".into())
            .await;
        let held: Vec<_> = (0..r.chrome_proxy_arm_sem.available_permits())
            .map(|_| {
                r.chrome_proxy_arm_sem
                    .clone()
                    .try_acquire_owned()
                    .expect("permit")
            })
            .collect();
        let result = r
            .fetch(
                "https://example.com/1",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        drop(held);
        assert!(lp.calls() >= 1);
        assert_eq!(proxy.calls(), 0, "no permit: no residential attempt at all");
        assert!(!result.html.contains("PROXY-"));
    }

    #[tokio::test]
    async fn chrome_proxy_suppressed_on_datadome_wall() {
        // DataDome is a fingerprint wall like CF — chrome_proxy can't clear it,
        // so the arm must suppress it rather than burn the deadline.
        let dd = format!(
            "<html><body><iframe src=\"https://geo.captcha-delivery.com/captcha/?cid=x\"></iframe>{}</body></html>",
            "x".repeat(200)
        );
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(dd.clone()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(dd),
        }) as Arc<dyn PageFetcher>;
        let chrome_proxy = Arc::new(MockFetcher {
            name: "chrome_proxy",
            behavior: MockBehavior::Ok(rich_html("PROXY-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome, chrome_proxy]);
        r.auto_egress_escalation = true; // pull chrome_proxy into the gated arm

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            !result.html.contains("PROXY-"),
            "chrome_proxy must be suppressed on a DataDome wall, got proxy output"
        );
        if let Some(RenderDecision::Failover { chain, .. }) = &result.render_decision {
            assert!(
                !chain.contains(&RendererKind::ChromeProxy),
                "chain must not include chrome_proxy on a DataDome wall: {chain:?}"
            );
        }
    }

    #[tokio::test]
    async fn chrome_proxy_suppressed_on_antibot_only_vendor_wall() {
        // Regression: a PerimeterX wall recognised ONLY by antibot::classify from
        // visible text (no `window._pxAppId` SDK marker, so `looks_like_vendor_block`
        // returns None and `looks_like_cloudflare_challenge` is false). It still
        // sets saw_hard_block via `antibot.signal.is_blocked()`, so the arm must
        // suppress it off the antibot signal — else the residential tier burns the
        // deadline on a fingerprint wall it can't clear.
        let px = format!(
            "<html><body><h1>Access to This Page Has Been Blocked</h1>{}</body></html>",
            "x".repeat(200)
        );
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::OkStatus(403, px.clone()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::OkStatus(403, px),
        }) as Arc<dyn PageFetcher>;
        let chrome_proxy = Arc::new(MockFetcher {
            name: "chrome_proxy",
            behavior: MockBehavior::Ok(rich_html("PROXY-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome, chrome_proxy]);
        r.auto_egress_escalation = true; // pull chrome_proxy into the gated arm

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            !result.html.contains("PROXY-"),
            "chrome_proxy must be suppressed on an antibot-detected PerimeterX wall"
        );
    }

    #[tokio::test]
    async fn antibot_block_returns_as_success_when_escalation_disabled() {
        // Kill switch: escalate_in_failover = false → classify() still runs
        // for telemetry, but the block page is returned as success with no
        // escalation. Proves the gate is wired correctly.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(network_security_block_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome]);
        r.antibot.escalate_in_failover = false;

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            result.html.contains("network security"),
            "block page should be returned as-is when escalation is disabled"
        );
        assert_eq!(result.rendered_with.as_deref(), Some("lightpanda"));
    }

    #[tokio::test]
    async fn promoted_host_escalates_chrome_to_chrome_proxy_not_lightpanda() {
        // After host promotion the preference sort must place chrome_proxy
        // immediately after chrome — a chrome block escalates straight to
        // the residential tier, never back down to lightpanda.
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::Ok(rich_html("LP-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(network_security_block_html()),
        }) as Arc<dyn PageFetcher>;
        let chrome_proxy = Arc::new(MockFetcher {
            name: "chrome_proxy",
            behavior: MockBehavior::Ok(rich_html("PROXY-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome, chrome_proxy]);

        // Force-promote "example.com" so the loop sorts chrome first.
        for _ in 0..3 {
            r.preferences
                .record_failure("example.com", &FailoverErrorKind::NextJsClientError)
                .await;
        }

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            result.html.contains("PROXY-"),
            "expected chrome_proxy output"
        );
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::Failover {
                chain: vec![RendererKind::Chrome, RendererKind::ChromeProxy],
                reason: FailoverErrorKind::AntibotBlock,
            }),
            "chrome must escalate straight to chrome_proxy, skipping lightpanda"
        );
    }

    /// Promoted host, so the ladder runs `[chrome, lightpanda]`; Chrome plays
    /// `chrome_behavior`. Returns the LightPanda call count and the result.
    async fn promoted_chrome_then_lightpanda(
        chrome_behavior: MockBehavior,
    ) -> (usize, CrwResult<FetchResult>) {
        let lp = SeqFetcher::new("lightpanda", vec![MockBehavior::Ok(rich_html("LP-"))]);
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: chrome_behavior,
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp.clone() as Arc<dyn PageFetcher>, chrome]);
        for _ in 0..3 {
            r.preferences
                .record_failure("example.com", &FailoverErrorKind::NextJsClientError)
                .await;
        }
        // Straight into the JS ladder: `fetch(.., Some(true), ..)` would run a real
        // HTTP preflight against example.com first and spend the shared deadline.
        let result = r
            .fetch_with_js(
                "https://example.com",
                &HashMap::new(),
                None,
                None,
                false,
                true,
                crw_core::Deadline::from_request_ms(30_000),
            )
            .await;
        (lp.calls(), result)
    }

    #[tokio::test]
    async fn lightpanda_is_not_retried_after_chrome_hits_a_vendor_wall() {
        let cf_html = format!(
            "<html><head><script src=\"/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1\"></script></head><body>{}</body></html>",
            "x".repeat(200)
        );
        let (lp_calls, result) = promoted_chrome_then_lightpanda(MockBehavior::Ok(cf_html)).await;
        assert_eq!(lp_calls, 0, "lightpanda must not run behind a vendor wall");
        assert!(
            !matches!(&result, Ok(r) if r.html.contains("LP-")),
            "the wall must not be replaced by a lightpanda render"
        );
    }

    #[tokio::test]
    async fn lightpanda_still_runs_after_chrome_times_out() {
        let (lp_calls, result) = promoted_chrome_then_lightpanda(MockBehavior::Timeout).await;
        assert_eq!(lp_calls, 1);
        assert!(result.unwrap().html.contains("LP-"));
    }

    #[tokio::test]
    async fn lightpanda_still_runs_after_chrome_returns_thin_content() {
        let thin = "<html><body><p>Loading</p></body></html>".to_string();
        let (lp_calls, result) = promoted_chrome_then_lightpanda(MockBehavior::Ok(thin)).await;
        assert_eq!(lp_calls, 1);
        assert!(result.unwrap().html.contains("LP-"));
    }

    // ---- Phase 2a: cloak-first routing hint (`force_cloak`) ----

    /// A cloak-arm stub that returns a caller-chosen body and counts its calls,
    /// so a test can assert both the body handling AND that the arm fired exactly
    /// once (the double-fire guard).
    #[cfg(feature = "cloak")]
    struct CountingBodyFetcher {
        name: &'static str,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        html: String,
        fail: bool,
    }

    #[cfg(feature = "cloak")]
    #[async_trait::async_trait]
    impl PageFetcher for CountingBodyFetcher {
        async fn fetch(
            &self,
            url: &str,
            _headers: &HashMap<String, String>,
            _wait_for_ms: Option<u64>,
            _deadline: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail {
                return Err(CrwError::RendererError("cloak stub failure".into()));
            }
            Ok(FetchResult {
                url: url.to_string(),
                final_url: None,
                status_code: 200,
                html: self.html.clone(),
                content_type: Some("text/html".to_string()),
                raw_bytes: None,
                rendered_with: Some(self.name.to_string()),
                elapsed_ms: 0,
                warning: None,
                render_decision: None,
                credit_cost: 0,
                warnings: Vec::new(),
                truncated: false,
                budget_settled: false,
                deadline_exceeded: false,
                captured_responses: Vec::new(),
                network: Vec::new(),
                cookie_consent: None,
                screenshot: None,
                block: None,
                residential_bytes: None,
                actions: None,
            })
        }
        fn name(&self) -> &str {
            self.name
        }
        fn supports_js(&self) -> bool {
            true
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    #[cfg(feature = "cloak")]
    fn renderer_with_cloak(
        cloak: Arc<dyn PageFetcher>,
        ladder: Vec<Arc<dyn PageFetcher>>,
    ) -> FallbackRenderer {
        let cfg = base_cfg(RendererMode::None);
        let mut r =
            FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        r.js_renderers = ladder;
        r.cloak_arm = Some(cloak);
        r
    }

    /// (i) force_cloak + cleared budget + a content-OK cloak arm: cloak fires
    /// FIRST and the ladder never runs.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_first_fires_before_ladder_on_success() {
        let ladder_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ladder = Arc::new(CountingFetcher {
            name: "chrome",
            calls: ladder_calls.clone(),
        });
        let cloak = Arc::new(MockFetcher {
            name: "cloak",
            behavior: MockBehavior::Ok(rich_html("CLOAKED")),
        });
        let r = renderer_with_cloak(cloak, vec![ladder]);
        let res = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                true,
                true,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(res.rendered_with.as_deref(), Some("cloak"));
        assert!(res.html.contains("CLOAKED"));
        assert_eq!(
            res.credit_cost, 1,
            "cloak-first success must stamp the flat 1-credit page cost"
        );
        assert!(
            res.render_decision.is_some(),
            "cloak-first success must stamp routing metadata"
        );
        assert_eq!(
            ladder_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "ladder must not run when cloak-first succeeds"
        );
    }

    /// (ii) RED-1: a caller deadline below CLOAK_ARM_FLOOR_MS (24s) must make the
    /// hint a no-op so the request runs today's ladder (recall-safe).
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_first_skipped_when_deadline_below_floor() {
        let cloak_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingFetcher {
            name: "cloak",
            calls: cloak_calls.clone(),
        });
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("LADDER")),
        });
        let r = renderer_with_cloak(cloak, vec![ladder]);
        let res = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                true,
                true,
                // 5s: below the 24s cloak floor (hint ignored) but above the
                // ladder's own MIN_TIER_BUDGET so the ladder still renders.
                crw_core::Deadline::from_request_ms(5_000),
            )
            .await
            .unwrap();
        assert_eq!(
            cloak_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "cloak-first must not fire below the floor"
        );
        assert!(res.html.contains("LADDER"));
    }

    /// (v) RED-2: a thin cloak body must NOT be shipped; it falls through to the
    /// ladder, which returns the fuller render.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_first_falls_through_to_ladder_on_thin() {
        let cloak = Arc::new(MockFetcher {
            name: "cloak",
            behavior: MockBehavior::Ok("<html><body>hi</body></html>".to_string()),
        });
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("LADDER")),
        });
        let r = renderer_with_cloak(cloak, vec![ladder]);
        let res = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                true,
                true,
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            res.html.contains("LADDER"),
            "thin cloak result must fall through to the ladder"
        );
        assert_eq!(res.rendered_with.as_deref(), Some("chrome"));
    }

    /// (vi) Double-fire guard: cloak-first fires (thin) and falls through; the
    /// ladder returns a CF challenge; the post-ladder recovery arm must NOT fire
    /// the cloak arm a second time (one page, one cloak permit).
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_first_suppresses_post_ladder_recovery_arm() {
        let cloak_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: cloak_calls.clone(),
            html: "<html><body>hi</body></html>".to_string(), // thin -> fall through
            fail: false,
        });
        let challenge = format!(
            "<html><head><script>window._cf_chl_opt={{cvId:'3'}};</script></head><body>{}</body></html>",
            "x".repeat(300)
        );
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(challenge),
        });
        let r = renderer_with_cloak(cloak, vec![ladder]);
        let _ = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                true,
                true,
                tdl(),
            )
            .await;
        assert_eq!(
            cloak_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "cloak arm must fire exactly once (no double-fire via the recovery arm)"
        );
    }

    /// (vi-b) Same suppression when cloak-first ERRORS (not just thin): the arm
    /// still fired (attempted=true), so the post-ladder recovery arm is suppressed.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_first_error_still_suppresses_recovery_arm() {
        let cloak_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: cloak_calls.clone(),
            html: String::new(),
            fail: true, // Err -> fall through
        });
        let challenge = format!(
            "<html><head><script>window._cf_chl_opt={{cvId:'3'}};</script></head><body>{}</body></html>",
            "x".repeat(300)
        );
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(challenge),
        });
        let r = renderer_with_cloak(cloak, vec![ladder]);
        let _ = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                true,
                true,
                tdl(),
            )
            .await;
        assert_eq!(
            cloak_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "cloak-first Err must still suppress the recovery arm (fired once)"
        );
    }

    /// (viii) renderJs:false is an explicit caller contract; the hint must not
    /// silently run a browser-class cloak solve. Cloak-first is skipped.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_first_skipped_when_render_js_false() {
        let cloak_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingFetcher {
            name: "cloak",
            calls: cloak_calls.clone(),
        });
        let r = renderer_with_cloak(cloak, vec![]);
        // render_js = Some(false): the request must stay HTTP-only.
        let _ = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(false),
                None,
                None,
                true,
                true,
                tdl(),
            )
            .await;
        assert_eq!(
            cloak_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "cloak-first must not fire when the caller set renderJs:false"
        );
    }

    /// (vii) force_cloak=false is byte-identical to today: cloak never pre-fires.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn force_cloak_false_never_fires_cloak() {
        let cloak_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingFetcher {
            name: "cloak",
            calls: cloak_calls.clone(),
        });
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("LADDER")),
        });
        let r = renderer_with_cloak(cloak, vec![ladder]);
        let res = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                false,
                true,
                tdl(),
            )
            .await
            .unwrap();
        assert_eq!(
            cloak_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "force_cloak=false must never fire cloak"
        );
        assert!(res.html.contains("LADDER"));
    }

    // ---- Post-ladder cloak recovery arm: fresh decoupled budget (`cloak_recover_on_cf`) ----

    /// A cloak-arm stub that records the `Deadline::remaining()` it was called
    /// with, so a test can tell a FRESH budget apart from the exhausted shared
    /// one, and returns a caller-chosen "solved" body.
    #[cfg(feature = "cloak")]
    struct DeadlineRecordingFetcher {
        recorded_remaining: Arc<std::sync::Mutex<Option<Duration>>>,
        html: String,
    }

    #[cfg(feature = "cloak")]
    #[async_trait::async_trait]
    impl PageFetcher for DeadlineRecordingFetcher {
        async fn fetch(
            &self,
            url: &str,
            _headers: &HashMap<String, String>,
            _wait_for_ms: Option<u64>,
            deadline: crw_core::Deadline,
        ) -> CrwResult<FetchResult> {
            *self.recorded_remaining.lock().unwrap() = Some(deadline.remaining());
            Ok(FetchResult {
                url: url.to_string(),
                final_url: None,
                status_code: 200,
                html: self.html.clone(),
                content_type: Some("text/html".to_string()),
                raw_bytes: None,
                rendered_with: Some("cloak".to_string()),
                elapsed_ms: 0,
                warning: None,
                render_decision: None,
                credit_cost: 0,
                warnings: Vec::new(),
                truncated: false,
                budget_settled: false,
                deadline_exceeded: false,
                captured_responses: Vec::new(),
                network: Vec::new(),
                cookie_consent: None,
                screenshot: None,
                block: None,
                residential_bytes: None,
                actions: None,
            })
        }
        fn name(&self) -> &str {
            "cloak"
        }
        fn supports_js(&self) -> bool {
            true
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    /// A CF managed-challenge shell — same shape used by
    /// `cloak_first_suppresses_post_ladder_recovery_arm` — thin enough to be
    /// detected as a challenge but large enough (300 filler bytes) to win the
    /// largest-HTML best-result-wins race as `thin_result`.
    #[cfg(feature = "cloak")]
    fn cf_challenge_html() -> String {
        format!(
            "<html><head><script>window._cf_chl_opt={{cvId:'3'}};</script></head><body>{}</body></html>",
            "x".repeat(300)
        )
    }

    /// A solved cloak body, larger than [`cf_challenge_html`] so it always wins
    /// the best-result-wins length race in these tests (real solves are real
    /// page content, typically far larger than a challenge shell).
    #[cfg(feature = "cloak")]
    fn solved_html() -> String {
        format!(
            "<html><body><article>SOLVED{}</article></body></html>",
            "x".repeat(500)
        )
    }

    /// `cloak_recover_on_cf=true`: a CF-challenge thin result on a near-exhausted
    /// shared deadline (5s, below the 24s `CLOAK_ARM_FLOOR_MS`) still FIRES the
    /// post-ladder cloak recovery arm — on a FRESH budget
    /// (`CLOAK_ARM_RECOVER_BUDGET_MS`, 40s), not the exhausted shared one — and
    /// the solved body wins.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_recover_on_cf_fires_on_fresh_budget_when_enabled() {
        let recorded = Arc::new(std::sync::Mutex::new(None));
        let cloak = Arc::new(DeadlineRecordingFetcher {
            recorded_remaining: recorded.clone(),
            html: solved_html(),
        });
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_challenge_html()),
        });
        let mut r = renderer_with_cloak(cloak, vec![ladder]);
        r.cloak_recover_on_cf = true;
        let res = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                false, // force_cloak off: exercise ONLY the post-ladder recovery arm
                true,
                crw_core::Deadline::from_request_ms(5_000), // below CLOAK_ARM_FLOOR_MS (24s)
            )
            .await
            .unwrap();
        let remaining = recorded
            .lock()
            .unwrap()
            .expect("cloak recovery arm must have been called");
        assert!(
            remaining > Duration::from_secs(20),
            "cloak arm must run on a FRESH ~40s budget, not the exhausted 5s shared \
             deadline (recorded remaining: {remaining:?})"
        );
        assert!(
            res.html.contains("SOLVED"),
            "the solved cloak body must win over the CF-challenge thin result"
        );
        assert_eq!(res.rendered_with.as_deref(), Some("cloak"));
    }

    /// The recovery arm that fires above never runs for a request carrying a
    /// browser step: cloak replays the page over HTTP, so actions, `network`
    /// capture and cookie rejection would come back silently not done.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_recovery_never_runs_for_a_browser_step() {
        async fn cloak_called(step: &str) -> bool {
            let recorded = Arc::new(std::sync::Mutex::new(None));
            let cloak = Arc::new(DeadlineRecordingFetcher {
                recorded_remaining: recorded.clone(),
                html: solved_html(),
            });
            let ladder = Arc::new(MockFetcher {
                name: "chrome",
                behavior: MockBehavior::Ok(cf_challenge_html()),
            });
            let mut r = renderer_with_cloak(cloak, vec![ladder]);
            r.cloak_recover_on_cf = true;
            let headers = HashMap::new();
            let fut = r.fetch_hinted(
                "https://glassdoor.com/x",
                &headers,
                Some(true),
                None,
                None,
                false,
                true,
                crw_core::Deadline::from_request_ms(5_000),
            );
            let _ = match step {
                "actions" => REQUEST_ACTIONS.scope(one_wait(), fut).await,
                "network" => {
                    REQUEST_NETWORK
                        .scope(Some(Arc::from(vec!["*/api/*".to_string()])), fut)
                        .await
                }
                "dismissCookies" => REQUEST_DISMISS_COOKIES.scope(true, fut).await,
                _ => fut.await,
            };
            recorded.lock().unwrap().is_some()
        }
        assert!(cloak_called("none").await, "control: the arm fires");
        for step in ["actions", "network", "dismissCookies"] {
            assert!(!cloak_called(step).await, "{step}: cloak must not run");
        }
    }

    /// `cloak_recover_on_cf=false` (default): byte-identical to today — the same
    /// near-exhausted deadline + CF challenge must NOT fire the recovery arm.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_recover_on_cf_false_skips_arm_on_exhausted_deadline() {
        let recorded = Arc::new(std::sync::Mutex::new(None));
        let cloak = Arc::new(DeadlineRecordingFetcher {
            recorded_remaining: recorded.clone(),
            html: solved_html(),
        });
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_challenge_html()),
        });
        let r = renderer_with_cloak(cloak, vec![ladder]); // cloak_recover_on_cf defaults false
        let res = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                false,
                true,
                crw_core::Deadline::from_request_ms(5_000),
            )
            .await
            .unwrap();
        assert!(
            recorded.lock().unwrap().is_none(),
            "cloak recovery arm must be skipped when cloak_recover_on_cf is off"
        );
        assert_eq!(
            res.rendered_with.as_deref(),
            Some("chrome"),
            "the CF-challenge thin ladder result must ship unchanged (byte-identical to today)"
        );
    }

    // ---- cloak_opt_in_only: cloak only for requests the front end allowed ----

    /// Runs the CF-challenge recovery scenario with the given gate settings and
    /// reports whether the cloak arm was called and which tier shipped.
    #[cfg(feature = "cloak")]
    async fn recovery_arm_with_gate(opt_in_only: bool, allowed: bool) -> (bool, Option<String>) {
        let recorded = Arc::new(std::sync::Mutex::new(None));
        let cloak = Arc::new(DeadlineRecordingFetcher {
            recorded_remaining: recorded.clone(),
            html: solved_html(),
        });
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_challenge_html()),
        });
        let mut r = renderer_with_cloak(cloak, vec![ladder]);
        r.cloak_recover_on_cf = true;
        r.cloak_opt_in_only = opt_in_only;
        let res = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                false,
                allowed,
                crw_core::Deadline::from_request_ms(5_000),
            )
            .await
            .unwrap();
        let called = recorded.lock().unwrap().is_some();
        (called, res.rendered_with)
    }

    /// Opt-in-only without the allow bit: the recovery arm never fires and the
    /// ladder's own result ships, exactly as if cloak did not exist.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_opt_in_only_blocks_recovery_arm_without_allow() {
        let (called, tier) = recovery_arm_with_gate(true, false).await;
        assert!(
            !called,
            "cloak must not run for a request that was not allowed"
        );
        assert_eq!(tier.as_deref(), Some("chrome"));
    }

    /// Opt-in-only with the allow bit: the recovery arm fires as it does today.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_opt_in_only_allows_recovery_arm_with_allow() {
        let (called, tier) = recovery_arm_with_gate(true, true).await;
        assert!(
            called,
            "an allowed request must still reach the recovery arm"
        );
        assert_eq!(tier.as_deref(), Some("cloak"));
    }

    /// Default (self-host): the allow bit is irrelevant, so a request without
    /// it behaves exactly as before the gate existed.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_opt_in_only_off_ignores_the_allow_bit() {
        let (called, tier) = recovery_arm_with_gate(false, false).await;
        assert!(called, "with the gate off the trigger flags alone decide");
        assert_eq!(tier.as_deref(), Some("cloak"));
    }

    /// A page allowed zero residential bytes never reaches the cloak arm, even
    /// with the allow bit; a non-zero ceiling changes nothing about the gate.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn zero_byte_ceiling_closes_the_cloak_gate() {
        let (called, tier) = REQUEST_CLOAK_PAGE
            .scope(CloakPage::new(Some(0)), recovery_arm_with_gate(true, true))
            .await;
        assert!(!called, "a zero byte ceiling must keep cloak closed");
        assert_eq!(tier.as_deref(), Some("chrome"));
        let (called, _) = REQUEST_CLOAK_PAGE
            .scope(CloakPage::new(Some(1)), recovery_arm_with_gate(true, true))
            .await;
        assert!(called, "a non-zero ceiling leaves the gate as it was");
    }

    /// A recovery-arm cloak attempt the page's own byte budget stopped books
    /// nothing against the host; the same number of rejected bodies does.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn a_budget_cut_never_opens_the_cloak_host_breaker() {
        use crate::breaker::{BreakerConfig, BreakerRegistry};
        async fn opens(cloak_error: &str) -> bool {
            let cloak = Arc::new(MockFetcher {
                name: "cloak",
                behavior: MockBehavior::Err(cloak_error.to_string()),
            }) as Arc<dyn PageFetcher>;
            let ladder = Arc::new(MockFetcher {
                name: "chrome",
                behavior: MockBehavior::Ok(cf_challenge_html()),
            });
            let mut r = renderer_with_cloak(cloak, vec![ladder]);
            r.cloak_recover_on_cf = true;
            r.breakers = Arc::new(BreakerRegistry::new(BreakerConfig {
                window_size: 10,
                min_calls: 4,
                failure_rate_threshold: 0.5,
                base_cooldown: Duration::from_secs(60),
                max_cooldown: Duration::from_secs(60),
                max_probes: 1,
                half_open_success_rate: 1.0,
                eval_timeout: Duration::from_secs(1),
                ejection_reset_after_closed: Duration::from_secs(60),
                count_truncated_as_failure: false,
            }));
            for _ in 0..6 {
                let _ = r
                    .fetch_hinted(
                        "https://glassdoor.com/x",
                        &HashMap::new(),
                        Some(true),
                        None,
                        None,
                        false,
                        true,
                        crw_core::Deadline::from_request_ms(5_000),
                    )
                    .await;
            }
            r.breakers
                .host_for("glassdoor.com", RendererKind::Cloak)
                .await
                .is_open()
        }
        assert!(
            opens("cloak: still challenged (HTTP 403) for glassdoor.com").await,
            "control: rejected bodies do open the host breaker"
        );
        assert!(
            !opens(&format!("{CLOAK_BUDGET_CUT} (HTTP 200) for glassdoor.com")).await,
            "the customer's own byte budget is no verdict on the host"
        );
    }

    /// Opt-in-only without the allow bit closes the other two entries too: a
    /// cloak-first hint and a challenge the residential arm uncovers.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_opt_in_only_blocks_cloak_first_and_after_egress() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: calls.clone(),
            html: solved_html(),
            fail: false,
        }) as Arc<dyn PageFetcher>;
        let mut r = renderer_with_egress_and_cloak(cf_challenge_html(), cloak);
        r.cloak_after_egress = true;
        r.cloak_recover_on_cf = true;
        r.cloak_opt_in_only = true;
        let _ = r
            .fetch_hinted(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                true, // force_cloak set, but the request was not allowed
                false,
                crw_core::Deadline::from_request_ms(60_000),
            )
            .await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no cloak entry may run for a request that was not allowed"
        );
    }

    /// Plain `fetch` is what crawl, map, search and the escalation path use. It
    /// never carries the allow bit, so under opt-in-only it can never reach cloak.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_opt_in_only_plain_fetch_never_reaches_cloak() {
        let recorded = Arc::new(std::sync::Mutex::new(None));
        let cloak = Arc::new(DeadlineRecordingFetcher {
            recorded_remaining: recorded.clone(),
            html: solved_html(),
        });
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_challenge_html()),
        });
        let mut r = renderer_with_cloak(cloak, vec![ladder]);
        r.cloak_recover_on_cf = true;
        r.cloak_opt_in_only = true;
        let _ = r
            .fetch(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                crw_core::Deadline::from_request_ms(5_000),
            )
            .await;
        assert!(recorded.lock().unwrap().is_none());
    }

    // ---- cloak_after_egress: the challenge the residential arm uncovers ----

    /// Builds the shape no existing helper could: a real chrome_proxy auto-egress
    /// arm AND a cloak arm on one renderer. Every suppression test in this file
    /// builds one or the other, which is exactly why none of them could catch a
    /// regression on this path.
    #[cfg(feature = "cloak")]
    fn renderer_with_egress_and_cloak(
        proxy_body: String,
        cloak: Arc<dyn PageFetcher>,
    ) -> FallbackRenderer {
        renderer_with_egress_and_cloak_ladder(network_security_block_html(), proxy_body, cloak)
    }

    /// Same, with the ladder's body chosen by the test: the live-capture test
    /// needs the ladder to return the real Cloudflare 1020 block page.
    #[cfg(feature = "cloak")]
    fn renderer_with_egress_and_cloak_ladder(
        ladder_body: String,
        proxy_body: String,
        cloak: Arc<dyn PageFetcher>,
    ) -> FallbackRenderer {
        renderer_with_egress_and_cloak_ladder_status(200, ladder_body, proxy_body, cloak)
    }

    /// And with the ladder's HTTP status chosen too: the live 1020 page is
    /// served as a 403, and `saw_hard_block` reads the status.
    #[cfg(feature = "cloak")]
    fn renderer_with_egress_and_cloak_ladder_status(
        ladder_status: u16,
        ladder_body: String,
        proxy_body: String,
        cloak: Arc<dyn PageFetcher>,
    ) -> FallbackRenderer {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::OkStatus(ladder_status, ladder_body.clone()),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::OkStatus(ladder_status, ladder_body),
        }) as Arc<dyn PageFetcher>;
        let chrome_proxy = Arc::new(MockFetcher {
            name: "chrome_proxy",
            behavior: MockBehavior::Ok(proxy_body),
        }) as Arc<dyn PageFetcher>;
        let mut r = make_renderer_with_mocks(vec![lp, chrome, chrome_proxy]);
        r.auto_egress_escalation = true;
        r.cloak_arm = Some(cloak);
        // After the arm has run, the shared deadline can never clear the 24s
        // floor, so the entry gate rests entirely on this flag. Without it the
        // test would pass for the wrong reason on a fast machine.
        r.cloak_recover_on_cf = true;
        r
    }

    /// The customer-reported shape: the ladder sees a WAF BLOCK (not a
    /// challenge), the residential arm clears the WAF and uncovers the managed
    /// challenge, and cloak now gets its turn and solves it.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_fires_on_a_challenge_the_egress_arm_uncovered() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: calls.clone(),
            html: solved_html(),
            fail: false,
        }) as Arc<dyn PageFetcher>;
        let mut r = renderer_with_egress_and_cloak(cf_challenge_html(), cloak);
        r.cloak_after_egress = true;

        let res = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                crw_core::Deadline::from_request_ms(6_000),
            )
            .await
            .unwrap();

        assert!(
            res.html.contains("SOLVED"),
            "the uncovered challenge must reach the cloak arm, got: {}",
            res.html
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one page must still buy exactly one cloak permit"
        );
    }

    /// The wrong-tier guard. A residential body that is a NON-CF wall (DataDome,
    /// PerimeterX, a plain bot wall) must NOT buy a cold interactive Turnstile
    /// solve. This is the test that fails if the verdict is ever read off
    /// `!r_ok` instead of the hoisted CF predicate.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_stays_out_when_the_egress_arm_hit_a_non_cf_wall() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: calls.clone(),
            html: solved_html(),
            fail: false,
        }) as Arc<dyn PageFetcher>;
        let mut r = renderer_with_egress_and_cloak(network_security_block_html(), cloak);
        r.cloak_after_egress = true;

        let _ = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                crw_core::Deadline::from_request_ms(6_000),
            )
            .await;

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a non-CF wall must never buy a cold Turnstile solve"
        );
    }

    /// Default off: with the flag clear the path is byte-identical to today, so
    /// the arm cannot start costing anyone a solve until an operator opts in.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_after_egress_is_off_by_default() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: calls.clone(),
            html: solved_html(),
            fail: false,
        }) as Arc<dyn PageFetcher>;
        // renderer_with_egress_and_cloak leaves cloak_after_egress at its default.
        let r = renderer_with_egress_and_cloak(cf_challenge_html(), cloak);
        assert!(!r.cloak_after_egress, "the flag must default to off");

        let _ = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                crw_core::Deadline::from_request_ms(6_000),
            )
            .await;

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "with the flag off nothing about this path may change"
        );
    }

    /// One page, one cloak permit, across the NEW route too. A cloak-first
    /// attempt that already ran must not be followed by a second solve just
    /// because the residential arm later uncovered a challenge.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_first_still_suppresses_the_after_egress_route() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: calls.clone(),
            html: "<html><body>thin</body></html>".to_string(),
            fail: false,
        }) as Arc<dyn PageFetcher>;
        let mut r = renderer_with_egress_and_cloak(cf_challenge_html(), cloak);
        r.cloak_after_egress = true;

        let _ = r
            .fetch_hinted(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                true, // force_cloak: the pre-ladder attempt runs and sets cloak_attempted
                true,
                crw_core::Deadline::from_request_ms(6_000),
            )
            .await;

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "cloak_attempted must still cap the page at one solve"
        );
    }

    /// The live Cloudflare 1020 block page (scrubbed capture) as the ladder's
    /// body: it carries no strong challenge marker and only one weak one, so
    /// `looks_like_cloudflare_challenge` is false, `antibot::classify` says
    /// GenericBlock (not a fingerprint-vendor wall), the chrome_proxy arm MUST
    /// still fire, and the challenge it uncovers MUST reach cloak. This is the
    /// test that would fail if the vendor stamp ever moved into `antibot.rs`.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_fires_after_egress_on_the_live_cf_block_page() {
        let page = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../crw-crawl/tests/fixtures/cloudflare_1020_block.html"
        ))
        .to_string();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Out-sizes the 4.5KB block page on purpose: the arm's best-result-wins
        // compares RAW HTML length, and a genuinely solved person page is
        // ~190KB against the block page's ~4.5KB. A 540-byte `solved_html()`
        // would lose that race and the block page would ship, which says
        // nothing about routing.
        let solved = format!(
            "<html><body><article>SOLVED{}</article></body></html>",
            "x".repeat(page.len() + 1_000)
        );
        let cloak = Arc::new(CountingBodyFetcher {
            name: "cloak",
            calls: calls.clone(),
            html: solved,
            fail: false,
        }) as Arc<dyn PageFetcher>;
        let mut r =
            renderer_with_egress_and_cloak_ladder_status(403, page, cf_challenge_html(), cloak);
        r.cloak_after_egress = true;
        let res = r
            .fetch(
                "https://example.com/find/person/x",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                crw_core::Deadline::from_request_ms(6_000),
            )
            .await
            .unwrap();
        assert!(
            res.html.contains("SOLVED"),
            "the real 1020 page must not suppress the residential arm; got: {}",
            &res.html[..res.html.len().min(200)]
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Dead band, after-egress route: a shared remainder that clears the 24s
    /// floor but cannot fit a whole mint used to be handed to the sidecar as
    /// is (~30s), which its guard refuses. The arm must take the fresh budget.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_after_egress_takes_a_fresh_budget_inside_the_dead_band() {
        let recorded = Arc::new(std::sync::Mutex::new(None));
        let cloak = Arc::new(DeadlineRecordingFetcher {
            recorded_remaining: recorded.clone(),
            html: solved_html(),
        }) as Arc<dyn PageFetcher>;
        let mut r = renderer_with_egress_and_cloak(cf_challenge_html(), cloak);
        r.cloak_after_egress = true;
        let _ = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                crw_core::Deadline::from_request_ms(30_000), // above the 24s floor
            )
            .await;
        let remaining = recorded.lock().unwrap().expect("cloak arm must fire");
        assert!(
            remaining > Duration::from_secs(35),
            "inside the band the arm must run on the fresh budget, not the ~30s \
             shared remainder (recorded {remaining:?})"
        );
    }

    /// Same rule on the ladder route, and `CLOAK_TIMEOUT_MS` is the knob: with
    /// the cloak tier timeout at 45s, a 40s shared remainder is below a whole
    /// mint and the arm must run on a fresh 45s budget.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn cloak_ladder_route_fresh_budget_follows_the_configured_timeout() {
        let recorded = Arc::new(std::sync::Mutex::new(None));
        let cloak = Arc::new(DeadlineRecordingFetcher {
            recorded_remaining: recorded.clone(),
            html: solved_html(),
        });
        let ladder = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(cf_challenge_html()),
        });
        let mut r = renderer_with_cloak(cloak, vec![ladder]);
        r.cloak_recover_on_cf = true;
        r.tier_timeouts
            .insert(RendererKind::Cloak, Duration::from_secs(45));
        let _ = r
            .fetch_hinted(
                "https://glassdoor.com/x",
                &HashMap::new(),
                Some(true),
                None,
                None,
                false,
                true,
                crw_core::Deadline::from_request_ms(40_000),
            )
            .await;
        let remaining = recorded.lock().unwrap().expect("cloak arm must fire");
        assert!(
            remaining > Duration::from_secs(43),
            "a 40s remainder cannot fit a 45s mint: fresh budget expected \
             (recorded {remaining:?})"
        );
    }

    /// The breaker verdict is gated on the flag: with it OFF a residential body
    /// that is a CF challenge is still a RenderError and opens the ChromeProxy
    /// host breaker exactly as before (main's behaviour); with it ON the same
    /// body is SiteBlocked and the breaker stays closed, so the arm keeps
    /// uncovering the challenge for cloak. Low `min_calls` so a handful of
    /// fetches decides it.
    #[cfg(feature = "cloak")]
    #[tokio::test]
    async fn breaker_verdict_on_an_uncovered_challenge_follows_the_flag() {
        use crate::breaker::{BreakerConfig, BreakerRegistry};
        async fn run(flag: bool) -> bool {
            let cloak = Arc::new(MockFetcher {
                name: "cloak",
                behavior: MockBehavior::Ok(solved_html()),
            }) as Arc<dyn PageFetcher>;
            let mut r = renderer_with_egress_and_cloak(cf_challenge_html(), cloak);
            r.cloak_after_egress = flag;
            r.breakers = Arc::new(BreakerRegistry::new(BreakerConfig {
                window_size: 10,
                // Two, not four: a host with no residential win is held off the arm
                // after two walled results (`EXIT_FAILURES`), so the arm runs twice
                // and the breaker has to decide on those two calls.
                min_calls: 2,
                failure_rate_threshold: 0.5,
                base_cooldown: Duration::from_secs(60),
                max_cooldown: Duration::from_secs(60),
                max_probes: 1,
                half_open_success_rate: 1.0,
                eval_timeout: Duration::from_secs(1),
                ejection_reset_after_closed: Duration::from_secs(60),
                count_truncated_as_failure: false,
            }));
            for _ in 0..6 {
                let _ = r
                    .fetch(
                        "https://example.com/p",
                        &HashMap::new(),
                        Some(true),
                        None,
                        Some("auto"),
                        crw_core::Deadline::from_request_ms(6_000),
                    )
                    .await;
            }
            r.breakers
                .host_for("example.com", RendererKind::ChromeProxy)
                .await
                .is_open()
        }
        assert!(
            run(false).await,
            "flag off: an uncovered challenge is a RenderError and must open the \
             ChromeProxy host breaker (main's behaviour)"
        );
        assert!(
            !run(true).await,
            "flag on: the same body is SiteBlocked and must leave the breaker closed"
        );
    }

    // =====================================================================
    // Pure-function coverage: host_of, pick_ua, renderer_kind_for,
    // classify_renderer_error, tier_timeouts_from, credit_for,
    // stamp_http_decision, has_recovery_tier, is_fingerprint_vendor_wall,
    // is_origin_navigation_failure, is_soft_block_status,
    // renderer_can_screenshot, screenshot task-locals, is_html_like_content_type.
    // None of these need a browser, network, or sleep — every case below is
    // deterministic given the source they exercise.
    // =====================================================================

    use crw_extract::antibot::AntibotSignal;

    // -- host_of --------------------------------------------------------

    #[test]
    fn host_of_plain_https() {
        assert_eq!(host_of("https://example.com/path"), "example.com");
    }

    #[test]
    fn host_of_ignores_port() {
        assert_eq!(host_of("http://example.com:8080/x"), "example.com");
    }

    #[test]
    fn host_of_ignores_query_and_fragment() {
        assert_eq!(
            host_of("https://example.com/path?q=1&x=2#frag"),
            "example.com"
        );
    }

    #[test]
    fn host_of_lowercases_the_host() {
        // WHATWG URL parsing lowercases the host; this matters because host
        // preferences / breakers key on this string and must not fork state
        // for "Example.com" vs "example.com".
        assert_eq!(host_of("https://Example.COM/x"), "example.com");
    }

    #[test]
    fn host_of_strips_userinfo() {
        assert_eq!(host_of("https://user:pass@example.com/x"), "example.com");
    }

    #[test]
    fn host_of_works_for_non_http_schemes() {
        assert_eq!(host_of("ftp://example.com/x"), "example.com");
    }

    #[test]
    fn host_of_ipv4_literal() {
        assert_eq!(host_of("https://192.168.1.1:3000/"), "192.168.1.1");
    }

    #[test]
    fn host_of_ipv6_literal() {
        assert_eq!(host_of("https://[::1]:9222/"), "[::1]");
    }

    #[test]
    fn host_of_punycode_idn_host() {
        // A non-ASCII host is normalized to its punycode (xn--) form by the
        // URL parser; host_of must not panic or return the raw unicode.
        let host = host_of("https://xn--nxasmq6b.example/");
        assert_eq!(host, "xn--nxasmq6b.example");
    }

    #[test]
    fn host_of_unicode_host_gets_punycode_encoded() {
        let host = host_of("https://\u{4f8b}\u{3048}.test/");
        assert!(
            host.starts_with("xn--"),
            "unicode host must come back punycode-encoded, got {host:?}"
        );
    }

    #[test]
    fn host_of_malformed_url_returns_empty_string() {
        assert_eq!(host_of("not a url at all"), "");
    }

    #[test]
    fn host_of_empty_string_returns_empty_string() {
        assert_eq!(host_of(""), "");
    }

    #[test]
    fn host_of_scheme_relative_string_returns_empty_string() {
        // No scheme at all — `Url::parse` requires an absolute URL.
        assert_eq!(host_of("example.com/path"), "");
    }

    // -- pick_ua ----------------------------------------------------------

    #[test]
    fn pick_ua_disabled_stealth_always_returns_default() {
        let stealth = StealthConfig {
            enabled: false,
            ..StealthConfig::default()
        };
        for _ in 0..10 {
            assert_eq!(pick_ua("my-default-ua/1.0", &stealth), "my-default-ua/1.0");
        }
    }

    #[test]
    fn pick_ua_enabled_with_custom_pool_stays_within_pool() {
        let pool = vec!["ua-a".to_string(), "ua-b".to_string(), "ua-c".to_string()];
        let stealth = StealthConfig {
            enabled: true,
            user_agents: pool.clone(),
            ..StealthConfig::default()
        };
        for _ in 0..30 {
            let picked = pick_ua("default", &stealth);
            assert!(pool.contains(&picked), "{picked} not in configured pool");
        }
    }

    #[test]
    fn pick_ua_enabled_with_single_item_pool_is_deterministic() {
        let stealth = StealthConfig {
            enabled: true,
            user_agents: vec!["only-one".to_string()],
            ..StealthConfig::default()
        };
        assert_eq!(pick_ua("default", &stealth), "only-one");
    }

    #[test]
    fn pick_ua_enabled_with_empty_pool_falls_back_to_builtin() {
        let stealth = StealthConfig {
            enabled: true,
            user_agents: Vec::new(),
            ..StealthConfig::default()
        };
        for _ in 0..30 {
            let picked = pick_ua("default", &stealth);
            assert!(
                BUILTIN_UA_POOL.contains(&picked.as_str()),
                "{picked} not in BUILTIN_UA_POOL"
            );
        }
    }

    // -- renderer_kind_for --------------------------------------------------

    #[test]
    fn renderer_kind_for_http() {
        assert_eq!(renderer_kind_for("http"), Some(RendererKind::Http));
    }

    #[test]
    fn renderer_kind_for_http_only_fallback_maps_to_http() {
        assert_eq!(
            renderer_kind_for("http_only_fallback"),
            Some(RendererKind::Http)
        );
    }

    #[test]
    fn renderer_kind_for_lightpanda() {
        assert_eq!(
            renderer_kind_for("lightpanda"),
            Some(RendererKind::Lightpanda)
        );
    }

    #[test]
    fn renderer_kind_for_chrome() {
        assert_eq!(renderer_kind_for("chrome"), Some(RendererKind::Chrome));
    }

    #[test]
    fn renderer_kind_for_chrome_proxy() {
        assert_eq!(
            renderer_kind_for("chrome_proxy"),
            Some(RendererKind::ChromeProxy)
        );
    }

    #[test]
    fn renderer_kind_for_camoufox() {
        assert_eq!(renderer_kind_for("camoufox"), Some(RendererKind::Camoufox));
    }

    #[test]
    fn renderer_kind_for_cloak() {
        assert_eq!(renderer_kind_for("cloak"), Some(RendererKind::Cloak));
    }

    #[test]
    fn renderer_kind_for_playwright_is_untracked() {
        // Doc comment: playwright is treated as a JS renderer but is not
        // tracked in metrics/preferences.
        assert_eq!(renderer_kind_for("playwright"), None);
    }

    #[test]
    fn renderer_kind_for_unknown_name_is_none() {
        assert_eq!(renderer_kind_for("some_future_renderer"), None);
    }

    #[test]
    fn renderer_kind_for_empty_string_is_none() {
        assert_eq!(renderer_kind_for(""), None);
    }

    #[test]
    fn renderer_kind_for_is_case_sensitive() {
        assert_eq!(renderer_kind_for("Chrome"), None);
        assert_eq!(renderer_kind_for("CHROME"), None);
    }

    // -- classify_renderer_error --------------------------------------------

    #[test]
    fn classify_renderer_error_timeout() {
        assert_eq!(
            classify_renderer_error(&CrwError::Timeout(1000)),
            FailoverErrorKind::LightpandaTimeout
        );
    }

    #[test]
    fn classify_renderer_error_target_unreachable() {
        assert_eq!(
            classify_renderer_error(&CrwError::TargetUnreachable("dead".into())),
            FailoverErrorKind::NetworkError
        );
    }

    #[test]
    fn classify_renderer_error_http_error() {
        assert_eq!(
            classify_renderer_error(&CrwError::HttpError("connection reset".into())),
            FailoverErrorKind::NetworkError
        );
    }

    #[test]
    fn classify_renderer_error_renderer_error_is_lightpanda_crash() {
        assert_eq!(
            classify_renderer_error(&CrwError::RendererError("ws disconnected".into())),
            FailoverErrorKind::LightpandaCrash
        );
    }

    #[test]
    fn classify_renderer_error_invalid_request_is_other() {
        // `Other` does NOT count for promotion — an invalid request is our
        // caller's mistake, not a LightPanda-attributable failure.
        assert_eq!(
            classify_renderer_error(&CrwError::InvalidRequest("bad url".into())),
            FailoverErrorKind::Other
        );
    }

    #[test]
    fn classify_renderer_error_rate_limited_is_other() {
        assert_eq!(
            classify_renderer_error(&CrwError::RateLimited),
            FailoverErrorKind::Other
        );
    }

    #[test]
    fn classify_renderer_error_not_found_is_other() {
        assert_eq!(
            classify_renderer_error(&CrwError::NotFound("x".into())),
            FailoverErrorKind::Other
        );
    }

    // -- tier_timeouts_from ---------------------------------------------

    #[test]
    fn tier_timeouts_from_reflects_explicit_overrides() {
        let cfg = RendererConfig {
            http_timeout_ms: Some(1_111),
            lightpanda_timeout_ms: Some(2_222),
            chrome_timeout_ms: Some(3_333),
            chrome_proxy_timeout_ms: Some(4_444),
            camoufox_timeout_ms: Some(5_555),
            cloak_timeout_ms: Some(6_666),
            ..Default::default()
        };
        let m = tier_timeouts_from(&cfg);
        assert_eq!(m.len(), 6, "one entry per JS-ladder renderer tier");
        assert_eq!(m[&RendererKind::Http], Duration::from_millis(1_111));
        assert_eq!(m[&RendererKind::Lightpanda], Duration::from_millis(2_222));
        assert_eq!(m[&RendererKind::Chrome], Duration::from_millis(3_333));
        assert_eq!(m[&RendererKind::ChromeProxy], Duration::from_millis(4_444));
        assert_eq!(m[&RendererKind::Camoufox], Duration::from_millis(5_555));
        assert_eq!(m[&RendererKind::Cloak], Duration::from_millis(6_666));
    }

    #[test]
    fn tier_timeouts_from_default_config_matches_getters() {
        // Self-consistency check that doesn't hardcode the actual default
        // millisecond values (which live in crw-core and can change).
        let cfg = RendererConfig::default();
        let m = tier_timeouts_from(&cfg);
        assert_eq!(
            m[&RendererKind::Http],
            Duration::from_millis(cfg.http_timeout())
        );
        assert_eq!(
            m[&RendererKind::Lightpanda],
            Duration::from_millis(cfg.lightpanda_timeout())
        );
        assert_eq!(
            m[&RendererKind::Chrome],
            Duration::from_millis(cfg.chrome_timeout())
        );
        assert_eq!(
            m[&RendererKind::ChromeProxy],
            Duration::from_millis(cfg.chrome_proxy_timeout())
        );
        assert_eq!(
            m[&RendererKind::Camoufox],
            Duration::from_millis(cfg.camoufox_timeout())
        );
        assert_eq!(
            m[&RendererKind::Cloak],
            Duration::from_millis(cfg.cloak_timeout())
        );
    }

    #[test]
    fn tier_timeouts_from_contains_every_kind_exactly_once() {
        let cfg = RendererConfig::default();
        let m = tier_timeouts_from(&cfg);
        for kind in [
            RendererKind::Http,
            RendererKind::Lightpanda,
            RendererKind::Chrome,
            RendererKind::ChromeProxy,
            RendererKind::Camoufox,
            RendererKind::Cloak,
        ] {
            assert!(m.contains_key(&kind), "missing entry for {kind:?}");
        }
    }

    // -- credit_for -----------------------------------------------------

    #[test]
    fn credit_for_is_flat_one_for_every_kind() {
        // Flat 1-credit-per-page invariant: the SaaS bills exactly 1 credit
        // per scrape regardless of which tier served it.
        for kind in [
            RendererKind::Http,
            RendererKind::Lightpanda,
            RendererKind::Chrome,
            RendererKind::ChromeProxy,
            RendererKind::Camoufox,
            RendererKind::Cloak,
            RendererKind::ImpersonatedHttp,
        ] {
            assert_eq!(credit_for(kind), 1, "{kind:?} must cost exactly 1 credit");
        }
    }

    // -- stamp_http_decision ---------------------------------------------

    fn fr(status: u16, html: &str) -> FetchResult {
        FetchResult {
            cookie_consent: None,
            url: "https://example.com".to_string(),
            final_url: None,
            status_code: status,
            html: html.to_string(),
            content_type: Some("text/html".to_string()),
            raw_bytes: None,
            rendered_with: None,
            elapsed_ms: 0,
            warning: None,
            render_decision: None,
            credit_cost: 0,
            warnings: Vec::new(),
            truncated: false,
            budget_settled: false,
            deadline_exceeded: false,
            captured_responses: Vec::new(),
            network: Vec::new(),
            screenshot: None,
            block: None,
            residential_bytes: None,
            actions: None,
        }
    }

    #[test]
    fn stamp_http_decision_pinned_http_is_user_pinned() {
        let mut result = fr(200, "<html></html>");
        stamp_http_decision(&mut result, Some("http"));
        assert_eq!(result.credit_cost, 1);
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::UserPinned {
                renderer: RendererKind::Http
            })
        );
    }

    #[test]
    fn stamp_http_decision_no_requested_renderer_is_auto_default() {
        let mut result = fr(200, "<html></html>");
        stamp_http_decision(&mut result, None);
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::AutoDefault {
                chosen: RendererKind::Http
            })
        );
    }

    #[test]
    fn stamp_http_decision_pinned_to_a_different_renderer_is_still_auto_default() {
        // Only an explicit `"http"` pin counts as UserPinned here — the HTTP
        // tier serving a request that pinned "chrome" (e.g. chrome unavailable)
        // is not the user's choice, so it must not be mislabeled as one.
        let mut result = fr(200, "<html></html>");
        stamp_http_decision(&mut result, Some("chrome"));
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::AutoDefault {
                chosen: RendererKind::Http
            })
        );
    }

    #[test]
    fn stamp_http_decision_is_idempotent_when_already_set() {
        let mut result = fr(200, "<html></html>");
        result.render_decision = Some(RenderDecision::UserPinned {
            renderer: RendererKind::Chrome,
        });
        result.credit_cost = 42;
        stamp_http_decision(&mut result, Some("http"));
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::UserPinned {
                renderer: RendererKind::Chrome
            }),
            "must not overwrite a decision a caller already stamped"
        );
        assert_eq!(result.credit_cost, 42, "must not touch credit_cost either");
    }

    // -- has_recovery_tier ------------------------------------------------

    fn named_mock(name: &'static str) -> Arc<dyn PageFetcher> {
        Arc::new(MockFetcher {
            name,
            behavior: MockBehavior::Ok(String::new()),
        })
    }

    #[test]
    fn has_recovery_tier_true_when_chrome_proxy_constructed() {
        let cfg = RendererConfig::default();
        assert!(has_recovery_tier(
            &cfg,
            &[named_mock("chrome_proxy")],
            false,
            false
        ));
    }

    #[test]
    fn has_recovery_tier_true_when_camoufox_included_in_auto() {
        let cfg = RendererConfig {
            camoufox: Some(crw_core::config::CamoufoxEndpoint {
                base_url: "http://127.0.0.1:9377".into(),
                api_key: String::new(),
                include_in_auto: true,
            }),
            ..Default::default()
        };
        assert!(has_recovery_tier(
            &cfg,
            &[named_mock("camoufox")],
            false,
            false
        ));
    }

    #[test]
    fn has_recovery_tier_false_when_camoufox_excluded_from_auto() {
        // A camoufox tier configured for pinned-only use (include_in_auto =
        // false) must NOT count as a recovery tier for the auto ladder.
        let cfg = RendererConfig {
            camoufox: Some(crw_core::config::CamoufoxEndpoint {
                base_url: "http://127.0.0.1:9377".into(),
                api_key: String::new(),
                include_in_auto: false,
            }),
            ..Default::default()
        };
        assert!(!has_recovery_tier(
            &cfg,
            &[named_mock("camoufox")],
            false,
            false
        ));
    }

    #[test]
    fn has_recovery_tier_true_via_cloak_arm_alone() {
        let cfg = RendererConfig::default();
        assert!(has_recovery_tier(&cfg, &[], true, false));
    }

    #[test]
    fn has_recovery_tier_true_via_http_fallback_proxy_alone() {
        let cfg = RendererConfig::default();
        assert!(has_recovery_tier(&cfg, &[], false, true));
    }

    #[test]
    fn has_recovery_tier_false_when_nothing_available() {
        let cfg = RendererConfig::default();
        assert!(!has_recovery_tier(&cfg, &[], false, false));
    }

    #[test]
    fn has_recovery_tier_chrome_alone_does_not_count() {
        // Plain "chrome" is the primary ladder tier, not a recovery arm — it
        // egresses direct and cannot clear an IP-reputation block on its own.
        let cfg = RendererConfig::default();
        assert!(!has_recovery_tier(
            &cfg,
            &[named_mock("chrome")],
            false,
            false
        ));
    }

    // -- is_fingerprint_vendor_wall -----------------------------------------

    #[test]
    fn vendor_wall_cf_challenge_flag_alone_is_true() {
        assert!(is_fingerprint_vendor_wall(true, None, AntibotSignal::None));
    }

    #[test]
    fn vendor_wall_datadome_vendor_block_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            Some("datadome"),
            AntibotSignal::None
        ));
    }

    #[test]
    fn vendor_wall_perimeterx_vendor_block_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            Some("perimeterx"),
            AntibotSignal::None
        ));
    }

    #[test]
    fn vendor_wall_kasada_vendor_block_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            Some("kasada"),
            AntibotSignal::None
        ));
    }

    #[test]
    fn vendor_wall_akamai_vendor_block_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            Some("akamai"),
            AntibotSignal::None
        ));
    }

    #[test]
    fn vendor_wall_imperva_vendor_block_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            Some("imperva"),
            AntibotSignal::None
        ));
    }

    #[test]
    fn vendor_wall_cloudflare_vendor_block_string_is_deliberately_excluded() {
        // Cloudflare is matched via the `cf_challenge` flag, not the
        // `vendor_block` string — otherwise a CF error-1020 IP block (which a
        // residential egress CAN recover) would be wrongly suppressed.
        assert!(!is_fingerprint_vendor_wall(
            false,
            Some("cloudflare"),
            AntibotSignal::None
        ));
    }

    #[test]
    fn vendor_wall_sucuri_vendor_block_is_not_a_wall() {
        assert!(!is_fingerprint_vendor_wall(
            false,
            Some("sucuri"),
            AntibotSignal::None
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_cloudflare_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::Cloudflare
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_datadome_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::Datadome
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_perimeterx_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::PerimeterX
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_akamai_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::Akamai
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_imperva_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::Imperva
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_kasada_is_true() {
        assert!(is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::Kasada
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_sucuri_is_not_a_wall() {
        // Sucuri / NetworkSecurity / GenericBlock / RateLimited /
        // StructuralFailure are IP-reputation-style blocks a residential
        // egress DOES recover, so they must stay out.
        assert!(!is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::Sucuri
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_network_security_is_not_a_wall() {
        assert!(!is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::NetworkSecurity
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_rate_limited_is_not_a_wall() {
        assert!(!is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::RateLimited
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_generic_block_is_not_a_wall() {
        assert!(!is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::GenericBlock
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_structural_failure_is_not_a_wall() {
        assert!(!is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::StructuralFailure
        ));
    }

    #[test]
    fn vendor_wall_antibot_signal_vercel_is_not_a_wall() {
        assert!(!is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::Vercel
        ));
    }

    #[test]
    fn vendor_wall_all_clear_is_false() {
        assert!(!is_fingerprint_vendor_wall(
            false,
            None,
            AntibotSignal::None
        ));
    }

    // -- is_origin_navigation_failure ---------------------------------------

    #[test]
    fn origin_nav_failure_target_unreachable_is_true() {
        assert!(is_origin_navigation_failure(&CrwError::TargetUnreachable(
            "dead".into()
        )));
    }

    #[test]
    fn origin_nav_failure_renderer_error_navigation_failed_is_true() {
        assert!(is_origin_navigation_failure(&CrwError::RendererError(
            "Navigation failed: net::ERR_CONNECTION_RESET".into()
        )));
    }

    #[test]
    fn origin_nav_failure_renderer_error_net_err_is_case_insensitive() {
        assert!(is_origin_navigation_failure(&CrwError::RendererError(
            "NET::ERR_NAME_NOT_RESOLVED".into()
        )));
    }

    #[test]
    fn origin_nav_failure_renderer_error_outbound_check_unavailable_is_true() {
        assert!(is_origin_navigation_failure(&CrwError::RendererError(
            "Outbound destination check unavailable: DNS timeout".into()
        )));
    }

    #[test]
    fn origin_nav_failure_renderer_error_unrelated_message_is_false() {
        // An internal fault (pool exhausted) must NOT be attributed to the
        // origin — doing so would blame the caller for our own outage.
        assert!(!is_origin_navigation_failure(&CrwError::RendererError(
            "CDP pool exhausted, no browser slots available".into()
        )));
    }

    #[test]
    fn origin_nav_failure_timeout_is_true() {
        // A JS-tier timeout is "absence of evidence, not evidence against" the
        // HTTP tier's already-verified TargetUnreachable finding.
        assert!(is_origin_navigation_failure(&CrwError::Timeout(5_000)));
    }

    #[test]
    fn origin_nav_failure_http_error_is_false() {
        assert!(!is_origin_navigation_failure(&CrwError::HttpError(
            "connection reset".into()
        )));
    }

    #[test]
    fn origin_nav_failure_unrelated_variant_is_false() {
        assert!(!is_origin_navigation_failure(&CrwError::RateLimited));
    }

    // -- is_soft_block_status -----------------------------------------------

    #[test]
    fn soft_block_status_covers_every_documented_code() {
        for code in [401, 403, 404, 405, 406, 410, 412, 429, 451, 500, 503] {
            assert!(is_soft_block_status(code), "{code} should be soft-block");
        }
    }

    // -- soft_block_warrants_js ---------------------------------------------

    const HYDRATABLE_404: &str =
        r#"<html><body><div id="root"></div><script src="/_next/app.js"></script></body></html>"#;
    const INERT_404: &str = "<html><body>status 404</body></html>";

    #[test]
    fn body_gated_statuses_escalate_only_when_the_body_can_hydrate() {
        for code in [404, 410, 500] {
            assert!(
                soft_block_warrants_js(code, HYDRATABLE_404),
                "{code} with a script bundle is the case the ladder exists for"
            );
            assert!(
                !soft_block_warrants_js(code, INERT_404),
                "{code} with nothing to hydrate must not spend the ladder"
            );
        }
    }

    #[test]
    fn other_soft_blocks_escalate_regardless_of_body() {
        // These can hide a real page behind a wall the browser clears, so the
        // body says nothing about whether the ladder is worth it.
        for code in [401, 403, 405, 406, 409, 412, 429, 451, 503] {
            assert!(
                soft_block_warrants_js(code, INERT_404),
                "{code} must keep escalating on an inert body"
            );
            assert!(status_is_wall(code), "{code} is a wall status");
        }
        // Body-reason codes and non-soft codes are not walls.
        for code in [200, 404, 410, 500, 502] {
            assert!(!status_is_wall(code), "{code} is not a wall status");
        }
    }

    #[test]
    fn non_soft_block_statuses_never_escalate_through_this_gate() {
        for code in [200, 301, 400, 402, 502] {
            assert!(!soft_block_warrants_js(code, HYDRATABLE_404));
        }
    }

    #[test]
    fn soft_block_status_excludes_success_redirect_and_neighboring_codes() {
        for code in [
            200, 201, 204, 301, 302, 304, 400, 402, 407, 408, 411, 413, 420, 428, 430, 450, 452,
            499, 501, 502, 504, 520, 599,
        ] {
            assert!(
                !is_soft_block_status(code),
                "{code} must not be treated as soft-block"
            );
        }
    }

    // -- renderer_can_screenshot ---------------------------------------------

    #[test]
    fn can_screenshot_allowlist_true() {
        for name in ["chrome", "chrome_proxy", "playwright"] {
            assert!(renderer_can_screenshot(name), "{name} should capture");
        }
    }

    #[test]
    fn can_screenshot_allowlist_false() {
        for name in ["lightpanda", "camoufox", "cloak", "http", "unknown", ""] {
            assert!(!renderer_can_screenshot(name), "{name} should not capture");
        }
    }

    #[test]
    fn can_screenshot_is_case_sensitive() {
        assert!(!renderer_can_screenshot("Chrome"));
    }

    // -- screenshot task-locals ------------------------------------------

    #[test]
    fn screenshot_state_defaults_to_absent_outside_any_scope() {
        assert!(!screenshot_requested());
        assert!(current_screenshot_req().is_none());
    }

    #[tokio::test]
    async fn screenshot_state_true_inside_a_some_scope() {
        REQUEST_SCREENSHOT
            .scope(
                Some(ScreenshotReq {
                    full_page: true,
                    ..Default::default()
                }),
                async {
                    assert!(screenshot_requested());
                    let req = current_screenshot_req().expect("expected Some");
                    assert!(req.full_page);
                },
            )
            .await;
    }

    #[tokio::test]
    async fn screenshot_state_full_page_false_is_preserved() {
        REQUEST_SCREENSHOT
            .scope(Some(ScreenshotReq::default()), async {
                let req = current_screenshot_req().expect("expected Some");
                assert!(!req.full_page);
            })
            .await;
    }

    #[tokio::test]
    async fn screenshot_state_carries_selector_format_and_quality() {
        let req = ScreenshotReq {
            selector: Some(Arc::from("#readme")),
            format: crw_core::types::ScreenshotFormat::Webp,
            quality: Some(60),
            ..Default::default()
        };
        REQUEST_SCREENSHOT
            .scope(Some(req), async {
                let req = current_screenshot_req().expect("expected Some");
                assert_eq!(req.selector.as_deref(), Some("#readme"));
                assert_eq!(req.format, crw_core::types::ScreenshotFormat::Webp);
                assert_eq!(req.quality, Some(60));
                assert!(!req.full_page);
            })
            .await;
    }

    #[tokio::test]
    async fn screenshot_state_false_inside_an_explicit_none_scope() {
        REQUEST_SCREENSHOT
            .scope(None, async {
                assert!(!screenshot_requested());
                assert!(current_screenshot_req().is_none());
            })
            .await;
    }

    // -- is_html_like_content_type: additional edge cases --------------------

    #[test]
    fn html_like_uppercase_is_normalized() {
        assert!(is_html_like_content_type(Some("TEXT/HTML")));
    }

    #[test]
    fn html_like_surrounding_whitespace_is_trimmed() {
        assert!(is_html_like_content_type(Some("  text/html  ")));
    }

    #[test]
    fn html_like_xml_variants_are_eligible() {
        assert!(is_html_like_content_type(Some("application/xml")));
        assert!(is_html_like_content_type(Some("text/xml")));
    }

    #[test]
    fn html_like_rss_and_json_ld_are_not_eligible() {
        assert!(!is_html_like_content_type(Some("application/rss+xml")));
        assert!(!is_html_like_content_type(Some("application/ld+json")));
    }

    #[test]
    fn html_like_content_type_with_charset_param_is_rejected() {
        // BUG: a real server almost always appends `; charset=...` to
        // `text/html`, and this function only matches the type EXACTLY —
        // so a legitimate HTML response with a charset parameter is
        // classified as "cannot be improved by a browser" and never gets a
        // chance to escalate on an empty-2xx anti-bot shell. Asserting
        // current behavior per the task rules (production code left
        // untouched); reported in the summary.
        assert!(!is_html_like_content_type(Some("text/html; charset=utf-8")));
        assert!(!is_html_like_content_type(Some("text/html;charset=UTF-8")));
    }

    // =====================================================================
    // classify_js_attempt: deterministic single-attempt classification.
    // Every expected field below was traced through `crw_extract::antibot::
    // classify` by hand (see PR discussion / RULES.md) rather than guessed,
    // since that classifier also feeds `hard_block`/`acceptable` here.
    // =====================================================================

    #[test]
    fn classify_js_attempt_accepts_rich_200_html() {
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(200, &rich_html("PAGE-")));
        assert!(class.acceptable);
        assert!(!class.hard_block);
        assert!(!class.is_status_blocked);
        assert!(!class.unrecoverable_wall);
        assert_eq!(class.antibot.signal, AntibotSignal::None);
    }

    #[test]
    fn classify_js_attempt_403_is_hard_block_via_generic_antibot_signal() {
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(403, &rich_html("PAGE-")));
        assert!(class.is_status_blocked);
        assert!(class.hard_block);
        assert!(!class.acceptable);
        assert!(class.antibot_blocked);
        assert_eq!(class.antibot.signal, AntibotSignal::GenericBlock);
        assert!(
            !class.unrecoverable_wall,
            "a generic 403 block is IP-reputation-shaped, not a fingerprint wall"
        );
    }

    #[test]
    fn classify_js_attempt_404_is_status_blocked_but_not_hard_block() {
        // 404 sits in the soft-block/`is_status_blocked` set but NOT in the
        // narrower `hard_block` status subset (401|403|429|503) — the two
        // sets deliberately diverge, and plain content with a 404 doesn't
        // trip the antibot classifier either. It is a missing page, so the
        // attempt is the answer.
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(404, &rich_html("PAGE-")));
        assert!(class.is_status_blocked);
        assert!(!class.hard_block);
        assert!(class.acceptable);
        assert_eq!(class.antibot.signal, AntibotSignal::None);

        // A block page served with a 404 is not one.
        let wall = r.classify_js_attempt(&fr(
            404,
            "<html><body><script src=\"https://captcha-delivery.com/c.js\"></script></body></html>",
        ));
        assert!(!wall.acceptable);
    }

    #[test]
    fn classify_js_attempt_429_is_deterministically_rate_limited() {
        // `crw_extract::antibot::classify` special-cases HTTP 429 with an
        // unconditional early return, independent of body content.
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(429, &rich_html("PAGE-")));
        assert!(class.is_status_blocked);
        assert!(class.hard_block);
        assert!(!class.acceptable);
        assert_eq!(class.antibot.signal, AntibotSignal::RateLimited);
        assert!(!class.unrecoverable_wall);
    }

    #[test]
    fn classify_js_attempt_521_is_hard_block_and_unrecoverable_wall() {
        // `classify` special-cases HTTP 521 as Cloudflare unconditionally.
        // 521 is in the hard_block 520..=530 range but NOT in the
        // `is_status_blocked` set, and a Cloudflare antibot signal makes it
        // an unrecoverable fingerprint wall regardless of body content.
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(521, &rich_html("PAGE-")));
        assert!(!class.is_status_blocked);
        assert!(class.hard_block);
        assert!(!class.acceptable);
        assert_eq!(class.antibot.signal, AntibotSignal::Cloudflare);
        assert!(class.unrecoverable_wall);
    }

    #[test]
    fn classify_js_attempt_generic_bot_wall_phrase_is_hard_block_not_unrecoverable() {
        let html = format!(
            "<html><body><p>Access Denied. You don't have permission to access \
             this resource on this server.{}</p></body></html>",
            "x".repeat(50)
        );
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(200, &html));
        assert!(class.is_bot_wall);
        assert!(class.hard_block);
        assert!(!class.acceptable);
        assert!(!class.is_status_blocked);
        assert!(
            !class.unrecoverable_wall,
            "a generic bot-wall phrase is exactly the class a residential egress recovers"
        );
    }

    #[test]
    fn classify_js_attempt_nextjs_error_boundary_is_hard_block_via_structural_signal() {
        // Non-obvious: `failed_render` alone does not drive `hard_block` — it
        // is the antibot structural-integrity check (no <p>/<article>/... tag
        // in a small page) that flags this shell and makes it a hard block.
        let bad_html = format!(
            "<html><body><div id=\"__next-error-0\">{}</div></body></html>",
            "x".repeat(200)
        );
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(200, &bad_html));
        assert_eq!(
            class.failed_render,
            Some(detector::FailedRenderReason::NextJsClientError)
        );
        assert!(!class.acceptable);
        assert!(class.hard_block);
        assert_eq!(class.antibot.signal, AntibotSignal::StructuralFailure);
        assert!(!class.unrecoverable_wall);
    }

    // =====================================================================
    // FallbackRenderer misc surface: js_capable, supports_screenshot,
    // check_health, proxy plumbing, shutdown, Debug.
    // =====================================================================

    #[test]
    fn js_capable_false_with_no_renderers_and_no_auto_egress() {
        let cfg = base_cfg(RendererMode::None);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(!r.js_capable());
    }

    #[test]
    fn js_capable_true_with_a_js_renderer() {
        let r = make_renderer_with_mocks(vec![named_mock("chrome")]);
        assert!(r.js_capable());
    }

    #[test]
    fn js_capable_true_via_auto_egress_escalation_alone() {
        let mut r = make_renderer_with_mocks(vec![]);
        r.auto_egress_escalation = true;
        assert!(r.js_capable());
    }

    #[test]
    fn supports_screenshot_true_for_chrome() {
        let r = make_renderer_with_mocks(vec![named_mock("chrome")]);
        assert!(r.supports_screenshot());
    }

    #[test]
    fn supports_screenshot_true_for_chrome_proxy() {
        let r = make_renderer_with_mocks(vec![named_mock("chrome_proxy")]);
        assert!(r.supports_screenshot());
    }

    #[test]
    fn supports_screenshot_false_for_lightpanda_only() {
        let r = make_renderer_with_mocks(vec![named_mock("lightpanda")]);
        assert!(!r.supports_screenshot());
    }

    #[tokio::test]
    async fn check_health_reports_http_and_every_js_renderer() {
        let r = make_renderer_with_mocks(vec![named_mock("chrome"), named_mock("lightpanda")]);
        let health = r.check_health().await;
        assert_eq!(health.len(), 3);
        assert_eq!(health.get("http"), Some(&true));
        assert_eq!(health.get("chrome"), Some(&true));
        assert_eq!(health.get("lightpanda"), Some(&true));
    }

    #[test]
    fn pick_proxy_none_without_a_rotator() {
        let cfg = base_cfg(RendererMode::None);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(r.pick_proxy(Some("example.com")).is_none());
        assert!(r.pick_proxy_for_url("https://example.com/x").is_none());
    }

    #[test]
    fn pick_proxy_some_with_a_configured_rotator() {
        let cfg = base_cfg(RendererMode::None);
        let rotator = crw_core::ProxyRotator::build(
            &[],
            Some("http://proxy.example:8080"),
            crw_core::ProxyRotation::StickyPerHost,
        )
        .unwrap()
        .unwrap();
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .unwrap()
            .with_proxy_rotator(Some(Arc::new(rotator)))
            .unwrap();
        assert!(r.pick_proxy(Some("example.com")).is_some());
        assert!(r.pick_proxy_for_url("https://example.com/x").is_some());
    }

    #[tokio::test]
    async fn shutdown_chrome_pool_is_a_safe_noop_without_pools() {
        let r = make_renderer_with_mocks(vec![named_mock("chrome")]);
        // Must return promptly and not panic even though no real pool exists.
        r.shutdown_chrome_pool(Duration::from_millis(10)).await;
    }

    #[test]
    fn with_host_limits_builder_chains_without_panicking() {
        let cfg = base_cfg(RendererMode::None);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default())
            .unwrap()
            .with_host_limits(2.5, 3, 1);
        assert!(!r.js_capable());
    }

    #[test]
    fn debug_fmt_lists_configured_renderer_names() {
        let r = make_renderer_with_mocks(vec![named_mock("chrome"), named_mock("lightpanda")]);
        let debug = format!("{r:?}");
        assert!(debug.contains("chrome"));
        assert!(debug.contains("lightpanda"));
        assert!(debug.contains("http"));
    }

    // =====================================================================
    // 429 status: must fall through the ladder rather than hard-failing.
    // =====================================================================

    #[tokio::test]
    async fn js_tier_429_with_no_next_tier_falls_through_instead_of_erroring() {
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::OkStatus(429, rich_html("RATE-LIMITED-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                None,
                tdl(),
            )
            .await
            .expect("a 429 with content must fall through, not error");
        let warning = result
            .warning
            .expect("expected a warning explaining the 429");
        assert!(
            warning.contains("chrome") && warning.contains("429"),
            "warning should name renderer + status: {warning}"
        );
    }

    #[tokio::test]
    async fn js_tier_escalates_on_429_status() {
        let lp = Arc::new(MockFetcher {
            name: "lightpanda",
            behavior: MockBehavior::OkStatus(429, rich_html("RATE-LIMITED-")),
        }) as Arc<dyn PageFetcher>;
        let chrome = Arc::new(MockFetcher {
            name: "chrome",
            behavior: MockBehavior::Ok(rich_html("CHROME-")),
        }) as Arc<dyn PageFetcher>;
        let r = make_renderer_with_mocks(vec![lp, chrome]);

        let result = r
            .fetch(
                "https://example.com",
                &HashMap::new(),
                Some(true),
                None,
                Some("auto"),
                tdl(),
            )
            .await
            .unwrap();
        assert!(
            result.html.contains("CHROME-"),
            "expected chrome output after lightpanda 429"
        );
        assert_eq!(result.status_code, 200);
    }

    // =====================================================================
    // html_body_text_len: additional boundary / malformed-input coverage.
    // =====================================================================

    #[test]
    fn body_text_len_counts_unicode_chars_and_collapses_whitespace() {
        let html = "<html><body><p>h\u{e9}llo w\u{f6}rld \u{1f389}\u{1f389}</p></body></html>";
        assert_eq!(html_body_text_len(html), 14);
    }

    #[test]
    fn body_text_len_handles_very_long_input_without_panicking() {
        let html = format!("<html><body>{}</body></html>", "a".repeat(100_000));
        assert_eq!(html_body_text_len(&html), 100_000);
    }

    #[test]
    fn body_text_len_ignores_nesting_depth() {
        let html = format!(
            "<html><body>{}text{}</body></html>",
            "<div>".repeat(500),
            "</div>".repeat(500)
        );
        assert_eq!(html_body_text_len(&html), 4);
    }

    #[test]
    fn body_text_len_stops_at_an_unterminated_tag() {
        // A tag opened but never closed (truncated response) must not panic;
        // everything from the stray `<` onward is silently dropped as "in tag".
        let html = "<html><body>hello world<sp";
        assert_eq!(html_body_text_len(html), 11);
    }

    // =====================================================================
    // Second pass: remaining status-code enumeration, real vendor-block
    // fixtures reused from the escalation tests above, and a few more
    // pure-function boundaries.
    // =====================================================================

    #[test]
    fn classify_js_attempt_401_is_hard_block_like_403() {
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(401, &rich_html("PAGE-")));
        assert!(class.is_status_blocked);
        assert!(class.hard_block);
        assert!(!class.acceptable);
    }

    #[test]
    fn classify_js_attempt_soft_block_codes_outside_hard_block_subset() {
        // 404/405/406/410/412/451/500 are soft-block (`is_status_blocked`) but
        // NOT in the narrower hard_block subset (401|403|429|503|520-530), and
        // plain content at these codes doesn't trip the antibot classifier
        // either — the two escalation signals genuinely diverge here. A 404
        // or 410 is a missing page, which is the answer (`is_missing_page`).
        let r = make_renderer_with_mocks(vec![]);
        for code in [404u16, 405, 406, 410, 412, 451, 500] {
            let class = r.classify_js_attempt(&fr(code, &rich_html("PAGE-")));
            assert!(class.is_status_blocked, "{code} should be status-blocked");
            assert!(!class.hard_block, "{code} should not be hard_block");
            assert_eq!(
                class.acceptable,
                matches!(code, 404 | 410),
                "{code}: only a missing page is acceptable"
            );
            assert_eq!(
                class.antibot.signal,
                AntibotSignal::None,
                "{code} with plain content should not trip antibot"
            );
        }
    }

    #[test]
    fn classify_js_attempt_empty_body_is_placeholder_and_hard_block() {
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(200, "<html><body></body></html>"));
        assert!(class.is_placeholder);
        assert!(!class.acceptable);
        assert!(
            class.hard_block,
            "near-empty 200 content trips antibot's StructuralFailure near-empty rule"
        );
        assert_eq!(class.antibot.signal, AntibotSignal::StructuralFailure);
    }

    #[test]
    fn classify_js_attempt_loading_marker_is_placeholder() {
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(200, "<html><body>Loading...</body></html>"));
        assert!(class.is_placeholder);
        assert!(!class.acceptable);
    }

    #[test]
    fn classify_js_attempt_text_len_matches_html_body_text_len() {
        let html = rich_html("PAGE-");
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(200, &html));
        assert_eq!(class.text_len, html_body_text_len(&html));
        assert_eq!(class.text_len, "PAGE-".len() + 200);
    }

    #[test]
    fn classify_js_attempt_perimeterx_text_only_wall_is_unrecoverable() {
        // Reuses the exact fixture proven in
        // `chrome_proxy_suppressed_on_antibot_only_vendor_wall`: no
        // `window._pxAppId` SDK marker, so the lighter `looks_like_vendor_block`
        // detector misses it entirely — only `antibot::classify`'s text-based
        // TIER2 pattern catches it, and it must be treated as an unrecoverable
        // fingerprint wall (needs the stealth tier, not residential egress).
        let px = format!(
            "<html><body><h1>Access to This Page Has Been Blocked</h1>{}</body></html>",
            "x".repeat(200)
        );
        let r = make_renderer_with_mocks(vec![]);
        let class = r.classify_js_attempt(&fr(403, &px));
        assert!(class.vendor_block.is_none());
        assert_eq!(class.antibot.signal, AntibotSignal::PerimeterX);
        assert!(class.antibot_blocked);
        assert!(class.hard_block);
        assert!(class.unrecoverable_wall);
    }

    // -- host_of: a few more boundary shapes ---------------------------------

    #[test]
    fn host_of_double_slash_path_does_not_confuse_host() {
        assert_eq!(host_of("https://example.com//a//b"), "example.com");
    }

    #[test]
    fn host_of_whitespace_only_string_returns_empty() {
        assert_eq!(host_of("   "), "");
    }

    #[test]
    fn host_of_unaffected_by_a_very_long_path() {
        let url = format!("https://example.com/{}", "a".repeat(5_000));
        assert_eq!(host_of(&url), "example.com");
    }

    // -- is_origin_navigation_failure: casing ---------------------------------

    #[test]
    fn origin_nav_failure_navigation_failed_is_case_insensitive() {
        assert!(is_origin_navigation_failure(&CrwError::RendererError(
            "NAVIGATION FAILED: could not reach host".into()
        )));
    }

    #[test]
    fn origin_nav_failure_net_err_substring_mid_sentence_matches() {
        assert!(is_origin_navigation_failure(&CrwError::RendererError(
            "chrome reported net::ERR_NAME_NOT_RESOLVED while loading".into()
        )));
    }

    // -- is_html_like_content_type: casing ------------------------------------

    #[test]
    fn html_like_uppercase_xml_variants() {
        assert!(is_html_like_content_type(Some("TEXT/XML")));
        assert!(is_html_like_content_type(Some("Application/XHTML+XML")));
    }

    #[test]
    fn html_like_multipart_form_data_is_not_eligible() {
        assert!(!is_html_like_content_type(Some("multipart/form-data")));
    }

    // -- tier_timeouts_from: partial override --------------------------------

    #[test]
    fn tier_timeouts_from_partial_override_leaves_rest_on_page_timeout() {
        let cfg = RendererConfig {
            chrome_timeout_ms: Some(9_999),
            ..Default::default()
        };
        let m = tier_timeouts_from(&cfg);
        assert_eq!(m[&RendererKind::Chrome], Duration::from_millis(9_999));
        // Unset timeouts fall back to page_timeout_ms (http/lightpanda) or
        // their own documented default (chrome_proxy = chrome + 15s).
        assert_eq!(
            m[&RendererKind::Http],
            Duration::from_millis(cfg.page_timeout_ms)
        );
        assert_eq!(
            m[&RendererKind::Lightpanda],
            Duration::from_millis(cfg.page_timeout_ms)
        );
        assert_eq!(
            m[&RendererKind::ChromeProxy],
            Duration::from_millis(cfg.chrome_proxy_timeout())
        );
    }

    // -- stamp_http_decision: case sensitivity --------------------------------

    #[test]
    fn stamp_http_decision_pin_match_is_case_sensitive() {
        let mut result = fr(200, "<html></html>");
        stamp_http_decision(&mut result, Some("HTTP"));
        assert_eq!(
            result.render_decision,
            Some(RenderDecision::AutoDefault {
                chosen: RendererKind::Http
            }),
            "\"HTTP\" must not match the lowercase \"http\" pin"
        );
    }

    // -- has_recovery_tier: order independence --------------------------------

    #[test]
    fn has_recovery_tier_finds_chrome_proxy_regardless_of_position() {
        let cfg = RendererConfig::default();
        let renderers = [
            named_mock("lightpanda"),
            named_mock("chrome"),
            named_mock("chrome_proxy"),
        ];
        assert!(has_recovery_tier(&cfg, &renderers, false, false));
    }

    // -- FallbackRenderer misc: a few more ------------------------------------

    #[test]
    fn supports_screenshot_false_with_no_js_renderers() {
        let cfg = base_cfg(RendererMode::None);
        let r = FallbackRenderer::new(&cfg, "crw-test", None, &StealthConfig::default()).unwrap();
        assert!(!r.supports_screenshot());
    }

    #[test]
    fn js_renderer_names_preserves_construction_order() {
        let r = make_renderer_with_mocks(vec![
            named_mock("lightpanda"),
            named_mock("chrome"),
            named_mock("chrome_proxy"),
        ]);
        assert_eq!(
            r.js_renderer_names(),
            vec!["lightpanda", "chrome", "chrome_proxy"]
        );
    }

    #[tokio::test]
    async fn check_health_with_zero_js_renderers_still_reports_http() {
        let r = make_renderer_with_mocks(vec![]);
        let health = r.check_health().await;
        assert_eq!(health.len(), 1);
        assert_eq!(health.get("http"), Some(&true));
    }

    // ---- renderAttempts: the per-scrape attempt record ----

    use crw_core::types::RenderAttempt;

    /// Run the JS ladder inside a recorder scope, then decide `served` the way
    /// `scrape_url` does. The `Err` case returns the unfinished snapshot.
    async fn js_attempts(r: &FallbackRenderer) -> (CrwResult<FetchResult>, Vec<RenderAttempt>) {
        let rec = attempts::AttemptRecorder::new();
        let out = attempts::REQUEST_RENDER_ATTEMPTS
            .scope(
                rec.clone(),
                r.fetch_with_js(
                    "https://example.com",
                    &HashMap::new(),
                    None,
                    None,
                    false,
                    true,
                    crw_core::Deadline::from_request_ms(30_000),
                ),
            )
            .await;
        let list = match &out {
            Ok(res) => rec.finish(res.rendered_with.as_deref()),
            Err(_) => rec.snapshot(),
        };
        (out, list)
    }

    fn summary(list: &[RenderAttempt]) -> Vec<(String, AttemptResult, Option<String>, bool)> {
        list.iter()
            .map(|a| (a.tier.clone(), a.result, a.reason.clone(), a.served))
            .collect()
    }

    fn mock(name: &'static str, behavior: MockBehavior) -> Arc<dyn PageFetcher> {
        Arc::new(MockFetcher { name, behavior })
    }

    // The existing classifier flags this near-empty body as `antibot_blocked`
    // (not `is_placeholder`), so both the serial loop and the hedge reject it
    // as `antibotBlock`. The recorded reason is that verdict, unchanged.
    const THIN: &str = "<html><body><p>Loading</p></body></html>";

    #[tokio::test]
    async fn attempts_lightpanda_thin_then_chrome_serves() {
        let r = make_renderer_with_mocks(vec![
            mock("lightpanda", MockBehavior::Ok(THIN.into())),
            mock("chrome", MockBehavior::Ok(rich_html("CH-"))),
        ]);
        let (out, list) = js_attempts(&r).await;
        assert!(out.unwrap().html.contains("CH-"));
        assert_eq!(
            summary(&list),
            vec![
                (
                    "lightpanda".into(),
                    AttemptResult::Rejected,
                    Some("antibotBlock".into()),
                    false
                ),
                ("chrome".into(), AttemptResult::Accepted, None, true),
            ]
        );
        assert_eq!(list[0].status, Some(200));
        assert!(list[0].text_len.is_some());
        assert!(list.iter().all(|a| a.round == 1));
    }

    #[tokio::test]
    async fn attempts_lightpanda_error_carries_its_navigation_code() {
        let r = make_renderer_with_mocks(vec![
            mock(
                "lightpanda",
                MockBehavior::Err("Navigation failed: SslConnectError".into()),
            ),
            mock("chrome", MockBehavior::Ok(rich_html("CH-"))),
        ]);
        let (_, list) = js_attempts(&r).await;
        assert_eq!(list[0].tier, "lightpanda");
        assert_eq!(list[0].result, AttemptResult::Error);
        assert_eq!(list[0].reason.as_deref(), Some("rendererError"));
        assert_eq!(list[0].code.as_deref(), Some("SslConnectError"));
        assert!(list[1].served && list[1].tier == "chrome");
    }

    #[tokio::test]
    async fn attempts_hedge_lightpanda_wins_and_chrome_is_recorded_as_lost() {
        let mut r = make_renderer_with_mocks(vec![
            mock("lightpanda", MockBehavior::Ok(rich_html("LP-"))),
            mock("chrome", MockBehavior::Ok(rich_html("CH-"))),
        ]);
        r.chrome_hedge = true;
        let (out, list) = js_attempts(&r).await;
        assert!(out.unwrap().html.contains("LP-"));
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!(
            (list[0].tier.as_str(), list[0].result, list[0].served),
            ("lightpanda", AttemptResult::Accepted, true)
        );
        assert_eq!(list[1].tier, "chrome");
        assert_eq!(list[1].reason.as_deref(), Some("hedgeLost"));
        assert!(matches!(
            list[1].result,
            AttemptResult::Cancelled | AttemptResult::Accepted
        ));
        assert!(!list[1].served);
    }

    #[tokio::test]
    async fn attempts_hedge_chrome_serves_only_after_a_real_lightpanda_failure() {
        let mut r = make_renderer_with_mocks(vec![
            mock("lightpanda", MockBehavior::Ok(THIN.into())),
            mock("chrome", MockBehavior::Ok(rich_html("CH-"))),
        ]);
        r.chrome_hedge = true;
        let (out, list) = js_attempts(&r).await;
        assert!(out.unwrap().html.contains("CH-"));
        assert_eq!(
            summary(&list),
            vec![
                (
                    "lightpanda".into(),
                    AttemptResult::Rejected,
                    Some("antibotBlock".into()),
                    false
                ),
                ("chrome".into(), AttemptResult::Accepted, None, true),
            ]
        );
    }

    #[tokio::test]
    async fn attempts_hedge_errors_are_recorded_once_not_again_on_replay() {
        let mut r = make_renderer_with_mocks(vec![
            mock(
                "lightpanda",
                MockBehavior::Err("Navigation failed: net::ERR_CONNECTION_REFUSED".into()),
            ),
            mock(
                "chrome",
                MockBehavior::Err("Navigation failed: net::ERR_CONNECTION_REFUSED".into()),
            ),
        ]);
        r.chrome_hedge = true;
        let (out, list) = js_attempts(&r).await;
        assert!(out.is_err());
        let errors: Vec<_> = list
            .iter()
            .filter(|a| a.result == AttemptResult::Error)
            .map(|a| a.tier.as_str())
            .collect();
        assert_eq!(errors, vec!["lightpanda", "chrome"], "{list:?}");
        assert!(
            list.iter()
                .all(|a| a.code.as_deref() != Some("ERR_CONNECTION_REFUSED")
                    || a.reason.as_deref() == Some("rendererError"))
        );
    }

    #[tokio::test]
    async fn attempts_promoted_host_records_lightpanda_as_skipped() {
        let r = make_renderer_with_mocks(vec![
            mock("lightpanda", MockBehavior::Ok(rich_html("LP-"))),
            mock("chrome", MockBehavior::Ok(rich_html("CH-"))),
        ]);
        for _ in 0..3 {
            r.preferences
                .record_failure("example.com", &FailoverErrorKind::NextJsClientError)
                .await;
        }
        let (out, list) = js_attempts(&r).await;
        assert!(out.unwrap().html.contains("CH-"));
        assert_eq!(
            summary(&list),
            vec![
                (
                    "lightpanda".into(),
                    AttemptResult::Skipped,
                    Some("promoted".into()),
                    false
                ),
                ("chrome".into(), AttemptResult::Accepted, None, true),
            ]
        );
    }

    #[tokio::test]
    async fn attempts_all_tiers_failing_still_fill_the_recorder() {
        let r = make_renderer_with_mocks(vec![
            mock("lightpanda", MockBehavior::Timeout),
            mock(
                "chrome",
                MockBehavior::Err("Empty HTML from CDP renderer".into()),
            ),
        ]);
        let (out, list) = js_attempts(&r).await;
        assert!(out.is_err());
        assert_eq!(
            summary(&list),
            vec![
                (
                    "lightpanda".into(),
                    AttemptResult::Error,
                    Some("timeout".into()),
                    false
                ),
                (
                    "chrome".into(),
                    AttemptResult::Error,
                    Some("rendererError".into()),
                    false
                ),
            ]
        );
        assert!(list.iter().all(|a| a.code.is_none()));
    }

    #[tokio::test]
    async fn attempts_thin_tail_serves_a_rejected_attempt() {
        let r = make_renderer_with_mocks(vec![
            mock("lightpanda", MockBehavior::Ok(THIN.into())),
            mock(
                "chrome",
                MockBehavior::Ok(format!("{THIN}<!-- {} -->", "y".repeat(50))),
            ),
        ]);
        let (out, list) = js_attempts(&r).await;
        let served: Vec<_> = list.iter().filter(|a| a.served).collect();
        assert_eq!(served.len(), 1, "{list:?}");
        assert_eq!(
            Some(served[0].tier.as_str()),
            out.unwrap().rendered_with.as_deref()
        );
        assert_eq!(served[0].result, AttemptResult::Rejected);
    }

    #[tokio::test]
    async fn attempts_breaker_open_lightpanda_is_recorded_as_skipped() {
        let mut r = make_renderer_with_mocks(vec![
            mock(
                "lightpanda",
                MockBehavior::Err("would fire if reached".into()),
            ),
            mock("chrome", MockBehavior::Ok(rich_html("CH-"))),
        ]);
        // Same setup as `breaker_skipped_renderer_falls_through_to_next`.
        r.breakers = Arc::new(BreakerRegistry::new(BreakerConfig {
            base_cooldown: Duration::from_secs(300),
            max_cooldown: Duration::from_secs(300),
            ..BreakerConfig::default()
        }));
        for _ in 0..80 {
            r.breakers
                .record_result("example.com", RendererKind::Lightpanda, false)
                .await;
        }
        let (out, list) = js_attempts(&r).await;
        assert!(out.unwrap().html.contains("CH-"));
        assert_eq!(
            summary(&list),
            vec![
                (
                    "lightpanda".into(),
                    AttemptResult::Skipped,
                    Some("breakerOpen".into()),
                    false
                ),
                ("chrome".into(), AttemptResult::Accepted, None, true),
            ]
        );
    }

    #[tokio::test]
    async fn attempts_record_nothing_without_a_scope() {
        let r = make_renderer_with_mocks(vec![mock("chrome", MockBehavior::Ok(rich_html("CH-")))]);
        assert!(!attempts::active());
        let out = r
            .fetch_with_js(
                "https://example.com",
                &HashMap::new(),
                None,
                None,
                false,
                true,
                crw_core::Deadline::from_request_ms(30_000),
            )
            .await;
        assert!(out.is_ok());
    }
}

#[cfg(all(test, feature = "camoufox", feature = "cloak"))]
mod camoufox_reserve_tests {
    use super::camoufox_challenge_reserve_ms;
    use crw_core::config::{
        CLOAK_ARM_FLOOR_MS, CamoufoxEndpoint, CloakEndpoint, RendererConfig, RendererMode,
    };

    fn cfg(
        mode: RendererMode,
        camoufox_in_auto: bool,
        cloak_base_url: &str,
        recover_on_cf: bool,
    ) -> RendererConfig {
        RendererConfig {
            mode,
            camoufox: Some(CamoufoxEndpoint {
                base_url: "http://camoufox:9377".to_string(),
                include_in_auto: camoufox_in_auto,
                ..Default::default()
            }),
            cloak: Some(CloakEndpoint {
                base_url: cloak_base_url.to_string(),
                ..Default::default()
            }),
            cloak_recover_on_cf: recover_on_cf,
            ..Default::default()
        }
    }

    /// The reserve exists only where the arm can fire after camoufox: auto
    /// mode with camoufox in the ladder, a cloak endpoint held as the floor
    /// gated recovery arm. A camoufox held out of auto, a camoufox mode, an
    /// arm that fires on its own budget, or no cloak at all: no reserve.
    #[test]
    fn reserve_tracks_the_cloak_arm_floor_gate() {
        let auto_in_ladder = cfg(RendererMode::Auto, true, "http://cloak:8000", false);
        assert_eq!(
            camoufox_challenge_reserve_ms(&auto_in_ladder),
            Some(CLOAK_ARM_FLOOR_MS + crate::camoufox::POLL_HANDOFF_MS)
        );
        let recover_on_cf = cfg(RendererMode::Auto, true, "http://cloak:8000", true);
        assert_eq!(camoufox_challenge_reserve_ms(&recover_on_cf), None);
        let held_out_of_auto = cfg(RendererMode::Auto, false, "http://cloak:8000", false);
        assert_eq!(camoufox_challenge_reserve_ms(&held_out_of_auto), None);
        let chrome_in_ladder = cfg(RendererMode::Chrome, true, "http://cloak:8000", false);
        assert_eq!(
            camoufox_challenge_reserve_ms(&chrome_in_ladder),
            camoufox_challenge_reserve_ms(&auto_in_ladder)
        );
        let camoufox_mode = cfg(RendererMode::Camoufox, true, "http://cloak:8000", false);
        assert_eq!(camoufox_challenge_reserve_ms(&camoufox_mode), None);
        let no_cloak = cfg(RendererMode::Auto, true, "  ", false);
        assert_eq!(camoufox_challenge_reserve_ms(&no_cloak), None);
        assert_eq!(
            camoufox_challenge_reserve_ms(&RendererConfig::default()),
            None
        );
    }
}
