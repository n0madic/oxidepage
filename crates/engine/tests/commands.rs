//! When a command answers (ADR-0056): once its script has returned and what a
//! browser does at once is done, however much the page has left to do.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::test_options;
use oxidepage_engine::page_api::{
    EvaluateOptions, KeyEvent, KeyEventKind, Modifiers, MouseEventKind, MouseInput, Page,
};
use oxidepage_engine::{
    Browser, NavigationOutcome, NavigationTarget, NewPageOptions, PageHandle, WaitUntil,
};

/// Three intervals of 5 ms with 20 ms of work each: a task is always ready.
const NEVER_RESTS: &str = "globalThis.turns = 0;
    for (let i = 0; i < 3; i++) setInterval(() => {
        turns++;
        const end = performance.now() + 20;
        while (performance.now() < end);
    }, 5);";

/// Far more than an answer takes, and far less than the 30 s a command used to
/// wait for such a page.
const PROMPT: Duration = Duration::from_secs(5);

fn page_with(html: &str) -> (Browser, PageHandle) {
    let browser = Browser::new(test_options()).expect("browser");
    let page = browser
        .default_context()
        .new_page(NewPageOptions::default())
        .unwrap();
    page.set_content(html).unwrap().unwrap();
    (browser, page)
}

/// `source`'s value as JSON, through the command a driver uses.
fn evaluate(page: &Page, source: &str) -> String {
    let result = page
        .evaluate(source, &EvaluateOptions::default())
        .expect_done();
    assert!(result.exception.is_none(), "{source}: {result:?}");
    result.result.value_json.unwrap_or_default()
}

fn prompt<T>(what: &str, command: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let answer = command();
    let took = started.elapsed();
    assert!(took < PROMPT, "{what} took {took:?}");
    answer
}

#[test]
fn a_page_that_never_rests_answers() {
    let (_browser, page) = page_with("<body style='margin:0'><input id=i autofocus>");
    prompt("the evaluation that starts it", || {
        page.with(|page| evaluate(page, NEVER_RESTS)).unwrap()
    });
    // Until the intervals are at work.
    std::thread::sleep(Duration::from_millis(100));

    prompt("evaluate", || {
        page.with(|page| evaluate(page, "turns")).unwrap()
    });
    prompt("callFunctionOn", || {
        page.call_function_on(
            String::from("function () { return turns; }"),
            None,
            None,
            Vec::new(),
            EvaluateOptions::default(),
        )
        .unwrap()
        .unwrap()
    });
    prompt("a mouse event", || {
        page.dispatch_mouse(MouseInput {
            kind: MouseEventKind::Move,
            x: 5.0,
            y: 5.0,
            button: 0,
            buttons: 0,
            modifiers: Modifiers::default(),
            click_count: 0,
        })
        .unwrap();
    });
    prompt("a key", || {
        page.dispatch_key(KeyEvent {
            kind: KeyEventKind::Down,
            key: String::from("a"),
            modifiers: Modifiers::default(),
            repeat: false,
            text: None,
            code: None,
            location: 0,
        })
        .unwrap();
    });
    prompt("inserted text", || {
        page.insert_text(String::from("x")).unwrap();
    });
}

/// The first command after a navigation, too: the tasks of the new document do
/// not come before it.
#[test]
fn a_document_that_never_rests_answers_once_it_is_parsed() {
    let (_browser, page) = page_with("");
    let url = format!(
        // The intervals are due before the parser is done.
        "data:text/html,<title>busy</title><script>{}
         {{ const end = performance.now() %2B 50; while (performance.now() < end); }}</script>",
        NEVER_RESTS.replace('\n', " ").replace('+', "%2B")
    );
    let outcome = page.start_navigation(NavigationTarget::Url(url)).unwrap();
    assert!(
        matches!(outcome, NavigationOutcome::Committed),
        "{outcome:?}"
    );
    let title = prompt("the first evaluation", || {
        page.eval_to_string("document.title").unwrap().unwrap()
    });
    assert_eq!(title, "busy");
}

/// What a browser has done by the time the script returns is done when the
/// command answers; its tasks are not. Both in one job, so that no turn of the
/// loop comes between the two.
#[test]
fn a_command_answers_with_everything_synchronous_done() {
    let (_browser, page) = page_with("<iframe id=f></iframe>");
    let seen = page
        .with(|page| {
            evaluate(
                page,
                "globalThis.seen = [];
                 setTimeout(() => seen.push('timer'), 0);
                 Promise.resolve().then(() => seen.push('microtask'));
                 customElements.define('x-e', class extends HTMLElement {
                   connectedCallback() { seen.push('element'); }
                 });
                 document.body.append(document.createElement('x-e'));
                 const second = document.createElement('script');
                 second.text = 'seen.push(\"second script\")';
                 const first = document.createElement('script');
                 first.text = 'seen.push(\"script\"); document.body.append(second)';
                 document.body.append(first);
                 location.hash = 'here';
                 const written = document.getElementById('f').contentDocument;
                 written.open(); written.write('<p>frame'); written.close(); 0",
            );
            evaluate(
                page,
                "[seen.sort().join(), location.hash,
                  document.getElementById('f').contentDocument.body.textContent].join(' ')",
            )
        })
        .unwrap();
    assert_eq!(
        seen.trim_matches('"'),
        "element,microtask,script,second script #here frame"
    );
    // The timer had its turn after the command.
    page.settle(Duration::from_secs(1)).unwrap();
    assert_eq!(
        page.eval_to_string("seen.includes('timer')")
            .unwrap()
            .unwrap(),
        "true"
    );

    let written = page
        .with(|page| {
            evaluate(
                page,
                "document.open(); document.write('<title>new</title><p id=p>text'); \
                 document.close(); 0",
            );
            evaluate(
                page,
                "document.title + document.getElementById('p').textContent",
            )
        })
        .unwrap();
    assert_eq!(written.trim_matches('"'), "newtext");
}

/// A navigation is a task: the evaluation that asked for it answers first, and
/// input does not, because nothing tells a driver that its click has started
/// one.
#[test]
fn only_input_waits_for_the_navigation_it_started() {
    let html = "<title>old</title><body style='margin:0'>
        <a href='data:text/html,<title>new</title>' style='display:block;height:50px'>go</a>";
    let (_browser, page) = page_with(html);
    let title = page
        .with(|page| {
            evaluate(page, "document.querySelector('a').click()");
            evaluate(page, "document.title")
        })
        .unwrap();
    assert_eq!(title.trim_matches('"'), "old");
    // One sent after the answer finds the new document: the loop performs a
    // queued navigation before it takes a command.
    assert_eq!(
        page.eval_to_string("document.title").unwrap().unwrap(),
        "new"
    );

    page.set_content(html).unwrap().unwrap();
    let title = page
        .with(|page| {
            for kind in [MouseEventKind::Down, MouseEventKind::Up] {
                page.dispatch_mouse(MouseInput {
                    kind,
                    x: 10.0,
                    y: 10.0,
                    button: 0,
                    buttons: u16::from(kind == MouseEventKind::Down),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                });
            }
            evaluate(page, "document.title")
        })
        .unwrap();
    assert_eq!(title.trim_matches('"'), "new");
}

/// A command no longer runs the page's tasks, so a driver that always has the
/// next one ready must not keep them from running.
///
/// Counted in tasks, not in time: before the fix there is not one, however long
/// the flood goes on.
#[test]
fn a_flood_of_commands_leaves_the_page_its_turn() {
    const TICKS: usize = 20;
    let (_browser, page) = page_with("");
    page.eval_to_string("globalThis.ticks = 0; setInterval(() => ticks++, 1); 0")
        .unwrap()
        .unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Several, so that one is always waiting while another runs.
        for _ in 0..4 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    page.with(|page| {
                        evaluate(
                            page,
                            "{ const end = performance.now() + 2; while (performance.now() < end); }",
                        );
                    })
                    .unwrap();
                }
            });
        }
        let started = Instant::now();
        let mut ticks = 0;
        while ticks < TICKS && started.elapsed() < Duration::from_secs(20) {
            ticks = page
                .with(|page| evaluate(page, "ticks"))
                .unwrap()
                .parse()
                .unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        assert!(ticks >= TICKS, "{ticks} ticks in {:?}", started.elapsed());
    });
}

/// A pause stops the page, not the driver (ADR-0034 D3): both commands answer,
/// and what the click started waits for the page to go on.
#[test]
fn a_suspended_page_answers_and_does_not_navigate() {
    let (_browser, page) = page_with(
        "<title>old</title><body style='margin:0'>
         <a href='data:text/html,<title>new</title>' style='display:block;height:50px'>go</a>",
    );
    page.suspend().unwrap();
    prompt("evaluate", || {
        page.with(|page| evaluate(page, "location.hash = 'here'; 0"))
            .unwrap()
    });
    prompt("a click", || {
        for kind in [MouseEventKind::Down, MouseEventKind::Up] {
            page.dispatch_mouse(MouseInput {
                kind,
                x: 10.0,
                y: 10.0,
                button: 0,
                buttons: u16::from(kind == MouseEventKind::Down),
                modifiers: Modifiers::default(),
                click_count: 1,
            })
            .unwrap();
        }
    });
    assert_eq!(
        page.eval_to_string("document.title").unwrap().unwrap(),
        "old"
    );
    page.resume().unwrap();
    page.settle(Duration::from_secs(5)).unwrap();
    assert_eq!(
        page.eval_to_string("document.title").unwrap().unwrap(),
        "new"
    );
}

#[test]
fn a_waiting_load_is_not_cut_short() {
    // `WaitUntil::Load` promises the whole load, busy page or not.
    let (_browser, page) = page_with("");
    page.navigate(
        "data:text/html,<script>setTimeout(() => document.title = 'timer', 0)</script>",
        WaitUntil::Load,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        page.with(|page| evaluate(page, "document.readyState"))
            .unwrap()
            .trim_matches('"'),
        "complete"
    );
}

/// Only the parser's wait is cut short. `settle` promises a page with nothing
/// left to do, and a chain of messages is something to do.
#[test]
fn settle_runs_a_long_chain_of_tasks_to_its_end() {
    let (_browser, page) = page_with("");
    page.with(|page| {
        evaluate(
            page,
            "globalThis.hops = 0;
             onmessage = () => {
                 const end = performance.now() + 1;
                 while (performance.now() < end);
                 if (++hops < 400) postMessage(0, '*');
             };
             postMessage(0, '*'); 0",
        )
    })
    .unwrap();
    page.settle(Duration::from_secs(20)).unwrap();
    assert_eq!(page.eval_to_string("hops").unwrap().unwrap(), "400");
}
