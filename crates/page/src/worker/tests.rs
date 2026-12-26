//! What only shows from the inside: that threads end, and that they end well.
//! What a script sees is in `tests/workers.rs`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::link::{Envelope, Flow, FromWorker, PageLink, Stop, ToWorker, stop_signal};
use super::*;
use crate::{PageOptions, load_html_page};

const BLOB: &str =
    "const blob = (code) => URL.createObjectURL(new Blob([code], { type: 'text/javascript' }));";

fn page() -> Page {
    let page = load_html_page(
        "<!DOCTYPE html>",
        PageOptions {
            url: Some("https://a.test/index.html".to_owned()),
            ..PageOptions::default()
        },
    )
    .expect("page");
    page.eval(BLOB).expect("evaluates");
    page
}

fn run(page: &Page, script: &str) {
    page.eval(script).expect("evaluates");
    page.settle(Duration::from_secs(5));
}

/// Runs the page until `expr` is true, for a worker that never goes idle.
fn wait_for(page: &Page, expr: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while page.eval_to_string(expr).expect("evaluates") != "true" {
        assert!(Instant::now() < deadline, "never came true: {expr}");
        page.settle(Duration::from_millis(20));
    }
}

/// Threads still holding their end of the page's flow, plus the flow's own.
fn holders(flow: &Arc<Flow>) -> usize {
    Arc::strong_count(flow)
}

/// Waits for every thread to let go of `flow`; they are only told to stop.
fn assert_all_ended(flow: &Arc<Flow>, ours: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while holders(flow) > ours {
        assert!(Instant::now() < deadline, "a worker thread is still there");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Runtimes that a worker's thread left behind when it ended, over all tests.
static RUNTIMES_LEFT: AtomicUsize = AtomicUsize::new(0);

/// Called on a worker's thread as its last act.
pub(super) fn note_runtimes_left() {
    RUNTIMES_LEFT.fetch_add(oxidepage_js::live_runtimes(), Ordering::Relaxed);
}

/// Every state a thread can be stopped in, on a page that is just dropped. Four
/// of them hold values of the worker's runtime outside it.
#[test]
fn dropping_a_page_ends_its_workers_cleanly() {
    for script in [
        "setInterval(() => {}, 1); setTimeout(() => {}, 1e6); postMessage(1)",
        "fetch('https://a.test/never'); addEventListener('message', () => {}); postMessage(1)",
        "postMessage(1); while (true) {}",
        "onmessage = () => {}; new FileReader().readAsText(new Blob(['x'])); postMessage(1)",
        "const big = new ArrayBuffer(40 << 20); postMessage(1); for (;;) postMessage(big);",
        "const big = new ArrayBuffer(40 << 20); postMessage(1);
         for (;;) try { postMessage(big); } catch {}",
        "postMessage(1)",
    ] {
        let page = page();
        let flow = Arc::clone(&page.hooks.workers.to_page);
        page.eval(&format!(
            "var got = 0; new Worker(blob(`{script}`)).onmessage = () => {{ got++; }};"
        ))
        .expect("evaluates");
        // Until the worker has really been running that script.
        wait_for(&page, "got > 0");
        let started = Instant::now();
        drop(page);
        assert!(started.elapsed() < CLOSE_JOIN_BUDGET, "{script}");
        // Joined, not merely told: the page waited for them.
        assert_eq!(Arc::strong_count(&flow), 1, "{script}");
        assert_eq!(RUNTIMES_LEFT.load(Ordering::Relaxed), 0, "{script}");
    }
}

/// A module waiting at its top level holds an evaluation promise, and is no
/// different.
#[test]
fn dropping_a_page_ends_a_module_worker_waiting_at_its_top_level() {
    let page = page();
    let flow = Arc::clone(&page.hooks.workers.to_page);
    run(
        &page,
        "var got = 0;
         new Worker(blob(`postMessage(1); await new Promise(() => {}); postMessage(2)`),
                    { type: 'module' }).onmessage = () => { got++; };",
    );
    assert_eq!(page.eval_to_string("got").expect("evaluates"), "1");
    drop(page);
    assert_eq!(holders(&flow), 1);
}

#[test]
fn navigation_ends_the_workers_of_the_old_document() {
    let page = page();
    let flow = Arc::clone(&page.hooks.workers.to_page);
    page.eval(
        "var got = 0;
         new Worker(blob('postMessage(1); while (true) {}')).onmessage = () => { got++; };",
    )
    .expect("evaluates");
    wait_for(&page, "got > 0");
    assert_eq!(page.hooks.workers.entries.borrow().len(), 1);
    page.load_html("<!DOCTYPE html><title>next</title>")
        .expect("loads");
    assert!(page.hooks.workers.entries.borrow().is_empty());
    // The table keeps one: the thread is what has to go.
    page.settle(Duration::from_secs(5));
    let ours = 2;
    assert_all_ended(&flow, ours);
}

/// The window outlives `document.open()`; the `Worker` objects, which it holds
/// on to for as long as they work, must not.
#[test]
fn a_worker_that_document_open_ended_can_be_collected() {
    let page = page();
    let flow = Arc::clone(&page.hooks.workers.to_page);
    page.eval(
        "var got = 0;
         globalThis.weak = new WeakRef(new Worker(blob('postMessage(1); while (true) {}')));
         weak.deref().onmessage = () => { got++; };",
    )
    .expect("evaluates");
    wait_for(&page, "got > 0");
    page.eval("document.open(); document.write('<title>next</title>'); document.close()")
        .expect("evaluates");
    page.settle(Duration::from_secs(5));
    assert!(page.hooks.workers.entries.borrow().is_empty());
    assert_all_ended(&flow, 2);
    page.collect_garbage();
    assert_eq!(
        page.eval_to_string("typeof weak.deref()")
            .expect("evaluates"),
        "undefined"
    );
}

#[test]
fn removing_a_frame_ends_its_workers_and_no_others() {
    let page = page();
    page.eval(
        "var mine = 0, framed = 0;
         const w = new Worker(blob('onmessage = () => postMessage(1)'));
         w.onmessage = () => { mine++; };
         const f = document.createElement('iframe');
         f.srcdoc = `<script>
             new Worker(URL.createObjectURL(new Blob(['postMessage(1); while (true) {}'])))
                 .onmessage = () => parent.postMessage('running', '*');
         </` + 'script>';
         onmessage = () => { framed++; };
         document.body.append(f);",
    )
    .expect("evaluates");
    wait_for(&page, "framed > 0");
    assert_eq!(page.hooks.workers.entries.borrow().len(), 2);
    page.eval("f.remove()").expect("evaluates");
    page.settle(Duration::from_secs(5));
    assert_eq!(page.hooks.workers.entries.borrow().len(), 1);
    run(&page, "w.postMessage(0)");
    assert_eq!(page.eval_to_string("mine").expect("evaluates"), "1");
}

/// Every way a worker can be over leaves nothing `settle` would wait for.
#[test]
fn an_ended_worker_leaves_nothing_behind() {
    let page = page();
    let flow = Arc::clone(&page.hooks.workers.to_page);
    for script in [
        "new Worker(blob('close()'))",
        "new Worker(blob('postMessage(1); close(); setInterval(() => {}, 1)'))",
        "new Worker(blob('while (true) {}')).terminate()",
        "new Worker('blob:https://a.test/gone')",
        "new Worker('ftp://a.test/w.js')",
        "new Worker(blob('import \"blob:https://a.test/gone\"'), { type: 'module' })",
    ] {
        let started = Instant::now();
        run(&page, script);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{script}: settle waited for a worker that is over"
        );
        assert!(page.is_idle(), "{script}");
        assert!(page.hooks.workers.entries.borrow().is_empty(), "{script}");
    }
    assert_all_ended(&flow, 2);
}

/// What a thread is started with, and the page's ends of it: its stop signal, its
/// inbox and what it says.
fn launch(
    worker_type: WorkerType,
    source: &str,
) -> (Launch, Stop, Sender<ToWorker>, Receiver<Envelope>) {
    let to_page = Flow::new(MAX_BYTES_TO_PAGE);
    let (stop, signal) = stop_signal(&to_page);
    let (events, received) = crossbeam_channel::unbounded();
    let (inbox, inbox_rx) = crossbeam_channel::unbounded();
    let launch = Launch {
        link: PageLink {
            worker: WorkerId(1),
            events,
            flow: to_page,
            stop: signal,
        },
        inbox: inbox_rx,
        script: Script {
            url: "https://a.test/w.js".to_owned(),
            source: source.to_owned(),
        },
        worker_type,
        name: String::new(),
        credentials: Credentials::SameOrigin,
        owner_origin: url::Origin::new_opaque(),
        is_secure_context: false,
        frame: oxidepage_base::MAIN_FRAME,
        navigator: NavigatorData::default(),
        options: RealmOptions::default(),
        blob_urls: Arc::new(oxidepage_net::BlobUrlStore::new(1024)),
    };
    (launch, stop, inbox, received)
}

/// A worker has no time limit, so its stop signal has to end whatever script of
/// its runs. Here that is the hook the engine calls with an error of its own,
/// which it made on the way to the name of one that nobody handled.
#[test]
fn a_worker_stuck_where_its_errors_are_read_can_be_stopped() {
    let (launch, stop, _inbox, received) = launch(
        WorkerType::Module,
        "import * as self from './w.js';
         delete Error.prototype.name;
         const error = new Error('unreadable');
         Object.setPrototypeOf(Error.prototype, self);
         Error.prepareStackTrace = () => { postMessage('stuck'); for (;;) {} };
         Promise.reject(error);
         await 0;
         throw 0;
         export let name = 1;",
    );
    let thread = thread::spawn(launch).expect("a thread");
    let hears = |what: fn(&FromWorker) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        std::iter::from_fn(|| received.recv_deadline(deadline).ok())
            .any(|envelope| what(&envelope.event))
    };
    assert!(hears(|event| matches!(event, FromWorker::Message(_))));
    drop(stop);
    assert!(hears(|event| matches!(event, FromWorker::Exited)));
    thread.join();
}

/// A panic in the worker's thread is the worker's end and nobody else's, with
/// live timers, handlers and a request under way.
#[test]
fn a_panic_in_the_thread_is_an_error_event() {
    let (launch, _stop, _inbox, received) = launch(
        WorkerType::Classic,
        "setInterval(() => {}, 1); onmessage = () => {}; fetch('/never');",
    );
    let thread = thread::spawn_with(launch, |worker| {
        worker.panic_in_a_task();
    })
    .expect("a thread");
    thread.join();
    let events: Vec<FromWorker> = received.try_iter().map(|envelope| envelope.event).collect();
    assert!(matches!(events.first(), Some(FromWorker::Fetch { .. })));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, FromWorker::Uncaught(error) if error.message.contains("internal error")))
    );
    assert!(matches!(events.last(), Some(FromWorker::Exited)));
}

/// What waits in the page's queue is bounded whatever it is made of, or a
/// worker could keep any amount of memory there while the page is busy.
#[test]
fn everything_a_worker_sends_is_held_back() {
    /// A tenth of what may be under way.
    const PART: &str = "const PART = 6 << 20, text = 'x'.repeat(PART);";
    for (what, code) in [
        ("message", "postMessage(new ArrayBuffer(PART))"),
        ("blob", "postMessage(new Blob([new ArrayBuffer(PART)]))"),
        // The rest of the bytes stay alive with it.
        (
            "slice of a blob",
            "postMessage(new Blob([new ArrayBuffer(PART)]).slice(0, 1))",
        ),
        (
            "request body",
            "fetch('https://a.test/', { method: 'POST', body: text })",
        ),
        (
            "header value",
            "fetch('https://a.test/', { headers: { a: text } })",
        ),
        (
            "header name",
            "fetch('https://a.test/', { headers: { [text]: 'a' } })",
        ),
        ("method", "fetch('https://a.test/', { method: text })"),
        // The line itself is cut short before it is sent; this is not.
        (
            "name of who logs",
            "({ [text]() { console.log(1); } })[text]()",
        ),
        (
            "name in a stack",
            "setTimeout({ [text]() { throw new Error('e'); } }[text])",
        ),
    ] {
        let page = page();
        run(
            &page,
            &format!(
                "globalThis.w = new Worker(blob(`onmessage = () => {{ {PART}
                     for (let i = 0; i < 30; i++) {{ {code}; }} }}`)); 0"
            ),
        );
        page.eval("w.postMessage(0)").expect("evaluates");
        // The page does not turn its loop, so nothing makes room. How long the
        // first takes tells how long to wait for another.
        let events = &page.hooks.workers.events_rx;
        let posted = Instant::now();
        while events.is_empty() {
            assert!(
                posted.elapsed() < Duration::from_secs(60),
                "{what}: nothing came"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let long_enough = Duration::from_millis(300).max(posted.elapsed() * 3);
        let mut seen = 0;
        let mut quiet = Instant::now();
        while quiet.elapsed() < long_enough {
            if events.len() != seen {
                seen = events.len();
                quiet = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!((1..=11).contains(&seen), "{what}: {seen} events under way");
    }
}
