use crate::is_proxy_tunnel_error;
use async_trait::async_trait;
use crw_core::error::{CrwError, CrwResult};
use crw_core::log_url::{LogErr, LogUrl};
use crw_core::network::{self, NetworkResponse};
use crw_core::types::{CapturedNetworkResponse, FetchResult, ScreenshotFormat};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OnceCell, Semaphore, broadcast};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::http::header::HOST;

use crate::blocklist::{BlockReason, Blocklist};
use crate::cdp_conn::{CdpConnection, CdpEvent};
use crate::traits::PageFetcher;

/// Timeout for WebSocket connect handshake.
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Extra overhead budget for the overall fetch timeout (on top of page_timeout + wait_for).
/// Covers WS connect, target create, navigate commit, snapshot eval, and cleanup.
pub const FETCH_OVERHEAD: Duration = Duration::from_secs(5);
/// Timeout for the Target.closeTarget cleanup command.
const TARGET_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum number of challenge retry attempts.
pub const CHALLENGE_MAX_RETRIES: u32 = 3;
/// Delay between challenge retry polls (ms).
pub const CHALLENGE_POLL_INTERVAL_MS: u64 = 3000;

/// Wall-clock the post-navigate challenge loop can actually consume, for the
/// retry count THIS renderer was configured with.
///
/// Sized off the configured value, never `CHALLENGE_MAX_RETRIES`: the loop runs
/// `retries` iterations, so reserving the constant inflated the CDP outer
/// timeout (and through it the auto-extended request deadline) by every retry
/// the deployment had already turned off. Prod runs 1, so the constant was
/// reserving two poll intervals per CDP tier that no code path could spend.
fn challenge_retry_budget(retries: u32) -> Duration {
    Duration::from_millis(CHALLENGE_POLL_INTERVAL_MS * u64::from(retries))
}
/// Maximum time to poll for content stability when a loading placeholder
/// is detected after the initial wait.
pub const CONTENT_STABILITY_MAX_MS: u64 = 6000;
/// Interval between content-stability polls.
const CONTENT_STABILITY_TICK_MS: u64 = 500;
/// Max time to poll for a content selector before giving up and proceeding
/// with whatever HTML is currently rendered. Covers SPAs that hydrate after
/// `loadEventFired` (njcourts.gov, in-n-out.com, hangzhou customs, apploi).
pub const SPA_SELECTOR_MAX_MS: u64 = 8000;

/// Sum of per-tier CDP overhead in milliseconds — the difference between
/// `internal_timeout` (set by [`fetch_with_deadline`]) and the configured
/// per-tier `page_timeout`. Mirrored by `crw_core::config::CDP_TIER_OVERHEAD_MS`;
/// drift between the two is regression-tested in
/// `crates/crw-server/tests/cdp_constants_test.rs`.
pub const fn cdp_tier_overhead_ms() -> u64 {
    SPA_SELECTOR_MAX_MS
        + (CHALLENGE_MAX_RETRIES as u64) * CHALLENGE_POLL_INTERVAL_MS
        + CONTENT_STABILITY_MAX_MS
        + (FETCH_OVERHEAD.as_millis() as u64)
}
/// Interval between SPA selector polls.
const SPA_SELECTOR_TICK_MS: u64 = 200;
/// Body innerText length required before the SPA poll exits. Selectors mount
/// before content hydrates on apps like ticktick / happyhotel / qyxmbt /
/// smzdm — by waiting for body text to also pass this threshold, we avoid
/// snapshotting an empty shell that satisfies the selector check alone.
/// Pages with mostly-static content (nav, header, footer chrome) clear this
/// in the first poll tick; SPAs keep polling until hydration fills the body
/// or the budget elapses.
const SPA_BODY_TEXT_MIN_CHARS: u64 = 800;
/// Quiet-period for network-idle: number of ms with zero in-flight requests
/// before we consider the page "settled enough to snapshot". Mirrors
/// Playwright's `networkidle` (no requests for 500ms). XHR-driven SPAs that
/// finish their data fetch before innerText hits the threshold get an early
/// exit via this signal — recall lift on lazy-fetch pages.
const NETWORK_IDLE_QUIET_MS: i64 = 500;

/// Quiet window for [`NetworkActivityTracker::budget_settled`]: when the nav
/// budget fires, the main frame must have had no request in flight and no
/// network change for this long before the page is labelled complete. Twice
/// the readiness poll's window because a wrong "complete" hides a real
/// truncation from the caller.
const BUDGET_SETTLED_QUIET_MS: i64 = 1000;
/// Time held back from the post-navigate race so the partial snapshot it falls
/// back to finishes before the request's deadline instead of being cancelled
/// by the tier's outer timeout. Small on purpose: the race is only shortened
/// when the deadline binds, and on the SaaS's 5 s default a larger reserve
/// would cut the phase of pages that finish today. The snapshot's own steps
/// are fitted into what is left instead (see `snapshot_step_budgets`).
const SNAPSHOT_RESERVE: Duration = Duration::from_millis(1000);

/// Longest DOM read when that read is the page the caller gets back. A ~2 MB
/// DOM (a YouTube watch page) behind a main thread stalled for 3 to 8 s took
/// 0.3 to 11.8 s to read with four such renders on one Chrome; a fixed 2 s
/// read came back empty and the loaded page was answered as a 504.
const RESULT_READ_MAX: Duration = Duration::from_secs(10);
/// The read every other time, and the floor of a long one: LightPanda (a page
/// that busy does not answer it at all), and a read before browser actions
/// (the list runs on the cut page whatever it returns; the read after it is
/// the result, and the list needs the time).
const SHORT_READ_MAX: Duration = Duration::from_secs(2);
/// Kept after a long read for the steps that still run inside the tier's
/// timeout: the status re-read (2 s), freezing the page after actions (1 s +
/// 1 s), closing the target.
const POST_READ_RESERVE: Duration = Duration::from_secs(3);

/// The long read's cap for `left` of the deadline: a third of it, so a page
/// that never answers still leaves the next tier (or the chrome_proxy arm) two
/// thirds (more than [`POST_READ_RESERVE`] once the cap is above its floor),
/// between [`SHORT_READ_MAX`] and [`RESULT_READ_MAX`]. Never under the old
/// short read.
fn long_read_cap(left: Duration) -> Duration {
    (left / 3).clamp(SHORT_READ_MAX, RESULT_READ_MAX)
}

/// `want`, or less so a best-effort call after the page read cannot outlive
/// the deadline (and with it the tier's timeout, which would throw the read
/// page away as a bare Timeout).
fn within(deadline: crw_core::Deadline, want: Duration) -> Duration {
    want.min(
        deadline
            .remaining()
            .saturating_sub(Duration::from_millis(100)),
    )
}

/// Timeouts for the partial snapshot's two steps, `Page.stopLoading` and the
/// DOM read: a 1 s stop and a read of up to [`SHORT_READ_MAX`], or up to
/// [`long_read_cap`] when `long`, shrunk to fit `left` so the read still lands
/// before the deadline. The read gets the larger share: it is the one that
/// returns the page. A tier that skips the stop gives it all to the read.
fn snapshot_step_budgets(left: Duration, stops: bool, long: bool) -> (Duration, Duration) {
    let usable = left.saturating_sub(Duration::from_millis(100));
    let stop = if stops {
        Duration::from_secs(1).min(usable / 4)
    } else {
        Duration::ZERO
    };
    let cap = if long {
        long_read_cap(left)
    } else {
        SHORT_READ_MAX
    };
    let read = cap.min(usable.saturating_sub(stop));
    (stop, read)
}

/// Timeout for the DOM read after browser actions: what is left of the
/// request less [`POST_READ_RESERVE`], between the old fixed 2.5 s (which a
/// busy page lost) and [`RESULT_READ_MAX`], never past the deadline less a
/// beat for the answer.
fn after_actions_read_window(left: Duration) -> Duration {
    left.saturating_sub(POST_READ_RESERVE)
        .clamp(Duration::from_millis(2_500), RESULT_READ_MAX)
        .min(left.saturating_sub(Duration::from_millis(500)))
}
/// latency-qn fast-ready: mandatory content floor (non-whitespace body chars)
/// below which we NEVER early-exit — prevents snapshotting an empty CSR shell
/// (the quality red line; CSR SPAs go load+idle with body still empty). Matches
/// detector::looks_like_thin_html's 200-char bar. NOTE: tried 64 to let short
/// pages (example.com ~167) early-exit, but under load it let large progressive
/// pages exit on a network lull at partial content (mtkxjs 180KB→46KB) — the
/// floor is the partial-content guard, keep it at 200. Short complete pages that
/// wait the ceiling still SUCCEED (just slower); that's latency, not a red line.
const SPA_CONTENT_FLOOR_CHARS: i64 = 200;
/// latency-qn fast-ready: networkAlmostIdle threshold (≤2 in-flight), the
/// Lighthouse/Puppeteer `networkidle2` signal. networkIdle (0) rarely fires on
/// chatty pages (analytics/polling keep ≥1) so the old ≤0 idle-exit never
/// triggered → 8s ceiling burns. ≤2 is the correct "settled" signal.
const ALMOST_IDLE_MAX_INFLIGHT: i64 = 2;
/// How long a JavaScript dialog stays open before crw accepts it.
const DIALOG_ANSWER_DELAY: Duration = Duration::from_millis(700);
/// Max iterations for the auto-scroll lazy-load pass. 12 viewports usually
/// covers infinite-scroll feeds without making it a crawl.
const AUTO_SCROLL_MAX_STEPS: u32 = 12;
/// Wait between each scroll step (ms). 250 balances giving lazy images
/// time to fire against total cost.
const AUTO_SCROLL_STEP_DELAY_MS: u64 = 250;
/// Hard ceiling on the entire auto-scroll phase. If we hit this, we
/// snapshot whatever's there and move on.
const AUTO_SCROLL_BUDGET_MS: u64 = 2500;
/// HTML size threshold above which auto-scroll is skipped. Pages this
/// big almost always have all their content already; the scroll pass
/// just adds latency and risks pushing us over the deadline.
const AUTO_SCROLL_HTML_SIZE_LIMIT: usize = 200_000;
/// Hard cap on the click-to-reveal pass. After this many clicks, stop —
/// any further reveals are diminishing returns and risk navigating away.
const AUTO_CLICK_MAX_CLICKS: u32 = 5;
/// Wait between clicks so each reveal can layout / hydrate.
const AUTO_CLICK_DELAY_MS: u64 = 250;
/// Hard ceiling on the entire click-to-reveal phase.
const AUTO_CLICK_BUDGET_MS: u64 = 1500;
/// Selector list checked when the caller didn't pass `wait_for_ms` — typical
/// SPA root containers. The first match wins.
const SPA_CONTENT_SELECTORS: &str = "main, article, [role=main], #content, #root > *, #app > *";

/// Maximum number of XHR/fetch responses captured for fallback extraction.
const NET_CAPTURE_MAX_BODIES: usize = 30;
/// Hard cap on cumulative body bytes captured per page.
const NET_CAPTURE_MAX_TOTAL_BYTES: usize = 2_000_000;
/// Minimum body size (Content-Length when known) to bother fetching.
const NET_CAPTURE_MIN_BODY_SIZE: usize = 512;
/// Per-getResponseBody command timeout.
const NET_CAPTURE_GETBODY_TIMEOUT: Duration = Duration::from_millis(800);
/// The same for a response the caller asked for by URL. Chrome answers late
/// while the page is busy rendering that very response, and giving up at 800 ms
/// lost it. The render's deadline and the drain after it are the real bounds.
const NET_MATCH_GETBODY_TIMEOUT: Duration = Duration::from_secs(10);

/// Hard ceiling (CSS px) on full-page screenshot height. `captureBeyondViewport`
/// makes Chrome rasterize the ENTIRE scroll height into one bitmap; a very tall
/// page (endless feed, huge article) spikes memory and OOMs a 2GB Chrome (#161).
/// Above this we clip instead of relying on captureBeyondViewport. Same spirit as
/// NET_CAPTURE_MAX_TOTAL_BYTES. Override: CRW_RENDERER__SCREENSHOT_MAX_HEIGHT_PX.
const SCREENSHOT_MAX_HEIGHT_PX: f64 = 15_000.0;

/// Window a Chrome render lays the page out in. Without a size Chrome uses its
/// 800x600 default, and pages that render list items only once their slot
/// nears the viewport (Kiwi results: 3 cards at 800x600, 8 at 1280x1600, all
/// 10 of the first page at 1280x2400) leave the rest as placeholders.
const CHROME_WINDOW_WIDTH: u32 = 1280;
const CHROME_WINDOW_HEIGHT: u32 = 2400;
/// Screen reported around that window: a portrait monitor large enough to
/// hold it, so `screen.*` never comes out smaller than `outerHeight`.
const CHROME_SCREEN_WIDTH: u32 = 1440;
const CHROME_SCREEN_HEIGHT: u32 = 2560;
/// Height of a viewport-only screenshot: the first screen of the tall window
/// above, so the capture stays a normal desktop shot.
const SCREENSHOT_VIEWPORT_HEIGHT: u32 = 800;

/// `Target.createTarget` params for a fresh blank page. Desktop Chrome
/// (156+) rejects a window size without `newWindow` (-32602 "Target position
/// can only be set for new windows"); headless-shell lays it out the same
/// either way, so the flag always rides along with the size.
fn create_target_params(tall_window: bool, browser_context_id: Option<&str>) -> serde_json::Value {
    let mut params = serde_json::json!({ "url": "about:blank" });
    if tall_window {
        params["width"] = CHROME_WINDOW_WIDTH.into();
        params["height"] = CHROME_WINDOW_HEIGHT.into();
        params["newWindow"] = true.into();
    }
    if let Some(ctx) = browser_context_id {
        params["browserContextId"] = ctx.into();
    }
    params
}

fn screenshot_max_height_px() -> f64 {
    std::env::var("CRW_RENDERER__SCREENSHOT_MAX_HEIGHT_PX")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(SCREENSHOT_MAX_HEIGHT_PX)
}

/// Ceiling on the `screenshotSelector` probe round trip.
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);

/// Largest edge Chrome can encode as WebP; a taller capture fails to encode.
const WEBP_MAX_DIMENSION_PX: f64 = 16_383.0;

/// Height cap for a capture in `format`: the OOM cap, and WebP's encoder limit.
fn capture_max_height(format: ScreenshotFormat) -> f64 {
    let cap = screenshot_max_height_px();
    match format {
        ScreenshotFormat::Webp => cap.min(WEBP_MAX_DIMENSION_PX),
        _ => cap,
    }
}

/// What a screenshot attempt produced: the raw base64, and the warning when
/// the caller's `screenshotSelector` gave nothing to capture.
#[derive(Debug, Default)]
struct ScreenshotOutcome {
    data: Option<String>,
    warning: Option<&'static str>,
}

/// The area a `Page.captureScreenshot` call covers.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ShotArea {
    /// The visible viewport of a normal window.
    Viewport,
    /// The first desktop screen of the tall window.
    TallWindowTop,
    /// The whole page; `Some((w, h))` clips a page taller than the cap.
    FullPage(Option<(f64, f64)>),
    /// One element, see [`element_clip`].
    Element(ElementClip),
}

/// An element's capture rectangle in document CSS px. `beyond` when any edge
/// lies outside the window as scrolled, so Chrome must render past it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ElementClip {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    beyond: bool,
}

/// What [`element_probe_expression`] returns: the element box in document
/// coordinates, the window's scroll offset and size (scrollbars excluded),
/// and the document size.
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize)]
struct ElementBox {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    sx: f64,
    sy: f64,
    vw: f64,
    vh: f64,
    dw: f64,
    dh: f64,
}

/// The box intersected with the document, rounded outward to whole CSS px,
/// both edges clamped to `max_h` (a page sets its own width, so a 60000 px
/// wide element must not become a 60000 px bitmap). `None` for an empty or
/// unmeasurable box.
fn element_clip(b: ElementBox, max_h: f64) -> Option<ElementClip> {
    if !(b.w > 0.0 && b.h > 0.0) {
        return None;
    }
    let x = b.x.floor().max(0.0);
    let y = b.y.floor().max(0.0);
    let width = ((b.x + b.w).ceil().min(b.dw.ceil()) - x).min(max_h);
    // The pixel budget of a full-page shot (window width x height cap): a
    // 15000x15000 element must not become a 225 Mpx bitmap.
    let max_area = f64::from(CHROME_WINDOW_WIDTH) * max_h;
    let height = ((b.y + b.h).ceil().min(b.dh.ceil()) - y)
        .min(max_h)
        .min((max_area / width.max(1.0)).floor());
    if !(width > 0.0 && height > 0.0) {
        return None;
    }
    let beyond = x < b.sx || y < b.sy || x + width > b.sx + b.vw || y + height > b.sy + b.vh;
    Some(ElementClip {
        x,
        y,
        width,
        height,
        beyond,
    })
}

/// `Runtime.evaluate` expression for `screenshotSelector`: find the element,
/// scroll it to the middle of the window, give it two frames and its images
/// up to 1.5 s, then report an [`ElementBox`]. `null` when nothing matches,
/// `{invalid:true}` when the page refuses the selector. The selector goes in
/// as a JSON string literal, never as code.
fn element_probe_expression(selector: &str) -> String {
    let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(async (sel) => {{
    let el;
    try {{ el = document.querySelector(sel); }} catch (e) {{ return {{ invalid: true }}; }}
    if (!el) return null;
    const seen = () => !el.checkVisibility || el.checkVisibility({{ visibilityProperty: true, opacityProperty: true }});
    if (!seen()) return null;
    el.scrollIntoView({{ block: "center", inline: "nearest", behavior: "instant" }});
    await new Promise((r) => {{ requestAnimationFrame(() => requestAnimationFrame(r)); setTimeout(r, 250); }});
    const imgs = [el, ...el.querySelectorAll("img")].filter((i) => i instanceof HTMLImageElement && !i.complete);
    if (imgs.length) await Promise.race([
        Promise.all(imgs.map((i) => new Promise((r) => {{
            i.addEventListener("load", r, {{ once: true }});
            i.addEventListener("error", r, {{ once: true }});
        }}))),
        new Promise((r) => setTimeout(r, 1500)),
    ]);
    // The page may hide it while it scrolls into view.
    if (!seen()) return null;
    const b = el.getBoundingClientRect();
    const d = document.documentElement, body = document.body;
    return {{
        x: b.left + scrollX, y: b.top + scrollY, w: b.width, h: b.height,
        sx: scrollX, sy: scrollY, vw: d.clientWidth, vh: d.clientHeight,
        dw: Math.max(d.scrollWidth, body ? body.scrollWidth : 0),
        dh: Math.max(d.scrollHeight, body ? body.scrollHeight : 0),
    }};
}})({sel})"#
    )
}

/// The full-page area for a measured content size. An unmeasurable page keeps
/// the plain full-page shot (png/jpeg, as before), except webp: Chrome cannot
/// encode a WebP taller than 16383 px and the page height is unknown, so it is
/// bounded to the window width and the webp cap instead of failing silently.
fn full_page_area(size: Option<(f64, f64)>, format: ScreenshotFormat, max_h: f64) -> ShotArea {
    match size {
        // WebP's 16383 px limit is on both edges: a page wider than that is
        // clipped too, or the encode fails.
        // and every measured webp keeps the full-page pixel budget (window
        // width x cap), so a wide page cannot ask for a 245 Mpx bitmap.
        Some((w, h)) if format == ScreenshotFormat::Webp => {
            let cw = w.min(WEBP_MAX_DIMENSION_PX);
            let budget = (f64::from(CHROME_WINDOW_WIDTH) * max_h / cw.max(1.0)).floor();
            let ch = h.min(max_h).min(budget);
            if cw < w || ch < h {
                ShotArea::FullPage(Some((cw, ch)))
            } else {
                ShotArea::FullPage(None)
            }
        }
        Some((w, h)) => ShotArea::FullPage(screenshot_clip(w, h, max_h)),
        None if format == ScreenshotFormat::Webp => {
            ShotArea::FullPage(Some((f64::from(CHROME_WINDOW_WIDTH), max_h)))
        }
        None => ShotArea::FullPage(None),
    }
}

/// `Page.captureScreenshot` params. On png with no quality every non-element
/// area sends exactly the params it sent before formats existed.
fn screenshot_params(
    area: ShotArea,
    format: ScreenshotFormat,
    quality: Option<u8>,
) -> serde_json::Value {
    let fmt = format.as_str();
    let mut params = match area {
        ShotArea::FullPage(Some((w, h))) => serde_json::json!({
            "format": fmt,
            "fromSurface": true,
            "captureBeyondViewport": true,
            "clip": { "x": 0, "y": 0, "width": w, "height": h, "scale": 1 },
        }),
        ShotArea::FullPage(None) => serde_json::json!({
            "format": fmt,
            "captureBeyondViewport": true,
            "fromSurface": true,
        }),
        ShotArea::TallWindowTop => serde_json::json!({
            "format": fmt,
            "captureBeyondViewport": false,
            "fromSurface": true,
            "clip": {
                "x": 0,
                "y": 0,
                "width": CHROME_WINDOW_WIDTH,
                "height": SCREENSHOT_VIEWPORT_HEIGHT,
                "scale": 1,
            },
        }),
        ShotArea::Viewport => serde_json::json!({
            "format": fmt,
            "captureBeyondViewport": false,
            "fromSurface": true,
        }),
        ShotArea::Element(c) => serde_json::json!({
            "format": fmt,
            "captureBeyondViewport": c.beyond,
            "fromSurface": true,
            "clip": { "x": c.x, "y": c.y, "width": c.width, "height": c.height, "scale": 1 },
        }),
    };
    if let Some(q) = quality.filter(|_| format != ScreenshotFormat::Png) {
        params["quality"] = q.into();
    }
    params
}

/// JavaScript injected via `Page.addScriptToEvaluateOnNewDocument` before every
/// navigation to prevent headless browser detection by anti-bot systems.
///
/// Every section is its own `try`: one property a renderer refuses to redefine
/// (Lightpanda throws `Cannot redefine property: webdriver` in iframes) must not
/// abort the sections after it.
///
/// Each section also patches only a value that is missing or wrong, so a
/// desktop Chrome comes through untouched. Every override is findable (a
/// non-native getter, a page value its own workers contradict), and real
/// browsers have none.
const STEALTH_JS: &str = r#"
(() => {
let patched = false;

// 1. Hide navigator.webdriver (primary headless signal for Cloudflare). Only
//    when it is set, and on Navigator.prototype where real browsers keep it:
//    an own `webdriver` property on `navigator` is itself a bot tell.
try {
    if (navigator.webdriver) {
        Object.defineProperty(Navigator.prototype, 'webdriver', { get: () => false, configurable: true });
        patched = true;
    }
} catch (_) {}

// 2. Fake chrome runtime object (missing in headless)
let fakedChrome = false;
try {
    if (!window.chrome) {
        window.chrome = { runtime: {}, loadTimes: function(){}, csi: function(){} };
        fakedChrome = patched = true;
    }
} catch (_) {}

// 3. Spoof plugins array (old headless has 0 plugins). New headless Chrome
//    has the real PDF plugins, and swapping its PluginArray for a plain array
//    is itself a bot tell, so only fill an empty one.
try {
    if (!navigator.plugins || navigator.plugins.length === 0) {
        Object.defineProperty(navigator, 'plugins', {
            get: () => {
                const arr = [
                    { name: 'Chrome PDF Plugin', filename: 'internal-pdf-viewer' },
                    { name: 'Chrome PDF Viewer', filename: 'mhjfbmdgcfjbbpaeojofohoefgiehjai' },
                    { name: 'Native Client', filename: 'internal-nacl-plugin' },
                ];
                arr.item = (i) => arr[i];
                arr.namedItem = (n) => arr.find(p => p.name === n);
                arr.refresh = () => {};
                return arr;
            }
        });
        patched = true;
    }
} catch (_) {}

// 4. Languages: headless sometimes returns none, and a pinned country swaps
//    in its own list (crw rewrites the array below). Otherwise the browser's
//    own list stays, so its workers (which this script does not reach) and
//    its Accept-Language header agree with the page.
try {
    const languages = ['en-US', 'en'];
    const pinned = languages.join() !== 'en-US,en';
    const current = (navigator.languages || []).join();
    if (!current || (pinned && current !== languages.join())) {
        Object.defineProperty(Navigator.prototype, 'languages', { get: () => languages, configurable: true });
        patched = true;
    }
} catch (_) {}

// 5. Override permissions query to hide "denied" for notifications. Headless
//    reports Notification.permission "denied" while the query says "prompt".
try {
    if (window.Notification && Notification.permission === 'denied') {
        const originalQuery = window.navigator.permissions.query.bind(window.navigator.permissions);
        window.navigator.permissions.query = (params) =>
            params.name === 'notifications'
                ? Promise.resolve({ state: Notification.permission })
                : originalQuery(params);
        patched = true;
    }
} catch (_) {}

// 6. Prevent detection via iframe contentWindow, for the faked chrome object
try {
    const origHTMLElement = HTMLIFrameElement.prototype.__lookupGetter__('contentWindow');
    if (fakedChrome && origHTMLElement) {
        Object.defineProperty(HTMLIFrameElement.prototype, 'contentWindow', {
            get: function() {
                const w = origHTMLElement.call(this);
                if (w && !w.chrome) w.chrome = window.chrome;
                return w;
            }
        });
    }
} catch (_) {}

// 7. WebGL vendor/renderer: headless reports a software renderer
// (SwiftShader), a known tell. These strings match the default macOS UA.
try {
    const spoof = (proto) => {
        const getParameter = proto.getParameter;
        proto.getParameter = function(parameter) {
            if (parameter === 37445) return 'Intel Inc.';
            if (parameter === 37446) return 'Intel Iris OpenGL Engine';
            return getParameter.call(this, parameter);
        };
    };
    spoof(WebGLRenderingContext.prototype);
    if (typeof WebGL2RenderingContext !== 'undefined') spoof(WebGL2RenderingContext.prototype);
    patched = true;
} catch (_) {}

// 8. Fix broken toString for overridden functions (anti-detection fingerprinting)
try {
    if (patched) {
        const nativeToString = Function.prototype.toString;
        const overrides = new Map();
        const proxy = new Proxy(nativeToString, {
            apply(target, thisArg, args) {
                const override = overrides.get(thisArg);
                return override || nativeToString.call(thisArg);
            }
        });
        Function.prototype.toString = proxy;
        overrides.set(Function.prototype.toString, 'function toString() { [native code] }');
    }
} catch (_) {}
})();
"#;

/// One-shot consent banner / CMP dismissal. Runs once after page load,
/// before the SPA readiness poll, so the body innerText threshold doesn't
/// trip on banner text and the actual page content has a chance to hydrate
/// without an overlay swallowing focus. Ported subset of crawl4ai's
/// `js_snippet/remove_consent_popups.js`, restricted to the CMPs with
/// meaningful traffic share (OneTrust/CookiePro, Cookiebot, Usercentrics,
/// Sourcepoint, Quantcast, TrustArc, ConsentManager, TermsFeed) plus a
/// generic text-pattern fallback. Pierces open shadow roots and same-origin
/// iframes. Best-effort: every step is wrapped in try/catch and the snippet
/// returns the count of clicks made for telemetry only.
const CMP_DISMISS_JS: &str = r#"
(() => {
    let clicks = 0;
    const isVisible = (el) => {
        if (!el || !el.getBoundingClientRect) return false;
        const r = el.getBoundingClientRect();
        if (r.width === 0 || r.height === 0) return false;
        const s = window.getComputedStyle(el);
        return s.display !== 'none' && s.visibility !== 'hidden' && s.opacity !== '0';
    };
    const click = (el) => {
        try {
            if (!isVisible(el)) return false;
            el.click();
            clicks++;
            return true;
        } catch (_) { return false; }
    };

    // CMP-specific accept selectors, ordered by deployment share. Only the
    // first match in each (hopefully exclusive) set is clicked.
    const SELECTORS = [
        '#onetrust-accept-btn-handler',
        '.ot-accept-all',
        '#CybotCookiebotDialogBodyButtonAccept',
        '#CybotCookiebotDialogBodyLevelButtonAccept',
        '[data-testid="uc-accept-all-button"]',
        '[data-cy="uc-accept-all-button"]',
        '.sp_choice_type_11',
        'button.message-component[title*="Accept" i]',
        '.qc-cmp2-summary-buttons button[mode="primary"]',
        '#qc-cmp2-ui button[mode="primary"]',
        '#truste-consent-button',
        '.cc-btn.cc-allow',
        '.cc-btn.cc-dismiss',
        'button[data-cmp-action="accept"]',
        'button[data-accept-action="all"]',
        'button[aria-label*="Accept all" i]',
        'button[aria-label*="Allow all" i]',
        '[id*="accept-cookies" i]',
        '[class*="accept-cookies" i]:not(input):not(textarea)',
    ];

    const tryRoot = (root) => {
        for (const sel of SELECTORS) {
            try {
                const el = root.querySelector(sel);
                if (el && click(el)) return;
            } catch (_) {}
        }
        // Generic text-match fallback: scan visible buttons for accept-ish copy.
        try {
            const buttons = root.querySelectorAll('button, [role="button"], input[type="button"], input[type="submit"]');
            const PATTERNS = /^(accept all|allow all|accept cookies|i accept|agree|got it|ok|tümünü kabul et|tout accepter|alle akzeptieren|aceptar todo)$/i;
            for (const b of buttons) {
                const t = (b.innerText || b.value || b.textContent || '').trim();
                if (PATTERNS.test(t) && click(b)) return;
            }
        } catch (_) {}
    };

    // Pass 1: light DOM
    tryRoot(document);

    // Pass 2: pierce open shadow roots one level deep (most CMPs flat).
    try {
        const all = document.querySelectorAll('*');
        for (const host of all) {
            if (host.shadowRoot) tryRoot(host.shadowRoot);
        }
    } catch (_) {}

    // Pass 3: same-origin iframes (Sourcepoint mounts inside iframe).
    try {
        for (const f of document.querySelectorAll('iframe')) {
            try {
                const doc = f.contentDocument || (f.contentWindow && f.contentWindow.document);
                if (doc) tryRoot(doc);
            } catch (_) {}
        }
    } catch (_) {}

    // Pass 4: IAB TCF v2 — programmatic opt-in if API present.
    try {
        if (typeof window.__tcfapi === 'function') {
            window.__tcfapi('ping', 2, (data, ok) => {
                if (ok && data && data.cmpStatus !== 'error') {
                    try { window.__tcfapi('addEventListener', 2, () => {}); } catch (_) {}
                }
            });
        }
    } catch (_) {}

    return clicks;
})()
"#;

/// HTML snapshot expression. Fast path returns `document.documentElement
/// .outerHTML` directly. When any element exposes an open shadow root, we
/// switch to a recursive serializer that resolves `<slot>` projections into
/// the light DOM and skips shadow-scoped `<style>` (those are only
/// meaningful inside the shadow tree). Ported from crawl4ai's
/// `js_snippet/flatten_shadow_dom.js` so web-component-driven sites
/// (Shoelace, Material Web, custom-element CMSes) surface their content in
/// the markdown extractor instead of producing an empty shell.
const HTML_SNAPSHOT_JS: &str = r#"
(() => {
    const VOID = new Set([
        'area','base','br','col','embed','hr','img','input',
        'link','meta','param','source','track','wbr'
    ]);
    let hasShadow = false;
    try {
        const all = document.querySelectorAll('*');
        for (let i = 0; i < all.length; i++) {
            if (all[i].shadowRoot) { hasShadow = true; break; }
        }
    } catch (_) {}
    if (!hasShadow) return document.documentElement.outerHTML;

    const escAttr = (v) => String(v).replace(/&/g, '&amp;').replace(/"/g, '&quot;');
    const serializeAttrs = (node) => {
        let s = '';
        for (const a of node.attributes || []) {
            s += ` ${a.name}="${escAttr(a.value)}"`;
        }
        return s;
    };

    const serialize = (node) => {
        if (node.nodeType === Node.TEXT_NODE) return node.textContent;
        if (node.nodeType === Node.COMMENT_NODE) return '';
        if (node.nodeType !== Node.ELEMENT_NODE) return '';
        const tag = node.tagName.toLowerCase();
        const attrs = serializeAttrs(node);
        let inner = '';
        if (node.shadowRoot) {
            inner = serializeShadowRoot(node);
        } else {
            for (const child of node.childNodes) inner += serialize(child);
        }
        if (VOID.has(tag)) return `<${tag}${attrs}>`;
        return `<${tag}${attrs}>${inner}</${tag}>`;
    };

    const serializeShadowRoot = (host) => {
        let result = '';
        for (const child of host.shadowRoot.childNodes) {
            result += serializeShadowChild(child, host);
        }
        return result;
    };

    const serializeShadowChild = (node, host) => {
        if (node.nodeType === Node.TEXT_NODE) return node.textContent;
        if (node.nodeType === Node.COMMENT_NODE) return '';
        if (node.nodeType !== Node.ELEMENT_NODE) return '';
        const tag = node.tagName.toLowerCase();
        if (tag === 'style') return '';
        if (tag === 'slot') {
            const assigned = node.assignedNodes({ flatten: true });
            if (assigned.length > 0) {
                let out = '';
                for (const a of assigned) out += serialize(a);
                return out;
            }
            let fallback = '';
            for (const child of node.childNodes) {
                fallback += serializeShadowChild(child, host);
            }
            return fallback;
        }
        const attrs = serializeAttrs(node);
        let inner = '';
        if (node.shadowRoot) {
            inner = serializeShadowRoot(node);
        } else {
            for (const child of node.childNodes) {
                inner += serializeShadowChild(child, host);
            }
        }
        if (VOID.has(tag)) return `<${tag}${attrs}>`;
        return `<${tag}${attrs}>${inner}</${tag}>`;
    };

    return serialize(document.documentElement);
})()
"#;

/// Lightweight CDP client that talks directly to any CDP-compatible browser
/// (LightPanda, Chrome, Playwright) via WebSocket.
///
/// Uses a semaphore to limit concurrent connections to `pool_size`,
/// preventing connection storms under heavy concurrent crawl loads.
pub struct CdpRenderer {
    name: String,
    /// Base WS URL from config (e.g. "ws://chrome:9222/").
    /// For Chrome/Chromium, the actual browser WS URL includes a dynamic ID
    /// (e.g. "ws://chrome:9222/devtools/browser/<uuid>") and must be discovered
    /// at runtime via the /json/version HTTP endpoint.
    configured_ws_url: String,
    /// Lazily resolved browser-level WS URL (discovered from /json/version).
    /// Wrapped in `Mutex<Option<...>>` rather than `OnceCell` so we can
    /// invalidate on CDP connect failure: chrome restarts mint a new
    /// `/devtools/browser/<uuid>` path, and a stale cached value would dial
    /// a dead URL forever until process restart. See `invalidate_resolved_ws_url`.
    resolved_ws_url: Arc<StdMutex<Option<String>>>,
    page_timeout: Duration,
    /// Hard ceiling on the post-navigate wait+snapshot+stability+challenge
    /// phase. Wraps the work in a budget race; on hit the renderer snapshots
    /// whatever DOM is present and flags `truncated = true`.
    nav_budget: Duration,
    /// Whether to enable `Fetch.requestPaused` interception for chrome tier.
    /// When true, the pump runs alongside navigate and blocks requests per
    /// `blocklist`. Off-by-default per Phase 2 plan; flipped via config.
    intercept_enabled: bool,
    blocklist: Blocklist,
    /// Host substrings (case-insensitive) for which interception is force-disabled
    /// even when `intercept_enabled = true`.
    host_intercept_disable: Vec<String>,
    conn_semaphore: Arc<Semaphore>,
    /// Batch reserved-lane gate in front of `conn_semaphore` (the B lane, legacy
    /// `fetch_with_ws` path): batch renders take a gate permit first, interactive
    /// go straight to the pool, so interactive always finds reserved render slots.
    conn_batch_gate: crw_core::BatchGate,
    /// Browser context pool. `Some` when `[renderer.chrome.pool] enabled = true`
    /// AND backend is vanilla chrome (not browserless v2 — gated off in v1
    /// per plan §"Out of scope"). When `Some`, `fetch` dispatches through
    /// `fetch_with_pool`; when `None`, legacy `fetch_with_ws` is used.
    pool: Option<Arc<crate::browser_pool::BrowserContextPool<CdpConnection>>>,
    /// Batch reserved-lane gate in front of `pool` (the B lane, pooled
    /// `fetch_with_pool` path). Held OUTSIDE the pool so `BrowserContextPool`'s
    /// permit-as-checkout-source-of-truth invariant stays untouched: batch takes
    /// a gate permit before `pool.acquire()`, interactive skips it. `Some` iff
    /// `pool` is `Some`, sized from the pool size.
    pool_batch_gate: Option<crw_core::BatchGate>,
    /// DataImpulse base credentials (username without country suffix, password).
    /// When `Some`, the renderer drives Chrome's proxy auth via CDP
    /// `Fetch.authRequired`, composing the country-suffixed username per request.
    /// Only the chrome_proxy tier sets this; plain chrome leaves it `None`.
    proxy_auth_base: Option<(String, String)>,
    /// Country code used when a `ScrapeRequest.country` is not supplied.
    /// `None` means "no suffix" → DataImpulse global pool.
    default_country: Option<String>,
    /// How the country is written into `proxy_auth_base`'s username.
    proxy_username_format: crw_core::config::ProxyUsernameFormat,
    /// Phase (latency-qn): max Cloudflare/anti-bot challenge-clear retries in the
    /// post-navigate loop. Default `CHALLENGE_MAX_RETRIES` (3 × 3s = 9s). Measured
    /// as 28% of render time, mostly on shells that never clear (→ fail anyway);
    /// neither Firecrawl nor Spider runs such a loop (they route anti-bot to a
    /// stealth/unblocker tier). Lower it to trim the tail; 0 disables the loop.
    challenge_max_retries: u32,
    /// latency-qn: post-navigate SPA-readiness poll budget (default
    /// `SPA_SELECTOR_MAX_MS` = 8s). Measured as 67% of render time — the ceiling
    /// hit when the content selector never mounts. Lower to trim the dominant
    /// wait (the p90 branch validated 3000ms holds recall within noise).
    spa_selector_max: Duration,
    /// latency-qn: event-driven earliest-ready exit. When true, the post-navigate
    /// poll exits as soon as the page is genuinely settled — body innerText ≥
    /// content-floor AND (networkAlmostIdle≤2 OR substantial text) — instead of
    /// requiring a specific content selector to mount + networkIdle(0). Keeps the
    /// mandatory content gate (never snapshots an empty CSR shell). Default off.
    fast_ready: bool,
    /// UA for `Network.setUserAgentOverride`; empty = no override (browser default).
    user_agent: String,
    /// The browser's own UA, presentable form, read once when the tier UA is
    /// not a browser UA. See [`Self::tier_user_agent`].
    native_ua: Arc<OnceCell<String>>,
}

impl CdpRenderer {
    pub fn new(name: &str, ws_url: &str, page_timeout_ms: u64, pool_size: usize) -> Self {
        let pool_size = pool_size.max(1);
        let page_timeout = Duration::from_millis(page_timeout_ms);
        Self {
            name: name.to_string(),
            configured_ws_url: ws_url.to_string(),
            resolved_ws_url: Arc::new(StdMutex::new(None)),
            page_timeout,
            nav_budget: page_timeout,
            intercept_enabled: false,
            blocklist: Blocklist::defaults(),
            host_intercept_disable: Vec::new(),
            conn_semaphore: Arc::new(Semaphore::new(pool_size)),
            // Conn/no-context-pool path (per-request-proxy, self-host). Keeps the
            // default reserve; the configurable override lives only on the pool
            // gate (the path with the 12-30s render hold). `pool_size` here may be
            // the small default (4), so an absolute override must NOT reach it.
            conn_batch_gate: crw_core::BatchGate::new(
                pool_size,
                crw_core::config::resolve_interactive_reserve(None, pool_size),
                "render",
            ),
            pool: None,
            pool_batch_gate: None,
            proxy_auth_base: None,
            default_country: None,
            proxy_username_format: crw_core::config::ProxyUsernameFormat::default(),
            challenge_max_retries: CHALLENGE_MAX_RETRIES,
            spa_selector_max: Duration::from_millis(SPA_SELECTOR_MAX_MS),
            fast_ready: false,
            user_agent: String::new(),
            native_ua: Arc::new(OnceCell::new()),
        }
    }

    /// The UA a Google render presents when the caller set none.
    ///
    /// The configured tier UA is shared with the HTTP fetcher, where a bot UA
    /// like `CRW/0.0.1` is the honest choice, and most sites take it from a
    /// render too: swapping it for a browser UA on every render got Chrome a
    /// 403 block on conforama.fr and a timeout on ccdi.gov.cn that the bot UA
    /// does not get. Google is the exception: with a bot UA every Google page
    /// is its "unsupported browser" notice. So for Google only, a non-browser
    /// tier UA is swapped for the browser's own, with the `HeadlessChrome`
    /// token a headless build adds dropped; version and platform stay the real
    /// ones. Read once; on any failure, and for a browser that is not Chrome
    /// (lightpanda keeps its own identity, #622), the configured UA is kept.
    async fn tier_user_agent(&self, conn: &CdpConnection) -> &str {
        if self.name == "lightpanda"
            || self.user_agent.is_empty()
            || is_browser_ua(&self.user_agent)
        {
            return &self.user_agent;
        }
        let native = self
            .native_ua
            .get_or_try_init(|| async {
                let v = conn
                    .send_recv(
                        "Browser.getVersion",
                        serde_json::json!({}),
                        None,
                        self.page_timeout,
                    )
                    .await
                    .map_err(|_| ())?;
                v.get("userAgent")
                    .and_then(|u| u.as_str())
                    .and_then(presentable_chrome_ua)
                    .ok_or(())
            })
            .await;
        match native {
            Ok(ua) => ua,
            Err(()) => &self.user_agent,
        }
    }

    /// Enable the event-driven earliest-ready exit (latency-qn). Quality-safe:
    /// keeps a mandatory body-text content floor so it never snapshots an empty
    /// shell; only changes WHEN a ready page is detected (sooner).
    pub fn with_fast_ready(mut self, on: bool) -> Self {
        self.fast_ready = on;
        self
    }

    /// Whether to wait for a skeleton region to fill (4b' in render): never
    /// over a caller's waitFor, and not with fast_ready, which reads the page
    /// as soon as its text is there. That wait held 9s on a product page
    /// whose placeholders are images and prices that never gain text, 1.5s on
    /// one that sat still, and under load tipped the render into the page
    /// timeout and a plain-HTTP fallback.
    fn skeleton_wait_applies(&self, wait_for_ms: Option<u64>) -> bool {
        wait_for_ms.is_none() && !self.fast_ready
    }

    /// Set the User-Agent the CDP renderer presents (via
    /// `Network.setUserAgentOverride`). Pass the same `effective_ua` the HTTP
    /// fetcher uses so a JS-rendered page sees a modern UA, not the browser's
    /// default — and HTTP/CDP UAs match (a mismatch is itself a bot tell).
    pub fn with_user_agent(mut self, ua: &str) -> Self {
        self.user_agent = ua.to_string();
        self
    }

    /// Override the post-navigate challenge-clear retry count (default 3).
    /// Set lower (or 0) to trim the anti-bot tail; anti-bot recovery is then the
    /// stealth/auto-egress tier's job (the Firecrawl/Spider approach).
    pub fn with_challenge_retries(mut self, retries: u32) -> Self {
        self.challenge_max_retries = retries;
        self
    }

    /// Override the SPA-readiness poll budget (default 8s). The poll still exits
    /// early on content-ready / network-idle; this is only the ceiling when the
    /// selector never mounts. Lower to trim the dominant render wait.
    pub fn with_spa_selector_max(mut self, ms: u64) -> Self {
        self.spa_selector_max = Duration::from_millis(ms);
        self
    }

    /// Configure DataImpulse base proxy credentials. The `Fetch.authRequired`
    /// pump composes the per-request username as `{base_user}__cr.{country}`,
    /// resolved from `RequestContext::country` (set via `REQUEST_COUNTRY` task-local)
    /// with `default_country` as the fallback when the request omits it.
    pub fn with_proxy_auth_base(
        mut self,
        base_user: String,
        base_pass: String,
        default_country: Option<String>,
    ) -> Self {
        self.proxy_auth_base = Some((base_user, base_pass));
        self.default_country = default_country;
        self
    }

    /// The `proxy_auth_base` credentials with the country composed in:
    /// per-request country, then `default_country`, then none (global pool),
    /// and the sticky session when the caller pinned one (a fresh exit when not).
    fn base_proxy_credentials(
        &self,
        req_country: Option<&str>,
        session: Option<&str>,
    ) -> Option<(String, String)> {
        let (base_user, base_pass) = self.proxy_auth_base.as_ref()?;
        let cc = crw_core::config::normalize_proxy_country(
            req_country.or(self.default_country.as_deref()),
        );
        Some((
            self.proxy_username_format
                .compose(base_user, cc.as_deref(), session),
            base_pass.clone(),
        ))
    }

    /// Set the username format used with [`Self::with_proxy_auth_base`].
    /// Defaults to DataImpulse's `{base_user}__cr.{country}`.
    pub fn with_proxy_username_format(
        mut self,
        format: crw_core::config::ProxyUsernameFormat,
    ) -> Self {
        self.proxy_username_format = format;
        self
    }

    /// Enable the browser-context pool. Builds an `Arc<BrowserContextPool>`
    /// whose factory calls back into the same connect-with-retry path as the
    /// legacy `fetch_with_ws` (preserves the cached-WS-URL invalidation from
    /// commit `b5f7bec`).
    pub fn with_pool(mut self, cfg: crate::browser_pool::PoolCfg) -> Self {
        let name = self.name.clone();
        let configured = self.configured_ws_url.clone();
        let resolved_cache = self.resolved_ws_url.clone();
        let page_timeout = self.page_timeout;
        let factory: crate::browser_pool::ConnFactory<CdpConnection> = Arc::new(move || {
            let name = name.clone();
            let configured = configured.clone();
            let resolved_cache = resolved_cache.clone();
            Box::pin(async move {
                let conn =
                    connect_chrome_with_retry(&name, &configured, &resolved_cache, page_timeout)
                        .await?;
                Ok(Arc::new(conn))
            })
        });
        crw_core::metrics::metrics()
            .chrome_pool_size
            .set(cfg.size as i64);
        self.pool_batch_gate = Some(crw_core::BatchGate::new(
            cfg.size,
            crw_core::config::resolve_interactive_reserve(
                cfg.reserved_interactive_renders,
                cfg.size,
            ),
            "render",
        ));
        self.pool = Some(crate::browser_pool::BrowserContextPool::new(cfg, factory));
        self
    }

    pub fn pool(&self) -> Option<Arc<crate::browser_pool::BrowserContextPool<CdpConnection>>> {
        self.pool.clone()
    }

    /// Override the post-navigate budget. Default equals `page_timeout_ms`.
    /// Set from `RendererConfig::chrome_nav_budget_ms` for the chrome tier.
    pub fn with_nav_budget(mut self, nav_budget_ms: u64) -> Self {
        self.nav_budget = Duration::from_millis(nav_budget_ms);
        self
    }

    /// Enable `Fetch.requestPaused` interception driven by `blocklist`.
    /// `host_disable` is a list of host substrings that opt out per-request.
    pub fn with_interception(
        mut self,
        enabled: bool,
        blocklist: Blocklist,
        host_disable: Vec<String>,
    ) -> Self {
        self.intercept_enabled = enabled;
        if enabled {
            crate::blocklist::warm_list();
        }
        self.blocklist = blocklist;
        self.host_intercept_disable = host_disable.iter().map(|s| s.to_lowercase()).collect();
        self
    }

    /// `true` if interception is configured-on AND the URL's host is not on
    /// the per-host opt-out list.
    fn intercept_active_for(&self, url: &str) -> bool {
        if !self.intercept_enabled {
            return false;
        }
        if self.host_intercept_disable.is_empty() {
            return true;
        }
        let host = match url::Url::parse(url) {
            Ok(u) => u.host_str().map(|s| s.to_lowercase()).unwrap_or_default(),
            Err(_) => return true,
        };
        !self.host_intercept_disable.iter().any(|h| host.contains(h))
    }
}

/// Resolve the actual browser WebSocket URL, caching the result. Free
/// function so both `CdpRenderer::resolve_ws_url` and the pool's connect
/// factory share a single implementation with shared cache invalidation
/// semantics.
async fn resolve_ws_url_with_cache(
    configured: &str,
    cache: &StdMutex<Option<String>>,
    _page_timeout: Duration,
) -> CrwResult<String> {
    if let Some(cached) = cache.lock().unwrap().clone() {
        return Ok(cached);
    }

    // Probe and discovery send the same Host as the real connect. LightPanda
    // 0.3.7+ and Chromium 148+ both reject a service-name Host (`lightpanda:9222`)
    // and LightPanda also rejects a bare `localhost` without the port, so a
    // hand-written Host here 403s both steps and silently drops the tier.
    let request = crate::cdp_conn::cdp_ws_request(configured)?;
    let host = request.headers().get(HOST).cloned();
    let resolved = if configured.contains("/devtools/") || is_browserless_direct_ws(configured) {
        // Already-resolved /devtools/ URL OR browserless v2 / commercial CDP
        // endpoint that serves a WS directly (no /json/version).
        configured.to_string()
    } else if let Ok(Ok((ws, _))) =
        tokio::time::timeout(Duration::from_secs(3), connect_async(request)).await
    {
        drop(ws);
        configured.to_string()
    } else {
        let http_url = configured
            .replace("ws://", "http://")
            .replace("wss://", "https://")
            .trim_end_matches('/')
            .to_string()
            + "/json/version";

        tracing::info!(url = %LogUrl(&http_url), "Discovering browser WS URL");

        let mut discover = reqwest::Client::new().get(&http_url);
        if let Some(host) = host.as_ref().and_then(|h| h.to_str().ok()) {
            discover = discover.header("Host", host);
        }
        let resp = discover
            // As patient as the connect: a busy Chrome is as slow to answer here.
            .timeout(WS_CONNECT_TIMEOUT)
            .send()
            .await
            .map_err(|e| {
                // The endpoint is already in the `Discovering browser WS URL` line
                // above; it is internal infrastructure and must not reach the caller.
                CrwError::RendererError(format!(
                    "CDP discovery failed: {}",
                    crw_core::error::reqwest_message(e)
                ))
            })?;

        let body: serde_json::Value = resp.json().await.map_err(|e| {
            CrwError::RendererError(format!(
                "CDP discovery parse error: {}",
                crw_core::error::reqwest_message(e)
            ))
        })?;

        let ws_url = body
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                CrwError::RendererError("No webSocketDebuggerUrl in /json/version".into())
            })?;

        let rewritten = rewrite_ws_host(ws_url, configured);
        tracing::info!(ws_url = %LogUrl(&rewritten), "Discovered browser WS URL");
        rewritten
    };

    *cache.lock().unwrap() = Some(resolved.clone());
    Ok(resolved)
}

impl CdpRenderer {
    /// Resolve the WS URL and open a CDP connection. On failure, invalidate
    /// the cached URL and retry once — covers the chrome-restart case where
    /// the cached `/devtools/browser/<uuid>` is stale.
    async fn connect_with_retry(&self) -> CrwResult<CdpConnection> {
        connect_chrome_with_retry(
            &self.name,
            &self.configured_ws_url,
            &self.resolved_ws_url,
            self.page_timeout,
        )
        .await
    }
}

/// Connect to a Chrome CDP endpoint with cached-WS-URL invalidation on first
/// failure. Shared between `CdpRenderer::connect_with_retry` (legacy path)
/// and `BrowserContextPool`'s factory (preserves the b5f7bec invalidation
/// guarantee — chrome restarts mint a fresh `/devtools/browser/<uuid>`,
/// and the cache must be drop-and-rebuild on connect failure).
async fn connect_chrome_with_retry(
    name: &str,
    configured_ws_url: &str,
    resolved_cache: &StdMutex<Option<String>>,
    page_timeout: Duration,
) -> CrwResult<CdpConnection> {
    let t0 = Instant::now();
    let result =
        connect_chrome_with_retry_inner(name, configured_ws_url, resolved_cache, page_timeout)
            .await;
    let outcome = classify_connect_outcome(&result);
    crw_core::metrics::metrics()
        .chrome_connect_seconds
        .with_label_values(&[outcome])
        .observe(t0.elapsed().as_secs_f64());
    result
}

/// A UA string a browser would send. Anything else (`CRW/0.0.1`, `curl/8`) is
/// a client identifying itself as a bot.
fn is_browser_ua(ua: &str) -> bool {
    ua.starts_with("Mozilla/")
}

/// The browser's own UA as a headful Chrome of the same build would send it,
/// or `None` when the browser is not Chrome.
fn presentable_chrome_ua(native: &str) -> Option<String> {
    (is_browser_ua(native) && native.contains("Chrome/"))
        .then(|| native.replace("HeadlessChrome/", "Chrome/"))
}

/// `SOCS` value of a visitor who declined personalisation in Google's EU
/// consent dialog: the minimal consent state.
const GOOGLE_CONSENT_REJECT_ALL: &str = "CAI";

/// Cookie domain for Google's consent state when `url` is a Google property.
///
/// From an EU egress every Google page (Search, Flights, Shopping) first
/// redirects to `consent.google.<tld>`, so the render captures the dialog and
/// never the page. Setting the state a visitor gets by declining
/// personalisation skips the dialog without accepting any tracking.
fn google_consent_domain(url: &str) -> Option<String> {
    let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    let i = labels.iter().position(|l| *l == "google")?;
    let suffix = &labels[i + 1..];
    let tld_ok = match suffix {
        [tld] => tld.len() == 2 || *tld == "com",
        [sld, cc] => matches!(*sld, "com" | "co") && cc.len() == 2,
        _ => false,
    };
    tld_ok.then(|| format!(".{}", labels[i..].join(".")))
}

/// Split a caller-supplied header map into the UA override value and the rest.
///
/// On CDP a User-Agent is set via `Network.setUserAgentOverride`, not through
/// `Network.setExtraHTTPHeaders`, so a `User-Agent` header (matched
/// case-insensitively) is pulled out and returned separately; every other
/// header becomes the extra-headers payload.
///
/// A blank `User-Agent` is treated as absent: it neither overrides the tier
/// default nor lands in the extra headers, so the render keeps sending the
/// tier's modern UA rather than falling back to the browser's own (stale) one.
fn split_caller_headers(
    headers: &HashMap<String, String>,
) -> (Option<String>, serde_json::Map<String, serde_json::Value>) {
    let mut ua = None;
    let mut extra = serde_json::Map::new();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("user-agent") {
            if !v.trim().is_empty() {
                ua = Some(v.clone());
            }
        } else {
            extra.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
    }
    (ua, extra)
}

/// The exact `navigator.languages` array literal inside [`STEALTH_JS`]. When a
/// request pins an exit country we swap this for the country's language list,
/// so the spoofed navigator agrees with the `Accept-Language` we send. A unit
/// test asserts the literal is still present, so editing the stealth script
/// cannot silently turn the swap into a no-op.
const STEALTH_DEFAULT_LANGUAGES: &str = "['en-US', 'en']";

/// The `Accept-Language` to advertise on the CDP path for the pinned exit
/// country, or `None` to leave the browser default alone.
///
/// A caller-supplied `Accept-Language` wins: it already reaches the page
/// through `Network.setExtraHTTPHeaders`, so adding a derived value on top
/// would only contradict it.
fn language_locale(
    geo_locale: Option<crate::locale::Locale>,
    extra_headers: &serde_json::Map<String, serde_json::Value>,
) -> Option<crate::locale::Locale> {
    let locale = geo_locale?;
    if extra_headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("accept-language"))
    {
        return None;
    }
    Some(locale)
}

/// The `acceptLanguage` for `Network.setUserAgentOverride`, in the plain tag
/// form Chromium expects (it adds the quality weights itself).
#[cfg(test)]
fn geo_accept_language(
    geo_locale: Option<crate::locale::Locale>,
    extra_headers: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    language_locale(geo_locale, extra_headers).map(|l| l.cdp_accept_language())
}

/// Payload for `Network.setUserAgentOverride`. Without a country-derived
/// language the payload is exactly what it has always been, so the default
/// render sends byte-identical CDP traffic.
fn ua_override_params(user_agent: &str, accept_language: Option<&str>) -> serde_json::Value {
    let mut params = serde_json::json!({ "userAgent": user_agent });
    if let Some(al) = accept_language {
        params["acceptLanguage"] = serde_json::Value::String(al.to_string());
    }
    params
}

/// Client-hint metadata matching a Chrome `user_agent`, or `None` for any other
/// client: Firefox and Safari send no `Sec-CH-UA`, and Chromium forks list
/// brands of their own.
///
/// `Network.setUserAgentOverride` without `userAgentMetadata` makes Chrome drop
/// its client hints, so the request claims Chrome and carries none of the
/// headers Chrome sends, even when the UA is the browser's own string.
fn chrome_ua_metadata(user_agent: &str) -> Option<serde_json::Value> {
    if !is_browser_ua(user_agent)
        || [
            "Edg",
            "OPR/",
            "HeadlessChrome/",
            "SamsungBrowser/",
            "Vivaldi/",
            "YaBrowser/",
        ]
        .iter()
        .any(|t| user_agent.contains(t))
    {
        return None;
    }
    // Digits and dots only: Chrome answers the override with "Invalid brand
    // version string" when a hint holds a character a header cannot carry.
    let version = user_agent
        .split("Chrome/")
        .nth(1)?
        .split(' ')
        .next()
        .filter(|v| v.bytes().all(|b| b.is_ascii_digit() || b == b'.'))?;
    let major = version.split('.').next().filter(|m| !m.is_empty())?;
    // (platform, platformVersion, architecture)
    let (platform, platform_version, architecture) = if user_agent.contains("Android") {
        ("Android", "10.0.0", "")
    } else if user_agent.contains("Windows NT") {
        ("Windows", "10.0.0", "x86")
    } else if user_agent.contains("Macintosh") {
        ("macOS", "10.15.7", "x86")
    } else if user_agent.contains("Linux") {
        ("Linux", "", "x86")
    } else {
        return None;
    };
    let brands = |chrome: &str, other: &str| {
        serde_json::json!([
            { "brand": "Google Chrome", "version": chrome },
            { "brand": "Chromium", "version": chrome },
            { "brand": "Not_A Brand", "version": other },
        ])
    };
    Some(serde_json::json!({
        "brands": brands(major, "24"),
        "fullVersionList": brands(version, "24.0.0.0"),
        "platform": platform,
        "platformVersion": platform_version,
        "architecture": architecture,
        "bitness": if architecture.is_empty() { "" } else { "64" },
        "model": "",
        "mobile": user_agent.contains("Mobile"),
    }))
}

async fn connect_chrome_with_retry_inner(
    name: &str,
    configured_ws_url: &str,
    resolved_cache: &StdMutex<Option<String>>,
    page_timeout: Duration,
) -> CrwResult<CdpConnection> {
    let ws_url = resolve_ws_url_with_cache(configured_ws_url, resolved_cache, page_timeout).await?;
    match CdpConnection::connect(&ws_url, WS_CONNECT_TIMEOUT).await {
        Ok(conn) => Ok(conn),
        Err(e) => {
            tracing::warn!(
                renderer = name,
                error = %e,
                "CDP connect failed; invalidating cached ws_url and retrying once"
            );
            *resolved_cache.lock().unwrap() = None;
            let ws_url =
                resolve_ws_url_with_cache(configured_ws_url, resolved_cache, page_timeout).await?;
            CdpConnection::connect(&ws_url, WS_CONNECT_TIMEOUT).await
        }
    }
}

/// Bucket a `connect_with_retry` result into one of the Tier 0 outcome labels:
/// `ok`, `ws_handshake_timeout`, `version_probe_fail`, `ws_dial_fail`.
fn classify_connect_outcome(r: &CrwResult<CdpConnection>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(CrwError::Timeout(_)) => "ws_handshake_timeout",
        Err(CrwError::RendererError(msg)) if msg.contains("CDP discovery") => "version_probe_fail",
        Err(_) => "ws_dial_fail",
    }
}

/// Recognise commercial / browserless-style CDP endpoints that serve a
/// WebSocket directly and don't expose `/json/version`. Such URLs
/// either carry a `token=` query parameter or use a browser-named path
/// (`/chromium`, `/firefox`, `/webkit`).
fn is_browserless_direct_ws(url: &str) -> bool {
    if url.contains("token=") {
        return true;
    }
    url.contains("/chromium") || url.contains("/firefox") || url.contains("/webkit")
}

/// Rewrite the host:port of a WS URL to match the configured endpoint.
/// Chrome's /json/version returns "ws://127.0.0.1:9222/devtools/browser/..." but
/// from another container we need "ws://chrome:9222/devtools/browser/...".
fn rewrite_ws_host(discovered: &str, configured: &str) -> String {
    let conf_stripped = configured
        .trim_start_matches("ws://")
        .trim_start_matches("wss://");
    let conf_host_port = conf_stripped.split('/').next().unwrap_or(conf_stripped);

    let disc_stripped = discovered
        .trim_start_matches("ws://")
        .trim_start_matches("wss://");
    let disc_path = disc_stripped
        .find('/')
        .map(|i| &disc_stripped[i..])
        .unwrap_or("/");

    let scheme = if configured.starts_with("wss://") {
        "wss://"
    } else {
        "ws://"
    };
    format!("{scheme}{conf_host_port}{disc_path}")
}

/// Build the `Fetch.continueWithAuth` payload. Pure fn — testable without a
/// live CDP connection. When `creds` is `Some`, replies with
/// `ProvideCredentials`; when `None`, replies with `CancelAuth` (NOT `Default`,
/// which is ambiguous in headless and may pop a dialog in headed mode).
fn build_auth_response(request_id: &str, creds: Option<(&str, &str)>) -> serde_json::Value {
    match creds {
        Some((user, pass)) => serde_json::json!({
            "requestId": request_id,
            "authChallengeResponse": {
                "response": "ProvideCredentials",
                "username": user,
                "password": pass,
            },
        }),
        None => serde_json::json!({
            "requestId": request_id,
            "authChallengeResponse": { "response": "CancelAuth" },
        }),
    }
}

/// The credentials to answer one `Fetch.authRequired` with: the proxy's, and only
/// for a proxy's own challenge (`authChallenge.source == "Proxy"`).
fn challenge_creds<'a>(
    params: &serde_json::Value,
    creds: Option<&'a (String, String)>,
) -> Option<(&'a str, &'a str)> {
    let from_proxy = params
        .get("authChallenge")
        .and_then(|c| c.get("source"))
        .and_then(|s| s.as_str())
        == Some("Proxy");
    creds
        .filter(|_| from_proxy)
        .map(|(u, p)| (u.as_str(), p.as_str()))
}

/// Drive `Fetch.authRequired` events to supply DataImpulse credentials per
/// request. Mirrors `run_intercept_pump`'s shape (borrow `&CdpConnection`,
/// filter by `session_id`, exit on `Closed`).
///
/// `creds` is composed *per `fetch_inner` call* with the request's country
/// suffix already applied, captured by move into this future so concurrent
/// pool slots cannot cross-contaminate credentials.
///
/// This pump answers `Fetch.authRequired` only. `Fetch.requestPaused` is owned
/// by [`run_intercept_pump`], which now runs on every navigation, so answering
/// paused requests here too would double-continue them.
async fn run_auth_pump(
    conn: &CdpConnection,
    mut rx: broadcast::Receiver<CdpEvent>,
    creds: Option<(String, String)>,
    session_id: &str,
) {
    let cmd_timeout = Duration::from_secs(2);
    loop {
        let ev = match rx.recv().await {
            Ok(ev) => ev,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if ev.session_id.as_deref() != Some(session_id) {
            continue;
        }
        if ev.method != "Fetch.authRequired" {
            continue;
        }
        let request_id = ev
            .params
            .get("requestId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if request_id.is_empty() {
            continue;
        }
        // Proxy credentials answer only a proxy's challenge. A page's own 401
        // (source "Server") gets CancelAuth: any origin could otherwise ask for
        // Basic auth and read the proxy username and password.
        let creds_ref = challenge_creds(&ev.params, creds.as_ref());
        let payload = build_auth_response(&request_id, creds_ref);
        let _ = conn
            .send_recv(
                "Fetch.continueWithAuth",
                payload,
                Some(session_id),
                cmd_timeout,
            )
            .await;
    }
}

/// Why the browser may not make this request, or `None` to allow it.
///
/// The route layer validates only the URL the caller supplied. Everything the
/// page does afterwards — server redirects, `<meta refresh>`, JS navigation,
/// same-process iframes, XHR and `fetch` — is issued by the browser's own
/// network stack, so an interception handler is the only point where those
/// destinations can be checked. This is the CDP equivalent of what
/// [`crw_core::url_safety::safe_redirect_policy`] already does for the
/// HTTP-only tier.
async fn outbound_block_label(req_url: &str, ctx: &OutboundCtx) -> Option<&'static str> {
    let Ok(parsed) = url::Url::parse(req_url) else {
        // Chrome sends absolute, normalised URLs; anything we cannot parse is
        // anomalous, so fail closed.
        return Some(BLOCK_LABEL_POLICY);
    };
    // Schemes that never reach a socket. Failing them would break ordinary
    // pages for no gain. An allowlist, not "anything that is not http(s)":
    // `validate_safe_host` deliberately dropped the scheme rule, so this is the
    // only scheme gate left on this path.
    if matches!(parsed.scheme(), "data" | "blob" | "about") {
        return None;
    }
    // Cheap first: literal addresses and the hostname deny list, no DNS.
    //
    // `validate_safe_host`, not `validate_safe_url`: the URL-shape rules
    // (2048-char cap, scheme) belong at the route layer, where the caller chose
    // the URL. A signed CDN subresource past the cap is not an SSRF, and
    // failing it here would silently drop a legitimate request.
    if !matches!(parsed.scheme(), "http" | "https")
        || crw_core::url_safety::validate_safe_host(&parsed).is_err()
    {
        return Some(BLOCK_LABEL_POLICY);
    }
    let Some(port) = parsed.port_or_known_default() else {
        return Some(BLOCK_LABEL_POLICY);
    };
    let key = format!("{}:{port}", parsed.host_str().unwrap_or_default());
    // Per-render memo, not a process-wide cache with a TTL. One page emits many
    // requests to a handful of hosts (a github.com navigation pauses 14 requests
    // across 2 hosts), and re-resolving each one queues behind `RESOLVE_LIMIT`
    // for no benefit — the browser is reusing its own cached address anyway. The
    // rebinding window this opens is one page load, not a cache lifetime, which
    // is why a shared TTL cache was rejected.
    //
    // Only allow verdicts are memoised. A denial can come from a transient
    // resolver failure (SERVFAIL under load is the common failure mode, not a
    // stall), and latching that would block a legitimate host for the rest of
    // the render with no retry.
    if ctx.memo.lock().ok().and_then(|m| m.get(&key).copied()) == Some(true) {
        return None;
    }
    // Bounded end to end. `RESOLVE_LIMIT` is process-wide and FIFO-fair, so an
    // unbounded wait here would be a hang one layer below the pump: the handler
    // never answers its paused request and the page stalls to the nav budget.
    // Fails closed on expiry, which costs one subresource rather than the page.
    //
    // The budget is the tier's own navigation timeout, not a fixed constant. A
    // verdict that arrives after `Page.navigate` has already timed out cannot
    // help anyone: on the LightPanda tier that ceiling is 2.5s, so a longer
    // budget only converts renders that would have succeeded into failures.
    let classified = tokio::time::timeout(ctx.budget, async {
        // Two gates: a per-render one so a single page with hundreds of unique
        // hosts cannot occupy the whole process-wide pool and force fail-closed
        // denials in every other concurrent render, and the global one that
        // bounds total resolver load.
        let _render_permit = ctx.render_limit.acquire().await;
        let _permit = RESOLVE_LIMIT.acquire().await;
        crw_core::url_safety::classify_safe_host_resolved(&parsed).await
    })
    .await;
    match classified {
        Ok(Ok(())) => {
            if let Ok(mut m) = ctx.memo.lock() {
                m.insert(key, true);
            }
            None
        }
        // A destination that resolved into a blocked range is a policy call and
        // stays labelled as one. Reporting it as "we could not check" would hide
        // the thing this guard exists to surface — a rebinding attempt is public
        // at the route layer and internal by the time the browser asks — and
        // would route it into the caller-refund path below.
        Ok(Err(crw_core::url_safety::HostRejection::Policy(_))) => Some(BLOCK_LABEL_POLICY),
        // We could not establish where this points: resolver error, or the check
        // ran out of budget. That is our failure, not the caller's, so record it
        // and let the caller-facing error say so rather than blaming the origin:
        // both tiers share one resolver, so a brown-out otherwise reads as "the
        // target is unreachable", gets a 422 and a refund, and never trips the
        // 5xx watchdog.
        //
        // Scoped to the navigated origin. A parked ad or analytics host that no
        // longer resolves is common, and letting it relabel the render would
        // deny a refund for an origin the caller really could not reach.
        Ok(Err(crw_core::url_safety::HostRejection::Unresolved(_))) | Err(_) => {
            if parsed.host_str().is_some_and(|h| h == ctx.doc_host) {
                ctx.unresolved
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Some(BLOCK_LABEL_UNRESOLVED)
        }
    }
}

/// Per-render state the destination check needs.
struct OutboundCtx {
    memo: ResolveMemo,
    /// One render's share of [`RESOLVE_LIMIT`].
    render_limit: tokio::sync::Semaphore,
    /// Ceiling on one check, taken from the tier's navigation timeout.
    budget: Duration,
    /// Host of the URL being navigated. Only this host's failures may relabel
    /// the render as our own failure.
    doc_host: String,
    /// Set when a check failed because our own resolver could not answer.
    unresolved: std::sync::atomic::AtomicBool,
    /// Frame id of the page's main frame (Chrome uses the target id).
    main_frame_id: String,
    /// Set when the policy refused the main frame's own document: the page
    /// navigated, or was redirected, into a blocked destination.
    refused_document: std::sync::atomic::AtomicBool,
    /// URL of the main frame's latest document request (the requested URL
    /// until the first one is paused, then each redirect hop). The list
    /// blocklist decides third-party against it for main-frame requests only;
    /// iframes and workers get an empty page URL, which makes the list skip.
    page_url: StdMutex<String>,
}

/// Host verdicts already decided during one render. See [`outbound_allowed`].
type ResolveMemo = Arc<StdMutex<HashMap<String, bool>>>;

/// Paused requests the pump has not answered yet, as `(session id, request id)`.
type Outstanding = Arc<StdMutex<std::collections::HashSet<(String, String)>>>;

/// The destination is inside a range or on a host we refuse to reach.
const BLOCK_LABEL_POLICY: &str = "outbound";
/// The destination could not be proved safe: resolver error or budget expiry.
const BLOCK_LABEL_UNRESOLVED: &str = "outbound_unresolved";
/// A child target we deliberately left running without its own interception,
/// because the page session already pauses everything it can ask for.
const BLOCK_LABEL_WORKER_RESUMED: &str = "child_worker_resumed";

/// A child target we resumed but could not un-pause. It is still frozen, so it
/// is closed rather than left to stall the render.
const BLOCK_LABEL_RESUME_FAILED: &str = "child_resume_failed";

/// JSON-RPC "method not found". Chrome answers `Fetch.enable` with this on a
/// session whose target does not implement the Fetch domain at all.
/// `send_recv` stringifies the whole CDP error object, so the code survives
/// into the message; matching it is what separates "this target can never be
/// intercepted" from "we failed to intercept a target that supports it".
const CDP_METHOD_NOT_FOUND: &str = "\"code\":-32601";

/// True when the error object carries exactly code -32601.
///
/// Anchored on the character after the number, because a bare `contains` also
/// matches any code that merely STARTS with those digits (-326011 and friends).
/// Chrome does not emit one today, and this is the difference between a guard
/// and a decoration.
fn is_method_not_found(error: &str) -> bool {
    error
        .match_indices(CDP_METHOD_NOT_FOUND)
        .any(|(i, m)| matches!(error.as_bytes().get(i + m.len()), Some(b',') | Some(b'}')))
}

/// What to do with an auto-attached child whose `Fetch.enable` did not take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildAction {
    /// Let it run. Only for a target whose traffic the page session already sees.
    Resume,
    /// Close it. A target that can carry an unchecked request must not run.
    Close,
}

/// Decide from the target type and the CDP error.
///
/// Measured against the Chromium build production runs (150.0.7871.47): a
/// dedicated `worker` answers `Fetch.enable` with `-32601` in about 12ms, and
/// every Fetch-domain request it then makes (`fetch`, `XMLHttpRequest`,
/// `importScripts`, `EventSource`, `caches.add`, a nested worker's `fetch`, and
/// the same from inside a cross-site iframe) pauses on the PAGE session and is
/// answered by the same destination check as the page's own traffic. So the
/// worker is guarded whether or not its own session has the domain, and closing
/// it only breaks pages that need it.
///
/// Exactly `"worker"`, never a "worker family" match, and never on any other
/// error. `shared_worker` traffic pauses on NO session, and a `service_worker`
/// attaches to the page session while its `fetch` stays invisible there, so
/// resuming either would hand a scraped page an unchecked request channel. An
/// unknown, empty or absent type closes, which is the fail-closed default.
pub fn child_enable_failure_action(target_type: &str, error: &str) -> ChildAction {
    if target_type == "worker" && is_method_not_found(error) {
        ChildAction::Resume
    } else {
        ChildAction::Close
    }
}

/// One render's share of [`RESOLVE_LIMIT`]. Small enough that a page with
/// hundreds of unique hosts cannot park the whole global pool, large enough
/// that an ordinary page's handful of distinct hosts never queues.
const PER_RENDER_RESOLVE_LIMIT: usize = 8;

/// Process-wide ceiling on concurrent destination lookups.
///
/// Every render on every tier now pauses every request, so without a global
/// bound a few hundred concurrent scrapes would put an unbounded number of
/// `getaddrinfo` calls on the shared blocking pool, which HTML extraction and
/// PDF parsing also use. Bounding here rather than per pump keeps the receiver
/// loop free to keep draining CDP events: a pump that stops reading its
/// broadcast channel starts dropping `Fetch.requestPaused` events, and a
/// dropped one is never answered.
static RESOLVE_LIMIT: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(256));

/// Out-of-process iframes that get the consent script, per render. The
/// bootstrap's frame table keeps at most this many frames, so a frame past it
/// would run the script and never be counted; a page with dozens of ad frames
/// would also pay a bundle injection for each.
const CONSENT_FRAME_LIMIT: usize = 16;

/// The consent script for a newly attached child, or `None`: only iframes, and
/// only while fewer than [`CONSENT_FRAME_LIMIT`] have been given it. `used`
/// counts the slots taken.
fn consent_frame_script(
    script: Option<&'static str>,
    child_type: &str,
    used: &mut usize,
) -> Option<&'static str> {
    let script = script.filter(|_| child_type == "iframe" && *used < CONSENT_FRAME_LIMIT)?;
    *used += 1;
    Some(script)
}

/// Answer every `Fetch.requestPaused` event: validate the destination, apply
/// the ad/resource blocklist when one is configured, then continue or fail
/// (`BlockedByClient`). Runs forever until cancelled (the future is dropped
/// when the work future completes inside `tokio::select!`).
///
/// `blocklist` is `None` when resource interception is configured off for this
/// URL; the destination check still runs, because it is what keeps the browser
/// from being driven into the operator's own network.
///
/// Concurrency: handlers run in a bounded `FuturesUnordered` rather than inline.
/// The destination check can cost a DNS lookup, and the event receiver must not
/// block on it: the broadcast ring is shared with every other CDP event, and a
/// `Lagged` drop of a `Fetch.requestPaused` is unrecoverable — that request is
/// never answered and hangs until the navigation budget expires. Saturation
/// applies backpressure instead of failing requests; answering our own
/// saturation with `failRequest` would drop real subresources and surface as a
/// badly rendered page rather than as an error.
async fn run_intercept_pump(
    conn: &CdpConnection,
    mut rx: broadcast::Receiver<CdpEvent>,
    blocklist: Option<&Blocklist>,
    session_id: &str,
    ctx: &OutboundCtx,
    outstanding: &Outstanding,
    consent_script: Option<&'static str>,
) {
    use futures::future::{BoxFuture, FutureExt};
    use futures::stream::{FuturesUnordered, StreamExt};

    let cmd_timeout = Duration::from_secs(2);
    // Boxed because two differently-shaped handlers share the set: enabling
    // interception on a newly attached child target, and answering a paused
    // request.
    let mut in_flight: FuturesUnordered<BoxFuture<'_, ()>> = FuturesUnordered::new();
    // Child sessions auto-attached under our page target (out-of-process
    // iframes, workers). Their requests carry their own session id, so they
    // have to be recognised as ours, and only ours: answering a session we did
    // not attach risks double-continuing a request another consumer owns.
    let mut child_sessions: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut consent_frames = 0usize;

    loop {
        // No hard in-flight cap: a cap that makes this loop stop calling
        // `rx.recv()` is how `Fetch.requestPaused` events get dropped, and a
        // dropped one hangs its request until the navigation budget expires.
        // Resolver load is bounded globally by `RESOLVE_LIMIT` instead.
        //
        // Deliberately not `biased`: preferring the receiver would let a busy
        // event stream starve the handlers, and a handler that never runs is a
        // request that is never answered. Fair polling keeps both moving. An
        // empty set yields `None`, which disables that branch.
        let received = tokio::select! {
            ev = rx.recv() => ev,
            Some(()) = in_flight.next() => continue,
        };
        let ev = match received {
            Ok(ev) => ev,
            Err(broadcast::error::RecvError::Lagged(dropped)) => {
                // Neither loss is recoverable here. A missed
                // `Fetch.requestPaused` leaves that request paused until the
                // target closes, which is fail-closed but costs the subresource;
                // a missed `Target.attachedToTarget` leaves that child paused for
                // the rest of the render, because nothing else sends
                // `Runtime.runIfWaitingForDebugger`. Make it visible rather than
                // silent.
                tracing::warn!(
                    dropped,
                    "CDP event backlog overflowed; a paused request or child target may stall"
                );
                crw_core::metrics::metrics()
                    .chrome_blocked_requests_total
                    .with_label_values(&["event_lag"])
                    .inc();
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        // A child target attached under our page: enable interception on it too,
        // otherwise its requests never pause. This is what covers an
        // out-of-process iframe, whose navigation belongs to its own target and
        // would otherwise render into a screenshot unchecked. Browser-scope
        // targets (service workers) still do not attach to a page session and
        // remain outside this; on LightPanda they are covered by
        // `--block-private-networks` instead.
        let attach_parent_is_ours = ev
            .session_id
            .as_deref()
            .is_some_and(|s| s == session_id || child_sessions.contains(s));
        if ev.method == "Target.attachedToTarget" && attach_parent_is_ours {
            if let Some(child) = ev.params.get("sessionId").and_then(|v| v.as_str()) {
                child_sessions.insert(child.to_string());
                let child = child.to_string();
                let child_target = ev
                    .params
                    .get("targetInfo")
                    .and_then(|t| t.get("targetId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                // Absent or malformed `targetInfo` yields "", which
                // `child_enable_failure_action` treats as "close": the default
                // has to be the guarded one.
                let child_type = ev
                    .params
                    .get("targetInfo")
                    .and_then(|t| t.get("type"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let consent_script =
                    consent_frame_script(consent_script, &child_type, &mut consent_frames);
                in_flight.push(
                    async move {
                        // The child is attached paused, so its FIRST request —
                        // the one that matters, an out-of-process iframe's own
                        // navigation — cannot outrun this. It is resumed only
                        // once interception is on; if interception could not be
                        // turned on, the target is closed instead of resumed,
                        // because resuming it would run an unvalidated frame and
                        // leaving it paused would stall the render.
                        let enabled = conn
                            .send_recv(
                                "Fetch.enable",
                                serde_json::json!({ "patterns": [{ "urlPattern": "*" }] }),
                                Some(&child),
                                cmd_timeout,
                            )
                            .await;
                        if let Err(enable_err) = enabled {
                            let err = enable_err.to_string();
                            // A dedicated worker has no Fetch domain to enable,
                            // and does not need one: every Fetch-domain request
                            // it makes pauses on the PAGE session, so it is
                            // already behind the destination check. Closing it
                            // is what breaks the page. Anything else, including
                            // a worker that failed for some OTHER reason, is
                            // still closed.
                            let mut label = "child_unguarded";
                            if child_enable_failure_action(&child_type, &err)
                                == ChildAction::Resume
                            {
                                // Deliberately NO `Target.setAutoAttach` here.
                                // It succeeds on a worker session and does
                                // cascade, but a nested worker's requests
                                // already pause on the page session, so it
                                // guards nothing, while every extra attach
                                // event it manufactures is one more child that
                                // hangs for the whole render if the broadcast
                                // ring drops it.
                                //
                                // Counted only once the browser has actually
                                // taken the resume. Counting before the call
                                // would report a worker as running while it sat
                                // paused for the rest of the render, which is
                                // the very hang this branch exists to remove.
                                let resumed = conn
                                    .send_recv(
                                        "Runtime.runIfWaitingForDebugger",
                                        serde_json::json!({}),
                                        Some(&child),
                                        cmd_timeout,
                                    )
                                    .await
                                    .is_ok();
                                if resumed {
                                    crw_core::metrics::metrics()
                                        .chrome_blocked_requests_total
                                        .with_label_values(&[BLOCK_LABEL_WORKER_RESUMED])
                                        .inc();
                                    // Routine: every page that starts a worker
                                    // reaches this. `warn!` here fired 1014
                                    // times in 37 hours and told an operator
                                    // nothing.
                                    tracing::debug!(
                                        target_id = %child_target,
                                        target_type = %child_type,
                                        error = %err,
                                        "child target has no Fetch domain; resuming it under the page session's interception"
                                    );
                                    return;
                                }
                                // Still paused at start, so it will never run.
                                // Fall through and close it, which is what
                                // happened before this branch existed, and count
                                // it apart so a rise here is visible instead of
                                // hiding inside the resume total.
                                label = BLOCK_LABEL_RESUME_FAILED;
                            }
                            crw_core::metrics::metrics()
                                .chrome_blocked_requests_total
                                .with_label_values(&[label])
                                .inc();
                            tracing::warn!(
                                target_id = %child_target,
                                target_type = %child_type,
                                outcome = label,
                                error = %err,
                                "child target could not be guarded or resumed; closing it"
                            );
                            let closed = !child_target.is_empty()
                                && conn
                                    .send_recv(
                                        "Target.closeTarget",
                                        serde_json::json!({ "targetId": child_target }),
                                        None,
                                        cmd_timeout,
                                    )
                                    .await
                                    .is_ok();
                            if !closed {
                                // Deliberately still not resumed: that would run
                                // an unchecked target. The child stays frozen,
                                // which costs this frame and at worst burns the
                                // nav budget. Counted so the trade-off is visible
                                // rather than silent.
                                crw_core::metrics::metrics()
                                    .chrome_blocked_requests_total
                                    .with_label_values(&["child_stuck"])
                                    .inc();
                            }
                            return;
                        }
                        // A cross-site iframe is its own process, so the page-level
                        // new-document script never reaches it. A consent dialog
                        // served from such a frame is found only if the script is
                        // injected here, while the child is still paused. Iframes
                        // only, at most `CONSENT_FRAME_LIMIT` per render; best-effort,
                        // the frame just goes undetected.
                        if let Some(script) = consent_script
                            && conn
                                .send_recv(
                                    "Page.enable",
                                    serde_json::json!({}),
                                    Some(&child),
                                    cmd_timeout,
                                )
                                .await
                                .is_ok()
                            && conn
                                .send_recv(
                                    "Page.addScriptToEvaluateOnNewDocument",
                                    serde_json::json!({ "source": script }),
                                    Some(&child),
                                    cmd_timeout,
                                )
                                .await
                                .is_ok()
                        {
                            crate::consent::CHILD_INJECTIONS
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        // Auto-attach does not cascade, so ask the child to
                        // attach ITS children too; otherwise an iframe nested
                        // inside an out-of-process iframe never surfaces.
                        let _ = conn
                            .send_recv(
                                "Target.setAutoAttach",
                                serde_json::json!({
                                    "autoAttach": true,
                                    "waitForDebuggerOnStart": true,
                                    "flatten": true,
                                }),
                                Some(&child),
                                cmd_timeout,
                            )
                            .await;
                        let _ = conn
                            .send_recv(
                                "Runtime.runIfWaitingForDebugger",
                                serde_json::json!({}),
                                Some(&child),
                                cmd_timeout,
                            )
                            .await;
                    }
                    .boxed(),
                );
            }
            continue;
        }
        // An alert, confirm or prompt stops the page, and every evaluate after
        // it, until someone answers. Answer it the way a person would, after
        // a moment; pages time how long a dialog stays open.
        if ev.method == "Page.javascriptDialogOpening"
            && ev.session_id.as_deref() == Some(session_id)
        {
            in_flight.push(
                async move {
                    tokio::time::sleep(DIALOG_ANSWER_DELAY).await;
                    let _ = conn
                        .send_recv(
                            "Page.handleJavaScriptDialog",
                            serde_json::json!({ "accept": true }),
                            Some(session_id),
                            cmd_timeout,
                        )
                        .await;
                }
                .boxed(),
            );
            continue;
        }
        if ev.method != "Fetch.requestPaused" {
            continue;
        }
        let event_session = ev.session_id.clone().unwrap_or_default();
        if event_session != session_id && !child_sessions.contains(&event_session) {
            continue;
        }
        let request_id = ev
            .params
            .get("requestId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if request_id.is_empty() {
            continue;
        }
        let resource_type = ev
            .params
            .get("resourceType")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let req_url = ev
            .params
            .get("request")
            .and_then(|r| r.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        // Every paused request is recorded before a handler takes it, and
        // removed once answered. Teardown fails whatever is left: dropping a
        // handler mid-check would otherwise leave the request paused, and
        // `Fetch.disable` auto-continues paused requests, turning an unfinished
        // check into an allow.
        if let Ok(mut o) = outstanding.lock() {
            o.insert((event_session.clone(), request_id.clone()));
        }

        // Blocklist first: a blocked request never leaves the browser, so there
        // is no destination to validate and no lookup to pay for.
        // The page's own document request (navigation or redirect hop), as
        // opposed to a subresource or an iframe: refusing it decides the render.
        let main_frame = event_session == session_id
            && ev.params.get("frameId").and_then(|v| v.as_str())
                == Some(ctx.main_frame_id.as_str());
        let main_document = main_frame && resource_type == "Document";
        // The list judges a request against the top page, so it only sees the
        // main frame's own requests: an iframe or worker would be judged
        // against the wrong site. An empty page URL makes the list skip.
        let page_url = match ctx.page_url.lock() {
            Ok(mut current) => {
                if main_document {
                    current.clone_from(&req_url);
                }
                if main_frame {
                    current.clone()
                } else {
                    String::new()
                }
            }
            Err(_) => String::new(),
        };
        let blocked_by_list = blocklist
            .and_then(|list| list.should_block(resource_type, &req_url, &page_url))
            .map(|reason| match reason {
                BlockReason::ResourceType => "resource_type",
                BlockReason::Host => "host",
                BlockReason::List => "list",
            });

        in_flight.push(
            async move {
                let block_label = match blocked_by_list {
                    Some(label) => Some(label),
                    None => outbound_block_label(&req_url, ctx).await,
                };
                if main_document && block_label == Some(BLOCK_LABEL_POLICY) {
                    ctx.refused_document
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                let (method, params) = match block_label {
                    Some(label) => {
                        crw_core::metrics::metrics()
                            .chrome_blocked_requests_total
                            .with_label_values(&[label])
                            .inc();
                        (
                            "Fetch.failRequest",
                            serde_json::json!({
                                "requestId": request_id,
                                "errorReason": "BlockedByClient",
                            }),
                        )
                    }
                    None => (
                        "Fetch.continueRequest",
                        serde_json::json!({ "requestId": request_id }),
                    ),
                };
                // Answer on the session the event arrived on, which for a child
                // target is not ours.
                // Forget it only once the browser actually took the answer. A
                // `failRequest` that timed out or hit a closed socket leaves the
                // request paused, and dropping the record here would hand it to
                // `Fetch.disable`, which continues paused requests: the same
                // fail-open one layer down. Teardown re-answering an already
                // answered id is harmless, CDP just reports an unknown
                // interception id.
                let answered = conn
                    .send_recv(method, params, Some(&event_session), cmd_timeout)
                    .await
                    .is_ok();
                if answered && let Ok(mut o) = outstanding.lock() {
                    o.remove(&(event_session, request_id));
                }
            }
            .boxed(),
        );
    }
}

/// Capture XHR/fetch JSON responses for fallback extraction.
///
/// Subscribes to CDP events and, for every `Network.responseReceived` whose
/// MIME and status look like API content, calls `Network.getResponseBody` and
/// appends the result. Bounded by `NET_CAPTURE_MAX_BODIES` and
/// `NET_CAPTURE_MAX_TOTAL_BYTES` so a chatty page can't blow memory.
///
/// Never returns under normal operation; the broadcast `Closed` arm exits.
/// Designed to run in `tokio::select!` alongside the main work future.
async fn run_network_capture_pump(
    conn: &CdpConnection,
    mut rx: broadcast::Receiver<CdpEvent>,
    sink: Arc<Mutex<Vec<CapturedNetworkResponse>>>,
    session_id: &str,
) {
    let mut total_bytes = 0usize;
    loop {
        let ev = match rx.recv().await {
            Ok(ev) => ev,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if ev.method != "Network.responseReceived" {
            continue;
        }
        if ev.session_id.as_deref() != Some(session_id) {
            continue;
        }
        // Skip the main document — already in `html` field.
        let resource_type = ev.params.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(resource_type, "XHR" | "Fetch") {
            continue;
        }
        let response = match ev.params.get("response") {
            Some(v) => v,
            None => continue,
        };
        let status = response
            .get("status")
            .and_then(|s| s.as_f64())
            .map(|s| s as u16)
            .unwrap_or(0);
        if !(200..300).contains(&status) {
            continue;
        }
        let mime = response
            .get("mimeType")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !is_capturable_mime(mime) {
            continue;
        }
        // Drop tiny payloads early using Content-Length when available.
        let advertised_len = response
            .get("headers")
            .and_then(|h| h.get("Content-Length").or_else(|| h.get("content-length")))
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<usize>().ok());
        if let Some(len) = advertised_len
            && len < NET_CAPTURE_MIN_BODY_SIZE
        {
            continue;
        }
        // Caps before issuing the round-trip.
        {
            let cur = sink.lock().await;
            if cur.len() >= NET_CAPTURE_MAX_BODIES {
                continue;
            }
        }
        if total_bytes >= NET_CAPTURE_MAX_TOTAL_BYTES {
            continue;
        }
        let request_id = ev
            .params
            .get("requestId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if request_id.is_empty() {
            continue;
        }
        let url = response
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let body_resp = match conn
            .send_recv(
                "Network.getResponseBody",
                serde_json::json!({ "requestId": request_id }),
                Some(session_id),
                NET_CAPTURE_GETBODY_TIMEOUT,
            )
            .await
        {
            Ok(v) => v,
            Err(_) => continue,
        };
        let body = body_resp.get("body").and_then(|v| v.as_str()).unwrap_or("");
        let base64 = body_resp
            .get("base64Encoded")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if base64 || body.len() < NET_CAPTURE_MIN_BODY_SIZE {
            continue;
        }
        let captured = CapturedNetworkResponse {
            url,
            request_id,
            status,
            mime_type: Some(mime.to_string()),
            body_size_bytes: body.len(),
            body: Some(body.to_string()),
        };
        total_bytes += captured.body_size_bytes;
        sink.lock().await.push(captured);
    }
}

/// Most matched responses waiting for `loadingFinished` at once.
const NET_MATCH_MAX_PENDING: usize = 200;

/// What one render captured: the extraction fallback's responses, and the
/// `network` format's matched ones with a count of the matches it lost.
#[derive(Debug, Default)]
struct CdpCaptures {
    responses: Vec<CapturedNetworkResponse>,
    network: Vec<NetworkResponse>,
    network_missed: usize,
    /// How the cookie banner step ended; `Some` only on `dismissCookies` renders.
    cookie_consent: Option<crw_core::types::CookieConsent>,
}

impl CdpCaptures {
    /// The one warning that says a `network` result is partial, so a lost
    /// match never reads as "nothing matched".
    fn missed_warning(&self) -> Option<String> {
        (self.network_missed > 0).then(|| {
            format!(
                "network capture incomplete: at least {} matched response(s) not returned",
                self.network_missed
            )
        })
    }
}

/// Shared between the matched-capture pump and the render that owns it.
/// `outstanding` is what the pump still holds (waiting for `loadingFinished`
/// or a body read); whatever is left when the pump is dropped was lost.
#[derive(Debug, Default)]
struct MatchedCapture {
    network: Vec<NetworkResponse>,
    missed: usize,
    outstanding: usize,
}

/// A matched response waiting for its body.
struct PendingMatch {
    url: String,
    status: u16,
    mime: Option<String>,
    /// Decoded bytes seen so far (`Network.dataReceived`). `encodedDataLength`
    /// is the transfer size, so a compressed body is judged on this instead.
    decoded: usize,
}

/// Boxed so the pump can name the type of its in-flight reads.
fn read_matched_body<'a>(
    conn: &'a CdpConnection,
    session_id: &'a str,
    request_id: String,
    pending: PendingMatch,
) -> futures::future::BoxFuture<'a, (PendingMatch, CrwResult<serde_json::Value>)> {
    Box::pin(async move {
        let res = conn
            .send_recv(
                "Network.getResponseBody",
                serde_json::json!({ "requestId": request_id }),
                Some(session_id),
                NET_MATCH_GETBODY_TIMEOUT,
            )
            .await;
        (pending, res)
    })
}

/// Capture the responses whose URL matches the request's `networkUrls`, for
/// the `network` format. Separate from [`run_network_capture_pump`], whose
/// filter and caps feed extraction and stay as they are.
///
/// A match is remembered on `responseReceived` and read on `loadingFinished`,
/// when its body is complete. Any status, MIME type and size up to the
/// per-body cap is kept; a binary body comes back base64. A read slot and its
/// share of the byte budget are taken before `getResponseBody` is sent, so at
/// most [`network::MAX_RESPONSES`] reads are ever in flight.
///
/// When `stop` flips, no new response is taken; the pump finishes what it
/// holds and returns. The caller bounds that drain.
async fn run_matched_capture_pump(
    conn: &CdpConnection,
    mut rx: broadcast::Receiver<CdpEvent>,
    patterns: Arc<[String]>,
    session_id: &str,
    mut stop: tokio::sync::watch::Receiver<bool>,
    out: Arc<StdMutex<MatchedCapture>>,
) {
    use futures::stream::{FuturesUnordered, StreamExt};
    let mut pending: HashMap<String, PendingMatch> = HashMap::new();
    let mut reads: FuturesUnordered<
        futures::future::BoxFuture<'_, (PendingMatch, CrwResult<serde_json::Value>)>,
    > = FuturesUnordered::new();
    let mut slots = 0usize;
    let mut bytes = 0usize;
    // Bytes promised to reads still in flight, so their sum stays in budget too.
    let mut reserved = 0usize;
    let mut stopping = false;
    let mut closed = false;
    let mut missed = 0usize;
    loop {
        if let Ok(mut o) = out.lock() {
            o.missed = missed;
            o.outstanding = pending.len() + reads.len();
        }
        if (stopping || closed) && pending.is_empty() && reads.is_empty() {
            return;
        }
        tokio::select! {
            biased;
            Some((m, res)) = reads.next(), if !reads.is_empty() => {
                reserved = reserved.saturating_sub(m.decoded);
                // A 204/304 has no body to read, and Chrome may say so with an
                // error: that is an empty body, not a lost response.
                let no_body = matches!(m.status, 204 | 304);
                let body = res.ok().and_then(|v| {
                    let base64 = v.get("base64Encoded").and_then(|b| b.as_bool()).unwrap_or(false);
                    v.get("body").and_then(|b| b.as_str()).map(|b| (b.to_string(), base64))
                }).or_else(|| no_body.then(|| (String::new(), false)));
                match body {
                    Some((body, base64))
                        if body.len() <= network::MAX_BODY_BYTES
                            && bytes + body.len() <= network::MAX_TOTAL_BYTES =>
                    {
                        bytes += body.len();
                        if let Ok(mut o) = out.lock() {
                            o.network.push(NetworkResponse {
                                url: m.url,
                                status: m.status,
                                content_type: m.mime,
                                body,
                                encoding: if base64 {
                                    network::NetworkEncoding::Base64
                                } else {
                                    network::NetworkEncoding::Utf8
                                },
                            });
                        }
                    }
                    _ => {
                        missed += 1;
                        slots = slots.saturating_sub(1);
                    }
                }
            }
            // Ahead of `stop` on purpose: with `biased`, every event already
            // queued is handled before a stop is seen, so a response that
            // finished while the page work was ending is still read.
            ev = rx.recv(), if !closed => {
                let ev = match ev {
                    Ok(ev) => ev,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Dropped events may have held a match; say so.
                        missed += 1;
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        missed += pending.len();
                        pending.clear();
                        closed = true;
                        continue;
                    }
                };
                if ev.session_id.as_deref() != Some(session_id) {
                    continue;
                }
                let request_id = ev.params.get("requestId").and_then(|v| v.as_str()).unwrap_or("");
                match ev.method.as_str() {
                    "Network.responseReceived" if !stopping && !request_id.is_empty() => {
                        // A CORS preflight is the browser's, not the page's.
                        if ev.params.get("type").and_then(|t| t.as_str()) == Some("Preflight") {
                            continue;
                        }
                        let Some(resp) = ev.params.get("response") else { continue };
                        let url = resp.get("url").and_then(|v| v.as_str()).unwrap_or("");
                        if !network::matches_any(url, &patterns) {
                            continue;
                        }
                        if pending.len() >= NET_MATCH_MAX_PENDING {
                            missed += 1;
                            continue;
                        }
                        pending.insert(
                            request_id.to_string(),
                            PendingMatch {
                                url: url.to_string(),
                                status: resp.get("status").and_then(|s| s.as_f64()).map_or(0, |s| s as u16),
                                mime: resp
                                    .get("mimeType")
                                    .and_then(|v| v.as_str())
                                    .filter(|m| !m.is_empty())
                                    .map(str::to_string),
                                decoded: 0,
                            },
                        );
                    }
                    "Network.dataReceived" => {
                        if let Some(m) = pending.get_mut(request_id) {
                            let n = ev.params.get("dataLength").and_then(|v| v.as_f64()).map_or(0, |n| n as usize);
                            m.decoded = m.decoded.saturating_add(n);
                        }
                    }
                    "Network.loadingFinished" => {
                        let Some(m) = pending.remove(request_id) else { continue };
                        let size = ev
                            .params
                            .get("encodedDataLength")
                            .and_then(|v| v.as_f64())
                            .map_or(0, |n| n as usize)
                            .max(m.decoded);
                        if slots >= network::MAX_RESPONSES
                            || size > network::MAX_BODY_BYTES
                            || bytes + reserved + size > network::MAX_TOTAL_BYTES
                        {
                            missed += 1;
                            continue;
                        }
                        slots += 1;
                        reserved += size;
                        let mut m = m;
                        // From here `decoded` holds the reservation to release.
                        m.decoded = size;
                        reads.push(read_matched_body(conn, session_id, request_id.to_string(), m));
                    }
                    "Network.loadingFailed" if pending.remove(request_id).is_some() => {
                        missed += 1;
                    }
                    _ => {}
                }
            }
            changed = stop.changed(), if !stopping => {
                // A dropped sender means the render is gone: stop as well.
                let _ = changed;
                stopping = true;
            }
        }
    }
}

/// Cheap tracker for in-flight network requests. Updated from CDP
/// `Network.requestWillBeSent` / `loadingFinished` / `loadingFailed` events.
/// Used by the SPA poll as an alternate "page settled" signal.
#[derive(Debug)]
struct NetworkActivityTracker {
    /// Net in-flight count. Saturated at 0 in `is_idle` because event ordering
    /// can briefly drive the counter negative (a `loadingFinished` for a
    /// request whose `requestWillBeSent` was missed during pump startup).
    in_flight: AtomicI64,
    /// Wall-clock ms of the last request start/end. Used to gate idle on a
    /// quiet-period — `in_flight == 0` alone fires too early on SPAs that
    /// haven't kicked off their first XHR yet.
    last_change_ms: AtomicI64,
    /// The frame the idle pump adopted as the main frame. Read by
    /// [`Self::budget_settled`] and the `nav budget hit` log line; the pump's
    /// adoption logic is unchanged.
    adopted_frame: std::sync::OnceLock<String>,
}

impl NetworkActivityTracker {
    fn new() -> Self {
        Self {
            in_flight: AtomicI64::new(0),
            last_change_ms: AtomicI64::new(now_unix_ms()),
            adopted_frame: std::sync::OnceLock::new(),
        }
    }

    /// Whether a page whose nav budget just fired had in fact finished: the
    /// tracker is counting the frame `Page.navigate` reported (so it is the
    /// top-level document, not an iframe or nothing at all) and that frame's
    /// network has been idle for `quiet_ms`. Labelling only: decisions keep
    /// reading `truncated`, so a wrong answer here can mislabel a page but
    /// never change its content.
    fn budget_settled(&self, nav_frame: Option<&str>, quiet_ms: i64) -> bool {
        nav_frame.is_some()
            && self.adopted_frame.get().map(String::as_str) == nav_frame
            && self.is_idle(quiet_ms)
    }

    fn record_request_start(&self) {
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        self.last_change_ms.store(now_unix_ms(), Ordering::Relaxed);
    }

    fn record_request_end(&self) {
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        self.last_change_ms.store(now_unix_ms(), Ordering::Relaxed);
    }

    /// Page is "network-idle" once the in-flight count hit zero and stayed
    /// there for at least `quiet_ms`.
    fn is_idle(&self, quiet_ms: i64) -> bool {
        if self.in_flight.load(Ordering::Relaxed) > 0 {
            return false;
        }
        let elapsed = now_unix_ms() - self.last_change_ms.load(Ordering::Relaxed);
        elapsed >= quiet_ms
    }

    /// networkAlmostIdle: ≤ `max_inflight` in-flight requests sustained for
    /// `quiet_ms`. `is_idle` is this with max_inflight=0 (networkIdle). The
    /// quiet-period guard means a request that JUST started keeps us non-settled,
    /// so a freshly-navigated SPA isn't declared settled before its XHRs fire.
    fn is_settled(&self, quiet_ms: i64, max_inflight: i64) -> bool {
        if self.in_flight.load(Ordering::Relaxed) > max_inflight {
            return false;
        }
        let elapsed = now_unix_ms() - self.last_change_ms.load(Ordering::Relaxed);
        elapsed >= quiet_ms
    }
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Drains CDP events to maintain `tracker`'s in-flight counter. Long-lived
/// like the other pumps; exits when the broadcast closes.
async fn run_network_idle_pump(
    mut rx: broadcast::Receiver<CdpEvent>,
    tracker: Arc<NetworkActivityTracker>,
    session_id: &str,
) {
    // Count only MAIN-FRAME requests toward in-flight. A chatty ad/analytics
    // iframe holding ≥3 persistent requests otherwise keeps the global counter
    // above the networkAlmostIdle threshold forever, burning the full ceiling.
    // NOTE: a tighter FIRST-PARTY (eTLD+1) filter was tried to also ignore
    // in-main-frame third-party tracker/widget chatter (columbusjack-class
    // ceiling burns) but REVERTED — it truncated pages whose content loads from a
    // third-party CDN/API (bench: +2 failures, content drops every run). Like
    // DOM-stable/DCL, exiting before ALL the page's requests settle truncates
    // late-arriving content. `loadingFinished/Failed` carry only requestId, so
    // track which requestIds belong to the main frame.
    let mut main_frame: Option<String> = None;
    let mut main_reqs: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        let ev = match rx.recv().await {
            Ok(ev) => ev,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if ev.session_id.as_deref() != Some(session_id) {
            continue;
        }
        match ev.method.as_str() {
            "Network.requestWillBeSent" => {
                let fid = ev.params.get("frameId").and_then(|v| v.as_str());
                // Adopt the first top-level Document request's frame as the main frame.
                if main_frame.is_none()
                    && ev.params.get("type").and_then(|v| v.as_str()) == Some("Document")
                {
                    main_frame = fid.map(str::to_string);
                    if let Some(f) = &main_frame {
                        let _ = tracker.adopted_frame.set(f.clone());
                    }
                }
                if let (Some(rid), Some(mf)) = (
                    ev.params.get("requestId").and_then(|v| v.as_str()),
                    main_frame.as_deref(),
                ) && fid == Some(mf)
                {
                    main_reqs.insert(rid.to_string());
                    tracker.record_request_start();
                }
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                if let Some(rid) = ev.params.get("requestId").and_then(|v| v.as_str())
                    && main_reqs.remove(rid)
                {
                    tracker.record_request_end();
                }
            }
            _ => {}
        }
    }
}

/// Whether a MIME type is interesting for content-extraction fallback.
fn is_capturable_mime(mime: &str) -> bool {
    let m = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        m.as_str(),
        "application/json"
            | "application/ld+json"
            | "application/vnd.api+json"
            | "text/json"
            | "text/plain"
    )
}

/// Reaps a legacy-path target when the render is cancelled before its normal
/// cleanup runs.
///
/// Targets created with `Target.createTarget` are owned by the browser, so
/// dropping the connection orphans them. It also detaches the session, and a
/// detach releases whatever the outbound guard had left paused, which is the
/// one case the guard cannot answer for. Mirrors the pooled path's `Drop` reap.
///
/// No `armed` flag: the normal path takes the id out of `tid_slot`, so after a
/// completed render there is nothing here to do.
struct LegacyTargetReaper {
    conn: Arc<CdpConnection>,
    tid_slot: std::sync::Arc<StdMutex<Option<String>>>,
    proxy_ctx: Option<String>,
    renderer: String,
}

impl Drop for LegacyTargetReaper {
    fn drop(&mut self) {
        let Some(tid) = self.tid_slot.lock().ok().and_then(|mut slot| slot.take()) else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let conn = self.conn.clone();
        let proxy_ctx = self.proxy_ctx.clone();
        let renderer = self.renderer.clone();
        tokio::spawn(async move {
            close_target(&conn, &tid, &renderer).await;
            if let Some(ctx) = proxy_ctx {
                let _ = conn
                    .send_recv(
                        "Target.disposeBrowserContext",
                        serde_json::json!({ "browserContextId": ctx }),
                        None,
                        Duration::from_secs(2),
                    )
                    .await;
            }
            conn.close().await;
        });
    }
}

async fn close_target(conn: &CdpConnection, target_id: &str, renderer: &str) {
    let m = crw_core::metrics::metrics();
    match conn
        .send_recv(
            "Target.closeTarget",
            serde_json::json!({ "targetId": target_id }),
            None,
            TARGET_CLOSE_TIMEOUT,
        )
        .await
    {
        Ok(_) => {
            m.target_lifecycle_total
                .with_label_values(&[renderer, "closed"])
                .inc();
        }
        Err(e) => {
            // closeTarget timed out or returned an error. Page likely
            // still alive in chrome — that's a leak, but we have to
            // move on. Surface as warn so it shows up in operator logs.
            m.target_lifecycle_total
                .with_label_values(&[renderer, "leaked"])
                .inc();
            tracing::warn!(
                renderer,
                target_id,
                error = %e,
                "Target.closeTarget did not complete cleanly; treating as leaked"
            );
        }
    }
}

/// Consume events from `events` until `Page.loadEventFired` (returns the main
/// document status) or a fatal event arrives. Uses `main_document_status`
/// captured from `Network.responseReceived` when available.
///
/// NOTE: proceeding on networkAlmostIdle here (instead of loadEventFired) was
/// tried and REVERTED — under CPU load the network has natural lulls mid-load,
/// so ≤2-in-flight fired during a large page's progressive load and returned
/// early, truncating it (mtkxjs 180KB→46KB, astrazeneca 4.3KB→212B). almost-idle
/// is only a safe POST-load readiness signal (where the load event already
/// guaranteed the main content), not a "page fully loaded" signal. Keep the wait
/// on the real `load` event.
async fn wait_for_page_ready(
    mut events: broadcast::Receiver<CdpEvent>,
    session_id: &str,
    timeout: Duration,
) -> CrwResult<u16> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut main_document_status: Option<u16> = None;
    let mut main_frame: Option<String> = None;

    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Err(_) => return Err(CrwError::Timeout(timeout.as_millis() as u64)),
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err(CrwError::RendererError(
                    "CDP event channel closed before load".into(),
                ));
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Ok(ev)) => {
                if ev.session_id.as_deref() != Some(session_id) {
                    continue;
                }
                match ev.method.as_str() {
                    "Network.responseReceived" => {
                        let is_document = ev
                            .params
                            .get("type")
                            .and_then(|v| v.as_str())
                            .is_some_and(|v| v == "Document");
                        // An iframe is a Document too. Without the frame check a
                        // 404 ad/widget frame inside a healthy page stamps the
                        // page 404 — harmless while nothing read the status, but
                        // `ScrapeData::http_error` now fails the page on it.
                        // First Document response wins the main frame; later ones
                        // on that frame are redirects, and last-wins is right.
                        let frame_id = ev.params.get("frameId").and_then(|v| v.as_str());
                        // Adopt only a frame we can actually name. Adopting a
                        // `None` would leave the slot unfilled and let the NEXT
                        // Document response — an iframe — claim it.
                        if is_document && main_frame.is_none() && frame_id.is_some() {
                            main_frame = frame_id.map(str::to_string);
                        }
                        // Until a main frame is known, keep the old behaviour of
                        // taking any Document status rather than reporting none.
                        if is_document
                            && (main_frame.is_none() || frame_id == main_frame.as_deref())
                        {
                            main_document_status = ev
                                .params
                                .get("response")
                                .and_then(|r| r.get("status"))
                                .and_then(|s| s.as_f64())
                                .map(|s| s as u16)
                                .or(main_document_status);
                        }
                    }
                    "Page.loadEventFired" => {
                        return Ok(main_document_status.unwrap_or(200));
                    }
                    // NOTE: proceeding at Page.domContentEventFired (DCL) instead of
                    // the full `load` was tried (fast_ready) and REVERTED — it
                    // truncated large progressive pages (mtkxjs 180KB→107KB, the
                    // content kept arriving via post-DCL subresources) and gave no
                    // p90 gain (doomed pages fire load late/never anyway). The
                    // `load`-wait is what lets the page fully render before the
                    // readiness poll; keep it. fast_ready only affects the poll.
                    "Inspector.targetCrashed" => {
                        return Err(CrwError::RendererError(
                            "Target crashed during render".into(),
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
}

#[async_trait]
impl PageFetcher for CdpRenderer {
    async fn fetch(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        wait_for_ms: Option<u64>,
        deadline: crw_core::Deadline,
    ) -> CrwResult<FetchResult> {
        // Overall hard timeout: page_timeout + wait_for + challenge retry budget
        // + content-stability budget (auto-mode only) + overhead. Challenge retries
        // can add up to CHALLENGE_MAX_RETRIES * CHALLENGE_POLL_INTERVAL_MS.
        // When the caller didn't supply `wait_for_ms`, fetch_with_ws uses the
        // SPA selector poll instead of a fixed sleep — size the budget for
        // its worst-case SPA_SELECTOR_MAX_MS rather than the old 2s default.
        let wait_dur = Duration::from_millis(wait_for_ms.unwrap_or(SPA_SELECTOR_MAX_MS));
        let challenge_budget = challenge_retry_budget(self.challenge_max_retries);
        let stability_budget = if wait_for_ms.is_none() {
            Duration::from_millis(CONTENT_STABILITY_MAX_MS)
        } else {
            Duration::ZERO
        };
        // Browser actions run after the page is ready and outside the nav budget
        // (see `fetch_inner`), so the tier's own ceiling makes room for them.
        let actions_budget = Duration::from_millis(
            crate::current_actions()
                .map(|a| crw_core::actions::actions_budget_ms(&a))
                .unwrap_or(0),
        );
        let internal_timeout = self.page_timeout
            + wait_dur
            + challenge_budget
            + stability_budget
            + actions_budget
            + FETCH_OVERHEAD;
        // Clamp internal timeout against the caller's remaining budget so the
        // CDP fetch never exceeds the end-to-end deadline. Snapshot remaining
        // once so the diagnostic log and the actual timeout can't disagree
        // across consecutive monotonic reads.
        let remaining = deadline.remaining();
        let overall_timeout = if internal_timeout > remaining {
            tracing::debug!(
                renderer = %self.name,
                internal_ms = internal_timeout.as_millis() as u64,
                remaining_ms = remaining.as_millis() as u64,
                "CDP outer timeout shrunk to fit remaining request deadline. \
                 If the caller supplied an explicit `deadlineMs`, this clamp \
                 is intentional — the request asked for a tighter cap. \
                 Otherwise (issue #35) raise request.deadline_ms_default or \
                 enable request.auto_extend_deadline_for_ladder so per-tier \
                 timeouts get their full configured allowance."
            );
            remaining
        } else {
            internal_timeout
        };
        if overall_timeout.is_zero() {
            // Caller's deadline is already past. Report the budget they were
            // given: the overrun is measured the instant `remaining()` hits
            // zero, so it is always a few milliseconds and reads as a nonsense
            // "Timeout after 1ms".
            return Err(CrwError::Timeout(deadline.requested_ms()));
        }

        let first = self
            .fetch_once(url, headers, wait_for_ms, deadline, overall_timeout)
            .await;

        // On-failure country fallback (residential chrome_proxy tier only).
        //
        // The chrome_proxy tier applies the per-request country as a DataImpulse
        // `{base_user}__cr.{cc}` credential suffix (see `fetch_inner`). When the
        // requested country has no working exit, DataImpulse rejects the HTTPS
        // CONNECT tunnel (503 NO_RAY) and Chrome surfaces it as a
        // `net::ERR_TUNNEL_CONNECTION_FAILED`-class `Page.navigate` error — the
        // target is NEVER reached, so retrying carries no double-scrape / no
        // extra-credit risk (credits are assigned per-tier by the caller on the
        // returned result, not per inner attempt). Retry exactly ONCE with the
        // tier's default country. Strictly gated (see the two helpers) to:
        //   - the country-proxy path (base creds set, no BYOP proxy override),
        //   - a *non-default* country having actually been requested,
        //   - a proxy-CONNECT-class error only (never a target 4xx/5xx, never a
        //     timeout — those don't imply a dead country exit).
        if let Err(e) = &first
            && is_proxy_tunnel_error(e)
            && self.should_retry_with_default_country()
        {
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let retry_timeout = internal_timeout.min(remaining);
                tracing::info!(
                    renderer = %self.name,
                    url = %LogUrl(&url),
                    default_country = ?self.default_country,
                    error = %LogErr(&e),
                    "country proxy CONNECT tunnel failed; retrying once with default country",
                );
                // Re-run the SAME attempt with the country forced to the tier
                // default. `should_retry_with_default_country` guarantees the
                // requested country differs from the default, so this cannot
                // loop: the retry runs under the default and is not retried again.
                return crate::REQUEST_COUNTRY
                    .scope(
                        self.default_country.clone(),
                        self.fetch_once(url, headers, wait_for_ms, deadline, retry_timeout),
                    )
                    .await;
            }
        }
        first
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn supports_js(&self) -> bool {
        true
    }

    async fn is_available(&self) -> bool {
        let conn = match self.connect_with_retry().await {
            Ok(conn) => conn,
            Err(_) => return false,
        };
        let check = conn
            .send_recv(
                "Browser.getVersion",
                serde_json::json!({}),
                None,
                Duration::from_secs(5),
            )
            .await;
        conn.close().await;
        check.is_ok()
    }
}

/// Check if HTML looks like a Cloudflare/anti-bot challenge page.
fn is_challenge_page(html: &str) -> bool {
    if html.len() > 50_000 {
        return false;
    }
    let lower = html.to_lowercase();
    // Not the bare `challenge-platform` directory, nor "challenge" next to
    // "cloudflare": Cloudflare adds its telemetry script
    // (`/cdn-cgi/challenge-platform/scripts/jsd/main.js`) to ordinary pages,
    // including the one a cleared challenge reloads into, so either one kept
    // the retry loop below polling a page that had already cleared.
    // `challenge-platform/h/` is the challenge's own orchestrator (see
    // `detector::looks_like_cloudflare_challenge`). Kasada's challenge page
    // (an HTTP 429) runs its script and reloads into the site the same way,
    // and so does Akamai's interstitial (`sec-if-cpt`) when its proof of work
    // passes.
    lower.contains("just a moment")
        || lower.contains("cf-browser-verification")
        || lower.contains("cf-challenge-running")
        || lower.contains("challenge-platform/h/")
        || lower.contains("_cf_chl_opt")
        || lower.contains("kpsdk.start=kpsdk.now()")
        || lower.contains("kpsdk.scriptstart")
        || lower.contains("sec-if-cpt")
        || lower.contains("attention required")
}

/// Detect LightPanda/Chrome navigation error pages.
fn detect_navigation_error(html: &str) -> Option<String> {
    if html.len() > 2000 {
        return None;
    }
    let lower = html.to_lowercase();
    if lower.contains("navigation failed") || lower.contains("navigationerror") {
        if let Some(start) = lower.find("reason:") {
            let after = &lower[start + 7..];
            let reason = after
                .split(&['<', '\n'][..])
                .next()
                .unwrap_or("unknown")
                .trim();
            return Some(reason.to_string());
        }
        return Some("unknown".to_string());
    }
    None
}

impl CdpRenderer {
    /// Run a single CDP fetch attempt bounded by `overall_timeout`. Factored out
    /// of the `PageFetcher::fetch` entry point so the country-fallback retry can
    /// invoke the exact same dispatch a second time under a different
    /// `REQUEST_COUNTRY` scope.
    async fn fetch_once(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        wait_for_ms: Option<u64>,
        deadline: crw_core::Deadline,
        overall_timeout: Duration,
    ) -> CrwResult<FetchResult> {
        // When a per-request proxy is active, bypass the context pool: each
        // proxied request needs a fresh browser context created with its own
        // `proxyServer`, which `fetch_with_ws` builds and disposes. The pool is
        // reserved for the (common) no-proxy path where contexts are reused.
        let proxy_active = crate::REQUEST_PROXY
            .try_with(|p| p.is_some())
            .unwrap_or(false);
        // Everything inside fits its steps to `deadline` (the nav budget, the
        // partial snapshot, the actions list and the reads after it), but the
        // timeout below can end first: this tier's own ceiling (~52 s on
        // chrome) under a 60 s request deadline. A read sized to the request
        // then ran past the ceiling and the whole render came back as a bare
        // Timeout. Hand down whichever ends first.
        let deadline = deadline.at_most(overall_timeout);
        let fut = async {
            if let Some(pool) = self.pool.as_ref().filter(|_| !proxy_active) {
                self.fetch_with_pool(pool, url, headers, wait_for_ms, deadline)
                    .await
            } else {
                self.fetch_with_ws(url, headers, wait_for_ms, deadline)
                    .await
            }
        };
        tokio::time::timeout(overall_timeout, fut)
            .await
            .map_err(|_| CrwError::Timeout(overall_timeout.as_millis() as u64))?
    }

    /// Whether a failed attempt on this tier should be retried once with the
    /// tier's `default_country`. Requires ALL of:
    ///   1. base DataImpulse creds set — i.e. this IS the chrome_proxy tier that
    ///      composes `__cr.<cc>` credentials (plain `chrome` leaves this `None`);
    ///   2. no per-request BYOP/rotated proxy — a `REQUEST_PROXY` supplies its
    ///      own auth + egress (it takes precedence over the country credential in
    ///      `fetch_inner`), so its CONNECT failure is not a country problem;
    ///   3. a *valid, non-default* country was actually requested — otherwise the
    ///      first attempt already egressed through the default exit and the retry
    ///      would be byte-for-byte identical.
    ///
    /// Country normalization mirrors `fetch_inner` exactly (trim, lowercase,
    /// 2-alpha) so an invalid `REQUEST_COUNTRY` (which `fetch_inner` already
    /// drops to the default) does not trigger a pointless retry.
    fn should_retry_with_default_country(&self) -> bool {
        if self.proxy_auth_base.is_none() {
            return false;
        }
        let byop_active = crate::REQUEST_PROXY
            .try_with(|p| p.is_some())
            .unwrap_or(false);
        if byop_active {
            return false;
        }
        let norm = |c: &str| -> Option<String> {
            let c = c.trim().to_lowercase();
            (c.len() == 2 && c.chars().all(|ch| ch.is_ascii_alphabetic())).then_some(c)
        };
        let requested = crate::REQUEST_COUNTRY
            .try_with(|c| c.clone())
            .ok()
            .flatten()
            .and_then(|c| norm(&c));
        let default = self.default_country.as_deref().and_then(norm);
        match requested {
            Some(req) => Some(req) != default,
            // No (valid) country requested → first attempt used the default.
            None => false,
        }
    }

    /// Pool-backed fetch path. Acquires a checked-out browser context from
    /// the pool, runs `fetch_inner` with the slot's ctx_id + a recorder that
    /// writes the new target_id into the slot, then `release()`s the slot
    /// (which owns `closeTarget` + dispose + recreate-ctx).
    async fn fetch_with_pool(
        &self,
        pool: &Arc<crate::browser_pool::BrowserContextPool<CdpConnection>>,
        url: &str,
        headers: &HashMap<String, String>,
        wait_for_ms: Option<u64>,
        deadline: crw_core::Deadline,
    ) -> CrwResult<FetchResult> {
        let start = Instant::now();
        let handshake_t0 = Instant::now();
        // Reserved lane (B, pooled path): batch takes the gate before checking
        // out a pool slot so interactive always finds reserved slots free; held
        // for the whole fetch alongside the pool guard. Class read on the async
        // side. `pool_batch_gate` is `Some` whenever `pool` is set.
        let _render_gate = match &self.pool_batch_gate {
            Some(gate) => gate.enter(crw_core::current_scrape_class()).await,
            None => None,
        };
        let acquire_t0 = Instant::now();
        let guard = pool.acquire().await?;
        let acquire_elapsed = acquire_t0.elapsed();
        crw_core::metrics::metrics()
            .chrome_pool_acquire_seconds
            .observe(acquire_elapsed.as_secs_f64());
        // Best-effort acquire-source label: we currently don't surface from
        // `acquire()` whether it hit idle or created new — record under a
        // generic bucket. Plumbing the precise label is a follow-up.
        crw_core::metrics::metrics()
            .chrome_pool_acquires_total
            .with_label_values(&["hit_idle"])
            .inc();

        // Recorder writes the new target_id into the slot synchronously
        // (inside fetch_inner, immediately after createTarget Ok).
        let guard_for_rec = &guard;
        let recorder = |tid: &str| guard_for_rec.record_target(tid.to_string());

        let ctx_id = guard.ctx_id.clone();
        let res = self
            .fetch_inner(
                &guard.conn,
                Some(&ctx_id),
                &recorder,
                url,
                headers,
                wait_for_ms,
                deadline,
            )
            .await;

        // Record total handshake-overhead for this request (acquire + create
        // target + attach happen inside fetch_inner). B2 gate metric.
        crw_core::metrics::metrics()
            .chrome_request_handshake_seconds
            .with_label_values(&["on", "hit_idle"])
            .observe(handshake_t0.elapsed().as_secs_f64());

        // Always release — swallow recycle error per plan's error-precedence
        // policy (fetch success/failure is what the caller cares about).
        if let Err(e) = guard.release().await {
            tracing::warn!(error = %e, "pool: release returned error (slot recycled as Dead)");
        }

        let (
            html,
            status_code,
            truncated,
            settled,
            final_href,
            captures,
            screenshot,
            _tid,
            actions,
        ) = res?;

        if html.is_empty() {
            return Err(CrwError::RendererError(
                "Empty HTML from CDP renderer".into(),
            ));
        }
        if let Some(reason) = detect_navigation_error(&html) {
            return Err(CrwError::RendererError(format!(
                "Navigation failed: {reason}"
            )));
        }

        // LightPanda may not emit `Fetch.requestPaused`, so where it landed is the
        // one check its page gets from crw; a page that cannot say where it is
        // goes to the next tier instead. Chrome checks every request itself.
        if final_href.is_none() && self.name == "lightpanda" {
            return Err(CrwError::RendererError(
                "lightpanda: could not read where the page landed".into(),
            ));
        }
        let final_url = final_href.filter(|h| *h != url);
        crate::check_landing(url, final_url.as_deref(), &deadline).await?;
        let budget_warning = self.budget_warning(truncated, settled);
        let net_warning = captures.missed_warning();
        // The selector warning leads, so a screenshot-only miss names it.
        let warnings = screenshot
            .warning
            .map(str::to_string)
            .into_iter()
            .chain(budget_warning.clone())
            .chain(net_warning)
            .collect();
        Ok(FetchResult {
            url: url.to_string(),
            final_url,
            status_code,
            html,
            content_type: None,
            raw_bytes: None,
            rendered_with: Some(self.name.clone()),
            elapsed_ms: start.elapsed().as_millis() as u64,
            warning: budget_warning.clone(),
            render_decision: None,
            credit_cost: 0,
            warnings,
            truncated,
            budget_settled: truncated && settled,
            deadline_exceeded: deadline.remaining().is_zero(),
            captured_responses: captures.responses,
            network: captures.network,
            screenshot: screenshot.data,
            cookie_consent: captures.cookie_consent,
            block: None,
            residential_bytes: None,
            actions,
        })
    }

    /// Name the tier that actually ran out of budget. This struct drives every
    /// CDP-speaking renderer, so the hardcoded `chrome_budget_truncated` blamed
    /// Chrome for LightPanda's much smaller budget — prod, 2026-07-24: every
    /// truncation sampled was LightPanda's, reported as Chrome's, sending anyone
    /// debugging it to the wrong tier. Chrome's string is unchanged, so existing
    /// consumers see no difference.
    fn budget_truncated_warning(&self) -> String {
        format!("{}_budget_truncated", self.name)
    }

    /// The `<tier>_budget_truncated` warning for a render whose nav budget
    /// fired, unless the page had already settled (see
    /// [`NetworkActivityTracker::budget_settled`]): then the snapshot is the
    /// whole page and calling it partial would be false. Display only.
    fn budget_warning(&self, truncated: bool, settled: bool) -> Option<String> {
        (truncated && !settled).then(|| self.budget_truncated_warning())
    }

    /// Inner fetch with WebSocket lifecycle management.
    async fn fetch_with_ws(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        wait_for_ms: Option<u64>,
        deadline: crw_core::Deadline,
    ) -> CrwResult<FetchResult> {
        let start = Instant::now();
        let handshake_t0 = Instant::now();

        // Limit concurrent WebSocket connections to pool_size, with a reserved
        // lane for interactive: batch takes the gate first (bounding batch's
        // share of the pool); interactive skips it. Both held for the whole
        // fetch. Class read on the async side (before any spawn_blocking).
        let _render_gate = self
            .conn_batch_gate
            .enter(crw_core::current_scrape_class())
            .await;
        let _permit = self
            .conn_semaphore
            .acquire()
            .await
            .map_err(|_| CrwError::RendererError("Connection pool closed".into()))?;

        let conn = Arc::new(self.connect_with_retry().await?);

        // Per-request proxy: create a dedicated browser context whose egress is
        // routed through `proxyServer` (credentials, if any, are supplied by the
        // `Fetch.authRequired` pump in `fetch_inner`). Disposed after the target
        // closes. Browser actions get a context of their own too, proxy or not:
        // a `write` + `press Enter` can log in, and in the default context that
        // session's cookies would ride along on the next caller's render of the
        // same host. Cookie rejection (`dismissCookies`) gets one for the same
        // reason in both directions: the CMP stores the reject in a cookie, so in
        // the default context the next caller would see no banner, and a choice
        // stored earlier (the default path's accept clicker) would hide the
        // banner from the flagged request, which then reports `notFound` over an
        // accepted consent. `None` keeps the prior browser-level behaviour
        // unchanged.
        let ctx_proxy: Option<Option<String>> =
            match crate::REQUEST_PROXY.try_with(|p| p.clone()).ok().flatten() {
                Some(entry) => {
                    // Chrome cannot authenticate SOCKS proxies (no Fetch.authRequired
                    // for SOCKS). Reject socks+auth on the CDP path with a clear error
                    // rather than hanging the auth pump on an event that never fires.
                    if !entry.supports_cdp_auth() {
                        return Err(CrwError::RendererError(
                            "SOCKS5 proxy authentication is not supported on the \
                             Chrome/JS renderer; use an HTTP/HTTPS proxy for JS rendering \
                             or a credential-less SOCKS proxy"
                                .into(),
                        ));
                    }
                    Some(Some(entry.chrome_proxy_server().to_string()))
                }
                None if crate::actions_requested() || crate::dismiss_cookies_requested() => {
                    Some(None)
                }
                None => None,
            };
        let proxy_ctx: Option<String> = match ctx_proxy {
            Some(proxy_server) => {
                Some(crate::cdp_conn::create_browser_context(&conn, proxy_server.as_deref()).await?)
            }
            None => None,
        };

        // Legacy path: `tid_slot` is the SOLE authoritative source for target
        // close on both Ok and Err branches. fetch_inner no longer closes
        // targets itself — we own that here. `Arc<Mutex<...>>` (not `Cell`)
        // so the recorder closure satisfies `Send + Sync` across the await.
        let tid_slot: std::sync::Arc<std::sync::Mutex<Option<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let tid_slot_rec = tid_slot.clone();
        let recorder = move |tid: &str| {
            *tid_slot_rec.lock().unwrap() = Some(tid.to_string());
        };
        // `fetch()` wraps this whole call in a timeout, so on expiry the future
        // is dropped mid-`fetch_inner` and the cleanup below never runs. The
        // pooled path already reaps from `Drop` for that reason; without the
        // same here the target survives with `Fetch` still enabled, and the
        // session detaching behind it releases every request the guard had
        // paused. Disarms itself: the normal path takes the target id out of the
        // slot, so a completed render leaves this a no-op.
        let _reaper = LegacyTargetReaper {
            conn: conn.clone(),
            tid_slot: tid_slot.clone(),
            proxy_ctx: proxy_ctx.clone(),
            renderer: self.name.clone(),
        };
        let result = self
            .fetch_inner(
                &conn,
                proxy_ctx.as_deref(),
                &recorder,
                url,
                headers,
                wait_for_ms,
                deadline,
            )
            .await;

        // B2 gate metric: pre-navigation overhead (connect + createTarget +
        // attach). Pool=off arm; pool=on arm is recorded in fetch_with_pool.
        crw_core::metrics::metrics()
            .chrome_request_handshake_seconds
            .with_label_values(&["off", "n/a"])
            .observe(handshake_t0.elapsed().as_secs_f64());
        let captured_tid = tid_slot.lock().unwrap().take();
        if let Some(tid) = captured_tid {
            close_target(&conn, &tid, &self.name).await;
        }

        // Dispose the per-request proxy context (best-effort) before closing the
        // connection, so a proxied request doesn't leak browser contexts.
        if let Some(ctx) = &proxy_ctx {
            let _ = conn
                .send_recv(
                    "Target.disposeBrowserContext",
                    serde_json::json!({ "browserContextId": ctx }),
                    None,
                    Duration::from_secs(1),
                )
                .await;
        }

        conn.close().await;

        let (
            html,
            status_code,
            truncated,
            settled,
            final_href,
            captures,
            screenshot,
            _tid_ignored,
            actions,
        ) = result?;

        if html.is_empty() {
            return Err(CrwError::RendererError(
                "Empty HTML from CDP renderer".into(),
            ));
        }

        if let Some(reason) = detect_navigation_error(&html) {
            return Err(CrwError::RendererError(format!(
                "Navigation failed: {reason}"
            )));
        }

        // LightPanda may not emit `Fetch.requestPaused`, so where it landed is the
        // one check its page gets from crw; a page that cannot say where it is
        // goes to the next tier instead. Chrome checks every request itself.
        if final_href.is_none() && self.name == "lightpanda" {
            return Err(CrwError::RendererError(
                "lightpanda: could not read where the page landed".into(),
            ));
        }
        let final_url = final_href.filter(|h| *h != url);
        crate::check_landing(url, final_url.as_deref(), &deadline).await?;
        let budget_warning = self.budget_warning(truncated, settled);
        let net_warning = captures.missed_warning();
        // The selector warning leads, so a screenshot-only miss names it.
        let warnings = screenshot
            .warning
            .map(str::to_string)
            .into_iter()
            .chain(budget_warning.clone())
            .chain(net_warning)
            .collect();
        Ok(FetchResult {
            url: url.to_string(),
            final_url,
            status_code,
            html,
            content_type: None,
            raw_bytes: None,
            rendered_with: Some(self.name.clone()),
            elapsed_ms: start.elapsed().as_millis() as u64,
            warning: budget_warning.clone(),
            render_decision: None,
            credit_cost: 0,
            warnings,
            truncated,
            budget_settled: truncated && settled,
            deadline_exceeded: deadline.remaining().is_zero(),
            captured_responses: captures.responses,
            network: captures.network,
            screenshot: screenshot.data,
            cookie_consent: captures.cookie_consent,
            block: None,
            residential_bytes: None,
            actions,
        })
    }

    /// Evaluate `window.location.href` to capture the URL after redirects.
    /// Returns `None` on any failure (caller treats this as "no redirect known").
    async fn eval_href(
        conn: &CdpConnection,
        session_id: &str,
        timeout: Duration,
    ) -> Option<String> {
        let eval_result = conn
            .send_recv(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": "window.location.href",
                    "returnByValue": true
                }),
                Some(session_id),
                timeout,
            )
            .await
            .ok()?;
        eval_result
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    /// Read the page's clearance cookies (`cf_clearance` / `__cf_bm`) for `url`
    /// via CDP `Network.getCookies`, filtered to the clearance pair. Best-effort:
    /// any error yields an empty vec (→ `ClearanceCache::put` no-ops).
    async fn capture_clearance_cookies(
        conn: &CdpConnection,
        session_id: &str,
        url: &str,
    ) -> Vec<crate::clearance::ClearanceCookie> {
        let Ok(resp) = conn
            .send_recv(
                "Network.getCookies",
                serde_json::json!({ "urls": [url] }),
                Some(session_id),
                Duration::from_secs(2),
            )
            .await
        else {
            return Vec::new();
        };
        let Some(arr) = resp.get("cookies").and_then(|c| c.as_array()) else {
            return Vec::new();
        };
        // `Network.getCookies` can return the same clearance name under two
        // domain scopes (host `www.x` + domain `.x`). Dedupe by name, preferring
        // a domain-wide (leading-dot) scope so the re-injected cookie matches the
        // broadest path Cloudflare set — otherwise injected + server copies
        // accumulate across a crawl.
        let mut by_name: std::collections::HashMap<String, crate::clearance::ClearanceCookie> =
            std::collections::HashMap::new();
        for c in arr {
            let Some(name) = c.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            if !crate::clearance::is_clearance_cookie(name) {
                continue;
            }
            let (Some(value), Some(domain)) = (
                c.get("value").and_then(|v| v.as_str()),
                c.get("domain").and_then(|d| d.as_str()),
            ) else {
                continue;
            };
            let cookie = crate::clearance::ClearanceCookie {
                name: name.to_string(),
                value: value.to_string(),
                domain: domain.to_string(),
                path: c
                    .get("path")
                    .and_then(|p| p.as_str())
                    .unwrap_or("/")
                    .to_string(),
                secure: c.get("secure").and_then(|s| s.as_bool()).unwrap_or(true),
                http_only: c.get("httpOnly").and_then(|s| s.as_bool()).unwrap_or(false),
            };
            // Keep the existing entry only if it's domain-wide and the new one isn't.
            match by_name.get(name) {
                Some(existing) if existing.domain.starts_with('.') && !domain.starts_with('.') => {}
                _ => {
                    by_name.insert(name.to_string(), cookie);
                }
            }
        }
        by_name.into_values().collect()
    }

    /// Scroll the page viewport-by-viewport until `document.body.scrollHeight`
    /// stops growing or `AUTO_SCROLL_MAX_STEPS` is reached. Triggers lazy-loaded
    /// images, infinite-scroll feeds, and below-the-fold hydration.
    ///
    /// Best-effort: failures swallowed (debug log) so a flaky evaluate doesn't
    /// abort the whole render.
    async fn auto_scroll(conn: &CdpConnection, session_id: &str, timeout: Duration) {
        let script = format!(
            r#"
            (async () => {{
                const sleep = (ms) => new Promise(r => setTimeout(r, ms));
                const max_steps = {max_steps};
                const step_delay = {delay};
                let last_h = 0;
                let stable = 0;
                let steps = 0;
                for (let i = 0; i < max_steps; i++) {{
                    steps++;
                    window.scrollBy(0, window.innerHeight || 800);
                    await sleep(step_delay);
                    const h = document.body ? document.body.scrollHeight : 0;
                    if (h <= last_h) {{ stable++; if (stable >= 2) break; }} else {{ stable = 0; }}
                    last_h = h;
                }}
                window.scrollTo(0, 0);
                return {{ steps, final_height: last_h }};
            }})()
            "#,
            max_steps = AUTO_SCROLL_MAX_STEPS,
            delay = AUTO_SCROLL_STEP_DELAY_MS,
        );
        let result = conn
            .send_recv(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": script,
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
                Some(session_id),
                timeout,
            )
            .await;
        match result {
            Ok(v) => tracing::debug!(?v, "auto_scroll completed"),
            Err(e) => tracing::debug!(error = %e, "auto_scroll failed (non-fatal)"),
        }
    }

    /// Click `[aria-expanded=false]` toggles and "load more" / "show full"
    /// buttons that hide content behind a click. Bounded by
    /// `AUTO_CLICK_MAX_CLICKS` and `AUTO_CLICK_BUDGET_MS`. Skips submit /
    /// link / external-nav buttons by checking element types and `<a>` tags.
    /// Best-effort — failures swallowed so a flaky evaluate doesn't abort
    /// the whole render.
    async fn auto_click_reveal(conn: &CdpConnection, session_id: &str, timeout: Duration) {
        let script = format!(
            r#"
            (async () => {{
                const sleep = (ms) => new Promise(r => setTimeout(r, ms));
                const max_clicks = {max_clicks};
                const delay = {delay};
                const REVEAL_RE = /^(load|show|read|view|see|expand)\s*(more|full|all|details?)?\b|^more\b|^expand\b/i;
                const candidates = new Set();
                // aria-expanded toggles
                document.querySelectorAll('[aria-expanded="false"]').forEach(el => {{
                    if (el.tagName !== 'A') candidates.add(el);
                }});
                // text-matching buttons / clickable divs
                document.querySelectorAll('button, [role="button"], summary').forEach(el => {{
                    const text = (el.innerText || el.textContent || '').trim();
                    if (text && text.length < 40 && REVEAL_RE.test(text)) candidates.add(el);
                }});
                let clicks = 0;
                for (const el of candidates) {{
                    if (clicks >= max_clicks) break;
                    if (!el.isConnected) continue;
                    // Skip elements outside the viewport range — we don't
                    // want to scroll-to-element on nav drawers.
                    const rect = el.getBoundingClientRect();
                    if (rect.bottom < -2000 || rect.top > 20000) continue;
                    try {{ el.click(); clicks++; await sleep(delay); }} catch (e) {{ /* ignore */ }}
                }}
                return {{ clicks }};
            }})()
            "#,
            max_clicks = AUTO_CLICK_MAX_CLICKS,
            delay = AUTO_CLICK_DELAY_MS,
        );
        let result = conn
            .send_recv(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": script,
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
                Some(session_id),
                timeout,
            )
            .await;
        match result {
            Ok(v) => tracing::debug!(?v, "auto_click_reveal completed"),
            Err(e) => tracing::debug!(error = %e, "auto_click_reveal failed (non-fatal)"),
        }
    }

    /// Best-effort consent banner dismissal. Errors are swallowed — a missing
    /// banner, sandboxed iframe, or unsupported `__tcfapi` shouldn't fail the
    /// fetch. The script returns the click count for telemetry but we don't
    /// surface it on the FetchResult yet (would need a new field).
    async fn dismiss_consent(conn: &CdpConnection, session_id: &str) {
        let res = conn
            .send_recv(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": CMP_DISMISS_JS,
                    "returnByValue": true,
                }),
                Some(session_id),
                Duration::from_secs(2),
            )
            .await;
        match res {
            Ok(v) => {
                let clicks = v
                    .get("result")
                    .and_then(|r| r.get("value"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if clicks > 0 {
                    tracing::debug!(clicks, "consent banner dismissed");
                }
            }
            Err(e) => tracing::debug!("CMP dismiss eval failed: {e}"),
        }
    }

    /// A body that is an anti-bot wall rather than the site, by the ladder's own
    /// size-independent checks (`is_challenge_page` alone misses Cloudflare's
    /// managed challenges, which run 100-300 KB). Browser actions skip it.
    fn is_wall(html: &str, truncated: bool) -> bool {
        is_challenge_page(html)
            || crate::detector::looks_like_cloudflare_challenge(html)
            || crate::detector::looks_like_generic_bot_wall(html, truncated)
            || crate::detector::looks_like_vendor_block(html).is_some()
    }

    async fn eval_html(
        conn: &CdpConnection,
        session_id: &str,
        timeout: Duration,
    ) -> CrwResult<String> {
        // Tier 0 metric M3: HTML snapshot round-trip. Observed on every call
        // (post-navigate, SPA poll, scroll re-snapshot) so we can see how the
        // snapshot mix behaves under different page types.
        let snap_t0 = Instant::now();
        let eval_result = conn
            .send_recv(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": HTML_SNAPSHOT_JS,
                    "returnByValue": true
                }),
                Some(session_id),
                timeout,
            )
            .await?;
        crw_core::metrics::metrics()
            .chrome_snapshot_seconds
            .observe(snap_t0.elapsed().as_secs_f64());

        Ok(eval_result
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    /// Poll for SPA readiness up to [`SPA_SELECTOR_MAX_MS`]. Three exit
    /// conditions, any of which counts as "ready":
    ///   * selector mounted AND body innerText ≥ [`SPA_BODY_TEXT_MIN_CHARS`]
    ///     — covers static + already-hydrated pages (one tick, fast path)
    ///   * selector mounted AND network has been idle for ≥
    ///     [`NETWORK_IDLE_QUIET_MS`] — covers SPAs whose XHR fetches finished
    ///     but body text is still under the threshold (the page is done; the
    ///     content just isn't bulky)
    ///   * budget elapses — caller proceeds with whatever's there
    ///
    /// Single eval per tick returns the body text length (or -1 when the
    /// selector is missing). Healthy pages with text already present clear
    /// on the first poll. The network-idle gate requires the selector to be
    /// mounted first so we don't exit on the pre-navigate-fetch idle window.
    async fn wait_for_spa_selector(
        conn: &CdpConnection,
        session_id: &str,
        timeout: Duration,
        net: &NetworkActivityTracker,
        spa_max: Duration,
        fast_ready: bool,
    ) -> bool {
        // NOTE: readiness v2 (quality-gated content-ready probe, `eval_content_ready`)
        // was tried here and REVERTED — it hit the SAME fundamental tradeoff as
        // every prior lever: the content-quality threshold either caps link-heavy
        // pages (MIN=250 → columbusjack no speedup) or truncates progressive pages
        // (MIN=120 → abcnews 14605→281, both runs). A generic signal can't tell
        // "complete at 243 chars" (columbusjack) from "281 now → 14605 soon"
        // (abcnews). No p90 gain + truncation → kept v1 fast_ready below.
        let deadline = Instant::now() + spa_max;
        // fast-ready uses body innerText (selector-independent) so content pages
        // that don't use the main/article/#root containers still detect content;
        // the legacy path gates on the specific selectors (returns -1 if absent).
        let expr = spa_poll_expression(fast_ready);
        while Instant::now() < deadline {
            match conn
                .send_recv(
                    "Runtime.evaluate",
                    serde_json::json!({ "expression": expr, "returnByValue": true }),
                    Some(session_id),
                    timeout,
                )
                .await
            {
                Ok(v) => {
                    let len = v
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(-1);
                    if fast_ready {
                        // Substantial body text → ready immediately.
                        if len >= SPA_BODY_TEXT_MIN_CHARS as i64 {
                            return true;
                        }
                        // Content present (≥ floor) AND network settled
                        // (networkAlmostIdle ≤2, the signal that actually fires on
                        // chatty pages). The content floor is the mandatory gate
                        // that prevents snapshotting an empty CSR shell.
                        if len >= SPA_CONTENT_FLOOR_CHARS
                            && net.is_settled(NETWORK_IDLE_QUIET_MS, ALMOST_IDLE_MAX_INFLIGHT)
                        {
                            tracing::debug!(
                                text_len = len,
                                "fast-ready: content present + networkAlmostIdle, snapshotting"
                            );
                            return true;
                        }
                        // NOTE: a DOM-stable (text-length unchanged for N ms)
                        // early-exit was tried here and REVERTED — it truncated
                        // pages whose text was momentarily stable then grew (bench:
                        // success 90%→85%, +4 new failures across runs). Late-burst
                        // content arrives after a stable gap; only the real `load`
                        // event / networkAlmostIdle are safe. Keep the ceiling.
                    } else {
                        let sample = LegacySample::decode(len);
                        // A tracker that never adopted a frame counts nothing,
                        // so its idle is vacuous: the settled exit needs it.
                        let settled = net.adopted_frame.get().is_some()
                            && net.is_idle(BUDGET_SETTLED_QUIET_MS);
                        if legacy_poll_ready(sample, net.is_idle(NETWORK_IDLE_QUIET_MS), settled) {
                            tracing::debug!(?sample, settled, "SPA poll exiting");
                            return true;
                        }
                    }
                }
                Err(e) => {
                    tracing::debug!("SPA selector poll eval failed: {e}");
                    return false;
                }
            }
            tokio::time::sleep(Duration::from_millis(SPA_SELECTOR_TICK_MS)).await;
        }
        false
    }

    /// One skeleton sample (see [`SKELETON_PROBE_JS`]). `None` when the page
    /// cannot be evaluated.
    async fn eval_skeleton(
        conn: &CdpConnection,
        session_id: &str,
        timeout: Duration,
    ) -> Option<SkeletonSample> {
        let v = conn
            .send_recv(
                "Runtime.evaluate",
                serde_json::json!({ "expression": &*SKELETON_PROBE_JS, "returnByValue": true }),
                Some(session_id),
                timeout,
            )
            .await
            .ok()?;
        let arr = v.get("result")?.get("value")?.as_array()?;
        let n = |i: usize| arr.get(i).and_then(|x| x.as_u64());
        Some(SkeletonSample {
            skeletons: n(0)?,
            text_len: n(1)?,
            html_len: n(2)?,
            region_len: n(3)?,
        })
    }

    /// Wait while the page shows a skeleton region that has not filled yet.
    async fn wait_for_skeleton_fill(
        conn: &CdpConnection,
        session_id: &str,
        url: &str,
        timeout: Duration,
    ) {
        let Some(first) = Self::eval_skeleton(conn, session_id, timeout).await else {
            return;
        };
        if first.skeletons < SKELETON_MIN_ELEMENTS {
            return;
        }
        tracing::info!(
            url = %LogUrl(&url),
            skeletons = first.skeletons,
            text_len = first.text_len,
            "Skeleton placeholders detected, waiting for content to fill",
        );
        let started = Instant::now();
        let deadline = started + Duration::from_millis(SKELETON_WAIT_MAX_MS);
        let mut wait = SkeletonWait::new(first);
        let mut reason = "cap";
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(CONTENT_STABILITY_TICK_MS)).await;
            let Some(s) = Self::eval_skeleton(conn, session_id, timeout).await else {
                reason = "eval_failed";
                break;
            };
            if let Some(done) = wait.observe(s) {
                reason = done;
                break;
            }
        }
        tracing::info!(
            url = %LogUrl(&url),
            reason,
            waited_ms = started.elapsed().as_millis() as u64,
            skeletons = wait.prev.skeletons,
            text_len = wait.prev.text_len,
            region_len = wait.prev.region_len,
            "Skeleton wait ended",
        );
    }

    /// Poll `document.documentElement.outerHTML` at a fixed interval until the
    /// rendered HTML stabilises and no longer looks like a loading placeholder,
    /// or until the stability budget is exhausted.
    async fn poll_until_content_stable(
        conn: &CdpConnection,
        session_id: &str,
        timeout: Duration,
    ) -> CrwResult<String> {
        let deadline = Instant::now() + Duration::from_millis(CONTENT_STABILITY_MAX_MS);
        let mut prev_len: u64 = 0;
        let mut stable_ticks: u32 = 0;
        let mut last_html = String::new();

        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(CONTENT_STABILITY_TICK_MS)).await;
            let html = Self::eval_html(conn, session_id, timeout).await?;
            let len = html.len() as u64;
            let placeholder_gone = !crate::detector::looks_like_loading_placeholder(&html);
            if is_content_stable(prev_len, len, placeholder_gone) {
                stable_ticks += 1;
                if stable_ticks >= 2 {
                    return Ok(html);
                }
            } else {
                stable_ticks = 0;
            }
            prev_len = len;
            last_html = html;
        }
        Ok(last_html)
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_inner(
        &self,
        conn: &CdpConnection,
        browser_context_id: Option<&str>,
        target_recorder: &(dyn Fn(&str) + Send + Sync),
        url: &str,
        headers: &HashMap<String, String>,
        wait_for_ms: Option<u64>,
        deadline: crw_core::Deadline,
    ) -> CrwResult<(
        String,
        u16,
        bool,
        bool,
        Option<String>,
        CdpCaptures,
        ScreenshotOutcome,
        String,
        Option<crw_core::actions::ActionsOutcome>,
    )> {
        // 1. Create a blank target so navigation events can be observed reliably.
        // When `browser_context_id` is Some, the target is bound to that
        // context — load-bearing for pool isolation (cookies/storage do not
        // leak across contexts).
        let create_t0 = Instant::now();
        // Tall desktop window (see CHROME_WINDOW_HEIGHT). Chrome family only:
        // lightpanda has no layout.
        let tall_window = self.name != "lightpanda";
        let create_params = create_target_params(tall_window, browser_context_id);
        let create_result = conn
            .send_recv(
                "Target.createTarget",
                create_params,
                None,
                self.page_timeout,
            )
            .await?;
        crw_core::metrics::metrics()
            .chrome_target_create_seconds
            .observe(create_t0.elapsed().as_secs_f64());

        let target_id = create_result
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CrwError::RendererError(format!("No targetId: {create_result}")))?
            .to_string();
        // CRITICAL — synchronous handoff to caller BEFORE any subsequent
        // `.await`. This is the only sync point that closes the cancellation
        // window between createTarget returning Ok and the next await. The
        // pooled caller writes the id into the slot's `CheckedOut.target_id`
        // here; the legacy caller writes into a stack-local `Cell`. Either way
        // the caller owns `closeTarget` from this point on — fetch_inner does
        // NOT call closeTarget on any branch.
        target_recorder(&target_id);
        crw_core::metrics::metrics()
            .target_lifecycle_total
            .with_label_values(&[&self.name, "created"])
            .inc();

        // 2. Attach to target
        let attach_result = conn
            .send_recv(
                "Target.attachToTarget",
                serde_json::json!({ "targetId": &target_id, "flatten": true }),
                None,
                self.page_timeout,
            )
            .await?;

        let session_id = attach_result
            .get("sessionId")
            .and_then(|value| value.as_str())
            .ok_or_else(|| CrwError::RendererError("CDP attach did not return sessionId".into()))?
            .to_string();

        // No `Runtime.enable`: pages can detect it (the client gets their
        // console arguments serialized, which fires getters a page planted),
        // and nothing here needs it; `Runtime.evaluate` works without it.
        for method in ["Page.enable", "Network.enable"] {
            conn.send_recv(
                method,
                serde_json::json!({}),
                Some(&session_id),
                self.page_timeout,
            )
            .await?;
        }

        // Locale for the pinned proxy exit country. `None` (the default path,
        // and any request without a `country`) leaves every CDP call below
        // exactly as it was.
        //
        // Only the tier whose egress actually leaves from the pinned country
        // composes a country-suffixed proxy login (`proxy_auth_base`), and that
        // is the only tier where a country-derived locale is coherent with the
        // IP. On the direct chrome tier it would pair a foreign locale with the
        // box's own IP, and `Emulation.setLocaleOverride` is browser-wide in
        // Chromium, so issuing it in the shared direct browser could leak into
        // renders that never asked for a country. This also keeps lightpanda
        // out, whose partial CDP surface may not answer `Emulation.*` at all.
        // A scoped `REQUEST_PROXY` takes the egress away from the country
        // credential (it wins in `fetch_inner`), so it also takes the locale
        // away: the same rule `should_retry_with_default_country` applies.
        let byop_active = crate::REQUEST_PROXY
            .try_with(|p| p.is_some())
            .unwrap_or(false);
        let geo_locale = if self.proxy_auth_base.is_some() && !byop_active {
            crate::locale::request_locale()
        } else {
            None
        };
        let (caller_ua, extra_headers) = split_caller_headers(headers);
        // A caller-supplied `Accept-Language` wins over every language signal
        // (header, `navigator.languages`, locale override); the clock still
        // follows the exit country.
        let lang_locale = language_locale(geo_locale, &extra_headers);

        // Inject stealth scripts before navigation so they run on every new
        // document. With a pinned country the spoofed `navigator.languages`
        // follows that country instead of announcing a US browser from a
        // foreign exit IP; without one the source is the untouched constant.
        let stealth_source: std::borrow::Cow<'_, str> = match lang_locale {
            Some(locale) => std::borrow::Cow::Owned(
                STEALTH_JS.replace(STEALTH_DEFAULT_LANGUAGES, &locale.js_languages()),
            ),
            None => std::borrow::Cow::Borrowed(STEALTH_JS),
        };
        conn.send_recv(
            "Page.addScriptToEvaluateOnNewDocument",
            serde_json::json!({ "source": stealth_source }),
            Some(&session_id),
            self.page_timeout,
        )
        .await?;

        // Cookie banner rejection (`dismissCookies`): the consent script runs in
        // the main world of every new document, so it sees the page from its first
        // byte and can hide a banner early. Best-effort: a failed injection leaves
        // a render that simply reports `notFound`, never a failed scrape.
        if crate::dismiss_cookies_requested()
            && let consent_js = crate::consent::script()
            && !consent_js.is_empty()
            && let Err(e) = conn
                .send_recv(
                    "Page.addScriptToEvaluateOnNewDocument",
                    serde_json::json!({ "source": consent_js }),
                    Some(&session_id),
                    self.page_timeout,
                )
                .await
        {
            tracing::debug!(error = %e, "consent script injection failed");
        }

        // Split the caller headers into the UA override (CDP sets a UA via
        // `setUserAgentOverride`, not via extra headers) and everything else.
        // A caller-supplied `User-Agent` wins over the tier default, the same
        // precedence the HTTP fetcher gives it (http_only.rs applies caller
        // headers last).
        // Present a modern UA on the CDP path too (the HTTP fetcher already does,
        // but renderers otherwise send the browser's own — often stale — UA, which
        // trips "your browser is outdated" gates). Session-scoped (so pooled
        // contexts don't leak it) and best-effort: a tier that rejects the method
        // must NOT abort an otherwise-fine render — hence `.ok()`, not `?`.
        // lightpanda routes Network.* to Emulation.* internally, so the method
        // name is fine. It refuses any UA containing "Mozilla" and keeps its own
        // `Lightpanda/1.0`. That is deliberate: rewriting the value to get past
        // its check sends an identity no client sends (#622), which origins
        // block more often than the honest default. Skip if empty.
        let effective_ua = match caller_ua.as_deref() {
            Some(ua) => ua,
            None if google_consent_domain(url).is_some() => self.tier_user_agent(conn).await,
            None => &self.user_agent,
        };
        // With an empty UA the override is still sent when a country-derived
        // language exists: Chromium treats an empty `userAgent` as "keep the
        // browser's own", so the language lands without touching the UA, and
        // the header stays in step with the script and the locale override.
        let accept_language = lang_locale.map(|l| l.cdp_accept_language());
        if !effective_ua.is_empty() || accept_language.is_some() {
            let mut params = ua_override_params(effective_ua, accept_language.as_deref());
            // lightpanda has no client hints and keeps its own identity.
            if self.name != "lightpanda"
                && let Some(metadata) = chrome_ua_metadata(effective_ua)
            {
                params["userAgentMetadata"] = metadata;
            }
            conn.send_recv(
                "Network.setUserAgentOverride",
                params,
                Some(&session_id),
                self.page_timeout,
            )
            .await
            .ok();
        }

        // Match the clock and the JS locale to the exit country as well. An
        // IP/locale mismatch is a stronger bot signal than a flagged IP, so a
        // German exit reporting a UTC clock and `navigator.language = en-US`
        // was working against the reason the country was pinned in the first
        // place. Best-effort like the two calls above: a tier that does not
        // implement `Emulation.*` (lightpanda) must not fail an otherwise-fine
        // render.
        let overrides = geo_locale
            .map(|l| {
                (
                    "Emulation.setTimezoneOverride",
                    serde_json::json!({ "timezoneId": l.timezone }),
                )
            })
            .into_iter()
            .chain(lang_locale.map(|l| {
                (
                    "Emulation.setLocaleOverride",
                    serde_json::json!({ "locale": l.primary_tag() }),
                )
            }));
        for (method, params) in overrides {
            // Best-effort, but not silent: Blink backs both overrides with
            // process-wide controllers and refuses a second one in the same
            // renderer process, so a refusal here is the signal that two
            // country-pinned renders shared a process.
            if let Err(e) = conn
                .send_recv(method, params, Some(&session_id), self.page_timeout)
                .await
            {
                tracing::debug!(renderer = %self.name, method, "locale override refused: {e}");
            }
        }

        // The tall window from createTarget keeps headless-shell's 800x600
        // screen, and a window larger than its screen is a bot signal. Report
        // a portrait monitor that holds the window instead; width/height 0 leave
        // the window's own metrics untouched. Best-effort like the overrides
        // above.
        if tall_window
            && let Err(e) = conn
                .send_recv(
                    "Emulation.setDeviceMetricsOverride",
                    serde_json::json!({
                        "width": 0,
                        "height": 0,
                        "deviceScaleFactor": 0,
                        "mobile": false,
                        "screenWidth": CHROME_SCREEN_WIDTH,
                        "screenHeight": CHROME_SCREEN_HEIGHT,
                    }),
                    Some(&session_id),
                    self.page_timeout,
                )
                .await
        {
            tracing::debug!(renderer = %self.name, "screen override refused: {e}");
        }

        // Forward the caller's custom request headers. These were dropped on the
        // CDP path entirely (only the HTTP tier honored them), so a documented
        // `headers` field silently did nothing on any browser render. Additive:
        // skipped when the caller passed none, so the default render sends
        // byte-identical CDP traffic. Best-effort like the UA override above.
        //
        // Scope note: `setExtraHTTPHeaders` applies to EVERY request the page
        // makes, including cross-origin subresources — the standard browser
        // behaviour (Playwright/Puppeteer `setExtraHTTPHeaders` are identical),
        // but broader than the HTTP tier, which decorates only the single main
        // fetch. A caller must therefore not put cross-origin-sensitive
        // credentials (e.g. `Authorization`) here for a browser render; the docs
        // carry this warning. Scoping to the main document would require enabling
        // `Fetch` request interception on every render (it is otherwise only on
        // for proxy-auth / blocklist), a latency cost the engine deliberately
        // avoids on the hot path.
        if !extra_headers.is_empty() {
            conn.send_recv(
                "Network.setExtraHTTPHeaders",
                serde_json::json!({ "headers": extra_headers }),
                Some(&session_id),
                self.page_timeout,
            )
            .await
            .ok();
        }

        // cf_clearance reuse (chrome family only — lightpanda can't execute a
        // Cloudflare challenge, and routes Network.* through Emulation.* so
        // setCookie/getCookies aren't reliable). Compute the cache key once;
        // inject a still-valid cached clearance cookie BEFORE navigating so
        // Cloudflare serves the real page instead of a challenge.
        //
        // The cookie is bound by Cloudflare to (IP, UA, TLS/JA3), so all three
        // are pinned: the sticky-per-host proxy keeps the IP (part of the key),
        // `effective_ua` keeps the UA (also part of the key — a caller-supplied
        // UA override must not replay a cookie solved under a different one),
        // and this IS Chrome so the JA3 matches.
        let clearance_key: Option<String> = if self.name == "lightpanda" {
            None
        } else {
            url::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_string()))
                .map(|host| {
                    let proxy_id = crate::REQUEST_PROXY
                        .try_with(|p| p.as_ref().map(|e| e.raw().to_string()))
                        .ok()
                        .flatten()
                        // The residential tier's own exit: keyed by its sticky
                        // session so a cookie solved on one exit is replayed on
                        // that exit only, never on our datacenter IP or on
                        // another residential IP.
                        .or_else(|| {
                            self.proxy_auth_base.as_ref().map(|_| {
                                let session = crate::REQUEST_PROXY_SESSION
                                    .try_with(|s| s.clone())
                                    .ok()
                                    .flatten();
                                format!("{}:{}", self.name, session.as_deref().unwrap_or("-"))
                            })
                        });
                    crate::clearance::ClearanceCache::key(&host, proxy_id.as_deref(), effective_ua)
                })
        };
        // Single-flight on a key that has challenged before: the first fetch to it
        // without a fresh cookie holds the solve lock across navigate+capture, so
        // a crawl's concurrent pages wait for that one solve instead of all
        // meeting the challenge at once. A key that never earned a cookie is not
        // locked at all (it would queue every render of a plain host behind the
        // one before it). A waiter waits only while it could still sit out a
        // whole render of the solver and then run its own (`room`): the solver
        // holds the lock until its render ends, which on a challenged page is
        // the whole nav budget (14 to 18 s on tomatina.com). Below about twice
        // the nav budget (an 18 s caller) `room` is zero, so a burst there runs
        // its solves side by side rather than one in the lock and the rest out
        // of time; a crawl or a default-deadline call still waits for the cookie.
        // `_solve_guard` releases when fetch_inner returns.
        let mut _solve_guard: Option<tokio::sync::OwnedMutexGuard<()>> = None;
        let inject_cookies = match &clearance_key {
            None => None,
            Some(key) => {
                let render = crate::REQUEST_NAV_BUDGET
                    .try_with(|b| *b)
                    .ok()
                    .flatten()
                    .unwrap_or(self.nav_budget)
                    + SNAPSHOT_RESERVE;
                let room = deadline.remaining().saturating_sub(render * 2);
                match crate::clearance::clearance_cache()
                    .solve_turn(key, room)
                    .await
                {
                    crate::clearance::SolveTurn::Cached(cookies) => Some(cookies),
                    crate::clearance::SolveTurn::Solver(guard) => {
                        _solve_guard = Some(guard);
                        None
                    }
                    crate::clearance::SolveTurn::Alone => None,
                }
            }
        };
        if let Some(cookies) = &inject_cookies {
            for c in cookies {
                let _ = conn
                    .send_recv(
                        "Network.setCookie",
                        serde_json::json!({
                            "name": c.name,
                            "value": c.value,
                            "domain": c.domain,
                            "path": c.path,
                            "secure": c.secure,
                            "httpOnly": c.http_only,
                        }),
                        Some(&session_id),
                        self.page_timeout,
                    )
                    .await;
            }
            tracing::debug!(
                url = %LogUrl(&url),
                count = cookies.len(),
                "injected cached clearance cookies",
            );
        }
        if self.name != "lightpanda"
            && let Some(domain) = google_consent_domain(url)
        {
            let _ = conn
                .send_recv(
                    "Network.setCookie",
                    serde_json::json!({
                        "name": "SOCS",
                        "value": GOOGLE_CONSENT_REJECT_ALL,
                        "domain": domain,
                        "path": "/",
                        "secure": true,
                    }),
                    Some(&session_id),
                    self.page_timeout,
                )
                .await;
        }

        // Subscribe to events BEFORE navigating so we don't miss loadEventFired.
        let events_rx = conn.subscribe();

        // Credentials for the `Fetch.authRequired` pump. Priority:
        //   1. The per-request rotated proxy's own embedded `user:pass`
        //      (REQUEST_PROXY) — takes precedence so a BYOP/rotated proxy
        //      authenticates correctly.
        //   2. Otherwise the chrome_proxy tier's DataImpulse base creds, with
        //      the country suffix composed from REQUEST_COUNTRY → default → none.
        //   A caller-supplied (BYOP) proxy never gets (2): those are the
        //   operator's credentials and the caller runs that proxy.
        let request_proxy = crate::REQUEST_PROXY.try_with(|p| p.clone()).ok().flatten();
        let caller_proxy = request_proxy
            .as_ref()
            .is_some_and(|e| e.is_caller_supplied());
        let request_proxy_auth: Option<(String, String)> =
            request_proxy.as_ref().and_then(|e| e.auth().cloned());
        let effective_creds: Option<(String, String)> = request_proxy_auth.or_else(|| {
            if caller_proxy {
                return None;
            }
            let req_country = crate::REQUEST_COUNTRY
                .try_with(|c| c.clone())
                .ok()
                .flatten();
            let session = crate::REQUEST_PROXY_SESSION
                .try_with(|s| s.clone())
                .ok()
                .flatten();
            self.base_proxy_credentials(req_country.as_deref(), session.as_deref())
        });
        let auth_active = effective_creds.is_some();

        // Enable request interception. Must be done before `Page.navigate`
        // because `Fetch.enable` pauses the document request too — the pump must
        // already be consuming `Fetch.requestPaused` by then.
        //
        // Unconditional: the pump is what validates every destination the
        // browser reaches on its own (redirects, JS navigation, iframes, XHR),
        // which the route-layer check cannot see. `intercept_active` now decides
        // only whether the ad/resource blocklist runs alongside that check.
        //
        // Patterns are ALWAYS `[*]`. Chrome rejects an empty `patterns` array
        // together with `handleAuthRequests: true` (`-32602 Can't specify empty
        // patterns with handleAuth set`), which silently broke every proxy that
        // needs auth — e.g. DataImpulse — on the Chrome path. With `[*]` the
        // browser pauses every request, so the pump MUST answer them all or the
        // page hangs.
        //
        // A failure here propagates: a tier whose destinations we cannot check
        // must not be used, and the ladder falls through to the next one.
        let intercept_active = self.intercept_active_for(url);
        {
            let mut params = serde_json::Map::new();
            params.insert(
                "patterns".into(),
                serde_json::json!([{ "urlPattern": "*" }]),
            );
            if auth_active {
                params.insert("handleAuthRequests".into(), serde_json::json!(true));
            }
            conn.send_recv(
                "Fetch.enable",
                serde_json::Value::Object(params),
                Some(&session_id),
                self.page_timeout,
            )
            .await?;
        }

        // Auto-attach child targets (out-of-process iframes, workers) so the
        // pump can enable interception on them as they appear. Without this
        // their requests never surface on our session and escape the
        // destination check entirely. `waitForDebuggerOnStart: true` because the
        // request that matters is the child's own first navigation, which would
        // otherwise outrun `Fetch.enable`; the pump resumes every child it sees,
        // and a child it cannot intercept is closed rather than resumed. Best-effort — a browser without
        // the command keeps the previous behaviour rather than failing the
        // render.
        let _ = conn
            .send_recv(
                "Target.setAutoAttach",
                serde_json::json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": true,
                    "flatten": true,
                }),
                Some(&session_id),
                self.page_timeout,
            )
            .await;
        // Not repeated at browser scope. Service workers and shared workers are
        // not children of the page target, so this does not reach them, and
        // their `fetch` is the one remaining path that can carry a response back
        // into the page. Browser-scope auto-attach delivers those events with no
        // `sessionId`, so the pump cannot tell which render they belong to
        // without tracking browser contexts. Left as a known gap; on LightPanda
        // `--block-private-networks` covers it, on chrome it does not.

        // Network-idle tracker fed by a sibling pump (spawned below in the
        // select!). Created before the `work` future because `work` borrows
        // it for the SPA poll's idle-exit gate.
        let net_tracker = Arc::new(NetworkActivityTracker::new());

        // The work future drives navigate → wait_for_load → post-navigate work.
        // It races against the interception pump via `tokio::select!`. The
        // pump never returns; when work completes, the pump future is dropped.
        // A residential-first attempt may raise the tier's nav budget for its own
        // call only (`REQUEST_NAV_BUDGET`); every other call keeps the tier's.
        let nav_budget = crate::REQUEST_NAV_BUDGET
            .try_with(|b| *b)
            .ok()
            .flatten()
            .unwrap_or(self.nav_budget)
            .min(deadline.remaining());
        // Owned here, outside the timed phase, so a navigation budget that cuts the
        // phase short still leaves what the consent polls saw.
        let mut consent_seen =
            crate::dismiss_cookies_requested().then(crate::consent::ConsentSeen::default);
        let work = async {
            // Tier 0 metric M2: time Page.navigate send → loadEventFired.
            let nav_t0 = Instant::now();
            let navigate_result = conn
                .send_recv(
                    "Page.navigate",
                    serde_json::json!({ "url": url }),
                    Some(&session_id),
                    self.page_timeout,
                )
                .await?;
            if let Some(error_text) = navigate_result
                .get("errorText")
                .and_then(|value| value.as_str())
            {
                return Err(CrwError::RendererError(format!(
                    "Navigation failed: {error_text}"
                )));
            }
            let nav_frame = navigate_result
                .get("frameId")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let status_code =
                wait_for_page_ready(events_rx, &session_id, self.page_timeout).await?;
            crw_core::metrics::metrics()
                .chrome_navigate_seconds
                .observe(nav_t0.elapsed().as_secs_f64());
            // latency-qn: log nav→load (the load-event wait) so the per-URL tail
            // breakdown shows load-wait vs post-navigate render (debug target).
            tracing::debug!(
                target: "render_phases",
                url = %LogUrl(&url),
                nav_to_load_ms = nav_t0.elapsed().as_millis() as u64,
                "nav timing",
            );
            // Post-navigate phase runs inside a budget race. On budget hit
            // we attempt a partial-DOM snapshot and return `truncated = true`;
            // `single.rs` decides success on md length.
            let phase = self.post_navigate_phase(
                conn,
                &session_id,
                url,
                wait_for_ms,
                &net_tracker,
                consent_seen.as_mut(),
            );
            // `nav_budget` was sized before the navigation, so a slow origin's
            // load (6.5 s on milanwillowglen.com) pushed this race past the
            // tier's outer timeout, which ends with the request's deadline:
            // the outer timeout fired first and the loaded page came back as a
            // bare Timeout with no snapshot. End the race early enough for the
            // snapshot below to run inside the deadline.
            let nav_budget = nav_budget.min(deadline.remaining().saturating_sub(SNAPSHOT_RESERVE));
            let (html, truncated, settled) = match tokio::time::timeout(nav_budget, phase).await {
                Ok(Ok(html)) => (html, false, false),
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    // Before `Page.stopLoading` (which cancels requests and moves
                    // the tracker): did the page already finish? The yields give
                    // the biased select a best-effort chance to feed queued
                    // `Network.*` events to the tracker first.
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                    }
                    let settled =
                        net_tracker.budget_settled(nav_frame.as_deref(), BUDGET_SETTLED_QUIET_MS);
                    // Name the tier that actually ran out, for the same reason
                    // `budget_truncated_warning()` does: this struct drives every
                    // CDP-speaking renderer, so a hardcoded "chrome" blamed Chrome
                    // for LightPanda's much smaller budget and sent anyone reading
                    // the logs to the wrong tier.
                    tracing::info!(
                        url = %LogUrl(&url),
                        renderer = %self.name,
                        budget_ms = nav_budget.as_millis() as u64,
                        settled,
                        in_flight = net_tracker.in_flight.load(Ordering::Relaxed),
                        frame_match = nav_frame.is_some()
                            && net_tracker.adopted_frame.get() == nav_frame.as_ref(),
                        "nav budget hit; attempting partial snapshot",
                    );
                    // Note on LightPanda. On 1.0.4 this stop crashed the whole
                    // browser: `Page.stopLoading` aborts a paused transfer but
                    // leaves it findable by request id, so the interception pump's
                    // next `Fetch.continueRequest` or the leftover
                    // `Fetch.failRequest` below resumed a transfer in `.delivering`
                    // and tripped `Transfer.unpark`, taking every render on it with
                    // it. Seen 7x in prod on 2026-11-15. Upstream fixed it in 1.0.5
                    // - a resume on an aborted-but-findable pause is now a no-op
                    // (reproduced on both binaries 2026-12-23) - but the stop buys
                    // nothing here either: LightPanda's snapshot does not need it,
                    // the target is closed next, and a busy single-threaded page
                    // does not answer it at all.
                    let stops = self.name != "lightpanda";
                    // The long read only on the Chrome family and only when the
                    // read is the result. LightPanda is single-threaded: a page
                    // that busy does not answer it at all, and the ladder (or the
                    // hedge waiting on it) would only start Chrome later.
                    let long = stops && crate::current_actions().is_none();
                    let (stop_budget, read_budget) =
                        snapshot_step_budgets(deadline.remaining(), stops, long);
                    if stops {
                        let _ = conn
                            .send_recv(
                                "Page.stopLoading",
                                serde_json::json!({}),
                                Some(&session_id),
                                stop_budget,
                            )
                            .await;
                    }
                    let html = Self::eval_html(conn, &session_id, read_budget)
                        .await
                        .unwrap_or_default();
                    crw_core::metrics::metrics()
                        .chrome_budget_truncated_total
                        .with_label_values(&[if html.is_empty() { "empty" } else { "ok" }])
                        .inc();
                    (html, true, settled)
                }
            };
            // Browser actions run on the loaded page, outside the nav-budget race
            // for the same reason the screenshot below is: the budget would cut a
            // long list short. They are sized into this tier's outer timeout
            // (`fetch`) instead. A challenge page is left alone: its elements are
            // not the site's, and the ladder escalates it to a tier that clears
            // it, which runs the list again on the real page.
            //
            // An EMPTY snapshot is not a dead page when the nav budget fired: the
            // partial read after `Page.stopLoading` has 2 s when actions follow
            // (`SHORT_READ_MAX`) and loses that race on
            // a heavy page that is fully alive (seen on the #658 page: content
            // filled, then an empty snapshot and a Timeout). The page is still
            // there, so the list runs on it and the read after it decides; only an
            // empty page that was NOT cut by the budget is skipped.
            let (html, actions) = match crate::current_actions() {
                Some(list)
                    if (!html.is_empty() || truncated) && !Self::is_wall(&html, truncated) =>
                {
                    let mut outcome = crate::actions::run(conn, &session_id, &list, deadline).await;
                    // Read the page the actions produced. A click may have
                    // started a navigation, so one retry after a beat. If both
                    // reads fail, the pre-action HTML is not what the caller asked
                    // for, so the outcome says the actions did not land.
                    // Every read is bounded by what is left of the request, never a
                    // fixed window: a read that outlives the deadline lets the tier's
                    // outer timeout cancel the whole render, page and all.
                    let read_window = || after_actions_read_window(deadline.remaining());
                    // No retry after a read that timed out: it has already used
                    // the long window, and a second one would spend it again.
                    // A navigation gap (the document gone under the read) and an
                    // empty answer are still retried.
                    let first = Self::eval_html(conn, &session_id, read_window()).await;
                    let timed_out = matches!(first, Err(CrwError::Timeout(_)));
                    let mut after = first.unwrap_or_default();
                    if after.is_empty()
                        && !timed_out
                        && deadline.remaining() > Duration::from_millis(1_500)
                    {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        after = Self::eval_html(conn, &session_id, read_window())
                            .await
                            .unwrap_or_default();
                    }
                    let html = if after.is_empty() {
                        outcome.failed.get_or_insert_with(|| {
                            "the page could not be read after the actions ran".into()
                        });
                        html
                    } else {
                        after
                    };
                    (html, Some(outcome))
                }
                _ => (html, None),
            };
            // The status above is the first document's. An anti-bot challenge
            // (Cloudflare's answers 403, AWS WAF's 202) reloads into the real
            // page once it clears, and that page is the HTML read here, so
            // report its status, not the challenge's. A 404 or 410 is replaced
            // only while the page is still the URL asked for: a dead link that
            // redirects to the home page by script keeps its 404.
            let status_code = if (status_code >= 400 || status_code == 202)
                && !is_challenge_page(&html)
            {
                let target = serde_json::Value::from(url.to_string());
                let any_url = !matches!(status_code, 404 | 410);
                conn.send_recv(
                    "Runtime.evaluate",
                    serde_json::json!({
                        "expression": format!(
                            "(() => {{ const e = performance.getEntriesByType('navigation')[0]; \
                             const u = new URL({target}); \
                             return e && ({any_url} || (location.origin === u.origin && location.pathname === u.pathname)) \
                             ? e.responseStatus || 0 : 0; }})()"
                        ),
                        "returnByValue": true,
                    }),
                    Some(&session_id),
                    within(deadline, Duration::from_secs(2)),
                )
                .await
                .ok()
                .and_then(|v| v.pointer("/result/value").and_then(|s| s.as_u64()))
                .and_then(|s| u16::try_from(s).ok())
                .filter(|s| *s != 0)
                .unwrap_or(status_code)
            } else {
                status_code
            };
            // Screenshot capture runs AFTER the page-load budget race resolves,
            // with its own timeout. A full-page capture of a heavy page must not
            // be cancelled by the nav budget (which closes the WS mid-capture and
            // drops the screenshot). The session is still live here — the
            // partial-snapshot branch above uses it too.
            let screenshot = match crate::current_screenshot_req() {
                Some(req) => {
                    self.capture_screenshot(conn, &session_id, &req, tall_window)
                        .await
                }
                None => ScreenshotOutcome::default(),
            };
            // A page the caller's actions drove is left busy: the clicks loaded
            // more, and its scripts and WebGL keep running. On the software-GL
            // Chrome we run, that work held the GPU process at full load and
            // the browser deaf to CDP for up to a minute after the request had
            // answered (seen on the #658 page). Everything is read by now, so
            // freeze the page (timers, rAF and tasks stop) and stop its loads;
            // the target then closes at once. Best effort, short timeouts.
            if actions.is_some() {
                for (method, params) in [
                    ("Page.stopLoading", serde_json::json!({})),
                    (
                        "Page.setWebLifecycleState",
                        serde_json::json!({ "state": "frozen" }),
                    ),
                ] {
                    let _ = conn
                        .send_recv(
                            method,
                            params,
                            Some(&session_id),
                            within(deadline, Duration::from_secs(1)),
                        )
                        .await;
                }
            }
            Ok::<_, CrwError>((html, status_code, truncated, settled, screenshot, actions))
        };

        // Always-on XHR/fetch capture. Cheap when no JSON XHRs fire (events
        // skipped by mime/type filter). Bounded by NET_CAPTURE_MAX_BODIES and
        // NET_CAPTURE_MAX_TOTAL_BYTES so a chatty page can't OOM us.
        let captured: Arc<Mutex<Vec<CapturedNetworkResponse>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_pump =
            run_network_capture_pump(conn, conn.subscribe(), captured.clone(), &session_id);

        // `network` format: matched responses only, when the request asked.
        // Subscribed here, before `work` navigates, so no response is missed.
        let net_patterns = crate::current_network_patterns();
        let (net_stop_tx, net_stop_rx) = tokio::sync::watch::channel(false);
        let net_state: Arc<StdMutex<MatchedCapture>> = Arc::default();
        let net_rx = net_patterns.as_ref().map(|_| conn.subscribe());
        let net_pump = {
            let net_state = net_state.clone();
            let session_id = session_id.clone();
            async move {
                match (net_patterns, net_rx) {
                    (Some(p), Some(rx)) => {
                        run_matched_capture_pump(conn, rx, p, &session_id, net_stop_rx, net_state)
                            .await
                    }
                    _ => std::future::pending::<()>().await,
                }
            }
        };
        tokio::pin!(net_pump);

        // Network-idle pump (tracker constructed earlier). Fed by `Network.*`
        // events; SPA poll consults the tracker for an early exit when XHR
        // traffic settles before body innerText hits the threshold.
        let idle_pump = run_network_idle_pump(conn.subscribe(), net_tracker.clone(), &session_id);

        // A screenshot must render images/media/fonts; the default blocklist
        // strips them (fine for markdown, but leaves broken-image placeholders
        // in the capture). Relax resource-type blocking for screenshot
        // requests; host blocks (analytics/trackers) still apply.
        let screenshot_blocklist;
        let blocklist: &Blocklist = if crate::current_screenshot_req().is_some() {
            screenshot_blocklist = self.blocklist.for_screenshot();
            &screenshot_blocklist
        } else {
            &self.blocklist
        };

        // The intercept pump always runs; only the blocklist half is optional.
        let pump_blocklist = intercept_active.then_some(blocklist);
        let outbound_ctx = OutboundCtx {
            memo: Arc::new(StdMutex::new(HashMap::new())),
            render_limit: tokio::sync::Semaphore::new(PER_RENDER_RESOLVE_LIMIT),
            // A verdict that arrives after the request is already lost helps
            // nobody, so the check is bounded by the smallest thing that can end
            // it: the caller's remaining deadline, the tier's outer timeout, and
            // the post-navigate budget. Using `page_timeout` alone would have
            // given chrome 30s, well past the point the render is abandoned.
            // Accepted cost: on a tier with a small ceiling (LightPanda is
            // 2500ms) a cold lookup that queues can expire and drop that one
            // subresource, counted as `outbound_unresolved`.
            budget: self
                .nav_budget
                .min(self.page_timeout)
                .min(deadline.remaining()),
            doc_host: url::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_default(),
            unresolved: std::sync::atomic::AtomicBool::new(false),
            main_frame_id: target_id.clone(),
            refused_document: std::sync::atomic::AtomicBool::new(false),
            page_url: StdMutex::new(url.to_string()),
        };
        let outstanding: Outstanding = Arc::new(StdMutex::new(std::collections::HashSet::new()));
        let intercept_pump = run_intercept_pump(
            conn,
            conn.subscribe(),
            pump_blocklist,
            &session_id,
            &outbound_ctx,
            &outstanding,
            crate::dismiss_cookies_requested()
                .then(crate::consent::script)
                .filter(|s| !s.is_empty()),
        );
        let outcome = if auth_active {
            let auth_pump =
                run_auth_pump(conn, conn.subscribe(), effective_creds.clone(), &session_id);
            tokio::select! {
                biased;
                res = work => res,
                _ = intercept_pump => Err(CrwError::RendererError(
                    "interception pump exited unexpectedly".into(),
                )),
                _ = auth_pump => Err(CrwError::RendererError(
                    "auth pump exited unexpectedly".into(),
                )),
                _ = cap_pump => Err(CrwError::RendererError(
                    "network capture pump exited unexpectedly".into(),
                )),
                _ = &mut net_pump => Err(CrwError::RendererError(
                    "matched network capture pump exited unexpectedly".into(),
                )),
                _ = idle_pump => Err(CrwError::RendererError(
                    "network idle pump exited unexpectedly".into(),
                )),
            }
        } else {
            tokio::select! {
                biased;
                res = work => res,
                _ = intercept_pump => Err(CrwError::RendererError(
                    "interception pump exited unexpectedly".into(),
                )),
                _ = cap_pump => Err(CrwError::RendererError(
                    "network capture pump exited unexpectedly".into(),
                )),
                _ = &mut net_pump => Err(CrwError::RendererError(
                    "matched network capture pump exited unexpectedly".into(),
                )),
                _ = idle_pump => Err(CrwError::RendererError(
                    "network idle pump exited unexpectedly".into(),
                )),
            }
        };

        // Let the matched-capture pump finish the bodies it holds, inside the
        // request's deadline. Only a successful render waits; a failed one has
        // no document to return them with.
        if outcome.is_ok() && crate::network_requested() {
            let _ = net_stop_tx.send(true);
            // At most 1 s and at most half of what is left, so the URL read and
            // the page release after this keep their time.
            let drain = Duration::from_secs(1).min(deadline.remaining() / 2);
            let _ = tokio::time::timeout(drain, &mut net_pump).await;
        }
        let (network, network_missed) = net_state
            .lock()
            .map(|mut o| (std::mem::take(&mut o.network), o.missed + o.outstanding))
            .unwrap_or_default();

        // Any request whose check was still running when the pump was dropped is
        // still paused. Failing them explicitly releases the browser's own state
        // now rather than at target close, and makes the denial observable; the
        // target close behind us is the backstop, not the mechanism.
        let leftover: Vec<(String, String)> = outstanding
            .lock()
            .map(|o| o.iter().cloned().collect())
            .unwrap_or_default();
        if !leftover.is_empty() {
            use futures::stream::{FuturesUnordered, StreamExt};
            // Concurrent, under one overall cap. The pump has no in-flight limit
            // by design, so this set is unbounded, and failing them serially
            // would run past the caller's remaining deadline and let the outer
            // timeout fire in the middle of cleanup.
            let mut pending: FuturesUnordered<_> = leftover
                .into_iter()
                .map(|(sess, req_id)| async move {
                    let _ = conn
                        .send_recv(
                            "Fetch.failRequest",
                            serde_json::json!({
                                "requestId": req_id,
                                "errorReason": "BlockedByClient",
                            }),
                            Some(&sess),
                            Duration::from_secs(1),
                        )
                        .await;
                })
                .collect();
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                while pending.next().await.is_some() {}
            })
            .await;
        }

        // Deliberately no `Fetch.disable`. It auto-continues still-paused
        // requests, and the ones it would release are exactly the ones the guard
        // never got to judge: a `Fetch.requestPaused` still sitting in the
        // broadcast ring when the pump was dropped, or one lost to a `Lagged`
        // drop, is in no set we can fail explicitly. Disabling would let those
        // out unchecked, which is the hole this guard exists to close.
        //
        // Nothing leaks by leaving it on. `Fetch.enable` was sent against this
        // session, every render creates its own target and therefore its own
        // session, and the caller always closes that target: the legacy path
        // right after `fetch_inner` returns, the pooled path in `release()`,
        // which skips the close only in the cases where no target was ever
        // created. Anything still paused dies with the target, which is the
        // fail-closed outcome.
        // A denial the guard could not decide is our failure, not the origin's.
        // Both tiers resolve through the same resolver, so leaving this as a
        // navigation failure lets a DNS brown-out be reported as an unreachable
        // target: refunded, and invisible to the 5xx watchdog.
        let outcome = match outcome {
            // The policy refused the page's own document (a redirect into a
            // blocked range): terminal, so no later tier retries the destination.
            _ if outbound_ctx
                .refused_document
                .load(std::sync::atomic::Ordering::Relaxed) =>
            {
                tracing::warn!(
                    url = %LogUrl(&url),
                    tier = %self.name,
                    "SSRF policy refused the page document",
                );
                Err(crate::http_only::destination_refused(url))
            }
            Err(err)
                if outbound_ctx
                    .unresolved
                    .load(std::sync::atomic::Ordering::Relaxed) =>
            {
                tracing::warn!(
                    url = %LogUrl(&url),
                    tier = %self.name,
                    "outbound destination check unavailable",
                );
                Err(CrwError::RendererError(format!(
                    "outbound destination check unavailable ({err})"
                )))
            }
            other => other,
        };

        // Capture final URL after any redirects, before tearing down the target.
        // Best-effort: failures map to None and never propagate.
        let final_href = match outcome.as_ref() {
            Ok(_) => Self::eval_href(conn, &session_id, Duration::from_secs(2)).await,
            Err(_) => None,
        };

        // Capture clearance cookies on success, before the target is torn down.
        // `put` is a no-op when no clearance cookie is present, so a still-blocked
        // page caches nothing. This also self-heals a stale injected cookie: when
        // it was rejected, Chrome solves the fresh challenge and we capture the
        // new cookie here. Best-effort — never affects the fetch result.
        if let Some(key) = &clearance_key
            && outcome.is_ok()
        {
            let cookies = Self::capture_clearance_cookies(conn, &session_id, url).await;
            if !cookies.is_empty() {
                tracing::debug!(
                    url = %LogUrl(&url),
                    count = cookies.len(),
                    "captured clearance cookies",
                );
            }
            crate::clearance::clearance_cache().put(key, cookies);
        }

        // Target close is the caller's responsibility (pool's release() owns
        // it via the recorded target_id; legacy fetch_with_ws closes after
        // fetch_inner returns via its Cell-captured id).

        let (html, status_code, truncated, settled, screenshot, actions) = outcome?;

        if html.is_empty() && truncated {
            return Err(CrwError::Timeout(nav_budget.as_millis() as u64));
        }

        if !truncated
            && wait_for_ms.is_none()
            && crate::detector::looks_like_loading_placeholder(&html)
        {
            tracing::debug!(url = %LogUrl(&url), "Placeholder still present after stability poll");
        }

        let captured_drained = std::mem::take(&mut *captured.lock().await);
        Ok((
            html,
            status_code,
            truncated,
            settled,
            final_href,
            CdpCaptures {
                responses: captured_drained,
                network,
                network_missed,
                cookie_consent: consent_seen.as_ref().map(|s| s.outcome()),
            },
            screenshot,
            target_id,
            actions,
        ))
    }

    /// Post-navigate work: SPA selector wait, eval HTML, placeholder
    /// stability poll, challenge retry. Lives inside a `nav_budget` race;
    /// see `fetch_inner` for the timeout/snapshot fallback path.
    async fn post_navigate_phase(
        &self,
        conn: &CdpConnection,
        session_id: &str,
        url: &str,
        wait_for_ms: Option<u64>,
        net: &NetworkActivityTracker,
        consent: Option<&mut crate::consent::ConsentSeen>,
    ) -> CrwResult<String> {
        // Phase-timing measurement (latency-qn): which post-navigate phase eats
        // the render time? Emitted on the `render_phases` debug target (off in
        // prod RUST_LOG=info; enable with RUST_LOG=render_phases=debug for bench).
        let _pt0 = Instant::now();
        let mut t_stability_ms: u64 = 0;
        let mut t_challenge_ms: u64 = 0;
        // 2.5. Best-effort consent / CMP dismissal. Cookie banners can both
        // hide content behind an overlay and inflate `body.innerText` past
        // the SPA-readiness threshold prematurely (the banner copy alone
        // can clear 800 chars). Auto-mode only: if the caller pinned a
        // wait, they own the timing.
        //
        // A `dismissCookies` request never takes the accept clicker: it waits for
        // the consent script's reject outcome instead, even when the caller pinned
        // a wait, because it asked for this step explicitly.
        if let Some(seen) = consent {
            crate::consent::await_outcome(conn, session_id, seen, crate::consent::CAP).await;
        } else if wait_for_ms.is_none() {
            Self::dismiss_consent(conn, session_id).await;
        }

        // 3. Wait for initial JS work. Caller-supplied `wait_for_ms` wins —
        // sleep that long. Otherwise jump straight to the SPA selector poll;
        // the poll exits in ~200ms on static pages where `main`/`article`/etc.
        // are already mounted, and waits up to SPA_SELECTOR_MAX_MS for SPAs
        // that hydrate after `loadEventFired`.
        let _sel_t = Instant::now();
        if let Some(wait) = wait_for_ms {
            tokio::time::sleep(Duration::from_millis(wait)).await;
        } else if !Self::wait_for_spa_selector(
            conn,
            session_id,
            self.page_timeout,
            net,
            self.spa_selector_max,
            self.fast_ready,
        )
        .await
        {
            tracing::debug!(url = %LogUrl(&url), "SPA selector poll exhausted budget");
        }
        let t_selector_ms = _sel_t.elapsed().as_millis() as u64;

        // 3b. Skeleton region still filling → wait for its data. 4b only sees
        // small pages with English loading copy; a search app is neither. On
        // kiwi.com the selector poll above exits at ~3s on 1.2k chars of
        // filters and footer, while the result list is still five grey
        // placeholder cards that fill at 6-18s. It runs before the snapshot:
        // a grid can fill between a snapshot and the probe, and the probe then
        // sees nothing to wait for while the snapshot still holds the
        // placeholders (jbhifi, after the poll hands over).
        if self.skeleton_wait_applies(wait_for_ms) {
            let _sk_t = Instant::now();
            Self::wait_for_skeleton_fill(conn, session_id, url, self.page_timeout).await;
            t_stability_ms += _sk_t.elapsed().as_millis() as u64;
        }

        // 4. Get rendered HTML.
        let mut html = Self::eval_html(conn, session_id, self.page_timeout).await?;

        // 4b. SPA loading placeholder → poll for content stability.
        if wait_for_ms.is_none() && crate::detector::looks_like_loading_placeholder(&html) {
            tracing::info!(
                url = %LogUrl(&url),
                "Loading placeholder detected, polling for content stability",
            );
            let _stab_t = Instant::now();
            match Self::poll_until_content_stable(conn, session_id, self.page_timeout).await {
                Ok(stable) => html = stable,
                Err(e) => tracing::warn!("Content stability polling failed: {e}"),
            }
            t_stability_ms += _stab_t.elapsed().as_millis() as u64;
        }

        // 4c. Auto-mode lazy-load pass: scroll viewport-by-viewport so
        // infinite-scroll feeds, lazy images, and below-the-fold hydration
        // appear in the snapshot. Gated:
        // - skip when caller pinned wait_for_ms (explicit budget)
        // - skip on challenge / placeholder shells (nothing to scroll)
        // - skip when HTML is already large (almost certainly fully-rendered)
        //   unless we see explicit lazy-load markers
        // Stricter gate: only scroll when explicit lazy-load markers exist.
        // Empirically, scrolling healthy pages adds latency without lift, and
        // pushes some heavy renders past the deadline.
        let has_lazy_markers = html.contains("loading=\"lazy\"")
            || html.contains("data-src=")
            || html.contains("infinite-scroll")
            || html.contains("lazy-load");
        // - skip when the caller sent browser actions: the list is in charge of
        //   the page, and a pass of our own would run before it unasked
        if wait_for_ms.is_none()
            && crate::current_actions().is_none()
            && has_lazy_markers
            && html.len() < AUTO_SCROLL_HTML_SIZE_LIMIT
            && !is_challenge_page(&html)
            && !crate::detector::looks_like_loading_placeholder(&html)
        {
            let scroll_timeout = Duration::from_millis(AUTO_SCROLL_BUDGET_MS);
            let scroll_timeout = scroll_timeout.min(self.page_timeout);
            tokio::time::timeout(
                scroll_timeout,
                Self::auto_scroll(conn, session_id, scroll_timeout),
            )
            .await
            .ok();
            // Re-snapshot after scrolling so any lazy-loaded content is captured.
            html = Self::eval_html(conn, session_id, self.page_timeout).await?;
        }

        // 4d. Click-to-reveal pass: expand collapsed accordions / "load more"
        // CTAs that hide article body behind a click. Gated to pages that
        // actually have markers — pure content pages are skipped.
        let has_reveal_markers = html.contains(r#"aria-expanded="false""#)
            || html.contains("load-more")
            || html.contains("show-more")
            || {
                let lower = html.to_ascii_lowercase();
                lower.contains(">load more<")
                    || lower.contains(">show more<")
                    || lower.contains(">read more<")
                    || lower.contains(">show full<")
                    || lower.contains(">view all<")
            };
        // Not with browser actions either: an automatic click before the
        // caller's own would load a page they did not ask for, or close an
        // accordion their list then opens again.
        if wait_for_ms.is_none()
            && crate::current_actions().is_none()
            && has_reveal_markers
            && html.len() < AUTO_SCROLL_HTML_SIZE_LIMIT
            && !is_challenge_page(&html)
            && !crate::detector::looks_like_loading_placeholder(&html)
        {
            let click_timeout = Duration::from_millis(AUTO_CLICK_BUDGET_MS);
            let click_timeout = click_timeout.min(self.page_timeout);
            tokio::time::timeout(
                click_timeout,
                Self::auto_click_reveal(conn, session_id, click_timeout),
            )
            .await
            .ok();
            html = Self::eval_html(conn, session_id, self.page_timeout).await?;
        }

        // 5. Challenge retry loop for Cloudflare/anti-bot interstitials.
        // Bounded by `self.challenge_max_retries` (config); 0 disables it so
        // anti-bot recovery falls to the stealth/auto-egress tier instead of
        // burning the deadline here (the Firecrawl/Spider approach).
        if self.challenge_max_retries > 0 && is_challenge_page(&html) {
            let _chal_t = Instant::now();
            tracing::info!(
                url = %LogUrl(&url),
                "Challenge page detected, waiting for auto-resolve",
            );
            for attempt in 1..=self.challenge_max_retries {
                tokio::time::sleep(Duration::from_millis(CHALLENGE_POLL_INTERVAL_MS)).await;
                html = Self::eval_html(conn, session_id, self.page_timeout).await?;
                if !is_challenge_page(&html) {
                    tracing::info!(url = %LogUrl(&url), attempt, "Challenge cleared");
                    break;
                }
                tracing::debug!(url = %LogUrl(&url), attempt, "Challenge still active, retrying");
            }
            t_challenge_ms = _chal_t.elapsed().as_millis() as u64;
        }

        // latency-qn render-phase breakdown (debug target; off in prod).
        let total_ms = _pt0.elapsed().as_millis() as u64;
        tracing::debug!(
            target: "render_phases",
            url = %LogUrl(&url),
            total_ms,
            selector_ms = t_selector_ms,
            stability_ms = t_stability_ms,
            challenge_ms = t_challenge_ms,
            other_ms = total_ms.saturating_sub(t_selector_ms + t_stability_ms + t_challenge_ms),
            html_len = html.len(),
            "render phases",
        );

        Ok(html)
    }

    /// Measure the content box (Page.getLayoutMetrics) in CSS px. `None` when
    /// it cannot be measured; [`full_page_area`] decides what that means.
    async fn content_size(&self, conn: &CdpConnection, session_id: &str) -> Option<(f64, f64)> {
        let m = conn
            .send_recv(
                "Page.getLayoutMetrics",
                serde_json::json!({}),
                Some(session_id),
                self.page_timeout,
            )
            .await
            .ok()?;
        // clip coords are CSS px => prefer cssContentSize; contentSize is the older-Chrome fallback.
        let size = m.get("cssContentSize").or_else(|| m.get("contentSize"))?;
        let w = size.get("width").and_then(|v| v.as_f64())?;
        let h = size.get("height").and_then(|v| v.as_f64())?;
        Some((w, h))
    }

    /// Locate `screenshotSelector` on the page and turn its box into a clip.
    /// `Err(Some(warning))` when the selector gives nothing to capture,
    /// `Err(None)` when the probe itself failed (logged, no warning).
    async fn element_area(
        &self,
        conn: &CdpConnection,
        session_id: &str,
        selector: &str,
        max_h: f64,
    ) -> Result<ElementClip, Option<&'static str>> {
        // The probe runs in an isolated world: the page's own JS cannot see the
        // selector or replace `querySelector` to falsify the box.
        // One budget for the three round trips: the script bounds itself to
        // ~1.75 s, and a page whose main thread never yields must not hold the
        // scrape for a full page timeout.
        let started = Instant::now();
        let left = || {
            PROBE_TIMEOUT
                .min(self.page_timeout)
                .saturating_sub(started.elapsed())
        };
        let context_id = self.isolated_world(conn, session_id, left).await;
        if context_id.is_none() {
            tracing::warn!("screenshotSelector: no isolated world, probe skipped");
            return Err(None);
        }
        let resp = conn
            .send_recv(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": element_probe_expression(selector),
                    "awaitPromise": true,
                    "returnByValue": true,
                    "contextId": context_id,
                }),
                Some(session_id),
                left(),
            )
            .await
            .map_err(|e| {
                tracing::warn!("screenshotSelector probe failed: {e}");
                None
            })?;
        if let Some(ex) = resp.get("exceptionDetails") {
            // The probe threw inside the page (a DOM error, a page that tore
            // its document down):
            // not the caller's selector, so no selector warning.
            tracing::warn!("screenshotSelector probe threw: {ex}");
            return Err(None);
        }
        let value = resp.pointer("/result/value");
        if value.and_then(|v| v.get("invalid")).is_some() {
            return Err(Some(crate::SCREENSHOT_SELECTOR_INVALID));
        }
        value
            .and_then(|v| serde_json::from_value::<ElementBox>(v.clone()).ok())
            .and_then(|b| element_clip(b, max_h))
            .ok_or(Some(crate::SCREENSHOT_SELECTOR_NO_MATCH))
    }

    /// A fresh isolated world in the page's main frame, for the selector probe.
    async fn isolated_world(
        &self,
        conn: &CdpConnection,
        session_id: &str,
        left: impl Fn() -> Duration,
    ) -> Option<i64> {
        let tree = conn
            .send_recv(
                "Page.getFrameTree",
                serde_json::json!({}),
                Some(session_id),
                left(),
            )
            .await
            .ok()?;
        let frame_id = tree.pointer("/frameTree/frame/id")?.as_str()?.to_string();
        let world = conn
            .send_recv(
                "Page.createIsolatedWorld",
                serde_json::json!({ "frameId": frame_id, "worldName": "crw-screenshot" }),
                Some(session_id),
                left(),
            )
            .await
            .ok()?;
        world.get("executionContextId")?.as_i64()
    }

    /// Capture via CDP `Page.captureScreenshot` with its OWN timeout,
    /// independent of the page-load `nav_budget`. This MUST run outside the
    /// nav-budget race: a full-page capture of a heavy/tall page can take
    /// several seconds, and if it competes with (and is cancelled by) the
    /// budget the in-flight WS request dies ("WS closed") and the screenshot is
    /// silently dropped. Best-effort: no data (and a log line) on failure so
    /// the scrape still returns its content. Raw base64 is kept undecoded;
    /// `single.rs` wraps the `data:` URL prefix.
    async fn capture_screenshot(
        &self,
        conn: &CdpConnection,
        session_id: &str,
        req: &crate::ScreenshotReq,
        tall_window: bool,
    ) -> ScreenshotOutcome {
        let max_h = capture_max_height(req.format);
        let area = if let Some(selector) = req.selector.as_deref() {
            // One outer bound on the whole probe, socket writes included.
            let probe = tokio::time::timeout(
                PROBE_TIMEOUT.min(self.page_timeout),
                self.element_area(conn, session_id, selector, max_h),
            );
            match probe.await.unwrap_or(Err(None)) {
                Ok(clip) => ShotArea::Element(clip),
                Err(warning) => {
                    return ScreenshotOutcome {
                        data: None,
                        warning,
                    };
                }
            }
        } else if req.full_page {
            if tall_window {
                // Shrink the layout viewport to one desktop screen first: the
                // measured content size is never smaller than the viewport, so a
                // short page would otherwise come out padded to the tall window.
                let _ = conn
                    .send_recv(
                        "Emulation.setDeviceMetricsOverride",
                        serde_json::json!({
                            "width": CHROME_WINDOW_WIDTH,
                            "height": SCREENSHOT_VIEWPORT_HEIGHT,
                            "deviceScaleFactor": 1,
                            "mobile": false,
                            "screenWidth": CHROME_SCREEN_WIDTH,
                            "screenHeight": CHROME_SCREEN_HEIGHT,
                        }),
                        Some(session_id),
                        self.page_timeout,
                    )
                    .await;
            }
            let size = self.content_size(conn, session_id).await;
            let area = full_page_area(size, req.format, max_h);
            if let (Some((_, h)), ShotArea::FullPage(Some(_))) = (size, area) {
                tracing::warn!(
                    content_height = h,
                    cap = max_h,
                    "full-page screenshot clipped to height cap (#161 OOM guard)"
                );
            }
            area
        } else if tall_window {
            ShotArea::TallWindowTop
        } else {
            ShotArea::Viewport
        };
        let data = match conn
            .send_recv(
                "Page.captureScreenshot",
                screenshot_params(area, req.format, req.quality),
                Some(session_id),
                self.page_timeout,
            )
            .await
        {
            Ok(resp) => resp
                .get("data")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            Err(e) => {
                tracing::warn!("Page.captureScreenshot failed: {e}");
                None
            }
        };
        ScreenshotOutcome {
            data,
            warning: None,
        }
    }
}

/// Pure decision: does the current poll tick indicate the rendered page has
/// stabilised? Returns `false` on the first tick (`prev_len == 0`) so that at
/// least two observations are required. `placeholder_gone` must be `true`
/// (the rendered HTML no longer looks like a loading placeholder).
///
/// Size tolerance is 5% of `prev_len` with a 500-byte floor, so noise from
/// small DOM updates (timestamps, counters) does not reset stability.
/// Returns `[visible skeleton elements, body text length, html length, region
/// text length]`, where the region is the skeletons' parent elements: the list
/// the placeholders stand in for, which is where the real items appear.
/// Inputs are excluded: their `placeholder` is an attribute, not a loading
/// state. The count stops at 50; past the threshold the number does not matter.
static SKELETON_PROBE_JS: LazyLock<String> = LazyLock::new(|| {
    format!(
        r#"(() => {{
    const sel = {SKELETON_SELECTOR:?};
    let n = 0;
    const parents = new Set();
    for (const e of document.querySelectorAll(sel)) {{
        if (e.tagName === 'INPUT' || e.tagName === 'TEXTAREA') continue;
        const r = e.getBoundingClientRect();
        if (r.width === 0 || r.height === 0) continue;
        if (e.parentElement) parents.add(e.parentElement);
        if (++n >= 50) break;
    }}
    let region = 0;
    for (const p of parents) region += (p.innerText || '').length;
    const t = (document.body && document.body.innerText) || '';
    return [n, t.length, document.documentElement.outerHTML.length, region];
}})()"#
    )
});

/// Elements that stand in for content still loading. Shared by the probe and
/// the selector poll's handover so the two never disagree on what a skeleton is.
const SKELETON_SELECTOR: &str = r#"[class*="skeleton" i],[class*="placeholder" i],[class*="shimmer" i],[data-test*="placeholder" i],[data-testid*="placeholder" i],[data-test*="skeleton" i],[data-testid*="skeleton" i],[aria-busy="true"]"#;

/// Visible skeleton elements that mark a region waiting for data. Fewer is
/// usually decoration.
const SKELETON_MIN_ELEMENTS: u64 = 3;

/// Longest wait for a skeleton region to fill. Kiwi's result list filled 6-18s
/// after navigation and the skeleton is up by ~3s; the tier's nav budget still
/// bounds the whole render.
const SKELETON_WAIT_MAX_MS: u64 = 9000;

/// Text the skeleton region has to gain before it counts as filled. Kiwi's
/// went from 0 to 540-654 chars when the first five offers rendered, and stayed
/// at 0 through every intermediate loading view.
const SKELETON_REGION_MIN_GROWTH: u64 = 200;

/// Ticks (at [`CONTENT_STABILITY_TICK_MS`]) with no change at all after which
/// nothing is loading any more. Kiwi's DOM never stood still for more than
/// ~1s while its search ran; a page whose placeholders are images the
/// blocklist dropped stands still from the first tick and costs 1.5s.
const SKELETON_IDLE_TICKS: u32 = 3;

#[derive(Debug, Clone, Copy)]
struct SkeletonSample {
    skeletons: u64,
    text_len: u64,
    html_len: u64,
    region_len: u64,
}

/// Decides when a skeleton region has filled. Pure, so it can be driven by
/// recorded traces.
#[derive(Debug)]
struct SkeletonWait {
    /// Most page text seen so far in this wait.
    peak_text: u64,
    base_region: u64,
    prev: SkeletonSample,
    idle: u32,
}

impl SkeletonWait {
    fn new(first: SkeletonSample) -> Self {
        Self {
            peak_text: first.text_len,
            base_region: first.region_len,
            prev: first,
            idle: 0,
        }
    }

    /// Feed one sample; `Some(reason)` means snapshot now.
    ///
    /// Filled: the skeleton region gained real text and held still for one
    /// tick, or the skeleton went away and the page holds at least as much
    /// text as it has shown at any point in the wait.
    /// Whole-page text is no use for the first test: Kiwi's price calendar
    /// loads outside the result list and grows the page 1223 -> 1845 chars
    /// with no offer on screen. The shrink check matters for the second: Kiwi
    /// swaps its skeleton for a shorter loading view (902 chars) first. The
    /// bar is the peak, not the text at the start: a wait that starts while the
    /// page is still building (~400 chars on Kiwi) would otherwise read that
    /// 902-char view as content.
    /// Idle: nothing changed at all for [`SKELETON_IDLE_TICKS`] ticks.
    fn observe(&mut self, s: SkeletonSample) -> Option<&'static str> {
        let arrived = s.region_len >= self.base_region + SKELETON_REGION_MIN_GROWTH
            && s.region_len.abs_diff(self.prev.region_len) <= (self.prev.region_len / 20).max(50);
        let cleared = s.skeletons < SKELETON_MIN_ELEMENTS && s.text_len >= self.peak_text;
        self.peak_text = self.peak_text.max(s.text_len);
        if s.text_len == self.prev.text_len && s.html_len == self.prev.html_len {
            self.idle += 1;
        } else {
            self.idle = 0;
        }
        self.prev = s;
        if arrived {
            Some("filled")
        } else if cleared {
            Some("cleared")
        } else if self.idle >= SKELETON_IDLE_TICKS {
            Some("idle")
        } else {
            None
        }
    }
}

fn is_content_stable(prev_len: u64, curr_len: u64, placeholder_gone: bool) -> bool {
    if prev_len == 0 || !placeholder_gone {
        return false;
    }
    let tolerance = (prev_len / 20).max(500);
    curr_len.abs_diff(prev_len) <= tolerance
}

/// Pure decision for a full-page capture: given the page content box and the
/// height cap, return `Some((width, cap))` when the page is TALLER than the cap
/// (=> must clip to avoid OOMing Chrome) or `None` when it fits (=> keep the
/// plain captureBeyondViewport shot, byte-identical to before).
fn screenshot_clip(content_w: f64, content_h: f64, max_h: f64) -> Option<(f64, f64)> {
    if content_h > max_h {
        Some((content_w, max_h))
    } else {
        None
    }
}

/// Pure decision: does the SPA poll tick indicate the page is ready to
/// snapshot? `text_len` is the body innerText length returned from the JS
/// eval, with `-1` signaling "selector not yet mounted". Threshold matches
/// [`SPA_BODY_TEXT_MIN_CHARS`].
/// The expression the selector poll evaluates each tick: body text length,
/// `-1` while no content container is mounted, and on the legacy path `-2`
/// once a placeholder grid is showing (see [`SKELETON_SELECTOR`]).
fn spa_poll_expression(fast_ready: bool) -> String {
    if fast_ready {
        r#"(() => { const t = (document.body && document.body.innerText) || ""; return t.trim().length; })()"#.to_string()
    } else {
        // -2 hands over to the skeleton wait: a page showing a placeholder
        // grid is waiting for data, and the wait knows when it has filled.
        // Without this, Kiwi's skeleton sat through most of the 8s budget
        // here, below the text bar, and the fill wait left after it no
        // longer fit the tier's nav budget.
        format!(
            r#"(() => {{
                let k = 0;
                for (const e of document.querySelectorAll({skel:?})) {{
                    if (e.tagName === 'INPUT' || e.tagName === 'TEXTAREA') continue;
                    const r = e.getBoundingClientRect();
                    if (r.width === 0 || r.height === 0) continue;
                    if (++k >= {min}) return -2;
                }}
                const t = ((document.body && document.body.innerText) || "").trim().length;
                if (!document.querySelector({sel:?})) return -3 - t;
                return t;
            }})()"#,
            sel = SPA_CONTENT_SELECTORS,
            skel = SKELETON_SELECTOR,
            min = SKELETON_MIN_ELEMENTS,
        )
    }
}

/// One sample of the legacy (selector) poll, decoded from the number the
/// poll expression returns: `-2` hands over to the skeleton wait, `>= 0` is
/// the body text length with a content selector mounted, and `-3 - n` is
/// `n` chars of body text with no content selector on the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacySample {
    Skeleton,
    Mounted(i64),
    Unmounted(i64),
}

impl LegacySample {
    fn decode(v: i64) -> Self {
        match v {
            -2 => Self::Skeleton,
            v if v >= 0 => Self::Mounted(v),
            v => Self::Unmounted((-3 - v).max(0)),
        }
    }
}

/// Whether the legacy poll may snapshot now. `idle` is networkIdle over
/// [`NETWORK_IDLE_QUIET_MS`]; `settled` is the stricter quiet the nav-budget
/// log calls settled ([`BUDGET_SETTLED_QUIET_MS`], adopted frame).
///
/// A page with no content selector (example.com: one paragraph and a script
/// that adds translations) used to have no exit at all and sat out the whole
/// nav budget after it had finished. It now exits once it has text past the
/// content floor and its network has settled. Pages with a mounted selector
/// keep their exits unchanged.
fn legacy_poll_ready(sample: LegacySample, idle: bool, settled: bool) -> bool {
    match sample {
        LegacySample::Skeleton => true,
        LegacySample::Mounted(t) => is_spa_text_ready(t) || idle,
        LegacySample::Unmounted(t) => t >= SPA_CONTENT_FLOOR_CHARS && settled,
    }
}

fn is_spa_text_ready(text_len: i64) -> bool {
    text_len >= SPA_BODY_TEXT_MIN_CHARS as i64
}

#[cfg(test)]
mod tests {
    use super::{
        BLOCK_LABEL_RESUME_FAILED, BLOCK_LABEL_WORKER_RESUMED, CdpRenderer, ChildAction, CrwError,
        SKELETON_PROBE_JS, SKELETON_SELECTOR, STEALTH_DEFAULT_LANGUAGES, STEALTH_JS,
        SkeletonSample, SkeletonWait, build_auth_response, child_enable_failure_action,
        chrome_ua_metadata, geo_accept_language, is_content_stable, is_method_not_found,
        is_proxy_tunnel_error, language_locale, outbound_block_label, screenshot_clip,
        spa_poll_expression, split_caller_headers, ua_override_params,
    };
    use std::collections::HashMap;
    use std::time::Duration;

    #[test]
    fn create_target_params_sizes_only_as_a_new_window() {
        let p = super::create_target_params(true, Some("ctx1"));
        assert_eq!(p["width"], 1280);
        assert_eq!(p["height"], 2400);
        assert_eq!(p["newWindow"], true);
        assert_eq!(p["browserContextId"], "ctx1");

        let lp = super::create_target_params(false, None);
        assert_eq!(lp, serde_json::json!({ "url": "about:blank" }));
    }

    #[test]
    fn challenge_reserve_follows_the_configured_retry_count() {
        use crate::cdp::{
            CHALLENGE_MAX_RETRIES, CHALLENGE_POLL_INTERVAL_MS, CdpRenderer, challenge_retry_budget,
        };
        use std::time::Duration;
        // The outer CDP timeout used to reserve CHALLENGE_MAX_RETRIES (3) poll
        // intervals no matter what the deployment configured. Prod runs 1, so
        // every CDP tier carried 6s of budget the loop could never spend, and
        // that padding propagated into the auto-extended request deadline.
        assert_eq!(challenge_retry_budget(0), Duration::ZERO);
        assert_eq!(
            challenge_retry_budget(1),
            Duration::from_millis(CHALLENGE_POLL_INTERVAL_MS)
        );
        // A self-hoster who leaves `chrome_challenge_max_retries` unset gets
        // CHALLENGE_MAX_RETRIES at construction, so the full reserve still has
        // to be available — under-reserving there would turn a legitimately
        // slow-clearing challenge into a premature timeout.
        assert_eq!(
            challenge_retry_budget(CHALLENGE_MAX_RETRIES),
            Duration::from_millis(CHALLENGE_POLL_INTERVAL_MS * u64::from(CHALLENGE_MAX_RETRIES))
        );
        assert_eq!(
            CdpRenderer::new("chrome", "ws://x/", 1000, 1).challenge_max_retries,
            CHALLENGE_MAX_RETRIES,
            "an unconfigured renderer must still default to the full retry count"
        );
    }

    #[test]
    fn budget_truncated_warning_names_the_tier_that_ran_out() {
        // One struct drives every CDP tier, so a hardcoded string reported
        // LightPanda's truncation as Chrome's and sent debuggers to the wrong
        // renderer. Chrome's wording is unchanged for existing consumers.
        let chrome = CdpRenderer::new("chrome", "ws://x/", 1000, 1);
        let lp = CdpRenderer::new("lightpanda", "ws://x/", 1000, 1);
        assert_eq!(chrome.budget_truncated_warning(), "chrome_budget_truncated");
        assert_eq!(lp.budget_truncated_warning(), "lightpanda_budget_truncated");
    }

    #[test]
    fn budget_warning_only_for_an_unsettled_budget_hit() {
        let lp = CdpRenderer::new("lightpanda", "ws://x/", 1000, 1);
        assert_eq!(
            lp.budget_warning(true, false).as_deref(),
            Some("lightpanda_budget_truncated")
        );
        // The page had finished: the snapshot is whole, so no partial label.
        assert_eq!(lp.budget_warning(true, true), None);
        assert_eq!(lp.budget_warning(false, false), None);
        assert_eq!(lp.budget_warning(false, true), None);
    }

    #[test]
    fn pool_gate_reflects_configured_reserved_interactive_renders() {
        // Guards the FULL config→PoolCfg→with_pool threading, not just the
        // resolver arithmetic: a configured reserve must actually reach the pool
        // gate. If the `cdp.rs` resolve call regressed to `None`, the first
        // assert (expecting 2) would read 6 and fail.
        use crate::browser_pool::PoolCfg;
        // Some(6) on a size-8 pool → batch gate = 8 - 6 = 2.
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 8).with_pool(PoolCfg {
            size: 8,
            reserved_interactive_renders: Some(6),
            ..Default::default()
        });
        assert_eq!(
            r.pool_batch_gate.as_ref().unwrap().available(),
            2,
            "pool gate must use the configured reserve (8-6=2), not the default"
        );
        // None → pool/4 = 2 → batch gate = 8 - 2 = 6 (default preserved).
        let r2 = CdpRenderer::new("chrome", "ws://x/", 1000, 8).with_pool(PoolCfg {
            size: 8,
            reserved_interactive_renders: None,
            ..Default::default()
        });
        assert_eq!(r2.pool_batch_gate.as_ref().unwrap().available(), 6);
    }

    #[test]
    fn proxy_tunnel_error_matches_connect_failures() {
        // The empirical NO_RAY case: DataImpulse refuses the CONNECT and Chrome
        // surfaces ERR_TUNNEL_CONNECTION_FAILED on Page.navigate.
        assert!(is_proxy_tunnel_error(&CrwError::RendererError(
            "Navigation failed: net::ERR_TUNNEL_CONNECTION_FAILED".into()
        )));
        assert!(is_proxy_tunnel_error(&CrwError::RendererError(
            "Navigation failed: net::ERR_PROXY_CONNECTION_FAILED".into()
        )));
    }

    #[test]
    fn proxy_tunnel_error_ignores_non_connect_failures() {
        // Target/DNS/timeout errors must NOT trigger the country retry — a
        // different country exit would not fix them, and matching them would
        // mask real failures.
        assert!(!is_proxy_tunnel_error(&CrwError::RendererError(
            "Navigation failed: net::ERR_NAME_NOT_RESOLVED".into()
        )));
        assert!(!is_proxy_tunnel_error(&CrwError::RendererError(
            "Empty HTML from CDP renderer".into()
        )));
        assert!(!is_proxy_tunnel_error(&CrwError::Timeout(30_000)));
    }

    #[test]
    fn auth_response_provides_credentials_when_creds_set() {
        let v = build_auth_response("req-1", Some(("abc__cr.us", "pw")));
        assert_eq!(v["requestId"], "req-1");
        assert_eq!(v["authChallengeResponse"]["response"], "ProvideCredentials");
        assert_eq!(v["authChallengeResponse"]["username"], "abc__cr.us");
        assert_eq!(v["authChallengeResponse"]["password"], "pw");
    }

    #[test]
    fn auth_response_cancels_when_no_creds() {
        let v = build_auth_response("req-2", None);
        assert_eq!(v["authChallengeResponse"]["response"], "CancelAuth");
        assert!(v["authChallengeResponse"].get("username").is_none());
        assert!(v["authChallengeResponse"].get("password").is_none());
    }

    /// Proxy credentials answer a proxy's challenge only: an origin that asks
    /// for Basic auth (source "Server") must not receive them.
    #[test]
    fn proxy_credentials_never_answer_an_origin_challenge() {
        let creds = ("user__cr.us".to_string(), "pw".to_string());
        let proxy = serde_json::json!({ "authChallenge": { "source": "Proxy" } });
        let server = serde_json::json!({ "authChallenge": { "source": "Server" } });
        assert_eq!(
            super::challenge_creds(&proxy, Some(&creds)),
            Some(("user__cr.us", "pw"))
        );
        assert_eq!(super::challenge_creds(&server, Some(&creds)), None);
        assert_eq!(
            super::challenge_creds(&serde_json::json!({}), Some(&creds)),
            None
        );
    }

    #[test]
    fn auth_response_no_password_leak_on_cancel() {
        // Sanity: a CancelAuth payload never carries credentials, even if the
        // caller mistakenly passes some out-of-band data. (Defense-in-depth
        // smoke test — guards against future shape changes.)
        let v = build_auth_response("req-3", None);
        let s = serde_json::to_string(&v).unwrap();
        assert!(!s.contains("\"password\""));
        assert!(!s.contains("\"username\""));
    }

    #[test]
    fn first_tick_never_stable() {
        assert!(!is_content_stable(0, 0, true));
        assert!(!is_content_stable(0, 10_000, true));
    }

    #[test]
    fn identical_sizes_are_stable_when_placeholder_gone() {
        assert!(is_content_stable(5_000, 5_000, true));
    }

    #[test]
    fn placeholder_still_present_blocks_stability() {
        assert!(!is_content_stable(5_000, 5_000, false));
    }

    #[test]
    fn small_delta_within_tolerance_is_stable() {
        assert!(is_content_stable(10_000, 10_400, true));
    }

    #[test]
    fn large_delta_outside_tolerance_is_unstable() {
        assert!(!is_content_stable(10_000, 12_000, true));
    }

    #[test]
    fn small_page_uses_500_byte_floor() {
        assert!(is_content_stable(100, 450, true));
    }

    #[test]
    fn shrink_past_tolerance_is_unstable() {
        assert!(!is_content_stable(10_000, 5_000, true));
    }

    use super::{
        SPA_BODY_TEXT_MIN_CHARS, google_consent_domain, is_browser_ua, is_spa_text_ready,
        presentable_chrome_ua,
    };

    #[test]
    fn spa_not_ready_when_selector_missing() {
        assert!(!is_spa_text_ready(-1));
    }

    use super::{LegacySample, SPA_CONTENT_FLOOR_CHARS, legacy_poll_ready};

    #[test]
    fn page_without_a_content_selector_exits_once_its_network_has_settled() {
        // example.com: no main/article/#root, about 1000 chars once its one
        // script ran. It used to sit out the whole nav budget.
        let ex = LegacySample::decode(-3 - 1000);
        assert_eq!(ex, LegacySample::Unmounted(1000));
        assert!(legacy_poll_ready(ex, true, true));
        // Still loading, or only briefly quiet: keep polling.
        assert!(!legacy_poll_ready(ex, true, false));
        assert!(!legacy_poll_ready(ex, false, false));
        // An empty or near-empty shell never exits early, however quiet.
        let shell = LegacySample::decode(-3 - (SPA_CONTENT_FLOOR_CHARS - 1));
        assert!(!legacy_poll_ready(shell, true, true));
        // A failed eval (unwrap_or(-1)) reads as no text.
        assert_eq!(LegacySample::decode(-1), LegacySample::Unmounted(0));
    }

    #[test]
    fn mounted_and_skeleton_samples_keep_their_old_exits() {
        assert_eq!(LegacySample::decode(-2), LegacySample::Skeleton);
        assert!(legacy_poll_ready(LegacySample::Skeleton, false, false));
        let m = LegacySample::decode(10);
        assert_eq!(m, LegacySample::Mounted(10));
        assert!(!legacy_poll_ready(m, false, false));
        assert!(legacy_poll_ready(m, true, false));
        let big = LegacySample::decode(SPA_BODY_TEXT_MIN_CHARS as i64);
        assert!(legacy_poll_ready(big, false, false));
    }

    #[test]
    fn spa_not_ready_when_text_below_threshold() {
        assert!(!is_spa_text_ready(0));
        assert!(!is_spa_text_ready(SPA_BODY_TEXT_MIN_CHARS as i64 - 1));
    }

    #[test]
    fn spa_ready_at_or_above_threshold() {
        assert!(is_spa_text_ready(SPA_BODY_TEXT_MIN_CHARS as i64));
        assert!(is_spa_text_ready(50_000));
    }

    use super::NetworkActivityTracker;

    #[test]
    fn budget_settled_needs_the_navigated_frame_and_a_quiet_network() {
        let t = NetworkActivityTracker::new();
        // Idle, but the tracker never adopted a frame: it may not be counting
        // the page at all, so it cannot vouch for it.
        assert!(!t.budget_settled(Some("F1"), 0));
        t.adopted_frame.set("F1".to_string()).unwrap();
        // No frame from Page.navigate: nothing to match.
        assert!(!t.budget_settled(None, 0));
        // An iframe adopted instead of the navigated frame.
        assert!(!t.budget_settled(Some("F2"), 0));
        assert!(t.budget_settled(Some("F1"), 0));
        // A request still in flight on the page.
        t.record_request_start();
        assert!(!t.budget_settled(Some("F1"), 0));
        t.record_request_end();
        // Just went quiet: the production window has not elapsed yet.
        assert!(!t.budget_settled(Some("F1"), super::BUDGET_SETTLED_QUIET_MS));
        t.last_change_ms.store(
            super::now_unix_ms() - super::BUDGET_SETTLED_QUIET_MS - 1,
            std::sync::atomic::Ordering::Relaxed,
        );
        assert!(t.budget_settled(Some("F1"), super::BUDGET_SETTLED_QUIET_MS));
    }

    #[test]
    fn tracker_starts_idle_after_quiet_period() {
        let t = NetworkActivityTracker::new();
        assert!(t.is_idle(0));
    }

    #[test]
    fn tracker_not_idle_with_inflight_request() {
        let t = NetworkActivityTracker::new();
        t.record_request_start();
        assert!(!t.is_idle(0));
        t.record_request_end();
        assert!(t.is_idle(0));
    }

    #[test]
    fn tracker_not_idle_during_quiet_period() {
        let t = NetworkActivityTracker::new();
        t.record_request_start();
        t.record_request_end();
        // Just-ended; quiet_ms=10_000 won't have elapsed yet.
        assert!(!t.is_idle(10_000));
    }

    #[test]
    fn tracker_treats_negative_inflight_as_idle() {
        let t = NetworkActivityTracker::new();
        // Simulate a `loadingFinished` whose `requestWillBeSent` was missed
        // during pump startup. Counter goes -1, but no real work is in
        // flight — quiet-period idle should still hold.
        t.record_request_end();
        assert!(t.is_idle(0));
    }

    use super::{CONSENT_FRAME_LIMIT, consent_frame_script};

    #[test]
    fn consent_injection_stops_at_the_frame_limit() {
        let mut used = 0;
        let injected = (0..CONSENT_FRAME_LIMIT + 4)
            .filter(|_| consent_frame_script(Some("s"), "iframe", &mut used).is_some())
            .count();
        assert_eq!(injected, CONSENT_FRAME_LIMIT);
        assert_eq!(
            CONSENT_FRAME_LIMIT, 16,
            "matches the bootstrap's frame table"
        );
        let mut used = 0;
        assert_eq!(consent_frame_script(Some("s"), "worker", &mut used), None);
        assert_eq!(consent_frame_script(None, "iframe", &mut used), None);
        assert_eq!(used, 0, "only an injected iframe takes a slot");
    }

    use super::is_browserless_direct_ws;

    #[test]
    fn browserless_token_url_is_direct_ws() {
        assert!(is_browserless_direct_ws(
            "wss://chrome.browserless.io/chromium?token=abc"
        ));
        assert!(is_browserless_direct_ws("wss://example.com/cdp?token=xyz"));
    }

    #[test]
    fn browserless_named_path_is_direct_ws() {
        assert!(is_browserless_direct_ws("wss://x.example/chromium"));
        assert!(is_browserless_direct_ws("wss://x.example/firefox"));
        assert!(is_browserless_direct_ws("wss://x.example/webkit"));
    }

    #[test]
    fn plain_lightpanda_url_is_not_direct_ws() {
        assert!(!is_browserless_direct_ws("ws://lightpanda:9222"));
        assert!(!is_browserless_direct_ws("ws://chrome:9222"));
    }

    use super::is_capturable_mime;

    #[test]
    fn capturable_mime_recognises_json_variants() {
        assert!(is_capturable_mime("application/json"));
        assert!(is_capturable_mime("application/json; charset=utf-8"));
        assert!(is_capturable_mime("application/ld+json"));
        assert!(is_capturable_mime("application/vnd.api+json"));
        assert!(is_capturable_mime("text/json"));
        assert!(is_capturable_mime("text/plain"));
    }

    #[test]
    fn capturable_mime_rejects_uninteresting_types() {
        assert!(!is_capturable_mime("text/html"));
        assert!(!is_capturable_mime("image/png"));
        assert!(!is_capturable_mime("application/octet-stream"));
        assert!(!is_capturable_mime("text/css"));
        assert!(!is_capturable_mime("application/javascript"));
        assert!(!is_capturable_mime(""));
    }

    #[test]
    fn presentable_chrome_ua_drops_the_headless_token_and_keeps_the_build() {
        let native = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/150.0.7871.47 Safari/537.36";
        assert_eq!(
            presentable_chrome_ua(native).as_deref(),
            Some(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.7871.47 Safari/537.36"
            )
        );
        assert_eq!(presentable_chrome_ua("Lightpanda/1.0"), None);
        assert!(!is_browser_ua("CRW/0.0.1"));
        assert!(is_browser_ua(native));
    }

    #[test]
    fn google_consent_domain_covers_google_hosts_only() {
        for (url, want) in [
            (
                "https://www.google.com/travel/flights?q=x",
                Some(".google.com"),
            ),
            ("https://www.google.de/search?q=x", Some(".google.de")),
            ("https://google.co.uk/", Some(".google.co.uk")),
            ("https://www.google.com.tr/maps", Some(".google.com.tr")),
            ("https://fonts.googleapis.com/css", None),
            ("https://www.google.example.org/", None),
            ("https://notgoogle.com/", None),
            ("https://www.kiwi.com/de/search", None),
        ] {
            assert_eq!(google_consent_domain(url).as_deref(), want, "{url}");
        }
    }

    #[test]
    fn user_agent_default_empty_and_builder_sets_it() {
        // Default = empty → fetch_inner skips the override (browser default).
        let r = CdpRenderer::new("chrome", "ws://127.0.0.1:9222", 1000, 1);
        assert_eq!(r.user_agent, "", "default UA must be empty (no override)");
        // Builder threads the effective UA through so CDP matches the HTTP path.
        let ua = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
                  (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36";
        let r = r.with_user_agent(ua);
        assert_eq!(r.user_agent, ua);
    }

    /// The `network` format's pump against synthetic events and a fake browser
    /// that answers `Network.getResponseBody`: matched responses of any status
    /// and type come back (binary as base64), unmatched and other-session ones
    /// are ignored, and an oversized or cancelled match is counted as missed.
    #[tokio::test]
    async fn matched_capture_pump_keeps_matches_and_counts_losses() {
        use super::{
            CdpConnection, CdpEvent, MatchedCapture, StdMutex, broadcast, network,
            run_matched_capture_pump,
        };
        use futures::{SinkExt, StreamExt};
        use std::sync::Arc;
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_url = format!("ws://{}/devtools/browser/t", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                let result = match req["params"]["requestId"].as_str() {
                    Some("r1") => {
                        // A busy page: slower than the fallback capture waits.
                        tokio::time::sleep(Duration::from_millis(1000)).await;
                        serde_json::json!({ "body": "{\"a\":1}", "base64Encoded": false })
                    }
                    Some("r2") => serde_json::json!({ "body": "AAEC", "base64Encoded": true }),
                    _ => serde_json::json!({}),
                };
                let reply = serde_json::json!({ "id": req["id"], "result": result });
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let conn = CdpConnection::connect(&ws_url, Duration::from_secs(5))
            .await
            .unwrap();

        let ev = |method: &str, params: serde_json::Value, session: &str| CdpEvent {
            method: method.to_string(),
            params,
            session_id: Some(session.to_string()),
        };
        let resp = |id: &str, url: &str, status: u16, mime: &str| {
            serde_json::json!({ "requestId": id, "type": "Fetch",
                "response": { "url": url, "status": status, "mimeType": mime } })
        };
        let done =
            |id: &str, len: usize| serde_json::json!({ "requestId": id, "encodedDataLength": len });
        let events = [
            ev(
                "Network.responseReceived",
                resp("r1", "https://api.x.com/v1/a", 200, "application/json"),
                "s",
            ),
            ev(
                "Network.responseReceived",
                resp(
                    "r2",
                    "https://api.x.com/v1/b",
                    404,
                    "application/octet-stream",
                ),
                "s",
            ),
            ev(
                "Network.responseReceived",
                resp("r3", "https://cdn.x.com/app.js", 200, "text/javascript"),
                "s",
            ),
            ev(
                "Network.responseReceived",
                resp("r4", "https://api.x.com/v1/big", 200, "application/json"),
                "s",
            ),
            ev(
                "Network.responseReceived",
                resp("r5", "https://api.x.com/v1/cut", 200, "application/json"),
                "s",
            ),
            ev(
                "Network.responseReceived",
                resp("r6", "https://api.x.com/v1/other", 200, "application/json"),
                "other",
            ),
            ev(
                "Network.dataReceived",
                serde_json::json!({ "requestId": "r4",
                "dataLength": network::MAX_BODY_BYTES + 1, "encodedDataLength": 10 }),
                "s",
            ),
            ev("Network.loadingFinished", done("r1", 7), "s"),
            ev("Network.loadingFinished", done("r2", 3), "s"),
            ev("Network.loadingFinished", done("r3", 9), "s"),
            ev("Network.loadingFinished", done("r4", 10), "s"),
            ev(
                "Network.loadingFailed",
                serde_json::json!({ "requestId": "r5" }),
                "s",
            ),
            ev("Network.loadingFinished", done("r6", 5), "other"),
            // A CORS preflight on a matching URL is not the page's response.
            ev(
                "Network.responseReceived",
                serde_json::json!({ "requestId": "r7", "type": "Preflight",
                    "response": { "url": "https://api.x.com/v1/a", "status": 204 } }),
                "s",
            ),
            ev("Network.loadingFinished", done("r7", 0), "s"),
            // A 204 has no body to read: kept, empty, not counted as lost.
            ev(
                "Network.responseReceived",
                resp("r8", "https://api.x.com/v1/empty", 204, ""),
                "s",
            ),
            ev("Network.loadingFinished", done("r8", 0), "s"),
        ];

        let patterns: Arc<[String]> =
            network::validate_patterns(&["https://api.x.com/v1/*".to_string()])
                .unwrap()
                .into();
        // `stop_first`: the stop arrives before the pump ever ran, with every
        // event still queued (the page work ended in the same wake). Queued
        // events must still be handled.
        for stop_first in [false, true] {
            let (tx, rx) = broadcast::channel(64);
            for e in events.clone() {
                tx.send(e).unwrap();
            }
            let out: Arc<StdMutex<MatchedCapture>> = Arc::default();
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            let pump =
                run_matched_capture_pump(&conn, rx, patterns.clone(), "s", stop_rx, out.clone());
            tokio::pin!(pump);
            if !stop_first {
                let _ = tokio::time::timeout(Duration::from_millis(300), &mut pump).await;
            }
            stop_tx.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(2), &mut pump)
                .await
                .expect("pump drains and returns after stop");

            let o = out.lock().unwrap();
            let mut got: Vec<(String, u16, network::NetworkEncoding)> = o
                .network
                .iter()
                .map(|r| (r.url.clone(), r.status, r.encoding))
                .collect();
            got.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(
                got,
                [
                    (
                        "https://api.x.com/v1/a".to_string(),
                        200,
                        network::NetworkEncoding::Utf8
                    ),
                    (
                        "https://api.x.com/v1/b".to_string(),
                        404,
                        network::NetworkEncoding::Base64
                    ),
                    (
                        "https://api.x.com/v1/empty".to_string(),
                        204,
                        network::NetworkEncoding::Utf8
                    ),
                ],
                "stop_first={stop_first}"
            );
            assert_eq!(
                o.network.iter().find(|r| r.status == 200).unwrap().body,
                "{\"a\":1}"
            );
            assert_eq!(o.missed, 2, "the oversized and the cancelled match");
            assert_eq!(o.outstanding, 0);
        }
    }

    #[tokio::test]
    async fn lightpanda_receives_the_user_agent_unchanged() {
        // #622: lightpanda used to get the UA with "Mozilla/5.0 " cut off, an
        // identity no client sends. The override must carry the UA as given.
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_url = format!("ws://{}/devtools/browser/t", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // Minimal browser: answers each command with the ids a render needs,
        // reports the UA override, then stops answering.
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                if req["method"] == "Network.setUserAgentOverride" {
                    let _ = tx.send(req["params"].clone());
                    std::future::pending::<()>().await;
                }
                let reply = serde_json::json!({
                    "id": req["id"],
                    "result": { "targetId": "t", "sessionId": "s" },
                });
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let ua = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
                  (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36";
        let r = CdpRenderer::new("lightpanda", &ws_url, 5_000, 1).with_user_agent(ua);
        let deadline = crw_core::Deadline::now_plus(Duration::from_secs(10));
        let headers = HashMap::new();
        let seen = tokio::select! {
            biased;
            seen = rx.recv() => seen,
            res = r.fetch_with_ws("http://example.com/", &headers, None, deadline) => {
                panic!("render ended before the UA override: {:?}", res.err())
            }
        };
        assert_eq!(seen, Some(serde_json::json!({ "userAgent": ua })));
    }

    /// Drives one render against a fake browser that loads the page but never
    /// answers `Runtime.evaluate`, so the nav budget always fires. Returns every
    /// CDP method the renderer sent.
    async fn methods_sent_on_budget_hit(renderer: &str) -> Vec<String> {
        use futures::{SinkExt, StreamExt};
        use std::sync::{Arc, Mutex as StdMutex};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_url = format!("ws://{}/devtools/browser/t", listener.local_addr().unwrap());
        let seen = Arc::new(StdMutex::new(Vec::<String>::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let method = req["method"].as_str().unwrap_or_default().to_string();
                        log.lock().unwrap().push(method.clone());
                        if method == "Runtime.evaluate" {
                            continue;
                        }
                        let reply = serde_json::json!({
                            "id": req["id"],
                            "result": { "targetId": "t", "sessionId": "s", "frameId": "f" },
                        });
                        let _ = ws.send(Message::Text(reply.to_string().into())).await;
                        if method == "Page.navigate" {
                            let load = serde_json::json!({
                                "method": "Page.loadEventFired",
                                "params": { "timestamp": 1.0 },
                                "sessionId": "s",
                            });
                            let _ = ws.send(Message::Text(load.to_string().into())).await;
                        }
                    }
                });
            }
        });

        let r = CdpRenderer::new(renderer, &ws_url, 1_000, 1);
        let deadline = crw_core::Deadline::now_plus(Duration::from_secs(20));
        // The render must end through the budget branch, not this outer cap: the
        // Chrome twin of this test proves that branch is where stopLoading lives.
        let finished = tokio::time::timeout(
            Duration::from_secs(20),
            r.fetch_with_ws("http://example.com/", &HashMap::new(), None, deadline),
        )
        .await
        .is_ok();
        assert!(finished, "render hung past the nav budget");
        let methods = seen.lock().unwrap().clone();
        assert!(
            methods.iter().any(|m| m == "Page.navigate"),
            "the fake browser must have been driven to navigation: {methods:?}"
        );
        methods
    }

    #[tokio::test]
    async fn lightpanda_budget_hit_sends_no_stop_loading() {
        let methods = methods_sent_on_budget_hit("lightpanda").await;
        assert!(
            !methods.iter().any(|m| m == "Page.stopLoading"),
            "Page.stopLoading aborts lightpanda's paused transfers and the next \
             Fetch command on one of them crashes the browser: {methods:?}"
        );
    }

    #[tokio::test]
    async fn chrome_budget_hit_still_stops_loading() {
        let methods = methods_sent_on_budget_hit("chrome").await;
        assert!(
            methods.iter().any(|m| m == "Page.stopLoading"),
            "chrome keeps freezing the page before the partial snapshot: {methods:?}"
        );
    }

    #[test]
    fn stealth_js_carries_the_default_languages_literal() {
        // The country path substitutes this exact substring. If a stealth-script
        // edit changes the spacing or quoting, the substitution silently becomes
        // a no-op, so pin it here.
        assert_eq!(
            STEALTH_JS.matches(STEALTH_DEFAULT_LANGUAGES).count(),
            1,
            "STEALTH_JS must contain exactly one {STEALTH_DEFAULT_LANGUAGES} literal"
        );
    }

    #[test]
    fn chrome_ua_metadata_agrees_with_the_ua() {
        for (os, platform, mobile) in [
            ("X11; Linux x86_64", "Linux", false),
            ("Windows NT 10.0; Win64; x64", "Windows", false),
            ("Macintosh; Intel Mac OS X 10_15_7", "macOS", false),
            ("Linux; Android 10; K", "Android", true),
        ] {
            let suffix = if mobile { "Mobile Safari" } else { "Safari" };
            let ua = format!(
                "Mozilla/5.0 ({os}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.1.2 {suffix}/537.36"
            );
            let m = chrome_ua_metadata(&ua).unwrap();
            assert_eq!(m["platform"], platform);
            assert_eq!(m["mobile"], mobile);
            assert_eq!(m["brands"][0]["version"], "156");
            assert_eq!(m["fullVersionList"][0]["version"], "156.0.1.2");
        }
    }

    #[test]
    fn chrome_ua_metadata_is_absent_for_other_clients() {
        for ua in [
            "",
            "CRW/0.0.1",
            "Lightpanda/1.0",
            "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_5) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36 Edg/150.0.0.0",
            "Mozilla/5.0 (Linux; Android 14; SM-S921B) AppleWebKit/537.36 (KHTML, like Gecko) SamsungBrowser/28.0 Chrome/130.0.0.0 Mobile Safari/537.36",
            "Mozilla/5.0 (X11; Linux x86_64) Chrome/ Safari/537.36",
            "Mozilla/5.0 (X11; Linux x86_64) Chrome/156.\u{e9} Safari/537.36",
        ] {
            assert!(chrome_ua_metadata(ua).is_none(), "{ua}");
        }
    }

    #[test]
    fn ua_override_params_without_locale() {
        // No country -> the payload is byte-identical to the pre-change one.
        let p = ua_override_params("MyAgent/1.0", None);
        assert_eq!(p, serde_json::json!({ "userAgent": "MyAgent/1.0" }));
        assert!(p.get("acceptLanguage").is_none());
    }

    #[test]
    fn ua_override_params_with_locale() {
        let p = ua_override_params("MyAgent/1.0", Some("de-DE,de,en"));
        assert_eq!(p["userAgent"], "MyAgent/1.0");
        assert_eq!(p["acceptLanguage"], "de-DE,de,en");
    }

    #[test]
    fn language_locale_yields_to_caller_header() {
        let de = crate::locale::locale_for_country("de");
        let empty = serde_json::Map::new();
        assert_eq!(language_locale(de, &empty), de);
        assert_eq!(language_locale(None, &empty), None);
        let mut caller = serde_json::Map::new();
        caller.insert(
            "Accept-Language".to_string(),
            serde_json::Value::String("fr-FR".to_string()),
        );
        assert_eq!(language_locale(de, &caller), None);
    }

    #[test]
    fn geo_accept_language_yields_to_caller_header() {
        let de = crate::locale::locale_for_country("de");
        let empty = serde_json::Map::new();

        // No locale resolved (no country, or the lightpanda tier) -> nothing
        // derived, whatever the headers are.
        assert!(geo_accept_language(None, &empty).is_none());

        assert_eq!(
            geo_accept_language(de, &empty).as_deref(),
            Some("de-DE,de,en"),
            "a pinned country must drive the header, in plain tag form"
        );

        // A caller who set the header keeps it, match is case-insensitive.
        for name in ["accept-language", "Accept-Language"] {
            let mut caller = serde_json::Map::new();
            caller.insert(
                name.to_string(),
                serde_json::Value::String("fr-FR".to_string()),
            );
            assert!(geo_accept_language(de, &caller).is_none(), "{name}");
        }

        // An unrelated caller header does not suppress it.
        let mut caller = serde_json::Map::new();
        caller.insert(
            "X-Probe".to_string(),
            serde_json::Value::String("v".to_string()),
        );
        assert_eq!(
            geo_accept_language(de, &caller).as_deref(),
            Some("de-DE,de,en")
        );
    }

    #[test]
    fn split_caller_headers_pulls_out_user_agent() {
        // A caller User-Agent must go to setUserAgentOverride, not into the
        // extra-headers payload, and the match is case-insensitive.
        let mut h = HashMap::new();
        h.insert("user-agent".to_string(), "MyAgent/1.0".to_string());
        h.insert("X-Probe".to_string(), "v".to_string());
        let (ua, extra) = split_caller_headers(&h);
        assert_eq!(ua.as_deref(), Some("MyAgent/1.0"));
        assert_eq!(extra.get("X-Probe").and_then(|v| v.as_str()), Some("v"));
        assert!(!extra.contains_key("user-agent"));
        assert_eq!(extra.len(), 1);
    }

    #[test]
    fn split_caller_headers_blank_ua_is_absent() {
        // A blank caller UA must not suppress the tier default: it becomes None
        // and does not land in the extra headers either.
        let mut h = HashMap::new();
        h.insert("User-Agent".to_string(), "   ".to_string());
        let (ua, extra) = split_caller_headers(&h);
        assert!(ua.is_none());
        assert!(extra.is_empty());
    }

    #[test]
    fn split_caller_headers_empty_and_no_ua() {
        // No headers → no UA, empty payload (the render skips both CDP calls).
        let (ua, extra) = split_caller_headers(&HashMap::new());
        assert!(ua.is_none());
        assert!(extra.is_empty());

        // Headers but no User-Agent → all of them are extra headers.
        let mut h = HashMap::new();
        h.insert("Accept-Language".to_string(), "de".to_string());
        h.insert("Cookie".to_string(), "a=b".to_string());
        let (ua, extra) = split_caller_headers(&h);
        assert!(ua.is_none());
        assert_eq!(extra.len(), 2);
        assert_eq!(
            extra.get("Accept-Language").and_then(|v| v.as_str()),
            Some("de")
        );
    }

    fn test_ctx() -> super::OutboundCtx {
        super::OutboundCtx {
            memo: Default::default(),
            render_limit: tokio::sync::Semaphore::new(super::PER_RENDER_RESOLVE_LIMIT),
            budget: std::time::Duration::from_secs(5),
            doc_host: String::new(),
            unresolved: std::sync::atomic::AtomicBool::new(false),
            main_frame_id: String::new(),
            refused_document: std::sync::atomic::AtomicBool::new(false),
            page_url: std::sync::Mutex::new(String::new()),
        }
    }

    #[tokio::test]
    async fn outbound_guard_rejects_internal_destinations() {
        let ctx = test_ctx();
        // Literal addresses the route-layer check would have rejected, arriving
        // here because a redirect or in-page navigation produced them.
        assert!(
            outbound_block_label("http://169.254.169.254/latest/meta-data/", &ctx)
                .await
                .is_some()
        );
        assert!(
            outbound_block_label("http://10.0.0.1/", &ctx)
                .await
                .is_some()
        );
        assert!(
            outbound_block_label("http://192.168.1.1/admin", &ctx)
                .await
                .is_some()
        );
        assert!(
            outbound_block_label("http://[::1]:8080/", &ctx)
                .await
                .is_some()
        );
        assert!(
            outbound_block_label("http://localhost:5432/", &ctx)
                .await
                .is_some()
        );
        // Unparseable is anomalous; fail closed.
        assert!(outbound_block_label("not a url", &ctx).await.is_some());
    }

    #[tokio::test]
    async fn outbound_guard_allows_ordinary_and_non_network_requests() {
        let ctx = test_ctx();
        // No assertion on a real public host: that path resolves DNS and the
        // check fails closed, so it would fail on an offline runner rather than
        // testing anything. The reject cases above are all literal or
        // deny-listed hosts and need no lookup.
        //
        // Never reaches a socket, and `validate_safe_url` would reject the
        // scheme, so it has to short-circuit before that check.
        assert!(
            outbound_block_label("data:image/png;base64,iVBORw0KGgo=", &ctx)
                .await
                .is_none()
        );
        assert!(
            outbound_block_label("blob:https://example.com/1234", &ctx)
                .await
                .is_none()
        );
    }

    #[test]
    fn screenshot_clip_caps_only_when_taller() {
        // Fits under the cap => no clip, plain full-page shot is byte-identical.
        assert_eq!(screenshot_clip(1280.0, 5000.0, 15000.0), None);
        // Over the cap => clip to the cap height, width preserved.
        assert_eq!(
            screenshot_clip(1280.0, 40000.0, 15000.0),
            Some((1280.0, 15000.0))
        );
    }

    #[test]
    fn screenshot_clip_exactly_at_cap_is_not_clipped() {
        // `>` not `>=`: a page exactly as tall as the cap is left alone.
        assert_eq!(screenshot_clip(1280.0, 15000.0, 15000.0), None);
    }

    #[test]
    fn screenshot_clip_one_px_over_cap_clips() {
        assert_eq!(
            screenshot_clip(1280.0, 15000.1, 15000.0),
            Some((1280.0, 15000.0))
        );
    }

    #[test]
    fn screenshot_clip_zero_height_page_is_not_clipped() {
        assert_eq!(screenshot_clip(1280.0, 0.0, 15000.0), None);
    }

    #[test]
    fn screenshot_clip_zero_cap_clips_any_positive_height() {
        assert_eq!(screenshot_clip(1280.0, 1.0, 0.0), Some((1280.0, 0.0)));
    }

    // --- screenshot_params / element_clip -------------------------------------

    use super::{ElementBox, ElementClip, ShotArea, element_clip, screenshot_params};
    use crw_core::types::ScreenshotFormat;

    /// png with no quality must send exactly what each branch sent before
    /// `screenshotFormat` existed: same keys, same value types, same bytes.
    #[test]
    fn screenshot_params_png_defaults_are_byte_identical() {
        let before = [
            (
                ShotArea::Viewport,
                serde_json::json!({
                    "format": "png",
                    "captureBeyondViewport": false,
                    "fromSurface": true,
                }),
            ),
            (
                ShotArea::TallWindowTop,
                serde_json::json!({
                    "format": "png",
                    "captureBeyondViewport": false,
                    "fromSurface": true,
                    "clip": {
                        "x": 0,
                        "y": 0,
                        "width": super::CHROME_WINDOW_WIDTH,
                        "height": super::SCREENSHOT_VIEWPORT_HEIGHT,
                        "scale": 1,
                    },
                }),
            ),
            (
                ShotArea::FullPage(Some((1280.0, 15000.0))),
                serde_json::json!({
                    "format": "png",
                    "fromSurface": true,
                    "captureBeyondViewport": true,
                    "clip": { "x": 0, "y": 0, "width": 1280.0, "height": 15000.0, "scale": 1 },
                }),
            ),
            (
                ShotArea::FullPage(None),
                serde_json::json!({
                    "format": "png",
                    "captureBeyondViewport": true,
                    "fromSurface": true,
                }),
            ),
        ];
        for (area, want) in before {
            let got = screenshot_params(area, ScreenshotFormat::Png, None);
            assert_eq!(got.to_string(), want.to_string(), "{area:?}");
        }
    }

    #[test]
    fn screenshot_params_format_and_quality() {
        let p = screenshot_params(ShotArea::Viewport, ScreenshotFormat::Jpeg, Some(40));
        assert_eq!(p["format"], "jpeg");
        assert_eq!(p["quality"], 40);
        let p = screenshot_params(ShotArea::FullPage(None), ScreenshotFormat::Webp, Some(90));
        assert_eq!(p["format"], "webp");
        assert_eq!(p["quality"], 90);
        assert_eq!(p["captureBeyondViewport"], true);
        let p = screenshot_params(ShotArea::TallWindowTop, ScreenshotFormat::Webp, None);
        assert_eq!(p["format"], "webp");
        assert!(p.get("quality").is_none());
        // png never carries a quality, even if one slipped past validation.
        let p = screenshot_params(ShotArea::Viewport, ScreenshotFormat::Png, Some(40));
        assert!(p.get("quality").is_none());
    }

    #[test]
    fn screenshot_params_element_clip() {
        let clip = ElementClip {
            x: 10.0,
            y: 4000.0,
            width: 300.0,
            height: 200.0,
            beyond: false,
        };
        let p = screenshot_params(ShotArea::Element(clip), ScreenshotFormat::Jpeg, Some(80));
        assert_eq!(p["captureBeyondViewport"], false);
        assert_eq!(p["fromSurface"], true);
        assert_eq!(p["clip"]["x"], 10.0);
        assert_eq!(p["clip"]["y"], 4000.0);
        assert_eq!(p["clip"]["width"], 300.0);
        assert_eq!(p["clip"]["height"], 200.0);
        assert_eq!(p["clip"]["scale"], 1);
        assert_eq!(p["quality"], 80);
        let tall = ElementClip {
            beyond: true,
            ..clip
        };
        let p = screenshot_params(ShotArea::Element(tall), ScreenshotFormat::Png, None);
        assert_eq!(p["captureBeyondViewport"], true);
    }

    fn el(x: f64, y: f64, w: f64, h: f64) -> ElementBox {
        ElementBox {
            x,
            y,
            w,
            h,
            sx: 0.0,
            sy: 0.0,
            vw: 1280.0,
            vh: 2400.0,
            dw: 1280.0,
            dh: 9000.0,
        }
    }

    #[test]
    fn element_clip_uses_document_coordinates_and_rounds_outward() {
        let mut b = el(10.0, 4000.0, 300.0, 200.0);
        b.sy = 3000.0;
        let c = element_clip(b, 15000.0).unwrap();
        assert_eq!((c.x, c.y, c.width, c.height), (10.0, 4000.0, 300.0, 200.0));
        assert!(!c.beyond);
        // Fractional box: rounded outward so no edge pixel is lost.
        let c = element_clip(el(10.4, 99.6, 100.2, 50.1), 15000.0).unwrap();
        assert_eq!((c.x, c.y, c.width, c.height), (10.0, 99.0, 101.0, 51.0));
    }

    #[test]
    fn element_clip_intersects_the_document() {
        // Hangs off the left and the bottom of the document.
        let c = element_clip(el(-50.0, 8900.0, 200.0, 300.0), 15000.0).unwrap();
        assert_eq!((c.x, c.y, c.width, c.height), (0.0, 8900.0, 150.0, 100.0));
        // Wider than the layout: clamped to its width.
        let c = element_clip(el(0.0, 0.0, 5000.0, 10.0), 15000.0).unwrap();
        assert_eq!(c.width, 1280.0);
        // Entirely outside the document.
        assert_eq!(element_clip(el(0.0, 9500.0, 100.0, 100.0), 15000.0), None);
        // A page as wide as its element: the width takes the same cap.
        let mut b = el(0.0, 0.0, 60000.0, 100.0);
        b.dw = 60000.0;
        assert_eq!(element_clip(b, 16383.0).unwrap().width, 16383.0);
        // A huge square keeps the full-page pixel budget, not width x cap.
        let mut b = el(0.0, 0.0, 15000.0, 15000.0);
        b.dw = 15000.0;
        b.dh = 15000.0;
        let c = element_clip(b, 15000.0).unwrap();
        assert_eq!((c.width, c.height), (15000.0, 1280.0));
        assert!(c.width * c.height <= 1280.0 * 15000.0);
    }

    #[test]
    fn element_clip_height_cap_and_window_fit() {
        // Taller than the cap: clamped, and taller than the window.
        let mut b = el(0.0, 0.0, 800.0, 8000.0);
        b.dh = 20000.0;
        let c = element_clip(b, 5000.0).unwrap();
        assert_eq!(c.height, 5000.0);
        assert!(c.beyond);
        // Exactly the window height still fits.
        let c = element_clip(el(0.0, 0.0, 1280.0, 2400.0), 15000.0).unwrap();
        assert!(!c.beyond);
        let c = element_clip(el(0.0, 0.0, 1280.0, 2401.0), 15000.0).unwrap();
        assert!(c.beyond);
    }

    #[test]
    fn element_clip_beyond_checks_all_four_edges_of_the_scrolled_window() {
        // Scrolled to it and inside: no render past the viewport.
        let mut b = el(40.0, 4000.0, 300.0, 200.0);
        b.sy = 3000.0;
        assert!(!element_clip(b, 15000.0).unwrap().beyond);
        // Below the scrolled window.
        b.sy = 0.0;
        assert!(element_clip(b, 15000.0).unwrap().beyond);
        // Above it.
        let mut b = el(40.0, 100.0, 300.0, 200.0);
        b.sy = 3000.0;
        assert!(element_clip(b, 15000.0).unwrap().beyond);
        // Wider than the window (1600x300 in 1280): past the right edge.
        let mut b = el(0.0, 100.0, 1600.0, 300.0);
        b.dw = 1600.0;
        let c = element_clip(b, 15000.0).unwrap();
        assert_eq!((c.width, c.height), (1600.0, 300.0));
        assert!(c.beyond);
        // Fits the width but sits off to the right of a page that cannot scroll there.
        let mut b = el(1300.0, 100.0, 300.0, 50.0);
        b.dw = 2000.0;
        assert!(element_clip(b, 15000.0).unwrap().beyond);
        // Off to the left of a horizontally scrolled window.
        let mut b = el(10.0, 100.0, 300.0, 50.0);
        b.sx = 200.0;
        assert!(element_clip(b, 15000.0).unwrap().beyond);
    }

    #[test]
    fn full_page_area_bounds_only_unmeasured_webp() {
        use super::full_page_area;
        // A page wider than WebP can encode is clipped on width as well.
        assert!(matches!(
            full_page_area(Some((20000.0, 500.0)), ScreenshotFormat::Webp, 16383.0),
            ShotArea::FullPage(Some((w, h))) if w == 16383.0 && h == 500.0
        ));
        // Exactly the webp edge wide: the budget still applies.
        assert!(matches!(
            full_page_area(Some((16383.0, 15000.0)), ScreenshotFormat::Webp, 15000.0),
            ShotArea::FullPage(Some((w, h))) if w == 16383.0 && h == 1171.0
        ));
        // A huge square page keeps the full-page pixel budget.
        assert!(matches!(
            full_page_area(Some((20000.0, 20000.0)), ScreenshotFormat::Webp, 15000.0),
            ShotArea::FullPage(Some((w, h))) if w == 16383.0 && h == 1171.0
        ));
        // Measured: as before, for every format.
        for f in [
            ScreenshotFormat::Png,
            ScreenshotFormat::Jpeg,
            ScreenshotFormat::Webp,
        ] {
            assert_eq!(
                full_page_area(Some((1265.0, 5000.0)), f, 15000.0),
                ShotArea::FullPage(None)
            );
            assert_eq!(
                full_page_area(Some((1265.0, 40000.0)), f, 15000.0),
                ShotArea::FullPage(Some((1265.0, 15000.0)))
            );
        }
        // Unmeasured: png/jpeg keep the plain shot, webp gets a bounded clip.
        assert_eq!(
            full_page_area(None, ScreenshotFormat::Png, 15000.0),
            ShotArea::FullPage(None)
        );
        assert_eq!(
            full_page_area(None, ScreenshotFormat::Jpeg, 15000.0),
            ShotArea::FullPage(None)
        );
        assert_eq!(
            full_page_area(None, ScreenshotFormat::Webp, 15000.0),
            ShotArea::FullPage(Some((1280.0, 15000.0)))
        );
    }

    #[test]
    fn element_clip_zero_or_nan_box_is_a_miss() {
        assert_eq!(element_clip(el(10.5, 10.5, 0.0, 20.0), 15000.0), None);
        assert_eq!(element_clip(el(10.0, 10.0, 20.0, 0.0), 15000.0), None);
        assert_eq!(element_clip(el(10.0, 10.0, f64::NAN, 20.0), 15000.0), None);
    }

    #[test]
    fn capture_max_height_clamps_webp_only() {
        use super::capture_max_height;
        let _g = SCREENSHOT_ENV_GUARD.lock().unwrap();
        unsafe { std::env::set_var(SCREENSHOT_ENV_VAR, "20000") };
        assert_eq!(capture_max_height(ScreenshotFormat::Png), 20000.0);
        assert_eq!(capture_max_height(ScreenshotFormat::Jpeg), 20000.0);
        assert_eq!(capture_max_height(ScreenshotFormat::Webp), 16383.0);
        unsafe { std::env::remove_var(SCREENSHOT_ENV_VAR) };
        assert_eq!(capture_max_height(ScreenshotFormat::Webp), 15000.0);
    }

    #[test]
    fn element_probe_passes_the_selector_as_a_string_literal() {
        let js = super::element_probe_expression("a\"); alert(1); (\"");
        assert!(js.contains(r#"("a\"); alert(1); (\"")"#), "{js}");
    }

    #[test]
    fn screenshot_clip_preserves_width_unchanged() {
        // Width is passed through verbatim; only height is capped.
        assert_eq!(
            screenshot_clip(3840.0, 99_999.0, 15_000.0),
            Some((3840.0, 15_000.0))
        );
    }

    // --- screenshot_max_height_px: env-var override ---------------------------
    //
    // The function reads `CRW_RENDERER__SCREENSHOT_MAX_HEIGHT_PX` fresh on every
    // call (no caching), so these tests share one process-wide env var and must
    // not run concurrently with each other. Serialize with a dedicated mutex.
    use super::{SCREENSHOT_MAX_HEIGHT_PX, screenshot_max_height_px};
    static SCREENSHOT_ENV_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    const SCREENSHOT_ENV_VAR: &str = "CRW_RENDERER__SCREENSHOT_MAX_HEIGHT_PX";

    #[test]
    fn screenshot_max_height_unset_uses_default() {
        let _g = SCREENSHOT_ENV_GUARD.lock().unwrap();
        // SAFETY: serialized by SCREENSHOT_ENV_GUARD above; no other test in
        // this file touches this var without holding the same lock.
        unsafe { std::env::remove_var(SCREENSHOT_ENV_VAR) };
        assert_eq!(screenshot_max_height_px(), SCREENSHOT_MAX_HEIGHT_PX);
    }

    #[test]
    fn screenshot_max_height_valid_override_wins() {
        let _g = SCREENSHOT_ENV_GUARD.lock().unwrap();
        unsafe { std::env::set_var(SCREENSHOT_ENV_VAR, "8000") };
        assert_eq!(screenshot_max_height_px(), 8000.0);
        unsafe { std::env::remove_var(SCREENSHOT_ENV_VAR) };
    }

    #[test]
    fn screenshot_max_height_trims_whitespace() {
        let _g = SCREENSHOT_ENV_GUARD.lock().unwrap();
        unsafe { std::env::set_var(SCREENSHOT_ENV_VAR, "  12345.5  ") };
        assert_eq!(screenshot_max_height_px(), 12345.5);
        unsafe { std::env::remove_var(SCREENSHOT_ENV_VAR) };
    }

    #[test]
    fn screenshot_max_height_zero_falls_back_to_default() {
        // `filter(|v| *v > 0.0)` rejects 0 — a zero cap would clip every page.
        let _g = SCREENSHOT_ENV_GUARD.lock().unwrap();
        unsafe { std::env::set_var(SCREENSHOT_ENV_VAR, "0") };
        assert_eq!(screenshot_max_height_px(), SCREENSHOT_MAX_HEIGHT_PX);
        unsafe { std::env::remove_var(SCREENSHOT_ENV_VAR) };
    }

    #[test]
    fn screenshot_max_height_negative_falls_back_to_default() {
        let _g = SCREENSHOT_ENV_GUARD.lock().unwrap();
        unsafe { std::env::set_var(SCREENSHOT_ENV_VAR, "-500") };
        assert_eq!(screenshot_max_height_px(), SCREENSHOT_MAX_HEIGHT_PX);
        unsafe { std::env::remove_var(SCREENSHOT_ENV_VAR) };
    }

    #[test]
    fn screenshot_max_height_unparseable_falls_back_to_default() {
        let _g = SCREENSHOT_ENV_GUARD.lock().unwrap();
        unsafe { std::env::set_var(SCREENSHOT_ENV_VAR, "not-a-number") };
        assert_eq!(screenshot_max_height_px(), SCREENSHOT_MAX_HEIGHT_PX);
        unsafe { std::env::remove_var(SCREENSHOT_ENV_VAR) };
    }

    #[test]
    fn screenshot_max_height_empty_string_falls_back_to_default() {
        let _g = SCREENSHOT_ENV_GUARD.lock().unwrap();
        unsafe { std::env::set_var(SCREENSHOT_ENV_VAR, "") };
        assert_eq!(screenshot_max_height_px(), SCREENSHOT_MAX_HEIGHT_PX);
        unsafe { std::env::remove_var(SCREENSHOT_ENV_VAR) };
    }

    // --- challenge_retry_budget: more boundaries -------------------------------

    #[test]
    fn challenge_retry_budget_large_retry_count_does_not_overflow() {
        use super::{CHALLENGE_POLL_INTERVAL_MS, challenge_retry_budget};
        // u32::MAX retries * a u64 interval must not panic (debug build would
        // abort on integer overflow); the multiplication promotes to u64 first.
        let budget = challenge_retry_budget(u32::MAX);
        assert_eq!(
            budget,
            Duration::from_millis(CHALLENGE_POLL_INTERVAL_MS * u64::from(u32::MAX))
        );
    }

    #[test]
    fn challenge_retry_budget_two_retries() {
        use super::{CHALLENGE_POLL_INTERVAL_MS, challenge_retry_budget};
        assert_eq!(
            challenge_retry_budget(2),
            Duration::from_millis(CHALLENGE_POLL_INTERVAL_MS * 2)
        );
    }

    // --- SkeletonWait ------------------------------------------------------------

    /// Drive a [`SkeletonWait`] with `(skeletons, text_len, html_len,
    /// region_len)` samples and return the index of the sample it snapshots on, with the reason.
    fn skeleton_stop(trace: &[(u64, u64, u64, u64)]) -> Option<(usize, &'static str)> {
        let s =
            |&(skeletons, text_len, html_len, region_len): &(u64, u64, u64, u64)| SkeletonSample {
                skeletons,
                text_len,
                html_len,
                region_len,
            };
        let mut w = SkeletonWait::new(s(&trace[0]));
        trace[1..]
            .iter()
            .enumerate()
            .find_map(|(i, t)| w.observe(s(t)).map(|r| (i + 1, r)))
    }

    #[test]
    fn skeleton_wait_holds_until_kiwi_offers_render() {
        // kiwi.com flight search page, sampled from a real browser. The
        // first offers render at index 7. Before that the page shows a shorter
        // loading view (902 chars) and a price calendar that grows the page to
        // 1845 chars with no offer in it; neither may end the wait.
        let trace = [
            (5, 1223, 861_707, 0),
            (5, 1223, 866_759, 0),
            (5, 1223, 866_764, 0),
            (0, 902, 770_457, 0),
            (0, 902, 770_494, 0),
            (5, 1845, 908_721, 0),
            (5, 1819, 873_595, 0),
            (10, 2402, 1_070_093, 540),
            (5, 2411, 973_329, 549),
            (5, 2553, 981_851, 677),
        ];
        assert_eq!(skeleton_stop(&trace), Some((8, "filled")));
    }

    #[test]
    fn skeleton_wait_started_early_still_holds_through_the_kiwi_loading_view() {
        // The same Kiwi trace with the wait starting while the page was still
        // building (~400 chars). The 902-char loading view is more than the
        // start but less than the 1223 the page already showed: not content.
        let trace = [
            (5, 400, 700_000, 0),
            (5, 1223, 861_707, 0),
            (5, 1223, 866_759, 0),
            (0, 902, 770_457, 0),
            (0, 902, 770_494, 0),
            (5, 1845, 908_721, 0),
            (5, 1819, 873_595, 0),
            (10, 2402, 1_070_093, 540),
            (5, 2411, 973_329, 549),
        ];
        assert_eq!(skeleton_stop(&trace), Some((8, "filled")));
    }

    #[test]
    fn skeleton_probe_and_poll_handover_share_one_selector() {
        let quoted = format!("{SKELETON_SELECTOR:?}");
        assert!(SKELETON_PROBE_JS.contains(&quoted));
        assert!(spa_poll_expression(false).contains(&quoted));
        assert!(spa_poll_expression(false).contains("return -2"));
        assert!(!spa_poll_expression(true).contains("return -2"));
        if let Ok(dir) = std::env::var("CRW_DUMP_SKELETON_JS") {
            std::fs::write(format!("{dir}/probe.js"), &*SKELETON_PROBE_JS).unwrap();
            std::fs::write(format!("{dir}/poll.js"), spa_poll_expression(false)).unwrap();
        }
    }

    #[test]
    fn skeleton_wait_gives_up_on_a_page_that_stands_still() {
        // Image placeholders the blocklist never lets load: nothing changes.
        let trace = [(6, 4000, 90_000, 0); 6];
        assert_eq!(skeleton_stop(&trace), Some((3, "idle")));
    }

    #[test]
    fn skeleton_wait_keeps_waiting_while_a_page_moves_without_filling() {
        // A ticking DOM whose skeleton region never gains text: only the
        // caller's cap ends it.
        let trace: Vec<_> = (0..20).map(|i| (5, 1200 + i, 800_000 + i * 7, 0)).collect();
        assert_eq!(skeleton_stop(&trace), None);
    }

    #[test]
    fn skeleton_wait_stops_once_the_skeleton_clears_without_shrinking() {
        let trace = [
            (4, 1000, 50_000, 0),
            (4, 1000, 51_000, 0),
            (0, 1100, 60_000, 0),
        ];
        assert_eq!(skeleton_stop(&trace), Some((2, "cleared")));
    }

    // --- is_content_stable: more boundaries ------------------------------------

    #[test]
    fn content_stable_exactly_at_tolerance_boundary() {
        // prev=10_000 → tolerance = max(500, 500) = 500. Exactly 500 is `<=`, so
        // it must still count as stable.
        assert!(is_content_stable(10_000, 10_500, true));
        assert!(is_content_stable(10_000, 9_500, true));
    }

    #[test]
    fn content_stable_one_byte_past_tolerance_is_unstable() {
        assert!(!is_content_stable(10_000, 10_501, true));
        assert!(!is_content_stable(10_000, 9_499, true));
    }

    #[test]
    fn content_stable_tiny_page_499_delta_still_within_500_floor() {
        // prev=100 → tolerance = max(5, 500) = 500, so a 499-byte swing on a
        // tiny page still reads as stable (the floor exists precisely so small
        // pages aren't judged unstable on noise).
        assert!(is_content_stable(100, 599, true));
    }

    #[test]
    fn content_stable_tiny_page_501_delta_exceeds_floor() {
        assert!(!is_content_stable(100, 601, true));
    }

    #[test]
    fn content_stable_huge_lengths_do_not_overflow() {
        // `abs_diff` avoids the classic `curr - prev` underflow panic on a
        // shrink; also exercise near-u64::MAX lengths.
        let prev = u64::MAX - 1000;
        let curr = u64::MAX - 1500;
        assert!(is_content_stable(prev, curr, true));
    }

    // --- is_spa_text_ready: more boundaries -------------------------------------

    #[test]
    fn spa_text_ready_i64_min_is_not_ready() {
        assert!(!is_spa_text_ready(i64::MIN));
    }

    #[test]
    fn spa_text_ready_i64_max_is_ready() {
        assert!(is_spa_text_ready(i64::MAX));
    }

    #[test]
    fn spa_text_ready_one_above_threshold() {
        assert!(is_spa_text_ready(SPA_BODY_TEXT_MIN_CHARS as i64 + 1));
    }

    // --- NetworkActivityTracker::is_settled (networkAlmostIdle) ----------------

    #[test]
    fn tracker_settled_allows_up_to_max_inflight() {
        let t = NetworkActivityTracker::new();
        t.record_request_start();
        t.record_request_start();
        // 2 in flight, max_inflight=2 → settled (once quiet period passes).
        assert!(t.is_settled(0, 2));
    }

    #[test]
    fn tracker_not_settled_above_max_inflight() {
        let t = NetworkActivityTracker::new();
        t.record_request_start();
        t.record_request_start();
        t.record_request_start();
        // 3 in flight > max_inflight=2 → not settled regardless of quiet period.
        assert!(!t.is_settled(0, 2));
    }

    #[test]
    fn tracker_not_settled_during_quiet_period_even_under_max_inflight() {
        let t = NetworkActivityTracker::new();
        t.record_request_start();
        t.record_request_end();
        assert!(!t.is_settled(10_000, 2));
    }

    #[test]
    fn tracker_settled_with_zero_inflight_and_zero_quiet() {
        let t = NetworkActivityTracker::new();
        assert!(t.is_settled(0, 0));
        assert!(t.is_settled(0, super::ALMOST_IDLE_MAX_INFLIGHT));
    }

    #[test]
    fn tracker_negative_inflight_counts_as_settled() {
        let t = NetworkActivityTracker::new();
        t.record_request_end();
        assert!(t.is_settled(0, 0));
    }

    // --- rewrite_ws_host: CDP discovered-URL rewriting --------------------------

    use super::rewrite_ws_host;

    #[test]
    fn rewrite_ws_host_replaces_discovered_host_with_configured() {
        assert_eq!(
            rewrite_ws_host(
                "ws://127.0.0.1:9222/devtools/browser/abc-123",
                "ws://chrome:9222/"
            ),
            "ws://chrome:9222/devtools/browser/abc-123"
        );
    }

    #[test]
    fn rewrite_ws_host_preserves_wss_scheme_from_configured() {
        assert_eq!(
            rewrite_ws_host(
                "ws://127.0.0.1:9222/devtools/browser/xyz",
                "wss://secure.example/"
            ),
            "wss://secure.example/devtools/browser/xyz"
        );
    }

    #[test]
    fn rewrite_ws_host_defaults_to_root_path_when_discovered_has_none() {
        assert_eq!(
            rewrite_ws_host("ws://127.0.0.1:9222", "ws://chrome:9222/"),
            "ws://chrome:9222/"
        );
    }

    #[test]
    fn rewrite_ws_host_works_without_trailing_slash_on_configured() {
        assert_eq!(
            rewrite_ws_host(
                "ws://127.0.0.1:9222/devtools/browser/abc",
                "ws://chrome:9222"
            ),
            "ws://chrome:9222/devtools/browser/abc"
        );
    }

    #[test]
    fn rewrite_ws_host_ignores_configured_path_keeps_only_host_port() {
        // Only host:port from `configured` is kept — any path on it (e.g. a
        // stale cached devtools path) must not leak into the rewritten URL.
        assert_eq!(
            rewrite_ws_host(
                "ws://127.0.0.1:9222/devtools/browser/new-id",
                "ws://chrome:9222/devtools/browser/old-stale-id"
            ),
            "ws://chrome:9222/devtools/browser/new-id"
        );
    }

    // --- classify_connect_outcome: error-arm coverage ---------------------------
    //
    // The `Ok(_)` arm needs a live `CdpConnection`, which this hermetic suite
    // cannot construct (RULES: no real Chrome). Only the `Err` arms are covered.

    use super::classify_connect_outcome;

    #[test]
    fn classify_connect_outcome_timeout_is_ws_handshake_timeout() {
        assert_eq!(
            classify_connect_outcome(&Err(CrwError::Timeout(5000))),
            "ws_handshake_timeout"
        );
    }

    #[test]
    fn classify_connect_outcome_discovery_failure_is_version_probe_fail() {
        assert_eq!(
            classify_connect_outcome(&Err(CrwError::RendererError(
                "CDP discovery failed: connection refused".into()
            ))),
            "version_probe_fail"
        );
    }

    #[test]
    fn classify_connect_outcome_other_renderer_error_is_ws_dial_fail() {
        // A RendererError NOT mentioning "CDP discovery" (e.g. the WS dial
        // itself failing) falls through to the generic bucket.
        assert_eq!(
            classify_connect_outcome(&Err(CrwError::RendererError("connection refused".into()))),
            "ws_dial_fail"
        );
    }

    #[test]
    fn classify_connect_outcome_unrelated_error_variant_is_ws_dial_fail() {
        assert_eq!(
            classify_connect_outcome(&Err(CrwError::NotFound("x".into()))),
            "ws_dial_fail"
        );
    }

    // --- is_challenge_page ------------------------------------------------------

    use super::is_challenge_page;

    #[test]
    fn challenge_page_detects_cloudflare_just_a_moment() {
        assert!(is_challenge_page(
            "<html><body>Just a moment...</body></html>"
        ));
    }

    #[test]
    fn challenge_page_detects_cf_browser_verification_marker() {
        assert!(is_challenge_page(
            "<div id=\"cf-browser-verification\">checking</div>"
        ));
    }

    #[test]
    fn challenge_page_detects_challenge_orchestrator_not_telemetry() {
        assert!(is_challenge_page(
            "<script src=\"/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1\"></script>"
        ));
        assert!(is_challenge_page(
            "<script>window._cf_chl_opt = {};</script>"
        ));
        // Cloudflare's telemetry loader is on ordinary and cleared pages too.
        assert!(!is_challenge_page(
            "<script src=\"/cdn-cgi/challenge-platform/scripts/jsd/main.js\"></script>"
        ));
    }

    #[test]
    fn challenge_page_detects_attention_required() {
        assert!(is_challenge_page("<title>Attention Required!</title>"));
    }

    #[test]
    fn challenge_page_detects_kasada() {
        // hyatt.com's, served with HTTP 429, and the older form.
        assert!(is_challenge_page(
            "<script>window.KPSDK={};KPSDK.now=Date.now.bind(Date);KPSDK.start=KPSDK.now();</script>"
        ));
        assert!(is_challenge_page(
            "<script>window.KPSDK={};KPSDK.now=Date.now;KPSDK.scriptStart=KPSDK.now();</script>"
        ));
    }

    #[test]
    fn challenge_page_detects_akamai_interstitial() {
        // marriott.com's.
        assert!(is_challenge_page(
            r#"<div id="sec-if-cpt-container" role="main" style="display: none"><div class="behavioral-content"></div></div>"#
        ));
    }

    #[test]
    fn challenge_page_ignores_pages_that_mention_challenges() {
        assert!(!is_challenge_page(
            "<p>Take our coding challenge to join!</p>"
        ));
        // A cleared challenge's page can name both words (scrapingcourse.com's
        // is titled "Cloudflare Challenge").
        assert!(!is_challenge_page(
            "<title>Cloudflare Challenge - ScrapingCourse.com</title>"
        ));
    }

    #[test]
    fn challenge_page_is_case_insensitive() {
        assert!(is_challenge_page("JUST A MOMENT..."));
        assert!(is_challenge_page("CF-CHALLENGE-RUNNING"));
    }

    #[test]
    fn challenge_page_ordinary_html_is_not_a_challenge() {
        assert!(!is_challenge_page(
            "<html><body><h1>Welcome</h1><p>Normal content.</p></body></html>"
        ));
    }

    #[test]
    fn challenge_page_over_50kb_is_never_flagged() {
        // Real challenge shells are small; a >50KB document containing the
        // phrase incidentally (e.g. in a blog post about Cloudflare) must not
        // be misclassified and short-circuit an otherwise-successful render.
        let mut html = "just a moment".to_string();
        html.push_str(&"x".repeat(60_000));
        assert!(!is_challenge_page(&html));
    }

    #[test]
    fn challenge_page_empty_string_is_not_a_challenge() {
        assert!(!is_challenge_page(""));
    }

    // --- detect_navigation_error -------------------------------------------------

    use super::detect_navigation_error;

    #[test]
    fn navigation_error_extracts_reason_after_colon() {
        let html = "<html>NavigationError: reason: net::ERR_NAME_NOT_RESOLVED</html>";
        assert_eq!(
            detect_navigation_error(html),
            Some("net::err_name_not_resolved".to_string())
        );
    }

    #[test]
    fn navigation_error_stops_reason_at_tag_boundary() {
        let html = "<p>navigation failed</p><p>reason: timeout</p><footer>x</footer>";
        assert_eq!(detect_navigation_error(html), Some("timeout".to_string()));
    }

    #[test]
    fn navigation_error_stops_reason_at_newline() {
        let html = "navigation failed\nreason: dns error\nmore text";
        assert_eq!(detect_navigation_error(html), Some("dns error".to_string()));
    }

    #[test]
    fn navigation_error_without_reason_marker_returns_unknown() {
        let html = "this page had a navigation failed situation";
        assert_eq!(detect_navigation_error(html), Some("unknown".to_string()));
    }

    #[test]
    fn navigation_error_is_case_insensitive() {
        assert_eq!(
            detect_navigation_error("NAVIGATIONERROR occurred"),
            Some("unknown".to_string())
        );
    }

    #[test]
    fn navigation_error_ordinary_page_returns_none() {
        assert_eq!(
            detect_navigation_error("<html><body>Hello world</body></html>"),
            None
        );
    }

    #[test]
    fn navigation_error_over_2000_bytes_returns_none() {
        // Real Chrome/LightPanda error shells are tiny; a long real page that
        // happens to contain the phrase must not be misdetected.
        let mut html = "x".repeat(2001);
        html.push_str("navigation failed");
        assert_eq!(detect_navigation_error(&html), None);
    }

    #[test]
    fn navigation_error_at_exactly_2000_bytes_is_still_checked() {
        // Boundary: `> 2000` bails, so exactly 2000 bytes still runs the check.
        let mut html = "navigation failed reason: short".to_string();
        while html.len() < 2000 {
            html.push('x');
        }
        assert_eq!(html.len(), 2000);
        assert!(detect_navigation_error(&html).is_some());
    }

    #[test]
    fn navigation_error_empty_string_returns_none() {
        assert_eq!(detect_navigation_error(""), None);
    }

    // --- CdpRenderer::intercept_active_for --------------------------------------

    #[test]
    fn intercept_inactive_when_interception_disabled() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1);
        // intercept_enabled defaults to false; must be false for any URL.
        assert!(!r.intercept_active_for("https://example.com/"));
    }

    #[test]
    fn intercept_active_when_enabled_with_empty_host_disable_list() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1).with_interception(
            true,
            crate::blocklist::Blocklist::defaults(),
            Vec::new(),
        );
        assert!(r.intercept_active_for("https://example.com/"));
    }

    #[test]
    fn intercept_inactive_for_host_on_the_disable_list() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1).with_interception(
            true,
            crate::blocklist::Blocklist::defaults(),
            vec!["example.com".to_string()],
        );
        assert!(!r.intercept_active_for("https://sub.example.com/page"));
        assert!(!r.intercept_active_for("http://example.com/"));
    }

    #[test]
    fn intercept_active_for_host_not_on_the_disable_list() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1).with_interception(
            true,
            crate::blocklist::Blocklist::defaults(),
            vec!["example.com".to_string()],
        );
        assert!(r.intercept_active_for("https://other.test/"));
    }

    #[test]
    fn intercept_host_disable_match_is_case_insensitive() {
        // `with_interception` lowercases the disable list up front; the
        // comparison side must lowercase the parsed host to match it.
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1).with_interception(
            true,
            crate::blocklist::Blocklist::defaults(),
            vec!["EXAMPLE.com".to_string()],
        );
        assert!(!r.intercept_active_for("https://example.com/"));
    }

    #[test]
    fn intercept_active_on_unparseable_url_even_with_disable_list() {
        // `url::Url::parse` failing fails OPEN here (`Err(_) => return true`):
        // an unparseable URL can't be matched against the disable list, so
        // interception stays on rather than silently skipping protection.
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1).with_interception(
            true,
            crate::blocklist::Blocklist::defaults(),
            vec!["example.com".to_string()],
        );
        assert!(r.intercept_active_for("not a url at all"));
    }

    // --- CdpRenderer builder field assignment -----------------------------------

    #[test]
    fn snapshot_steps_fit_the_time_left() {
        use crate::cdp::{RESULT_READ_MAX, SHORT_READ_MAX, snapshot_step_budgets};
        let ms = Duration::from_millis;
        // Plenty left: a 1 s stop and the full long read for the result.
        assert_eq!(
            snapshot_step_budgets(ms(30_000), true, true),
            (ms(1000), RESULT_READ_MAX)
        );
        // A third of what is left: a page that never answers leaves the rest.
        assert_eq!(
            snapshot_step_budgets(ms(15_000), true, true),
            (ms(1000), ms(5000))
        );
        // Never under the old 2 s read.
        assert_eq!(
            snapshot_step_budgets(ms(5_000), true, true),
            (ms(1000), SHORT_READ_MAX)
        );
        // Short read (LightPanda, or actions next): 2 s as before.
        assert_eq!(
            snapshot_step_budgets(ms(30_000), true, false),
            (ms(1000), SHORT_READ_MAX)
        );
        // The reserve: both steps end before the deadline.
        let (stop, read) = snapshot_step_budgets(ms(1000), true, true);
        assert_eq!((stop, read), (ms(225), ms(675)));
        assert!(stop + read < ms(1000));
        // LightPanda skips the stop, so the read gets all of it.
        assert_eq!(
            snapshot_step_budgets(ms(1000), false, false),
            (ms(0), ms(900))
        );
        // Nothing left: no step outlives the deadline.
        assert_eq!(snapshot_step_budgets(ms(50), true, true), (ms(0), ms(0)));
    }

    #[test]
    fn the_read_after_actions_keeps_time_for_what_follows() {
        use crate::cdp::{RESULT_READ_MAX, after_actions_read_window};
        let ms = Duration::from_millis;
        assert_eq!(after_actions_read_window(ms(30_000)), RESULT_READ_MAX);
        // The list ends READ_RESERVE (6 s) early: 3 s for the read, 3 s after.
        assert_eq!(after_actions_read_window(ms(6_000)), ms(3_000));
        // Never under the old 2.5 s, never past the deadline less a beat.
        assert_eq!(after_actions_read_window(ms(4_000)), ms(2_500));
        assert_eq!(after_actions_read_window(ms(2_000)), ms(1_500));
        assert_eq!(after_actions_read_window(ms(300)), ms(0));
    }

    #[test]
    fn with_nav_budget_overrides_the_default_page_timeout_budget() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1);
        assert_eq!(r.nav_budget, Duration::from_millis(1000));
        let r = r.with_nav_budget(4242);
        assert_eq!(r.nav_budget, Duration::from_millis(4242));
    }

    #[test]
    fn with_spa_selector_max_overrides_the_default() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1);
        assert_eq!(
            r.spa_selector_max,
            Duration::from_millis(super::SPA_SELECTOR_MAX_MS)
        );
        let r = r.with_spa_selector_max(3000);
        assert_eq!(r.spa_selector_max, Duration::from_millis(3000));
    }

    #[test]
    fn with_challenge_retries_overrides_the_default_and_allows_zero() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1).with_challenge_retries(0);
        assert_eq!(r.challenge_max_retries, 0);
    }

    #[test]
    fn with_fast_ready_toggles_the_flag() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1);
        assert!(!r.fast_ready);
        let r = r.with_fast_ready(true);
        assert!(r.fast_ready);
        let r = r.with_fast_ready(false);
        assert!(!r.fast_ready);
    }

    #[test]
    fn skeleton_wait_skipped_with_fast_ready_or_a_wait_for() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1);
        assert!(r.skeleton_wait_applies(None));
        assert!(!r.skeleton_wait_applies(Some(500)));
        let r = r.with_fast_ready(true);
        assert!(!r.skeleton_wait_applies(None));
        assert!(!r.skeleton_wait_applies(Some(500)));
    }

    #[test]
    fn with_proxy_auth_base_stores_creds_and_default_country() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1);
        assert!(r.proxy_auth_base.is_none());
        assert!(r.default_country.is_none());
        let r = r.with_proxy_auth_base(
            "diuser".to_string(),
            "dipass".to_string(),
            Some("de".to_string()),
        );
        assert_eq!(
            r.proxy_auth_base,
            Some(("diuser".to_string(), "dipass".to_string()))
        );
        assert_eq!(r.default_country, Some("de".to_string()));
    }

    #[test]
    fn base_proxy_credentials_dataimpulse_by_default() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1).with_proxy_auth_base(
            "diuser".to_string(),
            "dipass".to_string(),
            Some("de".to_string()),
        );
        assert_eq!(
            r.base_proxy_credentials(Some("US"), None),
            Some(("diuser__cr.us".to_string(), "dipass".to_string()))
        );
        assert_eq!(
            r.base_proxy_credentials(None, None).map(|c| c.0),
            Some("diuser__cr.de".to_string())
        );
        // A pinned sticky session keeps the exit that served the host.
        assert_eq!(
            r.base_proxy_credentials(None, Some("crp1")).map(|c| c.0),
            Some("diuser__cr.de;sessid.stickcrp1".to_string())
        );
    }

    #[test]
    fn base_proxy_credentials_nodemaven_format() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1)
            .with_proxy_auth_base("acct".to_string(), "pw".to_string(), None)
            .with_proxy_username_format(crw_core::config::ProxyUsernameFormat::NodeMaven);
        assert_eq!(
            r.base_proxy_credentials(Some("gb"), None),
            Some(("acct-country-gb".to_string(), "pw".to_string()))
        );
        assert_eq!(
            r.base_proxy_credentials(None, None).map(|c| c.0),
            Some("acct".to_string())
        );
    }

    #[test]
    fn with_proxy_auth_base_accepts_no_default_country() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 1).with_proxy_auth_base(
            "u".to_string(),
            "p".to_string(),
            None,
        );
        assert!(r.default_country.is_none());
        assert!(r.proxy_auth_base.is_some());
    }

    #[test]
    fn new_clamps_zero_pool_size_to_at_least_one() {
        // `pool_size.max(1)` — a misconfigured 0 must not create a
        // zero-permit semaphore that would deadlock every fetch.
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 0);
        assert_eq!(r.conn_semaphore.available_permits(), 1);
    }

    #[test]
    fn new_pool_field_starts_empty() {
        let r = CdpRenderer::new("chrome", "ws://x/", 1000, 4);
        assert!(r.pool().is_none());
    }

    // --- CdpRenderer::should_retry_with_default_country -------------------------
    //
    // Exercises the full 3-condition gate via the real `REQUEST_COUNTRY` /
    // `REQUEST_PROXY` task-locals, scoped per test so nothing leaks across
    // async tasks.

    #[tokio::test]
    async fn retry_country_false_when_no_proxy_auth_base_configured() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1);
        assert!(r.proxy_auth_base.is_none());
        assert!(!r.should_retry_with_default_country());
    }

    #[tokio::test]
    async fn retry_country_false_when_byop_proxy_is_active() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1).with_proxy_auth_base(
            "u".to_string(),
            "p".to_string(),
            Some("us".to_string()),
        );
        let entry =
            std::sync::Arc::new(crw_core::ProxyEntry::parse("http://h.example:8080").unwrap());
        let result = crate::REQUEST_PROXY
            .scope(Some(entry), async {
                crate::REQUEST_COUNTRY
                    .scope(Some("de".to_string()), async {
                        r.should_retry_with_default_country()
                    })
                    .await
            })
            .await;
        // A per-request BYOP proxy takes precedence; its CONNECT failure is not
        // a "dead country exit" and retrying would be pointless.
        assert!(!result);
    }

    #[tokio::test]
    async fn retry_country_false_when_no_country_was_requested() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1).with_proxy_auth_base(
            "u".to_string(),
            "p".to_string(),
            Some("us".to_string()),
        );
        let result = crate::REQUEST_PROXY
            .scope(None, async {
                crate::REQUEST_COUNTRY
                    .scope(None, async { r.should_retry_with_default_country() })
                    .await
            })
            .await;
        assert!(!result);
    }

    #[tokio::test]
    async fn retry_country_false_when_requested_matches_default() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1).with_proxy_auth_base(
            "u".to_string(),
            "p".to_string(),
            Some("us".to_string()),
        );
        let result = crate::REQUEST_PROXY
            .scope(None, async {
                crate::REQUEST_COUNTRY
                    .scope(Some("us".to_string()), async {
                        r.should_retry_with_default_country()
                    })
                    .await
            })
            .await;
        assert!(!result);
    }

    #[tokio::test]
    async fn retry_country_true_when_requested_differs_from_default() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1).with_proxy_auth_base(
            "u".to_string(),
            "p".to_string(),
            Some("us".to_string()),
        );
        let result = crate::REQUEST_PROXY
            .scope(None, async {
                crate::REQUEST_COUNTRY
                    .scope(Some("de".to_string()), async {
                        r.should_retry_with_default_country()
                    })
                    .await
            })
            .await;
        assert!(result);
    }

    #[tokio::test]
    async fn retry_country_normalizes_case_and_whitespace_before_comparing() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1).with_proxy_auth_base(
            "u".to_string(),
            "p".to_string(),
            Some("us".to_string()),
        );
        let result = crate::REQUEST_PROXY
            .scope(None, async {
                crate::REQUEST_COUNTRY
                    .scope(Some("  US  ".to_string()), async {
                        r.should_retry_with_default_country()
                    })
                    .await
            })
            .await;
        // "  US  " normalizes to "us", same as the default → no retry.
        assert!(!result);
    }

    #[tokio::test]
    async fn retry_country_invalid_requested_country_is_treated_as_none() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1).with_proxy_auth_base(
            "u".to_string(),
            "p".to_string(),
            Some("us".to_string()),
        );
        let result = crate::REQUEST_PROXY
            .scope(None, async {
                // "usa" is 3 chars — fails the 2-alpha normalization, so this
                // must behave exactly like no country was requested.
                crate::REQUEST_COUNTRY
                    .scope(Some("usa".to_string()), async {
                        r.should_retry_with_default_country()
                    })
                    .await
            })
            .await;
        assert!(!result);
    }

    #[tokio::test]
    async fn retry_country_true_when_no_default_country_configured() {
        let r = CdpRenderer::new("chrome_proxy", "ws://x/", 1000, 1).with_proxy_auth_base(
            "u".to_string(),
            "p".to_string(),
            None,
        );
        let result = crate::REQUEST_PROXY
            .scope(None, async {
                crate::REQUEST_COUNTRY
                    .scope(Some("fr".to_string()), async {
                        r.should_retry_with_default_country()
                    })
                    .await
            })
            .await;
        // Some("fr") != None (default) → still counts as a difference.
        assert!(result);
    }

    // --- is_browserless_direct_ws: additional coverage --------------------------

    #[test]
    fn browserless_named_path_matches_as_substring_anywhere() {
        assert!(is_browserless_direct_ws(
            "wss://x.example/prefix/chromium/suffix"
        ));
    }

    #[test]
    fn browserless_plain_url_with_query_but_no_token_is_not_direct_ws() {
        assert!(!is_browserless_direct_ws(
            "wss://lightpanda.example/ws?debug=1"
        ));
    }

    #[test]
    fn browserless_hostname_that_merely_starts_with_a_browser_name_is_a_false_positive() {
        // BUG (pre-existing, not introduced here, left unfixed per RULES.md #2):
        // `is_browserless_direct_ws` checks `url.contains("/chromium")` etc. on
        // the WHOLE url string, not just the path. A hostname like
        // "chromium.example.com" produces "//chromium.example.com" right after
        // the scheme, which contains the substring "/chromium" — so an ordinary
        // `/json/version`-serving endpoint on such a host is misclassified as a
        // direct-WS (browserless-style) endpoint and its discovery step is
        // skipped. Asserting current behaviour, not endorsing it.
        assert!(is_browserless_direct_ws("wss://chromium.example.com/ws"));
    }

    #[test]
    fn browserless_empty_string_is_not_direct_ws() {
        assert!(!is_browserless_direct_ws(""));
    }

    // --- is_capturable_mime: additional coverage --------------------------------

    #[test]
    fn capturable_mime_is_case_insensitive() {
        assert!(is_capturable_mime("APPLICATION/JSON"));
        assert!(is_capturable_mime("Application/Ld+Json"));
    }

    #[test]
    fn capturable_mime_trims_surrounding_whitespace_around_params() {
        assert!(is_capturable_mime("application/json ; charset=utf-8"));
    }

    #[test]
    fn capturable_mime_multiple_semicolons_only_uses_first_segment() {
        assert!(is_capturable_mime(
            "application/json; charset=utf-8; boundary=x"
        ));
    }

    #[test]
    fn capturable_mime_whitespace_only_is_rejected() {
        assert!(!is_capturable_mime("   "));
    }

    // --- build_auth_response: additional coverage -------------------------------

    #[test]
    fn auth_response_escapes_special_characters_in_credentials() {
        // Credentials can legitimately contain characters JSON must escape
        // (quotes, backslashes); the payload must round-trip through
        // serde_json without corrupting them.
        let v = build_auth_response("req-4", Some(("us\"er", "p\\ass")));
        assert_eq!(v["authChallengeResponse"]["username"], "us\"er");
        assert_eq!(v["authChallengeResponse"]["password"], "p\\ass");
        let s = serde_json::to_string(&v).unwrap();
        let round_tripped: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(round_tripped, v);
    }

    #[test]
    fn auth_response_handles_empty_credential_strings() {
        let v = build_auth_response("req-5", Some(("", "")));
        assert_eq!(v["authChallengeResponse"]["username"], "");
        assert_eq!(v["authChallengeResponse"]["password"], "");
    }

    #[test]
    fn auth_response_handles_unicode_credentials() {
        let v = build_auth_response("req-6", Some(("üser__cr.tr", "şifre")));
        assert_eq!(v["authChallengeResponse"]["username"], "üser__cr.tr");
        assert_eq!(v["authChallengeResponse"]["password"], "şifre");
    }

    #[test]
    fn auth_response_preserves_request_id_verbatim() {
        let v = build_auth_response("weird/id:with-chars_123", None);
        assert_eq!(v["requestId"], "weird/id:with-chars_123");
    }

    #[test]
    fn auth_response_empty_request_id_still_builds_a_payload() {
        let v = build_auth_response("", None);
        assert_eq!(v["requestId"], "");
        assert_eq!(v["authChallengeResponse"]["response"], "CancelAuth");
    }

    // --- is_proxy_tunnel_error: additional coverage -----------------------------

    #[test]
    fn proxy_tunnel_error_matches_when_message_has_extra_context_around_it() {
        assert!(is_proxy_tunnel_error(&CrwError::RendererError(
            "Page.navigate error at https://x/: net::ERR_TUNNEL_CONNECTION_FAILED (retry 2/3)"
                .into()
        )));
    }

    #[test]
    fn proxy_tunnel_error_ignores_other_crw_error_variants() {
        assert!(!is_proxy_tunnel_error(&CrwError::HttpError(
            "net::ERR_TUNNEL_CONNECTION_FAILED".into()
        )));
        assert!(!is_proxy_tunnel_error(&CrwError::TargetUnreachable(
            "net::ERR_TUNNEL_CONNECTION_FAILED".into()
        )));
        assert!(!is_proxy_tunnel_error(&CrwError::NotFound("x".into())));
        assert!(!is_proxy_tunnel_error(&CrwError::RateLimited));
    }

    #[test]
    fn proxy_tunnel_error_empty_message_does_not_match() {
        assert!(!is_proxy_tunnel_error(&CrwError::RendererError(
            String::new()
        )));
    }

    // --- outbound_block_label: additional coverage ------------------------------

    #[tokio::test]
    async fn outbound_guard_rejects_non_http_schemes() {
        let ctx = test_ctx();
        // Not in the {data, blob, about} allowlist and not http(s) → policy block.
        assert!(
            outbound_block_label("file:///etc/passwd", &ctx)
                .await
                .is_some()
        );
        assert!(
            outbound_block_label("ftp://example.com/file", &ctx)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn outbound_guard_allows_about_scheme() {
        let ctx = test_ctx();
        assert!(outbound_block_label("about:blank", &ctx).await.is_none());
    }

    #[tokio::test]
    async fn outbound_guard_rejects_ipv6_loopback_with_port() {
        let ctx = test_ctx();
        assert!(
            outbound_block_label("http://[::1]:9999/admin", &ctx)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn outbound_guard_rejects_link_local_metadata_service_https() {
        let ctx = test_ctx();
        assert!(
            outbound_block_label("https://169.254.169.254/latest/meta-data/", &ctx)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn outbound_guard_empty_url_is_rejected() {
        let ctx = test_ctx();
        assert!(outbound_block_label("", &ctx).await.is_some());
    }

    #[tokio::test]
    async fn outbound_guard_rejects_192_168_private_range() {
        let ctx = test_ctx();
        assert!(
            outbound_block_label("http://192.168.0.1/", &ctx)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn outbound_guard_rejects_172_16_private_range() {
        let ctx = test_ctx();
        assert!(
            outbound_block_label("http://172.16.5.5/", &ctx)
                .await
                .is_some()
        );
    }

    // --- split_caller_headers: additional coverage ------------------------------

    #[test]
    fn split_caller_headers_preserves_multiple_non_ua_headers() {
        let mut h = HashMap::new();
        h.insert("Cookie".to_string(), "a=b; c=d".to_string());
        h.insert("Referer".to_string(), "https://example.com/".to_string());
        h.insert("X-Custom-Thing".to_string(), "v1".to_string());
        let (ua, extra) = split_caller_headers(&h);
        assert!(ua.is_none());
        assert_eq!(extra.len(), 3);
        assert_eq!(
            extra.get("Cookie").and_then(|v| v.as_str()),
            Some("a=b; c=d")
        );
    }

    #[test]
    fn split_caller_headers_mixed_case_user_agent_key() {
        let mut h = HashMap::new();
        h.insert("UsEr-AgEnT".to_string(), "Weird/1.0".to_string());
        let (ua, extra) = split_caller_headers(&h);
        assert_eq!(ua.as_deref(), Some("Weird/1.0"));
        assert!(extra.is_empty());
    }

    #[test]
    fn split_caller_headers_unicode_header_value_preserved() {
        let mut h = HashMap::new();
        h.insert("X-Lang".to_string(), "türkçe".to_string());
        let (_, extra) = split_caller_headers(&h);
        assert_eq!(extra.get("X-Lang").and_then(|v| v.as_str()), Some("türkçe"));
    }

    // --- child_enable_failure_action --------------------------------------------
    //
    // The whole decision this fix turns on, held down type by type so a later
    // "worker family" refactor fails loudly instead of quietly handing a scraped
    // page an unchecked request channel.

    /// The exact string that reaches `child_enable_failure_action` for a target
    /// with no Fetch domain. `send_recv` wraps the serialized CDP error object in
    /// `CDP {method}: ...`, and `CrwError::RendererError`'s Display adds its own
    /// prefix on top (`crw-core/src/error.rs`), so both are here: a test constant
    /// that is not what production sees would not catch a move to a prefix match.
    const NOT_FOUND: &str = "Renderer error: CDP Fetch.enable: {\"code\":-32601,\"message\":\"'Fetch.enable' wasn't found\"}";

    #[test]
    fn worker_child_resumes_instead_of_closing() {
        assert_eq!(
            child_enable_failure_action("worker", NOT_FOUND),
            ChildAction::Resume
        );
    }

    #[test]
    fn service_worker_child_still_closes() {
        // It attaches to the page session on this build, but its own fetch is
        // invisible there, so resuming it would bypass the destination check.
        assert_eq!(
            child_enable_failure_action("service_worker", NOT_FOUND),
            ChildAction::Close
        );
    }

    #[test]
    fn shared_worker_child_still_closes() {
        // Its traffic pauses on no session at all.
        assert_eq!(
            child_enable_failure_action("shared_worker", NOT_FOUND),
            ChildAction::Close
        );
    }

    #[test]
    fn worklet_children_still_close() {
        for t in [
            "worklet",
            "auction_worklet",
            "shared_storage_worklet",
            "paint_worklet",
        ] {
            assert_eq!(
                child_enable_failure_action(t, NOT_FOUND),
                ChildAction::Close,
                "{t} must stay closed"
            );
        }
    }

    #[test]
    fn iframe_and_page_children_still_close() {
        for t in ["iframe", "page", "tab", "browser", "other", "webview"] {
            assert_eq!(
                child_enable_failure_action(t, NOT_FOUND),
                ChildAction::Close,
                "{t} must stay closed"
            );
        }
    }

    #[test]
    fn unknown_or_absent_target_type_closes() {
        // `targetInfo.type` missing yields "" at the call site. Fail closed.
        assert_eq!(
            child_enable_failure_action("", NOT_FOUND),
            ChildAction::Close
        );
        assert_eq!(
            child_enable_failure_action("WORKER", NOT_FOUND),
            ChildAction::Close
        );
        assert_eq!(
            child_enable_failure_action("worker2", NOT_FOUND),
            ChildAction::Close
        );
    }

    #[test]
    fn worker_still_closes_when_the_failure_is_not_method_not_found() {
        // The two other shapes `send_recv` can produce. A worker that failed for
        // any reason OTHER than "this target has no Fetch domain" has not been
        // shown to be guarded, so it is closed exactly as before.
        for err in [
            "Timeout after 2000ms",
            "CDP Fetch.enable: {\"code\":-32001,\"message\":\"Session with given id not found.\"}",
            "CDP connection closed",
            "WS send (Fetch.enable): broken pipe",
        ] {
            assert_eq!(
                child_enable_failure_action("worker", err),
                ChildAction::Close,
                "worker must close on: {err}"
            );
        }
    }

    #[test]
    fn worker_resume_label_is_distinct_from_child_unguarded() {
        // The 1014-per-37h `child_unguarded` baseline has to stay comparable
        // across the deploy, so the resume gets its own label rather than
        // renaming the old one.
        assert_ne!(BLOCK_LABEL_WORKER_RESUMED, "child_unguarded");
        assert_ne!(BLOCK_LABEL_WORKER_RESUMED, "child_stuck");
        assert_eq!(BLOCK_LABEL_WORKER_RESUMED, "child_worker_resumed");
    }

    #[test]
    fn method_not_found_matches_the_real_cdp_error() {
        assert!(is_method_not_found(NOT_FOUND));
        // The code as the last field of the object, not followed by a comma.
        assert!(is_method_not_found(
            "Renderer error: CDP Fetch.enable: {\"message\":\"x\",\"code\":-32601}"
        ));
    }

    #[test]
    fn method_not_found_does_not_match_a_longer_code() {
        // A bare `contains` would accept every code that merely STARTS with these
        // digits, which is the difference between a guard and a decoration.
        for e in [
            "Renderer error: CDP Fetch.enable: {\"code\":-326011}",
            "Renderer error: CDP Fetch.enable: {\"code\":-3260123,\"message\":\"x\"}",
        ] {
            assert!(!is_method_not_found(e), "must not match: {e}");
            assert_eq!(
                child_enable_failure_action("worker", e),
                ChildAction::Close,
                "must close: {e}"
            );
        }
    }

    #[test]
    fn worker_resume_needs_the_code_not_the_prose() {
        // Two mutations that pass every other test in this module: matching the
        // bare number, or matching Chrome's English message. The code plus its
        // `"code":` anchor is the contract; the prose is not.
        assert_eq!(
            child_enable_failure_action("worker", "Renderer error: CDP Fetch.enable: -32601"),
            ChildAction::Close
        );
        assert_eq!(
            child_enable_failure_action(
                "worker",
                "Renderer error: CDP Fetch.enable: 'Fetch.enable' wasn't found"
            ),
            ChildAction::Close
        );
    }

    #[test]
    fn resume_failure_has_its_own_label() {
        // A worker we could not un-pause is still frozen and is closed, so it
        // must not be counted as a successful resume: that would report the
        // render as healthy while it burned the whole navigation budget.
        assert_ne!(BLOCK_LABEL_RESUME_FAILED, BLOCK_LABEL_WORKER_RESUMED);
        assert_ne!(BLOCK_LABEL_RESUME_FAILED, "child_unguarded");
        assert_ne!(BLOCK_LABEL_RESUME_FAILED, "child_stuck");
    }
}

#[cfg(test)]
mod discovery_host_tests {
    use super::resolve_ws_url_with_cache;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// LightPanda answers only when `Host` is an IP literal, the
    /// advertised name, or `localhost:<port>`. This stand-in refuses the
    /// WebSocket probe outright (forcing discovery) and serves `/json/version`
    /// only to that exact `localhost:<port>` Host.
    async fn host_checking_endpoint() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    let host_ok = req.contains(&format!("\r\nhost: localhost:{port}\r\n"));
                    let resp = if req.starts_with("get /json/version") && host_ok {
                        let body = format!(
                            r#"{{"webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/x"}}"#
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else {
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn discovery_host_carries_the_port() {
        let port = host_checking_endpoint().await;
        let cache = StdMutex::new(None);
        let resolved = resolve_ws_url_with_cache(
            &format!("ws://localhost:{port}/"),
            &cache,
            Duration::from_secs(5),
        )
        .await
        .expect("discovery must pass the Host check");
        assert_eq!(
            resolved,
            format!("ws://localhost:{port}/devtools/browser/x")
        );
    }
}
