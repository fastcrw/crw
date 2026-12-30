use crw_extract::plaintext::html_to_plaintext;

#[test]
fn plaintext_collapses_multiple_spaces() {
    let html = "<html><body><p>Hello     world</p></body></html>";
    let text = html_to_plaintext(html);
    assert!(
        text.contains("Hello world"),
        "Should collapse spaces. Got: '{text}'"
    );
    assert!(
        !text.contains("     "),
        "Should not have 5 consecutive spaces"
    );
}

#[test]
fn plaintext_preserves_newlines() {
    let html = "<html><body><p>Line 1</p><p>Line 2</p></body></html>";
    let text = html_to_plaintext(html);
    assert!(text.contains("Line 1"));
    assert!(text.contains("Line 2"));
}

#[test]
fn plaintext_empty_html() {
    let text = html_to_plaintext("");
    assert!(text.is_empty() || text.trim().is_empty());
}

#[test]
fn plaintext_strips_all_tags() {
    let html = "<html><body><h1>Title</h1><p>Content with <strong>bold</strong> and <a href='x'>link</a></p></body></html>";
    let text = html_to_plaintext(html);
    assert!(text.contains("Title"));
    assert!(text.contains("Content with"));
    assert!(text.contains("bold"));
    assert!(text.contains("link"));
    assert!(!text.contains("<"));
}

#[test]
fn plaintext_separates_adjacent_elements() {
    let html = "<main><h1>Opening hours</h1><p>Shop closes at 17:00.</p><ul><li>Monday</li><li>Tuesday</li></ul><table><tr><th>Item</th><th>Price</th></tr><tr><td>Tent</td><td>€1,299.00</td></tr><tr><td>Stove</td><td>€45.00</td></tr></table><p>Call<br>us</p></main>";
    assert_eq!(
        html_to_plaintext(html),
        "Opening hours\nShop closes at 17:00.\nMonday\nTuesday\nItem Price\nTent €1,299.00\nStove €45.00\nCall\nus"
    );
}

#[test]
fn plaintext_source_line_breaks_are_spaces_outside_pre() {
    let html = "<p>Hard\n   wrapped <b>source</b>\ntext.</p><pre>one\ntwo</pre><p>After\npre</p>";
    assert_eq!(
        html_to_plaintext(html),
        "Hard wrapped source text.\none\ntwo\nAfter pre"
    );
}

#[test]
fn plaintext_separates_captions_legends_and_options() {
    let html = "<table><caption>Prices</caption><tr><td>1</td></tr></table><fieldset><legend>Size</legend><select><option>S</option><option>M</option></select></fieldset>";
    assert_eq!(html_to_plaintext(html), "Prices\n1\nSize\nS\nM");
}
