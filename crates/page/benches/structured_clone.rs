//! Realm creation, page start-up and structured clone (ADR-0049).
//!
//! `realm_start` is the number to watch when `bootstrap.js` grows: every realm
//! loads and runs the script, so an `<iframe>` or a worker pays for it again.
//! Only the first realm of a process compiles it (ADR-0051), which no bench in
//! a loop shows.

use std::time::Duration;

use criterion::{Criterion, criterion_group, criterion_main};
use oxidepage_page::{Page, PageOptions, load_html_page};

/// Objects in the large value.
const OBJECTS: usize = 20_000;

fn bench_page_start(c: &mut Criterion) {
    c.bench_function("page_start", |b| {
        b.iter(|| {
            load_html_page("<!DOCTYPE html><body>x</body>", PageOptions::default()).expect("load")
        });
    });
}

/// One more browsing context: a realm with its bindings, plus the frame's own
/// style and layout engines.
fn bench_realm_start(c: &mut Criterion) {
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    c.bench_function("realm_start", |b| {
        b.iter(|| {
            page.eval_to_string(
                "(() => { const f = document.createElement('iframe'); \
                 document.body.appendChild(f); \
                 const alive = f.contentWindow !== null; f.remove(); return alive; })()",
            )
            .map(|alive| assert_eq!(alive, "true", "the frame got no realm"))
            .expect("eval");
            // Removal is a queued task: without a turn of the loop the frames
            // pile up to the page's cap and the bench measures refusals.
            page.run_until_stalled();
        });
    });
}

fn clone_page() -> Page {
    let page = load_html_page(
        "<!DOCTYPE html><body><script>\
         window.received = 0;\
         addEventListener('message', (e) => { received += e.data === undefined ? 0 : 1; });\
         </script></body>",
        PageOptions::default(),
    )
    .expect("load");
    page.eval_to_string(&format!(
        "window.big = Array.from({{ length: {OBJECTS} }}, \
           (_, i) => ({{ id: i, name: 'item ' + i, on: i % 2 === 0 }})); 'ok'"
    ))
    .expect("init");
    page
}

fn bench_clone(c: &mut Criterion) {
    let page = clone_page();
    c.bench_function("structured_clone_20k_objects", |b| {
        b.iter(|| {
            page.eval_to_string("structuredClone(big).length")
                .expect("eval")
        });
    });
    c.bench_function("post_message_small", |b| {
        b.iter(|| {
            page.eval_to_string("postMessage({ id: 1, name: 'x' }, '*'); 'ok'")
                .expect("eval");
            page.settle(Duration::from_secs(1));
        });
    });
    c.bench_function("post_message_20k_objects", |b| {
        b.iter(|| {
            page.eval_to_string("postMessage(big, '*'); 'ok'")
                .expect("eval");
            page.settle(Duration::from_secs(5));
        });
    });
    c.bench_function("blob_from_1mb_buffer", |b| {
        b.iter(|| {
            page.eval_to_string("new Blob([new Uint8Array(1048576)]).size")
                .expect("eval")
        });
    });
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(30)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3));
    targets = bench_page_start, bench_realm_start, bench_clone
}
criterion_main!(benches);
