//! `emails` and `phoneNumbers` formats: contact details read from a page with
//! no model call.
//!
//! The whole fetched page is read, not the main-content cut, because contact
//! details live in headers and footers. Three sources, in document order:
//! `mailto:` / `tel:` links, Cloudflare's email-protection encoding, and
//! visible text (never `script`, `style`, `code` and the like). Text is read per
//! block element, so a number is never glued across two cells or paragraphs.
//!
//! Emails must end in a known public suffix (the embedded PSL). Phones are
//! returned in E.164 and must carry an assigned country calling code, or be a
//! formatted North American number; a national number with no country context
//! (`020 7946 0999`) is skipped rather than guessed.

use ego_tree::iter::Edge;
use once_cell::sync::Lazy;
use publicsuffix::Psl;
use regex::Regex;
use scraper::{Html, Node};
use std::collections::HashSet;

/// Most entries returned per list.
pub const MAX_CONTACTS: usize = 100;
/// Text scanned per page; the rest is ignored.
const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;

/// One list of contacts and whether it was cut at [`MAX_CONTACTS`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub items: Vec<String>,
    pub truncated: bool,
}

impl Found {
    fn push(&mut self, seen: &mut HashSet<String>, key: String, value: String) {
        if self.truncated || !seen.insert(key) {
            return;
        }
        if self.items.len() == MAX_CONTACTS {
            self.truncated = true;
            return;
        }
        self.items.push(value);
    }
}

/// A piece of the page, in document order.
enum Piece {
    /// A `mailto:` / `tel:` href, or a decoded Cloudflare-protected address.
    Href(String),
    /// Visible text of one block.
    Text(String),
}

/// Elements whose text a reader never sees, or that hold code rather than prose.
fn hidden(name: &str) -> bool {
    matches!(
        name,
        "script" | "style" | "noscript" | "template" | "svg" | "code" | "pre" | "textarea" | "head"
    )
}

/// Inline elements: text on both sides of them is one run.
fn inline(name: &str) -> bool {
    matches!(
        name,
        "a" | "abbr"
            | "b"
            | "bdi"
            | "bdo"
            | "cite"
            | "data"
            | "dfn"
            | "em"
            | "font"
            | "i"
            | "kbd"
            | "mark"
            | "q"
            | "s"
            | "samp"
            | "small"
            | "span"
            | "strong"
            | "sub"
            | "sup"
            | "time"
            | "u"
            | "var"
            | "wbr"
    )
}

/// A non-ASCII Latin letter (`ö`, `ł`): one that can sit inside a local part the
/// ASCII regex cuts. A CJK or Cyrillic word before an address is a separate word.
fn latin_letter(c: char) -> bool {
    matches!(c, '\u{c0}'..='\u{24f}' | '\u{1e00}'..='\u{1eff}') && c.is_alphabetic()
}

/// The `hidden` attribute, or an inline `display:none` / `visibility:hidden`.
pub(crate) fn hidden_attr(e: &scraper::node::Element) -> bool {
    e.attr("hidden").is_some()
        || e.attr("style").is_some_and(|st| {
            let st: String = st
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase();
            st.contains("display:none") || st.contains("visibility:hidden")
        })
}

fn pieces(html: &str) -> Vec<Piece> {
    let doc = Html::parse_document(html);
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut budget = MAX_TEXT_BYTES;
    // The budget ran out exactly at a node's end: the last token is whole
    // unless more visible text follows before the block ends.
    let mut cut_pending = false;
    let mut hidden_depth = 0usize;
    // Whether JSON-LD under the outermost hidden element is real: `<head>`, or
    // a section hidden by an attribute or a style (not `<pre>`, `<template>`).
    let mut hidden_by_head = false;
    let flush = |buf: &mut String, out: &mut Vec<Piece>| {
        if !buf.trim().is_empty() {
            out.push(Piece::Text(std::mem::take(buf)));
        } else {
            buf.clear();
        }
    };
    for edge in doc.tree.root().traverse() {
        match edge {
            Edge::Open(node) => match node.value() {
                Node::Element(e) => {
                    // schema.org `email` / `telephone` in JSON-LD, the one
                    // script a page writes contact details into on purpose.
                    if e.name() == "script"
                        && (hidden_depth == 0 || hidden_by_head)
                        && e.attr("type")
                            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/ld+json"))
                    {
                        let text: String = node
                            .children()
                            .filter_map(|c| c.value().as_text().map(|t| t.to_string()))
                            .collect();
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                            flush(&mut buf, &mut out);
                            json_ld_contacts(&v, &mut out, 0);
                        }
                    }
                    // The `hidden` attribute hides a section like `display:none`.
                    // Not on `<html>`/`<body>`: pages hide those until hydration.
                    if hidden_depth > 0
                        || hidden(e.name())
                        || (!matches!(e.name(), "html" | "body") && hidden_attr(e))
                    {
                        if hidden_depth == 0 {
                            // JSON-LD is read inside `<head>` and inside sections
                            // a page hides with an attribute or a style.
                            hidden_by_head = !hidden(e.name()) || e.name() == "head";
                        }
                        hidden_depth += 1;
                        continue;
                    }
                    if !inline(e.name()) {
                        flush(&mut buf, &mut out);
                    }
                    if matches!(e.name(), "a" | "area")
                        && let Some(href) = e.attr("href")
                    {
                        let h = href.trim();
                        let scheme =
                            |p: &str| h.get(..p.len()).is_some_and(|x| x.eq_ignore_ascii_case(p));
                        if scheme("mailto:") || scheme("tel:") {
                            flush(&mut buf, &mut out);
                            out.push(Piece::Href(h.to_string()));
                        } else if let Some(hex) = cf_href_hex(h)
                            && let Some(email) = cf_decode(hex)
                        {
                            flush(&mut buf, &mut out);
                            out.push(Piece::Href(literal_mailto(&email)));
                        }
                    }
                    if let Some(email) = e.attr("data-cfemail").and_then(cf_decode) {
                        flush(&mut buf, &mut out);
                        out.push(Piece::Href(literal_mailto(&email)));
                    }
                }
                Node::Text(t) if hidden_depth == 0 && budget == 0 => {
                    if cut_pending && !t.trim().is_empty() {
                        drop_cut_tail(&mut buf);
                        cut_pending = false;
                    }
                }
                Node::Text(t) if hidden_depth == 0 => {
                    let t: &str = t;
                    if t.len() <= budget {
                        buf.push_str(t);
                        budget -= t.len();
                        cut_pending = budget == 0;
                    } else {
                        // The budget ends here: keep whole tokens only, since the
                        // next node may finish the last one (`a@x.com<b>.au</b>`).
                        buf.push_str(&t[..floor_char_boundary(t, budget)]);
                        drop_cut_tail(&mut buf);
                        budget = 0;
                    }
                }
                _ => {}
            },
            Edge::Close(node) => {
                if let Node::Element(e) = node.value() {
                    if hidden_depth > 0 {
                        hidden_depth -= 1;
                    } else if !inline(e.name()) {
                        flush(&mut buf, &mut out);
                    } else if e.name() == "a" {
                        // A link's text ends with the link: `<a>x@y.com</a><span>.au</span>`
                        // is not `x@y.com.au`, and `<a>+49 ...</a><sup>1</sup>` gains no digit.
                        flush(&mut buf, &mut out);
                    }
                }
            }
        }
    }
    flush(&mut buf, &mut out);
    out
}

/// String values under `email` / `telephone` keys, at any depth (bounded), as
/// `mailto:` / `tel:` pieces.
fn json_ld_contacts(v: &serde_json::Value, out: &mut Vec<Piece>, depth: usize) {
    if depth > 16 {
        return;
    }
    match v {
        serde_json::Value::Object(map) => {
            for (k, val) in map {
                let scheme = match k.as_str() {
                    "email" => Some("mailto:"),
                    "telephone" => Some("tel:"),
                    _ => None,
                };
                match (scheme, val) {
                    (Some(scheme), serde_json::Value::String(s)) => json_ld_value(scheme, s, out),
                    // schema.org allows a list: `"telephone": ["+1 ...", "+44 ..."]`.
                    (Some(scheme), serde_json::Value::Array(items)) => {
                        for s in items.iter().filter_map(serde_json::Value::as_str) {
                            json_ld_value(scheme, s, out);
                        }
                    }
                    _ => json_ld_contacts(val, out, depth + 1),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                json_ld_contacts(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn json_ld_value(scheme: &str, s: &str, out: &mut Vec<Piece>) {
    let s = s.trim();
    let is_uri = s
        .get(..scheme.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(scheme));
    out.push(Piece::Href(if is_uri {
        // Already a URI (`mailto:a%2Bb@x.com?subject=...`): read as one.
        format!("{scheme}{}", &s[scheme.len()..])
    } else if scheme == "mailto:" {
        // A literal address: `%`, `?` and `,` stay themselves.
        literal_mailto(s)
    } else {
        format!("{scheme}{s}")
    }));
}

/// A literal address (JSON-LD, Cloudflare) as a `mailto:` href that decodes
/// back to itself: `%`, `?` and `,` are address characters here, not URI syntax.
fn literal_mailto(addr: &str) -> String {
    let enc = addr
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace(',', "%2C");
    format!("mailto:{enc}")
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Drops what the scan budget may have cut short: the last token, and a
/// number run before it (`+49 30 1234 5678` read only up to `1234` is still
/// a valid-looking number).
fn drop_cut_tail(s: &mut String) {
    s.truncate(s.rfind(char::is_whitespace).unwrap_or(0));
    let keep = s
        .trim_end_matches(|c: char| {
            c.is_ascii_digit()
                || DASHES.contains(&c)
                || matches!(
                    c,
                    ' ' | '\u{a0}'
                        | '\u{2009}'
                        | '\u{202f}'
                        | '\u{2007}'
                        | '+'
                        | '('
                        | ')'
                        | '-'
                        | '.'
                )
        })
        .len();
    s.truncate(keep);
}

fn text_pieces(text: &str) -> Vec<Piece> {
    let mut t = text[..floor_char_boundary(text, MAX_TEXT_BYTES.min(text.len()))].to_string();
    if t.len() < text.len() {
        drop_cut_tail(&mut t);
    }
    t.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| Piece::Text(l.to_string()))
        .collect()
}

// ── Cloudflare email protection ─────────────────────────────────────────

/// The hex payload of `/cdn-cgi/l/email-protection#<hex>`, relative or absolute.
fn cf_href_hex(href: &str) -> Option<&str> {
    let i = href.find("/cdn-cgi/l/email-protection#")?;
    Some(&href[i + "/cdn-cgi/l/email-protection#".len()..])
}

/// Cloudflare's published scheme: the first byte is the key, every following
/// byte XOR the key is one byte of the UTF-8 address.
fn cf_decode(hex: &str) -> Option<String> {
    let hex = hex.trim();
    if hex.len() < 4 || !hex.len().is_multiple_of(2) || hex.len() > 1024 {
        return None;
    }
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<_>>()?;
    let key = bytes[0];
    let decoded: Vec<u8> = bytes[1..].iter().map(|b| b ^ key).collect();
    String::from_utf8(decoded).ok()
}

// ── Emails ──────────────────────────────────────────────────────────────

static EMAIL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)[a-z0-9.!#$%&'*+=?^_`{|}~-]+@[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+",
    )
    .unwrap()
});

/// The whole candidate is one address: no `@@`, no space, no `-label`.
static EMAIL_FULL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!("^(?:{})$", EMAIL_RE.as_str())).unwrap());

/// `name@2x.png`, `icon@1.5x.webp`: retina asset names, not addresses.
static RETINA_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^\d+(?:\.\d+)?x\.").unwrap());

/// The address in canonical form (domain lowercased), or `None` when it is not
/// a deliverable-looking address.
fn valid_email(raw: &str) -> Option<String> {
    let (local, domain) = raw.rsplit_once('@')?;
    if local.is_empty()
        || !EMAIL_FULL_RE.is_match(raw)
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || domain.len() > 253
        || RETINA_RE.is_match(domain)
    {
        return None;
    }
    let domain = domain.to_ascii_lowercase();
    let list = crw_core::psl::list();
    let suffix = list.suffix(domain.as_bytes())?;
    // A known suffix, with a registrable label in front of it.
    if !suffix.is_known() || suffix.as_bytes().len() >= domain.len() {
        return None;
    }
    Some(format!("{local}@{domain}"))
}

/// How far back from an address the URL-userinfo check looks. Bounded so a
/// page of back-to-back addresses stays linear.
const LOOKBACK: usize = 256;

fn emails_in_text(text: &str, found: &mut Found, seen: &mut HashSet<String>) {
    for m in EMAIL_RE.find_iter(text) {
        if found.truncated {
            break;
        }
        // `git@github.com:org/repo.git`: an SSH remote, not an address. A colon
        // that ends a sentence (`write to a@x.com: ...`) does not count.
        let rest = &text[m.end()..];
        if rest.starts_with(':') && rest[1..].chars().next().is_some_and(|c| !c.is_whitespace()) {
            continue;
        }
        // `https://user@host/`: URL userinfo. `docs/team@x.com`: a path, and
        // the address would come out cut.
        let head = &text[floor_char_boundary(text, m.start().saturating_sub(LOOKBACK))..m.start()];
        let token = head.rsplit(char::is_whitespace).next().unwrap_or("");
        // A token longer than the window is a URL or a blob, not prose.
        if token.contains("://")
            || token.ends_with('/')
            || token.len() == head.len() && head.len() >= LOOKBACK - 3
        {
            continue;
        }
        // `'info@x.com'`, `**info@x.com**`, `a@x.com|b@x.com`: in prose the
        // regex takes a quote, markup or a separator into the local part.
        // `+` and `-` are kept: `+sales@` is a real local part.
        let raw = m.as_str().trim_start_matches([
            '\'', '*', '|', '`', '{', '}', '~', '=', '?', '!', '#', '^', '&', '%', '$',
        ]);
        // `jörg@x.com`: the regex is ASCII and starts after `ö`; an address
        // glued to a letter cannot be read whole. (`a@x.org|b@x.org` is fine:
        // `|` sits before the second one.)
        if m.as_str() == raw
            && text[..m.start()]
                .chars()
                .next_back()
                .is_some_and(latin_letter)
        {
            continue;
        }
        // A repeat of an address already taken skips validation.
        if seen.contains(&raw.to_ascii_lowercase()) {
            continue;
        }
        if let Some(e) = valid_email(raw) {
            found.push(seen, e.to_ascii_lowercase(), e);
        }
    }
}

fn mailto_addresses(href: &str) -> impl Iterator<Item = String> + '_ {
    let rest = &href[7..];
    let rest = rest.split('?').next().unwrap_or("");
    rest.split(',').filter_map(|a| {
        let a = percent_decode(a.trim());
        valid_email(a.trim())
    })
}

fn emails_from(pieces: &[Piece]) -> Found {
    let mut found = Found::default();
    let mut seen = HashSet::new();
    for p in pieces {
        match p {
            Piece::Href(h)
                if h.get(..7)
                    .is_some_and(|s| s.eq_ignore_ascii_case("mailto:")) =>
            {
                for e in mailto_addresses(h) {
                    found.push(&mut seen, e.to_ascii_lowercase(), e);
                }
            }
            Piece::Href(_) => {}
            Piece::Text(t) => emails_in_text(t, &mut found, &mut seen),
        }
    }
    found
}

// ── Phones ──────────────────────────────────────────────────────────────

/// Country calling codes with the shortest and longest national significant
/// number (fixed line, mobile, toll free) of any territory using the code.
/// Generated from libphonenumber's `resources/PhoneNumberMetadata.xml`
/// (Apache-2.0, read 2026-12-17): numbering-plan facts, no code copied. To
/// refresh, take the min/max of `possibleLengths@national` over those three
/// number types per `territory@countryCode`. Sorted, prefix-free.
const COUNTRY_CODES: &[(u16, u8, u8)] = &[
    (1, 10, 10),
    (7, 10, 14),
    (20, 8, 10),
    (27, 5, 9),
    (30, 10, 12),
    (31, 7, 11),
    (32, 8, 9),
    (33, 9, 9),
    (34, 9, 9),
    (36, 8, 9),
    (39, 6, 12),
    (40, 6, 9),
    (41, 9, 9),
    (43, 4, 13),
    (44, 7, 10),
    (45, 8, 8),
    (46, 6, 9),
    (47, 8, 8),
    (48, 7, 10),
    (49, 5, 15),
    (51, 8, 9),
    (52, 10, 10),
    (53, 6, 10),
    (54, 10, 11),
    (55, 9, 11),
    (56, 9, 11),
    (57, 8, 11),
    (58, 10, 10),
    (60, 8, 10),
    (61, 7, 10),
    (62, 7, 17),
    (63, 6, 13),
    (64, 8, 10),
    (65, 8, 11),
    (66, 8, 13),
    (81, 8, 17),
    (82, 5, 14),
    (84, 8, 10),
    (86, 7, 12),
    (90, 10, 13),
    (91, 8, 13),
    (92, 8, 11),
    (93, 9, 9),
    (94, 9, 9),
    (95, 6, 10),
    (98, 6, 10),
    (211, 9, 9),
    (212, 9, 9),
    (213, 8, 9),
    (216, 8, 8),
    (218, 9, 9),
    (220, 7, 9),
    (221, 9, 9),
    (222, 8, 8),
    (223, 8, 8),
    (224, 8, 9),
    (225, 10, 10),
    (226, 8, 8),
    (227, 8, 8),
    (228, 8, 8),
    (229, 10, 10),
    (230, 7, 10),
    (231, 7, 9),
    (232, 8, 8),
    (233, 8, 9),
    (234, 10, 14),
    (235, 8, 8),
    (236, 8, 8),
    (237, 8, 9),
    (238, 7, 7),
    (239, 7, 7),
    (240, 9, 9),
    (241, 7, 8),
    (242, 9, 9),
    (243, 7, 10),
    (244, 9, 9),
    (245, 9, 9),
    (246, 7, 7),
    (247, 5, 5),
    (248, 7, 7),
    (249, 9, 9),
    (250, 8, 9),
    (251, 9, 9),
    (252, 6, 9),
    (253, 8, 8),
    (254, 7, 10),
    (255, 9, 9),
    (256, 9, 9),
    (257, 8, 8),
    (258, 8, 9),
    (260, 9, 9),
    (261, 9, 9),
    (262, 9, 9),
    (263, 7, 9),
    (264, 8, 9),
    (265, 7, 9),
    (266, 8, 8),
    (267, 7, 10),
    (268, 8, 8),
    (269, 7, 7),
    (290, 4, 5),
    (291, 7, 7),
    (297, 7, 7),
    (298, 6, 6),
    (299, 6, 6),
    (350, 8, 8),
    (351, 9, 9),
    (352, 4, 11),
    (353, 7, 10),
    (354, 7, 9),
    (355, 7, 9),
    (356, 8, 8),
    (357, 8, 8),
    (358, 5, 10),
    (359, 6, 12),
    (370, 8, 8),
    (371, 8, 8),
    (372, 7, 10),
    (373, 8, 8),
    (374, 8, 8),
    (375, 6, 11),
    (376, 6, 9),
    (377, 8, 9),
    (378, 8, 10),
    (380, 9, 10),
    (381, 6, 12),
    (382, 8, 9),
    (383, 8, 12),
    (385, 7, 9),
    (386, 6, 8),
    (387, 8, 9),
    (389, 8, 8),
    (420, 9, 9),
    (421, 6, 9),
    (423, 7, 9),
    (500, 5, 5),
    (501, 7, 11),
    (502, 8, 11),
    (503, 7, 11),
    (504, 8, 11),
    (505, 8, 8),
    (506, 8, 10),
    (507, 7, 11),
    (508, 6, 9),
    (509, 8, 8),
    (590, 9, 9),
    (591, 8, 9),
    (592, 7, 7),
    (593, 8, 11),
    (594, 9, 9),
    (595, 7, 11),
    (596, 9, 9),
    (597, 6, 7),
    (598, 6, 13),
    (599, 7, 8),
    (670, 7, 8),
    (672, 6, 6),
    (673, 7, 7),
    (674, 7, 7),
    (675, 7, 8),
    (676, 5, 7),
    (677, 5, 7),
    (678, 5, 7),
    (679, 7, 11),
    (680, 7, 7),
    (681, 6, 9),
    (682, 5, 5),
    (683, 4, 7),
    (685, 5, 10),
    (686, 5, 8),
    (687, 6, 6),
    (688, 5, 7),
    (689, 8, 9),
    (690, 4, 7),
    (691, 7, 7),
    (692, 7, 7),
    (800, 8, 8),
    (850, 8, 10),
    (852, 8, 9),
    (853, 7, 8),
    (855, 8, 10),
    (856, 8, 10),
    (870, 9, 12),
    (880, 6, 10),
    (881, 9, 10),
    (882, 7, 12),
    (886, 8, 11),
    (960, 7, 10),
    (961, 7, 8),
    (962, 8, 9),
    (963, 8, 9),
    (964, 8, 10),
    (965, 7, 8),
    (966, 9, 10),
    (967, 7, 9),
    (968, 7, 9),
    (970, 8, 10),
    (971, 5, 12),
    (972, 7, 12),
    (973, 8, 8),
    (974, 7, 11),
    (975, 7, 8),
    (976, 8, 10),
    (977, 8, 11),
    (992, 9, 9),
    (993, 8, 8),
    (994, 9, 9),
    (995, 9, 9),
    (996, 9, 10),
    (998, 9, 9),
];

/// Codes whose national numbers keep a leading 0: Italy, San Marino, Vatican,
/// and the ten-digit plans of Côte d'Ivoire and Benin.
const KEEPS_LEADING_ZERO: &[u16] = &[39, 225, 229, 378, 379];

/// The country code at the start of `digits`, its length, and the national
/// number length range for it.
fn country_code(digits: &str) -> Option<(u16, usize, usize, usize)> {
    (1..=3).find_map(|n| {
        let cc: u16 = digits.get(..n)?.parse().ok()?;
        let i = COUNTRY_CODES.binary_search_by_key(&cc, |r| r.0).ok()?;
        let (_, lo, hi) = COUNTRY_CODES[i];
        Some((cc, n, lo as usize, hi as usize))
    })
}

/// `[2-9]XX[2-9]XXXXXX`, and the area code is not an `N11` service code.
fn valid_nanp(national: &str) -> bool {
    let b = national.as_bytes();
    b.len() == 10
        && b.iter().all(u8::is_ascii_digit)
        && b[0] >= b'2'
        && b[3] >= b'2'
        && !(b[1] == b'1' && b[2] == b'1')
}

/// E.164 from the digits after `+` (or `00`), or `None` when they cannot be a
/// real international number.
fn e164(digits: &str) -> Option<String> {
    // No country code starts with 0 (`+01 ...`, `+044 ...`).
    if digits.len() > 15 || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (cc, n, lo, hi) = country_code(digits)?;
    let national = &digits[n..];
    if !(lo..=hi).contains(&national.len()) || national.bytes().all(|b| b == b'0') {
        return None;
    }
    if national.starts_with('0') && !KEEPS_LEADING_ZERO.contains(&cc) {
        return None;
    }
    if cc == 1 && !valid_nanp(national) {
        return None;
    }
    Some(format!("+{digits}"))
}

/// `44 (0) 20 ...` without its `(0)`: the trunk zero is dialled only from
/// inside the country. Italy and San Marino keep it, it is part of the number.
fn drop_trunk_zero(body: &str) -> String {
    let all: String = body
        .replacen("(0)", "0", 1)
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let keeps = country_code(&all).is_some_and(|(cc, ..)| KEEPS_LEADING_ZERO.contains(&cc));
    body.replacen("(0)", if keeps { "0" } else { "" }, 1)
}

/// A `tel:` href as E.164.
fn tel_number(href: &str) -> Option<String> {
    let decoded = percent_decode(&href[4..]).replace(['\u{2009}', '\u{202f}', '\u{2007}'], " ");
    let mut parts = decoded.split(';');
    // Dial-string tails are not part of the number: pauses (`,` `p` `w`), an
    // extension (`x123`), and DTMF `#` / `*`.
    let number = parts.next()?;
    let number = number
        .split([',', 'p', 'P', 'w', 'W', 'x', 'X', '#', '*'])
        .next()
        .unwrap_or("")
        .trim();
    // `tel:+44abc2079460958` is not a number with the letters dropped, and a
    // `+` belongs only in front.
    if !number
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '(' | ')' | '-' | '.' | ' ' | '\u{a0}'))
        || number.strip_prefix('+').unwrap_or(number).contains('+')
    {
        return None;
    }
    let context = parts.find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("phone-context")
            .then(|| v.trim().to_string())
    });
    let digits: String = number.chars().filter(char::is_ascii_digit).collect();
    let plus = number.trim_start().starts_with('+');
    if plus {
        // `tel:+44(0)2079460958`: the trunk zero, as in the text path.
        let digits: String = drop_trunk_zero(number.trim_start_matches('+'))
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        return e164(&digits);
    }
    if let Some(rest) = number.strip_prefix("00") {
        let digits: String = drop_trunk_zero(rest)
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        return e164(&digits);
    }
    if let Some(ctx) = context.filter(|c| {
        c.strip_prefix('+').is_some_and(|d| {
            !d.is_empty()
                && d.chars()
                    .all(|ch| ch.is_ascii_digit() || matches!(ch, '-' | '.' | ' '))
        })
    }) {
        let cc: String = ctx.chars().filter(char::is_ascii_digit).collect();
        // The trunk zero goes, except where it is part of the number (Italy).
        let keeps_zero = cc
            .parse()
            .is_ok_and(|c: u16| KEEPS_LEADING_ZERO.contains(&c));
        let national = match digits.strip_prefix('0') {
            Some(rest) if !keeps_zero => rest,
            _ => &digits,
        };
        return e164(&format!("{cc}{national}"));
    }
    // A national number with no country context: only a NANP-formatted one
    // (`tel:415-555-0199`) is read. A bare `tel:9123456789` may as well be
    // Indian; when the page shows it formatted, the text scan finds it.
    if NANP_RE.is_match(number) {
        return nanp_national(&digits);
    }
    None
}

/// Ten digits (or eleven with a leading 1) that make a valid NANP number.
fn nanp_national(digits: &str) -> Option<String> {
    let national = match digits.len() {
        11 if digits.starts_with('1') => &digits[1..],
        10 => digits,
        _ => return None,
    };
    valid_nanp(national).then(|| format!("+1{national}"))
}

/// A run of characters a written phone number is made of.
static RUN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[+(]?[0-9][0-9 \u{a0}().\-]*[0-9)]").unwrap());

/// A formatted national NANP number: `(415) 555-0199`, `415-555-0199`,
/// `415.555.0199`, `1-800-555-0199`. Separators are required: a bare
/// ten-digit run is more often an id or a timestamp than a phone.
static NANP_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^(?:1[ \u{a0}.\-]?)?(?:\(\d{3}\)[ \u{a0}]?|\d{3}[ \u{a0}.\-])\d{3}[ \u{a0}.\-]\d{4}$",
    )
    .unwrap()
});

/// Text with every URL blanked, so digits in a path never read as a number.
/// A slash, maybe spaced, before an international number.
static SLASH_PLUS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"/\s*\+").unwrap());

static URL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\b(?:[a-z][a-z0-9+.\-]*://|www\.)\S+").unwrap());

fn phone_from_run(run: &str) -> Option<String> {
    let s = run.trim();
    // `+44 20 7946 0962 (12)`: a bracketed note after a complete number. Only
    // tried when the whole run is not a number, so `(415) 555-0199` and
    // `+1 (415) 555-0199` never lose their area code.
    phone_from_candidate(s).or_else(|| {
        let i = s.rfind(" (").filter(|_| s.ends_with(')'))?;
        phone_from_candidate(s[..i].trim_end())
    })
}

fn phone_from_candidate(run: &str) -> Option<String> {
    let mut s = run;
    // `(+1 310 555 0177)`: the brackets wrap the number, they are not part of it.
    if let Some(inner) = s.strip_prefix('(')
        && inner.starts_with('+')
    {
        s = inner.trim_end_matches(')');
    }
    if s.matches('(').count() < s.matches(')').count() {
        s = s.trim_end_matches(')');
    }
    // A group that opens a bracket it never closes (`... 0961 (24`) is the start
    // of something else.
    if let Some(i) = s.rfind('(')
        && !s[i..].contains(')')
    {
        s = s[..i].trim_end();
    }
    // `00` dials out like `+`, but only a written number counts: a bare
    // `0012345678905` is a GTIN, not a phone.
    let international = s.starts_with('+')
        || (s.starts_with("00")
            && s.as_bytes()
                .get(2)
                .is_some_and(|b| (b'1'..=b'9').contains(b))
            && s[2..].contains([' ', '\u{a0}', '-', '.']));
    if international {
        let body = s.strip_prefix('+').unwrap_or_else(|| &s[2..]);
        let body = drop_trunk_zero(body);
        if body.contains('(') && !body.contains(')') {
            return None;
        }
        let digits: String = body.chars().filter(char::is_ascii_digit).collect();
        return e164(&digits);
    }
    if NANP_RE.is_match(s) {
        let digits: String = s.chars().filter(char::is_ascii_digit).collect();
        return nanp_national(&digits);
    }
    None
}

/// Dashes typeset in place of a hyphen (`(877) 412\u{2013}7753`).
const DASHES: [char; 7] = [
    '\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2014}', '\u{2212}', '\u{FF0D}',
];

/// A formatted NANP number inside a longer run (`415-555-0199 212-555-0144`).
static NANP_FIND_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?:1[ \u{a0}.\-]?)?(?:\(\d{3}\)[ \u{a0}]?|\d{3}[ \u{a0}.\-])\d{3}[ \u{a0}.\-]\d{4}",
    )
    .unwrap()
});

/// Characters that glue a digit run to the token before it: a word, a version
/// (`v1.2`), a path, a time (`10:30`), a hyphenated id.
fn glued(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '/' | ':' | '-' | '_' | '@' | '#' | '=' | '+')
}

fn phones_in_text(text: &str, found: &mut Found, seen: &mut HashSet<String>) {
    // Thin, narrow and figure spaces group digits like a space does.
    let text = text
        .replace(DASHES, "-")
        .replace(['\u{2009}', '\u{202f}', '\u{2007}'], " ");
    // A URL splits runs: digits on either side never join into one number.
    let text = URL_RE.replace_all(&text, "\n");
    // `+49 30 1234 5678 / +49 30 9876 5432`: a slash before `+` separates two
    // numbers; it is not the `24/7` that ends one.
    let text = SLASH_PLUS_RE.replace_all(&text, "\n+");
    for m in RUN_RE.find_iter(&text) {
        if found.truncated {
            break;
        }
        let head = &text[..m.start()];
        let mut back = head.chars().rev();
        let before = back.next();
        // `Tel:+44 ...` is a label; `10:30` is a time.
        let label = before == Some(':') && !back.next().is_some_and(|c| c.is_ascii_digit());
        if !label && before.is_some_and(glued) {
            continue;
        }
        let after = text[m.end()..].chars().next();
        // A sentence ends at `. ` and a list item at ` - `: each part is read
        // on its own.
        let run = m.as_str().replace(" - ", ". ");
        let parts: Vec<&str> = run.split(". ").collect();
        for (k, part) in parts.iter().enumerate() {
            let mut part = part.trim();
            // `0960 24/7`, `... 10:30`: the last group belongs to the next token.
            // An extension (`415-555-0199x12`) does not.
            if k + 1 == parts.len()
                && after.is_some_and(|c| {
                    (c.is_alphanumeric() && !matches!(c, 'x' | 'X'))
                        || matches!(c, '/' | ':' | '_' | '@')
                })
            {
                // Only a short group (`24/7`, `10:30`) is dropped; a full group
                // glued to more text (`5678/+49 ...`) makes the run unreadable,
                // and dropping it would leave a shorter, wrong number.
                match part.rfind([' ', '\u{a0}']) {
                    Some(i) if part[i..].bytes().filter(u8::is_ascii_digit).count() <= 2 => {
                        part = part[..i].trim_end()
                    }
                    _ => continue,
                }
            }
            phones_in_part(part, found, seen);
        }
    }
}

fn phones_in_part(part: &str, found: &mut Found, seen: &mut HashSet<String>) {
    if let Some(p) = phone_from_run(part) {
        found.push(seen, p.clone(), p);
        return;
    }
    // A rejected international number never leaks its national tail
    // (`+999 415-555-0198`). Two numbers in one run (`+44 20 7946 0958
    // 415-555-0199`) are read when both halves stand on their own.
    if part.starts_with(['+', '(']) && part.trim_start_matches('(').starts_with('+')
        || part.starts_with("00")
    {
        // Two numbers fit in 40 bytes; a longer run is not tried.
        if part.len() > 40 {
            return;
        }
        for (i, _) in part.match_indices(' ') {
            let head = phone_from_run(part[..i].trim_end());
            let tail = phone_from_run(part[i..].trim_start());
            if let (Some(a), Some(b)) = (head, tail) {
                found.push(seen, a.clone(), a);
                found.push(seen, b.clone(), b);
                return;
            }
        }
        return;
    }
    for m in NANP_FIND_RE.find_iter(part) {
        let b = part[..m.start()].chars().next_back();
        let a = part[m.end()..].chars().next();
        if b.is_some_and(|c| !c.is_whitespace()) || a.is_some_and(|c| !c.is_whitespace()) {
            continue;
        }
        if let Some(p) = phone_from_run(m.as_str()) {
            found.push(seen, p.clone(), p);
        }
    }
}

fn phones_from(pieces: &[Piece]) -> Found {
    let mut found = Found::default();
    let mut seen = HashSet::new();
    for p in pieces {
        match p {
            Piece::Href(h) if h.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("tel:")) => {
                if let Some(n) = tel_number(h) {
                    found.push(&mut seen, n.clone(), n);
                }
            }
            Piece::Href(_) => {}
            Piece::Text(t) => phones_in_text(t, &mut found, &mut seen),
        }
    }
    found
}

/// `%XX` decoding of a URI component. Nothing else is special: `&` and `+`
/// are address characters, not query syntax.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()));
        match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ── Public API ──────────────────────────────────────────────────────────

/// Emails and phone numbers from one body, parsed once. `as_text` reads a
/// non-HTML body (PDF text, `text/plain`) line by line instead of as markup.
pub fn extract_contacts(
    body: &str,
    as_text: bool,
    emails: bool,
    phones: bool,
) -> (Option<Found>, Option<Found>) {
    if !emails && !phones {
        return (None, None);
    }
    let pieces = if as_text {
        text_pieces(body)
    } else {
        pieces(body)
    };
    (
        emails.then(|| emails_from(&pieces)),
        phones.then(|| phones_from(&pieces)),
    )
}

/// Emails on an HTML page.
pub fn extract_emails(html: &str) -> Found {
    emails_from(&pieces(html))
}

/// Phone numbers on an HTML page, as E.164.
pub fn extract_phone_numbers(html: &str) -> Found {
    phones_from(&pieces(html))
}

/// Emails in plain text (PDF text, a text/markdown body).
pub fn emails_from_text(text: &str) -> Found {
    emails_from(&text_pieces(text))
}

/// Phone numbers in plain text, as E.164.
pub fn phones_from_text(text: &str) -> Found {
    phones_from(&text_pieces(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emails(html: &str) -> Vec<String> {
        extract_emails(html).items
    }
    fn phones(html: &str) -> Vec<String> {
        extract_phone_numbers(html).items
    }

    #[test]
    fn emails_from_links_text_and_cloudflare() {
        // "info@example.com" under key 0x42.
        let key = 0x42u8;
        let hex: String = std::iter::once(key)
            .chain(b"info@example.com".iter().map(|b| b ^ key))
            .map(|b| format!("{b:02x}"))
            .collect();
        let html = format!(
            r#"<html><head><title>x@title.com</title></head><body>
            <p>Write to Sales@Example.COM or support@example.co.uk.</p>
            <a href="mailto:press@example.org,legal@example.org?subject=Hi%20there">Press</a>
            <a href="MAILTO:press%40example.net">x</a>
            <span class="__cf_email__" data-cfemail="{hex}">[email&#160;protected]</span>
            <a href="/cdn-cgi/l/email-protection#{hex}">mail</a>
            </body></html>"#
        );
        assert_eq!(
            emails(&html),
            vec![
                "Sales@example.com",
                "support@example.co.uk",
                "press@example.org",
                "legal@example.org",
                "press@example.net",
                "info@example.com",
            ]
        );
    }

    #[test]
    fn email_lookalikes_are_rejected() {
        let html = r#"<body>
            <img src="logo@2x.png"><p>logo@2x.png icon@1.5x.webp</p>
            <p>clone git@github.com:org/repo.git</p>
            <p>see https://user@example.com/path</p>
            <p>a@b.invalidtld and x@co.uk and .a@example.com</p>
            <script>var e = "hidden@example.com";</script>
            <code>code@example.com</code>
            <p>ok@example.com</p>
        </body>"#;
        assert_eq!(emails(html), vec!["ok@example.com"]);
    }

    #[test]
    fn phones_international_tel_and_nanp() {
        let html = r#"<body>
          <a href="tel:+1-415-555-0199">(415) 555-0199</a>
          <a href="tel:+ 44 20 7946 0958;ext=42">UK</a>
          <a href="tel:+44%2020%207946%200958;ext=42">UK again</a>
          <a href="tel:02079460959;phone-context=+44">UK context</a>
          <a href="tel:0033142685300">Paris</a>
          <a href="tel:020-7946-0999">no country</a>
          <p>US Toll Free: 1-800-555-0199 or (800) 555-0199</p>
          <p>Direct: 212.555.0144 and (650)555-0188</p>
          <p>London trunk zero: +44 (0) 20 7946 0958</p>
          <p>Berlin: +49 30 901820, Tokyo: +81 3-1234-5678, Budapest: +36 1 234 5678</p>
          <p>Hours: (+1 310 555 0177) available +1 (415) 555-0199 24/7</p>
          <p>Support line +44 20 7946 0960 24/7 or 09:00</p>
          <p>Call +44 20 7946 0961 (24/7) or +44 20 7946 0962 (12)</p>
          <p>Sentence break: +44 20 7946 0963. 12 hours daily</p>
          <p>Rome +39 06 6982 0000</p>
        </body>"#;
        assert_eq!(
            phones(html),
            vec![
                "+14155550199",
                "+442079460958",
                "+442079460959",
                "+33142685300",
                "+18005550199",
                "+12125550144",
                "+16505550188",
                "+4930901820",
                "+81312345678",
                "+3612345678",
                "+13105550177",
                "+442079460960",
                "+442079460961",
                "+442079460962",
                "+442079460963",
                "+390669820000",
            ]
        );
    }

    #[test]
    fn phone_lookalikes_are_rejected() {
        let html = r#"<body>
          <script>const phone = "+1 415 555 0199";</script>
          <p>Date: 2026-12-15 10:30:00 and 12/15/2026</p>
          <p>IP: 192.168.1.1, version v1.415.555.0199</p>
          <p>Bare timestamp: 1700000000 and bare digits: 4155550199</p>
          <p>ISBN: 978-3-16-148410-0</p>
          <p>Invalid NANP: 123-456-7890, 415-123-4567, +1 123 456 7890, 911-555-0100</p>
          <p>Invalid intl: +0 123 456 789, +44 0000 000000, +999 123 4567</p>
          <p>No tail leak: +999 415-555-0198 and +0 415-555-0197</p>
          <p>URL digits: https://example.com/item/415-555-0199</p>
          <table><tr><td>+1 415 555 0199</td><td>2026</td></tr></table>
        </body>"#;
        assert_eq!(phones(html), vec!["+14155550199"]);
    }

    #[test]
    fn plain_text_sources() {
        let text = "Contact: hello@example.com\nPhone +44 20 7946 0958\n";
        assert_eq!(emails_from_text(text).items, vec!["hello@example.com"]);
        assert_eq!(phones_from_text(text).items, vec!["+442079460958"]);
    }

    #[test]
    fn lists_are_capped_with_a_flag() {
        let body: String = (0..MAX_CONTACTS + 5)
            .map(|i| format!("<p>user{i}@example.com</p>"))
            .collect();
        let found = extract_emails(&format!("<body>{body}</body>"));
        assert_eq!(found.items.len(), MAX_CONTACTS);
        assert!(found.truncated);
        // A repeat of an address already kept does not set the flag.
        let found = extract_emails("<p>a@example.com a@example.com A@EXAMPLE.com</p>");
        assert_eq!(found.items, vec!["a@example.com"]);
        assert!(!found.truncated);
    }

    #[test]
    fn json_ld_contacts_are_read_and_other_scripts_are_not() {
        let html = r#"<html><head>
          <script type="application/ld+json">{"@type":"Organization",
            "contactPoint":[{"telephone":"+1-415-555-0199","email":"mailto:sales@example.com"}],
            "email":"Info@Example.com","telephone":"(212) 555-0144"}</script>
          <script>var x = {"email":"js@example.com","telephone":"+1 650 555 0188"};</script>
        </head><body></body></html>"#;
        assert_eq!(emails(html), vec!["sales@example.com", "Info@example.com"]);
        assert_eq!(phones(html), vec!["+14155550199", "+12125550144"]);
    }

    #[test]
    fn national_tel_needs_nanp_formatting() {
        let html = r#"<body>
          <a href="tel:9123456789">bare, could be Indian</a>
          <a href="tel:415-555-0199">formatted NANP</a>
          <a href="tel:(650)555-0188">formatted NANP</a>
          <a href="tel:020-7946-0999">UK national, no context</a>
        </body>"#;
        assert_eq!(phones(html), vec!["+14155550199", "+16505550188"]);
    }

    #[test]
    fn national_number_length_follows_the_country() {
        let html = r#"<body>
          <p>Delta +33 12 34 56 and +31 245 789</p>
          <p>Paris +33 1 42 68 53 00, Amsterdam +31 20 123 4567</p>
        </body>"#;
        assert_eq!(phones(html), vec!["+33142685300", "+31201234567"]);
    }

    #[test]
    fn typeset_dashes_read_as_hyphens() {
        let html = "<li>Enterprise Sales (877) 412\u{2013}7753</li><li>+44 20\u{2011}7946\u{2011}0958</li>";
        assert_eq!(phones(html), vec!["+18774127753", "+442079460958"]);
    }

    #[test]
    fn review_cases_for_emails() {
        let html = r#"<p>Write to support@example.com: we reply within 24h</p>
            <p>Email 'info@example.com' or **press@example.com** or a@example.org|b@example.org</p>"#;
        assert_eq!(
            emails(html),
            vec![
                "support@example.com",
                "info@example.com",
                "press@example.com",
                "a@example.org",
                "b@example.org"
            ]
        );
    }

    #[test]
    fn review_cases_for_phones() {
        let html = r#"<p>Call (415) 555-0199. (212) 555-0144 for fax</p>
            <p>(650) 555-0188 - (312) 555-0100</p>
            <p>415-555-0123 212-555-0177</p>
            <p>Tel:+44 20 7946 0958, desk 646-555-0111x12</p>
            <p>+01 415 555 0199 and +044 20 7946 0958</p>
            <p>UPC: 0012345678905</p>
            <a href="tel:+18005550199,,12345">ext</a><a href="tel:+14155550142x123">ext</a>"#;
        assert_eq!(
            phones(html),
            vec![
                "+14155550199",
                "+12125550144",
                "+16505550188",
                "+13125550100",
                "+14155550123",
                "+12125550177",
                "+442079460958",
                "+16465550111",
                "+18005550199",
                "+14155550142",
            ]
        );
    }

    #[test]
    fn review_cases_round_two() {
        // A non-breaking space before an address (two UTF-8 bytes) is a boundary.
        assert_eq!(
            emails("<p>Contact\u{a0}sales@example.com and\u{2003}hr@example.com</p>"),
            vec!["sales@example.com", "hr@example.com"]
        );
        let bad = r#"<a href="mailto:bad@@example.com">a</a><a href="mailto:hello%20world@example.com">b</a>
            <a href="mailto:x@-invalid.com">c</a><p>see docs/team@example.com</p>"#;
        assert!(emails(bad).is_empty(), "{:?}", emails(bad));
        let long = format!(
            "<p>see https://x.example/p?{}&email=john@example.com</p>",
            "q=1&".repeat(80)
        );
        assert!(emails(&long).is_empty(), "{:?}", emails(&long));
        assert_eq!(
            emails(
                r#"<a href="mailto:+sales@example.com">a</a><a href="mailto:sales&amp;support@example.com">b</a>"#
            ),
            vec!["+sales@example.com", "sales&support@example.com"]
        );
        // An address cut by the scan budget is dropped, never shortened.
        let cut = format!("{}a@example.com.au", " ".repeat(MAX_TEXT_BYTES - 13));
        assert!(emails_from_text(&cut).items.is_empty());
        assert_eq!(
            phones("<p>+44 20 7946 0958 415-555-0199</p>"),
            vec!["+442079460958", "+14155550199"]
        );
        assert!(phones(r#"<a href="tel:+44abc2079460958">x</a>"#).is_empty());
        assert!(phones(r#"<a href="tel:+44+2079460958">x</a>"#).is_empty());
        assert!(phones(r#"<a href="tel:++14155550199">x</a>"#).is_empty());
        assert!(phones("<p>++14155550199</p>").is_empty());
        assert!(phones(r#"<a href="tel:2079460958;phone-context=++44">x</a>"#).is_empty());
        assert_eq!(
            phones(r#"<a href="tel:+39(0)669820000">Rome</a><p>+39 (0) 669820001</p>"#),
            vec!["+390669820000", "+390669820001"]
        );
        let prefix = "+49 30 1234\u{2013}56 78";
        let dash_cut = format!("{}{prefix}90", " ".repeat(MAX_TEXT_BYTES - prefix.len()));
        assert!(phones_from_text(&dash_cut).items.is_empty());
        let exact = format!("<p>{}a@example.com</p>", " ".repeat(MAX_TEXT_BYTES - 13));
        assert_eq!(emails(&exact), vec!["a@example.com"]);
        let ld_uri = r#"<script type="application/ld+json">{"email":"mailto:sales%2Bwest@example.com?subject=Quote"}</script>"#;
        assert_eq!(emails(ld_uri), vec!["sales+west@example.com"]);
        assert_eq!(
            phones(r#"<a href="tel:0044(0)2079460958">x</a>"#),
            vec!["+442079460958"]
        );
        assert_eq!(
            phones("<p>+49 30 1234\u{202f}5678</p>"),
            vec!["+493012345678"]
        );
        assert_eq!(
            phones(r#"<a href="tel:+493012345678">+49 30 1234 5678</a><sup>1</sup>"#),
            vec!["+493012345678"]
        );
        let ld_nnbsp = "<script type=\"application/ld+json\">{\"telephone\":\"+33\u{202f}1\u{202f}42\u{202f}68\u{202f}53\u{202f}00\"}</script>";
        assert_eq!(phones(ld_nnbsp), vec!["+33142685300"]);
        assert_eq!(
            phones(r#"<a href="tel:+2250712345678">x</a>"#),
            vec!["+2250712345678"]
        );
        assert_eq!(
            phones("<p>+49 30 1234 5678/+49 30 9876 5432</p>"),
            vec!["+493012345678", "+493098765432"]
        );
        assert_eq!(
            phones("<p>+49 30 1234 56 78/+49 30 9876 54 32</p>"),
            vec!["+493012345678", "+493098765432"]
        );
        assert_eq!(
            phones("<a href=\"tel:+1\u{202f}415\u{202f}555\u{202f}0199\">Call</a>"),
            vec!["+14155550199"]
        );
        assert_eq!(
            phones("<p>+49 30 1234 56 78/ +49 30 9876 54 32</p>"),
            vec!["+493012345678", "+493098765432"]
        );
        assert!(phones("<p>https://example.com/+14155550199</p>").is_empty());
        assert!(phones("<p>www.example.com/+14155550199</p>").is_empty());
        assert_eq!(
            phones("<p>+49 30 1234 56 78/\n+49 30 9876 54 32</p>"),
            vec!["+493012345678", "+493098765432"]
        );
        assert!(emails("<p>jörg@example.com</p>").is_empty());
        assert_eq!(
            emails("<p>联系邮箱info@example.com</p>"),
            vec!["info@example.com"]
        );
        assert_eq!(
            emails("<p>メールinfo@example.com</p>"),
            vec!["info@example.com"]
        );
        assert_eq!(
            emails("<p>Почтаinfo@example.ru</p>"),
            vec!["info@example.ru"]
        );
        assert_eq!(
            emails(r#"<body style="display:none"><p>info@example.com</p></body>"#),
            vec!["info@example.com"]
        );
        assert_eq!(
            emails(
                r#"<div hidden><script type="application/ld+json">{"email":"ld@example.com"}</script></div>"#
            ),
            vec!["ld@example.com"]
        );
        assert_eq!(
            emails(r#"<div style="display: none">old@example.com</div><p>new@example.com</p>"#),
            vec!["new@example.com"]
        );
        assert_eq!(
            emails("<div hidden>old@example.com</div><p>new@example.com</p>"),
            vec!["new@example.com"]
        );
        let prefix = "+49 30 1234\u{202f}56 78";
        let nnbsp_cut = format!("{}{prefix}90", " ".repeat(MAX_TEXT_BYTES - prefix.len()));
        assert!(phones_from_text(&nnbsp_cut).items.is_empty());
        assert_eq!(
            emails(r#"<a href="mailto:sales@example.com">sales@example.com</a><span>.au</span>"#),
            vec!["sales@example.com"]
        );
        let ld_q =
            r#"<script type="application/ld+json">{"email":"sales?west@example.com"}</script>"#;
        assert_eq!(emails(ld_q), vec!["sales?west@example.com"]);
        let cut_phone = format!("{}+49 30 1234 5678", " ".repeat(MAX_TEXT_BYTES - 13));
        assert!(phones_from_text(&cut_phone).items.is_empty());
        assert!(phones(&format!("<p>{cut_phone}</p>")).is_empty());
        assert!(phones("<p>+44 20 https://example.com 7946 0958</p>").is_empty());
        let ld = r#"<head><script type="application/ld+json">{"email":"sales%41@example.com"}</script></head>
            <pre><script type="application/ld+json">{"email":"demo@example.com"}</script></pre>"#;
        assert_eq!(emails(ld), vec!["sales%41@example.com"]);
        assert_eq!(
            emails(
                r#"<a href="mailto:+sales@example.com">+sales@example.com</a><a href="mailto:sales%+1@example.com">x</a>"#
            ),
            // `%+1` is not an escape: the address keeps it.
            vec!["+sales@example.com", "sales%+1@example.com"]
        );
        let edge = format!(
            "<p>{}a@example.com<span>.au</span></p>",
            " ".repeat(MAX_TEXT_BYTES - 13)
        );
        assert!(emails(&edge).is_empty(), "{:?}", emails(&edge));
        // A long run of numbers is not split pair by pair.
        let t = std::time::Instant::now();
        let _ = phones_from_text(&"0044 2079460958 ".repeat(50_000));
        assert!(
            t.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            t.elapsed()
        );
        let tels = r#"<a href="tel:+44(0)2079460958">London</a><a href="tel:0669820000;phone-context=+39">Rome</a>"#;
        assert_eq!(phones(tels), vec!["+442079460958", "+390669820000"]);
    }

    #[test]
    fn json_ld_lists_are_read() {
        let html = r#"<script type="application/ld+json">{"telephone":["+1-415-555-0199","+44 20 7946 0958"],"email":["a@example.com"]}</script>"#;
        assert_eq!(phones(html), vec!["+14155550199", "+442079460958"]);
        assert_eq!(emails(html), vec!["a@example.com"]);
    }

    #[test]
    fn a_page_of_back_to_back_addresses_stays_linear() {
        // 400 KB with no whitespace: an unbounded lookback makes this ~10^10
        // steps; bounded it takes well under a second in release.
        let body = "a@b.co,".repeat(60_000);
        let t = std::time::Instant::now();
        let found = extract_emails(&format!("<p>{body}</p>"));
        assert_eq!(found.items, vec!["a@b.co"]);
        assert!(
            t.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn line_breaks_and_cells_separate_numbers() {
        let html = "<p>415-555-0199<br>415-555-0100</p><table><tr><td>212-555-0144</td><td>650-555-0188</td></tr></table>";
        assert_eq!(
            phones(html),
            vec![
                "+14155550199",
                "+14155550100",
                "+12125550144",
                "+16505550188"
            ]
        );
    }

    #[test]
    fn country_codes_are_sorted_and_prefix_free() {
        assert!(COUNTRY_CODES.windows(2).all(|w| w[0].0 < w[1].0));
        for &(a, lo, hi) in COUNTRY_CODES {
            assert!(lo >= 1 && lo <= hi, "{a}: {lo}..{hi}");
            for &(b, _, _) in COUNTRY_CODES {
                let (a, b) = (a.to_string(), b.to_string());
                assert!(a == b || !b.starts_with(&a), "{a} is a prefix of {b}");
            }
        }
    }
}
