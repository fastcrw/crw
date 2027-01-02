use crw_core::Deadline;
use crw_core::config::{BUILTIN_UA_POOL, ExtractionConfig, LlmConfig};
use crw_core::error::CrwResult;
use crw_core::log_url::{LogErr, LogUrl};
use crw_core::types::{
    BlockOutcome, ChangeTrackingMode, FetchResult, OutputFormat, RenderAttempt, RequestedRenderer,
    STRUCTURAL_FAILURE_VENDOR, ScrapeData, ScrapeRequest, ScreenshotFormat,
    resolve_pinned_renderer, resolve_render_js,
};
use crw_renderer::FallbackRenderer;
use crw_renderer::http_only::HttpFetcher;
use crw_renderer::traits::PageFetcher;

use crate::page_cache;
use regex::Regex;
use std::sync::LazyLock;
use std::sync::{Arc, Mutex};

/// Resolve the effective proxy for a request, honoring precedence
/// `req.proxy_list > req.proxy > server config`. The single resolved entry is
/// scoped into `REQUEST_PROXY` so BOTH the HTTP and JS/CDP paths egress through
/// it (no second pick, no path-specific resolution). A malformed BYOP proxy is
/// an `InvalidRequest` error — never a silent direct connection.
fn resolve_request_proxy(
    req: &ScrapeRequest,
    renderer: &FallbackRenderer,
) -> CrwResult<Option<Arc<crw_core::ProxyEntry>>> {
    if !req.proxy_list.is_empty() || req.proxy.is_some() {
        let byop = crw_core::ProxyRotator::build(
            &req.proxy_list,
            req.proxy.as_deref(),
            req.proxy_rotation.unwrap_or_default(),
        )
        .map_err(crw_core::error::CrwError::InvalidRequest)?;
        if let Some(byop) = byop.map(crw_core::ProxyRotator::caller_supplied) {
            let host = url::Url::parse(&req.url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string));
            return Ok(Some(Arc::new(byop.pick(host.as_deref()).clone())));
        }
    }
    Ok(renderer.pick_proxy_for_url(&req.url))
}

/// Refuse a caller-supplied (BYOP) proxy whose host is, or resolves to, a
/// blocked address. The page URL guard does not cover the proxy hop, and the
/// server dials the proxy itself. A proxy name that does not resolve is the
/// proxy's fault, not the caller's target: 422, like an unreachable origin.
pub async fn check_caller_proxy(entry: &crw_core::ProxyEntry) -> CrwResult<()> {
    use crw_core::error::CrwError;
    use crw_core::url_safety::HostRejection;
    let redacted = crw_core::redact_proxy_url(entry.raw());
    match crw_core::proxy::check_request_proxy(entry).await {
        Ok(()) => Ok(()),
        Err(HostRejection::Policy(_)) => Err(CrwError::InvalidRequest(format!(
            "proxy '{redacted}' points to an address that is not allowed"
        ))),
        Err(HostRejection::Unresolved(_)) => Err(CrwError::TargetUnreachable(format!(
            "proxy '{redacted}' could not be resolved"
        ))),
    }
}

/// Refuse a caller-supplied LLM `baseUrl` that is, or resolves to, a blocked
/// address, or that does not resolve (fail-closed, the rule the route applies to
/// the page URL: an endpoint we cannot place is not one we may call; behind an
/// environment proxy the proxy would resolve it on our private side). A name
/// that does not resolve is a 422, not the caller's 400. The call
/// itself runs on the SSRF-guarded client (`LlmConfig::endpoint_from_request`), which pins
/// the address it dials.
pub async fn check_caller_llm_endpoint(base_url: &str) -> CrwResult<()> {
    use crw_core::error::CrwError;
    use crw_core::url_safety::HostRejection;
    let refused =
        || CrwError::InvalidRequest("baseUrl points to an address that is not allowed".into());
    let url = url::Url::parse(base_url)
        .map_err(|_| CrwError::InvalidRequest("baseUrl is not a valid URL".into()))?;
    crw_core::url_safety::validate_safe_url(&url).map_err(|_| refused())?;
    match crw_core::url_safety::classify_safe_host_resolved(&url).await {
        Ok(()) => Ok(()),
        Err(HostRejection::Policy(_)) => Err(refused()),
        // Not the caller's fault and not billed (422), like an unreachable origin.
        Err(HostRejection::Unresolved(_)) => Err(CrwError::TargetUnreachable(
            "baseUrl host could not be resolved".into(),
        )),
    }
}

/// Whether a JS render shows at least 1.2x the page text of the first fetch.
/// Below that the render added nothing a browser would, so a LightPanda body
/// turned down as not better is not worth a Chrome render either: where
/// LightPanda's text matched the first fetch, Chrome's did too.
fn rendered_text_grew(first_html: &str, rendered_html: &str) -> bool {
    let first = crw_renderer::html_body_text_len(first_html);
    let rendered = crw_renderer::html_body_text_len(rendered_html);
    rendered * 5 >= first * 6
}

/// Scrape a single URL: fetch → extract → (optional) LLM structured extraction.
///
/// - `user_agent`: base user-agent string from global config.
/// - `default_stealth`: whether stealth headers are active by global config.
/// - `render_js_default`: global `[renderer] render_js_default` config; used only
///   for the `needs_temp_fetcher` HTTP-only gating. The shared renderer applies
///   the same default internally, so we don't forward it to the renderer call.
#[allow(clippy::too_many_arguments)]
pub async fn scrape_url(
    req: &ScrapeRequest,
    renderer: &Arc<FallbackRenderer>,
    llm_config: Option<&LlmConfig>,
    extraction_cfg: &ExtractionConfig,
    user_agent: &str,
    default_stealth: bool,
    render_js_default: Option<bool>,
    deadline: Deadline,
) -> CrwResult<ScrapeData> {
    // Propagate per-request country + the single resolved proxy into the
    // renderer stack via task-locals. `REQUEST_COUNTRY` drives DataImpulse
    // credential country; `REQUEST_PROXY` carries the resolved proxy (BYOP >
    // config) so BOTH the HTTP and JS/CDP paths egress through the same entry.
    //
    // A `webBotAuth` scrape is refused up front when it cannot be signed, and
    // egresses direct: no config pool, and a caller proxy is refused by the
    // template check, so nothing is resolved for it.
    if req.web_bot_auth {
        validate_scrape_template(req)?;
        check_web_bot_auth_key(req, renderer)?;
    }
    let resolved_proxy = if req.web_bot_auth {
        None
    } else {
        resolve_request_proxy(req, renderer)?
    };
    if let Some(entry) = resolved_proxy.as_deref().filter(|e| e.is_caller_supplied()) {
        check_caller_proxy(entry).await?;
    }
    // A caller-supplied LLM endpoint is a destination too: refuse a private one
    // before any page is fetched (the LLM call happens after the render). Only
    // when it will be used: `baseUrl` is read only alongside `llmApiKey`.
    if let (Some(base_url), Some(_)) = (req.base_url.as_deref(), req.llm_api_key.as_ref()) {
        check_caller_llm_endpoint(base_url).await?;
    }
    // `REQUEST_SCREENSHOT` carries the (out-of-band) screenshot params into the
    // renderer stack so the CDP path can capture without trait-signature churn
    // (mirrors REQUEST_PROXY). `Some` only when `formats` asked for it.
    let screenshot_req =
        req.formats
            .contains(&OutputFormat::Screenshot)
            .then(|| crw_renderer::ScreenshotReq {
                full_page: req.screenshot_full_page,
                selector: req.screenshot_selector.as_deref().map(Arc::from),
                format: req.screenshot_format.unwrap_or_default(),
                quality: req.screenshot_quality,
            });
    // `REQUEST_ACTIONS` carries the validated browser actions the same way, so
    // the CDP tier runs them and the ladder keeps the request on a tier that
    // can. Parsed here as well as in `validate_scrape_template` (which runs on
    // every path, batch included) because the task-local needs the typed list.
    let actions = crw_core::actions::parse_actions(req.actions.as_ref(), req.wait_for)?;
    let actions_req: Option<std::sync::Arc<[crw_core::actions::ScrapeAction]>> =
        (!actions.is_empty()).then(|| actions.into());
    // `REQUEST_NETWORK` carries the normalized `networkUrls` the same way.
    let network_req: Option<std::sync::Arc<[String]>> =
        if req.formats.contains(&OutputFormat::Network) {
            Some(
                crw_core::network::validate_patterns(&req.network_urls)
                    .map_err(crw_core::error::CrwError::InvalidRequest)?
                    .into(),
            )
        } else {
            None
        };
    // `REQUEST_DISMISS_COOKIES` carries the opt-in cookie banner rejection the
    // same way, so the CDP tier injects the consent script and the ladder keeps
    // the request on a Chrome tier.
    let dismiss_cookies = req.wants_dismiss_cookies();
    // One cloak page per scrape: every cloak call below shares its sidecar
    // request id, byte ceiling and byte tally.
    let cloak_page = crw_renderer::CloakPage::new(req.cloak_max_bytes);
    let result = crw_renderer::REQUEST_COUNTRY
        .scope(req.country.clone(), async move {
            crw_renderer::REQUEST_PROXY
                .scope(resolved_proxy, async move {
                    crw_renderer::REQUEST_SCREENSHOT
                        .scope(screenshot_req, async move {
                            crw_renderer::REQUEST_ACTIONS
                                .scope(actions_req, async move {
                                    crw_renderer::REQUEST_NETWORK
                                        .scope(network_req, async move {
                                            crw_renderer::REQUEST_DISMISS_COOKIES
                                                .scope(dismiss_cookies, async move {
                                                    crw_renderer::REQUEST_CLOAK_PAGE
                                                        .scope(cloak_page, async move {
                                                            scrape_url_inner(
                                                                req,
                                                                renderer,
                                                                llm_config,
                                                                extraction_cfg,
                                                                user_agent,
                                                                default_stealth,
                                                                render_js_default,
                                                                deadline,
                                                            )
                                                            .await
                                                        })
                                                        .await
                                                })
                                                .await
                                        })
                                        .await
                                })
                                .await
                        })
                        .await
                })
                .await
        })
        .await;
    // Single choke point for every scrape (single/crawl/batch all route here):
    // fingerprint the canonical markdown so clients can dedup/cache and evidence
    // offsets can be tied to an exact source revision. Computed here (not in
    // crw-extract) because crw-diff is a crw-crawl dep and MUST NOT be a
    // crw-extract one (the diff engine stays free of the extractor).
    let recorder = crw_renderer::attempts::REQUEST_RENDER_ATTEMPTS
        .try_with(Arc::clone)
        .ok();
    match result {
        Ok(mut data) => {
            if let Some(md) = data.markdown.as_deref() {
                data.source_hash = Some(crw_diff::snapshot::hash_markdown(md));
            }
            // The served attempt is decided here, once, from the tier that
            // produced the returned body (see `crw_renderer::attempts`).
            if let Some(rec) = recorder {
                data.render_attempts = rec.finish(data.metadata.rendered_with.as_deref());
            }
            Ok(data)
        }
        Err(e) => {
            // Nothing is returned, so the chain would otherwise vanish. One
            // host-attributed line keeps the all-tiers-failed case visible.
            if let Some(rec) = recorder {
                let attempts = rec.snapshot();
                if !attempts.is_empty() {
                    let host = url::Url::parse(&req.url)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string))
                        .unwrap_or_default();
                    tracing::info!(
                        target: "render_attempts",
                        host = %host,
                        attempts = %serde_json::to_string(&attempts).unwrap_or_default(),
                        "scrape failed after render attempts",
                    );
                }
            }
            Err(e)
        }
    }
}

/// Reject the faults in a scrape template that no fetch can repair, before any
/// network work. Shared by the single scrape and the batch route, so a bad
/// template is one 400 on both surfaces rather than one placeholder document
/// per URL labelled as a block.
pub fn validate_scrape_template(req: &ScrapeRequest) -> CrwResult<()> {
    let actions = crw_core::actions::parse_actions(req.actions.as_ref(), req.wait_for)?;
    crw_core::types::validate_markdown_options(
        &req.formats,
        req.markdown_include_links,
        req.markdown_include_images,
    )?;
    if req.web_bot_auth {
        validate_web_bot_auth(req, !actions.is_empty())?;
    }
    if !actions.is_empty() {
        // Actions run on a live Chrome page; a request that rules one out is
        // contradictory. Same rule as `renderJs:false` + screenshot below.
        if req.render_js == Some(false) {
            return Err(crw_core::error::CrwError::InvalidRequest(
                "'actions' run in a browser; remove renderJs:false (or omit it)".into(),
            ));
        }
        if let Some(name) = req.renderer.and_then(|r| r.pinned_name())
            && !crw_renderer::renderer_can_screenshot(name)
        {
            return Err(crw_core::error::CrwError::InvalidRequest(format!(
                "renderer '{name}' cannot run 'actions'; use chrome or chrome_proxy, or omit \
                 'renderer'"
            )));
        }
    }
    // Rejecting a cookie banner needs a live Chrome page too. `false` is a no-op.
    if req.wants_dismiss_cookies() {
        if req.render_js == Some(false) {
            return Err(crw_core::error::CrwError::InvalidRequest(
                "'dismissCookies' runs in a browser; remove renderJs:false (or omit it)".into(),
            ));
        }
        if let Some(name) = req.renderer.and_then(|r| r.pinned_name())
            && !crw_renderer::renderer_can_screenshot(name)
        {
            return Err(crw_core::error::CrwError::InvalidRequest(format!(
                "renderer '{name}' cannot dismiss cookies; use chrome or chrome_proxy, or omit \
                 'renderer'"
            )));
        }
    }
    // `network` and `networkUrls` come as a pair, and the capture needs a live
    // Chrome page, the same as actions.
    let wants_network = req.formats.contains(&OutputFormat::Network);
    if wants_network {
        crw_core::network::validate_patterns(&req.network_urls)
            .map_err(crw_core::error::CrwError::InvalidRequest)?;
        if req.render_js == Some(false) {
            return Err(crw_core::error::CrwError::InvalidRequest(
                "the network format captures from a browser; remove renderJs:false (or omit it)"
                    .into(),
            ));
        }
        if let Some(name) = req.renderer.and_then(|r| r.pinned_name())
            && !crw_renderer::renderer_can_screenshot(name)
        {
            return Err(crw_core::error::CrwError::InvalidRequest(format!(
                "renderer '{name}' cannot capture network responses; use chrome or \
                 chrome_proxy, or omit 'renderer'"
            )));
        }
    } else if !req.network_urls.is_empty() {
        return Err(crw_core::error::CrwError::InvalidRequest(
            "networkUrls needs \"network\" in formats".into(),
        ));
    }
    // A screenshot is captured via CDP and cannot be produced on the HTTP-only
    // path. An explicit `renderJs:false` + `screenshot` is contradictory: reject
    // it rather than silently return a null screenshot.
    if req.formats.contains(&OutputFormat::Screenshot) && req.render_js == Some(false) {
        return Err(crw_core::error::CrwError::InvalidRequest(
            "screenshot format requires JS rendering; remove renderJs:false (or omit it)".into(),
        ));
    }
    validate_screenshot_options(req)?;
    crw_extract::parse_rules::validate_request(&req.formats, req.parse_rules.as_ref())
        .map_err(crw_core::error::CrwError::InvalidRequest)?;
    crw_core::types::validate_question(req)?;
    // The impersonated tier executes no JS and has no DOM to capture, so an
    // explicit pin on it is contradictory with both JS-rendering requests.
    // Mirrors the renderJs:false + screenshot rejection just above.
    if req.renderer == Some(RequestedRenderer::ImpersonatedHttp) {
        if req.render_js == Some(true) {
            return Err(crw_core::error::CrwError::InvalidRequest(
                "renderer 'impersonated-http' never executes JS; remove renderJs:true (or omit it)"
                    .into(),
            ));
        }
        if req.formats.contains(&OutputFormat::Screenshot) {
            return Err(crw_core::error::CrwError::InvalidRequest(
                "renderer 'impersonated-http' has no DOM to capture; remove the screenshot format"
                    .into(),
            ));
        }
    }
    Ok(())
}

/// A `webBotAuth` request on a server with no signing key is a 400, never an
/// unsigned scrape. Shared by the single scrape and the batch routes, which
/// check it before a job exists.
pub fn check_web_bot_auth_key(req: &ScrapeRequest, renderer: &FallbackRenderer) -> CrwResult<()> {
    if req.web_bot_auth && renderer.web_bot_auth().is_none() {
        return Err(crw_core::error::CrwError::InvalidRequest(
            crw_renderer::WEB_BOT_AUTH_NOT_CONFIGURED.into(),
        ));
    }
    Ok(())
}

/// Caller headers a signed request refuses: credentials (a signed identity
/// must not carry a session, and with these gone a redirect needs no header
/// stripping), `Host` (the signature covers the real authority), `User-Agent`
/// (the configured one names the signing bot), and the signature headers.
const WEB_BOT_AUTH_REFUSED_HEADERS: &[&str] = &[
    "authorization",
    "user-agent",
    "cookie",
    "proxy-authorization",
    "host",
    "signature",
    "signature-input",
    "signature-agent",
];

/// A signed request carries no credentials (see the header list below), and
/// reqwest would send URL userinfo as an `Authorization` header. Batch routes
/// call this per URL, since their template carries no URL of its own.
pub fn check_signed_url(req: &ScrapeRequest, url: &str) -> CrwResult<()> {
    if req.web_bot_auth
        && url::Url::parse(url).is_ok_and(|u| !u.username().is_empty() || u.password().is_some())
    {
        return Err(crw_core::error::CrwError::InvalidRequest(
            "webBotAuth cannot be combined with credentials in the URL".into(),
        ));
    }
    Ok(())
}

/// What a `webBotAuth` scrape refuses. Signing covers the HTTP tier only, so
/// anything that needs a browser is refused rather than run unsigned, and so
/// is anything that changes the egress the signature vouches for.
fn validate_web_bot_auth(req: &ScrapeRequest, has_actions: bool) -> CrwResult<()> {
    let refuse = |what: &str| {
        Err(crw_core::error::CrwError::InvalidRequest(format!(
            "webBotAuth currently supports the HTTP renderer only; {what}"
        )))
    };
    let conflict = |field: &str| {
        Err(crw_core::error::CrwError::InvalidRequest(format!(
            "webBotAuth cannot be combined with {field}"
        )))
    };
    if req.renderer.and_then(|r| r.pinned_name()).is_some() {
        return refuse("omit renderer");
    }
    if req.render_js == Some(true) {
        return refuse("remove renderJs:true");
    }
    if has_actions {
        return refuse("remove actions");
    }
    if req.formats.contains(&OutputFormat::Screenshot) {
        return refuse("remove the screenshot format");
    }
    if req.formats.contains(&OutputFormat::Network) {
        return refuse("remove the network format");
    }
    // `waitFor: 0` asks for no wait, which the HTTP tier honours anyway.
    if req.wait_for.is_some_and(|ms| ms > 0) {
        return refuse("remove waitFor");
    }
    check_signed_url(req, &req.url)?;
    if req.proxy.is_some() {
        return conflict("proxy");
    }
    if !req.proxy_list.is_empty() {
        return conflict("proxyList");
    }
    if req.proxy_rotation.is_some() {
        return conflict("proxyRotation");
    }
    if req.country.is_some() {
        return conflict("country");
    }
    if req.stealth == Some(true) {
        return conflict("stealth");
    }
    if let Some(name) = req.headers.keys().find(|k| {
        WEB_BOT_AUTH_REFUSED_HEADERS
            .iter()
            .any(|refused| k.trim().eq_ignore_ascii_case(refused))
    }) {
        return conflict(&format!("the {name} header"));
    }
    Ok(())
}

/// `screenshotSelector` / `screenshotFormat` / `screenshotQuality` faults.
/// The selector is not parsed here: Chrome accepts selectors a static parser
/// refuses, so one the page rejects comes back as a warning instead.
fn validate_screenshot_options(req: &ScrapeRequest) -> CrwResult<()> {
    let invalid = |m: &str| Err(crw_core::error::CrwError::InvalidRequest(m.into()));
    let any_set = req.screenshot_selector.is_some()
        || req.screenshot_format.is_some()
        || req.screenshot_quality.is_some();
    if any_set && !req.formats.contains(&OutputFormat::Screenshot) {
        return invalid(
            "screenshotSelector, screenshotFormat and screenshotQuality need 'screenshot' in formats",
        );
    }
    if let Some(selector) = req.screenshot_selector.as_deref() {
        if req.screenshot_full_page {
            return invalid(
                "screenshotSelector cannot be combined with screenshotFullPage: true; drop one",
            );
        }
        if selector.trim().is_empty() {
            return invalid("screenshotSelector must not be empty");
        }
        if selector.chars().count() > 2048 {
            return invalid("screenshotSelector must be at most 2048 characters");
        }
    }
    if let Some(quality) = req.screenshot_quality {
        if !(1..=100).contains(&quality) {
            return invalid("screenshotQuality must be between 1 and 100");
        }
        if req.screenshot_format.unwrap_or_default() == ScreenshotFormat::Png {
            return invalid(
                "screenshotQuality applies to jpeg and webp only; set screenshotFormat or drop it",
            );
        }
    }
    Ok(())
}

/// The `data:` URL a raw base64 screenshot is returned as.
fn screenshot_data_url(format: ScreenshotFormat, b64: &str) -> String {
    format!("data:image/{};base64,{b64}", format.as_str())
}

/// A capture ran: an image came back, or the caller's selector matched
/// nothing to capture. Either way the near-empty structural heuristic must
/// not fire on the screenshot's account (see [`classify_block`]).
fn screenshot_attempted(screenshot_present: bool, warnings: &[String]) -> bool {
    screenshot_present
        || warnings.iter().any(|w| {
            w == crw_renderer::SCREENSHOT_SELECTOR_NO_MATCH
                || w == crw_renderer::SCREENSHOT_SELECTOR_INVALID
        })
}

/// Reason for a `screenshotSelector` capture that failed without a selector
/// warning (a probe the page broke, a timeout, a CDP capture error).
const SCREENSHOT_CAPTURE_FAILED: &str = "screenshotSelector capture failed";

/// A scrape that delivered nothing it was asked for because `screenshotSelector`
/// gave nothing to capture (a screenshot-only request, in practice). Stamped as
/// `structural_failure` with the selector warning as its reason, so `/v1/scrape`
/// answers `no_usable_content` and batch counts the page in `blocked` (unbilled),
/// and the error names the selector whatever else sits in `warning`/`warnings`.
/// With a selector set, a failure with no selector warning is stamped too, so
/// no failed selector capture is billed. A wall or an origin error status
/// keeps precedence: it is the real reason.
fn screenshot_selector_miss(
    data: &ScrapeData,
    formats: &[OutputFormat],
    selector: bool,
) -> Option<BlockOutcome> {
    if !selector
        || data.block.is_some()
        || data.http_error().is_some()
        || !data.has_no_content(formats)
    {
        return None;
    }
    let reason = data
        .warnings
        .iter()
        .find(|w| {
            *w == crw_renderer::SCREENSHOT_SELECTOR_NO_MATCH
                || *w == crw_renderer::SCREENSHOT_SELECTOR_INVALID
        })
        .cloned()
        .unwrap_or_else(|| SCREENSHOT_CAPTURE_FAILED.to_string());
    Some(BlockOutcome {
        vendor: STRUCTURAL_FAILURE_VENDOR.to_string(),
        reason,
    })
}

#[allow(clippy::too_many_arguments)]
async fn scrape_url_inner(
    req: &ScrapeRequest,
    renderer: &Arc<FallbackRenderer>,
    llm_config: Option<&LlmConfig>,
    extraction_cfg: &ExtractionConfig,
    user_agent: &str,
    default_stealth: bool,
    render_js_default: Option<bool>,
    deadline: Deadline,
) -> CrwResult<ScrapeData> {
    validate_scrape_template(req)?;

    // Determine whether stealth headers should be injected for this request.
    let inject_stealth = req.stealth.unwrap_or(default_stealth);

    let pinned = resolve_pinned_renderer(req.renderer);

    // "Pinned implies JS": if the user named a non-auto BROWSER renderer but
    // didn't set renderJs, force JS so auto-gating doesn't silently bypass
    // the pin. The impersonated-http tier is the one wire-level pin that
    // never executes JS (`RequestedRenderer::implies_js`), so it is exempt:
    // the pin chooses a transport, and a renderJs coercion would divert it
    // into the forced-JS arm it cannot serve.
    let pin_implies_js = req.renderer.is_some_and(|r| r.implies_js());
    let effective_render_js_request = if pin_implies_js && req.render_js.is_none() {
        Some(true)
    } else {
        req.render_js
    };

    // Resolve the effective render_js decision (per-request overrides global default).
    // Used for the temp-fetcher HTTP-only gate below so a user with
    // render_js_default=true and a per-request proxy still reaches the JS renderer.
    let effective_render_js = resolve_render_js(effective_render_js_request, render_js_default);

    // For the default/auto case the renderer forces the CDP path for a
    // screenshot (see FallbackRenderer::fetch), and the temp HTTP fetcher below
    // is skipped so the screenshot is never dropped.
    let wants_screenshot = req.formats.contains(&OutputFormat::Screenshot);
    // Browser actions force the same CDP path (scoped by `scrape_url`).
    let has_actions = crw_renderer::actions_requested();
    // The `network` format captures from the CDP page, like a screenshot.
    let wants_network = crw_renderer::network_requested();
    // So does cookie banner rejection: the consent script runs on the CDP page.
    let wants_dismiss = crw_renderer::dismiss_cookies_requested();

    // Validate pinned renderer is available: fail fast with a 400 instead of
    // letting the request reach the dispatcher with a hard-pin to a missing
    // pool. Skip validation when renderJs:false is honored for a BROWSER pin
    // (HTTP-only ignores that pin). An impersonated-http pin is validated
    // regardless of the resolved renderJs: it is a transport choice, and a
    // global render_js_default=false must not silently drop it to plain HTTP.
    if let Some(name) = pinned
        && (effective_render_js != Some(false) || !pin_implies_js)
    {
        let available = renderer.available_renderer_names();
        if !available.contains(&name) {
            return Err(crw_core::error::CrwError::InvalidRequest(format!(
                "renderer '{}' not available; configured renderers: [{}]. \
                 Update server config or omit the 'renderer' field.",
                name,
                available.join(", ")
            )));
        }
    }

    // Browser actions on an instance with no tier that can run them are a
    // request this deployment cannot serve: a 400 naming the fix, before any
    // fetch, rather than a 422 after one. Same predicate `/v1/capabilities`
    // reports for screenshots.
    if wants_network && !renderer.supports_screenshot() {
        return Err(crw_core::error::CrwError::InvalidRequest(
            "the network format needs a Chrome renderer tier (chrome or chrome_proxy), and \
             none is configured on this server"
                .into(),
        ));
    }
    if has_actions && !renderer.supports_screenshot() {
        return Err(crw_core::error::CrwError::InvalidRequest(
            "'actions' need a Chrome renderer tier (chrome or chrome_proxy), and none is \
             configured on this server"
                .into(),
        ));
    }
    if wants_dismiss && !renderer.supports_screenshot() {
        return Err(crw_core::error::CrwError::InvalidRequest(
            "'dismissCookies' needs a Chrome renderer tier (chrome or chrome_proxy), and \
             none is configured on this server"
                .into(),
        ));
    }

    // Use a temporary fetcher ONLY when per-request stealth differs from the
    // shared renderer's config. Proxy egress (config rotation + BYOP) is carried
    // by the REQUEST_PROXY task-local (resolved once in `scrape_url`) and is
    // honored by the shared renderer's HTTP and CDP paths, so it does not need a
    // temp fetcher.
    let needs_temp_fetcher = req.stealth.is_some_and(|s| s != default_stealth);

    // ---- page cache ----
    //
    // Reuse a page we already fetched instead of fetching it again. What is
    // cached is the FETCH, never the extraction, so a second pass with a
    // different schema is a hit and still runs its own extraction. The
    // published contract (`docs/docs/scraping.md`) is one hour by default,
    // clamped to 24 hours, `maxAge: 0` always fetches.
    //
    // Placed after the pinned-renderer availability check above: a pin this
    // deployment cannot serve must still 400 rather than be answered from
    // cache.
    let cache_max_age = page_cache::effective_max_age(req.max_age);
    let cacheable = !cache_max_age.is_zero()
        // The capture belongs to the request that asked for it, and it forces
        // the CDP path.
        && !wants_screenshot
        // A page the caller's actions shaped is not the page.
        && !has_actions
        // A cached fetch was not captured for this request's patterns.
        && !wants_network
        // A dismissed render is not the page another request would get, and a
        // plain render must not be served in its place.
        && !wants_dismiss
        // Change tracking diffs a LIVE fetch against the caller's previous
        // snapshot. Replaying a page would report `unchanged` for a page that
        // did change: a silent wrong answer, so it is keyed on the format the
        // diff actually runs on (see the changeTracking phase below).
        && !req.formats.contains(&OutputFormat::ChangeTracking)
        // Caller egress. A caller proxy is theirs, and a rotating one is meant
        // to vary.
        && req.proxy.is_none()
        && req.proxy_list.is_empty()
        && req.proxy_rotation.is_none()
        // Caller headers are where a cookie or an authorization token lives, so
        // a header-bearing fetch is personal to that caller: it is never stored
        // and never read. Keying on them would technically separate callers,
        // but it would still hold a logged-in page in memory for an hour after
        // the session that fetched it was revoked, and it would put the token
        // itself in the key. This is what keeps a cached page to what any
        // anonymous caller would have received.
        && req.headers.is_empty()
        // The stealth-override arm draws a fresh random user agent per request
        // (below), so its fetch is not reproducible from the request alone.
        && !needs_temp_fetcher
        // A signed fetch checks robots.txt on the way; a cached page did not,
        // and an unsigned one must not be served what a signed one fetched.
        && !req.web_bot_auth;
    // A fetch that escalated to a browser holds a rendered DOM, which is not
    // what a caller reading the HTTP source would have got. Requests that can
    // escalate and requests that cannot therefore keep separate entries. This
    // mirrors `escalation_eligible` below, minus the content type, which is not
    // known until the page is in hand.
    let may_escalate = effective_render_js != Some(false)
        && !needs_temp_fetcher
        && !renderer.js_renderer_names().is_empty()
        && wants_page_markdown(&req.formats);
    let cache_key = cacheable.then(|| {
        // The resolved proxy reaches this function only through the task-local
        // `scrape_url` scoped it into. Keyed on the server address, never on
        // `raw()`, which carries `user:pass`.
        // The FULL proxy URL, hashed by `build_key`: a rotating residential pool
        // is one gateway host whose exit is chosen by the session token in the
        // credentials, so keying on the host alone would collapse every exit
        // onto one entry.
        let proxy_id = crw_renderer::REQUEST_PROXY
            .try_with(|p| p.as_ref().map(|e| e.raw().to_string()))
            .ok()
            .flatten();
        page_cache::build_key(&page_cache::KeyInputs {
            url: &req.url,
            headers: &req.headers,
            // The value actually handed to the renderer, not the resolved bool
            // used for the temp-fetcher gate.
            render_js: effective_render_js_request,
            wait_for: req.wait_for,
            renderer_pin: pinned,
            force_cloak: req.force_cloak.unwrap_or(false),
            // The effective permission: a zero byte ceiling closes the gate,
            // so its ladder-only page must not stand in for a cloak-able one.
            cloak_allowed: req.cloak_allowed.unwrap_or(false) && req.cloak_max_bytes != Some(0),
            country: req.country.as_deref(),
            proxy_id: proxy_id.as_deref(),
            user_agent,
            cache_scope: req.cache_scope.as_deref(),
            may_escalate,
        })
    });
    // A tight budget makes the renderer ladder skip tiers without setting any
    // flag on the result, so the budget a fetch ran under travels with it. This
    // is the READER's budget: what this request could have achieved on its own.
    // The writer's is measured at commit time, from what was actually left when
    // the page was settled, because a request can start rich and still arrive at
    // the escalation decision with nothing.
    let reader_budget_bucket = page_cache::budget_bucket(deadline.remaining().as_millis() as u64);
    let cache_hit = match &cache_key {
        Some(key) => page_cache::lookup(key, cache_max_age, reader_budget_bucket).await,
        None => None,
    };
    let from_cache = cache_hit.is_some();

    let mut fetch_result = match cache_hit {
        Some(hit) => hit,
        None => {
            if req.web_bot_auth {
                // Ahead of the temp-fetcher arm, so no stealth fetcher can
                // carry a signed request.
                renderer
                    .fetch_signed(&req.url, &req.headers, deadline)
                    .await?
            } else if needs_temp_fetcher {
                // Rotate UA from built-in pool when stealth is active, so the request
                // looks like a real browser even for per-request stealth overrides.
                let effective_ua = if inject_stealth {
                    BUILTIN_UA_POOL[rand::random_range(0..BUILTIN_UA_POOL.len())].to_string()
                } else {
                    user_agent.to_string()
                };

                // The impersonated pin never coerces renderJs (see above) and is served
                // by the shared renderer's early pin arm, so it must not be diverted
                // into this plain-HTTP temp fetcher either.
                let is_impersonated_pin = !pin_implies_js && pinned.is_some();
                if effective_render_js == Some(false)
                    && !wants_screenshot
                    && !has_actions
                    && !wants_network
                    && !wants_dismiss
                    && !is_impersonated_pin
                {
                    // HTTP-only temp fetcher with per-request stealth. Honor REQUEST_PROXY
                    // so a stealth-override request still egresses through the resolved
                    // proxy — fail-closed, a set proxy is never bypassed.
                    let temp_http = match crw_renderer::REQUEST_PROXY
                        .try_with(|p| p.clone())
                        .ok()
                        .flatten()
                    {
                        Some(entry) => HttpFetcher::with_proxy(
                            &effective_ua,
                            entry.raw(),
                            !entry.is_caller_supplied(),
                            inject_stealth,
                            std::time::Duration::from_secs(30),
                        )?,
                        None => HttpFetcher::new(&effective_ua, None, inject_stealth),
                    };
                    let att_t0 = std::time::Instant::now();
                    let fetched = temp_http
                        .fetch(&req.url, &req.headers, req.wait_for, deadline)
                        .await;
                    match &fetched {
                        Ok(r) => crw_renderer::attempts::record(
                            "http",
                            crw_core::types::AttemptResult::Accepted,
                            None,
                            Some(r.status_code),
                            None,
                            att_t0,
                        ),
                        Err(e) => crw_renderer::attempts::record_error("http", e, att_t0),
                    }
                    fetched?
                } else {
                    // JS rendering needed (or auto-detect): use the shared renderer which
                    // has CDP backends configured. Inject stealth headers via custom headers
                    // so the shared renderer's CDP connections are still used.
                    let mut merged_headers = req.headers.clone();
                    if inject_stealth {
                        merged_headers
                            .entry("User-Agent".to_string())
                            .or_insert(effective_ua);
                    }
                    renderer
                        .fetch_hinted(
                            &req.url,
                            &merged_headers,
                            effective_render_js_request,
                            req.wait_for,
                            pinned,
                            req.force_cloak.unwrap_or(false),
                            req.cloak_allowed.unwrap_or(false),
                            deadline,
                        )
                        .await?
                }
            } else {
                renderer
                    .fetch_hinted(
                        &req.url,
                        &req.headers,
                        effective_render_js_request,
                        req.wait_for,
                        pinned,
                        req.force_cloak.unwrap_or(false),
                        req.cloak_allowed.unwrap_or(false),
                        deadline,
                    )
                    .await?
            }
        }
    };

    // When the network actually answered. Extraction sits between here and the
    // commit and can take seconds, so timestamping at commit would let a slow
    // old fetch overwrite a newer one while claiming to be fresher.
    let fetched_at = std::time::Instant::now();
    // Snapshot for the cache while the result is still whole: `raw_bytes` is
    // take()n below for PDFs, and the JS escalation later overwrites only some
    // of these fields in place. Skipped when the result already cannot be
    // stored, so a 50MB PDF that will be rejected is not deep-copied first.
    let worth_a_snapshot = (200..300).contains(&fetch_result.status_code)
        && !fetch_result.truncated
        && !fetch_result.deadline_exceeded;
    let mut cache_candidate =
        (cache_key.is_some() && !from_cache && worth_a_snapshot).then(|| fetch_result.clone());

    let warning = derive_target_warning(&fetch_result);
    // Per-request debug collector — shared across the multi-attempt JS
    // escalation so all candidate ladders land in one trace.
    let debug_enabled = req.debug.unwrap_or(false);
    let debug_sink: Option<Arc<Mutex<crw_extract::DebugCollector>>> = if debug_enabled {
        Some(Arc::new(Mutex::new(crw_extract::DebugCollector::new())))
    } else {
        None
    };
    // Build the OWNED extraction input so the CPU-bound `extract()` can run off
    // the async reactor via `extract_pool::extract_offloaded` (spawn_blocking
    // needs `'static`, so the borrowed `ExtractOptions` can't cross the
    // boundary). `domain_selectors` is wrapped in an `Arc` to avoid deep-copying
    // the host→selector map on every request.
    fn build_owned_extract_input(
        fr: &FetchResult,
        req: &ScrapeRequest,
        extraction_cfg: &ExtractionConfig,
        debug: bool,
        sink: Option<Arc<Mutex<crw_extract::DebugCollector>>>,
    ) -> crw_extract::OwnedExtractInput {
        crw_extract::OwnedExtractInput {
            raw_html: fr.html.clone(),
            content_type: fr.content_type.clone(),
            source_url: fr.url.clone(),
            status_code: fr.status_code,
            rendered_with: fr.rendered_with.clone(),
            elapsed_ms: fr.elapsed_ms,
            render_decision: fr.render_decision.clone(),
            credit_cost: fr.credit_cost,
            warnings: fr.warnings.clone(),
            formats: req.formats.clone(),
            only_main_content: req
                .only_main_content
                .unwrap_or(extraction_cfg.only_main_content),
            include_tags: req.include_tags.clone(),
            exclude_tags: req.exclude_tags.clone(),
            css_selector: req.css_selector.clone(),
            xpath: req.xpath.clone(),
            chunk_strategy: req.chunk_strategy.clone(),
            query: req.query.clone(),
            filter_mode: req.filter_mode.clone(),
            top_k: req.top_k,
            domain_selectors: Some(Arc::new(extraction_cfg.domain_selectors.clone())),
            captured_responses: fr.captured_responses.clone(),
            debug,
            debug_sink: sink,
            normalize_tables: extraction_cfg.normalize_tables,
            parse_rules: req.parse_rules.clone(),
        }
    }
    // ── PDF document branch ────────────────────────────────────────────────
    // When the HTTP renderer captured a PDF body (`raw_bytes`), convert it to
    // markdown via pdf-inspector instead of running the HTML pipeline. Sits
    // BEFORE extract() so every `scrape_url` caller (single scrape, crawl item,
    // search enrichment, batch) inherits PDF support for free. The HTML
    // cleaning + JS-escalation paths are skipped entirely for PDFs; the shared
    // downstream stages (LLM json/summary, change-tracking) run unchanged on
    // the produced `data.markdown` / `data.content_type`.
    // Office documents always parse: `parsers` only switches the PDF parser,
    // and an unparsed office container has nothing else to show.
    let pdf_bytes = if (fetch_result.content_type.as_deref() == Some("application/pdf")
        && crate::pdf::pdf_parse_requested(req))
        || fetch_result.content_type.as_deref() == Some(crw_extract::pdf::OFFICE_CANDIDATE)
    {
        fetch_result.raw_bytes.take()
    } else {
        None
    };

    let mut effective_warning = warning;
    // Whether this fetch is safe to cache from a "is it actually the page"
    // point of view. A request that cannot escalate (json-only, for instance)
    // may be holding an unrendered shell, and pinning that shell would serve it
    // to every later reader. Defaults true: a PDF has no shell problem, it
    // never escalates and its bytes are the document.
    let mut fetch_is_not_a_shell = true;
    // Set when a JS escalation was accepted, carrying the renderer identity of
    // the fetch that actually produced the body.
    let mut escalated_renderer: Option<(Option<String>, Option<crw_core::types::RenderDecision>)> =
        None;
    // Content type of the body `data` was extracted from. An accepted escalation
    // replaces it below; `fetch_result.content_type` keeps the discarded tier's.
    let mut body_content_type = fetch_result.content_type.clone();
    let mut data = if let Some(bytes) = pdf_bytes {
        let source = crate::pdf::PdfSource {
            source_url: fetch_result.url.clone(),
            status_code: fetch_result.status_code,
            elapsed_ms: fetch_result.elapsed_ms,
            source_filename: None,
        };
        crate::pdf::convert_pdf_bytes(bytes, req, source).await?
    } else {
        let mut data = crate::extract_pool::extract_offloaded(build_owned_extract_input(
            &fetch_result,
            req,
            extraction_cfg,
            debug_enabled,
            debug_sink.clone(),
        ))
        .await?;
        // LLM-assisted re-extraction when DOM result is low-quality and the
        // operator opted in via [extraction.llm_fallback]. Failure paths inside
        // the helper preserve the original markdown.
        if extraction_cfg.llm_fallback.enable
            && let Some(llm_cfg) = llm_config.or(extraction_cfg.llm.as_ref())
        {
            let params = crw_extract::LlmFallbackParams {
                api_key: &llm_cfg.api_key,
                model: &llm_cfg.model,
                provider: &llm_cfg.provider,
                base_url: llm_cfg.base_url.as_deref(),
                quality_threshold: extraction_cfg.llm_fallback.quality_threshold,
                max_html_bytes: extraction_cfg.llm_fallback.max_html_bytes,
                max_tokens: llm_cfg.max_tokens,
                azure_api_version: llm_cfg.azure_api_version.as_deref(),
                always_run: extraction_cfg.llm_fallback.always_run,
            };
            let _ =
                crw_extract::maybe_run_llm_fallback(&mut data, &fetch_result.html, &params).await;
        }

        // Post-extract escalation: HTTP-only fetch returned 2xx but extraction
        // produced no markdown. Re-fetch with JS rendering forced. Catches sites
        // whose HTML is substantive (so `looks_like_thin_html` doesn't trigger at
        // the renderer layer) but whose content lives entirely in client-side
        // hydration or post-load shadow DOM. Bench analysis: ~13/147 failures.
        // Threshold for "empty enough to trigger an escalation".
        //   - HTTP tier: 100 bytes is enough — even a basic shell exceeds that.
        //   - LightPanda tier: 500 bytes. LightPanda routinely returns 90–200 byte
        //     SPA husks (just <head> + a hydration sentinel) that pass the 100-byte
        //     bar but contain nothing the user wants. Bench analysis showed 6 URLs
        //     where chrome retrieves the full page after lightpanda gave us a 90B
        //     stub (bandbhdwr, cascadehomecenter, laportehardware, apploi,
        //     indiamart, zujuan.xkw) — bumping the lightpanda-only threshold to
        //     500 captures all of them without changing http-tier behavior.
        // Tier of renderer that produced fetch_result. We always escalate from
        // "below" — http and lightpanda → try chrome — but never re-call chrome
        // when chrome already produced the empty markdown (that would just churn).
        // Thresholds default to 100B (http) and 2000B (lightpanda); both are
        // overridable via [extraction] in server config so operators can tune
        // per-deployment without recompiling.
        let prior_renderer = fetch_result.rendered_with.as_deref();
        let retry_threshold = if prior_renderer == Some("lightpanda") {
            extraction_cfg.lightpanda_retry_threshold_bytes
        } else {
            extraction_cfg.http_retry_threshold_bytes
        };
        let md_bytes = data
            .markdown
            .as_deref()
            .map(|s| s.trim().len())
            .unwrap_or(0);
        // The caller's selector found nothing in the main content and was
        // answered from the page's chrome instead (a brand h1 in the header,
        // a footer paragraph). On a tier that runs no JS that is no better
        // than a miss: the real match may be client-rendered into the main
        // content, so it escalates like a thin body, is never stored, and a
        // render whose main content matches replaces it (`accept_js_retry`).
        let selector_outside_main = data
            .warnings
            .iter()
            .any(|w| w == crw_extract::SELECTOR_OUTSIDE_MAIN_CONTENT);
        let md_is_byte_thin = md_bytes < retry_threshold || selector_outside_main;
        let md_quality = data
            .markdown
            .as_deref()
            .map(crw_extract::quality::analyze_md_only);
        // A page whose markdown is mostly a serialized JSON blob is as unread as
        // an empty one: a renderer that ran out of budget before the app
        // mounted left the app's bootstrap data as the only text (LightPanda on
        // a notion.site page: ~1.5 MB of `{"feature_gates":…}`, where Chrome
        // renders the page). It has plenty of word-like tokens, so the score
        // alone passes it.
        let md_is_json_dump = data.markdown.as_deref().is_some_and(markdown_is_json_dump);
        let md_is_low_quality = md_quality
            .as_ref()
            .is_some_and(crw_extract::quality::is_low_quality)
            || md_is_json_dump;
        // `impersonated-http` belongs here for the same reason `http` does: it
        // executes no JS, so a 2xx whose markdown comes out empty is exactly
        // the gap this second-chance escalation exists to close. Leaving it out
        // would mean a page the auto hop cleared at the TLS layer, but whose
        // content is client-rendered, never reaches a browser from this layer
        // either.
        let used_low_tier = matches!(
            prior_renderer,
            Some("http")
                | Some("http_only_fallback")
                | Some("lightpanda")
                | Some("impersonated-http")
        );
        // Only escalate on 2xx here. Renderer-level (lib.rs) already handles
        // soft-block status codes (401/403/405/406/410/412/429/451/503) via its
        // own `is_auth_blocked` path; running another escalation from this layer
        // would just hit the same circuit breakers a second time and waste a
        // request budget. Our job here is the 2xx-with-empty-markdown gap that
        // the renderer's HTML-shape thinness heuristic doesn't catch.
        let should_escalate_status = (200..300).contains(&fetch_result.status_code);
        let escalation_eligible = effective_render_js != Some(false)
        && !needs_temp_fetcher
        // A signed scrape is the HTTP tier only: a browser render would go
        // out unsigned.
        && !req.web_bot_auth
        && !renderer.js_renderer_names().is_empty()
        && wants_page_markdown(&req.formats)
        // Never JS-render a PDF: even when parsing is disabled (`parsers: []`)
        // the document has no DOM to escalate into.
        && !crw_extract::pdf::is_document_content_type(fetch_result.content_type.as_deref());

        // Deliberately NOT `escalation_eligible`: being allowed to escalate is
        // not evidence that escalating happened. The escalation can be skipped
        // for budget, find no chrome tier, exhaust its ladder, or fail
        // outright, and each of those leaves the thin body in place. Storing a
        // thin page pins it for every later reader, so a thin page is simply
        // never stored.
        fetch_is_not_a_shell = !md_is_byte_thin;

        let escalate_for_quality = escalate_for_quality(
            md_is_byte_thin,
            md_is_low_quality,
            fetch_result.status_code,
            &fetch_result.html,
            fetch_result.content_type.as_deref(),
        );
        // A request whose JS ladder already failed comes back as an HTTP body
        // carrying the `js_escalation_failed:` warning. It looks exactly like a
        // low-tier result, so without this check we would re-run the whole
        // ladder that was just exhausted — a second HTTP fetch, a second full JS
        // attempt and a second extraction, on the same (already spent) deadline,
        // for a result that cannot differ.
        let js_ladder_exhausted = fetch_result
            .warning
            .as_deref()
            .is_some_and(|w| w.contains(crw_renderer::JS_ESCALATION_FAILED));
        // The renderer ladder enforces this same floor per tier; apply it one
        // layer up so we never DISPATCH an escalation that cannot run. `deadline`
        // is Copy and is the same one the first fetch already spent, so by this
        // point it is routinely near-exhausted — prod measured 432 of 536
        // escalations starting with <50ms of budget, which is where the
        // "JS escalation after empty markdown failed: Timeout after 1ms" lines
        // come from. Those attempts cannot succeed; they only burn a pool slot
        // and hide the real outcome behind a fabricated timeout.
        let escalation_budget = deadline.remaining();
        let has_escalation_budget = escalation_budget >= crw_renderer::MIN_TIER_BUDGET;
        // If the prior tier was lightpanda (returned 200 with thin/no content that
        // fooled the renderer-level thinness check), escalate to chrome, and when
        // this deployment runs no Chrome sidecar, to whatever stronger tier it does
        // have. Pinning the bare literal made the second case a dead end: the pool
        // rejects a name it does not hold outright, so the escalation failed on the
        // pin rather than on the page and a configured, healthy tier was never
        // reached. Chrome stays the first choice so a pool that holds it behaves
        // exactly as before, including for a host the preference learner has already
        // promoted to chrome; `auto_ladder_names` supplies the fallback and drops
        // the tiers the auto chain would not have entered by itself.
        // `None` means there is nothing above lightpanda, so the escalation is
        // skipped rather than dispatched: "auto" would re-render the same tier for
        // the same thin result, and a pin the pool cannot satisfy only produces a
        // misleading failure.
        // Otherwise (http tier), pass the caller's pin through, or `None` so
        // the chain decides and chrome is reached through the existing
        // failover path.
        let escalation_target: Option<&str> = if prior_renderer == Some("lightpanda") {
            renderer.lightpanda_escalation_target()
        } else {
            pinned
        };
        let has_escalation_target =
            escalation_target.is_some() || prior_renderer != Some("lightpanda");
        let should_escalate = (md_is_byte_thin || escalate_for_quality)
            && used_low_tier
            && !js_ladder_exhausted
            // The renderer ladder already spent every tier on this page and
            // condemned it as a wall. That used to arrive as an error and never
            // reached here, so it never paid for the second HTTP fetch and
            // browser render below; a verdict carried in its place must not
            // either. It matters when the kept body came from LightPanda.
            && fetch_result.block.is_none()
            && should_escalate_status
            && escalation_eligible
            && has_escalation_budget
            && has_escalation_target;
        if (md_is_byte_thin || escalate_for_quality)
            && used_low_tier
            && should_escalate_status
            && escalation_eligible
            && has_escalation_budget
            && !has_escalation_target
        {
            tracing::debug!(
                url = %LogUrl(&req.url),
                pool = ?renderer.auto_ladder_names(),
                "skipping JS escalation: no tier above lightpanda in this pool",
            );
            crw_renderer::attempts::set_round(2);
            crw_renderer::attempts::record_skip("chrome", "noTierAbove");
            // Say so on the response as well. The thin body ships as a
            // success, and without this line nothing tells the operator that
            // the deployment has no browser tier to render the page with.
            let skip_warning = "JS escalation skipped: no chrome tier is configured above \
                                lightpanda; add one for full SPA rendering"
                .to_string();
            effective_warning = Some(match effective_warning {
                Some(w) => format!("{w}; {skip_warning}"),
                None => skip_warning,
            });
        }
        if (md_is_byte_thin || escalate_for_quality)
            && used_low_tier
            && should_escalate_status
            && escalation_eligible
            && !has_escalation_budget
        {
            tracing::debug!(
                url = %LogUrl(&req.url),
                remaining_ms = escalation_budget.as_millis() as u64,
                min_ms = crw_renderer::MIN_TIER_BUDGET.as_millis() as u64,
                "skipping JS escalation: not enough deadline left to attempt it",
            );
            crw_renderer::attempts::set_round(2);
            crw_renderer::attempts::record_skip(escalation_target.unwrap_or("chrome"), "budget");
        }
        if should_escalate {
            let quality_score_before = md_quality.as_ref().map(|q| q.score);
            tracing::info!(
                url = %LogUrl(&req.url),
                status = fetch_result.status_code,
                html_len = fetch_result.html.len(),
                prior = prior_renderer,
                target = escalation_target,
                md_bytes,
                quality_score_before = ?quality_score_before,
                escalate_for_quality,
                "empty markdown after fetch, escalating to JS renderer",
            );
            // Every attempt from here on belongs to the escalation round.
            crw_renderer::attempts::set_round(2);
            let mut round: u8 = 2;
            let mut target = escalation_target;
            loop {
                let mut retry_past_lightpanda: Option<&str> = None;
                // Carries the opt-in bit: a request that opted into the metered
                // tier keeps it when its thin first answer escalates into a wall.
                let escalation = renderer
                    .fetch_hinted(
                        &req.url,
                        &req.headers,
                        Some(true),
                        req.wait_for,
                        target,
                        false,
                        req.cloak_allowed.unwrap_or(false),
                        deadline,
                    )
                    .await
                    .map_err(|e| e.to_string())
                    // A render the ladder condemned as a wall is not a page to
                    // accept. It used to arrive as an error, which the `Err` arm
                    // below answers by keeping the original body and its own
                    // verdict, so it goes there.
                    .and_then(|js| match js.block {
                        Some(wall) => Err(wall.reason),
                        None => Ok(js),
                    });
                match escalation {
                    Ok(mut js_fetch) => {
                        // Accept JS result even if status >= 400, as long as it produced
                        // real content. Anti-bot/UA-detection sites frequently return a
                        // 4xx code while still serving the actual page body — the status
                        // is a soft signal, not a content gate.
                        let js_status = js_fetch.status_code;
                        let js_warning = derive_target_warning(&js_fetch);
                        if let Ok(js_data) =
                            crate::extract_pool::extract_offloaded(build_owned_extract_input(
                                &js_fetch,
                                req,
                                extraction_cfg,
                                debug_enabled,
                                debug_sink.clone(),
                            ))
                            .await
                        {
                            let js_md_len = js_data
                                .markdown
                                .as_deref()
                                .map(|s| s.trim().len())
                                .unwrap_or(0);
                            let js_md_quality = js_data
                                .markdown
                                .as_deref()
                                .map(crw_extract::quality::analyze_md_only);
                            let js_score = js_md_quality.as_ref().map(|q| q.score).unwrap_or(0.0);
                            let before_score = md_quality.as_ref().map(|q| q.score).unwrap_or(0.0);
                            let http_was_thin = md_is_byte_thin;
                            let js_floor =
                                if js_fetch.rendered_with.as_deref() == Some("lightpanda") {
                                    extraction_cfg.lightpanda_retry_threshold_bytes
                                } else {
                                    extraction_cfg.http_retry_threshold_bytes
                                };
                            let accept = accept_js_retry(JsRetry {
                                prior_renderer,
                                prior_outside_main: selector_outside_main,
                                js_outside_main: js_data
                                    .warnings
                                    .iter()
                                    .any(|w| w == crw_extract::SELECTOR_OUTSIDE_MAIN_CONTENT),
                                prior_was_thin: http_was_thin,
                                prior_floor: retry_threshold,
                                prior_is_json_dump: md_is_json_dump,
                                prior_text_score: if md_is_json_dump {
                                    data.markdown
                                        .as_deref()
                                        .map(|md| {
                                            crw_extract::quality::analyze_md_only(
                                                &markdown_without_json_lines(md),
                                            )
                                            .score
                                        })
                                        .unwrap_or(0.0)
                                } else {
                                    before_score
                                },
                                before_score,
                                js_status,
                                js_md_len,
                                js_floor,
                                js_score,
                                js_is_json_dump: js_data
                                    .markdown
                                    .as_deref()
                                    .is_some_and(markdown_is_json_dump),
                            });
                            if accept {
                                crw_renderer::attempts::set_served_round(round);
                                // Remember which tier really produced the body, so
                                // the entry assembled after the swap below can say
                                // so. Without it a replay reports the discarded
                                // tier, `used_low_tier` turns true, and every hit
                                // re-runs this escalation: the exact cost the cache
                                // exists to remove.
                                escalated_renderer = Some((
                                    js_fetch.rendered_with.clone(),
                                    js_fetch.render_decision.clone(),
                                ));
                                body_content_type = js_fetch.content_type.clone();
                                data = js_data;
                                // The escalation re-rendered via CDP, so a screenshot (if
                                // requested) lives on `js_fetch`, not the original low-tier
                                // `fetch_result`. Carry it over so it isn't dropped.
                                fetch_result.screenshot = js_fetch.screenshot.take();
                                // Same for what the actions did: the swapped-in body is
                                // the one they ran on.
                                fetch_result.actions = js_fetch.actions.take();
                                // Same for the matched responses: the discarded tier's
                                // must not be returned.
                                fetch_result.network = std::mem::take(&mut js_fetch.network);
                                // And how its cookie banner step ended.
                                fetch_result.cookie_consent = js_fetch.cookie_consent;
                                // Same for the body: `classify_block` below reads
                                // `fetch_result.html`, and leaving the DISCARDED tier's
                                // shell there means a challenge we just solved still
                                // carries `_cf_chl_opt` into CF_STRONG_MARKERS — which
                                // runs ahead of the markdown guard and would clear the
                                // page this escalation just recovered.
                                // `content_type` is deliberately NOT swapped: every
                                // browser tier hardcodes it to `None`, and it is read
                                // later for `data.content_type`.
                                fetch_result.html = std::mem::take(&mut js_fetch.html);
                                // Replace the original "Target returned 4xx" with the JS
                                // fetch's warning (which is None for a clean 2xx render),
                                // so a successful escalation doesn't leak the original
                                // soft-block status into the response top-level warning.
                                effective_warning = js_warning;
                                tracing::info!(
                                    url = %LogUrl(&req.url),
                                    from_status = fetch_result.status_code,
                                    to_status = js_status,
                                    md_len = js_md_len,
                                    quality_score_before = before_score,
                                    quality_score_after = js_score,
                                    "JS escalation recovered content",
                                );
                            } else {
                                crw_renderer::attempts::reject_accepted_in_round(
                                    round,
                                    "notBetter",
                                );
                                // The ladder stopped at LightPanda because it accepted
                                // that body, so nothing above it ever rendered the page.
                                // Give the tier above one chance before shipping the
                                // body that warranted this escalation. Not for a caller
                                // pin, which means that tier and no other. Only when
                                // LightPanda's render shows more text than the first
                                // fetch: the same text means the page does not depend
                                // on JavaScript, and Chrome has nothing to add.
                                if round == 2
                                    && escalation_target.is_none()
                                    && js_fetch.rendered_with.as_deref() == Some("lightpanda")
                                    && rendered_text_grew(&fetch_result.html, &js_fetch.html)
                                {
                                    retry_past_lightpanda = renderer.lightpanda_escalation_target();
                                }
                            }
                            if !accept && (!http_was_thin || selector_outside_main) {
                                // Logged even when the JS body is under its floor:
                                // that rejection used to be silent, which hid every
                                // short-but-better browser render.
                                tracing::info!(
                                    url = %LogUrl(&req.url),
                                    before = before_score,
                                    after = js_score,
                                    md_bytes,
                                    js_md_len,
                                    js_floor,
                                    "JS retry returned worse-quality markdown ({before_score} -> {js_score}), keeping HTTP",
                                );
                            }
                        } else {
                            crw_renderer::attempts::reject_accepted_in_round(
                                round,
                                "extractFailed",
                            );
                        }
                    }
                    Err(e) => {
                        // A wall the escalation ran into, or a failed ladder: no
                        // round-2 body was used.
                        crw_renderer::attempts::reject_accepted_in_round(round, "blocked");
                        tracing::warn!(
                            url = %LogUrl(&req.url),
                            "JS escalation after empty markdown failed: {e}",
                            e = LogErr(&e),
                        );
                        // Surface the failure on the response too, not just the log:
                        // otherwise a renderer that's configured but unreachable (e.g.
                        // connection refused) silently returns success:true with thin
                        // HTTP-only markdown and no signal to the caller.
                        // Round 3 only retries past a LightPanda body already judged;
                        // the response is the one round 2 would have shipped.
                        if round == 2 {
                            let js_fail_warning = format!("JS escalation failed: {e}");
                            effective_warning = Some(match effective_warning {
                                Some(w) => format!("{w}; {js_fail_warning}"),
                                None => js_fail_warning,
                            });
                        }
                    }
                }
                let Some(next) = retry_past_lightpanda else {
                    break;
                };
                crw_renderer::attempts::set_round(3);
                if deadline.remaining() < crw_renderer::MIN_TIER_BUDGET {
                    crw_renderer::attempts::record_skip(next, "budget");
                    break;
                }
                tracing::info!(
                    url = %LogUrl(&req.url),
                    target = next,
                    "LightPanda escalation was not better, retrying with the tier above",
                );
                round = 3;
                target = Some(next);
            }
        }
        data
    };
    // ROOT-CAUSE: classify the anti-bot outcome ONCE here, at the shared choke,
    // and stamp a typed verdict onto ScrapeData so v1/v2/crawl/batch inherit one
    // decision. Runs before the summary-mode markdown strip below (~L620) so the
    // recovered markdown is still populated for the anti-over-trigger guard.
    //
    // Two possible sources, one verdict. `classify_block` reads the body and can
    // NAME the vendor (cloudflare, datadome, ...), which the SaaS routing
    // registry learns cloak-needing hosts from, so a named verdict always wins.
    // Its `structural_failure` verdict does not: that means "we fetched a page
    // and there was nothing usable in it", a weaker claim than the renderer's
    // own "this is a wall no tier could clear", and it would route the page to
    // the `http_error` branch of `routes/scrape.rs` instead of `anti_bot`.
    //
    // `fetch_result.block` is set only by the renderer: at the ladder tail for
    // a wall no tier could clear, or at the PDF gate when it skipped a ladder no
    // browser could help (see `FetchResult.block`). The ladder's wall used to be
    // raised as an error that the server mapped to 502.
    let classified = classify_block(
        fetch_result.status_code,
        fetch_result.content_type.as_deref(),
        &fetch_result.html,
        data.markdown.as_deref(),
        // Captured responses are a result too: an SPA shell whose data came
        // back is not a structural failure (never a vendor block).
        screenshot_attempted(fetch_result.screenshot.is_some(), &data.warnings)
            || !fetch_result.network.is_empty(),
        extraction_cfg.http_retry_threshold_bytes,
        &fetch_result.url,
        fetch_result.final_url.as_deref(),
    );
    data.block = match (classified, fetch_result.block.clone()) {
        (Some(c), Some(carried)) if c.vendor == STRUCTURAL_FAILURE_VENDOR => Some(carried),
        (Some(c), _) => Some(c),
        (None, carried) => carried,
    };
    data.unclearable_wall = fetch_result.block.is_some();

    // Absolute link and image URLs in the markdown, now that every verdict that
    // measures it has run. The chunks were cut from the relative markdown, so
    // they are rebuilt from the rewritten one rather than patched piecemeal.
    // Resolved against the URL `metadata.url` reports, so the links agree with
    // it on a live scrape and on a cache replay alike.
    let body_url = fetch_result
        .final_url
        .as_deref()
        .unwrap_or(&fetch_result.url);
    // The same HTML-or-not call extract made on the body it was given.
    let body_is_html = crw_core::is_html_like_content_type(body_content_type.as_deref());
    if absolutize_body_links(&mut data, &fetch_result.html, body_url, body_is_html)
        && let Some(strategy) = req.chunk_strategy.as_ref()
    {
        data.chunks = data.markdown.as_deref().and_then(|md| {
            crw_extract::chunk_markdown(
                md,
                strategy,
                req.query.as_deref(),
                req.filter_mode.as_ref(),
                req.top_k,
            )
        });
    }

    // ---- browser actions: verdict ----
    //
    // A wall or an origin error page is the truer answer and keeps its own
    // verdict: the actions could not have meant anything on it. Otherwise the
    // body must be one the actions actually ran on. A body with no outcome came
    // from a path that never drove a page (a PDF, an HTTP fallback); returning
    // it as success would hand back the first page the caller asked us to get
    // past, which is exactly the silent partial result of issue #658.
    if has_actions && data.block.is_none() && data.http_error().is_none() {
        match fetch_result.actions.take() {
            Some(outcome) => {
                if let Some(failed) = outcome.failed {
                    return Err(crw_core::error::CrwError::ActionFailed(failed));
                }
                data.warnings.extend(outcome.skipped);
            }
            None => {
                return Err(crw_core::error::CrwError::ActionFailed(
                    "the actions did not run: this page was not served by a browser tier \
                     that can drive it"
                        .into(),
                ));
            }
        }
    }
    // The URL actually read, for `/v2`'s Firecrawl-compatible `metadata.url`.
    // Stamped unconditionally, NOT gated on `redirect_is_material`: that gate
    // exists to decide whether a redirect is worth WARNING about (it ignores a
    // bare http→https or trailing-slash hop), and Firecrawl reports the final
    // URL whether or not the hop was interesting.
    data.metadata.final_url = fetch_result.final_url.clone();
    // How the cookie banner step ended: present only on a `dismissCookies`
    // render. A banner that stayed up is a warning, never a failed scrape.
    data.metadata.cookie_consent = fetch_result.cookie_consent;
    if fetch_result.cookie_consent == Some(crw_core::types::CookieConsent::Failed) {
        data.warnings
            .push("cookie banner could not be dismissed".to_string());
    }

    // Surface redirect mismatch as warning. Helps detect cases like
    // northernair.ca/history.htm silently 302'ing to the homepage — extraction
    // looks "successful" but the user got the wrong page.
    if let Some(final_url) = fetch_result.final_url.as_deref()
        && redirect_is_material(&fetch_result.url, final_url)
    {
        let warning = format!("redirected_to: {final_url}");
        if !data.warnings.iter().any(|w| w == &warning) {
            data.warnings.push(warning);
        }
    }

    // Merge target warning with any extraction warning (e.g. orphan chunk params).
    data.warning = match (effective_warning, data.warning) {
        (Some(w1), Some(w2)) => Some(format!("{w1}; {w2}")),
        (Some(w), None) | (None, Some(w)) => Some(w),
        (None, None) => None,
    };

    // ---- page cache: commit ----
    //
    // Here rather than at the fetch site, because only now is it known whether
    // the page is worth replaying: the JS escalation has run and the anti-bot
    // verdict is stamped. Here rather than at the end, because the LLM legs
    // below can fail and the caller who retries ten seconds later should not
    // pay for the fetch again.
    let escalated = escalated_renderer.is_some();
    if let Some(key) = cache_key.as_ref() {
        // Assemble the entry rather than storing whichever struct is lying
        // around. An accepted escalation lends only its body to `fetch_result`,
        // so the merged view is what a fresh request returns; the renderer
        // identity is corrected to the tier that really produced the body,
        // which is both true and what stops a replay from escalating again.
        //
        // This also runs when the base fetch was a HIT: an escalation on top of
        // a stale thin entry has just produced a better page, and writing it
        // back is the only thing that can unstick that entry before its TTL.
        let candidate = match escalated_renderer.take() {
            Some((rendered_with, render_decision)) => {
                let mut merged = fetch_result.clone();
                merged.rendered_with = rendered_with;
                merged.render_decision = render_decision;
                // An escalated page came through a browser, so it is never the
                // PDF branch and never carries raw bytes.
                merged.raw_bytes = None;
                Some(merged)
            }
            None => cache_candidate.take(),
        };
        let worth_replaying = candidate.as_ref().is_some_and(|candidate| {
            (200..300).contains(&candidate.status_code)
            // A partial DOM snapshotted on budget expiry is a 200 with a body.
            && !candidate.truncated
            && !candidate.deadline_exceeded
            // A challenge page is also a 200 with a body. Caching one would
            // serve the wall to everyone and fight the clearance ladder.
            && data.block.is_none()
            && data.http_error().is_none()
            // Gated on the markdown PRODUCED, not the format requested: an
            // extract request asks only for `json` yet computes markdown
            // internally, and that is the path this feature exists for.
            && data.markdown.as_deref().is_some_and(|md| !md.trim().is_empty())
            // A thin body is treated as an unrendered shell whatever the
            // request asked for: pinning one would serve it to every later
            // reader for the whole window.
            && fetch_is_not_a_shell
        });
        // Firecrawl's write switch. Reads stay allowed: the field is about what
        // we keep, not about what we may reuse.
        if let (true, Some(candidate)) = (
            worth_replaying && req.store_in_cache != Some(false),
            candidate,
        ) {
            // The WRITER's bucket, measured now rather than before the fetch. A
            // request can start with a minute and still reach the escalation
            // decision with nothing left, and it is that remainder, not the
            // starting budget, that decided which tier produced this page.
            let writer_bucket = page_cache::budget_bucket(deadline.remaining().as_millis() as u64);
            page_cache::store(key.clone(), candidate, writer_bucket, fetched_at).await;
        }
    }
    // A hit that then escalated returned a body fetched live milliseconds ago,
    // so it is not a cached answer however it started.
    data.cached = from_cache && !escalated;
    // What the page cost in residential bytes: everything the sidecar
    // reported to this scrape (`scrape_url` always scopes a page), attempts
    // whose body was not kept included. A replay spent nothing.
    data.residential_bytes = if data.cached {
        None
    } else {
        crw_renderer::current_cloak_page().and_then(|p| p.reported())
    };

    // Phase 4: LLM structured extraction
    // Merge Firecrawl-compatible extract.schema into json_schema if not already set.
    let effective_schema = req
        .json_schema
        .as_ref()
        .or_else(|| req.extract.as_ref().and_then(|e| e.schema.as_ref()));
    // Optional natural-language extraction instruction (`extract.prompt`). Works
    // alone — the LLM infers the output shape — or alongside a schema to steer
    // which fields get filled.
    let effective_prompt = req
        .extract
        .as_ref()
        .and_then(|e| e.prompt.as_deref())
        .filter(|p| !p.trim().is_empty());

    // Build BYOK LlmConfig once; reused by structured JSON + summary paths.
    let byok_config = build_byok_llm_config(req, llm_config);
    let effective_llm = byok_config.as_ref().or(llm_config);

    // `basis` is defined per schema leaf and rides the structured-extraction
    // call. Asking for it anywhere else is a caller mistake, not a no-op: fail
    // loudly rather than return a response with a silently absent `basis`.
    if req.basis && !formats_include_json(&req.formats) {
        return Err(crw_core::error::CrwError::InvalidRequest(
            "'basis' (per-field evidence) requires formats to include 'json'.".into(),
        ));
    }

    // Never send a wall or an origin error page to the model. The verdict is
    // already stamped above and every surface turns it into a failure, so any LLM
    // work below is billed to us by the provider and to nobody by us — an extract
    // job over a walled domain used to make one real call per URL and report zero
    // tokens.
    let unusable = data.block.is_some() || data.http_error().is_some();
    if formats_include_json(&req.formats) && !unusable {
        // A schema OR a prompt is enough to run structured extraction.
        if effective_schema.is_none() && effective_prompt.is_none() {
            return Err(crw_core::error::CrwError::InvalidRequest(
                "Structured extraction (formats: json/extract) requires a 'jsonSchema' field or an extraction 'prompt'.".into()
            ));
        }
        let Some(llm) = effective_llm else {
            return Err(crw_core::error::CrwError::ExtractionError(
                "JSON extraction requested but no LLM configured. Either set [extraction.llm] in server config, or pass 'llmApiKey' in the request body.".into()
            ));
        };
        let md = data.markdown.as_deref().unwrap_or("");
        // Evidence is emitted per top-level scalar property of the caller's
        // schema, so a prompt-only extraction (no schema) has nothing to attach
        // it to. Reject rather than degrade to an empty `basis`.
        let extraction = if req.basis {
            let Some(schema) = effective_schema else {
                return Err(crw_core::error::CrwError::InvalidRequest(
                    "'basis' (per-field evidence) requires a 'jsonSchema'; it is emitted per schema property, so a prompt-only extraction has no fields to attribute.".into()
                ));
            };
            // The document the server actually read, after redirects. This is
            // the url the citations carry and the one the model is shown; its
            // own echoed string is only ever compared, never surfaced.
            let doc_url = fetch_result
                .final_url
                .as_deref()
                .unwrap_or(&fetch_result.url)
                .to_string();
            crw_extract::structured::extract_structured_with_basis(
                md,
                schema,
                effective_prompt,
                llm,
                None,
                &doc_url,
            )
            .await
        } else {
            crw_extract::structured::extract_structured_with_usage(
                md,
                effective_schema,
                effective_prompt,
                llm,
                None,
            )
            .await
        };
        match extraction {
            Ok(result) => {
                data.json = Some(result.value);
                if req.basis {
                    data.basis = Some(result.basis);
                    data.basis_warnings = result.basis_warnings;
                    data.llm_input_hash = result.llm_input_hash;
                }
                // ACCUMULATE, never overwrite. A request can ask for json AND
                // summary, and change tracking can add a judge on top: three
                // separate model calls. Keeping only the first one made the others
                // invisible to the SaaS, which prices off this field — we paid the
                // provider for calls we never billed.
                crw_core::types::LlmUsage::accumulate(&mut data.llm_usage, result.usage);
            }
            Err(e) => {
                tracing::error!("Structured extraction failed: {e}");
                return Err(e);
            }
        }
    }

    // Same reason as the json branch above: neither is summarizable content.
    if formats_include_summary(&req.formats) && !unusable {
        let Some(llm) = effective_llm else {
            return Err(crw_core::error::CrwError::ExtractionError(
                "Summary format requires an LLM config. Either set [extraction.llm] in server config, or pass 'llmApiKey' in the request body.".into()
            ));
        };
        // Markdown is computed internally even if not in `formats`; if the
        // caller asked only for `summary`, the markdown is the input to the
        // LLM but is not surfaced in the response (see strip below).
        let md_owned = data.markdown.clone().unwrap_or_default();
        // The summary waits for what is left of the request, not a fixed 30 s.
        let llm = &LlmConfig {
            deadline: Some(deadline),
            ..llm.clone()
        };
        match crw_extract::summary::summarize(
            &md_owned,
            llm,
            req.summary_prompt.as_deref(),
            req.max_content_chars,
        )
        .await
        {
            Ok(result) => {
                data.summary = Some(result.content);
                crw_core::types::LlmUsage::accumulate(&mut data.llm_usage, result.usage);
                if let Some(w) = result.warning {
                    data.warnings.push(w);
                }
            }
            Err(e) => {
                tracing::warn!("Summary generation failed: {e}");
                data.warnings.push(format!("summary failed: {e}"));
            }
        }
    }

    // After the summary leg and before the strip below, so a request asking for
    // both gives the question the full page.
    if formats_include_question(&req.formats) && !unusable {
        let Some(llm) = effective_llm else {
            return Err(crw_core::error::CrwError::ExtractionError(
                "Question format requires an LLM config. Either set [extraction.llm] in server config, or pass 'llmApiKey' in the request body.".into()
            ));
        };
        crate::question::run_question_leg(&mut data, req, llm, Some(deadline)).await?;
    }

    // Drain the per-request debug sink into ScrapeData. The sink is the
    // last shared owner at this point — extract() returned, dropping its
    // clone — so try_unwrap should succeed; if a stray clone is alive we
    // fall back to a clone of the inner Vec.
    if let Some(sink) = debug_sink {
        // Each extract() call dropped its clone of the Arc, so by this
        // point we hold the only reference and can unwrap cheaply.
        let extraction = match Arc::try_unwrap(sink) {
            Ok(mu) => mu.into_inner().unwrap_or_default().into_extraction(),
            Err(_) => crw_core::types::DebugExtraction::default(),
        };
        data.debug_extraction = Some(extraction);
    }

    // Surface the fetched content type so change-tracking (here and on the
    // crawl path) can hash binary/non-text content rather than diff it.
    // An office document keeps the type its parse found: the fetch only knew
    // it as an internal candidate label, which must never reach a caller.
    if fetch_result.content_type.as_deref() != Some(crw_extract::pdf::OFFICE_CANDIDATE) {
        data.content_type = fetch_result.content_type.clone();
    }

    // A partial-DOM snapshot (navigation budget elapsed) extracts to usable but
    // incomplete content. Carry the flag out so callers that bound the scrape
    // budget — `/v1/search` enrichment above all — can observe truncation
    // instead of mistaking it for a thin page.
    data.truncated = fetch_result.truncated;

    // ...but a truncated render that extracted to NOTHING is not incomplete
    // content, it is no content. The navigation budget expired mid-load and the
    // partial DOM held nothing extractable, so a 200 here bills the caller for a
    // blank document and reads as "this page is empty" when the truth is "we ran
    // out of time" — two states the caller cannot tell apart, and only one of
    // which they can fix (by raising `timeout`). Measured on prod 2026-07-24:
    // 4 of 26 truncated scrapes shipped 0 bytes as a billed success.
    //
    // Scoped deliberately: only when markdown was ASKED FOR (a `rawHtml`/`links`
    // caller can still use a partial DOM) and only when it is entirely empty.
    // A thin-but-present body stays a success — that is a judgment call about
    // quality, not a missing answer, and taking it would risk recall.
    // No renderer can fix a dead origin, so this is a failure rather than a page.
    // `TargetUnreachable` maps to 422, which the SaaS already refunds — the same
    // request currently costs a credit and reports success.
    if is_cdn_origin_error(fetch_result.status_code) {
        tracing::warn!(
            url = %LogUrl(&req.url),
            status = fetch_result.status_code,
            elapsed_ms = fetch_result.elapsed_ms,
            "CDN could not reach the origin; failing instead of billing its error page",
        );
        return Err(crw_core::error::CrwError::TargetUnreachable(format!(
            "the site's own server did not respond (HTTP {} from its CDN)",
            fetch_result.status_code
        )));
    }

    // Set when the origin served an empty document (see the branch below): no
    // content, so nothing downstream may spend model calls on it.
    let mut empty_document = false;
    if is_empty_truncated_render(data.truncated, &req.formats, data.markdown.as_deref()) {
        // A named vendor shell is not a wall verdict on the ladder result, by design
        // (its recovery arms read the body back), so a block page that no tier
        // cleared reaches here as a body only. The renderer did judge it though:
        // every browser answer that was a vendor block is on the attempt chain,
        // and that is the corroboration `wall_explains_empty_render` asks for.
        let browser_saw_vendor_wall = crw_renderer::attempts::REQUEST_RENDER_ATTEMPTS
            .try_with(|r| r.snapshot())
            .unwrap_or_default()
            .iter()
            .any(|a| a.reason.as_deref() == Some("vendorBlock"));
        if wall_explains_empty_render(
            data.block.as_ref(),
            fetch_result.block.is_some() || browser_saw_vendor_wall,
            fetch_result.status_code,
        ) {
            // Nothing came back because the site answered with a wall, not
            // because the page was slow. Report it the way an untruncated wall
            // is reported, so the caller is told a retry will not help instead of
            // to raise its timeout. `unclearable_wall` is what keeps `/v2` from
            // turning a walled 4xx into a billed document.
            tracing::warn!(
                url = %LogUrl(&req.url),
                status = fetch_result.status_code,
                elapsed_ms = fetch_result.elapsed_ms,
                "render budget expired on a wall with no extractable content; reporting the wall",
            );
            data.unclearable_wall = true;
        } else if selector_explains_empty_render(
            fetch_result.budget_settled,
            !crw_renderer::detector::looks_like_thin_html(&fetch_result.html),
            &data.warnings,
        ) {
            tracing::info!(
                url = %LogUrl(&req.url),
                elapsed_ms = fetch_result.elapsed_ms,
                "selector matched nothing on a settled render; answering the miss, not a timeout",
            );
        } else if status_wall_explains_empty_render(
            data.block.is_some(),
            fetch_result.budget_settled,
            fetch_result.status_code,
        ) {
            tracing::warn!(
                url = %LogUrl(&req.url),
                status = fetch_result.status_code,
                elapsed_ms = fetch_result.elapsed_ms,
                "origin refused with a wall status on a settled render; reporting it, not a timeout",
            );
            data.unclearable_wall = true;
        } else if let Some(status) = origin_served_empty_document(
            &crw_renderer::attempts::REQUEST_RENDER_ATTEMPTS
                .try_with(|r| r.snapshot())
                .unwrap_or_default(),
            &fetch_result.html,
        ) {
            tracing::warn!(
                url = %LogUrl(&req.url),
                status,
                elapsed_ms = fetch_result.elapsed_ms,
                "origin served an empty document to every tier; reporting no content, not a timeout",
            );
            data.block = Some(BlockOutcome {
                vendor: STRUCTURAL_FAILURE_VENDOR.to_string(),
                reason: format!("the page returned an empty document: HTTP {status} with no body"),
            });
            empty_document = true;
        } else if no_tier_reached_origin(
            &crw_renderer::attempts::REQUEST_RENDER_ATTEMPTS
                .try_with(|r| r.snapshot())
                .unwrap_or_default(),
        ) {
            // budget.ny.gov resets every client from every egress: nothing timed
            // out and most of the deadline was left, so a `Timeout` told the
            // caller to raise a timeout that cannot help. Same answer a pinned
            // browser tier gives for the same origin.
            tracing::warn!(
                url = %LogUrl(&req.url),
                elapsed_ms = fetch_result.elapsed_ms,
                "every tier failed to connect; reporting a renderer error, not a timeout",
            );
            return Err(crw_core::error::CrwError::RendererError(
                "the site closed or refused the connection on every renderer tier".to_string(),
            ));
        } else {
            tracing::warn!(
                url = %LogUrl(&req.url),
                elapsed_ms = fetch_result.elapsed_ms,
                "render budget expired with no extractable content; failing instead of billing an empty page",
            );
            // The caller's budget, not `elapsed_ms`: that is when the partial render
            // was taken (about 2.5s into a 30s request), and reporting it told callers
            // their `timeout` had been ignored.
            return Err(crw_core::error::CrwError::Timeout(deadline.requested_ms()));
        }
    }

    // `summary` and `question` read markdown that is computed internally when
    // the caller did not ask for it; strip it once both legs have run and
    // the empty-render check above has read it. Gated on `unusable` like the
    // legs, so a summary-only 404 keeps its markdown.
    if (formats_include_summary(&req.formats) || formats_include_question(&req.formats))
        && !unusable
        && !req.formats.contains(&OutputFormat::Markdown)
    {
        data.markdown = None;
    }

    // Past the last decision that reads `data.truncated` (the refund above): a
    // render whose budget fired after the page had settled is complete, so it
    // must not be labelled partial. Display only.
    data.truncated &= !fetch_result.budget_settled;

    // Wrap the raw base64 screenshot in a `data:image/<format>;base64,` URL
    // exactly once, here, so both v1 and v2 responses are identical (D8).
    // FetchResult keeps the raw b64.
    data.screenshot = fetch_result
        .screenshot
        .as_deref()
        .map(|b| screenshot_data_url(req.screenshot_format.unwrap_or_default(), b));
    // `Some` (possibly empty) exactly when asked; a wall clears it later with
    // the rest of the body (`ScrapeData::clear_body`).
    if req.formats.contains(&OutputFormat::Network) {
        data.network = Some(std::mem::take(&mut fetch_result.network));
    }

    // ── Change tracking (monitor) ──────────────────────────────────────────
    // Activated by the `"changeTracking"` format string; options ride on the
    // sibling `change_tracking` field. The diff is computed against the
    // caller-supplied `previous` snapshot — opencore stores nothing. The LLM
    // judge is opt-in and runs below: it requires `goal` + `judgeEnabled: true`.
    // Never diff a wall no renderer tier could clear. It used to stop before
    // this phase as an error, and it is `success:false` on every surface, so its
    // diff is never read, while json-mode tracking and the meaningful-change
    // judge below are real model calls on a request nobody is charged for.
    //
    // Keyed on `unclearable_wall`, not on `block`: a 4xx page `classify_block`
    // labelled is still a billed `success:true` document on `/v2`, and it has
    // always had its change tracking (and the judge's `llmUsage`) there.
    // An empty document stops here too: it also used to end as an error before
    // this phase, and it has no content to diff or judge.
    if req.formats.contains(&OutputFormat::ChangeTracking)
        && !data.unclearable_wall
        && !empty_document
    {
        let Some(ct_opts) = &req.change_tracking else {
            return Err(crw_core::error::CrwError::InvalidRequest(
                "formats includes 'changeTracking' but no 'changeTracking' options were provided."
                    .into(),
            ));
        };
        let wants_json = ct_opts.modes.contains(&ChangeTrackingMode::Json);

        // For json / mixed mode, extract the tracked fields using the
        // changeTracking schema (independent of the top-level `json` format).
        let mut current_json: Option<serde_json::Value> = None;
        if wants_json {
            match (ct_opts.schema.as_ref(), effective_llm) {
                (Some(schema), Some(llm)) => {
                    let md = data.markdown.as_deref().unwrap_or("");
                    match crw_extract::structured::extract_structured_with_usage(
                        md,
                        Some(schema),
                        None,
                        llm,
                        None,
                    )
                    .await
                    {
                        Ok(result) => {
                            current_json = Some(result.value);
                            // ACCUMULATE, never overwrite-if-empty. This is a
                            // second structured call, independent of the
                            // top-level `json` format, so a request asking for
                            // both ran two models and dropped the second one's
                            // tokens on the floor. The SaaS bills off these
                            // counts, so the difference was unbilled work.
                            crw_core::types::LlmUsage::accumulate(
                                &mut data.llm_usage,
                                result.usage,
                            );
                        }
                        Err(e) => return Err(e),
                    }
                }
                (None, _) => {
                    return Err(crw_core::error::CrwError::InvalidRequest(
                        "changeTracking json mode requires a 'schema' describing the fields to track.".into(),
                    ));
                }
                (Some(_), None) => {
                    return Err(crw_core::error::CrwError::ExtractionError(
                        "changeTracking json mode requires an LLM config. Set [extraction.llm] or pass 'llmApiKey'.".into(),
                    ));
                }
            }
        }

        let md = data.markdown.as_deref().unwrap_or("");
        let started = std::time::Instant::now();
        let mut result = crw_diff::compute_change_tracking(
            ct_opts,
            md,
            current_json.as_ref(),
            data.content_type.as_deref(),
        );

        // Observability: diff duration + retained snapshot size, by mode.
        let mode = change_tracking_mode_label(ct_opts, data.content_type.as_deref());
        let m = crw_core::metrics::metrics();
        m.change_tracking_duration_seconds
            .with_label_values(&[mode])
            .observe(started.elapsed().as_secs_f64());
        if let Some(snap) = &result.snapshot {
            let bytes = snap.markdown.as_ref().map(|s| s.len()).unwrap_or(0)
                + snap.json.as_ref().map(|j| j.to_string().len()).unwrap_or(0);
            m.change_tracking_snapshot_bytes
                .with_label_values(&[mode])
                .observe(bytes as f64);
        }

        // ── Meaningful-change judge (opt-in) ──────────────────────────────
        // Runs only on a changed page that produced a diff (excludes binary
        // and first-observation pages), when a goal is set and judging is
        // enabled. Judge failure never fails the scrape — it degrades to no
        // judgment plus a warning. opencore does no credit math; the SaaS
        // bills a flat +1 credit per judged changed page.
        if result.status == crw_core::types::ChangeStatus::Changed
            && result.diff.is_some()
            && req.judge_enabled == Some(true)
            && let Some(goal) = req.goal.as_deref().map(str::trim).filter(|g| !g.is_empty())
        {
            let has_json = ct_opts.modes.contains(&ChangeTrackingMode::Json);
            let diff_text = result.diff.as_ref().and_then(|d| d.text.as_deref());
            // Only the per-field json map (json/mixed) is a useful judge input;
            // the gitDiff-only AST under diff.json is not field-level changes.
            let json_diff = if has_json {
                result.diff.as_ref().and_then(|d| d.json.as_ref())
            } else {
                None
            };
            match effective_llm {
                Some(llm) => {
                    match crw_extract::judge::judge_change(goal, diff_text, json_diff, llm, None)
                        .await
                    {
                        Ok(judgment) => {
                            m.judge_calls_total.with_label_values(&["ok"]).inc();
                            if let Some(u) = &judgment.llm_usage {
                                m.judge_tokens_total
                                    .with_label_values(&["input"])
                                    .inc_by(u.input_tokens as u64);
                                m.judge_tokens_total
                                    .with_label_values(&["output"])
                                    .inc_by(u.output_tokens as u64);
                            }
                            // The judge is a real model call. Its tokens only ever
                            // reached Prometheus, so the SaaS — which prices off
                            // data.llm_usage — never saw them: a judged page either
                            // billed nothing for the judge, or (with no other leg
                            // to report usage) fell back to charging the whole
                            // worst-case reserve. Fold it in like every other leg.
                            crw_core::types::LlmUsage::accumulate(
                                &mut data.llm_usage,
                                judgment.llm_usage.clone(),
                            );
                            result.judgment = Some(judgment);
                        }
                        Err(e) => {
                            m.judge_calls_total.with_label_values(&["error"]).inc();
                            // Provider and model as fields; the provider's HTTP
                            // status rides in `e` when a response arrived. Never the
                            // prompt or the page URL.
                            tracing::warn!(
                                provider = %llm.provider,
                                model = %llm.model,
                                "change-tracking judge failed: {e}"
                            );
                            data.warnings.push(format!("judge failed: {e}"));
                        }
                    }
                }
                None => {
                    m.judge_calls_total.with_label_values(&["skipped"]).inc();
                    data.warnings
                        .push("judge skipped: no LLM configured".into());
                }
            }
        }

        data.change_tracking = Some(result);
    }

    if let Some(miss) =
        screenshot_selector_miss(&data, &req.formats, req.screenshot_selector.is_some())
    {
        data.block = Some(miss);
    }

    Ok(data)
}

/// Metric label for a change-tracking computation: `binary` when the content
/// type is non-text, else `mixed` / `json` / `gitDiff` per the active modes.
fn change_tracking_mode_label(
    opts: &crw_core::types::ChangeTrackingOptions,
    content_type: Option<&str>,
) -> &'static str {
    let is_text = content_type.is_none_or(|ct| {
        let ct = ct.to_ascii_lowercase();
        ct.starts_with("text/")
            || ct.contains("json")
            || ct.contains("xml")
            || ct.contains("html")
            || ct.contains("markdown")
            || ct.contains("javascript")
            || ct.contains("csv")
            || ct.contains("yaml")
    });
    if !is_text {
        return "binary";
    }
    let has_git = opts.modes.is_empty() || opts.modes.contains(&ChangeTrackingMode::GitDiff);
    let has_json = opts.modes.contains(&ChangeTrackingMode::Json);
    match (has_git, has_json) {
        (true, true) => "mixed",
        (false, true) => "json",
        _ => "gitDiff",
    }
}

/// Decide whether `final_url` represents a material redirect from `requested`.
/// Returns true when the host changed, or when the requested path was a
/// non-root resource (e.g. `/history.htm`) but the final URL collapsed to the
/// site root (`/` or empty). Pure same-origin path tweaks (trailing slash,
/// query string changes) are ignored.
fn redirect_is_material(requested: &str, final_url: &str) -> bool {
    let Ok(req) = url::Url::parse(requested) else {
        return false;
    };
    let Ok(fin) = url::Url::parse(final_url) else {
        return false;
    };
    if req.host_str() != fin.host_str() {
        return true;
    }
    let req_path = req.path().trim_end_matches('/');
    let fin_path = fin.path().trim_end_matches('/');
    !req_path.is_empty() && fin_path.is_empty()
}

/// The target sits behind a CDN that could not get a usable response out of the
/// origin, so the body is the CDN's own error page and not the page that was
/// asked for.
///
/// Cloudflare's 520-527 are not IANA-registered; Cloudflare generates them and
/// an origin does not emit them, which is what makes the status alone a safe
/// signal (response headers are not available this far up — `PageMetadata`
/// carries only `status_code`). The renderer never synthesises a 52x either, so
/// one arriving here always came off the wire.
///
/// Stops at 527 rather than matching the renderer's adjacent `520..=530`
/// (`lib.rs` `hard_block`) on purpose. That range is the *egress-recoverable*
/// set, and the two are complements: 520-527 are all origin-side (down,
/// unreachable, timed out, bad TLS) and no exit IP fixes them, whereas 530 rides
/// a Cloudflare `1XXX` code that includes firewall denials like 1020 — a real
/// block, and one a different egress genuinely can clear. Treating 530 as "the
/// origin is broken" would report our own blocked IP as the customer's site
/// being down.
///
/// This fires on the FINAL stitched result, so a 52x that some later tier
/// recovered into a real page never reaches it — no recall is at stake.
///
/// This is a status check and NOT a body check on purpose. The scrape routes
/// already refuse a `>= 400` whose body is under 200 bytes, and that guard is
/// structurally unable to catch this: Cloudflare's error page is a branded HTML
/// document that renders to ~1250 bytes of markdown, six times the threshold. So
/// `sacg.me` behind a dead origin was returned as `success: true` with "The
/// initial connection between Cloudflare's network and the origin web server
/// timed out" as its markdown, billed, and counted as a completed crawl page —
/// for one customer, on the same source, since June.
pub(crate) fn is_cdn_origin_error(status_code: u16) -> bool {
    (520..=527).contains(&status_code)
}

/// Does a wall explain why a truncated render came back empty?
///
/// Only a real wall verdict counts: not a structural failure or a parked
/// domain (those say "nothing usable", not "blocked"), not a PDF the origin
/// refused. And the verdict alone is not enough, because a partial DOM of a
/// healthy page can carry a vendor's script marker. It must be backed by the
/// renderer's own wall verdict or a blocking status on the tier that answered.
fn wall_explains_empty_render(
    block: Option<&BlockOutcome>,
    carried_wall: bool,
    status: u16,
) -> bool {
    let Some(b) = block else {
        return false;
    };
    if b.vendor == STRUCTURAL_FAILURE_VENDOR
        || b.vendor == crw_core::types::PARKED_DOMAIN_VENDOR
        || b.is_unrenderable_pdf()
    {
        return false;
    }
    carried_wall || matches!(status, 401 | 403 | 429 | 503)
}

/// A truncated render that extracted to nothing: the render budget expired
/// mid-load and the partial DOM held no markdown. See the call site for why
/// that is a failure rather than an empty page.
fn is_empty_truncated_render(
    truncated: bool,
    formats: &[OutputFormat],
    markdown: Option<&str>,
) -> bool {
    truncated
        && wants_page_markdown(formats)
        && markdown.map(|m| m.trim().is_empty()).unwrap_or(true)
}

/// The empty markdown of a truncated render is the caller's selector answering
/// "not on this page", not a page that ran out of time: the navigation budget
/// fired after the page had settled, the snapshot carries real visible text
/// (not thin by the renderer's own measure, which ignores script and style), and
/// the selector matched nothing in it. Reporting that as a timeout told the
/// caller to raise `timeout`, which cannot help, and named the whole request
/// budget (137 s with the ladder extension) as if it had been spent. It goes out
/// as the miss it is, `selector_no_match`.
///
/// Kept as a timeout: an unsettled render (the element may still have been on
/// its way), and a settled one with no text, an app shell that never rendered,
/// where a selector miss says nothing about the selector. A wall is decided
/// before this and is unaffected.
fn selector_explains_empty_render(
    budget_settled: bool,
    has_rendered_text: bool,
    warnings: &[String],
) -> bool {
    budget_settled
        && has_rendered_text
        && warnings.iter().any(|w| w == crw_extract::SELECTOR_NO_MATCH)
}

/// The empty markdown of a truncated render is the origin refusing us, not a
/// page that ran out of time: the network had gone idle when the budget fired,
/// and the tier that answered got a status that is itself the wall
/// (`crw_renderer::status_is_wall`, e.g. 406). `wall_explains_empty_render`
/// misses it because an empty body classifies as `structural_failure`, not as a
/// vendor wall. A site whose WAF answers our egress with an empty 406 on every
/// tier was reported as "Timeout after 58000ms" after 20 s, and the caller
/// raised `timeout` and retried, which cannot help.
///
/// Reported as the wall it is (`unclearable_wall`): `http_error` on `/v1`,
/// `Blocked` on `/v2`, an error slot in search enrichment, never billed, the
/// same as the timeout it replaces. 404/410/500 are not wall statuses and keep
/// the timeout; so does an unsettled render.
fn status_wall_explains_empty_render(has_block: bool, budget_settled: bool, status: u16) -> bool {
    has_block && budget_settled && crw_renderer::status_is_wall(status)
}

/// The empty markdown of a truncated render is the origin serving an empty
/// document, not a page that ran out of time. Returns the HTTP tier's status
/// when all of these hold, `None` otherwise:
///
/// * the HTTP tier read the whole response and rejected it as `emptyBody`: a
///   2xx HTML response whose body is empty once trimmed (`is_empty_2xx` in the
///   renderer, which already excludes 204-206 and non-HTML types);
/// * at least one browser tier answered with a body, and no attempt on any tier
///   saw visible text;
/// * the body we ended with ships no executable script and no meta refresh
///   (`warrants_browser_retry`), so more time could not have produced content.
///   This is what keeps a site that hands plain HTTP an empty body but hands a
///   browser a slow app shell on the timeout.
///
/// Such a request was answered "Timeout after 60000ms" after 29 to 52 s and the
/// caller was told to raise `timeout`, which cannot help. It goes out as
/// `structural_failure` instead: `no_usable_content` on `/v1`, never billed, the
/// same as the timeout it replaces.
///
/// The evidence is the attempt recorder, which only the `/v1/scrape` handler
/// opens (`/kimi/fetch` runs that same handler). Every other surface records
/// nothing, gets `None` here and keeps the timeout.
fn origin_served_empty_document(attempts: &[RenderAttempt], final_html: &str) -> Option<u16> {
    let status = attempts
        .iter()
        .find(|a| a.tier == "http" && a.reason.as_deref() == Some("emptyBody"))
        .and_then(|a| a.status)
        .filter(|s| (200..300).contains(s))?;
    let is_browser = |a: &RenderAttempt| !matches!(a.tier.as_str(), "http" | "impersonated-http");
    let browser_answered = attempts
        .iter()
        .any(|a| is_browser(a) && a.text_len.is_some());
    let any_text = attempts.iter().any(|a| a.text_len.is_some_and(|n| n > 0));
    (browser_answered && !any_text && !crw_renderer::detector::warrants_browser_retry(final_html))
        .then_some(status)
}

/// True when no tier got an HTTP response: the HTTP family failed at the
/// transport level, a direct browser tier saw the connection closed or
/// refused, and every other tier errored without timing out or rendered an
/// empty page with no status. A tier that timed out, or any status or text
/// anywhere on the chain, means the origin may just be slow, so the caller's
/// timeout stays the answer.
fn no_tier_reached_origin(attempts: &[RenderAttempt]) -> bool {
    use crw_core::types::AttemptResult;
    let ran: Vec<&RenderAttempt> = attempts
        .iter()
        .filter(|a| !matches!(a.result, AttemptResult::Skipped | AttemptResult::Cancelled))
        .collect();
    let is_http = |a: &RenderAttempt| matches!(a.tier.as_str(), "http" | "impersonated-http");
    let http_transport_failed = ran
        .iter()
        .any(|a| is_http(a) && a.result == AttemptResult::Error);
    let answered_nothing = |a: &&RenderAttempt| match a.result {
        AttemptResult::Error => {
            a.reason.as_deref() != Some("timeout")
                && !a.code.as_deref().is_some_and(|c| c.contains("TIMED_OUT"))
        }
        _ => a.status.unwrap_or(0) == 0 && a.text_len.unwrap_or(0) == 0,
    };
    // An HTTP read timeout also records as `httpError` and a browser nav budget
    // can leave a blank status-0 page, so a slow origin looks the same up to
    // here. A direct browser tier naming a closed connection is the proof.
    // `chrome_proxy` is left out: its tunnel errors can be our proxy's own.
    let browser_saw_closed_connection = ran.iter().any(|a| {
        a.result == AttemptResult::Error
            && a.tier != "chrome_proxy"
            && a.code.as_deref().is_some_and(|c| {
                matches!(
                    c,
                    "ERR_CONNECTION_RESET"
                        | "ERR_CONNECTION_REFUSED"
                        | "ERR_CONNECTION_CLOSED"
                        | "ERR_EMPTY_RESPONSE"
                        | "CouldntConnect"
                )
            })
    });
    http_transport_failed && browser_saw_closed_connection && ran.iter().all(answered_nothing)
}

pub(crate) fn derive_target_warning(fetch_result: &FetchResult) -> Option<String> {
    // Anti-bot detection wins over any other warning. The renderer chain
    // annotates thin results with "X returned a loading placeholder", but the
    // underlying HTML may be a CAPTCHA shell — surfacing the placeholder
    // misattributes the failure to our renderer instead of the site block.
    if let Some(block) = detect_block_interstitial(&fetch_result.html) {
        // Exception: a `js_escalation_failed:` prefix explains WHY the caller is
        // looking at an HTTP shell at all, and a block page is the single most
        // likely body to be holding one. Dropping it here would leave a
        // `renderJs:true` caller with "Blocked by …" and no way to tell the
        // browser tier ran and lost — which is exactly what the docs tell them
        // to look for. Keep both, block first.
        return Some(match fetch_result.warning.as_deref() {
            Some(w) if w.starts_with(crw_renderer::JS_ESCALATION_FAILED) => {
                format!("{block}; {w}")
            }
            _ => block,
        });
    }

    if fetch_result.warning.is_some() {
        return fetch_result.warning.clone();
    }

    if fetch_result.status_code >= 400 {
        return Some(format!(
            "Target returned {} {}",
            fetch_result.status_code,
            canonical_status_text(fetch_result.status_code)
        ));
    }

    None
}

fn canonical_status_text(status_code: u16) -> &'static str {
    match status_code {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        410 => "Gone",
        429 => "Too Many Requests",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

fn detect_block_interstitial(html: &str) -> Option<String> {
    // If page has substantial content (>50KB), it's not a block/interstitial page
    if html.len() > 50_000 {
        return None;
    }

    const SCAN_LIMIT: usize = 128 * 1024;
    let end = if html.len() <= SCAN_LIMIT {
        html.len()
    } else {
        let mut e = SCAN_LIMIT;
        while e > 0 && !html.is_char_boundary(e) {
            e -= 1;
        }
        e
    };
    let lower = html[..end].to_lowercase();
    // Keep markers SPECIFIC to interstitial pages — bare "captcha"/"access
    // denied" false-positive on legit content (e.g. an HN headline mentioning
    // "reCAPTCHA" matches "captcha" anywhere in the document).
    let markers = [
        "just a moment",
        "attention required",
        "cf-browser-verification",
        "cf-challenge",
        // DataDome — captcha-delivery host + "datadome" string only appear on
        // actively-challenged pages.
        "captcha-delivery.com",
        "datadome captcha",
        // PerimeterX / HUMAN — _px3 cookie + px-captcha widget
        "px-captcha",
        "_px3=",
        // Akamai Bot Manager
        "_abck=",
        "ak-challenge",
    ];

    if markers.iter().any(|marker| lower.contains(marker)) {
        Some("Blocked by anti-bot protection".to_string())
    } else {
        None
    }
}

/// The one signal this arm trusts: **the page names its own host and declares itself a
/// placeholder**. Capture group 1 is the domain token, and the caller must match it
/// against the host actually scraped.
///
/// That comparison is the entire guarantee, and it is why every earlier shape was
/// removed. Unanchored template literals ("the nginx web server is successfully
/// installed", "apache2 ubuntu default page", "this domain has been registered") fire on
/// the most-scraped technical content there is: every nginx install tutorial quotes the
/// default vhost verbatim to confirm the install worked, every "Apache2 Ubuntu Default
/// Page still showing" StackOverflow thread repeats it in the title, and UDRP decisions
/// say "this domain has been registered and is being used in bad faith". A token match
/// alone is just as bad: "Insurance.com is for sale" is a real domain-industry headline,
/// and `[a-z]{2,12}` happily accepts `checkout.html`, `main.py` or `config.yaml`, so a
/// task board reading "- checkout.html ready for development" would fail too.
///
/// Requiring the token to BE the scraped host kills all of it at once: an article talks
/// about someone else's domain, a parking page talks about the one you asked for.
///
/// Measured over 20,012 real prod scrape successes (2026-08-09..12): 294 matches, and in
/// every single one the token equalled the scraped host — the host check costs nothing
/// and removes the whole false-positive surface. It also correctly rejected two pages
/// that named a DIFFERENT domain. Dropping the four unanchored literals costs 15
/// records (0.075%), which against rejecting a real tutorial is not a close trade.
static DOMAIN_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    // The left guard is a CONSUMED character class, not `\b` and not a lookbehind:
    // the `regex` crate has no lookaround, and `\b` matches straight after a dot, so
    // `\b(...)` on "shop.example.com is for sale" captured only "example.com" — which
    // would then equal the scraped host and fail a real page. It also truncated
    // "example.co.uk" to "co.uk" (missing genuine parked pages) and could not match a
    // single-letter label like "x.com" at all. Capturing whole dotted labels fixes all
    // three at once and changed nothing on the 20,012-doc corpus (294 before, 294 after).
    Regex::new(
        r"(?:^|[^a-z0-9.\-])([a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)*\.[a-z]{2,24})\s{0,24}(?:[-–—]\s{0,24}|::\s{0,24}this domain\s{0,24})?(?:is for sale|ready for development|is parked free)\b",
    )
    .expect("static parked-domain pattern")
});

/// Upper bound on a placeholder page's own body. See `looks_like_parked_domain`.
const PARKED_MAX_BODY_BYTES: usize = 16 * 1024;

/// Host of `url`, lowercased with a leading `www.` stripped, for comparing against a
/// domain token rendered in the page body.
fn normalized_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
}

/// Registrar parking, domain-marketplace and holding pages: the page is served at the
/// domain and its whole content is "this domain is available", so nothing the caller
/// asked for was delivered.
///
/// Matches MARKDOWN, not HTML, for two load-bearing reasons: `classify_block` already
/// receives the markdown so no extraction is needed, and `detector.rs`'s HTML text
/// extractor emits no separator at tag boundaries, so `<h1>host</h1><h2>is for
/// sale</h2>` would collapse to `hostis for sale` and silently break the pattern.
///
/// Both the requested and the post-redirect host count, so a domain that 302s to its
/// registrar still matches on the name the caller asked for.
///
/// ponytail: "under construction" and "coming soon" are deliberately NOT here. Those are
/// pages the origin published on purpose — `eliteteam.ch` renders its own WordPress
/// under-construction plugin — so they are truthful scrapes and stay billable. That is
/// 68% of the flagged population, so this does not take the class to zero by design.
fn looks_like_parked_domain(markdown: &str, requested_url: &str, final_url: Option<&str>) -> bool {
    /// Byte-bounded prefix that never splits a UTF-8 char (`&s[..n]` panics off a
    /// char boundary, and scraped markdown is routinely non-ASCII).
    fn head(s: &str, max: usize) -> &str {
        if s.len() <= max {
            return s;
        }
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    }

    // A placeholder page IS the whole document. Bounding the body stops a LIVE site
    // that merely carries a "<our domain> is for sale" banner from having every page of
    // a crawl failed and its body destroyed (`crawl.rs` clears the body on a block).
    // The largest real placeholder measured over the 20,012-doc corpus is 9,459 bytes,
    // so 16 KB costs nothing against all 294 matches and closes the banner class.
    if markdown.len() > PARKED_MAX_BODY_BYTES {
        return false;
    }

    let hosts: Vec<String> = [Some(requested_url), final_url]
        .into_iter()
        .flatten()
        .filter_map(normalized_host)
        .collect();
    if hosts.is_empty() {
        return false;
    }

    // ponytail: bound the scan rather than the verdict. A parking notice is always at
    // the top (largest observed placeholder body is ~13 KB); this only stops a
    // multi-hundred-KB article from being lowercased on the scrape hot path.
    let low = head(markdown, 40_960).to_lowercase();

    // `captures_iter`, not `captures`: a page may name another domain before its own.
    DOMAIN_PLACEHOLDER.captures_iter(&low).any(|c| {
        c.get(1).is_some_and(|m| {
            let token = m.as_str();
            let token = token.strip_prefix("www.").unwrap_or(token);
            hosts.iter().any(|h| h == token)
        })
    })
}

/// Rewrite relative link and image URLs in `data.markdown` to absolute ones
/// (crw#836). `true` when the markdown changed.
///
/// Call it after every verdict that measures markdown, and it stays out of the
/// way of the ones that still will: it skips a body that did not come through
/// htmd (`body_is_html` false: text/plain, raw markdown, PDF, office), a status
/// of 400 or more (`ScrapeData::http_error` measures the markdown there, on
/// every surface, after this runs), and a blocked page.
///
/// ponytail: runs inline on the async task. Measured (release, p50): 0.35 ms on a
/// 116 KB docs page, 67 ms on a 2 MB page with `<base href>` and 20k links.
/// Move it to `spawn_blocking` if pages like the latter become common.
pub(crate) fn absolutize_body_links(
    data: &mut ScrapeData,
    html: &str,
    page_url: &str,
    body_is_html: bool,
) -> bool {
    if !body_is_html || data.metadata.status_code >= 400 || data.block.is_some() {
        return false;
    }
    let Some(markdown) = data
        .markdown
        .as_deref()
        .and_then(|md| crw_extract::absolutize_markdown_links(md, html, page_url))
    else {
        return false;
    };
    data.markdown = Some(markdown);
    true
}

/// Classify whether a fetched page is an anti-bot block/challenge shell. Runs
/// ONCE at the scrape choke so every consumer (v1/v2/crawl/batch) inherits one
/// verdict. Returns `None` for real content; `Some(BlockOutcome)` for a block.
///
/// Guard ordering matters:
/// 1. PDF branch has empty `html` → would false-positive as StructuralFailure.
/// 2. Substantial markdown is authoritative even under a soft-block status
///    (anti-over-trigger): an accepted JS escalation guarantees markdown >=
///    `threshold`, so a stale block-shell `html` cannot mislabel it.
/// 3. Reuse the trusted `crw_extract::antibot::classify` detector.
/// 4. A captured screenshot may suppress ONLY the generic near-empty
///    StructuralFailure heuristic — never a positive vendor block.
#[allow(clippy::too_many_arguments)] // independent page signals; a struct adds noise
pub(crate) fn classify_block(
    status: u16,
    content_type: Option<&str>,
    html: &str,
    markdown: Option<&str>,
    screenshot_present: bool,
    threshold: usize,
    requested_url: &str,
    final_url: Option<&str>,
) -> Option<BlockOutcome> {
    if content_type
        .is_some_and(|c| c.contains("pdf") || crw_extract::pdf::is_document_content_type(Some(c)))
    {
        return None;
    }
    // Our own egress failing proxy auth is not the target blocking us. Narrow to
    // exactly that: a 407 with no body. Everything else with an empty body stays
    // classifiable, because a near-empty 403/503 is the canonical CloudFront and
    // Akamai deny signature and a near-empty 429 is the canonical rate limit —
    // those feed `blockVendor`, which feeds the routing registry.
    if status == 407 && html.is_empty() {
        return None;
    }
    // Modern Cloudflare Turnstile / managed challenge is frequently served with
    // HTTP 200 and a LARGE (~118KB) body (e.g. barcodelookup.com). Both
    // antibot::classify (size-capped, challenge-form-era patterns) and
    // detector::looks_like_cloudflare_challenge (bails at 80KB) miss it, so the
    // interstitial leaks through as success:true. These markers appear ONLY on
    // the interstitial and the challenge script is injected near the END of the
    // body (measured at byte ~114k of a 118k page — NOT the <head>), so scan the
    // FULL html, not a prefix. They are fixed-case CF tokens, so a case-sensitive
    // substring search avoids allocating a lowercased copy on every scrape.
    // Runs before the markdown-substantial guard: a challenge is a block even if
    // it yields boilerplate text.
    //
    // `/cdn-cgi/challenge-platform/` is deliberately NOT in this list: Cloudflare
    // re-injects that telemetry loader into the CLEARED page too (measured at byte
    // ~782k of a real post-solve 783k Glassdoor page that carries NO _cf_chl_opt),
    // so a full-html scan for it false-positives every managed site the cloak arm
    // successfully solves — emptying real content back to a challenge block. The
    // remaining markers are interstitial-only: window._cf_chl_opt (the challenge
    // config object) and the older cf-*/managed-token strings are absent once the
    // page clears.
    const CF_STRONG_MARKERS: [&str; 4] = [
        "_cf_chl_opt",
        "cf-challenge-running",
        "cf-browser-verification",
        "__cf_chl_managed_tk__",
    ];
    //
    // Except when the page is real and only embeds a challenged fragment. Only
    // on a 2xx: a site's own challenge page can carry its title and a long
    // header and footer too, but it comes with an error status.
    if CF_STRONG_MARKERS.iter().any(|m| html.contains(m))
        && !((200..300).contains(&status)
            && crw_renderer::detector::is_real_page_embedding_challenge(html))
    {
        return Some(BlockOutcome {
            vendor: "cloudflare".to_string(),
            reason: "cloudflare challenge interstitial".to_string(),
        });
    }
    // Wikimedia serves its datacenter-IP ban as an HTTP-200 static error shell
    // whose error prose extracts to ~110 bytes of markdown — over the guard
    // below — so the antibot classifier (which runs after the guard) never sees
    // it and the block leaks as success:true. This footer sentence is unique to
    // the Wikimedia error page, so treat it as a strong marker and classify
    // ahead of the markdown-substantial guard, mirroring the CF markers above.
    // Case-sensitive like CF_STRONG_MARKERS: the sentence is a fixed literal in
    // Wikimedia's Varnish/ops error template (below the app layer, language- and
    // wiki-independent), so its casing does not vary across requests.
    // ponytail: one canonical sentence keeps false positives ~nil; a real
    // article never carries it.
    if html.contains("report this error to the Wikimedia System Administrators") {
        return Some(BlockOutcome {
            vendor: "generic_block".to_string(),
            reason: "wikimedia datacenter-ip block".to_string(),
        });
    }
    // federalregister.gov and ecfr.gov answer automated clients with an HTTP-200
    // "Request Access" page: a sentence saying the request was flagged as
    // automated, then a reCAPTCHA. Its prose extracts to ~1,100 chars of
    // markdown, over the guard below, so the classifier never ran and the CAPTCHA shipped as
    // content. Same trap as the Wikimedia shell above. Require the widget and a
    // short page too (the wall is ~1,100 chars of markdown), so an article that
    // quotes the sentence above a CAPTCHA-protected comment form stays content.
    // ponytail: a short page that quotes the sentence and also carries a
    // reCAPTCHA form would be blocked; widen the check if one ever shows up.
    // ponytail: verdict only. Not added to antibot::classify, which would send
    // every request for these hosts up the ladder to paid residential egress
    // that a CAPTCHA does not clear.
    if html.contains("flagged as potentially automated")
        && html.contains("g-recaptcha")
        && markdown.is_none_or(|m| m.trim().len() < 2_000)
    {
        return Some(BlockOutcome {
            vendor: "generic_block".to_string(),
            reason: "captcha wall (flagged as potentially automated)".to_string(),
        });
    }
    // Reddit's own block page ("You've been blocked by network security...") is
    // itself ~115 bytes of prose — over the markdown-substantial guard below —
    // so antibot::classify (which already recognizes this exact phrase via its
    // NetworkSecurity pattern) never runs. Same trap as the Wikimedia/CF cases
    // above. Require both halves of the sentence (not just the first clause) so
    // an article merely quoting "blocked by network security" in isolation
    // cannot trip this ahead of the guard.
    if html.contains("blocked by network security")
        && html.contains("log in to your Reddit account")
    {
        return Some(BlockOutcome {
            vendor: "network_security".to_string(),
            reason: "blocked by network security".to_string(),
        });
    }
    // Cloudflare's hard block page (an outright deny, distinct from the
    // Turnstile/managed-challenge interstitial matched by CF_STRONG_MARKERS
    // above) also beats the guard. `<span class="cf-error-code">` is the exact
    // structural marker antibot::classify already trusts for this vendor
    // (`crw-extract/src/antibot.rs`); require it together with the page's own
    // block heading so a page that merely mentions the token in prose, a code
    // sample, or documentation cannot trip this ahead of the guard.
    if html.contains(r#"<span class="cf-error-code">"#) && html.contains("you have been blocked") {
        return Some(BlockOutcome {
            vendor: "cloudflare".to_string(),
            reason: "cloudflare block page (cf-error-code)".to_string(),
        });
    }
    // Cloudflare's CURRENT block-page template carries no `cf-error-code` span
    // at all (a live capture: 0 occurrences), so the arm above never sees it
    // and the page fell through to `generic_block`. Its structural markers are
    // the `cf-error-details` container and the `block_headline` translation
    // key on the heading; require both so a page that merely mentions one
    // token in prose cannot trip this. The vendor stamp is what the routing
    // learner counts; routing itself never reads `vendor`, so this arm cannot
    // move a request between tiers.
    if html.contains("cf-error-details") && html.contains(r#"data-translate="block_headline""#) {
        return Some(BlockOutcome {
            vendor: "cloudflare".to_string(),
            reason: "cloudflare block page (cf-error-details)".to_string(),
        });
    }
    // Vercel's bot-check interstitial beats the guard too — the real page (with
    // its "Website owner? Click here to fix" link) extracts to ~135 bytes, over
    // threshold, so antibot::classify's Vercel pattern (which requires this same
    // heading + verifying/failed phrase) never runs. Caught only by testing
    // against REAL production captures: the synthetic fixture used to validate
    // the antibot.rs pattern was artificially short and never hit this guard,
    // so this gap shipped once already — mirror the Reddit/CF strong-marker
    // pattern here too.
    if html.contains("Vercel Security Checkpoint")
        && (html.contains("verifying your browser")
            || html.contains("Failed to verify your browser"))
    {
        return Some(BlockOutcome {
            vendor: "vercel".to_string(),
            reason: "Vercel security checkpoint".to_string(),
        });
    }
    // PerimeterX's press-and-hold page ("Robot or human?") is an HTTP 200 whose
    // prose and footer links extract to ~530 bytes, over the guard below, so it
    // shipped as `success: true` and was billed. The captcha container alone is
    // not enough: a site can lay it over a page that loaded, and that page is
    // content. Require little text too, and a small document (the wall is 19 KB),
    // because a caller's selector can cut a loaded page down to a short markdown.
    if html.len() <= 50_000
        && (html.contains(r#"id="px-captcha""#) || html.contains("id='px-captcha'"))
        && markdown.is_none_or(|m| m.trim().len() < 2_000)
    {
        return Some(BlockOutcome {
            vendor: "perimeterx".to_string(),
            reason: "PerimeterX press-and-hold captcha".to_string(),
        });
    }
    // Fifth instance of the same trap as the four strong-marker arms above, and the
    // one prod actually pays for. A registrar parking / marketplace / default-server
    // page is HTTP 200, so `ScrapeData::http_error()` clears it, and it renders 300 to
    // 9,000 chars of clean prose, so the `>= threshold` guard below clears it too and
    // `antibot::classify` is never even called. Measured over 20,007 prod scrape
    // successes (2026-08-09..12): 304 of them, every one billed as content.
    if let Some(md) = markdown
        && looks_like_parked_domain(md, requested_url, final_url)
    {
        return Some(BlockOutcome {
            vendor: crw_core::types::PARKED_DOMAIN_VENDOR.to_string(),
            reason: "parked domain / placeholder page".to_string(),
        });
    }
    if markdown.map(|m| m.trim().len()).unwrap_or(0) >= threshold {
        return None;
    }
    let r = crw_extract::antibot::classify(Some(status), html);
    if !r.signal.is_blocked() {
        return None;
    }
    if screenshot_present && r.signal == crw_extract::antibot::AntibotSignal::StructuralFailure {
        return None;
    }
    // A non-HTML body is CONTENT, so the HTML SHAPE heuristics do not apply to it:
    // the HTTP tier decodes every non-PDF response as HTML, so a 68-byte
    // requirements.txt has no `<body>` and came back `structural_failure` /
    // `anti_bot` — measured live on raw.githubusercontent.com. Only the structural
    // verdict is suppressed; the vendor arms above stay live, because a wall IS
    // sometimes served under a data content type (DataDome answers XHR-shaped
    // requests with an `application/json` captcha stub, and `escalate_for_quality`
    // below runs `classify` on JSON bodies for the same reason).
    if r.signal == crw_extract::antibot::AntibotSignal::StructuralFailure
        && !crw_renderer::is_html_like_content_type(content_type)
    {
        return None;
    }
    Some(BlockOutcome {
        vendor: r.signal.class_name().to_string(),
        reason: r.reason,
    })
}

/// The two bodies [`accept_js_retry`] chooses between.
#[derive(Debug, Clone, Copy)]
struct JsRetry<'a> {
    /// Tier that produced the body we already hold.
    prior_renderer: Option<&'a str>,
    /// That body was under its own tier's floor.
    prior_was_thin: bool,
    /// Floor of the prior tier (lightpanda's is higher than http's).
    prior_floor: usize,
    /// The prior body is a serialized JSON blob ([`markdown_is_json_dump`]).
    prior_is_json_dump: bool,
    /// Score of the prior body's text outside its JSON lines; equals
    /// `before_score` when the prior body is not a dump.
    prior_text_score: f32,
    before_score: f32,
    /// HTTP status the JS render came back with.
    js_status: u16,
    js_md_len: usize,
    /// Floor of the tier that produced the JS body.
    js_floor: usize,
    js_score: f32,
    /// The JS body is itself a JSON blob.
    js_is_json_dump: bool,
    /// The prior body answered the caller's selector from page chrome
    /// ([`crw_extract::SELECTOR_OUTSIDE_MAIN_CONTENT`]).
    prior_outside_main: bool,
    /// The JS body did too.
    js_outside_main: bool,
}

/// Quality margin a re-render has to clear (or stay within) to change hands.
const JS_RETRY_SCORE_MARGIN: f32 = 0.05;

/// Whether the JS re-render replaces the body the lower tier returned.
///
/// A thin prior body is replaced by anything that clears the prior tier's
/// floor, as before.
///
/// A non-thin prior body was escalated because it scored low. From the HTTP
/// tier the browser has to be clearly better: an HTTP body is what the server
/// sent, and the measured waste here was JSON bodies a render cannot improve.
/// From lightpanda the burden flips. Its body is a render too, from the tier
/// that runs the least of the page's JS, and here it already failed the quality
/// check, so Chrome keeps the page unless it is clearly worse. On kiwi.com
/// lightpanda returned the search shell ("Lädt" placeholders, 0.118) and Chrome
/// the rendered offers (0.094); the old "clearly better" rule shipped the shell.
///
/// The JS body is measured against the floor of the tier that produced it. It
/// used to be held to lightpanda's 2000-byte floor, which silently dropped any
/// shorter Chrome render however much better it was.
///
/// A prior body that is a JSON dump scores well on word count alone, so its
/// whole-body score says nothing about what a reader gets. There the render is
/// held to the score of the prior's text outside its JSON lines instead: it
/// has to beat that score, come back 2xx and not be a dump itself. On a
/// notion.site page lightpanda returned ~1.5 MB of bootstrap JSON and Chrome
/// rendered the page in under 1 KB; a 403 body, a cookie wall or an "enable
/// JavaScript" shell keeps the data the caller asked for.
fn accept_js_retry(r: JsRetry<'_>) -> bool {
    if r.prior_outside_main {
        // The selector match came from chrome. A render that finds it in the
        // main content wins however short it is (one h1 is a few bytes); one
        // that also only finds chrome, or nothing, leaves the prior in place.
        return !r.js_outside_main && r.js_md_len > 0 && (200..300).contains(&r.js_status);
    }
    if r.prior_was_thin {
        return r.js_md_len >= r.prior_floor;
    }
    if r.prior_is_json_dump {
        return !r.js_is_json_dump
            && (200..300).contains(&r.js_status)
            && r.js_md_len >= r.js_floor
            // A dump with no text around it scores the empty string (-0.3),
            // which a logo-and-spinner shell clears. Floor it at 0.0 so the
            // render has to carry readable text of its own.
            && r.js_score > r.prior_text_score.max(0.0);
    }
    if r.js_md_len < r.js_floor {
        return false;
    }
    if r.prior_renderer == Some("lightpanda") {
        r.js_score >= r.before_score - JS_RETRY_SCORE_MARGIN
    } else {
        r.js_score > r.before_score + JS_RETRY_SCORE_MARGIN
    }
}

/// Should a substantive-but-low-scoring body buy a browser render?
///
/// The content-type term matters because the HTTP tier decodes every non-PDF
/// body as HTML regardless of its declared type, so a healthy JSON API response
/// scores as low-quality (no sentences, few word-like tokens) and used to buy a
/// full render that was then discarded: prod measured 114 of 135 quality
/// escalations ending in "keeping HTTP", ~2.5-3s each. Unlike the byte-thin
/// trigger this one fires on a body we already hold in full, so for a
/// non-html-ish type there is nothing left for a browser (or a different
/// egress) to reveal. The byte-thin path stays content-type-agnostic on
/// purpose: a near-empty response may be a deny stub that a retry from another
/// fingerprint recovers.
///
/// Two things still earn a render under a data content type, so both get the
/// last word before we suppress. Both are short-circuited away on the html
/// path, which keeps its current cost exactly.
fn escalate_for_quality(
    md_is_byte_thin: bool,
    md_is_low_quality: bool,
    status: u16,
    html: &str,
    content_type: Option<&str>,
) -> bool {
    if md_is_byte_thin || !md_is_low_quality || html.len() <= 5000 {
        return false;
    }
    // Only JSON is gated, and only because it is the one type we measured: 114
    // of 135 quality escalations in 24h of production ended in "keeping HTTP",
    // all of them JSON API bodies. Every other content type keeps escalating
    // exactly as before, so no content sniffing has to be correct for recall to
    // hold. Widening this needs its own measurement.
    if !content_type.is_some_and(is_json_media_type) {
        return true;
    }
    // A vendor wall can be served under a data content type, and that one a
    // retry from another fingerprint can clear.
    crw_extract::antibot::classify(Some(status), html)
        .signal
        .is_blocked()
}

/// `application/json`, `text/json` or any `application/*+json` (ld+json,
/// problem+json, vnd.*+json), parameters ignored, case-insensitive.
fn is_json_media_type(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match essence.split_once('/') {
        Some(("application", "json")) | Some(("text", "json")) => true,
        Some(("application", sub)) => sub.len() > "+json".len() && sub.ends_with("+json"),
        _ => false,
    }
}

/// Bytes of JSON lines a body needs before it counts as a dump, so a page
/// with one `{"ok":true}` line stays a page and only real bootstrap blobs
/// qualify.
const JSON_DUMP_MIN_BYTES: usize = 1024;

/// A trimmed markdown line that is a whole JSON object or array, either as it
/// stands (a body that bypassed the HTML converter) or once the converter's
/// escapes are undone. htmd escapes `\ * _ ` [ ]` in every text node, so a
/// bootstrap blob a browser rendered as page text arrives as
/// `{"feature\_gates":…}`, which is not JSON until [`unescape_markdown`] runs.
fn is_json_line(line: &str) -> bool {
    is_json_container(line) || (line.contains('\\') && is_json_container(&unescape_markdown(line)))
}

/// A whole JSON object or array. Validated with [`serde::de::IgnoredAny`],
/// which checks the syntax without building the tree (a dump line can be
/// 1.5 MB).
fn is_json_container(line: &str) -> bool {
    let object = line.starts_with("{\"") && line.ends_with('}');
    let array = line.starts_with('[') && line.ends_with(']') && !line.starts_with("[!");
    (object || array) && serde_json::from_str::<serde::de::IgnoredAny>(line).is_ok()
}

/// Reverses htmd's text escapes (a backslash before `\ * _ ` [ ]`). Only used
/// to recognise a JSON line; the markdown itself is never rewritten.
fn unescape_markdown(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && matches!(next, '\\' | '*' | '_' | '`' | '[' | ']')
        {
            out.push(next);
            chars.next();
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether most of `markdown`'s text sits in lines that are each a whole JSON
/// object or array, at least [`JSON_DUMP_MIN_BYTES`] of them: a serialized
/// data blob standing where the page's prose should be. Feeds the low-quality
/// term of [`escalate_for_quality`], which keeps its own content-type gate, so
/// a response served as JSON is never escalated for this.
fn markdown_is_json_dump(markdown: &str) -> bool {
    let (mut total, mut json) = (0usize, 0usize);
    for line in markdown.lines() {
        let line = line.trim();
        total += line.len();
        if is_json_line(line) {
            json += line.len();
        }
    }
    json >= JSON_DUMP_MIN_BYTES && json * 2 > total
}

/// `markdown` with its JSON lines ([`is_json_line`]) removed: the text a
/// reader of a dump actually gets.
fn markdown_without_json_lines(markdown: &str) -> String {
    markdown
        .lines()
        .filter(|line| !is_json_line(line.trim()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn formats_include_json(formats: &[OutputFormat]) -> bool {
    formats.contains(&OutputFormat::Json)
}

fn formats_include_summary(formats: &[OutputFormat]) -> bool {
    formats.contains(&OutputFormat::Summary)
}

fn formats_include_question(formats: &[OutputFormat]) -> bool {
    formats.contains(&OutputFormat::Question)
}

/// Whether the request is read from the page markdown, so an empty or
/// shell-only fetch is worth a browser retry: `markdown` is the response body
/// and `question` answers from it. `summary` and `json` do not escalate on
/// their own.
fn wants_page_markdown(formats: &[OutputFormat]) -> bool {
    formats.contains(&OutputFormat::Markdown) || formats_include_question(formats)
}

/// Build an `LlmConfig` from per-request BYOK fields, falling back to the
/// server-config values for non-credential fields (concurrency, header
/// guard) so a single request can't escape global limits.
pub fn build_byok_llm_config(
    req: &ScrapeRequest,
    server_cfg: Option<&LlmConfig>,
) -> Option<LlmConfig> {
    let api_key = req.llm_api_key.as_ref()?.clone();
    let mut cfg = match server_cfg {
        Some(s) => s.clone(),
        None => LlmConfig::default(),
    };
    cfg.api_key = api_key;
    if let Some(p) = &req.llm_provider {
        cfg.provider = p.clone();
    }
    if let Some(m) = &req.llm_model {
        cfg.model = m.clone();
    }
    if let Some(b) = &req.base_url {
        cfg.base_url = Some(b.clone());
        // A caller-chosen endpoint runs on the SSRF-guarded LLM client.
        cfg.endpoint_from_request = true;
    }
    Some(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crw_core::config::{RendererConfig, StealthConfig};

    #[test]
    fn rendered_text_grew_needs_a_fifth_more_page_text() {
        let page =
            |words: usize| format!("<html><body><p>{}</p></body></html>", "word ".repeat(words));
        assert!(!rendered_text_grew(&page(100), &page(100)));
        assert!(!rendered_text_grew(&page(100), &page(110)));
        assert!(rendered_text_grew(&page(100), &page(120)));
        assert!(rendered_text_grew(&page(0), &page(10)));
    }

    const THRESH: usize = 100;

    #[test]
    fn a_wall_explains_an_empty_render_only_with_a_blocking_status_or_carried_verdict() {
        let block = |vendor: &str| BlockOutcome {
            vendor: vendor.to_string(),
            reason: "test".to_string(),
        };
        let rate = block("rate_limited");
        assert!(wall_explains_empty_render(Some(&rate), false, 429));
        assert!(wall_explains_empty_render(
            Some(&block("datadome")),
            false,
            403
        ));
        assert!(wall_explains_empty_render(
            Some(&block("generic_block")),
            true,
            200
        ));
        // A vendor marker in a healthy page's partial DOM is not a wall.
        assert!(!wall_explains_empty_render(
            Some(&block("perimeterx")),
            false,
            200
        ));
        assert!(!wall_explains_empty_render(None, false, 429));
        assert!(!wall_explains_empty_render(
            Some(&block(STRUCTURAL_FAILURE_VENDOR)),
            true,
            429
        ));
        assert!(!wall_explains_empty_render(
            Some(&block(crw_core::types::PARKED_DOMAIN_VENDOR)),
            false,
            403
        ));
    }

    #[test]
    fn quality_escalation_skips_json_only() {
        // Prod: 114 of 135 quality escalations ended in "keeping HTTP" because
        // a healthy JSON body scores low-quality (no sentences, few word-like
        // tokens) and bought a browser render that was then discarded.
        let json = r#"{"id":1,"body":"comment text"},"#.repeat(200); // > 5000 bytes
        let q = |ct, html: &str| escalate_for_quality(false, true, 200, html, ct);
        assert!(!q(Some("application/json"), &json));
        // Production sends the charset suffix, so the media type is what counts.
        assert!(!q(Some("application/json; charset=utf-8"), &json));
        assert!(!q(Some("APPLICATION/JSON"), &json));
        // Everything else is left exactly as it behaves on main. Only JSON was
        // measured, and gating a type we never measured would trade recall for
        // a saving we cannot show. `text/plain` and `application/octet-stream`
        // in particular can carry a mislabeled SPA shell that a browser sniffs
        // and hydrates, so they must keep escalating.
        assert!(q(Some("text/html"), &json));
        assert!(q(None, &json));
        assert!(q(Some("text/plain"), &json));
        assert!(q(Some("application/octet-stream"), &json));
        // A vendor wall served as JSON is the one JSON case still worth a retry:
        // another fingerprint can clear it.
        let walled = format!("{json}\"url\":\"https://captcha-delivery.com/x\"");
        assert!(q(Some("application/json"), &walled));
        // A byte-thin body never reaches this trigger, whatever the type.
        assert!(!escalate_for_quality(
            true,
            true,
            200,
            &json,
            Some("text/html")
        ));
    }

    /// Every body below is a VERBATIM prefix of a real prod scrape from
    /// 2026-08-09..12 that was billed as content. They render fine and carry
    /// substantial markdown, so they sail past both the HTTP-status gate and the
    /// `>= threshold` guard — which is why they needed their own arm.
    #[test]
    fn classify_block_parked_domain_templates() {
        // (requested url, markdown) — the host must be the one the page names.
        let cases: [(&str, &str); 4] = [
            (
                "https://ft-access.com/",
                "ft-access.com\n\nis parked free, courtesy of GoDaddy.com.\n\n\
                 [Get This Domain](https://www.godaddy.com/domainsearch/find?key=parkweb)",
            ),
            (
                "https://arym.com/",
                "# Arym.com is for sale\n\nWe value your privacy\n\nWe use cookies to \
                 enhance your browsing experience and serve personalised ads.",
            ),
            (
                // eWeb holding page: no "for sale" wording at all.
                "https://sterki.com/",
                "# Sterki.com -\n        Ready for Development\n\n[Contact Us for Details]\
                 (https://ewebdevelopment.com/quotes/inquire/sterki.com)\n\n# Sterki.com\n\n\
                 ## Ready For Development\n\nIf you're interested in this domain, contact us.",
            ),
            (
                // `www.` on the request must still match the bare name in the body.
                "https://www.conditorei.com/",
                "conditorei.com :: this domain is for sale\n\nInquire now for pricing \
                 and availability through our brokerage partner.",
            ),
        ];
        for (url, md) in cases {
            let b = classify_block(
                200,
                Some("text/html"),
                "<html></html>",
                Some(md),
                false,
                THRESH,
                url,
                None,
            )
            .unwrap_or_else(|| panic!("{url} must be flagged"));
            assert_eq!(b.vendor, crw_core::types::PARKED_DOMAIN_VENDOR, "{url}");
            // Wording matters as much as the verdict: telling the caller a domain that
            // is for sale was "blocked by anti-bot" is what sends them to buy proxies.
            assert!(
                b.message().starts_with("No usable content"),
                "{url} must not be worded as an anti-bot block, got {:?}",
                b.message()
            );
        }
    }

    /// THE guarantee. The identical body is a parking page when served AT that domain
    /// and ordinary editorial content when served anywhere else, and the host
    /// comparison is the only thing that tells them apart.
    ///
    /// `Insurance.com is for sale` is a real domain-industry headline; without this
    /// check every article covering a domain sale, and every broker's inventory page,
    /// becomes a failed scrape.
    #[test]
    fn classify_block_parked_arm_requires_the_page_to_name_its_own_host() {
        let body = "# Insurance.com is for sale\n\nThe record-setting domain returns to \
                    the market more than a decade after it changed hands.";
        let call = |url: &str| {
            classify_block(
                200,
                Some("text/html"),
                "<html></html>",
                Some(body),
                false,
                THRESH,
                url,
                None,
            )
        };
        assert!(
            call("https://insurance.com/").is_some(),
            "served at the domain it names, this is a parking page"
        );
        assert!(
            call("https://domainnamewire.com/2026/08/12/insurance-com/").is_none(),
            "the same text on a news site is editorial content, not a parking page"
        );
    }

    /// A post-redirect host counts too. Discriminating on purpose: the REQUESTED host
    /// deliberately does not appear in the body, so this passes only if `final_url` is
    /// really consulted, and the body clears `THRESH` so a `Some` cannot come from the
    /// structural arm instead.
    #[test]
    fn classify_block_parked_arm_accepts_either_requested_or_final_host() {
        let md = "# Parked-Target.com is for sale\n\nThis premium name is available \
                  immediately. Submit an offer through our brokerage and we will respond \
                  within one business day with pricing and transfer details.";
        assert!(md.len() > THRESH, "fixture must clear the threshold guard");
        let call = |requested: &str, final_url: Option<&str>| {
            classify_block(
                200,
                Some("text/html"),
                "<html><body><p>a real enough shell</p></body></html>",
                Some(md),
                false,
                THRESH,
                requested,
                final_url,
            )
        };
        assert!(
            call(
                "https://links.example.org/out?to=parked-target",
                Some("https://parked-target.com/"),
            )
            .is_some(),
            "the post-redirect host names the page and must count"
        );
        // Same body, same requested URL, no redirect recorded: nothing names the page.
        assert!(
            call("https://links.example.org/out?to=parked-target", None).is_none(),
            "without the final host there is no anchor, so the arm must decline"
        );
    }

    /// The token must be a host, not any dotted word. `[a-z]{2,12}` after a dot also
    /// accepts file extensions, so a task board line like
    /// `- checkout.html ready for development` matched before the host check existed.
    #[test]
    fn classify_block_parked_arm_ignores_dotted_non_hosts() {
        let md = "# Sprint 12 board\n\n- checkout.html ready for development\n\
                  - main.py ready for development\n- config.yaml is for sale (internal joke)";
        assert!(
            classify_block(
                200,
                Some("text/html"),
                "<html></html>",
                Some(md),
                false,
                THRESH,
                "https://tasks.internal.example/board",
                None,
            )
            .is_none(),
            "dotted filenames are not the scraped host"
        );
    }

    /// The capture must be the WHOLE dotted name. `\b` matches straight after a dot, so
    /// the first version of this pattern read `shop.example.com is for sale` as
    /// `example.com` — which then equalled a scrape of example.com and failed a real
    /// page. It also truncated `example.co.uk` to `co.uk`, missing genuine parked
    /// pages, and could not match a single-letter label at all.
    #[test]
    fn classify_block_parked_arm_captures_whole_domain_tokens() {
        let call = |md: &str, url: &str| {
            classify_block(
                200,
                Some("text/html"),
                "<html></html>",
                Some(md),
                false,
                THRESH,
                url,
                None,
            )
        };
        // A subdomain named in the body is NOT the host that was scraped. The body is
        // kept comfortably above `THRESH` so a `None` here proves the parked arm
        // declined, rather than the structural arm firing on a thin page.
        let announcement = "# Our shop is moving\n\nshop.example.com is for sale, and the \
             main site stays exactly where it is. Existing orders, accounts and support \
             tickets are unaffected by the change; only the storefront hostname retires.";
        assert!(
            call(announcement, "https://example.com/").is_none(),
            "a subdomain mentioned in prose must not satisfy the host anchor"
        );
        // ...but scraping that subdomain directly does match it.
        assert!(
            call("shop.example.com is for sale", "https://shop.example.com/").is_some(),
            "the page names exactly the host it was served at"
        );
        // Multi-label TLDs must survive whole.
        assert!(
            call("example.co.uk is for sale", "https://example.co.uk/").is_some(),
            "a .co.uk parked page must be caught, not truncated to co.uk"
        );
        // Single-character label.
        assert!(
            call("x.com is for sale", "https://x.com/").is_some(),
            "a one-letter label is still a host"
        );
        // A leading www. in the body still matches the bare scraped host.
        assert!(
            call("www.arym.com is for sale", "https://arym.com/").is_some(),
            "www. is stripped on both sides before comparing"
        );
    }

    /// The deliberate scope limit, pinned so nobody "improves" it later. An
    /// under-construction page is a state the origin published on purpose — this body
    /// is `cset-ag.com`, a real WordPress site in maintenance serving its own logo —
    /// so it is a truthful scrape and stays billable. 68% of the flagged population
    /// looks like this, which is why the fix does not take the class to zero.
    #[test]
    fn classify_block_leaves_a_real_under_construction_page_alone() {
        let md = "![logo](https://www.cset-ag.com/wp-content/uploads/2025/09/cset-wit.png)\n\n\
                  ## Under construction for new update\n\n### Clear Sustainable Energy Trading\n\n\
                  © CSET Group 2025";
        assert!(
            classify_block(
                200,
                Some("text/html"),
                "<html></html>",
                Some(md),
                false,
                THRESH,
                "https://www.cset-ag.com/",
                None,
            )
            .is_none(),
            "an origin's own under-construction page is real content"
        );
    }

    /// The four unanchored template literals that used to live here are gone, and this
    /// pins why: every nginx install tutorial quotes the default vhost verbatim to
    /// confirm the install worked, and it is exactly the kind of page a RAG pipeline
    /// scrapes. Same shape for the Apache default page and for UDRP decisions saying
    /// "this domain has been registered and is being used in bad faith".
    #[test]
    fn classify_block_leaves_technical_docs_quoting_default_pages_alone() {
        let tutorial = "# How to install nginx on Ubuntu\n\nAfter `apt install nginx`, \
             open the server in a browser. You should see the default landing page: \
             \"Welcome to nginx! If you see this page, the nginx web server is \
             successfully installed and working. Further configuration is required.\" \
             If instead you get the Apache2 Ubuntu Default Page, another service is \
             bound to port 80.\n\nNote that this domain has been registered for the \
             lab and resolves locally.\n"
            .repeat(3);
        assert!(
            classify_block(
                200,
                Some("text/html"),
                "<html></html>",
                Some(&tutorial),
                false,
                THRESH,
                "https://www.digitalocean.com/community/tutorials/install-nginx",
                None,
            )
            .is_none(),
            "a tutorial quoting default landing pages is real content"
        );
    }

    /// Non-ASCII markdown is routine and `&s[..n]` panics off a char boundary. The
    /// 3-byte repeat unit puts byte 40_960 mid-character (40_960 % 3 == 1), so the
    /// boundary walk in `head()` actually executes — a 29-byte unit lands ON a
    /// boundary and the loop never runs, which made the previous version vacuous.
    #[test]
    fn classify_block_parked_arm_survives_multibyte_markdown() {
        let md = "€".repeat(20_000); // 60 KB, well past the 40_960 scan window
        assert_eq!(md.len(), 60_000);
        assert!(
            !md.is_char_boundary(40_960),
            "fixture must straddle the window"
        );
        assert!(
            classify_block(
                200,
                Some("text/html"),
                "<html></html>",
                Some(&md),
                false,
                THRESH,
                "https://example.com/",
                None,
            )
            .is_none(),
            "multibyte content must neither panic nor be called parked"
        );
    }

    #[test]
    fn classify_block_challenge_on_cf_200() {
        // Ticket headline: a CF challenge served with HTTP 200. TIER2 "Just a
        // moment" does NOT run on 200, so a real TIER1 token (__cf_chl_f_tk=) is
        // required to reach vendor=cloudflare.
        let html = r#"<html><body><form id="challenge-form" action="/cdn-cgi/?__cf_chl_f_tk=abc"></form></body></html>"#;
        let b = classify_block(
            200,
            Some("text/html"),
            html,
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("CF challenge must be flagged");
        assert_eq!(b.vendor, "cloudflare");
    }

    #[test]
    fn classify_block_turnstile_200_large_body() {
        // Real prod regression (#350, barcodelookup.com): modern CF Turnstile
        // served at HTTP 200 in a ~118KB body with NO old `challenge-form` markup
        // — antibot::classify misses it and it leaked as success:true. The strong
        // marker `_cf_chl_opt` sits in the <head> script; it must be detected even
        // past the 80KB scan cap AND even when substantial markdown was extracted.
        // The challenge script is injected near the END of the body (measured at
        // byte ~114k of the real 118k page), so the marker MUST be found past any
        // prefix cap — put it after 100KB of filler to lock in a full-html scan.
        let mut html = String::from("<html><body>");
        html.push_str(&"<p>filler</p>".repeat(10_000)); // ~120KB of leading filler
        html.push_str(r#"<script>window._cf_chl_opt={cvId:"3"};</script></body></html>"#);
        assert!(
            html.find("_cf_chl_opt").unwrap() > 80_000,
            "marker must sit past the old 80KB prefix to guard the regression"
        );
        let md = "recovered looking text ".repeat(50); // > THRESH, must NOT suppress
        let b = classify_block(
            200,
            Some("text/html"),
            &html,
            Some(&md),
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("Turnstile 200 interstitial must be flagged");
        assert_eq!(b.vendor, "cloudflare");
    }

    #[test]
    fn classify_block_no_block_on_real_page_embedding_a_challenged_fragment() {
        // apnews.com: the page loads, but its trending bar is fetched from a
        // challenged path and the challenge markup is inserted into the page.
        let body = "<p>Stocks rose on Friday as investors weighed new data.</p>".repeat(100);
        let html = format!(
            r#"<html><head><title>Markets close higher | Example News</title></head><body><div class="trending"><script>window._cf_chl_opt = {{cType: 'managed'}};</script></div><article>{body}</article></body></html>"#
        );
        let md = "Stocks rose on Friday as investors weighed new data.\n".repeat(100);
        let classify = |status| {
            classify_block(
                status,
                Some("text/html"),
                &html,
                Some(&md),
                false,
                THRESH,
                "https://example.com/",
                None,
            )
        };
        assert!(classify(200).is_none());
        // The same page as an error answer is a branded challenge page.
        assert_eq!(classify(403).unwrap().vendor, "cloudflare");
    }

    #[test]
    fn classify_block_no_block_on_cleared_managed_page_with_trailing_platform_script() {
        // Real prod regression (cloak arm): a managed-Turnstile site the cloak
        // tier successfully SOLVED returns the real page (~783KB Glassdoor), but
        // Cloudflare re-injects the `/cdn-cgi/challenge-platform/` telemetry loader
        // near the END of the cleared body (measured at byte ~782k) with NO
        // `_cf_chl_opt`. A full-html scan for challenge-platform false-positived it
        // as an interstitial and emptied the recovered content. The cleared page
        // must NOT be flagged: it carries content markers and no interstitial-only
        // token.
        let mut html = String::from(
            r#"<!DOCTYPE html><html><head><title>Working at Google | Glassdoor</title></head><body>"#,
        );
        html.push_str(&"<p>Real reviews and salaries content.</p>".repeat(10_000)); // >512KB
        html.push_str(
            r#"<script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=abc"></script></body></html>"#,
        );
        assert!(
            html.contains("/cdn-cgi/challenge-platform/") && !html.contains("_cf_chl_opt"),
            "fixture must reproduce the cleared-page shape"
        );
        // Substantial recovered markdown too — the real content extracts fine.
        let md = "Real reviews and salaries content. ".repeat(50);
        assert!(
            classify_block(
                200,
                Some("text/html"),
                &html,
                Some(&md),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none(),
            "a cleared managed page with a trailing challenge-platform telemetry \
             script (but no _cf_chl_opt) must not be misflagged as a challenge"
        );
    }

    #[test]
    fn classify_block_hard_block_on_datadome_403() {
        let html = r#"<html><body><script src="https://captcha-delivery.com/c.js"></script></body></html>"#;
        let b = classify_block(
            403,
            Some("text/html"),
            html,
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("DataDome block must be flagged");
        assert_eq!(b.vendor, "datadome");
    }

    #[test]
    fn classify_block_automated_traffic_captcha_over_markdown_guard() {
        // federalregister.gov / ecfr.gov answer automated clients with this
        // HTTP-200 CAPTCHA page; its prose clears the markdown guard, so it
        // shipped as success:true (live capture, 2026-12-05).
        let html = r#"<!DOCTYPE html><html><head><title>Federal Register :: Request Access</title></head><body>
<h1>Request Access</h1>
<p>Due to aggressive automated scraping of FederalRegister.gov and eCFR.gov, programmatic access to these sites is
limited to access to our extensive developer APIs.</p>
<p>
  Your request has been flagged as potentially automated. If you are human user
  receiving this message, please complete the CAPTCHA (bot test) below and
  click "Request Access".
</p>
<form action="/unblock" method="post" class="unblock-form">
  <script src="https://www.recaptcha.net/recaptcha/api.js" async defer ></script>
<div data-sitekey="6LfpbQcUAAAAAMw_vbtM1IRqq7Dvf-AftcZHp_OK" class="g-recaptcha "></div>
  <button type="submit" disabled>Request Access</button>
</form>
<p><em>An official website of the United States government.</em></p>
</body></html>"#;
        let md = "# Request Access\n\nDue to aggressive automated scraping of FederalRegister.gov and eCFR.gov, \
            programmatic access to these sites is limited to access to our extensive developer APIs.\n\n\
            Your request has been flagged as potentially automated. If you are human user receiving this \
            message, please complete the CAPTCHA (bot test) below and click \"Request Access\".";
        assert!(
            md.len() >= THRESH,
            "fixture must exceed the guard to be meaningful"
        );
        let b = classify_block(
            200,
            Some("text/html"),
            html,
            Some(md),
            false,
            THRESH,
            "https://www.ecfr.gov/current/title-21",
            None,
        )
        .expect("the CAPTCHA wall must be flagged even with substantial markdown");
        assert_eq!(b.vendor, "generic_block");
    }

    #[test]
    fn classify_block_quoted_automated_sentence_without_captcha_is_content() {
        let html = "<html><body><p>The page told users their request has been flagged as \
            potentially automated. Readers were confused.</p></body></html>";
        let md = "The page told users their request has been flagged as potentially automated. \
            Readers were confused, and several wrote in to ask what it meant.";
        assert!(
            classify_block(
                200,
                Some("text/html"),
                html,
                Some(md),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none()
        );
    }

    #[test]
    fn classify_block_long_article_quoting_the_wall_above_a_captcha_form_is_content() {
        let html = r#"<html><body><p>Their request has been flagged as potentially automated, the
            agency said.</p><form><div class="g-recaptcha"></div></form></body></html>"#;
        let md =
            "Their request has been flagged as potentially automated, the agency said. ".repeat(40);
        assert!(
            classify_block(
                200,
                Some("text/html"),
                html,
                Some(&md),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none()
        );
    }

    #[test]
    fn classify_block_wikimedia_200_shell_over_markdown_guard() {
        // Regression for the silent-success bug: Wikimedia's HTTP-200 datacenter
        // ban extracts to ~110 bytes of error prose (> THRESH), so the
        // markdown-substantial guard would suppress the antibot verdict. The
        // strong-marker check must classify it as a block regardless, mirroring
        // the CF strong-marker path.
        let html = r#"<!DOCTYPE html><html lang="en"><title>Wikimedia Error</title>
<div class="content"><h1>Error</h1><p>Contabo networks are forbidden due to abuse.</p></div>
<div class="footer"><p>If you report this error to the Wikimedia System Administrators, please include the details below.</p></div></html>"#;
        // Matches what crw_extract::extract() yields for this shell (~114 bytes).
        let md = "# Wikimedia Error\n\n# Error\n\nContabo networks are forbidden due to abuse. Contact noc@wikimedia.org for assistance.";
        assert!(
            md.len() >= THRESH,
            "fixture must exceed the guard to be meaningful"
        );
        let b = classify_block(
            200,
            Some("text/html"),
            html,
            Some(md),
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("wikimedia datacenter block must be flagged even with substantial markdown");
        assert_eq!(b.vendor, "generic_block");
    }

    // Regression using the ACTUAL text captured in prod (9-day trace-log
    // investigation, 2026-07-15..23) rather than a synthetic fixture — this is
    // exactly what caught the Vercel gap below (the synthetic fixture used to
    // ship that fix was artificially short and never exercised this guard).
    // Raw HTML wasn't captured (format=markdown only); the real markdown
    // stands in for html here since this check is a text match, not
    // DOM-structural.
    #[test]
    fn classify_block_reddit_real_prod_capture() {
        let real_markdown = "You've been blocked by network security.\n\nTo continue, log in to your Reddit account or use your developer token  \n  \nIf you think you've been blocked by mistake, file a ticket below and we'll look into it.\n\n[Log in](https://www.reddit.com/login/) [File a ticket](https://support.reddithelp.com/hc/en-us/requests/new?ticket_form_id=21879292693140)";
        assert!(real_markdown.len() >= THRESH);
        let b = classify_block(
            200,
            Some("text/html"),
            real_markdown,
            Some(real_markdown),
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("the exact text that silently returned success:true 198x in prod must be flagged");
        assert_eq!(b.vendor, "network_security");
    }

    #[test]
    fn classify_block_reddit_network_security_over_markdown_guard() {
        // Regression: Reddit's own block page extracts to ~115 bytes of prose
        // (> THRESH), so without the strong-marker check the guard would
        // suppress the verdict before antibot::classify ever ran.
        let html = "<html><body><p>You've been blocked by network security.</p>\
            <p>To continue, log in to your Reddit account or use your developer token</p></body></html>";
        let md = "You've been blocked by network security.\n\nTo continue, \
            log in to your Reddit account or use your developer token";
        assert!(
            md.len() >= THRESH,
            "fixture must exceed the guard to be meaningful"
        );
        let b = classify_block(
            200,
            Some("text/html"),
            html,
            Some(md),
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("reddit network security block must be flagged even with substantial markdown");
        assert_eq!(b.vendor, "network_security");
    }

    #[test]
    fn classify_block_reddit_phrase_alone_is_not_enough() {
        // Negative: an article that quotes the first half of Reddit's block
        // sentence in isolation (no "log in to your Reddit account" nearby)
        // must NOT be flagged — only the full page's block page trips this.
        let html = "<html><body><article><p>Many scrapers report seeing \
            \"blocked by network security\" style errors when hitting Reddit at \
            scale, which is a common anti-bot pattern across social platforms.</p>\
            </article></body></html>";
        let md = "Many scrapers report seeing \"blocked by network security\" style \
            errors when hitting Reddit at scale, which is a common anti-bot pattern.";
        assert!(md.len() >= THRESH);
        assert!(
            classify_block(
                200,
                Some("text/html"),
                html,
                Some(md),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none(),
            "an article merely discussing the phrase must not be misflagged as a block"
        );
    }

    #[test]
    fn classify_block_cloudflare_hard_block_over_markdown_guard() {
        // Regression: Cloudflare's hard-deny page (no interstitial, so
        // CF_STRONG_MARKERS above doesn't match) extracts to well over THRESH
        // bytes of prose, so it needs its own strong-marker check.
        let html = r#"<html><body><h1>Attention Required! | Cloudflare</h1>
            <p>Please enable cookies.</p>
            <span class="cf-error-code">1020</span>
            <h1>Sorry, you have been blocked</h1>
            <h2>You are unable to access example.com</h2></body></html>"#;
        let md = "# Attention Required! | Cloudflare\n\nPlease enable cookies.\n\n\
            # Sorry, you have been blocked\n\n## You are unable to access example.com";
        assert!(
            md.len() >= THRESH,
            "fixture must exceed the guard to be meaningful"
        );
        let b = classify_block(
            200,
            Some("text/html"),
            html,
            Some(md),
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("cloudflare hard block must be flagged even with substantial markdown");
        assert_eq!(b.vendor, "cloudflare");
    }

    #[test]
    fn classify_block_modern_cf_block_page_without_error_code_span() {
        // The CURRENT Cloudflare block template (scrubbed live capture) has no
        // `cf-error-code` span, so the arm above it never matched and the page
        // fell through to `generic_block`, invisible to the routing learner.
        let html = include_str!("../tests/fixtures/cloudflare_1020_block.html");
        assert!(!html.contains(r#"<span class="cf-error-code">"#));
        let md = "x".repeat(500);
        let out = classify_block(
            403,
            Some("text/html"),
            html,
            Some(&md),
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("the block page must classify");
        assert_eq!(out.vendor, "cloudflare");
        assert!(out.reason.contains("cf-error-details"), "{}", out.reason);
    }

    #[test]
    fn classify_block_cf_error_code_marker_alone_is_not_enough() {
        // Negative: a page that legitimately renders a `cf-error-code` span
        // (e.g. a status/monitoring dashboard embedding one as a live example,
        // not a real hard-block response) but has no "you have been blocked"
        // heading must not be misflagged — the marker alone isn't sufficient,
        // only its co-occurrence with the block heading is.
        let html = r#"<html><body><article><h1>Error code reference</h1>
            <p>Example live element: <span class="cf-error-code">1020</span></p>
            <p>This is a normal reference page with plenty of unrelated
            documentation content describing how status codes are displayed.</p>
            </article></body></html>"#;
        let md = "# Error code reference\n\nExample live element: 1020\n\n\
            This is a normal reference page with plenty of unrelated documentation \
            content describing how status codes are displayed.";
        assert!(md.len() >= THRESH);
        assert!(
            classify_block(
                200,
                Some("text/html"),
                html,
                Some(md),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none(),
            "a page merely rendering the cf-error-code marker without the block heading must not be misflagged"
        );
    }

    #[test]
    fn classify_block_vercel_checkpoint_over_markdown_guard_real_capture() {
        // Regression using the EXACT text captured in prod (2026-07-24 trace-log
        // investigation): the real Vercel checkpoint page's "Website owner?
        // Click here to fix" link pushes it to ~135 bytes, over THRESH, so
        // antibot::classify's Vercel pattern never ran — this shipped once
        // already because the synthetic fixture used to validate that pattern
        // was artificially short (~58 bytes) and never hit this guard.
        let html = "<html><body><h1>Vercel Security Checkpoint</h1>\
            <p>We're verifying your browser</p>\
            <p><a href=\"https://vercel.link/security-checkpoint\">Website owner? Click here to fix</a></p>\
            </body></html>";
        let md = "# Vercel Security Checkpoint\n\nWe're verifying your browser\n\n\
            [Website owner? Click here to fix](https://vercel.link/security-checkpoint)";
        assert!(
            md.len() >= THRESH,
            "this is the real-world case: the fixture must exceed the guard"
        );
        let b = classify_block(
            200,
            Some("text/html"),
            html,
            Some(md),
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("vercel checkpoint must be flagged even with substantial markdown");
        assert_eq!(b.vendor, "vercel");
    }

    #[test]
    fn classify_block_perimeterx_captcha_over_markdown_guard() {
        // Captured live 2026-12-28 from a retail product page: HTTP 200, 532
        // bytes of markdown, returned as a billed success.
        let html = r#"<html lang="en"><head><title>Robot or human?</title></head><body>
            <h1>Robot or human?</h1><div id="px-captcha"></div></body></html>"#;
        let md = "# Robot or human?\n\nActivate and hold the button to confirm that \
            you’re human. Thank You!\n\n* * *\n\n[Terms of Use](https://example.com/terms) \
            [Privacy Policy](https://example.com/privacy)";
        assert!(md.len() >= THRESH, "the fixture must exceed the guard");
        let classify = |html: &str, md: &str| {
            classify_block(
                200,
                Some("text/html"),
                html,
                Some(md),
                false,
                THRESH,
                "https://example.com/",
                None,
            )
        };
        let b = classify(html, md).expect("the captcha page must be a block");
        assert_eq!(b.vendor, "perimeterx");

        // A captcha laid over a page that loaded is still that page.
        assert!(classify(html, &"Real product copy. ".repeat(200)).is_none());
        // So is a loaded page that a selector cut down to a few words.
        let loaded = html.replace(
            "</body>",
            &format!("{}</body>", "<p>copy</p>".repeat(5_000)),
        );
        assert!(classify(&loaded, md).is_none());
        // Text about the captcha is not the captcha.
        let article = "<html><body><p>The widget mounts in a px-captcha div.</p></body></html>";
        assert!(classify(article, md).is_none());
    }

    #[test]
    fn classify_block_vercel_mention_alone_is_not_enough() {
        // Negative: a page that merely mentions Vercel (a common hosting
        // platform) with no checkpoint heading must not be misflagged.
        let html = "<html><body><article><h1>Deploying on Vercel</h1>\
            <p>This site is deployed on Vercel, a popular platform for hosting \
            frontend applications and static sites with automatic previews on \
            every pull request submitted to the repository.</p></article></body></html>";
        let md = "# Deploying on Vercel\n\nThis site is deployed on Vercel, a popular \
            platform for hosting frontend applications and static sites with \
            automatic previews on every pull request submitted to the repository.";
        assert!(md.len() >= THRESH);
        assert!(
            classify_block(
                200,
                Some("text/html"),
                html,
                Some(md),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none(),
            "an article merely mentioning Vercel without the checkpoint heading must not be misflagged"
        );
    }

    #[test]
    fn classify_block_no_block_when_markdown_substantial() {
        // Anti-over-trigger: real recovered content is authoritative even under a
        // soft-block status with CF markers in the (stale) html.
        let html = r#"<html><body><form id="challenge-form" action="/cdn-cgi/?__cf_chl_f_tk=abc"></form></body></html>"#;
        let md = "x".repeat(500);
        assert!(
            classify_block(
                403,
                Some("text/html"),
                html,
                Some(&md),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none()
        );
    }

    #[test]
    fn classify_block_no_block_on_clean_200() {
        let html = "<!doctype html><html><head><title>Article</title></head><body>\
            <article><h1>Hello</h1><p>This is a normal article with plenty of \
            meaningful text content describing something at length.</p></article></body></html>";
        assert!(
            classify_block(
                200,
                Some("text/html"),
                html,
                Some("# Hello\n\nreal body"),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none()
        );
    }

    #[test]
    fn classify_block_screenshot_suppresses_structural_only() {
        // Near-empty 200 shell + screenshot => structural failure suppressed.
        assert!(
            classify_block(
                200,
                Some("text/html"),
                "",
                None,
                true,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none()
        );
        // Positive vendor block is NOT suppressed by a screenshot.
        let html = r#"<html><body><script src="https://captcha-delivery.com/c.js"></script></body></html>"#;
        assert!(
            classify_block(
                403,
                Some("text/html"),
                html,
                None,
                true,
                THRESH,
                "https://example.com/",
                None
            )
            .is_some()
        );
    }

    #[test]
    fn classify_block_pdf_skipped() {
        // PDF branch has empty html — must not false-flag as StructuralFailure.
        assert!(
            classify_block(
                200,
                Some("application/pdf"),
                "",
                None,
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none()
        );
    }

    #[test]
    fn classify_block_skips_non_html_payloads() {
        // A 68-byte requirements.txt from raw.githubusercontent.com came back
        // `success:false` / `anti_bot` in prod: "Near-empty content (68 bytes)
        // with HTTP 200". It is a complete, valid file.
        let txt = "fastapi>=0.110.0\nuvicorn>=0.29.0\npydantic>=2.6\npython-multipart\n";
        assert!(
            classify_block(
                200,
                Some("text/plain"),
                txt,
                Some(txt),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none()
        );
        for ct in [
            "text/csv",
            "application/json",
            "text/markdown",
            "application/javascript",
            "text/css",
        ] {
            assert!(
                classify_block(
                    200,
                    Some(ct),
                    "x",
                    None,
                    false,
                    THRESH,
                    "https://example.com/",
                    None
                )
                .is_none(),
                "{ct} was classified as a block"
            );
        }
    }

    #[test]
    fn classify_block_still_sees_a_vendor_wall_under_a_data_content_type() {
        // Only the HTML SHAPE heuristics are suppressed for non-HTML bodies.
        // DataDome answers XHR-shaped requests with an application/json captcha
        // stub, and that is still a block.
        let json = r#"{"url":"https://geo.captcha-delivery.com/captcha/?initialCid=x"}"#;
        assert!(
            classify_block(
                200,
                Some("application/json"),
                json,
                None,
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_some()
        );
    }

    #[test]
    fn classify_block_still_sees_walls_without_a_content_type() {
        // The guard must not blind the classifier: a wall is html or type-less.
        let html = "<html><body>You've been blocked by network security. \
                    Please log in to your Reddit account.</body></html>";
        assert!(
            classify_block(
                200,
                None,
                html,
                None,
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_some()
        );
    }

    #[test]
    fn classify_block_407_is_our_proxy_not_a_target_block() {
        // 215 records in 14 days of prod were our own DataImpulse egress failing
        // auth, stamped `structural_failure` and poisoning the routing registry.
        assert!(
            classify_block(
                407,
                Some("text/html"),
                "",
                None,
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_none()
        );
        // Everything else with an empty body stays classifiable: a near-empty
        // 403/503 is the canonical CloudFront/Akamai deny signature.
        assert!(
            classify_block(
                403,
                Some("text/html"),
                "",
                None,
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_some()
        );
    }

    #[test]
    fn classify_block_modern_cf_marker_beats_the_markdown_guard() {
        // Why the accepted JS escalation must replace `fetch_result.html`: with
        // the discarded tier's shell still in place, a challenge we SOLVED is
        // stamped `cloudflare` here and `clear_body()` throws the recovery away.
        let html = r#"<html><body><script>window._cf_chl_opt={}</script></body></html>"#;
        let md = "x".repeat(500);
        assert!(
            classify_block(
                200,
                Some("text/html"),
                html,
                Some(&md),
                false,
                THRESH,
                "https://example.com/",
                None
            )
            .is_some()
        );
    }

    fn sample_fetch(status_code: u16, html: &str) -> FetchResult {
        FetchResult {
            cookie_consent: None,
            url: "https://example.com".into(),
            final_url: None,
            status_code,
            html: html.into(),
            content_type: None,
            raw_bytes: None,
            rendered_with: None,
            elapsed_ms: 10,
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

    /// The raw base64 in `FetchResult.screenshot` is wrapped into a `data:`
    /// URL exactly once when building `ScrapeData`, its MIME following the
    /// requested format.
    #[test]
    fn screenshot_wrapped_as_data_url() {
        for (format, want) in [
            (ScreenshotFormat::Png, "data:image/png;base64,AAAQ"),
            (ScreenshotFormat::Jpeg, "data:image/jpeg;base64,AAAQ"),
            (ScreenshotFormat::Webp, "data:image/webp;base64,AAAQ"),
        ] {
            assert_eq!(screenshot_data_url(format, "AAAQ"), want);
        }
    }

    #[test]
    fn screenshot_options_validation_table() {
        let shot = |f: fn(&mut ScrapeRequest)| {
            let mut r = ScrapeRequest {
                url: "https://example.com".into(),
                formats: vec![OutputFormat::Screenshot],
                ..Default::default()
            };
            f(&mut r);
            validate_scrape_template(&r)
        };
        type Edit = fn(&mut ScrapeRequest);
        let rejected: [(Edit, &str); 10] = [
            (
                |r| {
                    r.formats = vec![OutputFormat::Markdown];
                    r.screenshot_selector = Some("#a".into());
                },
                "need 'screenshot' in formats",
            ),
            (
                |r| {
                    r.formats = vec![OutputFormat::Markdown];
                    r.screenshot_format = Some(ScreenshotFormat::Png);
                },
                "need 'screenshot' in formats",
            ),
            (
                |r| {
                    r.formats = vec![OutputFormat::Markdown];
                    r.screenshot_format = Some(ScreenshotFormat::Jpeg);
                    r.screenshot_quality = Some(50);
                },
                "need 'screenshot' in formats",
            ),
            (
                |r| {
                    r.screenshot_selector = Some("#a".into());
                    r.screenshot_full_page = true;
                },
                "screenshotFullPage",
            ),
            (
                |r| r.screenshot_selector = Some(String::new()),
                "screenshotSelector must not be empty",
            ),
            (
                |r| r.screenshot_selector = Some("   ".into()),
                "screenshotSelector must not be empty",
            ),
            (|r| r.screenshot_selector = Some("a".repeat(2049)), "2048"),
            (
                |r| {
                    r.screenshot_format = Some(ScreenshotFormat::Jpeg);
                    r.screenshot_quality = Some(0);
                },
                "between 1 and 100",
            ),
            (
                |r| {
                    r.screenshot_format = Some(ScreenshotFormat::Webp);
                    r.screenshot_quality = Some(101);
                },
                "between 1 and 100",
            ),
            (
                |r| {
                    r.screenshot_format = Some(ScreenshotFormat::Png);
                    r.screenshot_quality = Some(80);
                },
                "jpeg and webp only",
            ),
        ];
        for (i, (f, needle)) in rejected.into_iter().enumerate() {
            match shot(f) {
                Err(crw_core::error::CrwError::InvalidRequest(m)) => {
                    assert!(m.contains(needle), "case {i}: {m:?} lacks {needle:?}")
                }
                other => panic!("case {i}: expected a 400, got {other:?}"),
            }
        }
        // Quality with no format means png.
        assert!(shot(|r| r.screenshot_quality = Some(80)).is_err());

        let accepted: [Edit; 7] = [
            |_| {},
            |r| r.screenshot_selector = Some("#readme".into()),
            |r| r.screenshot_selector = Some("a".repeat(2048)),
            // Chrome accepts state pseudo-classes a static parser refuses.
            |r| r.screenshot_selector = Some("a:hover, input:checked".into()),
            |r| r.screenshot_format = Some(ScreenshotFormat::Png),
            |r| {
                r.screenshot_format = Some(ScreenshotFormat::Jpeg);
                r.screenshot_quality = Some(1);
            },
            |r| {
                r.screenshot_selector = Some(".infobox".into());
                r.screenshot_format = Some(ScreenshotFormat::Webp);
                r.screenshot_quality = Some(100);
            },
        ];
        for (i, f) in accepted.into_iter().enumerate() {
            assert!(shot(f).is_ok(), "accepted case {i} was rejected");
        }
        // Full page alone, and a plain non-screenshot request, are untouched.
        assert!(shot(|r| r.screenshot_full_page = true).is_ok());
        assert!(
            validate_scrape_template(&ScrapeRequest {
                url: "https://example.com".into(),
                ..Default::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn screenshot_only_selector_miss_is_nothing_usable_and_names_the_selector() {
        let shot_only = [OutputFormat::Screenshot];
        let miss = |status: u16| {
            let mut d = ScrapeData::default();
            d.metadata.status_code = status;
            // Both warning fields carry something else; the selector still wins.
            d.warning = Some("Target returned 404".into());
            d.warnings = vec![
                "redirected_to: https://example.com/x".into(),
                crw_renderer::SCREENSHOT_SELECTOR_NO_MATCH.into(),
            ];
            d
        };
        let b = screenshot_selector_miss(&miss(200), &shot_only, true).expect("a miss");
        assert_eq!(b.vendor, STRUCTURAL_FAILURE_VENDOR);
        assert_eq!(b.reason, crw_renderer::SCREENSHOT_SELECTOR_NO_MATCH);
        assert_eq!(
            b.message(),
            "No usable content could be extracted (screenshotSelector matched no visible element)"
        );
        let mut d = miss(200);
        d.warnings = vec![crw_renderer::SCREENSHOT_SELECTOR_INVALID.into()];
        assert_eq!(
            screenshot_selector_miss(&d, &shot_only, true)
                .unwrap()
                .reason,
            crw_renderer::SCREENSHOT_SELECTOR_INVALID
        );
        // Screenshot-only on a 404: no body to judge the error page by, so the
        // selector is the reason given.
        assert!(screenshot_selector_miss(&miss(404), &shot_only, true).is_some());
        // With a measured (empty) body the origin's error status keeps its own
        // verdict, as on every other scrape.
        let mut d = miss(404);
        d.markdown = Some(String::new());
        let md_shot = [OutputFormat::Markdown, OutputFormat::Screenshot];
        assert!(d.http_error().is_some());
        assert!(screenshot_selector_miss(&d, &md_shot, true).is_none());
        // An existing wall verdict is kept.
        let mut d = miss(200);
        d.block = Some(BlockOutcome {
            vendor: "cloudflare".into(),
            reason: "challenge".into(),
        });
        assert!(screenshot_selector_miss(&d, &shot_only, true).is_none());
        // Another requested format delivered: a warning, not a failure.
        let mut d = miss(200);
        d.markdown = Some("Real page text.".into());
        assert!(
            screenshot_selector_miss(
                &d,
                &[OutputFormat::Markdown, OutputFormat::Screenshot],
                true
            )
            .is_none()
        );
        // A capture that came back, or no selector warning: nothing to stamp.
        let mut d = miss(200);
        d.screenshot = Some("data:image/png;base64,AA".into());
        assert!(screenshot_selector_miss(&d, &shot_only, true).is_none());
        // A selector capture that failed with no selector warning (the page
        // broke the probe, a CDP error) is still a failure, never billed.
        let mut d = miss(200);
        d.warnings.clear();
        assert_eq!(
            screenshot_selector_miss(&d, &shot_only, true)
                .unwrap()
                .reason,
            SCREENSHOT_CAPTURE_FAILED
        );
        // No selector: the existing screenshot path is untouched.
        assert!(screenshot_selector_miss(&miss(200), &shot_only, false).is_none());
    }

    /// A selector that matched nothing still counts as a capture for the
    /// near-empty structural heuristic, so the miss alone cannot turn a sparse
    /// page into `structural_failure`.
    #[test]
    fn screenshot_selector_miss_does_not_flip_a_sparse_page_to_structural_failure() {
        let sparse = "<html><body><div id=\"app\"></div></body></html>";
        let classify = |shot: bool| {
            classify_block(
                200,
                Some("text/html"),
                sparse,
                Some(""),
                shot,
                THRESH,
                "https://example.com/",
                None,
            )
        };
        // Without a capture the page is structural_failure, as today.
        assert!(classify(false).is_some());
        for miss in [
            crw_renderer::SCREENSHOT_SELECTOR_NO_MATCH,
            crw_renderer::SCREENSHOT_SELECTOR_INVALID,
        ] {
            let warnings = vec!["redirected_to: x".to_string(), miss.to_string()];
            assert!(screenshot_attempted(false, &warnings));
            assert!(classify(screenshot_attempted(false, &warnings)).is_none());
        }
        assert!(screenshot_attempted(true, &[]));
        assert!(!screenshot_attempted(
            false,
            &["summary failed: x".to_string()]
        ));
    }

    #[test]
    fn redirect_material_detects_path_to_root_collapse() {
        assert!(redirect_is_material(
            "https://northernair.ca/history.htm",
            "https://northernair.ca/"
        ));
    }

    #[test]
    fn redirect_material_detects_host_change() {
        assert!(redirect_is_material(
            "https://example.com/path",
            "https://other.com/path"
        ));
    }

    #[test]
    fn redirect_material_ignores_trailing_slash() {
        assert!(!redirect_is_material(
            "https://example.com/path",
            "https://example.com/path/"
        ));
    }

    #[test]
    fn redirect_material_ignores_query_only_change() {
        assert!(!redirect_is_material(
            "https://example.com/page",
            "https://example.com/page?utm=x"
        ));
    }

    #[test]
    fn warning_detects_target_status_codes() {
        let warning = derive_target_warning(&sample_fetch(403, "<html></html>"));
        assert_eq!(warning.as_deref(), Some("Target returned 403 Forbidden"));
    }

    #[test]
    fn cdn_origin_errors_are_failures_not_pages() {
        // Cloudflare's private 52x range: generated by the CDN, never by an
        // origin, so the body is always the CDN's own error page.
        for status in 520..=527 {
            assert!(
                is_cdn_origin_error(status),
                "{status} not treated as a CDN origin error"
            );
        }
        // Everything around it must be untouched. 502/503/504 are ordinary
        // gateway statuses that a real origin (or its reverse proxy) does emit,
        // and a 503 maintenance page can be content the caller wants. 530 is
        // excluded deliberately: it carries a Cloudflare 1XXX code that includes
        // firewall denials (1020), which is a block on us rather than a broken
        // origin, and a different egress can clear it — see the doc comment.
        for status in [
            200, 301, 403, 404, 429, 500, 502, 503, 504, 508, 519, 528, 530,
        ] {
            assert!(
                !is_cdn_origin_error(status),
                "{status} wrongly treated as a CDN origin error"
            );
        }
    }

    #[test]
    fn cdn_origin_error_page_defeats_the_body_length_guard() {
        // The reason this needs its own rule rather than a bigger threshold: the
        // scrape routes fail a `>= 400` only when the body is under 200 bytes,
        // and a real Cloudflare 522 page renders to ~1250 bytes of markdown.
        let body = "You\n\n### Browser\n\nWorking\n\n### Cloudflare\n\nWorking\n\nwww.example.com\n\n### Host\n\nError\n\n## What happened?\n\nThe initial connection between Cloudflare's network and the origin web server timed out.".repeat(4);
        assert!(
            body.len() > 200,
            "fixture must exceed the routes' 200-byte guard"
        );
        assert!(is_cdn_origin_error(522));
    }

    #[test]
    fn warning_detects_block_markers() {
        let warning = derive_target_warning(&sample_fetch(
            200,
            "<html><title>Just a moment</title><body>cf-browser-verification</body></html>",
        ));
        assert_eq!(warning.as_deref(), Some("Blocked by anti-bot protection"));
    }

    #[test]
    fn empty_truncated_render_is_a_failure_not_an_empty_page() {
        let md = [OutputFormat::Markdown];
        // The billed-blank-page case: budget expired, nothing extracted.
        assert!(is_empty_truncated_render(true, &md, None));
        assert!(is_empty_truncated_render(true, &md, Some("   \n ")));
        // A thin-but-present body is a quality judgment, not a missing answer —
        // failing it would cost recall.
        assert!(!is_empty_truncated_render(true, &md, Some("# Title")));
        // An empty page that rendered fully is genuinely empty; say so.
        assert!(!is_empty_truncated_render(false, &md, None));
        // A caller who wanted raw HTML can still use a partial DOM.
        assert!(!is_empty_truncated_render(
            true,
            &[OutputFormat::RawHtml],
            None
        ));
    }

    #[test]
    fn a_wall_status_on_a_settled_render_is_not_a_timeout() {
        // Settled render, origin refused with a wall status: report the wall.
        assert!(status_wall_explains_empty_render(true, true, 406));
        assert!(status_wall_explains_empty_render(true, true, 403));
        assert!(status_wall_explains_empty_render(true, true, 451));
        // Unsettled: the page may still have been loading, keep the timeout.
        assert!(!status_wall_explains_empty_render(true, false, 406));
        // No block verdict: nothing says the body is a refusal.
        assert!(!status_wall_explains_empty_render(false, true, 406));
        // 404/410/500 are about the body, not a wall; a 200 is not a refusal.
        assert!(!status_wall_explains_empty_render(true, true, 404));
        assert!(!status_wall_explains_empty_render(true, true, 410));
        assert!(!status_wall_explains_empty_render(true, true, 500));
        assert!(!status_wall_explains_empty_render(true, true, 200));
    }

    fn att(
        tier: &str,
        reason: Option<&str>,
        status: Option<u16>,
        text: Option<usize>,
    ) -> RenderAttempt {
        RenderAttempt {
            tier: tier.into(),
            result: crw_core::types::AttemptResult::Rejected,
            reason: reason.map(str::to_string),
            code: None,
            status,
            text_len: text,
            ms: 0,
            round: 1,
            served: false,
        }
    }

    /// The prod chain for istanbulbaku.com: plain HTTP got an empty 200 and
    /// every browser tier a blank document.
    fn empty_origin_chain() -> Vec<RenderAttempt> {
        vec![
            att("http", Some("emptyBody"), Some(200), Some(0)),
            att("lightpanda", Some("placeholderContent"), Some(200), Some(0)),
            att("chrome", Some("placeholderContent"), Some(200), Some(0)),
            att("chrome_proxy", Some("armRejected"), Some(200), Some(0)),
        ]
    }

    const BLANK_DOM: &str = "<html><head></head><body></body></html>";

    fn err(tier: &str, reason: &str, code: Option<&str>) -> RenderAttempt {
        RenderAttempt {
            result: crw_core::types::AttemptResult::Error,
            code: code.map(str::to_string),
            ..att(tier, Some(reason), None, None)
        }
    }

    /// The prod chain for budget.ny.gov on 2026-12-17: the origin resets every
    /// client, lightpanda settles on an empty page with no status.
    fn reset_origin_chain() -> Vec<RenderAttempt> {
        vec![
            err("http", "httpError", None),
            err("impersonated-http", "httpError", None),
            att("lightpanda", Some("placeholderContent"), Some(0), Some(0)),
            err("chrome", "rendererError", Some("ERR_CONNECTION_RESET")),
            err(
                "chrome_proxy",
                "rendererError",
                Some("ERR_TUNNEL_CONNECTION_FAILED"),
            ),
        ]
    }

    #[test]
    fn a_reset_on_every_tier_is_not_a_timeout() {
        assert!(no_tier_reached_origin(&reset_origin_chain()));
        // Skipped tiers say nothing either way.
        let mut chain = reset_origin_chain();
        chain.push(RenderAttempt {
            result: crw_core::types::AttemptResult::Skipped,
            ..att("camoufox", Some("budget"), None, None)
        });
        assert!(no_tier_reached_origin(&chain));
    }

    #[test]
    fn any_sign_of_a_slow_origin_keeps_the_timeout() {
        assert!(!no_tier_reached_origin(&[]));
        // A browser tier timed out: the origin may just be slow.
        let mut chain = reset_origin_chain();
        chain[3] = err("chrome", "timeout", None);
        assert!(!no_tier_reached_origin(&chain));
        let mut chain = reset_origin_chain();
        chain[3] = err("chrome", "rendererError", Some("ERR_TIMED_OUT"));
        assert!(!no_tier_reached_origin(&chain));
        // Some tier got a status or text back.
        let mut chain = reset_origin_chain();
        chain[2].status = Some(200);
        assert!(!no_tier_reached_origin(&chain));
        let mut chain = reset_origin_chain();
        chain[2].text_len = Some(40);
        assert!(!no_tier_reached_origin(&chain));
        // The HTTP tier answered (empty body), so the origin is reachable.
        let mut chain = reset_origin_chain();
        chain[0] = att("http", Some("emptyBody"), Some(200), Some(0));
        chain[1] = att("impersonated-http", Some("emptyBody"), Some(200), Some(0));
        assert!(!no_tier_reached_origin(&chain));
        // A slow origin: HTTP read timeouts record as httpError and a browser
        // nav budget leaves a blank status-0 page, with no closed connection.
        let chain = vec![
            err("http", "httpError", None),
            err("impersonated-http", "httpError", None),
            att("chrome", Some("placeholderContent"), Some(0), Some(0)),
        ];
        assert!(!no_tier_reached_origin(&chain));
        // Only the proxy tier's tunnel failed, which can be our own proxy.
        let mut chain = reset_origin_chain();
        chain[3] = att("chrome", Some("placeholderContent"), Some(0), Some(0));
        assert!(!no_tier_reached_origin(&chain));
        // HTTP timed out rather than failing to connect.
        let mut chain = reset_origin_chain();
        chain[0] = err("http", "timeout", None);
        chain[1] = err("impersonated-http", "timeout", None);
        assert!(!no_tier_reached_origin(&chain));
    }

    #[test]
    fn an_empty_origin_is_an_empty_document() {
        assert_eq!(
            origin_served_empty_document(&empty_origin_chain(), BLANK_DOM),
            Some(200)
        );
        // An errored tier says nothing about the body and does not veto it.
        let mut chain = empty_origin_chain();
        chain.push(RenderAttempt {
            result: crw_core::types::AttemptResult::Error,
            ..att("chrome_proxy", Some("timeout"), None, None)
        });
        assert_eq!(origin_served_empty_document(&chain, BLANK_DOM), Some(200));
        // A 202 (an AWS-WAF host answering content-length 0) carries its status.
        let mut chain = empty_origin_chain();
        chain[0].status = Some(202);
        assert_eq!(origin_served_empty_document(&chain, BLANK_DOM), Some(202));
    }

    #[test]
    fn anything_short_of_proof_keeps_the_timeout() {
        // No recorder (every surface but /v1/scrape): nothing to go on.
        assert_eq!(origin_served_empty_document(&[], BLANK_DOM), None);
        // The HTTP body was not empty: the page may just be slow.
        let mut chain = empty_origin_chain();
        chain[0].reason = Some("thinContent".into());
        assert_eq!(origin_served_empty_document(&chain, BLANK_DOM), None);
        // A non-2xx emptyBody cannot happen, but is not taken on trust.
        let mut chain = empty_origin_chain();
        chain[0].status = Some(500);
        assert_eq!(origin_served_empty_document(&chain, BLANK_DOM), None);
        // Some tier saw text, so the origin is not empty for everyone.
        let mut chain = empty_origin_chain();
        chain[2].text_len = Some(1200);
        assert_eq!(origin_served_empty_document(&chain, BLANK_DOM), None);
        // No browser tier answered with a body (all errored or skipped): the
        // browser never saw what the site serves it.
        let chain = vec![
            att("http", Some("emptyBody"), Some(200), Some(0)),
            att("impersonated-http", Some("emptyBody"), Some(200), Some(0)),
            att("chrome", Some("timeout"), None, None),
        ];
        assert_eq!(origin_served_empty_document(&chain, BLANK_DOM), None);
        // The body we ended with still had a bundle or a redirect to run.
        for html in [
            "<html><head><script src=\"/app.js\"></script></head><body></body></html>",
            "<html><head><meta http-equiv=\"refresh\" content=\"0;url=/home\"></head></html>",
        ] {
            assert_eq!(
                origin_served_empty_document(&empty_origin_chain(), html),
                None,
                "{html}"
            );
        }
    }

    #[test]
    fn a_selector_miss_on_a_settled_render_is_not_a_timeout() {
        let miss = vec![crw_extract::SELECTOR_NO_MATCH.to_string()];
        // Settled snapshot with text, selector matched nothing: the miss explains it.
        assert!(selector_explains_empty_render(true, true, &miss));
        // Unsettled: the element may still have been loading, keep the timeout.
        assert!(!selector_explains_empty_render(false, true, &miss));
        // Settled but no text: a shell that never rendered, keep the timeout.
        assert!(!selector_explains_empty_render(true, false, &miss));
        // No selector miss: an empty settled render stays a timeout as before.
        assert!(!selector_explains_empty_render(true, true, &[]));
        assert!(!selector_explains_empty_render(
            true,
            true,
            &["redirected_to: https://example.org/".to_string()]
        ));
        // The guard's input: an unhydrated shell is thin even with a bootstrap
        // blob in the body, while a rendered page with prose is not.
        let shell = format!(
            r#"<html><body><div id="root"></div><script id="__NEXT_DATA__">{}</script></body></html>"#,
            "{\"props\":1}".repeat(200)
        );
        assert!(crw_renderer::detector::looks_like_thin_html(&shell));
        let page = format!(
            "<html><body><p>{}</p></body></html>",
            "This domain is for use in documentation examples. ".repeat(8)
        );
        assert!(!crw_renderer::detector::looks_like_thin_html(&page));
    }

    #[test]
    fn warning_keeps_js_escalation_failure_alongside_a_block() {
        // A block page is the likeliest body to be holding a failed-ladder
        // explanation, and the docs tell callers to look for that prefix. The
        // block marker used to short-circuit and drop it.
        let mut fetch = sample_fetch(
            200,
            "<html><title>Just a moment</title><body>cf-browser-verification</body></html>",
        );
        fetch.warning = Some(format!(
            "{} Timeout after 5000ms",
            crw_renderer::JS_ESCALATION_FAILED
        ));
        let warning = derive_target_warning(&fetch).expect("both signals expected");
        assert!(
            warning.contains("Blocked by anti-bot protection"),
            "{warning}"
        );
        assert!(warning.contains("js_escalation_failed"), "{warning}");
    }

    #[test]
    fn warning_skips_legit_pages_mentioning_captcha() {
        // Regression: HN front page used to false-positive because the headline
        // "Google broke reCAPTCHA…" matched a bare "captcha" substring marker.
        let warning = derive_target_warning(&sample_fetch(
            200,
            "<html><body>Google broke reCAPTCHA for de-googled Android users</body></html>",
        ));
        assert!(warning.is_none(), "got false-positive: {warning:?}");
    }

    // ── canonical_status_text ───────────────────────────────────────────────

    #[test]
    fn canonical_status_text_maps_every_documented_code() {
        let cases: [(u16, &str); 13] = [
            (400, "Bad Request"),
            (401, "Unauthorized"),
            (403, "Forbidden"),
            (404, "Not Found"),
            (405, "Method Not Allowed"),
            (408, "Request Timeout"),
            (410, "Gone"),
            (429, "Too Many Requests"),
            (451, "Unavailable For Legal Reasons"),
            (500, "Internal Server Error"),
            (502, "Bad Gateway"),
            (503, "Service Unavailable"),
            (504, "Gateway Timeout"),
        ];
        for (code, text) in cases {
            assert_eq!(canonical_status_text(code), text, "status {code}");
        }
    }

    #[test]
    fn canonical_status_text_falls_back_to_error_for_unmapped_codes() {
        for code in [200, 301, 402, 406, 418, 499, 501, 507, 599] {
            assert_eq!(
                canonical_status_text(code),
                "Error",
                "status {code} should not have a specific mapping"
            );
        }
    }

    #[test]
    fn canonical_status_text_boundary_around_a_mapped_code() {
        // 429 is mapped, its neighbors are not.
        assert_eq!(canonical_status_text(428), "Error");
        assert_eq!(canonical_status_text(429), "Too Many Requests");
        assert_eq!(canonical_status_text(430), "Error");
    }

    // ── change_tracking_mode_label ──────────────────────────────────────────

    fn ct_opts(modes: Vec<ChangeTrackingMode>) -> crw_core::types::ChangeTrackingOptions {
        crw_core::types::ChangeTrackingOptions {
            modes,
            ..Default::default()
        }
    }

    #[test]
    fn change_tracking_label_binary_for_non_text_content_type() {
        assert_eq!(
            change_tracking_mode_label(&ct_opts(vec![]), Some("image/png")),
            "binary"
        );
        assert_eq!(
            change_tracking_mode_label(&ct_opts(vec![]), Some("application/octet-stream")),
            "binary"
        );
    }

    #[test]
    fn change_tracking_label_empty_modes_defaults_to_git_diff() {
        // `opts.modes.is_empty()` counts as gitDiff per the doc comment.
        assert_eq!(
            change_tracking_mode_label(&ct_opts(vec![]), None),
            "gitDiff"
        );
    }

    #[test]
    fn change_tracking_label_explicit_git_diff_only() {
        assert_eq!(
            change_tracking_mode_label(&ct_opts(vec![ChangeTrackingMode::GitDiff]), None),
            "gitDiff"
        );
    }

    #[test]
    fn change_tracking_label_json_only() {
        assert_eq!(
            change_tracking_mode_label(&ct_opts(vec![ChangeTrackingMode::Json]), None),
            "json"
        );
    }

    #[test]
    fn change_tracking_label_mixed_modes() {
        assert_eq!(
            change_tracking_mode_label(
                &ct_opts(vec![ChangeTrackingMode::GitDiff, ChangeTrackingMode::Json]),
                None
            ),
            "mixed"
        );
    }

    #[test]
    fn change_tracking_label_content_type_none_is_text() {
        // No content type means "assume text" (`is_none_or`).
        assert_eq!(
            change_tracking_mode_label(&ct_opts(vec![ChangeTrackingMode::Json]), None),
            "json"
        );
    }

    #[test]
    fn change_tracking_label_content_type_case_and_charset_insensitive() {
        assert_eq!(
            change_tracking_mode_label(&ct_opts(vec![]), Some("TEXT/PLAIN; charset=utf-8")),
            "gitDiff"
        );
        assert_eq!(
            change_tracking_mode_label(&ct_opts(vec![]), Some("application/XML")),
            "gitDiff"
        );
    }

    #[test]
    fn change_tracking_label_json_modes_irrelevant_under_binary_type() {
        // Binary short-circuits before the modes are even inspected.
        assert_eq!(
            change_tracking_mode_label(
                &ct_opts(vec![ChangeTrackingMode::GitDiff, ChangeTrackingMode::Json]),
                Some("image/jpeg")
            ),
            "binary"
        );
    }

    // ── normalized_host ──────────────────────────────────────────────────────

    #[test]
    fn normalized_host_lowercases_the_host() {
        assert_eq!(
            normalized_host("https://EXAMPLE.com/path"),
            Some("example.com".to_string())
        );
    }

    #[test]
    fn normalized_host_strips_a_leading_www() {
        assert_eq!(
            normalized_host("https://www.example.com/"),
            Some("example.com".to_string())
        );
    }

    #[test]
    fn normalized_host_strips_only_one_leading_www() {
        assert_eq!(
            normalized_host("https://www.www.example.com/"),
            Some("www.example.com".to_string())
        );
    }

    #[test]
    fn normalized_host_bracketed_ipv6() {
        assert_eq!(
            normalized_host("http://[::1]:8080/"),
            Some("[::1]".to_string())
        );
    }

    #[test]
    fn normalized_host_none_for_unparseable_url() {
        assert_eq!(normalized_host("not a url at all"), None);
    }

    #[test]
    fn normalized_host_none_for_hostless_scheme() {
        assert_eq!(normalized_host("mailto:foo@example.com"), None);
    }

    #[test]
    fn normalized_host_preserves_trailing_dot() {
        assert_eq!(
            normalized_host("https://example.com./x"),
            Some("example.com.".to_string())
        );
    }

    // ── build_byok_llm_config ────────────────────────────────────────────────

    #[test]
    fn byok_config_none_without_an_api_key() {
        let req = ScrapeRequest::default();
        assert!(build_byok_llm_config(&req, None).is_none());
        assert!(build_byok_llm_config(&req, Some(&LlmConfig::default())).is_none());
    }

    #[test]
    fn byok_config_uses_request_key_over_defaults_when_no_server_cfg() {
        let req = ScrapeRequest {
            llm_api_key: Some("sk-test".to_string()),
            ..Default::default()
        };
        let cfg = build_byok_llm_config(&req, None).expect("api key present");
        assert_eq!(cfg.api_key, "sk-test");
        assert_eq!(cfg.provider, LlmConfig::default().provider);
        assert_eq!(cfg.model, LlmConfig::default().model);
        assert_eq!(cfg.base_url, None);
    }

    #[test]
    fn byok_config_inherits_non_credential_fields_from_server_config() {
        let server = LlmConfig {
            max_tokens: 9999,
            max_concurrency: 42,
            provider: "azure".to_string(),
            ..LlmConfig::default()
        };
        let req = ScrapeRequest {
            llm_api_key: Some("sk-test".to_string()),
            ..Default::default()
        };
        let cfg = build_byok_llm_config(&req, Some(&server)).expect("api key present");
        assert_eq!(
            cfg.api_key, "sk-test",
            "credential must come from the request"
        );
        assert_eq!(
            cfg.max_tokens, 9999,
            "non-credential fields inherit from server cfg"
        );
        assert_eq!(cfg.max_concurrency, 42);
        assert_eq!(
            cfg.provider, "azure",
            "not overridden, so server's provider wins"
        );
    }

    #[test]
    fn byok_config_llm_provider_override_wins() {
        let server = LlmConfig {
            provider: "azure".to_string(),
            ..LlmConfig::default()
        };
        let req = ScrapeRequest {
            llm_api_key: Some("sk-test".to_string()),
            llm_provider: Some("openai".to_string()),
            ..Default::default()
        };
        let cfg = build_byok_llm_config(&req, Some(&server)).unwrap();
        assert_eq!(cfg.provider, "openai");
    }

    #[test]
    fn byok_config_llm_model_override_wins() {
        let req = ScrapeRequest {
            llm_api_key: Some("sk-test".to_string()),
            llm_model: Some("gpt-5".to_string()),
            ..Default::default()
        };
        let cfg = build_byok_llm_config(&req, None).unwrap();
        assert_eq!(cfg.model, "gpt-5");
    }

    #[test]
    fn byok_config_base_url_override_wins() {
        let req = ScrapeRequest {
            llm_api_key: Some("sk-test".to_string()),
            base_url: Some("https://byok.example.com/v1".to_string()),
            ..Default::default()
        };
        let cfg = build_byok_llm_config(&req, None).unwrap();
        assert_eq!(cfg.base_url.as_deref(), Some("https://byok.example.com/v1"));
        // A caller-chosen endpoint runs on the SSRF-guarded LLM client.
        assert!(cfg.endpoint_from_request);
        // Without `baseUrl` the operator's endpoint is used, unguarded.
        let server = LlmConfig {
            base_url: Some("http://localhost:11434/v1".to_string()),
            ..LlmConfig::default()
        };
        let req = ScrapeRequest {
            llm_api_key: Some("sk-test".to_string()),
            ..Default::default()
        };
        let cfg = build_byok_llm_config(&req, Some(&server)).unwrap();
        assert!(!cfg.endpoint_from_request);
    }

    #[tokio::test]
    async fn caller_llm_endpoint_on_a_blocked_destination_is_refused() {
        for base_url in [
            "http://127.0.0.1:9009",
            "http://169.254.169.254/latest",
            "http://[::1]:11434/v1",
            "http://localhost:11434/v1",
            "file:///etc/passwd",
        ] {
            let err = check_caller_llm_endpoint(base_url)
                .await
                .expect_err(base_url);
            assert!(
                matches!(err, crw_core::error::CrwError::InvalidRequest(_)),
                "{base_url}: {err:?}"
            );
        }
        assert!(
            check_caller_llm_endpoint("https://93.184.215.14/v1")
                .await
                .is_ok()
        );
        // A name that does not resolve: fail-closed, but a 422, not the caller's 400.
        assert!(matches!(
            check_caller_llm_endpoint("https://nonexistent.invalid/v1").await,
            Err(crw_core::error::CrwError::TargetUnreachable(_))
        ));
    }

    #[test]
    fn byok_config_combines_all_overrides_with_retained_server_fields() {
        let server = LlmConfig {
            max_tokens: 500,
            ..LlmConfig::default()
        };
        let req = ScrapeRequest {
            llm_api_key: Some("sk-combo".to_string()),
            llm_provider: Some("anthropic".to_string()),
            llm_model: Some("claude".to_string()),
            base_url: Some("https://combo.example.com".to_string()),
            ..Default::default()
        };
        let cfg = build_byok_llm_config(&req, Some(&server)).unwrap();
        assert_eq!(cfg.api_key, "sk-combo");
        assert_eq!(cfg.provider, "anthropic");
        assert_eq!(cfg.model, "claude");
        assert_eq!(cfg.base_url.as_deref(), Some("https://combo.example.com"));
        assert_eq!(cfg.max_tokens, 500, "server field not overridden stays");
    }

    // ── formats_include_json / formats_include_summary ──────────────────────

    #[test]
    fn formats_include_json_false_on_empty() {
        assert!(!formats_include_json(&[]));
    }

    #[test]
    fn formats_include_json_true_when_present() {
        assert!(formats_include_json(&[OutputFormat::Json]));
    }

    #[test]
    fn formats_include_summary_false_on_empty() {
        assert!(!formats_include_summary(&[]));
    }

    #[test]
    fn formats_include_summary_true_when_present() {
        assert!(formats_include_summary(&[OutputFormat::Summary]));
    }

    #[test]
    fn formats_include_json_and_summary_are_independent() {
        let both = [
            OutputFormat::Markdown,
            OutputFormat::Json,
            OutputFormat::Summary,
        ];
        assert!(formats_include_json(&both));
        assert!(formats_include_summary(&both));
        let markdown_only = [OutputFormat::Markdown];
        assert!(!formats_include_json(&markdown_only));
        assert!(!formats_include_summary(&markdown_only));
    }

    // ── detect_block_interstitial ────────────────────────────────────────────

    #[test]
    fn detect_interstitial_every_marker_trips_the_generic_message() {
        let markers = [
            "just a moment",
            "attention required",
            "cf-browser-verification",
            "cf-challenge",
            "captcha-delivery.com",
            "datadome captcha",
            "px-captcha",
            "_px3=",
            "_abck=",
            "ak-challenge",
        ];
        for marker in markers {
            let html = format!("<html><body>filler text {marker} more filler</body></html>");
            assert_eq!(
                detect_block_interstitial(&html),
                Some("Blocked by anti-bot protection".to_string()),
                "marker {marker} was not detected"
            );
        }
    }

    #[test]
    fn detect_interstitial_is_case_insensitive() {
        assert_eq!(
            detect_block_interstitial("<html><body>JUST A MOMENT...</body></html>"),
            Some("Blocked by anti-bot protection".to_string())
        );
        assert_eq!(
            detect_block_interstitial("<html><body>Cf-Browser-Verification</body></html>"),
            Some("Blocked by anti-bot protection".to_string())
        );
    }

    #[test]
    fn detect_interstitial_none_on_ordinary_content() {
        let html = "<html><body><article><h1>Weekly digest</h1><p>Nothing scary here, \
            just a regular newsletter about gardening.</p></article></body></html>";
        assert_eq!(detect_block_interstitial(html), None);
    }

    #[test]
    fn detect_interstitial_skips_pages_over_50kb() {
        // "Just a moment" is a real Cloudflare marker, but a 50KB+ page can't be
        // a pure interstitial shell, so the size guard suppresses it.
        let mut html = "<html><body>".to_string();
        html.push_str(&"filler ".repeat(8000)); // > 50_000 bytes
        html.push_str("just a moment</body></html>");
        assert!(html.len() > 50_000);
        assert_eq!(detect_block_interstitial(&html), None);
    }

    #[test]
    fn detect_interstitial_boundary_at_exactly_50kb_still_scans() {
        let filler = "a".repeat(50_000 - "just a moment".len());
        let html = format!("{filler}just a moment");
        assert_eq!(html.len(), 50_000, "fixture must land exactly on the guard");
        assert_eq!(
            detect_block_interstitial(&html),
            Some("Blocked by anti-bot protection".to_string()),
            "the guard is `> 50_000`, so exactly 50_000 bytes must still be scanned"
        );
    }

    #[test]
    fn detect_interstitial_boundary_at_50kb_plus_one_is_skipped() {
        let filler = "a".repeat(50_001 - "just a moment".len());
        let html = format!("{filler}just a moment");
        assert_eq!(html.len(), 50_001);
        assert_eq!(detect_block_interstitial(&html), None);
    }

    #[test]
    fn detect_interstitial_multiple_markers_still_returns_the_generic_message() {
        let html = "<html><body>just a moment, cf-browser-verification, _abck=xyz</body></html>";
        assert_eq!(
            detect_block_interstitial(html),
            Some("Blocked by anti-bot protection".to_string())
        );
    }

    #[test]
    fn detect_interstitial_empty_string() {
        assert_eq!(detect_block_interstitial(""), None);
    }

    // ── looks_like_parked_domain (direct) ────────────────────────────────────

    #[test]
    fn parked_domain_body_at_exactly_the_size_cap_is_still_checked() {
        // Filler is spaces (not word characters) so it neither breaks the
        // trailing `\b` after "sale" nor collides with the regex's left guard.
        let filler = " ".repeat(PARKED_MAX_BODY_BYTES - "arym.com is for sale".len());
        let md = format!("arym.com is for sale{filler}");
        assert_eq!(md.len(), PARKED_MAX_BODY_BYTES);
        assert!(looks_like_parked_domain(&md, "https://arym.com/", None));
    }

    #[test]
    fn parked_domain_body_one_byte_over_the_cap_is_rejected() {
        let filler = "x".repeat(PARKED_MAX_BODY_BYTES - "arym.com is for sale".len() + 1);
        let md = format!("arym.com is for sale{filler}");
        assert_eq!(md.len(), PARKED_MAX_BODY_BYTES + 1);
        assert!(!looks_like_parked_domain(&md, "https://arym.com/", None));
    }

    #[test]
    fn parked_domain_no_usable_host_never_matches() {
        assert!(!looks_like_parked_domain(
            "arym.com is for sale",
            "not a url",
            None
        ));
        assert!(!looks_like_parked_domain(
            "arym.com is for sale",
            "not a url",
            Some("also not a url")
        ));
    }

    #[test]
    fn parked_domain_matches_on_final_url_when_requested_is_malformed() {
        assert!(looks_like_parked_domain(
            "parked-target.com is for sale",
            "not a url",
            Some("https://parked-target.com/")
        ));
    }

    // ── redirect_is_material (additional) ────────────────────────────────────

    #[test]
    fn redirect_material_false_on_malformed_requested_url() {
        assert!(!redirect_is_material("not a url", "https://example.com/"));
    }

    #[test]
    fn redirect_material_false_on_malformed_final_url() {
        assert!(!redirect_is_material(
            "https://example.com/page",
            "not a url"
        ));
    }

    #[test]
    fn redirect_material_false_when_both_urls_are_malformed() {
        assert!(!redirect_is_material("not a url", "also not a url"));
    }

    #[test]
    fn redirect_material_ignores_port_only_change() {
        assert!(!redirect_is_material(
            "https://example.com:8080/x",
            "https://example.com:9090/x"
        ));
    }

    #[test]
    fn redirect_material_ignores_scheme_only_change() {
        assert!(!redirect_is_material(
            "http://example.com/x",
            "https://example.com/x"
        ));
    }

    #[test]
    fn redirect_material_host_comparison_is_case_normalized() {
        // `url::Url` lowercases the host on parse, so mixed-case input on
        // either side must still compare equal.
        assert!(!redirect_is_material(
            "https://Example.COM/x",
            "https://example.com/x"
        ));
    }

    #[test]
    fn redirect_material_subdomain_change_counts_as_a_host_change() {
        assert!(redirect_is_material(
            "https://www.example.com/x",
            "https://example.com/x"
        ));
    }

    #[test]
    fn redirect_material_deep_path_collapsing_to_root_with_trailing_slash() {
        assert!(redirect_is_material(
            "https://example.com/a/b/c",
            "https://example.com/"
        ));
        // Root-to-root (both empty after trim) is not material.
        assert!(!redirect_is_material(
            "https://example.com/",
            "https://example.com"
        ));
    }

    // ── is_cdn_origin_error (additional) ─────────────────────────────────────

    #[test]
    fn cdn_origin_error_far_outside_the_range() {
        assert!(!is_cdn_origin_error(0));
        assert!(!is_cdn_origin_error(u16::MAX));
    }

    // ── is_empty_truncated_render (additional) ───────────────────────────────

    #[test]
    fn empty_truncated_render_true_when_markdown_is_one_of_several_formats() {
        let formats = [
            OutputFormat::Markdown,
            OutputFormat::RawHtml,
            OutputFormat::Links,
        ];
        assert!(is_empty_truncated_render(true, &formats, None));
    }

    #[test]
    fn empty_truncated_render_false_when_markdown_was_never_requested() {
        let formats = [OutputFormat::Json, OutputFormat::Links];
        assert!(!is_empty_truncated_render(true, &formats, None));
    }

    #[test]
    fn empty_truncated_render_true_on_empty_string_markdown() {
        let formats = [OutputFormat::Markdown];
        assert!(is_empty_truncated_render(true, &formats, Some("")));
    }

    #[test]
    fn empty_truncated_render_false_on_a_single_meaningful_character() {
        let formats = [OutputFormat::Markdown];
        assert!(!is_empty_truncated_render(true, &formats, Some("x")));
    }

    // ── accept_js_retry ──────────────────────────────────────────────────────

    /// Default floors: http 100 B, lightpanda 2000 B.
    fn js_retry(prior: &str, before: f32, js_len: usize, js: f32) -> JsRetry<'_> {
        JsRetry {
            prior_renderer: Some(prior),
            prior_was_thin: false,
            prior_floor: if prior == "lightpanda" { 2000 } else { 100 },
            before_score: before,
            js_md_len: js_len,
            js_floor: 100,
            js_score: js,
            prior_is_json_dump: false,
            prior_text_score: before,
            js_status: 200,
            js_is_json_dump: false,
            prior_outside_main: false,
            js_outside_main: false,
        }
    }

    /// A bootstrap blob of `gates` entries on one line, as a client-rendered
    /// app leaves it when the renderer gives up before it mounts.
    fn bootstrap_blob(gates: usize) -> String {
        format!(
            "{{\"feature_gates\":{{{}}}}}",
            (0..gates)
                .map(|i| format!("\"{i}\":{{\"name\":\"gate {i}\",\"value\":true}}"))
                .collect::<Vec<_>>()
                .join(",")
        )
    }

    fn md_score(md: &str) -> f32 {
        crw_extract::quality::analyze_md_only(md).score
    }

    /// The notion.site case: the dump with a heading and one trailing line.
    const NOTION_TEXT: &str = "# Notion Official\n\nSome trailing words here.";

    /// What Chrome rendered for that page.
    const NOTION_RENDER: &str = "# Notion Official\n\nWelcome to the official Notion page. \
        Here you will find our product updates, guides for getting started, templates \
        made by the community, and answers to the questions people ask us most often.\n\n\
        ## Getting started\n\nCreate a workspace, invite your team, and pick a template \
        for notes, docs, wikis or project tracking. Every page can hold text, tables, \
        boards and calendars, and you can link pages to each other as your work grows.\n\n\
        ## Help and support\n\nBrowse the help center for step by step articles, or \
        write to our support team from inside the app at any time.";

    fn dump_retry(render: &str, js_status: u16) -> JsRetry<'static> {
        let prior = format!("{NOTION_TEXT}\n\n{}\n", bootstrap_blob(400));
        JsRetry {
            prior_renderer: Some("lightpanda"),
            prior_was_thin: false,
            prior_floor: 2000,
            prior_is_json_dump: markdown_is_json_dump(&prior),
            prior_text_score: md_score(&markdown_without_json_lines(&prior)),
            before_score: md_score(&prior),
            js_status,
            js_md_len: render.trim().len(),
            js_floor: 100,
            js_score: md_score(render),
            js_is_json_dump: markdown_is_json_dump(render),
            prior_outside_main: false,
            js_outside_main: false,
        }
    }

    #[test]
    fn json_dump_markdown_is_detected() {
        let notion = format!(
            "# Notion Official\n\n{}\n\nSome trailing words here.\n",
            bootstrap_blob(400)
        );
        assert!(markdown_is_json_dump(&notion));

        // Prose, a page with one small inline JSON sample, links in brackets,
        // and an unparseable brace line are not dumps.
        let prose = "# Title\n\nA paragraph of ordinary text that people read.\n".repeat(20);
        assert!(!markdown_is_json_dump(&prose));
        let sample = format!("{prose}\n{{\"a\":1}}\n");
        assert!(!markdown_is_json_dump(&sample));
        assert!(!markdown_is_json_dump("[a link](/x) and [another](/y)"));
        assert!(!markdown_is_json_dump("{\"not json at all}"));
        assert!(!markdown_is_json_dump(""));
    }

    #[test]
    fn json_dump_escalates_like_a_thin_page_but_not_under_a_json_content_type() {
        let html = r#"{"id":1,"body":"comment text"},"#.repeat(200);
        assert!(escalate_for_quality(
            false,
            true,
            200,
            &html,
            Some("text/html")
        ));
        assert!(!escalate_for_quality(
            false,
            true,
            200,
            &html,
            Some("application/json")
        ));
    }

    #[test]
    fn a_small_json_line_does_not_make_a_dump() {
        // A ~150-char page whose one JSON line is most of its text: a status
        // sample, nowhere near a bootstrap blob.
        assert!(!markdown_is_json_dump("# Status\n\n{\"ok\":true}\n"));
        let page = "# Health\n\nService check.\n\n{\"ok\":true,\"service\":\"api\",\"region\":\"eu-west-1\",\"uptime_seconds\":86400,\"version\":\"2.4.1\",\"checks\":[\"db\",\"cache\"]}\n";
        assert!((100..200).contains(&page.len()));
        assert!(!markdown_is_json_dump(page));
        // The same shape past 1 KB of JSON is one.
        assert!(markdown_is_json_dump(&format!(
            "# Health\n\n{}\n",
            bootstrap_blob(30)
        )));
    }

    #[test]
    fn json_media_types_do_not_escalate() {
        let html = r#"{"id":1,"body":"comment text"},"#.repeat(200);
        for ct in [
            "application/json",
            "Application/JSON; charset=utf-8",
            "text/json",
            "application/ld+json",
            "application/problem+json",
            "application/vnd.foo+json",
            "application/vnd.api+json; ext=bulk",
        ] {
            assert!(
                !escalate_for_quality(false, true, 200, &html, Some(ct)),
                "{ct} escalated"
            );
        }
        for ct in [
            "text/html",
            "text/plain",
            "application/+json",
            "image/svg+json",
        ] {
            assert!(
                escalate_for_quality(false, true, 200, &html, Some(ct)),
                "{ct} did not escalate"
            );
        }
    }

    #[test]
    fn a_readable_render_replaces_a_json_dump() {
        let r = dump_retry(NOTION_RENDER, 200);
        assert!(r.prior_is_json_dump);
        // The dump's word count outscores the render, so the plain score
        // comparison would keep the dump.
        assert!(!accept_js_retry(JsRetry {
            prior_is_json_dump: false,
            prior_text_score: r.before_score,
            ..r
        }));
        assert!(accept_js_retry(r));
    }

    #[test]
    fn a_403_render_does_not_replace_a_json_dump() {
        assert!(!accept_js_retry(dump_retry(NOTION_RENDER, 403)));
        assert!(!accept_js_retry(dump_retry(NOTION_RENDER, 500)));
    }

    #[test]
    fn a_near_empty_shell_does_not_replace_a_json_dump() {
        // Each clears the 100-byte floor, comes back 200 and names no vendor
        // wall, and carries less for a reader than the dump's own text.
        let spinner = "# Notion\n\nLoading...\n\n![](https://www.notion.so/images/logo-ios.png) \
            ![](https://www.notion.so/images/loading-spinner.gif)";
        let cookie_wall = "We use cookies to run this site.\n\n\
            Accept all cookies or manage preferences in the cookie settings.\n\n\
            [Accept all](#) [Manage preferences](#)";
        for shell in [spinner, cookie_wall] {
            assert!(shell.len() > 100);
            assert!(!accept_js_retry(dump_retry(shell, 200)), "{shell}");
        }
    }

    #[test]
    fn a_render_that_is_a_dump_or_under_its_floor_does_not_replace_a_json_dump() {
        let dump = format!("{NOTION_TEXT}\n\n{}\n", bootstrap_blob(400));
        assert!(!accept_js_retry(dump_retry(&dump, 200)));
        assert!(!accept_js_retry(dump_retry("# Notion Official", 200)));
    }

    #[test]
    fn a_json_dump_through_the_html_converter_is_detected() {
        // A browser tier hands the blob over as page text, and htmd escapes
        // the `_` (and any `[` `]`) in it, so the line is not JSON as it stands.
        let html = format!(
            "<html><body><h1>Notion Official</h1><div>{}</div></body></html>",
            bootstrap_blob(400)
        );
        let md = crw_extract::markdown::html_to_markdown(&html);
        assert!(md.contains("\\_"), "htmd no longer escapes `_`:\n{md:.200}");
        assert!(markdown_is_json_dump(&md));
        // A raw body that bypassed the converter, with escapes of its own in
        // its strings, is still read as it stands.
        let raw = format!(
            "{{\"path\":\"C:\\\\a\\\\b\",\"blob\":{}}}",
            bootstrap_blob(60)
        );
        assert!(markdown_is_json_dump(&raw));
    }

    #[test]
    fn a_shell_does_not_replace_a_dump_with_no_text_around_it() {
        let dump = format!("{}\n", bootstrap_blob(400));
        let retry = |render: &str| JsRetry {
            prior_renderer: Some("lightpanda"),
            prior_was_thin: false,
            prior_floor: 2000,
            prior_is_json_dump: markdown_is_json_dump(&dump),
            prior_text_score: md_score(&markdown_without_json_lines(&dump)),
            before_score: md_score(&dump),
            js_status: 200,
            js_md_len: render.trim().len(),
            js_floor: 100,
            js_score: md_score(render),
            js_is_json_dump: markdown_is_json_dump(render),
            prior_outside_main: false,
            js_outside_main: false,
        };
        assert!(retry(NOTION_RENDER).prior_is_json_dump);
        let spinner = "# Notion\n\nLoading...\n\n![](https://www.notion.so/images/logo-ios.png) \
            ![](https://www.notion.so/images/loading-spinner.gif)";
        assert!(!accept_js_retry(retry(spinner)));
        assert!(accept_js_retry(retry(NOTION_RENDER)));
    }

    #[test]
    fn chrome_render_replaces_a_lightpanda_shell_that_scores_slightly_higher() {
        // kiwi.com flight search: lightpanda kept the "Lädt" search shell (0.118)
        // over Chrome's rendered offers (0.094).
        assert!(accept_js_retry(js_retry("lightpanda", 0.118, 2400, 0.094)));
    }

    #[test]
    fn chrome_render_is_judged_against_its_own_floor_not_lightpandas() {
        // A better Chrome body under lightpanda's 2000-byte floor used to be
        // dropped without a log line.
        assert!(accept_js_retry(js_retry("lightpanda", 0.119, 1395, 0.130)));
        assert!(!accept_js_retry(js_retry("lightpanda", 0.119, 60, 0.130)));
    }

    #[test]
    fn clearly_worse_chrome_render_keeps_the_lightpanda_body() {
        // Same page, Chrome snapshot before the offers: 0.054 against 0.119.
        assert!(!accept_js_retry(js_retry("lightpanda", 0.119, 1395, 0.054)));
    }

    #[test]
    fn http_body_still_needs_a_clearly_better_render() {
        assert!(!accept_js_retry(js_retry("http", 0.20, 3000, 0.22)));
        assert!(!accept_js_retry(js_retry("http", 0.20, 3000, 0.18)));
        assert!(accept_js_retry(js_retry("http", 0.20, 3000, 0.26)));
    }

    #[test]
    fn thin_prior_body_is_replaced_only_past_the_prior_floor() {
        let thin = |js_len| JsRetry {
            prior_was_thin: true,
            ..js_retry("lightpanda", 0.0, js_len, 0.0)
        };
        assert!(!accept_js_retry(thin(1500)));
        assert!(accept_js_retry(thin(2000)));
    }

    #[test]
    fn a_main_content_selector_match_replaces_one_from_chrome() {
        let from_chrome = |js_len, js_outside_main| JsRetry {
            prior_was_thin: true,
            prior_outside_main: true,
            js_outside_main,
            ..js_retry("http", 0.5, js_len, 0.0)
        };
        // A short h1 found in the rendered main content wins.
        assert!(accept_js_retry(from_chrome(16, false)));
        // The render also only found chrome, or found nothing: keep HTTP.
        assert!(!accept_js_retry(from_chrome(3000, true)));
        assert!(!accept_js_retry(from_chrome(0, false)));
        // A short main-content match on an error page does not win.
        assert!(!accept_js_retry(JsRetry {
            js_status: 404,
            ..from_chrome(16, false)
        }));
    }

    // ── escalate_for_quality (additional) ────────────────────────────────────

    #[test]
    fn escalate_for_quality_false_exactly_at_the_5000_byte_boundary() {
        let html = "x".repeat(5000);
        assert!(!escalate_for_quality(
            false,
            true,
            200,
            &html,
            Some("text/html")
        ));
    }

    #[test]
    fn escalate_for_quality_true_one_byte_past_the_boundary() {
        let html = "x".repeat(5001);
        assert!(escalate_for_quality(
            false,
            true,
            200,
            &html,
            Some("text/html")
        ));
    }

    #[test]
    fn escalate_for_quality_false_when_quality_is_not_low() {
        let html = "x".repeat(6000);
        assert!(!escalate_for_quality(false, false, 200, &html, None));
    }

    #[test]
    fn escalate_for_quality_status_is_irrelevant_for_non_json() {
        let html = "x".repeat(6000);
        for status in [200, 403, 429, 500] {
            assert!(escalate_for_quality(
                false,
                true,
                status,
                &html,
                Some("text/plain")
            ));
        }
    }

    // ── derive_target_warning (additional) ───────────────────────────────────

    #[test]
    fn warning_detects_datadome_perimeterx_and_akamai_markers() {
        let cases = [
            "<html><body><script src=\"https://captcha-delivery.com/c.js\"></script></body></html>",
            "<html><body><div class=\"px-captcha\">verify</div></body></html>",
            "<html><body>set-cookie: _abck=1234abcd</body></html>",
        ];
        for html in cases {
            let warning = derive_target_warning(&sample_fetch(200, html));
            assert_eq!(
                warning.as_deref(),
                Some("Blocked by anti-bot protection"),
                "{html}"
            );
        }
    }

    #[test]
    fn warning_prefers_fetch_warning_over_status_text_when_no_block_present() {
        let mut fetch = sample_fetch(500, "<html><body>ordinary error page</body></html>");
        fetch.warning = Some("upstream connection reset".to_string());
        assert_eq!(
            derive_target_warning(&fetch).as_deref(),
            Some("upstream connection reset")
        );
    }

    #[test]
    fn warning_none_on_a_clean_200_with_no_signals() {
        let fetch = sample_fetch(200, "<html><body>hello world</body></html>");
        assert_eq!(derive_target_warning(&fetch), None);
    }

    #[test]
    fn warning_status_text_covers_every_mapped_code() {
        for (code, text) in [
            (401u16, "Unauthorized"),
            (404, "Not Found"),
            (405, "Method Not Allowed"),
            (429, "Too Many Requests"),
            (500, "Internal Server Error"),
            (502, "Bad Gateway"),
            (503, "Service Unavailable"),
        ] {
            let warning =
                derive_target_warning(&sample_fetch(code, "<html><body>plain</body></html>"));
            assert_eq!(warning, Some(format!("Target returned {code} {text}")));
        }
    }

    #[test]
    fn warning_falls_back_to_generic_error_text_for_unmapped_status() {
        let warning = derive_target_warning(&sample_fetch(599, "<html><body>plain</body></html>"));
        assert_eq!(warning.as_deref(), Some("Target returned 599 Error"));
    }

    // ── classify_block (additional vendor arms) ──────────────────────────────

    #[test]
    fn classify_block_perimeterx_marker() {
        let html = "<html><head><title>Access to this page has been denied</title></head>\
                    <body><script>window._pxAppId = 'PXabc123';</script><div id=\"px-captcha\"></div></body></html>";
        let b = classify_block(
            403,
            Some("text/html"),
            html,
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("PerimeterX must be flagged");
        assert_eq!(b.vendor, "perimeterx");
    }

    #[test]
    fn classify_block_akamai_marker() {
        let html =
            "<html><body>Pardon Our Interruption while we verify you are human</body></html>";
        let b = classify_block(
            403,
            Some("text/html"),
            html,
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("Akamai must be flagged");
        assert_eq!(b.vendor, "akamai");
    }

    #[test]
    fn classify_block_kasada_marker() {
        let html = "<html><body><script>KPSDK.scriptStart = KPSDK.now();</script></body></html>";
        let b = classify_block(
            403,
            Some("text/html"),
            html,
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("Kasada must be flagged");
        assert_eq!(b.vendor, "kasada");
    }

    #[test]
    fn classify_block_sucuri_marker() {
        let html = "<html><body>Sucuri WebSite Firewall blocked this request</body></html>";
        let b = classify_block(
            403,
            Some("text/html"),
            html,
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("Sucuri must be flagged");
        assert_eq!(b.vendor, "sucuri");
    }

    #[test]
    fn classify_block_rate_limited_on_status_429() {
        let b = classify_block(
            429,
            Some("text/html"),
            "<html><body>slow down</body></html>",
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("429 must always be flagged as rate limited");
        assert_eq!(b.vendor, "rate_limited");
    }

    #[test]
    fn classify_block_generic_access_denied_on_403() {
        let html = "Access Denied. ".repeat(10); // > EMPTY_CONTENT_THRESHOLD, tier2-eligible
        let b = classify_block(
            403,
            Some("text/html"),
            &html,
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("Access Denied must be flagged");
        assert_eq!(b.vendor, "generic_block");
    }

    #[test]
    fn classify_block_structural_failure_on_missing_body_tag() {
        let b = classify_block(
            200,
            Some("text/html"),
            "<html><head><title>empty shell</title></head></html>",
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        )
        .expect("a body-less shell must be flagged");
        assert_eq!(b.vendor, "structural_failure");
    }

    #[test]
    fn classify_block_cf_strong_markers_each_trip_independently() {
        for marker in [
            "cf-challenge-running",
            "cf-browser-verification",
            "__cf_chl_managed_tk__",
        ] {
            let html = format!("<html><body><script>{marker}</script></body></html>");
            let b = classify_block(
                200,
                Some("text/html"),
                &html,
                None,
                false,
                THRESH,
                "https://example.com/",
                None,
            )
            .unwrap_or_else(|| panic!("{marker} must be flagged"));
            assert_eq!(b.vendor, "cloudflare", "{marker}");
        }
    }

    #[test]
    fn classify_block_cloudflare_arm_wins_over_parked_domain_wording() {
        // CF_STRONG_MARKERS is checked before the parked-domain regex, so a
        // page that is BOTH a live CF challenge and happens to name a domain
        // "for sale" must classify as the challenge, not the parking page.
        let html = r#"<html><body><script>window._cf_chl_opt={}</script></body></html>"#;
        let md = "arym.com is for sale";
        let b = classify_block(
            200,
            Some("text/html"),
            html,
            Some(md),
            false,
            THRESH,
            "https://arym.com/",
            None,
        )
        .expect("must be flagged");
        assert_eq!(b.vendor, "cloudflare");
    }

    #[test]
    fn classify_block_threshold_zero_short_circuits_before_the_generic_classifier() {
        // With threshold 0, ANY non-negative markdown length clears the guard,
        // so a body-less shell that would otherwise be a structural failure is
        // never even handed to `crw_extract::antibot::classify`.
        assert!(
            classify_block(
                200,
                Some("text/html"),
                "<html><head></head></html>",
                Some(""),
                false,
                0,
                "https://example.com/",
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn classify_block_pdf_match_is_case_sensitive() {
        // `content_type.contains("pdf")` is case-sensitive, so an uppercase
        // media type does NOT take the early PDF exemption. Proven via the
        // CF_STRONG_MARKERS arm specifically, because it (unlike the generic
        // antibot classifier further down) never consults content_type at
        // all, so it isolates just the PDF-exemption guard being skipped.
        let html = r#"<html><body><script>window._cf_chl_opt={}</script></body></html>"#;
        let b = classify_block(
            200,
            Some("APPLICATION/PDF"),
            html,
            None,
            false,
            THRESH,
            "https://example.com/",
            None,
        );
        assert!(
            b.is_some(),
            "uppercase PDF content-type must not hit the (case-sensitive) PDF skip"
        );
    }

    // ── resolve_request_proxy ────────────────────────────────────────────────

    fn plain_renderer() -> FallbackRenderer {
        FallbackRenderer::new(
            &RendererConfig::default(),
            "crw-test",
            None,
            &StealthConfig::default(),
        )
        .expect("hermetic renderer construction must not fail")
    }

    fn proxy_req(url: &str) -> ScrapeRequest {
        ScrapeRequest {
            url: url.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn resolve_proxy_none_when_nothing_configured() {
        let renderer = plain_renderer();
        let req = proxy_req("https://example.com/");
        let resolved = resolve_request_proxy(&req, &renderer).expect("must not error");
        assert!(resolved.is_none());
    }

    #[test]
    fn resolve_proxy_single_valid_proxy_is_used() {
        let renderer = plain_renderer();
        let req = ScrapeRequest {
            proxy: Some("http://user:pass@proxy.example.com:8080".to_string()),
            ..proxy_req("https://example.com/")
        };
        let resolved = resolve_request_proxy(&req, &renderer)
            .expect("must not error")
            .expect("a proxy was configured");
        assert_eq!(resolved.raw(), "http://user:pass@proxy.example.com:8080");
    }

    #[test]
    fn resolve_proxy_malformed_url_is_invalid_request() {
        let renderer = plain_renderer();
        let req = ScrapeRequest {
            proxy: Some("not a proxy url".to_string()),
            ..proxy_req("https://example.com/")
        };
        match resolve_request_proxy(&req, &renderer) {
            Err(crw_core::error::CrwError::InvalidRequest(_)) => {}
            other => panic!("expected InvalidRequest, got {other:?}"),
        }
    }

    #[test]
    fn resolve_proxy_unsupported_scheme_is_invalid_request() {
        let renderer = plain_renderer();
        let req = ScrapeRequest {
            proxy: Some("ftp://proxy.example.com:21".to_string()),
            ..proxy_req("https://example.com/")
        };
        match resolve_request_proxy(&req, &renderer) {
            Err(crw_core::error::CrwError::InvalidRequest(_)) => {}
            other => panic!("expected InvalidRequest for ftp scheme, got {other:?}"),
        }
    }

    #[test]
    fn resolve_proxy_socks5h_scheme_is_accepted() {
        let renderer = plain_renderer();
        let req = ScrapeRequest {
            proxy: Some("socks5h://proxy.example.com:1080".to_string()),
            ..proxy_req("https://example.com/")
        };
        let resolved = resolve_request_proxy(&req, &renderer).unwrap();
        assert!(resolved.is_some());
    }

    #[test]
    fn resolve_proxy_blank_string_falls_back_to_renderer_default() {
        let renderer = plain_renderer();
        let req = ScrapeRequest {
            proxy: Some("   ".to_string()),
            ..proxy_req("https://example.com/")
        };
        let resolved = resolve_request_proxy(&req, &renderer).expect("must not error");
        assert!(
            resolved.is_none(),
            "a blank proxy must not be treated as BYOP"
        );
    }

    #[test]
    fn resolve_proxy_list_takes_precedence_over_single_proxy() {
        let renderer = plain_renderer();
        let req = ScrapeRequest {
            proxy: Some("http://single.example.com:8080".to_string()),
            proxy_list: vec![
                "http://list-a.example.com:8080".to_string(),
                "http://list-b.example.com:8080".to_string(),
            ],
            ..proxy_req("https://example.com/")
        };
        let resolved = resolve_request_proxy(&req, &renderer).unwrap().unwrap();
        assert_ne!(resolved.raw(), "http://single.example.com:8080");
        assert!(
            resolved.raw() == "http://list-a.example.com:8080"
                || resolved.raw() == "http://list-b.example.com:8080"
        );
    }

    #[test]
    fn resolve_proxy_list_with_one_malformed_entry_errors() {
        let renderer = plain_renderer();
        let req = ScrapeRequest {
            proxy_list: vec![
                "http://good.example.com:8080".to_string(),
                "not a proxy".to_string(),
            ],
            ..proxy_req("https://example.com/")
        };
        match resolve_request_proxy(&req, &renderer) {
            Err(crw_core::error::CrwError::InvalidRequest(_)) => {}
            other => panic!("expected InvalidRequest, got {other:?}"),
        }
    }

    #[test]
    fn resolve_proxy_round_robin_picks_the_only_entry_in_a_singleton_pool() {
        let renderer = plain_renderer();
        let req = ScrapeRequest {
            proxy_list: vec!["http://only.example.com:8080".to_string()],
            proxy_rotation: Some(crw_core::ProxyRotation::RoundRobin),
            ..proxy_req("https://example.com/")
        };
        let resolved = resolve_request_proxy(&req, &renderer).unwrap().unwrap();
        assert_eq!(resolved.raw(), "http://only.example.com:8080");
    }

    #[test]
    fn resolve_proxy_survives_an_unparseable_request_url() {
        // `req.url` feeds only the sticky-per-host key derivation, which
        // degrades to `None` on a parse failure — it must not abort proxy
        // resolution.
        let renderer = plain_renderer();
        let req = ScrapeRequest {
            proxy: Some("http://proxy.example.com:8080".to_string()),
            ..proxy_req("not a url at all")
        };
        let resolved = resolve_request_proxy(&req, &renderer).unwrap();
        assert!(resolved.is_some());
    }

    #[test]
    fn scrape_template_refuses_bad_parse_rules_with_the_key_path() {
        let req = |formats: Vec<OutputFormat>, rules: Option<serde_json::Value>| ScrapeRequest {
            url: "https://example.com".into(),
            formats,
            parse_rules: rules,
            ..Default::default()
        };
        let msg = |r: ScrapeRequest| validate_scrape_template(&r).unwrap_err().to_string();
        assert!(
            validate_scrape_template(&req(
                vec![OutputFormat::Parse],
                Some(serde_json::json!({"t": "h1"}))
            ))
            .is_ok()
        );
        assert!(msg(req(vec![OutputFormat::Parse], None)).contains("needs parseRules"));
        assert!(
            msg(req(
                vec![OutputFormat::Markdown],
                Some(serde_json::json!({"t": "h1"}))
            ))
            .contains("needs \"parse\" in formats")
        );
        let e = msg(req(
            vec![OutputFormat::Parse],
            Some(
                serde_json::json!({"products": {"selector": ".p", "type": "list",
                "output": {"price": "tr:has(td)"}}}),
            ),
        ));
        assert!(
            e.contains("parseRules.products.output.price: selector 'tr:has(td)' uses ':has()'"),
            "{e}"
        );
    }

    #[test]
    fn webbotauth_refuses_a_pinned_browser_and_leaves_auto_alone() {
        let signed = |renderer| ScrapeRequest {
            url: "https://example.com".into(),
            web_bot_auth: true,
            renderer: Some(renderer),
            ..Default::default()
        };
        let err = validate_scrape_template(&signed(RequestedRenderer::Chrome)).unwrap_err();
        assert!(err.to_string().contains("omit renderer"), "{err}");
        assert!(validate_scrape_template(&signed(RequestedRenderer::Auto)).is_ok());
    }

    #[test]
    fn webbotauth_accepts_empty_actions_and_a_zero_wait_and_refuses_url_credentials() {
        let signed = |f: fn(&mut ScrapeRequest)| {
            let mut req = ScrapeRequest {
                url: "https://example.com/".into(),
                web_bot_auth: true,
                ..Default::default()
            };
            f(&mut req);
            validate_scrape_template(&req)
        };
        assert!(signed(|r| r.actions = Some(serde_json::json!([]))).is_ok());
        assert!(signed(|r| r.wait_for = Some(0)).is_ok());
        let err = signed(|r| r.wait_for = Some(10)).unwrap_err();
        assert!(err.to_string().contains("remove waitFor"), "{err}");
        for name in ["User-Agent", "user-agent", "USER-AGENT"] {
            let mut req = ScrapeRequest {
                url: "https://example.com/".into(),
                web_bot_auth: true,
                ..Default::default()
            };
            req.headers.insert(name.into(), "other-bot/1".into());
            let err = validate_scrape_template(&req).unwrap_err();
            assert!(
                err.to_string().contains(&format!("the {name} header")),
                "{err}"
            );
        }
        for url in [
            "https://user@example.com/",
            "https://user:pass@example.com/",
            "https://:pass@example.com/",
        ] {
            let req = ScrapeRequest {
                url: url.into(),
                web_bot_auth: true,
                ..Default::default()
            };
            let err = validate_scrape_template(&req).unwrap_err();
            assert!(
                err.to_string().contains("credentials in the URL"),
                "{url}: {err}"
            );
        }
    }

    fn dismiss_req(f: fn(&mut ScrapeRequest)) -> CrwResult<()> {
        let mut r = ScrapeRequest {
            url: "https://example.com/".into(),
            dismiss_cookies: Some(true),
            ..Default::default()
        };
        f(&mut r);
        validate_scrape_template(&r)
    }

    #[test]
    fn dismiss_cookies_validation_table() {
        assert!(dismiss_req(|_| {}).is_ok());
        assert!(dismiss_req(|r| r.render_js = Some(true)).is_ok());
        let err = dismiss_req(|r| r.render_js = Some(false)).unwrap_err();
        assert!(
            err.to_string()
                .contains("'dismissCookies' runs in a browser; remove renderJs:false"),
            "{err}"
        );
        for (pin, name) in [
            (RequestedRenderer::Lightpanda, "lightpanda"),
            (RequestedRenderer::Camoufox, "camoufox"),
            (RequestedRenderer::ImpersonatedHttp, "impersonated-http"),
        ] {
            let mut r = ScrapeRequest {
                url: "https://example.com/".into(),
                dismiss_cookies: Some(true),
                ..Default::default()
            };
            r.renderer = Some(pin);
            let err = validate_scrape_template(&r).unwrap_err();
            assert!(
                err.to_string().contains(&format!(
                    "renderer '{name}' cannot dismiss cookies; use chrome or chrome_proxy"
                )),
                "{name}: {err}"
            );
        }
        for pin in [
            RequestedRenderer::Chrome,
            RequestedRenderer::ChromeProxy,
            RequestedRenderer::Playwright,
            RequestedRenderer::Auto,
        ] {
            let mut r = ScrapeRequest {
                url: "https://example.com/".into(),
                dismiss_cookies: Some(true),
                ..Default::default()
            };
            r.renderer = Some(pin);
            assert!(validate_scrape_template(&r).is_ok(), "{pin:?}");
        }
    }

    #[test]
    fn dismiss_cookies_false_or_absent_adds_no_rule() {
        for flag in [None, Some(false)] {
            let r = ScrapeRequest {
                url: "https://example.com/".into(),
                dismiss_cookies: flag,
                render_js: Some(false),
                renderer: Some(RequestedRenderer::Lightpanda),
                ..Default::default()
            };
            assert!(validate_scrape_template(&r).is_ok(), "{flag:?}");
        }
    }
}
