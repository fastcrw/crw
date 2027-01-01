//! Pages the streaming cleaner refuses: a raw-text tag inside `<select>` or
//! `<frameset>`. They used to come back raw, scripts included.
use crw_extract::clean::clean_html;

const TAIL: &str = "<p>After the select</p><script>secret()</script><style>.secret{}</style>";

fn cleaned(select: &str, only_main_content: bool) -> String {
    let html = format!(
        "<html><head><title>Head title</title></head><body><h1>Top</h1>{select}{}</body></html>",
        TAIL.repeat(20)
    );
    clean_html(&html, only_main_content, &[], &[]).expect("cleaned")
}

#[test]
fn a_refused_page_keeps_its_text_and_loses_its_scripts() {
    for select in [
        "<select><style>.secret{}</style><option>One</option></select>",
        "<select><noscript>secret</noscript><option>One</option></select>",
        "<select><iframe>secret</iframe><option>One</option></select>",
        "<select><xmp><script>secret()</script></select>",
        "<select><noembed><script>secret()</script></select>",
        "<select><plaintext><script>secret()</script></select>",
        "<select><title><script>secret()</script></select>",
        "<frameset><noframes><script>secret()</script></noframes></frameset>",
        // never closed
        "<SELECT><option>One<style>.secret{}</style>",
        "<select><xmp>",
        "<table><tr><td><select><xmp></table>",
    ] {
        for only_main_content in [true, false] {
            let out = cleaned(select, only_main_content);
            assert!(
                !out.contains("secret"),
                "{select} {only_main_content}: {out}"
            );
            assert!(!out.contains("Head title"), "{select} {only_main_content}");
            assert!(out.contains("Top"), "{select} {only_main_content}: {out}");
            assert_eq!(
                out.matches("After the select").count(),
                20,
                "{select} {only_main_content}: {out}"
            );
        }
    }
}

/// A tag name in a script string or a comment is not a tag. Taking the text
/// after it took `</script>` or `-->` too, and the rest of the page with that.
#[test]
fn a_tag_name_in_a_script_or_comment_takes_nothing_with_it() {
    for next in [
        "<script>if(h.indexOf('<option')<0){}</script>",
        "<script>var t=s.match(/<title/);</script>",
        "<script>var a='<select';</script>",
        "<script>var a='<option value=1';</script>",
        "<!-- <option -->",
        "<!-- <select class=a -->",
        "<!--<option>-->",
        "<option-list>Listed</option-list>",
    ] {
        let select = format!("<select><style>.secret{{}}</style></select>{next}");
        for only_main_content in [true, false] {
            let out = cleaned(&select, only_main_content);
            assert!(!out.contains("secret"), "{next}: {out}");
            assert_eq!(out.matches("After the select").count(), 20, "{next}: {out}");
            assert_eq!(out.contains("Listed"), next.contains("Listed"), "{out}");
        }
    }
}

#[test]
fn option_labels_go_where_a_select_goes() {
    let select = "<select><style>.secret{}</style><option value=1>Albania</option></select>";
    assert!(!cleaned(select, true).contains("Albania"));
    assert!(cleaned(select, false).contains("Albania"));
}
