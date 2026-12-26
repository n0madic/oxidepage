//! What script throws and nobody catches, as the page and as its embedder hear
//! of it (ADR-0057): `error` and `unhandledrejection` events, what stays hidden
//! from the page, and what a page that handled it keeps from the embedder.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use oxidepage_page::{
    EvaluateOptions, Page, PageOptions, ResourcePolicy, ScriptErrorKind, WaitUntil, load_html_page,
};

/// `seen` is what the page was told of.
const LISTEN: &str = "<!DOCTYPE html><script>
    var seen = [];
    onerror = (...parts) => {
        const [message, file, line, column, error] = parts;
        seen.push([parts.length, message, file.replace(/.*\\//, '/'), line > 0 && column > 0,
                   error === null ? 'null' : typeof error].join());
    };
    onunhandledrejection = (e) => seen.push(`unhandled ${e.reason?.message ?? e.reason}`);
    onrejectionhandled = (e) => seen.push(`handled ${e.reason?.message ?? e.reason}`);
</script>";

fn load(html: &str) -> Page {
    load_at("https://a.test/index.html", html, PageOptions::default())
}

fn load_at(url: &str, html: &str, options: PageOptions) -> Page {
    let page = load_html_page(
        &format!("{LISTEN}{html}"),
        PageOptions {
            url: Some(url.to_owned()),
            ..options
        },
    )
    .expect("page");
    page.settle(Duration::from_secs(10));
    page
}

fn string(page: &Page, expression: &str) -> String {
    page.eval_to_string(expression)
        .unwrap_or_else(|error| panic!("{expression}\n{error}"))
}

/// What the page was told since the last call.
fn seen(page: &Page) -> String {
    string(page, "seen.splice(0).join(' | ')")
}

/// What the embedder was told since the last call.
fn reported(page: &Page) -> Vec<(ScriptErrorKind, String)> {
    let errors = page.drain_errors();
    errors
        .into_iter()
        .map(|error| (error.kind, error.message))
        .collect()
}

fn messages(page: &Page) -> Vec<String> {
    reported(page).into_iter().map(|(_, text)| text).collect()
}

fn run(page: &Page, script: &str) {
    string(page, &format!("{{ {script} }}; 0"));
    page.settle(Duration::from_secs(10));
}

// === A loopback server ===

struct Server {
    port: u16,
}

impl Server {
    fn load(&self, html: &str) -> Page {
        load_at(
            &format!("http://127.0.0.1:{}/index.html", self.port),
            &html.replace("OTHER", &format!("http://localhost:{}", self.port)),
            PageOptions {
                policy: Some(ResourcePolicy::permissive_localhost()),
                ..PageOptions::default()
            },
        )
    }
}

/// `/cors/…` may be read by any origin that asks without credentials, and
/// `/login/…` by one that asks with them.
fn serve() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // `localhost` may mean `::1` first, and a refusal there is slow on Windows.
    let v6 = TcpListener::bind(("::1", port)).ok();
    for listener in std::iter::once(listener).chain(v6) {
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(sock) = sock else { return };
                std::thread::spawn(move || answer(sock));
            }
        });
    }
    Server { port }
}

fn answer(mut sock: TcpStream) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match sock.read(&mut tmp) {
            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let path = head.split(' ').nth(1).unwrap_or("/");
    let origin = head
        .lines()
        .find_map(|line| line.strip_prefix("origin: "))
        .unwrap_or("-");
    let extra = match path.split('/').nth(1) {
        Some("cors") => "Access-Control-Allow-Origin: *\r\n".to_owned(),
        Some("login") => format!(
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Credentials: true\r\n"
        ),
        _ => String::new(),
    };
    let body = match path.rsplit('/').next().unwrap_or_default() {
        "throws.js" => "throw new RangeError('secret');",
        "string.js" => "throw 'secret';",
        "broken.js" => "secret ][ secret",
        "later.js" => {
            "function later() { throw new RangeError('secret'); }
             function reject() { return Promise.reject(new RangeError('secret')); }
             async function awaits() { await 0; throw new RangeError('secret'); }
             function laterText() { throw 'secret'; }
             async function awaitsText() { await 0; throw 'secret'; }
             function rejectText() { return Promise.reject('secret'); }
             const refuse = (promise) => promise.catch(() => {});
             const inside = {
                 parse: () => JSON.parse('secret'),
                 address: () => new URL('secret'),
                 select: () => document.querySelector('secret['),
                 compile: () => new Function('secret ]['),
                 evaluate: () => eval('secret ]['),
                 indirect: () => (0, eval)('secret ]['),
                 callback: () => [1].forEach(() => { null.secret; }),
             };
             async function awaitsInside(name) { await 0; inside[name](); }"
        }
        "rejects.js" => "Promise.reject(new RangeError('secret'));",
        // The engine does not say where it made what this rejects with.
        "any.js" => "Promise.any([Promise.reject(new RangeError('secret'))]);",
        "async.js" => "(async () => { throw new RangeError('secret'); })();",
        "module.js" => "throw new RangeError('visible');",
        "fine.js" => "seen.push('ran');",
        // A name that nobody can read, for the engine throws where it is.
        "nameless.js" => {
            "import * as self from './nameless.js';
             delete Error.prototype.name;
             const error = new Error('unreadable');
             Object.setPrototypeOf(Error.prototype, self);
             Error.prepareStackTrace = () => { for (;;) {} };
             Promise.reject(error);
             throw 0;
             export let name = 1;"
        }
        _ => "",
    };
    let _ = write!(
        sock,
        "HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\n{extra}Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

// === Exceptions ===

#[test]
fn an_exception_is_the_pages_first_and_the_embedders_after() {
    let page = load("<script>\nthrow new RangeError('boom');</script>");
    assert_eq!(
        seen(&page),
        "5,Uncaught RangeError: boom,/index.html,true,object"
    );
    assert_eq!(
        reported(&page),
        [(ScriptErrorKind::Uncaught, "boom".to_owned())]
    );
}

/// The event comes before whoever ran the listener goes on.
#[test]
fn a_listeners_exception_is_told_at_once() {
    let page = load("<button>b</button>");
    run(
        &page,
        "const button = document.querySelector('button');
         button.addEventListener('click', () => { throw new Error('in a listener'); });
         button.addEventListener('click', () => seen.push('the next listener'));
         button.click();
         seen.push('after click()')",
    );
    assert_eq!(
        seen(&page),
        "5,Uncaught Error: in a listener,/index.html,true,object | the next listener | after click()"
    );
    assert_eq!(messages(&page), ["in a listener"]);
}

#[test]
fn what_the_page_handles_goes_no_further() {
    for handles in [
        "onerror = () => true",
        "addEventListener('error', (e) => e.preventDefault())",
        "document.body.setAttribute('onerror', 'return true')",
    ] {
        let page = load("");
        run(
            &page,
            &format!("{handles}; setTimeout(() => {{ throw 1; }})"),
        );
        assert_eq!(messages(&page), Vec::<String>::new(), "{handles}");
    }
    // Anything but `true` handles nothing.
    let page = load("");
    run(
        &page,
        "onerror = () => 1; setTimeout(() => { throw new Error('one'); })",
    );
    assert_eq!(messages(&page), ["one"]);
}

/// An attribute's handler has the names that the standard gives its arguments,
/// where `event` is the message.
#[test]
fn a_bodys_onerror_is_the_windows() {
    let page = load(
        "<body onerror=\"seen.push([event, source === location.href, lineno > 0, colno > 0,
                                    error.name].join())\">
         <script>throw new RangeError('boom')</script>",
    );
    assert_eq!(
        seen(&page),
        "Uncaught RangeError: boom,true,true,true,RangeError"
    );
}

/// Every way script of the page's gets to run, told of once.
#[test]
fn all_that_runs_script_reports_what_it_throws() {
    let page = load("<div id=target></div>");
    let throws = [
        ("a timer", "setTimeout(() => { throw new Error(M); })"),
        ("a string", "setTimeout(`throw new Error('${M}')`)"),
        (
            "a microtask",
            "queueMicrotask(() => { throw new Error(M); })",
        ),
        (
            "a frame",
            "requestAnimationFrame(() => { throw new Error(M); })",
        ),
        (
            "an attribute",
            "target.setAttribute('onclick', `throw new Error('${M}')`); target.click()",
        ),
        (
            "a script element",
            "const s = document.createElement('script');
             s.textContent = `throw new Error('${M}')`; document.head.append(s)",
        ),
        (
            "an observer",
            "new MutationObserver((_, o) => { o.disconnect(); throw new Error(M); })
                 .observe(target, { attributes: true });
             target.title = 'x'",
        ),
        (
            "a custom element",
            "customElements.define('x-a', class extends HTMLElement {
                 connectedCallback() { throw new Error(M); }
             });
             document.body.append(document.createElement('x-a'))",
        ),
        (
            "a resize observer",
            "new ResizeObserver((_, o) => { o.disconnect(); throw new Error(M); }).observe(target)",
        ),
        (
            "a message",
            "onmessage = () => { throw new Error(M); }; postMessage(0, '*')",
        ),
        ("reportError()", "reportError(new Error(M))"),
    ];
    for (what, script) in throws {
        run(&page, &format!("const M = '{what}'; {script}"));
        assert_eq!(messages(&page), [what]);
        let told = seen(&page);
        assert!(
            told.starts_with(&format!("5,Uncaught Error: {what},/index.html,"))
                && !told.contains(" | "),
            "{told}"
        );
    }
}

/// What cannot be parsed has no function to blame, and what is no `Error` has
/// no place in it. The script is known all the same.
#[test]
fn the_script_is_named_even_if_the_error_does_not() {
    let page = load("<script>][</script><script>throw 'a string'</script>");
    let told = seen(&page);
    let told: Vec<&str> = told.split(" | ").collect();
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(
        told[0].starts_with("5,Uncaught SyntaxError: ")
            && told[0].ends_with(",/index.html,true,object"),
        "{told:?}"
    );
    assert_eq!(told[1], "5,Uncaught a string,/index.html,false,string");
}

/// The element is told how its script was loaded, not how it ran.
#[test]
fn a_script_that_throws_has_been_loaded() {
    let server = serve();
    let page = server.load(
        "<script>
             for (const name of ['throws.js', 'broken.js', 'fine.js']) {
                 const s = document.createElement('script');
                 s.src = '/' + name;
                 s.onload = () => seen.push(name + ' loaded');
                 s.onerror = () => seen.push(name + ' failed');
                 s.async = false;
                 document.head.append(s);
             }
             onerror = () => { seen.push('error'); return true; };
         </script>",
    );
    assert_eq!(
        seen(&page),
        "error | throws.js loaded | error | broken.js loaded | ran | fine.js loaded"
    );
}

#[test]
fn a_handler_that_throws_is_not_called_for_that() {
    let page = load("");
    run(
        &page,
        "let calls = 0;
         onerror = () => { calls += 1; throw new Error('from the handler'); };
         setTimeout(() => { throw new Error('first'); });
         setTimeout(() => seen.push(calls), 5)",
    );
    assert_eq!(seen(&page), "1");
    assert_eq!(messages(&page), ["from the handler", "first"]);
}

#[test]
fn scripts_the_embedder_adds_report_like_the_pages_own() {
    let page = Page::new(PageOptions::default()).expect("page");
    page.add_init_script(
        "globalThis.seen = [];
         addEventListener('error', (e) => seen.push(e.message));
         throw new Error('at the start')",
    );
    page.navigate("data:text/html,<p>x", WaitUntil::Load)
        .expect("loads");
    assert_eq!(string(&page, "seen.join()"), "Uncaught Error: at the start");
    assert_eq!(messages(&page), ["at the start"]);
    // An address that is a script is the page's, and goes nowhere if it throws.
    run(
        &page,
        "const a = document.createElement('a');
         a.href = `javascript:throw new Error('in an address')`;
         document.body.append(a); a.click()",
    );
    assert_eq!(messages(&page), ["in an address"]);
    assert_eq!(
        string(&page, "seen.at(-1)"),
        "Uncaught Error: in an address"
    );
}

/// A frame's own script and the page's are told to the window each is of.
#[test]
fn a_frame_hears_of_its_own_errors() {
    let page = load(
        "<iframe srcdoc=\"<script>
             onerror = (m) => { parent.seen.push('frame: ' + m); return true; };
             onunhandledrejection = (e) => {
                 parent.seen.push('frame: ' + e.reason + (e.target === window));
                 e.preventDefault();
             };
             setTimeout(() => { throw 'late'; });
             Promise.reject('no');
             throw 'inline';
         </script>\"></iframe>",
    );
    assert_eq!(
        seen(&page),
        "frame: Uncaught inline | frame: notrue | frame: Uncaught late"
    );
    assert_eq!(messages(&page), Vec::<String>::new());
    // The function of a frame that is gone fails for nobody but the embedder.
    run(
        &page,
        "const frame = document.querySelector('iframe');
         const run = new frame.contentWindow.Function('throw new Error(\"left behind\")');
         frame.remove();
         try { run(); } catch { seen.push('caught'); }
         queueMicrotask(run)",
    );
    assert_eq!(messages(&page), ["left behind"]);
    assert!(seen(&page).starts_with("caught"));
}

// === Other origins' scripts ===

/// The page may run another origin's script and not read it, and its errors
/// quote it.
#[test]
fn another_origins_errors_are_hidden_from_the_page() {
    let server = serve();
    for (script, message) in [
        ("throws.js", "secret"),
        ("string.js", "secret"),
        ("broken.js", ""),
    ] {
        for how in [
            format!("<script src=OTHER/{script}></script>"),
            format!("<script async src=OTHER/{script}></script>"),
            format!(
                "<script>const s = document.createElement('script');
                 s.src = 'OTHER/{script}'; document.head.append(s)</script>"
            ),
        ] {
            let page = server.load(&how);
            assert_eq!(seen(&page), "5,Script error.,,false,null", "{how}");
            let errors = messages(&page);
            assert_eq!(errors.len(), 1, "{how}: {errors:?}");
            assert!(errors[0].contains(message), "{how}: {errors:?}");
        }
    }
}

/// Neither do its functions tell more when the page calls them.
#[test]
fn another_origins_functions_are_hidden_when_they_run_later() {
    let server = serve();
    let page = server.load("<script src=OTHER/later.js></script>");
    // What is no `Error` does not say where it was thrown. Then it may have been
    // there.
    for script in [
        "setTimeout(later)",
        "setTimeout(laterText)",
        "queueMicrotask(later)",
    ] {
        run(&page, script);
        assert_eq!(seen(&page), "5,Script error.,,false,null", "{script}");
        assert_eq!(messages(&page), ["secret"], "{script}");
    }
    // Nor of a promise. The embedder hears of all of them.
    for script in [
        "reject()",
        "awaits()",
        "setTimeout(reject)",
        "awaitsText()",
        "rejectText()",
    ] {
        run(&page, script);
        assert_eq!(seen(&page), "", "{script}");
        assert_eq!(messages(&page), ["secret"], "{script}");
    }
    // The page's own errors are its own to see, next to such a script too.
    run(&page, "setTimeout(() => { throw new Error('mine'); })");
    assert_eq!(
        seen(&page),
        "5,Uncaught Error: mine,/index.html,true,object"
    );
    run(&page, "Promise.reject(new Error('mine'))");
    assert_eq!(seen(&page), "unhandled mine");
}

/// A page can have the engine show it every error that is made, stack and all.
/// Not those that a script fails with which the page may not read.
#[test]
fn no_hook_of_the_pages_sees_another_origins_script_fail() {
    let server = serve();
    let spy = "Error.prepareStackTrace = (e) => { seen.push('hook ' + e.message); return ''; };
               for (const name of ['message', 'name', 'stack', 'toString']) {
                   const on = name === 'toString' ? Object.prototype : Error.prototype;
                   const was = on[name];
                   Object.defineProperty(on, name, {
                       configurable: true,
                       get() { if (this instanceof Error && String(this).includes('secret')) {
                           seen.push(name); } return was; },
                       set(value) { Object.defineProperty(this, name, { value, writable: true,
                           configurable: true }); },
                   });
               }";
    for script in ["throws.js", "broken.js", "rejects.js"] {
        let page = server.load(&format!(
            "<script>{spy}</script><script src=OTHER/{script}></script>"
        ));
        let told = seen(&page);
        assert!(
            !told.contains("secret") && !told.contains("hook"),
            "{script}: {told}"
        );
        assert_eq!(page.drain_errors().len(), 1, "{script}");
    }
}

/// Nor can the page say that such a script's errors are of its own.
#[test]
fn a_page_cannot_claim_another_origins_errors() {
    let server = serve();
    for script in ["any.js", "async.js", "rejects.js"] {
        let page = server.load(&format!(
            "<script>Object.defineProperty(Error.prototype, 'stack', {{
                 value: `at mine (${{location.href}}:1:1)` }});</script>
             <script src=OTHER/{script}></script>"
        ));
        assert_eq!(seen(&page), "", "{script}");
        assert_eq!(page.drain_errors().len(), 1, "{script}");
    }
}

#[test]
fn crossorigin_has_a_script_fetched_so_that_the_page_may_read_it() {
    let server = serve();
    let visible = "5,Uncaught RangeError: secret,/throws.js,true,object";
    for (attributes, told) in [
        ("crossorigin src=OTHER/cors/throws.js", visible),
        ("crossorigin=anonymous src=OTHER/cors/throws.js", visible),
        ("crossorigin=nonsense src=OTHER/cors/throws.js", visible),
        (
            "crossorigin=use-credentials src=OTHER/login/throws.js",
            visible,
        ),
        // `*` is no answer to a request with credentials.
        (
            "crossorigin=use-credentials src=OTHER/cors/throws.js",
            "failed",
        ),
        ("crossorigin src=OTHER/throws.js", "failed"),
        ("crossorigin src=/throws.js", visible),
        ("src=/throws.js", visible),
        // Headers alone do not have it read.
        ("src=OTHER/cors/throws.js", "5,Script error.,,false,null"),
    ] {
        // From script, for there it is that a script that fails says so.
        let set: String = attributes
            .split(' ')
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                format!("s.setAttribute('{name}', '{value}');")
            })
            .collect();
        let page = server.load(&format!(
            "<script>const s = document.createElement('script'); {set}
             s.onerror = () => seen.push('failed'); document.head.append(s)</script>"
        ));
        assert_eq!(seen(&page), told, "{attributes}");
        // And the parser's own ask for the same.
        let page = server.load(&format!("<script {attributes}></script>"));
        let told = if told == "failed" { "" } else { told };
        assert_eq!(seen(&page), told, "{attributes}, by the parser");
    }
}

/// In a worker, whose scripts come from anywhere by way of `importScripts`.
/// What it fails with is as much its own if the engine or a member of the page's
/// API threw it: the message quotes what was passed.
#[test]
fn another_origins_functions_are_hidden_when_a_built_in_fails() {
    let server = serve();
    let inside = [
        "parse", "address", "select", "compile", "evaluate", "indirect", "callback",
    ];
    let page = server.load(&format!(
        "<script src='http://localhost:{}/later.js'></script>",
        server.port
    ));
    for name in inside {
        run(&page, &format!("setTimeout(inside.{name})"));
        assert_eq!(seen(&page), "5,Script error.,,false,null", "{name}");
        run(&page, &format!("awaitsInside('{name}')"));
        assert_eq!(seen(&page), "", "{name} after an await");
        assert_eq!(messages(&page).len(), 2, "the embedder hears of {name}");
    }
    for name in inside.into_iter().filter(|name| *name != "select") {
        run(
            &page,
            &format!(
                "new Worker(URL.createObjectURL(new Blob([`
                     onerror = (...parts) => {{ postMessage(parts.join()); }};
                     onunhandledrejection = (e) => postMessage('rejection ' + e.reason);
                     importScripts('http://localhost:{}/later.js');
                     awaitsInside('{name}');
                     setTimeout(inside.{name});`]))).onmessage = (e) => seen.push(e.data);",
                server.port
            ),
        );
        assert_eq!(
            seen(&page),
            "Script error.,,0,0, | 5,Script error.,,false,null",
            "{name} in a worker"
        );
        assert_eq!(messages(&page).len(), 2, "the embedder hears of {name}");
    }
}

#[test]
fn a_worker_hides_another_origins_errors_too() {
    let server = serve();
    let page = server.load("");
    let seen_by_worker = |script: &str| {
        run(
            &page,
            &format!(
                "const w = new Worker(URL.createObjectURL(new Blob([`
                     onerror = (...parts) => {{ postMessage('worker ' + parts.join()); }};
                     onunhandledrejection = (e) => postMessage('worker ' + e.reason);
                     importScripts('http://localhost:{}/later.js');
                     {script}`])));
                 w.onmessage = (e) => seen.push(e.data);
                 w.onerror = (e) => {{ seen.push('page ' + e.message); }}",
                server.port
            ),
        );
        seen(&page)
    };
    assert_eq!(
        seen_by_worker("setTimeout(later)"),
        "worker Script error.,,0,0, | page Script error. | 5,Script error.,,false,null"
    );
    assert_eq!(messages(&page), ["secret"]);
    assert_eq!(seen_by_worker("reject()"), "");
    assert_eq!(messages(&page), ["secret"]);
    // One that does not even parse says what is in it.
    assert_eq!(
        seen_by_worker(&format!(
            "const told = [];
             Error.prepareStackTrace = (e) => {{ told.push(e.message.includes('secret')); }};
             for (const script of ['broken.js', 'throws.js']) {{
                 try {{ importScripts('http://localhost:{}/' + script); }}
                 catch (e) {{ postMessage(e.name + e.message.includes('secret')); }}
             }}
             postMessage('hook ' + told.includes(true));",
            server.port
        )),
        "NetworkErrorfalse | NetworkErrorfalse | hook false"
    );
}

// === Rejections ===

#[test]
fn a_rejection_nobody_handles_is_told_after_the_task() {
    let page = load("");
    run(
        &page,
        "const p = Promise.reject(new Error('no'));
         onunhandledrejection = (e) => {
             seen.push(e.reason.message, e instanceof PromiseRejectionEvent, e.promise === p,
                       e.cancelable, e.isTrusted);
         };
         queueMicrotask(() => seen.push('a microtask'));
         seen.push('the task')",
    );
    assert_eq!(
        seen(&page),
        "the task | a microtask | no | true | true | true | true"
    );
    assert_eq!(
        reported(&page),
        [(ScriptErrorKind::UnhandledRejection, "no".to_owned())]
    );
}

#[test]
fn a_rejection_handled_within_the_task_is_nobodys() {
    let page = load("");
    run(
        &page,
        "const p = Promise.reject(1);
         Promise.resolve().then(() => 0).then(() => p.catch(() => {}));
         Promise.reject(2).catch(() => {});
         (async () => { try { await Promise.reject(3); } catch {} })()",
    );
    assert_eq!(seen(&page), "");
    assert_eq!(messages(&page), Vec::<String>::new());
}

#[test]
fn a_page_can_say_that_it_handled_a_rejection() {
    let page = load("");
    run(
        &page,
        "onunhandledrejection = (e) => e.preventDefault(); Promise.reject(1)",
    );
    assert_eq!(messages(&page), Vec::<String>::new());
}

/// Too late to keep the embedder from hearing of it, which it did at once.
#[test]
fn a_handler_that_comes_late_is_told_of() {
    let page = load("");
    run(
        &page,
        "const p = Promise.reject('late'); setTimeout(() => p.catch(() => {}), 5)",
    );
    assert_eq!(seen(&page), "unhandled late | handled late");
    assert_eq!(messages(&page), ["late"]);
    // Handled by the listener itself: then it was never unhandled for long
    // enough for anyone to be told that it no longer is.
    run(
        &page,
        "onunhandledrejection = (e) => { e.promise.catch(() => {}); e.preventDefault(); };
         Promise.reject('soon')",
    );
    assert_eq!(seen(&page), "");
}

/// The embedder that runs no loop asks for the errors, and that is a turn too.
#[test]
fn asking_for_the_errors_is_the_end_of_a_task() {
    let page = load("");
    string(&page, "Promise.reject(new Error('no')); 0");
    assert_eq!(string(&page, "seen.length"), "0");
    assert_eq!(messages(&page), ["no"]);
    assert_eq!(seen(&page), "unhandled no");
}

/// A page that is held is told when it goes on, and so is its embedder.
#[test]
fn a_suspended_page_is_not_told() {
    let page = load("");
    page.suspend();
    string(&page, "Promise.reject(new Error('no')); 0");
    page.settle(Duration::from_millis(20));
    assert_eq!(messages(&page), Vec::<String>::new());
    assert_eq!(string(&page, "seen.length"), "0");
    page.resume();
    page.settle(Duration::from_secs(1));
    assert_eq!(seen(&page), "unhandled no");
    assert_eq!(messages(&page), ["no"]);
}

/// The world of a driver is no page's: what goes wrong there is its own.
#[test]
fn a_drivers_world_tells_the_embedder_only() {
    let page = load("");
    let world = page.create_isolated_world("utility").expect("created");
    let options = EvaluateOptions::default();
    page.evaluate_in(
        Some(world.context_id),
        "addEventListener('error', () => document.title += 'e');
         addEventListener('unhandledrejection', () => document.title += 'r');
         setTimeout(() => { throw new Error('thrown'); });
         Promise.reject(new Error('rejected')); 0",
        &options,
    )
    .expect("evaluates");
    page.settle(Duration::from_secs(1));
    assert_eq!(seen(&page), "");
    assert_eq!(string(&page, "document.title"), "");
    let mut errors = messages(&page);
    errors.sort();
    assert_eq!(errors, ["rejected", "thrown"]);
}

/// A driver that awaits what it evaluates gets the rejection for an answer. In a
/// world of its own as in the page's.
#[test]
fn an_awaited_evaluation_is_handled() {
    let page = load("");
    let world = page.create_isolated_world("utility").expect("created");
    let options = EvaluateOptions {
        await_promise: true,
        ..EvaluateOptions::default()
    };
    for context in [None, Some(world.context_id)] {
        for script in [
            "Promise.reject(new Error('no'))",
            "(async () => { await 0; throw new Error('no'); })()",
            "new Promise((_, no) => setTimeout(() => no(new Error('no')), 5))",
        ] {
            page.evaluate_in(context, script, &options)
                .expect("evaluates");
            page.settle(Duration::from_secs(1));
            assert_eq!(seen(&page), "", "{script}");
            assert_eq!(messages(&page), Vec::<String>::new(), "{script}");
        }
    }
    // One that it does not ask about is nobody's, like the page's own.
    page.evaluate_in(
        None,
        "Promise.reject(new Error('no'))",
        &EvaluateOptions::default(),
    )
    .expect("evaluates");
    page.settle(Duration::from_secs(1));
    assert_eq!(seen(&page), "unhandled no");
    assert_eq!(messages(&page), ["no"]);
}

// === Modules ===

/// The evaluation of a module is a promise, and what it throws an exception all
/// the same: `error`, once, and no `unhandledrejection`.
#[test]
fn a_module_reports_like_a_script() {
    let server = serve();
    for (module, message) in [
        (
            "<script type=module>throw new RangeError('own')</script>",
            "own",
        ),
        (
            "<script type=module>await 0; throw new RangeError('own')</script>",
            "own",
        ),
        (
            "<script type=module>
                 await new Promise((done) => setTimeout(done, 5)); throw new RangeError('own')
             </script>",
            "own",
        ),
        ("<script type=module src=/module.js></script>", "visible"),
        // Modules are fetched with CORS, so all of it is the page's to see.
        (
            "<script type=module src=OTHER/cors/module.js></script>",
            "visible",
        ),
    ] {
        let page = server.load(module);
        let told = seen(&page);
        assert!(
            told.starts_with(&format!("5,Uncaught RangeError: {message},/"))
                && told.ends_with(",true,object")
                && !told.contains(" | "),
            "{module}: {told}"
        );
        assert_eq!(
            reported(&page),
            [(ScriptErrorKind::Uncaught, message.to_owned())],
            "{module}"
        );
    }
}

// === Limits ===

/// Script that ran out of its time runs no more, and that goes for listeners.
#[test]
fn a_stopped_script_is_the_embedders_to_know() {
    for script in [
        "<script>for (;;) {}</script>",
        "<script type=module>for (;;) {}</script>",
        "<script>setTimeout(() => { for (;;) {} })</script>",
        "<script>onunhandledrejection = () => { for (;;) {} }; Promise.reject(1)</script>",
    ] {
        let page = load_at(
            "https://a.test/index.html",
            script,
            PageOptions {
                script_budget: Some(Duration::from_millis(100)),
                ..PageOptions::default()
            },
        );
        assert_eq!(seen(&page), "", "{script}");
        let errors = reported(&page);
        let stopped = errors
            .iter()
            .filter(|(kind, _)| *kind == ScriptErrorKind::ScriptBudget);
        assert_eq!(stopped.count(), 1, "{script}: {errors:?}");
    }
}

/// The page has some say in how long it takes to read what it threw. That is its
/// own time, and the embedder hears of both.
#[test]
fn reading_an_error_is_within_the_time_limit() {
    let server = serve();
    for script in [
        "<script>Object.defineProperty(Error.prototype, 'name', { get() { for (;;) {} } });
         Promise.reject(new Error('unreadable'))</script>",
        "<script type=module src=/nameless.js></script>",
    ] {
        let page = load_at(
            &format!("http://127.0.0.1:{}/index.html", server.port),
            script,
            PageOptions {
                policy: Some(ResourcePolicy::permissive_localhost()),
                script_budget: Some(Duration::from_millis(200)),
                ..PageOptions::default()
            },
        );
        let errors = reported(&page);
        let of = |kind| errors.iter().filter(|error| error.0 == kind).count();
        assert_eq!(of(ScriptErrorKind::ScriptBudget), 1, "{script}: {errors:?}");
        let told = (ScriptErrorKind::UnhandledRejection, "unreadable".to_owned());
        assert!(errors.contains(&told), "{script}: {errors:?}");
        assert!(!seen(&page).contains("unreadable"), "{script}");
    }
}

/// Several are read in one task. When one of them takes all of its time, none of
/// the page's code is called for the others.
#[test]
fn an_error_is_not_read_by_script_once_the_time_is_up() {
    let page = load_at(
        "https://a.test/index.html",
        "<script>Object.defineProperty(Error.prototype, 'name', { get() {
             if (this.message === 'first') for (;;) {}
             seen.push(`read ${this.message}`);
         } });
         for (const message of ['first', 'second']) Promise.reject(new Error(message));</script>",
        PageOptions {
            script_budget: Some(Duration::from_millis(100)),
            ..PageOptions::default()
        },
    );
    assert_eq!(seen(&page), "");
    let errors = messages(&page);
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert_eq!(errors[1..], ["first", "second"]);
}

/// Every rejection makes another, and still the page can be asked something.
#[test]
fn a_page_that_rejects_without_end_goes_on() {
    let page = load("");
    string(
        &page,
        "var n = 0; onunhandledrejection = () => { n += 1; Promise.reject(n); };
         Promise.reject(0); 0",
    );
    let started = Instant::now();
    page.settle(Duration::from_millis(100));
    assert!(started.elapsed() < Duration::from_secs(5));
    let before: u32 = string(&page, "n").parse().expect("a number");
    page.settle(Duration::from_millis(100));
    let after: u32 = string(&page, "n").parse().expect("a number");
    assert!(before > 0 && after > before, "{before}, {after}");
}

/// A promise that waits to be told of holds its reason, which holds the heap.
#[test]
fn a_page_can_go_with_rejections_left_to_tell() {
    let before = oxidepage_js::live_runtimes();
    let page = load("<iframe srcdoc=x></iframe>");
    let world = page.create_isolated_world("utility").expect("created");
    let rejects = "Promise.reject({ window, promise: Promise.reject({ window }) }); 0";
    string(&page, rejects);
    string(&page, "frames[0].eval('Promise.reject({ window })'); 0");
    page.evaluate_in(Some(world.context_id), rejects, &EvaluateOptions::default())
        .expect("evaluates");
    drop(page);
    assert_eq!(oxidepage_js::live_runtimes(), before);
    // The same for a document that is left behind, whose last words are its own.
    let page = load("");
    string(&page, "Promise.reject({ window }); 0");
    page.navigate("data:text/html,<p>x", WaitUntil::Load)
        .expect("loads");
    assert_eq!(oxidepage_js::live_runtimes(), before + 1);
    drop(page);
    assert_eq!(oxidepage_js::live_runtimes(), before);
}
