//! The `markdownIncludeLinks` / `markdownIncludeImages` switches.
//!
//! A presentation pass over finished markdown: every verdict, `sourceHash`,
//! chunking and the LLM formats have already read the canonical text when it
//! runs (see [`present_markdown`]). It only removes bytes, so the result is
//! never longer than the input:
//! - links off: `[text](dest)` and reference links keep `text`, an autolink
//!   keeps its address, and definition lines no kept link or image uses go;
//! - images off: each image goes with its alt text, and a link or emphasis left
//!   with nothing visible goes with it;
//! - an emphasis whose text would then start or end with a space (`*[a ](u)*`)
//!   loses its markers, since `*a *` no longer reads as emphasis.
//!
//! A CommonMark parser locates the syntax, so code spans, fences and escaped
//! brackets are never edited. The result is parsed back and must read as the
//! original minus what was removed; when it does not, the markdown is kept as
//! is and a warning says so.

use std::collections::HashSet;
use std::ops::Range;

use crw_core::types::ScrapeData;
use pulldown_cmark::{Event, LinkType, Parser, RefDefs, Tag, TagEnd};

use crate::md_links::OPTIONS;

/// Prefix of the warning added when the markdown is returned unchanged.
pub const NOT_APPLIED: &str = "markdown options not applied";

/// Apply the switches to `data.markdown` in place. `true`/`true` is a no-op.
/// On a fallback the warning is added to `data.warnings` and also returned,
/// for a caller (the CLI) that prints it.
pub fn present_markdown(data: &mut ScrapeData, links: bool, images: bool) -> Option<String> {
    if links && images {
        return None;
    }
    let md = data.markdown.as_deref()?;
    match strip_markdown(md, links, images) {
        Ok(out) => {
            data.markdown = Some(out);
            None
        }
        Err(reason) => {
            let warning = format!("{NOT_APPLIED}: {reason}");
            data.warnings.push(warning.clone());
            Some(warning)
        }
    }
}

/// `md` with link destinations (`links: false`) and images (`images: false`)
/// removed, or why it could not be done safely.
pub fn strip_markdown(md: &str, links: bool, images: bool) -> Result<String, &'static str> {
    if links && images {
        return Ok(md.to_owned());
    }
    // Definitions are read from a parser of their own: the event iterator
    // below consumes its parser, and labels match case-insensitively.
    let def_parser = Parser::new_ext(md, OPTIONS);
    let defs = def_parser.reference_definitions();
    let def_of = |link_type: LinkType, id: &str| match link_type {
        LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut => {
            defs.get(id).map(|d| d.span.start)
        }
        _ => None,
    };

    let events: Vec<(Event, Range<usize>)> =
        Parser::new_ext(md, OPTIONS).into_offset_iter().collect();
    // Single events dropped (an unwrapped link's or emphasis's start and end)
    // and event spans dropped whole (a removed element), resolved in one
    // sweep at the end so nesting costs nothing extra.
    let mut dropped = vec![false; events.len()];
    let mut removed: Vec<Range<usize>> = Vec::new();
    let mut cuts: Vec<Cut> = Vec::new();
    let mut kept_defs: HashSet<usize> = HashSet::new();
    let mut cut_defs: HashSet<usize> = HashSet::new();
    let mut open: Vec<Open> = Vec::new();
    // Images being removed that are still open: whatever sits inside one goes
    // with it.
    let mut hidden = 0usize;

    for (i, (event, range)) in events.iter().enumerate() {
        // How far this event reaches into its parent's text.
        let mut reach = range.end;
        if !matches!(event, Event::End(_))
            && let Some(parent) = open.last_mut()
        {
            parent.inner_start.get_or_insert(range.start);
        }
        match event {
            Event::Start(tag) => {
                let mut range = range.clone();
                if let Tag::Link { link_type, .. } | Tag::Image { link_type, .. } = tag
                    && *link_type == LinkType::Collapsed
                    && md[range.end..].starts_with("[]")
                {
                    // The parser's range for `[text][]` stops before `[]`.
                    range.end += 2;
                }
                let kind = match tag {
                    Tag::Link { link_type, id, .. } => {
                        Kind::Link(*link_type, def_of(*link_type, id))
                    }
                    Tag::Image { link_type, id, .. } => Kind::Image(def_of(*link_type, id)),
                    Tag::Emphasis | Tag::Strong | Tag::Strikethrough => Kind::Span,
                    _ => continue,
                };
                if matches!(kind, Kind::Image(_)) && !images {
                    hidden += 1;
                }
                open.push(Open {
                    at: i,
                    inner_start: None,
                    inner_end: range.start,
                    range,
                    kind,
                    visible: false,
                    lost: false,
                    touched: false,
                    hashes: true,
                    edges: None,
                });
                continue;
            }
            Event::End(
                TagEnd::Link
                | TagEnd::Image
                | TagEnd::Emphasis
                | TagEnd::Strong
                | TagEnd::Strikethrough,
            ) => {
                let o = open.pop().ok_or("unbalanced markdown")?;
                reach = o.range.end;
                let outcome = match o.kind {
                    Kind::Image(def) if !images => {
                        hidden -= 1;
                        cut_defs.extend(def);
                        // Only the outermost removed image marks its span.
                        if hidden > 0 {
                            Outcome::Inside
                        } else {
                            Outcome::Remove
                        }
                    }
                    Kind::Image(def) | Kind::Link(_, def) if hidden > 0 => {
                        // Inside a removed image: it goes with the image.
                        cut_defs.extend(def);
                        Outcome::Inside
                    }
                    Kind::Image(def) => {
                        kept_defs.extend(def);
                        Outcome::Keep
                    }
                    Kind::Link(link_type, def) => {
                        if !o.visible && (o.lost || !links) {
                            cut_defs.extend(def);
                            Outcome::Remove
                        } else if !links && o.hashes {
                            // A heading permalink (`[#](#id)`): its `#` alone
                            // would read as a closing sequence or a heading.
                            cut_defs.extend(def);
                            Outcome::Remove
                        } else if !links {
                            cut_defs.extend(def);
                            unwrap_link(md, &o, link_type, &mut cuts)?;
                            Outcome::Unwrap
                        } else {
                            kept_defs.extend(def);
                            Outcome::Keep
                        }
                    }
                    Kind::Span if hidden > 0 => Outcome::Inside,
                    Kind::Span if !o.visible && o.lost => Outcome::Remove,
                    Kind::Span if o.touched && o.edges.is_some_and(|(head, tail)| head || tail) => {
                        // `*[a ](u)*` would leave `*a *`, which is not
                        // emphasis: the markers go too.
                        let inner = o.inner_start.unwrap_or(o.range.start);
                        cuts.push(Cut::syntax(o.range.start..inner));
                        cuts.push(Cut::syntax(o.inner_end..o.range.end));
                        Outcome::Unwrap
                    }
                    Kind::Span => Outcome::Keep,
                };
                let parent = open.last_mut();
                match outcome {
                    Outcome::Remove => {
                        cuts.push(Cut {
                            range: o.range.clone(),
                            removes: Some(o.at),
                        });
                        removed.push(o.at..i + 1);
                        if let Some(parent) = parent {
                            parent.lost = true;
                            parent.touched = true;
                        }
                    }
                    Outcome::Unwrap => {
                        dropped[o.at] = true;
                        dropped[i] = true;
                        if let Some(parent) = parent {
                            parent.visible |= o.visible;
                            parent.lost |= o.lost;
                            parent.touched = true;
                            parent.hashes = false;
                            parent.feed(o.edges);
                        }
                    }
                    Outcome::Keep => {
                        if let Some(parent) = parent {
                            parent.visible = true;
                            parent.touched |= o.touched;
                            parent.hashes = false;
                            // Kept syntax: `[`, `!`, `*` and `)` are not spaces.
                            parent.feed(Some((false, false)));
                        }
                    }
                    Outcome::Inside => {}
                }
            }
            Event::End(_) => {}
            _ if hidden > 0 => {}
            other => {
                if let Some(o) = open.last_mut() {
                    let shown = match other {
                        Event::Text(t) => {
                            let t = t.trim();
                            o.hashes &= t.bytes().all(|b| b == b'#');
                            !t.is_empty()
                        }
                        Event::SoftBreak | Event::HardBreak => {
                            o.hashes = false;
                            false
                        }
                        _ => {
                            o.hashes = false;
                            true
                        }
                    };
                    o.visible |= shown;
                    let s = &md[range.clone()];
                    if !s.is_empty() {
                        o.feed(Some((
                            s.starts_with(char::is_whitespace),
                            s.ends_with(char::is_whitespace),
                        )));
                    }
                }
            }
        }
        if let Some(parent) = open.last_mut() {
            parent.inner_end = parent.inner_end.max(reach);
        }
    }

    // A definition goes when nothing kept uses it and either links are off
    // (it is a destination) or a removed link or image used it.
    let mut gone: HashSet<usize> = HashSet::new();
    for (_, def) in defs.iter() {
        let at = def.span.start;
        if !kept_defs.contains(&at) && (!links || cut_defs.contains(&at)) {
            cuts.push(Cut::syntax(def.span.clone()));
            gone.insert(at);
        }
    }
    if !gone.is_empty() {
        cut_duplicate_defs(md, &events, defs, &gone, &mut cuts);
    }
    if cuts.is_empty() {
        return Ok(md.to_owned());
    }

    let (cut, marks, spaced) = apply_cuts(md, cuts)?;
    let out = tidy_lines(&cut, &marks);

    let mut depth = vec![0i32; events.len() + 1];
    for r in removed {
        depth[r.start] += 1;
        depth[r.end] -= 1;
    }
    let mut spaced = spaced.into_iter().peekable();
    let mut inside = 0i32;
    let mut expected = Vec::with_capacity(events.len());
    for (i, ((event, _), skip)) in events.into_iter().zip(dropped).enumerate() {
        inside += depth[i];
        if spaced.next_if_eq(&i).is_some() {
            expected.push(Event::Text(" ".into()));
        }
        if inside == 0 && !skip {
            expected.push(event);
        }
    }
    if shape(expected.into_iter()) != shape(Parser::new_ext(&out, OPTIONS)) {
        return Err("the stripped markdown would not read the same");
    }
    Ok(out)
}

/// The parser keeps only the first definition of a label but consumes later
/// duplicates too. Definitions emit no event, so they sit in the gaps between
/// top-level blocks: each one there whose label went is cut as well.
fn cut_duplicate_defs(
    md: &str,
    events: &[(Event, Range<usize>)],
    defs: &RefDefs<'_>,
    gone: &HashSet<usize>,
    cuts: &mut Vec<Cut>,
) {
    let mut gaps = Vec::new();
    let mut depth = 0usize;
    let mut at = 0;
    for (event, range) in events {
        let top = depth == 0 && !matches!(event, Event::End(_));
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        if top {
            if range.start > at {
                gaps.push(at..range.start);
            }
            at = at.max(range.end);
        }
    }
    if md.len() > at {
        gaps.push(at..md.len());
    }
    for gap in gaps {
        // One definition per chunk: from a line opening with `[` to the next.
        let mut chunk_start = None;
        let mut line_at = gap.start;
        for line in md[gap.clone()].split_inclusive('\n') {
            let opens = line.trim_start_matches(' ').starts_with('[');
            if opens {
                if let Some(start) = chunk_start {
                    cut_gone_defs(md, start..line_at, defs, gone, cuts);
                }
                chunk_start = Some(line_at);
            }
            line_at += line.len();
        }
        if let Some(start) = chunk_start {
            cut_gone_defs(md, start..gap.end, defs, gone, cuts);
        }
    }
}

fn cut_gone_defs(
    md: &str,
    chunk: Range<usize>,
    defs: &RefDefs<'_>,
    gone: &HashSet<usize>,
    cuts: &mut Vec<Cut>,
) {
    let parser = Parser::new_ext(&md[chunk.clone()], OPTIONS);
    for (label, def) in parser.reference_definitions().iter() {
        if defs
            .get(label)
            .is_some_and(|d| gone.contains(&d.span.start))
        {
            cuts.push(Cut::syntax(
                chunk.start + def.span.start..chunk.start + def.span.end,
            ));
        }
    }
}

/// Bytes to cut. `removes` is the start event of a whole element removed with
/// it: where that leaves two non-space characters touching, one space stays.
struct Cut {
    range: Range<usize>,
    removes: Option<usize>,
}

impl Cut {
    fn syntax(range: Range<usize>) -> Self {
        Cut {
            range,
            removes: None,
        }
    }
}

/// An open link, image or emphasis.
struct Open {
    /// Index of its `Start` event.
    at: usize,
    range: Range<usize>,
    /// Where its first nested event starts: the end of an emphasis's opening
    /// markers.
    inner_start: Option<usize>,
    /// The furthest byte any nested event reached: the closing `]` is the
    /// first one past it (as `md_links` finds a destination).
    inner_end: usize,
    kind: Kind,
    /// It holds text, code or a kept image.
    visible: bool,
    /// Something inside it was removed.
    lost: bool,
    /// Something inside it was removed or unwrapped.
    touched: bool,
    /// Its text is only `#` characters (or nothing yet).
    hashes: bool,
    /// Whether what it keeps starts and ends with whitespace; `None` while
    /// nothing is kept.
    edges: Option<(bool, bool)>,
}

impl Open {
    /// Append a kept child's edges.
    fn feed(&mut self, child: Option<(bool, bool)>) {
        if let Some((head, tail)) = child {
            let head = self.edges.map_or(head, |(h, _)| h);
            self.edges = Some((head, tail));
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    /// Link type and the start of the definition it uses, if any.
    Link(LinkType, Option<usize>),
    Image(Option<usize>),
    Span,
}

enum Outcome {
    Keep,
    /// The syntax goes, the text stays.
    Unwrap,
    Remove,
    /// Inside a removed image; nothing of its own to do.
    Inside,
}

/// Cut a link's syntax around its text: `[` and `](dest)` / `][ref]` / `]`,
/// or an autolink's `<` and `>`.
fn unwrap_link(
    md: &str,
    o: &Open,
    link_type: LinkType,
    cuts: &mut Vec<Cut>,
) -> Result<(), &'static str> {
    let bytes = md.as_bytes();
    let (start, end) = (o.range.start, o.range.end);
    if matches!(link_type, LinkType::Autolink | LinkType::Email) {
        if bytes.get(start) != Some(&b'<') || end == 0 || bytes.get(end - 1) != Some(&b'>') {
            return Err("autolink syntax not found");
        }
        cuts.push(Cut::syntax(start..start + 1));
        cuts.push(Cut::syntax(end - 1..end));
        return Ok(());
    }
    if bytes.get(start) != Some(&b'[') {
        return Err("link syntax not found");
    }
    let close = md
        .get(o.inner_end.max(start + 1)..end)
        .and_then(|rest| rest.find(']'))
        .ok_or("link syntax not found")?;
    cuts.push(Cut::syntax(start..start + 1));
    cuts.push(Cut::syntax(o.inner_end.max(start + 1) + close..end));
    Ok(())
}

/// `md` without `cuts` (overlapping and touching ones merged), the offsets in
/// the result where something was cut, and the start events of removed
/// elements whose cut was replaced by a space (in event order).
fn apply_cuts(
    md: &str,
    mut cuts: Vec<Cut>,
) -> Result<(String, Vec<usize>, Vec<usize>), &'static str> {
    cuts.sort_by_key(|c| c.range.start);
    let mut out = String::with_capacity(md.len());
    let mut marks = Vec::new();
    let mut spaced = Vec::new();
    let mut at = 0;
    let mut i = 0;
    // Where the current output line starts, and how many non-space characters
    // it holds so far: `bare` is only worth asking while that is small.
    let mut line = Line::default();
    while i < cuts.len() {
        let start = cuts[i].range.start.max(at);
        let mut end = cuts[i].range.end.max(at);
        let mut removes = cuts[i].removes;
        i += 1;
        while i < cuts.len() && cuts[i].range.start <= end {
            end = end.max(cuts[i].range.end);
            removes = removes.or(cuts[i].removes);
            i += 1;
        }
        if start == end {
            continue;
        }
        line.push(&mut out, md.get(at..start).ok_or("cut inside a character")?);
        // Emphasis markers are left out: `*a![x](y)*` must not become `*a *`.
        let word = |c: Option<char>| {
            c.is_some_and(|c| !c.is_whitespace() && !matches!(c, '*' | '_' | '~'))
        };
        let rest = md.get(end..).ok_or("cut inside a character")?;
        if marks.last() != Some(&out.len()) {
            marks.push(out.len());
        }
        // Nor after a lone block marker: `1.![x](y)a` must not become a list.
        if let Some(event) = removes
            && word(out.chars().next_back())
            && word(rest.chars().next())
            && !(line.solid <= 32 && bare(&out[line.start..]))
        {
            out.push(' ');
            spaced.push(event);
        }
        at = end;
    }
    line.push(&mut out, md.get(at..).ok_or("cut inside a character")?);
    spaced.sort_unstable();
    Ok((out, marks, spaced))
}

/// The output line being written: where it starts and its non-space count.
#[derive(Default)]
struct Line {
    start: usize,
    solid: usize,
}

impl Line {
    fn push(&mut self, out: &mut String, text: &str) {
        let solid = |t: &str| t.chars().filter(|c| !c.is_whitespace()).count();
        match text.rfind('\n') {
            Some(nl) => {
                self.start = out.len() + nl + 1;
                self.solid = solid(&text[nl + 1..]);
            }
            None => self.solid += solid(text),
        }
        out.push_str(text);
    }
}

/// Drop the lines a cut left empty or holding only a list or heading marker,
/// and the blank lines that would then pile up. Lines no cut touched (code
/// included) are kept byte for byte.
fn tidy_lines(md: &str, marks: &[usize]) -> String {
    let mut out = String::with_capacity(md.len());
    let mut m = 0;
    let mut start = 0;
    // The document start counts as a blank line, so a drop there leaves no
    // leading blank.
    let mut last_blank = true;
    let mut after_drop = false;
    for line in md.split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']);
        while m < marks.len() && marks[m] < start {
            m += 1;
        }
        let touched = m < marks.len() && marks[m] <= start + content.len();
        start += line.len();
        let blank = content.trim().is_empty();
        if touched && bare(content) {
            after_drop = true;
            continue;
        }
        if blank && after_drop && last_blank {
            continue;
        }
        if !blank {
            after_drop = false;
        }
        last_blank = blank;
        out.push_str(line);
    }
    out
}

/// Empty, or only a list marker (`-`, `*`, `+`, `1.`, `1)`) or ATX heading
/// marker, inside any blockquote markers.
fn bare(line: &str) -> bool {
    let t = line
        .trim_start_matches(|c: char| c == '>' || c.is_whitespace())
        .trim_end();
    if t.is_empty() || matches!(t, "-" | "*" | "+") {
        return true;
    }
    if t.len() <= 6 && t.bytes().all(|b| b == b'#') {
        return true;
    }
    t.strip_suffix(['.', ')'])
        .is_some_and(|n| (1..=9).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Events in a form that ignores what the strip may legitimately change:
/// adjacent text and soft or hard breaks read as one run with whitespace
/// collapsed, and a container left empty disappears.
fn shape<'a>(events: impl Iterator<Item = Event<'a>>) -> Vec<Event<'a>> {
    fn flush<'a>(text: &mut String, out: &mut Vec<Event<'a>>) {
        let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !t.is_empty() {
            out.push(Event::Text(t.into()));
        }
        text.clear();
    }
    let mut out = Vec::new();
    let mut text = String::new();
    for event in events {
        match event {
            Event::Text(t) => text.push_str(&t),
            Event::SoftBreak | Event::HardBreak => text.push(' '),
            Event::End(end) => {
                flush(&mut text, &mut out);
                if matches!(out.last(), Some(Event::Start(tag)) if tag.to_end() == end) {
                    out.pop();
                } else {
                    out.push(Event::End(end));
                }
            }
            other => {
                flush(&mut text, &mut out);
                out.push(other);
            }
        }
    }
    flush(&mut text, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links_off(md: &str) -> String {
        strip_markdown(md, false, true).unwrap()
    }
    fn images_off(md: &str) -> String {
        strip_markdown(md, true, false).unwrap()
    }
    fn both_off(md: &str) -> String {
        strip_markdown(md, false, false).unwrap()
    }

    #[test]
    fn inline_links_keep_their_text() {
        assert_eq!(links_off("See [docs](https://x.org/d) now"), "See docs now");
        assert_eq!(
            links_off("[a](u \"Title (v2)\") and [b](<my doc.html>)"),
            "a and b"
        );
        assert_eq!(links_off("[f](f\\(1\\).html) [g](p?a=1\\|2)"), "f g");
    }

    #[test]
    fn reference_links_lose_their_definitions() {
        assert_eq!(
            links_off(
                "Read [the guide][g] and [FAQ][] or [Help].\n\n[g]: /guide\n[faq]: /faq \"F\"\n[help]: /help\n"
            ),
            "Read the guide and FAQ or Help.\n\n"
        );
    }

    #[test]
    fn a_definition_a_kept_image_uses_stays() {
        let md = "[logo][l] ![logo][l]\n\n[l]: /logo.png\n";
        assert_eq!(links_off(md), "logo ![logo][l]\n\n[l]: /logo.png\n");
        // Images off with links on: the link still needs it.
        assert_eq!(images_off(md), "[logo][l] \n\n[l]: /logo.png\n");
        // Both off: nothing uses it.
        assert_eq!(both_off(md), "logo \n\n");
    }

    #[test]
    fn collapsed_references_lose_their_empty_brackets() {
        let md = "[FAQ][] ![Logo][] end\n\n[faq]: /faq\n[logo]: /l.png\n";
        assert_eq!(links_off(md), "FAQ ![Logo][] end\n\n[logo]: /l.png\n");
        assert_eq!(images_off(md), "[FAQ][]  end\n\n[faq]: /faq\n");
        assert_eq!(both_off(md), "FAQ  end\n\n");
        assert_eq!(images_off("[![Logo][]](/)\n\n[logo]: /l.png\n"), "");
    }

    #[test]
    fn a_definition_only_a_removed_image_used_goes() {
        assert_eq!(
            images_off("Text ![chart][c].\n\n[c]: /c.png\n[unused]: /u\n"),
            "Text .\n\n[unused]: /u\n"
        );
    }

    #[test]
    fn autolinks_keep_their_address() {
        assert_eq!(
            links_off("Mail <a@b.c> or see <https://x.org/p>."),
            "Mail a@b.c or see https://x.org/p."
        );
    }

    #[test]
    fn images_go_with_their_alt_text() {
        assert_eq!(images_off("A ![cat photo](c.png) B"), "A  B");
        assert_eq!(
            images_off("Intro\n\n![hero](h.png)\n\nBody"),
            "Intro\n\nBody"
        );
        // Images on, links off: images untouched.
        assert_eq!(links_off("![a](i.png) [b](u)"), "![a](i.png) b");
    }

    #[test]
    fn a_link_around_only_an_image_goes_entirely() {
        assert_eq!(images_off("[![logo](a.png)](/) Home"), " Home");
        assert_eq!(both_off("[![logo](a.png)](/) Home"), " Home");
        // Images on: the image stays, unwrapped.
        assert_eq!(links_off("[![logo](a.png)](/)"), "![logo](a.png)");
        // A link with text besides the image keeps the text.
        assert_eq!(images_off("[![i](a.png) Home](/)"), "[ Home](/)");
        assert_eq!(both_off("[![i](a.png) Home](/)"), " Home");
    }

    #[test]
    fn emphasis_left_empty_goes_too() {
        assert_eq!(images_off("x **![b](b.png)** y"), "x  y");
        assert_eq!(
            links_off("**[bold](u)** and *[em](v)*"),
            "**bold** and *em*"
        );
    }

    #[test]
    fn heading_permalinks_go_with_their_hash() {
        let page = "## Install [#](#install)\n\nRun the installer.\n\n[#](#usage)\n## Usage\n\nRead the [guide](https://x.test/guide).\n";
        assert_eq!(
            links_off(page),
            "## Install \n\nRun the installer.\n\n## Usage\n\nRead the guide.\n"
        );
        // Links on: a permalink is a link like any other.
        assert_eq!(images_off("## A [#](#a)"), "## A [#](#a)");
        // Text that merely starts with `#` is kept.
        assert_eq!(links_off("[#tag](u) and [C#](v)"), "#tag and C#");
    }

    #[test]
    fn a_removal_between_two_words_leaves_one_space() {
        assert_eq!(images_off("Click![icon](i.png)here"), "Click here");
        assert_eq!(links_off("word[ ](u)word"), "word word");
        assert_eq!(both_off("a![x](1)![y](2)b"), "a b");
        assert_eq!(both_off("a![x](1)[b](u)"), "a b");
        assert_eq!(
            images_off("Reads one page.![i](i.png)Then prints."),
            "Reads one page. Then prints."
        );
        // Next to a space or an emphasis marker: nothing added.
        assert_eq!(images_off("a ![x](y) b"), "a  b");
        assert_eq!(images_off("*a![x](y)* b"), "*a* b");
        assert_eq!(links_off("a[b](u)c"), "abc");
        // After a lone block marker the space would start a list or heading.
        assert_eq!(images_off("1.![x](y)a"), "1.a");
        assert_eq!(images_off("-![x](y)a"), "-a");
        assert_eq!(images_off("#![x](y)Title"), "#Title");
        assert_eq!(images_off("> 1)![x](y)a"), "> 1)a");
    }

    #[test]
    fn duplicate_definitions_of_a_removed_label_go_too() {
        let out = links_off("[a][r]\n\n[r]: /one\n[r]: /two\n[R]: /three\n");
        assert!(
            !out.contains("/one") && !out.contains("/two") && !out.contains("/three"),
            "{out:?}"
        );
        assert!(out.starts_with("a\n"), "{out:?}");
        // However many times a label is defined, every copy goes.
        let many = format!("[a][r]\n\n{}", "[r]: /x\n".repeat(4096));
        let out = links_off(&many);
        assert!(!out.contains("[r]:"), "{} bytes left", out.len());
        // A label a kept image still uses keeps its duplicates too.
        let kept = links_off("![i][r]\n\n[r]: /one\n[r]: /two\n");
        assert!(
            kept.contains("[r]: /one") && kept.contains("[r]: /two"),
            "{kept:?}"
        );
    }

    #[test]
    fn nested_removed_images_go_as_one() {
        assert_eq!(images_off("x ![![![a](u)](v)](w) y"), "x  y");
    }

    #[test]
    fn emphasis_that_would_end_on_a_space_loses_its_markers() {
        let wiki = "Text.\\[*[citation needed ](https://x.test/cn \"t\")*\\]";
        assert_eq!(links_off(wiki), "Text.\\[citation needed \\]");
        assert_eq!(links_off("*[a ](u)*[b](v)"), "a b");
        assert_eq!(links_off("**[ lead](u) on**"), " lead on");
        assert_eq!(images_off("*foo ![x](y.png)*"), "foo ");
        // Text left on both edges keeps the emphasis.
        assert_eq!(links_off("*[a](u) b*"), "*a b*");
    }

    #[test]
    fn nested_brackets_in_link_text() {
        assert_eq!(links_off("[[x]](u)"), "[x]");
        assert_eq!(links_off("[a \\] b](u)"), "a \\] b");
        assert_eq!(links_off("[`a]b`](u)"), "`a]b`");
    }

    #[test]
    fn code_is_never_touched() {
        let md = "```\n[x](demo) ![i](i.png)\n```\n\n    [y](indented)\n\nuse `[c](code)` then [real](r)";
        assert_eq!(
            both_off(md),
            "```\n[x](demo) ![i](i.png)\n```\n\n    [y](indented)\n\nuse `[c](code)` then real"
        );
    }

    #[test]
    fn table_cells_keep_their_columns() {
        let md = "| a | b |\n| --- | --- |\n| [x](q?a=1\\|2) | ![i](i.png) |\n";
        assert_eq!(both_off(md), "| a | b |\n| --- | --- |\n| x |  |\n");
    }

    #[test]
    fn html_blocks_pass_through() {
        let md = "<div><a href=\"/x\">x</a> <img src=\"i.png\"></div>\n\n[t](u)";
        assert_eq!(
            both_off(md),
            "<div><a href=\"/x\">x</a> <img src=\"i.png\"></div>\n\nt"
        );
    }

    #[test]
    fn escaped_brackets_are_text() {
        assert_eq!(both_off("see \\[x\\](y) here"), "see \\[x\\](y) here");
    }

    #[test]
    fn image_only_list_items_and_lines_are_dropped() {
        assert_eq!(
            images_off("- one\n- ![two](2.png)\n- three\n"),
            "- one\n- three\n"
        );
        assert_eq!(
            images_off("Para\n\n![a](a.png)\n\n![b](b.png)\n\nEnd\n"),
            "Para\n\nEnd\n"
        );
        assert_eq!(images_off("## ![logo](l.png)\n\nText"), "Text");
    }

    #[test]
    fn soft_broken_lines_lose_only_the_image_line() {
        assert_eq!(images_off("text\n![x](a.png)\nmore"), "text\nmore");
    }

    #[test]
    fn all_four_combinations() {
        let md = "# T\n\nGo [home](/) ![i](i.png) <https://x.org>\n";
        assert_eq!(strip_markdown(md, true, true).unwrap(), md);
        assert_eq!(
            strip_markdown(md, false, true).unwrap(),
            "# T\n\nGo home ![i](i.png) https://x.org\n"
        );
        assert_eq!(
            strip_markdown(md, true, false).unwrap(),
            "# T\n\nGo [home](/)  <https://x.org>\n"
        );
        assert_eq!(
            strip_markdown(md, false, false).unwrap(),
            "# T\n\nGo home  https://x.org\n"
        );
    }

    #[test]
    fn a_strip_that_changes_the_structure_keeps_the_original() {
        // `1. Intro` alone on a line would become a list.
        let err = strip_markdown("[1. Intro](#intro)", false, true).unwrap_err();
        assert_eq!(err, "the stripped markdown would not read the same");
        let mut d = ScrapeData {
            markdown: Some("[1. Intro](#intro)".into()),
            ..Default::default()
        };
        let w = present_markdown(&mut d, false, true).unwrap();
        assert!(w.starts_with(NOT_APPLIED), "{w}");
        assert_eq!(d.markdown.as_deref(), Some("[1. Intro](#intro)"));
        assert_eq!(d.warnings, vec![w]);
    }

    #[test]
    fn plain_strips_raise_no_warning() {
        for md in [
            "See [docs](url) now",
            "- a\n- ![b](b.png)\n- c",
            "[![x](x.png)](/)\n\nText",
        ] {
            let mut d = ScrapeData {
                markdown: Some(md.into()),
                ..Default::default()
            };
            assert_eq!(present_markdown(&mut d, false, false), None, "{md}");
            assert!(d.warnings.is_empty(), "{md}");
        }
    }

    #[test]
    fn defaults_are_a_no_op() {
        let mut d = ScrapeData {
            markdown: Some("[a](b) ![c](d)".into()),
            ..Default::default()
        };
        assert_eq!(present_markdown(&mut d, true, true), None);
        assert_eq!(d.markdown.as_deref(), Some("[a](b) ![c](d)"));
        let mut empty = ScrapeData::default();
        assert_eq!(present_markdown(&mut empty, false, false), None);
        assert!(empty.markdown.is_none());
    }

    #[test]
    fn output_is_never_longer_than_input() {
        let md =
            "[a](https://x.org/a) ![i](i.png) <a@b.c> [r][1] **[b](c)**\n\n[1]: /r\n".repeat(50);
        for (l, i) in [(false, true), (true, false), (false, false)] {
            assert!(strip_markdown(&md, l, i).unwrap().len() <= md.len());
        }
    }

    /// Linear time: 1 MiB of links (150k of them, far denser than a page) in
    /// well under a second, and twice the input in at most 2.5x the time.
    /// Ignored in debug runs; run with `--release -- --ignored`.
    #[test]
    #[ignore]
    fn time_grows_linearly() {
        fn time(md: &str, links: bool, images: bool) -> std::time::Duration {
            (0..3)
                .map(|_| {
                    let t = std::time::Instant::now();
                    let _ = strip_markdown(md, links, images);
                    t.elapsed()
                })
                .min()
                .unwrap()
        }
        // About 1 MiB at `n`, 2 MiB at `2n`.
        type Case = (&'static str, fn(usize) -> String, usize, bool, bool);
        let cases: [Case; 4] = [
            (
                "links",
                |n| "[a](b) ".repeat(n),
                (1 << 20) / 7,
                false,
                false,
            ),
            (
                "nested emphasis",
                |n| {
                    format!(
                        "{}{}{}",
                        "*".repeat(n),
                        "[a](u) ".repeat(4 * n),
                        "*".repeat(n)
                    )
                },
                (1 << 20) / 30,
                false,
                true,
            ),
            (
                "nested images",
                |n| format!("{}a{}", "![".repeat(n), "](u)".repeat(n)),
                (1 << 20) / 6,
                true,
                false,
            ),
            (
                "duplicate definitions",
                |n| format!("[a][r]\n\n{}", "[r]: /x\n".repeat(n)),
                (1 << 20) / 8,
                false,
                true,
            ),
        ];
        let dups = format!("[a][r]\n\n{}", "[r]: /x\n".repeat(131_072));
        let left = strip_markdown(&dups, false, true).unwrap();
        assert!(!left.contains("[r]:"), "{} bytes left", left.len());
        for (name, make, n, links, images) in cases {
            let one = time(&make(n), links, images);
            let two = time(&make(2 * n), links, images);
            println!("{name}: 1 MiB {one:?}, 2 MiB {two:?}");
            assert!(one.as_millis() < 1000, "{name}: {one:?}");
            assert!(
                two.as_secs_f64() <= one.as_secs_f64() * 2.5,
                "{name}: {one:?} {two:?}"
            );
        }
    }
}
