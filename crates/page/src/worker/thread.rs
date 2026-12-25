//! A worker's own thread: its realm, its event loop, and what its script
//! reaches the page through (ADR-0049 D3, D6).

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::convert::Infallible;
use std::panic::AssertUnwindSafe;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender};
use oxidepage_base::id::FIRST_GENERATION;
use oxidepage_base::{FrameId, RequestId};
use oxidepage_bindings::{
    BindCx, ConsoleMessage, DialogRequest, DialogResponse, FrameShared, HostHooks, ImportedScript,
    NavigatorData, PrivateStorageAreas, ScriptError, ScriptErrorKind, SerializedValue,
    SharedStorage, StorageAreaKind, WorkerScope, WorkerScopeHost, WorkerType, WorldId, WorldState,
    install_worker, microtask_checkpoint, report_exception,
};
use oxidepage_js::{
    JsEngine, JsRealm, JsValue, ModuleSource, PromiseState, QuickJsEngine, QuickJsRealm,
    RealmOptions,
};
use oxidepage_net::{
    BlobCapture, BlobUrlStore, Credentials, Initiator, NetRequest, ResourceTiming, ResourceType,
    ResponseType,
};
use url::Origin;

use super::link::{FromWorker, PageLink, ToWorker};
use super::{Script, ScriptLoad};
use crate::rejections::PendingRejections;
use crate::timers::{Timer, TimerQueue};

/// A worker thread's native stack beyond what its script may use: the engine's
/// own frames below and above the script's.
const NATIVE_STACK_HEADROOM: usize = 1536 * 1024;

/// Everything a worker's thread starts with.
pub(super) struct Launch {
    pub(super) link: PageLink,
    pub(super) inbox: Receiver<ToWorker>,
    pub(super) script: Script,
    pub(super) worker_type: WorkerType,
    pub(super) name: String,
    pub(super) credentials: Credentials,
    /// The origin of the document that started it, which is not the worker's
    /// own when the script is a `data:` URL.
    pub(super) owner_origin: Origin,
    pub(super) is_secure_context: bool,
    /// The browsing context the worker belongs to, whose blob URLs its own are
    /// counted among.
    pub(super) frame: FrameId,
    pub(super) navigator: NavigatorData,
    pub(super) options: RealmOptions,
    pub(super) blob_urls: Arc<BlobUrlStore>,
}

/// A running worker thread, as its page holds it.
pub(super) struct Thread {
    handle: JoinHandle<()>,
    /// Disconnects as the thread's last act.
    done: Receiver<Infallible>,
}

impl Thread {
    /// Waits for the thread until `deadline`, then leaves it to finish alone.
    pub(super) fn join_until(self, deadline: Instant) {
        // `JoinHandle` has no wait with a deadline, so the channel does the
        // waiting and the join only collects what has already ended.
        if self.done.recv_deadline(deadline)
            == Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        {
            self.join();
        }
    }

    /// Collects a thread that has sent [`FromWorker::Exited`].
    pub(super) fn join(self) {
        // A panic was already reported from inside the thread.
        let _ = self.handle.join();
    }
}

pub(super) fn spawn(launch: Launch) -> std::io::Result<Thread> {
    spawn_with(launch, Worker::event_loop)
}

/// [`spawn`], with what the worker does once its script has run.
pub(super) fn spawn_with(
    launch: Launch,
    then: impl FnOnce(&Worker) + Send + 'static,
) -> std::io::Result<Thread> {
    let (alive, done) = crossbeam_channel::bounded(0);
    let script_stack = launch
        .options
        .max_stack_size
        .unwrap_or(crate::worlds::WORLD_STACK_BYTES);
    let handle = std::thread::Builder::new()
        .name(format!("worker-{}", launch.link.worker.0))
        .stack_size(script_stack.saturating_add(NATIVE_STACK_HEADROOM))
        .spawn(move || {
            let _alive: Sender<Infallible> = alive;
            let link = launch.link.clone();
            run_to_exit(&link, move || run(launch, then));
        })?;
    Ok(Thread { handle, done })
}

/// Runs a worker's body and sees to it that the page hears how it ended,
/// whichever way it did.
fn run_to_exit(link: &PageLink, body: impl FnOnce() -> Result<(), String>) {
    // Unwind safety: the body owns everything it touches, and drops it on the
    // way out. What it shares with the page is channels and a byte count.
    match std::panic::catch_unwind(AssertUnwindSafe(body)) {
        Ok(Ok(())) => {}
        Ok(Err(reason)) => link.send(FromWorker::Failed(reason)),
        Err(_) => link.send(FromWorker::Uncaught(ScriptError::engine(
            ScriptErrorKind::Uncaught,
            "the worker stopped on an internal error".to_owned(),
            crate::epoch_ms(),
        ))),
    }
    #[cfg(test)]
    super::tests::note_runtimes_left();
    link.send_exit();
}

/// A worker's whole life. `Err` when its script never got to run.
fn run(launch: Launch, then: impl FnOnce(&Worker)) -> Result<(), String> {
    let Launch {
        link,
        inbox,
        script,
        worker_type,
        name,
        credentials,
        owner_origin,
        is_secure_context,
        frame,
        navigator,
        options,
        blob_urls,
    } = launch;
    let stop = link.stop.clone();
    let hooks = Rc::new(WorkerHooks {
        link,
        inbox,
        backlog: RefCell::new(VecDeque::new()),
        timers: TimerQueue::default(),
        rejections: PendingRejections::default(),
        closing: Cell::new(false),
        last_request: Cell::new(0),
        credentials,
        initiator: OnceCell::new(),
        context: OnceCell::new(),
        frame,
        blob_urls,
        created_urls: RefCell::new(HashSet::new()),
        storage: PrivateStorageAreas::default(),
    });
    let realm = QuickJsEngine
        .new_realm(options)
        .map_err(|error| error.to_string())?;
    let state = install_worker(
        &realm,
        &script.url,
        Rc::clone(&hooks) as Rc<dyn HostHooks>,
        navigator,
        WorkerScope {
            name,
            worker_type,
            is_secure_context,
            host: Rc::clone(&hooks) as Rc<dyn WorkerScopeHost>,
        },
    )
    .map_err(|error| error.to_string())?;
    // From here on every way out goes through `Drop for Worker`.
    let worker = Worker {
        hooks,
        state,
        realm,
        handled: Cell::new(0),
        reported: Cell::new(None),
    };
    let modules = worker.connect();
    // Not before the realm is whole: a worker stopped while its globals are
    // being installed would otherwise fail half-way through that.
    worker
        .realm
        .set_interrupt(Some(Box::new(move || stop.is_raised())));
    // HTML loads the script and what it imports statically on behalf of the
    // document that starts the worker, and only then is there a worker.
    if worker_type == WorkerType::Module {
        modules.owner.replace(Some(owner_origin));
    }
    worker.run_script(&script, worker_type, &modules)?;
    then(&worker);
    Ok(())
}

/// A worker's realm and everything that holds values of it.
pub(super) struct Worker {
    hooks: Rc<WorkerHooks>,
    state: Rc<WorldState>,
    realm: QuickJsRealm,
    /// The page's messages handled so far.
    handled: Cell<u64>,
    /// [`Self::handled`] as the page last heard it.
    reported: Cell<Option<u64>>,
}

impl Drop for Worker {
    /// Lets go of every value: one that is left keeps the whole runtime
    /// (ADR-0053 D4), on a thread that is about to end. In a `Drop` so that a
    /// worker stopped mid-task and one that panics leave the same way as one
    /// that is done.
    fn drop(&mut self) {
        self.hooks.timers.clear();
        self.state.release_js();
        for url in self.hooks.created_urls.borrow_mut().drain() {
            self.hooks.blob_urls.revoke(&url);
        }
    }
}

impl Worker {
    /// Hands the realm and the hooks what they need of each other.
    fn connect(&self) -> Rc<Modules> {
        // Set once, here; the origin comes from where every document's does.
        let _ = self.hooks.initiator.set(self.state.frame.initiator());
        let _ = self.hooks.context.set(Rc::downgrade(&self.state.frame));
        let modules = Rc::new(Modules {
            hooks: Rc::clone(&self.hooks),
            owner: RefCell::new(None),
        });
        self.realm
            .set_module_loader(Rc::clone(&modules) as Rc<dyn ModuleSource>);
        let hooks = Rc::clone(&self.hooks);
        self.realm
            .set_rejection_tracker(Some(Box::new(move |reason, is_handled| {
                hooks
                    .rejections
                    .track(&reason, is_handled, crate::epoch_ms());
            })));
        modules
    }

    fn with_cx<T>(&self, f: impl FnOnce(&BindCx<'_>) -> T) -> T {
        self.realm.with_scope(|scope| {
            f(&BindCx {
                scope,
                state: Rc::clone(&self.state),
            })
        })
    }

    /// Whether the worker's life is over: it closed itself or was stopped.
    fn has_ended(&self) -> bool {
        self.hooks.closing.get() || self.hooks.link.stop.is_raised()
    }

    /// `Err` when there turned out to be no script to run: its source does not
    /// parse, or an import does not load. HTML has the page hear of that as of
    /// a failed load, and not as of an exception.
    fn run_script(
        &self,
        script: &Script,
        worker_type: WorkerType,
        modules: &Modules,
    ) -> Result<(), String> {
        self.with_cx(|cx| {
            let thrown = match worker_type {
                WorkerType::Classic => match cx.scope.eval(&script.source, &script.url) {
                    Err(error) if error.is_unparsed_script() => return Err(error.rendered()),
                    result => result.err(),
                },
                WorkerType::Module => match cx.scope.eval_module(&script.source, &script.url) {
                    Ok(promise) => {
                        // The static imports are in. A dynamic one is loaded by
                        // a job, and none has run yet.
                        modules.owner.take();
                        microtask_checkpoint(cx);
                        // A module still waiting at its top level goes on by
                        // itself; messages are delivered meanwhile, as in a
                        // browser.
                        if cx.scope.promise_state(&promise) == Some(PromiseState::Rejected) {
                            cx.scope.promise_rejection(&promise)
                        } else {
                            None
                        }
                    }
                    // What the module itself throws rejects the promise.
                    Err(error) => return Err(error.rendered()),
                },
            };
            if let Some(error) = thrown {
                report_exception(cx, ScriptErrorKind::Uncaught, &error);
            }
            microtask_checkpoint(cx);
            Ok(())
        })
    }

    /// Runs tasks until the worker ends, parking when there are none.
    fn event_loop(&self) {
        while !self.has_ended() {
            if self.turn() {
                continue;
            }
            // Nothing left to do now. Whether anything is coming decides both
            // what the page is told and whether a rejection can still be
            // handled.
            let waiting = self.hooks.timers.has_live() || self.state.net_pending() != 0;
            for error in self.hooks.rejections.take_ripe(!waiting) {
                self.hooks.link.send(FromWorker::Report(error));
            }
            if !waiting
                && self.reported.replace(Some(self.handled.get())) != Some(self.handled.get())
            {
                self.hooks.link.send(FromWorker::Idle {
                    handled: self.handled.get(),
                });
            }
            let deadline = [
                self.hooks.timers.next_deadline(),
                self.hooks.rejections.next_ripe(),
            ]
            .into_iter()
            .flatten()
            .min();
            self.hooks.park(deadline);
        }
    }

    /// Fails in the middle of a timer's task, for the test of what follows.
    #[cfg(test)]
    pub(super) fn panic_in_a_task(&self) {
        let timer = loop {
            if let Some(timer) = self.hooks.timers.pop_due(Instant::now()) {
                break timer;
            }
            std::thread::yield_now();
        };
        self.hooks.timers.run(timer, |_| {
            self.with_cx(|_| panic!("deliberate, for a test"));
        });
    }

    /// One pass over the task sources. Whether any had work.
    fn turn(&self) -> bool {
        oxidepage_bindings::process_finalized(&self.state, self.realm.take_finalized());
        let mut progressed = false;
        // No more than had arrived when the turn began, so a page that posts
        // without end does not starve the timers.
        for _ in 0..self.hooks.queued() {
            let Some(event) = self.hooks.next_queued() else {
                break;
            };
            self.handle(event);
            progressed = true;
            if self.has_ended() {
                return true;
            }
        }
        if let Some(timer) = self.hooks.timers.pop_due(Instant::now()) {
            self.fire(timer);
            progressed = true;
            if self.has_ended() {
                return true;
            }
        }
        if self.state.performance_task_due() {
            progressed |= self.with_cx(oxidepage_bindings::deliver_performance_entries);
        }
        if self.realm.has_pending_jobs() {
            self.with_cx(microtask_checkpoint);
            progressed = true;
        }
        progressed
    }

    fn handle(&self, event: ToWorker) {
        match event {
            ToWorker::Message(message, _charge) => {
                self.handled.set(self.handled.get() + 1);
                self.with_cx(|cx| oxidepage_bindings::deliver_to_worker(cx, &message));
            }
            ToWorker::Net(event) => {
                let id = event.request_id();
                let terminal = event.is_terminal();
                self.with_cx(|cx| oxidepage_bindings::deliver_net_event(cx, event));
                if terminal {
                    self.state.frame.global.forget_net_world(id);
                }
            }
            ToWorker::Timing(entry) => self.hooks.record_timing(entry),
        }
    }

    fn fire(&self, timer: Timer) {
        self.hooks.timers.run(timer, |timer| {
            self.with_cx(|cx| {
                oxidepage_bindings::fire_timer_callback(cx, &timer.callback, &timer.args);
            });
        });
    }
}

/// The embedder of a worker's realm: everything it asks for is either here or
/// a message to the page.
struct WorkerHooks {
    link: PageLink,
    inbox: Receiver<ToWorker>,
    /// What arrived while the script was waiting for something else, in order.
    backlog: RefCell<VecDeque<ToWorker>>,
    timers: TimerQueue,
    rejections: PendingRejections,
    /// `close()` was called: the current task is the last.
    closing: Cell<bool>,
    last_request: Cell<u32>,
    /// For the modules this worker imports.
    credentials: Credentials,
    initiator: OnceCell<Initiator>,
    /// The worker's own context, for the timeline of what it loads. Weak: the
    /// context holds these hooks.
    context: OnceCell<Weak<FrameShared>>,
    frame: FrameId,
    blob_urls: Arc<BlobUrlStore>,
    /// The blob URLs this worker created and has not revoked. They end with it.
    created_urls: RefCell<HashSet<String>>,
    /// Never handed out: a worker has no storage. The trait asks for one.
    storage: PrivateStorageAreas,
}

impl WorkerHooks {
    /// Waits for something from the page, until `deadline` if there is one.
    /// `None` when time ran out or the worker was stopped.
    fn receive(&self, deadline: Option<Instant>) -> Option<ToWorker> {
        let mut select = crossbeam_channel::Select::new();
        let inbox = select.recv(&self.inbox);
        // The flag stops the interpreter, not a wait in Rust; this does.
        let gone = select.recv(&self.link.stop.gone);
        let op = match deadline {
            Some(deadline) => select.select_deadline(deadline).ok()?,
            None => select.select(),
        };
        if op.index() == inbox {
            // Disconnected together with the stop signal, so it means the same.
            op.recv(&self.inbox).ok()
        } else {
            debug_assert_eq!(op.index(), gone);
            let _ = op.recv(&self.link.stop.gone);
            None
        }
    }

    /// Sleeps until there is something to do.
    fn park(&self, deadline: Option<Instant>) {
        if let Some(event) = self.receive(deadline) {
            self.backlog.borrow_mut().push_back(event);
        }
    }

    fn queued(&self) -> usize {
        self.backlog.borrow().len() + self.inbox.len()
    }

    fn next_queued(&self) -> Option<ToWorker> {
        let waiting = self.backlog.borrow_mut().pop_front();
        waiting.or_else(|| self.inbox.try_recv().ok())
    }

    fn send_request(&self, mut request: NetRequest) -> RequestId {
        // Here and now, not when the page gets to it: this script may revoke
        // the URL on its next line.
        if request.blob.is_none() {
            request.blob = self.blob_urls.capture(&request.url);
        }
        let number = self.last_request.get().wrapping_add(1).max(1);
        self.last_request.set(number);
        let id = RequestId::from_parts(number, FIRST_GENERATION);
        self.link.send(FromWorker::Fetch {
            id,
            request: Box::new(request),
        });
        id
    }

    /// Fetches a script, blocking this thread and no other.
    fn load_script(&self, request: NetRequest) -> Result<ScriptLoad, String> {
        let id = self.send_request(request);
        let mut load = ScriptLoad::default();
        loop {
            match self.receive(None) {
                None => return Err("the worker was stopped".to_owned()),
                Some(ToWorker::Net(event)) if event.request_id() == id => {
                    let terminal = event.is_terminal();
                    load.receive(event)?;
                    if terminal {
                        return Ok(load);
                    }
                }
                // A script reads its timeline as soon as `importScripts` is
                // back, so this does not wait for a task.
                Some(ToWorker::Timing(entry)) => self.record_timing(entry),
                Some(other) => self.backlog.borrow_mut().push_back(other),
            }
        }
    }

    fn record_timing(&self, entry: ResourceTiming) {
        if let Some(context) = self.context.get().and_then(Weak::upgrade) {
            context.push_resource_timing(entry);
        }
    }

    fn initiator(&self) -> Result<&Initiator, String> {
        self.initiator
            .get()
            .ok_or_else(|| "the worker has no address yet".to_owned())
    }
}

impl WorkerScopeHost for WorkerHooks {
    fn post_message(&self, message: Arc<SerializedValue>) {
        self.link.send(FromWorker::Message(message));
    }

    fn close(&self) {
        self.closing.set(true);
    }

    fn is_stopped(&self) -> bool {
        // Not while its globals are being installed: see `run`.
        self.context.get().is_some() && self.link.stop.is_raised()
    }

    fn capture_blob(&self, url: &str) -> Option<BlobCapture> {
        self.blob_urls.capture(url)
    }

    fn import_script(
        &self,
        url: &str,
        blob: Option<BlobCapture>,
    ) -> Result<ImportedScript, String> {
        let request = NetRequest {
            blob,
            ..NetRequest::subresource(url, self.initiator()?).of_type(ResourceType::Script)
        };
        let load = self.load_script(request)?;
        let muted_errors = load.response_type == ResponseType::Opaque;
        let script = load.into_script()?;
        Ok(ImportedScript {
            url: script.url,
            source: script.source,
            muted_errors,
        })
    }
}

/// The ES module loader of a worker's realm.
struct Modules {
    hooks: Rc<WorkerHooks>,
    /// Whose origin the modules are asked for with, while it is not yet the
    /// worker's own.
    owner: RefCell<Option<Origin>>,
}

impl ModuleSource for Modules {
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, String> {
        crate::resolve_module(referrer, specifier, || {
            self.hooks
                .initiator()
                .map(|worker| worker.url.clone())
                .unwrap_or_default()
        })
    }

    fn load(&self, url: &str) -> Result<String, String> {
        let load = || {
            let worker = self.hooks.initiator()?;
            let origin = self.owner.borrow().clone();
            let initiator = Initiator {
                origin: origin.unwrap_or_else(|| worker.origin.clone()),
                ..worker.clone()
            };
            let request = NetRequest {
                credentials: self.hooks.credentials,
                ..NetRequest::module(url, &initiator)
            };
            let script = self.hooks.load_script(request)?.into_script()?;
            Ok(script.source)
        };
        load().map_err(|reason: String| {
            let reason = format!("module `{url}`: {reason}");
            // A static import that fails leaves no worker whose script could
            // see it, and the page reports it as the reason for that.
            if self.owner.borrow().is_some() {
                return reason;
            }
            self.hooks.link.send(FromWorker::Report(ScriptError::engine(
                ScriptErrorKind::Resource,
                reason,
                crate::epoch_ms(),
            )));
            crate::unloaded_module(url)
        })
    }
}

impl HostHooks for WorkerHooks {
    fn console_message(&self, message: ConsoleMessage) {
        self.link.send(FromWorker::Console(message));
    }

    fn report_error(&self, error: ScriptError) {
        self.link.send(match error.kind {
            ScriptErrorKind::Uncaught
            | ScriptErrorKind::Callback
            | ScriptErrorKind::ScriptBudget => FromWorker::Uncaught(error),
            ScriptErrorKind::UnhandledRejection | ScriptErrorKind::Resource => {
                FromWorker::Report(error)
            }
        });
    }

    fn schedule_timer(
        &self,
        world: WorldId,
        callback: JsValue,
        args: Vec<JsValue>,
        delay_ms: f64,
        repeat: bool,
    ) -> f64 {
        self.timers
            .schedule(world, callback, args, delay_ms, repeat)
    }

    fn clear_timer(&self, id: f64) {
        self.timers.cancel(id);
    }

    fn forget_world(&self, world: WorldId) {
        self.timers.forget_world(world);
    }

    fn start_fetch(&self, request: NetRequest) -> RequestId {
        self.send_request(request)
    }

    fn abort(&self, id: RequestId) {
        self.link.send(FromWorker::Abort(id));
    }

    fn register_blob_url(
        &self,
        url: &str,
        bytes: Vec<u8>,
        content_type: String,
        // The realm's own frame, which is not one of the page's.
        _creator: FrameId,
    ) -> bool {
        let registered = self
            .blob_urls
            .register(url, bytes, content_type, self.frame)
            .is_ok();
        if registered {
            self.created_urls.borrow_mut().insert(url.to_owned());
        }
        registered
    }

    fn revoke_blob_url(&self, url: &str, _awaited: bool) {
        self.blob_urls.revoke(url);
        self.created_urls.borrow_mut().remove(url);
    }

    // What follows belongs to a document. Nothing a worker's global object
    // offers leads here; the trait serves both kinds.

    fn run_dialog(&self, _request: DialogRequest) -> DialogResponse {
        DialogResponse::Dismiss
    }

    fn request_animation_frame(&self, _world: WorldId, _callback: JsValue) -> f64 {
        0.0
    }

    fn cancel_animation_frame(&self, _id: f64) {}

    fn get_cookie(&self, _document_url: &str) -> String {
        String::new()
    }

    fn set_cookie(&self, _document_url: &str, _cookie: &str) {}

    fn storage(&self, kind: StorageAreaKind, origin: &str) -> SharedStorage {
        self.storage.area(kind, origin)
    }
}
