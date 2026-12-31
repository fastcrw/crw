//! Destination check for everything a page we opened can request.
//!
//! `Fetch.enable` covers one CDP session, and a cross-site iframe, a worker and
//! a popup each get their own. Children of a page are auto-attached paused, so
//! the check is on before they run. Popups are not children of a page: the
//! browser session pauses every request, and the ones a popup of ours makes
//! are checked there until it has a session of its own. The same goes for a
//! service worker that runs on after its page is gone.
//!
//! A `SharedWorker` is not a child of any page, as in the renderer. A Lightpanda
//! run with `--block-private-networks` is covered at the network layer.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use crw_core::error::{CrwError, CrwResult};
use crw_renderer::cdp::{ChildAction, child_enable_failure_action};
use crw_renderer::cdp_conn::{CdpConnection, CdpEvent};
use dashmap::{DashMap, DashSet};
use serde_json::{Value, json};
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio::sync::{OnceCell, Semaphore};
use tokio::task::JoinHandle;

const CMD_TIMEOUT: Duration = Duration::from_secs(2);

/// Lookups running at once, for all connections together.
static LOOKUPS: Semaphore = Semaphore::const_new(32);

/// Guards the pages opened over one CDP connection. While it lives the browser
/// waits for its answers, so it must live as long as the connection does.
pub(crate) struct OutboundGuard {
    pub(crate) conn: Arc<CdpConnection>,
    owned: Arc<Owned>,
    watching: OnceCell<()>,
    pump: JoinHandle<()>,
}

#[derive(Default)]
struct Owned {
    /// CDP sessions whose paused requests are ours to answer.
    sessions: DashSet<String>,
    /// Page targets we opened.
    pages: DashSet<String>,
    /// Popups they opened, by target id. Entries of closed popups stay, they
    /// are tiny and a late request still needs them.
    popups: DashMap<String, PopupSession>,
    /// Script URLs of the service workers our pages started. The browser stops
    /// and restarts those on its own, each time as a new target.
    worker_scripts: DashSet<String>,
    /// Their targets.
    workers: DashSet<String>,
}

/// The session that checks a popup, `None` if it could not be opened. Empty
/// until that is known.
type PopupSession = Arc<OnceCell<Option<String>>>;

impl Owned {
    /// Note a target if it is ours. Returns the id of a popup.
    fn note_target(&self, info: &Value) -> Option<String> {
        let target_id = info["targetId"].as_str()?;
        if info["type"] == "service_worker" {
            if self.worker_scripts.contains(info["url"].as_str()?) {
                self.workers.insert(target_id.to_string());
            }
            return None;
        }
        let opener = info["openerId"].as_str()?;
        if !self.pages.contains(opener) && !self.popups.contains_key(opener) {
            return None;
        }
        self.popups.entry(target_id.to_string()).or_default();
        Some(target_id.to_string())
    }

    fn popups(&self, wanted: impl Fn(&str, &PopupSession) -> bool) -> Vec<String> {
        self.popups
            .iter()
            .filter(|popup| wanted(popup.key(), popup.value()))
            .map(|popup| popup.key().clone())
            .collect()
    }
}

impl Drop for OutboundGuard {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

impl OutboundGuard {
    /// Starts answering at once. Keep the guard before awaiting anything else.
    pub(crate) fn new(conn: Arc<CdpConnection>) -> Self {
        let owned = Arc::new(Owned::default());
        let pump = tokio::spawn(run_pump(conn.clone(), conn.subscribe(), owned.clone()));
        Self {
            conn,
            owned,
            watching: OnceCell::new(),
            pump,
        }
    }

    /// Call before opening a page: Lightpanda refuses the browser-wide part only
    /// while it has none, and accepting it there would pause every request twice.
    /// Does nothing the second time.
    pub(crate) async fn watch(&self, timeout: Duration) {
        self.watching
            .get_or_init(|| async {
                if let Err(e) = watch_popups(&self.conn, timeout).await {
                    // Such a browser keeps the page guard only.
                    tracing::debug!(error = %e, "popups cannot be watched");
                }
            })
            .await;
    }

    /// Guard a page this connection just opened. Call before navigating it.
    pub(crate) async fn guard_page(
        &self,
        target_id: &str,
        session_id: &str,
        timeout: Duration,
    ) -> CrwResult<()> {
        self.owned.pages.insert(target_id.to_string());
        self.owned.sessions.insert(session_id.to_string());
        enable_fetch(&self.conn, session_id, timeout).await?;
        // Best effort: a browser without the command keeps the page-only guard.
        if let Err(e) = auto_attach_children(&self.conn, session_id, timeout).await {
            tracing::debug!(error = %e, "child targets cannot be auto-attached");
        }
        Ok(())
    }
}

/// Pause every request in the browser, and report its targets, so a popup is known
/// before it can load anything. Requests of other clients pass the pump too; it
/// continues them without a check.
async fn watch_popups(conn: &CdpConnection, timeout: Duration) -> CrwResult<()> {
    let every = json!({ "patterns": [{ "urlPattern": "*", "requestStage": "Request" }] });
    conn.send_recv("Fetch.enable", every, None, timeout).await?;
    let targets =
        json!({ "discover": true, "filter": [{ "type": "page" }, { "type": "service_worker" }] });
    conn.send_recv("Target.setDiscoverTargets", targets, None, timeout)
        .await?;
    Ok(())
}

async fn enable_fetch(conn: &CdpConnection, session: &str, timeout: Duration) -> CrwResult<Value> {
    conn.send_recv(
        "Fetch.enable",
        json!({ "patterns": [{ "urlPattern": "*", "requestStage": "Request" }] }),
        Some(session),
        timeout,
    )
    .await
}

/// Auto-attach does not cascade, so every session has to ask for its own
/// children.
async fn auto_attach_children(
    conn: &CdpConnection,
    session: &str,
    timeout: Duration,
) -> CrwResult<Value> {
    conn.send_recv(
        "Target.setAutoAttach",
        json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true }),
        Some(session),
        timeout,
    )
    .await
}

async fn resume(conn: &CdpConnection, session: &str) -> CrwResult<Value> {
    conn.send_recv(
        "Runtime.runIfWaitingForDebugger",
        json!({}),
        Some(session),
        CMD_TIMEOUT,
    )
    .await
}

async fn close(conn: &CdpConnection, target_id: &str) {
    let _ = conn
        .send_recv(
            "Target.closeTarget",
            json!({ "targetId": target_id }),
            None,
            CMD_TIMEOUT,
        )
        .await;
}

/// Never awaits a CDP reply itself: a loop that stops reading drops events, and
/// a dropped one leaves a request or a child target paused.
async fn run_pump(conn: Arc<CdpConnection>, mut events: Receiver<CdpEvent>, owned: Arc<Owned>) {
    // Popups that had their session before any event still to be read was sent.
    let mut settled = HashSet::new();
    // Set when events were lost: the targets have to be listed once more before
    // a request can be called someone else's.
    let mut relist: Option<Arc<OnceCell<()>>> = None;
    loop {
        let ready = owned.popups(|_, session| session.initialized());
        let listed = relist.as_ref().is_some_and(|list| list.initialized());
        if events.is_empty() {
            settled.extend(ready);
            if listed {
                relist = None;
            }
        }
        let ev = match events.recv().await {
            Ok(ev) => ev,
            Err(RecvError::Closed) => return,
            Err(RecvError::Lagged(dropped)) => {
                tracing::warn!(
                    dropped,
                    "CDP event backlog overflowed; a request or child target may stay paused"
                );
                relist = Some(Arc::default());
                continue;
            }
        };
        let ours = ev
            .session_id
            .as_ref()
            .is_some_and(|s| owned.sessions.contains(s));
        match ev.method.as_str() {
            "Target.attachedToTarget" if ours => on_child_attached(&conn, &owned, &ev.params),
            "Target.detachedFromTarget" => {
                if let Some(session) = ev.params["sessionId"].as_str() {
                    owned.sessions.remove(session);
                }
            }
            "Target.targetCreated" => {
                if let Some(popup) = owned.note_target(&ev.params["targetInfo"]) {
                    let (conn, owned) = (conn.clone(), owned.clone());
                    tokio::spawn(async move { popup_session(&conn, &owned, &popup).await });
                }
            }
            "Fetch.requestPaused" if ours || ev.session_id.is_none() => {
                let Some(request_id) = ev.params["requestId"].as_str().map(str::to_string) else {
                    continue;
                };
                let pending = owned.popups(|popup, _| !settled.contains(popup));
                let relist = relist.clone();
                let (conn, owned) = (conn.clone(), owned.clone());
                tokio::spawn(async move {
                    let source = if ours {
                        Source::Ours
                    } else {
                        source(&conn, &owned, &ev.params, pending, relist).await
                    };
                    let allowed = match source {
                        Source::Ours => {
                            outbound_allowed(ev.params["request"]["url"].as_str()).await
                        }
                        Source::ClosedPopup => false,
                        Source::Elsewhere => true,
                    };
                    let (method, params) = if allowed {
                        ("Fetch.continueRequest", json!({ "requestId": request_id }))
                    } else {
                        (
                            "Fetch.failRequest",
                            json!({ "requestId": request_id, "errorReason": "BlockedByClient" }),
                        )
                    };
                    let _ = conn
                        .send_recv(method, params, ev.session_id.as_deref(), CMD_TIMEOUT)
                        .await;
                });
            }
            _ => {}
        }
    }
}

/// Where a paused request comes from.
enum Source {
    /// A page, popup or worker of ours: check the destination.
    Ours,
    /// A popup we had to close.
    ClosedPopup,
    /// Another client, or a page of ours whose own session decides.
    Elsewhere,
}

/// The source of a request paused on the browser session. In doubt it is ours,
/// which only means the destination is checked. `pending` are the popups that may
/// have made it before they had a session.
async fn source(
    conn: &CdpConnection,
    owned: &Owned,
    request: &Value,
    mut pending: Vec<String>,
    relist: Option<Arc<OnceCell<()>>>,
) -> Source {
    let frame = request["frameId"].as_str().unwrap_or_default();
    if owned.pages.contains(frame) {
        return Source::Elsewhere;
    }
    if let Some(relist) = relist {
        let listed = relist.get_or_try_init(|| list_targets(conn, owned)).await;
        if listed.is_err() {
            return Source::Ours;
        }
        pending = owned.popups(|_, _| true);
    }
    if owned.workers.contains(frame) {
        return Source::Ours;
    }
    if owned.popups.contains_key(frame) {
        // What the document loads next is checked on the popup's session.
        return match popup_session(conn, owned, frame).await {
            Some(_) => Source::Ours,
            None => Source::ClosedPopup,
        };
    }
    for popup in pending {
        let Some(session) = popup_session(conn, owned, &popup).await else {
            return Source::Ours;
        };
        let tree = conn
            .send_recv("Page.getFrameTree", json!({}), Some(&session), CMD_TIMEOUT)
            .await;
        if tree.map_or(true, |tree| has_frame(&tree["frameTree"], frame)) {
            return Source::Ours;
        }
    }
    Source::Elsewhere
}

fn has_frame(tree: &Value, frame: &str) -> bool {
    tree["frame"]["id"] == frame
        || tree["childFrames"]
            .as_array()
            .is_some_and(|children| children.iter().any(|child| has_frame(child, frame)))
}

/// Find the targets whose report was lost.
async fn list_targets(conn: &CdpConnection, owned: &Owned) -> CrwResult<()> {
    let targets = conn
        .send_recv("Target.getTargets", json!({}), None, CMD_TIMEOUT)
        .await?;
    let infos = targets["targetInfos"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    // Again until nothing is new: a popup may be listed before its opener.
    loop {
        let known = owned.popups.len();
        for info in &infos {
            owned.note_target(info);
        }
        if owned.popups.len() == known {
            return Ok(());
        }
    }
}

/// Turn the check on for a popup, once; every caller waits for the outcome. A
/// popup that cannot be checked is closed.
async fn popup_session(conn: &CdpConnection, owned: &Owned, target_id: &str) -> Option<String> {
    let state = owned.popups.get(target_id)?.clone();
    state
        .get_or_init(|| async {
            let guarded = async {
                let session = attach_guarded(conn, owned, target_id).await?;
                auto_attach_children(conn, &session, CMD_TIMEOUT).await?;
                CrwResult::Ok(session)
            };
            match guarded.await {
                Ok(session) => Some(session),
                Err(e) => {
                    tracing::warn!(error = %e, "popup could not be guarded; closing it");
                    close(conn, target_id).await;
                    None
                }
            }
        })
        .await
        .clone()
}

/// Open a session of our own on a target, with the check on.
async fn attach_guarded(conn: &CdpConnection, owned: &Owned, target_id: &str) -> CrwResult<String> {
    let attached = conn
        .send_recv(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            None,
            CMD_TIMEOUT,
        )
        .await?;
    let session = attached["sessionId"]
        .as_str()
        .ok_or_else(|| CrwError::RendererError("CDP attach: no sessionId".into()))?
        .to_string();
    owned.sessions.insert(session.clone());
    enable_fetch(conn, &session, CMD_TIMEOUT).await?;
    Ok(session)
}

/// A child of one of our pages, paused until we resume it.
fn on_child_attached(conn: &Arc<CdpConnection>, owned: &Owned, attached: &Value) {
    let Some(session) = attached["sessionId"].as_str().map(str::to_string) else {
        return;
    };
    owned.sessions.insert(session.clone());
    let info = &attached["targetInfo"];
    let target_id = info["targetId"].as_str().unwrap_or_default().to_string();
    let target_type = info["type"].as_str().unwrap_or_default().to_string();
    if target_type == "service_worker"
        && let Some(script) = info["url"].as_str()
    {
        owned.worker_scripts.insert(script.to_string());
        owned.note_target(info);
    }
    let conn = conn.clone();
    tokio::spawn(async move {
        if let Err(e) = guard_child(&conn, &session, &target_type).await {
            // Running it would run an unchecked target, and leaving it paused
            // would stall the page.
            tracing::warn!(target_type, error = %e, "child target could not be guarded; closing it");
            close(&conn, &target_id).await;
        }
    });
}

/// Turn the check on for a paused child, then let it run.
async fn guard_child(conn: &CdpConnection, session: &str, target_type: &str) -> CrwResult<()> {
    match enable_fetch(conn, session, CMD_TIMEOUT).await {
        Ok(_) => {
            auto_attach_children(conn, session, CMD_TIMEOUT).await?;
        }
        // A dedicated worker has no Fetch domain; its requests pause on the
        // session of the frame that started it.
        Err(e)
            if child_enable_failure_action(target_type, &e.to_string()) == ChildAction::Resume => {}
        Err(e) => return Err(e),
    }
    resume(conn, session).await.map(|_| ())
}

/// The destination half of the `goto` check, for a URL the browser produced.
/// No length cap (signed ad and CDN URLs pass it), and schemes that never reach
/// a socket are fine.
async fn outbound_allowed(url: Option<&str>) -> bool {
    let Some(parsed) = url.and_then(|url| url::Url::parse(url).ok()) else {
        return false;
    };
    let _permit = LOOKUPS.acquire().await;
    match parsed.scheme() {
        "data" | "blob" | "about" => true,
        "http" | "https" => tokio::time::timeout(
            CMD_TIMEOUT,
            crw_core::url_safety::validate_safe_host_resolved(&parsed),
        )
        .await
        .is_ok_and(|verdict| verdict.is_ok()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use tokio::sync::{broadcast, mpsc};
    use tokio_tungstenite::tungstenite::Message;

    /// The report of a popup can be lost when events come faster than they are
    /// read. Its request must not pass as someone else's.
    #[tokio::test]
    async fn popup_whose_report_was_lost_is_still_checked() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (seen, mut commands) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let cmd: Value = serde_json::from_str(&text).unwrap();
                let reply = json!({ "id": cmd["id"], "result": {
                    "sessionId": "own",
                    "targetInfos": [{ "targetId": "POPUP", "type": "page", "openerId": "PAGE" }],
                }});
                let _ = seen.send(cmd);
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let conn = Arc::new(CdpConnection::connect(&url, CMD_TIMEOUT).await.unwrap());
        let owned = Arc::new(Owned::default());
        owned.pages.insert("PAGE".into());

        // Room for one event: the report is gone by the time the pump reads.
        let (events, receiver) = broadcast::channel(1);
        let event = |method: &str, params| CdpEvent {
            method: method.into(),
            params,
            session_id: None,
        };
        let report = json!({ "targetInfo": { "targetId": "POPUP", "openerId": "PAGE" } });
        events.send(event("Target.targetCreated", report)).unwrap();
        let request = json!({
            "requestId": "R", "frameId": "POPUP", "request": { "url": "http://10.0.0.1/" },
        });
        events.send(event("Fetch.requestPaused", request)).unwrap();
        let pump = tokio::spawn(run_pump(conn, receiver, owned));

        let answer = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let cmd = commands.recv().await.unwrap();
                if cmd["params"]["requestId"] == "R" {
                    return cmd["method"].clone();
                }
            }
        })
        .await
        .expect("the request was not answered");
        assert_eq!(answer, "Fetch.failRequest");
        pump.abort();
    }
}
