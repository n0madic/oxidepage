//! `HTMLElement`'s global-attribute reflectors: `title`, `lang`, `translate`,
//! `hidden`, `inert`, `accessKey`, `autofocus` and `tabIndex`.

use oxidepage_page::{PageOptions, load_html_page};

fn eval(html: &str, expr: &str) -> String {
    let page = load_html_page(html, PageOptions::default()).unwrap();
    page.eval_to_string(expr).expect("eval")
}

const DOC: &str = "<!DOCTYPE html><body><div id=d><span id=s>x</span></div>\
    <details><summary id=first>a</summary><summary id=second>b</summary></details></body>";

#[test]
fn string_and_boolean_reflectors_round_trip() {
    assert_eq!(
        eval(
            DOC,
            "d.title = 't'; d.lang = 'fr'; d.accessKey = 'k'; d.inert = true; d.autofocus = true;\
             [d.getAttribute('title'), d.getAttribute('lang'), d.getAttribute('accesskey'),\
              d.hasAttribute('inert'), d.hasAttribute('autofocus'),\
              (d.inert = false, d.hasAttribute('inert'))].join('|')",
        ),
        "t|fr|k|true|true|false"
    );
}

#[test]
fn translate_inherits_and_reflects_yes_or_no() {
    assert_eq!(
        eval(
            DOC,
            "[s.translate, (d.setAttribute('translate', 'no'), s.translate),\
              (d.setAttribute('translate', 'bogus'), s.translate),\
              (s.translate = false, s.getAttribute('translate'))].join('|')",
        ),
        "true|false|true|no"
    );
}

#[test]
fn hidden_accepts_until_found_and_falsy_values() {
    assert_eq!(
        eval(
            DOC,
            "const out = [d.hidden];\
             d.hidden = 'UNTIL-FOUND'; out.push(d.hidden, d.getAttribute('hidden'));\
             d.hidden = 0; out.push(d.hasAttribute('hidden'));\
             d.hidden = 'x'; out.push(d.hidden, d.getAttribute('hidden'));\
             d.hidden = NaN; out.push(d.hasAttribute('hidden'));\
             d.hidden = {}; out.push(d.hidden);\
             d.hidden = null; out.push(d.hasAttribute('hidden'));\
             out.join('|')",
        ),
        "false|until-found|until-found|false|true||false|true|false"
    );
}

#[test]
fn tab_index_parses_and_defaults_by_element() {
    assert_eq!(
        eval(
            DOC,
            "const t = n => document.createElement(n).tabIndex;\
             [d.tabIndex, t('a'), t('button'), t('iframe'), t('span'),\
              first.tabIndex, second.tabIndex,\
              (d.setAttribute('tabindex', '  7px'), d.tabIndex),\
              (d.setAttribute('tabindex', 'x'), d.tabIndex),\
              (d.tabIndex = -3, d.getAttribute('tabindex'))].join('|')",
        ),
        // Only a `<summary>` that is its `<details>`'s summary defaults to 0.
        "-1|0|0|0|-1|0|-1|7|-1|-3"
    );
}

/// The bitmap of a `<canvas>`, which it is laid out by with or without anything
/// to draw on it: 300×150 unless its attributes say otherwise.
#[test]
fn a_canvas_has_a_size() {
    let page = load_html_page(
        "<!DOCTYPE html><style>body { margin: 0 } #half { width: 50px }</style>
         <canvas></canvas><canvas width=40 height=20></canvas>
         <canvas width=' 7px' height=-3></canvas><canvas width=x height=''></canvas>
         <canvas id=half width=100 height=60></canvas>",
        PageOptions::default(),
    )
    .unwrap();
    let sizes = "[...document.querySelectorAll('canvas')].map((c) => {
        const { width, height } = c.getBoundingClientRect();
        return [c.width, c.height, width, height].join();
    }).join(' ')";
    assert_eq!(
        page.eval_to_string(sizes).unwrap(),
        "300,150,300,150 40,20,40,20 7,150,7,150 300,150,300,150 100,60,50,30"
    );
    // Setting them writes the attributes, and the page is laid out anew. What
    // an attribute could not give back is the default.
    page.eval(
        "const [a, b, c] = document.querySelectorAll('canvas');
         a.width = 10; a.height = 5; b.removeAttribute('width'); c.width = 0; c.height = 2 ** 31",
    )
    .unwrap();
    assert_eq!(
        page.eval_to_string(sizes).unwrap(),
        "10,5,10,5 300,20,300,20 0,150,0,150 300,150,300,150 100,60,50,30"
    );
    assert_eq!(
        page.eval_to_string("document.querySelector('canvas').outerHTML")
            .unwrap(),
        "<canvas width=\"10\" height=\"5\"></canvas>"
    );
}
