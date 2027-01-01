//! Absolute link and image destinations in markdown.
//!
//! The `links` and `images` formats resolve every URL against the page, but the
//! markdown keeps whatever the HTML had (`[guide](docs/page.html)`), so once it
//! is stored as a chunk or put into a prompt its links lead nowhere. This pass
//! rewrites each relative inline link and image destination to an absolute URL.
//!
//! It runs on finished markdown, after every decision that measures markdown
//! length (escalation floors, the block guard, the error-page bar), so resolving
//! links cannot move a verdict. A CommonMark parser finds the links: code spans,
//! fences, escaped brackets and image alt text are handled by construction and
//! the destination comes back already decoded.

use std::ops::Range;

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use scraper::Html;
use url::Url;

use crate::readability::select_attr;

/// Rewrite relative inline link and image destinations in `markdown` to
/// absolute URLs. `html` is the raw fetched document (read only for its
/// `<base href>`), `page_url` the URL the body was actually read from.
///
/// `None` when nothing changed, `page_url` does not parse, the rewrite would
/// grow the markdown past its budget, or the result does not parse back to the
/// expected links. In each of those cases the caller keeps the markdown as is.
pub fn absolutize_markdown_links(markdown: &str, html: &str, page_url: &str) -> Option<String> {
    if !markdown.contains("](") {
        return None;
    }
    let page = Url::parse(page_url).ok()?;
    let mut base: Option<Url> = None;
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    // Every inline destination in document order, as the rewritten markdown
    // must read back: the absolute URL where one was resolved.
    let mut expected: Vec<String> = Vec::new();
    // ponytail: a hostile page (a huge `<base href>` times thousands of links)
    // must not turn a 2 MB page into gigabytes. Past this much growth the page
    // keeps its relative links.
    let budget = markdown.len().max(1 << 20);
    let mut grown = 0usize;

    /// An open link or image. `inner_end` is the furthest byte any nested
    /// event reached, so the destination's `](` is the first one past it.
    /// `slot` is its index in `expected` when it is an inline link.
    struct Open {
        inner_end: usize,
        slot: Option<usize>,
    }
    let mut open: Vec<Open> = Vec::new();

    let events: Vec<(Event, Range<usize>)> = Parser::new_ext(markdown, OPTIONS)
        .into_offset_iter()
        .collect();
    for (event, range) in &events {
        let range = range.clone();
        match event {
            Event::Start(
                Tag::Link {
                    link_type,
                    dest_url,
                    ..
                }
                | Tag::Image {
                    link_type,
                    dest_url,
                    ..
                },
            ) => {
                // Reference, autolink and email links keep their form: htmd
                // emits inline links only, and an autolink is already absolute.
                let slot = (*link_type == LinkType::Inline).then(|| {
                    expected.push(dest_url.to_string());
                    expected.len() - 1
                });
                open.push(Open {
                    inner_end: range.start,
                    slot,
                });
                continue;
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some(Open {
                    inner_end,
                    slot: Some(slot),
                }) = open.pop()
                    && let Some(raw) = raw_destination(markdown, inner_end, range.end)
                    && let Some(absolute) = resolve(&expected[slot], &page, &mut base, html)
                {
                    let replacement = encode_destination(&absolute);
                    grown += replacement.len().saturating_sub(raw.len());
                    if grown > budget {
                        return None;
                    }
                    edits.push((raw, replacement));
                    expected[slot] = absolute;
                }
            }
            _ => {}
        }
        if let Some(parent) = open.last_mut() {
            parent.inner_end = parent.inner_end.max(range.end);
        }
    }

    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(range, _)| range.start);
    let mut out = String::with_capacity(markdown.len() + grown);
    let mut at = 0;
    for (range, replacement) in edits {
        // Overlapping edits mean a destination was located wrongly.
        out.push_str(markdown.get(at..range.start)?);
        out.push_str(&replacement);
        at = range.end;
    }
    out.push_str(&markdown[at..]);

    // The locator is ours, not the parser's, so check its work: the rewritten
    // markdown must parse to exactly the original document with only the
    // inline destinations swapped. Anything else (a title read as part of the
    // URL, a line turned into a table) keeps the original.
    if !parses_as(&out, events.into_iter().map(|(event, _)| event), &expected) {
        // No URL here: a page URL can carry a signed query or credentials.
        tracing::debug!("markdown link rewrite did not round-trip; kept as is");
        return None;
    }
    Some(out)
}

/// htmd writes GFM tables and strikethrough; parse them the same way.
pub(crate) const OPTIONS: Options = Options::ENABLE_TABLES.union(Options::ENABLE_STRIKETHROUGH);

/// `markdown` parses to `original` with the inline link and image destinations
/// replaced, in document order, by `destinations`.
fn parses_as<'a>(
    markdown: &str,
    original: impl Iterator<Item = Event<'a>>,
    destinations: &[String],
) -> bool {
    let mut destinations = destinations.iter();
    let want = original.map(|event| match event {
        Event::Start(Tag::Link {
            link_type: LinkType::Inline,
            title,
            id,
            ..
        }) => Event::Start(Tag::Link {
            link_type: LinkType::Inline,
            dest_url: destinations.next().cloned().unwrap_or_default().into(),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            link_type: LinkType::Inline,
            title,
            id,
            ..
        }) => Event::Start(Tag::Image {
            link_type: LinkType::Inline,
            dest_url: destinations.next().cloned().unwrap_or_default().into(),
            title,
            id,
        }),
        other => other,
    });
    Parser::new_ext(markdown, OPTIONS).eq(want)
}

/// Byte range of the raw destination of the inline link spanning `..end`,
/// whose text ends at or before `from`: the bytes after the first `](` past
/// `from`, up to whitespace (a title follows) or the unbalanced `)`.
fn raw_destination(markdown: &str, from: usize, end: usize) -> Option<Range<usize>> {
    let bytes = markdown.as_bytes();
    let mut i = markdown.get(from..end)?.find("](")? + from + 2;
    while i < end && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let angle = bytes.get(i) == Some(&b'<');
    let start = i;
    if angle {
        i += 1;
    }
    let mut depth = 0usize;
    while i < end {
        match bytes[i] {
            // Only ASCII punctuation is escapable; `\ ` is a literal backslash.
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => {
                i += 2;
                continue;
            }
            b'>' if angle => return Some(start..i + 1),
            _ if angle => {}
            b'(' => depth += 1,
            b')' if depth == 0 => break,
            b')' => depth -= 1,
            b if b.is_ascii_whitespace() => break,
            _ => {}
        }
        i += 1;
    }
    (!angle && i > start).then_some(start..i.min(end))
}

/// The absolute form of `dest`, or `None` to keep it as it is.
///
/// A fragment-only `#x` joins the page, not `<base href>`: pages with
/// `<base href="/">` use `#x` for in-page anchors. Everything else follows the
/// browser and joins `<base href>` (itself joined to the page) when present.
fn resolve(dest: &str, page: &Url, base: &mut Option<Url>, html: &str) -> Option<String> {
    let dest = dest.trim();
    // Already absolute (http, mailto, tel, data, javascript, ...) or empty.
    if dest.is_empty() || Url::parse(dest).is_ok() {
        return None;
    }
    let joined = if dest.starts_with('#') {
        page.join(dest)
    } else {
        base.get_or_insert_with(|| document_base(html, page))
            .join(dest)
    };
    joined.ok().map(String::from)
}

/// `<base href>` joined to the page, else the page. Read the same way the
/// `images` format reads it (html5ever, so entities are decoded), and only an
/// http(s) result counts: a browser ignores a `javascript:` or `data:` base and
/// falls back to the document URL.
fn document_base(html: &str, page: &Url) -> Url {
    // Most pages have no `<base>`; only those pay for a DOM parse.
    let has_base_tag = html
        .as_bytes()
        .windows(5)
        .any(|w| w.eq_ignore_ascii_case(b"<base"));
    if !has_base_tag {
        return page.clone();
    }
    base_of(&Html::parse_document(html), page)
}

/// A base is repeated in front of every relative link, so a page could turn one
/// huge `<base href>` into gigabytes. No real address is near this long.
const MAX_BASE_LEN: usize = 2048;

/// [`document_base`] of a parsed page.
pub(crate) fn base_of(document: &Html, page: &Url) -> Url {
    select_attr(document, "base[href]", "href")
        .and_then(|href| page.join(&href).ok())
        .filter(|base| matches!(base.scheme(), "http" | "https"))
        .filter(|base| base.as_str().len() <= MAX_BASE_LEN)
        .unwrap_or_else(|| page.clone())
}

/// A URL as a markdown destination that parses back to the same bytes.
///
/// Backslash escapes only, so a signed query is not re-encoded:
/// - `(` `)` the way htmd writes them;
/// - `|`, which would otherwise split a table cell;
/// - `\\`, which would otherwise escape the next character;
/// - `&` only where it would start an entity (`&copy;`, `&#38;`).
///
/// Whitespace, `<` and `>` never appear: `Url` serialization encodes them.
fn encode_destination(url: &str) -> String {
    let mut out = String::with_capacity(url.len() + 4);
    for (i, c) in url.char_indices() {
        match c {
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            '|' => out.push_str("\\|"),
            '\\' => out.push_str("\\\\"),
            '&' if starts_entity(&url[i + 1..]) => out.push_str("\\&"),
            _ => out.push(c),
        }
    }
    out
}

/// `rest` (the text after an `&`) reads as an entity: `name;` or `#digits;`.
fn starts_entity(rest: &str) -> bool {
    let body = rest.strip_prefix('#').unwrap_or(rest);
    let len = body.bytes().take_while(u8::is_ascii_alphanumeric).count();
    len > 0 && body.as_bytes().get(len) == Some(&b';')
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "https://ex.com/guide/intro.html";

    fn abs(md: &str) -> String {
        absolutize_markdown_links(md, "", PAGE).unwrap_or_else(|| md.to_string())
    }

    #[test]
    fn relative_link_and_image_resolve_against_the_page() {
        assert_eq!(
            abs("Read [the docs](docs/page.html) and [ref](/abs.html).\n\n![A cat](img/cat.png)"),
            "Read [the docs](https://ex.com/guide/docs/page.html) and \
             [ref](https://ex.com/abs.html).\n\n![A cat](https://ex.com/guide/img/cat.png)"
        );
    }

    #[test]
    fn absolute_and_non_http_destinations_are_kept() {
        let md = "[a](https://x.org/a) [m](mailto:a@b.c) [t](tel:+1) \
                  [j](javascript:void\\(0\\)) ![d](data:image/png;base64,AAAA)";
        assert_eq!(absolutize_markdown_links(md, "", PAGE), None);
    }

    #[test]
    fn nothing_to_change_or_bad_page_url_is_none() {
        assert_eq!(absolutize_markdown_links("no links here", "", PAGE), None);
        assert_eq!(
            absolutize_markdown_links("[a](b.html)", "", "not a url"),
            None
        );
    }

    #[test]
    fn base_href_wins_for_paths_but_not_for_fragments() {
        let html = r#"<html><head><base href="/"></head><body></body></html>"#;
        let out = absolutize_markdown_links("[p](docs/a.html) [s](#setup)", html, PAGE).unwrap();
        assert_eq!(
            out,
            "[p](https://ex.com/docs/a.html) [s](https://ex.com/guide/intro.html#setup)"
        );
    }

    #[test]
    fn absolute_base_href_and_protocol_relative() {
        let html = r#"<base href="https://cdn.ex.net/v2/">"#;
        let out = absolutize_markdown_links("![i](a.png) [c](//other.org/x)", html, PAGE).unwrap();
        assert_eq!(
            out,
            "![i](https://cdn.ex.net/v2/a.png) [c](https://other.org/x)"
        );
    }

    #[test]
    fn escaped_parens_are_decoded_before_the_join_and_re_escaped() {
        // Joining the escaped form would turn `\(` into a path separator.
        assert_eq!(
            abs("[f](f\\(1\\).html)"),
            "[f](https://ex.com/guide/f\\(1\\).html)"
        );
    }

    #[test]
    fn angle_destination_and_title_are_handled() {
        assert_eq!(
            abs("[a](<my doc.html>) [b](b.html \"Title (v2)\")"),
            "[a](https://ex.com/guide/my%20doc.html) \
             [b](https://ex.com/guide/b.html \"Title (v2)\")"
        );
    }

    #[test]
    fn image_inside_link_resolves_both() {
        assert_eq!(
            abs("[![logo](i.png)](home.html)"),
            "[![logo](https://ex.com/guide/i.png)](https://ex.com/guide/home.html)"
        );
    }

    #[test]
    fn escaped_brackets_in_text_are_not_links() {
        assert_eq!(
            absolutize_markdown_links("see \\[x\\](y) here", "", PAGE),
            None
        );
    }

    #[test]
    fn code_is_left_alone() {
        let md =
            "```\n[x](demo)\n```\n\n> ```\n> [q](quoted)\n> ```\n\nuse `[c](code)` then [r](real)";
        assert_eq!(
            abs(md),
            "```\n[x](demo)\n```\n\n> ```\n> [q](quoted)\n> ```\n\n\
             use `[c](code)` then [r](https://ex.com/guide/real)"
        );
    }

    #[test]
    fn reference_links_are_left_alone() {
        assert_eq!(
            absolutize_markdown_links("[a][1]\n\n[1]: rel.html", "", PAGE),
            None
        );
    }

    #[test]
    fn table_cells_keep_their_columns() {
        let md = "| a | b |\n| --- | --- |\n| [x](q?a=1&#124;2) | [y](y.html) |";
        assert_eq!(
            abs(md),
            "| a | b |\n| --- | --- |\n| [x](https://ex.com/guide/q?a=1\\|2) \
             | [y](https://ex.com/guide/y.html) |"
        );
    }

    #[test]
    fn image_alt_with_brackets_follows_commonmark() {
        // `![x](a)](b)` is an image `a` followed by text: only `a` is a link.
        assert_eq!(
            abs("![x](a.png)](b)"),
            "![x](https://ex.com/guide/a.png)](b)"
        );
    }

    #[test]
    fn empty_text_and_padded_destination() {
        assert_eq!(
            abs("[](p.html) [x](  q.html )"),
            "[](https://ex.com/guide/p.html) [x](  https://ex.com/guide/q.html )"
        );
    }

    #[test]
    fn entity_like_query_text_survives_a_reparse() {
        // `\&copy;` is a literal `&copy;`; written back bare it would become `©`.
        assert_eq!(
            abs("[x](p?name=\\&copy;&b=2)"),
            "[x](https://ex.com/guide/p?name=\\&copy;&b=2)"
        );
    }

    #[test]
    fn base_href_entities_are_decoded_and_scripted_bases_ignored() {
        let html = r#"<base href="/a&amp;b/">"#;
        assert_eq!(
            absolutize_markdown_links("[g](g.html)", html, PAGE).unwrap(),
            "[g](https://ex.com/a&b/g.html)"
        );
        let html = r#"<base href="javascript:void(0)">"#;
        assert_eq!(
            absolutize_markdown_links("[g](g.html)", html, PAGE).unwrap(),
            "[g](https://ex.com/guide/g.html)"
        );
    }

    /// Every destination in the rewritten markdown parses back to exactly the
    /// URL the join produced.
    #[test]
    fn rewritten_destinations_parse_back_to_the_resolved_urls() {
        let md = "[a](f\\(1\\).html) [b](q?x=1&#124;2) [c](p?n=\\&amp;&m=1) \
                  ![d](<sp ace.png>) [e](back\\\\slash) | [t](t.html \"T\") |\n\n\
                  [![i](i.png)](h.html) [f](#frag)";
        let page = Url::parse(PAGE).unwrap();
        let dests = |text: &str| -> Vec<String> {
            Parser::new_ext(text, Options::ENABLE_TABLES)
                .filter_map(|e| match e {
                    Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                        Some(dest_url.into_string())
                    }
                    _ => None,
                })
                .collect()
        };
        let expected: Vec<String> = dests(md)
            .iter()
            .map(|d| page.join(d).unwrap().to_string())
            .collect();
        let out = absolutize_markdown_links(md, "", PAGE).unwrap();
        assert_eq!(dests(&out), expected, "{out}");
    }

    #[test]
    fn a_rewrite_that_would_change_the_parse_is_dropped() {
        // The destination sits on the next line behind a blockquote marker; the
        // locator cannot place it, so the markdown is left exactly as it was.
        assert_eq!(
            absolutize_markdown_links("> [x](\n> a.html)", "", PAGE),
            None
        );
    }

    #[test]
    fn growth_past_the_budget_keeps_relative_links() {
        let page = format!("https://ex.com/{}/p.html", "d".repeat(4096));
        let md = "[a](b) ".repeat(400);
        assert_eq!(absolutize_markdown_links(&md, "", &page), None);
    }

    #[test]
    fn non_ascii_paths_are_percent_encoded() {
        assert_eq!(
            abs("[e](caf\u{e9}.html)"),
            "[e](https://ex.com/guide/caf%C3%A9.html)"
        );
    }
}
