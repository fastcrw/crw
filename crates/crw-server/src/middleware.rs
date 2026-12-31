use axum::Json;
use axum::extract::{MatchedPath, Request};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use crw_core::types::ApiResponse;
use std::sync::Arc;
use std::time::Instant;

use crate::error::ErrorCode;

/// Routes polled on a timer: liveness, readiness and the Prometheus endpoints.
/// [`request_log`] skips them, since at a probe every few seconds they would
/// outnumber real traffic and carry no signal.
pub fn is_probe_route(route: &str) -> bool {
    matches!(route, "/health" | "/ready" | "/metrics") || route.starts_with("/metrics/")
}

/// One line per request, written when the response is ready: method, the
/// matched route template, status, latency and, for an error envelope, its
/// `errorCode`. 5xx at WARN, everything else at INFO. Probes are logged only
/// when they fail, so a healthy poll costs no line and a failing one is seen.
///
/// The route is axum's `MatchedPath` (`/v1/crawl/{id}`), never the raw URI:
/// query strings and target URLs can carry customer tokens. No headers, no
/// bodies. Must be installed with `Router::layer` so routing has already run
/// and `MatchedPath` is in the request extensions.
pub async fn request_log(req: Request, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned());
    let probe = route.as_deref().is_some_and(is_probe_route);
    let method = req.method().clone();
    let started = Instant::now();
    let res = next.run(req).await;
    if probe && !res.status().is_server_error() {
        return res;
    }

    let latency_ms = started.elapsed().as_millis() as u64;
    let status = res.status().as_u16();
    let route = route.as_deref().unwrap_or("<unmatched>");
    // `Option` records nothing when `None`, so a success line has no field.
    let error_code = res.extensions().get::<ErrorCode>().map(|c| c.0);
    if res.status().is_server_error() {
        tracing::warn!(%method, route, status, latency_ms, error_code, "request failed");
    } else {
        tracing::info!(%method, route, status, latency_ms, error_code, "request");
    }
    res
}

/// Drops every inbound `x-crw-*` header. Installed over the whole app unless
/// `[server].trust_frontend_headers` is on: handlers read these headers as
/// grants from a trusted front end, so none may arrive from an ordinary caller.
/// By prefix, so a header added later is covered without being listed here.
pub async fn strip_frontend_headers(mut req: Request, next: Next) -> Response {
    let sent: Vec<_> = req
        .headers()
        .keys()
        .filter(|name| name.as_str().starts_with("x-crw-"))
        .cloned()
        .collect();
    if !sent.is_empty() {
        // Once per process: a front end that relied on these headers must not
        // lose them silently, and a caller must not be able to flood the log.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                "ignoring x-crw-* request headers; set server.trust_frontend_headers = true \
                 only if a trusted front end sends them"
            );
        });
    }
    for name in sent {
        req.headers_mut().remove(name);
    }
    next.run(req).await
}

/// Constant-time byte comparison to prevent timing attacks.
/// Does not leak the length of valid keys via timing side-channels:
/// always iterates over the longer of the two inputs.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len = a.len().max(b.len());
    let mut result = (a.len() != b.len()) as u8;
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        result |= x ^ y;
    }
    result == 0
}

/// Exposed for integration tests only.
#[cfg(feature = "test-utils")]
pub fn constant_time_eq_pub(a: &[u8], b: &[u8]) -> bool {
    constant_time_eq(a, b)
}

/// Bearer token authentication middleware.
pub async fn auth_middleware(
    axum::extract::State(api_keys): axum::extract::State<Arc<Vec<String>>>,
    req: Request,
    next: Next,
) -> Response {
    if api_keys.is_empty() {
        return next.run(req).await;
    }

    let auth_header = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok());

    match auth_header {
        Some(header) if header.starts_with("Bearer ") => {
            let token = &header[7..];
            // Compare against all keys without short-circuiting to avoid
            // leaking which key index matched via timing.
            if api_keys.iter().fold(false, |found, k| {
                constant_time_eq(k.as_bytes(), token.as_bytes()) | found
            }) {
                next.run(req).await
            } else {
                let body = ApiResponse::<()>::err("Invalid API key");
                (StatusCode::UNAUTHORIZED, Json(body)).into_response()
            }
        }
        _ => {
            let body = ApiResponse::<()>::err("Missing Authorization header");
            (StatusCode::UNAUTHORIZED, Json(body)).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use axum::{Router, routing::get};

    #[tokio::test]
    async fn strip_frontend_headers_drops_the_prefix_and_nothing_else() {
        let echo = |headers: HeaderMap| async move {
            let names: Vec<_> = headers.keys().map(|k| k.as_str().to_owned()).collect();
            Json(names)
        };
        let app = Router::new()
            .route("/", get(echo))
            .layer(axum::middleware::from_fn(strip_frontend_headers));
        let names: Vec<String> = axum_test::TestServer::new(app)
            .get("/")
            .add_header("x-crw-force-cloak", "1")
            .add_header("x-crw-cloak-allow", "1")
            .add_header("X-Crw-Cloak-Max-Bytes", "999")
            .add_header("x-crw-cache-scope", "a")
            .add_header("x-crw-cache-scope", "b")
            .add_header("x-crw-deadline-default", "1")
            .add_header("X-Crw-Paid-Rescue", "1")
            .add_header("authorization", "Bearer k")
            .add_header("x-request-id", "1")
            .await
            .json();
        assert!(!names.iter().any(|n| n.starts_with("x-crw-")), "{names:?}");
        for kept in ["authorization", "x-request-id"] {
            assert!(names.iter().any(|n| n == kept), "{kept} was dropped");
        }
    }
}
