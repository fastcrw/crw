//! Real-Chrome tests for `dismissCookies`.
//!
//! All `#[ignore]`: they need a headless Chrome and loopback fixtures. Run with a
//! Chrome bound to 127.0.0.1 and its CDP port in `CRW_CDP_WS_URL`:
//!
//! ```sh
//! chrome --headless=new --remote-debugging-address=127.0.0.1 \
//!   --remote-debugging-port=9444 --no-sandbox about:blank &
//! CRW_ALLOW_LOOPBACK_FOR_TESTS=1 CRW_TEST_REAL_CHROME=1 \
//!   CRW_CDP_WS_URL=ws://127.0.0.1:9444 \
//!   cargo test -p crw-renderer --features cdp --test consent_real_chrome \
//!     -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! Every fixture listens on 127.0.0.1 and the cross-site frame is reached as
//! `localhost`, a different site for Chrome. The banners are shaped like real
//! consent dialogs the bundled rules recognise; none of them is a live site.

#![cfg(feature = "cdp")]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{HeaderValue, Uri, header};
use axum::response::IntoResponse;
use crw_core::Deadline;
use crw_core::types::{CookieConsent, FetchResult};
use crw_renderer::blocklist::Blocklist;
use crw_renderer::cdp::CdpRenderer;
use crw_renderer::cdp_conn::CdpConnection;
use crw_renderer::consent::{self, ConsentSeen};
use crw_renderer::traits::PageFetcher;
use serde_json::json;

const BANNER: &str = "BANNERTEXT we use cookies to follow you around";

fn ws_url() -> Option<String> {
    if std::env::var("CRW_TEST_REAL_CHROME").ok().as_deref() != Some("1") {
        eprintln!("skip: CRW_TEST_REAL_CHROME != 1");
        return None;
    }
    // SAFETY: set before any fetch; every test here sets the same value.
    unsafe {
        std::env::set_var("CRW_ALLOW_LOOPBACK_FOR_TESTS", "1");
    }
    std::env::var("CRW_CDP_WS_URL")
        .ok()
        .filter(|u| !u.is_empty())
}

fn renderer(ws: &str) -> CdpRenderer {
    CdpRenderer::new("chrome", ws, 30_000, 2).with_interception(true, Blocklist::empty(), vec![])
}

/// Built the way `FallbackRenderer::new` builds the playwright tier.
fn playwright_renderer(ws: &str) -> CdpRenderer {
    CdpRenderer::new("playwright", ws, 30_000, 2)
}

/// Serve `handler(path_and_query)` on 127.0.0.1 and return the port.
async fn serve<F>(handler: F) -> u16
where
    F: Fn(&Uri) -> String + Send + Sync + 'static,
{
    let handler = Arc::new(handler);
    let app = Router::new().fallback(move |uri: Uri| {
        let handler = handler.clone();
        async move {
            let mut r = handler(&uri).into_response();
            r.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            r
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    port
}

/// A page with a dialog shaped like a Cookiebot one. `reload_on_decline` makes
/// the reject click reload the page, the way some sites apply the choice.
fn cookiebot_page(reload_on_decline: bool, with_dialog: bool) -> String {
    let reload = if reload_on_decline {
        "localStorage.setItem('crw_declined','1');setTimeout(function(){location.reload()},50);"
    } else {
        ""
    };
    let dialog = if with_dialog {
        format!(
            r#"<div id="CybotCookiebotDialog" style="position:fixed;bottom:0;left:0;width:100%;height:120px;background:#eee">
<p>{BANNER}</p>
<button id="CybotCookiebotDialogBodyButtonDecline" style="width:120px;height:40px">Decline</button>
<button id="CybotCookiebotDialogBodyButtonAccept" style="width:120px;height:40px">Allow all</button>
</div>"#
        )
    } else {
        String::new()
    };
    format!(
        r#"<html><head><title>start</title><script>
(function () {{
  var again = localStorage.getItem('crw_declined') === '1';
  window.Cookiebot = {{ hasResponse: again, declined: again,
    dialog: {{ visible: {with_dialog} && !again }},
    withdraw: function () {{ return true; }}, hide: function () {{}} }};
  window.__done = function (t, declined) {{
    document.title = t;
    window.Cookiebot.hasResponse = true;
    window.Cookiebot.declined = declined;
    window.Cookiebot.dialog.visible = false;
    var d = document.getElementById('CybotCookiebotDialog');
    if (d) d.remove();
  }};
}})();
</script></head><body>
<main><h1>Article</h1>
<p>This is the article body. It is long enough to count as a real page: the quick
brown fox jumps over the lazy dog, then does it again, and once more for good measure.</p>
<p id="marker"></p></main>
{dialog}
<script>
  if (localStorage.getItem('crw_declined') === '1') {{
    var d = document.getElementById('CybotCookiebotDialog'); if (d) d.remove();
    document.getElementById('marker').textContent = 'SECOND-DOC';
  }}
  var dec = document.getElementById('CybotCookiebotDialogBodyButtonDecline');
  if (dec) dec.addEventListener('click', function () {{ window.__done('declined', true); {reload} }});
  var acc = document.getElementById('CybotCookiebotDialogBodyButtonAccept');
  if (acc) acc.addEventListener('click', function () {{ window.__done('accepted', false); }});
</script></body></html>"#
    )
}

/// A Cookiebot-shaped page whose CMP object exists from the start but whose
/// dialog only shows `delay_ms` after `load`, the way a CMP that waits for its
/// own config renders. The bundled Cookiebot rule then needs another ~1.5 s
/// (its own waits) to reject, so the whole reject ends well after a fixed 2 s
/// counted from `load`.
fn late_banner_page(delay_ms: u64) -> String {
    format!(
        r#"<html><head><title>start</title><script>
window.Cookiebot = {{ hasResponse: false, declined: false, dialog: {{ visible: false }},
  withdraw: function () {{ return true; }}, hide: function () {{}} }};
window.__done = function (t, declined) {{
  document.title = t;
  window.Cookiebot.hasResponse = true;
  window.Cookiebot.declined = declined;
  window.Cookiebot.dialog.visible = false;
  var d = document.getElementById('CybotCookiebotDialog'); if (d) d.remove();
}};
window.addEventListener('load', function () {{
  setTimeout(function () {{
    var d = document.createElement('div');
    d.id = 'CybotCookiebotDialog';
    d.style.cssText = 'position:fixed;bottom:0;left:0;width:100%;height:120px;background:#eee';
    d.innerHTML = '<p>{BANNER}</p>' +
      '<button id="CybotCookiebotDialogBodyButtonDecline" style="width:120px;height:40px">Decline</button>' +
      '<button id="CybotCookiebotDialogBodyButtonAccept" style="width:120px;height:40px">Allow all</button>';
    document.body.appendChild(d);
    document.getElementById('CybotCookiebotDialogBodyButtonDecline')
      .addEventListener('click', function () {{ window.__done('declined', true); }});
    document.getElementById('CybotCookiebotDialogBodyButtonAccept')
      .addEventListener('click', function () {{ window.__done('accepted', false); }});
    window.Cookiebot.dialog.visible = true;
  }}, {delay_ms});
}});
</script></head><body><main><h1>Article</h1>
<p>This is the article body. It is long enough to count as a real page: the quick
brown fox jumps over the lazy dog, then does it again, and once more for good measure.</p>
</main></body></html>"#
    )
}

/// A Cookiebot-shaped page that remembers the visitor's choice in a cookie, as
/// every real CMP does, and shows no dialog once a choice is stored. Cookies
/// ignore the port, so the cookie name carries `key` to keep earlier runs
/// against the same Chrome out of the test.
fn stored_choice_page(key: u64) -> String {
    format!(
        r#"<html><head><title>start</title><script>
(function () {{
  var stored = /(^|; )crw_choice_{key}=/.test(document.cookie);
  window.Cookiebot = {{ hasResponse: stored, declined: false, dialog: {{ visible: !stored }},
    withdraw: function () {{ return true; }}, hide: function () {{}} }};
  window.__done = function (t, declined) {{
    document.title = t;
    document.cookie = 'crw_choice_{key}=' + t + '; path=/; max-age=600';
    window.Cookiebot.hasResponse = true;
    window.Cookiebot.declined = declined;
    window.Cookiebot.dialog.visible = false;
    var d = document.getElementById('CybotCookiebotDialog'); if (d) d.remove();
  }};
}})();
</script></head><body><main><h1>Article</h1>
<p>This is the article body. It is long enough to count as a real page: the quick
brown fox jumps over the lazy dog, then does it again, and once more for good measure.</p></main>
<div id="CybotCookiebotDialog" style="position:fixed;bottom:0;left:0;width:100%;height:120px;background:#eee">
<p>{BANNER}</p>
<button id="CybotCookiebotDialogBodyButtonDecline" style="width:120px;height:40px">Decline</button>
<button id="CybotCookiebotDialogBodyButtonAccept" style="width:120px;height:40px">Allow all</button>
</div>
<script>
  if (window.Cookiebot.hasResponse) document.getElementById('CybotCookiebotDialog').remove();
  var dec = document.getElementById('CybotCookiebotDialogBodyButtonDecline');
  if (dec) dec.addEventListener('click', function () {{ window.__done('declined', true); }});
  var acc = document.getElementById('CybotCookiebotDialogBodyButtonAccept');
  if (acc) acc.addEventListener('click', function () {{ window.__done('accepted', false); }});
</script></body></html>"#
    )
}

async fn render(r: &CdpRenderer, url: &str, flag: bool) -> (FetchResult, Duration) {
    let started = Instant::now();
    let headers = HashMap::new();
    let fut = r.fetch(url, &headers, None, Deadline::from_request_ms(30_000));
    let res = if flag {
        crw_renderer::REQUEST_DISMISS_COOKIES.scope(true, fut).await
    } else {
        fut.await
    };
    (res.expect("render"), started.elapsed())
}

#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn a_banner_is_rejected_and_never_accepted() {
    let Some(ws) = ws_url() else { return };
    let port = serve(|_| cookiebot_page(false, true)).await;
    let r = renderer(&ws);
    let (res, _) = render(&r, &format!("http://127.0.0.1:{port}/"), true).await;
    assert_eq!(res.cookie_consent, Some(CookieConsent::Rejected));
    assert!(
        res.html.contains("<title>declined</title>"),
        "the reject button was not the one clicked: {}",
        res.html
    );
    assert!(!res.html.contains("BANNERTEXT"), "banner still in the page");
}

/// The CMP is there from the start but its dialog shows a second after `load`,
/// and its reject takes the rule's own ~1.5 s. A fixed wait counted from `load`
/// ends first; the wait has to follow the CMP's progress instead.
#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn a_banner_that_shows_late_is_still_rejected() {
    let Some(ws) = ws_url() else { return };
    let port = serve(|_| late_banner_page(1_000)).await;
    let r = renderer(&ws);
    let (res, took) = render(&r, &format!("http://127.0.0.1:{port}/"), true).await;
    eprintln!("late banner render took {took:?}");
    assert_eq!(res.cookie_consent, Some(CookieConsent::Rejected));
    assert!(
        res.html.contains("<title>declined</title>"),
        "the reject did not land: {}",
        res.html
    );
    // The banner copy also sits in the fixture's script, so look for the node.
    assert!(
        !res.html.contains("<div id=\"CybotCookiebotDialog\""),
        "banner still in the page"
    );
}

/// Each flagged render starts from a clean browser state, and leaves none
/// behind: the reject stored by one request must not hide the banner from the
/// next caller, and a choice the default path stored (its accept clicker) must
/// not hide the banner from a later flagged request either.
#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn a_stored_choice_never_crosses_requests() {
    let Some(ws) = ws_url() else { return };
    let key = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let port = serve(move |_| stored_choice_page(key)).await;
    let url = format!("http://127.0.0.1:{port}/");
    let r = renderer(&ws);

    let (first, _) = render(&r, &url, true).await;
    assert_eq!(first.cookie_consent, Some(CookieConsent::Rejected));

    let (plain, _) = render(&r, &url, false).await;
    assert!(
        plain.html.contains("<title>accepted</title>"),
        "the flagged reject leaked into the next request: {}",
        plain.html
    );

    let (again, _) = render(&r, &url, true).await;
    assert_eq!(
        again.cookie_consent,
        Some(CookieConsent::Rejected),
        "a stored choice from an earlier request hid the banner"
    );
    assert!(
        again.html.contains("<title>declined</title>"),
        "{}",
        again.html
    );
}

/// The page applies the reject by reloading itself: the second document shows
/// no dialog. The dialog is shaped like one whose reject takes well under the
/// cap, so the reload lands inside it.
#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn a_reject_that_reloads_the_page_returns_the_page_after_the_reload() {
    let Some(ws) = ws_url() else { return };
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let port = serve(move |uri| {
        if uri.path() == "/index.html" {
            h.fetch_add(1, Ordering::SeqCst);
        }
        r#"<html><head><title>start</title></head><body><main><h1>Article</h1>
<p>An article body long enough to count as a page, then the dialog below it.</p>
<p id="marker"></p></main>
<div id="dlg" style="position:fixed;bottom:0;left:0;width:100%;height:120px;background:#eee">
<p>BANNERTEXT we use cookies to follow you around</p>
<button class="sp_choice_type_11" style="width:100px;height:40px">Accept</button>
<button class="sp_choice_type_13" style="width:100px;height:40px">Reject</button>
</div>
<script>
  if (localStorage.getItem('crw_declined') === '1') {
    document.getElementById('dlg').innerHTML = '<div class="sp_choice_type_9"></div>';
    document.getElementById('marker').textContent = 'SECOND-DOC';
  }
  document.querySelector('.sp_choice_type_13').addEventListener('click', function () {
    localStorage.setItem('crw_declined', '1');
    setTimeout(function () { location.reload(); }, 50);
  });
</script></body></html>"#
            .to_string()
    })
    .await;
    let r = renderer(&ws);
    let (res, _) = render(
        &r,
        &format!("http://127.0.0.1:{port}/index.html?message_id=1"),
        true,
    )
    .await;
    assert_eq!(res.cookie_consent, Some(CookieConsent::Rejected));
    assert_eq!(hits.load(Ordering::SeqCst), 2, "one load and one reload");
    assert!(
        res.html.contains("SECOND-DOC"),
        "the html is not the post-reload document: {}",
        res.html
    );
    assert!(!res.html.contains("BANNERTEXT"));
}

/// The dialog lives in a cross-SITE frame (top on 127.0.0.1, frame on
/// localhost), which Chrome renders out of process. The consent script reaches
/// it only through the child-attach path of the interception pump.
#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn a_dialog_in_a_cross_site_frame_is_rejected() {
    let Some(ws) = ws_url() else { return };
    let rejects = Arc::new(AtomicUsize::new(0));
    let accepts = Arc::new(AtomicUsize::new(0));
    let (rj, ac) = (rejects.clone(), accepts.clone());
    let frame_port = serve(move |uri| {
        match uri.path() {
            "/reject" => {
                rj.fetch_add(1, Ordering::SeqCst);
                return String::new();
            }
            "/accept" => {
                ac.fetch_add(1, Ordering::SeqCst);
                return String::new();
            }
            _ => {}
        }
        r#"<html><body style="margin:0">
<div style="width:300px;height:200px">
<button class="sp_choice_type_11" style="width:100px;height:40px"
  onclick="fetch('/accept')">Accept</button>
<button class="sp_choice_type_13" style="width:100px;height:40px"
  onclick="fetch('/reject')">Reject</button>
</div></body></html>"#
            .to_string()
    })
    .await;
    let top_port = serve(move |_| {
        format!(
            r#"<html><head><title>top</title></head><body><main><h1>Article</h1>
<p>An article body long enough to count as a page, with a consent dialog frame below it.</p>
</main>
<iframe src="http://localhost:{frame_port}/index.html?message_id=1" width="320" height="220"></iframe>
</body></html>"#
        )
    })
    .await;
    // The playwright tier is the same CDP renderer built without the
    // interception options; the frame must get the script there too.
    for (tier, r) in [
        ("chrome", renderer(&ws)),
        ("playwright", playwright_renderer(&ws)),
    ] {
        let before = consent::CHILD_INJECTIONS.load(Ordering::SeqCst);
        let rejected_before = rejects.load(Ordering::SeqCst);
        let (res, _) = render(&r, &format!("http://127.0.0.1:{top_port}/"), true).await;
        assert!(
            consent::CHILD_INJECTIONS.load(Ordering::SeqCst) > before,
            "{tier}: the frame never received the consent script"
        );
        assert_eq!(
            rejects.load(Ordering::SeqCst),
            rejected_before + 1,
            "{tier}: reject not clicked"
        );
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            0,
            "{tier}: accept was clicked"
        );
        assert_eq!(res.cookie_consent, Some(CookieConsent::Rejected), "{tier}");
    }
}

#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn a_page_with_no_banner_ends_the_step_at_the_detection_window() {
    let Some(ws) = ws_url() else { return };
    let port = serve(|_| {
        "<html><head><title>plain</title></head><body><main><h1>Plain</h1>\
         <p>A page without any consent dialog but with enough words to be a real page.</p>\
         </main></body></html>"
            .to_string()
    })
    .await;
    let url = format!("http://127.0.0.1:{port}/");
    let (res, _) = render(&renderer(&ws), &url, true).await;
    assert_eq!(res.cookie_consent, Some(CookieConsent::NotFound));

    // The step itself, timed alone: nothing ever matches, so it ends when the
    // detection window does, not at the hard cap.
    let mut took = Vec::new();
    for _ in 0..3 {
        let (conn, sid, target) = open_with_consent_script(&ws, &url).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let started = Instant::now();
        let mut seen = ConsentSeen::default();
        consent::await_outcome(&conn, &sid, &mut seen, consent::CAP).await;
        took.push(started.elapsed());
        assert_eq!(seen.outcome(), CookieConsent::NotFound);
        close_target(&conn, &target).await;
    }
    eprintln!("consent step on a page with no banner: {took:?}");
    took.sort();
    assert!(
        took[1] <= consent::DETECT_WINDOW + Duration::from_millis(150),
        "median step {:?}",
        took[1]
    );
}

/// A dialog with no reject choice at all: the wait ends at its cap with the
/// banner still up. That is `failed`, and the accept button stays untouched.
#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn a_banner_with_no_reject_choice_is_failed_and_never_accepted() {
    let Some(ws) = ws_url() else { return };
    let port = serve(|_| {
        r#"<html><head><title>start</title></head><body><main><h1>Article</h1>
<p>An article body long enough to count as a page, then the dialog below it.</p></main>
<div style="position:fixed;bottom:0;left:0;width:100%;height:120px;background:#eee">
<p>BANNERTEXT we use cookies to follow you around</p>
<button class="sp_choice_type_11" style="width:100px;height:40px"
  onclick="document.title='accepted'">Accept</button>
</div></body></html>"#
            .to_string()
    })
    .await;
    let r = renderer(&ws);
    let (res, _) = render(
        &r,
        &format!("http://127.0.0.1:{port}/index.html?message_id=1"),
        true,
    )
    .await;
    assert_eq!(res.cookie_consent, Some(CookieConsent::Failed));
    assert!(
        res.html.contains("<title>start</title>") && res.html.contains("BANNERTEXT"),
        "the accept button was clicked or the banner is gone: {}",
        res.html
    );
}

/// The rules match the page (the CMP object exists) but nothing is on screen.
#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn a_matching_cmp_with_no_popup_is_not_found() {
    let Some(ws) = ws_url() else { return };
    let port = serve(|_| cookiebot_page(false, false)).await;
    let r = renderer(&ws);
    let (res, _) = render(&r, &format!("http://127.0.0.1:{port}/"), true).await;
    assert_eq!(res.cookie_consent, Some(CookieConsent::NotFound));
    assert!(
        !res.warnings.iter().any(|w| w.contains("cookie banner")),
        "{:?}",
        res.warnings
    );
}

/// Open `url` in a new tab of the test Chrome with the consent script
/// injected, outside the renderer, so a test can time the consent step alone.
/// Returns the connection, the page session and the target to close.
async fn open_with_consent_script(ws: &str, url: &str) -> (CdpConnection, String, String) {
    let http = ws.replacen("ws://", "http://", 1);
    let version: serde_json::Value = reqwest::get(format!("{http}/json/version"))
        .await
        .expect("json/version")
        .json()
        .await
        .expect("json");
    let browser_ws = version["webSocketDebuggerUrl"].as_str().expect("ws url");
    let conn = CdpConnection::connect(browser_ws, Duration::from_secs(5))
        .await
        .expect("connect");
    let call = |m: &'static str, p: serde_json::Value, s: Option<String>| {
        let conn = &conn;
        async move {
            conn.send_recv(m, p, s.as_deref(), Duration::from_secs(10))
                .await
                .expect(m)
        }
    };
    let created = call("Target.createTarget", json!({"url": "about:blank"}), None).await;
    let target = created["targetId"].as_str().unwrap().to_string();
    let attached = call(
        "Target.attachToTarget",
        json!({"targetId": target, "flatten": true}),
        None,
    )
    .await;
    let sid = attached["sessionId"].as_str().unwrap().to_string();
    call("Page.enable", json!({}), Some(sid.clone())).await;
    call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({"source": consent::script()}),
        Some(sid.clone()),
    )
    .await;
    call("Page.navigate", json!({"url": url}), Some(sid.clone())).await;
    (conn, sid, target)
}

async fn close_target(conn: &CdpConnection, target: &str) {
    let _ = conn
        .send_recv(
            "Target.closeTarget",
            json!({"targetId": target}),
            None,
            Duration::from_secs(2),
        )
        .await;
}

const SPIN: &str = "<html><head><title>spin</title></head><body><p>spinning</p><script>\
    window.addEventListener('load',function(){setTimeout(function(){while(true){}},0)});\
    </script></body></html>";

/// A page that blocks its main thread after load must cost the consent step at
/// most its cap: the Rust timeout, not the page, ends the wait.
#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn a_page_that_spins_costs_the_consent_step_at_most_its_cap() {
    let Some(ws) = ws_url() else { return };
    let port = serve(|_| SPIN.to_string()).await;
    let url = format!("http://127.0.0.1:{port}/");

    let (conn, sid, target) = open_with_consent_script(&ws, &url).await;
    tokio::time::sleep(Duration::from_millis(600)).await;

    let started = Instant::now();
    let mut seen = ConsentSeen::default();
    tokio::time::timeout(
        consent::CAP + Duration::from_secs(3),
        consent::await_outcome(&conn, &sid, &mut seen, consent::CAP),
    )
    .await
    .expect("the consent wait must end by itself on a page that never answers");
    let took = started.elapsed();
    assert!(
        took <= consent::CAP + Duration::from_millis(100),
        "the wait took {took:?}"
    );
    close_target(&conn, &target).await;

    // And the render itself still ends through its own budget, flag on.
    let r = renderer(&ws).with_nav_budget(3_000);
    let started = Instant::now();
    let headers = HashMap::new();
    let fut = r.fetch(&url, &headers, None, Deadline::from_request_ms(10_000));
    let _ = tokio::time::timeout(
        Duration::from_secs(25),
        crw_renderer::REQUEST_DISMISS_COOKIES.scope(true, fut),
    )
    .await
    .expect("a spinning page must not hang the render");
    eprintln!("spinning render ended after {:?}", started.elapsed());
}

/// Without the flag the page is handled as it always was: the accept clicker
/// runs, and the result carries no consent outcome.
#[tokio::test]
#[ignore = "needs a real Chrome, see the module docs"]
async fn without_the_flag_the_old_accept_clicker_still_runs() {
    let Some(ws) = ws_url() else { return };
    let port = serve(|_| cookiebot_page(false, true)).await;
    let r = renderer(&ws);
    let (res, _) = render(&r, &format!("http://127.0.0.1:{port}/"), false).await;
    assert_eq!(res.cookie_consent, None);
    assert!(
        res.html.contains("<title>accepted</title>"),
        "default path changed: {}",
        res.html
    );
}
