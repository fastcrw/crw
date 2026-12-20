//! The `parse` format: fields picked out of a page by a CSS rule map, with no
//! model call.
//!
//! A rule is a selector string (`"h1"` gives the text of the first match,
//! `"a@href"` that attribute) or an object `{selector, type, output}` where
//! `type` is `item` (first match) or `list` (every match) and `output` is
//! `text`, `html`, `@<attribute>` or a nested rule map applied inside each
//! match. [`compile`] validates a rule map; [`apply`] runs it over a parsed
//! page.
//!
//! Every selector passes a token allowlist that keeps the costly constructs
//! out (`:has`, `:is`, `~`, ...) and size caps that keep matching off the
//! stack. Work is bounded by a deadline checked between elements
//! ([`TIME_LIMIT`] per page), and output by [`MAX_OUTPUT_BYTES`] of JSON.

use crw_core::types::OutputFormat;
use cssparser::{ParseError, Parser, Token};
use scraper::selector::Simple;
use scraper::{ElementRef, Html, Selector};
use selectors::matching::{
    MatchingContext, MatchingForInvalidation, MatchingMode, NeedsSelectorFlags, QuirksMode,
    SelectorCaches, matches_selector_list,
};
use selectors::parser::{ParseRelative, SelectorList};
use serde_json::{Map, Value};
use std::time::{Duration, Instant};

/// Nesting levels of rule maps; the top-level map is level 1.
pub const MAX_DEPTH: usize = 5;
/// Rules counted over every level.
pub const MAX_FIELDS: usize = 100;
pub const MAX_KEY_BYTES: usize = 128;
/// Serialized size of the whole `parseRules` value.
pub const MAX_RULES_BYTES: usize = 64 * 1024;
/// Comma-separated alternatives per selector, `:not(...)` lists included.
pub const MAX_ALTERNATIVES: usize = 8;
/// Selector source length. `selectors` matches one compound per stack frame,
/// so these caps keep a selector from exhausting the stack.
pub const MAX_SELECTOR_BYTES: usize = 512;
/// Compounds per selector, over every alternative and `:not(...)`.
pub const MAX_COMPOUNDS: usize = 32;
/// Simple selectors (type, class, id, attribute, pseudo-class) per compound.
pub const MAX_SIMPLE: usize = 32;
/// Attribute names and values inside `[...]`: a case-insensitive `*=` costs
/// the value length times the attribute length.
pub const MAX_ATTR_BYTES: usize = 128;
/// Parse work per page, all rules together.
// ponytail: a deadline, not a work counter. Three review rounds each found
// selector-engine work a counter did not see (class lists, comment siblings,
// attribute scans); a clock sees all of it. The cost is that a page near the
// limit may truncate on a slower machine.
pub const TIME_LIMIT: Duration = Duration::from_millis(1_000);
/// Nodes between deadline checks inside one text walk.
const CHECK_EVERY: usize = 1_024;
pub const MAX_LIST: usize = 1_000;
/// Serialized size of `parsed`.
pub const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
/// Room kept under [`MAX_OUTPUT_BYTES`] for the `null` placeholders written
/// after the output fills up: at most one per rule, 100 rules of a 128-byte
/// key each.
const OUTPUT_HEADROOM: usize = 64 * 1024;

pub const NEEDS_HTML: &str = "parse needs an HTML page";
pub const TIME_LIMIT_REACHED: &str = "parse truncated: time limit reached";
pub const OUTPUT_TRUNCATED: &str = "parse output truncated at 2 MiB";
/// A page with a longer `class` attribute is not parsed: building one
/// element's class list is superlinear and runs between deadline checks.
pub const MAX_CLASS_BYTES: usize = 64 * 1024;
pub const CLASS_TOO_LONG: &str = "parse skipped: a class attribute is over 64 KiB";

/// Pseudo-classes a selector may use: none of them scans more than the
/// element's own siblings.
const PSEUDO_CLASSES: &[&str] = &["first-child", "last-child", "only-child", "empty", "scope"];

/// A validated, compiled rule map.
pub struct ParseRules {
    fields: Vec<Field>,
}

struct Field {
    key: String,
    rule: Rule,
}

struct Rule {
    path: String,
    target: Target,
    list: bool,
    output: Output,
}

enum Target {
    /// Exactly `:scope`: the container element itself.
    Scope,
    Css(SelectorList<Simple>),
}

enum Output {
    Text,
    Html,
    Attr(String),
    Nested(Vec<Field>),
}

/// `parse` and `parseRules` come as a pair, and the rules must compile.
/// Shared by every surface that accepts the format (scrape, batch, crawl, CLI)
/// so a bad rule map is one 400 before any fetch.
pub fn validate_request(formats: &[OutputFormat], rules: Option<&Value>) -> Result<(), String> {
    match (formats.contains(&OutputFormat::Parse), rules) {
        (true, None) => Err("the parse format needs parseRules".into()),
        (false, Some(_)) => Err("parseRules needs \"parse\" in formats".into()),
        (true, Some(r)) => compile(r).map(|_| ()),
        (false, None) => Ok(()),
    }
}

/// Validate and compile a `parseRules` value. Errors name the key path, e.g.
/// `parseRules.products.output.price: ...`.
pub fn compile(rules: &Value) -> Result<ParseRules, String> {
    let size = json_len(rules);
    if size > MAX_RULES_BYTES {
        return Err(format!(
            "parseRules is {size} bytes of JSON; the limit is {MAX_RULES_BYTES}"
        ));
    }
    let Value::Object(map) = rules else {
        return Err("parseRules must be an object that maps output keys to rules".into());
    };
    let mut count = 0;
    Ok(ParseRules {
        fields: compile_map(map, "parseRules", 1, &mut count)?,
    })
}

fn compile_map(
    map: &Map<String, Value>,
    path: &str,
    depth: usize,
    count: &mut usize,
) -> Result<Vec<Field>, String> {
    if depth > MAX_DEPTH {
        return Err(format!(
            "{path}: rule maps nest deeper than {MAX_DEPTH} levels"
        ));
    }
    if map.is_empty() {
        return Err(format!("{path}: needs at least one rule"));
    }
    let mut fields = Vec::with_capacity(map.len());
    for (key, value) in map {
        let path = format!("{path}.{key}");
        if key.is_empty() || key.len() > MAX_KEY_BYTES {
            return Err(format!("{path}: keys must be 1 to {MAX_KEY_BYTES} bytes"));
        }
        *count += 1;
        if *count > MAX_FIELDS {
            return Err(format!(
                "parseRules has more than {MAX_FIELDS} rules over all levels"
            ));
        }
        let rule = compile_rule(value, path, depth, count)?;
        fields.push(Field {
            key: key.clone(),
            rule,
        });
    }
    Ok(fields)
}

fn compile_rule(
    value: &Value,
    path: String,
    depth: usize,
    count: &mut usize,
) -> Result<Rule, String> {
    match value {
        Value::String(s) => {
            let (css, attr) = split_attr(s);
            let output = match attr {
                Some(a) => Output::Attr(check_attr(a, &path)?),
                None => Output::Text,
            };
            Ok(Rule {
                target: compile_target(css, &path)?,
                list: false,
                output,
                path,
            })
        }
        Value::Object(o) => {
            if let Some(k) = o
                .keys()
                .find(|k| !matches!(k.as_str(), "selector" | "type" | "output"))
            {
                return Err(format!(
                    "{path}: unknown key '{k}' (a rule object has selector, type and output)"
                ));
            }
            let css = match o.get("selector") {
                Some(Value::String(s)) if !s.trim().is_empty() => s,
                _ => return Err(format!("{path}.selector: required, a non-empty string")),
            };
            let list = match o.get("type") {
                None => false,
                Some(Value::String(t)) if t == "item" => false,
                Some(Value::String(t)) if t == "list" => true,
                Some(_) => return Err(format!("{path}.type: must be \"item\" or \"list\"")),
            };
            let out_path = format!("{path}.output");
            let output = match o.get("output") {
                None => Output::Text,
                Some(Value::String(s)) if s == "text" => Output::Text,
                Some(Value::String(s)) if s == "html" => Output::Html,
                Some(Value::String(s)) if s.starts_with('@') => {
                    Output::Attr(check_attr(&s[1..], &out_path)?)
                }
                Some(Value::Object(m)) => {
                    Output::Nested(compile_map(m, &out_path, depth + 1, count)?)
                }
                Some(_) => {
                    return Err(format!(
                        "{out_path}: must be \"text\", \"html\", \"@<attribute>\" or an object \
                         of rules"
                    ));
                }
            };
            Ok(Rule {
                target: compile_target(css, &path)?,
                list,
                output,
                path,
            })
        }
        _ => Err(format!(
            "{path}: a rule is a selector string or an object with selector, type and output"
        )),
    }
}

/// Split `"<css>@<attr>"` on the last `@` outside `[...]` and quotes and not
/// escaped with `\`, so `a[href*="@"]@href` and `div.foo\@bar` work.
fn split_attr(s: &str) -> (&str, Option<&str>) {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut at = None;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            _ if quote == Some(c) => quote = None,
            _ if quote.is_some() => {}
            '"' | '\'' => quote = Some(c),
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '@' if depth == 0 => at = Some(i),
            _ => {}
        }
    }
    match at {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    }
}

/// Attribute names: `[A-Za-z_:][-A-Za-z0-9_:.]*`.
fn check_attr(name: &str, path: &str) -> Result<String, String> {
    let mut chars = name.chars();
    let ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == ':')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'));
    if ok {
        Ok(name.to_string())
    } else {
        Err(format!("{path}: '@{name}' is not a valid attribute name"))
    }
}

fn compile_target(css: &str, path: &str) -> Result<Target, String> {
    let css = css.trim();
    if css.is_empty() {
        return Err(format!("{path}: empty selector"));
    }
    if css.eq_ignore_ascii_case(":scope") {
        return Ok(Target::Scope);
    }
    check_selector(css).map_err(|e| format!("{path}: selector '{css}' {e}"))?;
    let invalid = |e| format!("{path}: '{css}' is not a valid CSS selector ({e})");
    Selector::parse(css).map_err(invalid)?;
    // The same parse `Selector::parse` runs, kept as a list so matching can
    // hold one cache per loop (`Selector` builds one per element).
    SelectorList::parse(
        &scraper::selector::Parser,
        &mut Parser::new(css),
        ParseRelative::No,
    )
    .map(Target::Css)
    .map_err(|e| invalid(scraper::error::SelectorErrorKind::from(e)))
}

/// What the caps count over a selector.
#[derive(Default)]
struct Shape {
    alternatives: usize,
    compounds: usize,
}

/// Walk the selector's tokens against the allowlist. The tokenizer drops
/// comments and decodes escapes, so `div:/**/has(` and `:h\61s(` arrive as the
/// `has` function they are.
fn check_selector(css: &str) -> Result<Shape, String> {
    if css.len() > MAX_SELECTOR_BYTES {
        return Err(format!("is over {MAX_SELECTOR_BYTES} bytes"));
    }
    let mut p = Parser::new(css);
    let mut shape = Shape::default();
    walk(&mut p, &mut shape, false).map_err(|e| match e.kind {
        cssparser::ParseErrorKind::Custom(m) => m,
        cssparser::ParseErrorKind::Basic(b) => format!("does not parse ({b})"),
    })?;
    Ok(shape)
}

fn refuse<T>(msg: String) -> Result<T, ParseError<String>> {
    Err(ParseError::custom(msg))
}

fn add_alternative(shape: &mut Shape) -> Result<(), ParseError<String>> {
    shape.alternatives += 1;
    if shape.alternatives > MAX_ALTERNATIVES {
        return refuse(format!(
            "has more than {MAX_ALTERNATIVES} alternatives (comma-separated selectors, \
             ':not()' lists included)"
        ));
    }
    Ok(())
}

/// One selector list: compounds joined by descendant, `>` and `+` combinators,
/// alternatives split by commas. Inside `:not(...)` (`in_not`) only compounds
/// are allowed.
fn walk(p: &mut Parser<'_>, shape: &mut Shape, in_not: bool) -> Result<(), ParseError<String>> {
    add_alternative(shape)?;
    let mut after_compound = false;
    let mut space = false;
    // Simple selectors in the current compound.
    let mut simple = 0;
    loop {
        let start = p.position();
        let Ok(tok) = p.next_including_whitespace() else {
            return Ok(());
        };
        let tok = tok.clone();
        match tok {
            Token::WhiteSpace(_) => {
                space = true;
                continue;
            }
            Token::Comma => {
                add_alternative(shape)?;
                (after_compound, space) = (false, false);
                continue;
            }
            Token::Delim('>') | Token::Delim('+') => {
                if in_not {
                    return refuse(
                        "uses a combinator inside ':not()', which is not supported".into(),
                    );
                }
                (after_compound, space) = (false, false);
                continue;
            }
            Token::Delim('~') => {
                return refuse("uses the '~' combinator, which is not supported".into());
            }
            _ => {}
        }
        if space && after_compound {
            if in_not {
                return refuse("uses a combinator inside ':not()', which is not supported".into());
            }
            after_compound = false;
        }
        space = false;
        if !after_compound {
            shape.compounds += 1;
            if shape.compounds > MAX_COMPOUNDS {
                return refuse(format!(
                    "has more than {MAX_COMPOUNDS} compound selectors (':not()' included)"
                ));
            }
            simple = 0;
        }
        match tok {
            // The class name that follows is the simple selector.
            Token::Delim('.') => {}
            // Type, universal, class name, id.
            Token::Ident(_) | Token::Delim('*') | Token::IDHash(_) | Token::Hash(_) => {}
            // Parsed whole: a space or `~=` inside `[alt="a b"]` is not a
            // combinator.
            Token::SquareBracketBlock => p.parse_nested_block(attribute)?,
            Token::Colon => pseudo(p, shape, in_not)?,
            _ => {
                return refuse(format!(
                    "uses '{}', which is not supported",
                    p.slice_from(start).trim()
                ));
            }
        }
        if !matches!(tok, Token::Delim('.')) {
            simple += 1;
            if simple > MAX_SIMPLE {
                return refuse(format!(
                    "has more than {MAX_SIMPLE} simple selectors in one compound"
                ));
            }
        }
        after_compound = true;
    }
}

/// The inside of `[...]`: name, then an optional operator, value and flag.
fn attribute(p: &mut Parser<'_>) -> Result<(), ParseError<String>> {
    while let Ok(tok) = p.next() {
        match tok {
            Token::Ident(s) | Token::QuotedString(s) if s.len() > MAX_ATTR_BYTES => {
                return refuse(format!(
                    "has an attribute name or value over {MAX_ATTR_BYTES} bytes"
                ));
            }
            Token::Delim('|') => {
                return refuse("uses an attribute namespace, which is not supported".into());
            }
            _ => {}
        }
    }
    Ok(())
}

fn pseudo(p: &mut Parser<'_>, shape: &mut Shape, in_not: bool) -> Result<(), ParseError<String>> {
    let tok = p.next_including_whitespace()?.clone();
    match tok {
        Token::Ident(name) => {
            let lower = name.to_ascii_lowercase();
            if PSEUDO_CLASSES.contains(&lower.as_str()) {
                Ok(())
            } else if lower == "root" {
                // `select()` never yields its container, and the top-level
                // container is `<html>` itself.
                refuse(
                    "uses ':root', which never matches here; the top-level container is \
                     <html>, so use ':scope' (for example ':scope@lang')"
                        .into(),
                )
            } else {
                refuse(format!("uses ':{name}', which is not supported"))
            }
        }
        Token::Function(name) => match name.to_ascii_lowercase().as_str() {
            // The `an+b` argument is skipped whole (`2n + 1` holds spaces), but
            // `of S` would match a nested selector per sibling.
            n @ ("nth-child" | "nth-last-child") => p.parse_nested_block(|p| {
                while let Ok(t) = p.next() {
                    if matches!(t, Token::Ident(i) if i.eq_ignore_ascii_case("of")) {
                        return refuse(format!("uses ':{n}(... of S)', which is not supported"));
                    }
                }
                Ok(())
            }),
            "not" if !in_not => p.parse_nested_block(|p| walk(p, shape, true)),
            _ => refuse(format!("uses ':{name}()', which is not supported")),
        },
        Token::Colon => refuse("uses a pseudo-element, which is not supported".into()),
        _ => refuse("has a ':' with no pseudo-class name after it".into()),
    }
}

/// Result of [`apply`].
pub struct Applied {
    pub value: Value,
    pub warnings: Vec<String>,
}

/// Run `rules` over `doc` until `deadline`. The top-level container is the
/// `<html>` element.
pub fn apply(rules: &ParseRules, doc: &Html, deadline: Instant) -> Applied {
    let long_class = doc.tree.nodes().any(|n| {
        n.value()
            .as_element()
            .and_then(|e| e.attr("class"))
            .is_some_and(|c| c.len() > MAX_CLASS_BYTES)
    });
    if long_class {
        return Applied {
            value: unfilled(&rules.fields),
            warnings: vec![CLASS_TOO_LONG.into()],
        };
    }
    let mut run = Run {
        deadline,
        expired: false,
        out_bytes: 0,
        out_full: false,
        warnings: Vec::new(),
    };
    let value = run.fields(&rules.fields, doc.root_element());
    Applied {
        value,
        warnings: run.warnings,
    }
}

/// Every field `null`, or `[]` for a list.
fn unfilled(fields: &[Field]) -> Value {
    let empty = |f: &Field| {
        if f.rule.list {
            Value::Array(Vec::new())
        } else {
            Value::Null
        }
    };
    Value::Object(fields.iter().map(|f| (f.key.clone(), empty(f))).collect())
}

/// `data.parsed` for one page, or `None` when `parse` was not asked for. A
/// non-HTML body gives `None` and [`NEEDS_HTML`]: a parse-only request on it
/// delivered nothing.
pub fn parsed_field(
    formats: &[OutputFormat],
    rules: Option<&Value>,
    html: Option<&str>,
    warnings: &mut Vec<String>,
) -> Option<Value> {
    if !formats.contains(&OutputFormat::Parse) {
        return None;
    }
    let Some(html) = html else {
        warnings.push(NEEDS_HTML.into());
        return None;
    };
    // ponytail: compiled per page; share an Arc<ParseRules> if profiling ever
    // shows it.
    let compiled = rules
        .ok_or_else(|| "the parse format needs parseRules".to_string())
        .and_then(compile);
    match compiled {
        Ok(rules) => {
            let doc = Html::parse_document(html);
            let applied = apply(&rules, &doc, Instant::now() + TIME_LIMIT);
            warnings.extend(applied.warnings);
            Some(applied.value)
        }
        // Unreachable behind the request validators; kept as a warning rather
        // than a panic for any caller that skips them.
        Err(e) => {
            warnings.push(format!("parse skipped: {e}"));
            None
        }
    }
}

struct Run {
    deadline: Instant,
    expired: bool,
    out_bytes: usize,
    out_full: bool,
    warnings: Vec<String>,
}

impl Run {
    fn warn(&mut self, w: String) {
        if !self.warnings.contains(&w) {
            self.warnings.push(w);
        }
    }

    /// False once the deadline has passed (and from then on).
    fn alive(&mut self) -> bool {
        if !self.expired && Instant::now() >= self.deadline {
            self.expired = true;
            self.warn(TIME_LIMIT_REACHED.into());
        }
        !self.expired
    }

    /// Reserve `n` output bytes, or mark the output full.
    fn room(&mut self, n: usize) -> bool {
        if !self.out_full && self.out_bytes + n <= MAX_OUTPUT_BYTES - OUTPUT_HEADROOM {
            self.out_bytes += n;
            return true;
        }
        if !self.out_full {
            self.out_full = true;
            self.warn(OUTPUT_TRUNCATED.into());
        }
        false
    }

    fn null(&mut self) -> Value {
        self.out_bytes += 4;
        Value::Null
    }

    fn fields(&mut self, fields: &[Field], container: ElementRef<'_>) -> Value {
        let mut map = Map::new();
        self.out_bytes += 2;
        for f in fields {
            // Key, colon and comma; a key past the cap still gets its `null`.
            let v = if self.room(json_str_len(&f.key) + 2) {
                self.rule(&f.rule, container)
            } else {
                self.out_bytes += f.key.len() + 4;
                self.null()
            };
            map.insert(f.key.clone(), v);
        }
        Value::Object(map)
    }

    /// Up to `limit` matches of `target` inside `container`, in page order;
    /// fewer when the deadline passes. The deadline is checked before every
    /// element (and every [`CHECK_EVERY`] nodes), so it is overrun by at most
    /// one element's match.
    fn matches<'a>(
        &mut self,
        target: &Target,
        container: ElementRef<'a>,
        limit: usize,
    ) -> Vec<ElementRef<'a>> {
        let mut out = Vec::new();
        let sel = match target {
            Target::Scope => {
                if self.alive() {
                    out.push(container);
                }
                return out;
            }
            Target::Css(sel) => sel,
        };
        // `select()` would not take a deadline. One context, so one nth-index
        // cache, for the whole loop, as `select()` keeps; `:scope` is the
        // container, and the container itself never matches.
        let mut caches = SelectorCaches::default();
        let mut cx = MatchingContext::new(
            MatchingMode::Normal,
            None,
            &mut caches,
            QuirksMode::NoQuirks,
            NeedsSelectorFlags::No,
            MatchingForInvalidation::No,
        );
        cx.scope_element = Some(selectors::Element::opaque(&container));
        for (i, node) in container.descendants().skip(1).enumerate() {
            let el = ElementRef::wrap(node);
            if (el.is_some() || i % CHECK_EVERY == 0) && !self.alive() {
                break;
            }
            if let Some(el) = el
                && matches_selector_list(sel, &el, &mut cx)
            {
                out.push(el);
                if out.len() == limit {
                    break;
                }
            }
        }
        out
    }

    fn rule(&mut self, rule: &Rule, container: ElementRef<'_>) -> Value {
        if !rule.list {
            let first = self.matches(&rule.target, container, 1).pop();
            return match first.and_then(|el| self.value(rule, el)) {
                Some(v) => v,
                None => self.null(),
            };
        }
        self.out_bytes += 2;
        let mut items = Vec::new();
        let matches = self.matches(&rule.target, container, MAX_LIST + 1);
        if matches.len() > MAX_LIST {
            self.warn(format!(
                "parse list '{}' truncated at {MAX_LIST}",
                rule.path
            ));
        }
        for el in matches.into_iter().take(MAX_LIST) {
            if self.out_full || self.expired {
                break;
            }
            let Some(v) = self.value(rule, el) else {
                break;
            };
            self.out_bytes += 1;
            items.push(v);
        }
        Value::Array(items)
    }

    /// The output of `rule` for one matched element; `None` when the deadline
    /// or the output cap refuses it (an item becomes `null`, a list stops).
    fn value(&mut self, rule: &Rule, el: ElementRef<'_>) -> Option<Value> {
        let v = match &rule.output {
            Output::Text => Value::String(self.text(el)?),
            Output::Html => {
                if !self.alive() {
                    return None;
                }
                Value::String(el.html())
            }
            Output::Attr(name) => attr(el, name).map_or(Value::Null, |s| Value::String(s.into())),
            Output::Nested(fields) => {
                if self.out_full || !self.alive() {
                    return None;
                }
                return Some(self.fields(fields, el));
            }
        };
        self.room(json_len(&v)).then_some(v)
    }

    /// The text under `el` with whitespace runs collapsed to one space;
    /// `None` when the deadline passes. Stops past the output cap, which the
    /// caller then refuses.
    fn text(&mut self, el: ElementRef<'_>) -> Option<String> {
        let mut out = String::new();
        // Whitespace seen since the last word: adjacent text nodes join with
        // no space, as in `collapse_ws(el.text())`.
        let mut space = false;
        for (i, node) in el.descendants().enumerate() {
            if i % CHECK_EVERY == 0 && !self.alive() {
                return None;
            }
            let Some(t) = node.value().as_text() else {
                continue;
            };
            space |= t.starts_with(char::is_whitespace);
            for (k, word) in t.split_whitespace().enumerate() {
                if (space || k > 0) && !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(word);
                space = false;
            }
            space |= t.ends_with(char::is_whitespace);
            if out.len() > MAX_OUTPUT_BYTES {
                break;
            }
        }
        Some(out)
    }
}

/// The attribute as written: exact name first, then ASCII case-insensitive
/// (html5ever lowercases HTML attribute names, keeps SVG camelCase).
fn attr<'a>(el: ElementRef<'a>, name: &str) -> Option<&'a str> {
    let e = el.value();
    e.attr(name).or_else(|| {
        e.attrs()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    })
}

/// Whitespace runs collapsed to one space, trimmed.
pub(crate) fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Counter(usize);

impl std::io::Write for Counter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serialized JSON length, escapes included, without building the string.
fn json_len(v: &Value) -> usize {
    let mut c = Counter(0);
    let _ = serde_json::to_writer(&mut c, v);
    c.0
}

fn json_str_len(s: &str) -> usize {
    let mut c = Counter(0);
    let _ = serde_json::to_writer(&mut c, s);
    c.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(rules: Value, html: &str) -> Applied {
        let rules = compile(&rules).unwrap_or_else(|e| panic!("{e}"));
        // Far off: these tests check results, not time.
        let deadline = Instant::now() + Duration::from_secs(3_600);
        apply(&rules, &Html::parse_document(html), deadline)
    }

    fn err(rules: Value) -> String {
        match compile(&rules) {
            Ok(_) => panic!("expected {rules} to be refused"),
            Err(e) => e,
        }
    }

    const PAGE: &str = r#"<html lang="en"><head><link rel="canonical" href="/p"></head><body>
<h1>  Hello
   <em>wide</em>   world </h1>
<div class="product" data-sku="A1"><span class="name">Alpha</span><span class="price">$1</span><a href="/a">a</a></div>
<div class="product" data-sku="B2"><span class="name">Beta</span><a href="/b">b</a></div>
<a id="m" href="mailto:x@y.z">mail</a>
<div class="foo@bar">escaped</div>
<p data-x="px">para <b>bold</b></p>
<svg viewBox="0 0 1 1"></svg>
<div class="c"><b>direct</b><i><b>deep</b></i></div>
</body></html>"#;

    #[test]
    fn grammar_shorthand_objects_and_nesting() {
        let out = run(
            json!({
                "title": "h1",
                "canonical": "link[rel=canonical]@href",
                "mail": "a[href*=\"@\"]@href",
                "quoted": "a[href*='@']@id",
                "escaped": r"div.foo\@bar",
                "lang": ":scope@lang",
                "html": {"selector": "p", "output": "html"},
                "names": {"selector": ".product .name", "type": "list"},
                "skus": {"selector": ".product", "type": "list", "output": "@data-sku"},
                "svg": "svg@viewbox",
                "missingItem": ".nope",
                "missingList": {"selector": ".nope", "type": "list"},
                "missingAttr": "h1@data-none",
                "missingNested": {"selector": ".nope", "output": {"a": "b"}},
                "products": {
                    "selector": ".product",
                    "type": "list",
                    "output": {
                        "name": ".name",
                        "price": ".price",
                        "url": "a@href",
                        "sku": ":scope@data-sku"
                    }
                },
                "firstProduct": {
                    "selector": ".product",
                    "output": {"names": {"selector": ".name", "type": "list"}}
                },
                "direct": {
                    "selector": ".c",
                    "output": {"b": {"selector": ":scope > b", "type": "list"}}
                }
            }),
            PAGE,
        );
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert_eq!(
            out.value,
            json!({
                "title": "Hello wide world",
                "canonical": "/p",
                "mail": "mailto:x@y.z",
                "quoted": "m",
                "escaped": "escaped",
                "lang": "en",
                "html": "<p data-x=\"px\">para <b>bold</b></p>",
                "names": ["Alpha", "Beta"],
                "skus": ["A1", "B2"],
                "svg": "0 0 1 1",
                "missingItem": null,
                "missingList": [],
                "missingAttr": null,
                "missingNested": null,
                "products": [
                    {"name": "Alpha", "price": "$1", "url": "/a", "sku": "A1"},
                    {"name": "Beta", "price": null, "url": "/b", "sku": "B2"}
                ],
                "firstProduct": {"names": ["Alpha"]},
                "direct": {"b": ["direct"]}
            })
        );
    }

    #[test]
    fn split_attr_honours_brackets_quotes_and_escapes() {
        assert_eq!(split_attr("a@href"), ("a", Some("href")));
        assert_eq!(split_attr(r#"a[href*="@"]"#), (r#"a[href*="@"]"#, None));
        assert_eq!(
            split_attr(r#"a[title='x]@y']@id"#),
            (r#"a[title='x]@y']"#, Some("id"))
        );
        assert_eq!(split_attr(r"div.foo\@bar"), (r"div.foo\@bar", None));
        assert_eq!(split_attr("a@b@c"), ("a@b", Some("c")));
    }

    #[test]
    fn validation_names_the_key_path() {
        let long_key = "k".repeat(MAX_KEY_BYTES + 1);
        for (rules, want) in [
            (json!("h1"), "parseRules must be an object"),
            (json!({}), "parseRules: needs at least one rule"),
            (
                json!({"a": null}),
                "parseRules.a: a rule is a selector string",
            ),
            (json!({"a": 5}), "parseRules.a: a rule is a selector string"),
            (
                json!({"": "h1"}),
                "parseRules.: keys must be 1 to 128 bytes",
            ),
            (
                json!({long_key.clone(): "h1"}),
                "keys must be 1 to 128 bytes",
            ),
            (
                json!({"a": {"selector": "h1", "kind": 1}}),
                "parseRules.a: unknown key 'kind'",
            ),
            (
                json!({"a": {"type": "list"}}),
                "parseRules.a.selector: required",
            ),
            (
                json!({"a": {"selector": " "}}),
                "parseRules.a.selector: required",
            ),
            (
                json!({"a": {"selector": "h1", "type": "many"}}),
                "parseRules.a.type: must be",
            ),
            (
                json!({"a": {"selector": "h1", "output": "markdown"}}),
                "parseRules.a.output: must be",
            ),
            (
                json!({"a": {"selector": "h1", "output": "@"}}),
                "parseRules.a.output: '@' is not a valid attribute name",
            ),
            (
                json!({"a": {"selector": "h1", "output": {}}}),
                "parseRules.a.output: needs at least one rule",
            ),
            (
                json!({"a": "h1@1bad"}),
                "parseRules.a: '@1bad' is not a valid attribute name",
            ),
            (json!({"a": "@href"}), "parseRules.a: empty selector"),
            (
                json!({"products": {"selector": ".p", "type": "list", "output": {"price": "div[["}}}),
                "parseRules.products.output.price: ",
            ),
            (
                json!({"a": "x".repeat(MAX_RULES_BYTES)}),
                "bytes of JSON; the limit is 65536",
            ),
        ] {
            let e = err(rules.clone());
            assert!(e.contains(want), "{rules}: got {e:?}, want {want:?}");
        }
    }

    fn nested(levels: usize) -> Value {
        if levels == 1 {
            json!({"x": "b"})
        } else {
            json!({"x": {"selector": "div", "output": nested(levels - 1)}})
        }
    }

    #[test]
    fn depth_five_is_allowed_and_six_refused() {
        assert!(compile(&nested(5)).is_ok());
        let e = err(nested(6));
        assert!(
            e.starts_with("parseRules.x.output.x.output.x.output.x.output.x.output: rule maps nest deeper than 5"),
            "{e}"
        );
    }

    #[test]
    fn a_hundred_fields_are_allowed_and_a_hundred_and_one_refused() {
        let map = |n: usize| Value::Object((0..n).map(|i| (format!("f{i}"), json!("b"))).collect());
        assert!(compile(&map(100)).is_ok());
        assert!(err(map(101)).contains("more than 100 rules"));
        // Counted over every level.
        let mut m = map(99);
        m["f0"] = json!({"selector": "div", "output": {"a": "b", "c": "d"}});
        assert!(err(m).contains("more than 100 rules"));
    }

    #[test]
    fn parse_and_parse_rules_come_as_a_pair() {
        let rules = json!({"t": "h1"});
        let parse = [OutputFormat::Parse];
        assert!(validate_request(&parse, Some(&rules)).is_ok());
        assert!(validate_request(&[OutputFormat::Markdown], None).is_ok());
        assert_eq!(
            validate_request(&parse, None).unwrap_err(),
            "the parse format needs parseRules"
        );
        assert_eq!(
            validate_request(&[OutputFormat::Markdown], Some(&rules)).unwrap_err(),
            "parseRules needs \"parse\" in formats"
        );
        assert!(
            validate_request(&parse, Some(&json!({"t": "h1:has(p)"})))
                .unwrap_err()
                .starts_with("parseRules.t: ")
        );
    }

    #[test]
    fn allowlist_refuses_costly_or_unsupported_constructs() {
        let nine = (0..9)
            .map(|i| format!(".c{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        for (sel, want) in [
            ("div:has(p)", "':has()'"),
            ("div:HAS(p)", "':HAS()'"),
            ("div:/**/has(p)", "':has()'"),
            (r"div:h\61s(p)", "':has()'"),
            ("h2 ~ p", "'~' combinator"),
            ("h2~p", "'~' combinator"),
            ("*:nth-of-type(2)", "':nth-of-type()'"),
            ("li:first-of-type", "':first-of-type'"),
            ("li:last-of-type", "':last-of-type'"),
            (":is(a, b)", "':is()'"),
            (":where(a)", "':where()'"),
            (":matches(a)", "':matches()'"),
            (":-webkit-any(a)", "':-webkit-any()'"),
            ("a:hover", "':hover'"),
            ("input:checked", "':checked'"),
            ("p::before", "pseudo-element"),
            ("li:nth-child(2 of .x)", "':nth-child(... of S)'"),
            ("a:not(b c)", "combinator inside ':not()'"),
            ("a:not(b > c)", "combinator inside ':not()'"),
            ("a:not(:not(b))", "':not()'"),
            ("a:not(:has(b))", "':has()'"),
            (nine.as_str(), "more than 8 alternatives"),
            (
                "a:not(.a,.b,.c,.d,.e,.f,.g,.h,.i)",
                "more than 8 alternatives",
            ),
            (
                "a:not(.a,.b,.c,.d), b:not(.e,.f,.g)",
                "more than 8 alternatives",
            ),
            ("a | b", "'|'"),
            ("[*|x]", "attribute namespace"),
            (":root", "use ':scope' (for example ':scope@lang')"),
            ("html:ROOT", "':root', which never matches"),
        ] {
            let e = err(json!({"a": sel}));
            assert!(e.starts_with("parseRules.a: selector"), "{sel}: {e}");
            assert!(e.contains(want), "{sel}: got {e:?}, want {want:?}");
        }
    }

    #[test]
    fn allowlist_keeps_the_selectors_agents_write() {
        for sel in [
            ".product .price",
            "a[href*=x]",
            "li:nth-child(2n+1) > a",
            "li:nth-child(2n + 1)",
            "li:nth-last-child(odd)",
            "img[alt=\"a b\"]",
            "a:not(.x, .y)",
            "h1 + p",
            "div:first-child, div:last-child, p:only-child, p:empty",
            ":scope > b",
            "#main > ul li.item[data-id]",
            "*",
            ".a,.b,.c,.d,.e,.f,.g,.h",
        ] {
            assert!(compile(&json!({"a": sel})).is_ok(), "{sel} was refused");
        }
    }

    #[test]
    fn shape_counts_alternatives_and_compounds() {
        let shape = |s| {
            let sh = check_selector(s).unwrap();
            (sh.alternatives, sh.compounds)
        };
        assert_eq!(shape(".a.b"), (1, 1));
        assert_eq!(shape(" .a "), (1, 1));
        assert_eq!(shape(".a .b"), (1, 2));
        assert_eq!(shape(".a>.b"), (1, 2));
        assert_eq!(shape(".a, .b"), (2, 2));
        assert_eq!(shape("img[alt=\"a b\"]"), (1, 1));
        assert_eq!(shape("li:nth-child(2n + 1)"), (1, 1));
        assert_eq!(shape("a:not(.x, .y)"), (3, 3));
        assert_eq!(shape("a:not( .x )"), (2, 2));
        // a.b | c:not(.d) | .d | [x][y="vw" i]
        assert_eq!(shape("a.b > c:not(.d) [x][y=\"vw\" i]"), (2, 4));
    }

    #[test]
    fn selector_size_caps_keep_matching_off_the_stack() {
        let chain = |n: usize| vec!["li"; n].join("+");
        assert!(compile(&json!({"a": chain(32)})).is_ok());
        assert!(err(json!({"a": chain(33)})).contains("more than 32 compound selectors"));
        // The review's probe: 10,000 compounds would recurse 10,000 frames deep.
        assert!(err(json!({"a": chain(10_000)})).contains("is over 512 bytes"));
        assert!(
            err(json!({"a": format!("span {}", "[x]".repeat(20_000))}))
                .contains("is over 512 bytes")
        );
        // `:not()` compounds count toward the same cap: 7 of them add 14.
        let nots = |plain: usize| [vec!["a:not(.x)"; 7], vec!["b"; plain]].concat().join(" ");
        assert!(compile(&json!({"a": nots(18)})).is_ok());
        assert!(err(json!({"a": nots(19)})).contains("more than 32 compound selectors"));
        let compound = |n: usize| format!("a{}", ".x".repeat(n - 1));
        assert!(compile(&json!({"a": compound(32)})).is_ok());
        assert!(err(json!({"a": compound(33)})).contains("more than 32 simple selectors"));
        let out = run(json!({"a": "p.x.y"}), "<p class='x y'>hi</p>");
        assert_eq!(out.value, json!({"a": "hi"}));
    }

    #[test]
    fn attribute_values_are_capped_at_128_bytes() {
        let sel = |n: usize| format!("[x*=\"{}\" i]", "a".repeat(n));
        assert!(compile(&json!({"a": sel(128)})).is_ok());
        assert!(err(json!({"a": sel(129)})).contains("over 128 bytes"));
        assert!(err(json!({"a": format!("[{}]", "x".repeat(129))})).contains("over 128 bytes"));
        let out = run(
            json!({"a": "[x*=\"AB\" i]@x", "b": "[x*=\"AB\"]@x"}),
            "<b x=\"zabz\"></b>",
        );
        assert_eq!(out.value, json!({"a": "zabz", "b": null}));
    }

    #[test]
    fn text_walk_collapses_like_the_page_text() {
        let doc = Html::parse_document(PAGE);
        let all = Selector::parse("*").unwrap();
        let want: Vec<String> = doc
            .root_element()
            .select(&all)
            .map(|el| collapse_ws(&el.text().collect::<String>()))
            .collect();
        let out = run(json!({"all": {"selector": "*", "type": "list"}}), PAGE);
        assert_eq!(out.value["all"], json!(want));
    }

    #[test]
    fn sibling_combinator_over_a_hundred_thousand_siblings() {
        let html = format!(
            "<html><head></head><body><ul>{}</ul></body></html>",
            "<li>x</li>".repeat(100_000)
        );
        let out = run(
            json!({"a": {"selector": ".missing + li", "type": "list"}, "b": "li:last-child"}),
            &html,
        );
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert_eq!(out.value, json!({"a": [], "b": "x"}));
    }

    #[test]
    fn a_page_nested_twenty_thousand_deep_matches() {
        // Nested by hand: html5ever's open-element scans make parsing 20,000
        // nested tags quadratic, which only slows the test down.
        let mut doc = Html::parse_document("<div></div>");
        let mut id = doc
            .select(&Selector::parse("div").unwrap())
            .next()
            .unwrap()
            .id();
        let div = doc.tree.get(id).unwrap().value().clone();
        for _ in 1..20_000 {
            id = doc.tree.get_mut(id).unwrap().append(div.clone()).id();
        }
        let rules = json!({"a": {"selector": "div div div", "type": "list", "output": "@id"}});
        let deadline = Instant::now() + Duration::from_secs(3_600);
        let out = apply(&compile(&rules).unwrap(), &doc, deadline);
        assert_eq!(out.value["a"].as_array().unwrap().len(), MAX_LIST);
        assert_eq!(
            out.warnings,
            vec!["parse list 'parseRules.a' truncated at 1000".to_string()]
        );
    }

    #[test]
    fn a_class_attribute_over_64_kib_skips_the_page() {
        let rules = json!({"a": "b", "l": {"selector": "b", "type": "list"}, "s": ":scope@lang"});
        let page = |n: usize| format!("<b class=\"{}\">x</b>", "c".repeat(n));
        let out = run(rules.clone(), &page(MAX_CLASS_BYTES + 1));
        assert_eq!(out.value, json!({"a": null, "l": [], "s": null}));
        assert_eq!(out.warnings, vec![CLASS_TOO_LONG.to_string()]);
        let out = run(rules, &page(MAX_CLASS_BYTES));
        assert_eq!(out.value, json!({"a": "x", "l": ["x"], "s": null}));
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    }

    #[test]
    fn nth_selectors_match_over_a_long_list() {
        // The shared nth-index cache is timed in the release probes: in a
        // debug build `selectors` recomputes every cached index to check it,
        // so the walk is quadratic here either way.
        let html = format!(
            "<ul>{}</ul>",
            (0..3_000)
                .map(|i| format!("<li>{i}</li>"))
                .collect::<String>()
        );
        let out = run(
            json!({
                "last": "li:nth-last-child(1)",
                "third": "li:nth-child(3)",
                "even": {"selector": "li:nth-last-child(2n)", "type": "list"}
            }),
            &html,
        );
        assert_eq!(out.value["last"], "2999");
        assert_eq!(out.value["third"], "2");
        assert_eq!(out.value["even"][0], "0");
        assert_eq!(out.value["even"][999], "1998");
        assert_eq!(
            out.warnings,
            vec!["parse list 'parseRules.even' truncated at 1000".to_string()]
        );
    }

    #[test]
    fn an_expired_deadline_leaves_every_field_unfilled() {
        let rules = compile(&json!({
            "title": "h1",
            "lang": ":scope@lang",
            "names": {"selector": ".name", "type": "list"},
            "products": {"selector": ".product", "type": "list", "output": {"n": ".name"}},
            "first": {"selector": ".product", "output": {"n": ".name"}}
        }))
        .unwrap();
        let doc = Html::parse_document(PAGE);
        let out = apply(&rules, &doc, Instant::now());
        assert_eq!(
            out.value,
            json!({"title": null, "lang": null, "names": [], "products": [], "first": null})
        );
        assert_eq!(out.warnings, vec![TIME_LIMIT_REACHED.to_string()]);
    }

    #[test]
    fn lists_cap_at_a_thousand_entries() {
        let html = format!("<ul>{}</ul>", "<li>x</li>".repeat(1_500));
        let out = run(json!({"items": {"selector": "li", "type": "list"}}), &html);
        assert_eq!(out.value["items"].as_array().unwrap().len(), MAX_LIST);
        assert_eq!(
            out.warnings,
            vec!["parse list 'parseRules.items' truncated at 1000".to_string()]
        );
    }

    #[test]
    fn output_is_capped_on_escaped_strings() {
        // Each `"` serializes as two bytes: 1,000 entries of 6,000 bytes.
        let html = format!(
            "<ul>{}</ul>",
            format!("<li>{}</li>", "\"".repeat(3_000)).repeat(1_000)
        );
        let out = run(json!({"q": {"selector": "li", "type": "list"}}), &html);
        let len = serde_json::to_string(&out.value).unwrap().len();
        assert!(len <= MAX_OUTPUT_BYTES, "{len}");
        assert!(len > MAX_OUTPUT_BYTES - 2 * OUTPUT_HEADROOM, "{len}");
        assert_eq!(out.warnings, vec![OUTPUT_TRUNCATED.to_string()]);
    }

    #[test]
    fn output_is_capped_on_nested_lists_of_missing_attributes() {
        let html = format!(
            "<body>{}</body>",
            format!("<div class=o>{}</div>", "<span></span>".repeat(5)).repeat(1_000)
        );
        let inner: Map<String, Value> = (0..20)
            .map(|i| (format!("{i:0>128}"), json!(":scope@data-missing")))
            .collect();
        let out = run(
            json!({"outer": {"selector": ".o", "type": "list", "output": {
                "spans": {"selector": "span", "type": "list", "output": inner}
            }}}),
            &html,
        );
        let len = serde_json::to_string(&out.value).unwrap().len();
        assert!(len <= MAX_OUTPUT_BYTES, "{len}");
        assert!(out.warnings.contains(&OUTPUT_TRUNCATED.to_string()));
    }

    #[test]
    fn non_html_bodies_give_no_parsed_and_a_warning() {
        let mut w = Vec::new();
        let rules = json!({"t": "h1"});
        assert!(parsed_field(&[OutputFormat::Parse], Some(&rules), None, &mut w).is_none());
        assert_eq!(w, vec![NEEDS_HTML.to_string()]);
        let mut w = Vec::new();
        assert!(parsed_field(&[OutputFormat::Markdown], Some(&rules), None, &mut w).is_none());
        assert!(w.is_empty());
        let v = parsed_field(
            &[OutputFormat::Parse],
            Some(&rules),
            Some("<h1>x</h1>"),
            &mut w,
        );
        assert_eq!(v, Some(json!({"t": "x"})));
    }
}
