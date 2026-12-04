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

/// `https://www.Example.com:443/docs` to `example.com`. `None` when no plain
/// hostname with at least two labels is left, or for a wildcard.
pub fn normalize_domain(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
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
        _ => s.as_str(),
    };
    let s = s.split(['/', '?', '#']).next().unwrap_or("");
    let s = match s.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => s,
    };
    let s = s.strip_suffix('.').unwrap_or(s);
    // Every leading `www.`, so normalizing twice (crw-saas, then here) agrees.
    let mut s = s;
    while let Some(rest) = s.strip_prefix("www.") {
        s = rest;
    }
    let labels: Vec<&str> = s.split('.').collect();
    if s.len() > 253 || labels.len() < 2 || !labels.iter().all(|l| valid_label(l)) {
        return None;
    }
    // The top-level label is never all digits (that would be an IP address).
    if labels.last()?.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(s.to_string())
}

/// ` (site:a OR site:b) -site:c`, or empty when both lists are empty.
pub fn operators(include: &[String], exclude: &[String]) -> String {
    let mut ops = String::new();
    match include {
        [] => {}
        [one] => ops.push_str(&format!(" site:{one}")),
        many => {
            let sites: Vec<String> = many.iter().map(|d| format!("site:{d}")).collect();
            ops.push_str(&format!(" ({})", sites.join(" OR ")));
        }
    }
    for d in exclude {
        ops.push_str(&format!(" -site:{d}"));
    }
    ops
}

/// `host` is `domain` or one of its subdomains.
pub fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// Does a result URL pass the lists? An unparseable URL fails any non-empty
/// filter: there is no host to vouch for it.
pub fn matches(url: &str, include: &[String], exclude: &[String]) -> bool {
    if include.is_empty() && exclude.is_empty() {
        return true;
    }
    let Some(host) = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
    else {
        return false;
    };
    let host = host.strip_suffix('.').unwrap_or(&host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    if host.is_empty() {
        return false;
    }
    if !include.is_empty() && !include.iter().any(|d| host_matches(host, d)) {
        return false;
    }
    !exclude.iter().any(|d| host_matches(host, d))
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
            Some("docs.rs")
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
            "*.example.com",
            "localhost",
            "127.0.0.1",
            "exa mple.com",
            "",
            "-a.com",
            "a..com",
        ] {
            assert_eq!(normalize_domain(bad), None, "{bad}");
        }
    }

    #[test]
    fn builds_operators() {
        assert_eq!(operators(&[], &[]), "");
        assert_eq!(operators(&v(&["docs.rs"]), &[]), " site:docs.rs");
        assert_eq!(
            operators(&v(&["a.com", "b.org"]), &v(&["c.net"])),
            " (site:a.com OR site:b.org) -site:c.net"
        );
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
