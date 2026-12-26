//! What a request says about itself, read off the wire (ADR-0055): the
//! `Accept` value of its destination, `Sec-Fetch-*`, and when it names its
//! `Origin`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use oxidepage_net::{
    CookieJar, Credentials, FetchEngine, Initiator, NetRequest, RequestMode, ResourcePolicy,
    ResourceType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Heads = Arc<Mutex<HashMap<String, HashMap<String, String>>>>;

/// A loopback server that keeps every request head by path. `/to?<url>`
/// redirects to `<url>`; everything else is a `200` any origin may read.
async fn spawn_server() -> (u16, Heads) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let heads = Heads::default();
    let seen = Arc::clone(&heads);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match sock.read(&mut byte).await {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let head = String::from_utf8(head).unwrap();
                let mut lines = head.lines();
                let target = lines.next().unwrap().split(' ').nth(1).unwrap().to_owned();
                let headers = lines
                    .filter_map(|line| line.split_once(": "))
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
                    .collect();
                let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                seen.lock().unwrap().insert(path.to_owned(), headers);
                let (status, location) = if path.starts_with("/to") {
                    ("302 Found", format!("Location: {query}\r\n"))
                } else {
                    ("200 OK", String::new())
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\n{location}Access-Control-Allow-Origin: *\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    (port, heads)
}

fn engine() -> FetchEngine {
    FetchEngine::new(
        Arc::new(ResourcePolicy::permissive_localhost()),
        Arc::new(Mutex::new(CookieJar::new())),
    )
    .unwrap()
}

/// `Accept`, then site, mode, dest and user of `Sec-Fetch-*`, `-` for absent.
fn told(heads: &Heads, path: &str) -> [String; 5] {
    let heads = heads.lock().unwrap();
    let head = heads.get(path).unwrap_or_else(|| panic!("{path} unseen"));
    [
        "accept",
        "sec-fetch-site",
        "sec-fetch-mode",
        "sec-fetch-dest",
        "sec-fetch-user",
    ]
    .map(|name| head.get(name).map_or("-".to_owned(), Clone::clone))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_names_its_destination_mode_and_site() {
    const DOCUMENT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
    const IMAGE: &str = "image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5";

    let (port, heads) = spawn_server().await;
    let eng = engine();
    let base = format!("http://127.0.0.1:{port}");
    let page = Initiator::new(format!("{base}/page"));
    // The same server under another name: another site.
    let foreign = Initiator::new(format!("http://localhost:{port}/page"));
    let sub =
        |path: &str, kind| NetRequest::subresource(format!("{base}{path}"), &page).of_type(kind);

    let cases = [
        (
            NetRequest::navigation(format!("{base}/typed")),
            [DOCUMENT, "none", "navigate", "document", "?1"],
        ),
        (
            NetRequest::navigation_with(format!("{base}/linked"), Some(&foreign), false),
            [DOCUMENT, "cross-site", "navigate", "document", "-"],
        ),
        (
            NetRequest::frame_navigation(format!("{base}/frame"), &page),
            [DOCUMENT, "same-origin", "navigate", "iframe", "-"],
        ),
        (
            sub("/style", ResourceType::Stylesheet),
            ["text/css,*/*;q=0.1", "same-origin", "no-cors", "style", "-"],
        ),
        (
            sub("/image", ResourceType::Image),
            [IMAGE, "same-origin", "no-cors", "image", "-"],
        ),
        (
            sub("/font", ResourceType::Font),
            ["*/*", "same-origin", "no-cors", "font", "-"],
        ),
        (
            sub("/script", ResourceType::Script),
            ["*/*", "same-origin", "no-cors", "script", "-"],
        ),
        (
            NetRequest::module(format!("{base}/module"), &foreign),
            ["*/*", "cross-site", "cors", "script", "-"],
        ),
        (
            NetRequest {
                mode: RequestMode::SameOrigin,
                ..sub("/worker", ResourceType::Script)
            },
            ["*/*", "same-origin", "same-origin", "worker", "-"],
        ),
        (
            NetRequest {
                mode: RequestMode::Cors,
                ..sub("/fetch", ResourceType::Fetch)
            },
            ["*/*", "same-origin", "cors", "empty", "-"],
        ),
    ];
    for (request, expected) in cases {
        let path = request.url[base.len()..].to_owned();
        eng.fetch(request).await.unwrap();
        assert_eq!(told(&heads, &path), expected, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_maker_of_a_request_may_choose_accept_but_not_the_metadata() {
    let (port, heads) = spawn_server().await;
    let eng = engine();
    let page = Initiator::new(format!("http://127.0.0.1:{port}/page"));
    let headers = vec![
        ("Accept".to_owned(), "application/json".to_owned()),
        ("Sec-Fetch-Site".to_owned(), "none".to_owned()),
    ];

    let script = NetRequest {
        headers: headers.clone(),
        mode: RequestMode::Cors,
        ..NetRequest::subresource(format!("http://127.0.0.1:{port}/script"), &page)
            .of_type(ResourceType::Fetch)
    };
    eng.fetch(script).await.unwrap();
    let [accept, site, ..] = told(&heads, "/script");
    assert_eq!(
        [accept.as_str(), site.as_str()],
        ["application/json", "same-origin"]
    );

    // A driver's headers are the operator's.
    let driver = NetRequest {
        header_overrides: Some(headers),
        ..NetRequest::subresource(format!("http://127.0.0.1:{port}/driver"), &page)
    };
    eng.fetch(driver).await.unwrap();
    let [accept, site, ..] = told(&heads, "/driver");
    assert_eq!(
        [accept.as_str(), site.as_str()],
        ["application/json", "none"]
    );
}

/// `Sec-Fetch-Site` counts every URL of a chain, so a request that was sent
/// away and back does not pass for one that never left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chain_that_left_the_site_stays_cross_site() {
    let (port, heads) = spawn_server().await;
    let eng = engine();
    let page = Initiator::new(format!("http://127.0.0.1:{port}/page"));
    let start = format!(
        "http://127.0.0.1:{port}/to-1?http://localhost:{port}/to-2?http://127.0.0.1:{port}/back"
    );
    eng.fetch(NetRequest::subresource(start.clone(), &page))
        .await
        .unwrap();
    for (path, site) in [
        ("/to-1", "same-origin"),
        ("/to-2", "cross-site"),
        ("/back", "cross-site"),
    ] {
        assert_eq!(told(&heads, path)[1], site, "{path}");
    }

    // What nobody's document asked for stays so wherever it is sent.
    eng.fetch(NetRequest::navigation(start)).await.unwrap();
    assert_eq!(told(&heads, "/back")[1], "none");
    assert_eq!(told(&heads, "/back")[4], "?1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_safe_cors_request_names_its_origin_only_to_others() {
    let (port, heads) = spawn_server().await;
    let eng = engine();
    let base = format!("http://127.0.0.1:{port}");
    let page = Initiator::new(format!("{base}/page"));
    let cors = |method: &str, url: String| NetRequest {
        method: method.to_owned(),
        mode: RequestMode::Cors,
        credentials: Credentials::Omit,
        ..NetRequest::subresource(url, &page).of_type(ResourceType::Fetch)
    };
    let origin = |path: &str| heads.lock().unwrap()[path].get("origin").cloned();

    eng.fetch(cors("GET", format!("{base}/own"))).await.unwrap();
    assert_eq!(origin("/own"), None);
    eng.fetch(cors("POST", format!("{base}/own-post")))
        .await
        .unwrap();
    assert_eq!(origin("/own-post").as_deref(), Some(base.as_str()));
    eng.fetch(cors("GET", format!("http://localhost:{port}/other")))
        .await
        .unwrap();
    assert_eq!(origin("/other").as_deref(), Some(base.as_str()));

    // Sent home by another origin: the server at home is told, and not whom.
    eng.fetch(cors(
        "GET",
        format!("http://localhost:{port}/to?{base}/home"),
    ))
    .await
    .unwrap();
    assert_eq!(origin("/home").as_deref(), Some("null"));
}
