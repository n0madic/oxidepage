//! What can have the focus, where it goes in shadow trees, what it scrolls, and
//! `autofocus`. The expected values are what Chrome answers.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use oxidepage_bindings::{KeyEventKind, KeyInput, Modifiers};
use oxidepage_page::{Page, PageOptions, ResourcePolicy, WaitUntil, load_html_page};

const HEAD: &str = "<!DOCTYPE html><body style='margin:0; font:10px/10px Ahem'>\
    <script>const name = e => e && (e.id || e.localName);\
    const active = () => name(document.activeElement);\
    const tried = e => { document.activeElement.blur(); e.focus(); return active() };</script>";

fn load(body: &str) -> Page {
    let page = load_html_page(&format!("{HEAD}{body}"), PageOptions::default()).unwrap();
    page.settle(Duration::from_secs(5));
    page
}

fn eval(page: &Page, expr: &str) -> String {
    page.eval_to_string(expr).expect("eval")
}

fn tab(page: &Page) -> String {
    for kind in [KeyEventKind::Down, KeyEventKind::Up] {
        page.dispatch_key(KeyInput {
            kind,
            key: "Tab",
            modifiers: Modifiers::default(),
            repeat: false,
            text: None,
            code: None,
            location: 0,
        });
    }
    eval(page, "active()")
}

#[test]
fn only_what_is_shown_and_meant_for_it_can_have_it() {
    let page = load(
        "<div id=div>x</div><div id=ti tabindex=-1>x</div><a id=a>x</a><a id=ah href=#>x</a>\
         <button id=none style='display:none'>x</button>\
         <button id=hidden style='visibility:hidden'>x</button><button id=off disabled>x</button>\
         <p id=ce contenteditable>x</p><iframe id=fr></iframe><video id=vi></video>\
         <video id=vc controls></video><label id=la><input id=in></label>",
    );
    let ids = "div ti a ah none hidden off ce fr vi vc la";
    assert_eq!(
        eval(
            &page,
            &format!("'{ids}'.split(' ').map(i => tried(window[i])).join(' ')")
        ),
        "body ti body ah body body body ce fr body vc in"
    );
}

#[test]
fn it_is_brought_into_view_unless_told_not_to() {
    let page = load(
        "<div style='height:3000px'></div><button id=b style='height:20px'>x</button>\
         <div style='height:3000px'></div>",
    );
    eval(&page, "b.focus({ preventScroll: true })");
    assert_eq!(eval(&page, "active() + scrollY"), "b0");
    let from_the_middle = "Math.abs(b.getBoundingClientRect().top + 10 - innerHeight / 2) <= 1";
    eval(&page, "b.blur(); b.focus()");
    assert_eq!(eval(&page, from_the_middle), "true");
    eval(
        &page,
        "scrollBy(0, 50); var was = scrollY; b.blur(); b.focus()",
    );
    assert_eq!(eval(&page, "scrollY === was"), "true", "it was in view");
}

#[test]
fn a_shadow_tree_keeps_to_itself_what_has_it() {
    let page = load(
        "<style>div:focus { text-indent: 3px }</style><div id=h></div><input id=out><script>\
           const root = h.attachShadow({ mode: 'open', delegatesFocus: true });\
           root.innerHTML = '<input id=one><input id=two autofocus>';\
           const inner = () => name(root.activeElement) + ' ' + active();\
         </script>",
    );
    assert_eq!(
        eval(&page, "root.delegatesFocus + ' ' + inner()"),
        "true two h"
    );
    assert_eq!(eval(&page, "h.blur(); inner()"), "null body");
    assert_eq!(eval(&page, "h.focus(); inner()"), "two h");
    assert_eq!(
        eval(
            &page,
            "[':focus', ':focus-within'].map(s => h.matches(s)).join()"
        ),
        "true,true"
    );
    let styled = "getComputedStyle(h).textIndent";
    assert_eq!(eval(&page, styled), "3px");
    assert_eq!(
        eval(
            &page,
            "root.getElementById('one').focus(); h.focus(); inner()"
        ),
        "one h"
    );
    assert_eq!(eval(&page, "out.focus(); inner()"), "null out");
    assert_eq!(eval(&page, "h.matches(':focus')"), "false");
    assert_eq!(eval(&page, styled), "0px");
}

#[test]
fn the_tab_key_goes_past_what_is_not_shown() {
    let page = load(
        "<input id=a><input id=b style='display:none'><div style='visibility:hidden'>\
           <input id=c></div><details><summary id=s>x</summary><input id=d></details>\
         <input id=e disabled><input id=f>",
    );
    assert_eq!([(); 3].map(|()| tab(&page)), ["a", "s", "f"]);
}

#[test]
fn autofocus_is_for_the_first_that_can_have_it_and_only_once() {
    let page = load(
        "<script>var seen = []; addEventListener('focus', e => seen.push(name(e.target)), true)\
         </script><input id=a autofocus style='display:none'><input id=b autofocus>\
         <input id=c autofocus>",
    );
    assert_eq!(eval(&page, "active() + ' ' + seen"), "b b");
    eval(
        &page,
        "b.blur(); document.body.append(Object.assign(\
         document.createElement('input'), { autofocus: true }))",
    );
    page.settle(Duration::from_secs(5));
    assert_eq!(
        eval(&page, "active()"),
        "body",
        "the page has started long ago"
    );
}

#[test]
fn autofocus_yields_to_script_to_the_address_and_to_a_dialog() {
    let script = load("<input id=a><input id=b autofocus><script>a.focus()</script>");
    assert_eq!(eval(&script, "active()"), "a");

    let dialog =
        load("<dialog id=d>x</dialog><script>d.show(); d.close()</script><input autofocus>");
    assert_eq!(eval(&dialog, "active()"), "body");

    let options = PageOptions {
        url: Some("https://page.example/#there".into()),
        ..PageOptions::default()
    };
    let html = format!("{HEAD}<p id=there>x</p><input id=b autofocus>");
    let page = load_html_page(&html, options).unwrap();
    page.settle(Duration::from_secs(5));
    assert_eq!(eval(&page, "active()"), "body");
}

#[test]
fn a_frame_of_the_same_site_can_have_it_and_another_cannot() {
    let inner = "<input id=i autofocus>";
    let same = load(&format!("<iframe id=f srcdoc='{inner}'></iframe>"));
    assert_eq!(
        eval(
            &same,
            "active() + ' ' + name(f.contentDocument.activeElement)"
        ),
        "f i"
    );
    let other = load(&format!(
        "<iframe id=f src='data:text/html,{inner}'></iframe>"
    ));
    assert_eq!(eval(&other, "active()"), "body");
}

/// Answers with the page, and only a while later with its style sheet.
fn serve_with_a_slow_sheet(html: String, css: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let mut head = Vec::new();
            let mut chunk = [0u8; 2048];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut chunk) {
                    Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            let is_sheet = head.starts_with(b"GET /slow.css");
            if is_sheet {
                std::thread::sleep(Duration::from_millis(300));
            }
            let (kind, body) = if is_sheet {
                ("text/css", css)
            } else {
                ("text/html", &*html)
            };
            let _ = write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    port
}

/// The sheet may be what hides an element, so nothing gets the focus before it is there.
#[test]
fn autofocus_waits_for_the_style_sheets() {
    let html = format!(
        "{HEAD}<script>var seen = [];\
           addEventListener('focus', e => seen.push(name(e.target)), true)</script>\
         <link rel=stylesheet href=/slow.css><input id=a autofocus><input id=b autofocus>"
    );
    let port = serve_with_a_slow_sheet(html, "#a { display: none }");
    let page = Page::new(PageOptions {
        policy: Some(ResourcePolicy::permissive_localhost()),
        ..PageOptions::default()
    })
    .unwrap();
    let url = format!("http://127.0.0.1:{port}/");
    page.navigate(&url, WaitUntil::DomContentLoaded).unwrap();
    page.settle(Duration::from_secs(5));
    assert_eq!(eval(&page, "active() + ' ' + seen"), "b b");
}
