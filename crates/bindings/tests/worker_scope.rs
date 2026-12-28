//! The two ends of a dedicated worker as script sees them (ADR-0049), without
//! the threads that join them: the embedder's side is played by the test.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use oxidepage_base::{RequestId, id::FIRST_GENERATION};
use oxidepage_bindings::{
    BindCx, ConsoleMessage, DialogRequest, DialogResponse, HostHooks, ImportedScript,
    MessageQueueFull, NavigatorData, PrivateStorageAreas, ScriptError, ScriptErrorKind,
    SerializedValue, SharedStorage, StorageAreaKind, WorkerHost, WorkerId, WorkerRequest,
    WorkerScope, WorkerScopeHost, WorkerType, WorldId, WorldState, deliver_from_worker,
    deliver_to_worker, deliver_worker_error, deliver_worker_failure, forget_worker, install,
    install_worker, microtask_checkpoint, process_finalized, report_exception,
};
use oxidepage_dom::{ParseOptions, parse_document};
use oxidepage_js::{JsEngine, JsRealm, JsValue, QuickJsEngine, QuickJsRealm, RealmOptions};
use oxidepage_net::{BlobCapture, Credentials, NetRequest};

#[derive(Default)]
struct Hooks {
    console: RefCell<Vec<ConsoleMessage>>,
    errors: RefCell<Vec<ScriptError>>,
    storage: PrivateStorageAreas,
    workers: Option<Rc<FakeWorkers>>,
}

impl HostHooks for Hooks {
    fn storage(&self, kind: StorageAreaKind, origin: &str) -> SharedStorage {
        self.storage.area(kind, origin)
    }
    fn console_message(&self, message: ConsoleMessage) {
        self.console.borrow_mut().push(message);
    }
    fn report_error(&self, error: ScriptError) {
        self.errors.borrow_mut().push(error);
    }
    fn run_dialog(&self, _request: DialogRequest) -> DialogResponse {
        DialogResponse::default()
    }
    fn schedule_timer(
        &self,
        _world: WorldId,
        _callback: JsValue,
        _args: Vec<JsValue>,
        _delay_ms: f64,
        _repeat: bool,
    ) -> f64 {
        1.0
    }
    fn clear_timer(&self, _id: f64) {}
    fn request_animation_frame(&self, _world: WorldId, _callback: JsValue) -> f64 {
        1.0
    }
    fn cancel_animation_frame(&self, _id: f64) {}
    fn forget_world(&self, _world: WorldId) {}
    fn start_fetch(&self, _request: NetRequest) -> RequestId {
        RequestId::from_parts(1, FIRST_GENERATION)
    }
    fn abort(&self, _id: RequestId) {}
    fn get_cookie(&self, _document_url: &str) -> String {
        String::new()
    }
    fn set_cookie(&self, _document_url: &str, _cookie: &str) {}
    fn worker_host(&self) -> Option<Rc<dyn WorkerHost>> {
        let host = self.workers.as_ref()?;
        Some(Rc::clone(host) as Rc<dyn WorkerHost>)
    }
}

/// The page's workers, recorded instead of run.
#[derive(Default)]
struct FakeWorkers {
    started: RefCell<Vec<WorkerRequest>>,
    posted: RefCell<Vec<(WorkerId, Arc<SerializedValue>)>>,
    terminated: RefCell<Vec<WorkerId>>,
    full: Cell<bool>,
}

impl WorkerHost for FakeWorkers {
    fn start(&self, request: WorkerRequest) -> WorkerId {
        let mut started = self.started.borrow_mut();
        started.push(request);
        WorkerId(started.len() as u64)
    }
    fn post_message(
        &self,
        worker: WorkerId,
        message: Arc<SerializedValue>,
    ) -> Result<(), MessageQueueFull> {
        if self.full.get() {
            return Err(MessageQueueFull);
        }
        self.posted.borrow_mut().push((worker, message));
        Ok(())
    }
    fn terminate(&self, worker: WorkerId) {
        self.terminated.borrow_mut().push(worker);
    }
}

/// The page as a worker sees it.
#[derive(Default)]
struct FakePage {
    posted: RefCell<Vec<Arc<SerializedValue>>>,
    closed: Cell<bool>,
    /// Whether the worker is stopped by the first message it posts.
    stops: Cell<bool>,
    scripts: RefCell<HashMap<String, ImportedScript>>,
    imported: RefCell<Vec<String>>,
}

impl WorkerScopeHost for FakePage {
    fn post_message(&self, message: Arc<SerializedValue>) {
        self.posted.borrow_mut().push(message);
    }
    fn close(&self) {
        self.closed.set(true);
    }
    fn is_stopped(&self) -> bool {
        self.stops.get() && !self.posted.borrow().is_empty()
    }
    fn capture_blob(&self, _url: &str) -> Option<BlobCapture> {
        None
    }
    fn import_script(
        &self,
        url: &str,
        _blob: Option<BlobCapture>,
    ) -> Result<ImportedScript, String> {
        self.imported.borrow_mut().push(url.to_owned());
        let scripts = self.scripts.borrow();
        scripts.get(url).cloned().ok_or_else(|| "404".to_owned())
    }
}

/// A realm with its global object. Field order is drop order: the state holds
/// values of the realm.
struct Realm {
    state: Rc<WorldState>,
    hooks: Rc<Hooks>,
    realm: QuickJsRealm,
}

impl Realm {
    fn page(hooks: Hooks) -> Self {
        let realm = new_realm();
        let html = "<!DOCTYPE html><title>page</title>";
        let mut dom = parse_document(html, ParseOptions::default()).tree;
        dom.set_document_url("https://example.org/dir/page.html".to_owned());
        let hooks = Rc::new(hooks);
        let state = install(
            &realm,
            Rc::new(RefCell::new(dom)),
            Rc::clone(&hooks) as Rc<dyn HostHooks>,
            oxidepage_style::Viewport::default(),
        )
        .expect("the page installs");
        Self {
            state,
            hooks,
            realm,
        }
    }

    fn with_cx<T>(&self, f: impl FnOnce(&BindCx<'_>) -> T) -> T {
        self.realm.with_scope(|scope| {
            f(&BindCx {
                scope,
                state: Rc::clone(&self.state),
            })
        })
    }

    fn eval(&self, source: &str) -> JsValue {
        self.with_cx(|cx| {
            let result = cx.scope.eval(source, "test.js");
            microtask_checkpoint(cx);
            result.unwrap_or_else(|error| panic!("{source}\n  threw {}", error.rendered()))
        })
    }

    fn string(&self, source: &str) -> String {
        match self.eval(source) {
            JsValue::String(text) => text,
            other => panic!("{source}\n  gave {other:?}"),
        }
    }

    /// `name: message` of what `source` throws.
    fn throws(&self, source: &str) -> String {
        self.string(&format!(
            "(() => {{ try {{ {source}; }} catch (e) {{ return `${{e.name}}: ${{e.message}}`; }}
                       return 'nothing'; }})()"
        ))
    }

    /// Collects garbage and lets go of what only the collected objects held.
    fn collect(&self) {
        self.realm.run_gc();
        process_finalized(&self.state, self.realm.take_finalized());
    }
}

impl Drop for Realm {
    fn drop(&mut self) {
        self.state.release_js();
    }
}

fn new_realm() -> QuickJsRealm {
    QuickJsEngine
        .new_realm(RealmOptions::default())
        .expect("realm")
}

const WORKER_URL: &str = "https://example.org/dir/worker.js?v=1";

fn worker_of_type(worker_type: WorkerType) -> (Realm, Rc<FakePage>) {
    let realm = new_realm();
    let hooks = Rc::new(Hooks::default());
    let page = Rc::new(FakePage::default());
    let state = install_worker(
        &realm,
        WORKER_URL,
        Rc::clone(&hooks) as Rc<dyn HostHooks>,
        NavigatorData::default(),
        WorkerScope {
            name: "counter".to_owned(),
            worker_type,
            is_secure_context: true,
            host: Rc::clone(&page) as Rc<dyn WorkerScopeHost>,
        },
    )
    .expect("the worker installs");
    let worker = Realm {
        state,
        hooks,
        realm,
    };
    (worker, page)
}

fn worker() -> (Realm, Rc<FakePage>) {
    worker_of_type(WorkerType::Classic)
}

// === The worker's global object ===

/// The names a worker's global object has beyond the language's own, and
/// nothing else: a new global that reaches workers by accident fails here, and
/// so does one that stops reaching them.
#[test]
fn a_worker_has_exactly_these_globals() {
    const OWN: &str = "
        AbortController AbortSignal Blob ByteLengthQueuingStrategy CountQueuingStrategy Crypto
        CustomEvent DOMException DOMRect DOMRectReadOnly DedicatedWorkerGlobalScope
        ErrorEvent Event EventTarget File FileList FileReader FormData
        Headers Intl MessageEvent Performance PerformanceEntry PerformanceMark PerformanceMeasure
        PerformanceObserver PerformanceObserverEntryList PerformanceResourceTiming ProgressEvent
        PromiseRejectionEvent
        ReadableStream ReadableStreamDefaultController ReadableStreamDefaultReader Request Response
        TextDecoder TextEncoder URL URLSearchParams WorkerGlobalScope WorkerLocation
        WorkerNavigator WritableStream WritableStreamDefaultController WritableStreamDefaultWriter
        XMLHttpRequest XMLHttpRequestEventTarget XMLHttpRequestUpload
        atob btoa clearInterval clearTimeout close console crossOriginIsolated crypto fetch
        isSecureContext name onmessage onmessageerror origin performance postMessage
        queueMicrotask reportError setInterval setTimeout structuredClone";
    const INHERITED: &str = "
        addEventListener dispatchEvent importScripts location navigator onerror
        onrejectionhandled onunhandledrejection
        removeEventListener self";

    let bare = new_realm();
    let language = bare.with_scope(|scope| {
        let names = scope
            .eval(
                "Object.getOwnPropertyNames(globalThis).join(' ')",
                "bare.js",
            )
            .expect("evaluates");
        match names {
            JsValue::String(names) => names,
            other => panic!("{other:?}"),
        }
    });
    let language: Vec<&str> = language.split(' ').collect();

    let (worker, _page) = worker();
    let own = worker.string("Object.getOwnPropertyNames(self).sort().join(' ')");
    let expected: Vec<&str> = OWN
        .split_whitespace()
        .filter(|name| cfg!(feature = "intl") || *name != "Intl")
        .collect();
    // The engine brings a few of the web's names itself (`atob`), so being in
    // a bare realm excuses only what the list does not ask for.
    let own: Vec<&str> = own
        .split(' ')
        .filter(|name| expected.contains(name) || !language.contains(name))
        .collect();
    assert_eq!(own, expected);
    // And nothing the engine brings is a name of the page's.
    for name in ["document", "window", "localStorage", "CSS", "Worker"] {
        assert!(!language.contains(&name), "{name}");
    }

    let inherited = worker.string(
        "(() => {
            const names = new Set();
            for (let o = Object.getPrototypeOf(self); o !== Object.prototype; o = Object.getPrototypeOf(o))
                for (const name of Object.getOwnPropertyNames(o)) names.add(name);
            names.delete('constructor');
            return [...names].sort().join(' ');
        })()",
    );
    assert_eq!(
        inherited.split(' ').collect::<Vec<_>>(),
        INHERITED.split_whitespace().collect::<Vec<_>>()
    );
    // Nor can one be asked for: the standard ignores the assignment.
    assert_eq!(
        worker.string(
            "const xhr = new XMLHttpRequest();
             xhr.responseType = 'json';
             xhr.responseType = 'document';
             xhr.responseType"
        ),
        "json"
    );
    // What the interfaces themselves leave out.
    assert_eq!(
        worker.string(
            "['timing' in Performance.prototype, 'responseXML' in XMLHttpRequest.prototype].join()"
        ),
        "false,false"
    );
}

/// A script is free to use `name` for something of its own.
#[test]
fn the_workers_name_can_be_replaced() {
    let (worker, _page) = worker();
    assert_eq!(
        worker.string(
            "'use strict';
             const before = name;
             name = 'mine';
             const now = Object.getOwnPropertyDescriptor(self, 'name');
             [before, name, now.value, now.writable, now.enumerable, now.configurable].join()"
        ),
        "counter,mine,mine,true,true,true"
    );
}

#[test]
fn the_global_object_is_a_dedicated_worker_global_scope() {
    let (worker, _page) = worker();
    assert_eq!(
        worker.string(
            "[self === globalThis, self instanceof DedicatedWorkerGlobalScope,
              self instanceof WorkerGlobalScope, self instanceof EventTarget, String(self),
              name, typeof document, typeof window].join()"
        ),
        "true,true,true,true,[object DedicatedWorkerGlobalScope],counter,undefined,undefined"
    );
}

#[test]
fn location_and_navigator_describe_the_worker() {
    let (worker, _page) = worker();
    assert_eq!(
        worker.string(
            "[String(location), location.origin, location.pathname, location.search,
              location instanceof WorkerLocation, 'assign' in location].join()"
        ),
        format!("{WORKER_URL},https://example.org,/dir/worker.js,?v=1,true,false")
    );
    // Read-only, so an assignment changes nothing and loads nothing.
    assert_eq!(
        worker.string("location.href = 'https://example.org/other'; location.href"),
        WORKER_URL
    );
    assert_eq!(
        worker.string(
            "[navigator instanceof WorkerNavigator, navigator.userAgent.length > 0,
              navigator.languages.length > 0, 'webdriver' in navigator, 'plugins' in navigator].join()"
        ),
        "true,true,true,false,false"
    );
}

/// The interpreter asks whether to stop only every so many steps, and a step
/// may copy a large buffer. So the call during which a worker is stopped is the
/// last thing its script does, whatever the script makes of it.
#[test]
fn a_stopped_worker_does_not_return_from_a_call() {
    for script in [
        "for (let i = 0; i < 9; i++) { postMessage(i); }",
        "for (let i = 0; i < 9; i++) { try { postMessage(i); } catch {} }",
        "try { postMessage(0); } finally { postMessage(1); }",
        "[0, 1].forEach((i) => postMessage(i))",
    ] {
        let (worker, page) = worker();
        page.stops.set(true);
        let error = worker
            .with_cx(|cx| cx.scope.eval(script, "test.js"))
            .expect_err(script);
        assert_eq!(error.message(), "interrupted", "{script}");
        assert_eq!(page.posted.borrow().len(), 1, "{script}");
    }
    // Any call into the engine will do, a getter included.
    let (worker, page) = worker();
    page.stops.set(true);
    let script = "postMessage(0)";
    let _ = worker.with_cx(|cx| cx.scope.eval(script, "test.js"));
    let script = "globalThis.n = 0; for (; n < 9; n++) { try { self.name; } catch {} }";
    let _ = worker.with_cx(|cx| cx.scope.eval(script, "test.js"));
    page.stops.set(false);
    assert_eq!(worker.string("String(n)"), "0");
}

#[test]
fn import_scripts_runs_them_in_order_in_the_global_scope() {
    let (worker, page) = worker();
    for (name, source) in [("a.js", "var log = ['a'];"), ("b.js", "log.push('b');")] {
        let url = format!("https://example.org/dir/{name}");
        let script = ImportedScript {
            url: url.clone(),
            source: source.to_owned(),
            muted_errors: false,
        };
        page.scripts.borrow_mut().insert(url, script);
    }
    assert_eq!(
        worker.string("importScripts('a.js', './b.js'); log.join()"),
        "a,b"
    );
    assert_eq!(
        *page.imported.borrow(),
        [
            "https://example.org/dir/a.js",
            "https://example.org/dir/b.js"
        ]
    );
}

#[test]
fn import_scripts_reports_what_went_wrong() {
    let (worker, page) = worker();
    for (name, muted_errors) in [("throws.js", false), ("muted.js", true)] {
        let url = format!("https://example.org/dir/{name}");
        let script = ImportedScript {
            url: url.clone(),
            source: "throw new RangeError('secret');".to_owned(),
            muted_errors,
        };
        page.scripts.borrow_mut().insert(url, script);
    }
    assert_eq!(
        worker.throws("importScripts('throws.js')"),
        "RangeError: secret"
    );
    let muted = worker.throws("importScripts('muted.js')");
    assert!(muted.starts_with("NetworkError: ") && !muted.contains("secret"));
    assert!(
        worker
            .throws("importScripts('missing.js')")
            .starts_with("NetworkError: ")
    );
    // A bad address stops the call before anything is fetched.
    page.imported.borrow_mut().clear();
    assert!(
        worker
            .throws("importScripts('throws.js', 'http://[')")
            .starts_with("SyntaxError: ")
    );
    assert!(page.imported.borrow().is_empty());

    let (module, _page) = worker_of_type(WorkerType::Module);
    assert!(
        module
            .throws("importScripts('a.js')")
            .starts_with("TypeError: ")
    );
}

#[test]
fn a_worker_posts_and_closes_through_its_host() {
    let (worker, page) = worker();
    assert_eq!(
        worker.string(
            "const a = new ArrayBuffer(4), b = new ArrayBuffer(8), c = new ArrayBuffer(2);
             postMessage([a, b, c], [a]);
             postMessage(b, { transfer: [b] });
             postMessage(c);
             [a.byteLength, b.byteLength, c.byteLength].join()"
        ),
        "0,0,2"
    );
    assert_eq!(page.posted.borrow().len(), 3);
    assert!(
        worker
            .throws("postMessage(() => 1)")
            .starts_with("DataCloneError: ")
    );
    assert!(
        worker
            .throws("postMessage(1, 'nope')")
            .starts_with("TypeError: ")
    );
    assert!(!page.closed.get());
    worker.eval("close()");
    assert!(page.closed.get());
}

#[test]
fn a_message_reaches_the_worker_as_an_event() {
    let (worker, page) = worker();
    worker.eval("postMessage(new Map([['k', [1, 2]]]))");
    let message = Arc::clone(&page.posted.borrow()[0]);
    worker.eval(
        "var seen = [];
         onmessage = (e) => seen.push(e.data.get('k').join('+'), e.target === self, e.isTrusted);
         addEventListener('message', (e) => seen.push(e.origin === '', e.source === null));",
    );
    worker.with_cx(|cx| deliver_to_worker(cx, &message));
    assert_eq!(worker.string("seen.join()"), "true,true,1+2,true,true");
}

// === Uncaught exceptions ===

/// Runs `script` as a worker's task and reports what it throws.
fn run_task(worker: &Realm, script: &str) {
    worker.with_cx(|cx| {
        if let Err(error) = cx.scope.eval(script, "https://example.org/dir/worker.js") {
            report_exception(cx, ScriptErrorKind::Uncaught, &error);
        }
        microtask_checkpoint(cx);
    });
}

#[test]
fn an_uncaught_exception_fires_error_at_the_worker_first() {
    let (worker, _page) = worker();
    worker.eval(
        "var seen = [];
         onerror = function (message, file, line, column, error) {
             seen.push(arguments.length, message, file, line, column > 0, error instanceof RangeError);
         };
         addEventListener('error', (e) => seen.push(e instanceof ErrorEvent, e.message, e.lineno));",
    );
    run_task(&worker, "\nthrow new RangeError('boom');");
    assert_eq!(
        worker.string("seen.join('|')"),
        "true|Uncaught RangeError: boom|2|5|Uncaught RangeError: boom|\
         https://example.org/dir/worker.js|2|true|true"
    );
    // Nobody said it was handled, so it goes on to the page.
    let errors = worker.hooks.errors.borrow();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].message, "boom");
}

#[test]
fn a_handled_exception_stays_in_the_worker() {
    // `onerror` says so by returning true, a listener by canceling.
    for handler in [
        "onerror = () => true;",
        "addEventListener('error', (e) => e.preventDefault());",
    ] {
        let (worker, _page) = worker();
        worker.eval(handler);
        run_task(&worker, "throw 1");
        assert!(worker.hooks.errors.borrow().is_empty(), "{handler}");
    }
    // Returning false is not it, though it cancels any other event.
    let (worker, _page) = worker();
    worker.eval("onerror = () => false;");
    run_task(&worker, "throw 1");
    assert_eq!(worker.hooks.errors.borrow().len(), 1);
}

/// A handler that throws is reported without calling it again.
#[test]
fn an_exception_in_onerror_does_not_recurse() {
    let (worker, _page) = worker();
    worker.eval("var calls = 0; onerror = () => { calls++; throw new Error('second'); };");
    run_task(&worker, "throw new Error('first')");
    assert_eq!(worker.string("String(calls)"), "1");
    let errors = worker.hooks.errors.borrow();
    let messages: Vec<&str> = errors.iter().map(|error| &*error.message).collect();
    assert_eq!(messages, ["second", "first"]);
}

/// A worker's own context number would name some context of the page.
#[test]
fn a_console_line_from_a_worker_names_no_context() {
    let (worker, _page) = worker();
    worker.eval("console.log('hello')");
    let lines = worker.hooks.console.borrow();
    assert_eq!(lines.len(), 1);
    assert_eq!((&*lines[0].message, lines[0].context_id), ("hello", None));
}

#[test]
fn user_timing_works_without_navigation_timing() {
    let (worker, _page) = worker();
    assert_eq!(
        worker.string(
            "performance.mark('a');
             performance.measure('m', 'a');
             // An ordinary name here: there is no `performance.timing`.
             performance.mark('domComplete');
             performance.getEntries().map((e) => e.name).sort().join()"
        ),
        "a,domComplete,m"
    );
    // But a measure cannot start there, mark or no mark.
    for name in ["loadEventEnd", "domComplete"] {
        let thrown = worker.throws(&format!("performance.measure('n', '{name}')"));
        assert!(thrown.starts_with("TypeError: "), "{thrown}");
    }
}

// === The page's side ===

fn page_with_workers() -> (Realm, Rc<FakeWorkers>) {
    let workers = Rc::new(FakeWorkers::default());
    let page = Realm::page(Hooks {
        workers: Some(Rc::clone(&workers)),
        ..Hooks::default()
    });
    (page, workers)
}

/// Absent beats fake (P6): the constructor could only ever fail.
#[test]
fn a_page_without_a_worker_host_has_no_worker_constructor() {
    let page = Realm::page(Hooks::default());
    assert_eq!(
        page.string("[typeof Worker, 'Worker' in self].join()"),
        "undefined,false"
    );
    let (page, _workers) = page_with_workers();
    assert_eq!(
        page.string("[typeof Worker, typeof WorkerGlobalScope, typeof importScripts].join()"),
        "function,undefined,undefined"
    );
}

#[test]
fn the_constructor_resolves_its_arguments() {
    let (page, workers) = page_with_workers();
    page.eval(
        "new Worker('../w.js');
         new Worker('blob:https://example.org/1', { type: 'module', name: 'n', credentials: 'omit' });",
    );
    let started = workers.started.borrow();
    assert_eq!(started[0].url, "https://example.org/w.js");
    assert_eq!(started[0].worker_type, WorkerType::Classic);
    assert_eq!(started[0].credentials, Credentials::SameOrigin);
    assert_eq!(started[0].name, "");
    assert_eq!(started[1].url, "blob:https://example.org/1");
    assert_eq!(started[1].worker_type, WorkerType::Module);
    assert_eq!(started[1].credentials, Credentials::Omit);
    assert_eq!(started[1].name, "n");
    drop(started);

    for (source, expected) in [
        ("new Worker()", "TypeError"),
        ("new Worker('http://[')", "SyntaxError"),
        ("new Worker('w.js', { type: 'shared' })", "TypeError"),
        ("new Worker('w.js', { credentials: 'all' })", "TypeError"),
        ("new Worker('w.js', 1)", "TypeError"),
        ("Worker('w.js')", "TypeError"),
    ] {
        let thrown = page.throws(source);
        assert!(thrown.starts_with(expected), "{source}: {thrown}");
    }
    assert_eq!(workers.started.borrow().len(), 2);
}

#[test]
fn post_message_hands_the_value_to_the_host() {
    let (page, workers) = page_with_workers();
    assert_eq!(
        page.string(
            "const w = new Worker('w.js');
             const buffer = new ArrayBuffer(4);
             w.postMessage({ buffer }, [buffer]);
             String(buffer.byteLength)"
        ),
        "0"
    );
    assert_eq!(workers.posted.borrow()[0].0, WorkerId(1));
    workers.full.set(true);
    assert!(
        page.throws("w.postMessage(1)")
            .starts_with("DataCloneError: ")
    );
}

#[test]
fn a_worker_object_hears_from_its_worker() {
    let (page, _workers) = page_with_workers();
    page.eval(
        "var seen = [];
         const w = new Worker('w.js');
         w.onmessage = (e) => seen.push(e.data, e.target === w, e.source);
         w.onerror = (e) => { seen.push(e.type, e.message, e.lineno, e.error); e.preventDefault(); };",
    );
    let (worker, scope) = worker();
    worker.eval("postMessage('hi')");
    let message = Arc::clone(&scope.posted.borrow()[0]);
    page.with_cx(|cx| deliver_from_worker(cx, WorkerId(1), &message));
    run_task(&worker, "throw new Error('inside')");
    let error = worker.hooks.errors.borrow()[0].clone();
    let handled = page.with_cx(|cx| deliver_worker_error(cx, WorkerId(1), &error));
    assert!(handled);
    assert_eq!(
        page.string("JSON.stringify(seen)"),
        r#"["hi",true,null,"error","Uncaught Error: inside",1,null]"#
    );
    // An `onerror` that does nothing leaves the error to the page, and
    // returning `true` means nothing here: this is not a global object.
    page.eval("w.onerror = () => true");
    assert!(!page.with_cx(|cx| deliver_worker_error(cx, WorkerId(1), &error)));
}

#[test]
fn a_worker_that_cannot_start_gets_a_plain_error_event() {
    let (page, _workers) = page_with_workers();
    page.eval(
        "var seen = '';
         new Worker('w.js').onerror = (e) => { seen = [e.constructor.name, e.cancelable].join(); };",
    );
    page.with_cx(|cx| deliver_worker_failure(cx, WorkerId(1)));
    assert_eq!(page.string("seen"), "Event,false");
}

/// A page often keeps no reference to a worker it only listens to.
#[test]
fn a_live_worker_keeps_its_object_and_a_dead_one_does_not() {
    let (page, _workers) = page_with_workers();
    page.eval(
        "var seen = [];
         var weak = new WeakRef(new Worker('w.js'));
         weak.deref().onmessage = (e) => seen.push(e.data);",
    );
    page.collect();
    let (worker, scope) = worker();
    worker.eval("postMessage(7)");
    let message = Arc::clone(&scope.posted.borrow()[0]);
    page.with_cx(|cx| deliver_from_worker(cx, WorkerId(1), &message));
    assert_eq!(page.string("seen.join()"), "7");

    forget_worker(&page.state, WorkerId(1));
    // One turn of the engine, so the `WeakRef` read above no longer holds it.
    page.eval("0");
    page.collect();
    assert_eq!(page.string("typeof weak.deref()"), "undefined");
    page.with_cx(|cx| deliver_from_worker(cx, WorkerId(1), &message));
    assert_eq!(page.string("seen.join()"), "7");
}

#[test]
fn terminate_silences_the_worker_and_leaves_the_object_usable() {
    let (page, workers) = page_with_workers();
    page.eval(
        "var seen = [];
         const w = new Worker('w.js');
         w.onmessage = (e) => seen.push(e.data);
         w.addEventListener('ping', (e) => seen.push(e.target === w));
         w.terminate();
         w.terminate();
         w.dispatchEvent(new Event('ping'));
         w.postMessage('into the void');",
    );
    assert_eq!(*workers.terminated.borrow(), [WorkerId(1)]);
    let (worker, scope) = worker();
    worker.eval("postMessage(1)");
    let message = Arc::clone(&scope.posted.borrow()[0]);
    page.with_cx(|cx| deliver_from_worker(cx, WorkerId(1), &message));
    assert_eq!(page.string("seen.join()"), "true");
}

#[test]
fn error_event_is_constructible_and_drives_onerror_on_a_window() {
    let page = Realm::page(Hooks::default());
    assert_eq!(
        page.string(
            "const e = new ErrorEvent('error', { message: 'm', filename: 'f', lineno: 3, colno: 4, error: 5 });
             const d = new ErrorEvent('x');
             [e.message, e.filename, e.lineno, e.colno, e.error, e instanceof Event,
              d.message === '', d.lineno, d.error].join()"
        ),
        "m,f,3,4,5,true,true,0,"
    );
    assert_eq!(
        page.string(
            "var got;
             window.onerror = (...args) => { got = args.join(); return true; };
             const c = new ErrorEvent('error', { message: 'm', lineno: 1, cancelable: true });
             const notCanceled = window.dispatchEvent(c);
             got + '|' + notCanceled"
        ),
        "m,,1,0,|false"
    );
    // Only an `ErrorEvent` is taken apart: any other `error` passes itself.
    assert_eq!(
        page.string(
            "window.onerror = (...args) => { got = args.length + args[0].constructor.name; };
             window.dispatchEvent(new Event('error'));
             got"
        ),
        "1Event"
    );
}
