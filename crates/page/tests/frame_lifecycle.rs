//! A nested document goes through the same readiness lifecycle as the page's
//! own (HTML "the end"): `loading` while it parses, then `interactive` and
//! `DOMContentLoaded`, then — once *its* subresources are in — `complete` and
//! `load` on its window, and only after that `load` on the `<iframe>`.
//!
//! Every document appends to one attribute on the top document's root. The DOM
//! is shared where realms are not (ADR-0035 D1), and a `postMessage` would only
//! arrive a task later — too late to order against a synchronous dispatch.

use std::cell::RefCell;
use std::io::{Cursor, Read, Write};
use std::net::TcpListener;
use std::rc::Rc;
use std::time::Duration;

use oxidepage_page::{
    EvaluateOptions, EvaluateOutcome, Page, PageOptions, PageRecord, ResourcePolicy, WaitUntil,
    load_html_page,
};

/// Defines `say(step)`, which appends to the shared log.
const SAY: &str = "const say = (step) => {
    const root = top.document.documentElement;
    root.setAttribute('data-log', (root.getAttribute('data-log') || '') + ' ' + step);
};";

/// Reports every lifecycle step of the document it runs in as `<tag>:<step>`.
fn reporter(tag: &str) -> String {
    let steps = format!(
        "
            say('{tag}:' + document.readyState);
            document.addEventListener('readystatechange',
                () => say('{tag}:rsc-' + document.readyState));
            document.addEventListener('DOMContentLoaded',
                () => say('{tag}:dcl-' + document.readyState));
            window.addEventListener('load',
                () => say('{tag}:load-' + document.readyState));"
    );
    format!("<script>{SAY}{steps}</script>")
}

/// The embedder's half: `load` on each `<iframe>` as `<id>:element`, its own as
/// `top:load`, and whatever a cross-origin frame posts.
fn collector() -> String {
    format!(
        "<script>{SAY}
            addEventListener('message', (e) => say(e.data));
            addEventListener('load', (e) => {{
                if (e.target.tagName === 'IFRAME') say(e.target.id + ':element');
            }}, true);
            addEventListener('load', () => say('top:load'));
        </script>"
    )
}

fn log(page: &Page) -> String {
    page.eval_to_string("(document.documentElement.getAttribute('data-log') || '').trim()")
        .unwrap()
}

/// What `serve` answers an unknown path with: a 404 whose body would announce
/// itself if anything ran it as a script.
const ERROR_PAGE: &[u8] = b"top.document.documentElement.setAttribute('data-ran', '1')";

fn png_bytes() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(7, 5, image::Rgba([200, 30, 30, 255]));
    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut buf, image::ImageFormat::Png)
        .unwrap();
    buf.into_inner()
}

/// Serves `routes`; a path containing `slow` is answered 300 ms late, and
/// `/referrer.mjs` exports the `Referer` it was asked with, to any origin.
fn serve(routes: Vec<(&'static str, &'static str, Vec<u8>)>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let routes = std::sync::Arc::new(routes);
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let routes = std::sync::Arc::clone(&routes);
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                if path.contains("slow") {
                    std::thread::sleep(Duration::from_millis(300));
                }
                if path == "/referrer.mjs" {
                    let referrer = head
                        .lines()
                        .find_map(|line| line.strip_prefix("referer: "))
                        .unwrap_or("none");
                    let body = format!("export default '{referrer}'");
                    let _ = write!(
                        sock,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\n\
                         Access-Control-Allow-Origin: *\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                    return;
                }
                let (status, ty, body) = routes
                    .iter()
                    .find(|(route, _, _)| *route == path)
                    .map_or(("404 Not Found", "text/plain", ERROR_PAGE), |r| {
                        ("200 OK", r.1, &r.2)
                    });
                let _ = write!(
                    sock,
                    "HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(body);
            });
        }
    });
    port
}

/// A page embedding `/a.html`.
fn embedder() -> Vec<u8> {
    format!(
        "<!DOCTYPE html>{}<iframe id=f src=/a.html></iframe>",
        collector()
    )
    .into_bytes()
}

fn http_page(port: u16) -> Page {
    let page = Page::new(PageOptions {
        policy: Some(ResourcePolicy::permissive_localhost()),
        ..PageOptions::default()
    })
    .unwrap();
    page.navigate(
        &format!("http://127.0.0.1:{port}/index.html"),
        WaitUntil::Load,
    )
    .unwrap();
    page
}

#[test]
fn a_frame_document_runs_the_whole_lifecycle_in_order() {
    let frame = reporter("f").replace('"', "&quot;");
    let collector = collector();
    let page = load_html_page(
        &format!("<!DOCTYPE html>{collector}<iframe id=f srcdoc=\"{frame}\"></iframe>"),
        PageOptions::default(),
    )
    .unwrap();
    page.settle(Duration::from_secs(2));
    assert_eq!(
        log(&page),
        "f:loading f:rsc-interactive f:dcl-interactive f:rsc-complete f:load-complete \
         f:element top:load"
    );
}

/// The initial `about:blank` is never parsed from anything, so nothing would
/// ever move it on: HTML has it completely loaded from birth.
#[test]
fn the_initial_blank_document_is_already_complete() {
    let page = load_html_page(
        "<!DOCTYPE html><body><script>
            const f = document.createElement('iframe');
            document.body.append(f);
            window.fromParent = f.contentDocument.readyState;
        </script></body>",
        PageOptions::default(),
    )
    .unwrap();
    page.settle(Duration::from_secs(1));
    assert_eq!(page.eval_to_string("fromParent").unwrap(), "complete");
    let context = page.frame_tree()[1].context_id.unwrap();
    let own = page
        .evaluate_in(
            Some(context),
            "document.readyState",
            &oxidepage_page::EvaluateOptions::default(),
        )
        .unwrap()
        .expect_done();
    assert_eq!(own.result.value_json.as_deref(), Some("\"complete\""));
}

/// `load` means the frame's own subresources are in — `<img>` has pixels, a
/// stylesheet applies — and the embedder's `onload` waits for the same moment.
#[test]
fn a_frame_load_waits_for_the_frame_subresources() {
    let frame = format!(
        "<!DOCTYPE html><link rel=stylesheet href=slow.css><p id=p>x</p><img id=i src=slow.png>
        <script>{SAY}
            document.addEventListener('DOMContentLoaded', () => {{
                say('dcl-' + i.naturalWidth);
                top.postMessage('dcl', '*');
            }});
            window.addEventListener('load',
                () => say('load-' + i.naturalWidth + '-' + getComputedStyle(p).height));
        </script>"
    );
    let port = serve(vec![
        (
            "/index.html",
            "text/html",
            format!(
                "<!DOCTYPE html>{}<script>addEventListener('message',
                     () => say('seen-' + f.contentDocument.readyState))</script>\
                 <iframe id=f src=/frame.html></iframe>",
                collector()
            )
            .into_bytes(),
        ),
        ("/frame.html", "text/html", frame.into_bytes()),
        ("/slow.png", "image/png", png_bytes()),
        ("/slow.css", "text/css", b"p { height: 41px }".to_vec()),
    ]);
    let page = http_page(port);
    // The embedder reads the frame's own readiness, not a constant.
    assert_eq!(
        log(&page),
        "dcl-0 dcl seen-interactive load-7-41px f:element top:load"
    );
}

/// A nested frame's `load` precedes its embedder's, and the page's comes last.
#[test]
fn loads_complete_from_the_inside_out() {
    let page_html = |body: String| format!("<!DOCTYPE html>{body}").into_bytes();
    let port = serve(vec![
        (
            "/index.html",
            "text/html",
            page_html(format!(
                "{}<iframe id=o src=/outer.html></iframe>",
                collector()
            )),
        ),
        (
            "/outer.html",
            "text/html",
            page_html(format!(
                "{}<iframe src=/inner.html></iframe>",
                reporter("outer")
            )),
        ),
        (
            "/inner.html",
            "text/html",
            page_html(format!("{}<img src=/slow.png>", reporter("inner"))),
        ),
        ("/slow.png", "image/png", png_bytes()),
    ]);
    let page = http_page(port);
    let log = log(&page);
    let loads: Vec<&str> = log
        .split_whitespace()
        .filter(|step| step.contains("load-") || step.contains("element") || *step == "top:load")
        .collect();
    assert_eq!(
        loads,
        [
            "inner:load-complete",
            "outer:load-complete",
            "o:element",
            "top:load"
        ],
        "{log}"
    );
}

/// Every navigation of a frame is a fresh document, so it starts over.
#[test]
fn a_navigated_frame_starts_its_lifecycle_over() {
    let port = serve(vec![
        ("/index.html", "text/html", embedder()),
        ("/a.html", "text/html", reporter("a").into_bytes()),
        ("/b.html", "text/html", reporter("b").into_bytes()),
    ]);
    let page = http_page(port);
    page.eval("document.documentElement.removeAttribute('data-log'); f.src = '/b.html'")
        .unwrap();
    page.settle(Duration::from_secs(2));
    assert_eq!(
        log(&page),
        "b:loading b:rsc-interactive b:dcl-interactive b:rsc-complete b:load-complete f:element"
    );
}

/// A subresource that never arrives — a 404 — settles the load, not blocks it.
#[test]
fn a_failed_subresource_does_not_hold_the_load() {
    let port = serve(vec![
        ("/index.html", "text/html", embedder()),
        (
            "/a.html",
            "text/html",
            format!(
                "{}<img src=missing.png><link rel=stylesheet href=missing.css>",
                reporter("a")
            )
            .into_bytes(),
        ),
    ]);
    let log = log(&http_page(port));
    assert!(log.ends_with("a:load-complete f:element top:load"), "{log}");
}

/// A frame's document is a navigation, not an opaque subresource: the charset
/// its server declares counts across origins, and so does a script's.
#[test]
fn a_cross_origin_frame_keeps_its_declared_charset() {
    const WORD: &str = "\u{43f}\u{440}\u{438}\u{432}\u{435}\u{442}";
    // The same word in windows-1251.
    let word = [0xEF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2];
    let mut frame = b"<!DOCTYPE html><p id=p>".to_vec();
    frame.extend_from_slice(&word);
    frame.extend_from_slice(b"</p><script>top.postMessage(p.textContent, '*')</script>");
    let mut script = b"say('script-".to_vec();
    script.extend_from_slice(&word);
    script.extend_from_slice(b"');");
    let other = serve(vec![
        ("/frame.html", "text/html; charset=windows-1251", frame),
        ("/lib.js", "text/javascript; charset=windows-1251", script),
    ]);
    let port = serve(vec![(
        "/index.html",
        "text/html",
        format!(
            "<!DOCTYPE html>{}\
             <iframe id=f src=http://127.0.0.1:{other}/frame.html></iframe>\
             <script src=http://127.0.0.1:{other}/lib.js></script>",
            collector()
        )
        .into_bytes(),
    )]);
    let log = log(&http_page(port));
    let steps: Vec<&str> = log.split_whitespace().collect();
    assert!(steps.contains(&WORD), "the frame document: {log}");
    assert!(
        steps.contains(&format!("script-{WORD}").as_str()),
        "the script: {log}"
    );
}

/// A frame's own `<script src>` obeys the same rule as the page's: an error
/// page is not a script.
#[test]
fn an_error_page_is_not_run_as_a_frame_script() {
    let port = serve(vec![
        ("/index.html", "text/html", embedder()),
        (
            "/a.html",
            "text/html",
            b"<!DOCTYPE html><script src=missing.js></script>".to_vec(),
        ),
    ]);
    let ran = "document.documentElement.hasAttribute('data-ran')";
    assert_eq!(http_page(port).eval_to_string(ran).unwrap(), "false");
}

/// Window named access in a frame works from a script's first statement, as it
/// does in the page: the parser's elements are visible before any DOM call.
#[test]
fn a_frame_script_sees_named_elements_at_once() {
    let page = load_html_page(
        "<!DOCTYPE html><iframe id=f srcdoc=\"<p id=para></p><script>\
            var seen = typeof para; top.document.title = seen;\
         </script>\"></iframe>",
        PageOptions::default(),
    )
    .unwrap();
    assert_eq!(page.eval_to_string("document.title").unwrap(), "object");
}

/// A frame removed by a `load` handler — its own, or a sibling's that ran first
/// — is gone: nothing more is dispatched on it or on its element.
#[test]
fn a_frame_removed_during_a_load_gets_no_more_events() {
    let collector = collector();
    let own = "<script>onload = () => top.document.getElementById('own').remove()</script>";
    // Children finish in reverse order, so `last` runs before `victim`.
    let sibling = "<script>onload = () => top.document.getElementById('victim').remove()</script>";
    let page = load_html_page(
        &format!(
            "<!DOCTYPE html>{collector}
             <iframe id=own onload=\"say('own:handler')\" srcdoc=\"{own}\"></iframe>
             <iframe id=victim onload=\"say('victim:handler')\" srcdoc=\"{victim}\"></iframe>
             <iframe id=last onload=\"say('last:handler')\" srcdoc=\"{sibling}\"></iframe>",
            victim = reporter("victim").replace('"', "'"),
        ),
        PageOptions::default(),
    )
    .unwrap();
    let log = log(&page);
    assert!(!log.contains("own:"), "{log}");
    assert!(
        !log.contains("victim:handler") && !log.contains("victim:element"),
        "{log}"
    );
    assert!(log.contains("last:handler"), "{log}");
}

/// A frame's callbacks wait on the *page's* timer heap and frame queue, so they
/// have to leave with its realm: a value that outlives its runtime aborts the
/// process, and any page can remove an `<iframe>` with a live timer in it.
#[test]
fn discarding_a_frame_releases_its_scheduled_callbacks() {
    let scheduled = "setInterval(() => {}, 1000, {}); clearTimeout(setTimeout(() => {}, 1e6)); \
                     requestAnimationFrame(function again() { requestAnimationFrame(again) })";
    for discard in [
        "f.remove()",
        "f.srcdoc = '<p>next</p>'",
        // An embedder that goes takes its nested contexts with it.
        "document.body.innerHTML = ''",
    ] {
        let page = load_html_page(
            &format!(
                "<!DOCTYPE html><body><iframe id=f srcdoc=\"<script>{scheduled}</script>\
                 <iframe srcdoc='<script>{scheduled}</script>'></iframe>\"></iframe>"
            ),
            PageOptions::default(),
        )
        .unwrap();
        page.eval("setTimeout(() => { document.title = 'the page goes on' }, 20)")
            .unwrap();
        page.eval(discard).unwrap();
        page.settle(Duration::from_millis(200));
        assert_eq!(
            page.eval_to_string("document.title").unwrap(),
            "the page goes on",
            "{discard}"
        );
    }
}

/// The same for a promise a driver is waiting on inside the frame — and the
/// driver is told, instead of waiting out its own timeout.
#[test]
fn discarding_a_frame_answers_the_evaluations_held_in_it() {
    let page = load_html_page(
        "<!DOCTYPE html><iframe id=f srcdoc='<p>x</p>'></iframe>",
        PageOptions::default(),
    )
    .unwrap();
    let settled = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&settled);
    page.set_event_sink(Some(Rc::new(move |record| {
        if let PageRecord::AwaitSettled { token, result } = record {
            sink.borrow_mut()
                .push((token, result.exception.map(|e| e.text)));
        }
    })));
    let options = EvaluateOptions {
        await_promise: true,
        defer_await: true,
        ..EvaluateOptions::default()
    };
    let frame = page
        .worlds()
        .into_iter()
        .find(|world| world.frame != page.worlds()[0].frame)
        .expect("the frame's world");
    let hold = |outcome| match outcome {
        EvaluateOutcome::Deferred(token) => token,
        EvaluateOutcome::Done(_) => panic!("a promise nothing resolves must defer"),
    };
    let in_frame = hold(
        page.evaluate_in(Some(frame.context_id), "new Promise(() => {})", &options)
            .unwrap(),
    );
    let _in_page = hold(page.evaluate("new Promise(() => {})", &options));

    page.eval("f.remove()").unwrap();
    page.settle(Duration::from_millis(50));
    // Only the frame's: the page's own evaluation is still waiting.
    assert_eq!(
        settled.borrow().as_slice(),
        [(
            in_frame,
            Some("Execution context was destroyed.".to_owned())
        )]
    );
}

/// A handler assigned by the script right after the `<iframe>` is in time, even
/// for a document that arrives with the markup and waits for nothing.
#[test]
fn a_script_after_the_frame_can_still_handle_its_load() {
    let page = load_html_page(
        "<!DOCTYPE html><iframe id=f srcdoc='<p>x</p>'></iframe><script>
             var fired = 0; document.getElementById('f').onload = () => { fired++ };
         </script>",
        PageOptions::default(),
    )
    .unwrap();
    assert_eq!(page.eval_to_string("fired").unwrap(), "1");
}

/// A page embedding `/a.html`, whose content is `frame` after the definition of
/// `say`, with `modules` beside it.
fn page_with_frame(frame: &str, modules: Vec<(&'static str, &str)>) -> Page {
    let mut routes = vec![
        ("/index.html", "text/html", embedder()),
        (
            "/a.html",
            "text/html",
            format!("<!DOCTYPE html><script>{SAY}</script>{frame}").into_bytes(),
        ),
    ];
    for (path, source) in modules {
        let ty = if path.ends_with(".css") {
            "text/css"
        } else {
            "text/javascript"
        };
        routes.push((path, ty, source.as_bytes().to_vec()));
    }
    http_page(serve(routes))
}

/// Modules and `defer` scripts of a frame see the whole document, and run in the
/// order they are in it.
#[test]
fn a_frame_runs_its_deferred_scripts_and_modules_after_the_parse() {
    let page = page_with_frame(
        "<script type=module>
             import x from './dep.mjs';
             say('m1-' + x + '-' + document.readyState + '-' + !!document.getElementById('late'));
         </script>
         <script defer src=defer.js></script>
         <script type=module src=/sub/m2.mjs></script>
         <script>
             say('inline');
             document.addEventListener('DOMContentLoaded', () => say('dcl'));
             addEventListener('load', () => say('load'));
         </script>
         <b id=late></b>",
        vec![
            ("/dep.mjs", "export default 'dep'"),
            (
                "/defer.js",
                "say('defer-' + !!document.getElementById('late') + '-'
                     + (document.currentScript !== null))",
            ),
            (
                "/sub/m2.mjs",
                "import y from './dep2.mjs';
                 say('m2-' + y + '-' + new URL(import.meta.url).pathname + '-'
                     + document.currentScript)",
            ),
            ("/sub/dep2.mjs", "export default 'dep2'"),
        ],
    );
    assert_eq!(
        log(&page),
        "inline m1-dep-interactive-true defer-true-true m2-dep2-/sub/m2.mjs-null dcl load \
         f:element top:load"
    );
    assert!(page.drain_errors().is_empty());
}

/// The frame's own globals, not the embedder's: a module evaluated in the page's
/// realm would see the page's `document`.
#[test]
fn a_frame_module_runs_in_the_realm_of_the_frame() {
    let page = page_with_frame(
        "<title>inner</title><script>var own = 'own'</script>
         <script type=module>say(document.title + '-' + own + '-' + (window !== top))</script>",
        vec![],
    );
    assert_eq!(log(&page), "inner-own-true f:element top:load");
}

#[test]
fn an_inline_module_resolves_against_the_base_url() {
    let frame = "<base href=/sub/><script type=module>
                     import x from './dep.mjs';
                     say(x + '-' + new URL(import.meta.url).pathname);
                 </script>";
    let page = page_with_frame(frame, vec![("/sub/dep.mjs", "export default 'dep'")]);
    assert_eq!(log(&page), "dep-/sub/ f:element top:load");
}

/// A module that measures what it finds must find it styled, though the frame's
/// parse did not wait for the sheet — and `DOMContentLoaded` waits for the module.
#[test]
fn a_frame_module_waits_for_the_stylesheets_of_the_frame() {
    let page = page_with_frame(
        "<link rel=stylesheet href=/slow.css><p id=box></p>
         <script type=module>say('width-' + getComputedStyle(box).width)</script>
         <script>document.addEventListener('DOMContentLoaded', () => say('dcl'))</script>",
        vec![("/slow.css", "#box { width: 50px }")],
    );
    assert_eq!(log(&page), "width-50px dcl f:element top:load");
}

/// What a document deferred goes with it.
#[test]
fn navigating_a_frame_drops_the_scripts_it_still_owed() {
    let frame = format!(
        "<!DOCTYPE html><script>{SAY}</script><link rel=stylesheet href=/slow.css>
         <script type=module>say('old')</script>
         <script>top.postMessage('parsed')</script>"
    );
    let port = serve(vec![
        (
            "/index.html",
            "text/html",
            b"<!DOCTYPE html><iframe id=f src=/a.html></iframe>
              <script>onmessage = () => { f.src = '/b.html' }</script>"
                .to_vec(),
        ),
        ("/a.html", "text/html", frame.into_bytes()),
        (
            "/b.html",
            "text/html",
            format!("<!DOCTYPE html><script>{SAY}</script><script type=module>say('new')</script>")
                .into_bytes(),
        ),
        ("/slow.css", "text/css", b"p { width: 50px }".to_vec()),
    ]);
    let page = http_page(port);
    page.settle(Duration::from_secs(1));
    assert_eq!(log(&page), "new");
}

/// The page's scripts wait for the page's sheets, not a frame's: a listener put
/// up right after the `<iframe>` hears what the frame's module has to say.
#[test]
fn a_stylesheet_of_a_frame_does_not_hold_the_scripts_of_the_page() {
    let port = serve(vec![
        (
            "/index.html",
            "text/html",
            format!(
                "<!DOCTYPE html><iframe src=/a.html></iframe><script>{SAY}
                     onmessage = (e) => say(e.data);
                 </script>"
            )
            .into_bytes(),
        ),
        (
            "/a.html",
            "text/html",
            b"<!DOCTYPE html><link rel=stylesheet href=/slow.css>
              <script type=module>top.postMessage('ready')</script>"
                .to_vec(),
        ),
        ("/slow.css", "text/css", b"p { width: 50px }".to_vec()),
    ]);
    assert_eq!(log(&http_page(port)), "ready");
}

/// The same with nothing to wait for: a frame that is ready at once, and says so
/// from a plain script and from a module, is not ahead of its embedder.
#[test]
fn a_frame_message_waits_for_the_page_to_parse() {
    let page = load_html_page(
        &format!(
            "<!DOCTYPE html><iframe srcdoc=\"<script>top.postMessage('script')</script>
                 <script type=module>top.postMessage('module')</script>\"></iframe>
             <script>{SAY}</script><script>onmessage = (e) => say(e.data)</script>"
        ),
        PageOptions::default(),
    )
    .unwrap();
    assert_eq!(log(&page), "script module");
}

#[test]
fn a_frame_removed_by_one_of_its_modules_runs_no_more_of_them() {
    let page = page_with_frame(
        "<script type=module>say('first'); top.document.getElementById('f').remove()</script>
         <script type=module>say('second')</script>
         <script>document.addEventListener('DOMContentLoaded', () => say('dcl'))</script>",
        vec![],
    );
    assert_eq!(log(&page), "first top:load");
}

/// The frame's document asks for its modules, not the page's: same-origin with
/// the frame needs no CORS, and it is the frame that the referrer names.
#[test]
fn a_cross_origin_frame_loads_modules_as_itself() {
    let third = serve(vec![]);
    let frame = format!(
        "<!DOCTYPE html><script type=module>
             import own from './own.mjs';
             import a from './referrer.mjs';
             import b from 'http://127.0.0.1:{third}/referrer.mjs';
             const again = (await import('./dynamic.mjs')).default;
             top.postMessage([own, a, b, again].join(' '), '*');
         </script>"
    );
    let inner = serve(vec![
        ("/a.html", "text/html", frame.into_bytes()),
        (
            "/own.mjs",
            "text/javascript",
            b"export default 'own'".to_vec(),
        ),
        (
            "/dynamic.mjs",
            "text/javascript",
            b"export default 'dynamic'".to_vec(),
        ),
    ]);
    let outer = serve(vec![(
        "/index.html",
        "text/html",
        format!(
            "<!DOCTYPE html>{}<iframe src=http://127.0.0.1:{inner}/a.html></iframe>",
            collector()
        )
        .into_bytes(),
    )]);
    let page = http_page(outer);
    page.settle(Duration::from_secs(1));
    let log = log(&page);
    let expected = format!("own http://127.0.0.1:{inner}/a.html http://127.0.0.1:{inner}/ dynamic");
    assert!(log.contains(&expected), "{log}; {:?}", page.drain_errors());
}

#[test]
fn a_throwing_frame_module_is_reported_once_and_stops_nothing() {
    let page = page_with_frame(
        "<script type=module>throw new Error('boom')</script>
         <script type=module src=missing.mjs></script>
         <script type=module>say('next')</script>",
        vec![],
    );
    assert_eq!(log(&page), "next f:element top:load");
    let errors: Vec<String> = page
        .drain_errors()
        .into_iter()
        .map(|error| error.message)
        .collect();
    let [boom, missing] = errors.as_slice() else {
        panic!("one error each: {errors:?}");
    };
    assert!(boom.contains("boom"), "{boom}");
    assert!(
        missing.contains("missing.mjs") && missing.contains("404"),
        "{missing}"
    );
}

#[test]
fn a_sandboxed_frame_without_scripts_runs_no_module() {
    let page = load_html_page(
        "<!DOCTYPE html><iframe sandbox='allow-same-origin' srcdoc=\"<script type=module>
             top.document.documentElement.setAttribute('data-ran', '1')</script>\"></iframe>",
        PageOptions::default(),
    )
    .unwrap();
    let ran = "document.documentElement.hasAttribute('data-ran')";
    assert_eq!(page.eval_to_string(ran).unwrap(), "false");
}

/// `nomodule` is the other half of a pair: running both does the page's work
/// twice, the second time with the build meant for a browser without modules.
#[test]
fn a_nomodule_script_is_skipped_in_a_page_and_in_a_frame() {
    let pair = "<script nomodule>say('legacy')</script>
                <script nomodule src=/legacy.js></script>
                <script type=module>say('modern')</script>";
    let legacy = b"say('legacy')".to_vec();
    let port = serve(vec![
        (
            "/index.html",
            "text/html",
            format!("<!DOCTYPE html><script>{SAY}</script>{pair}<iframe src=/a.html></iframe>")
                .into_bytes(),
        ),
        (
            "/a.html",
            "text/html",
            format!("<!DOCTYPE html><script>{SAY}</script>{pair}").into_bytes(),
        ),
        ("/legacy.js", "text/javascript", legacy),
    ]);
    assert_eq!(log(&http_page(port)), "modern modern");
}
