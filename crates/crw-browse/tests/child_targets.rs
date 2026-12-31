//! The destination check follows a page into its child targets.
//!
//! A mock CDP browser stands in for Chrome: it answers every command, lets a
//! test push events, and records what the client sent. The shapes (which
//! session reports which child, `openerId` on a popup, a worker without a Fetch
//! domain) are the ones Chrome 150 produces.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crw_browse::session::{BrowserSession, SessionRegistry};
use crw_renderer::cdp_conn::CdpConnection;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_tungstenite::tungstenite::Message;

const WAIT: Duration = Duration::from_secs(5);
const INTERNAL: &str = "http://10.0.0.1/";
const SCRIPT: &str = "https://1.1.1.1/worker.js";

struct Browser {
    events: UnboundedSender<Value>,
    commands: UnboundedReceiver<Value>,
    session: Arc<BrowserSession>,
    _registry: SessionRegistry,
}

/// `refuses(method, session)` picks the commands the browser does not implement;
/// the browser session is "".
async fn open_page(refuses: impl Fn(&str, &str) -> bool + Send + 'static) -> Browser {
    let mut browser = connect(refuses).await;
    browser.session.ensure_attached(WAIT).await.expect("attach");
    while browser.commands.try_recv().is_ok() {}
    browser
}

async fn connect(refuses: impl Fn(&str, &str) -> bool + Send + 'static) -> Browser {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (events, mut pushed) = unbounded_channel::<Value>();
    let (seen, commands) = unbounded_channel::<Value>();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
        loop {
            let out = tokio::select! {
                Some(event) = pushed.recv() => event,
                msg = ws.next() => {
                    let Some(Ok(Message::Text(text))) = msg else { return };
                    let cmd: Value = serde_json::from_str(&text).unwrap();
                    let method = cmd["method"].as_str().unwrap();
                    let session = cmd["sessionId"].as_str().unwrap_or_default();
                    let reply = if refuses(method, session) {
                        json!({ "id": cmd["id"], "error": { "code": -32601, "message": "wasn't found" } })
                    } else {
                        let target = cmd["params"]["targetId"].as_str().unwrap_or_default();
                        let result = match method {
                            "Target.createTarget" => json!({ "targetId": "PAGE" }),
                            "Target.attachToTarget" if target == "PAGE" => {
                                json!({ "sessionId": "page" })
                            }
                            "Target.attachToTarget" => {
                                json!({ "sessionId": format!("own-{target}") })
                            }
                            "Page.getFrameTree" => json!({ "frameTree": {
                                "frame": { "id": "popup" },
                                "childFrames": [{ "frame": { "id": "inner" } }],
                            }}),
                            _ => json!({}),
                        };
                        json!({ "id": cmd["id"], "result": result })
                    };
                    let _ = seen.send(cmd);
                    reply
                }
            };
            if ws
                .send(Message::Text(out.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }
    });

    let conn = CdpConnection::connect(&url, WAIT).await.expect("connect");
    let registry = SessionRegistry::new();
    let session = registry.insert(Arc::new(conn)).expect("insert");
    Browser {
        events,
        commands,
        session,
        _registry: registry,
    }
}

impl Browser {
    /// Report a new, paused child of the target behind the session `parent`.
    fn attach(&self, parent: &str, session: &str, kind: &str) {
        self.events
            .send(json!({
                "method": "Target.attachedToTarget",
                "sessionId": parent,
                "params": {
                    "sessionId": session,
                    "waitingForDebugger": true,
                    "targetInfo": { "targetId": format!("T-{session}"), "type": kind, "url": SCRIPT },
                },
            }))
            .unwrap();
    }

    fn open_popup(&self, target: &str, opener: Option<&str>) {
        let mut info = json!({ "targetId": target, "type": "page", "url": "" });
        if let Some(opener) = opener {
            info["openerId"] = json!(opener);
        }
        self.events
            .send(json!({ "method": "Target.targetCreated", "params": { "targetInfo": info } }))
            .unwrap();
    }

    /// Pause a request on `session`, or on the browser session for `None`.
    fn pause(&self, session: Option<&str>, frame: &str, url: &str) {
        let mut event = json!({
            "method": "Fetch.requestPaused",
            "params": { "requestId": "R", "frameId": frame, "request": { "url": url } },
        });
        if let Some(session) = session {
            event["sessionId"] = json!(session);
        }
        self.events.send(event).unwrap();
    }

    /// The next `n` commands as "method session", in the order they were sent.
    async fn sent(&mut self, n: usize) -> Vec<String> {
        let mut out = Vec::new();
        for _ in 0..n {
            let cmd = tokio::time::timeout(WAIT, self.commands.recv())
                .await
                .unwrap_or_else(|_| panic!("no further command after {out:?}"))
                .expect("mock browser gone");
            let on = cmd["sessionId"]
                .as_str()
                .or(cmd["params"]["targetId"].as_str())
                .or(cmd["params"]["sessionId"].as_str())
                .unwrap_or("browser");
            out.push(format!("{} {on}", cmd["method"].as_str().unwrap()));
        }
        out
    }

    async fn assert_guarded(&mut self, session: &str) {
        assert_eq!(
            self.sent(3).await,
            [
                format!("Fetch.enable {session}"),
                format!("Target.setAutoAttach {session}"),
                format!("Runtime.runIfWaitingForDebugger {session}"),
            ],
            "the check must be on before the target runs"
        );
        self.pause(Some(session), "F", INTERNAL);
        assert_eq!(
            self.sent(1).await,
            [format!("Fetch.failRequest {session}")],
            "an internal address must be refused"
        );
    }
}

#[tokio::test]
async fn iframe_and_nested_iframe_are_guarded() {
    let mut browser = open_page(|_, _| false).await;
    browser.attach("page", "frame", "iframe");
    browser.assert_guarded("frame").await;
    browser.attach("frame", "nested", "iframe");
    browser.assert_guarded("nested").await;

    // A public address still loads. A literal, so the test needs no DNS.
    browser.pause(Some("nested"), "F", "https://1.1.1.1/ad.js");
    assert_eq!(browser.sent(1).await, ["Fetch.continueRequest nested"]);
}

/// The document request arrives together with the popup, so it has to wait for
/// the popup's own session: what the document loads next is checked there.
#[tokio::test]
async fn popup_and_its_own_popup_are_held_until_guarded() {
    let mut browser = open_page(|_, _| false).await;
    for (popup, opener) in [("first", "PAGE"), ("second", "first")] {
        browser.open_popup(popup, Some(opener));
        browser.pause(None, popup, "https://1.1.1.1/");
        assert_eq!(
            browser.sent(4).await,
            [
                format!("Target.attachToTarget {popup}"),
                format!("Fetch.enable own-{popup}"),
                format!("Target.setAutoAttach own-{popup}"),
                "Fetch.continueRequest browser".to_string(),
            ]
        );
        browser.pause(None, popup, INTERNAL);
        assert_eq!(browser.sent(1).await, ["Fetch.failRequest browser"]);
        let own = format!("own-{popup}");
        browser.pause(Some(&own), popup, INTERNAL);
        assert_eq!(browser.sent(1).await, [format!("Fetch.failRequest {own}")]);
    }
}

#[tokio::test]
async fn popup_that_cannot_be_guarded_is_closed() {
    let mut browser =
        open_page(|method, session| method == "Fetch.enable" && session.starts_with("own-")).await;
    browser.open_popup("popup", Some("PAGE"));
    browser.pause(None, "popup", "https://1.1.1.1/");
    assert_eq!(
        browser.sent(4).await,
        [
            "Target.attachToTarget popup",
            "Fetch.enable own-popup",
            "Target.closeTarget popup",
            "Fetch.failRequest browser",
        ]
    );
}

/// The browser may be shared: another client reaches its own internal hosts.
#[tokio::test]
async fn tabs_of_another_client_are_left_alone() {
    let mut browser = open_page(|_, _| false).await;
    for opener in [None, Some("SOMEONE-ELSE")] {
        browser.open_popup("foreign", opener);
        browser.pause(None, "foreign", INTERNAL);
        assert_eq!(browser.sent(1).await, ["Fetch.continueRequest browser"]);
    }
}

#[tokio::test]
async fn worker_without_fetch_domain_runs_and_other_types_close() {
    let mut browser =
        open_page(|method, session| method == "Fetch.enable" && session.starts_with("child")).await;
    browser.attach("page", "child-worker", "worker");
    assert_eq!(
        browser.sent(2).await,
        [
            "Fetch.enable child-worker",
            "Runtime.runIfWaitingForDebugger child-worker",
        ]
    );
    browser.attach("page", "child-frame", "iframe");
    assert_eq!(
        browser.sent(2).await,
        [
            "Fetch.enable child-frame",
            "Target.closeTarget T-child-frame"
        ]
    );
}

/// It runs on after the page and its session are gone, and the browser restarts
/// it as a new target.
#[tokio::test]
async fn service_worker_is_checked_after_its_page_is_gone_and_after_a_restart() {
    let mut browser = open_page(|_, _| false).await;
    browser.attach("page", "sw", "service_worker");
    assert_eq!(
        browser.sent(3).await,
        [
            "Fetch.enable sw",
            "Target.setAutoAttach sw",
            "Runtime.runIfWaitingForDebugger sw",
        ]
    );
    let created = |target: &str, url: &str| {
        json!({
            "method": "Target.targetCreated",
            "params": { "targetInfo": { "targetId": target, "type": "service_worker", "url": url } },
        })
    };
    browser
        .events
        .send(json!({
            "method": "Target.detachedFromTarget",
            "sessionId": "page",
            "params": { "sessionId": "sw" },
        }))
        .unwrap();
    browser
        .events
        .send(created("T-sw-restarted", SCRIPT))
        .unwrap();
    browser
        .events
        .send(created("foreign", "https://1.1.1.1/other.js"))
        .unwrap();
    for (frame, answer) in [
        ("T-sw", "Fetch.failRequest browser"),
        ("T-sw-restarted", "Fetch.failRequest browser"),
        ("foreign", "Fetch.continueRequest browser"),
    ] {
        browser.pause(None, frame, INTERNAL);
        assert_eq!(browser.sent(1).await, [answer], "{frame}");
    }
}

/// Once the browser waits for us, a failed attach must not leave it waiting: the
/// connection stays open, and with it every paused request in the browser.
#[tokio::test]
async fn requests_are_answered_after_a_failed_attach_and_a_retry_works() {
    let failed = AtomicBool::new(false);
    let mut browser = connect(move |method, _| {
        method == "Target.attachToTarget" && !failed.swap(true, Ordering::SeqCst)
    })
    .await;
    browser
        .session
        .ensure_attached(WAIT)
        .await
        .expect_err("the first attach is refused");
    while browser.commands.try_recv().is_ok() {}
    browser.pause(None, "foreign", "https://1.1.1.1/");
    assert_eq!(browser.sent(1).await, ["Fetch.continueRequest browser"]);

    browser.session.ensure_attached(WAIT).await.expect("retry");
    let mut sent = Vec::new();
    while let Ok(cmd) = browser.commands.try_recv() {
        sent.push((cmd["method"].clone(), cmd["sessionId"].clone()));
    }
    assert!(
        !sent.contains(&(json!("Fetch.enable"), Value::Null)),
        "the browser-wide part is switched on once"
    );
    browser.pause(Some("page"), "PAGE", INTERNAL);
    assert_eq!(browser.sent(1).await, ["Fetch.failRequest page"]);
}

/// A popup on a `blob:` URL, or an iframe written into one, loads things without
/// a document request, possibly before the popup has a session.
#[tokio::test]
async fn first_requests_of_a_popup_are_checked_whatever_their_frame() {
    let mut browser = open_page(|_, _| false).await;
    browser.open_popup("popup", Some("PAGE"));
    browser.pause(None, "inner", INTERNAL);
    browser.pause(None, "foreign", INTERNAL);
    let sent = browser.sent(7).await;
    assert_eq!(
        sent[..3],
        [
            "Target.attachToTarget popup",
            "Fetch.enable own-popup",
            "Target.setAutoAttach own-popup",
        ]
    );
    let answers = sent[3..].iter().filter(|cmd| cmd.ends_with(" browser"));
    let mut answers: Vec<_> = answers.map(String::as_str).collect();
    answers.sort_unstable();
    assert_eq!(
        answers,
        ["Fetch.continueRequest browser", "Fetch.failRequest browser"]
    );
}

/// Lightpanda refuses the browser-wide command, other builds may lack
/// auto-attach. The page itself stays guarded and the session still opens.
#[tokio::test]
async fn browser_without_child_support_keeps_the_page_guard() {
    let mut browser = open_page(|method, session| {
        method == "Target.setAutoAttach" || (method == "Fetch.enable" && session.is_empty())
    })
    .await;
    browser.pause(Some("page"), "PAGE", INTERNAL);
    assert_eq!(browser.sent(1).await, ["Fetch.failRequest page"]);
}
