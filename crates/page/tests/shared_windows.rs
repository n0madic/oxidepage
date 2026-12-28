//! Windows of one origin share a runtime (ADR-0054): what one makes the other
//! can use as it is, and nothing passes between windows that do not.
//!
//! The way from one window to another here is a property of a node: the page
//! reaches its frame's document, and a frame its embedder's.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use oxidepage_js::{JsValue, live_realms, live_runtimes};
use oxidepage_page::{EvaluateOptions, Page, PageOptions, ResourcePolicy, WaitUntil};

fn page_of(html: &str) -> Page {
    let page = Page::new(PageOptions {
        policy: Some(ResourcePolicy::permissive_localhost()),
        script_budget: Some(Duration::from_secs(2)),
        ..PageOptions::default()
    })
    .unwrap();
    page.load_html(html).unwrap();
    page.settle(Duration::from_millis(200));
    page
}

/// A page with one frame of its origin, `f`, whose document has a `<p>` and
/// runs `script`. Both windows have `log`, which is one array.
fn page_around(script: &str) -> Page {
    page_of(&format!(
        "<!doctype html><body><script>document.log = []; window.log = document.log;</script>\
         <iframe id=f srcdoc=\"<p id=p></p><script>window.log = parent.document.log;\
         {script}</script>\"></iframe>\
         <script>window.inner = () => f.contentDocument;</script>"
    ))
}

#[track_caller]
fn text(page: &Page, source: &str) -> String {
    match page.eval(source).unwrap() {
        JsValue::String(s) => s,
        other => format!("{other:?}"),
    }
}

/// The answer of `source` in the page's only frame.
#[track_caller]
fn in_frame(page: &Page, source: &str) -> String {
    let context = page.frame_tree()[1].context_id;
    let result = page
        .evaluate_in(context, source, &EvaluateOptions::default())
        .expect("a live context")
        .expect_done();
    assert!(result.exception.is_none(), "{:?}", result.exception);
    let answer = result.result.value_json.unwrap_or_default();
    answer.trim_matches('"').to_owned()
}

#[track_caller]
fn assert_log(page: &Page, expected: &[&str]) {
    page.settle(Duration::from_millis(200));
    assert_eq!(text(page, "log.join('|')"), expected.join("|"));
}

/// Answers every request with the HTML `document` makes of its path. Each
/// server is an origin of its own.
fn serve(document: impl Fn(&str) -> Reply + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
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
            let head = String::from_utf8_lossy(&head).into_owned();
            let path = head.split(' ').nth(1).unwrap_or("/");
            let (status, headers, body) = match document(path) {
                Reply::Html(body) => ("200 OK", "Content-Type: text/html\r\n".to_owned(), body),
                Reply::To(url) => ("302 Found", format!("Location: {url}\r\n"), String::new()),
            };
            let _ = write!(
                sock,
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    origin
}

enum Reply {
    Html(String),
    To(String),
}

#[test]
fn one_window_uses_what_another_made() {
    let page = page_around(
        "document.body.made = { list: [1, 2], f(x) { return [x === this, document.nodeName]; },
                                error: new TypeError('theirs') };",
    );
    assert_eq!(live_runtimes(), 1);
    assert_eq!(
        text(
            &page,
            "const made = inner().body.made;
             made.list.push(3); made.added = document.body;
             let caught; try { throw made.error; } catch (e) { caught = e; }
             [made === inner().body.made, made.list.length, made.f(made),
              Array.isArray(made.list), made.list instanceof Array,
              caught === made.error, caught instanceof TypeError, caught.name].join()"
        ),
        "true,3,true,#document,true,false,true,false,TypeError"
    );
    assert_eq!(
        in_frame(
            &page,
            "[document.body.made.list.join(), document.body.made.added === parent.document.body,
              document.body.made.added instanceof HTMLElement].join('|')"
        ),
        "1,2,3|true|false"
    );
}

/// A node has one wrapper in the runtime, and it is of the node's own window
/// whoever asks first.
#[test]
fn a_node_looks_the_same_from_every_window() {
    let page = page_around("");
    assert_eq!(
        text(
            &page,
            "const p = inner().getElementById('p'); p.mark = 'x';
             const made = inner().createElement('div'); made.mark = 'y'; p.append(made);
             [p instanceof HTMLElement, made instanceof HTMLElement,
              inner() instanceof Document, String(p),
              Object.getPrototypeOf(p) === Object.getPrototypeOf(document.createElement('p')),
              p.ownerDocument === inner(), made.parentNode === p].join()"
        ),
        "false,false,false,[object HTMLParagraphElement],false,true,true"
    );
    assert_eq!(
        in_frame(
            &page,
            "[p.mark, p.firstChild.mark, p instanceof HTMLParagraphElement,
              p.firstChild instanceof HTMLDivElement].join()"
        ),
        "x,y,true,true"
    );
}

/// Jobs run when no script is on the stack, of either window.
#[test]
fn a_frame_does_not_run_the_jobs_of_the_script_that_makes_it() {
    let page = page_around(
        "document.body.later = (say) => { Promise.resolve().then(say); };
         p.addEventListener('click', () => log.push('listener'));",
    );
    // Runs in the new window while the page's script is on the stack.
    page.add_init_script("if (parent !== window) parent.document.log.push('init');");
    text(
        &page,
        "Promise.resolve().then(() => log.push('job'));
         inner().body.later(() => log.push('their job'));
         document.body.append(document.createElement('iframe'));
         inner().getElementById('p').click();
         document.body.tabIndex = 0; document.body.focus();
         log.push('script'); ''",
    );
    assert_log(&page, &["init", "listener", "script", "job", "their job"]);
}

#[test]
fn listeners_of_two_windows_are_one_list() {
    let page = page_around(
        "p.addEventListener('x', document.body.first = () => log.push('theirs'));
         p.addEventListener('x', (e) => { p.last = e; log.push('second'); });",
    );
    text(
        &page,
        "const p = inner().getElementById('p');
         const mine = (e) => { log.push('mine ' + (e.target === p) + (e === p.last)); };
         p.addEventListener('x', mine);
         p.addEventListener('x', mine);
         p.addEventListener('x', inner().body.first);
         p.dispatchEvent(new Event('x'));
         p.removeEventListener('x', inner().body.first);
         p.removeEventListener('x', mine);
         p.dispatchEvent(new Event('x')); ''",
    );
    // Once each, though both windows added `first`; and either takes away what
    // the other added.
    assert_log(&page, &["theirs", "second", "mine truetrue", "second"]);
}

#[test]
fn listeners_run_in_the_order_they_were_added_whichever_window_added_them() {
    let page = page_around(
        "document.body.on = (target, say) => target.addEventListener('x', () => log.push(say));",
    );
    text(
        &page,
        "const theirs = inner().body.on;
         for (const target of [document.body, inner().body, window]) {
             target.addEventListener('x', () => log.push('1'));
             theirs(target, '2');
             target.addEventListener('x', () => log.push('3'));
             target.dispatchEvent(new Event('x')); } ''",
    );
    assert_log(&page, &["1", "2", "3", "1", "2", "3", "1", "2", "3"]);
}

/// An element has one handler of a type, and takes it along.
#[test]
fn a_handler_moves_with_its_element() {
    let page = page_around("document.body.say = () => log.push('theirs');");
    let moved = |make: &str, from: &str, to: &str| {
        text(
            &page,
            &format!(
                "(() => {{ log.length = 0; const b = {make}; const first = () => log.push('first');
                 b.onclick = first; {from}.append(b); {to}.append(b);
                 log.push(b.onclick === first); b.click();
                 b.onclick = () => log.push('second'); b.click();
                 b.onclick = inner().body.say; {from}.append(b); b.click();
                 b.onclick = null; {to}.append(b); log.push(b.onclick); b.click();
                 b.remove(); return log.join(); }})()"
            ),
        )
    };
    let (mine, theirs) = ("document.body", "inner().body");
    let button = "createElement('button')";
    for document in ["document", "inner()"] {
        let make = format!("{document}.{button}");
        for (from, to) in [(mine, theirs), (theirs, mine)] {
            assert_eq!(
                moved(&make, from, to),
                "true,first,second,theirs,",
                "{make}: {from} to {to}"
            );
        }
    }
}

/// An `onclick="…"` is compiled in the window of the document it is in when it
/// is first asked for, and once.
#[test]
fn an_inline_handler_stays_the_one_it_was_compiled_to() {
    let page = page_around("window.name = 'theirs';");
    text(
        &page,
        "window.name = 'mine';
         window.make = () => {
             const d = document.createElement('div');
             d.innerHTML = `<button onclick=\"(window.log).push(window.name)\">`;
             return d.firstChild; }; ''",
    );
    let clicks = |before: &str| {
        text(
            &page,
            &format!(
                "(() => {{ log.length = 0; const b = make(); {before}
                 inner().body.append(b); b.click(); b.click();
                 document.body.append(b); b.click();
                 b.setAttribute('onclick', 'log.push(window.name + 2)'); b.click();
                 b.removeAttribute('onclick'); b.click(); b.remove();
                 return log.join(); }})()"
            ),
        )
    };
    assert_eq!(clicks(""), "theirs,theirs,theirs,mine2");
    assert_eq!(
        clicks("document.body.append(b); b.click();"),
        "mine,mine,mine,mine,mine2"
    );
    // Whichever window's function dispatches, and whichever script calls it.
    assert_eq!(
        text(
            &page,
            "(() => { log.length = 0; const b = make(); inner().body.append(b);
             EventTarget.prototype.dispatchEvent.call(b, new MouseEvent('click'));
             b.dispatchEvent(new f.contentWindow.MouseEvent('click'));
             b.remove(); return log.join(); })()"
        ),
        "theirs,theirs"
    );
}

/// What listens goes with the window that added it, and not with the one whose
/// document the node came from.
#[test]
fn listeners_outlive_a_frame_unless_they_are_its_own() {
    for gone in ["f.remove()", "f.src = 'about:blank'"] {
        let page = page_around(
            "document.body.on = (target) => {
                 target.addEventListener('click', () => log.push('their listener'));
                 target.onmouseup = () => log.push('their handler'); };",
        );
        text(
            &page,
            "window.b = inner().createElement('button');
             b.addEventListener('click', () => log.push('listener'));
             b.onclick = () => log.push('handler');
             document.body.append(b);
             inner().body.on(b); inner().body.on(document.body);
             window.up = () => { for (const target of [b, document.body])
                 target.dispatchEvent(new MouseEvent('mouseup')); };
             b.click(); up(); ''",
        );
        assert_log(
            &page,
            &[
                "listener",
                "their listener",
                "handler",
                "their listener",
                "their handler",
                "their handler",
            ],
        );
        text(&page, &format!("log.length = 0; {gone}; ''"));
        page.settle(Duration::from_millis(200));
        text(
            &page,
            "b.click(); up(); log.push(document.body.onmouseup);
             b.addEventListener('click', () => log.push('late')); b.click(); ''",
        );
        assert_log(
            &page,
            &["listener", "handler", "", "listener", "late", "handler"],
        );
    }
}

/// A function that the page kept of a removed frame adds for the page.
#[test]
fn what_a_function_of_a_gone_window_adds_is_heard() {
    let page = page_around(
        "document.body.on = (target, log) => {
             target.addEventListener('click', () => log.push('listener'));
             target.onclick = () => log.push('handler'); };",
    );
    text(
        &page,
        "window.on = inner().body.on; window.b = document.createElement('button'); f.remove(); ''",
    );
    page.settle(Duration::from_millis(200));
    page.collect_garbage();
    text(&page, "on(b, log); ''");
    page.collect_garbage();
    text(&page, "b.click(); document.body.append(b); b.click(); ''");
    assert_log(&page, &["listener", "handler", "listener", "handler"]);
    // Another frame's window gets no hold of them, though it may be given the
    // number that the first one had.
    text(
        &page,
        "log.length = 0; window.g = document.createElement('iframe');
         document.body.append(g); b.click(); g.remove(); ''",
    );
    page.settle(Duration::from_millis(200));
    text(&page, "b.click(); ''");
    assert_log(&page, &["listener", "handler", "listener", "handler"]);
}

/// Two collections: what the first one frees may hold more.
fn collect(page: &Page) {
    page.settle(Duration::from_millis(200));
    page.collect_garbage();
    page.collect_garbage();
}

/// What the page listens for in a frame's document goes on when the window is
/// gone, for as long as the page has any node of it, and nothing stays after
/// that. The listeners refer to the document themselves.
#[test]
fn listeners_go_on_in_a_document_that_lost_its_window() {
    for gone in ["f.remove()", "f.src = 'about:blank'"] {
        let page = page_around(
            "document.body.addEventListener('click', () => log.push('their listener'));
             document.body.onclick = () => log.push('their handler');",
        );
        text(
            &page,
            "window.p = inner().getElementById('p');
             (() => {
                 const d = inner(), say = (what) => () => log.push(what + (d.body !== null));
                 d.addEventListener('click', say('document '));
                 d.body.addEventListener('click', say('body '));
                 d.body.addEventListener('click', say('capture '), true);
                 d.body.addEventListener('click', say('once '), { once: true });
                 d.body.onclick = say('handler ');
                 window.off = new AbortController();
                 d.body.addEventListener('click', say('signal '), { signal: off.signal });
                 window.named = say('named ');
                 d.body.addEventListener('click', named);
                 const inert = d.createElement('i');
                 inert.addEventListener('x', say('in no tree '));
                 p.addEventListener('x', () => inert.dispatchEvent(new Event('x')));
                 const shadow = d.body.appendChild(d.createElement('div')).attachShadow({ mode: 'open' });
                 shadow.addEventListener('x', say('shadow '));
                 p.addEventListener('x', () => shadow.dispatchEvent(new Event('x')));
             })(); ''",
        );
        text(&page, &format!("{gone}; ''"));
        collect(&page);
        text(&page, "p.click(); ''");
        assert_log(
            &page,
            &[
                "capture true",
                "body true",
                "once true",
                "signal true",
                "named true",
                "handler true",
                "document true",
            ],
        );
        // The rest of what can be done with a listener.
        text(
            &page,
            "log.length = 0; off.abort();
             p.parentNode.addEventListener('click', named);
             p.click(); log.push('-');
             p.parentNode.removeEventListener('click', named); named = null;
             { const { onclick } = p.parentNode;
               p.parentNode.onclick = null;
               p.click(); log.push('-');
               p.parentNode.onclick = onclick;
               log.push(p.parentNode.onclick === onclick); }
             p.click(); log.push('-');
             p.dispatchEvent(new Event('x')); ''",
        );
        assert_log(
            &page,
            &[
                "capture true",
                "body true",
                "named true",
                "handler true",
                "document true",
                "-",
                "capture true",
                "body true",
                "document true",
                "-",
                "true",
                "capture true",
                "body true",
                "handler true",
                "document true",
                "-",
                "in no tree true",
                "shadow true",
            ],
        );
        let windows = if gone == "f.remove()" { 1 } else { 2 };
        assert_eq!((live_runtimes(), live_realms()), (1, windows + 1), "{gone}");
        text(&page, "p = null; ''");
        collect(&page);
        assert_eq!((live_runtimes(), live_realms()), (1, windows), "{gone}");
    }
}

/// What a frame's window listens to there goes with the window, though the page keeps
/// the object.
#[test]
fn the_visual_viewport_of_a_frame_keeps_no_window() {
    let page = page_around("visualViewport.addEventListener('x', () => log.push('heard'))");
    text(
        &page,
        "globalThis.v = f.contentWindow.visualViewport;
         v.dispatchEvent(new Event('x')); f.remove(); ''",
    );
    page.settle(Duration::from_millis(200));
    text(&page, "v.dispatchEvent(new Event('x')); ''");
    assert_log(&page, &["heard"]);
    assert_eq!(text(&page, "[v.width, v.scale].join()"), "0,0");
    text(&page, "v = null; ''");
    collect(&page);
    assert_eq!((live_runtimes(), live_realms()), (1, 1));
}

/// A document without a window runs none of its own script, and nobody else's
/// window runs it either.
#[test]
fn handlers_in_markup_do_not_run_without_a_window() {
    let page = page_around("");
    text(
        &page,
        "inner().body.innerHTML = '<b onclick=\"log.push(`markup`)\">';
         window.b = inner().body.firstChild; b.click(); f.remove(); ''",
    );
    collect(&page);
    text(
        &page,
        "b.click(); log.push(b.onclick);
         window.i = new DOMParser().parseFromString('<i onclick=\"log.push(`parsed`)\">',
             'text/html').body.firstChild;
         i.click(); log.push(i.onclick);
         i.onclick = () => log.push('set'); i.click(); ''",
    );
    assert_log(&page, &["markup", "", "", "set"]);
    // In the page's document they are the page's.
    text(
        &page,
        "log.length = 0; document.body.append(b, i); b.click(); i.click(); ''",
    );
    assert_log(&page, &["markup", "set"]);
}

/// So does what is added when the window has gone already, by whatever node
/// script comes to the document.
#[test]
fn listeners_can_be_added_to_a_document_without_a_window() {
    let page = page_around("");
    text(
        &page,
        "window.p = inner().getElementById('p'); f.remove(); ''",
    );
    collect(&page);
    text(
        &page,
        "(() => { const d = p.ownerDocument;
             d.body.addEventListener('click', () => log.push('body ' + d.nodeType));
             d.onclick = () => log.push('document ' + d.nodeType);
             p.append(d.createElement('b')); window.b = p.firstChild; p = null; })(); ''",
    );
    collect(&page);
    text(&page, "b.click(); ''");
    assert_log(&page, &["body 9", "document 9"]);
    assert_eq!(live_realms(), 2);
    text(&page, "b = null; ''");
    collect(&page);
    assert_eq!(live_realms(), 1);
}

/// A node that leaves such a document takes its listeners along and lets go of
/// the others; one that comes in brings its own.
#[test]
fn listeners_go_with_a_node_from_and_to_a_document_without_a_window() {
    let page = page_around("");
    text(
        &page,
        "(() => { const d = inner();
             d.body.innerHTML = '<div><b></b></div><i></i>';
             window.div = d.body.firstChild;
             const b = div.firstChild;
             b.addEventListener('x', () => log.push('b in ' + b.ownerDocument.title));
             b.onclick = () => log.push('handler of b');
             d.body.addEventListener('x', () => log.push('body ' + d.title));
             d.title = 'theirs'; document.title = 'mine';
             f.remove(); })(); ''",
    );
    collect(&page);
    // Out, by way of a node that has no listener of its own, while an event for
    // one is being dispatched.
    text(
        &page,
        "div.firstChild.addEventListener('y', () => document.body.append(div));
         div.firstChild.addEventListener('y', () => log.push('after the move'));
         div.firstChild.dispatchEvent(new Event('y')); ''",
    );
    collect(&page);
    text(
        &page,
        "document.querySelector('div > b').dispatchEvent(new Event('x', { bubbles: true }));
         document.querySelector('div > b').click(); ''",
    );
    assert_log(&page, &["after the move", "b in mine", "handler of b"]);
}

/// The other way, and what is held then.
#[test]
fn a_document_without_a_window_is_freed_with_what_came_into_it() {
    let page = page_around("");
    text(
        &page,
        "window.i = inner().createElement('i'); inner().body.append(i); f.remove(); ''",
    );
    collect(&page);
    text(
        &page,
        "(() => { const d = i.ownerDocument;
             d.addEventListener('x', () => log.push('document ' + d.nodeType));
             const div = document.createElement('div');
             div.append(document.createElement('b'));
             const b = window.b = div.firstChild;
             b.addEventListener('x', () => log.push('b ' + (b.ownerDocument === document)));
             div.onclick = () => log.push('div ' + (div.ownerDocument === d));
             document.body.append(div); d.body.append(div);
             i = null; })(); ''",
    );
    collect(&page);
    text(
        &page,
        "b.dispatchEvent(new Event('x', { bubbles: true })); b.click(); ''",
    );
    assert_log(&page, &["b false", "document 9", "div true"]);
    assert_eq!(live_realms(), 2);
    // Back to the page, whose collector then has no reason to keep the rest.
    text(&page, "document.body.append(b); log.length = 0; ''");
    collect(&page);
    assert_eq!(live_realms(), 1);
    text(
        &page,
        "b.dispatchEvent(new Event('x', { bubbles: true })); ''",
    );
    assert_log(&page, &["b true"]);
}

/// A frozen node takes no hidden field, and is heard all the same.
#[test]
fn a_frozen_node_does_not_lose_its_listeners() {
    let page = page_around("");
    text(
        &page,
        "window.p = inner().getElementById('p');
         [p, inner(), inner().body, inner().documentElement].forEach(Object.freeze);
         p.addEventListener('click', () => log.push('p'));
         p.parentNode.onclick = () => log.push('body'); f.remove(); ''",
    );
    collect(&page);
    text(&page, "p.click(); ''");
    assert_log(&page, &["p", "body"]);
    // Nothing refers to the document from its own listeners.
    text(&page, "p = null; ''");
    collect(&page);
    assert_eq!(live_realms(), 1);
}

/// What a second frame listens for in the document of a first one ends with the
/// second, and does not hold its window.
#[test]
fn a_document_without_a_window_holds_no_other_window() {
    let page = page_around("");
    text(
        &page,
        "window.g = document.createElement('iframe'); document.body.append(g);
         g.contentWindow.p = window.p = inner().getElementById('p');
         g.contentWindow.log = log;
         p.addEventListener('click', () => log.push('page'));
         { const s = g.contentDocument.createElement('script');
           s.textContent = `p.addEventListener('click', () => log.push('second frame'));
               p.onclick = () => log.push('its handler')`;
           g.contentDocument.body.append(s); } f.remove(); ''",
    );
    collect(&page);
    text(&page, "p.click(); ''");
    assert_log(&page, &["page", "second frame", "its handler"]);
    assert_eq!(live_realms(), 3);
    text(&page, "log.length = 0; g.remove(); g = null; ''");
    collect(&page);
    text(&page, "p.click(); ''");
    assert_log(&page, &["page"]);
    assert_eq!(live_realms(), 2);
}

/// Two frames of an origin that is not the page's: the older one goes while a
/// node of the other is in its document, and that is then taken back.
#[test]
fn the_window_that_goes_may_be_the_oldest_of_its_origin() {
    let theirs = serve(|_| {
        Reply::Html(format!(
            "<body><p id=p><b></b></p>{}",
            "<i></i>".repeat(500)
        ))
    });
    let page = page_of("<body>");
    text(
        &page,
        &format!(
            "for (const name of ['one', 'two']) {{ const f = document.createElement('iframe');
                 f.id = name; f.src = '{theirs}/'; document.body.append(f); }} ''"
        ),
    );
    page.settle(Duration::from_millis(500));
    assert_eq!((live_runtimes(), live_realms()), (2, 3));
    let second = page.frame_tree()[2].context_id;
    let ask = |source: &str| {
        let options = EvaluateOptions::default();
        let answer = page.evaluate_in(second, source, &options).unwrap();
        let answer = answer.expect_done();
        assert!(answer.exception.is_none(), "{:?}", answer.exception);
        answer.result.value_json.unwrap_or_default()
    };
    ask(
        "globalThis.heard = ''; globalThis.p = document.getElementById('p');
         (() => { const d = parent.frames[0].document; d.body.append(p);
             d.addEventListener('click', () => { heard += 'd' + d.nodeType; });
             p.onclick = () => { heard += 'p'; }; })(); 0",
    );
    text(&page, "one.remove(); ''");
    collect(&page);
    assert_eq!(ask("p.firstChild.click(); heard"), "\"pd9\"");
    assert_eq!(live_realms(), 3);
    // A node that is taken out of there keeps nothing of the document.
    assert!(page.dom().node_count() > 1000);
    ask("document.body.append(p); heard = ''; 0");
    collect(&page);
    assert_eq!(ask("p.firstChild.click(); heard"), "\"p\"");
    let left = page.dom().node_count();
    assert!(left < 600, "{left} nodes are left");
}

/// Of the document of a node that only an event still has, nobody may be left
/// who holds what listens there. The rest works.
#[test]
fn a_document_that_only_an_event_names_has_no_listeners() {
    let page = page_around("");
    text(
        &page,
        "window.e = new MouseEvent('x', { relatedTarget: inner().body });
         inner().addEventListener('click', () => log.push('lost')); f.remove(); ''",
    );
    collect(&page);
    text(
        &page,
        "window.body = e.relatedTarget;
         body.addEventListener('click', () => log.push('added')); body.click(); ''",
    );
    assert_log(&page, &["added"]);
}

/// Who moves a node need not be who listens there: another runtime hears of it.
#[test]
fn a_node_that_another_runtime_moves_keeps_its_listeners() {
    let page = page_around("");
    let context = Some(page.create_isolated_world("utility").unwrap().context_id);
    let ask = |source: &str| {
        let options = EvaluateOptions::default();
        let answer = page.evaluate_in(context, source, &options).unwrap();
        let answer = answer.expect_done();
        assert!(answer.exception.is_none(), "{:?}", answer.exception);
        answer.result.value_json.unwrap_or_default()
    };
    ask(
        "globalThis.heard = ''; globalThis.p = document.getElementById('f').contentDocument.getElementById('p');
         globalThis.d = p.ownerDocument;
         (() => { const own = p, doc = d;
             d.addEventListener('click', () => { heard += 'd' + doc.nodeType; });
             p.addEventListener('click', () => { heard += own.localName; }); })(); 0",
    );
    text(
        &page,
        "window.p = inner().getElementById('p'); window.d = inner(); f.remove(); ''",
    );
    collect(&page);
    assert_eq!(ask("p.click(); heard"), "\"pd9\"");
    text(&page, "document.body.append(p); ''");
    collect(&page);
    assert_eq!(ask("heard = ''; p.click(); heard"), "\"p\"");
    text(&page, "d.body.append(p); ''");
    collect(&page);
    assert_eq!(ask("heard = ''; p.click(); heard"), "\"pd9\"");
    // The page lets go first, then the driver.
    text(&page, "p = d = null; ''");
    collect(&page);
    assert_eq!(ask("heard = ''; p.click(); heard"), "\"pd9\"");
    let before = page.dom().node_count();
    ask("p = d = null; 0");
    collect(&page);
    assert!(page.dom().node_count() < before);
    assert_eq!((live_runtimes(), live_realms()), (2, 2));
}

/// The same for a world of the driver's, which has a runtime of its own.
#[test]
fn a_driver_s_world_goes_on_listening_in_a_document_without_a_window() {
    let page = page_around("");
    let context = page.create_isolated_world("utility").unwrap().context_id;
    let context = Some(context);
    let ask = |source: &str| {
        let answer = page
            .evaluate_in(context, source, &EvaluateOptions::default())
            .expect("a live context")
            .expect_done();
        assert!(answer.exception.is_none(), "{:?}", answer.exception);
        answer.result.value_json.unwrap_or_default()
    };
    ask(
        "globalThis.heard = 0; globalThis.p = document.getElementById('f').contentDocument.body;
         (() => { const d = p.ownerDocument;
             d.addEventListener('click', () => { heard += d.nodeType; }); })(); 0",
    );
    text(&page, "f.remove(); ''");
    collect(&page);
    assert_eq!(ask("p.click(); heard"), "9");
    ask("document.body.append(p.appendChild(p.ownerDocument.createElement('b'))); 0");
    collect(&page);
    assert_eq!(ask("p.click(); heard"), "18");
    ask("p = null; 0");
    collect(&page);
    assert_eq!(live_realms(), 2);
}

/// However late the page starts to listen in the document of a frame it has
/// removed, neither the document nor its window stays once nobody has a node.
#[test]
fn listeners_added_late_hold_no_window() {
    let page = page_around("");
    let rounds = |count: usize| {
        for _ in 0..count {
            text(
                &page,
                "{ const g = document.createElement('iframe'); document.body.append(g);
                   const d = g.contentDocument;
                   d.addEventListener('x', () => d);
                   setTimeout(() => { d.body.addEventListener('x', () => d);
                                      d.body.onclick = () => d; }, 1);
                   g.remove(); } ''",
            );
            page.settle(Duration::from_millis(10));
        }
        collect(&page);
        assert_eq!((live_runtimes(), live_realms()), (1, 2));
        page.js_heap_used()
    };
    let before = rounds(10);
    let after = rounds(60);
    assert!(
        after < before + before / 10,
        "{before} bytes became {after}"
    );
}

/// `this` at a window is what the window of the listener calls it.
#[test]
fn a_listener_at_a_window_is_called_with_that_window() {
    let page = page_around(
        "window.addEventListener('x', function (e) {
             log.push('own ' + (this === window) + (this === e.currentTarget)); });
         window.onmessage = function () { log.push('own ' + (this === window)); };",
    );
    text(
        &page,
        "const w = f.contentWindow;
         w.addEventListener('x', function (e) {
             log.push('page ' + (this === w) + (this === e.currentTarget)); });
         w.dispatchEvent(new Event('x'));
         w.dispatchEvent(new Event('message'));
         w.onmessage = function () { log.push('page ' + (this === w)); };
         w.dispatchEvent(new Event('message')); ''",
    );
    assert_log(
        &page,
        &["own truetrue", "page truetrue", "own true", "page true"],
    );
}

/// A callback that one window put at a node of another keeps neither window
/// from being freed when the frame goes, whatever it refers to.
#[test]
fn listeners_across_windows_hold_no_window() {
    let page = page_around("");
    let one_more = |script: &str| {
        text(
            &page,
            &format!(
                "(() => {{ const g = document.createElement('iframe'); document.body.append(g);
                 const w = g.contentWindow, d = g.contentDocument;
                 const run = (code) => {{ const s = d.createElement('script');
                     s.textContent = code; d.body.append(s); }};
                 {script}; g.remove(); return ''; }})()"
            ),
        );
        page.settle(Duration::from_millis(20));
        page.collect_garbage();
        page.collect_garbage();
        assert_eq!((live_runtimes(), live_realms()), (1, 2), "{script}");
    };
    // The page's, at what is the frame's.
    one_more("d.addEventListener('x', () => d); d.body.onclick = () => w.x");
    one_more("w.addEventListener('x', () => d); w.onresize = () => d");
    one_more("d.body.attachShadow({ mode: 'open' }).addEventListener('x', () => d)");
    one_more("const t = new w.EventTarget(); t.addEventListener('x', () => t)");
    one_more("const x = new w.XMLHttpRequest(); x.onload = () => x");
    // The frame's, at what is the page's.
    one_more("run(`const p = parent; p.document.addEventListener('x', () => document)`)");
    one_more("run(`parent.document.body.ondblclick = () => document`)");
    one_more("run(`parent.addEventListener('x', () => document)`)");
}

/// A listener does not outlive its node, which may go along with another one.
#[test]
fn listeners_of_nodes_that_are_gone_are_let_go() {
    let page = page_of("<body>");
    let most_used_in = |rounds: usize| {
        let used = (0..rounds).map(|_| {
            text(
                &page,
                "for (let i = 0; i < 100; i++) {
                     const d = document.createElement('div'); d.innerHTML = '<b></b>';
                     const text = 'x'.repeat(4000) + i;
                     d.addEventListener('x', () => text);
                     d.firstChild.onclick = () => text; } ''",
            );
            page.settle(Duration::from_millis(5));
            page.js_heap_used()
        });
        used.max().unwrap()
    };
    // Nodes that went along with another are looked for only once there may be
    // enough of them, so the size goes up and down: by some two megabytes. All
    // of the later ones are twenty.
    let early = most_used_in(20);
    let late = most_used_in(50);
    assert!(late < early + early / 2, "{early} bytes became {late}");
}

#[test]
fn an_observer_of_one_window_watches_a_node_of_another() {
    let page = page_around("");
    text(
        &page,
        "new MutationObserver((records) => {
             log.push(records.map((r) => r.attributeName + ' ' + (r.target === inner().body)).join());
         }).observe(inner().body, { attributes: true });
         inner().body.id = 'one'; Promise.resolve().then(() => log.push('job')); ''",
    );
    assert_log(&page, &["id true", "job"]);
    in_frame(
        &page,
        "document.body.title = 'two'; Promise.resolve().then(() => log.push('job')); 0",
    );
    assert_log(&page, &["id true", "job", "title true", "job"]);
}

/// A name is defined in one window, for the elements of its document.
#[test]
fn custom_elements_are_of_the_window_of_their_document() {
    let page = page_around(
        "customElements.define('x-a', class extends HTMLElement {
             constructor() { super(); log.push('theirs ' + (this.ownerDocument === document)); }
             connectedCallback() { log.push('connected ' + (window.parent !== window)); }
             disconnectedCallback() { log.push('disconnected'); } });",
    );
    text(
        &page,
        "customElements.define('x-a', class extends HTMLElement {
             constructor() { super(); log.push('mine'); } });
         inner().body.append(inner().createElement('x-a'));
         inner().querySelector('x-a').remove();
         document.createElement('x-a');
         inner().body.innerHTML = '<x-a></x-a>'; ''",
    );
    assert_log(
        &page,
        &[
            "theirs true",
            "connected true",
            "disconnected",
            "mine",
            "theirs true",
            "connected true",
        ],
    );
}

/// Two windows may give one name two meanings, and an element keeps the one it
/// was made with wherever it goes.
#[test]
fn an_element_stays_what_the_window_that_made_it_says_it_is() {
    let define = |whose: &str| {
        format!(
            "customElements.define('x-b', class extends HTMLElement {{
                 static observedAttributes = ['a'];
                 constructor() {{ super(); log.push('{whose} made'); }}
                 connectedCallback() {{ log.push('{whose} in'); }}
                 disconnectedCallback() {{ log.push('{whose} out'); }}
                 attributeChangedCallback() {{ log.push('{whose} changed'); }} }});"
        )
    };
    let page = page_around("p.innerHTML = '<x-b></x-b>';");
    text(
        &page,
        "document.body.append(document.createElement('x-b')); ''",
    );
    assert_log(&page, &[]);
    assert_eq!(
        text(
            &page,
            "String(inner().querySelector('x-b').matches(':defined'))"
        ),
        "false"
    );
    // What is in a window's document already is upgraded when it says so, and
    // what is in another's is not.
    in_frame(&page, &define("theirs"));
    assert_log(&page, &["theirs made", "theirs in"]);
    text(&page, &format!("log.length = 0; {} ''", define("mine")));
    assert_log(&page, &["mine made", "mine in"]);
    // Off to the other document, and back.
    text(
        &page,
        "log.length = 0; const x = document.querySelector('x-b'); inner().body.append(x);
         x.setAttribute('a', ''); x.remove(); document.body.append(x); ''",
    );
    assert_log(
        &page,
        &["mine out", "mine in", "mine changed", "mine out", "mine in"],
    );
    // And no longer once the window that made it is gone.
    text(
        &page,
        "log.length = 0; const y = inner().querySelector('x-b'); f.remove(); ''",
    );
    page.settle(Duration::from_millis(100));
    text(&page, "document.body.append(y); y.remove(); ''");
    assert_log(&page, &[]);
}

#[test]
fn a_signal_reaches_the_other_window() {
    let origin = serve(|path| {
        if path == "/slow" {
            std::thread::sleep(Duration::from_secs(30));
        }
        Reply::Html(match path {
            "/" => "<body><script>document.log = []; window.log = document.log;</script>\
                    <iframe id=f src=/frame></iframe>"
                .to_owned(),
            _ => "<body><script>window.log = parent.document.log;\
                  document.body.get = (signal) => fetch('/slow', { signal })\
                      .catch((e) => log.push(e.name));\
                  document.body.on = (target, signal) => \
                      target.addEventListener('x', () => log.push('heard'), { signal });</script>"
                .to_owned(),
        })
    });
    let page = page_of("");
    page.navigate(&format!("{origin}/"), WaitUntil::Load)
        .unwrap();
    text(
        &page,
        "const { get, on } = f.contentDocument.body;
         const cancel = new AbortController();
         cancel.signal.addEventListener('abort', () => log.push('aborted'));
         get(cancel.signal); on(document, cancel.signal);
         document.dispatchEvent(new Event('x')); cancel.abort();
         document.dispatchEvent(new Event('x')); ''",
    );
    assert_log(&page, &["heard", "aborted", "AbortError"]);
}

/// Two windows calling each other share the stack and the time of one task.
#[test]
fn calls_between_windows_are_bounded_as_calls_in_one() {
    let page = page_around(
        "document.body.down = (up) => up(document.body.down); document.body.spin = () => { for (;;); };",
    );
    assert_eq!(
        text(
            &page,
            "const up = (down) => down(up);
             try { up(inner().body.down); 'returned'; } catch (e) { e.message; }"
        ),
        "Maximum call stack size exceeded"
    );
    assert!(page.eval("inner().body.spin()").is_err(), "interrupted");
    assert_eq!(text(&page, "inner().body.nodeName"), "BODY");
}

/// What each kind of frame shares with the page that embeds it.
#[test]
fn only_an_origin_of_its_own_gives_a_frame_a_runtime_of_its_own() {
    let other = serve(|_| Reply::Html("<body>".to_owned()));
    let own = serve(|_| Reply::Html("<body>".to_owned()));
    for (frame, runtimes) in [
        ("<iframe></iframe>".to_owned(), 1),
        ("<iframe srcdoc='<p>x'></iframe>".to_owned(), 1),
        ("<iframe src=/same></iframe>".to_owned(), 1),
        (
            "<iframe sandbox=allow-same-origin src=/same></iframe>".to_owned(),
            1,
        ),
        ("<iframe sandbox src=/same></iframe>".to_owned(), 2),
        (
            "<iframe sandbox=allow-scripts srcdoc='<p>x'></iframe>".to_owned(),
            2,
        ),
        ("<iframe src='data:text/html,x'></iframe>".to_owned(), 2),
        (
            "<iframe src='data:text/html,x'></iframe><iframe src='data:text/html,x'></iframe>"
                .to_owned(),
            3,
        ),
        (format!("<iframe src='{other}/a'></iframe>"), 2),
        // Of one origin with each other, though not with the page.
        (
            format!("<iframe src='{other}/a'></iframe><iframe src='{other}/b'></iframe>"),
            2,
        ),
    ] {
        let page = page_of("");
        page.navigate(&format!("{own}/"), WaitUntil::Load).unwrap();
        text(&page, &format!("document.body.innerHTML = `{frame}`; ''"));
        page.settle(Duration::from_millis(200));
        assert_eq!(live_runtimes(), runtimes, "{frame}");
    }
}

/// A `blob:` document has the origin of whoever made the blob, and a `sandbox`
/// attribute counts from the next load on.
#[test]
fn where_a_frames_document_came_from_decides_too() {
    let other = serve(|_| {
        Reply::Html(
            "<script>const b = new Blob(['<p>theirs'], { type: 'text/html' });
             parent.postMessage(URL.createObjectURL(b), '*');</script>"
                .to_owned(),
        )
    });
    let own = serve(|_| Reply::Html("<body>".to_owned()));
    let page = page_of("");
    page.navigate(&format!("{own}/"), WaitUntil::Load).unwrap();
    let run = |source: &str| {
        text(&page, &format!("{source}; ''"));
        page.settle(Duration::from_millis(200));
    };
    run(&format!(
        "onmessage = (e) => {{ window.theirs = e.data; }};\
         document.body.innerHTML = `<iframe id=f></iframe><iframe src='{other}/'></iframe>`"
    ));
    assert_eq!(live_runtimes(), 2);
    let reached = "String(f.contentDocument && f.contentDocument.body.textContent)";
    run("f.src = URL.createObjectURL(new Blob(['<p>ours'], { type: 'text/html' }))");
    assert_eq!(text(&page, reached), "ours");
    assert_eq!(live_runtimes(), 2);
    run("window.kept = f.contentWindow; f.src = theirs");
    assert_eq!(text(&page, "theirs.slice(5)").find(&other), Some(0));
    assert_eq!(text(&page, reached), "null");

    run("f.src = '/again'");
    run("f.contentDocument.body.textContent = 'reached'; f.sandbox = ''");
    assert_eq!(text(&page, reached), "reached");
    run("f.src = '/sandboxed'");
    assert_eq!(text(&page, reached), "null");
    assert_eq!(live_runtimes(), 3);
}

/// The origin that counts is the one the document turned out to have.
#[test]
fn a_redirect_decides_whose_window_a_frame_gets() {
    let elsewhere = serve(|_| Reply::Html("<body>".to_owned()));
    let away = format!("{elsewhere}/landed");
    let own = serve(move |path| match path {
        "/away" => Reply::To(away.clone()),
        _ => Reply::Html("<body>".to_owned()),
    });
    let home = format!("{own}/landed");
    let back = serve(move |_| Reply::To(home.clone()));
    let page = page_of("");
    page.navigate(&format!("{own}/"), WaitUntil::Load).unwrap();
    for (src, reach) in [(format!("{own}/away"), 2), (format!("{back}/"), 1)] {
        text(
            &page,
            &format!("document.body.innerHTML = `<iframe src='{src}'></iframe>`; ''"),
        );
        page.settle(Duration::from_millis(200));
        assert_eq!(live_runtimes(), reach, "{src}");
        assert_eq!(
            text(
                &page,
                "String(document.querySelector('iframe').contentDocument === null)"
            ),
            (reach == 2).to_string(),
            "{src}"
        );
    }
}

/// The location of a frame moves the frame. The address is relative to the
/// document whose script gives it, and that one is the referrer.
#[test]
fn whose_script_moves_a_frame_says_where_from() {
    let origin = serve(|path| {
        Reply::Html(match path {
            "/a/page" => "<body><iframe id=f src=/b/frame></iframe>".to_owned(),
            _ => "<body><script>var from = document.referrer;</script>".to_owned(),
        })
    });
    let page = page_of("");
    page.navigate(&format!("{origin}/a/page"), WaitUntil::Load)
        .unwrap();
    text(&page, "window.w = f.contentWindow; ''");
    assert_eq!(
        text(
            &page,
            "[w.location === w.document.location, w.location === location,\
              w.location instanceof w.Location, w.location.pathname, location.pathname].join()"
        ),
        "true,false,true,/b/frame,/a/page"
    );
    // What the element itself loads is referred to by its document.
    let referrers = "const g = document.body.appendChild(document.createElement('iframe'));\
                     [f.contentDocument, g.contentDocument].map((d) => d.referrer).join()";
    let own = format!("{origin}/a/page");
    assert_eq!(text(&page, referrers), format!("{own},{own}"));
    for (step, moved) in [
        ("w.location = 'one'", "/a/one from /a/page"),
        ("w.location.href = 'two'", "/a/two from /a/page"),
        ("w.location.assign('three')", "/a/three from /a/page"),
        ("w.location.search = '?q'", "/a/three?q from /a/page"),
        ("w.eval(`location = '/b/four'`)", "/b/four from /a/three?q"),
        ("w.eval(`location.replace('five')`)", "/b/five from /b/four"),
        ("w.location.reload()", "/b/five from /a/page"),
    ] {
        text(&page, &format!("{step}; ''"));
        page.settle(Duration::from_millis(200));
        assert_eq!(
            text(
                &page,
                "`${w.location.pathname}${w.location.search} from ${w.from.replace(origin, '')}`"
            ),
            moved,
            "{step}"
        );
    }
    assert_eq!(text(&page, "location.pathname"), "/a/page");
}

/// What the page kept of a frame's window outlives the window, and nothing of
/// the next one can be reached through it.
#[test]
fn objects_of_a_window_that_moved_on_still_work() {
    let elsewhere = serve(|_| Reply::Html("<body><p id=secret>theirs".to_owned()));
    let own = serve(|path| {
        Reply::Html(match path {
            "/frame" => "<body><script>
                 let n = 0;
                 document.body.kept = {
                     count: () => ++n, blob: new Blob(['data']), url: new URL('http://a.example/x'),
                     node: document.createElement('b'), document, body: document.body,
                     find: () => document.getElementById('secret'),
                     event: new CustomEvent('x', { detail: 1 }), map: new Map([[1, 2]]),
                 };</script>"
                .to_owned(),
            _ => "<body><iframe id=f src=/frame></iframe>".to_owned(),
        })
    });
    let page = page_of("");
    page.navigate(&format!("{own}/"), WaitUntil::Load).unwrap();
    assert_eq!((live_runtimes(), live_realms()), (1, 2));
    text(
        &page,
        "window.kept = f.contentDocument.body.kept; kept.count(); ''",
    );
    text(&page, &format!("f.src = '{elsewhere}/'; ''"));
    page.settle(Duration::from_millis(200));
    assert_eq!((live_runtimes(), live_realms()), (2, 3));
    assert_eq!(
        text(
            &page,
            "const said = (f) => { try { return String(f()); } catch (e) { return e.name; } };
             [kept.count(), kept.blob.size, kept.url.host, kept.map.get(1), kept.event.type,
              said(() => kept.find()), f.contentDocument].join()"
        ),
        "2,4,a.example,2,x,null,"
    );
    // Its last reference gone, so is the window.
    text(&page, "kept = null; ''");
    page.collect_garbage();
    page.collect_garbage();
    assert_eq!((live_runtimes(), live_realms()), (2, 2));
}

/// Frames come and go, each leaving behind the cycles that pages leave: they
/// pass through Rust, where the collector cannot see them.
#[test]
fn frames_that_come_and_go_leave_nothing() {
    let page = page_around("");
    let one_more = "{
        const g = document.createElement('iframe'); document.body.append(g);
        const d = g.contentDocument, b = d.body;
        const s = d.createElement('script');
        s.textContent = `
            const x = new XMLHttpRequest(); x.onload = () => x;
            document.body.addEventListener('click', () => document.body);
            const o = new MutationObserver(() => o); o.observe(document, { subtree: true, childList: true });
            const r = new ResizeObserver(() => r); r.observe(document.body);
            const m = matchMedia('print'); m.onchange = () => m;
            const a = new AbortController(); a.signal.onabort = () => a;
            const t = new EventTarget(); t.addEventListener('x', () => t);
            setInterval(() => x, 1e6); document.body.kept = { x, o, r, m, a, t };
            window.onresize = () => window;`;
        b.append(s);
        b.addEventListener('x', () => b); document.addEventListener('y', () => b, { once: true });
        document.dispatchEvent(new Event('y'));
        g.remove(); } ''";
    for _ in 0..20 {
        text(&page, one_more);
        page.settle(Duration::from_millis(20));
    }
    assert_eq!((live_runtimes(), live_realms()), (1, 2));
    page.collect_garbage();
    let before = page.js_heap_used();
    for _ in 0..100 {
        text(&page, one_more);
        page.settle(Duration::from_millis(20));
    }
    page.collect_garbage();
    let after = page.js_heap_used();
    assert_eq!((live_runtimes(), live_realms()), (1, 2));
    assert!(
        after < before + before / 10,
        "{before} bytes became {after}"
    );
}

/// A `<style>` is of the document it is in, whichever window made the element.
#[test]
fn a_style_element_has_its_sheet_in_whatever_document_it_is() {
    let page = page_around("");
    page.eval(
        "window.color = (d) => d.defaultView.getComputedStyle(d.querySelector('p')).color;\
         document.body.append(document.createElement('p'));\
         window.probe = (maker, home) => {\
           const s = maker.createElement('style');\
           home.head.append(s);\
           const out = [s.sheet !== null, s.sheet === home.styleSheets[home.styleSheets.length - 1]];\
           const sheet = s.sheet;\
           const rule = (n) => sheet.insertRule(`p { color: rgb(${n}, 0, 0) }`, 0);\
           rule(1); out.push(color(home));\
           sheet.cssRules[0].style.color = 'rgb(2, 0, 0)'; out.push(color(home));\
           sheet.cssRules[0].style.cssText = 'color: rgb(3, 0, 0)'; out.push(color(home));\
           sheet.cssRules[0].selectorText = 'b'; out.push(color(home));\
           sheet.cssRules[0].selectorText = 'p'; out.push(color(home));\
           sheet.disabled = true; out.push(color(home));\
           sheet.disabled = false; out.push(color(home));\
           sheet.deleteRule(0); out.push(color(home), sheet.cssRules.length);\
           out.push(sheet.ownerNode === s);\
           s.remove(); out.push(s.sheet);\
           return out.join('|').replaceAll('rgb', '').replaceAll(', 0, 0', '');\
         };",
    )
    .unwrap();
    let expected = "true|true|(1)|(2)|(3)|(0)|(3)|(0)|(3)|(0)|0|true|";
    for (maker, home) in [
        ("document", "document"),
        ("document", "inner()"),
        ("inner()", "document"),
        ("inner()", "inner()"),
    ] {
        assert_eq!(
            text(&page, &format!("probe({maker}, {home})")),
            expected,
            "made by {maker}, put in {home}"
        );
    }
}

/// A constructed sheet is for the document of the window it was made in, and
/// no other may adopt it (CSSOM).
#[test]
fn a_constructed_sheet_is_adopted_only_in_its_own_document() {
    let page = page_around("");
    page.eval(
        "window.w = f.contentWindow;\
         window.color = (el) => el.ownerDocument.defaultView.getComputedStyle(el).color;\
         window.host = (maker, home) => {\
           const el = maker.createElement('div'); home.body.append(el);\
           el.attachShadow({ mode: 'open' }).innerHTML = '<p>x</p>'; return el.shadowRoot;\
         };\
         window.probe = (scope, p, sheet) => {\
           try { scope.adoptedStyleSheets = [sheet]; } catch (e) { return e.name; }\
           sheet.replaceSync('p { color: rgb(1, 0, 0) }'); const out = [color(p)];\
           sheet.cssRules[0].style.color = 'rgb(2, 0, 0)'; out.push(color(p));\
           sheet.insertRule('p { color: rgb(3, 0, 0) }', 1); out.push(color(p));\
           sheet.disabled = true; out.push(color(p));\
           scope.adoptedStyleSheets = []; out.push(color(p));\
           return out.join('|').replaceAll('rgb', '').replaceAll(', 0, 0', '');\
         };\
         document.body.append(document.createElement('p'));",
    )
    .unwrap();
    let works = "(1)|(2)|(3)|(0)|(0)";
    for (scope, own, other) in [
        ("document", "new CSSStyleSheet", "new w.CSSStyleSheet"),
        ("inner()", "new w.CSSStyleSheet", "new CSSStyleSheet"),
        (
            "host(document, document)",
            "new CSSStyleSheet",
            "new w.CSSStyleSheet",
        ),
        (
            "host(inner(), inner())",
            "new w.CSSStyleSheet",
            "new CSSStyleSheet",
        ),
        (
            "host(document, inner())",
            "new w.CSSStyleSheet",
            "new CSSStyleSheet",
        ),
        (
            "host(inner(), document)",
            "new CSSStyleSheet",
            "new w.CSSStyleSheet",
        ),
    ] {
        let probe = |sheet: &str| {
            text(
                &page,
                &format!(
                    "(() => {{ const s = {scope}; return probe(s, s.querySelector('p'), {sheet}()); }})()"
                ),
            )
        };
        assert_eq!(probe(own), works, "{scope} and a sheet of its document");
        assert_eq!(
            probe(other),
            "NotAllowedError",
            "{scope} and a sheet of another"
        );
    }
    // The list is an observable array, and is checked at every change.
    assert_eq!(
        text(
            &page,
            "(() => { try { inner().adoptedStyleSheets.push(new CSSStyleSheet()); }\
             catch (e) { return e.name; } })()"
        ),
        "NotAllowedError"
    );
}

/// A relative address in a style sheet is of the document the sheet is for, and
/// not of the page that the frame is in.
#[test]
fn a_frames_sheet_resolves_addresses_against_the_frame() {
    let base = serve(|path| {
        Reply::Html(match path {
            "/page" => "<!doctype html><body><p>x</p><iframe id=f src=/deep/frame></iframe>\
                        <script>window.inner = () => f.contentDocument;</script>"
                .to_owned(),
            _ => "<!doctype html><body><p>y</p>".to_owned(),
        })
    });
    let page = page_of("");
    page.navigate(&format!("{base}/page"), WaitUntil::Load)
        .unwrap();
    let image = |make: &str, home: &str| {
        text(
            &page,
            &format!(
                "(() => {{ const s = new {make}CSSStyleSheet(), d = {home};\
                 s.replaceSync('p {{ background-image: url(a.png) }}');\
                 d.adoptedStyleSheets = [s];\
                 return d.defaultView.getComputedStyle(d.querySelector('p')).backgroundImage; }})()"
            ),
        )
    };
    assert_eq!(image("", "document"), format!("url(\"{base}/a.png\")"));
    assert_eq!(
        image("f.contentWindow.", "inner()"),
        format!("url(\"{base}/deep/a.png\")")
    );
}
