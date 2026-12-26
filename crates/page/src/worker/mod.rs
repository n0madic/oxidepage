//! A page's dedicated workers (ADR-0049): the table of them, and the task
//! source their events are.
//!
//! The table answers the `Worker` constructor and `postMessage` with script on
//! the stack, so it only ever takes notes. Everything that enters a realm,
//! starts a request or starts a thread happens in [`Page::drain_workers`], a
//! task source of the page's loop.

mod link;
#[cfg(test)]
mod tests;
mod thread;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use oxidepage_base::{FrameId, RequestId};
use oxidepage_bindings::{
    ConsoleLevel, HostHooks, MessageQueueFull, NavigatorData, ScriptError, SerializedValue,
    WorkerHost, WorkerId, WorkerRequest, WorkerType, WorldId, is_classic_script_type,
};
use oxidepage_js::RealmOptions;
use oxidepage_net::{
    Credentials, NetEvent, NetRequest, NetService, RequestMode, ResourceTiming, ResourceType,
    ResponseType,
};

use self::link::{Envelope, Flow, FromWorker, PageLink, Stop, StopSignal, ToWorker};
use self::thread::{Launch, Thread};
use crate::{Page, header_content_type, wire_head};

/// Most workers a page may have at once.
const MAX_WORKERS: usize = 32;

/// Most bytes on their way from a page's workers to the page. A worker that
/// would exceed it waits.
const MAX_BYTES_TO_PAGE: usize = 64 * 1024 * 1024;

/// Most bytes on their way from a page to its workers. The page cannot wait,
/// so what would exceed it is refused.
const MAX_BYTES_TO_WORKERS: usize = 256 * 1024 * 1024;

/// A worker's heap when the embedder set no limit for the page's realms.
const DEFAULT_WORKER_MEMORY: usize = 256 * 1024 * 1024;

/// How long a closing page waits for its workers' threads, all together.
const CLOSE_JOIN_BUDGET: Duration = Duration::from_secs(1);

/// A script ready to run.
struct Script {
    /// Its address after redirects.
    url: String,
    source: String,
}

/// A script's response as it comes in.
#[derive(Default)]
struct ScriptLoad {
    url: String,
    status: u16,
    content_type: Option<String>,
    response_type: ResponseType,
    body: Vec<u8>,
}

impl ScriptLoad {
    /// Takes in one event of the request. `Err` when it failed.
    fn receive(&mut self, event: NetEvent) -> Result<(), String> {
        match event {
            NetEvent::Headers {
                status,
                headers,
                internal,
                final_url,
                response_type,
                ..
            } => {
                let (status, headers) = wire_head(status, &headers, internal.as_deref());
                self.status = status;
                self.content_type = header_content_type(headers);
                self.url = final_url;
                self.response_type = response_type;
            }
            NetEvent::Chunk { data, .. } => self.body.extend_from_slice(&data),
            NetEvent::Error { error, .. } => return Err(error.to_string()),
            // The service consumes `AuthRequired` itself.
            NetEvent::Done { .. } | NetEvent::Redirected { .. } | NetEvent::AuthRequired { .. } => {
            }
        }
        Ok(())
    }

    /// The classic script a worker is started with. HTML checks its type only
    /// over HTTP: elsewhere there is no server to have named it.
    fn into_worker_script(self) -> Result<Script, String> {
        let over_http = self.url.starts_with("http:") || self.url.starts_with("https:");
        self.checked(over_http)
    }

    /// Any other script: a module, or what `importScripts` asks for. Its type
    /// has to be right wherever it comes from.
    fn into_script(self) -> Result<Script, String> {
        self.checked(true)
    }

    fn checked(self, check_type: bool) -> Result<Script, String> {
        if !(200..300).contains(&self.status) {
            return Err(format!("HTTP {}", self.status));
        }
        if check_type && !is_javascript(self.content_type.as_deref()) {
            return Err(format!(
                "not a JavaScript type: {}",
                self.content_type.as_deref().unwrap_or("none given")
            ));
        }
        Ok(Script {
            url: self.url,
            source: decode_utf8(&self.body),
        })
    }
}

fn is_javascript(content_type: Option<&str>) -> bool {
    let essence = content_type
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    !essence.is_empty() && is_classic_script_type(Some(&essence))
}

/// Encoding's "UTF-8 decode". A worker's scripts are always UTF-8, whatever
/// their server says.
fn decode_utf8(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// Why a worker never ran.
enum Failure {
    Script(String),
    TooMany,
}

/// How far a worker has come.
enum Stage {
    /// Its script is to be asked for at the next task boundary.
    Accepted,
    /// Its script is on the way.
    Loading(ScriptLoad),
    /// Its thread is to be started at the next task boundary.
    Ready(Script),
    Failed(Failure),
    Running(Thread),
}

struct Entry {
    request: WorkerRequest,
    stage: Stage,
    /// Ends the thread when the entry goes, however it goes.
    _stop: Stop,
    signal: StopSignal,
    /// What the worker is told. Messages posted before there is a thread wait
    /// in it, in order.
    inbox: Sender<ToWorker>,
    inbox_rx: Receiver<ToWorker>,
    /// Messages posted to the worker.
    sent: u64,
    /// How many of those it had handled when it last ran out of things to do.
    idle_at: Option<u64>,
}

impl Entry {
    fn is_idle(&self) -> bool {
        matches!(self.stage, Stage::Running(_)) && self.idle_at == Some(self.sent)
    }
}

/// Whose request a [`RequestId`] of the page's is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asker {
    /// The page's own, for the worker's script.
    Script(WorkerId),
    /// The worker's, with its own number for it.
    Worker(WorkerId, RequestId),
}

impl Asker {
    fn worker(self) -> WorkerId {
        match self {
            Asker::Script(worker) | Asker::Worker(worker, _) => worker,
        }
    }
}

/// Every dedicated worker of a page.
pub(crate) struct WorkerTable {
    /// In the order they were created, which is the order they start in.
    entries: RefCell<BTreeMap<WorkerId, Entry>>,
    /// Threads of workers that have been stopped and have not yet said they are
    /// through.
    ending: RefCell<HashMap<WorkerId, Thread>>,
    /// Requests in flight for workers, by the page's number.
    requests: RefCell<HashMap<RequestId, Asker>>,
    /// Events taken off the channel and not yet dealt with.
    queue: RefCell<VecDeque<Envelope>>,
    /// The page's own sender: with it the channel never disconnects, and a
    /// disconnected receiver is permanently ready in the loop's `Select`.
    events_tx: Sender<Envelope>,
    events_rx: Receiver<Envelope>,
    to_page: Arc<Flow>,
    to_workers: Arc<Flow>,
    last_id: Cell<u64>,
    /// Installed after the bindings are, like the page's own (`LoopHooks`).
    net: RefCell<Option<Rc<NetService>>>,
}

impl Default for WorkerTable {
    fn default() -> Self {
        let (events_tx, events_rx) = crossbeam_channel::unbounded();
        Self {
            entries: RefCell::new(BTreeMap::new()),
            ending: RefCell::new(HashMap::new()),
            requests: RefCell::new(HashMap::new()),
            queue: RefCell::new(VecDeque::new()),
            events_tx,
            events_rx,
            to_page: Flow::new(MAX_BYTES_TO_PAGE),
            to_workers: Flow::new(MAX_BYTES_TO_WORKERS),
            last_id: Cell::new(0),
            net: RefCell::new(None),
        }
    }
}

impl WorkerHost for WorkerTable {
    fn start(&self, request: WorkerRequest) -> WorkerId {
        let id = WorkerId(self.last_id.get() + 1);
        self.last_id.set(id.0);
        let stage = if self.entries.borrow().len() >= MAX_WORKERS {
            Stage::Failed(Failure::TooMany)
        } else {
            self.first_stage(&request)
        };
        let (stop, signal) = link::stop_signal(&self.to_page);
        let (inbox, inbox_rx) = crossbeam_channel::unbounded();
        self.entries.borrow_mut().insert(
            id,
            Entry {
                request,
                stage,
                _stop: stop,
                signal,
                inbox,
                inbox_rx,
                sent: 0,
                idle_at: None,
            },
        );
        id
    }

    fn post_message(
        &self,
        worker: WorkerId,
        message: Arc<SerializedValue>,
    ) -> Result<(), MessageQueueFull> {
        let mut entries = self.entries.borrow_mut();
        let Some(entry) = entries.get_mut(&worker) else {
            return Ok(());
        };
        let charge = self
            .to_workers
            .try_charge(message.byte_len())
            .ok_or(MessageQueueFull)?;
        entry.sent += 1;
        entry.tell(ToWorker::Message(message, charge));
        Ok(())
    }

    fn terminate(&self, worker: WorkerId) {
        self.stop(worker);
    }
}

impl Entry {
    fn tell(&self, event: ToWorker) {
        // The entry holds a receiver itself, so this cannot fail; an ended
        // worker's queue goes with its entry.
        let _ = self.inbox.send(event);
    }
}

impl WorkerTable {
    pub(crate) fn set_net(&self, net: Rc<NetService>) {
        *self.net.borrow_mut() = Some(net);
    }

    fn net(&self) -> Option<Rc<NetService>> {
        self.net.borrow().clone()
    }

    /// What the page's loop wakes for.
    pub(crate) fn events(&self) -> Receiver<Envelope> {
        self.events_rx.clone()
    }

    /// Takes in an event the loop woke up for. It is dealt with at its place
    /// among the task sources.
    pub(crate) fn accept(&self, event: Envelope) {
        self.queue.borrow_mut().push_back(event);
    }

    /// Settles what can be settled about a worker's script while the
    /// constructor is still on the stack.
    ///
    /// A `blob:` URL is read here and now: revoking it on the next line is the
    /// usual way to use one.
    fn first_stage(&self, request: &WorkerRequest) -> Stage {
        let failed = |reason: &str| Stage::Failed(Failure::Script(reason.to_owned()));
        let Ok(url) = url::Url::parse(&request.url) else {
            return failed("not a valid URL");
        };
        match url.scheme() {
            // Same-origin mode decides about these, on every redirect too.
            "http" | "https" => Stage::Accepted,
            // Always allowed: its origin is one of its own.
            "data" => Stage::Accepted,
            "blob" => {
                let Some(store) = self.net().map(|net| net.blob_urls()) else {
                    return failed("the page has no network service");
                };
                let Some((bytes, content_type)) = store.resolve(&url) else {
                    return failed("the blob: URL is not registered");
                };
                // An opaque origin equals nothing, itself serialized included,
                // so for a document that has one the question is who made it.
                if request.initiator.origin != url.origin()
                    && store.creator(&url) != Some(request.frame)
                {
                    return failed("the blob: URL belongs to another origin");
                }
                let load = ScriptLoad {
                    url: request.url.clone(),
                    status: 200,
                    content_type: Some(content_type),
                    response_type: ResponseType::Basic,
                    body: bytes.to_vec(),
                };
                finish_load(load, request.worker_type)
            }
            scheme => failed(&format!("a {scheme}: script is of another origin")),
        }
    }

    /// Ends a worker: its thread is told to stop, its requests are given up and
    /// nothing more it sends is heard.
    fn stop(&self, worker: WorkerId) {
        // Dropping the entry is what raises the stop signal.
        let Some(entry) = self.entries.borrow_mut().remove(&worker) else {
            return;
        };
        if let Stage::Running(thread) = entry.stage {
            self.ending.borrow_mut().insert(worker, thread);
        }
        let given_up: Vec<RequestId> = {
            let mut requests = self.requests.borrow_mut();
            requests
                .extract_if(|_, asker| asker.worker() == worker)
                .map(|(id, _)| id)
                .collect()
        };
        if let Some(net) = self.net() {
            for id in given_up {
                net.abort(id);
            }
        }
    }

    /// Ends the workers of one browsing context, whose document is going away.
    pub(crate) fn stop_frame(&self, frame: FrameId) {
        self.stop_where(|request| request.frame == frame);
    }

    /// Ends every worker of the page.
    pub(crate) fn stop_all(&self) {
        self.stop_where(|_| true);
    }

    fn stop_where(&self, doomed: impl Fn(&WorkerRequest) -> bool) {
        let ids: Vec<WorkerId> = self
            .entries
            .borrow()
            .iter()
            .filter(|(_, entry)| doomed(&entry.request))
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            self.stop(id);
        }
    }

    /// Ends every worker and waits for their threads, for a page that is going
    /// away. A thread deep in a native operation nothing can interrupt is left
    /// to finish alone; it shares nothing with the page.
    pub(crate) fn shut_down(&self) {
        self.stop_all();
        let deadline = Instant::now() + CLOSE_JOIN_BUDGET;
        for (_, thread) in self.ending.borrow_mut().drain() {
            thread.join_until(deadline);
        }
    }

    /// Whether no worker has anything left to do that the page would hear of.
    pub(crate) fn is_idle(&self) -> bool {
        let entries = self.entries.borrow();
        if entries.is_empty() {
            return true;
        }
        entries.values().all(Entry::is_idle)
            // Reports travel in the same queue as messages, so a worker whose
            // report has been read has nothing in either; another may.
            && self.queue.borrow().is_empty()
            && self.events_rx.is_empty()
    }

    /// Whether the table has nothing to do and nothing to wait for: the state
    /// of a page without workers, checked on every turn of its loop.
    fn is_unused(&self) -> bool {
        self.entries.borrow().is_empty() && self.ending.borrow().is_empty()
    }

    /// Hands a net event to the worker it is for, or back.
    pub(crate) fn route_net_event(&self, event: NetEvent) -> Option<NetEvent> {
        let id = event.request_id();
        let Some(asker) = self.requests.borrow().get(&id).copied() else {
            return Some(event);
        };
        if event.is_terminal() {
            self.requests.borrow_mut().remove(&id);
            if let Some(net) = self.net() {
                net.finish(id);
            }
        }
        let mut entries = self.entries.borrow_mut();
        if let Some(entry) = entries.get_mut(&asker.worker()) {
            match asker {
                Asker::Worker(_, own) => entry.tell(ToWorker::Net(event.renumbered(own))),
                Asker::Script(_) => entry.receive_script(event),
            }
        }
        None
    }

    /// Hands a Resource Timing entry to the worker whose request it describes,
    /// or back: a worker's requests are in its own timeline and not the page's.
    pub(crate) fn route_timing(
        &self,
        id: RequestId,
        timing: ResourceTiming,
    ) -> Option<ResourceTiming> {
        let Some(Asker::Worker(worker, _)) = self.requests.borrow().get(&id).copied() else {
            return Some(timing);
        };
        if let Some(entry) = self.entries.borrow().get(&worker) {
            entry.tell(ToWorker::Timing(timing));
        }
        None
    }

    /// Asks for the scripts of the workers accepted since the last turn.
    fn request_scripts(&self) -> bool {
        let Some(net) = self.net() else {
            return false;
        };
        let accepted: Vec<(WorkerId, NetRequest)> = self
            .entries
            .borrow_mut()
            .iter_mut()
            .filter(|(_, entry)| matches!(entry.stage, Stage::Accepted))
            .map(|(&id, entry)| {
                entry.stage = Stage::Loading(ScriptLoad::default());
                (id, script_request(&entry.request))
            })
            .collect();
        for (id, request) in &accepted {
            let request_id = net.start_resource(request.clone());
            self.requests
                .borrow_mut()
                .insert(request_id, Asker::Script(*id));
        }
        !accepted.is_empty()
    }

    /// Starts the threads of the workers whose script has arrived.
    ///
    /// The place of a stopped worker is free once its thread is through, so a
    /// page that replaces its workers in a loop is held back rather than
    /// refused, and cannot pile up threads.
    ///
    /// Returns how many threads started and whether anything changed at all.
    fn start_threads(&self, options: RealmOptions, navigator: &NavigatorData) -> (u64, bool) {
        let mut started = 0;
        let mut progressed = false;
        let mut entries = self.entries.borrow_mut();
        let running = |entry: &Entry| matches!(entry.stage, Stage::Running(_));
        let mut threads =
            self.ending.borrow().len() + entries.values().filter(|entry| running(entry)).count();
        for (&id, entry) in entries.iter_mut() {
            if threads >= MAX_WORKERS {
                break;
            }
            if !matches!(entry.stage, Stage::Ready(_)) {
                continue;
            }
            let no_thread = Stage::Failed(Failure::Script("no thread to run in".to_owned()));
            let Stage::Ready(script) = std::mem::replace(&mut entry.stage, no_thread) else {
                continue;
            };
            let Some(net) = self.net() else {
                continue;
            };
            let launched = thread::spawn(Launch {
                link: PageLink {
                    worker: id,
                    events: self.events_tx.clone(),
                    flow: Arc::clone(&self.to_page),
                    stop: entry.signal.clone(),
                },
                inbox: entry.inbox_rx.clone(),
                script,
                worker_type: entry.request.worker_type,
                name: entry.request.name.clone(),
                credentials: script_credentials(&entry.request),
                owner_origin: entry.request.initiator.origin.clone(),
                is_secure_context: entry.request.is_secure_context,
                frame: entry.request.frame,
                navigator: navigator.clone(),
                options,
                blob_urls: net.blob_urls(),
            });
            match launched {
                Ok(thread) => {
                    entry.stage = Stage::Running(thread);
                    threads += 1;
                    started += 1;
                }
                Err(error) => {
                    let reason = format!("no thread to run in: {error}");
                    entry.stage = Stage::Failed(Failure::Script(reason));
                }
            }
            progressed = true;
        }
        (started, progressed)
    }

    /// The next worker, up to `newest`, that will never run and whose page may
    /// hear of it.
    fn take_failure(
        &self,
        newest: WorkerId,
        may_enter: impl Fn(FrameId) -> bool,
    ) -> Option<(WorkerId, WorkerRequest, Failure)> {
        let id = self
            .entries
            .borrow()
            .range(..=newest)
            .find(|(_, entry)| {
                matches!(entry.stage, Stage::Failed(_)) && may_enter(entry.request.frame)
            })
            .map(|(&id, _)| id)?;
        let entry = self.entries.borrow_mut().remove(&id)?;
        match entry.stage {
            Stage::Failed(failure) => Some((id, entry.request, failure)),
            _ => None,
        }
    }

    /// Moves what the workers sent since the last turn into the queue, and says
    /// how much is there: the most one turn may deal with.
    fn absorb(&self) -> usize {
        let mut queue = self.queue.borrow_mut();
        for _ in 0..self.events_rx.len() {
            let Ok(event) = self.events_rx.try_recv() else {
                break;
            };
            queue.push_back(event);
        }
        queue.len()
    }

    /// The next event that may be dealt with now, and the worker's owner.
    ///
    /// What enters the page's script waits while `may_enter` refuses the owning
    /// document, and so does what follows from it: a worker's end must not
    /// overtake its last message. One at a time rather than in a batch, because
    /// a handler can end any worker.
    fn next_event(&self, may_enter: impl Fn(FrameId) -> bool) -> Option<Envelope> {
        let entries = self.entries.borrow();
        let mut queue = self.queue.borrow_mut();
        let at = queue.iter().position(|envelope| {
            let waits = match envelope.event {
                FromWorker::Message(_)
                | FromWorker::Uncaught(_)
                | FromWorker::Failed(_)
                | FromWorker::Idle { .. }
                | FromWorker::Exited => true,
                FromWorker::Console(_)
                | FromWorker::Report(_)
                | FromWorker::Fetch { .. }
                | FromWorker::Abort(_) => false,
            };
            // An ended worker's events are taken to be thrown away.
            let owner = entries.get(&envelope.worker);
            !waits || owner.is_none_or(|entry| may_enter(entry.request.frame))
        })?;
        queue.remove(at)
    }

    /// The world and frame of a worker that has not ended.
    fn owner(&self, worker: WorkerId) -> Option<(WorldId, FrameId)> {
        let entries = self.entries.borrow();
        entries
            .get(&worker)
            .map(|entry| (entry.request.world, entry.request.frame))
    }

    fn start_request(&self, worker: WorkerId, own: RequestId, mut request: NetRequest) {
        let (Some((_, frame)), Some(net)) = (self.owner(worker), self.net()) else {
            return;
        };
        // The page knows whose worker this is; it does not ask the worker.
        request.frame = Some(frame);
        let id = net.start_resource(request);
        self.requests
            .borrow_mut()
            .insert(id, Asker::Worker(worker, own));
    }

    fn abort_request(&self, worker: WorkerId, own: RequestId) {
        let found = self
            .requests
            .borrow()
            .iter()
            .find(|(_, asker)| **asker == Asker::Worker(worker, own))
            .map(|(&id, _)| id);
        if let Some(id) = found {
            self.requests.borrow_mut().remove(&id);
            if let Some(net) = self.net() {
                net.abort(id);
            }
        }
    }

    fn note_idle(&self, worker: WorkerId, handled: u64) {
        if let Some(entry) = self.entries.borrow_mut().get_mut(&worker) {
            entry.idle_at = Some(handled);
        }
    }

    /// Collects a thread that has said its last word.
    fn collect(&self, worker: WorkerId) {
        self.stop(worker);
        let thread = self.ending.borrow_mut().remove(&worker);
        if let Some(thread) = thread {
            thread.join();
        }
    }
}

impl Entry {
    /// Takes in progress of the request for this worker's own script.
    fn receive_script(&mut self, event: NetEvent) {
        let Stage::Loading(load) = &mut self.stage else {
            return;
        };
        let terminal = event.is_terminal();
        match load.receive(event) {
            Err(reason) => self.stage = Stage::Failed(Failure::Script(reason)),
            Ok(()) if terminal => {
                self.stage = finish_load(std::mem::take(load), self.request.worker_type);
            }
            Ok(()) => {}
        }
    }
}

fn finish_load(load: ScriptLoad, worker_type: WorkerType) -> Stage {
    let script = match worker_type {
        WorkerType::Classic => load.into_worker_script(),
        WorkerType::Module => load.into_script(),
    };
    match script {
        Ok(script) => Stage::Ready(script),
        Err(reason) => Stage::Failed(Failure::Script(reason)),
    }
}

/// The credentials a worker's own script is asked for with, and the modules it
/// imports. The option is for module workers; a classic one takes no notice.
fn script_credentials(worker: &WorkerRequest) -> Credentials {
    match worker.worker_type {
        WorkerType::Classic => Credentials::SameOrigin,
        WorkerType::Module => worker.credentials,
    }
}

fn script_request(worker: &WorkerRequest) -> NetRequest {
    NetRequest {
        mode: RequestMode::SameOrigin,
        credentials: script_credentials(worker),
        ..NetRequest::subresource(&*worker.url, &worker.initiator)
            .of_type(ResourceType::Script)
            .in_frame(worker.frame)
    }
}

impl Page {
    /// Task source: what the workers sent, and the workers that can start now.
    pub(crate) fn drain_workers(&self) -> bool {
        let table = &self.hooks.workers;
        if table.is_unused() {
            return false;
        }
        // The page's document must have parsed before its script hears from a
        // worker, for the reason `deliver_messages` gives.
        let may_enter =
            |frame: FrameId| frame != oxidepage_base::MAIN_FRAME || !self.shared.parsing();
        // A handler may answer a failure with another worker that fails. Those
        // are for the next turn, or this one would never end.
        let newest = WorkerId(table.last_id.get());
        let mut progressed = table.request_scripts();
        for _ in 0..table.absorb() {
            let Some(envelope) = table.next_event(may_enter) else {
                break;
            };
            self.handle_worker_event(envelope);
            progressed = true;
        }
        while let Some((worker, request, failure)) = table.take_failure(newest, may_enter) {
            self.fail_worker(worker, &request, failure);
            progressed = true;
        }
        let (started, changed) =
            table.start_threads(self.worker_realm_options(), self.shared.navigator());
        let mut stats = self.stats.get();
        stats.worker_threads += started;
        self.stats.set(stats);
        progressed | changed
    }

    fn worker_realm_options(&self) -> RealmOptions {
        RealmOptions {
            memory_limit: self
                .realm_options
                .memory_limit
                .or(Some(DEFAULT_WORKER_MEMORY)),
            ..self.realm_options
        }
    }

    fn handle_worker_event(&self, envelope: Envelope) {
        let table = &self.hooks.workers;
        let worker = envelope.worker;
        // The one event an ended worker's thread is still waited on for.
        if matches!(envelope.event, FromWorker::Exited) {
            let owner = table.owner(worker);
            table.collect(worker);
            if let Some((world, _)) = owner {
                self.forget_worker(world, worker);
            }
            return;
        }
        let Some((world, _)) = table.owner(worker) else {
            return;
        };
        match &envelope.event {
            FromWorker::Message(message) => {
                self.with_cx_in(world, |cx| {
                    oxidepage_bindings::deliver_from_worker(cx, worker, message);
                });
            }
            FromWorker::Uncaught(error) => self.report_worker_error(world, worker, error),
            FromWorker::Console(line) => self.hooks.console_message(line.clone()),
            FromWorker::Report(error) => self.hooks.report_error(error.clone()),
            FromWorker::Failed(reason) => {
                let request = {
                    let entries = table.entries.borrow();
                    entries.get(&worker).map(|entry| entry.request.clone())
                };
                table.stop(worker);
                if let Some(request) = request {
                    self.fail_worker(worker, &request, Failure::Script(reason.clone()));
                }
            }
            FromWorker::Fetch { id, request } => {
                table.start_request(worker, *id, (**request).clone());
            }
            FromWorker::Abort(id) => table.abort_request(worker, *id),
            FromWorker::Idle { handled } => table.note_idle(worker, *handled),
            FromWorker::Exited => {}
        }
    }

    fn report_worker_error(&self, world: WorldId, worker: WorkerId, error: &ScriptError) {
        let handled = self
            .with_cx_in(world, |cx| {
                oxidepage_bindings::deliver_worker_error(cx, worker, error)
            })
            .unwrap_or(false);
        if !handled {
            self.hooks.report_error(error.clone());
        }
    }

    /// Tells the page that a worker will never run.
    fn fail_worker(&self, worker: WorkerId, request: &WorkerRequest, failure: Failure) {
        match failure {
            Failure::Script(reason) => self
                .hooks
                .report_resource_error(format!("worker `{}`: {reason}", request.url)),
            Failure::TooMany => self.hooks.engine_console(
                ConsoleLevel::Warn,
                format!(
                    "worker `{}`: the page already has {MAX_WORKERS} workers",
                    request.url
                ),
            ),
        }
        self.with_cx_in(request.world, |cx| {
            oxidepage_bindings::deliver_worker_failure(cx, worker);
        });
        self.forget_worker(request.world, worker);
    }

    fn forget_worker(&self, world: WorldId, worker: WorkerId) {
        if let Some(state) = self.worlds.get(world).and_then(|world| world.state()) {
            oxidepage_bindings::forget_worker(&state, worker);
        }
    }
}
