//! What a document may read is decided by its *origin*, and a document's origin
//! is not always the one its URL names (ADR-0047): a `data:` one has an opaque
//! origin, and so does any document in a sandbox without `allow-same-origin`.
//!
//! Every probe posts one line per answer to the top document, stamped by the
//! engine with the origin the sender acts with.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oxidepage_page::{
    EvaluateOptions, Page, PageOptions, ResourcePolicy, WaitUntil, load_html_page,
};

/// A loopback server and the heads of the requests it answered.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn origin(&self) -> String {
        self.url("")
    }

    /// The value of `name` on the request for `path`, lowercase name.
    fn header(&self, path: &str, name: &str) -> Option<String> {
        let seen = self.seen.lock().unwrap();
        let head = seen
            .iter()
            .find(|head| head.split(' ').nth(1) == Some(path))
            .unwrap_or_else(|| panic!("no request for {path}"));
        head.lines()
            .find_map(|line| line.strip_prefix(&format!("{name}: ")))
            .map(str::to_owned)
    }
}

/// Serves `document` at `/`, and at every other path a body naming it. `/open`
/// may be read by any origin, `/null` by the opaque one, the rest by none.
fn serve(document: impl Fn(&Server) -> String) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server {
        port: listener.local_addr().unwrap().port(),
        seen: Arc::default(),
    };
    let document = document(&server);
    let seen = Arc::clone(&server.seen);
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut tmp) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                    _ => break,
                }
            }
            let head = String::from_utf8_lossy(&buf).into_owned();
            let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
            let (extra, kind, body) = match path.as_str() {
                "/" => (
                    "Set-Cookie: sid=abc\r\n",
                    "text/html",
                    document.as_str().to_owned(),
                ),
                "/open" => (
                    "Access-Control-Allow-Origin: *\r\n",
                    "text/plain",
                    "open".into(),
                ),
                "/null" => (
                    "Access-Control-Allow-Origin: null\r\n",
                    "text/plain",
                    "null".into(),
                ),
                "/secret.mjs" => ("", "text/javascript", "export default 1".into()),
                _ => ("", "text/plain", format!("SECRET {path}")),
            };
            seen.lock().unwrap().push(head);
            let _ = write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\n{extra}\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    server
}

/// A document that tries `steps`, a list of `[name, () => value]`, and posts
/// `<tag> <name>=<value>` for each, or `!<error>`.
fn probe(tag: &str, steps: &str) -> String {
    format!(
        "<script>(async () => {{
            for (const [name, step] of [{steps}]) {{
                let answer;
                try {{ answer = await step(); }} catch (error) {{ answer = '!' + error.name; }}
                top.postMessage('{tag} ' + name + '=' + answer, '*');
            }}
        }})();</script>"
    )
}

/// `[name, step]` reading `url` with `fetch`.
fn read(name: &str, url: &str) -> String {
    format!("['{name}', () => fetch('{url}').then((r) => r.text())],")
}

/// An `<iframe srcdoc>` holding `html`.
fn srcdoc(attributes: &str, html: &str) -> String {
    let html = html.replace('&', "&amp;").replace('"', "&quot;");
    format!("<iframe {attributes} srcdoc=\"{html}\"></iframe>")
}

/// An `<iframe>` on a `data:` URL holding `html`.
fn data_frame(html: &str) -> String {
    let html = html
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('"', "%22")
        .replace('&', "%26")
        .replace('+', "%2B");
    format!("<iframe src=\"data:text/html,{html}\"></iframe>")
}

/// Collects what the frames post, as `[<origin>] <message>`.
const COLLECT: &str = "<!DOCTYPE html><title>top</title><script>
    window.log = [];
    addEventListener('message', (e) => log.push('[' + e.origin + '] ' + e.data));
</script>";

const SANDBOXED: &str = "sandbox='allow-scripts'";

fn open(url: &str) -> Page {
    let page = blank("<!DOCTYPE html>");
    page.navigate(url, WaitUntil::Load).unwrap();
    page.settle(Duration::from_secs(5));
    page
}

/// A page nobody gave an address.
fn blank(html: &str) -> Page {
    let options = PageOptions {
        policy: Some(ResourcePolicy::permissive_localhost()),
        ..PageOptions::default()
    };
    load_html_page(html, options).unwrap()
}

fn log(page: &Page) -> Vec<String> {
    let text = page.eval_to_string("log.sort().join('\\n')").unwrap();
    text.lines().map(str::to_owned).collect()
}

/// Asserts that `page` was told exactly `expected`, in any order.
#[track_caller]
fn assert_log(page: &Page, expected: &[String]) {
    let mut expected = expected.to_vec();
    expected.sort();
    assert_eq!(log(page), expected);
}

/// The four ways a frame comes to have an opaque origin. None of them may read
/// what another origin did not offer, the embedder's own included.
#[test]
fn a_frame_with_an_opaque_origin_is_held_to_cors() {
    let server = serve(|server| {
        let steps = format!(
            "{}{}{}['xhr', () => new Promise((resolve, reject) => {{
                 const x = new XMLHttpRequest();
                 x.open('GET', '{}');
                 x.onload = () => resolve(x.responseText);
                 x.onerror = () => reject(new TypeError());
                 x.send();
             }})],['module', () => import('{}').then(() => 'ran')],",
            read("closed", &server.url("/closed")),
            read("open", &server.url("/open")),
            read("null", &server.url("/null")),
            server.url("/xhr"),
            server.url("/secret.mjs"),
        );
        let nested = srcdoc("", &probe("nested", &steps));
        format!(
            "{COLLECT}{}{}{}",
            data_frame(&probe("data", &steps)),
            srcdoc(SANDBOXED, &probe("sandboxed", &steps)),
            srcdoc(SANDBOXED, &nested),
        )
    });
    let page = open(&server.url("/"));
    let mut expected = Vec::new();
    for tag in ["data", "sandboxed", "nested"] {
        for answer in [
            "closed=!TypeError",
            "open=open",
            "null=null",
            "xhr=!TypeError",
        ] {
            expected.push(format!("[null] {tag} {answer}"));
        }
    }
    let (modules, rest): (Vec<_>, Vec<_>) = log(&page)
        .into_iter()
        .partition(|line| line.contains("module="));
    expected.sort();
    assert_eq!(rest, expected);
    assert_eq!(modules.len(), 3, "{modules:?}");
    assert!(modules.iter().all(|m| !m.contains("ran")), "{modules:?}");

    // On the wire: no origin, no address, no cookies.
    assert_eq!(server.header("/closed", "origin").as_deref(), Some("null"));
    assert_eq!(server.header("/closed", "referer"), None);
    assert_eq!(server.header("/closed", "cookie"), None);
}

/// The control: a document that inherits its embedder's origin acts as the
/// embedder does, and so does a sandboxed one that is allowed to.
#[test]
fn a_frame_that_shares_its_embedders_origin_reads_what_it_reads() {
    let server = serve(|server| {
        let steps = format!(
            "{}['cookie', () => document.cookie],['reach', () => top.document.title],",
            read("closed", &server.url("/closed")),
        );
        format!(
            "{COLLECT}{}{}",
            srcdoc("", &probe("plain", &steps)),
            srcdoc(
                "sandbox='allow-scripts allow-same-origin'",
                &probe("allowed", &steps)
            ),
        )
    });
    let page = open(&server.url("/"));
    let mut expected = Vec::new();
    for tag in ["plain", "allowed"] {
        for answer in ["closed=SECRET /closed", "cookie=sid=abc", "reach=top"] {
            expected.push(format!("[{}] {tag} {answer}", server.origin()));
        }
    }
    assert_log(&page, &expected);
}

/// A sandboxed document is not the site its address names: neither its cookies
/// nor its name are the document's to use.
#[test]
fn a_sandboxed_frame_does_not_act_as_its_embedder() {
    let server = serve(|_| {
        let steps = "
            ['read', () => document.cookie],
            ['write', () => { document.cookie = 'evil=1'; return 'stored'; }],
            ['reach', () => top.document.title],
            ['blob', () => URL.createObjectURL(new Blob(['x'])).split('/')[0]],";
        let nested = srcdoc("", &probe("nested", steps));
        format!(
            "{COLLECT}{}{}<script>window.log.push(document.cookie)</script>",
            srcdoc(SANDBOXED, &probe("sandboxed", steps)),
            srcdoc(SANDBOXED, &nested),
        )
    });
    let page = open(&server.url("/"));
    let mut expected = vec!["sid=abc".to_owned()];
    for tag in ["sandboxed", "nested"] {
        for answer in [
            "read=!SecurityError",
            "write=!SecurityError",
            "reach=!SecurityError",
            "blob=blob:null",
        ] {
            expected.push(format!("[null] {tag} {answer}"));
        }
    }
    assert_log(&page, &expected);
    assert_eq!(page.eval_to_string("document.cookie").unwrap(), "sid=abc");
}

/// A document with no cookies to have is not refused: HTML's "cookie-averse".
#[test]
fn a_document_without_cookies_reads_none() {
    let steps = "['read', () => '<' + document.cookie + '>'],";
    let page = blank(&format!("{COLLECT}{}", data_frame(&probe("data", steps))));
    page.settle(Duration::from_secs(5));
    assert_log(&page, &["[null] data read=<>".to_owned()]);
}

/// A nested context is never freer than the one it is in.
#[test]
fn a_frame_cannot_leave_a_sandbox_by_nesting() {
    let inner = srcdoc(
        "sandbox='allow-scripts allow-same-origin'",
        "<script>top.postMessage('ran', '*')</script>",
    );
    let page = blank(&format!("{COLLECT}{}", srcdoc("sandbox", &inner)));
    page.settle(Duration::from_secs(5));
    assert_log(&page, &[]);
}

/// `targetOrigin` names who the sender believes it is talking to, and a
/// sandboxed document is nobody that can be named.
#[test]
fn a_message_for_the_embedders_origin_does_not_reach_a_sandboxed_frame() {
    let listener = "<script>addEventListener('message', (e) =>
        top.postMessage('got ' + e.data, '*'))</script>";
    let server = serve(|server| {
        format!(
            "{COLLECT}{}{}<script>onload = () => {{
                for (const id of ['plain', 'boxed']) {{
                    const w = document.getElementById(id).contentWindow;
                    w.postMessage(id + ' by name', '{}');
                    w.postMessage(id + ' to any', '*');
                }}
            }}</script>",
            srcdoc("id=plain", listener),
            srcdoc(&format!("id=boxed {SANDBOXED}"), listener),
            server.origin(),
        )
    });
    let page = open(&server.url("/"));
    assert_log(
        &page,
        &[
            format!("[{}] got plain by name", server.origin()),
            format!("[{}] got plain to any", server.origin()),
            "[null] got boxed to any".to_owned(),
        ],
    );
}

/// The origin travels with a navigation, whoever's queue it is put on: a form
/// in a sandbox does not post to its embedder's site as that site.
#[test]
fn a_sandboxed_frames_form_is_posted_with_an_opaque_origin() {
    for target in ["", "target=side", "target=_top"] {
        let server = serve(|_| {
            let form = format!(
                "<form method=post action='/posted' {target}><input name=a value=1></form>
                 <script>document.forms[0].submit()</script>"
            );
            format!(
                "{COLLECT}<iframe name=side></iframe>{}",
                srcdoc(SANDBOXED, &form)
            )
        });
        let _page = open(&server.url("/"));
        assert_eq!(
            server.header("/posted", "origin").as_deref(),
            Some("null"),
            "`{target}`"
        );
        assert_eq!(server.header("/posted", "referer"), None, "`{target}`");
        assert_eq!(server.header("/posted", "cookie"), None, "`{target}`");
    }
}

/// A page that submits a form as it loads did so itself, although an embedder
/// asked for the page: the request says who sent it, and carries no cookie the
/// target wants only from its own pages.
#[test]
fn a_form_submitted_while_the_page_loads_names_the_page() {
    let target = serve(|_| "<!DOCTYPE html>".to_owned());
    let page = blank("<!DOCTYPE html>");
    page.navigate(&target.url("/"), WaitUntil::Load).unwrap();
    let submit = "<form method=post><input name=a value=1></form><script>
        document.forms[0].action = location.hash.slice(1);
        document.forms[0].submit()</script>";
    let sender = serve(|_| submit.to_owned());
    page.navigate(
        &format!("{}#{}", sender.url("/"), target.url("/posted")),
        WaitUntil::Load,
    )
    .unwrap();
    page.settle(Duration::from_secs(5));
    assert_eq!(target.header("/posted", "origin"), Some(sender.origin()));
    assert_eq!(
        target.header("/posted", "referer"),
        Some(sender.url("/")),
        "the origin alone, across origins"
    );
    assert_eq!(
        page.eval_to_string("document.referrer").unwrap(),
        sender.url("/")
    );
}

/// The page itself is held to the same rule, whoever loaded it: a document the
/// embedder supplied without an address, and one a script navigated to.
#[test]
fn a_top_level_document_with_an_opaque_origin_is_held_to_cors() {
    let server = serve(|_| "<!DOCTYPE html>".to_owned());
    let steps = format!(
        "{}{}",
        read("closed", &server.url("/closed")),
        read("open", &server.url("/open")),
    );
    let expected = [
        "[null] page closed=!TypeError".to_owned(),
        "[null] page open=open".to_owned(),
    ];

    let page = blank(&format!("{COLLECT}{}", probe("page", &steps)));
    page.settle(Duration::from_secs(5));
    assert_log(&page, &expected);

    let page = open(&server.url("/"));
    let document = data_frame(&format!("{COLLECT}{}", probe("page", &steps)));
    let url = document.split('"').nth(1).unwrap();
    page.eval_to_string(&format!("location.href = {url:?}"))
        .unwrap();
    page.settle(Duration::from_secs(5));
    assert_log(&page, &expected);
}

/// `localStorage` and `sessionStorage` belong to an origin, not to the page.
#[test]
fn a_frame_has_the_storage_of_its_own_origin() {
    let steps = "
        ['local', () => localStorage.getItem('k')],
        ['session', () => sessionStorage.getItem('k')],
        ['write', () => { localStorage.setItem('k', 'frame'); return localStorage.getItem('k'); }],";
    let other = serve(|_| probe("other", steps));
    let server = serve(|_| {
        format!(
            "{COLLECT}<script>
                localStorage.setItem('k', 'page');
                sessionStorage.setItem('k', 'page');
             </script>
             <iframe src='{}'></iframe>{}{}",
            other.url("/"),
            data_frame(&probe("data", steps)),
            srcdoc(SANDBOXED, &probe("sandboxed", steps)),
        )
    });
    let page = open(&server.url("/"));
    let mut expected = Vec::new();
    for (origin, tag) in [
        (other.origin(), "other"),
        ("null".to_owned(), "data"),
        ("null".to_owned(), "sandboxed"),
    ] {
        for answer in ["local=null", "session=null", "write=frame"] {
            expected.push(format!("[{origin}] {tag} {answer}"));
        }
    }
    assert_log(&page, &expected);
    assert_eq!(
        page.eval_to_string("localStorage.getItem('k')").unwrap(),
        "page",
        "no frame wrote to the page's"
    );
}

/// …and a frame that is same-origin with the page shares the page's, with or
/// without an origin to name.
#[test]
fn a_same_origin_frame_shares_the_pages_storage() {
    let frame = srcdoc(
        "",
        &probe("frame", "['local', () => localStorage.getItem('k')],"),
    );
    let html = format!("{COLLECT}<script>localStorage.setItem('k', 'page')</script>{frame}");

    let server = serve(|_| html.clone());
    let page = open(&server.url("/"));
    assert_log(&page, &[format!("[{}] frame local=page", server.origin())]);

    let page = blank(&html);
    page.settle(Duration::from_secs(5));
    assert_log(&page, &["[null] frame local=page".to_owned()]);
}

/// Two `data:` documents have no host in common, not the same host: one nested
/// in the other reaches neither its document nor its storage, and cannot get
/// there by taking its URL. What inherited the outer one's origin can.
#[test]
fn a_data_frame_in_a_data_document_is_another_origin() {
    let steps = "
        ['reach', () => parent.document.title],
        ['local', () => localStorage.getItem('k')],
        ['fragment', () => { history.replaceState(null, '', '#x'); return location.hash; }],
        ['url', () => history.replaceState(null, '', 'data:text/html,other')],";
    let outer = format!(
        "<title>outer</title><script>localStorage.setItem('k', 'outer')</script>{}{}",
        data_frame(&probe("nested", steps)),
        srcdoc("", &probe("inherited", steps)),
    );
    let page = blank(&format!("{COLLECT}{}", data_frame(&outer)));
    page.settle(Duration::from_secs(5));
    let expected = [
        "nested reach=!SecurityError",
        "nested local=null",
        "nested fragment=#x",
        "nested url=!SecurityError",
        "inherited reach=outer",
        "inherited local=outer",
        "inherited fragment=#x",
        "inherited url=!SecurityError",
    ];
    assert_log(&page, &expected.map(|line| format!("[null] {line}")));
}

/// A frame keeps nothing across a navigation from one opaque origin to another.
#[test]
fn an_opaque_documents_storage_goes_with_it() {
    let read = data_frame(&probe(
        "second",
        "['local', () => localStorage.getItem('k')],",
    ));
    let second = read.split('"').nth(1).unwrap().to_owned();
    let page = blank(&format!(
        "{COLLECT}<iframe id=f src=\"data:text/html,<script>
            localStorage.setItem('k', 'first'); top.postMessage('stored', '*')</script>\"></iframe>"
    ));
    page.settle(Duration::from_secs(5));
    page.eval_to_string(&format!("document.getElementById('f').src = {second:?}"))
        .unwrap();
    page.settle(Duration::from_secs(5));
    assert_log(
        &page,
        &[
            "[null] second local=null".to_owned(),
            "[null] stored".to_owned(),
        ],
    );
}

/// Each load of a `data:` URL is an origin of its own, the same markup or not.
#[test]
fn two_data_frames_with_one_address_are_two_origins() {
    // Both leave a mark on themselves, then try each other. The one that is
    // this window is told apart by its own mark: only it has this document.
    let frame = data_frame(&probe(
        "frame",
        "['reach', async () => {
            document.title = 'mine';
            await new Promise((done) => setTimeout(done, 100));
            const seen = [];
            for (const i of [0, 1]) {
                try { seen.push(parent.frames[i].document === document ? 'self' : 'other'); }
                catch (error) { seen.push(error.name); }
            }
            return seen.sort().join();
        }],",
    ));
    let page = blank(&format!("{COLLECT}{frame}{frame}"));
    page.settle(Duration::from_secs(5));
    let expected = "[null] frame reach=SecurityError,self".to_owned();
    assert_log(&page, &[expected.clone(), expected]);
}

/// An origin is the document's for good: neither it nor what inherited it from
/// it loses the other by changing its address.
#[test]
fn a_document_keeps_its_origin_when_its_address_changes() {
    let inner = srcdoc(
        "",
        &probe(
            "inner",
            "['reach', async () => {
                await new Promise((done) => setTimeout(done, 100));
                return parent.document.title;
            }],",
        ),
    );
    let outer = data_frame(&format!(
        "<title>outer</title>{inner}<script>history.replaceState(null, '', '#moved')</script>"
    ));
    let page = blank(&format!("{COLLECT}{outer}"));
    page.settle(Duration::from_secs(5));
    assert_log(&page, &["[null] inner reach=outer".to_owned()]);
}

/// `document.open()` writes into the document there is: it keeps its origin, and
/// a `sandbox` attribute set since then waits for the next load.
#[test]
fn a_reopened_document_keeps_its_origin_and_its_sandbox() {
    let first = "<title>first</title><script>onmessage = () => {
        document.open(); document.write('<title>second</title>'); document.close();
    }</script>";
    let page = blank(&format!("{COLLECT}{}", srcdoc("id=f", first)));
    page.settle(Duration::from_secs(5));
    page.eval_to_string(
        "f.setAttribute('sandbox', 'allow-scripts');
         f.contentWindow.postMessage('', '*');",
    )
    .unwrap();
    page.settle(Duration::from_secs(5));
    assert_eq!(
        page.eval_to_string("f.contentDocument && f.contentDocument.title")
            .unwrap(),
        "second"
    );
    page.eval_to_string("f.srcdoc = '<title>third</title>'")
        .unwrap();
    page.settle(Duration::from_secs(5));
    assert_eq!(
        page.eval_to_string("String(f.contentDocument)").unwrap(),
        "null",
        "the sandbox applies from the next load"
    );
}

/// Every node of a page lives in one arena, its frames' included, so a node
/// that a frame makes, or hears of, could lead to the page around it.
#[test]
fn a_frame_of_another_origin_is_given_no_node_of_its_embedder() {
    let frame = srcdoc(
        "id=f name=frame sandbox=allow-scripts",
        "<title>frame</title><input id=i><x-made></x-made><script>
            class Made extends HTMLElement {}
            customElements.define('x-made', Made);
            const p = document.createElement('p');
            p.append('a', 'b'); p.insertAdjacentText('beforeend', 'c');
            const made = {
                text: new Text(''), comment: new Comment(''), fragment: new DocumentFragment(),
                custom: new Made(), string: p.firstChild, adjacent: p.lastChild,
                option: new Option(), image: new Image(),
            };
            for (const [name, node] of Object.entries(made)) {
                parent.postMessage(name + ' ' + (node.ownerDocument === document), '*');
            }
            i.addEventListener('blur', (e) => parent.postMessage('blur ' + e.relatedTarget, '*'));
            i.addEventListener('focus', (e) => parent.postMessage('focus ' + e.relatedTarget, '*'));
        </script>",
    );
    let page = blank(&format!("{COLLECT}<input id=mine>{frame}"));
    page.settle(Duration::from_secs(5));
    let frame = page.frame_tree()[1].context_id;
    let in_frame = |source: &str| {
        let result = page
            .evaluate_in(frame, source, &EvaluateOptions::default())
            .unwrap()
            .expect_done();
        assert!(result.exception.is_none(), "{:?}", result.exception);
        page.settle(Duration::from_secs(5));
    };
    page.eval_to_string("mine.focus()").unwrap();
    in_frame("i.focus()");
    page.eval_to_string("mine.focus()").unwrap();
    page.settle(Duration::from_secs(5));
    let expected = [
        "text true",
        "comment true",
        "fragment true",
        "custom true",
        "string true",
        "adjacent true",
        "option true",
        "image true",
        "focus null",
        "blur null",
    ];
    assert_log(&page, &expected.map(|line| format!("[null] {line}")));
}
