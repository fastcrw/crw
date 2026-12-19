//! robots.txt rules (RFC 9309): the parser and the matcher, without any I/O.
//!
//! Shared by the crawler (`crw_crawl::robots`, which fetches the file) and the
//! signed `webBotAuth` scrape path in the renderer, so both read a robots.txt
//! the same way.

/// A single robots.txt rule (Allow or Disallow), its pattern normalized.
#[derive(Debug, Clone)]
struct Rule {
    pattern: String,
    allow: bool,
}

/// The product token we match `User-agent:` lines against.
pub const ROBOTS_PRODUCT_TOKEN: &str = "crw";
/// The most of a robots.txt we read. RFC 9309 section 2.5 asks crawlers to
/// parse at least 500 KiB.
pub const MAX_ROBOTS_BYTES: usize = 500 * 1024;

/// Simple robots.txt parser with wildcard and Allow support.
#[derive(Debug, Clone, Default)]
pub struct RobotsTxt {
    rules: Vec<Rule>,
    pub sitemaps: Vec<String>,
}

impl RobotsTxt {
    /// Parse a body read under [`MAX_ROBOTS_BYTES`]. When the read was cut at
    /// the cap, the half-read final line is dropped rather than the last rule
    /// of a file that landed on the cap.
    pub fn from_capped_body(mut bytes: Vec<u8>, truncated: bool) -> Self {
        if truncated {
            let end = bytes
                .iter()
                .rposition(|byte| matches!(byte, b'\n' | b'\r'))
                .map_or(0, |index| index + 1);
            bytes.truncate(end);
        }
        Self::parse(&String::from_utf8_lossy(&bytes))
    }

    /// Parse into the rules that bind us.
    ///
    /// Per RFC 9309 §2.2.1 a run of consecutive `User-agent:` lines heads ONE
    /// group and the group applies if ANY of them matches, so the agents are
    /// accumulated over the run rather than read off its last line. Per §2.2.1
    /// a group naming our product token exactly also SUPPRESSES the `*` group,
    /// which is why the two are collected separately and chosen between at the
    /// end rather than merged as they are read.
    pub fn parse(text: &str) -> Self {
        // RFC 9309 section 2.2: a leading UTF-8 byte order mark is ignored.
        // Left in, it hides the first `User-agent` line.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut exact: Vec<Rule> = Vec::new();
        let mut wildcard: Vec<Rule> = Vec::new();
        let mut sitemaps = Vec::new();
        // Which bucket the group currently being read writes into, and whether
        // any exact group has been seen at all. An exact group with no rules
        // still suppresses `*`, so this cannot be inferred from `exact`.
        let (mut group_exact, mut group_wildcard, mut saw_exact) = (false, false, false);
        let mut in_agent_run = false;

        // RFC 9309 section 2.2: a line ends in CR, LF or CRLF. `str::lines`
        // misses a lone CR, which would read a CR-only file as one line.
        for line in text.split(['\r', '\n']) {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Some(agent) = directive_value(line, "user-agent") {
                if !in_agent_run {
                    (group_exact, group_wildcard) = (false, false);
                    in_agent_run = true;
                }
                if agent.eq_ignore_ascii_case(ROBOTS_PRODUCT_TOKEN) {
                    (group_exact, saw_exact) = (true, true);
                } else if agent == "*" {
                    group_wildcard = true;
                }
                continue;
            }

            // `Sitemap:` is a non-group record (RFC 9309 §2.2.3) and may sit
            // anywhere, including inside a run of agent lines, so it must not
            // close the run.
            if let Some(url) = directive_value(line, "sitemap") {
                if !url.is_empty() {
                    sitemaps.push(url.to_string());
                }
                continue;
            }

            let rule = if let Some(pattern) = directive_value(line, "disallow") {
                Rule {
                    pattern: normalize_percent_encoding(pattern),
                    allow: false,
                }
            } else if let Some(pattern) = directive_value(line, "allow") {
                Rule {
                    pattern: normalize_percent_encoding(pattern),
                    allow: true,
                }
            } else {
                // An unknown record (`Crawl-delay`, `X-Custom`) is ignored and
                // does not split the agent lines around it into two groups.
                continue;
            };
            // A rule closes the agent run.
            in_agent_run = false;
            if rule.pattern.is_empty() {
                continue;
            }
            // A group naming us exactly wins outright, so a group that matches
            // both writes only to `exact`.
            if group_exact {
                exact.push(rule);
            } else if group_wildcard {
                wildcard.push(rule);
            }
        }

        Self {
            rules: if saw_exact { exact } else { wildcard },
            sitemaps,
        }
    }

    /// Check if a path is allowed using specificity-based matching.
    /// Per RFC 9309: the most specific (longest) pattern wins.
    /// Wildcard `*` and anchor `$` characters are excluded from length calculation.
    /// If equal effective length, Allow wins over Disallow.
    ///
    /// The path and every pattern are compared after the same percent-encoding
    /// normalization (RFC 9309 §2.2.2), so `/%70rivate` is `/private`.
    pub fn is_allowed(&self, path: &str) -> bool {
        let path = normalize_percent_encoding(path);
        let mut best_match: Option<&Rule> = None;
        let mut best_len: usize = 0;

        for rule in &self.rules {
            if matches_pattern(&path, &rule.pattern) {
                let len = effective_pattern_len(&rule.pattern);
                if len > best_len || (len == best_len && rule.allow) {
                    best_len = len;
                    best_match = Some(rule);
                }
            }
        }

        match best_match {
            Some(rule) => rule.allow,
            None => true, // No matching rule means allowed
        }
    }

    /// Check whether a URL may be fetched, matching on **path *and* query**.
    ///
    /// Prefer this over calling [`Self::is_allowed`] with `url.path()`: robots
    /// patterns routinely key on the query string, and dropping it silently
    /// allows everything the site tried to forbid. Hacker News, for example,
    /// disallows `/hide?`, `/vote?` and `/reply?`; matching bare `/hide`
    /// against pattern `/hide?` fails, so `/hide?id=1&goto=news` would be
    /// fetched despite being explicitly forbidden.
    pub fn is_url_allowed(&self, url: &url::Url) -> bool {
        let path_and_query = match url.query() {
            Some(q) => format!("{}?{}", url.path(), q),
            None => url.path().to_string(),
        };
        self.is_allowed(&path_and_query)
    }
}

/// Effective pattern length for specificity calculation.
/// Excludes wildcard `*` and a trailing end-anchor `$` per RFC 9309.
fn effective_pattern_len(pattern: &str) -> usize {
    // Only a trailing `$` is an anchor; one elsewhere is a literal character.
    let body = pattern.strip_suffix('$').unwrap_or(pattern);
    body.chars().filter(|&c| c != '*').count()
}

/// RFC 9309 §2.2.2 normalization, applied to rules and paths alike: an escape
/// of an unreserved character (RFC 3986 §2.3) is decoded, every other escape
/// has its hex uppercased, and a raw non-ASCII byte is percent-encoded. A
/// reserved character stays encoded, so `/a%2Fb` never matches `/a/b`.
fn normalize_percent_encoding(input: &str) -> String {
    fn hex_value(b: u8) -> u8 {
        match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            _ => b - b'A' + 10,
        }
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let decoded = hex_value(bytes[i + 1]) * 16 + hex_value(bytes[i + 2]);
            if decoded.is_ascii_alphanumeric() || matches!(decoded, b'-' | b'.' | b'_' | b'~') {
                out.push(decoded as char);
            } else {
                out.push('%');
                out.push(bytes[i + 1].to_ascii_uppercase() as char);
                out.push(bytes[i + 2].to_ascii_uppercase() as char);
            }
            i += 3;
        } else if b >= 0x80 {
            out.push_str(&format!("%{b:02X}"));
            i += 1;
        } else {
            out.push(b as char);
            i += 1;
        }
    }
    out
}

/// Glob matching for robots.txt patterns: `*` is any sequence of characters,
/// a trailing `$` anchors the end, otherwise the pattern is a prefix.
///
/// Linear in the path: the pattern is split on `*`, the first piece must be
/// a prefix, each middle piece is taken at its leftmost match (leftmost
/// leaves the most room for the rest, so it never loses a match), and the
/// last piece must end the path when anchored or appear in what is left
/// otherwise. So `/*.pdf$` matches `/a.pdf/b.pdf`.
fn matches_pattern(path: &str, pattern: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or_default();
    let Some(mut rest) = path.strip_prefix(first) else {
        return false;
    };
    let Some(last) = pieces.next_back() else {
        // No `*`: a prefix, or the whole path when anchored.
        return !anchored || rest.is_empty();
    };
    for piece in pieces {
        match rest.find(piece) {
            Some(at) => rest = &rest[at + piece.len()..],
            None => return false,
        }
    }
    if anchored {
        rest.ends_with(last)
    } else {
        rest.contains(last)
    }
}

/// The value of a `key: value` line, key matched ASCII case-insensitively.
/// Whitespace may sit between the key and the colon (`Disallow : /x`), which
/// RFC 9309 §2.2's grammar allows.
fn directive_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let head = line.get(..key.len())?;
    if !head.eq_ignore_ascii_case(key) {
        return None;
    }
    let value = line[key.len()..]
        .trim_start_matches([' ', '\t'])
        .strip_prefix(':')?
        .trim();
    // Strip inline comments (e.g. "Disallow: /admin # admin panel")
    let value = value.split('#').next().unwrap_or(value).trim();
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_group_suppresses_wildcard_rules() {
        let robots = RobotsTxt::parse(
            "User-agent: *\nAllow: /private\nUser-agent: crw\nDisallow: /private\n",
        );
        assert!(!robots.is_allowed("/private"));

        let robots =
            RobotsTxt::parse("User-agent: *\nDisallow: /public\nUser-agent: CRW\nAllow: /public\n");
        assert!(robots.is_allowed("/public"));
    }

    #[test]
    fn multiple_exact_groups_are_combined() {
        let robots =
            RobotsTxt::parse("User-agent: crw\nDisallow: /one\nUser-agent: CRW\nDisallow: /two\n");
        assert!(!robots.is_allowed("/one"));
        assert!(!robots.is_allowed("/two"));
    }

    #[test]
    fn substring_agent_does_not_match_crw() {
        let robots =
            RobotsTxt::parse("User-agent: *\nAllow: /\nUser-agent: notcrwbot\nDisallow: /\n");
        assert!(robots.is_allowed("/page"));
    }

    #[test]
    fn empty_exact_group_still_suppresses_wildcard_rules() {
        let robots = RobotsTxt::parse(
            "User-agent: *\nDisallow: /private\nUser-agent: crw\nSitemap: https://e.test/map.xml\n",
        );
        assert!(robots.is_allowed("/private"));
    }

    #[test]
    fn directives_before_the_first_group_are_ignored() {
        let robots = RobotsTxt::parse("Disallow: /\nUser-agent: *\nAllow: /\n");
        assert!(robots.is_allowed("/page"));
    }

    /// RFC 9309 §2.2.1: a run of consecutive `User-agent:` lines heads one
    /// group, and the group applies if ANY of them matches. Reading only the
    /// last line dropped this site-wide `Disallow`, the fail-open direction.
    #[test]
    fn consecutive_user_agent_lines_form_one_group() {
        let r = RobotsTxt::parse("User-agent: *\nUser-agent: BadBot\nDisallow: /\n");
        assert!(!r.is_allowed("/anything"), "the `*` group was discarded");
    }

    /// The same shape with our own name last must also apply.
    #[test]
    fn consecutive_user_agent_lines_match_on_any_member() {
        let r = RobotsTxt::parse("User-agent: SomeBot\nUser-agent: crw\nDisallow: /private\n");
        assert!(!r.is_allowed("/private/x"));
        assert!(r.is_allowed("/public"));
    }

    /// A rule line closes the run, so the next `User-agent:` starts a fresh
    /// group and must NOT inherit the previous group's match.
    #[test]
    fn a_rule_line_closes_the_agent_run() {
        let r = RobotsTxt::parse(
            "User-agent: *\nDisallow: /everyone\nUser-agent: OtherBot\nDisallow: /theirs\n",
        );
        assert!(!r.is_allowed("/everyone"), "our own group still applies");
        assert!(
            r.is_allowed("/theirs"),
            "a group naming only OtherBot must not bind us"
        );
    }

    /// `Sitemap:` is a non-group record and may appear anywhere, including
    /// between agent lines, so it must not close the run.
    #[test]
    fn a_sitemap_line_does_not_close_the_agent_run() {
        let r = RobotsTxt::parse(
            "User-agent: *\nSitemap: https://e.test/sitemap.xml\nUser-agent: BadBot\nDisallow: /\n",
        );
        assert_eq!(r.sitemaps, vec!["https://e.test/sitemap.xml".to_string()]);
        assert!(!r.is_allowed("/anything"));
    }

    #[test]
    fn directive_parsing_does_not_panic_on_length_changing_unicode() {
        for line in [
            "İser-agent: *",
            "\u{212A}isallow: /x",
            "Ｕser-agent: *",
            "é",
            "",
            ":",
            "user-agent",
        ] {
            let _ = directive_value(line, "user-agent");
            let _ = directive_value(line, "disallow");
            let _ = directive_value(line, "sitemap");
        }
        let r =
            RobotsTxt::parse("İser-agent: *\n\u{212A}isallow: /x\nUser-agent: *\nDisallow: /y\n");
        assert!(!r.is_allowed("/y"));
    }

    /// Directive prefixes stay case-insensitive after the rewrite.
    #[test]
    fn directive_prefixes_remain_case_insensitive() {
        let r =
            RobotsTxt::parse("USER-AGENT: *\nDISALLOW: /admin\nSITEMAP: https://e.test/s.xml\n");
        assert!(!r.is_allowed("/admin/x"));
        assert_eq!(r.sitemaps, vec!["https://e.test/s.xml".to_string()]);
    }

    /// RFC 9309 §2.2's grammar allows whitespace before the colon.
    #[test]
    fn whitespace_before_the_colon_is_accepted() {
        let r = RobotsTxt::parse("User-agent : *\nDisallow : /private\nAllow\t: /private/ok\n");
        assert!(!r.is_allowed("/private"));
        assert!(r.is_allowed("/private/ok"));
        // A longer key that merely starts with a directive name is not it.
        let r = RobotsTxt::parse("User-agent: *\nDisallowed: /x\nAllowance: /y\n");
        assert!(r.is_allowed("/x"));
    }

    #[test]
    fn parses_robots_txt() {
        let text = r#"
User-agent: *
Disallow: /admin/
Disallow: /private/

Sitemap: https://example.com/sitemap.xml
"#;
        let robots = RobotsTxt::parse(text);
        assert!(!robots.is_allowed("/admin/page"));
        assert!(robots.is_allowed("/public/page"));
        assert_eq!(robots.sitemaps, vec!["https://example.com/sitemap.xml"]);
    }

    #[test]
    fn handles_edge_cases() {
        let text = "User-agent:\nDisallow:\nSitemap:\n";
        let robots = RobotsTxt::parse(text);
        assert!(robots.is_allowed("/anything"));
        assert!(robots.sitemaps.is_empty());
    }

    #[test]
    fn wildcard_pattern_matching() {
        let text = "User-agent: *\nDisallow: /*.pdf\n";
        let robots = RobotsTxt::parse(text);
        assert!(!robots.is_allowed("/document.pdf"));
        assert!(!robots.is_allowed("/path/to/file.pdf"));
        assert!(robots.is_allowed("/document.html"));
    }

    #[test]
    fn dollar_end_anchor() {
        let text = "User-agent: *\nDisallow: /*.pdf$\n";
        let robots = RobotsTxt::parse(text);
        assert!(!robots.is_allowed("/document.pdf"));
        assert!(robots.is_allowed("/document.pdf?query=1"));
    }

    #[test]
    fn a_dollar_inside_a_rule_counts_toward_its_length() {
        let robots = RobotsTxt::parse("User-agent: *\nDisallow: /a$b\nAllow: /a*b\n");
        assert!(!robots.is_allowed("/a$b"));
        assert!(robots.is_allowed("/axb"));
    }

    #[test]
    fn an_unknown_record_does_not_split_an_agent_run() {
        for extra in [
            "X-Custom: foo",
            "Crawl-delay: 5",
            "Sitemap: https://a.test/s.xml",
        ] {
            let text = format!("User-agent: crw\n{extra}\nUser-agent: other\nDisallow: /private\n");
            let robots = RobotsTxt::parse(&text);
            assert!(!robots.is_allowed("/private"), "{extra}");
            assert!(robots.is_allowed("/public"), "{extra}");
        }
    }

    #[test]
    fn a_leading_byte_order_mark_is_ignored() {
        let robots = RobotsTxt::parse("\u{feff}User-agent: *\nDisallow: /\n");
        assert!(!robots.is_allowed("/anything"));
        let capped = RobotsTxt::from_capped_body(
            b"\xEF\xBB\xBFUser-agent: *\nDisallow: /\n".to_vec(),
            false,
        );
        assert!(!capped.is_allowed("/anything"));
    }

    /// A plain reference glob: `*` is any run, a trailing `$` anchors the end,
    /// otherwise a prefix. Dynamic programming over (pattern, path) prefixes.
    fn reference_glob(path: &str, pattern: &str) -> bool {
        let (pattern, anchored) = match pattern.strip_suffix('$') {
            Some(p) => (p, true),
            None => (pattern, false),
        };
        let (p, s) = (pattern.as_bytes(), path.as_bytes());
        // m[i][j]: p[..i] matches s[..j] exactly.
        let mut m = vec![vec![false; s.len() + 1]; p.len() + 1];
        m[0][0] = true;
        for i in 1..=p.len() {
            for j in 0..=s.len() {
                m[i][j] = if p[i - 1] == b'*' {
                    m[i - 1][j] || (j > 0 && m[i][j - 1])
                } else {
                    j > 0 && m[i - 1][j - 1] && p[i - 1] == s[j - 1]
                };
            }
        }
        if anchored {
            m[p.len()][s.len()]
        } else {
            m[p.len()].iter().any(|&hit| hit)
        }
    }

    /// The linear matcher agrees with the reference on seeded random cases
    /// drawn from a tiny alphabet, so stars, repeats and anchors collide often.
    #[test]
    fn the_matcher_agrees_with_a_reference_glob() {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let alphabet = b"ab/.*";
        for case in 0..5000 {
            let pattern_len = next(7) as usize;
            let mut pattern: String = (0..pattern_len)
                .map(|_| alphabet[next(5) as usize] as char)
                .collect();
            if next(3) == 0 {
                pattern.push('$');
            }
            let path: String = (0..next(9))
                .map(|_| alphabet[next(4) as usize] as char)
                .collect();
            assert_eq!(
                matches_pattern(&path, &pattern),
                reference_glob(&path, &pattern),
                "case {case}: pattern {pattern:?} path {path:?}"
            );
        }
    }

    #[test]
    fn a_cr_only_file_parses_line_by_line() {
        let robots = RobotsTxt::parse("User-agent: *\rDisallow: /private\rAllow: /private/ok\r");
        assert!(!robots.is_allowed("/private/x"));
        assert!(robots.is_allowed("/private/ok"));
        assert!(robots.is_allowed("/public"));
        let crlf = RobotsTxt::parse("User-agent: *\r\nDisallow: /private\r\n");
        assert!(!crlf.is_allowed("/private"));
        // A capped CR-only body loses only its half-read last line.
        let capped = RobotsTxt::from_capped_body(
            b"User-agent: *\rDisallow: /a\rDisallow: /b".to_vec(),
            true,
        );
        assert!(!capped.is_allowed("/a"));
        assert!(capped.is_allowed("/b"));
    }

    /// 500 rules of about 1000 bytes against a 2000-byte path, built so a
    /// backtracking matcher re-reads the long literal after `*` at every
    /// position of the path. Linear matching keeps the check under the bound.
    #[test]
    fn matching_stays_linear_on_hostile_rules() {
        let rule = format!("/*{}b", "a".repeat(998));
        let file = format!(
            "User-agent: *\n{}",
            format!("Disallow: {rule}\n").repeat(500)
        );
        let robots = RobotsTxt::parse(&file);
        let path = format!("/{}", "a".repeat(2000));
        let started = std::time::Instant::now();
        assert!(robots.is_allowed(&path));
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_millis(50), "{took:?}");
    }

    /// The anchored wildcard must find the LAST `.pdf`, not the first one the
    /// scan meets. A greedy first-match left `/a.pdf/b.pdf` allowed.
    #[test]
    fn anchored_wildcard_backtracks_past_an_earlier_match() {
        let robots = RobotsTxt::parse("User-agent: *\nDisallow: /*.pdf$\n");
        assert!(!robots.is_allowed("/a.pdf/b.pdf"));
        assert!(robots.is_allowed("/a.pdf/b.html"));
        let robots = RobotsTxt::parse("User-agent: *\nDisallow: /*/x*/y$\n");
        assert!(!robots.is_allowed("/a/x1/b/x2/y"));
        assert!(robots.is_allowed("/a/x1/b/x2/y/z"));
    }

    #[test]
    fn allow_overrides_disallow() {
        let text = r#"
User-agent: *
Disallow: /private/
Allow: /private/public-page
"#;
        let robots = RobotsTxt::parse(text);
        assert!(!robots.is_allowed("/private/secret"));
        assert!(robots.is_allowed("/private/public-page"));
    }

    #[test]
    fn specificity_longer_pattern_wins() {
        let text = r#"
User-agent: *
Disallow: /
Allow: /public/
"#;
        let robots = RobotsTxt::parse(text);
        assert!(!robots.is_allowed("/private"));
        assert!(robots.is_allowed("/public/page"));
    }

    #[test]
    fn equal_length_allow_wins() {
        let text = r#"
User-agent: *
Disallow: /path
Allow: /path
"#;
        let robots = RobotsTxt::parse(text);
        assert!(robots.is_allowed("/path"));
    }

    /// RFC 9309 §2.2.2: an escaped unreserved character is the character, on
    /// either side of the comparison.
    #[test]
    fn percent_encoded_unreserved_characters_match_their_decoded_form() {
        let robots = RobotsTxt::parse("User-agent: *\nDisallow: /private\n");
        assert!(!robots.is_allowed("/%70rivate"));
        assert!(!robots.is_allowed("/%70rivate/x"));
        let robots = RobotsTxt::parse("User-agent: *\nDisallow: /%70rivate\n");
        assert!(!robots.is_allowed("/private"));
    }

    /// A reserved character stays escaped: `%2F` is not a path separator, and
    /// hex case does not matter.
    #[test]
    fn percent_encoded_reserved_characters_stay_distinct() {
        let robots = RobotsTxt::parse("User-agent: *\nDisallow: /a/b\n");
        assert!(robots.is_allowed("/a%2Fb"));
        let robots = RobotsTxt::parse("User-agent: *\nDisallow: /a%2fb\n");
        assert!(!robots.is_allowed("/a%2Fb"));
        assert!(robots.is_allowed("/a/b"));
    }

    /// Normalizing before measuring specificity lets an escaped rule win on
    /// its decoded length, in both directions. `Allow: /%70rivate/public` is
    /// `/private/public`, longer than `/private`, so it now allows that path
    /// where it used to match nothing.
    #[test]
    fn normalization_decides_precedence_in_both_directions() {
        let robots =
            RobotsTxt::parse("User-agent: *\nDisallow: /private\nAllow: /%70rivate/public\n");
        assert!(robots.is_allowed("/private/public"));
        assert!(!robots.is_allowed("/private/other"));

        let robots =
            RobotsTxt::parse("User-agent: *\nAllow: /private\nDisallow: /%70rivate/secret\n");
        assert!(!robots.is_allowed("/private/secret"));
        assert!(robots.is_allowed("/private/other"));
    }

    #[test]
    fn non_ascii_rules_match_the_encoded_path() {
        let robots = RobotsTxt::parse("User-agent: *\nDisallow: /café\n");
        let url = url::Url::parse("https://e.test/café/menu").unwrap();
        assert!(!robots.is_url_allowed(&url));
    }

    #[test]
    fn a_capped_body_drops_its_half_read_last_line() {
        let body = b"User-agent: *\nDisallow: /a\nDisallow: /b".to_vec();
        let robots = RobotsTxt::from_capped_body(body.clone(), true);
        assert!(!robots.is_allowed("/a"));
        assert!(robots.is_allowed("/b"), "a cut line is not a rule");
        let robots = RobotsTxt::from_capped_body(body, false);
        assert!(!robots.is_allowed("/b"));
    }
}
