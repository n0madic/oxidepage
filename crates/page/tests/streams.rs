//! Streams in a page (ADR-0048): `Response.body` over the real
//! `ReadableStream`, piping into a `WritableStream`, and the guarantees a page
//! cannot break by patching prototypes.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use oxidepage_page::{Page, PageOptions, ResourcePolicy, WaitUntil};

/// Serves a page at `/`, `hello world` at `/text`, and nothing at `/empty`.
fn served() -> Page {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut chunk = [0u8; 2048];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let (kind, body) = match head.split_whitespace().nth(1).unwrap_or("/") {
                    "/" => ("text/html", "<!doctype html><p>x</p>"),
                    "/empty" => ("text/plain", ""),
                    _ => ("text/plain", "hello world"),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    let page = Page::new(PageOptions {
        policy: Some(ResourcePolicy::permissive_localhost()),
        ..PageOptions::default()
    })
    .unwrap();
    page.navigate(&format!("http://127.0.0.1:{port}/"), WaitUntil::Load)
        .unwrap();
    page
}

/// Runs an async function body and returns what it resolved with.
fn run(page: &Page, body: &str) -> String {
    page.eval(&format!(
        "window.out = 'pending';\
         (async () => {{ {body} }})().then(v => {{ out = String(v); }},\
           e => {{ out = 'rejected ' + e; }});"
    ))
    .unwrap();
    page.settle(Duration::from_secs(5));
    page.eval_to_string("out").unwrap()
}

#[test]
fn a_response_body_is_one_stream_read_to_its_end() {
    let page = served();
    assert_eq!(
        run(
            &page,
            "const r = await fetch('/text');\
             const same = r.body === r.body;\
             const kind = r.body instanceof ReadableStream;\
             const before = r.bodyUsed;\
             const reader = r.body.getReader();\
             const first = await reader.read();\
             const last = await reader.read();\
             return [same, kind, before, first.value instanceof Uint8Array,\
               new TextDecoder().decode(first.value), first.done, last.done,\
               r.bodyUsed, r.body.locked].join();"
        ),
        "true,true,false,true,hello world,false,true,true,true"
    );
}

#[test]
fn an_empty_body_closes_without_a_chunk() {
    let page = served();
    assert_eq!(
        run(
            &page,
            "const r = await fetch('/empty');\
             const { value, done } = await r.body.getReader().read();\
             return [value, done].join();"
        ),
        ",true"
    );
}

#[test]
fn cancelling_a_body_uses_it_up() {
    let page = served();
    assert_eq!(
        run(
            &page,
            "const r = await fetch('/text');\
             await r.body.cancel();\
             const after = await r.text().then(() => 'read', e => e.name);\
             return [r.bodyUsed, after].join();"
        ),
        "true,TypeError"
    );
}

#[test]
fn a_consumed_body_errors_its_stream() {
    let page = served();
    assert_eq!(
        run(
            &page,
            "const r = await fetch('/text'); await r.text();\
             return r.body.getReader().read().then(() => 'read', e => e.name);"
        ),
        "TypeError"
    );
}

#[test]
fn a_body_pipes_into_a_writable_stream() {
    let page = served();
    assert_eq!(
        run(
            &page,
            "const chunks = []; let closed = false;\
             const r = await fetch('/text');\
             await r.body.pipeTo(new WritableStream({\
               write(c) { chunks.push(new TextDecoder().decode(c)); },\
               close() { closed = true; },\
             }));\
             return [chunks.join('+'), closed, r.body.locked].join();"
        ),
        "hello world,true,false"
    );
}

#[test]
fn a_pipe_does_not_go_through_methods_a_page_can_patch() {
    let page = served();
    assert_eq!(
        run(
            &page,
            "const got = []; let patched = 0;\
             const source = new ReadableStream({\
               start(c) { c.enqueue('a'); c.enqueue('b'); c.close(); } });\
             const sink = new WritableStream({ write(c) { got.push(c); } });\
             ReadableStream.prototype.getReader =\
             WritableStream.prototype.getWriter =\
             ReadableStreamDefaultReader.prototype.read =\
             WritableStreamDefaultWriter.prototype.write = () => { patched++; };\
             await source.pipeTo(sink);\
             return [got.join('+'), patched].join();"
        ),
        "a+b,0"
    );
}

#[test]
fn byte_streams_are_refused_rather_than_imitated() {
    let page = served();
    assert_eq!(
        run(
            &page,
            "const kind = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };\
             return [kind(() => new ReadableStream({ type: 'bytes' })),\
               kind(() => new ReadableStream().getReader({ mode: 'byob' })),\
               typeof ReadableByteStreamController, typeof TransformStream,\
               typeof ReadableStream.from, typeof ReadableStream.prototype.tee].join();"
        ),
        "TypeError,TypeError,undefined,undefined,undefined,undefined"
    );
}
