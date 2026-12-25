//! What becomes of a page whose document gets no window (ADR-0053). It takes a
//! limit that nothing outside this crate can change once the page exists; how a
//! window ordinarily ends is in `tests/window_lifetime.rs`.

use std::time::Duration;

use super::*;

fn page() -> Page {
    let page = Page::new(PageOptions {
        url: Some("http://page.test/".into()),
        ..PageOptions::default()
    })
    .expect("page");
    page.load_html("<p id=old></p><script>setInterval(() => { document.title += 1 }, 1)</script>")
        .expect("load");
    page.create_isolated_world("utility").expect("world");
    drop(page.drain_navigation_events());
    page
}

#[test]
fn a_document_that_gets_no_runtime_never_replaces_the_old_one() {
    let mut page = page();
    page.realm_options.memory_limit = Some(1);
    assert!(page.load_html("<p id=new>").is_err());
    assert_eq!(page.eval_to_string("old.id").unwrap(), "old");
    assert_eq!(page.worlds().len(), 2);
    assert!(page.drain_navigation_events().is_empty());
}

/// There is room for a runtime, which is made while the old document still
/// stands, but not for a window in it.
#[test]
fn a_document_that_gets_no_window_runs_nothing_and_neither_does_the_old_one() {
    let mut page = page();
    let limits = page.realm_options;
    page.realm_options.memory_limit = Some(400_000);
    assert!(
        page.load_html("<script>document.title = 'ran'</script>")
            .is_err()
    );
    let last = page.drain_navigation_events().pop().expect("an event");
    assert_eq!(last.kind, NavigationEventKind::Failed);

    // Whatever an embedder does next finds a page, if an empty one.
    assert!(page.eval("document").is_err());
    assert_eq!(page.eval_to_string("1 + 1").unwrap(), "2");
    assert_eq!(page.worlds().len(), 1);
    page.add_binding("tell")
        .expect("a function is all it takes");
    page.dispatch_mouse(MouseInput {
        kind: MouseEventKind::Down,
        x: 1.0,
        y: 1.0,
        button: 0,
        buttons: 1,
        modifiers: Modifiers::default(),
        click_count: 1,
    });
    page.collect_garbage();
    page.settle(Duration::from_millis(30));
    drop(page.display_list());
    assert!(page.is_idle(), "the old document's interval still runs");

    page.realm_options = limits;
    page.load_html("<p id=new>").expect("there is room again");
    assert_eq!(
        page.eval_to_string("typeof window.old + document.querySelector('p').id")
            .unwrap(),
        "undefinednew"
    );
}
