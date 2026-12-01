//! Browser sign-in for `crw setup`: OAuth 2.1 authorization code + PKCE with a
//! loopback redirect (RFC 8252), against the same authorization server the
//! managed MCP endpoint uses. The CLI registers itself (RFC 7591), opens the
//! consent page, catches the redirect on `127.0.0.1:<port>`, and trades the
//! code for an access token. That token works on the REST API exactly like an
//! API key and shows up under Dashboard > Connections, where it can be revoked.

use crate::commands::setup::ui::{self, SetupError};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// Authorization server origin (the app, not the API host).
pub(crate) const AUTH_ORIGIN: &str = "https://fastcrw.com";
const CLIENT_NAME: &str = "crw CLI";
const SCOPE: &str = "mcp:tools";
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST_BYTES: usize = 8 * 1024;

/// What one request to the loopback listener means for the flow.
#[derive(Debug, PartialEq, Eq)]
enum Callback {
    /// Not ours (wrong path, wrong or missing state, junk): answer 400, keep waiting.
    Ignore,
    /// The authorization server sent a code for our state.
    Code(String),
    /// The authorization server sent an error for our state (e.g. access_denied).
    Denied(String),
}

/// PKCE S256 challenge for a verifier (RFC 7636 §4.2).
fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// `n` CSPRNG bytes, base64url without padding.
fn random_token<const N: usize>() -> String {
    let bytes: [u8; N] = rand::rng().random();
    URL_SAFE_NO_PAD.encode(bytes)
}

fn authorize_url(
    origin: &str,
    client_id: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
) -> String {
    let mut url = url::Url::parse(&format!("{origin}/api/oauth/authorize"))
        .expect("static authorize URL parses");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("scope", SCOPE);
    url.into()
}

/// Classify the raw bytes of one HTTP request. Only the request line is read.
fn parse_callback(request: &[u8], expected_state: &str) -> Callback {
    let text = String::from_utf8_lossy(request);
    let Some(line) = text.lines().next() else {
        return Callback::Ignore;
    };
    let mut parts = line.split_whitespace();
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return Callback::Ignore;
    };
    let Ok(url) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
        return Callback::Ignore;
    };
    if url.path() != "/callback" {
        return Callback::Ignore;
    }
    let get = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    };
    if get("state").as_deref() != Some(expected_state) {
        return Callback::Ignore;
    }
    if let Some(error) = get("error") {
        let description = get("error_description").unwrap_or(error);
        return Callback::Denied(printable(description.trim_end_matches('.')));
    }
    match get("code") {
        Some(code) if !code.is_empty() => Callback::Code(code),
        _ => Callback::Ignore,
    }
}

/// Drop control characters from server-supplied text before it reaches the
/// terminal, so it cannot carry ANSI or OSC escape sequences.
fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn html_page(status: &str, title: &str, body: &str) -> String {
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{t}</title>\
         <body style=\"font-family:system-ui;max-width:32rem;margin:4rem auto;padding:0 1rem\">\
         <h1 style=\"font-size:1.25rem\">{t}</h1><p>{b}</p></body>",
        t = html_escape(title),
        b = html_escape(body),
    );
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\n\
         connection: close\r\ncache-control: no-store\r\n\r\n{html}",
        html.len()
    )
}

#[derive(Deserialize)]
struct RegisterResponse {
    client_id: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

#[derive(Deserialize)]
struct OAuthError {
    error: Option<String>,
    error_description: Option<String>,
}

async fn oauth_error(resp: reqwest::Response, step: &str) -> SetupError {
    let status = resp.status();
    let detail = resp
        .json::<OAuthError>()
        .await
        .ok()
        .and_then(|e| e.error_description.or(e.error))
        .map(|d| printable(&d))
        .unwrap_or_else(|| format!("HTTP {status}"));
    SetupError::Other(format!(
        "{step} failed: {detail}. Retry `crw setup --browser`, or use `crw setup --api-key <key>`."
    ))
}

async fn register_client(
    http: &reqwest::Client,
    origin: &str,
    redirect_uri: &str,
) -> Result<String, SetupError> {
    let resp = http
        .post(format!("{origin}/api/oauth/register"))
        .json(&serde_json::json!({
            "client_name": CLIENT_NAME,
            "redirect_uris": [redirect_uri],
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
        }))
        .send()
        .await
        .map_err(|e| SetupError::Other(format!("Could not reach {origin} ({e})")))?;
    if !resp.status().is_success() {
        return Err(oauth_error(resp, "Registering the CLI").await);
    }
    let body: RegisterResponse = resp
        .json()
        .await
        .map_err(|e| SetupError::Other(format!("Unexpected registration reply ({e})")))?;
    Ok(body.client_id)
}

/// Everything the callback handler needs to finish the exchange.
struct Exchange {
    http: reqwest::Client,
    origin: String,
    client_id: String,
    redirect_uri: String,
    verifier: String,
    state: String,
}

impl Exchange {
    async fn token(&self, code: &str) -> Result<String, SetupError> {
        // reqwest's `form` feature is off in this workspace; encode by hand.
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("client_id", &self.client_id)
            .append_pair("code_verifier", &self.verifier)
            .finish();
        let resp = self
            .http
            .post(format!("{}/api/oauth/token", self.origin))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| SetupError::Other(format!("Could not reach {} ({e})", self.origin)))?;
        if !resp.status().is_success() {
            return Err(oauth_error(resp, "Signing in").await);
        }
        let body: TokenResponse = resp
            .json()
            .await
            .map_err(|e| SetupError::Other(format!("Unexpected token reply ({e})")))?;
        Ok(body.access_token)
    }
}

/// Read at most `MAX_REQUEST_BYTES` of the request head, bounded by `READ_TIMEOUT`.
async fn read_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(1024);
    let read = async {
        let mut chunk = [0u8; 1024];
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_REQUEST_BYTES {
                break;
            }
        }
        Some(())
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok()??;
    Some(buf)
}

async fn handle_connection(
    mut stream: TcpStream,
    exchange: Arc<Exchange>,
    done: Arc<AtomicBool>,
    tx: mpsc::Sender<Result<String, SetupError>>,
) {
    let outcome = match read_head(&mut stream).await {
        Some(head) => parse_callback(&head, &exchange.state),
        None => Callback::Ignore,
    };
    let (page, result) = match outcome {
        Callback::Ignore => (
            html_page(
                "400 Bad Request",
                "Not a sign-in reply",
                "Nothing to do here.",
            ),
            None,
        ),
        _ if done.swap(true, Ordering::SeqCst) => (
            html_page(
                "409 Conflict",
                "Already handled",
                "This sign-in already finished. Check your terminal.",
            ),
            None,
        ),
        Callback::Denied(reason) => (
            html_page(
                "200 OK",
                "Sign-in cancelled",
                &format!("{reason}. You can close this tab."),
            ),
            Some(Err(SetupError::Other(format!(
                "Sign-in was cancelled in the browser ({reason}). Run `crw setup --browser` to try again, or use `crw setup --api-key <key>`."
            )))),
        ),
        Callback::Code(code) => match exchange.token(&code).await {
            Ok(token) => (
                html_page(
                    "200 OK",
                    "Signed in to fastCRW",
                    "You can close this tab and go back to your terminal.",
                ),
                Some(Ok(token)),
            ),
            Err(e) => (
                html_page(
                    "200 OK",
                    "Sign-in failed",
                    &format!("{e} Check your terminal."),
                ),
                Some(Err(e)),
            ),
        },
    };
    let _ = stream.write_all(page.as_bytes()).await;
    let _ = stream.shutdown().await;
    if let Some(result) = result {
        let _ = tx.send(result).await;
    }
}

/// Accept connections until one carries a state-matched code or error.
async fn wait_for_callback(
    listener: TcpListener,
    exchange: Arc<Exchange>,
    timeout: Duration,
) -> Result<String, SetupError> {
    let (tx, mut rx) = mpsc::channel(1);
    let done = Arc::new(AtomicBool::new(false));
    let accept = async {
        loop {
            tokio::select! {
                conn = listener.accept() => {
                    if let Ok((stream, _)) = conn {
                        tokio::spawn(handle_connection(
                            stream,
                            exchange.clone(),
                            done.clone(),
                            tx.clone(),
                        ));
                    }
                }
                result = rx.recv() => {
                    return result.unwrap_or_else(|| {
                        Err(SetupError::Other("Sign-in listener stopped.".to_string()))
                    });
                }
            }
        }
    };
    match tokio::time::timeout(timeout, accept).await {
        Ok(result) => result,
        // The approval landed just before the deadline and the token exchange
        // is still running: wait for it instead of dropping a minted token.
        Err(_) if done.load(Ordering::SeqCst) => rx
            .recv()
            .await
            .unwrap_or_else(|| Err(SetupError::Other("Sign-in listener stopped.".to_string()))),
        Err(_) => Err(SetupError::Other(
            "No sign-in after 5 minutes. Run `crw setup --browser` again.".to_string(),
        )),
    }
}

/// True when a browser opened here would not be on the user's screen.
pub(crate) fn no_local_browser() -> bool {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    set("SSH_CONNECTION")
        || (cfg!(target_os = "linux") && !set("DISPLAY") && !set("WAYLAND_DISPLAY"))
}

async fn sign_in_at(origin: &str, open: fn(&str)) -> Result<String, SetupError> {
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
        SetupError::Other(format!(
            "Could not open a local port for the sign-in reply ({e}). Use `crw setup --api-key <key>`."
        ))
    })?;
    let port = listener
        .local_addr()
        .map_err(|e| SetupError::Other(e.to_string()))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| SetupError::Other(e.to_string()))?;

    let client_id = register_client(&http, origin, &redirect_uri).await?;
    let verifier = random_token::<32>();
    let state = random_token::<16>();
    let url = authorize_url(
        origin,
        &client_id,
        &redirect_uri,
        &pkce_challenge(&verifier),
        &state,
    );

    ui::print_info("Sign in to fastCRW in your browser:");
    println!();
    println!("    {url}");
    println!();
    ui::print_detail(&format!(
        "The page should say an app on this computer (127.0.0.1:{port}) is asking."
    ));
    if no_local_browser() {
        ui::print_warning(
            "No local browser detected. On a remote machine run `crw setup --api-key <key>` instead.",
        );
    } else {
        open(&url);
    }
    ui::print_detail("Waiting for sign-in (Ctrl+C to cancel)...");

    let exchange = Arc::new(Exchange {
        http,
        origin: origin.to_string(),
        client_id,
        redirect_uri,
        verifier,
        state,
    });
    wait_for_callback(listener, exchange, SIGN_IN_TIMEOUT).await
}

/// Run the browser sign-in and return the access token.
pub async fn sign_in(open: fn(&str)) -> Result<String, SetupError> {
    sign_in_at(AUTH_ORIGIN, open).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 7636 Appendix B test vector.
    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_are_fresh_and_pkce_sized() {
        let a = random_token::<32>();
        assert_eq!(a.len(), 43, "RFC 7636 verifier is 43..128 chars");
        assert_ne!(a, random_token::<32>());
    }

    #[test]
    fn authorize_url_carries_every_parameter_encoded() {
        let u = authorize_url(
            "https://fastcrw.com",
            "cid",
            "http://127.0.0.1:5555/callback",
            "chal",
            "st&te",
        );
        let parsed = url::Url::parse(&u).unwrap();
        assert_eq!(parsed.path(), "/api/oauth/authorize");
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["client_id"], "cid");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:5555/callback");
        assert_eq!(q["code_challenge"], "chal");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["state"], "st&te");
        assert_eq!(q["scope"], "mcp:tools");
        assert!(!q.contains_key("resource"), "server picks its own resource");
    }

    #[test]
    fn callback_with_matching_state_returns_code() {
        let req = b"GET /callback?code=abc&state=s1 HTTP/1.1\r\nHost: x\r\n\r\n";
        assert_eq!(parse_callback(req, "s1"), Callback::Code("abc".into()));
    }

    #[test]
    fn denied_with_matching_state_ends_the_flow() {
        let req = b"GET /callback?error=access_denied&error_description=The%20user%20denied&state=s1 HTTP/1.1\r\n\r\n";
        assert_eq!(
            parse_callback(req, "s1"),
            Callback::Denied("The user denied".into())
        );
    }

    #[test]
    fn foreign_requests_are_ignored() {
        for req in [
            &b"GET /callback?code=abc&state=WRONG HTTP/1.1\r\n\r\n"[..],
            b"GET /callback?code=abc HTTP/1.1\r\n\r\n",
            b"GET /callback?error=access_denied&state=WRONG HTTP/1.1\r\n\r\n",
            b"GET /favicon.ico HTTP/1.1\r\n\r\n",
            b"POST /callback?code=abc&state=s1 HTTP/1.1\r\n\r\n",
            b"GET /callback?state=s1&code= HTTP/1.1\r\n\r\n",
            b"\x00\x01garbage",
            b"",
        ] {
            assert_eq!(parse_callback(req, "s1"), Callback::Ignore, "{req:?}");
        }
    }

    #[test]
    fn denial_text_is_stripped_of_control_characters() {
        let req = b"GET /callback?error=x&error_description=bad%1B%5D0%3Bpwn%07.&state=s1 HTTP/1.1\r\n\r\n";
        assert_eq!(
            parse_callback(req, "s1"),
            Callback::Denied("bad]0;pwn".into())
        );
    }

    #[test]
    fn html_page_escapes_echoed_text() {
        let page = html_page("200 OK", "t", "<script>x</script>");
        assert!(page.contains("&lt;script&gt;"));
        assert!(!page.contains("<script>x"));
    }

    /// A tiny fake authorization server: `/api/oauth/token` answers a fixed
    /// token. Returns its origin.
    async fn fake_token_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = s.read(&mut buf).await;
                    let body = r#"{"access_token":"crw_mcp_test","token_type":"Bearer"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });
        origin
    }

    async fn get(port: u16, target: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out).await;
        out
    }

    #[tokio::test]
    async fn probes_and_idle_sockets_do_not_end_or_stall_the_flow() {
        let origin = fake_token_server().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let exchange = Arc::new(Exchange {
            http: reqwest::Client::new(),
            origin,
            client_id: "cid".into(),
            redirect_uri: format!("http://127.0.0.1:{port}/callback"),
            verifier: random_token::<32>(),
            state: "s1".into(),
        });
        let flow = tokio::spawn(wait_for_callback(
            listener,
            exchange,
            Duration::from_secs(10),
        ));

        // An idle socket that never sends anything (browser preconnect).
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        // A probe with a wrong state is refused without ending the flow.
        assert!(
            get(port, "/callback?code=x&state=evil")
                .await
                .starts_with("HTTP/1.1 400")
        );
        // The real redirect still completes.
        let page = get(port, "/callback?code=good&state=s1").await;
        assert!(page.contains("Signed in to fastCRW"), "{page}");

        let token = flow.await.unwrap().expect("token");
        assert_eq!(token, "crw_mcp_test");
    }

    #[tokio::test]
    async fn times_out_with_a_rerun_hint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let exchange = Arc::new(Exchange {
            http: reqwest::Client::new(),
            origin: "http://127.0.0.1:9".into(),
            client_id: "cid".into(),
            redirect_uri: "http://127.0.0.1:9/callback".into(),
            verifier: random_token::<32>(),
            state: "s1".into(),
        });
        let err = wait_for_callback(listener, exchange, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("crw setup --browser"));
    }
}
