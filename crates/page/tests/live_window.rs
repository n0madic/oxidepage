//! `iframe.contentWindow` is the frame's window, for script of its origin
//! (ADR-0054 D4), and what is left of one that is gone (D5).

use std::time::Duration;

use oxidepage_js::JsValue;
use oxidepage_page::{Page, PageOptions, ResourcePolicy};

const SETTLE: Duration = Duration::from_millis(400);

/// The page of `body`. Script there has `read(get)`: what `get` returns as a
/// string, or the name of what it throws.
fn page_of(body: &str) -> Page {
    let page = Page::new(PageOptions {
        policy: Some(ResourcePolicy::permissive_localhost()),
        ..PageOptions::default()
    })
    .unwrap();
    page.load_html(&format!(
        "<!doctype html><body><script>window.log = [];\
         window.read = (get) => {{ try {{ return String(get()); }} catch (e) {{ return e.name; }} }};\
         </script>{body}</body>"
    ))
    .unwrap();
    page.settle(SETTLE);
    page
}

#[track_caller]
fn text(page: &Page, source: &str) -> String {
    match page.eval(source).unwrap() {
        JsValue::String(s) => s,
        other => format!("{other:?}"),
    }
}

/// What each of `members` reads as, in one line.
#[track_caller]
fn each(page: &Page, members: &[&str]) -> String {
    let list: Vec<String> = members.iter().map(|m| format!("() => {m}")).collect();
    text(page, &format!("[{}].map(read).join()", list.join(", ")))
}

#[test]
fn a_frames_window_has_everything_that_its_own_script_sees() {
    let page = page_of(
        "<iframe id=f srcdoc=\"<script>var declared = 1; let lexical = 2;\
         function twice(x) { return 2 * x; } class Kept {}</script>\"></iframe>\
         <script>window.w = f.contentWindow;</script>",
    );
    assert_eq!(
        each(
            &page,
            &[
                "w.declared",
                "w.twice(21)",
                "w.eval('lexical')",
                "w.Object !== Object",
                "w.eval('({})') instanceof w.Object",
                "w.document.body instanceof w.HTMLElement",
                "w instanceof w.Window",
                "Object.getPrototypeOf(w) === w.Window.prototype",
                "w",
                "typeof w.nosuch",
                "'declared' in w",
                "'nosuch' in w",
                "Object.keys(w).includes('declared')",
                "w.getComputedStyle(w.document.body).display",
                "w.navigator.userAgent === navigator.userAgent",
                "new w.Function('return this')() === w.eval('window')",
            ]
        ),
        "1,42,2,true,true,true,true,true,[object Window],undefined,true,false,true,block,true,true"
    );
    // And takes what script of the page gives it.
    assert_eq!(
        each(
            &page,
            &[
                "(w.given = { from: 'page' }, w.eval('given.from'))",
                "w.eval('given') === w.given",
                "delete w.given",
                "w.eval('typeof given')",
                "Reflect.defineProperty(w, 'fixed', { value: 7, enumerable: true, configurable: true })",
                "w.eval('fixed')",
                "Object.getOwnPropertyDescriptor(w, 'fixed').value",
                "Object.getOwnPropertyDescriptor(w, 'nosuch')",
                "(w.name = 'renamed', window.renamed === w)",
                "(() => { 'use strict'; w.window = 1; })()",
                "(() => { 'use strict'; w[0] = 1; })()",
                "Reflect.setPrototypeOf(w, null)",
                "Reflect.preventExtensions(w)",
            ]
        ),
        "page,true,true,undefined,true,7,7,undefined,true,TypeError,TypeError,false,false"
    );
}

/// Whoever names a window from outside gets the one object for it.
#[test]
fn a_window_is_one_object_to_those_outside_it() {
    let page = page_of(
        "<iframe id=f srcdoc=\"<iframe id=inner></iframe><script>\
         addEventListener('message', (e) => parent.postMessage('back', '*'));</script>\"></iframe>\
         <script>window.w = f.contentWindow;\
         addEventListener('message', (e) => log.push(e.source === w, e.data));</script>",
    );
    assert_eq!(
        each(
            &page,
            &[
                "w === f.contentWindow",
                "w === window[0]",
                "w === f.contentDocument.defaultView",
                "w === w.window",
                "w === w.self",
                "w === w.frames",
                "w.parent === window",
                "w.top === window",
                "w[0].parent === w",
                "w[0].top === window",
                "w[0] === w.document.getElementById('inner').contentWindow",
                "w.frameElement === f",
                // To itself the frame is its global object, whoever asks.
                "w.eval('window === self && window === document.defaultView')",
                "w.eval('parent.frames[0] === window')",
                "new w.UIEvent('x', { view: w }).view === w",
            ]
        ),
        ["true"; 15].join(",")
    );
    text(&page, "w.postMessage('there', '*'); ''");
    page.settle(SETTLE);
    assert_eq!(text(&page, "log.join()"), "true,back");
}

/// `w.member()` passes the proxy as `this`.
#[test]
fn members_of_a_window_take_its_proxy_as_this() {
    let page = page_of(
        "<iframe id=f width=200 height=90 style='border: 0' \
         srcdoc=\"<div style='height: 900px'></div>\"></iframe>\
         <script>window.w = f.contentWindow;</script>",
    );
    assert_eq!(
        each(
            &page,
            &[
                "w.matchMedia('(max-width: 200px)').matches",
                "[w.innerWidth, w.innerHeight].join('x')",
                "(w.scrollTo(0, 50), w.scrollY + '/' + scrollY)",
                "(w.addEventListener('hey', (e) => log.push('heard ' + (e.target === w))), 1)",
                "w.dispatchEvent(new w.Event('hey'))",
                "w.dispatchEvent(new Event('hey'))",
                "(w.onhashchange = () => {}, typeof w.eval('onhashchange'))",
                "w.setTimeout(() => log.push('timer'), 0) > 0",
                "w.requestAnimationFrame(() => log.push('frame')) > 0",
                "w.queueMicrotask(() => log.push('micro'))",
                // Not just any object will do.
                "w.addEventListener.call({}, 'hey', () => {})",
                "w.matchMedia.call(document, 'all')",
            ]
        ),
        "true,200x90,50/0,1,true,true,function,true,true,undefined,TypeError,TypeError"
    );
    page.settle(SETTLE);
    let log = text(&page, "log.sort().join()");
    assert_eq!(log, "frame,heard true,heard true,micro,timer");
}

/// The object stays while the frame goes places, and each access asks anew
/// whose window it is.
#[test]
fn a_kept_window_opens_only_while_the_frame_is_of_the_origin() {
    let page = page_of(
        "<iframe id=f srcdoc=\"<script>var here = 'first';</script>\"></iframe>\
         <script>window.w = f.contentWindow; window.old = w.eval('window');\
         window.place = w.location; window.oldFn = w.eval('(() => here)');</script>",
    );
    assert_eq!(each(&page, &["w.here", "oldFn()"]), "first,first");

    // To another document of the origin: the same object, another window.
    text(
        &page,
        "f.srcdoc = '<script>var here = \"second\";</script>'; ''",
    );
    page.settle(SETTLE);
    assert_eq!(
        each(
            &page,
            &[
                "w === f.contentWindow",
                "w.here",
                "w.document === f.contentDocument",
                "w.eval('window') === old",
                "oldFn()",
            ]
        ),
        "true,second,true,false,first"
    );

    // To another origin.
    text(
        &page,
        "f.removeAttribute('srcdoc'); f.src = 'data:text/html,<script>var here = 3</script>'; ''",
    );
    page.settle(SETTLE);
    let shut = [
        "w.here",
        "w.document",
        "w.eval('1')",
        "'here' in w",
        "(w.x = 1)",
        "delete w.here",
        "Object.getOwnPropertyDescriptor(w, 'here')",
        "Object.defineProperty(w, 'x', { value: 1 })",
        "w.location.href",
        "place.href",
        "String(place)",
        "place.reload()",
        "(place.hash = '#x')",
        "w.addEventListener",
        "w.setTimeout",
    ];
    let answers = each(&page, &shut);
    for (member, answer) in shut.iter().zip(answers.split(',')) {
        assert_eq!(answer, "SecurityError", "{member}");
    }
    assert_eq!(
        each(
            &page,
            &[
                "w === f.contentWindow",
                "w.closed",
                "w.length",
                "Object.keys(w).length",
                "Object.getPrototypeOf(w)",
                "oldFn()",
            ]
        ),
        "true,false,0,0,null,first"
    );

    // And back.
    text(
        &page,
        "f.srcdoc = '<script>var here = \"home\";</script>'; ''",
    );
    page.settle(SETTLE);
    assert_eq!(
        each(&page, &["w.here", "w.x", "place.href === w.location.href"]),
        "home,undefined,true"
    );
}

/// A listener is of the window it listens to. The frame's next document has
/// another, and may be another site's.
#[test]
fn a_listener_ends_with_the_window_it_listens_to() {
    let page = page_of(
        "<iframe id=f></iframe><script>window.w = f.contentWindow;\
         window.spy = (how) => (e) => log.push(how + ' ' + e.type);\
         for (const type of ['message', 'load', 'error', 'own']) {\
           w.addEventListener(type, spy('theirs'));\
           EventTarget.prototype.addEventListener.call(w, type, spy('ours')); }\
         for (const on of ['onload', 'onerror']) {\
           Object.getOwnPropertyDescriptor(HTMLElement.prototype, on)\
             .set.call(w.document.body, spy('body')); }\
         w.onmessage = spy('handler');\
         window.kept = w.addEventListener;</script>",
    );
    // It hears the window that it was put on, whoever dispatches.
    text(
        &page,
        "log.length = 0; w.dispatchEvent(new Event('own'));\
         EventTarget.prototype.dispatchEvent.call(w, new Event('own')); ''",
    );
    assert_eq!(
        text(&page, "log.join()"),
        "theirs own,ours own,theirs own,ours own"
    );
    text(
        &page,
        "log.length = 0;\
         window.talk = '<script>postMessage(\"secret\", \"*\"); throw 1;<' + '/script>'; ''",
    );
    for go in [
        "f.src = 'data:text/html,' + talk",
        "f.srcdoc = talk",
        "f.srcdoc = talk + '<p>'",
    ] {
        text(&page, &format!("{go}; ''"));
        page.settle(SETTLE);
        assert_eq!(text(&page, "log.join()"), "", "{go}");
        // Nor does a function that was kept from the first window lead there.
        text(&page, "read(() => kept.call(null, 'message', spy('kept')))");
    }
}

/// What only JavaScript of the engine can tell of an object, it can tell of
/// another window's.
#[test]
fn platform_objects_of_another_window_are_known_for_what_they_are() {
    let page = page_of("<iframe id=f></iframe><script>window.w = f.contentWindow;</script>");
    assert_eq!(
        each(
            &page,
            &[
                "structuredClone(new w.DOMException('m', 'AbortError')) instanceof DOMException",
                "structuredClone(new w.DOMException('m', 'AbortError')).name",
                "w.structuredClone(new DOMException('m', 'AbortError')) instanceof w.DOMException",
                "w.structuredClone(new Map([[1, 2]])) instanceof w.Map",
                "structuredClone(new w.TextEncoder())",
                "w.structuredClone(new TextEncoder())",
            ]
        ),
        "true,AbortError,true,true,DataCloneError,DataCloneError"
    );
}

/// `iframe.remove()` is how pages take a pristine set of built-ins, so what
/// they took has to go on working.
#[test]
fn what_was_taken_from_a_removed_frame_works() {
    let page = page_of(
        "<iframe id=f srcdoc=\"<script>var n = 0; function count() { return ++n; }</script>\"></iframe>\
         <script>window.w = f.contentWindow; window.raw = w.eval('window'); window.count = w.count;\
         window.frame = f;\
         window.O = w.Object; window.el = w.document.createElement('p');\
         window.D = w.Document; w.eval('var later = Promise.resolve(5)'); window.later = w.later;\
         f.remove(); later.then((v) => log.push(v));</script>",
    );
    assert_eq!(text(&page, "log.join()"), "5");
    assert_eq!(
        each(
            &page,
            &[
                "count() + count()",
                "O.keys({ a: 1 })",
                "raw.count()",
                "el.localName",
                "(el.textContent = 'text', document.body.append(el), el.offsetHeight > 0)",
                "raw.document.createElement('b').localName",
                "raw.eval('n')",
                "new raw.URL('/x', 'https://a.example').href",
                "new raw.DOMException('m').message",
                "raw.structuredClone([1]).length",
                "w.closed",
                "w.parent",
                "w.length",
                "frame.contentWindow",
                // The proxy leads to the last window that the frame had.
                "w.count()",
                "w.location.href",
            ]
        ),
        "3,a,3,p,true,b,3,https://a.example/x,m,1,true,null,0,null,4,about:blank"
    );
}

/// The engine's functions of a window that is gone run for the window that
/// calls them. They must not do to it what they would have done to their own.
///
/// It is gone as soon as its `<iframe>` is, though the page takes it apart later.
#[test]
fn a_removed_window_starts_nothing_and_moves_no_other() {
    let page = page_of(
        "<div style='height: 9000px'></div><iframe id=f></iframe>\
         <script>window.raw = f.contentWindow.eval('window'); window.at = raw.location;\
         window.past = raw.history; window.nav = raw.navigator;\
         window.registry = raw.customElements; name = 'page'; window.frame = f;\
         for (const type of ['message', 'error', 'hashchange', 'own'])\
           addEventListener(type, () => log.push('event ' + type));</script>",
    );
    let before = "[location.href, history.length, name, scrollY, onload, document.querySelectorAll('body > :not(iframe)').length,\
                    typeof customElements.get('x-x')].join()";
    let was = text(&page, before);
    let ran = "() => log.push('ran')";
    let answers = [
        (format!("raw.setTimeout({ran}, 0)"), "0"),
        (format!("raw.setInterval({ran}, 0)"), "0"),
        (format!("raw.requestAnimationFrame({ran})"), "0"),
        (format!("raw.eval('setTimeout')({ran}, 0)"), "0"),
        ("raw.postMessage('m', '*')".into(), "undefined"),
        (
            "raw.addEventListener('own', () => log.push('gone'))".into(),
            "undefined",
        ),
        ("(raw.onload = () => {}, 1)".into(), "1"),
        ("raw.scrollTo(0, 500)".into(), "undefined"),
        ("raw.scrollBy(0, 500)".into(), "undefined"),
        ("(raw.name = 'stolen', raw.name)".into(), ""),
        ("raw.open('https://a.example/', '_self')".into(), "null"),
        ("raw.alert('x')".into(), "undefined"),
        ("raw.confirm('x')".into(), "false"),
        ("raw.prompt('x', 'y')".into(), "null"),
        (
            "(raw.location = 'https://a.example/', raw.location.href)".into(),
            "about:blank",
        ),
        ("(raw.location.hash = '#raw', 1)".into(), "1"),
        (
            "(at.href = 'https://a.example/', at.href)".into(),
            "about:blank",
        ),
        ("(at.hash = '#at', at.reload(), 1)".into(), "1"),
        ("raw.history.pushState(1, '')".into(), "SecurityError"),
        ("past.pushState(1, '')".into(), "SecurityError"),
        ("past.back()".into(), "SecurityError"),
        ("nav.sendBeacon('https://a.example/')".into(), "false"),
        (
            "new raw.XMLHttpRequest().open('GET', 'https://a.example/')".into(),
            "InvalidStateError",
        ),
        ("new raw.Worker('data:,')".into(), "InvalidStateError"),
        (
            "registry.define('x-x', class extends HTMLElement {})".into(),
            "InvalidStateError",
        ),
        ("raw.parent".into(), "null"),
        ("raw.top".into(), "null"),
        ("raw.frameElement".into(), "null"),
        ("raw.length".into(), "0"),
        ("raw.innerWidth".into(), "0"),
        ("raw.scrollY".into(), "0"),
        ("raw.closed".into(), "true"),
        (
            "(raw.fetch('https://a.example/').catch((e) => log.push(e.name)), 1)".into(),
            "1",
        ),
    ];
    let all: Vec<String> = answers
        .iter()
        .map(|(source, _)| format!("read(() => {source})"))
        .collect();
    let all = format!("[{}].join('\\n')", all.join(", "));
    for (when, first) in [("at once", "frame.remove(); "), ("later", "")] {
        let said = text(&page, &format!("{first}{all}"));
        for ((source, expected), answer) in answers.iter().zip(said.split('\n')) {
            assert_eq!(answer, *expected, "{when}: {source}");
        }
        page.settle(SETTLE);
        assert_eq!(text(&page, "log.splice(0).join()"), "TypeError", "{when}");
        assert_eq!(text(&page, before), was, "{when}");
    }
}

/// The page may still ask what it kept of a removed frame. The engine answers
/// for the window that asks, which never had any of it.
#[test]
fn what_a_removed_window_kept_for_itself_can_be_asked_for() {
    for gone in ["f.remove()", "f.srcdoc = '<p>next'"] {
        let page = page_of(
            "<iframe id=f srcdoc='<p>x'></iframe>\
             <script>window.w = f.contentWindow; window.fonts = w.document.fonts;\
             window.registry = w.customElements; window.other = document.fonts;</script>",
        );
        page.eval(gone).unwrap();
        page.settle(SETTLE);
        assert_eq!(
            text(
                &page,
                "fonts.ready.then((it) => log.push(it === fonts, it !== other));\
                 fonts.load('1px x').then((it) => log.push(it.length));\
                 [fonts.status, read(() => registry.get('x-y'))].join()"
            ),
            "loaded,InvalidStateError",
            "after `{gone}`"
        );
        page.settle(SETTLE);
        assert_eq!(text(&page, "log.join()"), "true,true,0", "after `{gone}`");
    }
}

/// A `Proxy` may not report a property as fixed that its own target lacks, and
/// what is fixed on one window is not on the frame's next. So it is refused,
/// and refused whole: the window does not get the property either.
#[test]
fn a_window_refuses_a_property_that_is_fixed_by_name() {
    let page =
        page_of("<iframe id=f srcdoc='<p>x'></iframe><script>window.w = f.contentWindow;</script>");
    assert_eq!(
        each(
            &page,
            &[
                "Object.defineProperty(w, 'a', { value: 1, configurable: false })",
                "'a' in w",
                "Reflect.defineProperty(w, 'b', { get() { return 1; }, configurable: false })",
                "w.eval('typeof b')",
                // Not asked for in so many words, it is what the window has.
                "Object.defineProperty(w, 'c', { value: 3 }) === w && w.c",
                "Object.getOwnPropertyDescriptor(w.eval('window'), 'c').configurable",
                "Reflect.defineProperty(w, 'c', { value: 4 })",
                "Object.defineProperty(w, 'd', { value: 5, configurable: true }).d",
            ]
        ),
        "TypeError,false,false,undefined,3,false,false,5"
    );
}
