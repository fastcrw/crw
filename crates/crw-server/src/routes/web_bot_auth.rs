//! `GET /.well-known/http-message-signatures-directory`: the public key behind
//! `webBotAuth`, as a signed JWKS (draft-ietf-webbotauth-httpsig-protocol-01
//! section 5.5 and appendix B.1).

use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use crw_core::error::CrwError;
use crw_core::web_bot_auth::DIRECTORY_MEDIA_TYPE;
use futures::StreamExt;
use serde_json::Value;

use crate::error::AppError;
use crate::routes::v2::error::V2Error;
use crate::state::AppState;

/// The routes that sign. Their handlers read `webBotAuth` and validate it.
const SIGNING_ROUTES: [&str; 6] = [
    "/v1/scrape",
    "/v1/batch/scrape",
    "/firecrawl/v1/scrape",
    "/firecrawl/v1/batch/scrape",
    "/firecrawl/v2/scrape",
    "/firecrawl/v2/batch/scrape",
];

/// The one place `webBotAuth` is checked in a request body, so no route can
/// run a fetch unsigned while the caller asked for a signature:
/// - outside [`SIGNING_ROUTES`], either spelling, top level or in
///   `scrapeOptions`, present and not `false`, is a 400;
/// - on a signing route the flag belongs at the top level (the handler reads
///   it there), so a nested one is a 400, and the Firecrawl v2 routes, which
///   read only `webBotAuth`, refuse `web_bot_auth`.
///
/// A body without either name is passed on byte for byte. Root `/v2` is a
/// frozen alias and ignores the flag, as before; `/mcp` refuses it per tool,
/// inside the JSON-RPC arguments this does not read.
pub async fn refuse_where_unsupported(req: Request, next: Next) -> Response {
    let path = req
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| req.uri().path().to_owned(), |u| u.path().to_owned());
    let is_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("json"));
    if !is_json || path.starts_with("/v2/") || path == "/mcp" {
        return next.run(req).await;
    }
    // The route's own body cap: a larger body goes on unread, and the
    // handler answers it 413 under that same cap.
    let limit = if path == "/firecrawl/v2/batch/scrape" {
        crate::routes::v2::batch::MAX_BATCH_BODY_BYTES
    } else if path.ends_with("/batch/scrape") {
        crate::routes::batch::MAX_BATCH_BODY_BYTES
    } else {
        crate::app::MAX_BODY_SIZE
    };
    let (parts, body) = req.into_parts();
    let mut stream = body.into_data_stream();
    let mut read = Vec::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                read.extend_from_slice(&bytes);
                if read.len() > limit {
                    let head = futures::stream::once(async { Ok(Bytes::from(read)) });
                    let body = Body::from_stream(head.chain(stream));
                    return next.run(Request::from_parts(parts, body)).await;
                }
            }
            Err(e) => {
                let body =
                    Body::from_stream(futures::stream::iter([Ok(Bytes::from(read)), Err(e)]));
                return next.run(Request::from_parts(parts, body)).await;
            }
        }
    }
    if let Some(reason) = refusal(&path, &read) {
        let refused = CrwError::InvalidRequest(reason);
        return if path.starts_with("/firecrawl/v2/") {
            V2Error::from(refused).into_response()
        } else {
            AppError(refused).into_response()
        };
    }
    next.run(Request::from_parts(parts, Body::from(read))).await
}

const NAMES: [&str; 2] = ["webBotAuth", "web_bot_auth"];

/// Why `body` is refused on `path`, if it is. A body without either name is
/// never parsed; one that is not valid JSON is left to the handler's error.
fn refusal(path: &str, body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body);
    let mentions = |name: &str| match text {
        Ok(text) => text.contains(name),
        // Not UTF-8: no JSON handler accepts it, but keep the check exact.
        Err(_) => body.windows(name.len()).any(|w| w == name.as_bytes()),
    };
    if !NAMES.iter().any(|n| mentions(n)) {
        return None;
    }
    let v = serde_json::from_slice::<Value>(body).ok()?;
    let asks = |level: Option<&Value>, names: &[&str]| {
        level.is_some_and(|level| {
            names
                .iter()
                .any(|n| level.get(n).is_some_and(|x| x != &Value::Bool(false)))
        })
    };
    let nested = asks(v.get("scrapeOptions"), &NAMES) || asks(v.get("scrape_options"), &NAMES);
    if !SIGNING_ROUTES.contains(&path) {
        return (asks(Some(&v), &NAMES) || nested)
            .then(|| format!("webBotAuth is not supported on {path} yet"));
    }
    if nested {
        return Some("webBotAuth goes at the top level".into());
    }
    (path.starts_with("/firecrawl/v2/") && asks(Some(&v), &["web_bot_auth"]))
        .then(|| "use webBotAuth (camelCase) on the Firecrawl API".into())
}

/// Served outside the auth boundary, like `/health`: verifiers fetch it
/// anonymously. 404 when no key is configured, and 404 for any `Host` other
/// than the one `signature_agent` names, so nobody can have this server sign
/// a key binding for a domain it does not speak for.
pub async fn directory(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    let not_found = || {
        AppError(CrwError::NotFound(
            "no signature directory is served for this host".into(),
        ))
        .into_response()
    };
    let Some(signer) = state.renderer.web_bot_auth() else {
        return not_found();
    };
    let Ok(agent) = url::Url::parse(signer.signature_agent()) else {
        return not_found();
    };
    let served = crw_core::web_bot_auth::authority(&agent);
    let default_port = match agent.scheme() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    match request_authority(&headers, &uri, default_port) {
        Some(host) if host == served => {}
        _ => return not_found(),
    }
    let host = served;
    let signed = signer.sign_directory(&host);
    let mut res = (StatusCode::OK, signed.body).into_response();
    let h = res.headers_mut();
    for (name, value) in [
        (
            header::CONTENT_TYPE.as_str(),
            DIRECTORY_MEDIA_TYPE.to_string(),
        ),
        ("content-digest", signed.content_digest),
        ("signature-input", signed.signature_input),
        ("signature", signed.signature),
        (
            header::CACHE_CONTROL.as_str(),
            "public, max-age=3600".into(),
        ),
        // Draft appendix C.12: browser-based verifiers read it cross-origin.
        (header::ACCESS_CONTROL_ALLOW_ORIGIN.as_str(), "*".into()),
        // Without this a cross-origin script cannot read the signature headers.
        (
            header::ACCESS_CONTROL_EXPOSE_HEADERS.as_str(),
            "Signature, Signature-Input, Content-Digest".into(),
        ),
    ] {
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            h.insert(name, value);
        }
    }
    res
}

/// The request's `@authority` (RFC 9421 section 2.2.3): `Host`, or the URI
/// authority on HTTP/2, lowercased, with `default_port` (the signature agent
/// scheme's) dropped. `None` when a request carries both and they disagree,
/// so neither can be used to pick the other's directory. A reverse proxy in
/// front of the server must pass `Host` through unchanged.
fn request_authority(headers: &HeaderMap, uri: &Uri, default_port: Option<u16>) -> Option<String> {
    let normalize = |raw: &str| {
        let host = raw.trim().to_ascii_lowercase();
        match default_port {
            Some(port) => host
                .strip_suffix(&format!(":{port}"))
                .map(str::to_string)
                .unwrap_or(host),
            None => host,
        }
    };
    let from_header = match headers.get(header::HOST) {
        Some(value) => Some(normalize(value.to_str().ok()?)),
        None => None,
    };
    let from_uri = uri.authority().map(|a| normalize(a.as_str()));
    match (from_header, from_uri) {
        (Some(h), Some(u)) if h != u => None,
        (Some(h), _) => Some(h),
        (None, u) => u,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body the guard lets through reaches the handler byte for byte.
    #[tokio::test]
    async fn the_guard_passes_bodies_through_unchanged() {
        let echo = axum::Router::new()
            .route("/v1/echo", axum::routing::post(|b: Bytes| async move { b }))
            .route_layer(axum::middleware::from_fn(refuse_where_unsupported));
        let server = axum_test::TestServer::new(echo);
        let big = format!(
            "{{\"webBotAuth\":true,\"pad\":\"{}\"}}",
            "a".repeat(crate::app::MAX_BODY_SIZE)
        );
        for (content_type, body) in [
            (
                "application/json",
                r#"{"url":"https://e.test/","n":[1,2]}"#.to_string(),
            ),
            ("application/json", r#"{"webBotAuth":false}"#.to_string()),
            ("application/json", r#"{"webBotAuth": tru"#.to_string()),
            ("text/plain", r#"{"webBotAuth":true}"#.to_string()),
            ("application/json", big),
        ] {
            let res = server
                .post("/v1/echo")
                .content_type(content_type)
                .bytes(Bytes::from(body.clone()))
                .await;
            assert_eq!(res.status_code(), StatusCode::OK);
            assert!(
                res.as_bytes() == body.as_bytes(),
                "{content_type} body changed"
            );
        }
        let res = server
            .post("/v1/echo")
            .content_type("application/json")
            .bytes(Bytes::from_static(br#"{"webBotAuth":true}"#))
            .await;
        assert_eq!(res.status_code(), StatusCode::BAD_REQUEST);
    }

    fn host(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_str(value).unwrap());
        h
    }

    #[test]
    fn only_the_agent_schemes_default_port_is_dropped() {
        let path: Uri = "/.well-known/http-message-signatures-directory"
            .parse()
            .unwrap();
        let https = Some(443);
        assert_eq!(
            request_authority(&host("Bot.Example:443"), &path, https).as_deref(),
            Some("bot.example")
        );
        // `:80` is not the https default: it stays, so it cannot match.
        assert_eq!(
            request_authority(&host("bot.example:80"), &path, https).as_deref(),
            Some("bot.example:80")
        );
    }

    #[test]
    fn a_uri_authority_that_disagrees_with_host_is_refused() {
        let https = Some(443);
        let same: Uri = "https://bot.example/x".parse().unwrap();
        let other: Uri = "https://evil.example/x".parse().unwrap();
        assert_eq!(
            request_authority(&host("bot.example"), &same, https).as_deref(),
            Some("bot.example")
        );
        assert_eq!(request_authority(&host("bot.example"), &other, https), None);
        assert_eq!(
            request_authority(&HeaderMap::new(), &other, https).as_deref(),
            Some("evil.example")
        );
    }
}
