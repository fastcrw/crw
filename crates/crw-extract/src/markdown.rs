use htmd::element_handler::{HandlerResult, Handlers};
use htmd::{Element, HtmlToMarkdown};
use markup5ever_rcdom::{Node, NodeData};
use regex::Regex;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::rc::Rc;
use std::sync::LazyLock;

/// htmd with two of its handlers wrapped: `table` (padding removed) and `pre`
/// (code rendered one element per line). Every other element converts exactly
/// as `htmd::convert` would.
static CONVERTER: LazyLock<HtmlToMarkdown> = LazyLock::new(|| converter(false));

/// [`CONVERTER`] for input that is a whole document (it has a `<body>`), where
/// a `<pre>` alone in the body is a browser's view of a plain-text file (see
/// [`is_whole_document`]).
static DOCUMENT_CONVERTER: LazyLock<HtmlToMarkdown> = LazyLock::new(|| converter(true));

fn converter(document: bool) -> HtmlToMarkdown {
    HtmlToMarkdown::builder()
        .add_handler(vec!["table"], compact_table)
        .add_handler(
            vec!["pre"],
            move |handlers: &dyn Handlers, element: Element| {
                line_element_code_block(handlers, element, document)
            },
        )
        .build()
}

/// Two or more spaces closing a cell. htmd escapes a literal `|` inside a cell
/// as `&#124;`, so in its table output every `|` is a column delimiter.
static TABLE_PADDING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" {2,}\|").unwrap());
static TABLE_RULE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-{4,}").unwrap());

/// htmd pads every cell to the widest cell in its column and draws the
/// separator just as wide, so one long cell (a titled link) widens every row
/// of the table. On wide tables that padding is most of the output and eats
/// the caller's `maxLength`.
///
/// htmd only draws a GFM table for a `<table>` with a header cell that is not
/// itself inside a table cell; any other table comes back as its plain child
/// content, which can hold pipe-shaped text of its own (ASCII art in a
/// `<pre>`) and is left alone. In a drawn table only the run of pipe lines
/// that opens with the header and separator rows is rewritten, and only the
/// separator row loses dashes, so a data row of `-----` keeps its content.
fn compact_table(handlers: &dyn Handlers, element: Element) -> Option<HandlerResult> {
    let drawn = htmd_draws_table(element.node);
    let mut result = handlers.fallback(element)?;
    if !drawn || !result.markdown_translated {
        return Some(result);
    }
    let lines: Vec<&str> = result.content.split('\n').collect();
    let Some(header) = lines.iter().position(|l| is_gfm_table_line(l)) else {
        return Some(result);
    };
    if !lines
        .get(header + 1)
        .is_some_and(|l| is_gfm_separator_line(l))
    {
        return Some(result);
    }
    let mut in_table = false;
    let compacted: Vec<Cow<'_, str>> = lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            in_table = (i == header || in_table) && is_gfm_table_line(line);
            if i == header + 1 {
                TABLE_RULE_RE.replace_all(line, "---")
            } else if in_table {
                TABLE_PADDING_RE.replace_all(line, " |")
            } else {
                Cow::Borrowed(*line)
            }
        })
        .collect();
    result.content = compacted.join("\n");
    Some(result)
}

/// Mirrors the condition under which htmd 0.5's table handler draws a pipe
/// table in its default (pure) mode: a `<th>` or `<thead>` that does not
/// belong to a nested table, and no `<td>`/`<th>` ancestor.
fn htmd_draws_table(table: &Rc<Node>) -> bool {
    fn has_header(node: &Rc<Node>) -> bool {
        node.children
            .borrow()
            .iter()
            .any(|child| match element_tag(child) {
                Some("table") => false,
                Some("th" | "thead") => true,
                _ => has_header(child),
            })
    }
    !has_ancestor(table, &["td", "th"]) && has_header(table)
}

fn parent_of(node: &Node) -> Option<Rc<Node>> {
    // rcdom keeps the parent in a `Cell<Option<Weak>>`: take it to read it,
    // then put it back.
    let weak = node.parent.take();
    let parent = weak.as_ref().and_then(std::rc::Weak::upgrade);
    node.parent.set(weak);
    parent
}

fn element_tag(node: &Node) -> Option<&str> {
    match &node.data {
        NodeData::Element { name, .. } => Some(name.local.as_ref()),
        _ => None,
    }
}

/// Some sites render a code sample as one element per line inside a `<pre>`,
/// with no newline in the text and the line breaks coming only from CSS
/// (docs.unity3d.com: `<pre><div><span>line</span><span>line</span>...`).
/// htmd fences only `<pre><code>`, so such a sample came out as a single line
/// of prose. When the `<pre>` text has no newline and one `<div>` inside it
/// holds all of that text as a run of identical sibling elements, each sibling
/// becomes a line of a fenced block.
///
/// A `<pre>` with real newlines and no `<code>` inside (Sphinx/Pygments:
/// `<pre><span></span><span class="c1"># comment</span>\n...`) is code too, but
/// htmd emits it as raw lines, so `#` became a heading and indented lines were
/// split off. Its literal text is fenced instead (see [`bare_pre_text`]).
fn line_element_code_block(
    handlers: &dyn Handlers,
    element: Element,
    document: bool,
) -> Option<HandlerResult> {
    if let Some(lines) = code_lines_from_elements(element.node) {
        return Some(fenced_code_block(&lines).into());
    }
    if let Some(text) = bare_pre_text(element.node, document) {
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        return Some(fenced_code_block(&lines).into());
    }
    handlers.fallback(element)
}

/// The literal text of a multi-line `<pre>` that holds only text and inline
/// markup (Pygments spans, emphasis, `<br>`, line `<div>`s), read from its
/// text nodes so nothing in it is escaped or turned into markdown syntax
/// inside the fence. A `<br>` is a line break and a `<div>` or `<p>` its own
/// line, as a browser shows them.
///
/// `None` keeps htmd's path for anything a fence would make worse: any other
/// element inside (`<code>` gets htmd's own fence, a link or an image would
/// lose its target, a list, table or heading its structure), a `<pre>` inside
/// a table cell or a link (a fence cannot sit in a pipe-table row or in link
/// text), and a browser's view of a plain-text file ([`is_whole_document`]).
fn bare_pre_text(pre: &Rc<Node>, document: bool) -> Option<String> {
    let raw = node_text(pre);
    if !raw.contains('\n')
        || raw.trim().is_empty()
        || !holds_inline_text(pre)
        || has_ancestor(pre, &["td", "th", "a"])
        || is_whole_document(pre, document)
    {
        return None;
    }
    let mut text = String::new();
    push_pre_text(pre, &mut text);
    Some(text)
}

fn holds_inline_text(node: &Rc<Node>) -> bool {
    node.children
        .borrow()
        .iter()
        .all(|child| match element_tag(child) {
            Some(
                "span" | "b" | "strong" | "i" | "em" | "u" | "s" | "mark" | "small" | "sub" | "sup"
                | "font" | "samp" | "kbd" | "var" | "div" | "p",
            ) => holds_inline_text(child),
            Some("br") | None => true,
            Some(_) => false,
        })
}

fn push_pre_text(node: &Rc<Node>, out: &mut String) {
    for child in node.children.borrow().iter() {
        match &child.data {
            NodeData::Text { contents } => out.push_str(&contents.borrow()),
            NodeData::Element { name, .. } => match name.local.as_ref() {
                "br" => out.push('\n'),
                "div" | "p" => {
                    end_line(out);
                    push_pre_text(child, out);
                    end_line(out);
                }
                _ => push_pre_text(child, out),
            },
            _ => {}
        }
    }
}

fn end_line(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn has_ancestor(node: &Rc<Node>, tags: &[&str]) -> bool {
    let mut ancestor = parent_of(node);
    while let Some(n) = ancestor {
        if element_tag(&n).is_some_and(|t| tags.contains(&t)) {
            return true;
        }
        ancestor = parent_of(&n);
    }
    false
}

/// `<body>` holds this `<pre>` and no other element: how a browser shows a
/// plain-text or raw markdown response (Chrome: `<pre style="word-wrap:
/// break-word; white-space: pre-wrap;">`, Firefox: a bare `<pre>`). The
/// renderer reports no content type for such a page, so the shape is the only
/// sign of it. In a fragment (readability output, a `cssSelector` match) every
/// parse puts the content in a `<body>`, so there only Chrome's inline
/// `pre-wrap` tells the view from a code block that was selected alone.
// ponytail: Firefox's view (camoufox, self-host only) carries no inline style,
// so after readability it is fenced whole; nothing is lost. Upgrade: have the
// browser tiers report `document.contentType`, so `extract()` reads the page
// as plain text and this shape check can go.
fn is_whole_document(pre: &Rc<Node>, document: bool) -> bool {
    let alone = parent_of(pre).is_some_and(|body| {
        element_tag(&body) == Some("body")
            && body
                .children
                .borrow()
                .iter()
                .all(|c| element_tag(c).is_none() || Rc::ptr_eq(c, pre))
    });
    let NodeData::Element { attrs, .. } = &pre.data else {
        return false;
    };
    alone
        && (document
            || attrs
                .borrow()
                .iter()
                .any(|a| a.name.local.as_ref() == "style" && a.value.contains("pre-wrap")))
}

fn code_lines_from_elements(pre: &Rc<Node>) -> Option<Vec<String>> {
    let text = node_text(pre);
    if text.contains('\n') || text.trim().is_empty() {
        return None;
    }
    let visible = non_whitespace(&text);
    let mut stack: Vec<Rc<Node>> = pre.children.borrow().iter().rev().cloned().collect();
    while let Some(node) = stack.pop() {
        if let Some(lines) = line_run(&node)
            && non_whitespace(&lines.concat()) == visible
        {
            return Some(lines);
        }
        stack.extend(node.children.borrow().iter().rev().cloned());
    }
    None
}

/// The text of each child when `node` is a `<div>` whose content is two or
/// more element children of the same tag and class, with no text between them.
///
/// Each child must also look like a line rather than a token: a block element
/// (`<div>`, `<p>`), or an element that carries no text of its own and only
/// wraps others. A run of bare `<span>word</span>` tokens on one line of code
/// is the common highlighter shape and must stay one line.
fn line_run(node: &Rc<Node>) -> Option<Vec<String>> {
    let NodeData::Element { name, .. } = &node.data else {
        return None;
    };
    if name.local.as_ref() != "div" {
        return None;
    }
    let children = node.children.borrow();
    let mut signature = None;
    let mut lines = Vec::new();
    for child in children.iter() {
        match &child.data {
            NodeData::Text { contents } if contents.borrow().trim().is_empty() => {}
            NodeData::Element { name, attrs, .. } => {
                let class = attrs
                    .borrow()
                    .iter()
                    .find(|a| a.name.local.as_ref() == "class")
                    .map(|a| a.value.to_string());
                let sig = (name.local.to_string(), class);
                if signature.get_or_insert_with(|| sig.clone()) != &sig {
                    return None;
                }
                let is_block = matches!(name.local.as_ref(), "div" | "p");
                let has_own_text = child.children.borrow().iter().any(|c| {
                    matches!(&c.data, NodeData::Text { contents } if !contents.borrow().trim().is_empty())
                });
                if (!is_block && has_own_text) || !holds_only_text(child) {
                    return None;
                }
                lines.push(node_text(child));
            }
            NodeData::Comment { .. } => {}
            _ => return None,
        }
    }
    (lines.len() >= 2).then_some(lines)
}

/// Whether everything under `node` is text in plain wrapper or emphasis
/// elements. A link, a `<br>` or an image would lose its target or its break
/// when the line is read as text, so such a `<pre>` keeps the old path.
fn holds_only_text(node: &Rc<Node>) -> bool {
    node.children
        .borrow()
        .iter()
        .all(|child| match element_tag(child) {
            Some("span" | "div" | "p" | "code" | "b" | "strong" | "i" | "em") => {
                holds_only_text(child)
            }
            Some(_) => false,
            None => true,
        })
}

fn node_text(node: &Rc<Node>) -> String {
    let mut out = String::new();
    let mut stack = vec![Rc::clone(node)];
    while let Some(n) = stack.pop() {
        if let NodeData::Text { contents } = &n.data {
            out.push_str(&contents.borrow());
        }
        stack.extend(n.children.borrow().iter().rev().cloned());
    }
    out
}

fn non_whitespace(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn fenced_code_block(lines: &[String]) -> String {
    let lines: Vec<&str> = lines.iter().map(|l| l.trim_end()).collect();
    let start = lines.iter().position(|l| !l.is_empty()).unwrap_or(0);
    let end = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(0, |i| i + 1);
    let body = lines[start..end].join("\n");
    let longest_backtick_run = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest_backtick_run.max(2) + 1);
    format!("\n\n{fence}\n{body}\n{fence}\n\n")
}

/// Convert HTML to Markdown using htmd (turndown.js-inspired converter).
///
/// Thin wrapper over [`html_to_markdown_with`] with `normalize = false` ,
/// byte-identical to this function's historical behavior. Existing callers
/// never need to change to pick up table normalization.
pub fn html_to_markdown(html: &str) -> String {
    html_to_markdown_with(html, false)
}

/// Convert HTML to Markdown, optionally normalizing `<table>` elements first.
///
/// `normalize = false` is byte-identical to [`html_to_markdown`] (the revert
/// guarantee for `ExtractionConfig::normalize_tables`). `normalize = true`
/// expands `rowspan`/`colspan` into a flat grid (`crate::table_normalize`) and
/// uses the table-safe indented-code pass so a table nested inside a `<li>`
/// (indented 4 spaces by htmd) isn't swallowed into a fenced code block.
pub fn html_to_markdown_with(html: &str, normalize: bool) -> String {
    let html = if normalize {
        crate::table_normalize::normalize_tables(html)
    } else {
        html.to_string()
    };
    let has_body = html
        .as_bytes()
        .windows(5)
        .any(|w| w.eq_ignore_ascii_case(b"<body"));
    let converter = if has_body {
        &DOCUMENT_CONVERTER
    } else {
        &CONVERTER
    };
    let md = match converter.html_to_tree(&html) {
        Ok(tree) => {
            flatten_deep_nesting(&tree);
            code_viewers_to_pre(&tree);
            inline_card_links(&tree);
            converter.tree_to_markdown(&tree)
        }
        Err(_) => String::new(),
    };
    // Code is content: an empty anchor or a data URI inside a fence is kept.
    let md = outside_fences(&md, |prose| strip_data_uris(&strip_anchor_artifacts(prose)));
    if normalize {
        convert_indented_code_to_fenced_table_safe(&md)
    } else {
        convert_indented_code_to_fenced(&md)
    }
}

/// Source-file viewers that lay a file out one element per line, with the
/// line numbers in their own cells: (container class, line class, classes of
/// the gutter right before the container). Matched on exact class tokens.
const CODE_VIEWERS: &[(&str, &str, &[&str])] = &[
    // github.com blob view, in its virtualized and its full server render
    (
        "react-code-lines",
        "react-file-line",
        &["react-line-numbers", "react-line-numbers-no-virtualization"],
    ),
    // gist.github.com and GitHub's older blob table
    ("js-file-line-container", "blob-code", &[]),
    // Gitiles (*.googlesource.com)
    ("FileContents", "FileContents-lineContents", &[]),
];

/// Each line of a source viewer came out as its own paragraph of escaped prose
/// (`\_`, `\[`), and GitHub put a column of bare line numbers in front. In
/// every viewer of [`CODE_VIEWERS`] the line elements are taken out and a
/// `<pre><code>` holding their text, joined by newlines, goes in front of the
/// container, so htmd writes one fenced block; the gutter is dropped. Anything
/// else in the container (GitHub's "View remainder of file in raw view" link
/// on a long file, a note, an image) stays where it was, after the block. A
/// viewer with an image inside a line is left as it is.
// ponytail: GitHub server-renders only the first 1000 lines of a large file;
// the rest sits in the page's embedded JSON (`rawLines`), which cleaning drops.
// Reading that JSON is a GitHub-specific step to add if long files matter.
fn code_viewers_to_pre(document: &Rc<Node>) {
    let mut stack = vec![Rc::clone(document)];
    while let Some(node) = stack.pop() {
        let viewer = CODE_VIEWERS
            .iter()
            .find(|(container, ..)| has_class(&node, container));
        if let Some((_, line_class, gutters)) = viewer {
            let lines = descendants_with_class(&node, line_class);
            // A line holding an image would lose it when read as text.
            if !lines.is_empty() && !lines.iter().any(holds_media) {
                // A blank line is `<div>\n</div>` in GitHub's source: the
                // newline is markup formatting, not a line of its own. Blank
                // lines at the end carry nothing, and htmd would keep all but
                // one of them inside the fence.
                let text = lines
                    .iter()
                    .map(|l| node_text(l).trim_matches(['\r', '\n']).to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                if insert_code_block_before(&node, text.trim_end_matches('\n'), gutters) {
                    for line in &lines {
                        detach(line);
                    }
                }
            }
        }
        for child in node.children.borrow().iter() {
            if matches!(child.data, NodeData::Element { .. }) {
                stack.push(Rc::clone(child));
            }
        }
    }
}

fn has_class(node: &Node, class: &str) -> bool {
    let NodeData::Element { attrs, .. } = &node.data else {
        return false;
    };
    attrs
        .borrow()
        .iter()
        .any(|a| a.name.local.as_ref() == "class" && a.value.split_whitespace().any(|t| t == class))
}

/// Elements under `root` carrying `class`, in document order, not entering a
/// match (a line is never nested in a line).
fn descendants_with_class(root: &Rc<Node>, class: &str) -> Vec<Rc<Node>> {
    let mut found = Vec::new();
    let mut stack: Vec<Rc<Node>> = root.children.borrow().iter().rev().cloned().collect();
    while let Some(node) = stack.pop() {
        if has_class(&node, class) {
            found.push(node);
            continue;
        }
        stack.extend(node.children.borrow().iter().rev().cloned());
    }
    found
}

fn detach(node: &Rc<Node>) {
    if let Some(parent) = parent_of(node) {
        parent
            .children
            .borrow_mut()
            .retain(|c| !Rc::ptr_eq(c, node));
    }
}

fn new_element(like: &Node, tag: &str) -> Option<Rc<Node>> {
    let NodeData::Element { name, .. } = &like.data else {
        return None;
    };
    let mut name = name.clone();
    name.local = tag.into();
    Some(Node::new(NodeData::Element {
        name,
        attrs: std::cell::RefCell::new(Vec::new()),
        template_contents: std::cell::RefCell::new(None),
        mathml_annotation_xml_integration_point: false,
    }))
}

/// Put `<pre><code>text</code></pre>` right before `node`, and drop the
/// element before that when it carries one of `gutters` (its line numbers).
/// `false` when `node` has no parent to hold the block.
fn insert_code_block_before(node: &Rc<Node>, text: &str, gutters: &[&str]) -> bool {
    let Some(parent) = parent_of(node) else {
        return false;
    };
    let (Some(pre), Some(code)) = (new_element(node, "pre"), new_element(node, "code")) else {
        return false;
    };
    let text = Node::new(NodeData::Text {
        contents: std::cell::RefCell::new(text.into()),
    });
    text.parent.set(Some(Rc::downgrade(&code)));
    code.children.borrow_mut().push(text);
    code.parent.set(Some(Rc::downgrade(&pre)));
    pre.children.borrow_mut().push(code);
    pre.parent.set(Some(Rc::downgrade(&parent)));
    let mut siblings = parent.children.borrow_mut();
    let Some(i) = siblings.iter().position(|c| Rc::ptr_eq(c, node)) else {
        return false;
    };
    let previous = siblings[..i]
        .iter()
        .rposition(|c| matches!(c.data, NodeData::Element { .. }));
    let at = match previous {
        Some(p) if gutters.iter().any(|g| has_class(&siblings[p], g)) => {
            siblings.remove(p);
            i - 1
        }
        _ => i,
    };
    siblings.insert(at, pre);
    true
}

/// Whether anything under `node` is an element that carries content without
/// text (an image, a frame).
fn holds_media(node: &Rc<Node>) -> bool {
    let mut stack: Vec<Rc<Node>> = node.children.borrow().iter().cloned().collect();
    while let Some(n) = stack.pop() {
        if matches!(
            element_tag(&n),
            Some(
                "img"
                    | "svg"
                    | "picture"
                    | "video"
                    | "audio"
                    | "iframe"
                    | "object"
                    | "embed"
                    | "canvas"
            )
        ) {
            return true;
        }
        stack.extend(n.children.borrow().iter().cloned());
    }
    false
}

/// Deepest element level handed to htmd. Chromium's HTML parser caps the DOM
/// at the same depth, so a page rendered through Chrome already has this shape.
const MAX_ELEMENT_DEPTH: usize = 512;

/// Move every element nested below [`MAX_ELEMENT_DEPTH`] up to that level as a
/// following sibling, in document order.
///
/// htmd walks the tree recursively. A page nested a few thousand levels deep
/// overflows the thread stack, and a stack overflow aborts the process, every
/// request in flight with it. XML served as HTML gets there easily: the parser
/// ignores the slash on an unknown `<x/>`, so each one opens an element that
/// never closes. Trees within the cap are left untouched. Past the cap the
/// formatting degrades (a moved `<li>` sits outside its list, a moved `<span>`
/// outside its link), the way a browser renders such a page; the text and
/// its order are kept.
fn flatten_deep_nesting(document: &Rc<Node>) {
    let mut stack = vec![(Rc::clone(document), 0usize)];
    while let Some((node, depth)) = stack.pop() {
        if depth + 1 == MAX_ELEMENT_DEPTH {
            hoist_grandchildren(&node);
            continue;
        }
        for child in node.children.borrow().iter() {
            if matches!(child.data, NodeData::Element { .. }) {
                stack.push((Rc::clone(child), depth + 1));
            }
        }
    }
}

/// Rebuild `parent`'s children so none of them has an element child. A child
/// keeps its leading text; from its first element child on, the rest moves up
/// right after it (and is flattened the same way), so text order never
/// changes. Each node moves at most once: O(n).
fn hoist_grandchildren(parent: &Rc<Node>) {
    let old = std::mem::take(&mut *parent.children.borrow_mut());
    let mut pending: Vec<Rc<Node>> = old.into_iter().rev().collect();
    let mut kept = Vec::with_capacity(pending.len());
    while let Some(child) = pending.pop() {
        {
            let mut grand = child.children.borrow_mut();
            let first_element = grand
                .iter()
                .position(|g| matches!(g.data, NodeData::Element { .. }));
            if let Some(i) = first_element {
                pending.extend(grand.split_off(i).into_iter().rev());
            }
        }
        child.parent.set(Some(Rc::downgrade(parent)));
        kept.push(child);
    }
    *parent.children.borrow_mut() = kept;
}

/// Most text a link may hold and still count as a card (see
/// [`inline_card_links`]). A link around a whole article stays as it is.
const CARD_LINK_MAX_CHARS: usize = 600;

/// Elements htmd writes as blocks of their own.
const CARD_BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "center",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "legend",
    "li",
    "main",
    "menu",
    "menuitem",
    "nav",
    "ol",
    "optgroup",
    "option",
    "p",
    "search",
    "section",
    "summary",
    "ul",
];

/// A link around block content (a card: image, heading, summary, date) came
/// out of htmd as several paragraphs inside `[...]`. A blank line ends a
/// CommonMark paragraph, so that was no link at all: renderers showed the raw
/// brackets and [`crate::md_links`] could not resolve its destination.
///
/// Each card link (see [`is_card_link`]) gets its block elements replaced by
/// their children between two spaces, and `<br>`/`<hr>` by a space, so htmd
/// writes the link on one line, and the link itself goes into a `<div>` so
/// neighbouring cards stay on lines of their own. Every word stays; only the
/// block markup inside the link goes. Iterative, like
/// [`flatten_deep_nesting`]; the literal text of `<pre>` and `<textarea>` is
/// not entered.
fn inline_card_links(document: &Rc<Node>) {
    let mut stack = vec![Rc::clone(document)];
    while let Some(node) = stack.pop() {
        if is_card_link(&node) {
            unwrap_blocks(&node);
            wrap_in_div(&node);
            continue;
        }
        if matches!(element_tag(&node), Some("pre" | "textarea")) {
            continue;
        }
        for child in node.children.borrow().iter() {
            if matches!(child.data, NodeData::Element { .. }) {
                stack.push(Rc::clone(child));
            }
        }
    }
}

/// An HTML `<a href>` with a block element inside, no `<a>`, `<pre>` or
/// `<table>` inside, and text longer than a menu label but at most
/// [`CARD_LINK_MAX_CHARS`] non-space characters (a link around a whole
/// article keeps its paragraphs).
///
/// A label-sized card (`TVs` / `120 products`) is left as it was: on one line
/// it reads as a menu entry to [`crate::quality::strip_nav_lines`], which
/// would drop a grid of them under `onlyMainContent`.
fn is_card_link(node: &Rc<Node>) -> bool {
    let NodeData::Element { name, attrs, .. } = &node.data else {
        return false;
    };
    if name.local.as_ref() != "a"
        || name.ns.as_ref() != "http://www.w3.org/1999/xhtml"
        || !attrs
            .borrow()
            .iter()
            .any(|a| a.name.local.as_ref() == "href")
    {
        return false;
    }
    // `text` reads the card as htmd will write it on one line: text nodes
    // joined as they are (`19<sup>99</sup>` stays one token), a space at each
    // block or `<br>` boundary.
    let (mut chars, mut has_block, mut text) = (0usize, false, String::new());
    let mut stack: Vec<Rc<Node>> = node.children.borrow().iter().rev().cloned().collect();
    while let Some(next) = stack.pop() {
        match &next.data {
            NodeData::Text { contents } => {
                let contents = contents.borrow();
                chars += contents.chars().filter(|c| !c.is_whitespace()).count();
                if chars > CARD_LINK_MAX_CHARS {
                    return false;
                }
                text.push_str(&contents);
            }
            NodeData::Element { name, .. } => match name.local.as_ref() {
                "a" | "pre" | "table" | "textarea" => return false,
                "br" | "hr" => text.push(' '),
                tag if CARD_BLOCK_TAGS.contains(&tag) => {
                    has_block = true;
                    text.push(' ');
                    // A space after the block too, once its children are read.
                    stack.push(space_node());
                }
                _ => {}
            },
            _ => {}
        }
        stack.extend(next.children.borrow().iter().rev().cloned());
    }
    has_block
        && (chars > crate::quality::CHROME_MAX_VISIBLE
            || crate::quality::label_tokens(&text) > crate::quality::CHROME_MAX_WORDS)
}

/// Put `link` alone in a new `<div>` at its place, so htmd starts and ends a
/// block around it.
fn wrap_in_div(link: &Rc<Node>) {
    let Some(parent) = parent_of(link) else {
        return;
    };
    let NodeData::Element { name, .. } = &link.data else {
        return;
    };
    let mut div_name = name.clone();
    div_name.local = "div".into();
    let div = Node::new(NodeData::Element {
        name: div_name,
        attrs: std::cell::RefCell::new(Vec::new()),
        template_contents: std::cell::RefCell::new(None),
        mathml_annotation_xml_integration_point: false,
    });
    let mut siblings = parent.children.borrow_mut();
    let Some(i) = siblings.iter().position(|c| Rc::ptr_eq(c, link)) else {
        return;
    };
    siblings[i] = Rc::clone(&div);
    div.parent.set(Some(Rc::downgrade(&parent)));
    link.parent.set(Some(Rc::downgrade(&div)));
    div.children.borrow_mut().push(Rc::clone(link));
}

fn unwrap_blocks(link: &Rc<Node>) {
    let mut parents = vec![Rc::clone(link)];
    while let Some(parent) = parents.pop() {
        let old = std::mem::take(&mut *parent.children.borrow_mut());
        let mut pending: Vec<Rc<Node>> = old.into_iter().rev().collect();
        let mut kept = Vec::with_capacity(pending.len());
        while let Some(child) = pending.pop() {
            match element_tag(&child) {
                Some("br" | "hr") => kept.push(space_node()),
                Some(tag) if CARD_BLOCK_TAGS.contains(&tag) => {
                    let grand = std::mem::take(&mut *child.children.borrow_mut());
                    kept.push(space_node());
                    pending.push(space_node());
                    pending.extend(grand.into_iter().rev());
                }
                Some(_) => {
                    parents.push(Rc::clone(&child));
                    kept.push(child);
                }
                None => kept.push(child),
            }
        }
        for child in &kept {
            child.parent.set(Some(Rc::downgrade(&parent)));
        }
        *parent.children.borrow_mut() = kept;
    }
}

fn space_node() -> Rc<Node> {
    Node::new(NodeData::Text {
        contents: std::cell::RefCell::new(" ".into()),
    })
}

/// One markdown link or image.
static LINK_OR_IMAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!?\[[^\]]*\]\([^)]*\)").unwrap());

/// What must remain once the links are removed from a menu entry: exactly one
/// bullet or ordered-list marker, and whitespace. A `#`, a `|` or any prose
/// means the line carries content of its own, and an empty residue means a
/// standalone link, which can just as easily be a paragraph.
static NAV_RESIDUE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([*+\-]|\d+[.)])\s*$").unwrap());

/// Shortest line that may be dropped as a repeat.
const MIN_DEDUP_LINE_LEN: usize = 30;

/// How many repeated entries must sit together before the run counts as a
/// repeated menu rather than a coincidence.
const MIN_REPEATED_RUN: usize = 2;

/// Drop verbatim repeats of navigation lines.
///
/// Responsive templates ship a mobile and a desktop copy of the same nav, and
/// mega-menus repeat their whole link list in every dropdown, so one menu entry
/// can appear six or more times. Only lines that are **nothing but** links plus
/// a list marker qualify, which is the shape a menu entry takes; a heading, a
/// table row, a paragraph or a line of code is never touched, however often it
/// repeats. The first occurrence always survives.
///
/// Applied only when the caller asked for main content, with
/// `onlyMainContent: false` they asked for the document as it is.
pub fn drop_repeated_nav_lines(md: &str) -> String {
    let lines: Vec<&str> = md.lines().collect();

    // Pass 1: find the menu-shaped lines, note where each text first appeared,
    // and mark the later occurrences.
    let mut first_at: HashMap<&str, usize> = HashMap::new();
    let mut shaped = vec![false; lines.len()];
    let mut repeat = vec![false; lines.len()];
    let mut fence = None;
    for (i, line) in lines.iter().enumerate() {
        if fence_boundary(&mut fence, line) {
            continue;
        }
        if fence.is_some() || line.trim().len() < MIN_DEDUP_LINE_LEN {
            continue;
        }
        let residue = LINK_OR_IMAGE_RE.replace_all(line, "");
        // `replace_all` returning Borrowed means nothing matched: the line holds
        // no link at all, so it is not a menu entry however much it looks like
        // one (a `-----` rule leaves the same residue).
        let has_link = matches!(residue, std::borrow::Cow::Owned(_));
        if !has_link || !NAV_RESIDUE_RE.is_match(&residue) {
            continue;
        }
        shaped[i] = true;
        // Keyed on the untrimmed line, so a nested entry and a top-level one
        // stay distinct.
        match first_at.entry(line) {
            Entry::Occupied(_) => repeat[i] = true,
            Entry::Vacant(slot) => {
                slot.insert(i);
            }
        }
    }

    // The next menu-shaped line, looking past blanks only. A line of prose ends
    // the block.
    let next_shaped = |from: usize| {
        lines
            .iter()
            .enumerate()
            .skip(from + 1)
            .find(|(j, l)| shaped[*j] || !l.trim().is_empty())
            .filter(|(j, _)| shaped[*j])
            .map(|(j, _)| j)
    };

    // Pass 2: drop a repeat only where the whole block genuinely repeated ,
    // at least two entries in a row, in the same order they first appeared.
    // A lone repeat, or two entries that merely happen to sit together now, is
    // a real cross-listing (the same item catalogued under two categories) and
    // is kept.
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if !repeat[i] {
            kept.push(lines[i]);
            i += 1;
            continue;
        }
        let mut end = i;
        let mut run: Vec<usize> = Vec::new();
        while end < lines.len() && (repeat[end] || lines[end].trim().is_empty()) {
            if repeat[end] {
                run.push(end);
            }
            end += 1;
        }
        // Trailing blanks belong to whatever follows, not to the run.
        while end > i && lines[end - 1].trim().is_empty() {
            end -= 1;
        }
        let ordered_as_first_seen = run.windows(2).all(|w| {
            first_at
                .get(lines[w[0]])
                .and_then(|&at| next_shaped(at))
                .is_some_and(|j| lines[j] == lines[w[1]])
        });
        if run.len() < MIN_REPEATED_RUN || !ordered_as_first_seen {
            kept.extend_from_slice(&lines[i..end]);
        }
        i = end;
    }

    let mut out = kept.join("\n");
    if md.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// What an accessibility skip link says. Matched against a whole line only,
/// case-folded, so prose that mentions one is never touched.
const SKIP_PHRASES: [&str; 6] = [
    "skip to content",
    "skip to main content",
    "skip to navigation",
    "skip navigation",
    "skip to search",
    "jump to content",
];

/// Skip links open the page; only this many leading non-blank lines are
/// checked, so a list of example link texts in an accessibility article
/// further down is never touched.
/// ponytail: fixed window; widen it if a site renders its skip links lower.
const SKIP_LINK_WINDOW: usize = 10;

/// `[text](#fragment)`: a link to a place on the same page.
static FRAGMENT_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[([^\]]+)\]\(#[^)\s]*\)$").unwrap());

/// A line that is only a skip link: `[Skip to main content](#main)`, or the
/// bare phrase when the link came through as text. A list marker is allowed.
fn is_skip_line(line: &str) -> bool {
    let t = line.trim();
    let t = LIST_ITEM_RE
        .find(t)
        .map_or(t, |m| t[m.end()..].trim_start());
    let text = FRAGMENT_LINK_RE
        .captures(t)
        .and_then(|c| c.get(1))
        .map_or(t, |m| m.as_str());
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    SKIP_PHRASES.contains(&text.to_lowercase().as_str())
}

/// Drop accessibility skip links ("Skip to main content"). They sit at the top
/// of the page, hidden until a keyboard user focuses them, and are never
/// content. They reach the markdown through whichever extraction rung wins, so
/// this runs on the result, over the first `SKIP_LINK_WINDOW` non-blank lines
/// only. Fenced code is left alone, and the blank lines a
/// dropped line leaves behind collapse to one.
///
/// Applied only when the caller asked for main content, like
/// [`drop_repeated_nav_lines`].
pub fn drop_skip_links(md: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut fence = None;
    let mut after_drop = false;
    let mut seen = 0;
    for line in md.lines() {
        let blank = line.trim().is_empty();
        seen += usize::from(!blank);
        if fence_boundary(&mut fence, line) || fence.is_some() {
            kept.push(line);
            after_drop = false;
            continue;
        }
        if seen <= SKIP_LINK_WINDOW && is_skip_line(line) {
            after_drop = true;
            continue;
        }
        if after_drop && blank && kept.last().is_none_or(|l| l.trim().is_empty()) {
            continue;
        }
        after_drop = after_drop && blank;
        kept.push(line);
    }
    // A dropped last line leaves the blank line before it at the end.
    if after_drop {
        while kept.last().is_some_and(|l| l.trim().is_empty()) {
            kept.pop();
        }
    }
    let mut out = kept.join("\n");
    if md.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// `f` applied to each run of lines outside backtick fences; fenced lines,
/// fence markers included, are kept byte for byte.
pub(crate) fn outside_fences(md: &str, f: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(md.len());
    let mut prose = String::new();
    let mut fence = None;
    for line in md.split_inclusive('\n') {
        if fence_boundary(&mut fence, line) || fence.is_some() {
            if !prose.is_empty() {
                out.push_str(&f(&std::mem::take(&mut prose)));
            }
            out.push_str(line);
        } else {
            prose.push_str(line);
        }
    }
    if !prose.is_empty() {
        out.push_str(&f(&prose));
    }
    out
}

/// Whether `line` opens or closes a backtick fence, tracking the open fence's
/// length in `open`. As in CommonMark, a fence of N backticks closes only on a
/// run of at least N, so the ``` lines of a sample inside a ```` fence are
/// content (a fenced README in a `<pre>`). Text after the closing run is
/// tolerated: htmd writes a copy button left in the `<pre>` there (`` ```Copy``).
pub(crate) fn fence_boundary(open: &mut Option<usize>, line: &str) -> bool {
    let t = line.trim();
    // htmd puts a list item's first block on its marker line: `1.  ```` opens.
    let t = LIST_ITEM_RE
        .find(t)
        .map_or(t, |m| t[m.end()..].trim_start());
    let run = t.len() - t.trim_start_matches('`').len();
    if run < 3 {
        return false;
    }
    match *open {
        // CommonMark: a backtick fence's info string holds no backtick, so a
        // list item that starts with inline code (`` ``` x `` ```) opens nothing.
        None if t[run..].contains('`') => return false,
        None => *open = Some(run),
        Some(n) if run >= n => *open = None,
        Some(_) => return false,
    }
    true
}

/// A markdown list item at any indent depth: `* x`, `    - x`, `\t1. x`.
/// htmd indents nested `<ul>`/`<ol>` items by exactly 4 spaces, which is also
/// the indented-code-block marker, so nested menus, sitemaps and multi-level
/// footers must not be mistaken for code.
static LIST_ITEM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ \t]*([*+\-]|\d+[.)])\s").unwrap());

/// Convert 4-space indented code blocks to fenced (```) code blocks.
/// Fenced blocks are unambiguous and easier for RAG pipelines to parse.
fn convert_indented_code_to_fenced(md: &str) -> String {
    convert_indented_code_to_fenced_impl(md, false)
}

/// Table-safe variant of [`convert_indented_code_to_fenced`]: a 4-space
/// indented line that is a GFM pipe-table row or separator (`| --- |`) is
/// dedented and passed through as-is instead of being folded into a fenced
/// code block. htmd indents block content inside a `<li>` by exactly 4 spaces
/// (`ul_bullet_spacing: 3` + 1), so a table normalized inside a list item
/// would otherwise come out as a fenced block full of literal pipe text.
fn convert_indented_code_to_fenced_table_safe(md: &str) -> String {
    convert_indented_code_to_fenced_impl(md, true)
}

fn convert_indented_code_to_fenced_impl(md: &str, table_safe: bool) -> String {
    let mut result = String::with_capacity(md.len());
    let mut code_lines: Vec<&str> = Vec::new();
    let mut fence = None;
    // Whether the last non-blank line before the current indented run was a
    // list item. Only then can the run be list continuation rather than code.
    let mut after_list_item = false;
    let mut run_continues_list = false;

    let lines: Vec<&str> = md.lines().collect();
    let table_lines = if table_safe {
        indented_table_line_flags(&lines)
    } else {
        vec![false; lines.len()]
    };

    for (idx, line) in lines.iter().copied().enumerate() {
        // Track existing fenced code blocks to avoid double-fencing.
        if fence_boundary(&mut fence, line) {
            if !code_lines.is_empty() {
                flush_code_block(&mut result, &mut code_lines, run_continues_list);
            }
            after_list_item = false;
            result.push_str(line);
            result.push('\n');
            continue;
        }

        if fence.is_some() {
            result.push_str(line);
            result.push('\n');
            continue;
        }

        let is_code_indent = line.starts_with("    ") || line.starts_with('\t');
        let is_blank = line.trim().is_empty();

        if is_code_indent {
            if table_lines[idx] {
                if !code_lines.is_empty() {
                    flush_code_block(&mut result, &mut code_lines, run_continues_list);
                }
                result.push_str(dedent_code_indent(line).unwrap_or(line));
                result.push('\n');
                continue;
            }

            if code_lines.is_empty() {
                run_continues_list = after_list_item;
            }
            code_lines.push(line);
        } else if is_blank && !code_lines.is_empty() {
            code_lines.push("");
        } else {
            if !code_lines.is_empty() {
                flush_code_block(&mut result, &mut code_lines, run_continues_list);
            }
            if !is_blank {
                after_list_item = LIST_ITEM_RE.is_match(line);
            }
            result.push_str(line);
            result.push('\n');
        }
    }

    if !code_lines.is_empty() {
        flush_code_block(&mut result, &mut code_lines, run_continues_list);
    }

    // Match original trailing newline behavior.
    if result.ends_with('\n') && !md.ends_with('\n') {
        result.pop();
    }

    result
}

/// A GFM pipe-table row (`| a | b |`), including a separator row
/// (`| --- | :-: |`), which also starts and ends with `|`.
fn is_gfm_table_line(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 2 && t.starts_with('|') && t.ends_with('|')
}

/// A GFM header separator row: `|` delimited, made only of dashes, colons,
/// pipes and spaces, and carrying at least one dash.
fn is_gfm_separator_line(line: &str) -> bool {
    let t = line.trim();
    is_gfm_table_line(t)
        && t.contains('-')
        && t[1..t.len() - 1]
            .chars()
            .all(|c| matches!(c, '-' | ':' | '|' | ' ' | '\t'))
}

fn dedent_code_indent(line: &str) -> Option<&str> {
    line.strip_prefix("    ")
        .or_else(|| line.strip_prefix('\t'))
}

/// Mark the indented lines that belong to a real pipe table, so the
/// indented-code pass can pass them through instead of fencing them.
///
/// A run only counts as a table when it has at least two consecutive pipe
/// lines AND one of them is a header separator. A single pipe-looking line
/// inside genuine indented code (`    | 0 | 1 |` in an ASCII diagram) would
/// otherwise split that code block into three pieces.
fn indented_table_line_flags(lines: &[&str]) -> Vec<bool> {
    let is_indented_pipe = |line: &str| dedent_code_indent(line).is_some_and(is_gfm_table_line);

    let mut flags = vec![false; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        if !is_indented_pipe(lines[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && is_indented_pipe(lines[i]) {
            i += 1;
        }
        let run = &lines[start..i];
        if run.len() >= 2
            && run
                .iter()
                .filter_map(|l| dedent_code_indent(l))
                .any(is_gfm_separator_line)
        {
            flags[start..i].fill(true);
        }
    }
    flags
}

fn flush_code_block(result: &mut String, code_lines: &mut Vec<&str>, continues_list: bool) {
    let had_trailing_blank = code_lines.last() == Some(&"");
    while code_lines.last() == Some(&"") {
        code_lines.pop();
    }
    if code_lines.is_empty() {
        return;
    }

    // An indented run that continues a list and holds list items is a nested
    // list, not code. Emit it untouched, fencing it would strip the markers and
    // destroy the list. Both conditions are needed: a genuine code block can
    // contain a line that looks like a list item, but it will not follow one.
    if continues_list && code_lines.iter().any(|l| LIST_ITEM_RE.is_match(l)) {
        for line in code_lines.iter() {
            result.push_str(line);
            result.push('\n');
        }
        // Keep the blank line that ended the list, or the next paragraph
        // becomes a lazy continuation of the last nested item.
        if had_trailing_blank {
            result.push('\n');
        }
        code_lines.clear();
        return;
    }

    result.push_str("```\n");
    for line in code_lines.iter() {
        let stripped = line
            .strip_prefix("    ")
            .or_else(|| line.strip_prefix('\t'))
            .unwrap_or(line);
        result.push_str(stripped);
        result.push('\n');
    }
    result.push_str("```\n");
    code_lines.clear();
}

/// Strip markdown images with data: URIs (base64 blobs) as a safety net
/// for cases where clean.rs didn't run (e.g. onlyMainContent: false + rawHtml format).
fn strip_data_uris(md: &str) -> String {
    static DATA_URI_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"!\[[^\]]*\]\(data:[^)]{10,}\)").unwrap());
    DATA_URI_RE.replace_all(md, "").to_string()
}

/// Remove empty anchors and decorative linked pilcrows from headings.
fn strip_anchor_artifacts(md: &str) -> String {
    static EMPTY_ANCHOR_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\[\]\(#[^)]*\)"#).unwrap());
    static HEADING_PILCROW_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)^(#{1,6}[^\r\n]*?)[ \t]*\[¶\]\(#[^)\r\n]*\)[ \t]*$"#).unwrap()
    });

    let without_empty = EMPTY_ANCHOR_RE.replace_all(md, "");
    HEADING_PILCROW_RE
        .replace_all(&without_empty, "$1")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Preorder `(depth, label)` of every node, iterative so it works on the
    /// deep fixtures too.
    fn shape(document: &Rc<Node>) -> Vec<(usize, String)> {
        let mut out = Vec::new();
        let mut stack = vec![(Rc::clone(document), 0usize)];
        while let Some((node, depth)) = stack.pop() {
            let label = match &node.data {
                NodeData::Element { name, .. } => name.local.to_string(),
                NodeData::Text { contents } => format!("#{}", contents.borrow()),
                _ => String::new(),
            };
            out.push((depth, label));
            for child in node.children.borrow().iter().rev() {
                stack.push((Rc::clone(child), depth + 1));
            }
        }
        out
    }

    fn nested_divs(depth: usize) -> String {
        format!(
            "<html><body><p>top text</p>{}<p>inner text</p>{}<p>bottom text</p></body></html>",
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        )
    }

    #[test]
    fn deep_nesting_converts_without_overflowing_the_stack() {
        let md = html_to_markdown(&nested_divs(5_000));
        for text in ["top text", "inner text", "bottom text"] {
            assert!(md.contains(text), "{text} missing: {md:?}");
        }
    }

    #[test]
    fn xml_served_as_html_keeps_every_value_in_order() {
        let mut html = String::from("<html><body><p>start of filing</p>");
        for i in 0..30_000 {
            html.push_str(&format!("<fact id=\"f{i}\"/>value {i} "));
        }
        html.push_str("<p>end of filing</p></body></html>");
        let md = html_to_markdown(&html);
        // Every value, each exactly once, in document order.
        fn take<'a>(rest: &mut &'a str, s: &str) {
            let r: &'a str = rest;
            let at = r
                .find(s)
                .unwrap_or_else(|| panic!("{s:?} missing or out of order"));
            *rest = &r[at + s.len()..];
        }
        let mut rest = md.as_str();
        take(&mut rest, "start of filing");
        for i in 0..30_000 {
            take(&mut rest, &format!("value {i}"));
            // The next character ends the number: `value 2999` is not `value 29990`.
            assert!(
                !rest.starts_with(|c: char| c.is_ascii_digit()),
                "value {i} is a prefix of {rest:.20}"
            );
        }
        take(&mut rest, "end of filing");
        assert_eq!(md.matches("value ").count(), 30_000);
    }

    /// Elements with their own htmd handler spend more stack per level than a
    /// `div`. At the cap each must still fit a 2 MiB thread, the size of a
    /// tokio worker and blocking thread, in the release build that ships.
    /// Debug frames are about 3x larger, so a debug run gets twice the budget:
    /// measured on macOS arm64 at the cap, the worst case needs about 780 KiB
    /// in release and 2,070 KiB in debug, which a 2 MiB debug budget does not
    /// hold. Removing or raising the cap still fails both.
    #[test]
    fn handler_elements_at_the_cap_fit_a_worker_stack() {
        let stack = if cfg!(debug_assertions) {
            4 << 20
        } else {
            2 << 20
        };
        let cases = [
            ("<blockquote>", "</blockquote>"),
            ("<ul><li>", "</li></ul>"),
            ("<ol><li>", "</li></ol>"),
            ("<table><tr><td>", "</td></tr></table>"),
            ("<b>", "</b>"),
            // A bare `<a>` closes the open one; a table cell lets them nest.
            ("<a href=\"/x\"><table><tr><td>", "</td></tr></table></a>"),
            ("<pre><code>", "</code></pre>"),
        ];
        for (open, close) in cases {
            let html = format!(
                "<html><body>{}<p>inner text</p>{}</body></html>",
                open.repeat(2_000),
                close.repeat(2_000)
            );
            let md = std::thread::Builder::new()
                .stack_size(stack)
                .spawn(move || html_to_markdown(&html))
                .unwrap()
                .join()
                .unwrap();
            assert!(md.contains("inner text"), "{open}: {md:.200}");
        }
    }

    #[test]
    fn flatten_keeps_text_after_a_child_element_in_order() {
        let html = format!(
            "<html><body>{}<div>x<div>y</div>z<div>w</div>v</div>{}</body></html>",
            "<div>".repeat(MAX_ELEMENT_DEPTH),
            "</div>".repeat(MAX_ELEMENT_DEPTH)
        );
        let tree = CONVERTER.html_to_tree(&html).unwrap();
        flatten_deep_nesting(&tree);
        let texts: Vec<String> = shape(&tree)
            .into_iter()
            .filter(|(_, l)| l.starts_with('#'))
            .map(|(_, l)| l)
            .collect();
        assert_eq!(texts, ["#x", "#y", "#z", "#w", "#v"]);
        let md = html_to_markdown(&html);
        let order: Vec<usize> = ["x", "y", "z", "w", "v"]
            .iter()
            .map(|t| md.find(t).unwrap())
            .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{md:?}");
    }

    #[test]
    fn flatten_caps_depth_and_keeps_text_order() {
        let tree = CONVERTER.html_to_tree(&nested_divs(2_000)).unwrap();
        let texts = |s: &[(usize, String)]| -> Vec<String> {
            s.iter()
                .filter(|(_, l)| l.starts_with('#'))
                .map(|(_, l)| l.clone())
                .collect()
        };
        let before = shape(&tree);
        flatten_deep_nesting(&tree);
        let after = shape(&tree);
        let deepest_element = after
            .iter()
            .filter(|(_, l)| !l.is_empty() && !l.starts_with('#'))
            .map(|(d, _)| *d)
            .max();
        assert_eq!(deepest_element, Some(MAX_ELEMENT_DEPTH));
        assert_eq!(texts(&before), texts(&after));
        assert_eq!(before.len(), after.len());
    }

    #[test]
    fn flatten_leaves_trees_within_the_cap_untouched() {
        let html = format!(
            "<html><body><ul><li>one <b>two</b> three</li></ul>{}<p>x</p>{}</body></html>",
            "<div>".repeat(MAX_ELEMENT_DEPTH - 3),
            "</div>".repeat(MAX_ELEMENT_DEPTH - 3)
        );
        let tree = CONVERTER.html_to_tree(&html).unwrap();
        let before = shape(&tree);
        flatten_deep_nesting(&tree);
        assert_eq!(before, shape(&tree));
    }

    #[test]
    fn converts_basic_html() {
        let html = "<h1>Title</h1><p>Paragraph with <strong>bold</strong> text.</p>";
        let md = html_to_markdown(html);
        assert!(md.contains("# Title"));
        assert!(md.contains("**bold**"));
    }

    #[test]
    fn strips_pilcrow_from_headers() {
        let html = r##"<h2>Section <a href="#section">¶</a></h2>"##;
        let md = html_to_markdown(html);
        assert!(!md.contains('\u{00b6}'));
        assert!(md.contains("Section"));
    }

    #[test]
    fn preserves_section_sign_in_body_prose() {
        // Regression: `strip_anchor_artifacts` ran `.replace(" §", "")` over the
        // whole document, so a statutory citation lost both the sigil and the
        // space before it. Section signs are load-bearing in legal content.
        let md = html_to_markdown("<p>See § 230 of the CDA for details.</p>");
        assert!(
            md.contains("§ 230"),
            "statutory citation must survive extraction, got {md:?}"
        );

        let de = html_to_markdown("<p>Nach § 1 BGB gilt das.</p>");
        assert!(
            de.contains("§ 1 BGB"),
            "German statutory citation must survive extraction, got {de:?}"
        );
    }

    #[test]
    fn preserves_a_decorative_sigil_that_is_not_an_anchor_link() {
        // Pins the trade-off this behaviour accepts. A site that renders a
        // headerlink as a bare span rather than an anchor keeps its sigil,
        // because after conversion it is indistinguishable from content. This
        // test exists so the fix is not "corrected" by reinstating a
        // document-wide replace, which is what destroyed `§ 230` in prose.
        let md = html_to_markdown(r##"<h2>Section <span class="anchor">¶</span></h2>"##);
        assert!(
            md.contains('\u{00b6}'),
            "a sigil outside a fragment anchor is content, not an artifact, got {md:?}"
        );
    }

    #[test]
    fn preserves_pilcrow_in_body_prose() {
        // Same class: a pilcrow discussed as content, not used as a headerlink.
        let md = html_to_markdown("<p>The pilcrow ¶ marks a paragraph break.</p>");
        assert!(
            md.contains("pilcrow ¶ marks"),
            "a pilcrow in prose must survive extraction, got {md:?}"
        );
    }

    #[test]
    fn strips_only_heading_pilcrow_links() {
        let input = "## Heading [¶](#heading)\n\n[¶](#body)\n\nSee [¶](#para12) 12.\n\n[](#empty)";
        let result = strip_anchor_artifacts(input);
        assert!(!result.contains("[](#"));
        assert!(result.contains("## Heading\n"));
        assert!(result.contains("[¶](#body)"));
        assert!(result.contains("See [¶](#para12) 12."));
    }

    #[test]
    fn nested_lists_are_not_fenced_as_code() {
        // htmd indents nested list items by 4 spaces, which used to be read as
        // an indented code block, every dropdown menu came back as ``` (#365).
        let html = "<ul><li>Company<ul><li><a href=\"/about\">About</a></li>\
                    <li><a href=\"/awards\">Awards</a></li></ul></li></ul>";
        let md = html_to_markdown(html);
        assert!(!md.contains("```"), "nested list got fenced: {md}");
        assert!(md.contains("About"), "list content lost: {md}");
        assert!(md.contains("*   [Awards]"), "list markers lost: {md}");
    }

    #[test]
    fn paragraph_after_nested_list_stays_separate() {
        let html = "<ul><li>Install dependencies<ul><li>Python 3.12</li><li>Node 22</li></ul></li></ul>\
                    <p>Then run the installer.</p>";
        let md = html_to_markdown(html);
        assert!(
            md.contains("    *   Node 22\n\nThen run the installer."),
            "paragraph glued to the nested list: {md}"
        );
    }

    #[test]
    fn genuine_indented_code_still_gets_fenced() {
        let input = "Intro paragraph\n\n    let x = 1;\n    let y = 2;\n\nOutro";
        let result = convert_indented_code_to_fenced(input);
        assert!(result.contains("```"), "code lost its fence: {result}");
        assert!(result.contains("let x = 1;"), "code body lost: {result}");
        assert!(
            !result.contains("    let x = 1;"),
            "indent should be stripped inside the fence: {result}"
        );
    }

    #[test]
    fn drops_repeated_nav_blocks_only() {
        let nav1 = "*   [Where to buy our tiles](https://example.com/where-to-buy/)";
        let nav2 = "*   [Exclusive showrooms near you](https://example.com/showrooms/)";
        let heading = "## Technical specification of the product";
        let row = "| Porcelain Matt | 30x120CM | Stair Tiles | Residential |";
        let prose = "Matt tiles offer a sophisticated, non-shiny surface finish.";
        let input = format!(
            "{nav1}\n{nav2}\n\n{heading}\n\n{row}\n\n{prose}\n\n{nav1}\n{nav2}\n\n{heading}\n\n{row}\n\n{prose}\n"
        );
        let result = drop_repeated_nav_lines(&input);

        assert_eq!(result.matches(nav1).count(), 1, "nav repeat kept: {result}");
        assert_eq!(result.matches(nav2).count(), 1, "nav repeat kept: {result}");
        // Everything that carries content of its own keeps every occurrence:
        // a repeated table row is a second record, not a duplicate menu.
        assert_eq!(result.matches(heading).count(), 2, "heading lost: {result}");
        assert_eq!(result.matches(row).count(), 2, "table row lost: {result}");
        assert_eq!(result.matches(prose).count(), 2, "prose lost: {result}");
    }

    #[test]
    fn keeps_a_lone_repeated_entry() {
        // One link repeated on its own is more likely a genuine cross-listing
        // (the same item catalogued under two categories) than a menu.
        let item = "*   [The Pragmatic Programmer](https://example.com/books/pragmatic)";
        let input = format!("## Best sellers\n\n{item}\n\n## New arrivals\n\n{item}\n");
        let result = drop_repeated_nav_lines(&input);
        assert_eq!(
            result.matches(item).count(),
            2,
            "cross-listing lost: {result}"
        );
    }

    #[test]
    fn keeps_two_items_cross_listed_together() {
        // A and B were each listed under their own category; a third category
        // lists both together. That pair never appeared as a block before, so
        // it is a real cross-listing, not a repeated menu.
        let a = "*   [The Pragmatic Programmer](https://example.com/books/pragmatic)";
        let b = "*   [Structure and Interpretation](https://example.com/books/sicp)";
        let other = "*   [Working Effectively with Legacy Code](https://example.com/books/legacy)";
        let input = format!(
            "## Classics\n\n{a}\n{other}\n\n## Foundations\n\n{b}\n\n## Staff picks\n\n{a}\n{b}\n"
        );
        let result = drop_repeated_nav_lines(&input);
        assert_eq!(result.matches(a).count(), 2, "cross-listing lost: {result}");
        assert_eq!(result.matches(b).count(), 2, "cross-listing lost: {result}");
    }

    #[test]
    fn dedup_keeps_nesting_levels_distinct() {
        let a = "*   [Long privacy policy link text](https://example.com/privacy/)";
        let b = "*   [Long terms of service link text](https://example.com/terms/)";
        // The same two entries again, one level deeper: a repeated BLOCK, so the
        // run rule alone would drop it. Keyed on the untrimmed line these are
        // different lines, so the nested copy survives, which is what makes this
        // a guard on the key and not just on the run length.
        let input = format!("{a}\n{b}\n    {a}\n    {b}\n");
        let result = drop_repeated_nav_lines(&input);
        assert_eq!(result.lines().count(), 4, "nested block lost: {result}");
        assert!(
            result.contains(&format!("    {a}")),
            "nested entry lost: {result}"
        );
    }

    #[test]
    fn dedup_leaves_code_blocks_alone() {
        // The lines are eligible in shape, a markdown sample inside a fence ,
        // so the fence tracking is the only thing keeping them.
        let a = "*   [Where to buy our tiles](https://example.com/where-to-buy/)";
        let b = "*   [Exclusive showrooms near you](https://example.com/showrooms/)";
        let input = format!("```markdown\n{a}\n{b}\n{a}\n{b}\n```\n");
        let result = drop_repeated_nav_lines(&input);
        assert_eq!(result.matches(a).count(), 2, "code repeat lost: {result}");
        assert_eq!(result.matches(b).count(), 2, "code repeat lost: {result}");
    }

    #[test]
    fn converts_links() {
        let html = r#"<p><a href="https://example.com">Link</a></p>"#;
        let md = html_to_markdown(html);
        assert!(md.contains("[Link](https://example.com)"));
    }

    #[test]
    fn table_safe_fence_pass_does_not_fence_indented_pipe_table() {
        let md = "Intro\n\n    | A | B |\n    | - | - |\n    | 1 | 2 |\n";
        let out = convert_indented_code_to_fenced_table_safe(md);
        assert!(!out.contains("```"), "pipe table must not be fenced: {out}");
        assert!(out.contains("| A | B |"));
        assert!(out.contains("| 1 | 2 |"));
    }

    #[test]
    fn table_safe_fence_pass_still_fences_real_indented_code() {
        let md = "Intro\n\n    fn main() {\n        println!(\"hi\");\n    }\n";
        let out = convert_indented_code_to_fenced_table_safe(md);
        assert!(
            out.contains("```"),
            "real indented code must still be fenced: {out}"
        );
        assert!(out.contains("fn main()"));
    }

    /// W2: a single pipe-looking line inside genuine indented code used to be
    /// passed through, splitting one code block into three pieces.
    #[test]
    fn table_safe_fence_pass_keeps_code_with_a_single_pipe_line_intact() {
        let md = "Intro\n\n    fn render() {\n    | col1 | col2 |\n        draw();\n    }\n";
        let out = convert_indented_code_to_fenced_table_safe(md);
        assert_eq!(
            out.matches("```").count(),
            2,
            "code block must stay one piece: {out}"
        );
        assert!(out.contains("| col1 | col2 |"), "line lost: {out}");
        assert!(out.contains("fn render()") && out.contains("draw();"));
    }

    /// W2 guard: two consecutive pipe lines with no separator row are still
    /// code, not a table.
    #[test]
    fn table_safe_fence_pass_needs_a_separator_row() {
        let md = "Intro\n\n    | a | b |\n    | c | d |\n";
        let out = convert_indented_code_to_fenced_table_safe(md);
        assert!(
            out.contains("```"),
            "a pipe run with no separator is not a table: {out}"
        );
    }

    #[test]
    fn legacy_fence_pass_still_fences_indented_pipe_lines() {
        // The ORIGINAL (non-table-safe) pass is the documented bug this PR
        // fixes only behind the flag: an indented pipe line is still folded
        // into a fenced code block when `normalize_tables` is off.
        let md = "Intro\n\n    | A | B |\n    | - | - |\n    | 1 | 2 |\n";
        let out = convert_indented_code_to_fenced(md);
        assert!(
            out.contains("```"),
            "legacy path keeps fencing indented pipes: {out}"
        );
    }

    #[test]
    fn table_cells_are_not_padded_to_column_width() {
        let long = "x".repeat(200);
        let html = format!(
            "<table><tr><th>Name</th><th>Note</th></tr>\
             <tr><td>a</td><td>{long}</td></tr>\
             <tr><td>b</td><td></td></tr>\
             <tr><td>c &#124; d</td><td>short</td></tr></table>"
        );
        let md = html_to_markdown(&html);
        assert!(md.contains("| Name | Note |"), "{md}");
        assert!(md.contains("| --- | --- |"), "{md}");
        assert!(md.contains("| b | |"), "{md}");
        assert!(md.contains("| c &#124; d | short |"), "{md}");
        assert!(md.contains(&format!("| a | {long} |")), "{md}");
        assert!(!md.contains("  |"), "padding left in: {md}");
        assert!(md.len() < long.len() + 200, "{} chars: {md}", md.len());
    }

    #[test]
    fn padding_compaction_applies_with_normalize_tables() {
        let html = "<table><tr><th>A</th><th>Bbbbbbbbbbbbbbbb</th></tr>\
                    <tr><td colspan=\"2\">wide</td></tr></table>";
        let md = html_to_markdown_with(html, true);
        assert!(md.contains("| A | Bbbbbbbbbbbbbbbb |"), "{md}");
        assert!(!md.contains("  |"), "{md}");
    }

    #[test]
    fn spaces_outside_tables_are_untouched() {
        let html = "<p>a  | b</p><pre><code>| x    | y |\n| ---- | - |</code></pre>";
        let md = html_to_markdown(html);
        assert!(md.contains("| x    | y |"), "code changed: {md}");
        assert!(md.contains("| ---- | - |"), "code changed: {md}");
    }

    /// docs.unity3d.com 6000.3 markup: one span per code line, no newline.
    const LINE_SPAN_PRE: &str = r#"<h3>Examples</h3><pre class="MuiTypography-root" data-code-block="true"><div class="MuiBox-root mui-0"><div class="MuiStack-root inline-code-block-controls"><button aria-label="Copy code to clipboard"><svg><path d="M0"></path></svg></button><button aria-label="Toggle fullscreen"><svg><path d="M1"></path></svg></button></div><div class="MuiStack-root mui-1u6odbp"><span class="MuiSkeleton-root mui-1y71r9t" style="height:18px"><span class="MuiTypography-code mui-15abx7k">using UnityEngine;</span></span><span class="MuiSkeleton-root mui-1y71r9t" style="height:18px"><span class="MuiTypography-code mui-15abx7k"></span></span><span class="MuiSkeleton-root mui-1y71r9t" style="height:18px"><span class="MuiTypography-code mui-15abx7k">public class Example : MonoBehaviour</span></span><span class="MuiSkeleton-root mui-1y71r9t" style="height:18px"><span class="MuiTypography-code mui-15abx7k">{</span></span><span class="MuiSkeleton-root mui-1y71r9t" style="height:18px"><span class="MuiTypography-code mui-15abx7k">    //Fetch the Rigidbody</span></span><span class="MuiSkeleton-root mui-1y71r9t" style="height:18px"><span class="MuiTypography-code mui-15abx7k">    m_Rigidbody = GetComponent&lt;Rigidbody&gt;();</span></span><span class="MuiSkeleton-root mui-1y71r9t" style="height:18px"><span class="MuiTypography-code mui-15abx7k">}</span></span><span class="MuiSkeleton-root mui-1y71r9t" style="height:18px"><span class="MuiTypography-code mui-15abx7k"></span></span></div></div></pre><p>After.</p>"#;

    #[test]
    fn line_per_element_pre_becomes_a_fenced_block() {
        let md = html_to_markdown(LINE_SPAN_PRE);
        let expected = "```\nusing UnityEngine;\n\npublic class Example : MonoBehaviour\n{\n    //Fetch the Rigidbody\n    m_Rigidbody = GetComponent<Rigidbody>();\n}\n```";
        assert!(md.contains(expected), "{md}");
        assert!(md.contains("After."), "{md}");
    }

    #[test]
    fn line_per_element_pre_with_normalize_tables() {
        let html = format!(
            "<html><head><title>T</title></head><body><main><h1>AddForce</h1><p>Adds a force to the Rigidbody.</p>{LINE_SPAN_PRE}</main></body></html>"
        );
        let md = html_to_markdown_with(&html, true);
        assert!(md.contains("```\nusing UnityEngine;\n"), "{md}");
    }

    #[test]
    fn ordinary_pre_blocks_convert_as_before() {
        // Real newlines: the line rule does not apply, the text is fenced as is.
        let with_newlines = "<div><pre><div><span class=\"l\">a = 1</span>\n<span class=\"l\">b = 2</span></div></pre></div>";
        assert_eq!(html_to_markdown(with_newlines), "```\na = 1\nb = 2\n```");
        // Token spans directly under <pre>/<code>, not a <div> of lines.
        let tokens = "<pre><code><span class=\"t\">print</span><span class=\"t\">(</span><span class=\"t\">x</span><span class=\"t\">)</span></code></pre>";
        assert!(html_to_markdown(tokens).contains("print(x)"));
        // Mixed siblings: not a uniform run of lines.
        let mixed = "<pre><div><span class=\"a\">one</span><b>two</b></div></pre>";
        assert_eq!(html_to_markdown(mixed), htmd::convert(mixed).unwrap());
        // Text outside the run (a visible "Copy" label): fall back.
        let labelled = "<pre><div><button>Copy</button></div><div><span class=\"l\">a</span><span class=\"l\">b</span></div></pre>";
        assert_eq!(html_to_markdown(labelled), htmd::convert(labelled).unwrap());
    }

    /// Sphinx/Pygments markup (docs.python.org, Read the Docs): no `<code>`.
    #[test]
    fn pre_without_code_keeps_its_lines_in_one_block() {
        let html = "<div class=\"highlight\"><pre><span></span><span class=\"c1\"># compute totals</span>\n<span class=\"k\">def</span> <span class=\"nf\">total</span>(items):\n    s = 0\n    <span class=\"k\">for</span> i <span class=\"ow\">in</span> items:\n        s += i\n    <span class=\"k\">return</span> s\n</pre></div>";
        let expected = "```\n# compute totals\ndef total(items):\n    s = 0\n    for i in items:\n        s += i\n    return s\n```";
        let md = html_to_markdown(html);
        assert!(md.contains(expected), "{md}");
        let repl = "<div><pre><span class=\"gp\">&gt;&gt;&gt; </span>x = 1\n<span class=\"gp\">&gt;&gt;&gt; </span>x\n1\n</pre></div>";
        assert!(html_to_markdown(repl).contains("```\n>>> x = 1\n>>> x\n1\n```"));
        let breaks = "<div><pre>a<br>b\nc</pre></div>";
        assert_eq!(html_to_markdown(breaks), "```\na\nb\nc\n```");
    }

    /// The review cases for the bare `<pre>` fence: each must read no worse
    /// than htmd's own output did.
    #[test]
    fn bare_pre_fence_keeps_text_literal_and_leaves_other_shapes_alone() {
        // A README sample: the inner ``` lines stay content of the outer fence.
        let readme = "<div><pre># Lib\n\n```python\ndef f():\n    return 1\n```\n</pre></div>";
        assert_eq!(
            html_to_markdown(readme),
            "````\n# Lib\n\n```python\ndef f():\n    return 1\n```\n````"
        );
        // Text nodes are not markdown-escaped inside the fence.
        let shell = "<div><pre><span class=\"nb\">cd</span> ~/app\n<span class=\"nb\">echo</span> `date`\n</pre></div>";
        assert!(html_to_markdown(shell).contains("```\ncd ~/app\necho `date`\n```"));
        // Emphasis is code text, not markdown syntax.
        let man = "<div><pre><b>NAME</b>\n       ls - list <i>directory</i> contents\n</pre></div>";
        assert!(
            html_to_markdown(man).contains("```\nNAME\n       ls - list directory contents\n```")
        );
        // htmd's path for a link, an image or block markup inside, a `<pre>`
        // in a link, and a browser's text view (Chrome and Firefox).
        for html in [
            "<div><pre>type <a href=\"https://pkg.go.dev/io#Reader\">Reader</a>\ninterface</pre></div>",
            "<div><pre>one\n<img src=\"/d.png\" alt=\"Diagram\">\nthree</pre></div>",
            "<div><pre>head\n<ul><li>one</li><li>two</li></ul><h3>Title</h3></pre></div>",
            "<div><a href=\"/x\"><pre>a\nb</pre></a></div>",
            "<html><head></head><body><pre style=\"word-wrap: break-word; white-space: pre-wrap;\"># Title\n\nSome *text*.\n</pre></body></html>",
            "<html><head></head><body><pre># Lib\n\n- item\n</pre></body></html>",
            // Readability keeps Chrome's view as a bare fragment.
            "<pre style=\"word-wrap: break-word; white-space: pre-wrap;\"># Title\n\nSome *text*.\n</pre>",
        ] {
            assert_eq!(
                html_to_markdown(html),
                htmd::convert(html).unwrap(),
                "{html}"
            );
        }
        // A fragment that is only the `<pre>` (a `cssSelector: pre` match) is
        // a code block, not a browser's text view.
        assert_eq!(
            html_to_markdown("<pre>a\n    b</pre>"),
            "```\na\n    b\n```"
        );
        let cell = "<table><tr><th>h</th><th>k</th></tr><tr><td><pre>a\nb</pre></td><td>z</td></tr></table>";
        assert_eq!(
            html_to_markdown(cell),
            "| h | k |\n| --- | - |\n| a b | z |"
        );
    }

    /// A list item's first block sits on its marker line (`1.  ````), and a
    /// copy button left in a `<pre>` lands after the closing run; neither may
    /// flip the fence state for the code blocks that follow.
    #[test]
    fn later_code_blocks_survive_list_and_copy_button_fences() {
        let tail = "<p>Next.</p><pre><code>def f():\n    return 1\n</code></pre>";
        let want = "```\ndef f():\n    return 1\n```";
        for head in [
            "<ol><li><div class=\"highlight\"><pre><span></span>pip install x\npip install y</pre></div></li><li>Then run it.</li></ol>",
            "<pre><code>a\nb</code><button>Copy</button></pre>",
            "<ul><li><code>``</code> marks inline code</li></ul>",
        ] {
            let md = html_to_markdown(&format!("{head}{tail}"));
            assert!(md.ends_with(want), "{md}");
        }
    }

    #[test]
    fn a_fence_closes_only_on_a_run_at_least_as_long() {
        let md = "````\n```\n    indented\n```\n````\n\n    code";
        assert_eq!(
            convert_indented_code_to_fenced(md),
            "````\n```\n    indented\n```\n````\n\n```\ncode\n```"
        );
    }

    #[test]
    fn fence_outgrows_backticks_in_the_code() {
        let html = "<pre><div><div class=\"l\">let s = \"```\";</div><div class=\"l\">done</div></div></pre>";
        let md = html_to_markdown(html);
        assert!(md.contains("````\nlet s = \"```\";\ndone\n````"), "{md}");
    }

    #[test]
    fn layout_tables_without_a_header_are_untouched() {
        let html = "<table><tr><td><pre>| a    | b |\n| ---- | - |</pre></td></tr></table>";
        assert_eq!(html_to_markdown(html), htmd::convert(html).unwrap());
        let nested = "<table><tr><th>H</th></tr><tr><td><table><tr><th>x    </th></tr></table></td></tr></table>";
        assert!(html_to_markdown(nested).contains("| H |"));
    }

    #[test]
    fn a_data_row_of_dashes_keeps_its_content() {
        let html = "<table><tr><th>Name</th><th>Value</th></tr>\
                    <tr><td>a</td><td>-----</td></tr></table>";
        let md = html_to_markdown(html);
        assert!(md.contains("| Name | Value |\n| --- | --- |"), "{md}");
        assert!(md.contains("| a | ----- |"), "{md}");
    }

    #[test]
    fn single_line_token_spans_stay_one_line() {
        for html in [
            "<pre><div><span>git</span> <span>clone</span> <span>url</span></div></pre>",
            "<pre><div><span class=\"p\">{</span><span class=\"p\">}</span></div></pre>",
        ] {
            assert_eq!(
                html_to_markdown(html),
                htmd::convert(html).unwrap(),
                "{html}"
            );
        }
    }

    #[test]
    fn lines_with_links_or_breaks_keep_the_old_path() {
        for html in [
            "<pre><div><p>a<br>b</p><p>c</p></div></pre>",
            "<pre><div><div><a href=\"/x\">one</a></div><div><a href=\"/y\">two</a></div></div></pre>",
        ] {
            assert_eq!(
                html_to_markdown(html),
                htmd::convert(html).unwrap(),
                "{html}"
            );
        }
    }

    /// Inline links in `md` as (destination, text), read by a CommonMark parser.
    fn parsed_links(md: &str) -> Vec<(String, String)> {
        use pulldown_cmark::{Event, Parser, Tag, TagEnd};
        let mut links = Vec::new();
        let mut open: Option<(String, String)> = None;
        for event in Parser::new(md) {
            match event {
                Event::Start(Tag::Link { dest_url, .. }) => {
                    open = Some((dest_url.to_string(), String::new()));
                }
                Event::Text(t) | Event::Code(t) => {
                    if let Some((_, text)) = open.as_mut() {
                        text.push_str(&t);
                        text.push(' ');
                    }
                }
                Event::End(TagEnd::Link) => links.extend(open.take()),
                _ => {}
            }
        }
        links
    }

    const CARD: &str = r#"<a href="/blog/x"><img src="/c.webp" alt="Cover"><h3>Card title</h3><p>Card summary.</p><span>Dec 08, 2026</span></a>"#;

    #[test]
    fn card_link_text_is_one_line_and_one_link() {
        let md = html_to_markdown(&format!("<p>Intro</p>{CARD}<p>Outro</p>"));
        let line = md.lines().find(|l| l.contains("Card title")).unwrap();
        assert!(
            line.starts_with('[') && line.ends_with("](/blog/x)"),
            "{md:?}"
        );
        let links = parsed_links(&md);
        assert_eq!(links.len(), 1, "{md:?}");
        assert_eq!(links[0].0, "/blog/x");
        for word in ["Card title", "Card summary.", "Dec 08, 2026"] {
            assert!(links[0].1.contains(word), "{word} not in link text: {md:?}");
        }
        assert!(!md.contains('#'), "heading marker left in the link: {md:?}");
        for word in ["Intro", "Outro"] {
            assert!(md.contains(word), "{md:?}");
        }
    }

    #[test]
    fn card_link_destination_is_made_absolute() {
        let md = html_to_markdown(CARD);
        let abs = crate::md_links::absolutize_markdown_links(&md, CARD, "https://example.com/blog")
            .expect("the card link is resolved");
        assert!(abs.contains("](https://example.com/blog/x)"), "{abs:?}");
    }

    #[test]
    fn heading_only_link_drops_the_marker() {
        let md =
            html_to_markdown(r#"<a href="/x"><h3>How we cut onboarding to two minutes</h3></a>"#);
        assert_eq!(md.trim(), "[How we cut onboarding to two minutes](/x)");
    }

    #[test]
    fn card_link_keeps_its_title_and_image() {
        let html = r#"<a href="/p" title="Open it"><img src="/i.png" alt="Pic"><div>Blue cotton shirt</div><div>Price 10 EUR today</div></a>"#;
        let md = html_to_markdown(html);
        assert_eq!(
            md.trim(),
            r#"[![Pic](/i.png) Blue cotton shirt Price 10 EUR today](/p "Open it")"#
        );
        assert_eq!(parsed_links(&md).len(), 1);
    }

    #[test]
    fn one_line_links_match_htmd() {
        for html in [
            r#"<p>See <a href="/docs" title="The docs">the docs</a> now.</p>"#,
            r#"<p><a href="https://example.com/a b"><img src="/i.png" alt="i"> Icon</a></p>"#,
            r#"<p><a href="https://example.com">https://example.com</a></p>"#,
            r#"<p><a href="/t" title="two&#10;lines">one line</a></p>"#,
            r#"<div><a name="top"><h2>No href</h2><p>Body</p></a></div>"#,
        ] {
            assert_eq!(
                html_to_markdown(html),
                htmd::convert(html).unwrap(),
                "{html}"
            );
        }
    }

    /// `<a>` inside an SVG inside `<a>` nests without limit in a parsed tree.
    /// Each level is a multi-line link; walking each one again would double the
    /// work per level.
    #[test]
    fn nested_links_through_svg_stay_linear() {
        let html = format!(
            "<html><body>{}<p>inner text</p>{}</body></html>",
            "<a href=\"/x\"><p>a</p><svg><a href=\"/y\">".repeat(40),
            "</a></svg></a>".repeat(40)
        );
        let started = std::time::Instant::now();
        let md = html_to_markdown(&html);
        assert!(md.contains("inner text"));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn link_around_a_whole_article_keeps_its_paragraphs() {
        let para = "word ".repeat(80);
        let html = format!(r#"<a href="/a"><p>{para}</p><p>{para}</p></a>"#);
        assert_eq!(html_to_markdown(&html), htmd::convert(&html).unwrap());
    }

    #[test]
    fn neighbouring_cards_stay_on_their_own_lines() {
        let card = |href: &str, title: &str| {
            format!(r#"<a href="{href}"><h3>{title}</h3><p>A summary with a few words.</p></a>"#)
        };
        let html = format!(
            "<div>{}{}</div>",
            card("/a", "Alpha post title"),
            card("/b", "Beta post title")
        );
        let md = html_to_markdown(&html);
        let links = parsed_links(&md);
        assert_eq!(links.len(), 2, "{md:?}");
        let a = md.lines().find(|l| l.contains("Alpha")).unwrap();
        assert!(!a.contains("Beta"), "{md:?}");
    }

    /// A grid of label-sized cards keeps htmd's output: on one line each would
    /// read as a menu entry and be dropped under `onlyMainContent`.
    #[test]
    fn label_sized_cards_are_left_alone() {
        let html = format!(
            "<ul>{}</ul>",
            r#"<li><a href="/c/tv"><h3>TVs</h3><span>120 products</span></a></li><li><a href="/tv"><h3>Smart TVs</h3><span>from 19<sup>99</sup></span></a></li>"#.repeat(4)
        );
        let md = html_to_markdown(&html);
        assert!(md.contains("[### TVs"), "{md:?}");
        assert!(!md.contains("[TVs 120 products]"), "{md:?}");
        assert!(!md.contains("[Smart TVs from"), "{md:?}");
    }

    #[test]
    fn links_inside_pre_and_br_links_keep_htmd_output() {
        for html in [
            r#"<pre><a href="/x">line one<br>line two</a></pre>"#,
            r#"<pre><a href="/x"><div>let a = 1;</div><div>let b = 2;</div></a></pre>"#,
            r#"<p><a href="/addr">Main Street 1<br>12345 Springfield</a></p>"#,
        ] {
            assert_eq!(
                html_to_markdown(html),
                htmd::convert(html).unwrap(),
                "{html}"
            );
        }
    }

    #[test]
    fn link_around_pre_or_table_keeps_htmd_output() {
        for html in [
            "<a href=\"/x\"><pre><code>let a = 1;\nlet b = 2;</code></pre></a>",
            "<a href=\"/t\"><table><tr><th>A</th></tr><tr><td>1</td></tr></table></a>",
        ] {
            assert_eq!(
                html_to_markdown(html),
                htmd::convert(html).unwrap(),
                "{html}"
            );
        }
    }

    #[test]
    fn drops_skip_links_as_links_and_bare_lines() {
        let django =
            "[Skip to main content](#main-content)\n\n# Writing views\n\nA view function.\n";
        assert_eq!(
            drop_skip_links(django),
            "# Writing views\n\nA view function.\n"
        );
        let mdn = "Skip to main content\nSkip to search\n\n# <template>\n\nBody.";
        assert_eq!(drop_skip_links(mdn), "# <template>\n\nBody.");
        let list =
            "*   [Skip to content](#start-of-content)\n*   [Skip   Navigation](#nav)\n\nText";
        assert_eq!(drop_skip_links(list), "Text");
        // The blank run a dropped line leaves in the middle collapses to one.
        let mid = "Intro\n\n[Jump to content](#c)\n\nBody";
        assert_eq!(drop_skip_links(mid), "Intro\n\nBody");
        let last = "Body\n\n[Skip to content](#top)\n";
        assert_eq!(drop_skip_links(last), "Body\n");
    }

    #[test]
    fn keeps_prose_code_and_real_links_that_mention_skipping() {
        for md in [
            "Use a skip to content link for keyboard users.",
            "[Skip to main content](https://example.com/guide)",
            "## Skip to main content",
            "```html\nSkip to main content\n[Skip to content](#main)\n```",
            "Skip to main content now",
        ] {
            assert_eq!(drop_skip_links(md), md, "{md}");
        }
        // Example link texts listed further down an accessibility article.
        let article = format!(
            "{}- Skip to content\n- Skip navigation\n",
            "Paragraph.\n\n".repeat(SKIP_LINK_WINDOW)
        );
        assert_eq!(drop_skip_links(&article), article);
    }

    #[test]
    fn skip_lines_are_unchanged_when_nothing_matches() {
        for md in ["", "\n", "a\n\n\nb\n", "# T\n\n* [Home](/)\n"] {
            assert_eq!(drop_skip_links(md), md, "{md}");
        }
    }

    /// The one fenced block in `md`, without its fence lines.
    fn only_fence(md: &str) -> String {
        let lines: Vec<&str> = md.lines().collect();
        let fences: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].starts_with("```"))
            .collect();
        assert_eq!(fences.len(), 2, "expected one fenced block, got {md:?}");
        lines[fences[0] + 1..fences[1]].join("\n")
    }

    #[test]
    fn github_blob_view_becomes_one_code_block_without_line_numbers() {
        let html = r#"<body><h1>lib.rs</h1><div class="react-code-file-contents">
<div class="react-line-numbers"><div data-line-number="1" class="react-line-number react-code-text">1</div><div data-line-number="2" class="react-line-number react-code-text">2</div><div data-line-number="3" class="react-line-number react-code-text">3</div><div data-line-number="4" class="react-line-number react-code-text">4</div></div>
<div class="react-code-lines">
<div class="react-code-text react-code-line-contents"><div><div id="LC1" class="react-file-line html-div" data-line-number="1"><span class="pl-c1">#![allow(</span>clippy::cognitive_complexity)]</div></div></div>
<div class="react-code-text react-code-line-contents"><div><div id="LC2" class="react-file-line html-div" data-line-number="2">
</div></div></div>
<div class="react-code-text react-code-line-contents"><div><div id="LC3" class="react-file-line html-div" data-line-number="3">    <span class="pl-k">pub</span> fn is_unpin&lt;T: Unpin&gt;() {}</div></div></div>
<div class="react-code-text react-code-line-contents"><div><div id="LC4" class="react-file-line html-div" data-line-number="4">let a = [1, 2]; // `x`</div></div></div>
</div></div></body>"#;
        let md = html_to_markdown(html);
        assert_eq!(
            only_fence(&md),
            "#![allow(clippy::cognitive_complexity)]\n\n    pub fn is_unpin<T: Unpin>() {}\nlet a = [1, 2]; // `x`",
            "got {md:?}"
        );
        assert!(md.contains("# lib.rs"), "{md:?}");
        assert!(
            !md.lines().any(|l| l.trim() == "1" || l.trim() == "4"),
            "line-number gutter leaked: {md:?}"
        );
    }

    #[test]
    fn gist_line_table_becomes_one_code_block() {
        let html = r#"<div class="blob-wrapper"><table class="highlight tab-size js-file-line-container">
<tr><td id="file-a-L1" class="blob-num js-line-number" data-line-number="1"></td><td id="file-a-LC1" class="blob-code blob-code-inner js-file-line">{"name": "graph_x",</td></tr>
<tr><td id="file-a-L2" class="blob-num js-line-number" data-line-number="2"></td><td id="file-a-LC2" class="blob-code blob-code-inner js-file-line"> "children": [</td></tr>
<tr><td id="file-a-L3" class="blob-num js-line-number" data-line-number="3"></td><td id="file-a-LC3" class="blob-code blob-code-inner js-file-line">  {"size": 3534}]}</td></tr>
</table></div>"#;
        let md = html_to_markdown(html);
        assert_eq!(
            only_fence(&md),
            "{\"name\": \"graph_x\",\n \"children\": [\n  {\"size\": 3534}]}",
            "got {md:?}"
        );
        // The same with table normalization on.
        let normalized = html_to_markdown_with(html, true);
        assert_eq!(only_fence(&normalized), only_fence(&md));
    }

    #[test]
    fn gitiles_file_table_becomes_one_code_block() {
        let html = r#"<table class="FileContents">
<tr class="u-pre u-monospace FileContents-line"><td class="u-lineNum u-noSelect FileContents-lineNum" data-line-number="1"></td><td class="FileContents-lineContents" id="1"><span class="com">// Copyright 2012 The Authors</span></td></tr>
<tr class="u-pre u-monospace FileContents-line"><td class="u-lineNum u-noSelect FileContents-lineNum" data-line-number="2"></td><td class="FileContents-lineContents" id="2"><span class="com">// the "*/foo_bar/*=2" pattern</span></td></tr>
<tr class="u-pre u-monospace FileContents-line"><td class="u-lineNum u-noSelect FileContents-lineNum" data-line-number="3"></td><td class="FileContents-lineContents" id="3"><span class="kwd">#define</span> LOG_IS_ON(x)</td></tr>
</table>"#;
        let md = html_to_markdown(html);
        assert_eq!(
            only_fence(&md),
            "// Copyright 2012 The Authors\n// the \"*/foo_bar/*=2\" pattern\n#define LOG_IS_ON(x)",
            "got {md:?}"
        );
    }

    #[test]
    fn code_with_a_backtick_fence_gets_a_longer_fence() {
        let html = r#"<table class="FileContents"><tr><td class="FileContents-lineContents">```rust</td></tr><tr><td class="FileContents-lineContents">```</td></tr></table>"#;
        let md = html_to_markdown(html);
        assert!(
            md.contains("````"),
            "fence must outgrow the code's backticks: {md:?}"
        );
        assert!(md.contains("```rust\n```"), "{md:?}");
    }

    #[test]
    fn tables_that_only_resemble_a_viewer_are_unchanged() {
        for html in [
            // a line class with no viewer container around it
            r#"<table><tr><th>a</th></tr><tr><td class="blob-code blob-code-inner">x_y</td></tr></table>"#,
            // a viewer class on a container that holds no line
            r#"<div class="react-code-lines"><p>some_text</p></div>"#,
            // class tokens are exact: a prefix does not count
            r#"<table class="FileContents-wide"><tr><td class="FileContents-lineContents">a_b</td></tr></table>"#,
            // an image inside a line would be lost when the line is read as text
            r#"<table class="js-file-line-container"><tr><td class="blob-code">x_1 <img alt="diagram" src="/d.png"></td></tr></table>"#,
        ] {
            let tree = CONVERTER.html_to_tree(html).unwrap();
            let before = CONVERTER.tree_to_markdown(&tree);
            code_viewers_to_pre(&tree);
            assert_eq!(CONVERTER.tree_to_markdown(&tree), before, "{html}");
            assert!(!html_to_markdown(html).contains("```"), "{html}");
        }
    }

    #[test]
    fn each_file_of_a_gist_gets_its_own_block_in_order() {
        let html = r#"<div class="file"><strong>a.py</strong><table class="js-file-line-container"><tr><td class="blob-num"></td><td class="blob-code">print(1)</td></tr></table></div>
<div class="file"><strong>b.md</strong><table class="js-file-line-container"><tr><td class="blob-num"></td><td class="blob-code">See [](#top) and ![](data:image/png;base64,iVBORw0KGgo=)</td></tr></table></div>"#;
        let md = html_to_markdown(html);
        let a = md.find("**a.py**").expect("first file name");
        let one = md.find("```\nprint(1)\n```").expect("first file");
        let b = md.find("**b.md**").expect("second file name");
        // An empty anchor and a data URI are content inside a code block.
        let two = md
            .find("```\nSee [](#top) and ![](data:image/png;base64,iVBORw0KGgo=)\n```")
            .unwrap_or_else(|| panic!("second file kept verbatim: {md:?}"));
        assert!(a < one && one < b && b < two, "{md:?}");
    }

    #[test]
    fn content_beside_the_lines_stays_after_the_block() {
        // GitHub's full render of a long file: its own gutter class, and a
        // truncation link inside the container after the last line.
        let html = r#"<div class="react-code-file-contents"><div class="react-line-numbers-no-virtualization"><div class="w"><div data-line-number="1">1</div><div data-line-number="2">2</div></div></div><div class="react-code-lines"><div><div class="react-no-virtualization-wrapper"><div id="LC1" class="react-code-text react-file-line html-div ">int x_1;</div>
<div id="LC2" class="react-code-text react-file-line html-div ">int y_2;</div></div></div><div class="truncated"><a href="/raw/f.c">View remainder of file in raw view</a></div></div></div>"#;
        let md = html_to_markdown(html);
        let block = md
            .find("```\nint x_1;\nint y_2;\n```")
            .unwrap_or_else(|| panic!("{md:?}"));
        let link = md
            .find("[View remainder of file in raw view](/raw/f.c)")
            .unwrap_or_else(|| panic!("truncation link lost: {md:?}"));
        assert!(block < link, "{md:?}");
        assert!(
            !md.lines().any(|l| l.trim() == "1" || l.trim() == "2"),
            "{md:?}"
        );

        // A note or an image beside the lines is kept too.
        for (html, kept) in [
            (
                r#"<div class="FileContents"><p>Read this note first.</p><span class="FileContents-lineContents">a_b</span></div>"#,
                "Read this note first.",
            ),
            (
                r#"<table class="FileContents"><tr><td class="FileContents-lineContents">x_1 = 1</td></tr><tr><td><img alt="Warning" src="/w.png"></td></tr></table>"#,
                "![Warning](/w.png)",
            ),
        ] {
            let md = html_to_markdown(html);
            assert!(md.contains(kept), "{html}: {md:?}");
            assert_eq!(md.matches("```").count(), 2, "{html}: {md:?}");
        }
    }

    #[test]
    fn a_viewer_drops_only_its_own_gutter_and_trailing_blank_lines() {
        // The second gutter belongs to no viewer (its container holds no
        // line), so it stays.
        let html = r#"<div><div class="react-line-numbers"><div>1</div><div>2</div></div><div class="react-code-lines"><div class="react-file-line">a = 1</div><div class="react-file-line">
</div></div><div class="react-line-numbers"><div>91</div></div><div class="react-code-lines"><p>note_here</p></div></div>"#;
        let md = html_to_markdown(html);
        assert!(md.contains("```\na = 1\n```"), "{md:?}");
        assert!(md.contains("91") && md.contains("note"), "{md:?}");
        assert!(
            !md.lines().any(|l| l.trim() == "1" || l.trim() == "2"),
            "{md:?}"
        );
    }

    #[test]
    fn empty_anchors_and_data_uris_still_go_outside_code() {
        let md = html_to_markdown(
            r##"<h2><a href="#x"></a>Title</h2><p>Logo <img src="data:image/png;base64,iVBORw0KGgoAAAA"></p><pre><code>[](#keep)</code></pre>"##,
        );
        assert!(!md.contains("(#x)"), "{md:?}");
        assert!(!md.contains("data:image/png"), "{md:?}");
        assert!(md.contains("[](#keep)"), "{md:?}");
    }
}
