//! When a navigation answers, and what a driver can do while the document it
//! led to is still loading (ADR-0052).
//!
//! The server holds `/held` back until the test lets it go, so "while it loads"
//! is a state the test is in and not a race it has to win.

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use common::{test_options, wait_for};
use oxidepage_engine::page_api::NavigationEventKind;
use oxidepage_engine::{
    Browser, NavigationOutcome, NavigationTarget, NewPageOptions, PageEvent, PageHandle,
};

const SOON: Duration = Duration::from_secs(10);

/// Serves each route's `(extra header, body)`, and a 1x1 image or an empty
/// script as `/held` once it is released.
struct Server {
    port: u16,
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl Server {
    fn start(routes: &'static [(&'static str, &'static str, &'static str)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let released = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = Arc::clone(&released);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let gate = Arc::clone(&gate);
                std::thread::spawn(move || {
                    let mut head = [0u8; 4096];
                    let read = stream.read(&mut head).unwrap_or(0);
                    let head = String::from_utf8_lossy(&head[..read]).into_owned();
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let (header, body) = if path == "/held" {
                        let (flag, wake) = &*gate;
                        let open = flag.lock().unwrap();
                        drop(wake.wait_while(open, |open| !*open).unwrap());
                        ("Content-Type: text/javascript\r\n", "window.ran = true")
                    } else {
                        routes
                            .iter()
                            .find(|(route, ..)| *route == path)
                            .map_or(("", "<title>404</title>"), |(_, header, body)| {
                                (*header, *body)
                            })
                    };
                    let kind = if header.contains("Content-Type") {
                        ""
                    } else {
                        "Content-Type: text/html\r\n"
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\n{kind}{header}Content-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        Self { port, released }
    }

    fn to(&self, path: &str) -> NavigationTarget {
        NavigationTarget::Url(self.url(path))
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn release(&self) {
        let (flag, wake) = &*self.released;
        *flag.lock().unwrap() = true;
        wake.notify_all();
    }
}

fn browser_and_page() -> (Browser, PageHandle) {
    let browser = Browser::new(test_options()).unwrap();
    let page = browser
        .default_context()
        .new_page(NewPageOptions::default())
        .unwrap();
    (browser, page)
}

fn eval(page: &PageHandle, script: &'static str) -> String {
    page.with(move |page| page.eval_to_string(script).unwrap())
        .unwrap()
}

/// The URLs whose `load` has fired, up to and including `last`'s.
fn loads_until(events: &crossbeam_channel::Receiver<PageEvent>, last: &str) -> Vec<String> {
    let mut loads = Vec::new();
    wait_for(events, SOON, |event| {
        if let PageEvent::Navigation(navigation) = event
            && navigation.kind == NavigationEventKind::Load
        {
            loads.push(navigation.url.clone());
            return navigation.url == last;
        }
        false
    })
    .unwrap_or_else(|| panic!("no load of {last}; saw {loads:?}"));
    loads
}

#[test]
fn commands_are_served_between_dom_content_loaded_and_load() {
    let server = Server::start(&[(
        "/page",
        "",
        "<title>P</title><script async src=/held></script>",
    )]);
    let (browser, page) = browser_and_page();
    let events = page.events();
    assert_eq!(
        page.start_navigation(server.to("/page")).unwrap(),
        NavigationOutcome::Committed
    );
    assert_eq!(
        eval(
            &page,
            "[document.title, document.readyState, window.ran].join()"
        ),
        "P,interactive,"
    );
    assert!(!page.with(|page| page.is_loaded()).unwrap());
    server.release();
    assert_eq!(loads_until(&events, &server.url("/page")).len(), 1);
    assert_eq!(
        eval(&page, "[document.readyState, window.ran].join()"),
        "complete,true"
    );
    browser.close();
}

#[test]
fn the_answer_does_not_wait_for_the_document_to_be_parsed() {
    let server = Server::start(&[(
        "/page",
        "",
        "<script src=/held></script><title>after</title>",
    )]);
    let (browser, page) = browser_and_page();
    assert_eq!(
        page.start_navigation(server.to("/page")).unwrap(),
        NavigationOutcome::Committed
    );
    server.release();
    // Sent during the parse, answered after it.
    assert_eq!(eval(&page, "document.title"), "after");
    browser.close();
}

#[test]
fn a_navigation_during_a_load_takes_its_place() {
    let server = Server::start(&[
        ("/slow", "", "<script async src=/held></script>"),
        (
            "/self",
            "",
            "<script async src=/held></script><script>setTimeout(() => { location.href = '/end' })</script>",
        ),
        ("/end", "", "<title>end</title>"),
    ]);
    let (browser, page) = browser_and_page();
    let events = page.events();
    // The driver's own, and one the document makes itself.
    for first in ["/slow", "/self"] {
        page.start_navigation(server.to(first)).unwrap();
        if first == "/slow" {
            page.start_navigation(server.to("/end")).unwrap();
        }
        assert_eq!(
            loads_until(&events, &server.url("/end")),
            [server.url("/end")]
        );
        assert_eq!(eval(&page, "document.title"), "end");
    }
    browser.close();
}

#[test]
fn a_navigation_that_commits_nothing_answers_too() {
    let server = Server::start(&[
        ("/one", "", "<title>one</title><p id=x>"),
        ("/two", "", "<title>two</title>"),
        ("/file", "Content-Disposition: attachment\r\n", "bytes"),
    ]);
    let (browser, page) = browser_and_page();
    let go = |target| page.start_navigation(target).unwrap();
    assert_eq!(go(server.to("/one")), NavigationOutcome::Committed);
    assert_eq!(go(server.to("/one#x")), NavigationOutcome::Committed);
    assert_eq!(go(server.to("/file")), NavigationOutcome::Download);
    let refused = NavigationTarget::Url(String::from("http://127.0.0.1:1/"));
    assert!(matches!(go(refused), NavigationOutcome::Failed(_)));
    assert_eq!(eval(&page, "document.title"), "one");
    // Out of range, and the entry it is on already.
    let index = page.navigation_history().unwrap().current_index;
    assert_eq!(
        go(NavigationTarget::HistoryEntry(99)),
        NavigationOutcome::Committed
    );
    assert_eq!(
        go(NavigationTarget::HistoryEntry(index)),
        NavigationOutcome::Committed
    );

    assert_eq!(go(server.to("/two")), NavigationOutcome::Committed);
    assert_eq!(go(NavigationTarget::Reload), NavigationOutcome::Committed);
    assert_eq!(eval(&page, "document.title"), "two");
    assert_eq!(
        go(NavigationTarget::HistoryEntry(index)),
        NavigationOutcome::Committed
    );
    assert_eq!(eval(&page, "document.title"), "one");
    browser.close();
}

/// A navigation that fails leaves the document standing, and that document is
/// still owed its `load`.
#[test]
fn a_failed_navigation_does_not_cost_the_document_its_load() {
    let server = Server::start(&[("/page", "", "<script async src=/held></script>")]);
    let (browser, page) = browser_and_page();
    let events = page.events();
    page.start_navigation(server.to("/page")).unwrap();
    let refused = NavigationTarget::Url(String::from("http://127.0.0.1:1/"));
    assert!(matches!(
        page.start_navigation(refused).unwrap(),
        NavigationOutcome::Failed(_)
    ));
    server.release();
    assert_eq!(loads_until(&events, &server.url("/page")).len(), 1);
    browser.close();
}

/// What loads after `DOMContentLoaded` can move the target of the fragment. The
/// document goes after it at `load`, unless it has been scrolled meanwhile.
#[test]
fn a_fragment_is_found_again_at_load() {
    let server = Server::start(&[(
        "/page",
        "",
        "<style>body { margin: 0 }</style><div id=gap style='height: 100px'></div>\
         <p id=x style='margin: 0; height: 5000px'></p>\
         <script>Object.defineProperty(window, 'ran', { set() { gap.style.height = '900px' } })\
         </script><script async src=/held></script>",
    )]);
    let (browser, page) = browser_and_page();
    let events = page.events();
    page.start_navigation(server.to("/page#x")).unwrap();
    assert_eq!(eval(&page, "String(scrollY)"), "100");
    server.release();
    loads_until(&events, &server.url("/page#x"));
    assert_eq!(eval(&page, "String(scrollY)"), "900");
    browser.close();
}

#[test]
fn a_scroll_before_load_outlives_it() {
    let server = Server::start(&[(
        "/page",
        "",
        "<style>body { margin: 0 }</style><div style='height: 100px'></div>\
         <p id=x style='margin: 0; height: 5000px'></p><script async src=/held></script>",
    )]);
    let (browser, page) = browser_and_page();
    let events = page.events();
    page.start_navigation(server.to("/page#x")).unwrap();
    assert_eq!(eval(&page, "scrollTo(0, 250); String(scrollY)"), "250");
    server.release();
    loads_until(&events, &server.url("/page#x"));
    assert_eq!(eval(&page, "String(scrollY)"), "250");
    browser.close();
}

/// A driver that waits for the network to go quiet sends nothing while it does,
/// and a page with an interval never comes to rest otherwise.
#[test]
fn the_network_goes_idle_without_being_asked() {
    let server = Server::start(&[(
        "/page",
        "",
        "<script async src=/held></script><script>setInterval(() => {}, 5)</script>",
    )]);
    let (browser, page) = browser_and_page();
    let events = page.events();
    let milestones = |until: Duration| {
        let mut seen = Vec::new();
        wait_for(&events, until, |event| {
            if let PageEvent::Navigation(navigation) = event {
                seen.push(navigation.kind);
            }
            seen.last() == Some(&NavigationEventKind::NetworkIdle)
        });
        seen
    };
    page.start_navigation(server.to("/page")).unwrap();
    // Answered once the document has been parsed.
    eval(&page, "''");
    // Longer than the quiet has to last, with a request out all the while.
    assert!(!milestones(Duration::from_millis(800)).contains(&NavigationEventKind::NetworkIdle));
    server.release();
    assert_eq!(
        milestones(SOON),
        [NavigationEventKind::Load, NavigationEventKind::NetworkIdle]
    );
    assert_eq!(milestones(Duration::from_millis(700)), []);
    browser.close();
}

/// A suspended page puts the navigation off. The driver is answered all the
/// same, and the navigation happens once, when the page is let go.
#[test]
fn a_suspended_page_answers_and_navigates_later() {
    let server = Server::start(&[("/page", "", "<title>later</title>")]);
    let (browser, page) = browser_and_page();
    let events = page.events();
    page.suspend().unwrap();
    assert_eq!(
        page.start_navigation(server.to("/page")).unwrap(),
        NavigationOutcome::Committed
    );
    assert_eq!(eval(&page, "document.title"), "");
    page.resume().unwrap();
    assert_eq!(loads_until(&events, &server.url("/page")).len(), 1);
    assert_eq!(eval(&page, "document.title"), "later");
    browser.close();
}
