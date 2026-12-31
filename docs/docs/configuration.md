# Configuration

Configuration is loaded in layers: **defaults → config file → environment variables**.

## Config files

crw looks for configuration in this order:

1. `config.default.toml` (embedded defaults)
2. `config.local.toml` in the working directory
3. File specified by `CRW_CONFIG` environment variable

Files in the working directory (`config.default.toml`, `config.local.toml`) can come with any
project you check out, so what they can redirect is limited. Your own settings are
`~/.config/crw/config.toml`, `CRW_*` environment variables and the file named by `CRW_CONFIG`.

- `[client] api_url` and `api_key` in a working directory file are ignored.
- An LLM `base_url` there is used only when those files also set the `api_key`.
- A Camoufox or CloakBrowser endpoint there is dropped if it would receive an `api_key` that you
  set elsewhere.
- If your own settings hold proxy credentials (`proxy_base_user`, `proxy_base_pass`, or
  `user:pass@` in `crawler.proxy` or `proxy_list`), these come from your own settings only: the
  `ws_url` of `[renderer.chrome]`, `[renderer.chrome_proxy]` and `[renderer.playwright]`, the
  CloakBrowser `base_url`, `cloak_proxy_host`, `crawler.proxy` and `crawler.proxy_list`.

The standalone `crw-server` binary is the exception: you choose the folder it starts in, so it
reads the files there in full. `crw serve`, like the other `crw` commands and the MCP servers,
follows the rule above.

## Full reference

```toml
[server]
host = "0.0.0.0"
port = 3000
request_timeout_secs = 120
rate_limit_rps = 10              # Max requests/second (global). 0 = unlimited.
# trust_frontend_headers = false # honour inbound x-crw-* headers; only behind a trusted front end

[renderer]
mode = "auto"               # auto | lightpanda | playwright | chrome | camoufox | none
page_timeout_ms = 30000
pool_size = 4
# render_js_default = true  # alias: force_js = true
                            # forces JS rendering when a request omits `renderJs`

[renderer.lightpanda]
ws_url = "ws://127.0.0.1:9222/"

# [renderer.playwright]
# ws_url = "ws://playwright:9222"

# [renderer.chrome]
# ws_url = "ws://chrome:9222"

# Residential proxy tier (opt-in 4th renderer). When base credentials are set
# AND a chrome_proxy ws_url is configured, the engine adds a chrome_proxy tier
# to the fallback chain (after lightpanda → chrome). Country is selected per
# request via the `country` field on the scrape body; see JS rendering docs.
# proxy_base_user = ""              # base username, WITHOUT __cr.<cc> suffix
# proxy_base_pass = ""
# proxy_default_country = "us"      # 2-letter ISO 3166-1 alpha-2, lowercase
# proxy_username_format = "dataimpulse" # or "nodemaven": how country/session go into the username

# [renderer.chrome_proxy]
# ws_url = "ws://chrome-proxy:9222"

[crawler]
max_concurrency = 10
requests_per_second = 10.0
respect_robots_txt = true
user_agent = "CRW/0.0.1"
default_max_depth = 2      # crawl depth when a request omits maxDepth (clamped to 10)
default_max_pages = 100    # pages per crawl when a request omits maxPages (clamped to 1000)
job_ttl_secs = 3600
# proxy = "http://proxy:8080"                 # HTTP proxy
# proxy = "socks5://user:pass@proxy:1080"     # SOCKS5 proxy (also supports http://, https://)

# [crawler.stealth]
# enabled = true             # inject browser-like headers + rotate UA globally
# inject_headers = true      # send Accept, Sec-Fetch-*, etc. on every HTTP request
# jitter_factor = 0.2        # ±20% random jitter on rate-limit intervals
# user_agents = []           # custom UA pool; empty = use built-in Chrome/Firefox/Safari pool

[extraction]
only_main_content = true   # default when a request omits onlyMainContent; env CRW_EXTRACTION__ONLY_MAIN_CONTENT

# Per-domain CSS selector overrides applied before readability narrowing.
# Map key is the exact host (no wildcards). User-supplied request `selector` wins.
# [extraction.domain_selectors]
# "example.com" = "article, main"

# LLM-assisted extraction fallback. Fires when DOM-based extraction scores below
# `quality_threshold`. Disabled by default — requires [extraction.llm] to be set.
# [extraction.llm_fallback]
# enable = false
# quality_threshold = 0.3    # score below this triggers the LLM fallback
# max_html_bytes = 100000    # truncate HTML before sending to LLM
# always_run = false         # true = LLM on every page (higher cost, higher recall)

[extraction.llm]
provider = "anthropic"       # also: "openai", "openai-responses", "deepseek", "azure", "openai-compatible"
api_key = ""
model = "claude-sonnet-4-6"
max_tokens = 4096
# reasoning_effort = ""      # forwarded when set; Anthropic generation 5 models run at "low" when unset
max_html_bytes = 100000      # content fed to LLM is truncated at this byte count
max_concurrency = 4          # bounded fan-out for per-result summaries in /v1/search
timeout_ms = 60000           # LLM budget for one JSON extraction; basis mode gets at least 300000.
                             # Synchronous scrapes are also capped by [server] request_timeout_secs, which
                             # [request] auto_extend_deadline_for_ladder (on by default) raises to at least 305s.
# base_url = ""              # for custom Chat Completions or Responses endpoints
# azure_api_version = ""     # required when provider = "azure"
# require_byok_header = ""   # tenant guard: reject LLM requests missing this header AND without llmApiKey

# Responses-compatible gateway:
# provider = "openai-responses"
# model = "provider-model-id"
# base_url = "https://gateway.example.com/v1"  # /responses is appended

# /v1/search endpoint — proxies to a self-hosted search backend.
# Absence of search_backend_url disables /v1/search with HTTP 503 (error_code: "search_disabled").
# [search]
# enabled = true               # set false to disable /v1/search even if search_backend_url is set
# search_backend_url = "http://localhost:8080"
# timeout_ms = 15000
# default_limit = 5
# max_limit = 20
# rerank_enabled = true        # RRF+BM25 re-rank for LLM answer/summarize path

# /v1/map URL filter — strips tracking params and drops action URLs from map results.
# [map.url_filter]
# strip_tracking_params = true
# drop_action_urls = true
# gov_tld_drop_actions = false   # when true, .gov/.mil hosts also run action-URL drop
# extra_tracking_params = []     # additive on top of built-in list
# extra_action_params = []
# extra_preserve_params = []

# Document (PDF) parsing controls.
# [document]
# enabled = true
# max_pages = 0              # 0 = no limit
# attempt_scanned = false    # best-effort text from image PDFs (no OCR)
# max_upload_bytes = 52428800   # 50 MiB — POST /firecrawl/v2/parse upload cap
# max_concurrent_parses = 4    # process-wide cap on concurrent PDF parses (primary DoS guard)
# upload_concurrency = 4        # max concurrent upload-body buffers (each up to max_upload_bytes)
# parse_timeout_ms = 30000      # wall-clock timeout per parse; 0 disables
# max_decompressed_bytes = 104857600  # 100 MiB decompression-bomb guard; 0 disables
# sandbox = false            # isolate each parse in a child process (Unix only)
# sandbox_memory_bytes = 671088640   # RLIMIT_AS for sandbox child (Unix); 640 MiB

# MCP tool-response shaping (self-hosted). Strips credit-billing fields
# (`creditCost` / `creditsUsed`) from MCP tool results — saves context tokens
# and keeps the model's attention on the payload. MCP surfaces only; the REST
# API is unchanged.
# [mcp]
# hide_credits = false
# default_max_length = 15000   # cap per content field when a call has no maxLength; 0 = whole pages
# hide_extract_without_llm = false   # hide the extract tools while no [extraction.llm] is set

# Web Bot Auth: signs `webBotAuth: true` scrapes (RFC 9421, Ed25519) and serves
# the public key at /.well-known/http-message-signatures-directory.
# Empty private_key = off (the default); a request with webBotAuth then gets a 400.
# [web_bot_auth]
# private_key = ""          # PKCS#8 PEM, or a base64url 32-byte Ed25519 seed. Prefer the env var.
# signature_agent = ""      # https URL that serves your key directory, sent as Signature-Agent (no username or password)
# expires_secs = 60         # signature lifetime, 1 to 86400

[auth]
# api_keys = ["crw_live_key-1234"]
```

### LLM behind a reverse proxy

When the model endpoint in `[extraction.llm]` sits behind one or more reverse proxies, every hop between CRW and the model needs a read timeout at or above `extraction.llm.timeout_ms`. The shortest hop wins: CRW waits the full `timeout_ms`, but a proxy that gives up first closes the request, and the extraction fails with a `504 Gateway Timeout` from the proxy (the model server usually logs a `499`).

nginx defaults `proxy_read_timeout` to 60 s, so a slow or cold model is cut at 60 s. Raise it on each nginx hop (in Nginx Proxy Manager: the proxy host, Advanced):

```nginx
proxy_read_timeout 300s;
```

Any other proxy in the chain (a wake-on-LAN proxy, a gateway) needs its own upstream timeout raised the same way.

## Stealth mode

Enable globally to make CRW look like a real browser on every HTTP request:

```toml
[crawler.stealth]
enabled = true
```

When enabled:
- User-Agent is rotated from a built-in pool of Chrome 131, Firefox 133, and Safari 18 strings
- The LightPanda renderer refuses any User-Agent containing `Mozilla`, the rotated one included, and keeps its own `Lightpanda/1.0`; the HTTP fetcher and the other CDP renderers send the rotated UA
- 12 browser-like headers are injected: `Accept`, `Accept-Language`, `Accept-Encoding`, `Sec-Ch-Ua`, `Sec-Ch-Ua-Mobile`, `Sec-Ch-Ua-Platform`, `Sec-Fetch-Dest`, `Sec-Fetch-Mode`, `Sec-Fetch-Site`, `Sec-Fetch-User`, `Priority`, `Upgrade-Insecure-Requests`

Override per-request by setting `stealth: true/false` in the scrape payload.

### Stealth profile (`config.stealth.toml`)

For higher-yield scraping against bot-detecting sites, CRW ships a ready-made `config.stealth.toml` overlay that also wires in a [browserless v2](https://github.com/browserless/browserless) Chrome backend with its anti-fingerprint plugin enabled. Use it when `[crawler.stealth]` alone is not enough and you need a full stealth Chrome session.

```bash
# Start browserless via Docker Compose (stealth profile)
docker compose --profile stealth up -d

# Run crw-server on the host, loading the stealth overlay
CRW_CONFIG=config.stealth crw-server
```

What the overlay changes beyond `[crawler.stealth]` (key settings):

| Setting | Value | Effect |
|---------|-------|--------|
| `renderer.chrome.ws_url` | `ws://localhost:9224/chromium?token=crwtest&stealth=true` | Routes Chrome sessions to browserless with anti-fingerprint plugin. `crwtest` is a placeholder — set `BROWSERLESS_TOKEN` in `.env` and update this URL to match. |
| `renderer.chrome_intercept_resources` | `true` | Blocks fonts/images in Chrome to cut per-page latency |
| `renderer.chrome_nav_budget_ms` | `12 000` | Longer nav budget for heavy JS sites |
| `renderer.http_timeout_ms` | `4 000` | Tighter HTTP timeout (fast fail to browser fallback) |
| `renderer.lightpanda_timeout_ms` | `2 500` | Tighter LightPanda budget so Chrome always has residual time within the request deadline |
| `server.rate_limit_rps` | `0` | Disables global rate limit for local/private deploys |

> **License note:** browserless v2 is SSPL-3.0. If you expose this stack to third parties as a service, review SSPL §13 compliance before deploying. The default `chrome` profile (chromedp / headless-shell, Apache-2/BSD) carries no such obligation.

## Environment variables

Use the `CRW_` prefix with `__` as a nesting separator:

| Config | Environment Variable |
|--------|---------------------|
| `server.port` | `CRW_SERVER__PORT` |
| `server.host` | `CRW_SERVER__HOST` |
| `renderer.mode` | `CRW_RENDERER__MODE` |
| `renderer.render_js_default` | `CRW_RENDERER__RENDER_JS_DEFAULT` (alias: `CRW_RENDERER__FORCE_JS`) |
| `crawler.max_concurrency` | `CRW_CRAWLER__MAX_CONCURRENCY` |
| `crawler.requests_per_second` | `CRW_CRAWLER__REQUESTS_PER_SECOND` |
| `server.rate_limit_rps` | `CRW_SERVER__RATE_LIMIT_RPS` |
| `server.trust_frontend_headers` | `CRW_SERVER__TRUST_FRONTEND_HEADERS` |
| `crawler.stealth.enabled` | `CRW_CRAWLER__STEALTH__ENABLED` |
| `crawler.proxy` | `CRW_CRAWLER__PROXY` |
| `renderer.proxy_base_user` | `CRW_RENDERER__PROXY_BASE_USER` |
| `renderer.proxy_base_pass` | `CRW_RENDERER__PROXY_BASE_PASS` |
| `renderer.proxy_default_country` | `CRW_RENDERER__PROXY_DEFAULT_COUNTRY` |
| `renderer.proxy_username_format` | `CRW_RENDERER__PROXY_USERNAME_FORMAT` |
| `extraction.llm.api_key` | `CRW_EXTRACTION__LLM__API_KEY` |
| `extraction.llm.provider` | `CRW_EXTRACTION__LLM__PROVIDER` |
| `extraction.llm.model` | `CRW_EXTRACTION__LLM__MODEL` |
| `extraction.llm.base_url` | `CRW_EXTRACTION__LLM__BASE_URL` |
| `extraction.llm.max_html_bytes` | `CRW_EXTRACTION__LLM__MAX_HTML_BYTES` |
| `extraction.llm.max_concurrency` | `CRW_EXTRACTION__LLM__MAX_CONCURRENCY` |
| `extraction.llm.timeout_ms` | `CRW_EXTRACTION__LLM__TIMEOUT_MS` |
| `extraction.llm.require_byok_header` | `CRW_EXTRACTION__LLM__REQUIRE_BYOK_HEADER` |
| `mcp.hide_credits` | `CRW_MCP__HIDE_CREDITS` |
| `mcp.default_max_length` | `CRW_MCP__DEFAULT_MAX_LENGTH` |
| `mcp.hide_extract_without_llm` | `CRW_MCP__HIDE_EXTRACT_WITHOUT_LLM` |
| `web_bot_auth.private_key` | `CRW_WEB_BOT_AUTH__PRIVATE_KEY` |
| `web_bot_auth.signature_agent` | `CRW_WEB_BOT_AUTH__SIGNATURE_AGENT` |
| `web_bot_auth.expires_secs` | `CRW_WEB_BOT_AUTH__EXPIRES_SECS` |
| _(boot guard)_ | `CRW_DISABLE_SERVER_LLM_KEY` — when set to `1`, refuses to boot if `[extraction.llm].api_key` is also configured. Use behind a SaaS proxy that injects per-request LLM keys. |

## Renderer modes

| Mode | Description |
|------|-------------|
| `auto` | HTTP first, auto-detect SPAs, CDP fallback |
| `lightpanda` | Always use LightPanda via CDP |
| `playwright` | Always use Playwright via CDP |
| `chrome` | Always use Chrome via CDP |
| `camoufox` | Opt-in Camoufox stealth tier (REST). Requires `--features camoufox` + a `[renderer.camoufox]` endpoint |
| `none` | HTTP only, no JS rendering |

The server `mode` controls **availability** of renderers in the pool. Per-request `renderer` selects from what's available — see [JS rendering](#js-rendering). A request that pins an unavailable renderer returns HTTP 400 with the configured pool listed.

## Docker configuration

For Docker deployments, use `config.docker.toml` or environment variables:

```bash
docker run -p 3000:3000 \
  -e CRW_SERVER__PORT=3000 \
  -e CRW_RENDERER__MODE=lightpanda \
  -e CRW_EXTRACTION__LLM__API_KEY=sk-... \
  ghcr.io/fastcrw/crw:latest
```
