//! `SameSite` cookies and top-level navigations (ADR-0047): what goes with a
//! request depends on which document asked for it, not on where the page is.
//!
//! One server, two sites: it is `127.0.0.1` to one and `localhost` to the
//! other, and the cookies belong to the first.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oxidepage_page::{Page, PageOptions, ResourcePolicy, WaitUntil, load_html_page};

const BOTH: &str = "strict=1; lax=1";
const LAX: &str = "lax=1";
const NONE: &str = "-";

struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// The site the cookies belong to.
    fn shop(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn other(&self, path: &str) -> String {
        format!("http://localhost:{}{path}", self.port)
    }

    /// `<method> <path> <Cookie> <Referer>` of each request the shop answered
    /// since the last call, `-` for a header that was not there.
    fn requests(&self) -> Vec<String> {
        let seen = std::mem::take(&mut *self.seen.lock().unwrap());
        let shop = format!("127.0.0.1:{}", self.port);
        seen.iter()
            .filter(|head| header(head, "host") == shop)
            .map(|head| {
                let mut line = head.split(' ');
                let (method, path) = (line.next().unwrap(), line.next().unwrap());
                let (cookie, referer) = (header(head, "cookie"), header(head, "referer"));
                format!("{method} {path} {cookie} {referer}")
            })
            .collect()
    }
}

fn header<'a>(head: &'a str, name: &str) -> &'a str {
    head.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .unwrap_or("-")
}

/// `/login` sets the cookies, `/moved` redirects to `/landed`, `/cached` may be
/// kept for an hour, and everything is the same small document.
fn serve() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server {
        port: listener.local_addr().unwrap().port(),
        seen: Arc::default(),
    };
    // `localhost` may mean `::1` first, and a refusal there is slow on Windows.
    let v6 = TcpListener::bind(("::1", server.port)).ok();
    for listener in std::iter::once(listener).chain(v6) {
        let seen = Arc::clone(&server.seen);
        std::thread::spawn(move || answer(&listener, &seen));
    }
    server
}

fn answer(listener: &TcpListener, seen: &Mutex<Vec<String>>) {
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
        let (status, extra) = match head.split(' ').nth(1) {
            Some("/login") => (
                "200 OK",
                "Set-Cookie: strict=1; SameSite=Strict\r\nSet-Cookie: lax=1\r\n",
            ),
            Some("/moved") => ("302 Found", "Location: /landed\r\n"),
            Some("/cached") => ("200 OK", "Cache-Control: max-age=3600\r\n"),
            _ => ("200 OK", ""),
        };
        seen.lock().unwrap().push(head);
        let body = "<!DOCTYPE html><title>page</title>";
        let _ = write!(
            sock,
            "HTTP/1.1 {status}\r\nContent-Type: text/html\r\n{extra}\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}

/// A page logged in to the shop, and the server with nothing on record.
fn logged_in() -> (Server, Page) {
    let server = serve();
    let page = load_html_page(
        "<!DOCTYPE html>",
        PageOptions {
            policy: Some(ResourcePolicy::permissive_localhost()),
            ..PageOptions::default()
        },
    )
    .unwrap();
    go(&page, &server.shop("/login"));
    server.requests();
    (server, page)
}

/// The embedder's own navigation.
fn go(page: &Page, url: &str) {
    page.navigate(url, WaitUntil::Load).unwrap();
}

fn run(page: &Page, script: &str) {
    page.eval_to_string(&format!("{{ {script} }}; 0")).unwrap();
    page.settle(Duration::from_secs(5));
}

fn referrer(page: &Page) -> String {
    page.eval_to_string("document.referrer").unwrap()
}

fn link(url: &str, attributes: &str) -> String {
    format!(
        "document.body.innerHTML = `<a href='{url}' {attributes}>go</a>`; document.querySelector('a').click()"
    )
}

fn form(url: &str, method: &str) -> String {
    format!(
        "document.body.innerHTML = `<form action='{url}' method={method}></form>`; document.forms[0].submit()"
    )
}

/// Every way a page has of going somewhere, from the shop itself and from the
/// other site. `Lax` lets the visitor arrive logged in; `Strict` does not, and
/// neither goes with a `POST` or into a frame.
#[test]
fn a_navigation_carries_the_cookies_its_initiator_may_send() {
    let (server, page) = logged_in();
    let to = server.shop("/x");
    let ways = [
        ("link", link(&to, ""), "GET /x", LAX),
        ("location", format!("location.href = '{to}'"), "GET /x", LAX),
        (
            "open",
            format!("window.open('{to}', '_self')"),
            "GET /x",
            LAX,
        ),
        ("get form", form(&to, "get"), "GET /x?", LAX),
        ("post form", form(&to, "post"), "POST /x", NONE),
        (
            "frame",
            format!("document.body.innerHTML = `<iframe src='{to}'></iframe>`"),
            "GET /x",
            NONE,
        ),
    ];
    for (name, script, line, from_elsewhere) in &ways {
        for (from, cookies) in [
            (server.shop("/"), BOTH),
            (server.other("/"), from_elsewhere),
        ] {
            go(&page, &from);
            server.requests();
            run(&page, script);
            // The origin's address is the same as its root page's.
            assert_eq!(
                server.requests(),
                [format!("{line} {cookies} {from}")],
                "{name} from {from}"
            );
        }
    }
}

/// Each hop is judged by the method it is made with: the page a `POST` is
/// redirected to is fetched with `GET`.
#[test]
fn a_redirected_post_arrives_as_a_navigation() {
    let (server, page) = logged_in();
    go(&page, &server.other("/"));
    run(&page, &form(&server.shop("/moved"), "post"));
    let from = server.other("/");
    assert_eq!(
        server.requests(),
        [
            format!("POST /moved - {from}"),
            format!("GET /landed {LAX} {from}")
        ]
    );
}

/// Going back to a document the embedder opened is the embedder's request
/// again, whichever site the visitor is coming back from.
#[test]
fn going_back_asks_as_the_first_visit_did() {
    let (server, page) = logged_in();
    go(&page, &server.shop("/typed"));
    run(&page, &link(&server.other("/"), ""));
    server.requests();
    run(&page, "history.back()");
    assert_eq!(server.requests(), [format!("GET /typed {BOTH} -")]);
    assert_eq!(referrer(&page), "");
}

/// And a document another site led to stays one, however it is fetched again —
/// except by itself.
#[test]
fn a_document_reached_from_another_site_is_fetched_again_as_such() {
    let (server, page) = logged_in();
    let from = server.other("/");
    go(&page, &from);
    run(&page, &link(&server.shop("/arrived"), ""));
    let arrived = format!("GET /arrived {LAX} {from}");
    assert_eq!(server.requests(), [arrived.as_str()]);

    page.reload(WaitUntil::Load).unwrap();
    assert_eq!(server.requests(), [arrived], "reloaded by the embedder");
    assert_eq!(referrer(&page), from);

    // An entry `pushState` made is of the same document.
    run(&page, "history.pushState(null, '', '/pushed')");
    run(&page, &link(&from, ""));
    run(&page, "history.back()");
    assert_eq!(server.requests(), [format!("GET /pushed {LAX} {from}")]);

    run(&page, "location.reload()");
    let own = server.shop("/pushed");
    assert_eq!(server.requests(), [format!("GET /pushed {BOTH} {own}")]);
}

/// `rel=noreferrer` hides the address, not the fact that another site asked.
#[test]
fn a_noreferrer_link_is_still_from_another_site() {
    let (server, page) = logged_in();
    let to = server.shop("/x");
    for script in [
        link(&to, "rel='nofollow NoReferrer'"),
        format!("window.open('{to}', '_self', 'popup=0, noreferrer')"),
    ] {
        go(&page, &server.other("/"));
        run(&page, &script);
        assert_eq!(server.requests(), [format!("GET /x {LAX} -")], "{script}");
        assert_eq!(referrer(&page), "");
    }
}

/// What the shop answered without its `Strict` cookie is not what a visit with
/// it is shown.
#[test]
fn an_answer_to_another_site_is_not_kept_for_the_visitor() {
    let (server, page) = logged_in();
    let to = server.shop("/cached");
    go(&page, &server.other("/"));
    run(&page, &link(&to, ""));
    let from = server.other("/");
    assert_eq!(server.requests(), [format!("GET /cached {LAX} {from}")]);
    go(&page, &to);
    assert_eq!(server.requests(), [format!("GET /cached {BOTH} -")]);
    // Nor the other way round; within the site it is kept as before.
    go(&page, &from);
    run(&page, &link(&to, ""));
    assert_eq!(server.requests(), [format!("GET /cached {LAX} {from}")]);
    go(&page, &server.shop("/"));
    server.requests();
    run(&page, &link(&to, ""));
    assert_eq!(server.requests(), [""; 0]);
    assert_eq!(referrer(&page), server.shop("/"));
}

/// A navigation the embedder asked of a suspended page waits its turn, and is
/// the embedder's when it comes.
#[test]
fn a_navigation_queued_for_a_suspended_page_is_still_the_embedders() {
    let (server, page) = logged_in();
    go(&page, &server.other("/"));
    page.suspend();
    go(&page, &server.shop("/x"));
    assert_eq!(server.requests(), [""; 0], "not while it is suspended");
    page.resume();
    page.settle(Duration::from_secs(5));
    assert_eq!(server.requests(), [format!("GET /x {BOTH} -")]);
}
