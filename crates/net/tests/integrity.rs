//! A response that is not what the request's `integrity` says is a network
//! error, whoever has answered and whichever way it is delivered (ADR-0059).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use oxidepage_net::{
    AuthResponse, Credentials, FulfilledResponse, Initiator, InterceptCommand, NetEvent,
    NetRequest, NetService, NetworkEvent, RequestMode, ResourcePolicy, ResourceType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Of `hello`, which is what every address of the server answers.
const HELLO: &str = "sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=";
/// Of something else.
const OTHER: &str = "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=";

/// * `/auth` — 401 with another body until an `Authorization` header arrives.
/// * `/cors…` — readable across origins.
/// * `/cached` — may be kept for an hour.
/// * `/to?<url>` — 302 to `<url>`.
fn spawn_server() -> u16 {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap().port()).unwrap();
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let read = sock.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
                let path = request.split(' ').nth(1).unwrap_or("/").to_owned();
                let (status, header, body) = if let Some(to) = path.strip_prefix("/to?") {
                    ("302 Found", format!("Location: {to}\r\n"), "")
                } else if path == "/auth" && !request.contains("\nauthorization:") {
                    let challenge = "WWW-Authenticate: Basic realm=\"r\"\r\n";
                    ("401 Unauthorized", challenge.to_owned(), "go away")
                } else if path.starts_with("/cors") {
                    let allow = "Access-Control-Allow-Origin: *\r\n";
                    ("200 OK", allow.to_owned(), "hello")
                } else if path == "/cached" {
                    (
                        "200 OK",
                        "Cache-Control: max-age=3600\r\n".to_owned(),
                        "hello",
                    )
                } else {
                    ("200 OK", String::new(), "hello")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{header}Content-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(response.as_bytes()).await;
            }
        });
    });
    rx.recv().expect("server failed to start")
}

struct Harness {
    port: u16,
    service: NetService,
    events: crossbeam_channel::Receiver<NetEvent>,
}

impl Harness {
    fn new() -> Self {
        let (service, events) =
            NetService::new(ResourcePolicy::permissive_localhost()).expect("net service");
        let port = spawn_server();
        Self {
            port,
            service,
            events,
        }
    }

    /// The request of a script in a document of this server's origin.
    fn request(&self, url: &str, integrity: &str) -> NetRequest {
        let here = format!("http://127.0.0.1:{}", self.port);
        let url = if url.starts_with('/') {
            format!("{here}{url}")
        } else {
            url.to_owned()
        };
        NetRequest {
            integrity: integrity.to_owned(),
            ..NetRequest::subresource(url, &Initiator::new(here)).of_type(ResourceType::Script)
        }
    }

    fn blocking(&self, request: NetRequest) -> Result<String, String> {
        self.service
            .fetch_blocking(request)
            .map(|out| String::from_utf8_lossy(&out.body).into_owned())
            .map_err(|error| error.detail)
    }

    /// The same, by events. Nothing but the error may come of a refused one.
    fn by_events(&self, request: NetRequest) -> Result<String, String> {
        self.service.start_resource(request);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut body = None;
        loop {
            assert!(Instant::now() < deadline, "no terminal event");
            self.service.drain_decisions();
            let Ok(event) = self.events.recv_timeout(Duration::from_millis(5)) else {
                continue;
            };
            if !self.service.note_event(&event) {
                self.service.begin_auth_pause(event);
                continue;
            }
            match event {
                NetEvent::Headers { .. } => body = Some(String::new()),
                NetEvent::Chunk { data, .. } => {
                    let text = String::from_utf8_lossy(&data).into_owned();
                    body.as_mut().expect("the head comes first").push_str(&text);
                }
                NetEvent::Done { .. } => return Ok(body.expect("the head comes first")),
                NetEvent::Error { error, .. } => {
                    assert_eq!(body, None, "a refused response was shown");
                    return Err(error.detail);
                }
                _ => {}
            }
        }
    }

    /// Checks both ways of asking for `url`: it has to be `hello`, and nothing
    /// may come of it if `hello` is not what was expected.
    fn is_checked(&self, url: &str) {
        for ask in [Self::blocking, Self::by_events] {
            assert_eq!(ask(self, self.request(url, HELLO)).as_deref(), Ok("hello"));
            assert_eq!(ask(self, self.request(url, "")).as_deref(), Ok("hello"));
            let refused = ask(self, self.request(url, OTHER)).expect_err(url);
            assert!(refused.contains("the expected hash"), "{url}: {refused}");
        }
    }
}

#[test]
fn a_response_has_to_be_the_expected_one_wherever_it_comes_from() {
    let harness = Harness::new();
    harness.is_checked("/a");
    // Out of the cache, too, which the first of these fills.
    harness.is_checked("/cached");
    harness.is_checked("/to?/a");
    harness.is_checked("data:text/javascript,hello");
    let blob = "blob:http://127.0.0.1/1";
    harness
        .service
        .blob_urls()
        .register(
            blob,
            b"hello".to_vec(),
            String::from("text/javascript"),
            oxidepage_base::MAIN_FRAME,
        )
        .expect("registered");
    harness.is_checked(blob);
}

/// Whether the body of another origin has a hash is not for the page to learn.
#[test]
fn what_the_page_may_not_read_is_refused_unseen() {
    let harness = Harness::new();
    let foreign = |path: &str| format!("http://localhost:{}{path}", harness.port);
    for ask in [Harness::blocking, Harness::by_events] {
        for url in [
            foreign("/a"),
            foreign("/cors"),
            format!("/to?{}", foreign("/cors")),
        ] {
            let refused = [HELLO, OTHER].map(|integrity| {
                ask(&harness, harness.request(&url, integrity)).expect_err("refused")
            });
            assert!(refused[0].contains("another origin"), "{}", refused[0]);
            assert_eq!(refused[0], refused[1], "the two must not be told apart");
            // Nothing that can be checked is nothing to refuse.
            for integrity in ["", "sha1-YWJj"] {
                let answer = ask(&harness, harness.request(&url, integrity));
                assert_eq!(answer.as_deref(), Ok("hello"));
            }
        }
        let with_cors = |path: &str, integrity: &str| NetRequest {
            mode: RequestMode::Cors,
            credentials: Credentials::SameOrigin,
            ..harness.request(&foreign(path), integrity)
        };
        assert_eq!(
            ask(&harness, with_cors("/cors", HELLO)).as_deref(),
            Ok("hello")
        );
        let refused = ask(&harness, with_cors("/cors", OTHER)).expect_err("another hash");
        assert!(refused.contains("the expected hash"), "{refused}");
        let refused = ask(&harness, with_cors("/a", HELLO)).expect_err("no CORS");
        assert!(refused.contains("CORS"), "{refused}");
    }
}

/// Has a driver answer every request with `body`, or a challenge with a
/// password, and lets everything else through.
fn drive(harness: &Harness, body: Option<&'static str>) {
    let control = harness.service.intercept();
    control.enable(0, "s", Vec::new(), /* handle_auth */ true);
    harness
        .service
        .set_observer(Some(Rc::new(move |event, _frame| match event {
            NetworkEvent::Paused { id, .. } => control.send(match body {
                None => InterceptCommand::release(id),
                Some(body) => InterceptCommand::Fulfill {
                    id,
                    response: Box::new(FulfilledResponse {
                        status: 200,
                        status_text: String::from("OK"),
                        headers: Vec::new(),
                        body: body.as_bytes().to_vec(),
                    }),
                },
            }),
            NetworkEvent::AuthRequired { id, .. } => control.send(InterceptCommand::Auth {
                id,
                response: AuthResponse::Provide {
                    username: String::from("alice"),
                    password: String::from("secret"),
                },
            }),
            _ => {}
        })));
}

#[test]
fn what_a_driver_answers_is_checked_as_well() {
    let harness = Harness::new();
    drive(&harness, Some("hello"));
    harness.is_checked("/a");
    drive(&harness, Some("something the page did not expect"));
    for ask in [Harness::blocking, Harness::by_events] {
        let refused = ask(&harness, harness.request("/a", HELLO)).expect_err("refused");
        assert!(refused.contains("the expected hash"), "{refused}");
    }
}

/// The page of a server that asks who it is has another hash, and must not be
/// taken for the answer before the driver has been asked.
#[test]
fn a_challenge_is_answered_before_anything_is_checked() {
    let harness = Harness::new();
    drive(&harness, None);
    harness.is_checked("/auth");
}

/// A failure like any other to whoever watches: one, and no response.
#[test]
fn a_refused_response_is_one_failure_in_the_record() {
    let harness = Harness::new();
    let log: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = Rc::clone(&log);
    harness
        .service
        .set_observer(Some(Rc::new(move |event, _frame| {
            sink.borrow_mut().push(match event {
                NetworkEvent::Requested { .. } => String::from("requested"),
                NetworkEvent::Failed { error, .. } => format!("failed: {error}"),
                other => format!("{other:?}"),
            });
        })));
    for ask in [Harness::blocking, Harness::by_events] {
        ask(&harness, harness.request("/a", OTHER)).expect_err("refused");
        let log = log.take();
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[0], "requested");
        assert!(
            log[1].starts_with("failed: ") && log[1].contains("integrity"),
            "{log:?}"
        );
    }
}
