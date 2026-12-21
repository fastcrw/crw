//! HTML content extraction and format conversion for the CRW web scraper.
//!
//! Converts raw HTML into clean, structured output formats:
//!
//! - **Markdown** — via [`markdown::html_to_markdown`] (htmd)
//! - **Plain text** — via [`plaintext::html_to_plaintext`]
//! - **Cleaned HTML** — boilerplate removal with [`clean::clean_html`]
//! - **Readability** — main-content extraction with text-density scoring
//! - **CSS/XPath selector** — narrow content to a specific element
//! - **Chunking** — split content into sentence/topic/regex chunks
//! - **Filtering** — BM25 or cosine-similarity ranking of chunks
//! - **Structured JSON** — LLM-based extraction with JSON Schema validation

pub mod antibot;
mod basis;
/// Upfront check that a schema can carry per-field evidence, for callers that
/// want to refuse a request before paying for any fetch.
pub use basis::reject_reason as basis_reject_reason;
pub mod chunking;
pub mod clean;
pub mod contacts;
pub mod dom_features;
pub mod dom_util;
pub mod filter;
pub mod judge;
pub mod markdown;
mod md_links;
pub mod md_strip;
pub mod parse_rules;
pub use md_links::absolutize_markdown_links;
pub mod pdf;
pub mod plaintext;
pub mod quality;
pub mod readability;
mod responses;
pub mod selector;
pub mod structured;
pub mod table_normalize;
pub mod tables;
pub mod untrusted;

use crw_core::error::{CrwError, CrwResult};
use crw_core::types::{
    CapturedNetworkResponse, ChunkResult, ChunkStrategy, DebugAttempt, DebugCandidate,
    DebugExtraction, FilterMode, OutputFormat, PageMetadata, RenderDecision, ScrapeData,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Per-request collector for extraction debug traces. Wired in through
/// [`ExtractOptions::debug_sink`]; the extractor pushes one
/// [`DebugAttempt`] per `extract()` invocation, capturing the candidate
/// ladder and the chosen output. Wrapped in an `Arc<Mutex<_>>` so the
/// renderer / multi-attempt loop in `crw-crawl` can share a single sink
/// across the JS-escalation retry.
#[derive(Debug, Default)]
pub struct DebugCollector {
    attempts: Vec<DebugAttempt>,
}

impl DebugCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_attempt(&mut self, attempt: DebugAttempt) {
        self.attempts.push(attempt);
    }

    pub fn into_extraction(self) -> DebugExtraction {
        DebugExtraction {
            attempts: self.attempts,
        }
    }
}

/// Convenience: lift a single candidate description into a
/// [`DebugCandidate`].
pub fn debug_candidate(
    kind: impl Into<String>,
    text: Option<String>,
    score: f64,
    cap_chars: Option<usize>,
) -> DebugCandidate {
    let text_excerpt = text.as_ref().map(|s| {
        let mut idx = 200.min(s.len());
        while idx > 0 && !s.is_char_boundary(idx) {
            idx -= 1;
        }
        s[..idx].to_string()
    });
    DebugCandidate {
        kind: kind.into(),
        text,
        text_excerpt,
        cap_chars,
        score,
    }
}

pub mod answer;
pub mod llm;
pub mod llm_gate;
pub mod pricing;
pub mod question;
pub mod summary;

/// Whether `formats` need the page markdown computed: it is the response body
/// for `markdown` and the model's input for `json`, `summary` and `question`.
pub fn needs_markdown_internally(formats: &[OutputFormat]) -> bool {
    [
        OutputFormat::Markdown,
        OutputFormat::Json,
        OutputFormat::Summary,
        OutputFormat::Question,
    ]
    .iter()
    .any(|f| formats.contains(f))
}

/// Options for the high-level extraction pipeline.
pub struct ExtractOptions<'a> {
    pub raw_html: &'a str,
    /// Declared response content type, e.g. `Some("text/plain")`. `None` when
    /// unknown. Used to decide whether `raw_html` is safe to run through an
    /// HTML parser / HTML-to-markdown converter at all — see
    /// `crw_core::is_html_like_content_type`.
    pub content_type: Option<&'a str>,
    pub source_url: &'a str,
    pub status_code: u16,
    pub rendered_with: Option<String>,
    pub elapsed_ms: u64,
    /// Routing decision metadata to surface to API consumers.
    pub render_decision: Option<RenderDecision>,
    /// Credit cost attributed to this fetch.
    pub credit_cost: u32,
    /// Soft-failure warnings collected through the render chain.
    pub warnings: Vec<String>,
    pub formats: &'a [OutputFormat],
    pub only_main_content: bool,
    pub include_tags: &'a [String],
    pub exclude_tags: &'a [String],
    /// CSS selector to narrow content before readability extraction.
    pub css_selector: Option<&'a str>,
    /// XPath expression to narrow content before readability extraction.
    pub xpath: Option<&'a str>,
    /// Strategy for chunking the extracted markdown.
    pub chunk_strategy: Option<&'a ChunkStrategy>,
    /// Query for chunk filtering (requires filter_mode).
    pub query: Option<&'a str>,
    /// Filtering algorithm for chunk ranking.
    pub filter_mode: Option<&'a FilterMode>,
    /// Number of top chunks to return (default: 5).
    pub top_k: Option<usize>,
    /// Per-host CSS selector overrides. Used only when the request did not
    /// supply an explicit `css_selector` / `xpath`. The selector for the
    /// source URL's host is applied before readability narrowing.
    pub domain_selectors: Option<&'a HashMap<String, String>>,
    /// XHR/fetch responses captured during navigation. Used as a fallback
    /// content source when DOM-based extraction is low quality.
    pub captured_responses: &'a [CapturedNetworkResponse],
    /// LLM-assisted extraction fallback configuration. When the chosen
    /// candidate's quality score is below `quality_threshold` and `enable`
    /// is true, the raw HTML (truncated to `max_html_bytes`) is sent to the
    /// configured LLM provider for re-extraction.
    pub llm_fallback: Option<LlmFallbackParams<'a>>,
    /// Opt-in extraction debug trace. When true, the extractor populates
    /// `debug_sink` with one [`DebugAttempt`] per `extract()` invocation.
    pub debug: bool,
    /// Sink for debug attempts. Shared across the multi-attempt
    /// JS-escalation loop so that all attempts land in one trace.
    pub debug_sink: Option<Arc<Mutex<DebugCollector>>>,
    /// Expand table `rowspan`/`colspan` into a flat grid before markdown
    /// conversion. From `ExtractionConfig::normalize_tables`; ships false.
    pub normalize_tables: bool,
    /// The request's `parseRules`, read only when `formats` has `parse`.
    pub parse_rules: Option<&'a serde_json::Value>,
}

/// Owned counterpart to [`ExtractOptions`], used to ship an extraction job
/// across the `'static` `spawn_blocking` boundary — the borrowed
/// [`ExtractOptions`] can't cross it. Build it from the same inputs as a
/// `build_extract_opts` call site, move it onto the blocking pool, then
/// reconstruct the borrowed view inside the closure with [`Self::as_opts`].
///
/// [`ExtractOptions`] and [`extract`] are intentionally left unchanged so every
/// existing borrow-caller keeps compiling; this is purely additive.
pub struct OwnedExtractInput {
    pub raw_html: String,
    pub content_type: Option<String>,
    pub source_url: String,
    pub status_code: u16,
    pub rendered_with: Option<String>,
    pub elapsed_ms: u64,
    pub render_decision: Option<RenderDecision>,
    pub credit_cost: u32,
    pub warnings: Vec<String>,
    pub formats: Vec<OutputFormat>,
    pub only_main_content: bool,
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub css_selector: Option<String>,
    pub xpath: Option<String>,
    pub chunk_strategy: Option<ChunkStrategy>,
    pub query: Option<String>,
    pub filter_mode: Option<FilterMode>,
    pub top_k: Option<usize>,
    /// Shared host→selector overrides. Held behind an `Arc` so callers can clone
    /// the (potentially large) map by refcount instead of deep-copying it per
    /// request.
    pub domain_selectors: Option<Arc<HashMap<String, String>>>,
    pub captured_responses: Vec<CapturedNetworkResponse>,
    pub debug: bool,
    pub debug_sink: Option<Arc<Mutex<DebugCollector>>>,
    pub normalize_tables: bool,
    pub parse_rules: Option<serde_json::Value>,
}

impl OwnedExtractInput {
    /// Reconstruct the borrowed [`ExtractOptions`] view over this owned input.
    ///
    /// `llm_fallback` is always `None`: [`extract`] ignores that field (the LLM
    /// fallback runs as a separate async stage in `crw-crawl`), and no offloaded
    /// caller sets it — so it does not need to survive the offload boundary.
    pub fn as_opts(&self) -> ExtractOptions<'_> {
        ExtractOptions {
            raw_html: &self.raw_html,
            content_type: self.content_type.as_deref(),
            source_url: &self.source_url,
            status_code: self.status_code,
            rendered_with: self.rendered_with.clone(),
            elapsed_ms: self.elapsed_ms,
            render_decision: self.render_decision.clone(),
            credit_cost: self.credit_cost,
            warnings: self.warnings.clone(),
            formats: &self.formats,
            only_main_content: self.only_main_content,
            include_tags: &self.include_tags,
            exclude_tags: &self.exclude_tags,
            css_selector: self.css_selector.as_deref(),
            xpath: self.xpath.as_deref(),
            chunk_strategy: self.chunk_strategy.as_ref(),
            query: self.query.as_deref(),
            filter_mode: self.filter_mode.as_ref(),
            top_k: self.top_k,
            domain_selectors: self.domain_selectors.as_deref(),
            captured_responses: &self.captured_responses,
            llm_fallback: None,
            debug: self.debug,
            debug_sink: self.debug_sink.clone(),
            normalize_tables: self.normalize_tables,
            parse_rules: self.parse_rules.as_ref(),
        }
    }
}

/// Parameters for the LLM-assisted extraction fallback. See
/// [`LlmFallbackConfig`](crw_core::config::LlmFallbackConfig).
#[derive(Debug, Clone)]
pub struct LlmFallbackParams<'a> {
    pub api_key: &'a str,
    pub model: &'a str,
    pub provider: &'a str,
    pub base_url: Option<&'a str>,
    pub quality_threshold: f32,
    pub max_html_bytes: usize,
    pub max_tokens: u32,
    pub azure_api_version: Option<&'a str>,
    /// When true, run the LLM regardless of DOM-extraction quality
    /// ("primary extractor" mode); when false, only run as a fallback for
    /// candidates scoring below `quality_threshold`.
    pub always_run: bool,
}

/// Re-extract via the configured LLM provider when the current markdown
/// scores below `params.quality_threshold`. If the LLM result has a higher
/// quality score, it replaces `data.markdown` in place and a warning is
/// appended noting the swap. On any failure (network, auth, parse) the
/// original markdown is preserved and the error is logged.
pub async fn maybe_run_llm_fallback(
    data: &mut ScrapeData,
    raw_html: &str,
    params: &LlmFallbackParams<'_>,
) -> CrwResult<()> {
    let current_md = match data.markdown.as_deref() {
        Some(m) if !m.trim().is_empty() => m,
        _ => "",
    };
    let current_quality = quality::analyze_md_only(current_md);
    if !params.always_run && current_quality.score >= params.quality_threshold {
        return Ok(());
    }
    match llm::extract_via_llm(
        raw_html,
        params.api_key,
        params.provider,
        params.model,
        params.base_url,
        params.max_tokens,
        params.max_html_bytes,
        params.azure_api_version,
    )
    .await
    {
        Ok(llm_md) => {
            let llm_quality = quality::analyze_md_only(&llm_md);
            if llm_quality.score > current_quality.score {
                tracing::info!(
                    prior_score = current_quality.score,
                    llm_score = llm_quality.score,
                    "LLM fallback produced higher-quality markdown"
                );
                data.markdown = Some(llm_md);
                data.warnings.push("extracted_via=llm".to_string());
            } else {
                tracing::debug!(
                    prior_score = current_quality.score,
                    llm_score = llm_quality.score,
                    "LLM fallback produced lower-quality markdown; keeping original"
                );
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "LLM fallback call failed; keeping DOM extraction");
        }
    }
    Ok(())
}

/// Look up the host-specific CSS selector override for a URL.
fn lookup_domain_selector(source_url: &str, map: &HashMap<String, String>) -> Option<String> {
    if map.is_empty() {
        return None;
    }
    let host = url::Url::parse(source_url)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_string()))?;
    map.get(&host).cloned()
}

/// Decode the small set of HTML entities that commonly appear in `<meta>`
/// `content` attributes. We don't pull in a full entity decoder because the
/// metadata path only sees author-curated short text, and the long tail of
/// `&amp_lt_named_;` references is empty in practice.
fn decode_basic_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.char_indices();
    while let Some((i, ch)) = chars.next() {
        if ch != '&' {
            out.push(ch);
            continue;
        }
        let rest = &s[i..];
        let replacement: Option<(&str, &str)> = [
            ("&amp;", "&"),
            ("&lt;", "<"),
            ("&gt;", ">"),
            ("&quot;", "\""),
            ("&apos;", "'"),
            ("&#39;", "'"),
            ("&nbsp;", " "),
            ("&hellip;", "…"),
            ("&mdash;", "—"),
            ("&ndash;", "–"),
            ("&rsquo;", "\u{2019}"),
            ("&lsquo;", "\u{2018}"),
            ("&rdquo;", "\u{201D}"),
            ("&ldquo;", "\u{201C}"),
        ]
        .into_iter()
        .find(|(needle, _)| rest.starts_with(needle));
        if let Some((needle, value)) = replacement {
            out.push_str(value);
            for _ in 0..(needle.len() - 1) {
                chars.next();
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Collapse blank-line splits inside an inline punctuation-separated link list.
///
/// Pages like `dnb.com/business-directory/...` emit each `<a>` for an
/// industry tag inside its own block-level wrapper, so htmd serialises
/// `Industry:\u{a0}<a>X</a>, <a>Y</a>, Z` as
/// `Industry:\u{a0}\n\n[X],\n\n[Y],\n\nZ`. Substring matching against
/// `"Industry: X, Y, Z"` then fails over the embedded blank lines. The
/// rendered page (and our plainText output) keeps the items inline; only
/// the markdown emitter breaks them up. We undo that locally without
/// changing real paragraph structure: NBSP → space (markdown has no
/// NBSP semantics), then collapse exactly the blank-lines that sit
/// between trailing punctuation (`,`, `:`, `)`) and the next inline link
/// (`[`) or a continuing list-item word.
///
/// Fenced code is kept byte for byte: in code a line ending in `,` or `:`
/// before a `[` line is ordinary syntax (`[1, 2],\n  [3, 4]`), not a list.
fn reflow_inline_lists(s: String) -> String {
    if !s.contains('\u{00a0}') && !s.contains(",\n\n") && !s.contains(":\n\n") {
        return s;
    }
    markdown::outside_fences(&s, reflow_prose)
}

fn reflow_prose(s: &str) -> String {
    let mut t = s.replace('\u{00a0}', " ");
    // ":<spaces>?\n+<spaces>?[" → ": ["
    t = INLINE_LINK_AFTER_PUNCT.replace_all(&t, "$p [").into_owned();
    // "),<spaces>?\n+<spaces>?[" → "), ["
    t = INLINE_LINK_AFTER_CLOSE.replace_all(&t, "), [").into_owned();
    // ",<spaces>?\n+<spaces>?<letter>" → ", <letter>" (trailing list item that
    // isn't itself a link, e.g. "[X], [Y], \n\nMarketing consulting services")
    t = TRAILING_LIST_ITEM.replace_all(&t, ", $w").into_owned();
    t
}

static INLINE_LINK_AFTER_PUNCT: once_cell::sync::Lazy<regex::Regex> =
    once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"(?P<p>[,:])[ \t]*\n[\s]*\[").expect("inline-link regex compiles")
    });
static INLINE_LINK_AFTER_CLOSE: once_cell::sync::Lazy<regex::Regex> =
    once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"\),[ \t]*\n[\s]*\[").expect("inline-link close regex compiles")
    });
static TRAILING_LIST_ITEM: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
    regex::Regex::new(r",[ \t]*\n\n+(?P<w>[A-Za-z\u{00C0}-\u{FFFF}])")
        .expect("trailing list-item regex compiles")
});

/// High-level extraction: given raw HTML + options, produce ScrapeData.
/// Warning on a result whose explicit selector (`cssSelector`, `xpath`,
/// `includeTags`) matched nothing in the main content and was answered from
/// the page's chrome (header, nav, footer, ...) instead.
pub const SELECTOR_OUTSIDE_MAIN_CONTENT: &str = "selector_matched_outside_main_content";

/// Warning on a result whose explicit selector (`cssSelector`, `xpath`,
/// `includeTags`) matched nothing; the output is then empty.
pub const SELECTOR_NO_MATCH: &str = "selector_no_match";

pub fn extract(opts: ExtractOptions<'_>) -> CrwResult<ScrapeData> {
    let ExtractOptions {
        raw_html,
        content_type,
        source_url,
        status_code,
        rendered_with,
        elapsed_ms,
        render_decision,
        credit_cost,
        mut warnings,
        formats,
        only_main_content,
        include_tags,
        exclude_tags,
        css_selector,
        xpath,
        chunk_strategy,
        query,
        filter_mode,
        top_k,
        domain_selectors,
        captured_responses,
        llm_fallback: _,
        debug: _,
        debug_sink: _,
        normalize_tables,
        parse_rules,
    } = opts;

    // A NUL is never text, and Postgres `text` / `jsonb` refuse it, so one in
    // any output field makes a caller fail to store the page. Dropped here,
    // before every parse, cleaning pass and raw-body fallback, never after:
    // `<scr\0ipt>` is not a script to the cleaner, and removing the NUL from
    // its output would make one. `rawHtml` stays the body as fetched.
    let fetched_html = raw_html;
    let without_nul = raw_html.contains('\0').then(|| raw_html.replace('\0', ""));
    let raw_html = without_nul.as_deref().unwrap_or(raw_html);

    // Per-host fallback selector — used only when the caller didn't pass an
    // explicit css_selector / xpath. User input always wins over host defaults.
    // Track whether the *caller* opted into a narrow extraction; downstream
    // metadata injection (title prepend) keys off this, not the merged value,
    // so a domain-config default doesn't suppress the title fallback.
    let user_selected = css_selector.is_some() || xpath.is_some();
    let domain_selector_owned: Option<String> =
        if !user_selected && let Some(map) = domain_selectors {
            lookup_domain_selector(source_url, map)
        } else {
            None
        };
    let css_selector = css_selector.or(domain_selector_owned.as_deref());

    // A declared non-HTML content type (text/plain, application/json, ...)
    // means `raw_html` is NOT markup — it is the literal response body. The
    // HTTP tier decodes every non-PDF response through this same pipeline
    // regardless of its declared type, so running html5ever + the HTML-to-
    // markdown converter over it corrupts the body: htmd escapes any
    // markdown-metacharacter byte (backticks, `#`, `*`, ...) it finds in a
    // "text node" and HTML's whitespace-collapse rules merge newlines into
    // spaces, destroying fenced code blocks and paragraph structure in a way
    // no response-side repair can undo (crw#530). Skip the HTML pipeline
    // entirely and treat the body as already-final text for every format.
    let treat_as_plain = !crw_core::is_html_like_content_type(content_type);

    // Step 1: Extract metadata from raw HTML.
    let meta = readability::extract_metadata(raw_html);

    // Steps 2-4 (clean / selector / readability narrowing) only make sense on
    // real markup. For a non-HTML body, `raw_html` already IS the content —
    // none of the markup-aware selection below has anything to select against.
    // Set when the caller's selector was answered from the page with its chrome
    // kept (see below). The later onlyMainContent steps (readability, the
    // re-clean, the nav-line dedupe) would strip that same chrome again, so
    // they are skipped for it.
    let mut widened = false;
    let (content_html, cleaned_ref, had_selection, include_tags_no_match) = if treat_as_plain {
        (raw_html.to_string(), None, false, false)
    } else {
        // Steps 2-3: clean the HTML (boilerplate, nav, ads, ...), then apply the
        // CSS/XPath selector if one was given.
        let narrowed = narrow(
            raw_html,
            clean::depth_for(only_main_content),
            include_tags,
            exclude_tags,
            css_selector,
            xpath,
        )?;
        // The onlyMainContent cleanup runs BEFORE selection and strips site
        // chrome (a top-level <header>, div.page-header, nav, ...), so an
        // element the caller explicitly asked for could not be selected when it
        // sits inside that chrome: `cssSelector: "h1"` answered
        // selector_no_match on pages whose h1 lives in the header. When the
        // caller's own narrowing misses the main-content view, look for it once
        // more on the visible page with its chrome kept (scripts, styles,
        // frames and display:none markup still removed). The result carries
        // SELECTOR_OUTSIDE_MAIN_CONTENT so the caller can tell, and so the
        // crawl layer still escalates a low-tier fetch to a browser, whose
        // main content may hold the real match.
        //
        // A narrowing that matches today keeps exactly the old result. Not
        // widened: a selector that matches only some elements on the
        // main-content view, an xpath scalar (`count(..)` answers on the first
        // pass), and a host default selector (not from the caller), whose
        // no-match still shows the page. The second pass only runs on a miss.
        let caller_narrowed = user_selected || !include_tags.is_empty();
        let narrowed = if only_main_content && caller_narrowed && narrowed.missed(user_selected) {
            let wide = narrow(
                raw_html,
                clean::CleanDepth::Visible,
                include_tags,
                exclude_tags,
                css_selector,
                xpath,
            )?;
            if wide.missed(user_selected) {
                narrowed
            } else {
                widened = true;
                let mut wide = wide;
                wide.warnings
                    .push(SELECTOR_OUTSIDE_MAIN_CONTENT.to_string());
                wide
            }
        } else {
            narrowed
        };
        warnings.extend(narrowed.warnings);
        let Narrowed {
            cleaned,
            include_tags_no_match,
            selected: selected_html,
            ..
        } = narrowed;
        // A user-requested narrowing that matched nothing must NOT fall back to the
        // whole page (a silent context-bloat footgun: an unmatched `--css`/`--xpath`
        // or `includeTags` previously returned the entire document). Treat it as an
        // intentional narrow extraction that yielded empty output. `Some("")` also
        // short-circuits the alternates ladder below, so the whole page can't sneak
        // back in via the basic_clean fallback.
        // Domain-configured default selectors are excluded: a host default that
        // doesn't apply should still show the page (its no-match sets neither flag).
        let selected_html = if include_tags_no_match {
            // include_tags matched nothing, so `cleaned` is already empty. This
            // takes precedence over any css/xpath applied afterwards: an xpath
            // scalar like `count(//x)` would otherwise evaluate to "0" against the
            // empty document and leak a bogus value. clean_html already pushed the
            // `selector_no_match` warning, so don't push it again.
            Some(String::new())
        } else if user_selected && selected_html.is_none() {
            warnings.push(SELECTOR_NO_MATCH.to_string());
            Some(String::new())
        } else {
            selected_html
        };
        let after_selection = selected_html.as_deref().unwrap_or(&cleaned);

        // Step 4: If only_main_content, try to narrow further with readability scoring.
        let readability_narrows = only_main_content && !widened && selected_html.is_none();
        let (content_html, cleaned_ref) = if readability_narrows {
            match readability::extract_main_content_with_provenance(after_selection) {
                readability::ReadabilityOutcome::Selected { html: main, .. } => {
                    // Re-clean: readability may have selected a broad container
                    // (e.g. <article>) that still contains noise elements
                    // (infobox, navbox, catlinks, etc.).
                    let re_cleaned = clean::clean_html(&main, true, &[], &[]).unwrap_or(main);
                    (re_cleaned, Some(cleaned))
                }
                readability::ReadabilityOutcome::Rejected { .. } => {
                    // Listing root or empty body — skip readability and let the
                    // alternates ladder pick from cleaned / basic-clean.
                    (cleaned.clone(), Some(cleaned))
                }
            }
        } else {
            (after_selection.to_string(), None)
        };
        (
            content_html,
            cleaned_ref,
            // include_tags is an explicit narrowing too: its output is short and
            // link-heavy by design, so the quality ladder must not replace it.
            selected_html.is_some() || !include_tags.is_empty(),
            include_tags_no_match,
        )
    };

    // Step 5: Produce requested formats. `Summary` and `Question` also need
    // markdown internally: those paths feed the markdown into the LLM and then
    // strip it from the response unless the caller also asked for markdown.
    let md = if needs_markdown_internally(formats) {
        if treat_as_plain {
            // Not HTML — `content_html` (== raw_html) is already the final
            // body. Do not run it through an HTML-to-markdown converter.
            Some(content_html.clone())
        } else {
            let primary_md = markdown::html_to_markdown_with(&content_html, normalize_tables);
            let primary_quality = quality::analyze_md_only(&primary_md);

            // Skip alternates when a selector was explicitly used (short output is
            // intentional) or when the primary extraction is healthy.
            // Threshold 0.4 (not 0.6) — readability output that scores 0.4+ is
            // good enough; running alternates on it tends to swap in basic_clean
            // (whole-body) which boosts word count but reintroduces nav noise.
            if had_selection || primary_quality.score > 0.4 {
                Some(primary_md)
            } else {
                let mut candidates: Vec<(&'static str, String, quality::Quality)> = Vec::new();

                // Alt 1: cleaned HTML (only_main_content path bypasses readability).
                if only_main_content && let Some(c) = cleaned_ref.as_ref() {
                    let m = markdown::html_to_markdown_with(c, normalize_tables);
                    let q = quality::analyze_md_only(&m);
                    candidates.push(("cleaned", m, q));
                }

                // Alt 2: the widest cleaned view of the page. It rescues the
                // pages where readability narrows onto the wrong container, and
                // the ones where Alt 1's class-name rules mistook a theme's
                // naming for chrome and took the body with it.
                //
                // On the only_main_content path it stops at structural chrome:
                // `nav`, site `header`/`footer`/`aside`, `menu` and `select` are
                // gone, the class-name rules are not applied. It used to be the
                // raw page with everything intact, which is how a government
                // portal shipped its mega menu, footer, cookie banner and survey
                // popup for an onlyMainContent request: the score rewards word
                // count, so the chrome was exactly what made this candidate win.
                //
                // Dropping the rung altogether is worse than leaving it raw.
                // Measured on a 111-page corpus: it emptied pages whose body only
                // this candidate was carrying (2,203 -> 39 tokens on tibet.net,
                // 20,736 -> 74 on takko.com). Cleaning it instead of deleting it
                // keeps the rescue and loses the chrome. No reference
                // implementation keeps a raw whole-page rung either: Defuddle
                // loosens one filter category at a time and stays anchored to its
                // entry selector, and trafilatura makes a challenger beat the
                // incumbent by a ratio rather than by raw length.
                let chrome_cleaned = clean::clean_html_at(
                    raw_html,
                    if only_main_content {
                        clean::CleanDepth::Visible
                    } else {
                        clean::CleanDepth::Chrome
                    },
                    include_tags,
                    exclude_tags,
                    &mut warnings,
                )
                .unwrap_or_else(|_| raw_html.to_string());
                let chrome_md = markdown::html_to_markdown_with(&chrome_cleaned, normalize_tables);

                // Structural chrome removal has to be able to back out. Page
                // builders use `nav`, `header` and `footer` as generic layout
                // wrappers, so on those sites this rung does not trim the page,
                // it deletes it: measured on the frozen set it took 85% of the
                // words on social27.com and 90% on an overland schools page,
                // both of which keep their body inside those tags.
                //
                // trafilatura guards its own pruning exactly this way and reverts
                // the whole prune when less than a seventh of the text survives
                // (htmlprocessing.py:145-162). Defuddle spares a `<header>` that
                // contains real paragraphs for the same reason. Below the floor
                // this rung falls back to the chrome-only clean, which is what
                // the candidate used to be, so the rescue is never worse than it
                // was before.
                //
                // A seventh is also what a sweep over the frozen set picked. From
                // 1/6 to 1/8 truth recall is flat at -0.61pt and 1/7 removes the
                // most boilerplate (-7.27pt of noise, -9.0% tokens). Loosening to
                // 1/4 buys back 0.15pt of recall but reverts the prune on the
                // government portal this was built for, putting its whole mega
                // menu back: that page survives at between a sixth and a fifth of
                // its text, the Shopify product page above a quarter, and the
                // page-builder sites that must be spared between 0.1% and 3%.
                const STRUCTURAL_SURVIVAL_FLOOR: usize = 7;
                let (basic_cleaned, basic_md) = if only_main_content {
                    let structural = clean::clean_html_at(
                        raw_html,
                        clean::CleanDepth::Structural,
                        include_tags,
                        exclude_tags,
                        &mut warnings,
                    )
                    .unwrap_or_else(|_| raw_html.to_string());
                    let structural_md =
                        markdown::html_to_markdown_with(&structural, normalize_tables);
                    if structural_md.len() * STRUCTURAL_SURVIVAL_FLOOR < chrome_md.len() {
                        (chrome_cleaned, chrome_md)
                    } else {
                        (structural, structural_md)
                    }
                } else {
                    (chrome_cleaned, chrome_md)
                };
                let basic_q = quality::analyze_md_only(&basic_md);
                candidates.push(("basic_clean", basic_md, basic_q));

                // No structural table/list alternate. It harvested <ul>/<table>
                // straight out of raw_html, and its only guard was an ancestor tag
                // check for nav/footer/header — which page builders sail past,
                // since Elementor and friends render menus as plain <div><ul>. On
                // an Elementor product page it was the winning candidate and put
                // 118 nav links into the markdown. Measured contribution across a
                // labelled corpus: none (identical recall with and without).
                // Alt 4: XHR/fetch JSON capture — recursively walk every captured
                // JSON body and gather long text fields. Useful when the article
                // body lives in an API response loaded after `loadEventFired`
                // (newsroom feeds, infinite-scroll, paywall-shielded prose).
                if let Some(xhr_md) = extract_xhr_text(captured_responses) {
                    let q = quality::analyze_md_only(&xhr_md);
                    candidates.push(("xhr_json", xhr_md, q));
                }

                // Alt 5: plaintext fallback.
                let plain_md = {
                    let text = plaintext::html_to_plaintext(&content_html);
                    if text.trim().is_empty() {
                        plaintext::html_to_plaintext(&basic_cleaned)
                    } else {
                        text
                    }
                };
                let plain_q = quality::analyze_md_only(&plain_md);
                candidates.push(("plaintext", plain_md, plain_q));

                // Include the primary at the head of the candidate list.
                candidates.insert(0, ("primary", primary_md, primary_quality));

                // Primary-biased pick: keep primary unless an alternate beats it by
                // a clear margin (0.15). Without this margin, basic_clean tends to
                // win simply by including more nav/footer words, which boosts its
                // word count but reintroduces noise the readability primary had
                // correctly excluded.
                const PRIMARY_MARGIN: f32 = 0.15;
                let primary_score = candidates[0].2.score;
                let chosen_idx = candidates
                    .iter()
                    .enumerate()
                    .skip(1)
                    .filter(|(_, c)| c.2.score >= primary_score + PRIMARY_MARGIN)
                    .max_by(|(_, a), (_, b)| {
                        a.2.score
                            .partial_cmp(&b.2.score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then(a.2.bytes.cmp(&b.2.bytes))
                    })
                    .map(|(i, _)| i)
                    .unwrap_or(0);

                let names: Vec<&'static str> = candidates.iter().map(|c| c.0).collect();
                let scores: Vec<f32> = candidates.iter().map(|c| c.2.score).collect();
                let chosen_name = candidates[chosen_idx].0;
                tracing::debug!(
                    strategies = ?names,
                    scores = ?scores,
                    chosen = %chosen_name,
                    "quality-selected markdown extraction"
                );

                Some(candidates.swap_remove(chosen_idx).1)
            }
        }
    } else {
        None
    };

    // Collapse the repeated navigation a responsive template ships — a mobile
    // copy, a desktop copy, one per dropdown. Applied after the candidate is
    // chosen, so scoring (and therefore which candidate wins) is unaffected.
    // Skipped without `onlyMainContent`: there the caller asked for the
    // document as it is.
    let md = md.map(|m| {
        // Not HTML: there is no nav/menu structure to dedupe, and any
        // heuristic text match here would mutate the caller's exact bytes.
        if treat_as_plain {
            return m;
        }
        if only_main_content && !widened {
            let m = markdown::drop_repeated_nav_lines(&m);
            // `drop_repeated_nav_lines` only catches a menu that a responsive
            // template rendered more than once. A menu rendered once survives
            // it, and the class-name rules in `clean` miss it whenever the site
            // does not name the container (`nav`, `sidebar`, …). What is left
            // is a run of short lines that are nothing but a link, which is the
            // same shape in every language. Drop those too, unless too little
            // text would survive — then the links are the page.
            //
            // Never when the caller narrowed the page themselves: asking for
            // `includeTags: ["nav"]` and getting the nav removed would be
            // absurd, and a `css_selector` means they already said what they
            // want.
            if user_selected || !include_tags.is_empty() {
                m
            } else {
                // After `strip_nav_lines`, so its menu runs are measured as
                // before; this catches the skip links a short run leaves.
                let m = quality::strip_nav_lines(&m).unwrap_or(m);
                markdown::drop_skip_links(&m)
            }
        } else {
            m
        }
    });

    // News/blog templates frequently render the article H1 inside a `<header>`
    // sibling of the scored container, so readability drops it. Prepend the
    // metadata title (preferring the cleaner og:title) when it isn't already
    // present in the markdown — otherwise downstream recall scoring loses the
    // most important phrase on the page (the title itself).
    let md = md.map(|m| {
        // Not HTML: there is no real `<title>`/`og:title` to prepend — any
        // match `extract_metadata` found is a false positive off a stray
        // HTML-looking snippet inside the plain-text body itself.
        if treat_as_plain {
            return m;
        }
        // A narrowing that matched nothing is intentionally empty; padding it
        // with the page title would re-leak content the caller narrowed away.
        if user_selected || include_tags_no_match {
            return m;
        }
        let title = meta
            .og_title
            .as_deref()
            .or(meta.title.as_deref())
            .map(str::trim)
            .filter(|t| !t.is_empty());
        let Some(title) = title else { return m };
        // <title> commonly carries " | Site Name", " – Site Name", " — Site Name",
        // or " - Site Name" suffix; og:title is usually clean, but strip
        // defensively in either case. Pipe is rare inside real titles so we
        // split on the first occurrence (no whitespace required). En/em dash
        // and ASCII hyphen REQUIRE surrounding whitespace — a bare en dash
        // appears inside titles like "Northern Song Dynasty (960–1127)" and
        // must not split there; bare ASCII hyphens are common in compound
        // words. Dash splits are right-anchored so multi-segment titles like
        // "Foo – Bar – Site Name" reduce to "Foo – Bar" rather than "Foo".
        let core = title
            .split('|')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(title);
        let core = core
            .rsplit_once(" – ")
            .map(|(l, _)| l.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(core);
        let core = core
            .rsplit_once(" — ")
            .map(|(l, _)| l.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(core);
        let core = core
            .rsplit_once(" - ")
            .map(|(l, _)| l.trim())
            .unwrap_or(core);
        if m.contains(core) || m.contains(title) {
            return m;
        }
        format!("# {core}\n\n{m}")
    });

    // When the extracted markdown is unusually short, append the page's
    // meta description / og:description — these are author-curated summaries
    // that frequently contain the article's key phrases, especially on:
    //   - Forum threads where readability picked one comment instead of the
    //     question (Discourse, vBulletin: meta description = first post body)
    //   - Listing pages whose readability rejection drops to a thin
    //     post-fallback ladder
    //   - Login-walled / app-shell pages where the SSR'd description is the
    //     only signal of what the page is about
    // Skip when the caller used a selector (intentional narrowness), the md
    // is already substantial, the description is short or already present,
    // or it duplicates the page title.
    let md = md.map(|m| {
        // Not HTML: same false-positive-metadata reasoning as the title
        // prepend above.
        if treat_as_plain {
            return m;
        }
        if user_selected || include_tags_no_match {
            return m;
        }
        if m.len() >= 1500 {
            return m;
        }
        // Prefer whichever of `<meta name="description">` and
        // `<meta property="og:description">` is longer — Discourse and other
        // forum templates set the two to *different* posts (name=description
        // → original question, og:description → currently-displayed reply),
        // so picking the longer surfaces more unique content. When the two
        // diverge significantly (e.g. forum threads), append both so the
        // markdown captures the question *and* the highlighted reply.
        let name_desc = meta
            .description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty());
        let og_desc = meta
            .og_description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty());
        let combined = match (name_desc, og_desc) {
            (Some(a), Some(b)) if a == b => decode_basic_html_entities(a),
            (Some(a), Some(b)) => {
                let (longer, shorter) = if a.len() >= b.len() { (a, b) } else { (b, a) };
                let l = decode_basic_html_entities(longer);
                let s = decode_basic_html_entities(shorter);
                let probe_len = s.chars().take(60).map(char::len_utf8).sum::<usize>();
                let probe = &s[..probe_len.min(s.len())];
                if l.contains(probe) {
                    l
                } else {
                    format!("{l}\n\n{s}")
                }
            }
            (Some(a), None) | (None, Some(a)) => decode_basic_html_entities(a),
            (None, None) => return m,
        };
        let trimmed = combined.trim();
        // Defend against tagline-only descriptions (~30-50 chars) which add
        // no signal but pollute the leading content. Real article summaries
        // are nearly always >80 chars.
        if trimmed.chars().count() < 80 {
            return m;
        }
        let title_lc = meta
            .og_title
            .as_deref()
            .or(meta.title.as_deref())
            .map(|t| t.trim().to_lowercase())
            .unwrap_or_default();
        if !title_lc.is_empty() && trimmed.to_lowercase() == title_lc {
            return m;
        }
        // Cheap containment check — if the first ~120 chars of the
        // description already appear in the markdown, the body covers it.
        let probe_len = trimmed.chars().take(120).map(char::len_utf8).sum::<usize>();
        let probe = &trimmed[..probe_len.min(trimmed.len())];
        if m.contains(probe) {
            return m;
        }
        format!("{m}\n\n{trimmed}\n")
    });

    // Inline-list reflow: htmd emits each `<a>` inside a `<div>`/`<p>` wrapper as
    // its own paragraph, so a comma-separated label-and-link list (common on
    // company directories like dnb.com — `Industry: <a>X</a>, <a>Y</a>, Z`)
    // becomes `Industry:\u{00a0}\n\n[X], \n\n[Y], \n\nZ`. The runtime
    // `<a>` markup keeps the items inline; the surrounding blank lines are
    // a markdown-emit artefact that breaks substring matching across them.
    // Two passes: 1) NBSP → space (lossless: markdown has no NBSP semantics),
    // 2) collapse a blank line that sits between `, : )` punctuation and the
    // next inline link or comma-continuation paragraph.
    let md = md.map(|m| {
        if treat_as_plain {
            m
        } else {
            reflow_inline_lists(m)
        }
    });

    let plain = if formats.contains(&OutputFormat::PlainText) {
        Some(if treat_as_plain {
            content_html.clone()
        } else {
            plaintext::html_to_plaintext(&content_html)
        })
    } else {
        None
    };

    let raw = if formats.contains(&OutputFormat::RawHtml) {
        Some(fetched_html.to_string())
    } else {
        None
    };

    let html = if formats.contains(&OutputFormat::Html) {
        Some(content_html)
    } else {
        None
    };

    let links = if formats.contains(&OutputFormat::Links) {
        Some(readability::extract_links(raw_html, source_url))
    } else {
        None
    };

    let images = if formats.contains(&OutputFormat::Images) {
        Some(readability::extract_images(raw_html, source_url))
    } else {
        None
    };

    // Contacts read the whole page, not the main-content cut: they live in
    // headers and footers. A non-HTML body is read as text.
    let (emails, phone_numbers) = contact_fields(formats, raw_html, treat_as_plain, &mut warnings);

    // Rules target the real DOM, so `parse` reads the whole page as `links`
    // does, not the main-content cut, and ignores cssSelector/xpath.
    let parsed = parse_rules::parsed_field(
        formats,
        parse_rules,
        (!treat_as_plain).then_some(raw_html),
        &mut warnings,
    );
    let links_with_text = formats.contains(&OutputFormat::LinksWithText).then(|| {
        let (links, warning) = readability::extract_links_with_text(raw_html, source_url);
        warnings.extend(warning);
        links
    });
    // The outline of the whole page, before the main-content cut, as the
    // links and images formats read it. A non-HTML body has no headings.
    let headings = formats.contains(&OutputFormat::Headings).then(|| {
        if treat_as_plain {
            return Vec::new();
        }
        let (headings, capped) = readability::extract_headings(raw_html);
        warnings.extend(capped);
        headings
    });

    // JSON extraction is handled asynchronously in scrape_url after extract() returns.
    let json = None;

    // Warn if filtering params are provided without a chunking strategy.
    let orphan_chunk_warning =
        if chunk_strategy.is_none() && (query.is_some() || filter_mode.is_some()) {
            Some(
                "'query' and 'filterMode' require 'chunkStrategy' to be set. \
             These parameters were ignored."
                    .to_string(),
            )
        } else {
            None
        };

    // Steps 6-7: chunk the markdown and filter the chunks by relevance.
    let chunks = chunk_strategy
        .zip(md.as_deref())
        .and_then(|(strategy, md)| chunk_markdown(md, strategy, query, filter_mode, top_k));

    Ok(ScrapeData {
        network: None,
        markdown: md,
        // Set at the scrape choke point (crw-crawl::single::scrape_url) where
        // crw-diff is available; the extractor stays free of crw-diff.
        source_hash: None,
        html,
        raw_html: raw,
        plain_text: plain,
        links,
        images,
        emails,
        phone_numbers,
        parsed,
        links_with_text,
        headings,
        json,
        summary: None,
        answer: None,
        llm_usage: None,
        chunks,
        warning: orphan_chunk_warning,
        warnings,
        render_decision,
        render_attempts: Vec::new(),
        credit_cost,
        // Basis rides the structured-extraction path (single.rs), not this
        // extractor; it is stamped there when the request asks for it.
        basis: None,
        basis_warnings: Vec::new(),
        llm_input_hash: None,
        // Set by the scrape path when the fetch was replayed from cache.
        cached: false,
        residential_bytes: None,
        metadata: PageMetadata {
            cookie_consent: None,
            title: meta.title,
            description: meta.description,
            og_title: meta.og_title,
            og_description: meta.og_description,
            og_image: meta.og_image,
            canonical_url: meta.canonical_url,
            source_url: source_url.to_string(),
            // Extraction sees only the body, never the transport, so it cannot
            // know whether a redirect happened. `scrape_url` stamps this from
            // `FetchResult.final_url` once the fetch is back.
            final_url: None,
            language: meta.language,
            status_code,
            rendered_with,
            elapsed_ms,
            page_count: None,
            source_filename: None,
            extra: meta.extra,
        },
        debug_extraction: None,
        // Populated post-extract by the caller (single.rs / crawl.rs) from
        // FetchResult.content_type; change_tracking + screenshot are set there too.
        content_type: None,
        change_tracking: None,
        screenshot: None,
        // Anti-bot verdict is stamped post-extract at the scrape choke.
        block: None,
        // Copied post-extract from FetchResult.truncated, same as content_type.
        unclearable_wall: false,
        truncated: false,
    })
}

/// `emails` / `phoneNumbers` for the requested formats: `Some` (possibly
/// empty) only when asked for, with a warning when a list hit its cap.
pub fn contact_fields(
    formats: &[OutputFormat],
    body: &str,
    as_text: bool,
    warnings: &mut Vec<String>,
) -> (Option<Vec<String>>, Option<Vec<String>>) {
    let (emails, phones) = contacts::extract_contacts(
        body,
        as_text,
        formats.contains(&OutputFormat::Emails),
        formats.contains(&OutputFormat::PhoneNumbers),
    );
    let mut take = |found: contacts::Found, name: &str| {
        if found.truncated {
            warnings.push(format!("{name} truncated at {}", contacts::MAX_CONTACTS));
        }
        found.items
    };
    let emails = emails.map(|f| take(f, "emails"));
    let phones = phones.map(|f| take(f, "phoneNumbers"));
    (emails, phones)
}

/// One clean + select pass of [`extract`] at a given clean depth.
struct Narrowed {
    cleaned: String,
    /// `include_tags` matched nothing (`cleaned` is then empty).
    include_tags_no_match: bool,
    /// What the css/xpath selector picked, `None` when it picked nothing or
    /// none was given.
    selected: Option<String>,
    /// Warnings this pass produced, kept apart so a discarded pass leaves none.
    warnings: Vec<String>,
}

impl Narrowed {
    /// The caller's narrowing found nothing on this pass.
    fn missed(&self, user_selected: bool) -> bool {
        self.include_tags_no_match || (user_selected && self.selected.is_none())
    }
}

fn narrow(
    raw_html: &str,
    depth: clean::CleanDepth,
    include_tags: &[String],
    exclude_tags: &[String],
    css: Option<&str>,
    xpath: Option<&str>,
) -> CrwResult<Narrowed> {
    // `include_tags` narrowing happens inside clean_html; when it matches
    // nothing, clean_html empties the output and pushes `selector_no_match`.
    // Capture that here so the rest of the pipeline can treat it exactly like
    // an unmatched css/xpath selector.
    let mut warnings = Vec::new();
    let cleaned = clean::clean_html_at(raw_html, depth, include_tags, exclude_tags, &mut warnings)
        .unwrap_or_else(|_| raw_html.to_string());
    let include_tags_no_match = warnings.iter().any(|w| w == SELECTOR_NO_MATCH);
    let selected = apply_selector(&cleaned, css, xpath)?;
    Ok(Narrowed {
        cleaned,
        include_tags_no_match,
        selected,
        warnings,
    })
}

/// Apply CSS selector or XPath to narrow HTML content.
/// Returns None if no selector is set or no match is found.
fn apply_selector(html: &str, css: Option<&str>, xpath: Option<&str>) -> CrwResult<Option<String>> {
    if let Some(sel) = css {
        let result = selector::extract_by_css(html, sel).map_err(CrwError::ExtractionError)?;
        if result.is_some() {
            return Ok(result);
        }
    }
    if let Some(xp) = xpath
        && let Some(texts) =
            selector::extract_by_xpath(html, xp).map_err(CrwError::ExtractionError)?
    {
        let wrapped = texts
            .into_iter()
            .map(|text| {
                let escaped = text
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                format!("<div>{escaped}</div>")
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(Some(wrapped));
    }
    Ok(None)
}

fn extract_xhr_text(captured: &[CapturedNetworkResponse]) -> Option<String> {
    const MIN_FIELD_LEN: usize = 120;
    const MIN_TOTAL_LEN: usize = 400;

    if captured.is_empty() {
        return None;
    }
    let mut paragraphs: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for resp in captured {
        let body = match resp.body.as_deref() {
            Some(b) if !b.is_empty() => b,
            _ => continue,
        };
        let value: serde_json::Value = match serde_json::from_str(body) {
            Ok(v) => v,
            Err(_) => continue,
        };
        walk_json_strings(&value, &mut |s| {
            if s.len() >= MIN_FIELD_LEN && looks_like_prose(s) && seen.insert(s.to_string()) {
                paragraphs.push(s.to_string());
            }
        });
    }

    if paragraphs.is_empty() {
        return None;
    }
    let joined = paragraphs.join("\n\n");
    if joined.len() < MIN_TOTAL_LEN {
        return None;
    }
    Some(joined)
}

/// Whether a JSON string is mostly an opaque token (booking tokens, cache keys,
/// hashes) rather than prose: more than half of it sits in unbroken runs of 40+
/// identifier characters. A Kiwi results API returns hundreds of such strings
/// (`ItineraryOneWay:eyJ…`, base64 booking tokens), and on a page whose DOM is
/// thin they won the candidate pick and filled the markdown with ~800 KB of
/// them. Prose in any script keeps its spaces or has no ASCII runs, and a URL
/// inside a sentence stays under half of it.
fn is_machine_token(s: &str) -> bool {
    const MIN_RUN: usize = 40;
    let mut token_bytes = 0;
    let mut run = 0;
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"+/=_-.:|~%".contains(&b) {
            run += 1;
            continue;
        }
        if run >= MIN_RUN {
            token_bytes += run;
        }
        run = 0;
    }
    if run >= MIN_RUN {
        token_bytes += run;
    }
    token_bytes * 2 > s.len()
}

/// Whether a captured JSON string reads as text for a person. Pages also fetch
/// JSON whose long strings are anti-bot sensor payloads (PerimeterX's base64
/// `ob` field), bundled JavaScript or CSS; taken for prose, they became the
/// whole markdown of chegg.com and homedepot.com. Judged on the text a reader
/// would see (article JSON often carries `<p>`, `<strong>` or `&nbsp;`, which
/// html5ever strips and decodes): code is dense in `{ } ; =`, payloads have no
/// spaces, and prose has either short words or, in scripts written without
/// spaces (Chinese, Japanese, Thai...), mostly that script's letters.
fn looks_like_prose(s: &str) -> bool {
    let text = scraper::Html::parse_fragment(s)
        .root_element()
        .text()
        .collect::<Vec<_>>()
        .join(" ");
    let chars = text.chars().count();
    // Parentheses and `<`/`>` are left out: prose uses them, code also has these.
    let code = text
        .chars()
        .filter(|c| matches!(c, '{' | '}' | ';' | '='))
        .count();
    if chars == 0 || code * 20 > chars {
        return false;
    }
    let unspaced = text.chars().filter(|&c| is_unspaced_script(c)).count();
    if unspaced * 10 >= chars * 3 {
        return true;
    }
    // An average word under 20 characters: one long URL in a paragraph is fine,
    // a base64 blob or minified bundle with a few spaces is not.
    chars <= text.split_whitespace().count() * 20
}

/// Letters of scripts that don't put spaces between words.
fn is_unspaced_script(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{30FF}'   // Hiragana, Katakana
        | '\u{3400}'..='\u{4DBF}' // CJK Extension A
        | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
        | '\u{F900}'..='\u{FAFF}' // CJK Compatibility Ideographs
        | '\u{0E00}'..='\u{0EFF}' // Thai, Lao
        | '\u{1000}'..='\u{109F}' // Myanmar
        | '\u{1780}'..='\u{17FF}' // Khmer
        | '\u{0F00}'..='\u{0FFF}' // Tibetan
    )
}

fn walk_json_strings(value: &serde_json::Value, on_string: &mut dyn FnMut(&str)) {
    match value {
        serde_json::Value::String(s) => {
            // Skip URLs, IDs, dates, and HTML tag fragments — keep prose only.
            let trimmed = s.trim();
            if trimmed.starts_with("http://")
                || trimmed.starts_with("https://")
                || trimmed.starts_with('/')
                || trimmed.starts_with('<')
                || is_machine_token(trimmed)
            {
                return;
            }
            on_string(trimmed);
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                walk_json_strings(v, on_string);
            }
        }
        serde_json::Value::Object(map) => {
            for (_, v) in map {
                walk_json_strings(v, on_string);
            }
        }
        _ => {}
    }
}

/// Split `markdown` into chunks with `strategy`, then keep the `top_k` most
/// relevant to `query` when `filter_mode` is set (otherwise the first `top_k`).
/// `None` when the markdown is blank or nothing survives.
///
/// Shared by [`extract`] and by the scrape pipeline, which rebuilds the chunks
/// after it rewrites the markdown (`absolutize_markdown_links`).
pub fn chunk_markdown(
    markdown: &str,
    strategy: &ChunkStrategy,
    query: Option<&str>,
    filter_mode: Option<&FilterMode>,
    top_k: Option<usize>,
) -> Option<Vec<ChunkResult>> {
    if markdown.trim().is_empty() {
        return None;
    }
    let raw_chunks = chunking::chunk_text(markdown, strategy);

    let chunk_results = if let (Some(q), Some(mode)) = (query, filter_mode)
        && !q.trim().is_empty()
        && !raw_chunks.is_empty()
    {
        filter::filter_chunks_scored(&raw_chunks, q, mode, top_k.unwrap_or(5))
            .into_iter()
            .map(|sc| ChunkResult {
                content: sc.content,
                score: Some(sc.score),
                index: sc.index,
            })
            .collect::<Vec<_>>()
    } else {
        let mut results: Vec<_> = raw_chunks
            .into_iter()
            .enumerate()
            .map(|(i, c)| ChunkResult {
                content: c,
                score: None,
                index: i,
            })
            .collect();
        if let Some(k) = top_k {
            results.truncate(k);
        }
        results
    };

    (!chunk_results.is_empty()).then_some(chunk_results)
}

#[cfg(test)]
mod private_tests {
    use super::*;
    use crw_core::types::{CapturedNetworkResponse, OutputFormat};

    #[test]
    fn extract_writes_a_source_viewer_as_one_untouched_code_block() {
        // A gist-style line table, as served, around a page with a header and
        // footer. The code ends lines in `,` and `:` before `[` lines, the
        // shape the inline-list reflow used to join.
        let raw_html = r#"<html><head><title>matrix.py</title></head><body>
<header><nav><a href="/">Home</a> <a href="/discover">Discover</a></nav></header>
<main><div class="file"><div class="file-header"><strong>matrix.py</strong></div>
<div class="blob-wrapper"><table class="highlight tab-size js-file-line-container">
<tr><td class="blob-num js-line-number" data-line-number="1"></td><td class="blob-code blob-code-inner js-file-line">grid_rows = [</td></tr>
<tr><td class="blob-num js-line-number" data-line-number="2"></td><td class="blob-code blob-code-inner js-file-line">    [1, 2],</td></tr>
<tr><td class="blob-num js-line-number" data-line-number="3"></td><td class="blob-code blob-code-inner js-file-line">
</td></tr>
<tr><td class="blob-num js-line-number" data-line-number="4"></td><td class="blob-code blob-code-inner js-file-line">    [3, 4],</td></tr>
<tr><td class="blob-num js-line-number" data-line-number="5"></td><td class="blob-code blob-code-inner js-file-line">]</td></tr>
<tr><td class="blob-num js-line-number" data-line-number="6"></td><td class="blob-code blob-code-inner js-file-line">labels = {"a":</td></tr>
<tr><td class="blob-num js-line-number" data-line-number="7"></td><td class="blob-code blob-code-inner js-file-line">
</td></tr>
<tr><td class="blob-num js-line-number" data-line-number="8"></td><td class="blob-code blob-code-inner js-file-line">    [5]}</td></tr>
</table></div></div></main>
<footer><a href="/terms">Terms</a> <a href="/privacy">Privacy</a></footer>
</body></html>"#;
        let formats = [OutputFormat::Markdown];
        for only_main_content in [true, false] {
            let data = extract(ExtractOptions {
                raw_html,
                content_type: Some("text/html"),
                source_url: "https://gist.github.com/someone/abc",
                status_code: 200,
                rendered_with: None,
                elapsed_ms: 0,
                render_decision: None,
                credit_cost: 0,
                warnings: Vec::new(),
                formats: &formats,
                only_main_content,
                include_tags: &[],
                exclude_tags: &[],
                css_selector: None,
                xpath: None,
                chunk_strategy: None,
                query: None,
                filter_mode: None,
                top_k: None,
                domain_selectors: None,
                captured_responses: &[],
                llm_fallback: None,
                debug: false,
                debug_sink: None,
                normalize_tables: false,
                parse_rules: None,
            })
            .unwrap();
            let md = data.markdown.unwrap();
            assert!(
                md.contains(
                    "```\ngrid_rows = [\n    [1, 2],\n\n    [3, 4],\n]\nlabels = {\"a\":\n\n    [5]}\n```"
                ),
                "onlyMainContent {only_main_content}: {md:?}"
            );
        }
    }

    #[test]
    fn reflow_still_joins_link_lists_outside_code() {
        let md =
            "Industry:\u{a0}\n\n[X](/x),\n\n[Y](/y),\n\nZ\n\n```\na,\n\n[b]\n```\n".to_string();
        assert_eq!(
            reflow_inline_lists(md),
            "Industry: [X](/x), [Y](/y), Z\n\n```\na,\n\n[b]\n```\n"
        );
    }

    #[test]
    fn extract_preserves_linked_pilcrow_in_body_prose() {
        let formats = [OutputFormat::Markdown];
        let data = extract(ExtractOptions {
            raw_html: r##"<p>See <a href="#para12">¶</a> 12 for details.</p>"##,
            content_type: Some("text/html"),
            source_url: "https://example.com/",
            status_code: 200,
            rendered_with: None,
            elapsed_ms: 0,
            render_decision: None,
            credit_cost: 0,
            warnings: Vec::new(),
            formats: &formats,
            only_main_content: true,
            include_tags: &[],
            exclude_tags: &[],
            css_selector: None,
            xpath: None,
            chunk_strategy: None,
            query: None,
            filter_mode: None,
            top_k: None,
            domain_selectors: None,
            captured_responses: &[],
            llm_fallback: None,
            debug: false,
            debug_sink: None,
            normalize_tables: false,
            parse_rules: None,
        })
        .unwrap();

        assert!(
            data.markdown
                .as_deref()
                .is_some_and(|md| md.contains("See [¶](#para12) 12 for details."))
        );
    }

    /// The whole pipeline in a 2 MiB thread (a tokio worker's stack), every
    /// text format requested. Any recursive walk over the DOM overflows here
    /// and aborts the test binary.
    fn extract_in_worker_stack(
        html: String,
        content_type: &'static str,
        only_main_content: bool,
        exclude: &[&str],
    ) -> ScrapeData {
        let exclude: Vec<String> = exclude.iter().map(|s| s.to_string()).collect();
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || {
                let formats = [
                    OutputFormat::Markdown,
                    OutputFormat::Html,
                    OutputFormat::Links,
                    OutputFormat::PlainText,
                    OutputFormat::RawHtml,
                ];
                extract(ExtractOptions {
                    raw_html: &html,
                    content_type: Some(content_type),
                    source_url: "https://example.com/",
                    status_code: 200,
                    rendered_with: None,
                    elapsed_ms: 0,
                    render_decision: None,
                    credit_cost: 0,
                    warnings: Vec::new(),
                    formats: &formats,
                    only_main_content,
                    include_tags: &[],
                    exclude_tags: &exclude,
                    css_selector: None,
                    xpath: None,
                    chunk_strategy: None,
                    query: None,
                    filter_mode: None,
                    top_k: None,
                    domain_selectors: None,
                    captured_responses: &[],
                    llm_fallback: None,
                    debug: false,
                    debug_sink: None,
                    normalize_tables: false,
                    parse_rules: None,
                })
                .unwrap()
            })
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn deeply_nested_divs_survive_the_whole_pipeline() {
        let depth = 2_000;
        let html = format!(
            "<html><body><p>top text</p>{}<p>inner text</p><span>dropped</span>{}\
             <p>bottom text</p></body></html>",
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        );
        for (only_main_content, exclude) in [(true, &[][..]), (false, &["span"][..])] {
            let md = extract_in_worker_stack(html.clone(), "text/html", only_main_content, exclude)
                .markdown
                .unwrap_or_default();
            assert!(md.contains("inner text"), "{only_main_content}: {md:.300}");
            if !exclude.is_empty() {
                assert!(!md.contains("dropped"), "{md:.300}");
            }
        }
    }

    #[test]
    fn xml_served_as_html_survives_the_whole_pipeline() {
        let mut html = String::from("<html><body><p>start of filing</p>");
        for i in 0..8_000 {
            html.push_str(&format!("<fact id=\"f{i}\"/>value {i} "));
        }
        html.push_str("<p>end of filing</p></body></html>");
        let md = extract_in_worker_stack(html, "text/html", true, &[])
            .markdown
            .unwrap_or_default();
        assert!(md.contains("value 7999"), "{md:.300}");
    }

    #[test]
    fn nul_characters_reach_no_output_but_raw_html() {
        let html = "<html><body><main><h1>Price\0list</h1>\
                    <p class=\"a\0b\">alpha\0beta</p><pre>gamma\0delta</pre></main></body></html>";
        for only_main_content in [false, true] {
            let data = extract_in_worker_stack(html.into(), "text/html", only_main_content, &[]);
            for (name, field) in [
                ("markdown", &data.markdown),
                ("html", &data.html),
                ("plainText", &data.plain_text),
            ] {
                let text = field.as_deref().unwrap_or_default();
                assert!(!text.contains('\0'), "{only_main_content} {name}: {text:?}");
            }
            assert!(data.markdown.unwrap_or_default().contains("alphabeta"));
            assert!(data.raw_html.unwrap_or_default().contains('\0'));
        }
        let data = extract_in_worker_stack("plain\0text body".into(), "text/plain", true, &[]);
        assert!(!data.markdown.unwrap_or_default().contains('\0'));
        assert!(!data.html.unwrap_or_default().contains('\0'));
    }

    #[test]
    fn a_nul_inside_a_tag_name_never_makes_a_script() {
        let html = "<html><body><p>kept text</p><scr\0ipt>alert(1)</scr\0ipt></body></html>";
        for only_main_content in [false, true] {
            let data = extract_in_worker_stack(html.into(), "text/html", only_main_content, &[]);
            let out = data.html.unwrap_or_default();
            assert!(!out.contains("<script"), "{only_main_content}: {out:?}");
            assert!(!out.contains("alert(1)"), "{only_main_content}: {out:?}");
            let md = data.markdown.unwrap_or_default();
            assert!(md.contains("kept text"), "{only_main_content}: {md:?}");
            assert!(!md.contains("alert(1)"), "{only_main_content}: {md:?}");
        }
    }

    #[test]
    fn domain_selector_matches_exact_host() {
        let mut map = HashMap::new();
        map.insert("news.example.com".to_string(), ".article".to_string());
        let got = lookup_domain_selector("https://news.example.com/p/42", &map);
        assert_eq!(got.as_deref(), Some(".article"));
    }

    #[test]
    fn domain_selector_misses_on_other_host() {
        let mut map = HashMap::new();
        map.insert("news.example.com".to_string(), ".article".to_string());
        let got = lookup_domain_selector("https://other.example.com/p/42", &map);
        assert!(got.is_none());
    }

    #[test]
    fn domain_selector_empty_map_returns_none() {
        let map = HashMap::new();
        assert!(lookup_domain_selector("https://x.example.com/", &map).is_none());
    }

    #[test]
    fn xhr_extract_returns_none_for_empty_input() {
        assert!(extract_xhr_text(&[]).is_none());
    }

    fn json_response(body: String) -> Vec<CapturedNetworkResponse> {
        vec![CapturedNetworkResponse {
            url: "https://api.example.com/article/1".to_string(),
            request_id: "1".to_string(),
            status: 200,
            mime_type: Some("application/json".to_string()),
            body_size_bytes: body.len(),
            body: Some(body),
        }]
    }

    const BODY: &str = "The council approved the new transit plan on Tuesday after a long debate about \
         funding, and the first bus lines are expected to open next spring across the city.";
    const SUMMARY: &str = "Residents can comment on the routes until the end of the month, and the \
         final map will be published on https://example.com/transit/plan-2026 once it is ready.";
    const TAG: &str = "新しい路線は来年の春に開業する予定で、市内の主要な駅を結び、通勤時間を大幅に短縮することが期待されています。住民は今月末まで路線案に意見を提出できます。";

    #[test]
    fn xhr_extract_collects_long_string_fields() {
        let body = serde_json::json!({
            "title": "short",
            "body": BODY,
            "meta": { "summary": SUMMARY },
            "tags": [TAG, "short"],
            "url": "https://example.com/should/skip",
        })
        .to_string();
        let got = extract_xhr_text(&json_response(body)).expect("expected long-text fields");
        assert!(got.contains(BODY));
        assert!(got.contains(SUMMARY));
        assert!(got.contains(TAG));
        assert!(!got.contains("short"));
        assert!(!got.contains("example.com/should/skip"));
    }

    // Shapes from a Kiwi results response: a cache key, a base64 booking
    // token, a sector key and a bare token. None of them is text.
    fn kiwi_tokens() -> Vec<String> {
        let b64 = "eyJwcm92aWRlcnMiOiJLSVdJLUJBU0lDOktJV0kiLCJyb3V0ZV9kYXRhIjoiUEM6OTk4OkZSQToxNzk2NzUxMzAwOlNBVzoxNzk2NzYyNDAw";
        vec![
            format!("ItineraryOneWay:{b64}"),
            format!("{b64}OmVjb25vbXk6RmFsc2U6OjpQQyIsImkiOlsiMTcyOTFkYjg1MTNiMDAwMDUzNzE5ODA2XzAiXSwidGhjIj"),
            "Sector:2a9f8bc85ddfa42ffe196eab449335c8b818d33a~3d88d25a719f7ad51366a192b48562f1beaeb6c7|38685066414".to_string(),
            "Hq1XDyuRQ9BRcHdvYAnCiekWXveMQIcGjRUTMscWZ0ibB3jC3rJZTTdSk_uJy6Ixwmo45tumXSsibmXY8c_b7tqjiT9K55STkwltPjWkDxWWkawCXKVkLv1".to_string(),
        ]
    }

    #[test]
    fn xhr_extract_skips_opaque_tokens() {
        let records: Vec<_> = kiwi_tokens()
            .into_iter()
            .map(|t| serde_json::json!({ "id": t, "bookingToken": t }))
            .collect();
        let body =
            serde_json::json!({ "data": { "records": records }, "notes": [BODY, SUMMARY, TAG] })
                .to_string();
        let got = extract_xhr_text(&json_response(body)).expect("the prose fields remain");
        assert_eq!(got, [BODY, SUMMARY, TAG].join("\n\n"));
    }

    #[test]
    fn xhr_extract_returns_none_when_only_tokens_are_long() {
        let body = serde_json::json!({ "itineraries": kiwi_tokens() }).to_string();
        assert!(extract_xhr_text(&json_response(body)).is_none());
    }

    #[test]
    fn booking_tokens_do_not_reach_the_markdown_of_a_thin_page() {
        let tokens: Vec<_> = (0..300)
            .flat_map(|i| kiwi_tokens().into_iter().map(move |t| format!("{t}{i}")))
            .collect();
        let body = serde_json::json!({ "data": { "itineraries": tokens } }).to_string();
        let formats = [OutputFormat::Markdown];
        let data = extract(ExtractOptions {
            raw_html: "<html><body><h1>Istanbul! Wer kommt mit mir mit?</h1></body></html>",
            content_type: Some("text/html"),
            source_url: "https://www.kiwi.com/de/search/results/frankfurt/istanbul/",
            status_code: 200,
            rendered_with: None,
            elapsed_ms: 0,
            render_decision: None,
            credit_cost: 0,
            warnings: vec![],
            formats: &formats,
            only_main_content: true,
            include_tags: &[],
            exclude_tags: &[],
            css_selector: None,
            xpath: None,
            chunk_strategy: None,
            query: None,
            filter_mode: None,
            top_k: None,
            domain_selectors: None,
            captured_responses: &json_response(body),
            llm_fallback: None,
            debug: false,
            debug_sink: None,
            normalize_tables: false,
            parse_rules: None,
        })
        .unwrap();
        let md = data.markdown.unwrap_or_default();
        assert!(!md.contains("ItineraryOneWay:"), "{} chars", md.len());
        assert!(md.len() < 1_000, "{} chars", md.len());
    }

    #[test]
    fn xhr_extract_skips_payloads_code_and_css() {
        // A PerimeterX collector reply, a script bundle and a stylesheet, as
        // captured from chegg.com and homedepot.com, then one real paragraph.
        let px = "Dw8PDykpHFIFVgFXVlRWTQRTBQJNUVEGUU0BBQICTQIDBFFRWVFVWFAGVh4eHh4pDw8PKQ8cAxUeHh4eDw8pKSkpHFFYWVFZV1BUV1FVVVJWVFdZWVFRHh4eHg8pKSkp";
        let js = r#"function e(...e){"undefined"!=typeof window&&window.amigoConfig?.forceConsoleLogging&&console.log("[GG Debug]:",...e)}function t(e,t,n){if(!t)return e;const o=t.split(".");let i=e;return i}"#;
        let css = ".ot-go-modal-error-msg:empty{margin:0;line-height:0}#onetrust-banner-sdk div.ot-go-modal-overlay:not(.ot-hide){background:rgba(0,0,0,.5);z-index:2147483648;width:100%;height:100%}";
        let prose = "Study smarter with homework help from experts in more than fifty subjects. Paste a question, upload a photo or browse step by step solutions. ".repeat(3);
        let captured = |body: serde_json::Value| {
            vec![CapturedNetworkResponse {
                url: "https://collector.px-cloud.net/api/v2/collector".into(),
                request_id: "1".into(),
                status: 200,
                mime_type: Some("application/json".into()),
                body: Some(body.to_string()),
                body_size_bytes: 1200,
            }]
        };
        let noise = captured(serde_json::json!({ "ob": px.repeat(4), "script": js, "style": css }));
        assert!(
            extract_xhr_text(&noise).is_none(),
            "payloads, code and CSS are not text"
        );

        let mixed =
            captured(serde_json::json!({ "ob": px.repeat(4), "script": js, "copy": prose }));
        let got = extract_xhr_text(&mixed).expect("the prose field survives");
        assert!(got.contains("Study smarter"));
        assert!(!got.contains("Dw8PDykp"));
        assert!(!got.contains("amigoConfig"));
    }

    #[test]
    fn xhr_extract_keeps_text_written_without_spaces() {
        let ja = "東京都は火曜日、図書館の開館時間を延長する方針を明らかにした。学生や夜間に働く人の利用を見込んでおり、春まで試験的に実施する。";
        let zh = "市议会周二投票决定延长图书馆的开放时间。居民表示，延长晚间开放时间将有助于学生和轮班工人，试点计划将持续到春季。";
        let th = "สภาเมืองลงมติเมื่อวันอังคารให้ขยายเวลาเปิดห้องสมุดเพื่อช่วยนักเรียนและผู้ที่ทำงานกะกลางคืน";
        let body = serde_json::json!({ "ja": ja, "zh": zh, "th": th }).to_string();
        let resp = vec![CapturedNetworkResponse {
            url: "https://api.example.jp/article/1".into(),
            request_id: "1".into(),
            status: 200,
            mime_type: Some("application/json".into()),
            body_size_bytes: body.len(),
            body: Some(body),
        }];
        let got = extract_xhr_text(&resp).expect("unspaced prose is text");
        for text in [ja, zh, th] {
            assert!(got.contains(text), "kept: {text}");
        }
    }

    #[test]
    fn xhr_extract_keeps_text_with_html_formatting() {
        // Article JSON often carries inline markup. Strings that start with a
        // tag are skipped by walk_json_strings, so this one starts with text.
        let html = "Updated: <p>The council voted on <strong>Tuesday</strong> to extend the library's opening hours.</p><p>Residents said the change would help <em>students</em> and shift workers.</p><p>A pilot will run through the spring, and the council will <a href=\"/minutes\">publish the results</a> before a final vote.</p><p>Staff will add two evening shifts.<br/>Weekend hours stay the same, and the branch reopens after repairs in March.</p>";
        let body = serde_json::json!({ "body": html }).to_string();
        let resp = vec![CapturedNetworkResponse {
            url: "https://api.example.com/article/1".into(),
            request_id: "1".into(),
            status: 200,
            mime_type: Some("application/json".into()),
            body_size_bytes: body.len(),
            body: Some(body),
        }];
        let got = extract_xhr_text(&resp).expect("HTML-formatted prose is text");
        assert!(got.contains("opening hours"));
        assert!(looks_like_prose(html));
        assert!(!looks_like_prose(
            "if (a < b && c > d) { x = y; } else { z = (w); } return t; function q() { r = s; }"
        ));
    }
    #[test]
    fn prose_check_keeps_ordinary_prose() {
        // Parentheses, a semicolon, one long URL, entities: all normal prose.
        let parens = "The 14-inch model (2560x1600) ships with 16 GB of memory (upgradeable to 64 GB); the 16-inch one (3456x2234) adds a second fan (and a larger battery).";
        assert!(looks_like_prose(parens));
        let url = "Read the full report at https://www.example.com/reports/2026/annual/financial-statements-and-notes-to-the-accounts-final.pdf before the meeting on Thursday.";
        assert!(looks_like_prose(url));
        let plain = "The council voted on Tuesday to extend the library's opening hours, and residents said the change would help students and shift workers.";
        assert!(looks_like_prose(&plain.replace(' ', "&nbsp;")));
        assert!(looks_like_prose(
            &plain
                .replace("library's", "library&rsquo;s")
                .replace(" and ", " &amp; ")
        ));
        // A spaced non-Latin sentence with few words but 120+ bytes.
        assert!(looks_like_prose(
            "Городской совет во вторник продлил часы работы библиотеки до позднего вечера."
        ));
    }

    #[test]
    fn xhr_extract_skips_invalid_json() {
        let resp = vec![CapturedNetworkResponse {
            url: "x".into(),
            request_id: "1".into(),
            status: 200,
            mime_type: Some("application/json".into()),
            body: Some("not json".into()),
            body_size_bytes: 8,
        }];
        assert!(extract_xhr_text(&resp).is_none());
    }
}
