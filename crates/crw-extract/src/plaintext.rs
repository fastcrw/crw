use ego_tree::iter::Edge;
use scraper::{Html, Node};

/// Elements whose boundaries start a new line in the plain-text output.
const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "caption",
    "dd",
    "details",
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
    "hr",
    "legend",
    "li",
    "main",
    "nav",
    "ol",
    "option",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "tfoot",
    "thead",
    "tr",
    "ul",
];

/// Extract plain text from HTML, collapsing whitespace.
///
/// Block-level element boundaries (and `<br>`) become line breaks and table
/// cells are separated by a space, so adjacent elements never run together. A
/// line break in the HTML source is only a space, except inside `<pre>`.
pub fn html_to_plaintext(html: &str) -> String {
    let document = Html::parse_document(html);
    let mut text = String::new();
    let mut pre_depth = 0usize;
    for edge in document.root_element().traverse() {
        match edge {
            Edge::Open(node) => match node.value() {
                Node::Text(t) if pre_depth > 0 => text.push_str(t),
                Node::Text(t) => {
                    text.extend(t.chars().map(|c| if c.is_whitespace() { ' ' } else { c }))
                }
                Node::Element(el) if BLOCK_TAGS.contains(&el.name()) => {
                    pre_depth += usize::from(el.name() == "pre");
                    text.push('\n');
                }
                _ => {}
            },
            Edge::Close(node) => {
                if let Node::Element(el) = node.value() {
                    match el.name() {
                        "br" => {}
                        n if BLOCK_TAGS.contains(&n) => {
                            pre_depth -= usize::from(n == "pre");
                            text.push('\n');
                        }
                        "td" | "th" => text.push(' '),
                        _ => {}
                    }
                }
            }
        }
    }
    // Collapse whitespace; a newline replaces a pending trailing space.
    let mut result = String::with_capacity(text.len());
    let mut prev_was_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if ch == '\n' {
                if result.ends_with(' ') {
                    result.pop();
                }
                if !result.is_empty() && !result.ends_with('\n') {
                    result.push('\n');
                }
                prev_was_space = true;
            } else if !prev_was_space {
                result.push(' ');
                prev_was_space = true;
            }
        } else {
            result.push(ch);
            prev_was_space = false;
        }
    }
    result.trim().to_string()
}

/// Text of the document with no separators added at element boundaries.
///
/// Used only as a scoring candidate for the markdown fallback, whose selection
/// was tuned on this exact shape; the `plainText` format uses
/// [`html_to_plaintext`].
pub fn html_to_flat_text(html: &str) -> String {
    let document = Html::parse_document(html);
    let text: String = document.root_element().text().collect();
    let mut result = String::with_capacity(text.len());
    let mut prev_was_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if ch == '\n' {
                if !prev_was_space {
                    result.push('\n');
                    prev_was_space = true;
                }
            } else if !prev_was_space {
                result.push(' ');
                prev_was_space = true;
            }
        } else {
            result.push(ch);
            prev_was_space = false;
        }
    }
    result.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_plain_text() {
        let html = "<html><body><h1>Title</h1><p>Hello   world</p></body></html>";
        let text = html_to_plaintext(html);
        assert!(text.contains("Title"));
        assert!(text.contains("Hello world"));
    }
}
