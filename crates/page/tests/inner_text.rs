//! `innerText` / `outerText`: the parts the vendored WPT files leave out.

use oxidepage_page::{Page, PageOptions, load_html_page};

fn page(body: &str) -> Page {
    load_html_page(
        &format!("<!doctype html><body>{body}</body>"),
        PageOptions::default(),
    )
    .unwrap()
}

fn read(page: &Page, expr: &str) -> String {
    page.eval_to_string(&format!("JSON.stringify({expr})"))
        .unwrap()
}

#[test]
fn hidden_text_counts_only_when_the_element_itself_is_not_rendered() {
    let page = page(
        "<div id=a>one<span style='display:none'>two</span><p>three</p></div>\
         <div id=b style='display:none'>one<span>  two</span></div>",
    );
    assert_eq!(read(&page, "a.innerText"), "\"one\\n\\nthree\"");
    // Not being rendered: exactly `textContent`.
    assert_eq!(read(&page, "b.innerText"), "\"one  two\"");
}

#[test]
fn a_detached_element_reads_its_text_content() {
    let page = page("");
    assert_eq!(
        read(
            &page,
            "(() => { const d = document.createElement('div');\
             d.innerHTML = 'a<br>b<p>c</p>'; return d.innerText; })()"
        ),
        "\"abc\""
    );
}

#[test]
fn a_style_change_is_seen_at_once() {
    let page = page("<div id=a>one <b id=b>two</b></div>");
    assert_eq!(
        read(
            &page,
            "(() => { const before = a.innerText;\
             b.style.textTransform = 'uppercase';\
             const upper = a.innerText; b.style.display = 'none';\
             return [before, upper, a.innerText]; })()"
        ),
        "[\"one two\",\"one TWO\",\"one\"]"
    );
}

#[test]
fn the_setter_reports_one_record_naming_what_it_added() {
    let page = page("<div id=a><i>old</i></div>");
    assert_eq!(
        read(
            &page,
            "(() => { const mo = new MutationObserver(() => {});\
             mo.observe(a, { childList: true });\
             a.innerText = 'x\\r\\ny';\
             const records = mo.takeRecords();\
             return [a.innerHTML, records.length,\
               [...records[0].addedNodes].map(n => n.nodeName).join(),\
               [...records[0].removedNodes].map(n => n.nodeName).join()]; })()"
        ),
        "[\"x<br>y\",1,\"#text,BR,#text\",\"I\"]"
    );
}

#[test]
fn null_empties_and_undefined_does_not() {
    let page = page("<div id=a>x</div><div id=b>x</div><div id=c>x</div>");
    assert_eq!(
        read(
            &page,
            "(() => { a.innerText = null; b.innerText = undefined; c.innerHTML = null;\
             return [a.childNodes.length, b.innerText, c.childNodes.length]; })()"
        ),
        "[0,\"undefined\",0]"
    );
}

#[test]
fn outer_text_joins_the_text_around_it() {
    let page = page("<div id=a>one <b id=b>two</b> three</div>");
    assert_eq!(
        read(
            &page,
            "(() => { b.outerText = '2';\
             const loose = document.createElement('p');\
             let error = 'none'; try { loose.outerText = 'x'; } catch (e) { error = e.name; }\
             return [a.childNodes.length, a.innerText, error]; })()"
        ),
        "[1,\"one 2 three\",\"NoModificationAllowedError\"]"
    );
}

#[test]
fn only_html_elements_have_it() {
    let page = page("<svg id=s></svg>");
    assert_eq!(
        read(&page, "['innerText' in s, 'innerText' in document.body]"),
        "[false,true]"
    );
}
