//! Dedicated workers as script sees them (ADR-0049): the `Worker` object on
//! the page's side, the global object on the worker's.
//!
//! A worker is a realm of its own on a thread of its own, so this crate holds
//! only the two ends. What joins them — the thread, the queues, the fetching —
//! belongs to the embedder, reached through [`WorkerHost`] from the page and
//! [`WorkerScopeHost`] from the worker. Nothing but `Send` data passes either.
//!
//! The worker's realm is built over the same [`crate::FrameShared`] a document's
//! is, with an empty tree behind it: hundreds of places in this crate reach for the
//! tree, the style engine and the layout, and none of them is reachable from a
//! worker, because the IDL exposes no DOM interface there.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use oxidepage_base::{FrameId, MAIN_FRAME};
use oxidepage_dom::DomTree;
use oxidepage_js::{JsError, JsRealm, JsThrow, JsValue};
use oxidepage_net::{BlobCapture, Credentials, Initiator};
use oxidepage_style::Viewport;

use crate::clone::SerializedValue;
use crate::console::{ScriptError, ScriptErrorKind};
use crate::cx::BindCx;
use crate::events::{self, ErrorPayload, EventData, EventDetail, EventTargetKey};
use crate::state::{
    GlobalKind, HostHooks, MAIN_WORLD, NavigatorData, PageGlobal, ScreenData, WorldId, WorldState,
};

/// Identifies one worker of a page, for as long as the page lives.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct WorkerId(pub u64);

/// `WorkerOptions.type`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum WorkerType {
    #[default]
    Classic,
    Module,
}

/// Everything `new Worker(…)` settled before returning.
#[derive(Clone, Debug)]
pub struct WorkerRequest {
    /// The world whose script called the constructor, and hears the events.
    pub world: WorldId,
    /// The browsing context the worker belongs to and dies with.
    pub frame: FrameId,
    /// The script's address, already resolved.
    pub url: String,
    pub worker_type: WorkerType,
    pub name: String,
    pub credentials: Credentials,
    /// The document that asked, which decides what is same-origin.
    pub initiator: Initiator,
    /// Whether that document is a secure context, and so the worker.
    pub is_secure_context: bool,
}

/// The page's workers as the embedder runs them.
///
/// Called with JavaScript on the stack, so no method may enter a realm or wait
/// for a worker.
pub trait WorkerHost {
    /// Accepts a worker. Its script is fetched and its thread started later;
    /// every failure from here on is an `error` event at the `Worker`.
    fn start(&self, request: WorkerRequest) -> WorkerId;

    /// Queues a message for a worker, or refuses it when too much is queued
    /// already: a page cannot wait for its worker to catch up. A worker that is
    /// gone takes the message and nothing comes of it, as HTML says.
    fn post_message(
        &self,
        worker: WorkerId,
        message: Arc<SerializedValue>,
    ) -> Result<(), MessageQueueFull>;

    /// `Worker.terminate()`: the worker's script stops where it is.
    fn terminate(&self, worker: WorkerId);
}

/// [`WorkerHost::post_message`] refused: too many bytes are already waiting.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MessageQueueFull;

/// The embedder as a worker's global object needs it. Called on the worker's
/// thread, where waiting is allowed.
pub trait WorkerScopeHost {
    /// Hands a message to the page, waiting while too much is on its way.
    fn post_message(&self, message: Arc<SerializedValue>);

    /// `close()`: no further task runs in this worker. The current one does.
    fn close(&self);

    /// Whether the worker was stopped from outside, so that no more of its
    /// script may run. Asked after every call into the engine.
    fn is_stopped(&self) -> bool;

    /// What a `blob:` address names now. `importScripts` asks for all of its
    /// addresses before it runs any script, as one may revoke the next.
    fn capture_blob(&self, url: &str) -> Option<BlobCapture>;

    /// Fetches one `importScripts` script, waiting for it.
    /// `Err` says why, for the embedder only: script must not see it.
    fn import_script(&self, url: &str, blob: Option<BlobCapture>)
    -> Result<ImportedScript, String>;
}

/// A script [`WorkerScopeHost::import_script`] fetched.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ImportedScript {
    /// Its address after redirects: what its errors are reported under.
    pub url: String,
    pub source: String,
    /// Its response is opaque to this worker, so what it throws may not be
    /// shown to it (HTML's "muted errors").
    pub muted_errors: bool,
}

/// What a worker's global object is, beyond its realm.
pub struct WorkerScope {
    pub name: String,
    pub worker_type: WorkerType,
    /// Whether the document that started it is a secure context, which is what
    /// makes the worker one.
    pub is_secure_context: bool,
    pub host: Rc<dyn WorkerScopeHost>,
}

/// The state behind a `Worker` object.
pub(crate) struct WorkerData {
    pub id: WorkerId,
    /// The slab key: this object's identity as an event target.
    pub key: Cell<u64>,
    /// A `WeakRef` to the object itself, for `event.target`; set right after
    /// the object is made. The strong reference is [`WorkerEntry::object`],
    /// and only while the worker lives.
    pub object: RefCell<Option<JsValue>>,
}

impl WorkerData {
    pub fn target(&self) -> EventTargetKey {
        EventTargetKey::Host(self.key.get())
    }
}

/// A live worker's entry in the world that started it.
pub(crate) struct WorkerEntry {
    pub data: Rc<WorkerData>,
    /// Keeps the object alive while the worker is.
    #[allow(dead_code, reason = "held, never read")]
    pub object: JsValue,
}

/// Installs a dedicated worker's global object into `realm`, for the script at
/// `url`.
///
/// The address is the empty document's, which is what gives the worker its
/// origin, its base URL and its `location` the way a document gets them.
pub fn install_worker<R: JsRealm>(
    realm: &R,
    url: &str,
    hooks: Rc<dyn HostHooks>,
    navigator: NavigatorData,
    scope: WorkerScope,
) -> Result<Rc<WorldState>, JsError> {
    let mut dom = DomTree::new();
    dom.set_document_url(url.to_owned());
    let document = dom.document();
    // Never read: nothing in a worker lays out or shows anything.
    let viewport = Viewport::default();
    let frame = crate::install_frame(
        PageGlobal::new(),
        MAIN_FRAME,
        document,
        Rc::new(RefCell::new(dom)),
        hooks,
        viewport,
        navigator,
        ScreenData::from_viewport(viewport),
    );
    let state = Rc::new(WorldState::new_worker(frame, MAIN_WORLD, scope));
    crate::install_realm(realm, state, |cx| {
        crate::generated::register_interfaces(cx, GlobalKind::Worker)?;
        cx.install_value_iterator(&cx.interface_proto("FileList")?)?;
        install_scope(cx)?;
        crate::install_native_helpers(cx)?;
        crate::install_late_globals(cx)
    })
}

/// The members of a worker's global object that the IDL does not install.
fn install_scope(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let global = cx.with_global()?;
    let proto = cx.interface_proto("DedicatedWorkerGlobalScope")?;
    cx.scope
        .set_prototype(&global, Some(&proto))
        .map_err(JsThrow::from)?;
    cx.set_to_string_tag(&global, "DedicatedWorkerGlobalScope")?;

    let navigator = cx.new_worker_navigator()?;
    *cx.state.navigator_js.borrow_mut() = Some(navigator);
    let location = cx.new_worker_location()?;
    *cx.state.location_js.borrow_mut() = Some(location);
    crate::install_shared_globals(cx, &global)
}

// === The page's side ===

/// Fires `message` at the `Worker` for something its worker posted.
pub fn deliver_from_worker(cx: &BindCx<'_>, worker: WorkerId, data: &Arc<SerializedValue>) {
    if let Some(target) = event_target(cx, worker) {
        events::fire_message(cx, target, data, String::new(), None);
    }
}

/// Fires `error` at the `Worker` for an exception its worker did not handle,
/// and at the window if nothing handled it there either. True when a listener
/// did, by canceling the event; an unhandled one is the page's to report.
pub fn deliver_worker_error(cx: &BindCx<'_>, worker: WorkerId, error: &ScriptError) -> bool {
    let Some(target) = event_target(cx, worker) else {
        return false;
    };
    // The exception stayed in the worker's runtime, so there is none to show.
    [target, EventTargetKey::Window].into_iter().any(|target| {
        let event = fire_error(cx, target, error, JsValue::Null);
        // Nothing of the page's is on the stack, so what a listener left to a
        // promise runs before anyone asks whether the event was handled.
        crate::microtask_checkpoint(cx);
        event.borrow().canceled
    })
}

/// Fires the plain `error` event that says a worker could not be started: its
/// script did not load, or the page has too many already.
pub fn deliver_worker_failure(cx: &BindCx<'_>, worker: WorkerId) {
    if let Some(target) = event_target(cx, worker)
        && let Err(error) = events::fire_simple_event(cx, target, "error", false)
    {
        cx.report_engine_error(format!("worker error event: {error:?}"));
    }
}

/// Lets go of a worker that has ended: its `Worker` object may now be
/// collected, and hears nothing more.
pub fn forget_worker(state: &WorldState, worker: WorkerId) {
    let entry = state.workers.borrow_mut().remove(&worker);
    drop(entry);
}

fn event_target(cx: &BindCx<'_>, worker: WorkerId) -> Option<EventTargetKey> {
    let workers = cx.state.workers.borrow();
    workers.get(&worker).map(|entry| entry.data.target())
}

// === The worker's side ===

/// Fires `message` at the worker's global object for something the page posted.
pub fn deliver_to_worker(cx: &BindCx<'_>, data: &Arc<SerializedValue>) {
    events::fire_message(cx, EventTargetKey::Window, data, String::new(), None);
}

/// HTML's "report an exception" for a global object: an `error` event there
/// first, and only what it leaves unhandled goes on to the embedder, which for
/// a worker's takes it to the `Worker`.
///
/// A worker's every exception comes here, a page's only through `reportError()`:
/// the ones its own scripts leave uncaught go to the embedder alone (ADR-0025).
///
/// An exception thrown while one is being reported skips the event, or a
/// handler that throws would report itself forever.
pub fn report_exception(cx: &BindCx<'_>, kind: ScriptErrorKind, error: &JsError) {
    let report = ScriptError::from_js(kind, error, cx.state.epoch_now_ms());
    if !cx.state.reporting_exception.replace(true) {
        let value = match error {
            JsError::Exception {
                value: Some(value), ..
            } => value.clone(),
            _ => JsValue::Undefined,
        };
        let event = fire_error(cx, EventTargetKey::Window, &report, value);
        cx.state.reporting_exception.set(false);
        if event.borrow().canceled {
            return;
        }
    }
    cx.state.hooks.report_error(report);
}

/// Dispatches a cancelable `ErrorEvent` describing `error`. A listener that
/// handled it has canceled the event.
fn fire_error(
    cx: &BindCx<'_>,
    target: EventTargetKey,
    error: &ScriptError,
    value: JsValue,
) -> Rc<RefCell<EventData>> {
    let mut data = EventData::new("error".to_owned(), false, true, false);
    data.is_trusted = true;
    data.time_stamp = cx.now_ms();
    data.detail = EventDetail::Value {
        world: cx.state.id,
        value,
    };
    let location = error.location();
    data.error = Some(Box::new(ErrorPayload {
        message: format!("Uncaught {error}"),
        filename: location.map(|at| at.url.clone()).unwrap_or_default(),
        lineno: location.map_or(0, |at| at.line),
        colno: location.map_or(0, |at| at.column),
    }));
    let data = cx.new_event_data("ErrorEvent", data);
    cx.own_event_value(&data);
    // At the window too it is this world's alone: the worker is.
    if let Err(thrown) = events::dispatch_event_in_this_world(cx, target, &data, None) {
        cx.report_engine_error(format!("error event: {thrown:?}"));
    }
    data
}
