//! Pages that change at random while they are animated (ADR-0061).
//!
//! What an animation belongs to may be freed, or be in another document, at any moment
//! between two looks at it. Tests of single cases did not show what these did at once.
//! The changes follow from the seed, and when they come from the clock, so a failure is
//! not the same one every time. The thread that fails is named after its seed.

use std::thread::Builder;
use std::time::{Duration, Instant};

use oxidepage_page::{Page, PageOptions, load_html_page};

const PAGE: &str = include_str!("random_animated_page.html");

const THREADS: u32 = 4;
const PAGES_OF_A_THREAD: u32 = 4;
/// How often a page changes, once to three times each.
const STEPS: u32 = 150;
/// The time between two changes that no event has asked for, in ms.
const INTERVALS: [u32; 4] = [1, 4, 9, 20];

/// A machine may be slow, but not that slow.
const DEADLINE: Duration = Duration::from_secs(120);

fn s(page: &Page, expr: &str) -> String {
    page.eval_to_string(expr).unwrap()
}

fn run(seed: u32) {
    let interval = INTERVALS[seed as usize % INTERVALS.len()];
    let html = PAGE
        .replace("= SEED", &format!("= {seed}"))
        .replace(">= STEPS", &format!(">= {STEPS}"))
        .replace(", INTERVAL)", &format!(", {interval})"));
    let page = load_html_page(&html, PageOptions::default()).unwrap();
    let start = Instant::now();
    while s(&page, "steps") != STEPS.to_string() {
        assert!(
            start.elapsed() < DEADLINE,
            "after {} steps",
            s(&page, "steps")
        );
        page.settle(Duration::from_millis(50));
    }
    assert_eq!(s(&page, "errors.join('\\n')"), "");
    assert_eq!(s(&page, "events > 0"), "true");
    assert_eq!(
        s(&page, "remains()"),
        "",
        "opacities that an animation has left"
    );
}

#[test]
fn a_page_may_change_in_any_way_while_it_is_animated() {
    let threads: Vec<_> = (0..THREADS)
        .map(|thread| {
            let seeds = (0..PAGES_OF_A_THREAD).map(move |page| 1 + thread + page * THREADS);
            let pages = move || {
                for seed in seeds {
                    let page = Builder::new().name(format!("seed {seed}"));
                    let page = page.spawn(move || run(seed)).unwrap();
                    page.join().expect("a page has failed");
                }
            };
            std::thread::spawn(pages)
        })
        .collect();
    for thread in threads {
        thread.join().expect("a page has failed");
    }
}
