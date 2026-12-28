//! `<dialog>`: opening and closing it, what a modal one takes from the rest of the
//! page, where the focus goes and what script is told.

use std::time::Duration;

use oxidepage_bindings::{KeyEventKind, KeyInput, Modifiers, MouseEventKind, MouseInput};
use oxidepage_page::{Page, PageOptions, RasterOptions, load_html_page};

const HEAD: &str = "<!DOCTYPE html><body style='margin:0; font:10px/10px Ahem'>\
    <style>p { margin: 0 } dialog { padding: 0; border: 0 }</style>\
    <script>const $ = id => document.getElementById(id); var seen = [];\
    const name = e => e && (e.id || e.localName);\
    const active = () => name(document.activeElement);\
    const at = (x, y) => name(document.elementFromPoint(x, y));\
    const stack = (x, y) => document.elementsFromPoint(x, y).map(name).join('>');\
    const rect = e => { const r = e.getBoundingClientRect(); return [r.x, r.y, r.width, r.height].join() };\
    const tried = f => { try { return String(f()) } catch (e) { return e.name } };\
    const hear = (...ids) => ids.forEach(id => ['beforetoggle', 'toggle', 'cancel', 'close',\
      'focus', 'blur', 'click', 'submit'].forEach(type => $(id).addEventListener(type, e =>\
        seen.push(type + '@' + id + (e.newState ? ':' + e.oldState + '>' + e.newState : '')\
          + (e.cancelable ? '!' : '') + (e.isTrusted ? '' : '?')))));\
    const heard = () => seen.splice(0).join(' ');</script>";

fn load(body: &str) -> Page {
    load_html_page(&format!("{HEAD}{body}"), PageOptions::default()).unwrap()
}

/// The value of `expr`, and then the tasks that it has left.
fn eval(page: &Page, expr: &str) -> String {
    let value = page.eval_to_string(expr).expect("eval");
    page.settle(Duration::from_secs(5));
    value
}

fn click(page: &Page, x: f32, y: f32) {
    for (kind, buttons) in [
        (MouseEventKind::Move, 0),
        (MouseEventKind::Down, 1),
        (MouseEventKind::Up, 0),
    ] {
        page.dispatch_mouse(MouseInput {
            kind,
            x,
            y,
            button: 0,
            buttons,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
    }
}

fn press(page: &Page, key: &str) {
    for kind in [KeyEventKind::Down, KeyEventKind::Up] {
        page.dispatch_key(KeyInput {
            kind,
            key,
            modifiers: Modifiers::default(),
            repeat: false,
            text: None,
            code: None,
            location: 0,
        });
    }
    page.settle(Duration::from_secs(5));
}

fn pixel(page: &Page, x: u32, y: u32) -> [u8; 3] {
    let image = page.render_pixels(&RasterOptions::default());
    let start = ((y * image.width + x) * 4) as usize;
    image.rgba[start..start + 3].try_into().unwrap()
}

#[test]
fn opening_and_closing_go_by_what_it_is_now() {
    let page = load("<dialog id=d>x</dialog>");
    let state = "[$('d').open, $('d').matches(':modal'), $('d').returnValue].join()";
    let is = |expected: &str| assert_eq!(eval(&page, state), expected);
    is("false,false,");
    assert_eq!(eval(&page, "tried(() => $('d').showModal())"), "undefined");
    is("true,true,");
    assert_eq!(eval(&page, "tried(() => $('d').showModal())"), "undefined");
    assert_eq!(
        eval(&page, "tried(() => $('d').show())"),
        "InvalidStateError"
    );
    eval(&page, "$('d').close('r')");
    is("false,false,r");
    eval(&page, "$('d').close('not open')");
    is("false,false,r");
    eval(&page, "$('d').show()");
    is("true,false,r");
    assert_eq!(eval(&page, "tried(() => $('d').show())"), "undefined");
    assert_eq!(
        eval(&page, "tried(() => $('d').showModal())"),
        "InvalidStateError"
    );
    eval(&page, "$('d').close()");
    is("false,false,r");
    eval(&page, "$('d').showModal(); $('d').close(5)");
    is("false,false,5");
    // By hand it is open, but it has never been made modal.
    eval(&page, "$('d').open = true");
    is("true,false,5");
    assert_eq!(
        eval(&page, "tried(() => $('d').showModal())"),
        "InvalidStateError"
    );
}

#[test]
fn only_one_in_a_document_that_is_shown_can_be_modal() {
    let page = load("<iframe id=f srcdoc='<dialog id=d>x</dialog>'></iframe>");
    eval(
        &page,
        "globalThis.inner = $('f').contentDocument.getElementById('d'); $('f').remove()",
    );
    let answer = eval(
        &page,
        "(() => { const made = document.createElement('dialog');\
           const other = document.implementation.createHTMLDocument('');\
           const inert = other.body.appendChild(other.createElement('dialog'));\
           return [made, inert, inner].flatMap(d =>\
             [tried(() => d.showModal()), d.open, tried(() => d.show()), d.open]).join() })()",
    );
    let each = "InvalidStateError,false,undefined,true";
    assert_eq!(answer, [each; 3].join(","));
}

/// Around it there is all that would move, clip and hide a box, and nothing of
/// that matters to a modal dialog.
#[test]
fn a_modal_one_is_in_the_middle_of_the_viewport_above_everything() {
    let page = load(
        "<div id=long style='height:3000px'></div>\
         <div style='transform:translate(50px,50px); overflow:hidden; width:10px; height:10px;\
           opacity:0; position:relative; z-index:-1'>\
           <dialog id=d style='width:100px; height:50px; background:#00f'></dialog></div>\
         <p id=z style='position:fixed; inset:0; z-index:99999; background:#0f0'>",
    );
    let page_size = eval(&page, "document.documentElement.scrollHeight");
    assert_eq!(pixel(&page, 400, 300), [0, 255, 0]);
    eval(&page, "scrollTo(0, 700); $('d').showModal()");
    for scroll in ["700", "0", "900"] {
        eval(&page, &format!("scrollTo(0, {scroll})"));
        assert_eq!(eval(&page, "rect($('d'))"), "350,275,100,50", "at {scroll}");
        assert_eq!(pixel(&page, 400, 300), [0, 0, 255], "at {scroll}");
        // A tenth of black over the green.
        let around = pixel(&page, 10, 10);
        assert!(
            around[0] == 0 && (228..=231).contains(&around[1]) && around[2] == 0,
            "at {scroll}: {around:?}"
        );
        assert_eq!(eval(&page, "stack(400, 300)"), "d>html");
    }
    assert_eq!(
        eval(&page, "document.documentElement.scrollHeight"),
        page_size
    );
    eval(&page, "$('d').close()");
    assert_eq!(pixel(&page, 400, 300), [0, 255, 0]);
    assert_eq!(pixel(&page, 10, 10), [0, 255, 0]);
}

/// Without a box tree made anew.
#[test]
fn a_modal_one_stays_in_the_middle_when_it_changes() {
    let page = load("<dialog id=d><p id=p style='height:50px; width:100px'></p></dialog>");
    eval(&page, "$('d').showModal()");
    assert_eq!(eval(&page, "rect($('d'))"), "350,275,100,50");
    eval(&page, "$('p').style.cssText = 'height:100px; width:200px'");
    assert_eq!(eval(&page, "rect($('d'))"), "300,250,200,100");
    // No more than the viewport, but for the room that its frame would take.
    eval(
        &page,
        "$('p').style.cssText = 'height:9999px; width:9999px'",
    );
    assert_eq!(eval(&page, "rect($('d'))"), "13,13,774,574");
    assert_eq!(
        eval(&page, "$('d').scrollTo(0, 1e6); $('d').scrollTop"),
        "9425"
    );
    eval(
        &page,
        "$('d').scrollTo(0, 0); $('p').style.cssText = 'height:50px'",
    );
    assert_eq!(eval(&page, "rect($('d'))"), "400,275,0,50");
}

/// Wherever it is in the page: what it is in makes no box for it there.
#[test]
fn a_modal_one_leaves_no_gap_where_it_was() {
    let page = load(
        "<div id=flex style='display:flex; gap:7px'><i>a</i><dialog>d</dialog><i>b</i></div>\
         <div id=line>a <dialog>d</dialog>b</div><table id=table><tr><td>a<dialog>d</dialog></table>\
         <span id=inline>a<dialog>d</dialog>b</span><details id=details open><summary>s</summary>\
         <dialog>d</dialog></details><div style='display:none'><dialog>d</dialog></div>",
    );
    let sizes = "['flex', 'line', 'table', 'inline', 'details'].map(id => rect($(id))).join(' ')";
    let before = eval(&page, sizes);
    let shown = eval(
        &page,
        "[...document.querySelectorAll('dialog')].map(d => { d.showModal();\
           return rect(d) + d.checkVisibility() + d.innerText }).join(' ')",
    );
    let each = "395,295,10,10trued";
    assert_eq!(
        shown,
        format!("{each} {each} {each} {each} {each} 0,0,0,0falsed")
    );
    assert_eq!(eval(&page, sizes), before);
    // Nor is what loses the box of something around it.
    eval(&page, "$('line').style.display = 'none'");
    let line = "rect(document.querySelector('#line dialog'))";
    assert_eq!(eval(&page, line), "0,0,0,0");
    eval(&page, "$('line').style.display = ''");
    assert_eq!(eval(&page, line), "395,295,10,10");
    eval(&page, "$('line').attachShadow({ mode: 'open' })");
    assert_eq!(eval(&page, line), "0,0,0,0");
    let last = "rect(document.querySelector('#details dialog'))";
    assert_eq!(eval(&page, last), "395,295,10,10");
    eval(&page, "$('details').open = false");
    assert_eq!(eval(&page, last), "0,0,0,0");
}

/// Whatever selects it: something of the dialog, or of an element around it.
#[test]
fn the_backdrop_follows_its_rules_and_is_the_page_s_to_style() {
    let page = load(
        "<style>dialog::backdrop { background: #f00 } dialog.a::backdrop { background: #0f0 }\
         body.b dialog::backdrop { background: #00f } .c::backdrop { inset: 20px 0 0 0 }\
         .n::backdrop { display: none } dialog { --x: #ff0 } .v::backdrop { background: var(--x) }\
         </style><dialog id=d style='width:10px; height:10px; background:#fff'></dialog>",
    );
    eval(&page, "$('d').showModal()");
    assert_eq!(pixel(&page, 5, 5), [255, 0, 0]);
    eval(&page, "$('d').className = 'a'");
    assert_eq!(pixel(&page, 5, 5), [0, 255, 0]);
    eval(&page, "document.body.className = 'b'");
    assert_eq!(pixel(&page, 5, 5), [0, 0, 255]);
    eval(
        &page,
        "document.body.className = ''; $('d').className = 'c'",
    );
    assert_eq!(pixel(&page, 5, 5), [255, 255, 255]);
    assert_eq!(pixel(&page, 5, 25), [255, 0, 0]);
    assert_eq!(eval(&page, "at(5, 5) + ' ' + at(5, 25)"), "html d");
    eval(&page, "$('d').className = 'n'");
    assert_eq!(pixel(&page, 5, 25), [255, 255, 255]);
    eval(&page, "$('d').className = 'v'");
    assert_eq!(pixel(&page, 5, 5), [255, 255, 0]);
    let computed = "(s => [s.position, s.display, s.backgroundColor].join())(\
         getComputedStyle($('d'), '::backdrop'))";
    assert_eq!(eval(&page, computed), "fixed,block,rgb(255, 255, 0)");
    eval(
        &page,
        "document.styleSheets[1].insertRule(\
         'dialog::backdrop { background: #123456 !important }')",
    );
    assert_eq!(pixel(&page, 5, 5), [0x12, 0x34, 0x56]);
}

#[test]
fn the_last_one_shown_is_on_top_and_all_the_rest_is_out_of_reach() {
    let page = load(
        "<style>dialog { margin: 0 }</style><button id=b style='position:absolute; left:0;\
           top:0; width:50px; height:50px'></button>\
         <dialog id=d style='left:100px; top:100px; width:200px; height:100px'>\
           <p id=in style='height:20px'></p>\
           <p id=fixed style='position:fixed; left:400px; top:0; width:20px; height:20px'></p>\
           <dialog id=e style='left:250px; top:120px; width:100px; height:50px'></dialog></dialog>",
    );
    let hits = "[at(5, 5), at(110, 110), at(260, 130), at(340, 130), at(410, 5)].join()";
    assert_eq!(eval(&page, hits), "b,html,html,html,html");
    eval(&page, "$('d').showModal()");
    assert_eq!(eval(&page, hits), "d,in,d,d,fixed");
    eval(&page, "$('e').showModal()");
    assert_eq!(eval(&page, hits), "e,e,e,e,e");
    // What is in a closed one is not shown, in the top layer or not.
    eval(&page, "$('d').close()");
    assert_eq!(eval(&page, hits), "html,html,html,html,html");
    assert_eq!(eval(&page, "rect($('e'))"), "0,0,0,0");
    eval(&page, "$('d').showModal()");
    assert_eq!(eval(&page, hits), "d,in,d,d,fixed");
    eval(&page, "$('e').close(); $('d').close()");
    assert_eq!(eval(&page, hits), "b,html,html,html,html");
}

#[test]
fn a_dialog_that_leaves_its_document_is_no_longer_modal() {
    let page = load("<button id=b>b</button><div id=w><dialog id=d><input id=i></dialog></div>");
    let state = "[$('d').open, $('d').matches(':modal'), at(5, 5), active()].join()";
    eval(&page, "$('b').focus(); $('d').showModal(); hear('d')");
    assert_eq!(eval(&page, state), "true,true,d,i");
    eval(&page, "seen = []; document.body.append($('w'))");
    assert_eq!(eval(&page, state), "true,false,b,body");
    assert_eq!(eval(&page, "heard()"), "", "nobody has closed it");
    eval(&page, "$('d').close(); $('d').showModal(); $('w').remove()");
    assert_eq!(eval(&page, "at(5, 5)"), "b");
    eval(&page, "$('b').focus()");
    assert_eq!(eval(&page, "active()"), "b");
}

/// The attribute alone hides it. The page stays blocked, as in a browser.
#[test]
fn taking_the_attribute_off_does_not_close_it() {
    let page = load("<button id=b>b</button><dialog id=d>x</dialog>");
    eval(&page, "$('d').showModal(); $('d').removeAttribute('open')");
    assert_eq!(
        eval(
            &page,
            "[$('d').matches(':modal'), rect($('d')), at(5, 5)].join(' ')"
        ),
        "true 0,0,0,0 html"
    );
    eval(&page, "$('d').showModal(); $('d').close()");
    assert_eq!(eval(&page, "at(5, 5)"), "b");
}

#[test]
fn what_script_is_told_and_when() {
    let page = load("<button id=b>b</button><dialog id=d><input id=i></dialog>");
    eval(&page, "$('b').focus(); hear('d', 'b', 'i')");
    let step = |call: &str| {
        let returned = eval(&page, &format!("{call}; heard() + ' ret'"));
        returned + " " + &eval(&page, "heard()")
    };
    assert_eq!(
        step("$('d').showModal()"),
        "beforetoggle@d:closed>open! blur@b focus@i ret toggle@d:closed>open"
    );
    assert_eq!(
        step("$('d').close()"),
        "beforetoggle@d:open>closed blur@i focus@b ret toggle@d:open>closed close@d"
    );
    // One `toggle` for all of it, but every `close`.
    eval(
        &page,
        "$('d').show(); $('d').close(); $('d').showModal(); $('d').close(); seen = []",
    );
    assert_eq!(
        eval(&page, "heard()"),
        "close@d toggle@d:closed>closed close@d"
    );
}

#[test]
fn beforetoggle_can_refuse_to_open_it_only() {
    let page = load("<dialog id=d></dialog>");
    let answer = eval(
        &page,
        "(() => { const d = $('d'), o = []; d.onbeforetoggle = e => e.preventDefault();\
           d.showModal(); o.push(d.open); d.show(); o.push(d.open);\
           d.onbeforetoggle = null; d.showModal();\
           d.onbeforetoggle = e => e.preventDefault(); d.close(); o.push(d.open);\
           d.onbeforetoggle = () => d.show(); d.showModal();\
           o.push(d.open, d.matches(':modal')); d.onbeforetoggle = () => { d.open = false };\
           d.close(); o.push(d.open, d.returnValue);\
           d.onbeforetoggle = () => d.remove(); d.showModal(); o.push(d.open);\
           return o.join() })()",
    );
    assert_eq!(answer, "false,false,false,true,false,false,,false");
}

#[test]
fn the_focus_goes_to_the_first_that_can_have_it() {
    let page = load(
        "<button id=out>o</button><dialog id=text>text only</dialog>\
         <dialog id=order><p tabindex=-1 id=p1>x</p><a id=a1 href='#'>a</a></dialog>\
         <dialog id=auto><input id=i2 disabled><input id=j2><input id=k2 autofocus></dialog>\
         <dialog id=itself autofocus><input id=i3></dialog>\
         <dialog id=hidden><div style='display:none'><input id=i4></div>\
           <input id=j4 style='visibility:hidden'><button id=k4>k</button></dialog>\
         <dialog id=never style='display:none!important'><input id=i5></dialog>",
    );
    let answer = eval(
        &page,
        "['text', 'order', 'auto', 'itself', 'hidden', 'never'].map(d => { const o = [];\
           for (const show of ['showModal', 'show']) { $('out').focus(); $(d)[show]();\
             o.push(active()); $('out').focus(); o.push(active()); $(d).close(); }\
           return o.join() }).join(' ')",
    );
    assert_eq!(
        answer,
        "text,text,text,out a1,a1,a1,out k2,k2,k2,out itself,itself,itself,out \
         k4,k4,k4,out body,body,out,out"
    );
}

#[test]
fn the_focus_comes_back() {
    let page = load(
        "<button id=b>b</button><button id=c>c</button><dialog id=d><input id=i>\
           <button id=x>x</button></dialog><dialog id=e><input id=ei></dialog>",
    );
    let then = |script: &str| eval(&page, &format!("{script}; active()"));
    assert_eq!(then("$('d').showModal(); $('d').close()"), "body");
    assert_eq!(
        then("$('b').focus(); $('d').showModal(); $('x').focus(); $('d').close()"),
        "b"
    );
    // Not if the user has gone elsewhere, which only a modal one prevents.
    assert_eq!(
        then("$('b').focus(); $('d').show(); $('c').focus(); $('d').close()"),
        "c"
    );
    eval(
        &page,
        "$('c').focus(); $('d').showModal(); $('e').showModal()",
    );
    assert_eq!(then(""), "ei");
    assert_eq!(then("$('e').close()"), "i");
    assert_eq!(then("$('d').close()"), "c");
    assert_eq!(
        then("$('b').focus(); $('d').showModal(); $('b').remove(); $('d').close()"),
        "body"
    );
}

#[test]
fn the_focus_in_a_shadow_tree_of_it_comes_back_too() {
    let page = load("<button id=b>b</button><dialog id=d><div id=host></div></dialog>");
    eval(
        &page,
        "globalThis.inner = $('host').attachShadow({ mode: 'open' })\
             .appendChild(document.createElement('input'));\
         $('b').focus(); $('d').show(); inner.focus()",
    );
    assert_eq!(eval(&page, "inner.matches(':focus')"), "true");
    assert_eq!(eval(&page, "$('d').close(); active()"), "b");
    eval(&page, "$('d').showModal(); inner.focus()");
    assert_eq!(eval(&page, "inner.matches(':focus')"), "true");
}

#[test]
fn escape_closes_the_topmost_unless_the_page_refuses() {
    let page = load(
        "<button id=b>b</button><dialog id=d><input id=i></dialog>\
         <dialog id=e><input id=ei></dialog>",
    );
    let state = "heard() + ' ' + [$('d').open, $('e').open, active()].join()";
    eval(
        &page,
        "$('b').focus(); hear('d', 'e'); $('d').showModal(); $('e').showModal()",
    );
    eval(&page, "seen = []");
    press(&page, "Escape");
    assert_eq!(
        eval(&page, state),
        "cancel@e! beforetoggle@e:open>closed toggle@e:open>closed close@e true,false,i"
    );
    eval(&page, "$('d').oncancel = e => e.preventDefault()");
    press(&page, "Escape");
    assert_eq!(eval(&page, state), "cancel@d! true,false,i");
    eval(
        &page,
        "$('d').oncancel = null; $('i').onkeydown = e => e.preventDefault()",
    );
    press(&page, "Escape");
    assert_eq!(eval(&page, state), " true,false,i");
    eval(&page, "document.activeElement.blur()");
    press(&page, "Escape");
    assert_eq!(
        eval(&page, state),
        "cancel@d! beforetoggle@d:open>closed toggle@d:open>closed close@d false,false,b"
    );
    eval(&page, "$('d').show(); seen = []");
    eval(&page, "seen = []");
    press(&page, "Escape");
    assert_eq!(eval(&page, "heard() + $('d').open"), "true");
}

#[test]
fn neither_clicks_nor_keys_get_past_a_modal_one() {
    let page = load(
        "<button id=b style='position:absolute; left:0; top:0; width:50px; height:50px'></button>\
         <input id=o style='position:absolute; left:0; top:60px'>\
         <dialog id=d style='width:100px; height:50px'><input id=i><button id=x>x</button>\
         </dialog>",
    );
    eval(
        &page,
        "$('o').focus(); hear('b', 'd'); $('d').showModal(); seen = []",
    );
    eval(&page, "seen = []");
    click(&page, 10.0, 10.0);
    assert_eq!(
        eval(&page, "heard() + ' ' + active()"),
        "focus@d click@d! d"
    );
    click(&page, 10.0, 65.0);
    press(&page, "z");
    assert_eq!(
        eval(&page, "[$('o').value, $('i').value, active()].join()"),
        ",,d"
    );
    let mut stops = Vec::new();
    for _ in 0..3 {
        press(&page, "Tab");
        stops.push(eval(&page, "active()"));
    }
    assert_eq!(stops, ["i", "x", "i"]);
    // Script can still click there, but not put the focus there.
    eval(&page, "seen = []; $('b').click(); $('b').focus()");
    assert_eq!(eval(&page, "heard() + ' ' + active()"), "click@b! i");
    eval(&page, "$('d').close()");
    click(&page, 10.0, 10.0);
    assert_eq!(eval(&page, "active()"), "b");
}

#[test]
fn a_form_of_the_dialog_method_closes_it_with_the_button_s_value() {
    let page = load(
        "<dialog id=d><form method=dialog id=f><input id=i><button id=ok value=yes>ok</button>\
           <button id=no>n</button><input type=submit id=s value=sub>\
           <button id=other formmethod=dialog value=fm form=g>o</button></form>\
           <form id=g action='/nowhere'></form></dialog>\
         <form id=h method=dialog><button id=outside value=x>h</button></form>",
    );
    let result = "[$('d').open, $('d').returnValue].join()";
    let after = |script: &str| {
        eval(
            &page,
            "$('d').open || $('d').showModal(); $('d').returnValue = 'old'",
        );
        eval(&page, script);
        eval(&page, result)
    };
    assert_eq!(after("$('ok').click()"), "false,yes");
    assert_eq!(after("$('no').click()"), "false,old");
    assert_eq!(after("$('s').click()"), "false,sub");
    assert_eq!(after("$('other').click()"), "false,fm");
    // No button at all is not one without a value.
    assert_eq!(after("$('f').submit()"), "false,");
    assert_eq!(after("$('f').requestSubmit()"), "false,");
    assert_eq!(after("$('f').requestSubmit($('ok'))"), "false,yes");
    assert_eq!(after("$('outside').click()"), "true,old");
    eval(&page, "$('i').focus()");
    press(&page, "Enter");
    assert_eq!(eval(&page, result), "false,yes");
    assert_eq!(
        after("$('f').onsubmit = e => e.preventDefault(); $('ok').click()"),
        "true,old"
    );
    assert_eq!(
        eval(&page, "location.pathname + $('f').method"),
        "blankdialog"
    );
}

/// The dialog of a frame blocks the frame, that of the page the frame too.
#[test]
fn a_modal_one_blocks_its_document_and_the_frames_in_it() {
    let page = load(
        "<button id=b style='position:absolute; left:0; top:300px; width:50px; height:50px'>\
         </button><iframe id=f style='position:absolute; left:0; top:0; width:300px;\
           height:200px; border:0' srcdoc=\"<!DOCTYPE html><body style='margin:0'><input id=fi \
             style='position:absolute; left:0; top:0; width:60px; height:30px'>\
             <dialog id=fd style='padding:0; border:0; width:100px; height:50px'></dialog>\">\
         </iframe><dialog id=d>x</dialog>",
    );
    eval(
        &page,
        "globalThis.fd = $('f').contentDocument; globalThis.inner = fd.getElementById('fd');\
         globalThis.fi = fd.getElementById('fi'); inner.showModal()",
    );
    let hits = "[name(fd.elementFromPoint(5, 5)), at(5, 5), at(5, 305)].join()";
    assert_eq!(eval(&page, "rect(inner)"), "100,75,100,50");
    assert_eq!(eval(&page, hits), "fd,f,b");
    eval(&page, "inner.close()");
    click(&page, 5.0, 5.0);
    assert_eq!(eval(&page, "name(fd.activeElement)"), "fi");
    eval(&page, "$('d').showModal()");
    assert_eq!(eval(&page, hits), "html,d,d");
    assert_eq!(eval(&page, "fi.focus(); active()"), "d");
    click(&page, 5.0, 5.0);
    assert_eq!(eval(&page, "active()"), "d");
}

/// The next document has a top layer of its own, and nobody is told there of what
/// happened in the last.
#[test]
fn a_new_document_starts_without_any() {
    let page = load("<dialog id=d>x</dialog>");
    page.eval_to_string("$('d').showModal(); $('d').close(); $('d').showModal()")
        .unwrap();
    page.load_html(&format!(
        "{HEAD}<button id=b>b</button><dialog id=d>y</dialog>"
    ))
    .unwrap();
    assert_eq!(eval(&page, "hear('d'); at(5, 5)"), "b");
    assert_eq!(eval(&page, "heard() + $('d').matches(':modal')"), "false");
}

/// A dialog that nothing refers to any more when it is told that it is closed.
#[test]
fn a_dialog_script_has_let_go_of_is_told_all_the_same() {
    let page = load("");
    page.eval_to_string(
        "(() => { const d = document.body.appendChild(document.createElement('dialog'));\
           d.onclose = () => seen.push('closed'); d.showModal(); d.close(); d.remove();\
           document.body.append(d); d.replaceWith(d) })()",
    )
    .unwrap();
    assert_eq!(eval(&page, "''"), "");
    assert_eq!(eval(&page, "heard()"), "closed");
}

/// A frame that goes with a dialog open in it takes the top layer along.
#[test]
fn removing_the_frame_of_an_open_one_leaves_nothing_behind() {
    let page = load("<button id=b>b</button><iframe id=f srcdoc='<dialog id=d>x</dialog>'>");
    eval(
        &page,
        "$('f').contentDocument.getElementById('d').showModal(); $('f').remove()",
    );
    click(&page, 5.0, 5.0);
    assert_eq!(eval(&page, "active()"), "b");
    eval(
        &page,
        "$('b').after(Object.assign(document.createElement('iframe'), { id: 'g' }))",
    );
    assert_eq!(
        eval(&page, "$('g').contentDocument.activeElement.localName"),
        "body"
    );
}

#[test]
fn a_style_can_ask_whether_it_is_open() {
    let page = load(
        "<style>:open { text-indent: 3px }</style><dialog id=d>x</dialog>\
         <details id=e><summary>s</summary></details><p id=p>",
    );
    let state = "[d, e, p].map(x => x.matches(':open') + getComputedStyle(x).textIndent).join()";
    assert_eq!(eval(&page, state), "false0px,false0px,false0px");
    eval(&page, "d.show(); e.open = true");
    assert_eq!(eval(&page, state), "true3px,true3px,false0px");
    eval(
        &page,
        "d.close(); e.open = false; p.setAttribute('open', '')",
    );
    assert_eq!(eval(&page, state), "false0px,false0px,false0px");
}

/// The dialog scrolls what is in it, which is no matter to what it does not contain.
#[test]
fn a_fixed_element_in_it_is_seen_outside_of_it() {
    let fixed = "position: fixed; left: 0; width: 10px; height: 10px; background: #00f";
    let page = load(&format!(
        "<dialog id=d>text<i style='{fixed}; top: 0'></i>\
           <div style='{fixed}; top: 20px'></div></dialog><script>d.showModal()</script>"
    ));
    assert_eq!(pixel(&page, 5, 5), [0, 0, 255], "in a line of text");
    assert_eq!(pixel(&page, 5, 25), [0, 0, 255], "in a block");
}

#[test]
fn a_hidden_ancestor_or_a_table_column_around_it() {
    let page = load(
        "<div style='visibility: hidden'><dialog id=d>x</dialog></div>\
         <div style='display: table-column'><dialog id=e>y</dialog></div>",
    );
    eval(&page, "d.showModal()");
    assert_eq!(
        eval(&page, "getComputedStyle(d).visibility"),
        "visible",
        "nothing around it matters to it"
    );
    eval(&page, "d.close(); e.showModal()");
    assert_eq!(
        eval(&page, "rect(e)"),
        "0,0,0,0",
        "a column has no contents"
    );
}

/// An image that sends the form tells where it was clicked.
#[test]
fn an_image_button_of_it_returns_where_it_was_clicked() {
    let page = load(
        "<dialog id=d style='position: fixed; inset: 0; margin: 0'>\
           <form method=dialog><input type=image id=i width=40 height=30></form></dialog>\
         <script>d.showModal(); hear('d')</script>",
    );
    assert_eq!(eval(&page, "rect(i)"), "0,0,40,30");
    click(&page, 12.0, 7.0);
    assert_eq!(eval(&page, "d.open + d.returnValue"), "false12,7");
    eval(&page, "d.showModal(); i.click()");
    assert_eq!(
        eval(&page, "d.returnValue"),
        "0,0",
        "a click of script is nowhere"
    );
}
