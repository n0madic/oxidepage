//! `integrity` on what a page loads (ADR-0059): a script, a style sheet or a
//! `fetch()` whose response is not the expected one never gets to the page.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use oxidepage_net::ResourcePolicy;
use oxidepage_page::{Page, PageOptions, load_html_page};

const BUDGET: Duration = Duration::from_secs(5);

/// A script that logs `ran`, its hash and that of something else.
const SCRIPT: &str = "data:text/javascript,top.log.push('ran')";
const RAN: &str = "sha256-b6NsUO3d2zu5LwNPZIGlt/dUJGGnKtk03PmJod0nfqA=";
const OTHER: &str = "sha384-doesnotmatch";

const START: &str = "<!DOCTYPE html><script>
    var log = [];
    var told = (event) => log.push(event.type);
</script>";

fn load(html: &str) -> Page {
    let page = load_html_page(&format!("{START}{html}"), PageOptions::default()).unwrap();
    page.settle(BUDGET);
    page
}

fn log(page: &Page) -> String {
    page.settle(BUDGET);
    page.eval_to_string("log.splice(0).join(' | ')").unwrap()
}

fn reported(page: &Page) -> String {
    let errors: Vec<String> = page
        .drain_errors()
        .into_iter()
        .map(|error| error.message)
        .collect();
    errors.join("\n")
}

#[test]
fn a_script_runs_if_it_is_the_expected_one() {
    for attributes in ["", "defer", "async", "type=module", "type=module async"] {
        for (integrity, expected) in [
            ("", "ran | load"),
            (RAN, "ran | load"),
            (OTHER, "error"),
            (&format!("{RAN} {OTHER}"), "error"),
            (&format!("{OTHER}?{RAN}"), "error"),
            ("sha1-doesnotmatch", "ran | load"),
        ] {
            let tag = format!(
                "<script {attributes} src=\"{SCRIPT}\" integrity='{integrity}'
                    onload=top.told(event) onerror=top.told(event)></script>"
            );
            let page = load(&tag);
            assert_eq!(log(&page), expected, "{attributes} {integrity}");
            let page = load(&format!(
                "<iframe srcdoc=\"{}\"></iframe>",
                tag.replace('"', "&quot;")
            ));
            assert_eq!(log(&page), expected, "in a frame: {attributes} {integrity}");
        }
        let page = load("");
        page.eval_to_string(&format!(
            "const s = document.createElement('script');
             s.type = {:?};
             s.src = {SCRIPT:?};
             s.integrity = {OTHER:?};
             s.onload = s.onerror = told;
             document.head.append(s);
             s.integrity = ''",
            if attributes.contains("module") {
                "module"
            } else {
                ""
            }
        ))
        .unwrap();
        assert_eq!(log(&page), "error", "inserted: {attributes}");
    }
}

/// Why it did not run is for whoever drives the page, and an inline script has
/// nothing to be checked.
#[test]
fn only_the_driver_is_told_why() {
    let page = load(&format!(
        "<script>onerror = (message) => log.push(message)</script>
         <script src=\"{SCRIPT}\" integrity={OTHER} onerror='log.push(event.message)'></script>
         <script integrity={OTHER}>log.push('inline')</script>
         <script type=module integrity={OTHER}>log.push('module')</script>"
    ));
    assert_eq!(log(&page), " | inline | module");
    let reported = reported(&page);
    assert!(reported.contains("the expected hash"), "{reported}");
}

/// What a module imports is not what its tag describes.
#[test]
fn the_imports_of_a_module_are_not_checked() {
    let page = load(
        "<script type=module onload=told(event)
            src=\"data:text/javascript,import 'data:text/javascript,top.log.push(1)'\"
            integrity=sha256-iCmi+boPpUoeXmBf0kTTbyEO7JmOhZfC6RCj9t34Ulk=></script>",
    );
    assert_eq!(log(&page), "1 | load");
}

#[test]
fn a_style_sheet_applies_if_it_is_the_expected_one() {
    const GREEN: &str = "sha256-N0UkUL/Sf88/FQj7pihopUaI2rfuaJAoRYFutBQygRk=";
    for (integrity, expected) in [
        ("", "load | rgb(0, 128, 0)"),
        (GREEN, "load | rgb(0, 128, 0)"),
        (OTHER, "error | rgb(0, 0, 0)"),
    ] {
        let page = load(&format!(
            "<link rel=stylesheet href='data:text/css,body{{color:green}}'
                integrity='{integrity}' onload=told(event) onerror=told(event)>
             <body><script type=module>log.push(getComputedStyle(document.body).color)</script>"
        ));
        assert_eq!(log(&page), expected, "{integrity}");
    }
}

#[test]
fn fetch_rejects_what_is_not_the_expected_response() {
    let page = load("");
    for (arguments, expected) in [
        ("'data:,x', { integrity: EXPECTED }", "x"),
        (
            "'data:,y', { integrity: EXPECTED }",
            "TypeError: Failed to fetch",
        ),
        ("'data:,y', { integrity: '' }", "y"),
        ("new Request('data:,x', { integrity: EXPECTED })", "x"),
        (
            "new Request('data:,y', { integrity: EXPECTED })",
            "TypeError: Failed to fetch",
        ),
        // One that is given counts, one that is not leaves the other in place.
        (
            "new Request('data:,y', { integrity: EXPECTED }), { method: 'GET' }",
            "TypeError: Failed to fetch",
        ),
        (
            "new Request('data:,y', { integrity: EXPECTED }), { integrity: '' }",
            "y",
        ),
        // It is made a string, and is not left out when that goes wrong.
        (
            "'data:,x', { integrity: { toString: () => EXPECTED } }",
            "x",
        ),
        (
            "'data:,y', { integrity: { toString: () => EXPECTED } }",
            "TypeError: Failed to fetch",
        ),
        (
            "new Request('data:,y', { integrity: { toString: () => EXPECTED } })",
            "TypeError: Failed to fetch",
        ),
        ("'data:,x', { get integrity() { throw 'mine' } }", "mine"),
        (
            "new Request('data:,x', { get integrity() { throw 'mine' } })",
            "mine",
        ),
    ] {
        page.eval_to_string(&format!(
            "{{
                const EXPECTED = 'sha256-LXEWQrcmsEQBYnyp+6wy9chTD7GQPMTbAiWHF5IaSIE=';
                (async () => fetch({arguments}))().then((r) => r.text())
                    .then((text) => log.push(text), (error) => log.push(String(error)));
             }}"
        ))
        .unwrap();
        assert_eq!(log(&page), expected, "{arguments}");
    }
}

/// The attribute, as the property gives it.
#[test]
fn integrity_is_an_attribute() {
    let page = load("");
    for tag in ["script", "link"] {
        let value = page
            .eval_to_string(&format!(
                "{{
                    const e = document.createElement('{tag}');
                    const before = e.integrity;
                    e.integrity = 'sha256-x ';
                    [before, e.integrity, e.getAttribute('integrity')].join('|');
                 }}"
            ))
            .unwrap();
        assert_eq!(value, "|sha256-x |sha256-x ", "{tag}");
    }
}

/// A style sheet of another origin can only be checked if it is asked for with
/// CORS, which is what `crossorigin` on its `<link>` is for.
#[test]
fn crossorigin_of_a_style_sheet_makes_a_cors_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buffer = [0u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let head = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
            let header = |name: &str| {
                head.lines()
                    .find_map(|line| line.strip_prefix(name))
                    .map_or("none", str::trim)
                    .to_owned()
            };
            let _ = tx.send(format!(
                "{} {}",
                header("sec-fetch-mode:"),
                header("origin:")
            ));
            let body = "body{color:green}";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/css\r\n\
                 Access-Control-Allow-Origin: *\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let integrity = "sha256-N0UkUL/Sf88/FQj7pihopUaI2rfuaJAoRYFutBQygRk=";
    for (attributes, expected, mode) in [
        ("", "load", "no-cors none"),
        ("crossorigin", "load", "cors null"),
        (&format!("integrity={integrity}"), "error", "no-cors none"),
        (
            &format!("crossorigin integrity={integrity}"),
            "load",
            "cors null",
        ),
        (
            &format!("crossorigin integrity={OTHER}"),
            "error",
            "cors null",
        ),
        // `*` is no answer to a request with credentials.
        ("crossorigin=use-credentials", "error", "cors null"),
    ] {
        let options = PageOptions {
            policy: Some(ResourcePolicy::permissive_localhost()),
            ..PageOptions::default()
        };
        let page = load_html_page(
            &format!(
                "{START}<link rel=stylesheet href='http://127.0.0.1:{port}/a.css' {attributes}
                    onload=told(event) onerror=told(event)>"
            ),
            options,
        )
        .unwrap();
        assert_eq!(log(&page), expected, "{attributes}");
        assert_eq!(asked.recv_timeout(BUDGET).unwrap(), mode, "{attributes}");
    }
}
