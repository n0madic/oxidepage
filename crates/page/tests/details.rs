//! `<details>`: what is shown of it, what opens it and what it tells of that.

use std::time::Duration;

use oxidepage_bindings::{Modifiers, MouseEventKind, MouseInput};
use oxidepage_page::{Page, PageOptions, load_html_page};

const HEAD: &str = "<!DOCTYPE html><body style='margin:0; font:10px/10px Ahem'>\
    <style>p { margin: 0 } summary { list-style: none }</style>\
    <script>const $ = id => document.getElementById(id); var seen = [];\
    const visible = ids => ids.split(' ').filter(id => $(id).checkVisibility()).join(' ');\
    const heard = e => seen.push([e.target.id, e.constructor.name, e.type, e.oldState,\
      e.newState, e.bubbles, e.cancelable, e.isTrusted].join());</script>";

const ONE: &str = "<details id=d>loose<summary id=s>S <b id=in_s>b</b></summary>\
    <p id=p>text <i id=in_p>i</i></p><summary id=second>T</summary></details>";

fn load(body: &str) -> Page {
    load_html_page(&format!("{HEAD}{body}"), PageOptions::default()).unwrap()
}

fn eval(page: &Page, expr: &str) -> String {
    let value = page.eval_to_string(expr).expect("eval");
    page.settle(Duration::from_secs(5));
    value
}

#[test]
fn a_closed_one_shows_its_summary_only() {
    let page = load(ONE);
    let state = "visible('d s in_s p in_p second') + ' ' + $('d').offsetHeight";
    assert_eq!(eval(&page, state), "d s in_s 10");
    eval(&page, "$('d').setAttribute('open', '')");
    assert_eq!(eval(&page, state), "d s in_s p in_p second 40");
    eval(&page, "$('d').open = false");
    assert_eq!(eval(&page, state), "d s in_s 10");
}

/// The author's `display` shows nothing that is closed, and a part of it that
/// is not rendered has its style all the same.
#[test]
fn what_is_closed_keeps_its_style_and_stays_closed_whatever_css_says() {
    let page = load(
        "<style>#d { display: flex } #p { display: flex !important }</style>\
         <details id=d><summary id=s>S</summary><p id=p>text</p></details>\
         <div><details id=c style='display:contents'><summary id=cs>S</summary>\
         <p id=cp>text</p></details></div>\
         <span><details id=n style='display:inline'>loose <summary id=ns>S</summary>\
         <i id=ni>text</i></details></span>",
    );
    assert_eq!(
        eval(
            &page,
            "visible('s p cs cp ns ni') + ' ' + getComputedStyle($('p')).display"
        ),
        "s cs ns flex"
    );
}

#[test]
fn a_part_that_comes_later_is_closed_too_and_the_first_summary_is_the_one() {
    let page = load("<details id=d><p id=p>text</p></details>");
    assert_eq!(eval(&page, "visible('d p') + $('d').offsetHeight"), "d0");
    let expr = "$('d').insertAdjacentHTML('beforeend',\
                  '<summary id=a>A</summary><i id=i>i</i><summary id=b>B</summary>');\
                const both = visible('a i b'); $('a').remove(); both + ' ' + visible('i b')";
    assert_eq!(eval(&page, expr), "a b");
}

#[test]
fn the_rendered_text_is_what_is_shown() {
    let page = load(ONE);
    let text = "JSON.stringify(['d', 's', 'p', 'in_p'].map(id => $(id).innerText))";
    assert_eq!(eval(&page, text), r#"["S b","S b","",""]"#);
    eval(&page, "$('d').open = true");
    assert_eq!(
        eval(&page, text),
        r#"["loose\nS b\n\ntext i\n\nT","S b","text i","i"]"#
    );
}

#[test]
fn a_click_on_the_summary_opens_and_closes() {
    let page = load(ONE);
    let click = |id: &str| {
        eval(
            &page,
            &format!("$('{id}').click(); $('d').open + ' ' + $('d').hasAttribute('open')"),
        )
    };
    assert_eq!(click("in_s"), "true true");
    assert_eq!(click("second"), "true true", "not the summary of it");
    assert_eq!(click("p"), "true true");
    assert_eq!(click("s"), "false false");
    eval(
        &page,
        "$('s').addEventListener('click', e => e.preventDefault())",
    );
    assert_eq!(click("s"), "false false", "cancelled");
}

/// What is inside the summary and has a use of its own is not the summary.
#[test]
fn a_click_on_a_control_in_the_summary_is_for_the_control() {
    let page = load(
        "<details id=d><summary><a id=a href='#x'>a</a><button id=b type=button>b</button>\
         <input id=i type=checkbox><label id=l>l</label></summary></details>",
    );
    assert_eq!(
        eval(
            &page,
            "['a', 'b', 'i'].map(id => { $(id).click(); return $('d').open }).join()\
             + ' ' + $('i').checked",
        ),
        "false,false,false true"
    );
    assert_eq!(eval(&page, "location.hash"), "#x", "the link was followed");
}

#[test]
fn a_toggle_is_told_of_in_a_task_and_only_the_last_of_several() {
    let page = load(ONE);
    eval(&page, "$('d').addEventListener('toggle', heard); 0");
    assert_eq!(
        eval(
            &page,
            "$('s').click(); const now = seen.length; Promise.resolve().then(() => \
             seen.push('microtask')); String(now)",
        ),
        "0"
    );
    assert_eq!(
        eval(&page, "seen.splice(0).join(' ')"),
        "microtask d,ToggleEvent,toggle,closed,open,false,false,true"
    );
    // Three changes in one task are one event, from the first state to the last.
    eval(
        &page,
        "$('d').open = false; $('d').open = true; $('d').open = false",
    );
    assert_eq!(
        eval(&page, "seen.splice(0).join(' ')"),
        "d,ToggleEvent,toggle,open,closed,false,false,true"
    );
    // A new value of the attribute changes nothing.
    eval(
        &page,
        "$('d').setAttribute('open', 'a'); $('d').setAttribute('open', 'b')",
    );
    assert_eq!(eval(&page, "seen.splice(0).length"), "1");
}

/// One that is open from the start says so, in the document or not, and an
/// element that nothing refers to any more is kept until it has.
#[test]
fn one_that_starts_open_tells_of_it() {
    let page = load(
        "<script>addEventListener('toggle', heard, true)</script>\
         <details id=parsed open></details><details id=closed></details>",
    );
    page.settle(Duration::from_secs(5));
    eval(
        &page,
        "(() => { const made = document.createElement('details'); made.id = 'made';\
           made.ontoggle = heard; made.open = true;\
           const box = document.createElement('div');\
           box.innerHTML = '<details open id=markup></details>';\
           box.firstChild.ontoggle = heard;\
           document.body.append(box.firstChild.cloneNode()) })()",
    );
    assert_eq!(
        eval(
            &page,
            "seen.map(e => e.replace(/,ToggleEvent,toggle,closed,open.*/, '')).join()"
        ),
        "parsed,made,markup,markup"
    );
}

#[test]
fn a_toggle_event_can_be_made() {
    let page = load("");
    assert_eq!(
        eval(
            &page,
            "const e = new ToggleEvent('toggle', { oldState: 'a', newState: 'b', bubbles: true });\
             const f = new ToggleEvent('x');\
             [e.oldState, e.newState, e.bubbles, e.isTrusted, f.oldState + '|' + f.newState,\
              e instanceof Event].join()",
        ),
        "a,b,true,false,|,true"
    );
}

/// A real click, at 5 px into the element `id`.
fn click_on(page: &Page, id: &str) {
    let at = eval(
        page,
        &format!("(r => r.x + ',' + r.y)($('{id}').getBoundingClientRect())"),
    );
    let (x, y) = at.split_once(',').expect("two numbers");
    let place = |text: &str| text.parse::<f32>().expect("a number") + 5.0;
    for (kind, buttons) in [
        (MouseEventKind::Move, 0),
        (MouseEventKind::Down, 1),
        (MouseEventKind::Up, 0),
    ] {
        page.dispatch_mouse(MouseInput {
            kind,
            x: place(x),
            y: place(y),
            button: 0,
            buttons,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
    }
}

#[test]
fn a_real_click_opens_it_and_only_the_summary_of_it_takes_the_focus() {
    let page = load(ONE);
    let state = "$('d').open + ' ' + document.activeElement.id";
    click_on(&page, "in_s");
    assert_eq!(eval(&page, state), "true s");
    click_on(&page, "second");
    assert_eq!(eval(&page, state), "true ");
    assert_eq!(
        eval(
            &page,
            "['s', 'second', 'd'].map(id => $(id).tabIndex).join()"
        ),
        "0,-1,-1"
    );
}

/// The triangle of the summary is a part of it, unless the author wants none.
#[test]
fn the_summary_has_a_marker_that_turns() {
    let page = load(
        "<style>summary { list-style: revert }</style>\
         <details id=d><summary id=s><b id=in_s>S</b></summary>text</details>",
    );
    let state = "(s => [s.display, s.listStyleType, s.listStylePosition].join(' ') + ' ' +\
                 ($('in_s').getBoundingClientRect().x > 0))(getComputedStyle($('s')))";
    assert_eq!(
        eval(&page, state),
        "list-item disclosure-closed inside true"
    );
    eval(&page, "$('s').click()");
    assert_eq!(eval(&page, state), "list-item disclosure-open inside true");
}

/// A script that comes after the markup is in time to listen, and a task of a
/// document that is gone does not run, in no window.
#[test]
fn who_hears_of_a_toggle_is_the_window_the_element_is_in() {
    let page = load(
        "<details id=d open></details><script src='data:text/javascript,0'></script>\
         <script>$('d').ontoggle = heard</script><iframe id=f></iframe>",
    );
    page.settle(Duration::from_secs(5));
    assert_eq!(eval(&page, "seen.splice(0).length"), "1");
    eval(
        &page,
        "addEventListener('toggle', heard, true);\
         const inner = $('f').contentDocument.createElement('details');\
         inner.ontoggle = heard; inner.open = true; $('f').remove();\
         const inert = new DOMParser().parseFromString('<details open>', 'text/html');\
         inert.addEventListener('toggle', heard, true); 0",
    );
    assert!(page.is_idle(), "nothing is owed");
    assert_eq!(eval(&page, "seen.join(' ')"), "");
}

#[test]
fn a_frame_hears_of_its_own() {
    let page = load(
        "<iframe id=f srcdoc=\"<details id=d ontoggle='parent.seen.push(event.newState +\
         (event.view === undefined) + (event instanceof ToggleEvent))'>\
         <summary id=s>S</summary></details>\"></iframe>",
    );
    page.settle(Duration::from_secs(5));
    eval(&page, "$('f').contentDocument.getElementById('s').click()");
    assert_eq!(eval(&page, "seen.join()"), "opentruetrue");
}
