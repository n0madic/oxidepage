//! `PerformanceObserver` through the page event loop (ADR-0048): delivery is a
//! task of its own, fetches reach observers as they complete, and neither an
//! observer nor its timeline outlives the document it belongs to.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use oxidepage_page::{
    EvaluateOptions, Page, PageOptions, ResourcePolicy, ScriptErrorKind, WaitUntil, load_html_page,
};

fn page() -> Page {
    load_html_page("<!doctype html><p>x</p>", PageOptions::default()).unwrap()
}

/// A loopback server: `/framed` observes its own script fetch, `/with-frame`
/// embeds it, everything else is a short script.
fn spawn_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut chunk = [0u8; 2048];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let (kind, body) = match head.split_whitespace().nth(1).unwrap_or("/") {
                    "/" => ("text/html", "<!doctype html><p>x</p>"),
                    "/with-frame" => ("text/html", "<!doctype html><iframe src=/framed></iframe>"),
                    "/framed" => (
                        "text/html",
                        "<!doctype html><script>window.seen = [];\
                         new PerformanceObserver(l => l.getEntries().forEach(\
                           e => seen.push(e.name.split('/').pop())))\
                           .observe({ type: 'resource' });</script>\
                         <script src=/frame.js></script>",
                    ),
                    _ => ("text/javascript", "window.ran = true;"),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    port
}

fn served(path: &str) -> (Page, u16) {
    let port = spawn_server();
    let page = Page::new(PageOptions {
        policy: Some(ResourcePolicy::permissive_localhost()),
        ..PageOptions::default()
    })
    .unwrap();
    page.navigate(&format!("http://127.0.0.1:{port}{path}"), WaitUntil::Load)
        .unwrap();
    page.settle(Duration::from_secs(5));
    (page, port)
}

#[test]
fn entries_are_delivered_by_a_later_task_and_in_one_batch() {
    let page = page();
    page.eval(
        "window.log = [];\
         new PerformanceObserver(function (list, observer) {\
             log.push(list.getEntries().map(e => e.name).join('+'),\
               this === observer, list instanceof PerformanceObserverEntryList);\
         }).observe({ entryTypes: ['mark', 'measure'] });\
         performance.mark('a');\
         performance.measure('b', 'a');\
         Promise.resolve().then(() => log.push('microtask'));\
         log.push('sync');",
    )
    .unwrap();
    page.run_until_stalled();
    assert_eq!(
        page.eval_to_string("log.join('|')").unwrap(),
        "sync|microtask|a+b|true|true"
    );
}

#[test]
fn a_throwing_callback_does_not_stop_the_next_observer() {
    let page = page();
    page.eval(
        "window.log = [];\
         new PerformanceObserver(() => { throw new Error('boom'); }).observe({ type: 'mark' });\
         new PerformanceObserver(() => log.push('second')).observe({ type: 'mark' });\
         performance.mark('a');",
    )
    .unwrap();
    page.run_until_stalled();
    assert_eq!(page.eval_to_string("log.join('|')").unwrap(), "second");
    let errors = page.drain_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ScriptErrorKind::Callback);
}

#[test]
fn only_recorded_types_are_advertised() {
    let page = page();
    assert_eq!(
        page.eval_to_string(
            "const types = PerformanceObserver.supportedEntryTypes;\
             const quiet = new PerformanceObserver(() => {});\
             quiet.observe({ type: 'largest-contentful-paint', buffered: true });\
             [types.join(), Object.isFrozen(types),\
              types === PerformanceObserver.supportedEntryTypes,\
              quiet.takeRecords().length].join('|')"
        )
        .unwrap(),
        "mark,measure,resource|true|true|0"
    );
}

#[test]
fn a_completed_fetch_reaches_an_observer_without_any_timeline_call() {
    let (page, _) = served("/");
    page.eval(
        "window.seen = [];\
         new PerformanceObserver(l => l.getEntries().forEach(\
           e => seen.push(e.entryType + ':' + e.name.split('/').pop())))\
           .observe({ type: 'resource' });\
         fetch('/data.js');",
    )
    .unwrap();
    page.settle(Duration::from_secs(5));
    assert_eq!(
        page.eval_to_string("seen.join()").unwrap(),
        "resource:data.js"
    );
}

#[test]
fn a_full_resource_buffer_still_notifies_and_reports_what_it_dropped() {
    let (page, _) = served("/");
    page.eval(
        "window.log = [];\
         performance.setResourceTimingBufferSize(0);\
         fetch('/one.js').then(r => r.text()).then(() => {\
           performance.getEntries();\
           new PerformanceObserver((l, o, options) => log.push(\
             l.getEntries().length, options.droppedEntriesCount))\
             .observe({ type: 'resource' });\
           return fetch('/two.js');\
         });",
    )
    .unwrap();
    page.settle(Duration::from_secs(5));
    // `/one.js` had no room, and neither did `/two.js`.
    assert_eq!(page.eval_to_string("log.join()").unwrap(), "1,2");
}

#[test]
fn a_frame_observes_its_own_fetches() {
    let (page, _) = served("/with-frame");
    let child = page.frame_tree()[1]
        .context_id
        .expect("the frame has a realm");
    let seen = page
        .evaluate_in(Some(child), "seen.join()", &EvaluateOptions::default())
        .expect("the context exists")
        .expect_done();
    assert_eq!(seen.result.value_json.unwrap_or_default(), "\"frame.js\"");
}

#[test]
fn observers_and_entries_end_with_their_document() {
    let (page, port) = served("/");
    // The observer is registered but its entry not yet delivered when the
    // document goes: nothing of it may surface in the next one.
    page.eval(
        "globalThis.leaked = [];\
         new PerformanceObserver(l => leaked.push(l.getEntries().length))\
           .observe({ type: 'mark' });\
         performance.mark('old');",
    )
    .unwrap();
    page.navigate(&format!("http://127.0.0.1:{port}/"), WaitUntil::Load)
        .unwrap();
    page.settle(Duration::from_secs(5));
    page.eval("performance.mark('new');").unwrap();
    page.run_until_stalled();
    assert_eq!(
        page.eval_to_string(
            "[(globalThis.leaked || []).length,\
              performance.getEntriesByType('mark').map(e => e.name).join()].join('|')"
        )
        .unwrap(),
        "0|new"
    );
    // A callback that ran late would have thrown on the missing `leaked`.
    assert!(page.drain_errors().is_empty());
}

#[test]
fn an_observer_that_feeds_itself_cannot_outlast_the_settle_budget() {
    let page = page();
    page.eval(
        "window.runs = 0;\
         new PerformanceObserver(() => { runs++; performance.mark('again'); })\
           .observe({ type: 'mark' });\
         performance.mark('first');",
    )
    .unwrap();
    let started = Instant::now();
    page.settle(Duration::from_millis(200));
    assert!(started.elapsed() < Duration::from_secs(10));
    // It did keep running for as long as it was given.
    assert_eq!(page.eval_to_string("String(runs > 1)").unwrap(), "true");
}
