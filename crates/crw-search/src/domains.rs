//! `includeDomains` / `excludeDomains` on search.
//!
//! Two layers, both needed: the lists become `site:` operators on the query
//! sent upstream (so the pool fills with matching rows), and every row is
//! checked against them (so an engine that ignores an operator cannot leak).
//! Both run in [`crate::client::SearxngClient::fetch`], the one place every
//! search path gets its rows, so query rewrites (variants, scouts, page 2)
//! cannot drop them. crw-saas mirrors these rules in `search-domains.ts` for
//! its own upstream.

/// Most entries accepted per list.
pub const MAX_DOMAINS: usize = 10;

fn valid_label(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 63
        && l.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !l.starts_with('-')
        && !l.ends_with('-')
}
/// Longest raw entry accepted (crw-saas caps its input the same way).
const MAX_ENTRY: usize = 2048;

/// A path in the form a result URL's path has: run through the WHATWG URL
/// parser (percent-encoding, `.`/`..` segments), hex escapes lowercased, no
/// leading or trailing `/`. Empty for a root path.
fn normalize_path(path: &str) -> Option<String> {
    if path.trim_matches('/').is_empty() {
        return Some(String::new());
    }
    let parsed = url::Url::parse(&format!("http://host.invalid/{path}")).ok()?;
    Some(
        parsed
            .path()
            .to_ascii_lowercase()
            .trim_matches('/')
            .to_string(),
    )
}

/// One list entry in normalized form, or `None` when it is not one:
///
/// - a host: `https://www.Example.com:443/` to `example.com`, which also
///   covers every subdomain. `*.example.com` reads the same way.
/// - a host with a path prefix: `linkedin.com/in/` to `linkedin.com/in`.
/// - a suffix with its leading dot: `.gov`, `.co.uk`.
///
/// Normalizing a normalized entry returns it unchanged, so crw-saas and the
/// engine can both normalize the same list.
pub fn normalize_domain(raw: &str) -> Option<String> {
    if raw.len() > MAX_ENTRY {
        return None;
    }
    let s = raw.trim().to_ascii_lowercase();
    let s = s.strip_prefix("*.").unwrap_or(&s);
    if s.contains('*') {
        return None;
    }
    let s = match s.split_once("://") {
        Some((scheme, rest))
            if scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-')) =>
        {
            rest
        }
        _ => s,
    };
    let s = s.split(['?', '#']).next().unwrap_or("");
    let (host, path) = s.split_once('/').unwrap_or((s, ""));
    let path = normalize_path(path)?;
    let host = match host.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    let (suffix, mut host) = match host.strip_prefix('.') {
        Some(rest) => (true, rest),
        None => (false, host),
    };
    // Every leading `www.`, so normalizing twice (crw-saas, then here) agrees.
    while !suffix && let Some(rest) = host.strip_prefix("www.") {
        host = rest;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let min_labels = if suffix { 1 } else { 2 };
    if host.len() > 253 || labels.len() < min_labels || !labels.iter().all(|l| valid_label(l)) {
        return None;
    }
    // The top-level label is never all digits (that would be an IP address).
    if labels.last()?.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // A suffix is a set of hosts; it takes no path.
    if suffix && !path.is_empty() {
        return None;
    }
    let dot = if suffix { "." } else { "" };
    let slash = if path.is_empty() { "" } else { "/" };
    // Encoding can grow a path; the result must still pass this function.
    let out = format!("{dot}{host}{slash}{path}");
    (out.len() <= MAX_ENTRY).then_some(out)
}

/// The `site:` target for an entry: the entry when an upstream operator can
/// read it, otherwise its host. A path goes into the operator only when it is
/// plain (`[a-z0-9._~/-]`); an operator may not read `%20` or `:`.
fn site(entry: &str) -> (&str, bool) {
    match entry.split_once('/') {
        Some((host, path))
            if !path.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'_' | b'~' | b'/' | b'-')
            }) =>
        {
            (host, false)
        }
        _ => (entry, true),
    }
}

/// ` (site:a OR site:b) -site:c`, or empty when both lists are empty. An
/// include whose path cannot go upstream widens to its host; an exclude that
/// cannot sends nothing, since `-site:host` would drop rows the caller wants.
/// The row filter in [`matches`] makes both exact.
pub fn operators(include: &[String], exclude: &[String]) -> String {
    let mut ops = String::new();
    let sites: Vec<String> = include
        .iter()
        .map(|d| format!("site:{}", site(d).0))
        .collect();
    match sites.as_slice() {
        [] => {}
        [one] => ops.push_str(&format!(" {one}")),
        many => ops.push_str(&format!(" ({})", many.join(" OR "))),
    }
    for (target, exact) in exclude.iter().map(|d| site(d)) {
        // `-site:x.com/in` may also drop `x.com/insights` upstream; `/in/`
        // cannot. The `/in` page itself is left to the row filter.
        match (exact, target.contains('/')) {
            (false, _) => {}
            (true, true) => ops.push_str(&format!(" -site:{target}/")),
            (true, false) => ops.push_str(&format!(" -site:{target}")),
        }
    }
    ops
}

/// Is `host` + `path` (lowercased; the path as a URL has it, `/a/b`) under a
/// normalized `entry`? A host entry takes the host and its subdomains, a suffix
/// takes every host ending in it, and a path prefix takes whole segments only
/// (`/in` takes `/in` and `/in/x`, never `/insights`).
fn entry_matches(host: &str, path: &str, entry: &str) -> bool {
    let (e_host, e_path) = match entry.split_once('/') {
        Some((h, p)) => (h, Some(p)),
        None => (entry, None),
    };
    let host_ok = if e_host.starts_with('.') {
        host.ends_with(e_host)
    } else {
        host == e_host
            || host
                .strip_suffix(e_host)
                .is_some_and(|rest| rest.ends_with('.'))
    };
    host_ok
        && e_path.is_none_or(|p| {
            let (path, p) = (canon(path), canon(p));
            path.strip_prefix(b"/")
                .and_then(|rest| rest.strip_prefix(p.as_slice()))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
        })
}

/// A path to compare on: every `%XX` escape decoded except `%2f` (so segment
/// boundaries hold), ASCII lowercased. A site writes `C%2B%2B` or `Special%3A`
/// where an entry may hold `c++` or `special:`, and the other way round.
fn canon(path: &str) -> Vec<u8> {
    let b = path.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let decoded = (b[i] == b'%' && i + 2 < b.len())
            .then(|| Some(hex(b[i + 1])? * 16 + hex(b[i + 2])?))
            .flatten()
            .filter(|&v| v != u32::from(b'/'));
        match decoded {
            Some(v) => {
                out.push(v as u8);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    out.make_ascii_lowercase();
    out
}

/// Does exclude entry `exclude` take every row include entry `include` could
/// return? Then the include can never match. Including a site and excluding a
/// subdomain or a path of it is a carve-out, not an overlap.
pub fn covers(exclude: &str, include: &str) -> bool {
    let (host, path) = match include.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (include, String::new()),
    };
    entry_matches(host, &path, exclude)
}

/// Does a result URL pass the lists? An unparseable URL fails any non-empty
/// filter: there is no host to vouch for it.
pub fn matches(url: &str, include: &[String], exclude: &[String]) -> bool {
    if include.is_empty() && exclude.is_empty() {
        return true;
    }
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let host = host.strip_suffix('.').unwrap_or(&host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    if host.is_empty() {
        return false;
    }
    let path = url.path().to_ascii_lowercase();
    if !include.is_empty() && !include.iter().any(|d| entry_matches(host, &path, d)) {
        return false;
    }
    !exclude.iter().any(|d| entry_matches(host, &path, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn normalizes_urls_and_hosts() {
        assert_eq!(
            normalize_domain("Example.com").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            normalize_domain("https://www.Docs.rs:443/tokio?x=1").as_deref(),
            Some("docs.rs/tokio")
        );
        assert_eq!(
            normalize_domain("https://www.example.com:443/").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            normalize_domain("blog.example.co.uk.").as_deref(),
            Some("blog.example.co.uk")
        );
        assert_eq!(
            normalize_domain("www.www.example.com").as_deref(),
            Some("example.com")
        );
        for bad in [
            "not a url://example.com",
            "*.*.example.com",
            "ex*ample.com",
            "localhost",
            "gov",
            "*.gov",
            ".123",
            ".gov/x",
            "..gov",
            "127.0.0.1",
            "exa mple.com",
            "",
            "-a.com",
            "a..com",
        ] {
            assert_eq!(normalize_domain(bad), None, "{bad}");
        }
        assert_eq!(normalize_domain(&"a".repeat(2049)), None);
        // Accepted raw, but percent-encoding would grow it past the cap.
        assert_eq!(
            normalize_domain(&format!("example.com/{}", "a b".repeat(500))),
            None
        );
    }

    #[test]
    fn normalizes_paths_wildcards_and_suffixes() {
        for (raw, want) in [
            ("linkedin.com/in", "linkedin.com/in"),
            ("https://www.LinkedIn.com/in/", "linkedin.com/in"),
            ("example.com/a//", "example.com/a"),
            ("example.com:8080/a", "example.com/a"),
            ("example.com/a/../b", "example.com/b"),
            ("example.com/a b", "example.com/a%20b"),
            ("example.com/caf\u{e9}", "example.com/caf%c3%a9"),
            ("example.com/CAF%C3%A9", "example.com/caf%c3%a9"),
            (
                "en.wikipedia.org/wiki/Special:Search",
                "en.wikipedia.org/wiki/special:search",
            ),
            (
                "en.wikipedia.org/wiki/Rust_(lang)",
                "en.wikipedia.org/wiki/rust_(lang)",
            ),
            ("example.com/a/..", "example.com"),
            ("*.github.io", "github.io"),
            (".gov", ".gov"),
            ("https://.GOV.", ".gov"),
            (".co.uk", ".co.uk"),
        ] {
            let got = normalize_domain(raw);
            assert_eq!(got.as_deref(), Some(want), "{raw}");
            // crw-saas normalizes first, the engine again: the form must hold.
            assert_eq!(normalize_domain(want).as_deref(), Some(want), "{want}");
        }
    }

    #[test]
    fn covers_only_what_it_fully_takes() {
        assert!(covers("example.com", "example.com"));
        assert!(covers("example.com", "blog.example.com/x"));
        assert!(covers(".gov", "a.gov"));
        assert!(covers(".gov", ".gov"));
        assert!(covers("linkedin.com/in", "linkedin.com/in/x"));
        // Carve-outs: the include still has rows the exclude leaves alone.
        assert!(!covers("a.gov", ".gov"));
        assert!(!covers(".example.com", "example.com"));
        assert!(!covers("example.com/jobs", "example.com"));
        assert!(!covers("linkedin.com/in", "linkedin.com/insights"));
    }

    #[test]
    fn builds_operators() {
        assert_eq!(operators(&[], &[]), "");
        assert_eq!(operators(&v(&["docs.rs"]), &[]), " site:docs.rs");
        assert_eq!(
            operators(&v(&["a.com", "b.org"]), &v(&["c.net"])),
            " (site:a.com OR site:b.org) -site:c.net"
        );
        assert_eq!(
            operators(
                &v(&["linkedin.com/in", ".gov"]),
                &v(&["en.wikipedia.org/wiki/a_(b)"])
            ),
            " (site:linkedin.com/in OR site:.gov)"
        );
        assert_eq!(
            operators(&v(&["example.com/a%20b"]), &v(&["example.com/jobs"])),
            " site:example.com -site:example.com/jobs/"
        );
    }

    #[test]
    fn matches_paths_and_suffixes() {
        let inc = v(&["linkedin.com/in"]);
        assert!(matches("https://www.linkedin.com/in/someone", &inc, &[]));
        assert!(matches("https://de.linkedin.com/in/someone", &inc, &[]));
        assert!(matches("https://linkedin.com/in", &inc, &[]));
        assert!(matches("https://linkedin.com/IN/x?y=1#z", &inc, &[]));
        assert!(!matches("https://www.linkedin.com/jobs/view/1", &inc, &[]));
        assert!(!matches("https://www.linkedin.com/insights", &inc, &[]));
        assert!(!matches("https://evil.io/in/x", &inc, &[]));
        let cafe = v(&[normalize_domain("example.com/caf\u{e9}").unwrap().as_str()]);
        assert!(matches("https://example.com/caf%C3%A9/menu", &cafe, &[]));
        // Escaped on one side, plain on the other: the same path.
        let cpp = v(&[normalize_domain("en.wikipedia.org/wiki/C++")
            .unwrap()
            .as_str()]);
        assert!(matches("https://en.wikipedia.org/wiki/C%2B%2B", &cpp, &[]));
        let special = v(&["en.wikipedia.org/wiki/special%3asearch"]);
        assert!(matches(
            "https://en.wikipedia.org/wiki/Special:Search",
            &special,
            &[]
        ));
        // An escaped slash is not a segment boundary.
        let a = v(&["example.com/a"]);
        assert!(!matches(
            "https://example.com/a%2Fb",
            &v(&["example.com/a/b"]),
            &[]
        ));
        assert!(matches("https://example.com/a/b", &a, &[]));
        let gov = v(&[".gov"]);
        assert!(matches("https://www.cdc.gov/flu", &gov, &[]));
        assert!(!matches("https://gov.uk/x", &gov, &[]));
        assert!(!matches("https://notgov/x", &gov, &[]));
        // Include a site, drop one section of it.
        let inc = v(&["example.com"]);
        let exc = v(&["example.com/jobs"]);
        assert!(!matches("https://example.com/jobs/1", &inc, &exc));
        assert!(matches("https://example.com/blog/1", &inc, &exc));
    }

    #[test]
    fn matches_hosts_and_subdomains_only() {
        let inc = v(&["example.com"]);
        assert!(matches("https://example.com/a", &inc, &[]));
        assert!(matches("https://www.example.com/a", &inc, &[]));
        assert!(matches("https://blog.example.com/a", &inc, &[]));
        assert!(!matches("https://notexample.com/a", &inc, &[]));
        assert!(!matches("https://example.com.evil.io/", &inc, &[]));
        assert!(!matches("not a url", &inc, &[]));
        // Carve-out: include the site, exclude one subdomain.
        let exc = v(&["blog.example.com"]);
        assert!(!matches("https://blog.example.com/a", &inc, &exc));
        assert!(matches("https://shop.example.com/a", &inc, &exc));
        assert!(matches("anything", &[], &[]));
    }
}
