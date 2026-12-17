//! The `network` scrape format: background responses whose URL matches one of
//! the caller's `networkUrls` patterns, returned next to the page.
//!
//! Patterns are whole-URL globs where `*` matches any run of characters
//! (including `/`) and everything else is literal. Scheme and host are
//! lowercased at validation because Chrome reports them lowercase.

use serde::{Deserialize, Serialize};

/// Most patterns per request.
pub const MAX_PATTERNS: usize = 10;
/// Longest pattern accepted.
pub const MAX_PATTERN_LEN: usize = 2048;
/// Longest response URL tested against the patterns.
pub const MAX_URL_LEN: usize = 8 * 1024;
/// Most matched responses returned per page.
pub const MAX_RESPONSES: usize = 20;
/// Largest single body returned (base64 counted at its encoded size).
pub const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Largest total of returned bodies per page.
pub const MAX_TOTAL_BYTES: usize = 5 * 1024 * 1024;

/// The 400 for a surface other than `/v1/scrape` that was asked for `network`.
pub const SCRAPE_ONLY_ERROR: &str =
    "the network format is available on /v1/scrape only (not crawl, batch or search)";

/// How `NetworkResponse::body` is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkEncoding {
    Utf8,
    Base64,
}

/// One captured response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkResponse {
    pub url: String,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub body: String,
    pub encoding: NetworkEncoding,
}

/// Validate `networkUrls` and return them normalized (scheme and host
/// lowercased). The error text is the 400 message.
pub fn validate_patterns(patterns: &[String]) -> Result<Vec<String>, String> {
    if patterns.is_empty() || patterns.len() > MAX_PATTERNS {
        return Err(format!(
            "networkUrls must hold 1 to {MAX_PATTERNS} URL patterns when formats includes \"network\""
        ));
    }
    patterns.iter().map(|p| normalize_pattern(p)).collect()
}

fn normalize_pattern(pattern: &str) -> Result<String, String> {
    if pattern.chars().count() > MAX_PATTERN_LEN {
        return Err(format!(
            "networkUrls pattern longer than {MAX_PATTERN_LEN} characters"
        ));
    }
    if pattern.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "networkUrls pattern '{pattern}' contains whitespace or control characters"
        ));
    }
    let (scheme, host, tail) = split_url(pattern).ok_or_else(|| bad_scheme(pattern))?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "*") {
        return Err(bad_scheme(pattern));
    }
    if host.is_empty() {
        return Err(format!("networkUrls pattern '{pattern}' has no host"));
    }
    // Written the way the browser reports a URL: no default port, and a query
    // right after the host gets its `/`.
    let host = host.to_ascii_lowercase();
    let host = match scheme.as_str() {
        "https" => host.strip_suffix(":443").unwrap_or(&host),
        "http" => host.strip_suffix(":80").unwrap_or(&host),
        _ => &host,
    };
    let slash = if tail.starts_with('?') { "/" } else { "" };
    Ok(format!("{scheme}://{host}{slash}{tail}"))
}

fn bad_scheme(pattern: &str) -> String {
    format!("networkUrls pattern '{pattern}' must start with http://, https:// or *://")
}

/// Whether `url` matches any normalized pattern.
pub fn matches_any(url: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| matches_one(p, url))
}

/// Scheme, host and the rest are matched apart, so a `*` can never carry a
/// match from one part into the next (`*://api.x.com/*` must not match a URL
/// that only mentions api.x.com in its query).
fn matches_one(pattern: &str, url: &str) -> bool {
    // ponytail: the glob is O(pattern x url); a page-made URL past 8 KB is not
    // matched rather than letting it eat the deadline.
    if url.len() > MAX_URL_LEN {
        return false;
    }
    let (Some((ps, ph, pt)), Some((us, uh, ut))) = (split_url(pattern), split_url(url)) else {
        return false;
    };
    let scheme_ok = if ps == "*" {
        us.eq_ignore_ascii_case("http") || us.eq_ignore_ascii_case("https")
    } else {
        ps.eq_ignore_ascii_case(us)
    };
    // A pattern with no path (`https://*`, `https://api.x.com`) means the
    // whole host: Chrome always reports at least `/`.
    let pt = if pt.is_empty() { "*" } else { pt };
    scheme_ok
        && glob_match(ph.as_bytes(), uh.to_ascii_lowercase().as_bytes())
        && glob_match(pt.as_bytes(), ut.as_bytes())
}

/// `scheme://host rest`, the host running to the first `/`, `?` or `#`.
fn split_url(s: &str) -> Option<(&str, &str, &str)> {
    let (scheme, rest) = s.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, tail) = rest.split_at(end);
    Some((scheme, host, tail))
}

/// Whole-string glob where `*` matches any run of bytes. Iterative with one
/// backtrack point, so a pattern of many `*` stays linear in practice and can
/// never recurse.
fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pats(p: &[&str]) -> Vec<String> {
        validate_patterns(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn glob_matches_whole_url_with_star_spanning_slashes() {
        let p = pats(&["*://API.Example.com/v1/*"]);
        assert_eq!(p, ["*://api.example.com/v1/*"]);
        assert!(matches_any("https://api.example.com/v1/items?page=2", &p));
        assert!(matches_any("http://api.example.com/v1/a/b/c", &p));
        assert!(!matches_any("https://api.example.com/v2/items", &p));
        assert!(!matches_any(
            "https://evil.com/?u=https://api.example.com/v1/x",
            &p
        ));
        let exact = pats(&["https://x.com/data.json"]);
        assert!(matches_any("https://x.com/data.json", &exact));
        assert!(
            !matches_any("https://x.com/data.json?v=1", &exact),
            "whole-URL match"
        );
        let sub = pats(&["https://*.example.com/*"]);
        assert!(matches_any("https://cdn.example.com/a.json", &sub));
        assert!(!matches_any("https://example.org/a.json", &sub));
        // Default port and a bare query are written as the browser reports them.
        assert_eq!(
            pats(&[
                "https://a.com:443/x",
                "http://a.com:80/x",
                "https://api.x.com?q=*"
            ]),
            [
                "https://a.com/x",
                "http://a.com/x",
                "https://api.x.com/?q=*"
            ]
        );
        assert!(matches_any(
            "https://api.x.com/?q=1",
            &pats(&["https://api.x.com?q=*"])
        ));
        assert!(!matches_any(
            &format!("https://api.x.com/{}", "a".repeat(MAX_URL_LEN)),
            &pats(&["https://*"])
        ));
        // No path means the whole host.
        for all in [pats(&["https://*"]), pats(&["*://*"])] {
            assert!(matches_any("https://a.b/c?d", &all));
        }
        let host = pats(&["https://api.x.com"]);
        assert!(matches_any("https://api.x.com/", &host));
        assert!(matches_any("https://api.x.com/v1/q", &host));
        assert!(!matches_any("https://api.x.com.evil.io/", &host));
        // A host `*` stays inside the host.
        assert!(!matches_any("https://evil.com/?.example.com/a", &sub));
        assert!(!matches_any("ftp://api.example.com/v1/x", &p));
    }

    #[test]
    fn many_stars_do_not_blow_up() {
        let p = pats(&[&format!("https://{}x", "*".repeat(500))]);
        let url = format!("https://{}", "a".repeat(2000));
        assert!(!matches_any(&url, &p));
    }

    #[test]
    fn validation_rejects_bad_input() {
        let v =
            |p: &[&str]| validate_patterns(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(v(&[]).is_err());
        assert!(v(&["https://a.com/*"; 11]).is_err());
        assert!(v(&["ftp://a.com/*"]).is_err());
        assert!(v(&["a.com/*"]).is_err());
        assert!(v(&["https:///x"]).is_err());
        assert!(v(&["https://a.com/ x"]).is_err());
        assert!(v(&["https://a.com/\u{7}"]).is_err());
        assert!(v(&[&format!("https://a.com/{}", "x".repeat(MAX_PATTERN_LEN))]).is_err());
        assert!(v(&["https://a.com/*"; 10]).is_ok());
    }

    #[test]
    fn response_serializes_camel_case_with_lowercase_encoding() {
        let r = NetworkResponse {
            url: "https://a.com/x".into(),
            status: 404,
            content_type: Some("application/json".into()),
            body: "{}".into(),
            encoding: NetworkEncoding::Utf8,
        };
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::json!({"url":"https://a.com/x","status":404,"contentType":"application/json","body":"{}","encoding":"utf8"})
        );
    }
}
