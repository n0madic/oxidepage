//! Dedicated workers as a page sees them (ADR-0049): messages, scripts,
//! errors, requests, limits, and what they do to the page's event loop.
//!
//! How the threads end is covered from the inside, in `src/worker/tests.rs`.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxidepage_page::{
    EvaluateOptions, InterceptCommand, NetworkEvent, Page, PageJob, PageOptions, PageRecord,
    ResourcePolicy, ScriptErrorKind, WaitUntil, load_html_page,
};

/// `blob(code)` for a script, and somewhere to write.
const PRELUDE: &str = "
    const blob = (code, type = 'text/javascript') =>
        URL.createObjectURL(new Blob([code], { type }));
    var seen = [];
    const log = (w) => {
        w.onmessage = (e) => seen.push(e.data);
        w.onerror = (e) => { seen.push(e.message ? e.message : e.type); e.preventDefault(); };
        return w;
    };";

fn page() -> Page {
    page_at("https://a.test/index.html", ResourcePolicy::default())
}

fn page_at(url: &str, policy: ResourcePolicy) -> Page {
    let page = load_html_page(
        "<!DOCTYPE html>",
        PageOptions {
            url: Some(url.to_owned()),
            policy: Some(policy),
            ..PageOptions::default()
        },
    )
    .expect("page");
    page.eval_to_string(PRELUDE).expect("evaluates");
    page
}

fn run(page: &Page, script: &str) {
    page.eval_to_string(&format!("{{ {script} }}; 0"))
        .unwrap_or_else(|error| panic!("{script}\n{error}"));
    page.settle(Duration::from_secs(10));
}

/// Runs `script`, then reads what `seen` collected.
fn seen_after(page: &Page, script: &str) -> String {
    page.eval_to_string("seen = []").expect("evaluates");
    run(page, script);
    seen(page)
}

fn seen(page: &Page) -> String {
    page.eval_to_string("JSON.stringify(seen)")
        .expect("evaluates")
}

/// Runs the page until `expr` is true, for a worker that never goes idle.
fn wait_for(page: &Page, expr: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while page.eval_to_string(expr).expect("evaluates") != "true" {
        assert!(Instant::now() < deadline, "never came true: {expr}");
        page.settle(Duration::from_millis(20));
    }
}

// === A loopback server ===

struct Server {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// The same server as another origin.
    fn other(&self, path: &str) -> String {
        format!("http://localhost:{}{path}", self.port)
    }

    /// `<path>` of every request since the last call, or with `header`,
    /// `<path> <value>`.
    fn requests(&self, header: Option<&str>) -> Vec<String> {
        std::mem::take(&mut *self.requests.lock().unwrap())
            .iter()
            .map(|head| {
                let path = head.split(' ').nth(1).unwrap_or_default();
                let Some(name) = header else {
                    return path.to_owned();
                };
                let value = head
                    .lines()
                    .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
                    .unwrap_or("-");
                format!("{path} {value}")
            })
            .collect()
    }

    fn page(&self) -> Page {
        page_at(
            &self.url("/index.html"),
            ResourcePolicy::permissive_localhost(),
        )
    }
}

fn serve() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server {
        port: listener.local_addr().unwrap().port(),
        requests: Arc::default(),
    };
    // `localhost` may mean `::1` first, and a refusal there is slow on Windows.
    let v6 = TcpListener::bind(("::1", server.port)).ok();
    for listener in std::iter::once(listener).chain(v6) {
        let requests = Arc::clone(&server.requests);
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(sock) = sock else { return };
                let requests = Arc::clone(&requests);
                std::thread::spawn(move || answer(sock, &requests));
            }
        });
    }
    server
}

fn answer(mut sock: TcpStream, requests: &Mutex<Vec<String>>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match sock.read(&mut tmp) {
            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let target = head.split(' ').nth(1).unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/").to_owned();
    let port = sock.local_addr().unwrap().port();
    let host = head
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap_or_default()
        .to_owned();
    requests.lock().unwrap().push(head);
    let js = "text/javascript";
    let (status, kind, extra, body): (&str, &str, String, &str) = match path.as_str() {
        "/echo.js" => (
            "200 OK",
            js,
            String::new(),
            "onmessage = (e) => postMessage(e.data);",
        ),
        "/where.js" => (
            "200 OK",
            js,
            String::new(),
            "postMessage([location.pathname, location.search, origin()]);
             function origin() { return location.origin === new URL('/', location).origin; }",
        ),
        "/evals.js" => (
            "200 OK",
            js,
            String::new(),
            "const say = (m) => postMessage(m.c);
             eval(\"import('./lib/c.js')\").then(say)
                 .then(() => new Function(\"return import('./lib/c.js')\")()).then(say);",
        ),
        "/lib/a.js" => ("200 OK", js, String::new(), "var a = 'a';"),
        "/lib/b.js" => (
            "200 OK",
            js,
            String::new(),
            "export const b = 'b'; export { c } from './c.js';",
        ),
        "/lib/c.js" => (
            "200 OK",
            js,
            "Access-Control-Allow-Origin: *\r\n".to_owned(),
            "export const c = 'c';",
        ),
        // What it imports is beside `b.js`, and not beside this one.
        "/b.js" => ("302 Found", js, "Location: /lib/b.js\r\n".to_owned(), ""),
        "/throws.js" => ("200 OK", js, String::new(), "throw new Error('secret')"),
        "/moved.js" => (
            "302 Found",
            js,
            "Location: /where.js?moved\r\n".to_owned(),
            "",
        ),
        // An address that does not parse, so nobody goes looking for it.
        "/lost.js" => (
            "302 Found",
            js,
            "Location: http://hidden.test:port/\r\n".to_owned(),
            "",
        ),
        "/away.js" => {
            let other = if host.starts_with("127.") {
                "localhost"
            } else {
                "127.0.0.1"
            };
            (
                "302 Found",
                js,
                format!("Location: http://{other}:{port}/echo.js\r\n"),
                "",
            )
        }
        "/text.js" => ("200 OK", "text/plain", String::new(), "postMessage('ran')"),
        "/data.json" => ("200 OK", "application/json", String::new(), r#"{"n":1}"#),
        "/slow.css" => {
            std::thread::sleep(Duration::from_millis(300));
            ("200 OK", "text/css", String::new(), "p { color: red }")
        }
        "/slow.html" => (
            "200 OK",
            "text/html",
            String::new(),
            "<!DOCTYPE html><script>
                 var seen = [];
                 const w = new Worker(URL.createObjectURL(new Blob(['postMessage(\"w\")'])));
                 w.onmessage = (e) => seen.push(e.data, document.readyState !== 'loading');
             </script>
             <link rel=stylesheet href=/slow.css>
             <script>seen.push('parsed')</script>",
        ),
        // The connection stays open and nothing ever comes.
        "/never" => {
            let _ = sock.read(&mut tmp);
            return;
        }
        _ => ("404 Not Found", "text/plain", String::new(), "gone"),
    };
    let _ = write!(
        sock,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

// === Messages ===

#[test]
fn a_worker_answers_messages_in_order() {
    let page = page();
    // Posted before there is a thread to read them.
    assert_eq!(
        seen_after(
            &page,
            "const w = log(new Worker(blob('onmessage = (e) => postMessage(e.data * 2)')));
             for (let i = 0; i < 5; i++) w.postMessage(i);",
        ),
        "[0,2,4,6,8]"
    );
}

#[test]
fn messages_carry_whatever_can_be_cloned() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "const w = new Worker(blob(`onmessage = (e) => {
                 const { map, date, bytes, blob } = e.data;
                 postMessage([e.data.self === e.data, map.get('k'), date.getTime(), bytes.byteLength]);
                 const answer = new Uint8Array([1, 2, 3]).buffer;
                 postMessage(answer, [answer]);
                 postMessage(answer.byteLength);
                 blob.text().then((text) => postMessage(text));
             }`));
             w.onmessage = (e) => seen.push(
                 e.data instanceof ArrayBuffer ? [...new Uint8Array(e.data)] : e.data);
             const value = {
                 map: new Map([['k', new Set([1])]]), date: new Date(5),
                 bytes: new ArrayBuffer(1 << 20), blob: new Blob(['héllo']),
             };
             value.self = value;
             w.postMessage(value, [value.bytes]);
             seen.push(value.bytes.byteLength);",
        ),
        r#"[0,[true,{},5,1048576],[1,2,3],0,"héllo"]"#
    );
}

/// A megabyte in each of a thousand messages, both ways: far more than may be
/// under way, so the worker has to wait for the page and be let go on.
#[test]
fn a_flood_of_messages_is_held_back_and_arrives_whole() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "const w = new Worker(blob(`
                 const block = new ArrayBuffer(1 << 20);
                 for (let i = 0; i < 200; i++) postMessage(block);
                 postMessage('done');`));
             let n = 0;
             w.onmessage = (e) => { if (e.data === 'done') seen.push(n); else n++; };",
        ),
        "[200]"
    );
}

/// The page cannot wait for its worker, so it is told instead.
#[test]
fn a_page_that_outruns_its_worker_gets_an_error() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "const w = new Worker(blob('while (true) {}'));
             const block = new ArrayBuffer(100 << 20);
             try {
                 for (let i = 0; i < 4; i++) { w.postMessage(block); seen.push(i); }
             } catch (e) { seen.push(e.name); }
             // What was waiting for it goes with it.
             w.terminate();
             const next = new Worker(blob('close()'));
             next.postMessage(block); seen.push('room again');",
        ),
        r#"[0,1,"DataCloneError","room again"]"#
    );
}

/// Refused means nothing was sent, so the page still has what it tried to give
/// away and can try again.
#[test]
fn a_refused_message_leaves_its_buffers_with_the_page() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "const w = new Worker(blob('while (true) {}'));
             w.postMessage(new ArrayBuffer(200 << 20));
             const kept = new ArrayBuffer(100 << 20);
             try { w.postMessage(kept, [kept]); } catch (e) { seen.push(e.name); }
             seen.push(kept.detached, kept.byteLength >> 20);
             w.terminate();
             const next = new Worker(blob('close()'));
             next.postMessage(kept, [kept]); seen.push(kept.detached);",
        ),
        r#"["DataCloneError",false,100,true]"#
    );
}

/// A blob's bytes are shared with whoever else has it, so handing files to a
/// worker that has yet to get to them costs next to nothing and is not refused.
#[test]
fn blobs_are_not_counted_against_a_page() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "const w = new Worker(blob('while (true) {}'));
             const file = new Blob([new ArrayBuffer(100 << 20)]);
             for (let i = 0; i < 8; i++) w.postMessage(file.slice(i));
             w.terminate(); seen.push('sent');",
        ),
        r#"["sent"]"#
    );
}

// === Starting ===

#[test]
fn a_blob_url_may_be_revoked_at_once() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "const url = blob('postMessage(location.href.startsWith(\"blob:https://a.test/\"))');
             log(new Worker(url));
             URL.revokeObjectURL(url);",
        ),
        "[true]"
    );
}

/// A page that only wants to know whether workers work pays for no thread.
#[test]
fn a_worker_terminated_at_once_never_gets_a_thread() {
    let page = page();
    run(
        &page,
        "for (let i = 0; i < 100; i++) {
             const url = blob('postMessage(1)');
             const w = log(new Worker(url));
             URL.revokeObjectURL(url);
             w.terminate();
         }",
    );
    assert_eq!(page.loop_stats().worker_threads, 0);
    assert_eq!(seen(&page), "[]");
}

#[test]
fn scripts_come_from_http_data_and_module_urls() {
    let server = serve();
    let page = server.page();
    assert_eq!(
        seen_after(&page, "log(new Worker('/where.js?q'))"),
        r#"[["/where.js","?q",true]]"#
    );
    // The address after a redirect is the worker's.
    assert_eq!(
        seen_after(&page, "log(new Worker('moved.js'))"),
        r#"[["/where.js","?moved",true]]"#
    );
    assert_eq!(
        seen_after(
            &page,
            "log(new Worker('data:text/javascript,postMessage([origin, 1])'.replace('origin', 'location.origin')))"
        ),
        r#"[["null",1]]"#
    );
    assert_eq!(
        seen_after(
            &page,
            &format!(
                "log(new Worker(blob(`
                     import {{ b, c }} from '{}';
                     const late = await import('{}');
                     postMessage([b, c, late.c, typeof importScripts, this === undefined]);
                 `), {{ type: 'module' }}))",
                server.url("/b.js"),
                server.other("/lib/c.js"),
            ),
        ),
        r#"[["b","c","c","function",true]]"#
    );
}

/// HTML loads a module worker's static imports for the document that starts it,
/// and a dynamic one for the worker, which here has no origin to speak of.
#[test]
fn static_imports_are_the_documents_and_dynamic_ones_the_workers() {
    let server = serve();
    let page = server.page();
    let own = server.url("/lib/b.js");
    assert_eq!(
        seen_after(
            &page,
            &format!(
                "log(new Worker(`data:text/javascript,
                     import {{ b }} from '{own}';
                     const late = await import('{own}?late').catch((e) => e.name);
                     const open = await import('{open}');
                     postMessage([b, late, open.c]);`, {{ type: 'module' }}))",
                open = server.url("/lib/c.js"),
            ),
        ),
        r#"[["b","TypeError","c"]]"#
    );
    // The document's origin, but not an address to go with it: the script's own
    // is its whole source. `c.js` is there early because `b.js` imports it.
    assert_eq!(
        server.requests(Some("referer")),
        ["/lib/b.js -", "/lib/c.js -", "/lib/b.js?late -"]
    );
}

/// Code with no address of its own imports against the worker's.
#[test]
fn code_from_a_string_imports_against_the_worker() {
    let server = serve();
    let page = server.page();
    assert_eq!(
        seen_after(&page, "log(new Worker('/evals.js'))"),
        r#"["c","c"]"#
    );
    // And on the page against the document.
    assert_eq!(
        seen_after(
            &page,
            "eval(\"import('./lib/c.js')\").then((m) => seen.push(m.c))"
        ),
        r#"["c"]"#
    );
}

/// Each is a plain `error` event, and none of the workers ran.
#[test]
fn a_script_that_may_not_run_is_an_error_event() {
    let server = serve();
    let page = server.page();
    for script in [
        "'/gone.js'".to_owned(),
        "'/text.js'".to_owned(),
        "'/away.js'".to_owned(),
        format!("'{}'", server.other("/echo.js")),
        "'file:///etc/hosts'".to_owned(),
        "'blob:https://a.test/none'".to_owned(),
        "blob('import \"/gone.js\"'), { type: 'module' }".to_owned(),
        "blob('1', 'text/plain'), { type: 'module' }".to_owned(),
        "blob('import \"./relative.js\"'), { type: 'module' }".to_owned(),
        // No script at all, as opposed to one that throws.
        "blob('postMessage(1); }')".to_owned(),
        "blob('postMessage(1); }'), { type: 'module' }".to_owned(),
    ] {
        assert_eq!(
            seen_after(&page, &format!("log(new Worker({script}))")),
            r#"["error"]"#,
            "{script}"
        );
        let errors = page.drain_errors();
        assert_eq!(errors.len(), 1, "{script}: {errors:?}");
        assert_eq!(errors[0].kind, ScriptErrorKind::Resource, "{script}");
    }
}

#[test]
fn a_sandboxed_document_uses_its_own_blob_urls_only() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "onmessage = (e) => seen.push(e.data);
             const theirs = blob('1');
             const f = document.createElement('iframe');
             f.sandbox = 'allow-scripts';
             f.srcdoc = `<script>
                 const post = (what) => parent.postMessage(what, '*');
                 const mine = URL.createObjectURL(new Blob(['postMessage(location.origin)']));
                 const w = new Worker(mine);
                 w.onmessage = (e) => {
                     post(e.data);
                     new Worker('${theirs}').onerror = () => post('refused');
                 };
             </` + 'script>';
             document.body.append(f);",
        ),
        r#"["null","refused"]"#
    );
}

#[test]
fn a_page_has_a_limited_number_of_workers() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "globalThis.all = [];
             for (let i = 0; i < 34; i++) all.push(log(new Worker(blob('onmessage = () => postMessage(1)'))));
             all[31].postMessage(0);
             all[32].postMessage(0);",
        ),
        r#"["error","error",1]"#
    );
    let console = page.drain_console();
    assert_eq!(console.len(), 2, "{console:?}");
    assert!(console[0].message.contains("already has 32 workers"));
    // A place is free again once a worker is gone, its thread included.
    assert_eq!(
        seen_after(
            &page,
            "for (const w of all) w.terminate();
             for (let i = 0; i < 32; i++) log(new Worker(blob('postMessage(2); close()')));",
        ),
        format!("[{}]", ["2"; 32].join(","))
    );
}

/// Work without end must not be work the page cannot be reached in: a budget
/// is kept to, and a driver is answered between two pieces of it.
#[test]
fn a_page_its_workers_never_let_rest_can_be_reached() {
    for endless in [
        // An answer to a failure that is another failure.
        "(function again() {
             const w = new Worker('ftp://a.test/');
             w.onerror = () => { heard++; again(); };
         })(); 0",
        // More messages than anyone could deliver.
        "globalThis.w = new Worker(blob('while (true) postMessage(1)'));
         w.onmessage = () => { heard++; }; 0",
    ] {
        reach_a_restless_page(endless);
    }
}

/// The same from inside a load, which has waits of its own. Nothing but a
/// request to close gets through to one, whether it comes during the load or
/// was already waiting right behind it.
#[test]
fn a_page_its_workers_never_let_rest_can_be_closed_while_it_loads() {
    for together in [false, true] {
        close_during_a_restless_load(together);
    }
}

fn close_during_a_restless_load(together: bool) {
    let (tx, rx) = crossbeam_channel::unbounded::<PageJob>();
    let (loading_tx, loading) = std::sync::mpsc::channel();
    tx.send(PageJob::new(move |page| {
        let _ = loading_tx.send(());
        let _ = page.load_html(
            "<!DOCTYPE html><script>
                 (function again() { new Worker('ftp://a.test/').onerror = again; })();
             </script>",
        );
    }))
    .expect("the port is open");
    let close = || {
        tx.send(PageJob::control(Page::request_close))
            .expect("the page is there");
    };
    if together {
        close();
    }
    let (closed_tx, closed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        page().run_command_loop(rx);
        let _ = closed_tx.send(());
    });
    loading
        .recv_timeout(Duration::from_secs(20))
        .expect("the load begins");
    if !together {
        std::thread::sleep(Duration::from_millis(300));
        assert!(closed.try_recv().is_err(), "the load is still going on");
        close();
    }
    closed
        .recv_timeout(Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("the page never closed; together: {together}"));
}

fn reach_a_restless_page(endless: &'static str) {
    let (tx, rx) = crossbeam_channel::unbounded::<PageJob>();
    let (settled_tx, settled) = std::sync::mpsc::channel();
    let (closed_tx, closed) = std::sync::mpsc::channel();
    // Its own thread, so that the failure this guards against is a failed test
    // and not one that never ends.
    std::thread::spawn(move || {
        let page = page();
        page.eval_to_string("globalThis.heard = 0")
            .expect("evaluates");
        page.eval_to_string(endless).expect("evaluates");
        page.settle(Duration::from_millis(500));
        let heard: u64 = page
            .eval_to_string("heard")
            .expect("evaluates")
            .parse()
            .expect("a number");
        let _ = settled_tx.send(heard);
        page.run_command_loop(rx);
        let _ = closed_tx.send(());
    });
    let heard = settled
        .recv_timeout(Duration::from_secs(20))
        .expect("settle keeps to its budget");
    assert!(heard > 1, "only {heard} events were heard of");
    let (reply_tx, reply) = std::sync::mpsc::channel();
    tx.send(PageJob::new(move |_| {
        let _ = reply_tx.send(());
    }))
    .expect("the page is there");
    reply
        .recv_timeout(Duration::from_secs(20))
        .expect("a command is answered");
    tx.send(PageJob::control(Page::request_close))
        .expect("the page is there");
    closed
        .recv_timeout(Duration::from_secs(20))
        .expect("the page closes");
}

// === Ending ===

/// `terminate()` reaches a worker wherever it is, and nothing is heard of it
/// afterwards.
#[test]
fn terminate_stops_a_worker_wherever_it_is() {
    let server = serve();
    let page = server.page();
    for script in [
        "postMessage(1); while (true) {}".to_owned(),
        format!("postMessage(1); importScripts('{}')", server.url("/never")),
        "postMessage(1); for (;;) postMessage(new ArrayBuffer(8 << 20))".to_owned(),
        "postMessage(1); onmessage = () => postMessage(2)".to_owned(),
        "setInterval(() => postMessage(1), 0)".to_owned(),
    ] {
        page.eval_to_string(&format!(
            "seen = 0;
             globalThis.w = new Worker(blob(`{script}`));
             w.onmessage = () => {{ seen++; }}; 0"
        ))
        .expect("evaluates");
        wait_for(&page, "seen > 0");
        page.eval_to_string("w.terminate(); w.postMessage(0); seen = 0")
            .expect("evaluates");
        let started = Instant::now();
        page.settle(Duration::from_secs(10));
        assert!(started.elapsed() < Duration::from_secs(5), "{script}");
        assert_eq!(
            page.eval_to_string("seen").expect("evaluates"),
            "0",
            "{script}"
        );
    }
}

#[test]
fn close_finishes_the_task_and_no_other() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "const w = log(new Worker(blob(`
                 setTimeout(() => postMessage('timer'), 0);
                 onmessage = () => postMessage('message');
                 close();
                 Promise.resolve().then(() => postMessage('microtask'));
                 postMessage('rest of the task');`)));
             w.postMessage(0);",
        ),
        r#"["rest of the task","microtask"]"#
    );
}

// === Errors ===

#[test]
fn an_exception_reaches_the_page_with_its_place() {
    let page = page();
    run(
        &page,
        "const w = new Worker(blob('\\n  throw new RangeError(\"boom\")'));
         w.onerror = (e) => seen.push(e.constructor.name, e.message, e.lineno, e.filename.slice(0, 5), e.error);",
    );
    assert_eq!(
        seen(&page),
        r#"["ErrorEvent","Uncaught RangeError: boom",2,"blob:",null]"#
    );
    // Heard and not handled, so it is the page's as well: first an event at the
    // window, then one of the page's script errors.
    let errors = page.drain_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].name.as_deref(), Some("RangeError"));

    assert_eq!(
        seen_after(
            &page,
            "onerror = (...args) => { seen.push(args.length, args[0], args[2]); return true; };
             new Worker(blob('\\nthrow new Error(\"up\")'))"
        ),
        r#"[5,"Uncaught Error: up",2]"#
    );
    assert!(page.drain_errors().is_empty());

    // Handled by a listener of the `Worker`, if only in a promise's reaction, so
    // the window does not hear of it.
    assert_eq!(
        seen_after(
            &page,
            "onerror = () => { seen.push('window'); };
             const w = new Worker(blob('throw 1'));
             new Promise((heard) => { w.onerror = heard; })
                 .then((e) => { e.preventDefault(); seen.push(e.message); })"
        ),
        r#"["Uncaught 1"]"#
    );
    assert!(page.drain_errors().is_empty());

    // In a task of its own, and handled this time. The worker goes on.
    assert_eq!(
        seen_after(
            &page,
            "log(new Worker(blob('setTimeout(() => { throw 1 }); setTimeout(() => postMessage(2), 5)')))"
        ),
        r#"["Uncaught 1",2]"#
    );
    assert!(page.drain_errors().is_empty());
}

#[test]
fn an_unhandled_rejection_is_the_pages_error() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "log(new Worker(blob('Promise.reject(new Error(\"nobody\"))')))"
        ),
        "[]"
    );
    let errors = page.drain_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].kind, ScriptErrorKind::UnhandledRejection);
    // One that is handled within the task is nobody's, and one that its own
    // global object is told of and handles is not the page's either.
    run(
        &page,
        "new Worker(blob('const p = Promise.reject(1); queueMicrotask(() => p.catch(() => {}))'))",
    );
    assert!(page.drain_errors().is_empty());
    assert_eq!(
        seen_after(
            &page,
            "log(new Worker(blob(`
                 onunhandledrejection = (e) => { postMessage('told ' + e.reason); e.preventDefault(); };
                 onrejectionhandled = (e) => postMessage('no more ' + e.reason);
                 const p = Promise.reject(1); setTimeout(() => p.catch(() => {}), 5)`)))"
        ),
        r#"["told 1","no more 1"]"#
    );
    assert!(page.drain_errors().is_empty());
}

/// A worker has a heap of its own with a limit of its own. Running into it
/// ends the task, whatever the script catches: that is the engine's rule.
#[test]
fn a_worker_that_runs_out_of_memory_leaves_the_page_alone() {
    let page = page();
    run(
        &page,
        "globalThis.w = log(new Worker(blob(`
             onmessage = () => postMessage('still here');
             const all = [];
             try { for (;;) { all.push(new ArrayBuffer(16 << 20)); postMessage(all.length); } }
             catch { postMessage('caught'); }`)));",
    );
    let blocks: usize = page
        .eval_to_string("seen.length - 1")
        .expect("evaluates")
        .parse()
        .expect("a number");
    assert!((8..=16).contains(&blocks), "{blocks} blocks of 16 MiB");
    assert_eq!(
        page.eval_to_string("seen.at(-1)").expect("evaluates"),
        "Uncaught InternalError: out of memory"
    );
    assert_eq!(seen_after(&page, "w.postMessage(0)"), r#"["still here"]"#);
}

#[test]
fn console_lines_arrive_at_the_page_without_a_context() {
    let page = page();
    run(&page, "new Worker(blob('console.warn(\"from\", 1)'))");
    let console = page.drain_console();
    assert_eq!(console.len(), 1);
    assert_eq!(console[0].message, "from 1");
    assert_eq!(console[0].context_id, None);
}

/// Everything about a worker is its own world's: the objects of two worlds are
/// told apart by numbers each counts for itself, and an error text is data.
#[test]
fn a_worker_is_heard_in_the_world_that_started_it_only() {
    /// Objects enough to share a number with whatever the other world makes.
    const LISTEN: &str = "globalThis.heard = [];
        globalThis.targets = Array.from({ length: 300 }, () => new EventTarget());
        for (const target of [...targets, window]) {
            for (const type of ['message', 'error']) {
                target.addEventListener(type, (e) => heard.push(e.data ?? e.message ?? type));
            }
        } 0";
    const START: &str = "globalThis.padding = Array.from({ length: 150 }, () => new EventTarget());
        globalThis.worker = new Worker(URL.createObjectURL(new Blob(
        ['postMessage(\"secret\"); throw new Error(\"secret\")'], { type: 'text/javascript' })));
        globalThis.own = [];
        worker.onmessage = (e) => own.push(e.data);
        worker.onerror = () => own.push('error'); 0";
    for page_listens in [true, false] {
        let page = page();
        let utility = page.create_isolated_world("utility").expect("created");
        let eval = |main: bool, source: &str| {
            let context = (!main).then_some(utility.context_id);
            let result = page
                .evaluate_in(context, source, &EvaluateOptions::default())
                .expect("the context exists")
                .expect_done();
            assert!(result.exception.is_none(), "{:?}", result.exception);
            result.result.value_json.unwrap_or_default()
        };
        eval(page_listens, LISTEN);
        eval(!page_listens, START);
        page.settle(Duration::from_secs(10));
        assert_eq!(eval(!page_listens, "own.join()"), r#""secret,error""#);
        assert_eq!(eval(page_listens, "heard.join()"), r#""""#);
    }
}

// === What a worker can load ===

#[test]
fn import_scripts_blocks_the_worker_and_not_the_page() {
    let server = serve();
    let page = server.page();
    page.eval_to_string(&format!(
        "globalThis.w = log(new Worker(blob(`
             onmessage = (e) => postMessage(e.data);
             try {{ importScripts('{never}'); }} finally {{ postMessage('unreachable'); }}`)));
         w.postMessage(1);
         setTimeout(() => seen.push('page'), 10); 0",
        never = server.url("/never"),
    ))
    .expect("evaluates");
    page.settle(Duration::from_millis(300));
    assert_eq!(seen(&page), r#"["page"]"#);

    // What arrived while it waited is handled after, in order. The timer comes
    // from another task source, and messages go first.
    assert_eq!(
        seen_after(
            &page,
            &format!(
                "const w = log(new Worker(blob(`
                     onmessage = (e) => postMessage(e.data);
                     setTimeout(() => postMessage('timer'), 0);
                     importScripts('{}', '{}');
                     postMessage([a, performance.getEntriesByType('resource').length]);`)));
                 w.postMessage(1); w.postMessage(2);",
                server.url("/lib/a.js"),
                server.other("/lib/a.js"),
            )
        ),
        r#"[["a",2],1,2,"timer"]"#
    );
}

#[test]
fn import_scripts_tells_what_failed_and_hides_another_origins_errors() {
    let server = serve();
    let page = server.page();
    assert_eq!(
        seen_after(
            &page,
            &format!(
                "log(new Worker(blob(`
                     const untyped = URL.createObjectURL(new Blob(['1']));
                     for (const url of ['{gone}', '{text}', untyped, '{mine}', '{theirs}']) {{
                         try {{ importScripts(url); }}
                         catch (e) {{ postMessage(e.name + (e.message.includes('secret') ? '!' : '')); }}
                     }}`)))",
                gone = server.url("/gone.js"),
                text = server.url("/text.js"),
                mine = server.url("/throws.js"),
                theirs = server.other("/throws.js"),
            )
        ),
        // The second and the third are not of a script type. The fourth is this
        // worker's own to see: a blob: worker has the origin of the page that
        // made it.
        r#"["NetworkError","NetworkError","NetworkError","Error!","NetworkError"]"#
    );
}

#[test]
fn fetch_and_xhr_work_and_have_the_workers_timeline() {
    let server = serve();
    let page = server.page();
    page.eval_to_string("performance.clearResourceTimings()")
        .expect("evaluates");
    assert_eq!(
        seen_after(
            &page,
            &format!(
                "log(new Worker(blob(`(async () => {{
                     const url = '{}';
                     postMessage(await (await fetch(url)).json());
                     await new Promise((done) => {{
                         const x = new XMLHttpRequest();
                         x.open('GET', url); x.responseType = 'json';
                         x.onload = () => {{ postMessage(x.response); done(); }};
                         x.send();
                     }});
                     const aborted = new AbortController();
                     const never = fetch('{}', {{ signal: aborted.signal }});
                     setTimeout(() => aborted.abort(), 5);
                     await never.catch((e) => postMessage(e.name));
                     await fetch('/no/base').catch((e) => postMessage(e.name));
                     const own = URL.createObjectURL(new Blob(['mine']));
                     postMessage(await (await fetch(own)).text());
                     postMessage(performance.getEntriesByType('resource')
                         .filter((e) => e.name === url).length);
                 }})()`)))",
                server.url("/data.json"),
                server.url("/never"),
            )
        ),
        r#"[{"n":1},{"n":1},"AbortError","TypeError","mine",2]"#
    );
    assert_eq!(
        page.eval_to_string("performance.getEntriesByType('resource').map((e) => e.name).join()")
            .expect("evaluates"),
        ""
    );
}

/// `importScripts` asks other origins without CORS, so how they answered is for
/// the embedder and not for the script.
#[test]
fn import_scripts_does_not_tell_how_another_origin_answered() {
    let server = serve();
    let page = server.page();
    let answers = [
        (server.other("/gone.js"), "HTTP 404"),
        (server.other("/text.js"), "not a JavaScript type"),
        ("http://localhost:1/none.js".to_owned(), "connect: "),
    ];
    for (url, reason) in &answers {
        assert_eq!(
            seen_after(
                &page,
                &format!(
                    "log(new Worker(blob(`
                         try {{ importScripts('{url}'); }}
                         catch (e) {{ postMessage(e.name + ': ' + e.message); }}`)))"
                )
            ),
            format!(r#"["NetworkError: importScripts: '{url}': the script could not be loaded"]"#)
        );
        let errors = page.drain_errors();
        assert_eq!(errors.len(), 1, "{url}: {errors:?}");
        assert_eq!(errors[0].kind, ScriptErrorKind::Resource, "{url}");
        assert!(
            errors[0].message.contains(url.as_str()) && errors[0].message.contains(reason),
            "{url}: {}",
            errors[0].message
        );
    }
}

/// The network's own words name where another origin sent the request. `fetch()`
/// and `import()` keep them from script, on the page as in a worker, and the
/// embedder hears them.
#[test]
fn script_is_not_told_why_a_request_failed() {
    let server = serve();
    let page = server.page();
    let url = server.other("/lost.js");
    let tell = format!(
        "fetch('{url}').catch((e) => say(e.name + ': ' + e.message))
             .then(() => import('{url}'))
             .catch((e) => say(e.name + ': ' + e.message));"
    );
    for script in [
        format!("const say = (text) => seen.push(text); {tell}"),
        format!("log(new Worker(blob(`const say = (text) => postMessage(text); {tell}`)))"),
    ] {
        assert_eq!(
            seen_after(&page, &script),
            format!(
                r#"["TypeError: Failed to fetch","TypeError: module `{url}`: could not be loaded"]"#
            ),
            "{script}"
        );
        let errors = page.drain_errors();
        assert_eq!(errors.len(), 2, "{script}: {errors:?}");
        for error in &errors {
            assert_eq!(error.kind, ScriptErrorKind::Resource, "{script}");
            assert!(
                error.message.contains(&url) && error.message.contains("hidden.test"),
                "{script}: {}",
                error.message
            );
        }
    }
}

/// A blob URL a worker made is good on the page, and gone with the worker. The
/// page's own are not.
#[test]
fn blob_urls_of_a_worker_end_with_it() {
    let page = page();
    assert_eq!(
        seen_after(
            &page,
            "const mine = blob('page');
             globalThis.w = new Worker(blob('postMessage(URL.createObjectURL(new Blob([\"worker\"])))'));
             const text = (url) => fetch(url).then((r) => r.text()).catch((e) => e.name);
             w.onmessage = async (e) => {
                 seen.push(await text(e.data));
                 w.terminate();
                 // Its thread is told to stop; when it has is its own business.
                 let left;
                 do { left = await text(e.data); } while (left === 'worker');
                 seen.push(left, await text(mine));
             };",
        ),
        r#"["worker","TypeError","page"]"#
    );
}

#[test]
fn a_workers_requests_go_through_interception() {
    let server = serve();
    let page = server.page();
    let paused: Rc<RefCell<Vec<String>>> = Rc::default();
    let control = page.intercept();
    control.enable(0, "s", Vec::new(), false);
    let into = Rc::clone(&paused);
    page.set_event_sink(Some(Rc::new(move |record| {
        if let PageRecord::Network {
            event: NetworkEvent::Paused { id, url, .. },
            frame,
            ..
        } = record
        {
            assert_eq!(frame, Some(oxidepage_page::MAIN_FRAME), "{url}");
            into.borrow_mut().push(url);
            control.send(InterceptCommand::release(id));
        }
    })));
    assert_eq!(
        seen_after(
            &page,
            &format!(
                "log(new Worker('/echo.js')).postMessage(1);
                 log(new Worker(blob(`importScripts('{}');
                     fetch('{}').then((r) => postMessage(r.status))`)));",
                server.url("/lib/a.js"),
                server.url("/data.json"),
            )
        )
        .len(),
        "[1,200]".len()
    );
    let mut urls = paused.borrow().clone();
    urls.sort();
    assert_eq!(
        urls,
        [
            server.url("/data.json"),
            server.url("/echo.js"),
            server.url("/lib/a.js"),
        ]
    );
}

#[test]
fn a_workers_requests_count_against_the_pages_budget() {
    let server = serve();
    let page = page_at(
        &server.url("/index.html"),
        ResourcePolicy {
            max_requests: 5,
            ..ResourcePolicy::permissive_localhost()
        },
    );
    assert_eq!(
        seen_after(
            &page,
            &format!(
                "log(new Worker(blob(`(async () => {{
                     let n = 0;
                     try {{ for (;;) {{ await fetch('{}'); n++; }} }} catch {{ postMessage(n); }}
                 }})()`)))",
                server.url("/data.json"),
            )
        ),
        "[5]"
    );
}

#[test]
fn cookies_and_referrer_are_those_of_the_workers_address() {
    let server = serve();
    let page = server.page();
    run(&page, "document.cookie = 'k=v'");
    server.requests(None);
    run(
        &page,
        "log(new Worker('/echo.js', { credentials: 'omit' }))",
    );
    // The option is for modules: a classic script takes its cookies along.
    assert_eq!(server.requests(Some("cookie")), ["/echo.js k=v"]);
    run(
        &page,
        "log(new Worker('/lib/c.js', { type: 'module', credentials: 'omit' }))",
    );
    assert_eq!(server.requests(Some("cookie")), ["/lib/c.js -"]);
}

// === The page's loop ===

/// A worker's answer during a load waits for the parser, as a frame's does,
/// and is not lost.
#[test]
fn a_message_during_the_load_waits_for_the_parser() {
    let server = serve();
    let page = Page::new(PageOptions {
        policy: Some(ResourcePolicy::permissive_localhost()),
        ..PageOptions::default()
    })
    .expect("page");
    page.navigate(&server.url("/slow.html"), WaitUntil::Load)
        .expect("navigates");
    page.settle(Duration::from_secs(5));
    assert_eq!(seen(&page), r#"["parsed","w",true]"#);
}

#[test]
fn settle_waits_for_a_busy_worker_and_not_for_an_idle_one() {
    let page = page();
    // Busy: computing, or waiting for its own timer.
    for (script, answer) in [
        (
            "const end = Date.now() + 200; while (Date.now() < end); postMessage('computed')",
            r#"["computed"]"#,
        ),
        (
            "setTimeout(() => postMessage('waited'), 200)",
            r#"["waited"]"#,
        ),
    ] {
        assert_eq!(
            seen_after(&page, &format!("log(new Worker(blob(`{script}`)))")),
            answer
        );
    }
    // Idle: alive, and with nothing to do until it is asked.
    page.eval_to_string(
        "globalThis.w = log(new Worker(blob('onmessage = (e) => postMessage(e.data)'))); 0",
    )
    .expect("evaluates");
    let started = Instant::now();
    page.settle(Duration::from_secs(10));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(page.is_idle());
    page.eval_to_string("w.postMessage('again')")
        .expect("evaluates");
    assert!(!page.is_idle());
    page.settle(Duration::from_secs(10));
    assert!(seen(&page).ends_with(r#","again"]"#));

    // One that never finishes costs the budget and no more.
    page.eval_to_string("new Worker(blob('while (true) {}')); 0")
        .expect("evaluates");
    let started = Instant::now();
    page.settle(Duration::from_millis(200));
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(200) && elapsed < Duration::from_secs(5));
}

/// Neither an idle worker nor a computing one costs the page any turns, and a
/// suspended page does not spin on what it may not read.
#[test]
fn a_page_with_workers_parks() {
    let (tx, rx) = crossbeam_channel::unbounded::<PageJob>();
    let (ready_tx, ready) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let page = page();
        page.eval_to_string(
            "new Worker(blob('onmessage = () => {}'));
             new Worker(blob('while (true) {}'));
             globalThis.chatty = log(new Worker(blob(
                 'let n = 0; onmessage = () => setInterval(() => postMessage(n++), 1)')));
             0",
        )
        .expect("evaluates");
        page.settle(Duration::from_millis(300));
        ready_tx.send(()).unwrap();
        page.run_command_loop(rx);
    });
    ready.recv_timeout(Duration::from_secs(60)).expect("starts");
    let ask = |f: fn(&Page) -> String| {
        let (reply_tx, reply) = std::sync::mpsc::channel();
        tx.send(PageJob::new(move |page| {
            let _ = reply_tx.send(f(page));
        }))
        .expect("the page is there");
        reply
            .recv_timeout(Duration::from_secs(10))
            .expect("answers")
    };
    let waits = || -> u64 {
        ask(|page| page.loop_stats().turns.to_string())
            .parse()
            .expect("a number")
    };
    let before = waits();
    std::thread::sleep(Duration::from_millis(300));
    assert!(waits() - before <= 40, "the page is spinning");

    // Suspended with a worker that posts all the time: read, kept, not run.
    ask(|page| {
        page.eval_to_string("chatty.postMessage(0)")
            .expect("evaluates")
    });
    let count = || -> u64 {
        ask(|page| page.eval_to_string("seen.length").expect("evaluates"))
            .parse()
            .expect("a number")
    };
    let hear = |least: u64| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while count() < least {
            assert!(Instant::now() < deadline, "the worker is not heard");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    hear(1);
    ask(|page| {
        page.suspend();
        page.eval_to_string("globalThis.last = seen.at(-1); seen.length = 0")
            .expect("evaluates")
    });
    std::thread::sleep(Duration::from_millis(200));
    let turns = waits();
    assert_eq!(count(), 0);
    std::thread::sleep(Duration::from_millis(200));
    // One per message at most: about one a millisecond, not thousands.
    assert!(waits() - turns <= 1000, "a suspended page is spinning");
    ask(|page| {
        page.resume();
        String::new()
    });
    // How many came meanwhile is up to the machine; none may be missing.
    hear(20);
    assert_eq!(
        ask(|page| {
            page.eval_to_string("seen.every((n, i) => n === last + 1 + i)")
                .expect("evaluates")
        }),
        "true"
    );

    tx.send(PageJob::control(Page::request_close)).unwrap();
    handle.join().unwrap();
}

/// A rejection nobody handles is reported on a page that is never idle, and a
/// busy worker keeps a page from being that. Nothing else wakes this page, and
/// it must neither sleep on the report nor spin.
#[test]
fn a_busy_worker_does_not_hold_back_the_pages_rejections() {
    let (tx, rx) = crossbeam_channel::unbounded::<PageJob>();
    let (error_tx, errors) = std::sync::mpsc::channel();
    let (turns_tx, turns) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let page = page();
        page.set_event_sink(Some(Rc::new(move |record| {
            if let PageRecord::Error(error) = record {
                let _ = error_tx.send(error.kind);
            }
        })));
        page.eval_to_string(
            "globalThis.busy = new Worker(blob('while (true) {}'));
             setTimeout(() => { Promise.reject(new Error('nobody')); }, 50); 0",
        )
        .expect("evaluates");
        page.settle(Duration::from_millis(200));
        let before = page.loop_stats().turns;
        page.run_command_loop(rx);
        let _ = turns_tx.send(page.loop_stats().turns - before);
    });
    assert_eq!(
        errors.recv_timeout(Duration::from_secs(20)),
        Ok(ScriptErrorKind::UnhandledRejection)
    );
    // Reported, it is no longer anything to wake for.
    std::thread::sleep(Duration::from_millis(300));
    tx.send(PageJob::control(Page::request_close)).unwrap();
    handle.join().unwrap();
    let turns = turns.recv().expect("the loop ended");
    assert!(turns <= 40, "the page is spinning: {turns} turns");
}

/// `document.open()` keeps the document and its global object, but like the
/// page's timers and listeners its workers do not survive (ADR-0049 D6).
#[test]
fn replacing_the_document_ends_its_workers() {
    let page = page();
    run(
        &page,
        "globalThis.w = log(new Worker(blob('onmessage = () => postMessage(1)')));",
    );
    run(
        &page,
        "document.open(); document.write('<p>new'); document.close()",
    );
    assert_eq!(seen_after(&page, "w.postMessage(0)"), "[]");
    assert!(page.is_idle());
}

/// A worker is as secure as the document that started it, whatever its own
/// address, and acts with an origin of its own when that is `data:`.
#[test]
fn a_worker_knows_its_origin_and_security() {
    for (url, secure) in [
        ("https://a.test/index.html", "true"),
        ("http://a.test/index.html", "false"),
        ("http://localhost:8/index.html", "true"),
    ] {
        let page = page_at(url, ResourcePolicy::default());
        page.eval(
            "const code = 'postMessage([origin, isSecureContext, crossOriginIsolated].join())';
             log(new Worker(blob(code)));
             seen.push([origin, isSecureContext, crossOriginIsolated].join());",
        )
        .unwrap();
        page.settle(Duration::from_secs(5));
        let origin = page.eval_to_string("location.origin").unwrap();
        let expected = format!("{origin},{secure},false");
        assert_eq!(
            page.eval_to_string("seen.join('|')").unwrap(),
            format!("{expected}|{expected}")
        );
        page.eval("seen = []; log(new Worker('data:text/javascript,' + encodeURIComponent(code)))")
            .unwrap();
        page.settle(Duration::from_secs(5));
        assert_eq!(
            page.eval_to_string("seen.join('|')").unwrap(),
            format!("null,{secure},false")
        );
    }
}
