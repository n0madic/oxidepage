//! Events on a node belong to the node's document, whichever window started the
//! dispatch and whichever windows listen: `iframe.contentDocument` hands one
//! frame the nodes of another (ADR-0035 D8, ADR-0054 D5).

use std::time::Duration;

use oxidepage_page::{EvaluateOptions, Page, PageOptions, load_html_page};

/// A page around one frame, `f`, holding `html`. Both windows log into the
/// page's `log`: the page with `note(…)`, the frame with `tell(…)`.
fn page_around(html: &str) -> Page {
    let html = format!(
        "<title>child</title><script>
            const tell = (what) => parent.postMessage(what, '*');
         </script>{html}"
    );
    let html = html.replace('&', "&amp;").replace('"', "&quot;");
    let page = load_html_page(
        &format!(
            "<!DOCTYPE html><title>page</title><body><script>
                const log = [];
                const note = (what) => log.push(what);
                addEventListener('message', (e) => log.push(e.data));
                const inner = (id) => f.contentDocument.getElementById(id);
             </script><iframe id=f srcdoc=\"{html}\"></iframe>"
        ),
        PageOptions::default(),
    )
    .unwrap();
    page.settle(Duration::from_secs(2));
    page
}

fn run(page: &Page, source: &str) {
    page.eval_to_string(source).unwrap();
    page.settle(Duration::from_secs(2));
}

fn context_of_the_frame(page: &Page) -> u64 {
    page.frame_tree()[1].context_id.expect("the frame has one")
}

/// Runs `source` in the frame's own window.
fn run_inside(page: &Page, source: &str) {
    run_in(page, context_of_the_frame(page), source);
}

fn run_in(page: &Page, context: u64, source: &str) {
    let result = page
        .evaluate_in(Some(context), source, &EvaluateOptions::default())
        .unwrap()
        .expect_done();
    assert!(result.exception.is_none(), "{:?}", result.exception);
    page.settle(Duration::from_secs(2));
}

#[track_caller]
fn assert_log(page: &Page, expected: &[&str]) {
    let mut log: Vec<_> = page
        .eval_to_string("log.splice(0).join('\\n')")
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    log.sort();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(log, expected);
    let errors = page.drain_errors();
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn a_page_hears_what_a_frames_script_does_to_its_node() {
    let page = page_around("<button id=b>x</button>");
    run(
        &page,
        "inner('b').addEventListener('click', (e) =>
             note('page: ' + (e.target === inner('b')) + ' ' + (e.currentTarget === inner('b'))));
         inner('b').parentNode.addEventListener('click', () => note('page: bubbled'));
         f.contentDocument.addEventListener('click', () => note('page: captured'), true);
         inner('b').ondblclick = () => note('page: handler');",
    );
    run_inside(
        &page,
        "document.getElementById('b').addEventListener('click', () => tell('frame'));
         document.getElementById('b').click();
         document.getElementById('b').dispatchEvent(new Event('dblclick'));",
    );
    assert_log(
        &page,
        &[
            "page: captured",
            "page: true true",
            "page: bubbled",
            "page: handler",
            "frame",
        ],
    );
}

#[test]
fn a_frame_hears_what_the_page_does_to_its_node() {
    let page = page_around(
        "<button id=b onclick=\"tell('attribute in ' + document.title)\">x</button><script>
            b.addEventListener('click', (e) => tell('listener ' + (e.target === b)));
            document.addEventListener('click', () => tell('document'));
            addEventListener('click', (e) => tell('window ' + (e.currentTarget === window)));
         </script>",
    );
    run(
        &page,
        "addEventListener('click', () => note('the wrong window'));
         inner('b').click();",
    );
    assert_log(
        &page,
        &[
            "attribute in child",
            "listener true",
            "document",
            "window true",
        ],
    );
}

/// The window at the end of an event's path is the one of the target's document.
#[test]
fn the_path_of_an_event_ends_at_the_nodes_own_window() {
    let page = page_around("<button id=b>x</button>");
    run(
        &page,
        "inner('b').addEventListener('click', (e) => {
             const path = e.composedPath();
             note('page window ' + (path.at(-1) === window));
             note('frame window ' + (path.at(-1) === f.contentWindow));
             note('document ' + (path.at(-2) === f.contentDocument));
         });
         inner('b').click();",
    );
    assert_log(
        &page,
        &["page window false", "frame window true", "document true"],
    );
}

/// What one window's listener decided counts for the others and for whoever
/// started the dispatch.
#[test]
fn listeners_of_two_windows_share_one_event() {
    let page = page_around(
        "<b id=a>x</b><script>
            a.addEventListener('click', (e) => { e.preventDefault(); });
            document.addEventListener('click', (e) => {
                tell('document ' + e.defaultPrevented); e.stopPropagation();
            }, true);
         </script>",
    );
    run(
        &page,
        "inner('a').addEventListener('click', () => note('stopped before'));
         note(String(inner('a').dispatchEvent(
             new MouseEvent('click', { bubbles: true, cancelable: true }))));",
    );
    assert_log(&page, &["document false", "true"]);
    run_inside(
        &page,
        "document.getElementById('a').dispatchEvent(new Event('ping', { cancelable: true }))",
    );
    run(
        &page,
        "inner('a').addEventListener('ping', (e) => e.preventDefault());",
    );
    run_inside(
        &page,
        "tell(String(document.getElementById('a').dispatchEvent(
             new Event('ping', { cancelable: true }))))",
    );
    assert_log(&page, &["false"]);
}

/// Following a link is up to the document the link is in.
#[test]
fn a_page_that_clicks_a_frames_link_moves_the_frame() {
    let page = page_around(
        "<a id=here href='#there'>x</a>
         <a id=away href=\"data:text/html,<script>parent.postMessage('arrived', '*')</script>\">x</a>
         <a id=script href=\"javascript:void(tell('script in ' + document.title))\">x</a>",
    );
    run(&page, "inner('script').click()");
    assert_log(&page, &["script in child"]);
    run(&page, "inner('away').click()");
    assert_log(&page, &["arrived"]);
    assert_eq!(page.eval_to_string("document.title").unwrap(), "page");
}

/// A driver's world has the page's inline handlers run in the page, whether or
/// not one of them ran before.
#[test]
fn a_click_from_an_isolated_world_runs_inline_handlers() {
    let page = page_around("<button id=b onclick=\"tell('frame attribute')\">x</button>");
    run(
        &page,
        "const own = document.body.appendChild(document.createElement('button'));
         own.id = 'own';
         own.setAttribute('onclick', `note('page attribute')`);",
    );
    let world = page.create_isolated_world("driver").unwrap().context_id;
    run_in(
        &page,
        world,
        "document.getElementById('own').click();
         document.getElementById('f').contentDocument.getElementById('b').click();",
    );
    assert_log(&page, &["page attribute", "frame attribute"]);
}

/// A window that starts to listen while an event is on its way hears it further
/// up the path.
#[test]
fn a_window_can_join_a_dispatch_half_way() {
    let page = page_around(
        "<b id=b>x</b><script>
            b.addEventListener('ping', () => b.dispatchEvent(new Event('join')));
         </script>",
    );
    run(
        &page,
        "inner('b').addEventListener('join', () =>
             f.contentDocument.addEventListener('ping', () => note('page joined')));",
    );
    run_inside(
        &page,
        "document.getElementById('b').dispatchEvent(new Event('ping', { bubbles: true }))",
    );
    assert_log(&page, &["page joined"]);
}

/// A sandbox without `allow-scripts` keeps the frame's markup from running,
/// whoever sets it off. What the page itself puts there is the page's script.
#[test]
fn inline_handlers_of_a_frame_without_scripts_never_run() {
    let page = load_html_page(
        "<!DOCTYPE html><body><script>const log = [];</script>\
         <iframe id=f sandbox=allow-same-origin srcdoc=\"<body onload='top.log.push(1)'\
          onfocus='top.log.push(2)'><button onclick='top.log.push(3)'>x</button>\"></iframe>",
        PageOptions::default(),
    )
    .unwrap();
    run(
        &page,
        "window.b = f.contentDocument.querySelector('button'); window.w = f.contentWindow;\
         log.push([b.onclick, w.onfocus, f.contentDocument.body.onload].join());\
         b.addEventListener('click', () => log.push('heard'));\
         b.click(); b.dispatchEvent(new MouseEvent('click'));\
         w.dispatchEvent(new Event('focus')); w.dispatchEvent(new Event('load'));\
         b.setAttribute('onclick', 'top.log.push(4)'); b.click();\
         b.onclick = () => log.push('set'); b.click();",
    );
    assert_eq!(
        page.eval_to_string("log.join('|')").unwrap(),
        ",,|heard|heard|heard|heard|set"
    );
}
