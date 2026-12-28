//! The internationalization half of test262 (`test/intl402`), run in a page and
//! in a dedicated worker against a two-sided expectation file (ADR-0062).
//!
//! WPT has no tests of `Intl`: they live with the language's own suite. What we
//! do not implement is left out by rule, the directories in [`ABSENT_DIRS`] and
//! the features in [`ABSENT_FEATURES`], so that a line of the expectation file
//! always means something that is there and answers wrongly.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;
use std::time::Duration;

const REPO: &str = "https://github.com/tc39/test262";
/// Pinned: the suite follows the living standard, and a new revision brings new
/// expectations with it.
const REV: &str = "3bdf15a6e251c469fea90cc613486b84272785a7";
const SUITE: &str = "test/intl402";

/// Constructors that are not installed (P6), and the global that is not.
const ABSENT_DIRS: &[&str] = &["DisplayNames", "DurationFormat", "Temporal"];
const ABSENT_FEATURES: &[&str] = &[
    "Intl.DisplayNames",
    "Intl.DisplayNames-v2",
    "Intl.DurationFormat",
    "Temporal",
];
/// Loaded before every test, as `INTERPRETING.md` has it.
const PRELUDE: &[&str] = &["assert.js", "sta.js"];

/// The zone the tests run in, whatever that of the machine is: one with an
/// offset and a daylight-saving rule, so that mixing it up with UTC shows.
const TIME_ZONE: &str = "America/New_York";
/// No test takes a second. Longer than the page's own limit on a script.
const TEST_BUDGET: Duration = Duration::from_secs(30);

fn vendor_root(workspace: &Path) -> PathBuf {
    workspace.join("tests/test262/vendor")
}

fn expectations_path(workspace: &Path) -> PathBuf {
    workspace.join("tests/test262/expectations.tsv")
}

/// What a test asks for in the comment at its top.
#[derive(Default, Debug, PartialEq)]
struct Metadata {
    includes: Vec<String>,
    features: Vec<String>,
    flags: Vec<String>,
}

impl Metadata {
    /// Reads the two forms of a list the suite uses, `key: [a, b]` and one item
    /// per line, and nothing else of YAML.
    fn parse(source: &str) -> Self {
        let mut found = Self::default();
        let Some(block) = source
            .split_once("/*---")
            .and_then(|(_, rest)| rest.split_once("---*/"))
        else {
            return found;
        };
        let mut lines = block.0.lines().peekable();
        while let Some(line) = lines.next() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let list = match key {
                "includes" => &mut found.includes,
                "features" => &mut found.features,
                "flags" => &mut found.flags,
                _ => continue,
            };
            let mut value = value.trim().to_owned();
            if value.starts_with('[') {
                while !value.ends_with(']') {
                    let Some(more) = lines.next() else { break };
                    value.push_str(more.trim());
                }
                list.extend(
                    value
                        .trim_matches(['[', ']'])
                        .split(',')
                        .map(|item| item.trim().to_owned())
                        .filter(|item| !item.is_empty()),
                );
            } else {
                while let Some(item) = lines
                    .peek()
                    .and_then(|line| line.trim_start().strip_prefix("- "))
                {
                    list.push(item.trim().to_owned());
                    lines.next();
                }
            }
        }
        found
    }

    fn is_absent(&self) -> bool {
        self.features
            .iter()
            .any(|feature| ABSENT_FEATURES.contains(&feature.as_str()))
    }
}

/// Every `.js` file of the suite below `dir`, as paths from `root`.
fn collect(root: &Path, dir: &Path, into: &mut Vec<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect(root, &path, into)?;
        } else if path.extension().is_some_and(|ext| ext == "js") {
            let rel = path.strip_prefix(root).expect("below the root");
            into.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

// === fetch-test262 ===

/// Vendors the tests, the harness files they use and the licence.
pub fn fetch(workspace: &Path) -> ExitCode {
    match try_fetch(workspace) {
        Ok(count) => {
            println!("fetch-test262: {count} files from {REV}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fetch-test262: {e}");
            ExitCode::FAILURE
        }
    }
}

fn try_fetch(workspace: &Path) -> Result<usize, String> {
    let checkout = workspace.join("target/test262-checkout");
    crate::sparse_checkout(
        &checkout,
        REPO,
        REV,
        &["/harness/*.js", &format!("/{SUITE}/**"), "/LICENSE"],
    )?;
    let vendor = vendor_root(workspace);
    if vendor.exists() {
        std::fs::remove_dir_all(&vendor).map_err(|e| format!("{}: {e}", vendor.display()))?;
    }
    let mut tests = Vec::new();
    collect(&checkout, &checkout.join(SUITE), &mut tests).map_err(|e| e.to_string())?;
    let mut wanted: BTreeSet<String> = BTreeSet::from(["LICENSE".to_owned()]);
    wanted.extend(PRELUDE.iter().map(|name| format!("harness/{name}")));
    for test in tests {
        let dir = test[SUITE.len() + 1..].split('/').next().unwrap_or("");
        if ABSENT_DIRS.contains(&dir) {
            continue;
        }
        let source = std::fs::read_to_string(checkout.join(&test)).map_err(|e| e.to_string())?;
        let metadata = Metadata::parse(&source);
        if metadata.is_absent() {
            continue;
        }
        wanted.extend(
            metadata
                .includes
                .iter()
                .map(|name| format!("harness/{name}")),
        );
        wanted.insert(test);
    }
    for file in &wanted {
        let to = vendor.join(file);
        std::fs::create_dir_all(to.parent().expect("has a parent")).map_err(|e| e.to_string())?;
        std::fs::copy(checkout.join(file), &to).map_err(|e| format!("{file}: {e}"))?;
    }
    Ok(wanted.len())
}

// === test262 (parent) ===

pub fn run(workspace: &Path, update: bool, filter: Option<&str>) -> ExitCode {
    if update && filter.is_some() {
        eprintln!("test262: --update rewrites the whole file and takes no --filter");
        return ExitCode::from(2);
    }
    let vendor = vendor_root(workspace);
    let mut tests = Vec::new();
    if let Err(e) = collect(&vendor, &vendor.join(SUITE), &mut tests) {
        eprintln!("test262: {}: {e}", vendor.display());
        return ExitCode::FAILURE;
    }
    tests.sort();
    if let Some(filter) = filter {
        tests.retain(|test| test.contains(filter));
    }
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("test262: cannot find the runner's own binary");
        return ExitCode::FAILURE;
    };

    let total = tests.len();
    let results = run_in_children(&exe, tests);
    let failed: BTreeMap<&String, &String> = results
        .iter()
        .filter_map(|(test, failure)| Some((test, failure.as_ref()?)))
        .collect();
    println!("test262: {} of {total} passed", total - failed.len());

    let path = expectations_path(workspace);
    if update {
        if let Some((test, how)) = failed.iter().find(|(_, how)| how.starts_with(CRASHED)) {
            eprintln!("test262: {test}: {how}; not recording a run with that in it");
            return ExitCode::FAILURE;
        }
        let mut text = String::from(
            "# Tests of test/intl402 that are expected to fail, one per line.\n\
             # Regenerate with `cargo xtask test262 --update`; everything else passes.\n",
        );
        for test in failed.keys() {
            text.push_str(test);
            text.push_str("\tFAIL\n");
        }
        if let Err(e) = std::fs::write(&path, text) {
            eprintln!("test262: {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
        println!("test262: wrote {} expected failures", failed.len());
        return ExitCode::SUCCESS;
    }

    let expected: BTreeSet<String> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split('\t').next().map(str::to_owned))
        .filter(|test| !test.is_empty())
        .collect();
    let mut deviations = 0;
    for (test, how) in &failed {
        if !expected.contains(*test) || how.starts_with(CRASHED) {
            deviations += 1;
            println!("REGRESSION {test}\n    {how}");
        } else if filter.is_some() {
            println!("expected failure {test}\n    {how}");
        }
    }
    for test in &expected {
        match results.get(test) {
            Some(None) => {
                deviations += 1;
                println!("UNEXPECTED PASS {test}");
            }
            None if filter.is_none() => {
                deviations += 1;
                println!("STALE {test}");
            }
            _ => {}
        }
    }
    if deviations == 0 {
        println!("test262: all outcomes match the expectations");
        ExitCode::SUCCESS
    } else {
        println!("test262: {deviations} deviations; after a change on purpose, use --update");
        ExitCode::FAILURE
    }
}

/// How the failure of a test begins that took the child process with it.
const CRASHED: &str = "CRASH";

/// Runs the tests in as many processes as there are cores. Processes, because
/// the time zone is one of the whole process and is read from the environment.
fn run_in_children(exe: &Path, tests: Vec<String>) -> BTreeMap<String, Option<String>> {
    let queue: Mutex<VecDeque<String>> = Mutex::new(tests.into());
    let results = Mutex::new(BTreeMap::new());
    let workers = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    // Few at a time, so that no child is left with all the slow ones.
                    let batch: Vec<String> = {
                        let mut queue = queue.lock().expect("not poisoned");
                        let count = queue.len().min(16);
                        queue.drain(..count).collect()
                    };
                    if batch.is_empty() {
                        return;
                    }
                    run_batch(exe, batch.into(), &results);
                }
            });
        }
    });
    results.into_inner().expect("not poisoned")
}

fn run_batch(
    exe: &Path,
    mut batch: VecDeque<String>,
    results: &Mutex<BTreeMap<String, Option<String>>>,
) {
    while !batch.is_empty() {
        let mut child = Command::new(exe)
            .arg("test262-batch")
            .env("TZ", TIME_ZONE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the runner can start itself");
        let mut stdin = child.stdin.take().expect("piped");
        let list = batch
            .iter()
            .fold(String::new(), |list, test| list + test + "\n");
        // A child that dies early closes its end; its silence says so below.
        let _ = stdin.write_all(list.as_bytes());
        drop(stdin);
        let stderr = child.stderr.take().expect("piped");
        let complaint = std::thread::spawn(move || {
            BufReader::new(stderr)
                .lines()
                .map_while(Result::ok)
                .find(|line| line.contains("panicked") || line.contains("fatal"))
        });
        for line in BufReader::new(child.stdout.take().expect("piped"))
            .lines()
            .map_while(Result::ok)
        {
            let mut parts = line.splitn(3, '\t');
            let (Some(status), Some(test)) = (parts.next(), parts.next()) else {
                continue;
            };
            if batch.front().is_none_or(|next| next != test) {
                continue;
            }
            let failure = (status != "PASS").then(|| parts.next().unwrap_or("").to_owned());
            let test = batch.pop_front().expect("just looked at");
            results.lock().expect("not poisoned").insert(test, failure);
        }
        let status = child.wait();
        let complaint = complaint.join().ok().flatten().unwrap_or_default();
        // What it did not get to: the first is the one that ended it.
        if let Some(test) = batch.pop_front() {
            let how = format!("{CRASHED}: {status:?} {complaint}");
            results
                .lock()
                .expect("not poisoned")
                .insert(test, Some(how));
        }
    }
}

// === test262-batch (child) ===

/// Runs the tests named on the standard input and prints a line for each.
pub fn run_child(workspace: &Path) -> ExitCode {
    let vendor = vendor_root(workspace);
    let mut harness = BTreeMap::new();
    for test in std::io::stdin().lock().lines().map_while(Result::ok) {
        let watchdog = Watchdog::start(test.clone());
        let outcome = run_test(&vendor, &test, &mut harness);
        drop(watchdog);
        match outcome {
            Ok(()) => println!("PASS\t{test}"),
            Err(how) => println!("FAIL\t{test}\t{}", how.replace(['\n', '\t'], " ")),
        }
    }
    ExitCode::SUCCESS
}

/// Ends the process if a test never returns, which its parent takes for a crash.
struct Watchdog(Option<std::sync::mpsc::Sender<()>>);

impl Watchdog {
    fn start(test: String) -> Self {
        let (alive, gone) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if gone.recv_timeout(TEST_BUDGET * 4) == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                eprintln!("fatal: {test} hangs");
                std::process::exit(3);
            }
        });
        Self(Some(alive))
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.0.take();
    }
}

fn run_test(
    vendor: &Path,
    test: &str,
    harness: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let source = std::fs::read_to_string(vendor.join(test)).map_err(|e| e.to_string())?;
    let metadata = Metadata::parse(&source);
    // Neither is in the suite today, and to ignore one would be to pass it.
    if let Some(flag) = metadata.flags.first() {
        return Err(format!("the runner does not know the flag {flag}"));
    }
    let mut before = String::new();
    for name in PRELUDE
        .iter()
        .map(|name| (*name).to_owned())
        .chain(metadata.includes.iter().cloned())
    {
        if !harness.contains_key(&name) {
            let path = vendor.join("harness").join(&name);
            let text = std::fs::read_to_string(path).map_err(|e| format!("{name}: {e}"))?;
            harness.insert(name.clone(), text);
        }
        before.push_str(&harness[&name]);
        before.push('\n');
    }

    in_window(&before, &source, "").map_err(|e| format!("window: {e}"))?;
    in_window(&before, &source, "\"use strict\";\n").map_err(|e| format!("strict: {e}"))?;
    // Another realm is another window, and a worker has none.
    if !source.contains("$262.createRealm") {
        in_worker(&before, &source).map_err(|e| format!("worker: {e}"))?;
    }
    Ok(())
}

/// What test262 has the host define. A new realm is that of an `<iframe>`.
const HOST: &str = r"
globalThis.$262 = {
    global: globalThis,
    evalScript: (source) => (0, eval)(source),
    createRealm() {
        const frame = document.createElement('iframe');
        document.body.append(frame);
        const global = frame.contentWindow;
        return { global, evalScript: (source) => global.eval(source) };
    },
};
";

fn page() -> Result<oxidepage_page::Page, String> {
    let page = oxidepage_page::Page::new(oxidepage_page::PageOptions::default())
        .map_err(|e| e.to_string())?;
    page.load_html("<!DOCTYPE html><body></body>")
        .map_err(|e| e.to_string())?;
    Ok(page)
}

fn in_window(before: &str, test: &str, directive: &str) -> Result<(), String> {
    let page = page()?;
    let run = |source: &str| page.eval(source).map(drop).map_err(|e| e.to_string());
    run(HOST)?;
    run(before)?;
    run(&format!("{directive}{test}"))
}

fn in_worker(before: &str, test: &str) -> Result<(), String> {
    let page = page()?;
    let run = |source: &str| page.eval(source).map(drop).map_err(|e| e.to_string());
    let script = format!("{before}\n{test}\n;postMessage('done');");
    let blob: String = script.chars().flat_map(char::escape_unicode).collect();
    run(&format!(
        "globalThis.outcome = 'no answer from the worker';
        const url = URL.createObjectURL(new Blob([\"{}\"]));
        const worker = new Worker(url);
        worker.onmessage = () => {{ outcome = ''; worker.terminate(); }};
        worker.onerror = (e) => {{ e.preventDefault(); outcome = e.message; worker.terminate(); }};",
        blob
    ))?;
    page.settle(TEST_BUDGET);
    match page.eval_to_string("outcome") {
        Ok(outcome) if outcome.is_empty() => Ok(()),
        Ok(outcome) => Err(outcome),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_forms_of_a_list_are_read() {
        let source = "/*---\ndescription: a\nincludes: [a.js, b.js]\nfeatures:\n  - Temporal\n  \
                      - BigInt\nflags: [noStrict,\n  raw]\n---*/ includes: [c.js]";
        let metadata = Metadata::parse(source);
        assert_eq!(metadata.includes, ["a.js", "b.js"]);
        assert_eq!(metadata.features, ["Temporal", "BigInt"]);
        assert_eq!(metadata.flags, ["noStrict", "raw"]);
        assert!(metadata.is_absent());
        assert_eq!(Metadata::parse("no comment"), Metadata::default());
    }
}
