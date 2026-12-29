//! Crawl subcommand — BFS crawl a website starting from a URL.
//!
//! This is a simplified CLI version that outputs results as JSON lines.
//! For full async crawl jobs with status polling, use `crw serve`.

use crate::commands::scrape::Format;
use crate::teardown::CmdError;
use clap::Args;
use crw_core::config::{RendererConfig, RendererMode, StealthConfig};
use crw_core::types::{CrawlRequest, CrawlState, CrawlStatus, OutputFormat, ScrapeData};
use crw_crawl::crawl::{CrawlOptions, run_crawl};
use crw_renderer::FallbackRenderer;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Args)]
pub struct CrawlArgs {
    /// Starting URL for the crawl
    pub url: String,

    /// Maximum crawl depth (0 = only starting URL)
    #[arg(short, long, default_value = "2")]
    pub depth: u32,

    /// Maximum number of pages to crawl
    #[arg(short, long, default_value = "10")]
    pub limit: u32,

    /// Output format for each page
    #[arg(short, long, value_enum, default_value = "markdown")]
    pub format: Format,

    /// Enable JavaScript rendering
    #[arg(long)]
    pub js: bool,

    /// Disable main content extraction (return full page content)
    #[arg(long)]
    pub raw: bool,

    /// HTTP, HTTPS, or SOCKS5 proxy URL
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,

    /// Enable stealth mode
    #[arg(long)]
    pub stealth: bool,

    /// Requests per second rate limit
    #[arg(long, default_value = "2.0")]
    pub rate_limit: f64,

    /// Maximum concurrent requests
    #[arg(long, default_value = "5")]
    pub concurrency: usize,

    /// Per-page timeout in milliseconds
    #[arg(long, default_value = "30000")]
    pub timeout: u64,

    /// Save each page to its own file in DIR (created if missing) and print the
    /// saved paths. A file with the same name from an earlier run is replaced.
    #[arg(short, long = "out", alias = "output", value_name = "DIR")]
    pub out: Option<PathBuf>,

    /// CSS rule map for `--format parse`: inline JSON or @path/to/rules.json.
    #[arg(long, value_name = "RULES")]
    pub parse_rules: Option<String>,

    /// Markdown without link destinations: each link keeps only its text
    #[arg(long)]
    pub no_links: bool,

    /// Markdown without images (alt text included)
    #[arg(long)]
    pub no_images: bool,
}

pub async fn run(mut args: CrawlArgs) -> Result<(), CmdError> {
    let parse_rules =
        crate::commands::scrape::load_parse_rules(&args.format, args.parse_rules.as_deref())?;

    // Auto-prepend https:// if no scheme is provided
    if !args.url.contains("://") {
        args.url = format!("https://{}", args.url);
    }

    // Fail before any page is fetched, not after the first one. clap already
    // refuses an empty `--out ""`.
    if let Some(dir) = &args.out
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        eprintln!("error: cannot create output folder {}: {e}", dir.display());
        return Err(CmdError::code_only(1));
    }

    // Build renderer config
    let mut renderer_config = RendererConfig::default();
    let _browser_guards = if args.js {
        if let Ok(ws_url) = std::env::var("CRW_CDP_URL") {
            renderer_config.lightpanda = Some(crw_core::config::CdpEndpoint { ws_url });
            Vec::new()
        } else {
            let browsers = crw_renderer::browser::spawn_all_headless().await;
            if browsers.is_empty() {
                eprintln!(
                    "warning: --js requested but no browser found. \
                     Install LightPanda or Chrome for JS rendering. \
                     Falling back to HTTP."
                );
            }
            let mut guards = Vec::new();
            for (guard, ws_url, kind) in browsers {
                match kind {
                    crw_renderer::browser::RendererKind::LightPanda => {
                        renderer_config.lightpanda = Some(crw_core::config::CdpEndpoint { ws_url });
                    }
                    crw_renderer::browser::RendererKind::Chrome => {
                        renderer_config.chrome = Some(crw_core::config::CdpEndpoint { ws_url });
                    }
                }
                guards.push(guard);
            }
            guards
        }
    } else {
        renderer_config.mode = RendererMode::None;
        Vec::new()
    };

    let stealth_config = StealthConfig {
        enabled: args.stealth,
        inject_headers: args.stealth,
        ..Default::default()
    };

    // Attach a rotator built from --proxy so the proxy is resolved into
    // REQUEST_PROXY for BOTH the HTTP and JS/CDP tiers (the JS tier reads only
    // REQUEST_PROXY; passing --proxy to new() alone would leave JS direct).
    let renderer = {
        let build = || -> crw_core::CrwResult<FallbackRenderer> {
            let rotator = crw_core::ProxyRotator::build(
                &[],
                args.proxy.as_deref(),
                crw_core::ProxyRotation::default(),
            )
            .map_err(crw_core::CrwError::ConfigError)?
            .map(Arc::new);
            FallbackRenderer::new(&renderer_config, "crw/0.7.0", None, &stealth_config)?
                .with_proxy_rotator(rotator)
        };
        match build() {
            Ok(r) => Arc::new(r),
            Err(e) => {
                eprintln!("error: failed to build renderer: {e}");
                return Err(CmdError::code_only(1));
            }
        }
    };

    let output_format = match args.format {
        Format::Markdown => OutputFormat::Markdown,
        Format::Json => OutputFormat::Json,
        Format::Html => OutputFormat::Html,
        Format::Rawhtml => OutputFormat::RawHtml,
        Format::Text => OutputFormat::PlainText,
        Format::Links => OutputFormat::Links,
        Format::Images => OutputFormat::Images,
        Format::Emails => OutputFormat::Emails,
        Format::PhoneNumbers => OutputFormat::PhoneNumbers,
        Format::Parse => OutputFormat::Parse,
        Format::LinksWithText => OutputFormat::LinksWithText,
        Format::Headings => OutputFormat::Headings,
    };
    crate::commands::scrape::check_markdown_switches(
        args.no_links,
        args.no_images,
        &[output_format],
    )?;

    let crawl_req = CrawlRequest {
        url: args.url.clone(),
        max_depth: Some(args.depth),
        max_pages: Some(args.limit),
        formats: vec![output_format],
        only_main_content: args.raw.then_some(false),
        json_schema: None,
        render_js: if args.js { Some(true) } else { None },
        wait_for: None,
        renderer: None,
        country: None,
        proxy_list: Vec::new(),
        proxy_rotation: None,
        // No CLI flag for per-request headers, same as `crw scrape`.
        headers: std::collections::HashMap::new(),
        parse_rules,
        markdown_include_links: args.no_links.then_some(false),
        markdown_include_images: args.no_images.then_some(false),
    };

    let id = Uuid::new_v4();
    let (state_tx, mut state_rx) = watch::channel(CrawlState {
        id,
        success: false,
        status: CrawlStatus::InProgress,
        total: 0,
        completed: 0,
        blocked: 0,
        data: vec![],
        error: None,
    });

    // Spawn the crawl task
    // One config load for both extraction knobs the crawl has to match the
    // single-scrape path on, and for the crawler defaults CrawlOptions carries
    // (the CLI always passes explicit `--depth`/`--limit` values, so these are
    // the same values the server would use if the flags were omitted).
    let crawl_config = crw_core::config::AppConfig::load().unwrap_or_default();
    let crawl_extraction_cfg = &crawl_config.extraction;
    let crawl_opts = CrawlOptions {
        id,
        req: crawl_req,
        renderer: renderer.clone(),
        max_concurrency: args.concurrency,
        respect_robots: true,
        requests_per_second: args.rate_limit,
        user_agent: "crw/0.7.0",
        state_tx,
        llm_config: None,
        proxy: args.proxy,
        jitter_factor: 0.2,
        deadline_ms_per_page: args.timeout,
        per_host_max_concurrent: 1,
        http_retry_threshold_bytes: crawl_extraction_cfg.http_retry_threshold_bytes,
        final_url_screen: None,
        normalize_tables: crawl_extraction_cfg.normalize_tables,
        only_main_content_default: crawl_extraction_cfg.only_main_content,
        default_max_depth: crawl_config.crawler.default_max_depth,
        default_max_pages: crawl_config.crawler.default_max_pages,
    };

    let crawl_handle = tokio::spawn(async move {
        // A crawl is `Batch` traffic (multi-page). Scoped inside the spawned task
        // (task-locals don't cross `tokio::spawn`) so its fetches/extracts use the
        // batch lanes rather than the interactive reserve.
        crw_core::REQUEST_CLASS
            .scope(crw_core::ScrapeClass::Batch, async {
                run_crawl(crawl_opts).await;
            })
            .await;
    });

    // Stream results as they come in
    let mut last_completed = 0;
    let mut output_count = 0;
    let mut saved = 0u32;
    let mut empty = 0u32;
    let mut failed_writes = 0u32;
    let mut used_names = HashSet::new();

    loop {
        state_rx.changed().await.ok();
        let state = state_rx.borrow().clone();

        // Output new results
        for data in state.data.iter().skip(last_completed) {
            for w in data
                .warnings
                .iter()
                .filter(|w| w.starts_with(crw_extract::md_strip::NOT_APPLIED))
            {
                eprintln!("warning: {w} ({})", data.metadata.source_url);
            }
            let content = page_content(&args.format, data);
            if content.is_empty() {
                empty += 1;
                continue;
            }
            let Some(dir) = &args.out else {
                output_count += 1;
                eprintln!(
                    "--- Page {} ({}) ---",
                    output_count, data.metadata.source_url
                );
                println!("{content}");
                println!();
                continue;
            };
            let name = page_file_name(
                &data.metadata.source_url,
                file_extension(&args.format),
                &mut used_names,
            );
            let path = dir.join(name);
            match save_page(&path, content.as_bytes()).await {
                Ok(()) => {
                    saved += 1;
                    println!("{}", path.display());
                }
                Err(e) => {
                    failed_writes += 1;
                    eprintln!(
                        "error: could not save {} to {}: {e}",
                        data.metadata.source_url,
                        path.display()
                    );
                }
            }
        }
        last_completed = state.data.len();

        // Check if done
        match state.status {
            CrawlStatus::Completed => {
                // `completed` counts every URL the crawl finished with, and
                // that now includes the ones it could not read. Report the
                // pages the caller actually got, and name the rest rather than
                // folding them into the same number.
                let mut notes = Vec::new();
                if state.blocked > 0 {
                    notes.push(format!("{} unreadable", state.blocked));
                }
                let summary = match &args.out {
                    Some(dir) => {
                        if empty > 0 {
                            notes.push(format!("{empty} with nothing to save in this format"));
                        }
                        format!("{saved} pages saved to {}", dir.display())
                    }
                    None => format!("{} pages", state.completed.saturating_sub(state.blocked)),
                };
                if notes.is_empty() {
                    eprintln!("Crawl completed: {summary}");
                } else {
                    eprintln!("Crawl completed: {summary} ({})", notes.join(", "));
                }
                break;
            }
            CrawlStatus::Failed => {
                if let Some(err) = state.error {
                    eprintln!("error: crawl failed: {err}");
                } else {
                    eprintln!("error: crawl failed");
                }
                return Err(CmdError::code_only(1));
            }
            CrawlStatus::Cancelled => {
                eprintln!("Crawl cancelled after {} pages", state.completed);
                break;
            }
            CrawlStatus::InProgress => {}
        }
    }

    crawl_handle.await.ok();
    if failed_writes > 0 {
        let noun = if failed_writes == 1 { "page" } else { "pages" };
        eprintln!("error: {failed_writes} {noun} could not be saved");
        return Err(CmdError::code_only(1));
    }
    Ok(())
}

/// The text `--format` asks for, empty when the page has none.
fn page_content(format: &Format, data: &ScrapeData) -> String {
    match format {
        Format::Markdown => data.markdown.clone().unwrap_or_default(),
        Format::Json => serde_json::to_string(data).unwrap_or_default(),
        Format::Html => data.html.clone().unwrap_or_default(),
        Format::Rawhtml => data.raw_html.clone().unwrap_or_default(),
        Format::Text => data.plain_text.clone().unwrap_or_default(),
        Format::Links => data.links.clone().unwrap_or_default().join("\n"),
        Format::Emails => data.emails.clone().unwrap_or_default().join("\n"),
        Format::PhoneNumbers => data.phone_numbers.clone().unwrap_or_default().join("\n"),
        Format::Parse => crate::commands::scrape::parsed_json(data.parsed.as_ref()),
        Format::LinksWithText => {
            crate::commands::scrape::links_with_text_lines(data.links_with_text.clone())
        }
        Format::Headings => crate::commands::scrape::headings_outline(data.headings.as_deref()),
        Format::Images => data
            .images
            .clone()
            .unwrap_or_default()
            .iter()
            .map(|i| i.url.clone())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Write through a temp file and rename it into place, so a symlink or hard
/// link already sitting at `path` is replaced rather than written through, and
/// an interrupted run never leaves a half-written page.
async fn save_page(path: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    // The pid keeps two crawls into one folder off each other's temp file.
    tmp.push(format!(".{}.part", std::process::id()));
    let tmp = PathBuf::from(tmp);
    tokio::fs::write(&tmp, content).await?;
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    Ok(())
}

fn file_extension(format: &Format) -> &'static str {
    match format {
        Format::Markdown => "md",
        Format::Json | Format::Parse => "json",
        Format::Html | Format::Rawhtml => "html",
        Format::Text
        | Format::Links
        | Format::Images
        | Format::Emails
        | Format::PhoneNumbers
        | Format::LinksWithText
        | Format::Headings => "txt",
    }
}

const MAX_STEM_LEN: usize = 120;

/// A flat file name for one page: the URL path and query with every character
/// outside `[A-Za-z0-9._-]` turned into `_`, so no URL can name a file outside
/// the output folder. `used` holds the names taken in this run, compared
/// without case so two pages never overwrite each other on a case-insensitive
/// disk; a repeat gets a `-2`, `-3` suffix.
// ponytail: Windows device names (con, nul) are not renamed; such a page fails
// to write and is reported, add a rename if it ever shows up.
fn page_file_name(source_url: &str, ext: &str, used: &mut HashSet<String>) -> String {
    let raw = match url::Url::parse(source_url) {
        Ok(u) => {
            let mut s = u.path().trim_matches('/').replace('/', "_");
            if let Some(q) = u.query().filter(|q| !q.is_empty()) {
                if !s.is_empty() {
                    s.push('_');
                }
                s.push_str(q);
            }
            s
        }
        Err(_) => source_url.to_string(),
    };
    let safe: String = raw
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' => c,
            _ => '_',
        })
        .collect();
    // Every char is ASCII now, so a byte cut never splits one.
    let mut stem = safe.trim_start_matches('.');
    stem = &stem[..stem.len().min(MAX_STEM_LEN)];
    let stem = if stem.is_empty() { "index" } else { stem };

    let mut name = format!("{stem}.{ext}");
    let mut n = 2;
    while !used.insert(name.to_ascii_lowercase()) {
        name = format!("{stem}-{n}.{ext}");
        n += 1;
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(url: &str, used: &mut HashSet<String>) -> String {
        page_file_name(url, "md", used)
    }

    #[test]
    fn file_names_follow_the_url_path() {
        let mut used = HashSet::new();
        assert_eq!(name("https://docs.example.com/", &mut used), "index.md");
        assert_eq!(
            name("https://docs.example.com/guide/intro/", &mut used),
            "guide_intro.md"
        );
        assert_eq!(
            name("https://docs.example.com/search?q=rust&page=2", &mut used),
            "search_q_rust_page_2.md"
        );
        assert_eq!(
            name("https://docs.example.com/?lang=de", &mut used),
            "lang_de.md"
        );
        assert_eq!(
            name("https://docs.example.com/caf%C3%A9 menu", &mut used),
            "caf_C3_A9_20menu.md"
        );
    }

    #[test]
    fn file_names_never_leave_the_folder() {
        let mut used = HashSet::new();
        for url in [
            "https://example.com/../../etc/passwd",
            "https://example.com/%2e%2e/%2e%2e/secret",
            "https://example.com/a\\..\\..\\b",
            "https://example.com/.env",
            "not a url/../../x",
        ] {
            let n = name(url, &mut used);
            assert!(!n.contains('/') && !n.contains('\\'), "{url} -> {n}");
            assert!(!n.starts_with('.'), "{url} -> {n}");
            assert_eq!(
                std::path::Path::new(&n).components().count(),
                1,
                "{url} -> {n}"
            );
        }
    }

    #[test]
    fn repeated_names_get_a_suffix_regardless_of_case() {
        let mut used = HashSet::new();
        assert_eq!(name("https://a.com/About", &mut used), "About.md");
        assert_eq!(name("https://a.com/about", &mut used), "about-2.md");
        assert_eq!(name("https://b.com/about", &mut used), "about-3.md");
        assert_eq!(name("https://a.com/about-2", &mut used), "about-2-2.md");
    }

    #[test]
    fn long_paths_are_capped() {
        let mut used = HashSet::new();
        let long = format!("https://a.com/{}", "x".repeat(500));
        let n = name(&long, &mut used);
        assert_eq!(n.len(), MAX_STEM_LEN + ".md".len());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saving_replaces_a_link_instead_of_writing_through_it() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("notes.md");
        std::fs::write(&outside, "keep me").unwrap();
        let dir = root.path().join("pages");
        std::fs::create_dir(&dir).unwrap();
        let sym = dir.join("index.md");
        std::os::unix::fs::symlink(&outside, &sym).unwrap();
        let hard = dir.join("about.md");
        std::fs::hard_link(&outside, &hard).unwrap();

        save_page(&sym, b"page one").await.unwrap();
        save_page(&hard, b"page two").await.unwrap();

        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep me");
        assert_eq!(std::fs::read_to_string(&sym).unwrap(), "page one");
        assert_eq!(std::fs::read_to_string(&hard).unwrap(), "page two");
        assert!(
            !std::fs::symlink_metadata(&sym)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            2,
            "no .part file left"
        );
    }

    #[test]
    fn extension_follows_the_format() {
        assert_eq!(file_extension(&Format::Markdown), "md");
        assert_eq!(file_extension(&Format::Json), "json");
        assert_eq!(file_extension(&Format::Html), "html");
        assert_eq!(file_extension(&Format::Rawhtml), "html");
        assert_eq!(file_extension(&Format::Text), "txt");
        assert_eq!(file_extension(&Format::Links), "txt");
    }
}
