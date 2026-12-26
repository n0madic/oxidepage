//! Scripts that the parser goes on past are loaded side by side, with all that
//! their modules import, and run in their order (ADR-0060).
//!
//! That they are under way together is not measured but arranged: the server
//! keeps an answer back until the test has seen the other requests. What happens
//! is kept, in order, in `log` on the page's window.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use oxidepage_js::RealmOptions;
use oxidepage_page::{Page, PageJob, PageOptions, ResourcePolicy};

const BUDGET: Duration = Duration::from_secs(10);

/// `say` puts something in the log, and `call` lets the server know that the
/// page is not standing still.
const START: &str = "<!DOCTYPE html><script>
    if (top === window) var log = [];
    const say = (what) => top.log.push(what);
    const call = (name) => { fetch('/called/' + name); };
    const watch = (s, name) => {
        s.onload = () => say(name + ' load');
        s.onerror = () => say(name + ' error');
        return s;
    };
    document.addEventListener('DOMContentLoaded',
        () => say(top === window ? 'end' : 'end of the frame'));
</script>";

struct Server {
    port: u16,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// The path and the head of each request.
    asked: Vec<(String, String)>,
    /// The `held` files that may be sent.
    let_go: HashSet<String>,
}

impl Shared {
    /// Waits until all of `paths` have been asked for. `false` if they are not.
    fn await_asked(&self, paths: &[&str]) -> bool {
        self.await_state(|state| {
            let asked = |path: &&str| state.asked.iter().any(|(asked, _)| asked == path);
            paths.iter().all(asked)
        })
    }

    fn await_state(&self, enough: impl Fn(&State) -> bool) -> bool {
        let end = Instant::now() + BUDGET;
        let mut state = self.state.lock().unwrap();
        while !enough(&state) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
        true
    }

    /// Lets the server send a `held` file.
    fn let_go(&self, path: &str) {
        self.state.lock().unwrap().let_go.insert(path.to_owned());
        self.changed.notify_all();
    }

    fn asked(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        state.asked.iter().map(|(path, _)| path.clone()).collect()
    }

    /// The value of a header of the request for `path`.
    fn header(&self, path: &str, name: &str) -> Option<String> {
        let state = self.state.lock().unwrap();
        let (_, head) = state.asked.iter().find(|(asked, _)| asked == path)?;
        head.lines().find_map(|line| {
            let (key, value) = line.split_once(": ")?;
            key.eq_ignore_ascii_case(name).then(|| value.to_owned())
        })
    }
}

/// The type and the text of a file. One in a folder `held` is sent when the test
/// says so. Every script says its name, without the folder.
fn file(path: &str) -> Option<(&'static str, String)> {
    let js = |body: String| Some(("text/javascript", body));
    if let Some(number) = path.strip_prefix("/chain/") {
        let next: u32 = number.trim_end_matches(".js").parse::<u32>().unwrap() + 1;
        return js(format!("import './{next}.js';"));
    }
    let name = path.rsplit('/').next().unwrap_or_default();
    let name = name.split('.').next().unwrap_or_default();
    let says = format!("say('{name}');");
    match name {
        "missing" => None,
        // `root` needs the others, two of them more than once.
        "root" => js(format!(
            "import './x.js'; import './y.js'; /[/'\"]/.test(''); {says}"
        )),
        "x" => js(format!("export * from './z.js'; import './y.js'; {says}")),
        "y" => js(format!("import {{}} from './z.js'; {says}")),
        "calls" => js(format!("{says} call('{name}');")),
        "plain" => Some(("text/plain", says)),
        "uses-plain" => js(format!("import './plain.js'; {says}")),
        "adds-sheet" => js("const l = document.createElement('link');
             l.rel = 'stylesheet'; l.href = '/held/red.css'; document.head.append(l);"
            .to_owned()),
        "red" => Some(("text/css", "p { color: rgb(255, 0, 0) }".to_owned())),
        "color" => js("say(getComputedStyle(document.querySelector('p')).color);".to_owned()),
        _ => js(says),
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
    let origin = head
        .lines()
        .find_map(|line| line.strip_prefix("origin: "))
        .unwrap_or("*")
        .to_owned();
    let is_held = path.contains("/held/");
    shared
        .state
        .lock()
        .unwrap()
        .asked
        .push((path.clone(), head));
    shared.changed.notify_all();
    if is_held {
        shared.await_state(|state| state.let_go.contains(&path));
    }
    let (status, (ty, body)) = match file(&path) {
        Some(file) => ("200 OK", file),
        None => ("404 Not Found", ("text/javascript", String::new())),
    };
    let _ = write!(
        sock,
        "HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nContent-Length: {}\r\n\
         Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Credentials: true\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

impl Server {
    fn page_with(&self, policy: ResourcePolicy) -> Page {
        Page::new(PageOptions {
            url: Some(format!("http://127.0.0.1:{}/index.html", self.port)),
            policy: Some(policy),
            ..PageOptions::default()
        })
        .unwrap()
    }

    /// A page that has loaded `html` and come to rest.
    fn load(&self, html: &str) -> Page {
        let page = self.page_with(ResourcePolicy::permissive_localhost());
        page.load_html(&format!("{START}{html}")).unwrap();
        page.settle(BUDGET);
        assert!(page.is_idle(), "{html}");
        page
    }

    /// Does what the test has to do while the page loads.
    fn meanwhile(&self, act: impl FnOnce(&Shared) -> bool + Send + 'static) -> JoinHandle<bool> {
        let shared = Arc::clone(&self.shared);
        std::thread::spawn(move || act(&shared))
    }
}

fn string(page: &Page, script: &str) -> String {
    page.eval_to_string(script)
        .unwrap_or_else(|error| panic!("{script}: {error}"))
}

/// Takes what is in the log.
fn log(page: &Page) -> String {
    string(page, "log.splice(0).join(' | ')")
}

/// `html` in the document of a frame, which has `START` of its own.
fn in_a_frame(html: &str) -> String {
    let html = format!("{START}{html}")
        .replace('&', "&amp;")
        .replace('"', "&quot;");
    format!("<iframe srcdoc=\"{html}\"></iframe>")
}

/// Runs the page until `enough`.
fn until(page: &Page, enough: impl Fn() -> bool) {
    let end = Instant::now() + BUDGET;
    while !enough() {
        assert!(Instant::now() < end, "never happened");
        page.settle(Duration::from_millis(5));
    }
}

const TOGETHER: [&str; 4] = ["/held/a.js", "/held/b.js", "/held/c.js", "/held/d.js"];

#[test]
fn scripts_for_after_the_parse_come_together_and_run_in_order() {
    let html = "<script defer src=/held/a.js></script>
        <script type=module src=/held/b.js></script>
        <script type=module>import '/held/c.js'; say('inline');</script>
        <script defer src=/held/d.js></script>
        <script>say('parsed');</script>";
    let expected = "parsed | a | b | c | inline | d | end";
    for (html, expected) in [
        (html.to_owned(), expected.to_owned()),
        // The page's own document does not wait for them, and ends first.
        (in_a_frame(html), format!("{expected} of the frame")),
    ] {
        let server = serve();
        // The last one first.
        let came_together = server.meanwhile(|server| {
            let came = server.await_asked(&TOGETHER);
            for path in TOGETHER.iter().rev() {
                server.let_go(path);
                std::thread::sleep(Duration::from_millis(10));
            }
            came
        });
        let page = server.load(&html);
        assert!(came_together.join().unwrap(), "{html}");
        let log = log(&page).replace("parsed | end | ", "parsed | ");
        assert_eq!(log, expected, "{html}");
        assert_eq!(server.shared.asked().len(), TOGETHER.len());
    }
}

/// The page goes on while the module, or anything it imports, is on its way, and
/// asks for each once.
#[test]
fn what_a_module_imports_holds_up_nothing() {
    let calls = "<script async src=/held/calls.js></script>";
    let deferred = format!("{calls}<script type=module src=/held/root.js></script>");
    let inserted = format!(
        "{calls}<script>const s = document.createElement('script');
             document.head.append(Object.assign(s, {{ type: 'module', src: '/held/root.js' }}));
         </script>"
    );
    let expected = "calls | z | y | x | root";
    for html in [in_a_frame(&deferred), deferred, inserted] {
        let server = serve();
        let went_on = server.meanwhile(|server| {
            let mut went_on = server.await_asked(&["/held/root.js"]);
            server.let_go("/held/root.js");
            // Both of its imports before either is there.
            went_on &= server.await_asked(&["/held/x.js", "/held/y.js"]);
            server.let_go("/held/x.js");
            went_on &= server.await_asked(&["/held/z.js"]);
            server.let_go("/held/calls.js");
            went_on &= server.await_asked(&["/called/calls"]);
            server.let_go("/held/y.js");
            server.let_go("/held/z.js");
            went_on
        });
        let page = server.load(&html);
        assert!(went_on.join().unwrap(), "{html}");
        let log = log(&page);
        let log: Vec<_> = log
            .split(" | ")
            .filter(|said| !said.starts_with("end"))
            .collect();
        assert_eq!(log.join(" | "), expected, "{html}");
        let mut asked = server.shared.asked();
        asked.sort();
        assert_eq!(
            asked.join(" "),
            "/called/calls /held/calls.js /held/root.js /held/x.js /held/y.js /held/z.js",
            "{html}"
        );
    }
}

#[test]
fn async_scripts_do_not_wait_for_those_before_them() {
    let html = "<script defer src=/held/late.js></script>
        <script async src=/one.js></script>
        <script type=module async src=/calls.js></script>
        <script type=module async>say('inline');</script>";
    for html in [html.to_owned(), in_a_frame(html)] {
        let server = serve();
        let went_on = server.meanwhile(|server| {
            let went_on = server.await_asked(&["/called/calls"]);
            server.let_go("/held/late.js");
            went_on
        });
        let page = server.load(&html);
        assert!(went_on.join().unwrap(), "{html}");
        let log = log(&page);
        let place = |name: &str| log.split(" | ").position(|said| said == name);
        for early in ["calls", "inline"] {
            assert!(place(early).unwrap() < place("late").unwrap(), "{log}");
        }
        assert!(place("one").is_some(), "{log}");
    }
}

/// What is said, all but the first in alphabetical order, when `import` asks for
/// `/held/a.js` while that is on its way for an element with this `integrity`.
fn import_while_on_its_way(import: &str, integrity: &str) -> Vec<String> {
    let server = serve();
    let page = server.load("");
    log(&page);
    string(
        &page,
        &format!(
            "const s = watch(document.createElement('script'), 'element');
             const more = {{ type: 'module', src: '/held/a.js', integrity: '{integrity}' }};
             document.head.append(Object.assign(s, more)); 0"
        ),
    );
    let was_asked_twice = server.meanwhile(|server| {
        let twice = server.await_state(|state| {
            let asked = state.asked.iter().filter(|(path, _)| path == "/held/a.js");
            asked.count() == 2
        });
        server.let_go("/held/a.js");
        twice
    });
    until(&page, || !server.shared.asked().is_empty());
    string(
        &page,
        &format!("{import}.then(() => say('imported'), () => say('refused')); 0"),
    );
    page.settle(BUDGET);
    assert!(was_asked_twice.join().unwrap());
    assert!(page.is_idle());
    let mut log: Vec<_> = log(&page).split(" | ").map(str::to_owned).collect();
    log[1..].sort_unstable();
    log
}

/// `import()` does not wait for a module that is on its way for an element. It is
/// one module all the same, and held to what the element says of it.
#[test]
fn a_module_wanted_by_an_element_and_by_import_runs_once() {
    const OF_A: &str = "sha256-WcM5d8iPWXovr380576X9Dc2AxnwB9rtW+zqAtD/3d8=";
    let by_another = "import(URL.createObjectURL(new Blob(
        [`import '${location.origin}/held/a.js'`], { type: 'text/javascript' })))";
    for import in ["import('/held/a.js')", by_another] {
        for integrity in ["", OF_A] {
            assert_eq!(
                import_while_on_its_way(import, integrity),
                ["a", "element load", "imported"],
                "{import} {integrity}"
            );
        }
        assert_eq!(
            import_while_on_its_way(import, "sha256-YWJj"),
            ["refused", "element error"],
            "{import}"
        );
    }
}

/// Those that are inserted with `async` set false wait for each other in their
/// document, and for nobody else's.
#[test]
fn inserted_scripts_keep_the_order_of_their_document() {
    let server = serve();
    let page = server.load("<iframe id=f srcdoc=\"<p>\"></iframe>");
    log(&page);
    string(
        &page,
        "const add = (doc, src, type = '') => {
             const s = watch(doc.createElement('script'), src);
             doc.head.append(Object.assign(s, { src, type, async: false }));
         };
         f.contentWindow.say = say; f.contentWindow.call = call;
         add(document, '/held/a.js');
         add(document, '/missing.js', 'module');
         add(document, '/root.js', 'module');
         add(document, '/b.js');
         add(f.contentDocument, '/calls.js'); 0",
    );
    until(&page, || {
        server.shared.asked().contains(&"/called/calls".to_owned())
    });
    assert_eq!(log(&page), "calls | /calls.js load");
    server.shared.let_go("/held/a.js");
    page.settle(BUDGET);
    assert_eq!(
        log(&page),
        "a | /held/a.js load | /missing.js error | \
         z | y | x | root | /root.js load | b | /b.js load"
    );
}

/// A server must say that a module is one. A classic script has never needed it.
#[test]
fn a_module_has_to_have_the_type_of_a_script() {
    let server = serve();
    let page = server.load(
        "<script>const tag = (kind, src) => document.write(
             `<script ${kind} src=${src} onload='say(\"load\")' onerror='say(\"error\")'></` + 'script>');
             tag('defer', '/plain.js');
             tag('type=module', '/plain.js?module');
             tag('type=module', '/uses-plain.js');
         </script>",
    );
    assert_eq!(log(&page), "plain | load | error | error | end");
    let told: Vec<_> = page.drain_errors().into_iter().map(|e| e.message).collect();
    assert!(
        told.len() == 2 && told.iter().all(|why| why.contains("text/plain")),
        "{told:?}"
    );
}

/// `crossorigin` says whether another origin is sent the cookies, for the module
/// and for what it imports.
#[test]
fn crossorigin_is_for_all_of_a_module() {
    for (attribute, with_cookies) in [
        ("", false),
        ("crossorigin", false),
        ("crossorigin=use-credentials", true),
    ] {
        let (server, other) = (serve(), serve());
        let page = server.load(&format!(
            "<script>document.cookie = 'who=me';</script>
             <script type=module src=/root.js {attribute}></script>
             <script type=module src=http://127.0.0.1:{}/root.js {attribute}></script>",
            other.port
        ));
        assert_eq!(log(&page), "z | y | x | root | z | y | x | root | end");
        for path in ["/root.js", "/x.js", "/z.js"] {
            let cookie = |server: &Server| server.shared.header(path, "cookie");
            assert_eq!(cookie(&server).as_deref(), Some("who=me"), "{path}");
            assert_eq!(cookie(&other).is_some(), with_cookies, "{attribute} {path}");
        }
    }
}

/// What a deferred script waits for includes a style sheet that came up while it
/// was on its way.
#[test]
fn a_deferred_script_sees_the_sheets_added_before_it_runs() {
    let html = "<p>text</p><script async src=/adds-sheet.js></script>
        <script defer src=/held/color.js></script>";
    for html in [html.to_owned(), in_a_frame(html)] {
        let server = serve();
        let was_added = server.meanwhile(|server| {
            let was_added = server.await_asked(&["/held/red.css", "/held/color.js"]);
            server.let_go("/held/color.js");
            std::thread::sleep(Duration::from_millis(50));
            server.let_go("/held/red.css");
            was_added
        });
        let page = server.load(&html);
        assert!(was_added.join().unwrap());
        assert!(log(&page).contains("rgb(255, 0, 0)"), "{html}");
    }
}

/// Only the limit on a page's requests ends such a chain.
#[test]
fn an_endless_chain_of_imports_ends() {
    let server = serve();
    let page = server.page_with(ResourcePolicy {
        max_requests: 20,
        ..ResourcePolicy::permissive_localhost()
    });
    page.load_html(&format!(
        "{START}<script type=module src=/chain/1.js onerror=\"say('error')\"></script>
         <script defer src=/a.js onerror=\"say('a error')\"></script>"
    ))
    .unwrap();
    page.settle(BUDGET);
    assert!(page.is_idle());
    let log = log(&page);
    assert!(
        log.starts_with("error | ") && log.ends_with(" | end"),
        "{log}"
    );
    assert_eq!(server.shared.asked().len(), 20);
}

#[test]
fn the_scripts_of_a_frame_go_with_its_document() {
    let scripts = "<script>say('here')</script><script defer src=/held/a.js></script>
        <script async src=/held/b.js></script><script type=module src=/root.js></script>
        <script type=module>import '/held/c.js'; say('inline');</script>";
    for end in ["f.remove()", "f.srcdoc = '<b>next</b>'"] {
        let server = serve();
        let page = server.load("<p>");
        log(&page);
        let start = format!(
            "document.body.insertAdjacentHTML('beforeend', {}); {{ const f = document.querySelector('iframe'); f.id = 'f'; }} 0",
            js_literal(&in_a_frame(scripts))
        );
        string(&page, &start);
        until(&page, || {
            let asked = server.shared.asked();
            ["/held/a.js", "/held/b.js", "/held/c.js", "/z.js"]
                .iter()
                .all(|path| asked.contains(&(*path).to_owned()))
        });
        page.settle(Duration::from_millis(50));
        assert_eq!(log(&page), "here", "{end}");
        assert!(!page.is_idle());
        string(&page, &format!("{end}; 0"));
        // Nothing is left to wait for, although nothing has been sent.
        page.settle(BUDGET);
        assert!(page.is_idle(), "{end}");
        for path in TOGETHER {
            server.shared.let_go(path);
        }
        page.settle(Duration::from_millis(50));
        assert_eq!(log(&page), "", "{end}");
    }
}

/// The window is there until the page gets to it, but it is over.
#[test]
fn no_script_runs_in_a_frame_that_a_script_has_taken_out() {
    let server = serve();
    let first = "say('first'); frameElement.remove()";
    let second = "console.log('second')";
    for (what, attributes) in [
        ("classic", ""),
        ("deferred", "defer"),
        ("async", "async"),
        ("module", "type=module"),
    ] {
        let script = |text: &str| match what {
            "module" | "classic" => format!("<script {attributes}>{text}</script>"),
            _ => format!("<script {attributes} src=\"data:text/javascript,{text}\"></script>"),
        };
        let page = server.load(&in_a_frame(&(script(first) + &script(second))));
        let log = log(&page);
        let ran = log.split(" | ").filter(|said| !said.starts_with("end"));
        assert_eq!(ran.collect::<Vec<_>>(), ["first"], "{what}");
        let said = page.drain_console();
        assert!(said.is_empty(), "{what}: {said:?}");
    }
}

/// So is that of a frame inside of one that has been taken out.
#[test]
fn no_script_runs_in_a_frame_whose_parent_is_taken_out() {
    let server = serve();
    for attributes in ["", "defer", "async", "type=module"] {
        let script = |text: &str| match attributes {
            "" | "type=module" => format!("<script {attributes}>{text}</script>"),
            _ => format!("<script {attributes} src=\"data:text/javascript,{text}\"></script>"),
        };
        let inner =
            script("say('first'); parent.frameElement.remove()") + &script("console.log('second')");
        let page = server.load(&in_a_frame(&in_a_frame(&inner)));
        let log = log(&page);
        let ran = log.split(" | ").filter(|said| !said.starts_with("end"));
        assert_eq!(ran.collect::<Vec<_>>(), ["first"], "{attributes}");
        let said = page.drain_console();
        assert!(said.is_empty(), "{attributes}: {said:?}");
    }
}

/// The scripts that do not run any more keep nothing of the frame.
#[test]
fn the_scripts_of_a_frame_that_was_taken_out_are_let_go() {
    let server = serve();
    for attributes in ["defer", "async", "type=module"] {
        let script = |text: &str| {
            format!("<script {attributes} src=\"data:text/javascript,{text}\"></script>")
        };
        let html = in_a_frame(
            &(script("frameElement.remove()") + &script("1") + &"<p>text</p>".repeat(500)),
        );
        let page = server.load(&html);
        string(&page, "log.length = 0; 0");
        page.collect_garbage();
        page.settle(BUDGET);
        let nodes = page.dom().node_count();
        assert!(nodes < 500, "{attributes}: {nodes}");
    }
}

/// Who asks for a module first says what it has to be. Whoever wants it later gets
/// the one that the window has, as the standard has it.
#[test]
fn a_module_that_is_there_is_not_checked_again() {
    let server = serve();
    let wanted = "const s = watch(document.createElement('script'), 'later');
        document.head.append(Object.assign(s,
            { type: 'module', src: '/a.js', integrity: 'sha256-YWJj' }));";
    for attributes in ["", "async"] {
        // It is on its way.
        let page = server.load(&format!(
            "<script type=module {attributes} src=/a.js></script><script>{wanted}</script>"
        ));
        let first = log(&page);
        let first = first.split(" | ").filter(|&said| said != "end");
        assert_eq!(
            first.collect::<Vec<_>>(),
            ["a", "later load"],
            "{attributes}"
        );
        // It has run.
        string(&page, &format!("{{ {wanted} }} 0"));
        page.settle(BUDGET);
        assert_eq!(log(&page), "later load", "{attributes}");
    }
}

/// `text` as a JavaScript string.
fn js_literal(text: &str) -> String {
    let text = text
        .replace('\\', "\\\\")
        .replace('`', "\\`")
        .replace("${", "\\${")
        .replace("</script", "<\\/script");
    format!("`{text}`")
}

/// A page on a thread of its own that a driver has told to load `html`.
fn loading(
    server: &Server,
    html: &'static str,
) -> (crossbeam_channel::Sender<PageJob>, JoinHandle<()>) {
    let (jobs, port) = crossbeam_channel::unbounded::<PageJob>();
    let url = format!("http://127.0.0.1:{}/index.html", server.port);
    let thread = std::thread::spawn(move || {
        let page = Page::new(PageOptions {
            url: Some(url),
            policy: Some(ResourcePolicy::permissive_localhost()),
            ..PageOptions::default()
        })
        .unwrap();
        page.run_command_loop(port);
    });
    let load = move |page: &Page| page.load_html(&format!("{START}{html}")).unwrap();
    jobs.send(PageJob::new(load)).unwrap();
    (jobs, thread)
}

/// Runs `act` on the page's thread, wherever that is waiting.
fn control<T: Send + 'static>(
    jobs: &crossbeam_channel::Sender<PageJob>,
    act: impl FnOnce(&Page) -> T + Send + 'static,
) -> T {
    let (done, answer) = std::sync::mpsc::channel();
    let job = PageJob::control(move |page| {
        let _ = done.send(act(page));
    });
    jobs.send(job).unwrap();
    answer.recv_timeout(BUDGET).expect("an answer")
}

const WAITS: &str = "<script defer src=/held/a.js></script>
    <script type=module src=/held/root.js></script><script defer src=/calls.js></script>";

/// A page that is suspended while it waits for a deferred script runs none until
/// it is resumed, and does not spin. What it knows it needs still comes in.
#[test]
fn a_suspended_page_puts_its_deferred_scripts_off() {
    let server = serve();
    let (jobs, thread) = loading(&server, WAITS);
    assert!(server.shared.await_asked(&["/held/a.js", "/held/root.js"]));
    control(&jobs, Page::suspend);
    server.shared.let_go("/held/a.js");
    server.shared.let_go("/held/root.js");
    let before = control(&jobs, Page::loop_stats);
    std::thread::sleep(Duration::from_millis(300));
    let after = control(&jobs, Page::loop_stats);
    let waits = after.blocking_waits - before.blocking_waits;
    let turns = after.turns - before.turns;
    assert!(waits < 40 && turns < 80, "{waits} waits, {turns} turns");
    let asked = server.shared.asked();
    assert!(!asked.contains(&"/called/calls".to_owned()), "{asked:?}");

    control(&jobs, Page::resume);
    for path in ["/held/x.js", "/held/y.js", "/held/z.js"] {
        server.shared.let_go(path);
    }
    assert!(server.shared.await_asked(&["/called/calls"]));
    let (done, answer) = std::sync::mpsc::channel();
    jobs.send(PageJob::new(move |page| {
        let _ = done.send(log(page));
    }))
    .unwrap();
    assert_eq!(
        answer.recv_timeout(BUDGET).unwrap(),
        "a | z | y | x | root | calls | end"
    );
    control(&jobs, Page::request_close);
    thread.join().unwrap();
}

/// Waiting for a script is no reason to stay.
#[test]
fn a_page_closes_while_it_waits_for_a_deferred_script() {
    for is_suspended in [false, true] {
        let server = serve();
        let (jobs, thread) = loading(&server, WAITS);
        assert!(server.shared.await_asked(&["/held/a.js", "/held/root.js"]));
        server.shared.let_go("/held/root.js");
        if is_suspended {
            control(&jobs, Page::suspend);
        }
        let start = Instant::now();
        control(&jobs, Page::request_close);
        thread.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        let asked = server.shared.asked();
        assert!(!asked.contains(&"/called/calls".to_owned()), "{asked:?}");
    }
}

/// The thread that looks for imports has a stack of its own, whatever an
/// embedder allows the page's scripts.
#[test]
fn a_module_nested_without_end_is_nobodys_downfall() {
    for allowed in [8 << 20, 512 << 10] {
        let loads = move || {
            let server = serve();
            let page = Page::new(PageOptions {
                url: Some(format!("http://127.0.0.1:{}/index.html", server.port)),
                policy: Some(ResourcePolicy::permissive_localhost()),
                realm: RealmOptions {
                    max_stack_size: Some(allowed),
                    ..RealmOptions::default()
                },
                ..PageOptions::default()
            })
            .unwrap();
            page.load_html(&format!(
                "<script type=module>import '/a.js'; {}</script>",
                "[".repeat(1 << 20)
            ))
            .unwrap();
            page.settle(BUDGET);
            assert!(page.is_idle());
        };
        // Enough for the page itself.
        let thread = std::thread::Builder::new().stack_size(32 << 20);
        thread.spawn(loads).unwrap().join().unwrap();
    }
}
