//! Module scripts, and what a `<script>` element is told of how its script was
//! loaded (ADR-0058): one module map per window, modules that script inserts,
//! and `load` and `error` on every kind of external script.
//!
//! What happens is kept, in order, in `log` on the page's window.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxidepage_page::{Page, PageOptions, ResourcePolicy, ScriptErrorKind, WaitUntil};

const BUDGET: Duration = Duration::from_secs(10);

/// `add(kind, src, text)` inserts a script that `log` hears of.
const START: &str = "<!DOCTYPE html><script>
    var log = [];
    onerror = (message) => { log.push('window: ' + message); return true; };
    const watch = (s, name) => {
        s.onload = () => log.push(name + ' load');
        s.onerror = () => log.push(name + ' error');
        return s;
    };
    const add = (type, src, more = {}) => {
        const s = watch(document.createElement('script'), src);
        document.head.append(Object.assign(s, { type, src }, more));
        return s;
    };
    const inline = (text, more = {}) => {
        const s = watch(document.createElement('script'), 'inline');
        document.head.append(Object.assign(s, { type: 'module', text }, more));
        return s;
    };
</script>";

struct Server {
    port: u16,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    asked: Mutex<Vec<String>>,
    /// How many of the `held` files may be sent.
    let_go: Mutex<usize>,
}

type Reply = (&'static str, &'static str, String);

/// The files every test can use. One whose path contains `slow` is sent late,
/// and one whose path contains `held` when the test says so.
fn file(path: &str) -> Reply {
    let js = |body: &str| ("200 OK", "text/javascript", body.to_owned());
    let to = |place: &str| ("302 Found", "text/plain", place.to_owned());
    // The name is in the body, so that `slow/one.js` and `one.js` differ.
    let name = path.trim_start_matches('/');
    match path.rsplit('/').next().unwrap_or_default() {
        "one.js" | "two.js" | "three.js" => js(&format!("top.log.push('{name}')")),
        "value.js" => js("top.log.push('value.js'); export default 'value';"),
        "uses-value.js" => {
            js("import v from './value.js'; top.log.push('uses ' + v); export default v;")
        }
        "where.js" => js("top.log.push(import.meta.url.replace(/.*:\\d+/, ''));"),
        "throws.js" => js("throw new Error('thrown')"),
        "broken.js" => js("top.log.push('broken.js'); )"),
        "uses-broken.js" => js("import './broken.js'"),
        "uses-missing.js" => js("import './missing.js'; top.log.push('uses-missing.js')"),
        "bare.js" => js("import 'http://'; top.log.push('bare.js')"),
        "uses-bare.js" => js("import './bare.js'"),
        "react.js" => js("import React from 'react'; top.log.push('react.js')"),
        "one-way.js" => js("import './other-way.js'; import './broken.js'"),
        "other-way.js" => js("import './one-way.js'; import './bare.js'"),
        "strings.js" => js(
            "const code = (how) => `import('./part.js').then(() => top.log.push('${how}'))`;
             eval(code('eval')); (0, eval)(code('indirect eval')); new Function(code('Function'))();
             setTimeout(code('setTimeout'));
             const b = document.createElement('b');
             b.setAttribute('onclick', code('onclick')); b.click();",
        ),
        "moved.js" => to("/sub/target.js"),
        "target.js" => js("import part from './part.js';
             top.log.push('target ' + part + ' ' + import.meta.url.replace(/.*:\\d+/, ''));
             export default part;"),
        "part.js" => js("export default 'part of the same folder';"),
        "awaits.js" => js(
            "top.log.push('before'); await new Promise((done) => setTimeout(done, 20));
             top.log.push('after');",
        ),
        _ => (
            "404 Not Found",
            "text/javascript",
            "top.log.push('404')".into(),
        ),
    }
}

fn serve() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Shared::default());
    let ours = Arc::clone(&shared);
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(sock) = sock else { return };
            let ours = Arc::clone(&ours);
            std::thread::spawn(move || answer(sock, &ours));
        }
    });
    Server { port, shared }
}

fn answer(mut sock: TcpStream, shared: &Shared) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match sock.read(&mut tmp) {
            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
    shared.asked.lock().unwrap().push(path.clone());
    if path.contains("slow") {
        std::thread::sleep(Duration::from_millis(100));
    }
    while path.contains("held") {
        let mut let_go = shared.let_go.lock().unwrap();
        if *let_go > 0 {
            *let_go -= 1;
            break;
        }
        drop(let_go);
        std::thread::sleep(Duration::from_millis(1));
    }
    let (status, ty, body) = file(&path);
    let (place, body) = match status.starts_with("302") {
        true => (format!("Location: {body}\r\n"), String::new()),
        false => (String::new(), body),
    };
    let _ = write!(
        sock,
        "HTTP/1.1 {status}\r\n{place}Content-Type: {ty}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

impl Server {
    /// A page that has loaded `html` and come to rest.
    fn load(&self, html: &str) -> Page {
        let page = Page::new(PageOptions {
            url: Some(format!("http://127.0.0.1:{}/index.html", self.port)),
            policy: Some(ResourcePolicy::permissive_localhost()),
            ..PageOptions::default()
        })
        .unwrap();
        page.load_html(&format!("{START}{html}")).unwrap();
        page.settle(BUDGET);
        assert!(page.is_idle(), "{html}");
        page
    }

    /// The scripts asked for since the last call.
    fn asked(&self) -> String {
        std::mem::take(&mut *self.shared.asked.lock().unwrap()).join(" ")
    }

    /// Runs `script`, which asks for a `held` file, until the page has asked.
    fn start(&self, page: &Page, script: &str) {
        self.asked();
        string(page, &format!("{{ {script} }}; 0"));
        until(page, script, || self.asked().contains("held"));
    }

    /// Sends the `held` file, and lets the page come to rest.
    fn finish(&self, page: &Page) {
        *self.shared.let_go.lock().unwrap() += 1;
        page.settle(BUDGET);
    }
}

/// Runs the page until `done`.
fn until(page: &Page, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + BUDGET;
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        page.settle(Duration::from_millis(5));
    }
}

fn string(page: &Page, expression: &str) -> String {
    page.eval_to_string(expression)
        .unwrap_or_else(|error| panic!("{expression}\n{error}"))
}

/// What happened since the last call.
fn log(page: &Page) -> String {
    string(page, "log.splice(0).join(' | ')")
}

fn run(page: &Page, script: &str) {
    string(page, &format!("{{ {script} }}; 0"));
    page.settle(BUDGET);
}

fn reported(page: &Page) -> Vec<(ScriptErrorKind, String)> {
    let errors = page.drain_errors();
    errors
        .into_iter()
        .map(|error| (error.kind, error.message))
        .collect()
}

// === One module map per window ===

#[test]
fn a_module_runs_once_however_it_is_asked_for() {
    let server = serve();
    for html in [
        "<script type=module src=/value.js></script><script type=module src=/value.js></script>",
        "<script type=module src=/value.js></script><script type=module>import './value.js'</script>",
        "<script type=module>import './value.js'</script><script type=module src=/value.js></script>",
        "<script type=module src=/value.js></script><script>onload = () => import('/value.js')</script>",
        "<script type=module src=/value.js></script><script>onload = () => add('module', '/value.js')</script>",
        "<script>add('module', '/value.js'); inline(`import '/value.js'`);
                 onload = () => import('/value.js')</script>",
        "<script>add('module', '/value.js'); add('module', '/value.js')</script>",
    ] {
        let page = server.load(html);
        let log = log(&page);
        assert_eq!(
            log.matches("value.js").count(),
            {
                // The elements are told too, by name.
                1 + log.matches("/value.js load").count()
            },
            "{html}: {log}"
        );
        assert_eq!(server.asked(), "/value.js", "{html}");
    }
}

/// Every element hears of it, whoever was first.
#[test]
fn every_element_of_one_module_gets_its_event() {
    let server = serve();
    let page = server.load(
        "<script type=module src=/one.js onload=\"log.push('first')\"></script>
         <script type=module src=/one.js onload=\"log.push('second')\"></script>",
    );
    assert_eq!(log(&page), "one.js | first | second");
    run(
        &page,
        "add('module', '/one.js'); add('module', '/two.js'); add('module', '/two.js')",
    );
    let log = log(&page);
    assert_eq!(log.matches("/one.js load").count(), 1, "{log}");
    assert_eq!(log.matches("/two.js load").count(), 2, "{log}");
    assert_eq!(server.asked(), "/one.js /two.js");
}

/// They have no address of their own, though the engine calls them by one.
#[test]
fn inline_modules_are_no_part_of_the_map() {
    let server = serve();
    let page = server.load(
        "<script type=module>log.push('a')</script><script type=module>log.push('b')</script>
         <script type=module>log.push('a')</script>",
    );
    assert_eq!(log(&page), "a | b | a");
    run(&page, "inline(`log.push('c')`); inline(`log.push('c')`)");
    assert_eq!(log(&page), "c | c");
}

#[test]
fn a_frame_has_modules_of_its_own() {
    let server = serve();
    let page = server.load(
        "<script type=module src=/value.js></script>
         <iframe srcdoc=\"<script type=module src=/value.js></script>\"></iframe>",
    );
    assert_eq!(log(&page), "value.js | value.js");
    page.navigate(
        &format!("http://127.0.0.1:{}/missing", server.port),
        WaitUntil::Load,
    )
    .unwrap();
    server.asked();
    // The next document starts with none.
    let page = server.load("<script type=module src=/value.js></script>");
    assert_eq!(log(&page), "value.js");
    assert_eq!(server.asked(), "/value.js");
}

/// The map goes by the address that was asked for. What the module itself goes
/// by, for its imports and for `import.meta.url`, is where it was found.
#[test]
fn a_redirected_module_is_one_module_and_knows_where_it_is() {
    let server = serve();
    let once = "target part of the same folder /sub/target.js";
    for html in [
        "<script type=module src=/moved.js></script><script type=module src=/moved.js></script>",
        "<script type=module>import '/moved.js'</script><script type=module src=/moved.js></script>",
        "<script>onload = () => import('/moved.js').then((m) => log.push(m.default))</script>",
        "<script>add('module', '/moved.js'); onload = () => import('/moved.js')</script>",
    ] {
        let page = server.load(html);
        let log = log(&page);
        assert!(log.starts_with(once), "{html}: {log}");
        assert_eq!(log.matches(once).count(), 1, "{html}: {log}");
        assert_eq!(
            server.asked(),
            "/moved.js /sub/target.js /sub/part.js",
            "{html}"
        );
    }
}

// === Modules that script inserts ===

#[test]
fn a_module_that_script_inserts_runs_and_is_told_so() {
    let server = serve();
    let page = server.load("");
    run(
        &page,
        "add('module', '/uses-value.js'); log.push('inserted'); setTimeout(() => log.push('timer'))",
    );
    let log = log(&page);
    assert!(log.starts_with("inserted | "), "{log}");
    assert!(
        log.contains("value.js | uses value | /uses-value.js load"),
        "{log}"
    );
    assert_eq!(string(&page, "String(document.currentScript)"), "null");
    assert_eq!(reported(&page), []);
}

/// An inline one is told nothing, and runs after the script that inserted it.
#[test]
fn an_inline_module_that_script_inserts_runs_later() {
    let server = serve();
    let page = server.load("<base href=/sub/>");
    run(
        &page,
        "inline(`import part from './part.js'; log.push(part, import.meta.url.replace(/.*:\\\\d+/, ''),
                         document.currentScript === null)`);
         log.push('inserted'); Promise.resolve().then(() => log.push('microtask'))",
    );
    assert_eq!(
        log(&page),
        "inserted | microtask | part of the same folder | /sub/ | true"
    );
}

/// The page goes on while the module itself is on its way.
#[test]
fn a_module_on_its_way_holds_up_nothing() {
    let server = serve();
    let page = server.load("");
    server.start(
        &page,
        "add('module', '/held/one.js'); setTimeout(() => log.push('timer'))",
    );
    until(&page, "the timer", || string(&page, "log.length") == "1");
    server.finish(&page);
    assert_eq!(log(&page), "timer | held/one.js | /held/one.js load");
}

/// `async = false` keeps the order of insertion, whatever arrives first and
/// whichever kind it is.
#[test]
fn scripts_inserted_in_order_run_in_order() {
    let server = serve();
    let page = server.load("");
    run(
        &page,
        "add('module', '/slow/one.js', { async: false }); add('', '/two.js', { async: false });
         inline(`log.push('inline')`, { async: false });
         add('module', '/slow/three.js', { async: false });",
    );
    assert_eq!(
        log(&page),
        "slow/one.js | /slow/one.js load | two.js | /two.js load | inline | \
         slow/three.js | /slow/three.js load"
    );
    // Without it each runs when it is there.
    run(
        &page,
        "add('module', '/slow/two.js'); inline(`log.push('inline')`)",
    );
    assert_eq!(log(&page), "inline | slow/two.js | /slow/two.js load");
}

/// A `load` handler can count on what the page inserted before.
#[test]
fn load_waits_for_an_inserted_module() {
    let server = serve();
    for (script, expected) in [
        (
            "add('module', '/slow/one.js')",
            "slow/one.js | /slow/one.js load | page load",
        ),
        ("inline(`log.push('inline')`)", "inline | page load"),
        ("inline(`import '/slow/one.js'`)", "slow/one.js | page load"),
    ] {
        let page = server.load(&format!(
            "<script>addEventListener('load', () => log.push('page load')); {script}</script>"
        ));
        assert_eq!(log(&page), expected, "{script}");
    }
    let page = server.load(
        "<iframe onload=\"log.push('frame load')\" srcdoc=\"<script>
             const s = document.createElement('script');
             document.head.append(Object.assign(s, { type: 'module', src: '/slow/one.js' }));
             const i = document.createElement('script');
             document.head.append(Object.assign(i, { type: 'module', text: 'top.log.push(1)' }));
         </script>\"></iframe>",
    );
    assert_eq!(log(&page), "1 | slow/one.js | frame load");
}

/// An empty element is not a script yet, and becomes one with its text.
#[test]
fn an_element_without_text_waits_for_it() {
    let server = serve();
    let page = server.load("");
    for ty in ["module", ""] {
        run(
            &page,
            &format!(
                "window.s = document.createElement('script'); s.type = '{ty}'; document.head.append(s)"
            ),
        );
        assert_eq!(log(&page), "");
        run(&page, "s.text = `log.push('filled')`");
        assert_eq!(log(&page), "filled", "{ty}");
        run(&page, "s.text = `log.push('again')`");
        assert_eq!(log(&page), "", "{ty}");
    }
}

/// Loaders take the element out again in the next statement, and keep no hold
/// of it. It is a script all the same, and is told of its loading.
#[test]
fn an_element_taken_out_again_is_still_a_script() {
    let server = serve();
    for ty in ["module", ""] {
        for at_once in [true, false] {
            let page = server.load("");
            let add = format!("add('{ty}', '/held/one.js')");
            if at_once {
                server.start(&page, &format!("{add}.remove()"));
            } else {
                server.start(&page, &add);
                string(&page, "document.head.lastChild.remove(); 0");
            }
            let what = format!("[{ty}] at once: {at_once}");
            assert_eq!(string(&page, "document.scripts.length"), "1", "{what}");
            page.collect_garbage();
            server.finish(&page);
            assert_eq!(log(&page), "held/one.js | /held/one.js load", "{what}");
        }
        let page = server.load("");
        run(
            &page,
            &format!("inline(`log.push('inline')`, {{ type: '{ty}' }}).remove()"),
        );
        assert_eq!(log(&page), "inline", "{ty}");
    }
    // Nothing holds them any longer.
    let page = server.load("");
    let nodes = |page: &Page| page.dom().node_count();
    page.collect_garbage();
    let before = nodes(&page);
    run(
        &page,
        "for (let i = 0; i < 20; i++) {
             add('module', '/one.js').remove(); add('', '/one.js').remove();
             inline('1').remove();
         }",
    );
    page.collect_garbage();
    assert_eq!(nodes(&page), before);
}

// === What the element is told ===

/// Every way an external script of the markup can run.
#[test]
fn a_script_of_the_markup_is_told_how_it_loaded() {
    let server = serve();
    for kind in ["", "defer", "async", "type=module"] {
        for (src, expected) in [
            ("/one.js", "one.js | load"),
            ("/missing.js", "error"),
            ("", "error"),
        ] {
            let tag = format!(
                "<script {kind} src='{src}' onload=\"top.log.push('load')\"
                         onerror=\"top.log.push('error')\"></script>"
            );
            let page = server.load(&tag);
            assert_eq!(log(&page), expected, "{tag}");
            let told = reported(&page);
            if src == "/one.js" {
                assert_eq!(told, [], "{tag}");
            } else {
                // The embedder hears why, once.
                assert!(
                    matches!(&told[..], [(ScriptErrorKind::Resource, _)]),
                    "{tag}: {told:?}"
                );
            }

            let framed = tag.replace('"', "&quot;");
            let page = server.load(&format!("<iframe srcdoc=\"{framed}\"></iframe>"));
            assert_eq!(log(&page), expected, "in a frame: {tag}");
        }
    }
}

/// What did not load is the element's to know. What loaded and does not work is
/// an exception like any other script's.
#[test]
fn a_module_that_fails_says_how() {
    let server = serve();
    let page = server.load("");
    server.asked();
    for (src, expected) in [
        ("/missing.js", "/missing.js error"),
        ("/uses-missing.js", "/uses-missing.js error"),
        (
            "/throws.js",
            "window: Uncaught Error: thrown | /throws.js load",
        ),
        (
            "/broken.js",
            "window: Uncaught SyntaxError: unexpected token in expression: ')' | /broken.js load",
        ),
        (
            "/uses-broken.js",
            "window: Uncaught SyntaxError: unexpected token in expression: ')' | /uses-broken.js load",
        ),
    ] {
        // As script inserts it, and as an import of an inline one.
        run(&page, &format!("add('module', '{src}')"));
        assert_eq!(log(&page), expected, "{src}");
        run(&page, &format!("inline(`import '{src}'; log.push('ran')`)"));
        let expected = match expected.split_once(" | ") {
            Some((thrown, _)) => thrown.to_owned(),
            None => "inline error".to_owned(),
        };
        assert_eq!(log(&page), expected, "import of {src}");
        // Only what the page does not hear of is the embedder's, and once: what
        // has not loaded is not asked for again.
        let told = reported(&page);
        let asks = usize::from(src == "/missing.js");
        assert_eq!(told.len(), asks, "{src}: {told:?}");
        assert!(
            told.iter()
                .all(|(kind, why)| *kind == ScriptErrorKind::Resource && why.contains("404")),
            "{told:?}"
        );
    }
    // An address that is none is found out before anything is asked for. A
    // bare name is none, and no file next to the module.
    for name in ["/bare.js", "/react.js"] {
        server.asked();
        run(&page, &format!("add('module', '{name}')"));
        let log = log(&page);
        assert!(
            log.starts_with("window: Uncaught TypeError: ")
                && log.ends_with(&format!(" | {name} load")),
            "{log}"
        );
        assert_eq!(server.asked(), name);
    }
    run(
        &page,
        "import('react').catch((e) => log.push(e.name, /`react`/.test(e.message)))",
    );
    assert_eq!(log(&page), "TypeError | true");
    assert_eq!(server.asked(), "");
}

/// A module that cannot work is found out once, and all who want it are told
/// of the same exception. Which it is depends on where they start.
#[test]
fn what_is_wrong_with_a_module_is_remembered() {
    let server = serve();
    let page = server.load(
        "<script>var seen = [];
             addEventListener('error', (e) => {
                 if (!seen.includes(e.error)) seen.push(e.error);
                 log.push(e.error.name + seen.indexOf(e.error));
             });
         </script>",
    );
    server.asked();
    for (src, expected, asked) in [
        ("/broken.js", "SyntaxError0", "/broken.js"),
        ("/broken.js", "SyntaxError0", ""),
        ("/uses-broken.js", "SyntaxError0", "/uses-broken.js"),
        ("/uses-broken.js", "SyntaxError0", ""),
        ("/uses-bare.js", "TypeError1", "/uses-bare.js /bare.js"),
        ("/bare.js", "TypeError1", ""),
        ("/one-way.js", "TypeError1", "/one-way.js /other-way.js"),
        ("/other-way.js", "SyntaxError0", ""),
    ] {
        run(&page, &format!("add('module', '{src}')"));
        // Without the line of the listener that every page here has.
        let log = log(&page);
        let log: Vec<_> = log
            .split(" | ")
            .filter(|s| !s.starts_with("window"))
            .collect();
        assert_eq!(log, [expected, &format!("{src} load")], "{src}");
        assert_eq!(server.asked(), asked, "{src}");
    }
    run(
        &page,
        "import('/uses-broken.js').catch((e) => log.push(e === seen[0]))",
    );
    assert_eq!(log(&page), "true");
}

/// `import()` in code that is made of a string goes by the script that has made
/// it. That of an attribute belongs to the document.
#[test]
fn import_in_a_string_is_relative_to_the_script_it_is_in() {
    let server = serve();
    let expected = "eval | indirect eval | Function | setTimeout | onclick";
    for (tag, asked) in [
        (
            "<script src=/sub/strings.js></script>",
            "/sub/part.js /base/part.js",
        ),
        (
            "<script type=module src=/sub/strings.js></script>",
            "/sub/part.js /base/part.js",
        ),
        (
            "<script>add('', '/sub/strings.js')</script>",
            "/sub/part.js /base/part.js",
        ),
    ] {
        server.asked();
        let page = server.load(&format!("<base href=/base/>{tag}"));
        let log = log(&page);
        let mut done: Vec<_> = log.split(" | ").filter(|s| !s.contains("load")).collect();
        done.sort_by_key(|how| expected.find(how));
        assert_eq!(done.join(" | "), expected, "{tag}: {log}");
        assert_eq!(server.asked(), format!("/sub/strings.js {asked}"), "{tag}");
    }

    // An inline one goes by the base URL, whether it asks itself or not.
    let page = server.load("<base href=/base/>");
    server.asked();
    run(
        &page,
        "inline(`import('./one.js'); eval(\"import('./two.js')\"); setTimeout(\"import('./three.js')\")`)",
    );
    assert_eq!(server.asked(), "/base/one.js /base/two.js /base/three.js");
}

/// An inline module keeps the base URL that it was found with.
#[test]
fn a_later_base_url_is_not_for_the_modules_before_it() {
    let server = serve();
    let module = "<script type=module>import './one.js'; import('./two.js')</script>";
    let change = "<script>document.querySelector('base').href = '/later/'</script>";
    for (html, asked) in [
        (
            format!("<base href=/base/>{module}"),
            "/base/one.js /base/two.js",
        ),
        (format!("{module}<base href=/later/>"), "/one.js /two.js"),
        (
            format!("<base href=/base/>{module}{change}"),
            "/base/one.js /base/two.js",
        ),
    ] {
        server.asked();
        server.load(&html);
        assert_eq!(server.asked(), asked, "{html}");
    }
}

/// The element is told when the module has started, not when it is done.
#[test]
fn load_does_not_wait_for_a_top_level_await() {
    let server = serve();
    let page = server.load("<script>add('module', '/awaits.js')</script>");
    assert_eq!(log(&page), "before | /awaits.js load | after");
}

// === Where no module may run ===

#[test]
fn a_module_put_where_no_script_runs_does_not() {
    let server = serve();
    let page = server.load(
        "<iframe id=f sandbox=allow-same-origin srcdoc=\"<p>\"></iframe>
         <iframe id=g srcdoc=\"<p>\"></iframe>",
    );
    server.asked();
    let into = |document: &str| {
        run(
            &page,
            &format!(
                "for (const what of [{{ src: '/one.js' }}, {{ text: `top.log.push('ran')` }}]) {{
                     const doc = {document};
                     const s = watch(doc.createElement('script'), 'element');
                     (doc.head ?? doc).append(Object.assign(s, {{ type: 'module' }}, what));
                 }}"
            ),
        );
        (log(&page), server.asked())
    };
    let nothing = (String::new(), String::new());
    assert_eq!(into("f.contentDocument"), nothing);
    assert_eq!(
        into("document.implementation.createHTMLDocument()"),
        nothing
    );
    // Where script does run, it runs in that window.
    let (log, asked) = into("g.contentDocument");
    assert!(log.contains("ran") && log.contains("one.js | element load"));
    assert_eq!(asked, "/one.js");
}

/// Neither the next document nor the page hears of what was on its way.
#[test]
fn a_module_whose_document_has_gone_never_runs() {
    let server = serve();
    let page = server.load("<iframe id=f srcdoc=\"<p>\"></iframe>");
    let start = "const s = f.contentDocument.createElement('script');
                 f.contentDocument.head.append(
                     watch(Object.assign(s, { type: 'module', src: '/held/one.js' }), 'gone'));
                 const i = f.contentDocument.createElement('script');
                 f.contentDocument.head.append(
                     Object.assign(i, { type: 'module', text: `top.log.push('inline')` }));";
    for end in ["f.srcdoc = '<b>next</b>'", "f.remove()"] {
        server.start(&page, start);
        assert_eq!(log(&page), "inline", "{end}");
        string(&page, &format!("{end}; 0"));
        server.finish(&page);
        assert_eq!(log(&page), "", "{end}");
        assert!(page.is_idle());
    }
    // In the task that inserts it, too. Then nothing is asked for.
    let page = server.load("<iframe id=f srcdoc=\"<p>\"></iframe>");
    server.asked();
    run(&page, &format!("{start} f.remove()"));
    assert_eq!((log(&page), server.asked()), Default::default());

    // An element that has moved to another document in the meantime.
    let page = server.load("<iframe id=f srcdoc=\"<p>\"></iframe>");
    server.start(&page, "add('module', '/held/one.js')");
    string(
        &page,
        "f.contentDocument.body.append(document.head.lastChild); 0",
    );
    server.finish(&page);
    assert_eq!(log(&page), "");

    server.start(&page, "add('module', '/held/two.js')");
    page.load_html(&format!("{START}<p>next</p>")).unwrap();
    server.finish(&page);
    assert_eq!(log(&page), "");
    assert!(page.is_idle());
}
