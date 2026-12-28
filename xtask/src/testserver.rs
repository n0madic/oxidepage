//! A minimal in-process HTTP test server (design doc §9, Phase 3) for the
//! WPT `url/` subset: it serves vendored files over loopback and generates
//! `.any.html`/`.window.html`/`.worker.html` harness wrappers on the fly, so
//! the engine loads and runs those tests over the *real* network stack
//! (navigation + external scripts + `fetch()` of the test's JSON resources).
//!
//! A file's `.headers` sibling is honoured as WPT's own server does: it is how a
//! test gives an extensionless script its type. So is `?pipe=header(Name,Value)`,
//! which is how one asks for a CORS header, and so is `?pipe=trickle(dSeconds)`,
//! which holds the whole response back. In a file with `.sub.` in its name, and
//! in a `.sub.headers` one, `{{…}}` stands for the server's address or a part of
//! the request ([`Request::substituted`]). The other pipes, a `trickle` that
//! sends a response in parts and Python handlers are not implemented.
//!
//! Tests that load something from another origin get it from the same server:
//! under the name `localhost`, which stands in for all the other hosts WPT has,
//! or from its second port.
//!
//! Raw HTTP/1.1 with `Connection: close` per request — enough for the runner,
//! and it needs no hyper server dependency.
//!
//! # Behavioural routes
//!
//! Static files alone cannot express what the Puppeteer suite needs to test as
//! of ADR-0032: an upload target has to *read a request body*, a download needs
//! a `Content-Disposition` header, and `page.authenticate` needs a route that
//! answers 401 until credentials arrive. Those three live in [`behavioural`],
//! under reserved `/-/` paths so they can never collide with a vendored WPT
//! file.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A loopback file server rooted at a vendor directory.
pub struct TestServer {
    ports: Ports,
}

/// The ports the server answers at: that of the pages, and one more that is
/// another origin.
type Ports = [u16; 2];

impl TestServer {
    /// Starts the server on a background thread, returning once it is bound.
    /// `report_hook` is served for any `testharnessreport.js` request (the
    /// runner's completion hook).
    pub fn start(vendor_root: PathBuf, report_hook: String) -> TestServer {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test-server runtime");
            rt.block_on(async move {
                let bind = async || TcpListener::bind("127.0.0.1:0").await.expect("bind");
                let listeners = [bind().await, bind().await];
                let ports = listeners
                    .each_ref()
                    .map(|listener| listener.local_addr().unwrap().port());
                tx.send(ports).unwrap();
                loop {
                    let accepted = tokio::select! {
                        accepted = listeners[0].accept() => accepted,
                        accepted = listeners[1].accept() => accepted,
                    };
                    let Ok((sock, _)) = accepted else {
                        return;
                    };
                    let root = vendor_root.clone();
                    let hook = report_hook.clone();
                    tokio::spawn(async move { serve(sock, &root, &hook, ports).await });
                }
            });
        });
        TestServer {
            ports: rx.recv().expect("test server failed to start"),
        }
    }

    #[must_use]
    pub fn port(&self) -> u16 {
        self.ports[0]
    }
}

/// Largest request head accepted. A client that never terminates its headers
/// would otherwise grow `buf` without bound.
const MAX_HEAD_BYTES: usize = 64 * 1024;

async fn serve(
    mut sock: tokio::net::TcpStream,
    root: &std::path::Path,
    report_hook: &str,
    ports: Ports,
) {
    // Read request headers.
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    loop {
        let Ok(n) = sock.read(&mut tmp).await else {
            return;
        };
        if n == 0 {
            return;
        }
        // Only the tail can complete a `\r\n\r\n` that the last read split, so
        // rescan from three bytes back instead of over the whole buffer (O(n²)).
        let scan_from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&tmp[..n]);
        if buf[scan_from..].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return;
        }
    }
    // The head is complete; split the bytes of the body that came with it.
    let head_len = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(buf.len(), |at| at + 4);
    let head = String::from_utf8_lossy(&buf[..head_len]).into_owned();
    let mut body_bytes = buf[head_len..].to_vec();

    let mut request_line = head.lines().next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or("GET").to_owned();
    let raw_path = request_line.next().unwrap_or("/");
    // Strip a query string (WPT variants) before resolving to a file.
    let path = raw_path.split('?').next().unwrap_or("/").to_owned();

    // Only a behavioural route ever needs the body, and reading one for every
    // WPT file would stall on a client that sent no `Content-Length`.
    if path.starts_with(BEHAVIOURAL_PREFIX)
        && let Some(declared) = header_value(&head, "content-length").and_then(|v| v.parse().ok())
    {
        read_body(&mut sock, &mut body_bytes, declared).await;
    }

    let delay = piped_delay(raw_path);
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }

    let response = if path.starts_with(BEHAVIOURAL_PREFIX) {
        behavioural(&method, &path, &head, &body_bytes)
    } else {
        let request = Request {
            host: header_value(&head, "host").unwrap_or_default(),
            path: &path,
            query: raw_path.split_once('?').map_or("", |(_, query)| query),
            ports,
        };
        let (status, content_type, mut body) = respond(&path, root, report_hook);
        if path.contains(".sub.")
            && let Ok(text) = str::from_utf8(&body)
        {
            body = request.substituted(text).into_bytes();
        }
        let mut headers = declared_headers(&request, root);
        headers.extend(piped_headers(raw_path));
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        {
            headers.push((String::from("Content-Type"), content_type.to_owned()));
        }
        Response {
            status: status.to_owned(),
            headers,
            body,
        }
    };

    let mut out = format!("HTTP/1.1 {}\r\n", response.status);
    for (name, value) in &response.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(&response.body);
    let _ = sock.write_all(&bytes).await;
    let _ = sock.flush().await;
}

/// One response, with whatever headers the route needs.
///
/// The old `(status, content_type, body)` triple could not express a
/// `Content-Disposition` or a `WWW-Authenticate`, which is exactly what the
/// download and auth routes are for.
struct Response {
    status: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Every behavioural route lives under this prefix, so none can shadow a
/// vendored WPT file.
const BEHAVIOURAL_PREFIX: &str = "/-/";

/// Largest request body accepted, so a bad `Content-Length` cannot make the
/// runner allocate without bound.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

fn header_value(head: &str, name: &str) -> Option<String> {
    let prefix = format!("{}:", name.to_ascii_lowercase());
    head.lines()
        .find(|line| line.to_ascii_lowercase().starts_with(&prefix))
        .map(|line| line[name.len() + 1..].trim().to_owned())
}

/// Reads the rest of a declared body into `body`.
async fn read_body(sock: &mut tokio::net::TcpStream, body: &mut Vec<u8>, declared: usize) {
    let declared = declared.min(MAX_BODY_BYTES);
    let mut tmp = [0u8; 8192];
    while body.len() < declared {
        let Ok(read) = sock.read(&mut tmp).await else {
            return;
        };
        if read == 0 {
            return;
        }
        body.extend_from_slice(&tmp[..read]);
    }
}

/// The routes that need behavior rather than a file (ADR-0032).
///
/// Modelled on `crates/cdp/tests/common/mod.rs`'s `/slow-<ms>`: the shortest
/// thing that expresses the property, and nothing configurable.
fn behavioural(method: &str, path: &str, head: &str, body: &[u8]) -> Response {
    let json = |status: &str, value: String| Response {
        status: status.to_owned(),
        headers: vec![(
            String::from("Content-Type"),
            String::from("application/json"),
        )],
        body: value.into_bytes(),
    };
    match path {
        // Echoes what an upload actually carried, so a test can assert the
        // multipart body rather than merely that a request happened.
        "/-/upload" => {
            let text = String::from_utf8_lossy(body);
            let content_type = header_value(head, "content-type").unwrap_or_default();
            // The filenames and the file bodies, extracted from the multipart
            // parts, so the check does not have to parse multipart in JS.
            let filenames: Vec<String> = text
                .split("filename=\"")
                .skip(1)
                .filter_map(|rest| rest.split('"').next().map(ToOwned::to_owned))
                .collect();
            json(
                "200 OK",
                format!(
                    r#"{{"method":{},"contentType":{},"filenames":{},"body":{}}}"#,
                    json_string(method),
                    json_string(&content_type),
                    serde_json_array(&filenames),
                    json_string(&text),
                ),
            )
        }
        // A download: the navigation must not commit.
        "/-/attachment" => Response {
            status: String::from("200 OK"),
            headers: vec![
                (String::from("Content-Type"), String::from("text/csv")),
                (
                    String::from("Content-Disposition"),
                    String::from("attachment; filename=\"report.csv\""),
                ),
            ],
            body: b"a,b\n1,2\n".to_vec(),
        },
        // 401 until an `Authorization` header arrives, then 200 naming it.
        "/-/auth" => match header_value(head, "authorization") {
            Some(credentials) => json(
                "200 OK",
                format!(r#"{{"seen":{}}}"#, json_string(&credentials)),
            ),
            None => Response {
                status: String::from("401 Unauthorized"),
                headers: vec![
                    (String::from("Content-Type"), String::from("text/html")),
                    (
                        String::from("WWW-Authenticate"),
                        String::from("Basic realm=\"automation\""),
                    ),
                ],
                body: b"<title>401</title>".to_vec(),
            },
        },
        // Two redirects before the document below.
        "/-/redirect" | "/-/redirect-on" => Response {
            status: String::from("302 Found"),
            headers: vec![(
                String::from("Location"),
                String::from(if path == "/-/redirect" {
                    "/-/redirect-on"
                } else {
                    "/-/hello"
                }),
            )],
            body: Vec::new(),
        },
        // A plain document, for interception checks that need something real to
        // continue to.
        "/-/hello" => Response {
            status: String::from("200 OK"),
            headers: vec![(String::from("Content-Type"), String::from("text/html"))],
            body: b"<title>hello</title><p id=p>from the server</p>".to_vec(),
        },
        _ => Response {
            status: String::from("404 Not Found"),
            headers: vec![(String::from("Content-Type"), String::from("text/plain"))],
            body: b"no such behavioural route".to_vec(),
        },
    }
}

/// A JSON string literal. Hand-rolled because `xtask` has no `serde_json` and
/// the payload is a handful of fields.
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn serde_json_array(values: &[String]) -> String {
    let items: Vec<String> = values.iter().map(|v| json_string(v)).collect();
    format!("[{}]", items.join(","))
}

fn respond(
    path: &str,
    root: &std::path::Path,
    report_hook: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    // The completion hook stands in for testharnessreport.js.
    if path.ends_with("testharnessreport.js") {
        return ("200 OK", "text/javascript", report_hook.as_bytes().to_vec());
    }
    // As does the driver for the one that a browser's vendor is to supply.
    if path.ends_with("/resources/testdriver-vendor.js") {
        let script = crate::testdriver::VENDOR_SCRIPT;
        return ("200 OK", "text/javascript", script.as_bytes().to_vec());
    }
    // Generate the harness wrappers on the fly.
    if let Some((script, wrapper)) = Wrapper::for_path(path) {
        let Some(file) = resolve_within(root, &script) else {
            return traversal_rejected();
        };
        return match std::fs::read_to_string(&file) {
            Ok(source) => ("200 OK", content_type(path), {
                wrapper.build(&script, &source).into_bytes()
            }),
            Err(_) => (
                "404 Not Found",
                "text/plain",
                b"missing test script".to_vec(),
            ),
        };
    }

    // Serve a vendored file.
    let Some(file) = resolve_within(root, path) else {
        return traversal_rejected();
    };
    match std::fs::read(&file) {
        Ok(bytes) => ("200 OK", content_type(path), bytes),
        Err(_) => ("404 Not Found", "text/plain", b"not found".to_vec()),
    }
}

/// Joins a request path onto the vendor root, rejecting any path that would
/// escape the root via `..` (path traversal). A vendored/crafted WPT test doing
/// `fetch("/../../../../etc/passwd")` must not read files outside the root, so a
/// `..` (`ParentDir`) — or any non-`Normal`/`CurDir` — component yields `None`.
fn resolve_within(root: &std::path::Path, request_path: &str) -> Option<PathBuf> {
    let rel = request_path.trim_start_matches('/');
    for component in std::path::Path::new(rel).components() {
        match component {
            std::path::Component::Normal(_) | std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    Some(root.join(rel))
}

/// The response for a rejected path-traversal request.
fn traversal_rejected() -> (&'static str, &'static str, Vec<u8>) {
    ("400 Bad Request", "text/plain", b"invalid path".to_vec())
}

/// What `{{…}}` in a file can ask about the request for it.
struct Request<'a> {
    /// The `Host` header, port included.
    host: String,
    path: &'a str,
    query: &'a str,
    ports: Ports,
}

impl Request<'_> {
    /// `text` with what WPT's server puts in for each `{{…}}`. One that this
    /// server has no answer to stays, so that a test which needs it fails on
    /// something that says why.
    fn substituted(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("{{") {
            let (before, found) = rest.split_at(start);
            out.push_str(before);
            let Some(end) = found.find("}}") else {
                rest = found;
                break;
            };
            match self.value_of(&found[2..end]) {
                Some(value) => out.push_str(&value),
                None => out.push_str(&found[..end + 2]),
            }
            rest = &found[end + 2..];
        }
        out.push_str(rest);
        out
    }

    fn value_of(&self, expression: &str) -> Option<String> {
        let mut parts = expression.trim_end_matches(']').split('[');
        let name = parts.next()?;
        let keys: Vec<&str> = parts.map(|key| key.trim_end_matches(']')).collect();
        let value = match (name, keys.as_slice()) {
            ("host", []) | ("domains", [""]) | ("hosts", ["", ""]) => "127.0.0.1".to_owned(),
            ("domains", [_]) | ("hosts", [_, _]) => "localhost".to_owned(),
            ("ports", ["http", at]) => self.ports.get(at.parse::<usize>().ok()?)?.to_string(),
            ("location", ["scheme"]) => "http".to_owned(),
            ("location", ["host"]) => self.host.clone(),
            ("location", ["port"]) => self.host.rsplit_once(':')?.1.to_owned(),
            ("location", ["path"]) => self.path.to_owned(),
            ("GET", [key]) => url::form_urlencoded::parse(self.query.as_bytes())
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default(),
            _ => return None,
        };
        // Into markup it goes as text.
        Some(if content_type(self.path).starts_with("text/html") {
            value
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('"', "&quot;")
        } else {
            value
        })
    }
}

/// The headers a vendored file's `.headers` or `.sub.headers` sibling gives it,
/// one `Name: value` per line.
fn declared_headers(request: &Request<'_>, root: &std::path::Path) -> Vec<(String, String)> {
    let sibling = |suffix: &str| {
        resolve_within(root, &format!("{}{suffix}", request.path))
            .and_then(|file| std::fs::read_to_string(file).ok())
    };
    let declared = sibling(".headers")
        .or_else(|| sibling(".sub.headers").map(|text| request.substituted(&text)))
        .unwrap_or_default();
    declared
        .lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect()
}

/// The arguments of every pipe called `name` that a request asks for:
/// `?pipe=name(arguments)`, several joined with `|`.
fn piped(raw_path: &str, name: &str) -> Vec<String> {
    let Some((_, query)) = raw_path.split_once('?') else {
        return Vec::new();
    };
    url::form_urlencoded::parse(query.as_bytes())
        .filter(|(key, _)| key == "pipe")
        .flat_map(|(_, pipes)| {
            pipes
                .split('|')
                .filter_map(|pipe| {
                    let arguments = pipe.strip_prefix(name)?.strip_prefix('(')?;
                    arguments.strip_suffix(')')
                })
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The headers a request asks for itself: `header(Name,Value)`.
fn piped_headers(raw_path: &str) -> Vec<(String, String)> {
    piped(raw_path, "header")
        .iter()
        .filter_map(|arguments| arguments.split_once(','))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect()
}

/// Longest delay a request may ask for: a file has to end within its budget.
const MAX_PIPED_DELAY: Duration = Duration::from_secs(10);

/// How long a request asks to wait for its response: `trickle(dSeconds)`. A
/// `trickle` that goes on to say what to send when is answered at once.
fn piped_delay(raw_path: &str) -> Duration {
    piped(raw_path, "trickle")
        .iter()
        .filter_map(|arguments| arguments.strip_prefix('d')?.parse().ok())
        .filter_map(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .sum::<Duration>()
        .min(MAX_PIPED_DELAY)
}

/// A resource WPT's server makes out of a test script.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wrapper {
    /// `x.any.html`, `x.window.html`: the test in a window.
    Window,
    /// `x.any.worker.html`, `x.worker.html`: a page that runs the test in a
    /// dedicated worker and collects its results.
    WorkerPage,
    /// `x.any.worker.js`: what that worker runs. A `x.worker.js` is written for
    /// a worker and does the same by itself.
    WorkerScript,
}

impl Wrapper {
    /// What to answer a request for `path` with, and the test script it is made
    /// from.
    fn for_path(path: &str) -> Option<(String, Wrapper)> {
        if let Some(stem) = path.strip_suffix(".any.worker.js") {
            return Some((format!("{stem}.any.js"), Wrapper::WorkerScript));
        }
        if let Some(stem) = path.strip_suffix(".any.worker.html") {
            return Some((format!("{stem}.any.js"), Wrapper::WorkerPage));
        }
        if let Some(stem) = path.strip_suffix(".worker.html") {
            return Some((format!("{stem}.worker.js"), Wrapper::WorkerPage));
        }
        let stem = path
            .strip_suffix(".html")
            .filter(|stem| stem.ends_with(".any") || stem.ends_with(".window"))?;
        Some((format!("{stem}.js"), Wrapper::Window))
    }

    fn build(self, script: &str, source: &str) -> String {
        match self {
            Wrapper::Window => window_wrapper(script, source),
            Wrapper::WorkerPage => worker_page(script),
            Wrapper::WorkerScript => worker_script(script, source),
        }
    }
}

/// The page that runs `script` in a dedicated worker.
fn worker_page(script: &str) -> String {
    let worker = match script.strip_suffix(".any.js") {
        Some(stem) => format!("{stem}.any.worker.js"),
        None => script.to_owned(),
    };
    format!(
        "<!doctype html>\n<meta charset=utf-8>\n\
         <script src=\"/resources/testharness.js\"></script>\n\
         <script src=\"/resources/testharnessreport.js\"></script>\n\
         <div id=log></div>\n\
         <script>fetch_tests_from_worker(new Worker(\"{worker}\" + location.search));</script>\n"
    )
}

/// The worker script that runs a `.any.js` test.
fn worker_script(script: &str, source: &str) -> String {
    let mut out = String::from(
        "self.GLOBAL={isWindow(){return false},isWorker(){return true},isShadowRealm(){return false}};\n\
         importScripts(\"/resources/testharness.js\");\n",
    );
    for url in meta_scripts(source, script)
        .into_iter()
        .chain([script.to_owned()])
    {
        out.push_str(&format!("importScripts(\"{url}\");\n"));
    }
    out.push_str("done();\n");
    out
}

/// Builds the `.any.html` harness wrapper for a `.any.js`/`.window.js` test.
fn window_wrapper(js_url: &str, source: &str) -> String {
    let mut scripts = String::new();
    for meta_script in meta_scripts(source, js_url) {
        scripts.push_str(&format!("<script src=\"{meta_script}\"></script>\n"));
    }
    format!(
        "<!doctype html>\n<meta charset=utf-8>\n\
         <script>self.GLOBAL={{isWindow(){{return true}},isWorker(){{return false}},isShadowRealm(){{return false}}}};</script>\n\
         <script src=\"/resources/testharness.js\"></script>\n\
         <script src=\"/resources/testharnessreport.js\"></script>\n\
         <div id=log></div>\n{scripts}<script src=\"{js_url}\"></script>\n"
    )
}

/// The values a test script gives `// META: <key>=…`, in order.
fn meta_values<'a>(source: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> {
    source
        .lines()
        .take_while(|l| l.starts_with("//") || l.trim().is_empty())
        .filter_map(move |l| {
            // Spaces are optional, and some files leave them out.
            let directive = l.trim().strip_prefix("//")?.trim_start();
            directive
                .strip_prefix("META:")?
                .trim_start()
                .strip_prefix(key)?
                .strip_prefix('=')
        })
}

/// The kinds of global object a `.any.js` test runs in, of those there are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AnyGlobals {
    pub window: bool,
    pub dedicated_worker: bool,
}

/// Reads a `.any.js` test's `// META: global=…`. A test without one runs in a
/// window and in a dedicated worker, as upstream has it.
#[must_use]
pub fn any_globals(source: &str) -> AnyGlobals {
    let Some(value) = meta_values(source, "global").next() else {
        return AnyGlobals {
            window: true,
            dedicated_worker: true,
        };
    };
    let names = || value.split(',').map(str::trim);
    AnyGlobals {
        window: names().any(|name| name == "window"),
        // `worker` is every kind of them.
        dedicated_worker: names().any(|name| matches!(name, "worker" | "dedicatedworker")),
    }
}

/// Extracts `// META: script=X` directives, resolving each to a server path.
fn meta_scripts(source: &str, js_url: &str) -> Vec<String> {
    let dir = js_url.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    meta_values(source, "script")
        .map(|s| {
            if s.starts_with('/') {
                s.to_owned()
            } else {
                format!("{dir}/{}", s.trim_start_matches("./"))
            }
        })
        .collect()
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html" | "htm" | "xhtml") => "text/html",
        Some("js" | "mjs") => "text/javascript",
        Some("json") => "application/json",
        Some("css") => "text/css",
        Some("txt") => "text/plain",
        // Images and fonts: a WPT layout test sized from `support/solidblue.png`
        // needs the decoder to actually run, and the decoder is picked by type.
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn resolve_within_rejects_parent_dir_traversal() {
        let root = Path::new("/vendor/root");
        assert_eq!(resolve_within(root, "/../../../../etc/passwd"), None);
        assert_eq!(resolve_within(root, "/url/../../etc/passwd"), None);
        assert_eq!(resolve_within(root, "url/../../secret"), None);
        // A `..` anywhere in the path is rejected, even after real segments.
        assert_eq!(resolve_within(root, "/resources/../../escape"), None);
    }

    #[test]
    fn resolve_within_allows_normal_paths() {
        let root = Path::new("/vendor/root");
        assert_eq!(
            resolve_within(root, "/resources/testharness.js"),
            Some(root.join("resources/testharness.js"))
        );
        assert_eq!(
            resolve_within(root, "/url/resources/a.json"),
            Some(root.join("url/resources/a.json"))
        );
        // A leading `./` is a no-op, not a traversal.
        assert_eq!(
            resolve_within(root, "/./resources/x.js"),
            Some(root.join("./resources/x.js"))
        );
    }

    #[test]
    fn a_request_can_ask_for_headers() {
        let header = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        assert_eq!(
            piped_headers("/a.js?pipe=header(Access-Control-Allow-Origin,%20*)"),
            [header("Access-Control-Allow-Origin", "*")]
        );
        assert_eq!(
            piped_headers("/a.js?x=1&pipe=header(A,1)|sub|header(B,2)"),
            [header("A", "1"), header("B", "2")]
        );
        assert!(piped_headers("/a.js?pipe=sub").is_empty());
        assert!(piped_headers("/a.js").is_empty());
    }

    #[test]
    fn a_file_asks_for_the_address_and_the_request() {
        let request = |path: &'static str, query: &'static str| Request {
            host: String::from("127.0.0.1:81"),
            path,
            query,
            ports: [81, 82],
        };
        for (text, expected) in [
            ("{{host}}:{{ports[http][0]}}", "127.0.0.1:81"),
            ("{{domains[]}}:{{ports[http][1]}}", "127.0.0.1:82"),
            ("{{domains[www1]}} {{hosts[alt][]}}", "localhost localhost"),
            (
                "{{location[scheme]}}://{{location[host]}}{{location[path]}}",
                "http://127.0.0.1:81/a.js",
            ),
            ("{{location[port]}}{{GET[a]}}{{GET[b]}}", "81<1>"),
            // What the server does not have, and what is no expression.
            (
                "{{ports[https][0]}} {{uuid()}}",
                "{{ports[https][0]}} {{uuid()}}",
            ),
            ("a {{b", "a {{b"),
        ] {
            let request = request("/a.js", "a=%3C1%3E");
            assert_eq!(request.substituted(text), expected, "{text}");
        }
        let request = request("/a.sub.html", "a=%3C1%3E");
        assert_eq!(request.substituted("{{GET[a]}}"), "&lt;1>");
    }

    #[test]
    fn a_request_asks_for_a_delay_in_its_query() {
        let seconds = Duration::from_secs_f64;
        assert_eq!(piped_delay("/a.js?pipe=trickle(d0.25)"), seconds(0.25));
        assert_eq!(
            piped_delay("/a.js?1&pipe=header(A,1)|trickle(d2)"),
            seconds(2.0)
        );
        assert_eq!(piped_delay("/a.js?pipe=trickle(d1e9)"), MAX_PIPED_DELAY);
        for url in [
            "/a.js",
            "/a.js?pipe=trickle(d-1)",
            "/a.js?pipe=trickle(dNaN)",
            "/a.js?pipe=trickle(100:d1:r2)",
        ] {
            assert_eq!(piped_delay(url), Duration::ZERO, "{url}");
        }
    }

    #[test]
    fn wrappers_name_the_script_they_are_made_from() {
        for (path, expected) in [
            ("/a/x.any.html", Some(("/a/x.any.js", Wrapper::Window))),
            (
                "/a/x.window.html",
                Some(("/a/x.window.js", Wrapper::Window)),
            ),
            (
                "/a/x.any.worker.html",
                Some(("/a/x.any.js", Wrapper::WorkerPage)),
            ),
            (
                "/a/x.any.worker.js",
                Some(("/a/x.any.js", Wrapper::WorkerScript)),
            ),
            (
                "/a/x.worker.html",
                Some(("/a/x.worker.js", Wrapper::WorkerPage)),
            ),
            ("/a/x.worker.js", None),
            ("/a/x.any.js", None),
            ("/a/x.html", None),
            ("/a/any.html", None),
        ] {
            let expected = expected.map(|(script, kind)| (script.to_owned(), kind));
            assert_eq!(Wrapper::for_path(path), expected, "{path}");
        }
    }

    #[test]
    fn a_worker_runs_the_harness_the_meta_scripts_and_the_test() {
        let source = "// META: global=worker\n// META: script=helper.js\n\ntest();";
        let script = worker_script("/a/x.any.js", source);
        let imports: Vec<&str> = script
            .lines()
            .filter_map(|line| line.strip_prefix("importScripts(\"")?.strip_suffix("\");"))
            .collect();
        assert_eq!(
            imports,
            ["/resources/testharness.js", "/a/helper.js", "/a/x.any.js"]
        );
        assert!(worker_page("/a/x.any.js").contains("new Worker(\"/a/x.any.worker.js\""));
        assert!(worker_page("/a/x.worker.js").contains("new Worker(\"/a/x.worker.js\""));
    }

    #[test]
    fn a_test_says_which_globals_it_is_for() {
        let globals = |window, dedicated_worker| AnyGlobals {
            window,
            dedicated_worker,
        };
        for (source, expected) in [
            ("test();", globals(true, true)),
            ("// META: title=x\ntest();", globals(true, true)),
            ("// META: global=window", globals(true, false)),
            ("// META: global=worker", globals(false, true)),
            ("//META: global=worker", globals(false, true)),
            (
                "// META: title=x\n// META: global=window, dedicatedworker",
                globals(true, true),
            ),
            (
                "// META: global=sharedworker,serviceworker",
                globals(false, false),
            ),
            (
                "// META: global=dedicatedworker-module",
                globals(false, false),
            ),
            // Only the head of the file is metadata.
            ("test();\n// META: global=window", globals(true, true)),
        ] {
            assert_eq!(any_globals(source), expected, "{source}");
        }
    }

    #[test]
    fn respond_rejects_traversal_file_path() {
        // Root need not exist: the traversal check precedes any filesystem read.
        let root = Path::new("/nonexistent/vendor");
        let (status, _, _) = respond("/../../../../etc/passwd", root, "hook");
        assert!(
            status.starts_with("400"),
            "expected rejection, got {status}"
        );
    }

    #[test]
    fn respond_rejects_traversal_wrapper_path() {
        let root = Path::new("/nonexistent/vendor");
        let (status, _, _) = respond("/../../../../etc/evil.any.html", root, "hook");
        assert!(
            status.starts_with("400"),
            "expected rejection, got {status}"
        );
    }
}
