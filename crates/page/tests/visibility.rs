//! What is seen of an element, as script and a driver ask for it: whether it
//! generates a box, how large the box is, and what an element that is closed
//! keeps to itself. `<details>` has tests of its own (`details.rs`).

use oxidepage_page::{PageOptions, load_html_page};

/// Evaluates `expr` in a page of `body`, in 10px Ahem: a letter is 10 by 10.
fn eval(body: &str, expr: &str) -> String {
    let html = format!(
        "<!DOCTYPE html><body style='margin:0; font:10px/10px Ahem'>{body}\
         <script>const $ = id => document.getElementById(id);\
         const size = id => {{ const r = $(id).getBoundingClientRect();\
           return `${{r.width}}x${{r.height}}` }};\
         const visible = ids => ids.split(' ').filter(id => $(id).checkVisibility()).join(' ');\
         </script></body>"
    );
    let page = load_html_page(&html, PageOptions::default()).unwrap();
    page.eval_to_string(expr).expect("eval")
}

#[test]
fn an_inline_element_is_visible() {
    let ids = "link nested empty br select mixed";
    assert_eq!(
        eval(
            "<p>See <a id=link href=#>the <b id=nested>link</b></a>\
             <span id=empty></span><br id=br><select id=select><option>x</select></p>\
             <div><p>block</p>loose <i id=mixed>text</i></div>",
            &format!("visible('{ids}')"),
        ),
        ids
    );
}

#[test]
fn an_inline_element_that_generates_no_box_is_not_visible() {
    assert_eq!(
        eval(
            "<span style='display:none'><b id=in_none>x</b><br id=br_in_none></span>\
             <canvas><b id=in_canvas>x</b><br id=br_in_canvas></canvas>\
             <span id=contents style='display:contents'><i id=in_contents>x</i></span>\
             <span id=none style='display:none'>x</span>",
            "$('none').append(Object.assign(document.createElement('br'), { id: 'late' }));\
             const loose = document.createElement('b');\
             visible('in_none br_in_none in_canvas br_in_canvas contents in_contents none late')\
             + ' ' + loose.checkVisibility()",
        ),
        "in_contents false"
    );
}

#[test]
fn an_inline_element_in_a_slot_has_a_box_and_a_size() {
    let body = "<div id=host><a id=link href=#>link<b id=nested>b</b></a></div><script>\
                document.getElementById('host').attachShadow({ mode: 'open' }).innerHTML =\
                '<p style=\"margin:0\">in <slot></slot></p>';</script>";
    assert_eq!(
        eval(
            body,
            "[visible('link nested'), size('link'), size('nested'),\
              document.elementFromPoint(35, 5).id].join()",
        ),
        "link nested,50x10,10x10,link"
    );
}

/// Script finds out that way, too, whether an element is shown.
#[test]
fn an_inline_element_has_offsets() {
    assert_eq!(
        eval(
            "<div id=box style='position:relative; margin:5px; width:60px'>\
             ab <a id=link>cd<br>efg</a></div><span id=none hidden>x</span>",
            "['link', 'none'].map(id => { const e = $(id);\
               return [e.offsetParent && e.offsetParent.id, e.offsetLeft, e.offsetTop,\
                       e.offsetWidth, e.offsetHeight].join() }).join(' | ')",
        ),
        // Two lines: it starts at the end of the first and goes on at the
        // beginning of the second, which reaches to its left.
        "box,30,0,50,20 | ,0,0,0,0"
    );
}

#[test]
fn a_dialog_is_shown_while_it_is_open() {
    assert_eq!(
        eval(
            "<dialog id=d><p id=p>text</p></dialog>",
            "const seen = () => getComputedStyle($('d')).display + ' ' + visible('d p');\
             const closed = seen(); $('d').setAttribute('open', ''); const open = seen();\
             $('d').removeAttribute('open'); [closed, open, seen()].join()",
        ),
        "none ,block d p,none "
    );
}

#[test]
fn a_checkbox_has_the_size_of_one_unless_css_gives_another() {
    assert_eq!(
        eval(
            "<div style='width:200px'><input id=a type=checkbox><input id=b type=RADIO>\
             <input id=c type=checkbox style='width:20px'>\
             <input id=d type=checkbox style='width:20px; height:30px'>\
             <input id=e type=checkbox style='width:50%'>\
             <input id=f type=checkbox style='width:0; height:0'></div>\
             <div style='display:flex'><input id=g type=checkbox></div>",
            "[...'abcdefg'].map(size).join()",
        ),
        "13x13,13x13,20x13,20x30,100x13,0x0,13x13"
    );
}

#[test]
fn a_button_made_of_an_input_is_as_large_as_its_label() {
    assert_eq!(
        eval(
            "<input id=a type=submit value='Send it'><input id=b type=submit>\
             <input id=c type=reset><input id=d type=button value='A  b'>\
             <input id=e type=Submit value=x style='width:70px; height:30px'>\
             <div style='width:40px'><input id=f type=submit value='two words'></div>",
            "const before = [...'abcdef'].map(size).join(); $('a').value = 'Go';\
             $('b').setAttribute('value', 'Now'); $('c').type = 'checkbox';\
             const at = $('a').getBoundingClientRect();\
             [before, size('a'), size('b'), size('c'),\
              document.elementFromPoint(at.x + 5, at.y + 5).id].join(' | ')",
        ),
        "70x10,60x10,50x10,40x10,70x30,90x10 | 20x10 | 30x10 | 13x13 | a"
    );
}

/// A driver scrolls to a link before it clicks on it.
#[test]
fn an_inline_element_is_scrolled_to() {
    assert_eq!(
        eval(
            "<div id=box style='height:50px; overflow:auto'>\
              <div style='height:200px'></div>y <b><a id=a>x</a></b></div>\
             <div style='height:3000px'></div>y <a id=b>x</a><div style='height:3000px'></div>\
             <div id=lines style='overflow:auto'>y <a id=c>x</a></div>",
            "const by = id => { $(id).scrollIntoView();\
               const at = $(id).getBoundingClientRect();\
               const hit = document.elementFromPoint(at.x + 5, at.y + 5);\
               return [$(id).scrollParent().localName, at.top, hit.id].join(' ') };\
             [by('a'), $('box').scrollTop, by('b'), $('c').scrollParent().id].join(' | ')",
        ),
        "div 0 a | 160 | html 0 b | lines"
    );
}

/// An icon in place of a label is common, and the button has to have a height
/// then too.
#[test]
fn a_button_without_a_label_still_has_a_line() {
    assert_eq!(
        eval(
            "<style>.icon { width: 30px }</style>\
             <input id=a class=icon type=submit value=''><input id=b class=icon type=button>\
             <input id=c class=icon type=submit value='' style='height:5px'>",
            "['a', 'b', 'c'].map(size).join()",
        ),
        "30x10,30x10,30x5"
    );
}

/// There is no picker for a date, so its control is the text field that a type
/// nobody knows is.
#[test]
fn an_input_of_an_unknown_type_is_a_text_field() {
    assert_eq!(
        eval(
            "<input id=text><input id=upper type=TEXT><input id=odd type=whatever>\
             <input id=date type=date><input id=hidden type=HIDDEN>",
            "['text', 'upper', 'odd', 'date', 'hidden'].map(size).join()",
        ),
        "300x10,300x10,300x10,300x10,0x0"
    );
}
