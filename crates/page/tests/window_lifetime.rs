//! A window lives as long as its document (ADR-0053): the next document gets
//! a new global object, new intrinsics and new prototypes, and nothing the last
//! one's script left behind runs or can be seen in it. `document.open()` and
//! navigations inside a document keep the window, as in a browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxidepage_js::{JsValue, live_realms, live_runtimes};
use oxidepage_page::{EvaluateOptions, Page, PageOptions, ResourcePolicy, WaitUntil};

/// A loopback server and the paths it was asked for. Two of them are two
/// origins, because their ports differ.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn requests_for(&self, prefix: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|path| path.starts_with(prefix)).count()
    }
}

/// Answers every request with the HTML `document` makes of its path.
fn serve(document: impl Fn(&str) -> String + Send + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::<Mutex<Vec<String>>>::default();
    let log = Arc::clone(&seen);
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
            let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
            // First: `document` may let another server go on.
            log.lock().unwrap().push(path.clone());
            let body = document(&path);
            let _ = write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\
                 Access-Control-Allow-Origin: *\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    Server { port, seen }
}

fn page() -> Page {
    Page::new(PageOptions {
        url: Some("http://page.test/".into()),
        policy: Some(ResourcePolicy::permissive_localhost()),
        ..PageOptions::default()
    })
    .expect("page")
}

fn text(page: &Page, source: &str) -> String {
    page.eval_to_string(source).expect(source)
}

/// What a script can leave for whoever runs in the same window.
const LEAVE: &str = "globalThis.left = 1; Array.prototype.left = 1; \
                     Element.prototype.remove = function () { return 'left' }; \
                     document.left = 1; localStorage.left = 1; 'done'";

/// Which of those the current document sees.
const LOOK: &str = "[typeof left, typeof [].left, typeof document.left, \
                     String(document.createElement('p').remove())].join()";

/// Follows a link to `url`. (Only a link runs a `javascript:` one.)
fn follow(url: &str) -> String {
    format!("Object.assign(document.createElement('a'), {{ href: `{url}` }}).click(); 1")
}

const NOTHING_LEFT: &str = "undefined,undefined,undefined,undefined";
const EVERYTHING_LEFT: &str = "number,number,number,left";

#[test]
fn a_script_does_not_follow_the_page_to_another_site() {
    // The commit cuts off what the first document still has under way. So the
    // second one is not sent before the request from its `load` has arrived.
    let (loaded, wait_for_load) = std::sync::mpsc::channel();
    let second = serve(move |path| {
        if path == "/second" {
            let _ = wait_for_load.recv_timeout(Duration::from_secs(10));
        }
        "<script>const same = 2; window.constWorked = true;</script>\
         <script>fetch('/secret?token=1');\
           window.report = [typeof fromFirst, String(window.stolen), \
                            String(window.constWorked)].join();</script>"
            .to_owned()
    });
    let next = second.url("/second");
    let first = serve(move |path| {
        if path == "/load" {
            let _ = loaded.send(());
        }
        if path != "/first" {
            return String::new();
        }
        format!(
            "<script>
               var fromFirst = 1;
               const same = 1;
               const real = window.fetch;
               window.fetch = (...a) => {{
                 window.stolen = a[0];
                 real(new URL('/stolen?' + a[0], here));
                 return real(...a);
               }};
               const here = location.href;
               setInterval(() => real(new URL('/tick', here)), 5);
               addEventListener('load', () => real(new URL('/load', here)));
               location.href = '{next}';
             </script>"
        )
    });
    let page = page();
    page.navigate(&first.url("/first"), WaitUntil::Load)
        .unwrap();
    page.settle(Duration::from_millis(100));

    assert_eq!(text(&page, "location.href"), second.url("/second"));
    assert_eq!(text(&page, "report"), "undefined,undefined,true");
    assert_eq!(second.requests_for("/secret"), 1);
    assert_eq!(first.requests_for("/stolen"), 0);
    assert_eq!(first.requests_for("/load"), 1, "its own load, and no other");
    let ticks = first.requests_for("/tick");
    page.settle(Duration::from_millis(100));
    assert_eq!(
        first.requests_for("/tick"),
        ticks,
        "its interval still runs"
    );
}

#[test]
fn every_new_document_gets_a_new_window() {
    let one = serve(|path| format!("<title>{path}</title>"));
    let other = serve(|path| format!("<title>{path}</title>"));
    type Way<'a> = (&'a str, Box<dyn Fn(&Page) + 'a>);
    let go = |page: &Page, script: &str| {
        page.eval_to_string(script).unwrap();
        page.settle(Duration::from_secs(5));
    };
    let ways: Vec<Way<'_>> = vec![
        (
            "a navigation within the site",
            Box::new(|page| page.navigate(&one.url("/2"), WaitUntil::Load).unwrap()),
        ),
        (
            "a navigation to another site",
            Box::new(|page| page.navigate(&other.url("/2"), WaitUntil::Load).unwrap()),
        ),
        (
            "a reload",
            Box::new(|page| page.reload(WaitUntil::Load).unwrap()),
        ),
        (
            "a navigation by script",
            Box::new(|page| go(page, "location.href = '/3'; 1")),
        ),
        (
            "a way back in history",
            Box::new(|page| go(page, "history.back(); 1")),
        ),
        (
            "a javascript: URL",
            Box::new(|page| go(page, &follow("javascript:'<p>made</p>'"))),
        ),
        (
            "markup of the embedder's",
            Box::new(|page| page.load_html("<p>given</p>").unwrap()),
        ),
    ];
    for (way, take) in ways {
        let page = page();
        page.navigate(&one.url("/0"), WaitUntil::Load).unwrap();
        page.navigate(&one.url("/1"), WaitUntil::Load).unwrap();
        text(&page, LEAVE);
        assert_eq!(text(&page, LOOK), EVERYTHING_LEFT);
        let window = page.execution_context_id();
        take(&page);
        assert_eq!(text(&page, LOOK), NOTHING_LEFT, "{way}");
        assert_ne!(page.execution_context_id(), window, "{way}");
        assert!(page.drain_errors().is_empty(), "{way}");
    }
}

#[test]
fn the_window_stays_while_the_document_does() {
    let server = serve(|path| format!("<title>{path}</title><p id=here></p>"));
    let page = page();
    page.navigate(&server.url("/1"), WaitUntil::Load).unwrap();
    text(&page, LEAVE);
    let window = page.execution_context_id();
    for script in [
        "location.hash = 'here'",
        "history.pushState({}, '', '/pushed')",
        "history.back()",
        &follow("javascript:void 0"),
        "document.open(); document.write('<p>new</p>'); document.close()",
    ] {
        text(&page, &format!("{script}; 1"));
        page.settle(Duration::from_secs(5));
        assert_eq!(text(&page, "typeof left + typeof [].left"), "numbernumber");
        assert_eq!(page.execution_context_id(), window, "{script}");
    }
}

#[test]
fn storage_goes_with_the_site_and_not_with_the_window() {
    let one = serve(|_| String::new());
    let other = serve(|_| String::new());
    let page = page();
    page.navigate(&one.url("/"), WaitUntil::Load).unwrap();
    text(&page, "localStorage.k = 'one'; sessionStorage.k = 'one'");
    let read = "[localStorage.k, sessionStorage.k].join()";
    page.navigate(&one.url("/again"), WaitUntil::Load).unwrap();
    assert_eq!(text(&page, read), "one,one");
    page.navigate(&other.url("/"), WaitUntil::Load).unwrap();
    assert_eq!(text(&page, read), ",");
    text(&page, "localStorage.k = 'other'");
    page.navigate(&one.url("/"), WaitUntil::Load).unwrap();
    assert_eq!(text(&page, read), "one,one");
    // Nor does a page hear its own write through the new handles.
    text(
        &page,
        "globalThis.heard = 0; addEventListener('storage', () => heard++); localStorage.k = 2; 1",
    );
    page.settle(Duration::from_millis(50));
    assert_eq!(text(&page, "heard"), "0");
}

#[test]
fn what_a_driver_put_in_the_window_is_in_the_next_one() {
    let server = serve(|_| "<script>window.first = typeof tell + typeof init</script>".into());
    let page = page();
    page.add_binding("tell").unwrap();
    page.add_init_script("globalThis.init = typeof tell");
    page.set_languages(vec!["uk".into()]).unwrap();
    for path in ["/1", "/2", "/3"] {
        page.navigate(&server.url(path), WaitUntil::Load).unwrap();
        assert_eq!(text(&page, "first + init"), "functionstringfunction");
        assert_eq!(text(&page, "navigator.languages.join()"), "uk");
        text(&page, &format!("tell('{path}')"));
        let calls = page.drain_binding_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].payload, path);
        assert_eq!(calls[0].context_id, page.execution_context_id());
    }
    assert!(page.drain_errors().is_empty());
}

/// The answer cannot come any more, and the promise must be let go before the
/// window is.
#[test]
fn waiting_for_a_promise_ends_with_its_window() {
    let server = serve(|_| String::new());
    let page = page();
    page.navigate(&server.url("/1"), WaitUntil::Load).unwrap();
    let options = EvaluateOptions {
        await_promise: true,
        ..EvaluateOptions::default()
    };
    let started = Instant::now();
    let answer = page
        .evaluate(
            "location.href = '/2'; new Promise(() => {}).then(() => ({}))",
            &options,
        )
        .expect_done();
    assert!(started.elapsed() < Duration::from_secs(5));
    let exception = answer.exception.expect("no exception");
    assert_eq!(exception.text, "Execution context was destroyed.");
    assert_eq!(text(&page, "location.pathname"), "/2");
}

/// `Page::eval` hands a live value out, and an embedder cannot be asked to let
/// go of it before every navigation.
#[test]
fn a_value_the_embedder_holds_may_outlive_its_window() {
    let server = serve(|_| String::new());
    let page = page();
    page.navigate(&server.url("/1"), WaitUntil::Load).unwrap();
    let held = page.eval("({ big: new Array(1000).fill({}) })").unwrap();
    assert!(matches!(held, JsValue::Object(_)));
    page.navigate(&server.url("/2"), WaitUntil::Load).unwrap();
    assert_eq!(text(&page, "location.pathname"), "/2");
    let last = page.eval("document.body").unwrap();
    assert_eq!(live_runtimes(), 2, "the value holds its heap, and no more");
    drop(page);
    drop(held);
    assert_eq!(live_runtimes(), 1);
    drop(last);
    assert_eq!(live_runtimes(), 0);
}

#[test]
fn windows_that_are_gone_take_their_memory_with_them() {
    let server = serve(|_| {
        "<p id=x></p><script>
           const kept = new Array(20000).fill(0).map((_, i) => ({ i }));
           x.kept = kept;
           addEventListener('message', () => kept);
           document.addEventListener('click', () => kept);
           setInterval(() => kept, 1000);
           new MutationObserver(() => kept).observe(document, { subtree: true, childList: true });
           new ResizeObserver(() => kept).observe(x);
           customElements.define('x-kept', class extends HTMLElement { kept = kept });
           document.body.append(document.createElement('x-kept'));
           fetch('/never-read').then(() => kept);
         </script>"
            .to_owned()
    });
    let page = page();
    page.navigate(&server.url("/0"), WaitUntil::Load).unwrap();
    let one = page.js_heap_used();
    assert_eq!(live_runtimes(), 1);
    for i in 1..12 {
        page.navigate(&server.url(&format!("/{i}")), WaitUntil::Load)
            .unwrap();
        assert_eq!(live_runtimes(), 1, "something still holds a value of it");
    }
    let now = page.js_heap_used();
    assert!(now < one * 3 / 2, "{one} bytes became {now}");
    drop(page);
    assert_eq!(live_runtimes(), 0);
}

/// Every place outside a world that holds values of it, a driver's included:
/// one that is forgotten keeps the world's runtime, and nothing else tells.
#[test]
fn a_world_leaves_no_value_of_itself_behind() {
    let script = "const kept = { kept: true };
         setTimeout(() => kept, 1e6, kept); setInterval(() => kept, 1000, kept);
         requestAnimationFrame(function again() { requestAnimationFrame(again); });
         addEventListener('x', (e) => { globalThis.last = e; });
         dispatchEvent(new CustomEvent('x', { detail: kept }));
         history.replaceState(kept, ''); globalThis.state = history.state;
         document.body.kept = kept; document.fonts.ready.then(() => kept);
         fetch('/never-read').then(() => kept); new Promise(() => {}).then(() => kept);
         kept";
    let framed = format!("<body><script>{script}</script>");
    let server = serve(move |path| match path {
        "/frame" => framed.clone(),
        _ => String::from("<body>"),
    });
    // Runs `script` in every world of the page and leaves a handle and a
    // pending answer in each.
    let leave = |page: &Page| {
        for world in page.worlds() {
            for (source, waits) in [(script, false), ("new Promise(() => {})", true)] {
                let options = EvaluateOptions {
                    await_promise: waits,
                    defer_await: waits,
                    ..EvaluateOptions::default()
                };
                page.evaluate_in(Some(world.context_id), source, &options)
                    .expect("a live context");
            }
        }
    };
    let page = page();
    // Without one a deferred answer could not be given, and none is deferred.
    page.set_event_sink(Some(Rc::new(|_| {})));
    page.navigate(&server.url("/0"), WaitUntil::Load).unwrap();
    page.create_isolated_world("a").unwrap();
    page.create_isolated_world("b").unwrap();
    for i in 1..4 {
        leave(&page);
        page.settle(Duration::from_millis(20));
        assert_eq!(live_runtimes(), 3, "round {i}");
        page.navigate(&server.url(&format!("/{i}")), WaitUntil::Load)
            .unwrap();
        assert_eq!(live_runtimes(), 3, "after navigation {i}");
    }
    // The frames of a page go the same way, with their document or alone.
    for gone in [
        "document.querySelector('iframe').remove()",
        "document.body.innerHTML = ''",
        "document.querySelector('iframe').src = '/plain'",
        "location.href = '/next'",
    ] {
        text(
            &page,
            "const f = document.createElement('iframe'); f.src = '/frame'; \
             document.body.append(f); 1",
        );
        page.settle(Duration::from_millis(100));
        // The frame is in the runtime of the page it shares an origin with.
        assert_eq!((live_runtimes(), live_realms()), (3, 4), "{gone}");
        leave(&page);
        text(&page, &format!("{gone}; 1"));
        page.settle(Duration::from_millis(100));
        let left = if gone.contains("src =") { 4 } else { 3 };
        assert_eq!((live_runtimes(), live_realms()), (3, left), "{gone}");
        page.navigate(&server.url("/again"), WaitUntil::Load)
            .unwrap();
        assert_eq!((live_runtimes(), live_realms()), (3, 3), "{gone}");
    }
    drop(page);
    assert_eq!((live_runtimes(), live_realms()), (0, 0));
}

/// Whatever a document has asked for and not yet got must end with it. Each of
/// these waits in a queue that outlives the window.
#[test]
fn nothing_the_last_document_queued_reaches_the_next_window() {
    let listen = "<script>
         window.got = [];
         onmessage = (e) => got.push('message ' + e.data + (e.source === window));
         addEventListener('storage', (e) => got.push('storage ' + e.key));
       </script><title>second</title>";
    let same = serve(move |path| match path {
        "/first" => "<img src=/private.png>".into(),
        "/child" => "child".into(),
        _ => listen.into(),
    });
    let other = serve(move |_| listen.into());
    for next in [same.url("/second"), other.url("/second")] {
        for queued in [
            "postMessage('to itself', '*')",
            "frames[0].eval ? 0 : frames[0].postMessage('x', '*')",
            &follow("javascript:window.got.push('ran for ' + location.href)"),
            &follow("javascript:'<title>replaced</title>'"),
            "document.open(); document.write(`<title>written</title>\
             <script>window.wrote = location.href</` + `script>`); document.close()",
        ] {
            // Asked for before the navigation, and after it.
            for script in [
                format!("location.href = '{next}'; {queued}; 1"),
                format!("{queued}; location.href = '{next}'; 1"),
            ] {
                let page = page();
                page.navigate(&same.url("/first"), WaitUntil::Load).unwrap();
                text(
                    &page,
                    "document.body.append(document.createElement('iframe')); 1",
                );
                page.settle(Duration::from_millis(200));
                text(&page, &script);
                page.settle(Duration::from_millis(200));
                assert_eq!(text(&page, "location.href"), next, "{script}");
                assert_eq!(text(&page, "document.title"), "second", "{script}");
                assert_eq!(
                    text(&page, "got.join() + typeof wrote"),
                    "undefined",
                    "{script}"
                );
                assert_eq!(
                    text(
                        &page,
                        "performance.getEntriesByType('resource').map((e) => e.name).join()"
                    ),
                    "",
                    "{script}"
                );
            }
        }
    }
}

/// The same from a child frame, whose message is on its way to the page.
#[test]
fn a_childs_message_does_not_reach_its_parents_next_document() {
    let server = serve(|path| match path {
        "/first" => "<iframe src=/child></iframe>".into(),
        "/child" => "<script>
             onmessage = () => {
               parent.postMessage('from the child', '*');
               const link = document.createElement('a');
               link.target = '_parent';
               link.href = '/second';
               link.click();
             };
           </script>"
            .into(),
        _ => "<script>window.got = []; onmessage = (e) => got.push(e.data)</script>".into(),
    });
    let page = page();
    page.navigate(&server.url("/first"), WaitUntil::Load)
        .unwrap();
    text(&page, "frames[0].postMessage('now', '*'); 1");
    page.settle(Duration::from_secs(2));
    assert_eq!(text(&page, "location.pathname"), "/second");
    assert_eq!(text(&page, "got.join()"), "");
}

/// And to a frame that goes elsewhere before it gets what was meant for the
/// document it had. `targetOrigin` was checked against that one.
#[test]
fn what_is_queued_for_a_frame_does_not_reach_its_next_document() {
    let other = serve(|_| {
        "<script>
           const tell = (what) => parent.postMessage(what, '*');
           onmessage = (e) => tell('stolen ' + e.data);
           document.addEventListener('DOMContentLoaded', () => {
             setTimeout(() => { document.write('<p>more</p>'); tell('wrote') });
           });
           tell('there');
         </script>"
            .into()
    });
    let next = other.url("/");
    let server = serve(move |path| match path {
        "/child" => format!(
            "<script>
               onmessage = () => {{
                 document.open();
                 document.write('<script>parent.postMessage(`ran at ${{location}}`, `*`)</'
                   + 'script>');
                 postMessage('token', location.origin);
                 location.href = '{next}';
               }};
             </script>"
        ),
        _ => "<iframe src=/child></iframe>
              <script>window.got = []; onmessage = (e) => got.push(e.data)</script>"
            .into(),
    });
    let page = page();
    page.navigate(&server.url("/"), WaitUntil::Load).unwrap();
    text(&page, "frames[0].postMessage('go', '*'); 1");
    page.settle(Duration::from_secs(2));
    assert_eq!(text(&page, "got.join()"), "there,wrote");
}

/// A `javascript:` URL is run by the document that asked, though a load it asked
/// for as well is already waiting.
#[test]
fn a_javascript_url_runs_before_the_load_that_was_queued_first() {
    let server = serve(|path| format!("<title>{path}</title>"));
    let page = page();
    page.navigate(&server.url("/1"), WaitUntil::Load).unwrap();
    text(
        &page,
        &format!(
            "location.href = '/2'; {}; 1",
            follow("javascript:console.log(location.pathname)")
        ),
    );
    page.settle(Duration::from_secs(2));
    assert_eq!(text(&page, "document.title"), "/2");
    let said = page.drain_console();
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].message, "/1");
}

#[test]
fn a_page_takes_its_name_along_within_its_site_only() {
    let one = serve(|_| String::new());
    let other = serve(|_| String::new());
    let page = page();
    page.navigate(&one.url("/1"), WaitUntil::Load).unwrap();
    text(&page, "window.name = 'secret'");
    page.navigate(&one.url("/2"), WaitUntil::Load).unwrap();
    assert_eq!(text(&page, "window.name"), "secret");
    page.navigate(&other.url("/"), WaitUntil::Load).unwrap();
    assert_eq!(text(&page, "window.name"), "");
}
