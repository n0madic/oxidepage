//! `Intl` as a page sees it (ADR-0062).
//!
//! `intl/cases.js` asks for what pages ask for in the languages most of them are
//! in, and `intl/node.txt` is what node says to that. Whether the interface is
//! that of ECMA-402 is for `cargo xtask test262` to say.
//!
//! What a page sees in a build without `Intl` is in `page.rs`.
#![cfg(feature = "intl")]

use std::time::Duration;

use oxidepage_page::{EvaluateOptions, Page, PageOptions, load_html_page};

const CASES: &str = include_str!("intl/cases.js");
const NODE: &str = include_str!("intl/node.txt");

/// Where we say something else, and why.
const DIFFERENT: [(&str, &str); 5] = [
    // CLDR joins these with a comma of its own, `،`. ICU's table has not got it
    // everywhere.
    (
        "fa-IR\tdate\t{\"dateStyle\":\"full\",\"timeStyle\":\"long\"}",
        "۱۴۰۲ اسفند ۱۵, سه‌شنبه، ساعت ۱۵:۰۷:۰۹ (<200e>+۱ گرینویچ)",
    ),
    (
        "fa-IR\tdate\t{\"dateStyle\":\"medium\",\"timeStyle\":\"short\"}",
        "۱۵ اسفند ۱۴۰۲،<200f> ۱۵:۰۷",
    ),
    (
        "fa-IR\tdate\t{\"dateStyle\":\"short\",\"timeStyle\":\"medium\"}",
        "۱۴۰۲/۱۲/۱۵،<200f> ۱۵:۰۷:۰۹",
    ),
    // The hyphen that no line ends at, as CLDR has it.
    ("he-IL\tconjunction", "A ו‑B\tA, B ו‑C"),
    // Another dictionary: `はま|だ` is a mistake of ICU4X's.
    (
        "ja\tword",
        "[吾輩]|[は]|[猫]|[で]|[ある]|。|[名前]|[はま]|[だ]|[無い]|。",
    ),
];

fn page_with(html: &str, options: PageOptions) -> Page {
    load_html_page(html, options).expect("page")
}

fn page() -> Page {
    page_with("<!DOCTYPE html>", PageOptions::default())
}

fn eval(page: &Page, source: &str) -> String {
    page.eval_to_string(source)
        .unwrap_or_else(|error| panic!("{source}\n{error}"))
}

/// Whether a case goes by data that this build was made without.
fn is_left_out(case: &str) -> bool {
    let is_name = case.contains(r#""currencyDisplay":"name""#);
    let is_words = ["ja\tword", "th\tword", "zh\tword"]
        .iter()
        .any(|words| case.starts_with(words));
    (is_name && !cfg!(feature = "intl-currency-names"))
        || (is_words && !cfg!(feature = "intl-words"))
}

#[test]
fn a_page_reads_what_browsers_show() {
    let ours = eval(&page(), CASES);
    let mut different = Vec::new();
    for (ours, node) in ours.lines().zip(NODE.lines()) {
        if ours != node && !is_left_out(node) {
            different.push((ours, node));
        }
    }
    assert_eq!(ours.lines().count(), NODE.lines().count());
    let known: Vec<_> = DIFFERENT
        .iter()
        .filter(|(case, _)| !is_left_out(case))
        .map(|(case, answer)| format!("{case}\t{answer}"))
        .collect();
    let ours: Vec<_> = different.iter().map(|(ours, _)| *ours).collect();
    assert_eq!(ours, known, "of (ours, node's): {different:#?}");
}

#[test]
fn what_the_language_had_already_goes_by_the_locale() {
    let page = page();
    for (source, expected) in [
        ("(1234567.891).toLocaleString('de-DE')", "1.234.567,891"),
        (
            "123456789012345678901n.toLocaleString('fr')",
            "123\u{202f}456\u{202f}789\u{202f}012\u{202f}345\u{202f}678\u{202f}901",
        ),
        (
            "[1234.5, new Date(0)].toLocaleString('de-DE', { timeZone: 'UTC' })",
            "1.234,5,1.1.1970, 00:00:00",
        ),
        (
            "new Float32Array([0.5, 1000]).toLocaleString('uk')",
            "0,5,1\u{a0}000",
        ),
        (
            "new Date(0).toLocaleDateString('ja-JP', { timeZone: 'Asia/Tokyo' })",
            "1970/1/1",
        ),
        (
            "new Date(0).toLocaleTimeString('en-US', { timeZone: 'Asia/Kolkata' })",
            "5:30:00 AM",
        ),
        (
            "['z', 'ä', 'a'].sort((a, b) => a.localeCompare(b, 'sv')).join('')",
            "azä",
        ),
        (
            "['z', 'ä', 'a'].sort((a, b) => a.localeCompare(b, 'de')).join('')",
            "aäz",
        ),
        ("'istanbul'.toLocaleUpperCase('tr')", "İSTANBUL"),
        ("new Date(NaN).toLocaleString()", "Invalid Date"),
    ] {
        assert_eq!(eval(&page, source), expected, "{source}");
    }
}

/// What a build without a part of the data says instead.
#[test]
fn what_was_left_out_has_a_plain_answer() {
    let page = page();
    let name =
        "(5).toLocaleString('en', { style: 'currency', currency: 'USD', currencyDisplay: 'name' })";
    let words = "[...new Intl.Segmenter('ja', { granularity: 'word' }).segment('吾輩は猫')]
        .map(({ segment }) => segment).join('|')";
    assert_eq!(
        eval(&page, name),
        if cfg!(feature = "intl-currency-names") {
            "5.00 US dollars"
        } else {
            "5.00 USD"
        }
    );
    assert_eq!(
        eval(&page, words),
        if cfg!(feature = "intl-words") {
            "吾輩|は|猫"
        } else {
            "吾|輩|は|猫"
        }
    );
}

/// An option of the standard that is not done must not be passed over in
/// silence, and what is missing altogether can be seen to be.
#[test]
fn what_is_missing_says_so() {
    let page = page();
    let error = |source: &str| {
        let source = format!("try {{ {source}; 'no error' }} catch (e) {{ e.name }}");
        eval(&page, &source)
    };
    assert_eq!(
        error("new Intl.NumberFormat('en', { style: 'unit', unit: 'liter' })"),
        "RangeError"
    );
    assert_eq!(
        error("(1).toLocaleString('en', { style: 'currency', currency: '€' })"),
        "RangeError"
    );
    assert_eq!(
        error("new Intl.DateTimeFormat('en', { timeZone: 'Mars/Base' })"),
        "RangeError"
    );
    assert_eq!(error("new Intl.Collator('no_such')"), "RangeError");
    assert_eq!(
        eval(
            &page,
            "[typeof Intl.DisplayNames, typeof Intl.DurationFormat].join()"
        ),
        "undefined,undefined"
    );
    assert_eq!(
        eval(
            &page,
            "Intl.PluralRules.supportedLocalesOf(['tlh', 'uk']).join()"
        ),
        "uk"
    );
}

#[test]
fn numbers_and_years_have_no_end_but_one() {
    let page = page();
    let digits = |count: usize| {
        eval(
            &page,
            &format!(
                "try {{ (10n ** {count}n).toLocaleString('en', {{ useGrouping: false }}).length }}
                 catch (e) {{ e.name }}"
            ),
        )
    };
    assert_eq!(digits(20_000), "20001");
    assert_eq!(digits(40_000), "RangeError");
    // The rules of a zone repeat with the calendar, summer time included.
    let options = "{ timeZone: 'Europe/Berlin', dateStyle: 'medium', timeStyle: 'long' }";
    let date = |month: u32| {
        eval(
            &page,
            &format!(
                "new Date(Date.UTC(20000, {month}, 1, 12)).toLocaleString('en-US', {options})"
            ),
        )
    };
    assert_eq!(date(0), "Jan 1, 20000, 1:00:00 PM GMT+1");
    assert_eq!(date(6), "Jul 1, 20000, 2:00:00 PM GMT+2");
}

/// What a driver sets as the language of the page is what it writes in, from
/// then on.
#[test]
fn the_default_locale_is_that_of_navigator() {
    let page = page();
    assert_eq!(eval(&page, "(1234.5).toLocaleString()"), "1,234.5");
    page.set_languages(vec!["de-CH".to_owned(), "en".to_owned()])
        .expect("set");
    assert_eq!(eval(&page, "navigator.language"), "de-CH");
    assert_eq!(eval(&page, "(1234.5).toLocaleString()"), "1'234.5");
    assert_eq!(
        eval(&page, "new Intl.DateTimeFormat().resolvedOptions().locale"),
        "de-CH"
    );
}

/// Every window has an `Intl` of its own, and so do the worlds of a driver and
/// the workers; the language is that of `navigator` in all of them.
#[test]
fn every_kind_of_global_has_it() {
    const ASK: &str = "[new Intl.NumberFormat().resolvedOptions().locale, \
                        (1234.5).toLocaleString(), \
                        new Intl.DateTimeFormat().resolvedOptions().timeZone].join(' ')";
    let options = PageOptions {
        url: Some("https://a.test/index.html".to_owned()),
        ..PageOptions::default()
    };
    let page = page_with("<!DOCTYPE html><iframe srcdoc='<p>'></iframe>", options);
    page.settle(Duration::from_secs(5));
    let here = eval(&page, ASK);
    let language = eval(&page, "navigator.language");
    assert!(here.starts_with(&format!("{language} 1,234.5 ")), "{here}");

    assert_eq!(eval(&page, &format!("frames[0].eval(`{ASK}`)")), here);
    assert_eq!(eval(&page, "frames[0].Intl === Intl"), "false");
    assert_eq!(
        eval(
            &page,
            "new frames[0].Intl.Collator() instanceof Intl.Collator"
        ),
        "false"
    );

    let world = page.create_isolated_world("driver").expect("a world");
    let answer = page
        .evaluate_in(Some(world.context_id), ASK, &EvaluateOptions::default())
        .expect("the world is there")
        .expect_done();
    assert_eq!(answer.result.value_json, Some(format!("\"{here}\"")));

    eval(
        &page,
        &format!(
            "var said; const worker = new Worker(URL.createObjectURL(new Blob([`postMessage({ASK})`])));
             worker.onmessage = (event) => said = event.data; 0"
        ),
    );
    page.settle(Duration::from_secs(20));
    assert_eq!(eval(&page, "said"), here);
}

/// The names are there from the start, and what is behind them is loaded by the
/// first use: by then a page may have changed whatever it could.
#[test]
fn a_page_cannot_come_between() {
    let page = page();
    eval(
        &page,
        "globalThis.called = [];
         const spy = (name) => ({ __proto__: null, configurable: true, get() { called.push(name); }, set() { called.push(name); } });
         for (const name of ['locale', 'style', 'type', 'value', 'get', '0', 'number', 'compare'])
             Object.defineProperty(Object.prototype, name, spy(name));
         Object.defineProperty(Array.prototype, '1', spy('1'));
         String.prototype.split = Array.prototype.push = Map.prototype.get = WeakMap.prototype.get
             = () => { called.push('method'); };
         Array.prototype[Symbol.iterator] = () => { called.push('iterator'); }; 0",
    );
    // Reading an option goes by its prototype, so the options have none.
    assert_eq!(
        eval(
            &page,
            "const plain = { __proto__: null };
             const number = new Intl.NumberFormat('de', plain).formatToParts(1234.5);
             const text = new Intl.DateTimeFormat('de', { __proto__: null, timeZone: 'UTC' }).format(0);
             const order = new Intl.Collator('de', plain).compare('a', 'b');
             [number.length, number[0].value, number[1].type, text, order, called.length].join('|')"
        ),
        "5|1|group|1.1.1970|-1|0"
    );
}

/// The functions of `Intl` are in the program and not of the page, so the text
/// of the scripts they are written in is not for it.
#[test]
fn the_functions_look_like_those_of_an_engine() {
    let page = page();
    for name in [
        "Intl.NumberFormat",
        "Intl.Locale",
        "Intl.Collator.prototype.resolvedOptions",
        "Number.prototype.toLocaleString",
        "String.prototype.localeCompare",
    ] {
        let source = eval(&page, &format!("String({name})"));
        assert!(source.contains("[native code]"), "{name}: {source}");
    }
}
