//! The page: event loop v2 and document lifecycle (design doc §5.4, §6).
//!
//! One [`Page`] owns one realm, one document, one single-threaded scheduler,
//! and one [`NetService`] (a tokio runtime living on the page thread). The
//! loop implements the HTML event-loop skeleton: a timer min-heap, microtask
//! checkpoints after every task and callback into JS, GC-finalization
//! processing between tasks, and — new in Phase 3 — a networking task source.
//!
//! [`Page::wait_for_work`] unifies "a net event OR an embedder command OR the
//! next timer deadline OR the settle budget" into one blocking wait
//! ([`Page::settle`]), so timers, network and a driver's commands all progress
//! with no busy-wait (ADR-0004, ADR-0027 D4).
//!
//! A page an embedder drives directly (the CLI, this crate's tests) has no
//! command port and behaves exactly as it did before one existed; a driver that
//! wants many pages puts each on its own thread and hands it
//! [`Page::run_command_loop`] (ADR-0027).
//!
//! Document loading is a streaming parse with script execution at
//! `</script>` suspension points. Classic inline scripts run immediately;
//! parser-blocking external scripts fetch synchronously and block the parse;
//! `defer` and module scripts run in order after parsing, before
//! `DOMContentLoaded`; `async` scripts run on arrival. `document.write`
//! remains unsupported (design §12).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
// Geometry is part of this crate's own public surface (`layout_rect`,
// `content_quads`, `ScreenshotOptions::clip`), so an embedder needs no
// `oxidepage_base` dependency of its own.
pub use oxidepage_base::{FrameId, MAIN_FRAME, NodeId, Point, Rect, RequestId, Size};
// Re-exported for the same reason, one layer further up: `oxidepage-engine`
// wraps its page thread in a landing pad and has to say what it caught, and a
// crate edge straight to `base` for one helper is a worse trade than this line.
pub use oxidepage_base::panic_message;
/// The remote object model (ADR-0030): CDP's `Runtime` vocabulary as plain,
/// `Send` Rust data. The live values stay in `WorldState`.
pub use oxidepage_bindings::remote::{
    EvaluationResult, ExceptionDetails, MAX_REMOTE_OBJECTS, PropertyDescriptor, RemoteObject,
    RemoteSubtype, RemoteType,
};
use oxidepage_bindings::{
    BindCx, DocumentOrigin, EventTargetKey, HostHooks, MAIN_WORLD, NavigationBody,
    PendingNavigation, PreparedScript, PreparedSource, RealmGroup, Sandbox, ScriptKind,
    TimingMilestone, WorldEnter, WorldId, WorldState,
};
use oxidepage_dom::{DomTree, ParseOptions, ParseSignal, Parser, StyleUpdate};
use oxidepage_js::{
    JsEngine, JsError, JsRealm, JsValue, QuickJsEngine, QuickJsRealm, RealmOptions,
};
use oxidepage_layout::LayoutEngine;
use oxidepage_net::{
    Credentials, FetchOutcome, NetEvent, NetRequest, NetService, RequestMode, ResponseType,
    decode_charset,
};
use oxidepage_style::{BlockingImportLoader, CssFetcher, StyleEngine};
pub use remote::{
    AwaitToken, CallArgument, EvaluateOptions, EvaluateOutcome, MAX_PROPERTIES, RemoteError,
};
use style::selector_parser::PseudoElement;
use style::stylesheets::Origin;

mod animations;
mod autofocus;
mod command;
mod domnode;
mod frame;
mod modules;
pub mod node_handle;
pub mod remote;
mod render;
mod script_load;
mod timers;
#[cfg(test)]
mod window_tests;
mod worker;
mod worlds;

pub use command::{LoopStats, PageJob};
use modules::{ImportScanner, ModuleGraph, ModuleLoader, ScanFor, turn_of_parsed};
use script_load::ScriptLoad;
use timers::{Timer, TimerQueue};
use worker::WorkerTable;

/// A browsing context appearing or going away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameEvent {
    pub kind: FrameEventKind,
    pub frame: oxidepage_base::FrameId,
    /// The embedding context. Always `Some` — the top-level frame is neither
    /// attached nor detached while the page lives.
    pub parent: Option<oxidepage_base::FrameId>,
    /// The URL the context is showing at the moment of the event.
    pub url: String,
    /// Every execution world the frame holds at the moment of the event: its
    /// default one first, then any the driver asked for by name.
    ///
    /// A frame's realms are **rebuilt at each of its navigations** — `document`
    /// is a non-configurable data property and cannot be re-pointed — so these
    /// move with the document, and a driver that cached the old ids must be
    /// told. On a detach these are the contexts that are *going away* — read
    /// before the teardown, since afterwards nothing names them.
    ///
    /// The isolated worlds belong here rather than in the page-wide list a
    /// commit reports: a driver registers `addScriptToEvaluateOnNewDocument`
    /// with a `worldName` once and expects that world to appear in *every*
    /// frame, and it addresses each one by the frame it is in.
    pub contexts: Vec<WorldInfo>,
    /// `Runtime.ExecutionContextId`s this event **retires**.
    ///
    /// A frame's realms are torn down and rebuilt at each of its navigations,
    /// so a `Navigated` event kills contexts as surely as a `Detached` one
    /// does — and a driver keeps addressing an id nobody told it about.
    /// Captured before the rebuild, since afterwards nothing names them.
    pub retired: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameEventKind {
    /// The context was created — HTML does this when the `<iframe>` is
    /// inserted, before any `src` is fetched, so its document is `about:blank`.
    Attached,
    /// The context committed a document, and with it a fresh realm.
    Navigated,
    Detached,
}

/// One browsing context, as an embedder or the protocol layer sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub id: oxidepage_base::FrameId,
    /// The embedding context, or `None` for the top-level one.
    pub parent: Option<oxidepage_base::FrameId>,
    /// The URL of the document this context is showing.
    pub url: String,
    /// The `<iframe>` element embedding it, in its parent's document.
    pub owner: Option<NodeId>,
    /// The `Runtime.ExecutionContextId` of its default world.
    pub context_id: Option<u64>,
}
pub use domnode::{KeyEvent, LayoutMetrics, MAX_DESCRIPTION_DEPTH, NodeDescription, NodeRef};

pub use render::{ImageFormat, ScreenshotOptions};

// The observable page-event vocabulary is built in `bindings` (the call sites
// are the only places with a JS scope) but is an embedder-facing part of
// *this* crate's API, so it is re-exported wholesale: one import path, no
// `oxidepage_bindings` dependency in an embedder's Cargo.toml (ADR-0025 D9).
pub use oxidepage_bindings::{
    BindingCall, ConsoleLevel, ConsoleMessage, DialogEvent, DialogHandler, DialogKind,
    DialogRequest, DialogResponse, KeyEventKind, KeyInput, MAX_STORAGE_ORIGINS, Modifiers,
    MouseEventKind, MouseInput, OpenWindowRequest, OpenedWindow, PREVIEW_MAX_DEPTH,
    PREVIEW_MAX_ENTRIES, PREVIEW_MAX_NODES, PREVIEW_MAX_STRING, PrivateStorageAreas,
    STORAGE_QUOTA_BYTES, ScriptError, ScriptErrorKind, SharedStorage, StorageArea, StorageAreaKind,
    StorageNotification, StorageSubscriber, ValuePreview, WheelInput, WindowOp,
    evict_unreferenced_areas, key_for_code, render_preview, render_preview_top,
};
pub use oxidepage_export_pdf::{MAX_PDF_PAGES, Margins, PaperSize, PdfOptions};
pub use oxidepage_js::{StackFrame, parse_stack};
pub use oxidepage_layout::{BoxQuads, disable_system_fonts};
pub use oxidepage_net::{
    AuthChallenge, AuthResponse, AuthSource, CachePartition, CookieJar, CookieSource, CookieView,
    DEFAULT_INTERCEPT_TIMEOUT, FulfilledResponse, Initiator, InterceptCommand, InterceptControl,
    NetPool, NetworkEvent, Redirect, RequestOverrides, RequestPattern, ResourcePolicy,
    ResourceType, SharedNetConfig,
};
pub use oxidepage_paint::{DisplayList, PaintOptions};
pub use oxidepage_raster_skia::{RasterImage, RasterOptions};
pub use oxidepage_style::Viewport;

/// How long a loaded document goes without a request before the network counts
/// as idle. Chrome's `networkIdle` uses the same half second.
const NETWORK_IDLE_AFTER: Duration = Duration::from_millis(500);

/// How many windows may end before the loop stops to collect them, while it has
/// other work. When it has none, one is enough.
const MAX_GONE_WINDOWS: usize = 16;

/// Wall-clock cap on waiting for subresources (async scripts, etc.) before
/// firing `load` regardless.
const SUBRESOURCE_BUDGET: Duration = Duration::from_secs(30);

/// How far the loop goes on once what its caller waits for is there: for this
/// many turns, and for this long if they are over sooner. Counted in turns, so
/// that a slow machine gets as much done as a fast one.
const EXTRA_TURNS: u32 = 16;
const EXTRA_TIME: Duration = Duration::from_millis(100);

/// How long what a command's script did at once may go on doing things at once:
/// an inserted script that inserts the next one. The loop does the rest.
const COMMAND_TAIL_BUDGET: Duration = Duration::from_secs(1);

/// How many ` (n)` suffixes a download filename may try before giving up.
///
/// An existing file is never overwritten — a page must not be able to replace
/// an earlier download by naming it — so a collision needs an alternative, and
/// the search needs a bound.
const MAX_DOWNLOAD_NAME_ATTEMPTS: u32 = 100;

/// Cap above which the `cleared` / `raf_cancelled` id sets are pruned against
/// live entries, bounding memory on long-lived pages that cancel timers/frames
/// that never existed or already fired.
const CANCELLED_SET_PRUNE_CAP: usize = 1024;

/// Consecutive navigations chained off one entry point before the page gives
/// up. `location.href = location.href` in a `load` handler is an infinite loop
/// in a browser too — the difference is that a browser has a user who can close
/// the tab, and a headless engine has a caller waiting for a return.
const MAX_CHAINED_NAVIGATIONS: usize = 20;

/// Milestones retained by [`Page::drain_navigation_events`] before the oldest
/// are dropped.
///
/// Draining is the embedder's job and nothing forces it: a driver session that
/// never calls it would otherwise accumulate one owned URL `String` per
/// milestone forever. Bounded for the same reason `MAX_HISTORY_ENTRIES` bounds
/// the session history — the newest events are the ones a driver acts on, so
/// the front of the stream is what gets dropped.
const MAX_NAVIGATION_EVENTS: usize = 1024;

/// Console lines, script errors and dialogs retained before the oldest are
/// dropped. Bounded for the reason [`MAX_NAVIGATION_EVENTS`] is — draining is
/// the embedder's job and nothing forces it — and more urgently here, because
/// a console message now retains an owned tree of argument previews.
pub const MAX_CONSOLE_MESSAGES: usize = 1024;
pub const MAX_SCRIPT_ERRORS: usize = 1024;
pub const MAX_DIALOG_EVENTS: usize = 256;

/// Sibling-page `storage` notifications retained before the oldest are dropped.
///
/// Bounded like every other stream on a `Page`, and for a sharper reason: the
/// producer is *another page's thread*. A sibling writing in a loop while this
/// page is parked in a long navigation would otherwise grow this queue without
/// any bound this page controls.
pub const MAX_STORAGE_EVENTS: usize = 1024;

/// Where a commit puts its session-history entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HistoryTarget {
    /// Truncate forward entries and append (`location.assign`, a link click).
    Push,
    /// Overwrite the current entry (`location.replace`, `reload`).
    Replace,
    /// A traversal: move the index to an entry that already exists.
    Traverse(usize),
}

/// Where the document a frame loads comes from, which is what decides whose
/// origin it has.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameDocument {
    /// From its address.
    Fetched,
    /// From nowhere (`about:blank`) or from its embedder (`srcdoc`): it acts as
    /// the embedder does.
    Inheriting,
    /// From its own script, by `document.open()`: it is the same document still.
    Reopened,
}

/// What a load is, beyond its URL — the three things a
/// [`PendingNavigation::Load`] carries that change how the response is handled.
///
/// Grouped rather than passed as three parameters because they travel together
/// through every navigation path and are meaningless apart: each one on its own
/// is the difference between "stay in this document" and "fetch".
struct LoadKind {
    /// A form submission's request body.
    body: Option<NavigationBody>,
    /// `location.reload()`: skip the HTTP cache.
    reload: bool,
    /// `<a download>`'s value — `Some` makes the response a download whatever
    /// it says it is. See [`Page::take_download`].
    download: Option<String>,
    /// The initiating document, carried from
    /// [`PendingNavigation::Load::initiator`] or, going back to a document,
    /// from its history entry. `None` is nobody: the embedder asked.
    initiator: Option<Initiator>,
}

impl LoadKind {
    /// An ordinary load: no body, no cache bypass, no download request.
    fn plain(initiator: Option<Initiator>) -> Self {
        Self {
            body: None,
            reload: false,
            download: None,
            initiator,
        }
    }

    /// Whether this load can be satisfied without leaving the document, given a
    /// URL that differs only in its fragment.
    fn is_plain(&self) -> bool {
        self.body.is_none() && !self.reload && self.download.is_none()
    }
}

/// What `document.write` leaves behind: the markup, for the document it was
/// called on.
fn is_document_written(navigation: &PendingNavigation) -> bool {
    matches!(
        navigation,
        PendingNavigation::ReplaceDocument {
            preserve_contexts: true,
            ..
        }
    )
}

/// The fragment of a URL, `None` when it has none or does not parse. Comparing
/// these is what decides whether `hashchange` fires.
fn fragment_of(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.fragment().map(ToOwned::to_owned))
}

/// Percent-decodes a URL fragment as UTF-8, leaving invalid sequences as-is —
/// an `id` is matched against the decoded form (`#a%20b` finds `id="a b"`).
fn percent_decode(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8()
        .map_or_else(|_| value.to_owned(), |s| s.into_owned())
}

/// A milestone in the life of one navigation.
///
/// The stream is the engine's own record of "what happened to this page", and
/// deliberately shaped like the protocol surface that will consume it: a CDP
/// layer renames `Committed` to `Page.frameNavigated` and the rest to
/// `Page.lifecycleEvent` without inventing anything.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NavigationEventKind {
    /// A navigation began (before the request is made).
    Started,
    /// It resolved to a same-document navigation: no request, no new document.
    SameDocument,
    /// The response arrived and the new document replaced the old one.
    Committed,
    DomContentLoaded,
    Load,
    /// [`Page::settle`] returned having reached idle: no timer, no pending
    /// animation frame, nothing in flight.
    NetworkIdle,
    /// The navigation did not happen. `error` says why; the previous document
    /// is still the current one.
    Failed,
}

/// One entry in the navigation event stream (see [`Page::drain_navigation_events`]).
#[derive(Clone, Debug)]
pub struct NavigationEvent {
    pub kind: NavigationEventKind,
    /// The URL the event is about — the target for `Started`/`Failed`, the
    /// committed document URL afterwards.
    pub url: String,
    pub error: Option<String>,
    /// Unix-epoch milliseconds, from the page's monotonic time origin.
    pub timestamp: f64,
    /// Whether this commit kept the document's execution contexts alive
    /// (ADR-0034 D2).
    ///
    /// True only for a `document.open()`/`close()` replacement, where HTML
    /// keeps the same `Document`, the same `Window` and the same environment
    /// settings object — so the realms, their ids and the handles minted
    /// against them all survive. Every other commit makes new ones (ADR-0053),
    /// and a driver must be told its contexts died.
    pub contexts_preserved: bool,
}

/// One observable thing the page did, pushed to an [`EventSink`] as it
/// happens (ADR-0027 D6).
///
/// Deliberately **not** `#[non_exhaustive]`: a driver maps these onto its own
/// event vocabulary, and a new variant must break that mapping at compile time
/// rather than be dropped silently — the same drift protection the IDL codegen
/// buys in `bindings`.
///
/// The same vocabulary the pull API exposes — [`Page::drain_console`],
/// [`Page::drain_errors`], [`Page::drain_dialog_events`],
/// [`Page::drain_navigation_events`] — delivered the other way round. A driver
/// that must forward events *while* a page works cannot poll a stream it is not
/// running the loop for; an embedder that drives the page itself (the CLI) has
/// no such problem and keeps the pull API.
#[derive(Clone, Debug)]
pub enum PageRecord {
    Navigation(NavigationEvent),
    /// A nested browsing context was created or discarded (ADR-0035 D9).
    ///
    /// A driver builds its frame set once, from `Page.getFrameTree`, and
    /// indexes every later event into it — so a frame that appears afterwards
    /// is invisible without this. Puppeteer's `FrameManager` and Playwright's
    /// `_onFrameAttached` both work that way.
    Frame(FrameEvent),
    Console(ConsoleMessage),
    Error(ScriptError),
    /// A dialog is **open** and the page is parked on it.
    ///
    /// Emitted before the handler runs, which is the only point at which
    /// telling a driver is useful: a handler that waits for an answer from
    /// another thread can only be answered by someone who knows the dialog
    /// exists. The completed [`PageRecord::Dialog`] still follows.
    DialogOpening(DialogRequest),
    /// A dialog that has been answered, with the answer it got.
    Dialog(DialogEvent),
    /// One step of a network request's life.
    ///
    /// The bus carried no network events before ADR-0030: nothing about a
    /// request was retained, and a driver's `Network` domain needs both the
    /// milestones and the body. Both arrived together rather than as a half
    /// version a later stage would replace (ADR-0027's recorded deviation).
    Network {
        event: oxidepage_net::NetworkEvent,
        /// The browsing context that started the request, when one named
        /// itself (ADR-0035 D9). `None` for a request no context claimed —
        /// the top-level document's own load, most of all, which happens
        /// before there is a frame to name.
        frame: Option<oxidepage_base::FrameId>,
    },
    /// Page script called a function installed by [`Page::add_binding`].
    ///
    /// A task source rather than something the embedder polls: a binding called
    /// from a timer, with no command in flight, must still reach the driver
    /// promptly — polling would hold it until the next unrelated command.
    Binding {
        name: String,
        payload: String,
        /// The execution context the call came from, so a binding installed
        /// in an isolated world is attributed to that world (ADR-0033 D10).
        context_id: u64,
    },
    /// A promise a deferred evaluation was parked on has settled, or its
    /// budget ran out (ADR-0034 D1).
    ///
    /// The answer to a [`Runtime.evaluate`](Page::evaluate_in) /
    /// `callFunctionOn` / `awaitPromise` that returned
    /// [`EvaluateOutcome::Deferred`](crate::EvaluateOutcome::Deferred). The
    /// embedder matches it back to the call by `token` and replies then — which
    /// is what frees the command channel to carry the very command that
    /// resolves the promise.
    AwaitSettled {
        token: remote::AwaitToken,
        result: oxidepage_bindings::remote::EvaluationResult,
    },
    /// An `<input type=file>` was activated and a driver asked to intercept
    /// the chooser (ADR-0032 D12).
    ///
    /// Recorded, not answered: unlike a dialog the page is **not** parked, so
    /// the driver replies whenever it likes with
    /// [`Page::set_file_input_files`].
    FileChooser(FileChooserEvent),
    /// A `Content-Disposition: attachment` navigation (ADR-0032 D13).
    ///
    /// Two per download — one `InProgress`, one `Completed`/`Canceled` — and
    /// the second carries the path. Recorded even under
    /// [`DownloadBehavior::Deny`], as a `Canceled`: a driver that asked for a
    /// download and got silence cannot tell a refusal from a broken link.
    Download(DownloadEvent),
}

/// Every origin's `localStorage`, shared by the pages of one browsing context.
///
/// A map rather than a single area because `localStorage` is keyed by origin,
/// and a page that navigates cross-origin must not carry the old origin's data
/// with it. Populated lazily: an origin gets an area the first time a document
/// there asks for one.
pub type SharedLocalStorage = Arc<Mutex<HashMap<String, SharedStorage>>>;

/// Opens a new browsing context for `window.open` and `<a target=_blank>`
/// (ADR-0027 D12).
///
/// **Runs with JavaScript on the stack**, under the same constraints as
/// [`DialogHandler`]: plain data in, plain data out, and no path back into the
/// `Page`. Returning `None` means "the popup was blocked" — a real browser
/// answer, and what `window.open` reports as `null`.
pub type OpenWindowHandler = Rc<dyn Fn(&OpenWindowRequest) -> Option<OpenedWindow>>;

/// A sink installed by [`Page::set_event_sink`].
///
/// `Rc`, and called with JS on the stack, for the same reason
/// [`DialogHandler`] is: it is invoked from deep inside the funnels that
/// produce these records. It must not re-enter the page — send the record
/// somewhere and return.
pub type EventSink = Rc<dyn Fn(PageRecord)>;

/// How far a [`Page::navigate`] waits before returning.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum WaitUntil {
    /// Return once `DOMContentLoaded` has fired (parse + deferred scripts). The
    /// event loop fires `load` later, when the subresources have settled, and
    /// serves the driver's commands until then.
    DomContentLoaded,
    /// Return once `load` has fired (subresources settled).
    #[default]
    Load,
}

/// A top-level document whose navigation has returned and whose `load` has not
/// fired yet.
#[derive(Clone, Copy)]
struct OwedLoad {
    /// When the document stops waiting for subresources that do not come.
    due_by: Instant,
    /// Where scrolling to the fragment of the URL left the viewport, if that
    /// has been done.
    fragment_scroll: Option<Point>,
}

/// A `Send` snapshot of the session history, for a driver on another thread.
///
/// Deliberately not a view of [`oxidepage_bindings::SessionHistory`]: an entry
/// there holds the `history.state` as a live `JsValue`, which belongs to the
/// realm's thread and cannot cross a channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NavigationHistory {
    /// Index of the entry the page is currently on.
    pub current_index: usize,
    pub entries: Vec<HistoryEntryInfo>,
}

/// One entry of a [`NavigationHistory`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntryInfo {
    pub url: String,
}

/// Immutable browser identity and practical Navigator capabilities for a Page.
#[derive(Clone, Debug)]
pub struct NavigatorProfile {
    pub user_agent: String,
    pub vendor: String,
    pub platform: String,
    pub languages: Vec<String>,
    pub hardware_concurrency: u64,
    pub webdriver: bool,
    pub max_touch_points: u32,
}

impl Default for NavigatorProfile {
    fn default() -> Self {
        let (ua_platform, platform) = default_navigator_platform();
        Self {
            user_agent: format!(
                "Mozilla/5.0 ({ua_platform}) OxidePage/{}",
                env!("CARGO_PKG_VERSION")
            ),
            vendor: String::new(),
            platform,
            languages: vec!["en-US".to_owned()],
            hardware_concurrency: std::thread::available_parallelism()
                .map_or(1, |value| value.get())
                .clamp(1, 8) as u64,
            webdriver: false,
            max_touch_points: 0,
        }
    }
}

/// The `Accept-Language` header a language list implies.
///
/// The first tag carries no `q`, each later one drops a tenth — the shape every
/// browser sends, and the one half of a locale override that a *header* can
/// express.
fn accept_language_for(languages: &[String]) -> String {
    languages
        .iter()
        .enumerate()
        .map(|(index, language)| {
            if index == 0 {
                language.clone()
            } else {
                format!("{language};q={:.1}", 1.0 - index as f64 / 10.0)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Checks a language list, shared by [`NavigatorProfile::validate`] and
/// [`Page::set_languages`] so a driver's override is held to exactly the rules
/// an embedder's profile is.
fn validate_languages(languages: &[String]) -> Result<(), JsError> {
    if languages.is_empty() || languages.len() > 10 {
        return Err(JsError::Engine(
            "navigator.languages must contain between 1 and 10 entries".into(),
        ));
    }
    if languages.iter().any(|language| {
        language.is_empty()
            || language
                .split('-')
                .any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_alphanumeric()))
    }) {
        return Err(JsError::Engine(
            "navigator.languages contains an invalid language tag".into(),
        ));
    }
    Ok(())
}

impl NavigatorProfile {
    fn validate(&self) -> Result<(), JsError> {
        if self.user_agent.chars().any(char::is_control) {
            return Err(JsError::Engine(
                "navigator.userAgent must not contain control characters".into(),
            ));
        }
        validate_languages(&self.languages)?;
        if self.hardware_concurrency == 0 {
            return Err(JsError::Engine(
                "navigator.hardwareConcurrency must be greater than zero".into(),
            ));
        }
        oxidepage_net::RequestDefaults::new(&self.user_agent, &self.accept_language())
            .map_err(|error| JsError::Engine(format!("invalid navigator profile: {error}")))?;
        Ok(())
    }

    fn accept_language(&self) -> String {
        accept_language_for(&self.languages)
    }

    fn bindings_data(&self) -> oxidepage_bindings::NavigatorData {
        oxidepage_bindings::NavigatorData::new(
            self.user_agent.clone(),
            self.vendor.clone(),
            self.platform.clone(),
            self.languages.clone(),
            self.hardware_concurrency,
            self.webdriver,
            self.max_touch_points,
        )
    }
}

fn default_navigator_platform() -> (String, String) {
    let arch = std::env::consts::ARCH;
    match std::env::consts::OS {
        "windows" => (format!("Windows; {arch}"), "Win32".to_owned()),
        "macos" => (format!("Macintosh; {arch}"), format!("Mac {arch}")),
        "linux" => (format!("X11; Linux {arch}"), format!("Linux {arch}")),
        os => (format!("{os}; {arch}"), format!("{os} {arch}")),
    }
}

/// Immutable virtual-display metrics exposed through `window.screen`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenProfile {
    pub width: u32,
    pub height: u32,
    pub avail_width: u32,
    pub avail_height: u32,
    pub color_depth: u32,
    pub pixel_depth: u32,
}

impl ScreenProfile {
    #[must_use]
    pub fn from_viewport(viewport: Viewport) -> Self {
        let data = oxidepage_bindings::ScreenData::from_viewport(viewport);
        Self {
            width: data.width,
            height: data.height,
            avail_width: data.avail_width,
            avail_height: data.avail_height,
            color_depth: data.color_depth,
            pixel_depth: data.pixel_depth,
        }
    }

    fn validate(self) -> Result<(), JsError> {
        if self.width == 0 || self.height == 0 || self.avail_width == 0 || self.avail_height == 0 {
            return Err(JsError::Engine(
                "screen dimensions must be greater than zero".into(),
            ));
        }
        if self.avail_width > self.width || self.avail_height > self.height {
            return Err(JsError::Engine(
                "available screen dimensions must not exceed physical dimensions".into(),
            ));
        }
        if !(1..=64).contains(&self.color_depth) || !(1..=64).contains(&self.pixel_depth) {
            return Err(JsError::Engine(
                "screen color and pixel depth must be between 1 and 64".into(),
            ));
        }
        Ok(())
    }

    fn bindings_data(self) -> oxidepage_bindings::ScreenData {
        oxidepage_bindings::ScreenData {
            width: self.width,
            height: self.height,
            avail_width: self.avail_width,
            avail_height: self.avail_height,
            color_depth: self.color_depth,
            pixel_depth: self.pixel_depth,
        }
    }
}

/// Page construction options.
#[derive(Default)]
pub struct PageOptions {
    pub realm: RealmOptions,
    /// Document URL exposed as `document.URL` / `location.href`.
    pub url: Option<String>,
    /// Network resource policy. Defaults to the secure [`ResourcePolicy`].
    pub policy: Option<ResourcePolicy>,
    /// The viewport (CSS px + device pixel ratio) used for media queries and
    /// layout. Defaults to 800×600@1x.
    pub viewport: Option<Viewport>,
    /// JavaScript Navigator identity and matching HTTP request defaults.
    pub navigator: NavigatorProfile,
    /// Virtual display profile. `None` derives an honest profile from viewport.
    pub screen: Option<ScreenProfile>,
    /// Wall-clock budget for one task's stay in JavaScript. `None` uses
    /// [`DEFAULT_SCRIPT_BUDGET`]; [`Duration::MAX`] disables the budget.
    pub script_budget: Option<Duration>,
    /// Wall-clock budget for one layout flush. `None` uses
    /// [`DEFAULT_LAYOUT_BUDGET`]; [`Duration::MAX`] disables the budget.
    ///
    /// Separate from [`Self::script_budget`] because the two are enforced by
    /// different machinery over different code: the script budget rides
    /// QuickJS's interrupt callback and stops at the boundary of the engine,
    /// while layout is Rust and polls its own deadline (ADR-0037).
    pub layout_budget: Option<Duration>,
    /// Fetch `<img>` resources only once they reach the viewport (plus one
    /// viewport of margin), instead of eagerly on connect. Off by default: the
    /// whole document is what most embedders render.
    ///
    /// A lazy page is only complete for the *viewport*. Before a full-page
    /// screenshot or a PDF, call [`Page::load_deferred_images`] — otherwise
    /// everything below the fold paints as a hole. `background-image` is always
    /// eager (ADR-0014).
    pub lazy_images: bool,
    /// Let an `IntersectionObserver` with the implicit (viewport) root see the
    /// whole document as its root, not just the viewport rectangle.
    ///
    /// Off by default: the viewport is the root, as the spec says. Turn it on
    /// when the output *is* the whole document (full-page screenshot, PDF).
    /// Script routinely gates real content on being observed — a sponsor grid
    /// that renders only once it scrolls into view — and the page never
    /// scrolls here, so with the viewport root that content is simply missing
    /// from the capture. This is the script-driven twin of the `lazy_images` /
    /// [`Page::load_deferred_images`] problem, and wants the same answer.
    pub whole_document_visible: bool,
    /// Answers `window.alert`/`confirm`/`prompt`. `None` auto-dismisses, which
    /// is the policy both Puppeteer and Playwright apply when no `dialog`
    /// listener is attached.
    ///
    /// Here rather than only on [`Page::set_dialog_handler`] because
    /// [`load_html_page`] runs inline scripts *during* the call: a
    /// post-construction setter cannot answer a dialog raised at parse time.
    pub dialog_handler: Option<DialogHandler>,
    /// Opens a sibling browsing context for `window.open` and a link with a
    /// `target` other than `_self`.
    ///
    /// `None` — the default — means there is exactly one browsing context, so
    /// `window.open` returns `null` and a `target=_blank` link navigates in
    /// place with a warning. Only a driver that owns several pages
    /// (`oxidepage-engine`) can do better.
    pub open_window_handler: Option<OpenWindowHandler>,
    /// `localStorage` areas shared with the rest of a browsing context, keyed
    /// by origin (ADR-0027 D13).
    ///
    /// `None` — the default — gives the page its own areas, which is the
    /// behavior a standalone `Page` has always had. `sessionStorage` is always
    /// per page, so it is never shared through here.
    pub local_storage: Option<SharedLocalStorage>,
    /// Net stack shared with sibling pages: one tokio runtime and connection
    /// pool per browser, one cookie jar and cache partition per browsing
    /// context (ADR-0027 D7).
    ///
    /// `None` — the default — gives the page a private runtime, pool, cache and
    /// jar, which is what a standalone `Page` and the CLI want. When set,
    /// [`PageOptions::policy`] is ignored: the SSRF connector is baked into the
    /// shared pool's client, so the policy is the pool's (D8).
    pub net: Option<SharedNetConfig>,
    /// Where a `Content-Disposition: attachment` response is written, and
    /// whether it is written at all (ADR-0032 D13).
    ///
    /// `None` — the default — is **deny**: the navigation is refused and
    /// recorded rather than parsed as HTML, which is what
    /// `Browser.setDownloadBehavior` already says a target with no download
    /// directory does.
    pub download_path: Option<std::path::PathBuf>,
}

/// An `<input type=file>` asking for files.
#[derive(Clone, Debug)]
pub struct FileChooserEvent {
    /// The input that was activated. A snapshot, like every other id crossing
    /// a task boundary — re-validate it at the drain.
    pub input: NodeId,
    /// The **protocol handle** for that input, minted here.
    ///
    /// It has to be minted on the page thread, at the moment the chooser opens:
    /// the handle table lives on the page, and the driver reads this off
    /// `Page.fileChooserOpened` as `backendNodeId` — Puppeteer's
    /// `#onFileChooser` immediately calls `adoptBackendNode(event.backendNodeId)`
    /// and hangs on a missing one. `None` only if the handle table is
    /// exhausted, which every other node-minting path also reports rather than
    /// inventing an id for.
    pub backend_node_id: Option<u64>,
    /// Whether the input accepts more than one file.
    pub multiple: bool,
}

/// What a page does with a `Content-Disposition: attachment` response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadBehavior {
    /// Refuse the navigation. The current document stays; nothing is written.
    Deny,
    /// Write the bytes into this directory. The current document stays, which
    /// is what a browser does — a download is a navigation that never commits.
    Allow(std::path::PathBuf),
}

/// One download, as an embedder hears about it.
#[derive(Clone, Debug)]
pub struct DownloadEvent {
    /// Stable for the life of the download, so a driver can pair the begin and
    /// the completion. There is no resume, so a download has exactly two.
    pub guid: String,
    pub url: String,
    /// The name derived from `Content-Disposition`, or from the URL path.
    pub suggested_filename: String,
    /// Where it was actually written, once it has been. `None` while it is
    /// beginning, and for a refused one.
    pub path: Option<String>,
    pub total_bytes: u64,
    /// `"inProgress"`, `"completed"` or `"canceled"` — CDP's own spelling, so
    /// the protocol layer renames nothing.
    pub state: DownloadState,
}

/// Where a download got to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadState {
    InProgress,
    Completed,
    Canceled,
}

impl DownloadState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            DownloadState::InProgress => "inProgress",
            DownloadState::Completed => "completed",
            DownloadState::Canceled => "canceled",
        }
    }
}

/// Default wall-clock budget for a single task's stay in JavaScript.
///
/// A runaway script (`for (;;) {}`, or a frame walk that never terminates)
/// otherwise wedges the event loop forever, since the loop only regains
/// control when JS returns.
pub const DEFAULT_SCRIPT_BUDGET: Duration = Duration::from_secs(10);

/// Default wall-clock budget for one layout flush.
///
/// The same 10 s as [`DEFAULT_SCRIPT_BUDGET`], and for the same reason: a
/// document can make the layout pass itself unbounded (an overlarge
/// `repeat(auto-fill, …)` grid, pathological intrinsic sizing) and the script
/// budget cannot see it, because the block is in Rust and nothing polls the
/// engine's interrupt there (ADR-0037).
pub const DEFAULT_LAYOUT_BUDGET: Duration = Duration::from_secs(10);

/// Wall-clock budget armed around each task that enters JavaScript, enforced
/// through the engine's interrupt callback.
///
/// The budget is per task, not per page: it is armed by the outermost
/// [`Page::with_cx`] and disarmed when that call returns, so a script's own
/// microtasks run under the same deadline while the next timer callback starts
/// with a fresh one.
struct ScriptBudget {
    limit: Duration,
    /// `Some` while a task is on the JS stack.
    deadline: Cell<Option<Instant>>,
    /// Set when the interrupt callback aborted the running task.
    tripped: Cell<bool>,
}

impl ScriptBudget {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            deadline: Cell::new(None),
            tripped: Cell::new(false),
        }
    }

    /// Starts the budget unless it is disabled or a task is already on the
    /// stack. Returns whether this call owns the deadline (and so must
    /// [`Self::disarm`] it).
    fn arm(&self) -> bool {
        if self.limit == Duration::MAX || self.deadline.get().is_some() {
            return false;
        }
        self.tripped.set(false);
        self.deadline.set(Some(Instant::now() + self.limit));
        true
    }

    fn disarm(&self) {
        self.deadline.set(None);
    }

    /// The interrupt callback: polled by the engine while JS runs.
    fn expired(&self) -> bool {
        match self.deadline.get() {
            Some(deadline) if Instant::now() >= deadline => {
                self.tripped.set(true);
                true
            }
            _ => false,
        }
    }

    /// Whether the currently unwinding task was aborted by the budget.
    fn tripped(&self) -> bool {
        self.tripped.get()
    }
}

/// Scheduler state shared with the bindings through [`HostHooks`].
struct LoopHooks {
    timers: TimerQueue,
    /// The page's dedicated workers (ADR-0049).
    workers: Rc<WorkerTable>,
    /// Pending `requestAnimationFrame` callbacks in registration order, fired
    /// (and drained) at each rendering opportunity (Phase 6, ADR-0007 D8).
    /// `(id, world, callback)` — the world is where the callback must run.
    raf_callbacks: RefCell<Vec<(u64, WorldId, JsValue)>>,
    next_raf_id: Cell<u64>,
    raf_cancelled: RefCell<HashSet<u64>>,
    /// `Page.setInterceptFileChooserDialog` (ADR-0032 D12). Off by default: a
    /// page nobody is driving records no chooser.
    intercept_file_chooser: Cell<bool>,
    /// File-input activations waiting to be announced, as `(input, multiple)`.
    ///
    /// A task source rather than an immediate emit, because the announcement
    /// has to carry a protocol handle for the input and only `Page` can mint
    /// one.
    pending_file_choosers: RefCell<Vec<(NodeId, bool)>>,
    console: RefCell<VecDeque<ConsoleMessage>>,
    errors: RefCell<VecDeque<ScriptError>>,
    /// The page's own, which knows whether a script that failed was stopped.
    script_budget: Rc<ScriptBudget>,
    /// Whether a module that the engine has asked for since this was last reset
    /// could not be loaded. To script that is an exception like any other, but a
    /// `<script>` is told of it with `error`.
    module_failed_to_load: Cell<bool>,
    /// The embedder's answer for `alert`/`confirm`/`prompt`; `None`
    /// auto-dismisses.
    dialog_handler: RefCell<Option<DialogHandler>>,
    /// Opens a sibling browsing context; `None` means there is only one.
    open_window_handler: RefCell<Option<OpenWindowHandler>>,
    /// `localStorage` per origin. Owned by the page unless a driver handed in
    /// a map shared across a whole browsing context (ADR-0027 D13).
    local_storage: RefCell<SharedLocalStorage>,
    /// Areas private to this page: `sessionStorage` for every origin, plus the
    /// "local" area of any opaque-origin document (which shares with nobody, so
    /// a context-wide entry for it would only ever leak).
    private_storage: PrivateStorageAreas,
    dialogs: RefCell<VecDeque<DialogEvent>>,
    /// Time origin for the payload timestamps the hooks stamp themselves.
    ///
    /// Seeded provisionally at construction and then **replaced with
    /// `WorldState`'s** once the bindings are installed (`Page::new`), because
    /// the hooks exist before the state does. Sharing one origin is what makes
    /// a console message, an engine warning and a dialog event comparable:
    /// two independently-seeded clocks would order a merged view wrongly.
    start: Cell<Instant>,
    time_origin_epoch_ms: Cell<f64>,
    /// The net service, installed after the hooks (which the bindings
    /// captured) are created.
    net: RefCell<Option<Rc<NetService>>>,
    /// Set for the whole of a `run_dialog` call — from before the dialog is
    /// announced until after the answer is in.
    ///
    /// An `Arc<AtomicBool>` rather than a `Cell` because the party who answers
    /// is on another thread and has to know a dialog is open *before* it can
    /// answer one. Raised before [`PageRecord::DialogOpening`] is emitted, so a
    /// driver that answers the instant it sees that event cannot lose the race.
    dialog_open: Arc<AtomicBool>,
    /// The driver's push sink (ADR-0027 D6). While installed, records go
    /// *there* instead of into the bounded pull streams above — one consumer,
    /// not two, so an event cannot be delivered twice or held back by a stream
    /// nobody is draining.
    event_sink: RefCell<Option<EventSink>>,
}

impl Default for LoopHooks {
    fn default() -> Self {
        Self {
            timers: TimerQueue::default(),
            workers: Rc::new(WorkerTable::default()),
            raf_callbacks: RefCell::new(Vec::new()),
            intercept_file_chooser: Cell::new(false),
            pending_file_choosers: RefCell::new(Vec::new()),
            next_raf_id: Cell::new(1),
            raf_cancelled: RefCell::new(HashSet::new()),
            console: RefCell::new(VecDeque::new()),
            errors: RefCell::new(VecDeque::new()),
            script_budget: Rc::new(ScriptBudget::new(Duration::MAX)),
            module_failed_to_load: Cell::new(false),
            dialog_handler: RefCell::new(None),
            open_window_handler: RefCell::new(None),
            local_storage: RefCell::new(Arc::new(Mutex::new(HashMap::new()))),
            private_storage: PrivateStorageAreas::default(),
            dialogs: RefCell::new(VecDeque::new()),
            start: Cell::new(Instant::now()),
            time_origin_epoch_ms: Cell::new(epoch_ms()),
            net: RefCell::new(None),
            dialog_open: Arc::new(AtomicBool::new(false)),
            event_sink: RefCell::new(None),
        }
    }
}

impl LoopHooks {
    fn set_net(&self, net: Rc<NetService>) {
        self.workers.set_net(Rc::clone(&net));
        *self.net.borrow_mut() = Some(net);
    }

    /// Delivers `record` to the driver's sink, or `false` if there is none.
    ///
    /// The sink is cloned out before the call for the reason
    /// [`HostHooks::run_dialog`] clones the dialog handler: it is embedder code
    /// running with JS on the stack, and holding the borrow across it would
    /// turn a re-entrant `set_event_sink` into a panic.
    fn emit(&self, record: PageRecord) -> bool {
        let sink = self.event_sink.borrow().clone();
        match sink {
            Some(sink) => {
                sink(record);
                true
            }
            None => false,
        }
    }

    /// The one implementation of "a record goes to the sink **or** to its
    /// bounded pull stream, never both".
    ///
    /// Callers pass the constructor rather than pattern-matching a returned
    /// record: the `if let Some(PageRecord::X(x)) = emit(PageRecord::X(x))`
    /// shape this replaces was infallible in fact but refutable to the
    /// compiler, so naming the wrong variant compiled and silently dropped the
    /// stream entry — and a stream added later could omit the else half
    /// entirely and lose events whenever no sink was installed.
    fn emit_or_push<T>(
        &self,
        stream: &RefCell<VecDeque<T>>,
        cap: usize,
        value: T,
        wrap: fn(T) -> PageRecord,
    ) {
        // The value is moved down exactly one of the two paths, so neither
        // costs a clone.
        let sink = self.event_sink.borrow().clone();
        match sink {
            Some(sink) => sink(wrap(value)),
            None => push_bounded(stream, cap, value),
        }
    }

    /// Adopts the bindings' time origin, so every payload timestamp — console
    /// lines from script, engine warnings, dialogs — comes off one clock.
    fn adopt_time_origin(&self, origin: (Instant, f64)) {
        self.start.set(origin.0);
        self.time_origin_epoch_ms.set(origin.1);
    }

    /// A monotonic Unix-epoch timestamp in milliseconds — the same clock and
    /// origin as `WorldState::epoch_now_ms`, hence as `NavigationEvent`.
    fn now_ms(&self) -> f64 {
        self.time_origin_epoch_ms.get() + self.start.get().elapsed().as_secs_f64() * 1000.0
    }

    /// Reports an engine-side failure with no JS exception behind it: a
    /// subresource that would not load, a module specifier that would not
    /// resolve.
    fn report_resource_error(&self, message: String) {
        self.report_error(ScriptError::engine(
            ScriptErrorKind::Resource,
            message,
            self.now_ms(),
        ));
    }

    fn report_unloaded_module(&self, url: &str, reason: &str) {
        self.report_resource_error(format!("module `{url}`: {reason}"));
    }

    /// Records an engine-originated console line (no JS arguments, no call
    /// site) — the event loop's own diagnostics.
    fn engine_console(&self, level: ConsoleLevel, message: String) {
        self.console_message(ConsoleMessage::engine(level, message, self.now_ms()));
    }

    /// True while animation-frame callbacks are pending.
    fn has_pending_raf(&self) -> bool {
        !self.raf_callbacks.borrow().is_empty()
    }

    /// Removes and returns the current animation-frame callbacks. Callbacks
    /// registered during firing accumulate in the freshly emptied list and run
    /// at the next opportunity (spec behavior).
    fn take_raf_callbacks(&self) -> Vec<(u64, WorldId, JsValue)> {
        std::mem::take(&mut self.raf_callbacks.borrow_mut())
    }

    /// Drops every JS value these hooks hold.
    ///
    /// Called from `Drop for Page` **before** any world is torn down, so each
    /// `Persistent` is released while its runtime is still alive. Timers and
    /// rAF callbacks are the only page-level JS the design permits
    /// (ADR-0033 D3/D5); if that ever stops being true, the new holder must be
    /// released here **and** in [`HostHooks::forget_world`], which does the same
    /// for one world whose frame goes away while the page lives on.
    fn clear_js(&self) {
        self.timers.clear();
        self.raf_callbacks.borrow_mut().clear();
    }

    /// Whether animation-frame `id` was cancelled (consumes the flag).
    fn take_raf_cancelled(&self, id: u64) -> bool {
        self.raf_cancelled.borrow_mut().remove(&id)
    }

    /// Drops every scheduled callback of the previous document on navigation.
    ///
    /// `document.open()` keeps the window, so a surviving `setInterval` would
    /// keep firing doc-1's function against doc-2, and a pending
    /// `requestAnimationFrame` would run at doc-2's first rendering
    /// opportunity. Ids keep counting up, so a stale `clearTimeout` from doc-1
    /// script cannot cancel a doc-2 timer.
    fn reset_for_navigation(&self) {
        self.timers.clear();
        self.raf_callbacks.borrow_mut().clear();
        self.raf_cancelled.borrow_mut().clear();
    }
}

/// The wall clock, in Unix-epoch milliseconds.
fn epoch_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

/// Accumulates the time a blocking wait actually spent parked, whichever way
/// [`Page::wait_for_work`] returns.
struct ParkTimer<'a> {
    stats: &'a Cell<LoopStats>,
    entered: Instant,
}

impl Drop for ParkTimer<'_> {
    fn drop(&mut self) {
        let mut stats = self.stats.get();
        stats.parked_micros = stats
            .parked_micros
            .saturating_add(self.entered.elapsed().as_micros() as u64);
        self.stats.set(stats);
    }
}

/// Drops from the front so an undrained stream cannot grow without bound; the
/// newest entries are the ones an embedder acts on.
///
/// A `VecDeque`, not a `Vec`: once a stream is at capacity every further push
/// evicts one entry, and `Vec::drain(..1)` would memmove the whole retained
/// buffer each time — O(cap) per console line, on the path a chatty page hits
/// hardest.
fn push_bounded<T>(stream: &RefCell<VecDeque<T>>, cap: usize, item: T) {
    let mut stream = stream.borrow_mut();
    while stream.len() >= cap {
        stream.pop_front();
    }
    stream.push_back(item);
}

/// Empties a bounded stream into the `Vec` the embedder gets, oldest first.
fn drain_stream<T>(stream: &RefCell<VecDeque<T>>) -> Vec<T> {
    stream.borrow_mut().drain(..).collect()
}

impl HostHooks for LoopHooks {
    fn console_message(&self, message: ConsoleMessage) {
        self.emit_or_push(
            &self.console,
            MAX_CONSOLE_MESSAGES,
            message,
            PageRecord::Console,
        );
    }

    fn report_error(&self, error: ScriptError) {
        self.emit_or_push(&self.errors, MAX_SCRIPT_ERRORS, error, PageRecord::Error);
    }

    fn script_overran(&self) -> Option<Duration> {
        let budget = &self.script_budget;
        budget.tripped().then_some(budget.limit)
    }

    fn run_dialog(&self, request: DialogRequest) -> DialogResponse {
        // Raise the flag *before* announcing, and announce *before* answering.
        // Both orderings are load-bearing: a handler that gets its answer from
        // another thread blocks below, so a driver told only afterwards could
        // never be the one to answer — and a driver that answers the instant it
        // sees the announcement must find the flag already up, or its answer is
        // refused for arriving too early.
        self.dialog_open
            .store(true, std::sync::atomic::Ordering::Release);
        self.emit(PageRecord::DialogOpening(request.clone()));
        // Clone the handler out and *drop the borrow* before calling it: the
        // handler is embedder code, and one that reinstalls itself would
        // otherwise panic on the borrow. (It cannot reach the page any other
        // way — see `DialogHandler`.)
        let handler = self.dialog_handler.borrow().clone();
        let response = match handler {
            Some(handler) => handler(&request),
            // The default policy, and what both drivers do with no listener
            // attached.
            None => DialogResponse::Dismiss,
        };
        let DialogRequest {
            kind,
            message,
            default_value,
            ..
        } = request;
        let event = DialogEvent {
            kind,
            message,
            default_value,
            response: response.clone(),
            timestamp: self.now_ms(),
        };
        self.dialog_open
            .store(false, std::sync::atomic::Ordering::Release);
        self.emit_or_push(&self.dialogs, MAX_DIALOG_EVENTS, event, PageRecord::Dialog);
        response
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

    fn request_animation_frame(&self, world: WorldId, callback: JsValue) -> f64 {
        let id = self.next_raf_id.get();
        self.next_raf_id.set(id + 1);
        self.raf_callbacks.borrow_mut().push((id, world, callback));
        id as f64
    }

    fn cancel_animation_frame(&self, id: f64) {
        // Ignore ids that were never issued (spec no-op) and prune stale ids so
        // a page that cancels never-existent/already-fired frames cannot grow
        // the set unboundedly.
        if id >= 1.0 && id.fract() == 0.0 && (id as u64) < self.next_raf_id.get() {
            let mut cancelled = self.raf_cancelled.borrow_mut();
            cancelled.insert(id as u64);
            if cancelled.len() > CANCELLED_SET_PRUNE_CAP {
                let live: HashSet<u64> = self
                    .raf_callbacks
                    .borrow()
                    .iter()
                    .map(|(id, _, _)| *id)
                    .collect();
                cancelled.retain(|id| live.contains(id));
            }
        }
    }

    fn forget_world(&self, world: WorldId) {
        self.timers.forget_world(world);
        self.raf_callbacks
            .borrow_mut()
            .retain(|(_, scheduled_in, _)| *scheduled_in != world);
    }

    fn start_fetch(&self, request: NetRequest) -> RequestId {
        let net = self.net.borrow();
        let net = net.as_ref().expect("net service installed before fetch");
        net.start_resource(request)
    }

    fn abort(&self, id: RequestId) {
        if let Some(net) = self.net.borrow().as_ref() {
            net.abort(id);
        }
    }

    fn register_blob_url(
        &self,
        url: &str,
        bytes: Vec<u8>,
        content_type: String,
        creator: oxidepage_base::FrameId,
    ) -> bool {
        self.net.borrow().as_ref().is_some_and(|net| {
            net.register_blob_url(url, bytes, content_type, creator)
                .is_ok()
        })
    }

    fn revoke_blob_url(&self, url: &str, awaited: bool) {
        if let Some(net) = self.net.borrow().as_ref() {
            net.revoke_blob_url(url, awaited);
        }
    }

    fn get_cookie(&self, document_url: &str) -> String {
        let Some(net) = self.net.borrow().as_ref().map(Rc::clone) else {
            return String::new();
        };
        let Ok(url) = url::Url::parse(document_url) else {
            return String::new();
        };
        net.cookies()
            .lock()
            .map(|mut jar| jar.document_cookie(&url, std::time::SystemTime::now()))
            .unwrap_or_default()
    }

    fn storage(&self, kind: StorageAreaKind, origin: &str) -> SharedStorage {
        // The decision is "shared with the context, or private to this page?",
        // so the branch asks exactly that rather than rewriting `kind` into a
        // `Session` it is not. An opaque-origin document shares with nobody, so
        // even its *local* area is private: putting it in the context-wide map
        // would add an entry no other document can ever reach, and a driver
        // cycling pages would grow that map without bound.
        let shared_with_context = kind == StorageAreaKind::Local && !origin.starts_with("opaque:");
        if shared_with_context {
            let areas = Arc::clone(&self.local_storage.borrow());
            let mut areas = areas.lock().unwrap_or_else(|e| e.into_inner());
            let area = Arc::clone(
                areas
                    .entry(origin.to_owned())
                    .or_insert_with(StorageArea::shared),
            );
            evict_unreferenced_areas(&mut areas);
            area
        } else {
            self.private_storage.area(kind, origin)
        }
    }

    fn worker_host(&self) -> Option<Rc<dyn oxidepage_bindings::WorkerHost>> {
        Some(Rc::clone(&self.workers) as Rc<dyn oxidepage_bindings::WorkerHost>)
    }

    fn open_window(&self, request: OpenWindowRequest) -> Option<OpenedWindow> {
        // Clone the handler out and drop the borrow before calling it, for the
        // reason `run_dialog` does: this is embedder code with JS on the stack.
        let handler = self.open_window_handler.borrow().clone();
        handler.and_then(|handler| handler(&request))
    }

    fn set_cookie(&self, document_url: &str, cookie: &str) {
        let Some(net) = self.net.borrow().as_ref().map(Rc::clone) else {
            return;
        };
        let Ok(url) = url::Url::parse(document_url) else {
            return;
        };
        if let Ok(mut jar) = net.cookies().lock() {
            jar.set_document_cookie(&url, cookie, std::time::SystemTime::now());
        }
    }

    fn open_file_chooser(&self, input: NodeId, multiple: bool) {
        // Only when a driver asked to see it. Without interception a headless
        // page has no chooser, and inventing one — or blocking — would be the
        // fake P6 forbids (ADR-0032 D12).
        if !self.intercept_file_chooser.get() {
            return;
        }
        // Queued rather than announced: the event has to carry a *protocol
        // handle* for the input, and the handle table lives on `Page`, not
        // here. Draining it as a task source also keeps the announcement off
        // the stack of the click that caused it, which is what D12 means by
        // "does not park the page".
        self.pending_file_choosers
            .borrow_mut()
            .push((input, multiple));
    }
}

/// The module of a `<script type=module>`.
enum ModuleScript {
    /// Its own text, and the base URL it runs under.
    Inline { source: String, url: String },
    /// The address of one the window knows modules by.
    External { url: String },
}

/// An external script on its way.
struct ScriptRequest {
    /// The element whose script it is, and when that is to run. A module is the
    /// window's, and [`ModuleGraph`]s wait for it.
    element: Option<(NodeId, Turn)>,
    /// The document it is for.
    document: NodeId,
    url: String,
    load: ScriptLoad,
}

/// When a script runs that nobody stands still for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Turn {
    /// As soon as it is there.
    Any,
    /// After those that were inserted into its document before it, with `async`
    /// set false like its own.
    InOrder,
    /// After the parse, in the order of the document.
    AfterTheParse,
}

/// A script that can run, or never will, as the `<script>` that asked for it
/// is to be told.
struct CompletedScript {
    node: NodeId,
    /// [`PreparedScript::document`].
    document: NodeId,
    /// `None` if it could not be loaded. The embedder has heard why.
    script: Option<LoadedScript>,
}

/// The module that `script` is, which has an address if it is external.
fn module_of(script: PreparedScript) -> ModuleScript {
    match script.source {
        PreparedSource::Inline(source) => ModuleScript::Inline {
            source,
            // What its imports resolve against and `import.meta.url` answers.
            url: script.base,
        },
        PreparedSource::External { src, url } => ModuleScript::External {
            url: url.unwrap_or(src),
        },
    }
}

/// What there is to run for a `<script>`.
enum LoadedScript {
    Classic {
        source: ScriptSource,
        url: String,
    },
    /// The window has an external one, or its text ([`ModuleMap`]).
    Module(ModuleScript),
}

/// The text of a classic script, and whose it is.
struct ScriptSource {
    text: String,
    /// The page may not read it: another site's, fetched without CORS. So the
    /// page does not get to see its errors either.
    muted: bool,
}

impl ScriptSource {
    /// A script that is in the document itself.
    fn own(text: String) -> Self {
        Self { text, muted: false }
    }
}

/// An in-flight external stylesheet (`<link rel=stylesheet>`), accumulating its
/// body until complete, then parsed and added to the style engine for its node.
struct PendingSheet {
    node: NodeId,
    url: String,
    content_type: Option<String>,
    /// The `media` attribute value, parsed into the sheet's media list.
    media: Option<String>,
    /// Whether its document is not rendered before it is there
    /// ([`Page::frames_to_render`]).
    holds_rendering: bool,
    /// HTTP status from the response head; a non-success status means the body
    /// is an error page, not a stylesheet, and must not be applied.
    status: u16,
    buffer: Vec<u8>,
}

/// The resource a `<link rel=stylesheet>` node has obtained (or is obtaining)
/// for its current URL. Deduplicates the load: only a change of the resolved
/// URL re-fetches, while a `media`/`disabled` change re-evaluates applicability
/// from the cached bytes. Without this, `<link media="print"
/// onload="this.media='all'">` (a common non-blocking-CSS pattern) loops
/// load → onload → attribute change → re-fetch until the request budget trips.
struct LinkSheet {
    /// The resolved URL the resource was (or is being) obtained from.
    url: String,
    /// `None` while the fetch is in flight; the response bytes and content-type
    /// once obtained, so a media re-evaluation re-parses without the network.
    loaded: Option<(Vec<u8>, Option<String>)>,
}

/// An in-flight `<img>` load (or background image), accumulating its body
/// until complete, then decoded and inserted into the layout image store
/// keyed by its absolute URL (Phase 6, WP-K).
struct PendingImage {
    url: String,
    /// The browsing context that asked first, whose `load` this delays.
    frame: Option<oxidepage_base::FrameId>,
    content_type: Option<String>,
    /// HTTP status; a non-success status means a broken image.
    status: u16,
    buffer: Vec<u8>,
}

/// An in-flight `@font-face` `src:` load, accumulating its body until complete,
/// then decoded (WOFF2/WOFF → sfnt) and registered into the layout font
/// collection under `family` (Phase 7, WP-D).
struct PendingFont {
    /// The browsing context whose sheet declared the rule — the fallback chain
    /// resumes there, and the request is reported as that frame's.
    frame: oxidepage_base::FrameId,
    url: String,
    family: String,
    /// The rule's width/style/weight, used when registering the decoded font.
    attrs: oxidepage_layout::WebFontAttrs,
    /// The `src:` entries declared after this one, tried in order when this
    /// source fails to download or parse (CSS Fonts §4.3).
    fallbacks: Vec<String>,
    /// HTTP status; a non-success status means the body is not the font.
    status: u16,
    buffer: Vec<u8>,
}

/// A [`CssFetcher`] for blocking `@import` resolution, backed by the net stack.
struct PageCssFetcher {
    net: Rc<NetService>,
    /// The document the sheet is for.
    initiator: Initiator,
    /// The context whose sheet is importing, so the fetch is that frame's —
    /// in its Resource Timing timeline and nobody else's (ADR-0044).
    frame: oxidepage_base::FrameId,
}

impl CssFetcher for PageCssFetcher {
    fn fetch_css(&self, url: &url::Url) -> Result<(Vec<u8>, Option<String>, url::Url), String> {
        let out = self
            .net
            .fetch_blocking(
                NetRequest::subresource(url.as_str(), &self.initiator)
                    .of_type(ResourceType::Stylesheet)
                    .in_frame(self.frame),
            )
            .map_err(|e| e.to_string())?;
        if out.head.wire_status() >= 400 {
            return Err(format!("@import `{url}`: HTTP {}", out.head.wire_status()));
        }
        let charset = header_content_type(out.head.wire_headers())
            .as_deref()
            .and_then(content_type_charset);
        let final_url = url::Url::parse(&out.head.final_url).unwrap_or_else(|_| url.clone());
        Ok((out.body.to_vec(), charset, final_url))
    }
}

/// What the `crossorigin` attribute of an element makes of its request, which
/// without one goes to any origin and gets nothing back that the page may read.
fn ask_with_cors(request: &mut NetRequest, crossorigin: Option<bool>) {
    let Some(with_credentials) = crossorigin else {
        return;
    };
    request.mode = RequestMode::Cors;
    request.credentials = if with_credentials {
        Credentials::Include
    } else {
        Credentials::SameOrigin
    };
}

/// Gives a request made for something the page queued earlier in the task the
/// blob its URL named then, even if the script has revoked the URL since.
fn with_awaited_blob(net: &NetService, mut request: NetRequest) -> NetRequest {
    request.blob = net.awaited_blob(&request.url);
    request
}

/// Whether `referrer`, the name that code was run under, is an address. It is
/// not for code out of `eval` and `new Function`, for an `onclick` attribute, or
/// for what a driver runs.
fn is_address(referrer: &str) -> bool {
    url::Url::parse(referrer).is_ok_and(|url| url.scheme() != "oxidepage")
}

/// The address that `specifier` names in a script whose base URL is `base`:
/// HTML's "resolve a module specifier", without import maps. A bare name like
/// `lodash` is none, or a missing import map would turn into a request for some
/// file next to the script.
fn resolve_module(base: &str, specifier: &str) -> Result<String, String> {
    let is_relative = ["/", "./", "../"]
        .iter()
        .any(|start| specifier.starts_with(start));
    let url = if is_relative {
        url::Url::parse(base).and_then(|base| base.join(specifier))
    } else {
        url::Url::parse(specifier)
    };
    url.map(String::from).map_err(|_| {
        format!(
            "cannot resolve module specifier `{specifier}`: it is no URL, and a relative one \
             starts with `/`, `./` or `../`"
        )
    })
}

/// What script is told of a module that did not load. The reason is the
/// embedder's: it can name where another origin's redirect led.
fn unloaded_module(url: &str) -> String {
    format!("module `{url}`: could not be loaded")
}

/// A page: one document at a time, one event loop, one net service.
pub struct Page {
    // Field order = drop order, and `impl Drop for Page` is the primary
    // guarantee rather than this ordering (ADR-0033 D4). `hooks` holds timer
    // and rAF callbacks — the only page-level JS values left — so it releases
    // first; `worlds` then destroys each world's state before its realm; every
    // world's module loader holds an `Rc<NetService>`, so `net` outlives them
    // all. `shared` deliberately holds no `JsValue` at all.
    hooks: Rc<LoopHooks>,
    /// Evaluations parked on a promise that had not settled (ADR-0034 D1).
    ///
    /// Each entry holds a `JsValue` of some world, and with it the world's whole
    /// runtime, so whatever ends a world settles these first
    /// ([`Page::fail_pending_awaits`]).
    pending_awaits: RefCell<Vec<remote::PendingAwait>>,
    /// The top-level browsing context's bindings state — `frames.main()`'s.
    ///
    /// It stays for the life of the page, unlike the windows in it: a document
    /// takes its window along when it goes (ADR-0053), so whoever needs the
    /// main world's own state asks [`Self::worlds`] for it.
    shared: Rc<oxidepage_bindings::FrameShared>,
    /// Every browsing context of this page, the top-level one first.
    frames: Rc<frame::FrameTree>,
    /// What `bindings` holds a `Weak` to for creating an `<iframe>`'s context
    /// from inside a host call (ADR-0045). Owned here so the `Weak` lives as
    /// long as the page.
    _frame_host: Rc<EnteredPageFrameHost>,
    /// Set while a browsing context is being built. A context built from a
    /// host call runs init scripts, and an `<iframe>` they insert waits for
    /// the task drain: building it then and there would announce the child
    /// to a driver before its parent.
    attaching_frame: Cell<bool>,
    /// `<iframe>`s a host call already tried to give a context ahead of the
    /// queued [`oxidepage_dom::FrameUpdate::Connected`], and whether it did.
    /// `true`: that entry owes only the initial navigation, which stays a
    /// task. `false`: refused (the frame cap), and not retried — nor
    /// re-reported — on every later host call of the task; the drain makes
    /// the one ordinary attempt.
    attached_early: RefCell<HashMap<NodeId, bool>>,
    worlds: Rc<worlds::WorldTable>,
    net: Rc<NetService>,
    net_rx: Receiver<NetEvent>,
    /// What a `Content-Disposition: attachment` navigation does (ADR-0032 D13).
    ///
    /// A `RefCell` because `Browser.setDownloadBehavior` changes it at runtime;
    /// the default is [`DownloadBehavior::Deny`].
    download_behavior: RefCell<DownloadBehavior>,
    /// Whether the last **embedder-driven** navigation ended as a download.
    ///
    /// Out-of-band, like [`Page::take_layout_abort`], and for the same reason:
    /// a download is not a failure of [`Page::navigate`] — the call did what it
    /// was asked and the current document deliberately stayed — but the CDP
    /// boundary above still has to answer Chrome's `net::ERR_ABORTED`. Set only
    /// for the link the embedder actually asked for, cleared when the next
    /// embedder navigation starts, and consumed by the read.
    embedder_navigation_was_download: Cell<bool>,
    in_flight: Cell<usize>,
    /// The scripts on their way.
    script_requests: RefCell<HashMap<RequestId, ScriptRequest>>,
    /// The `<script type=module>`s that wait for a module.
    graphs: RefCell<Vec<ModuleGraph>>,
    import_scanner: ImportScanner,
    /// What the scanner has been given, by its ticket.
    scans: RefCell<HashMap<u64, ScanFor>>,
    next_scan: Cell<u64>,
    /// The scripts that can run, in the order they came in. They run as tasks.
    ready_scripts: RefCell<VecDeque<CompletedScript>>,
    /// Those that can run when it is their turn, by their elements. The turn is
    /// for `in_order`, `deferred` or [`frame::Frame::deferred`] to say.
    ready_in_turn: RefCell<HashMap<NodeId, CompletedScript>>,
    /// The scripts with [`Turn::InOrder`], each with its document.
    in_order: RefCell<VecDeque<(NodeId, NodeId)>>,
    /// In-flight external stylesheets, keyed by request id.
    pending_sheets: RefCell<HashMap<RequestId, PendingSheet>>,
    /// The resource obtained per `<link rel=stylesheet>` node, so a `media`/
    /// `disabled` toggle re-applies from cache instead of re-fetching (and
    /// re-firing `load`) — see [`LinkSheet`].
    link_sheets: RefCell<HashMap<NodeId, LinkSheet>>,
    /// In-flight image loads, keyed by request id (Phase 6, WP-K).
    pending_images: RefCell<HashMap<RequestId, PendingImage>>,
    /// Absolute URLs already loaded or in flight, to deduplicate image loads.
    requested_images: RefCell<HashSet<String>>,
    /// Viewport-driven `<img>` loading (ADR-0014). A `Cell` because
    /// [`Page::load_deferred_images`] turns the page eager for full-page output.
    lazy_images: Cell<bool>,
    /// `<img>` elements whose load is deferred until they reach the viewport.
    ///
    /// Nodes, not URLs: `src` can change while an image waits, and a deferred
    /// URL must stay out of `requested_images` (whose insert is what marks a URL
    /// as handled) until the load actually starts.
    deferred_images: RefCell<HashSet<NodeId>>,
    /// `<img>` elements awaiting a load outcome, keyed by the absolute URL they
    /// asked for (HTML "update the image data": each fires `load` or `error`).
    ///
    /// Keyed by URL and not by request id because the image pipeline downstream
    /// of here is *entirely* URL-keyed: `requested_images` deduplicates, so a
    /// second `<img>` pointing at an already-requested URL never produces a
    /// request of its own, and would wait forever on a net event that belongs to
    /// someone else. A `Vec` per URL, so every one of those elements is served
    /// by the single load that does happen.
    image_waiters: RefCell<HashMap<String, Vec<NodeId>>>,
    /// Layout/style inputs at the last visibility scan — see
    /// [`Page::start_visible_image_loads`].
    last_lazy_scan: Cell<Option<LazyScanGate>>,
    /// In-flight `@font-face` loads, keyed by request id (Phase 7, WP-D).
    pending_fonts: RefCell<HashMap<RequestId, PendingFont>>,
    /// `(family, url)` pairs already loaded or in flight, to deduplicate font
    /// loads across rescans.
    requested_fonts: RefCell<HashSet<(String, String)>>,
    /// Style version at the last `@font-face` scan (Phase 7, WP-D).
    last_fontface_scan: Cell<u64>,
    /// `(dom.style_version(), style.version())` at the last `background-image`
    /// scan (Phase 6, WP-L). Both counters matter — see
    /// [`Page::start_background_image_loads`].
    last_bg_scan: Cell<(u64, u64)>,
    /// `(dom.structure_version(), dom.style_version())` at the last
    /// inline-`<svg>` rasterization scan. Both counters matter — see
    /// [`Page::rasterize_inline_svgs`].
    last_inline_svg_scan: Cell<(u64, u64, u64)>,
    /// The scripts of the top-level document with [`Turn::AfterTheParse`] that
    /// have not run.
    deferred: RefCell<VecDeque<NodeId>>,
    /// `Cell`, not `bool`, so `load_document` can take `&self` — which is what
    /// lets the event loop drive a navigation (ADR-0022).
    load_fired: Cell<bool>,
    /// Set while the event loop owes the top-level document its `load`
    /// ([`WaitUntil::DomContentLoaded`]). See [`Page::complete_load`].
    owed_load: Cell<Option<OwedLoad>>,
    /// Called when the navigation the embedder asked for commits
    /// ([`Page::telling_commit`]).
    on_commit: Cell<Option<Box<dyn FnOnce()>>>,
    /// Whether the `NetworkIdle` milestone has been recorded for the current
    /// document. `settle` reaches idle on *every* call — each `eval`,
    /// `dispatch_mouse`, `dispatch_key` — and a milestone is a milestone of one
    /// navigation, not of one call.
    network_idle_recorded: Cell<bool>,
    /// Since when a loaded document has had no request in flight, while that
    /// milestone is still to come ([`Page::note_quiet_network`]).
    network_quiet_since: Cell<Option<Instant>>,
    /// Set for the whole of a document load or a chain of navigations.
    ///
    /// This is the single thing standing between a nested `load_document` and a
    /// `BorrowMutError`: `load_document` runs the event loop internally (script
    /// tasks, subresource waits), and a script that navigates from there would
    /// otherwise re-enter `load_document` *under* the borrows the outer one
    /// holds. Guarded, the request simply stays queued until the outer
    /// `run_navigation` loop picks it up.
    navigating: Cell<bool>,
    /// The navigation milestone stream, drained by
    /// [`Page::drain_navigation_events`].
    navigation_events: RefCell<VecDeque<NavigationEvent>>,
    /// Browsing contexts appearing and going away, buffered for a pull-API
    /// embedder exactly as navigation events are.
    frame_events: RefCell<VecDeque<FrameEvent>>,
    /// Current viewport, retained so a navigation can rebuild the style/layout
    /// engines for the fresh document.
    viewport: Cell<Viewport>,
    /// Cached display list + paint stamp (Phase 6, ADR-0007 D6).
    render: render::RenderState,
    /// Earliest time the next rendering opportunity may run (16 ms cadence).
    next_render_at: Cell<Instant>,
    /// What time it is for CSS animations and transitions.
    animations: animations::AnimationClock,
    /// Per-task wall-clock budget enforced through the realm's interrupt.
    script_budget: Rc<ScriptBudget>,
    /// Per-flush wall-clock budget for layout, the Rust-side twin of
    /// [`Self::script_budget`] (ADR-0037). A `Cell` because a driver can
    /// change it between flushes.
    layout_budget: Cell<Duration>,
    /// Why the last flush ended without a layout, until someone takes it.
    ///
    /// Overwritten in full by every flush — `None` on success — so a stale
    /// abort can never fail an unrelated later capture (ADR-0037 D7).
    layout_aborted: Cell<Option<oxidepage_layout::LayoutAborted>>,
    /// The realm limits every world of this page is built with.
    ///
    /// Kept because an isolated world is built *later*, from a driver command,
    /// and must be held to the same caps: an embedder that set `memory_limit`
    /// to contain a hostile page would otherwise have that cap apply to the
    /// main world alone, and `MAX_WORLDS` uncapped runtimes beside it.
    realm_options: RealmOptions,
    /// The embedder's command port, installed by [`Page::run_command_loop`].
    ///
    /// `None` for a page an embedder drives directly (the CLI, every test in
    /// this crate), and then every wait point behaves exactly as it did before
    /// the port existed.
    cmd_rx: RefCell<Option<Receiver<PageJob>>>,
    /// Jobs received at a wait point the page could not safely run them at.
    /// Drained as a task source at the top of the loop (ADR-0027 D3).
    pending_jobs: RefCell<VecDeque<PageJob>>,
    /// Set by a control job asking the loop to stop.
    closing: Cell<bool>,
    /// Set while the driver is holding the page suspended: ordinary jobs
    /// accumulate in `pending_jobs` and only control jobs run (ADR-0027 D10).
    suspended: Cell<bool>,
    /// Set while an ordinary job is on the stack. A job is allowed to drive the
    /// loop (`settle`, `navigate`), and that re-enters the drain — without this
    /// the next queued job would run *underneath* the current one, breaking
    /// their FIFO order and letting it observe borrows the outer job holds.
    /// Control jobs deliberately ignore this: an answer to a dialog, or a
    /// close, has to get through a page that is busy.
    in_job: Cell<bool>,
    /// Event-loop counters (see [`LoopStats`]).
    stats: Cell<LoopStats>,
    /// Nudges the event loop from another OS thread.
    ///
    /// A task source whose producer is not this thread — today only a sibling
    /// page's `storage` write — must have a way to *wake* the loop, not just
    /// leave work behind. An idle page parks indefinitely in
    /// [`Page::wait_for_work`], so a queue push that signals nothing is a
    /// notification that arrives only if something unrelated happens to wake
    /// the page. The sender is handed to those producers; the receiver joins
    /// the `Select`.
    wake_tx: Sender<()>,
    wake_rx: Receiver<()>,
    /// Storage writes made by *other* pages of this browsing context, queued
    /// from their threads and dispatched as `storage` events on this one
    /// (ADR-0027 D13).
    ///
    /// A `Mutex`, not a `RefCell`: the producer is another OS thread. It is
    /// only ever locked to push or to take the whole queue, never across a
    /// dispatch, so a `storage` listener that writes cannot deadlock. Bounded
    /// by [`MAX_STORAGE_EVENTS`], dropping the oldest.
    storage_events: Arc<Mutex<VecDeque<StorageNotification>>>,
    /// This page's subscriptions, kept so they can be dropped on navigation
    /// when the document's origin — and so its areas — change.
    storage_subs: RefCell<Vec<(SharedStorage, StorageSubscriber)>>,
    /// The storage key the current subscriptions were taken for.
    ///
    /// Named `_cache` to keep it distinguishable from the `storage_origin()`
    /// method, which recomputes the *live* key: they are used a line apart in
    /// `follow_storage_origin`, and both forms type-check in most positions.
    storage_origin_cache: RefCell<String>,
    /// `backendNodeId` ↔ [`NodeId`], for drivers that name nodes over a wire
    /// (ADR-0031 D1).
    ///
    /// Lives here and not on [`WorldState`] because it holds plain data:
    /// `ObjectStore` is on `WorldState` only because its `JsValue`s are `!Send`
    /// and must drop before the realm, and that argument does not transfer.
    /// `bindings` never reads this table and should not learn about it.
    node_handles: RefCell<node_handle::NodeHandleStore>,
}

/// One execution world, as an embedder sees it (ADR-0033 D10).
///
/// Carries the monotonic `context_id`, **not** the internal `WorldId`: a
/// `WorldId` is reused when a world is rebuilt at a commit, so a stale one
/// would silently name a live world, where a stale `context_id` is a clean
/// "no such context".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorldInfo {
    /// `""` for the main world; a driver's chosen name otherwise.
    pub name: String,
    pub context_id: u64,
    /// True for the page's own world (CDP's `auxData.isDefault`).
    pub is_default: bool,
    /// The browsing context this world belongs to. A world is per (frame, name)
    /// — the same `worldName` in two frames is two realms (ADR-0035 D3) — so a
    /// consumer announcing a context has to say *which* frame it is in, or a
    /// driver files a child frame's utility world under the top frame and then
    /// waits forever for the one it asked for.
    pub frame: oxidepage_base::FrameId,
}

scoped_tls::scoped_thread_local! {
    /// The page whose JS is running on this thread, set for the extent of
    /// every [`Page::with_cx`] / [`Page::with_cx_in`] (ADR-0045).
    ///
    /// Scoped, so it can hold a plain `&Page`: it is set only while that
    /// borrow is live, and nothing can read it after. A host call that needs
    /// the page itself — today only to create an `<iframe>`'s browsing
    /// context — finds it here; `bindings` never sees the type.
    static ENTERED_PAGE: Page
}

/// The [`oxidepage_bindings::FrameHost`] a page registers. Stateless: the page
/// it acts on is whichever one is inside JS on this thread, and when none is
/// (a host call reached some other way) the request is dropped and the queued
/// update creates the context a turn later, as it always did.
struct EnteredPageFrameHost;

impl oxidepage_bindings::FrameHost for EnteredPageFrameHost {
    fn attach_connected_frames(&self) {
        if ENTERED_PAGE.is_set() {
            ENTERED_PAGE.with(Page::attach_connected_frames_now);
        }
    }
}

impl Drop for Page {
    /// Releases every JS value while the runtime that owns it is still alive.
    ///
    /// This is the primary drop-order guarantee, not the field order above: a
    /// value left somewhere keeps its runtime, with everything in it, for as
    /// long as it is left there (ADR-0053 D4), and the owners are spread across
    /// `Page`, `WorldTable` and `World`.
    /// `dropping_a_page_with_live_worlds_is_clean` counts what remains.
    fn drop(&mut self) {
        // The workers first: what their threads still send would otherwise
        // find a page half taken apart.
        self.hooks.workers.shut_down();
        // 0. Promises a deferred `awaitPromise` is parked on (ADR-0034 D1).
        //    Nobody is left to answer.
        self.pending_awaits.borrow_mut().clear();
        // 1. Page-level JS: timer callbacks and their arguments, rAF
        //    callbacks. `LoopHooks` is the only page-level owner left, and
        //    every value it holds belongs to some world's runtime.
        self.hooks.clear_js();
        // 2. Each world's state before its realm, newest world first.
        self.worlds.teardown();
    }
}

/// A bare realm for one world, held to the page's own `limits`: an embedder that
/// capped the heap to contain a hostile page meant the page, and neither a frame
/// nor a world a driver adds later may be the way out of that.
///
/// Every world is a runtime of its own (ADR-0033 D1), so what the page has one of
/// per runtime is set up here, for each: the interrupt over the one
/// [`ScriptBudget`], so that a task that crosses worlds keeps one deadline.
fn new_realm(limits: RealmOptions, budget: &Rc<ScriptBudget>) -> Result<QuickJsRealm, JsError> {
    let realm = QuickJsEngine.new_realm(limits)?;
    let budget = Rc::clone(budget);
    realm.set_interrupt(Some(Box::new(move || budget.expired())));
    Ok(realm)
}

impl Page {
    /// A page over an empty document (`about:blank`).
    pub fn new(options: PageOptions) -> Result<Self, JsError> {
        let PageOptions {
            realm: realm_options,
            url,
            policy,
            viewport,
            navigator,
            screen,
            script_budget,
            layout_budget,
            lazy_images,
            whole_document_visible,
            dialog_handler,
            open_window_handler,
            local_storage,
            net: shared_net,
            download_path,
        } = options;
        let viewport = viewport.unwrap_or_default();
        let screen = screen.unwrap_or_else(|| ScreenProfile::from_viewport(viewport));
        navigator.validate()?;
        screen.validate()?;
        let request_defaults = oxidepage_net::RequestDefaults::new(
            &navigator.user_agent,
            &navigator.accept_language(),
        )
        .map_err(|error| JsError::Engine(error.to_string()))?;
        let navigator_data = navigator.bindings_data();
        let screen_data = screen.bindings_data();

        // A world's native-stack budget is ours, not QuickJS's 1 MiB default:
        // `MAX_WORLD_DEPTH` of them must fit one page thread (ADR-0033 D2).
        let realm_options = RealmOptions {
            max_stack_size: realm_options
                .max_stack_size
                .or(Some(worlds::WORLD_STACK_BYTES)),
            ..realm_options
        };
        let script_budget = Rc::new(ScriptBudget::new(
            script_budget.unwrap_or(DEFAULT_SCRIPT_BUDGET),
        ));
        let mut tree = DomTree::new();
        if let Some(url) = url {
            tree.set_document_url(url);
        }
        let dom = Rc::new(RefCell::new(tree));
        let hooks = Rc::new(LoopHooks {
            script_budget: Rc::clone(&script_budget),
            ..LoopHooks::default()
        });
        *hooks.dialog_handler.borrow_mut() = dialog_handler;
        *hooks.open_window_handler.borrow_mut() = open_window_handler;
        if let Some(local_storage) = local_storage {
            *hooks.local_storage.borrow_mut() = local_storage;
        }
        // A shared pool carries its own policy (its client's SSRF connector is
        // bound to it), so `options.policy` only applies to a private stack.
        let (net, net_rx) = match shared_net {
            Some(config) => NetService::with_shared(config, request_defaults),
            None => NetService::new_with_defaults(policy.unwrap_or_default(), request_defaults)
                .map_err(|e| JsError::Engine(e.to_string()))?,
        };
        let net = Rc::new(net);
        hooks.set_net(Rc::clone(&net));
        let main_document = dom.borrow().document();
        let shared = oxidepage_bindings::install_frame(
            oxidepage_bindings::PageGlobal::new(),
            oxidepage_base::MAIN_FRAME,
            main_document,
            dom,
            Rc::clone(&hooks) as Rc<dyn HostHooks>,
            viewport,
            navigator_data,
            screen_data,
        );
        let realm = new_realm(realm_options, &script_budget)?;
        let state =
            oxidepage_bindings::install_world(&realm, &shared, MAIN_WORLD, "", RealmGroup::new())?;
        shared.global.register_frame(main_document, &shared);
        let frames = Rc::new(frame::FrameTree::new(Rc::clone(&shared)));
        let world_table = Rc::new(worlds::WorldTable::new());
        let modules = ModuleLoader::install(&realm, &hooks, &net, &shared);
        let main = oxidepage_base::MAIN_FRAME;
        world_table.push(MAIN_WORLD, main, "", realm, modules, state);
        // The hop a host callback in one world uses to reach another. Weak, so
        // the `Page -> WorldTable -> realm -> WorldState -> FrameShared` chain
        // stays acyclic and every runtime is freed on drop.
        shared
            .global
            .set_world_enter(Rc::downgrade(&world_table) as std::rc::Weak<dyn WorldEnter>);
        let frame_host = Rc::new(EnteredPageFrameHost);
        shared.global.set_frame_host(
            Rc::downgrade(&frame_host) as std::rc::Weak<dyn oxidepage_bindings::FrameHost>
        );
        shared.set_whole_document_visible(whole_document_visible);
        hooks.adopt_time_origin(shared.time_origin());

        // Resource Timing (ADR-0044): each completed fetch goes to the context
        // that started it. Every subresource fetch names its context, so an
        // untagged request is the top-level document's own (its deferred
        // module scripts); one whose context has since been detached is
        // dropped with it.
        // **Weak**: `net` outlives the frame table in drop order.
        {
            let frames = Rc::downgrade(&frames);
            let workers = Rc::downgrade(&hooks.workers);
            net.set_timing_sink(Some(Rc::new(move |id, entry, frame| {
                let (Some(frames), Some(workers)) = (frames.upgrade(), workers.upgrade()) else {
                    return;
                };
                // A worker's request names the frame it belongs to, but its
                // timeline is the worker's own.
                let Some(entry) = workers.route_timing(id, entry) else {
                    return;
                };
                if let Some(target) = frames.get(frame.unwrap_or(oxidepage_base::MAIN_FRAME)) {
                    target.shared().push_resource_timing(entry);
                }
            })));
        }
        // Capacity 1: this is a level trigger ("there is cross-thread work"),
        // not a queue. A second nudge before the loop drains is redundant, and
        // dropping it is what keeps a chatty sibling from growing anything.
        let (wake_tx, wake_rx) = crossbeam_channel::bounded(1);
        let page = Self {
            hooks,
            pending_awaits: RefCell::new(Vec::new()),
            shared,
            frames,
            _frame_host: frame_host,
            attaching_frame: Cell::new(false),
            attached_early: RefCell::new(HashMap::new()),
            worlds: world_table,
            net,
            net_rx,
            download_behavior: RefCell::new(match download_path {
                Some(path) => DownloadBehavior::Allow(path),
                None => DownloadBehavior::Deny,
            }),
            embedder_navigation_was_download: Cell::new(false),
            in_flight: Cell::new(0),
            script_requests: RefCell::new(HashMap::new()),
            graphs: RefCell::new(Vec::new()),
            import_scanner: ImportScanner::new(realm_options),
            scans: RefCell::new(HashMap::new()),
            next_scan: Cell::new(0),
            ready_scripts: RefCell::new(VecDeque::new()),
            ready_in_turn: RefCell::new(HashMap::new()),
            in_order: RefCell::new(VecDeque::new()),
            pending_sheets: RefCell::new(HashMap::new()),
            link_sheets: RefCell::new(HashMap::new()),
            pending_images: RefCell::new(HashMap::new()),
            requested_images: RefCell::new(HashSet::new()),
            lazy_images: Cell::new(lazy_images),
            deferred_images: RefCell::new(HashSet::new()),
            image_waiters: RefCell::new(HashMap::new()),
            last_lazy_scan: Cell::new(None),
            pending_fonts: RefCell::new(HashMap::new()),
            requested_fonts: RefCell::new(HashSet::new()),
            last_fontface_scan: Cell::new(u64::MAX),
            last_bg_scan: Cell::new((u64::MAX, u64::MAX)),
            last_inline_svg_scan: Cell::new((u64::MAX, u64::MAX, u64::MAX)),
            deferred: RefCell::new(VecDeque::new()),
            load_fired: Cell::new(false),
            owed_load: Cell::new(None),
            on_commit: Cell::new(None),
            network_idle_recorded: Cell::new(false),
            network_quiet_since: Cell::new(None),
            navigating: Cell::new(false),
            navigation_events: RefCell::new(VecDeque::new()),
            frame_events: RefCell::new(VecDeque::new()),
            viewport: Cell::new(viewport),
            render: render::RenderState::default(),
            next_render_at: Cell::new(Instant::now()),
            animations: animations::AnimationClock::new(),
            script_budget,
            layout_budget: Cell::new(layout_budget.unwrap_or(DEFAULT_LAYOUT_BUDGET)),
            layout_aborted: Cell::new(None),
            realm_options,
            cmd_rx: RefCell::new(None),
            pending_jobs: RefCell::new(VecDeque::new()),
            closing: Cell::new(false),
            suspended: Cell::new(false),
            in_job: Cell::new(false),
            stats: Cell::new(LoopStats::default()),
            wake_tx,
            wake_rx,
            storage_events: Arc::new(Mutex::new(VecDeque::new())),
            storage_subs: RefCell::new(Vec::new()),
            storage_origin_cache: RefCell::new(String::new()),
            node_handles: RefCell::new(node_handle::NodeHandleStore::default()),
        };
        // The initial document's areas. `install_storage` already resolved the
        // same two areas for the wrappers; this takes the subscriptions that
        // turn a sibling's write into a `storage` event here.
        *page.storage_origin_cache.borrow_mut() = page.storage_origin();
        page.resubscribe_storage();
        // The top frame's engine was built by `bindings`, like every nested
        // one; hand it the budget before any script can reach it.
        page.shared
            .layout
            .borrow_mut()
            .set_budget(page.layout_budget.get());
        Ok(page)
    }

    /// Loads an in-memory HTML document as the current document (the document
    /// URL is whatever was configured). Scripts run per the Phase 3 timing
    /// rules; external references resolve against the document URL and load
    /// over the net stack.
    ///
    /// A script in the loaded document may navigate; that navigation is chained
    /// off this call, exactly as it would be off a `navigate`.
    pub fn load_html(&self, html: &str) -> Result<(), JsError> {
        // A suspended page does not load, and this path does not go through
        // `run_navigation` where that guard lives (ADR-0034 D3). Without it
        // `PageHandle::set_content` on a paused target parses the document,
        // runs its inline scripts and reports success having awaited neither
        // stylesheets nor subresources — `wait_until` returns instantly while
        // suspended. Queued instead, and performed on resume.
        if self.suspended.get() {
            self.shared.queue_embedder_document(html.to_owned());
            return Ok(());
        }
        // An embedder replacing the content is a navigation in every way that
        // matters: fresh globals, fresh context ids, dead handles (ADR-0033
        // D9). Only `document.open()` keeps its `Window`, and only because
        // HTML says so.
        self.commit_replacement_document(
            html,
            WaitUntil::Load,
            /* preserve_contexts */ false,
        )?;
        self.run_chained_navigations(WaitUntil::Load);
        Ok(())
    }

    /// Replaces the document in place, keeping the URL and the history entry.
    ///
    /// The one path for "new markup, same URL": [`Page::load_html`], a
    /// `javascript:` URL that made a document, and the script-created parser's
    /// `document.close()` (ADR-0034 D2). It records
    /// `Started`/`Committed` like any other commit, which is what a driver
    /// waiting on `Page.frameNavigated` and `Page.lifecycleEvent { load }`
    /// keys off — `load_html` recorded neither before, so an embedder's
    /// `set_content` looked to CDP like nothing had happened at all.
    fn commit_replacement_document(
        &self,
        html: &str,
        wait_until: WaitUntil,
        preserve_contexts: bool,
    ) -> Result<(), JsError> {
        let window = if preserve_contexts {
            None
        } else {
            Some(self.new_realm()?)
        };
        let url = self.shared.dom.borrow().document_url().to_owned();
        self.record_navigation_with(NavigationEventKind::Started, &url, None, preserve_contexts);
        self.commit_history(url.clone(), HistoryTarget::Replace);
        self.record_navigation_with(
            NavigationEventKind::Committed,
            &url,
            None,
            preserve_contexts,
        );
        if !preserve_contexts {
            // The embedder's markup came with no response.
            self.shared.set_last_modified(None);
        }
        self.load_document(html, window, wait_until)
    }

    /// Navigates to `url`: fetches the document over the net stack (SSRF- and
    /// policy-checked), decodes it, and loads it. The document URL becomes
    /// the final (post-redirect) URL.
    ///
    /// A network or policy failure on **this** URL is an `Err` — an embedder
    /// asked for it and needs to hear that it did not load. A *script*-initiated
    /// navigation that fails keeps the current document instead, which is what
    /// browsers do; see [`Page::run_navigation`]. That covers the navigations
    /// this one chains into: once a document has committed, where its script
    /// goes next is no longer the answer to this call, whether it fails or
    /// turns out to be a download (ADR-0032 D13a).
    pub fn navigate(&self, url: &str, wait_until: WaitUntil) -> Result<(), JsError> {
        self.navigate_for(None, url, wait_until)
    }

    /// [`Page::navigate`] on behalf of a document of another page: the one that
    /// opened this page with `window.open` or a `target=_blank` link, or that
    /// set the `location` of the proxy it got back.
    ///
    /// The request is that document's, not the embedder's (ADR-0047), so it has
    /// a `Referer` and leaves another site's `SameSite=Strict` cookies behind.
    pub fn navigate_for(
        &self,
        initiator: Option<Initiator>,
        url: &str,
        wait_until: WaitUntil,
    ) -> Result<(), JsError> {
        let url = self.resolve_against_document(url);
        self.run_navigation(
            PendingNavigation::Load {
                url,
                replace: false,
                body: None,
                reload: false,
                download: None,
                initiator,
            },
            wait_until,
            /* embedder */ true,
        )
    }

    /// Runs `navigate`, and calls `tell` if the navigation it asks for replaces
    /// the document, before any of the new one is parsed.
    ///
    /// For a driver on another thread, which should not have to wait for a load
    /// to learn that its navigation worked. A navigation that ends in any other
    /// way (it failed, became a download, stayed in the document or was put off
    /// by a suspended page) is answered by `navigate` returning, and what the
    /// new document goes on to by itself was not asked for here.
    ///
    /// `tell` runs in the middle of the navigation, so it must not touch the
    /// page: it is there to send a message.
    pub fn telling_commit<R>(
        &self,
        tell: impl FnOnce() + 'static,
        navigate: impl FnOnce(&Self) -> R,
    ) -> R {
        self.on_commit.set(Some(Box::new(tell)));
        let result = navigate(self);
        self.on_commit.set(None);
        result
    }

    /// Reloads the current document, bypassing the HTTP cache.
    ///
    /// The session-history entry is *replaced*, not pushed: a reload does not
    /// add to the back stack. This is CDP's `Page.reload`.
    ///
    /// It asks again for whoever asked first, so a document another site led to
    /// does not gain the `SameSite=Strict` cookies it was loaded without.
    pub fn reload(&self, wait_until: WaitUntil) -> Result<(), JsError> {
        let url = self.shared.dom.borrow().document_url().to_owned();
        let initiator = {
            let history = self.shared.history();
            history.current().and_then(|entry| entry.initiator.clone())
        };
        self.run_navigation(
            PendingNavigation::Load {
                url,
                replace: true,
                body: None,
                reload: true,
                download: None,
                initiator,
            },
            wait_until,
            /* embedder */ true,
        )
    }

    /// Registers a script to run at the start of every new document,
    /// returning its identifier. CDP's
    /// `Page.addScriptToEvaluateOnNewDocument`.
    pub fn add_init_script(&self, source: &str) -> u64 {
        let id = self.shared.global.next_init_script.get() + 1;
        self.shared.global.next_init_script.set(id);
        self.shared
            .global
            .init_scripts
            .borrow_mut()
            .push(oxidepage_bindings::InitScript {
                id,
                source: source.to_owned(),
                world: None,
            });
        id
    }

    /// Registers an init script for one world, or the main world when `world`
    /// is `None` (CDP's `Page.addScriptToEvaluateOnNewDocument { worldName }`).
    ///
    /// Naming a world that does not exist creates it, because a driver may send
    /// this before any `createIsolatedWorld`.
    pub fn add_init_script_for(&self, source: &str, world: Option<&str>) -> u64 {
        if let Some(name) = world
            && !name.is_empty()
            && let Err(error) = self.create_isolated_world(name)
        {
            self.hooks
                .report_resource_error(format!("could not create world {name:?}: {error}"));
        }
        let id = self.shared.global.next_init_script.get() + 1;
        self.shared.global.next_init_script.set(id);
        self.shared
            .global
            .init_scripts
            .borrow_mut()
            .push(oxidepage_bindings::InitScript {
                id,
                source: source.to_owned(),
                world: world.filter(|n| !n.is_empty()).map(str::to_owned),
            });
        id
    }

    /// Removes an init script. `false` if no script has that id.
    pub fn remove_init_script(&self, id: u64) -> bool {
        let mut scripts = self.shared.global.init_scripts.borrow_mut();
        let before = scripts.len();
        scripts.retain(|script| script.id != id);
        scripts.len() != before
    }

    /// Runs every registered init script against the top-level frame's fresh
    /// document.
    fn run_init_scripts(&self) {
        self.ensure_init_script_worlds(oxidepage_base::MAIN_FRAME);
        self.run_init_scripts_in(oxidepage_base::MAIN_FRAME);
    }

    /// Creates the worlds the registered init scripts name, in `frame`.
    ///
    /// **Every frame, not only the top one.** `Page.addScriptToEvaluateOnNewDocument`
    /// with a `worldName` is a standing order: the world it names must exist in
    /// each frame at each of that frame's commits, because a driver evaluates a
    /// locator in a utility world *of the frame the locator is in*. Playwright
    /// creates the top frame's world explicitly (its document predates the
    /// registration) and then waits for every other frame's to be announced —
    /// so a child frame that never gets one leaves `frameLocator()` hanging
    /// until its own timeout, with every other frame API working.
    ///
    /// Idempotent: `create_isolated_world_in` returns the existing world.
    fn ensure_init_script_worlds(&self, frame: oxidepage_base::FrameId) {
        let names: Vec<String> = {
            let scripts = self.shared.global.init_scripts.borrow();
            // Registration order, deduplicated. `Vec::dedup` alone collapses
            // only *consecutive* duplicates, so `["util", "probe", "util"]`
            // came out unchanged; a set keeps the first occurrence of each name
            // without disturbing the order the driver registered them in.
            let mut seen = std::collections::HashSet::new();
            scripts
                .iter()
                .filter_map(|script| script.world.clone())
                .filter(|name| !name.is_empty())
                .filter(|name| seen.insert(name.clone()))
                .collect()
        };
        for name in names {
            if let Err(error) = self.create_isolated_world_in(frame, &name) {
                self.hooks
                    .report_resource_error(format!("init script world {name:?}: {error}"));
            }
        }
    }

    /// Runs every registered init script against one frame's current document.
    ///
    /// A script that throws is *reported and skipped*, not propagated: one bad
    /// init script must not stop the document from loading, and it must not
    /// stop the others from running either.
    fn run_init_scripts_in(&self, frame: oxidepage_base::FrameId) {
        let default_world = match self.frames.get(frame) {
            Some(frame) => frame.shared().default_world(),
            None => return,
        };
        let scripts: Vec<oxidepage_bindings::InitScript> =
            self.shared.global.init_scripts.borrow().clone();
        for script in scripts {
            // Routed to its own world: a `worldName` init script is the
            // driver's own code and must not run against page globals. The
            // lookup is scoped to `frame`, because the same name in two frames
            // is two realms (ADR-0035 D3).
            let world = match script.world.as_deref() {
                None | Some("") => Some(default_world),
                Some(name) => self.worlds.by_name(frame, name).map(|world| world.id),
            };
            let Some(world) = world else {
                self.hooks.report_resource_error(format!(
                    "init script names world {:?}, which does not exist",
                    script.world.unwrap_or_default()
                ));
                continue;
            };
            self.with_cx_in(world, |cx| {
                if let Err(error) = cx.scope.eval(&script.source, "oxidepage:initScript") {
                    report_own_script(cx, &error, "oxidepage:initScript");
                }
            });
        }
    }

    /// Bytes the JavaScript heap is currently using.
    ///
    /// Straight from the engine, not an estimate: `Performance.getMetrics`
    /// reports it as `JSHeapUsedSize`, and a driver watching for a leak needs
    /// the real number or none at all.
    #[must_use]
    pub fn js_heap_used(&self) -> i64 {
        // Summed across runtimes, each with a heap that the worlds in it share:
        // a driver watching `JSHeapUsedSize` for a leak needs the page total or
        // none at all.
        self.worlds
            .one_per_runtime()
            .iter()
            .map(|w| w.realm().memory_used())
            .sum()
    }

    /// The retained body of a completed request, and whether it is text.
    ///
    /// `false` means the bytes are not valid text and a caller putting them in
    /// a JSON string must base64-encode first. Backs CDP's
    /// `Network.getResponseBody`.
    #[must_use]
    pub fn response_body(&self, id: oxidepage_net::RequestId) -> Option<(Vec<u8>, bool)> {
        self.net.response_body(id)
    }

    /// Cancels every navigation that has been queued and not yet performed,
    /// returning how many were dropped. CDP's `Page.stopLoading`.
    ///
    /// **What it cannot do**, and the reason is structural: a document fetch
    /// already in flight is not interruptible from here. The page thread is
    /// *inside* that fetch and services no ordinary job until it returns
    /// (ADR-0027 D3), so this command cannot even run while the load it would
    /// cancel is happening. It stops what is queued, which is what a
    /// `stopLoading` sent between navigations means.
    pub fn stop_loading(&self) -> usize {
        self.shared.clear_pending_navigations()
    }

    /// A snapshot of every browsing context of this page, **parents before
    /// their children** (ADR-0035).
    ///
    /// A snapshot rather than a live handle: the caller is the protocol layer,
    /// which needs plain data it can map onto its own opaque ids, and a `Frame`
    /// is `pub(crate)` for the same reason the world table is — nothing above
    /// `page` should be able to reach into a browsing context.
    #[must_use]
    pub fn frame_tree(&self) -> Vec<FrameInfo> {
        let dom = self.shared.dom.borrow();
        self.frames
            .pre_order()
            .into_iter()
            .map(|frame| FrameInfo {
                id: frame.shared().frame(),
                parent: frame.shared().parent_frame(),
                url: dom.document_url_of(frame.document()).to_owned(),
                owner: frame.owner(),
                context_id: self
                    .worlds
                    .get(frame.shared().default_world())
                    .and_then(|world| world.state())
                    .map(|state| state.context_id),
            })
            .collect()
    }

    /// A backend handle for the `<iframe>` embedding `frame`.
    ///
    /// Minted on demand rather than carried in [`Self::frame_tree`]: a handle
    /// pins its node, and a snapshot that minted one per frame on every read
    /// would pin every `<iframe>` of the page for the life of the driver.
    #[must_use]
    pub fn frame_owner_handle(&self, frame: oxidepage_base::FrameId) -> Option<u64> {
        let owner = self.frames.get(frame)?.owner()?;
        self.node_handle(owner).ok()
    }

    /// The top-level context's session history, as an owned snapshot.
    ///
    /// Owned rather than borrowed because the caller is on another thread: the
    /// entry list lives behind a `RefCell` on the page thread's `FrameShared`,
    /// and a `Ref` into it could not cross. Only the URLs do — a driver's
    /// `Page.getNavigationHistory` needs nothing else, and the serialized
    /// `pushState` payload is this page's business.
    #[must_use]
    pub fn navigation_history(&self) -> NavigationHistory {
        let history = self.shared.history();
        NavigationHistory {
            current_index: history.index(),
            entries: (0..history.len())
                .filter_map(|index| history.entry(index))
                .map(|entry| HistoryEntryInfo {
                    url: entry.url.clone(),
                })
                .collect(),
        }
    }

    /// Traverses to an absolute session-history index. CDP's
    /// `Page.navigateToHistoryEntry`.
    ///
    /// Expressed as a delta internally because that is what the traversal path
    /// takes, and what decides whether the move needs a document load at all.
    /// An out-of-range index is a silent no-op, matching `history.go`.
    pub fn navigate_to_history_entry(
        &self,
        index: usize,
        wait_until: WaitUntil,
    ) -> Result<(), JsError> {
        let delta = {
            let history = self.shared.history();
            if index >= history.len() {
                return Ok(());
            }
            let (Ok(target), Ok(current)) = (i64::try_from(index), i64::try_from(history.index()))
            else {
                return Ok(());
            };
            match i32::try_from(target - current) {
                Ok(delta) => delta,
                Err(_) => return Ok(()),
            }
        };
        if delta == 0 {
            return Ok(());
        }
        self.run_navigation(
            PendingNavigation::Traverse { delta },
            wait_until,
            /* embedder */ true,
        )
    }

    /// Synthesizes one trusted mouse event at viewport CSS coordinates
    /// `(x, y)`, with everything a browser produces around it: the
    /// `mouseover`/`mouseenter` chain on a move, the focus transfer and
    /// `:active` state on a press, and the activation behavior — following a
    /// link, submitting a form — on the resulting `click`.
    ///
    /// Layout is flushed first, because hit testing needs boxes. The whole
    /// sequence runs inside one JS entry, and a navigation it queued is
    /// performed before this returns ([`Page::finish_input`]).
    ///
    /// This is the shape CDP's `Input.dispatchMouseEvent` maps onto one-to-one.
    pub fn dispatch_mouse(&self, input: oxidepage_bindings::MouseInput) {
        self.flush_layout();
        // Which browsing context the point lands in, and where inside it
        // (ADR-0035 D8). Resolved first, in the page's own world, because the
        // dispatch has to happen in **that frame's** world: finding the right
        // node and firing into the embedder's realm reaches listeners the page
        // never registered, so the event silently does not arrive.
        let (frame, input) = self
            .with_cx(|cx| oxidepage_bindings::resolve_input_frame(cx, input.x, input.y))
            .map_or((None, input), |(frame, x, y)| {
                (
                    Some(frame),
                    oxidepage_bindings::MouseInput { x, y, ..input },
                )
            });
        let world = frame
            .and_then(|frame| self.frames.get(frame))
            .map(|frame| frame.shared().default_world());
        let result = match world {
            Some(world) if world != MAIN_WORLD => self
                .with_cx_in(world, |cx| {
                    oxidepage_bindings::imp_dispatch_mouse(cx, input)
                })
                .unwrap_or(Ok(())),
            _ => self.with_cx(|cx| oxidepage_bindings::imp_dispatch_mouse(cx, input)),
        };
        if let Err(throw) = result {
            report_throw(&self.hooks, throw);
        }
        self.finish_input();
    }

    /// Synthesizes one trusted key event at the focused element (or the body).
    ///
    /// A `keydown` that is not cancelled runs the key's default action, which
    /// is where typing actually happens: `beforeinput` → mutate the value →
    /// `input`. `change` is deliberately **not** fired here — a text control
    /// fires it on blur, and only when the value differs from the one it had
    /// when focus arrived.
    ///
    /// `Enter` submits the form, `Escape` blurs, `Tab` moves sequential focus.
    ///
    /// Delivered into the world of the frame that holds the focus, not the
    /// page's own: focus is one page-wide slot but a listener lives in the
    /// realm that registered it, so typing into an `<input>` inside an iframe
    /// has to arrive there (ADR-0035 D8).
    pub fn dispatch_key(&self, input: oxidepage_bindings::KeyInput<'_>) {
        self.flush_layout();
        let world = self
            .shared
            .dom
            .borrow()
            .focused()
            .map_or(MAIN_WORLD, |focused| self.world_of_node(focused));
        let result = self
            .with_cx_in(world, |cx| oxidepage_bindings::imp_dispatch_key(cx, input))
            .unwrap_or(Ok(()));
        if let Err(throw) = result {
            report_throw(&self.hooks, throw);
        }
        self.finish_input();
    }

    /// Inserts text at the caret as a single edit, with no key events — a paste
    /// or an IME commit, which is what CDP's `Input.insertText` means.
    pub fn insert_text(&self, text: &str) {
        self.flush_layout();
        let world = self
            .shared
            .dom
            .borrow()
            .focused()
            .map_or(MAIN_WORLD, |focused| self.world_of_node(focused));
        let result = self
            .with_cx_in(world, |cx| oxidepage_bindings::imp_insert_text(cx, text))
            .unwrap_or(Ok(()));
        if let Err(throw) = result {
            report_throw(&self.hooks, throw);
        }
        self.finish_input();
    }

    /// Synthesizes a wheel tick at viewport CSS coordinates `(x, y)`.
    ///
    /// The `wheel` event is cancelable and is respected: a carousel or modal
    /// that calls `preventDefault()` to trap scrolling actually traps it.
    /// Otherwise the nearest scrollable ancestor that *can* move in that
    /// direction scrolls, so a wheel over a bottomed-out inner panel scrolls
    /// the page.
    pub fn dispatch_wheel(&self, input: oxidepage_bindings::WheelInput) {
        self.flush_layout();
        // Routed to the browsing context under the point, exactly as
        // `dispatch_mouse` is and for the same reason (ADR-0035 D8): a tick
        // over an `<iframe>` must hit-test in *that* frame's layout engine and
        // fire into *that* frame's realm, or it scrolls the embedder instead.
        // `Input.dispatchMouseEvent { type: mouseWheel }` is how both drivers
        // implement `mouse.wheel()`, so this is the whole of scrolling a frame.
        let (frame, input) = self
            .with_cx(|cx| oxidepage_bindings::resolve_input_frame(cx, input.x, input.y))
            .map_or((None, input), |(frame, x, y)| {
                (
                    Some(frame),
                    oxidepage_bindings::WheelInput { x, y, ..input },
                )
            });
        let world = frame
            .and_then(|frame| self.frames.get(frame))
            .map(|frame| frame.shared().default_world());
        let result = match world {
            Some(world) if world != MAIN_WORLD => self
                .with_cx_in(world, |cx| {
                    oxidepage_bindings::imp_dispatch_wheel(cx, input)
                })
                .unwrap_or(Ok(())),
            _ => self.with_cx(|cx| oxidepage_bindings::imp_dispatch_wheel(cx, input)),
        };
        if let Err(throw) = result {
            report_throw(&self.hooks, throw);
        }
        self.finish_input();
    }

    /// Drains the navigation milestone stream (see [`NavigationEvent`]).
    #[must_use]
    pub fn drain_navigation_events(&self) -> Vec<NavigationEvent> {
        drain_stream(&self.navigation_events)
    }

    fn record_navigation(&self, kind: NavigationEventKind, url: &str, error: Option<String>) {
        self.record_navigation_with(kind, url, error, /* contexts_preserved */ false);
    }

    fn record_navigation_with(
        &self,
        kind: NavigationEventKind,
        url: &str,
        error: Option<String>,
        contexts_preserved: bool,
    ) {
        let event = NavigationEvent {
            kind,
            url: url.to_owned(),
            error,
            timestamp: self.shared.epoch_now_ms(),
            contexts_preserved,
        };
        self.hooks.emit_or_push(
            &self.navigation_events,
            MAX_NAVIGATION_EVENTS,
            event,
            PageRecord::Navigation,
        );
    }

    // === Web Storage notifications (ADR-0027 D13) ===

    /// Subscribes to this document's storage areas, so a write by a sibling
    /// page of the same context and origin becomes a `storage` event here.
    ///
    /// Re-run on every commit: the areas are keyed by origin, so a cross-origin
    /// navigation must drop the old subscriptions and take new ones — otherwise
    /// the page would keep hearing about an origin it has left.
    fn resubscribe_storage(&self) {
        self.unsubscribe_storage();
        // Any notification queued for the document that is going away: the
        // subscriptions below are the *new* origin's, so anything still in the
        // queue belongs to the area this page is leaving.
        self.storage_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let subscriber = self.shared.storage_subscriber();
        let mut subs = self.storage_subs.borrow_mut();
        // `Local` only. A `sessionStorage` area is private to this page by
        // construction, so `others()` on it is permanently empty and its
        // callback can never fire — subscribing would allocate a `Weak`, clone
        // the waker, take the area's lock and retain a second `Arc`, on every
        // cross-origin navigation, for nothing.
        {
            let area = self
                .hooks
                .storage(StorageAreaKind::Local, &self.storage_origin());
            // **`Weak`, not `Arc`.** A page thread that panics never reaches
            // `unsubscribe_storage`, and the area outlives it (it belongs to
            // the browsing context). A strong reference would keep this page's
            // queue alive forever, growing on every sibling write; a weak one
            // dies with the page and the callback then reports itself dead, so
            // the area prunes the entry on the next notification.
            let queue = Arc::downgrade(&self.storage_events);
            // Waking is half the job. The queue push alone leaves the work
            // where an idle page — parked indefinitely in `wait_for_work` —
            // will never look at it.
            let waker = self.waker();
            {
                let mut guard = area.lock().unwrap_or_else(|e| e.into_inner());
                // The callback runs on the *writing* page's thread, so it only
                // parks the notification. Dispatching it here would mean
                // entering another realm from the wrong thread.
                guard.subscribe(
                    subscriber,
                    Arc::new(move |notification| {
                        let Some(queue) = queue.upgrade() else {
                            return false; // this page is gone; prune me
                        };
                        let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
                        while queue.len() >= MAX_STORAGE_EVENTS {
                            queue.pop_front();
                        }
                        queue.push_back(notification);
                        drop(queue);
                        // Level trigger, capacity 1: a full channel already
                        // means "there is work", so a failed send is success.
                        let _ = waker.try_send(());
                        true
                    }),
                );
            }
            subs.push((area, subscriber));
        }
    }

    /// Drops every subscription this page holds on a shared storage area.
    fn unsubscribe_storage(&self) {
        for (area, subscriber) in self.storage_subs.borrow_mut().drain(..) {
            let mut area = area.lock().unwrap_or_else(|e| e.into_inner());
            area.unsubscribe(subscriber);
        }
    }

    /// The key this document's storage areas are looked up by.
    ///
    /// The top-level document's: a frame's handles are bound to its own key
    /// when its realm is built, and only the page's is subscribed to.
    fn storage_origin(&self) -> String {
        self.shared.storage_key()
    }

    /// Moves this page's storage subscription to the areas of its document's
    /// origin. The document's own handles are its window's, and come with it.
    ///
    /// A no-op for a same-origin navigation, which is the common case: the
    /// areas `hooks.storage` would return are the very same `Arc`s.
    fn follow_storage_origin(&self) {
        let origin = self.storage_origin();
        if *self.storage_origin_cache.borrow() == origin {
            return;
        }
        *self.storage_origin_cache.borrow_mut() = origin;
        self.resubscribe_storage();
    }

    /// Task source: `storage` events queued by sibling pages. Returns whether
    /// any were dispatched.
    fn drain_storage_events(&self) -> bool {
        let pending: Vec<_> = {
            let mut queue = self
                .storage_events
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if queue.is_empty() {
                return false;
            }
            queue.drain(..).collect()
        };
        // The cached key, not a fresh parse: `follow_storage_origin` keeps it
        // current at every commit, and recomputing it here would re-parse the
        // document URL on every drain.
        let origin = self.storage_origin_cache.borrow().clone();
        let mut dispatched = false;
        for notification in &pending {
            // Delivery is not done under the area's lock, so a subscriber list
            // is a snapshot: this page can unsubscribe and navigate to another
            // origin between the snapshot and the call, and a notification for
            // the origin it left would otherwise be dispatched at the *new*
            // document — handing script another origin's keys and values.
            if notification.origin != origin {
                continue;
            }
            dispatched = true;
            // Every world over this area: `localStorage` is a distinct
            // `Storage` object per world, so a sibling's write is news to all
            // of them — but a frame of another origin has another area, and its
            // keys and values are not for it to hear (ADR-0047). The subscriber
            // id stays page-level, so this page is still never echoed its own
            // write.
            self.for_each_world(|cx| {
                if cx.state.frame.storage_key() != origin {
                    return;
                }
                if let Err(error) = oxidepage_bindings::dispatch_storage_event(cx, notification) {
                    report_throw(&self.hooks, error);
                }
            });
        }
        // Whether anything was *dispatched*, not whether the queue was
        // non-empty: a page that has just navigated cross-origin drops a whole
        // burst of stale notifications, and reporting that as progress would
        // force a redundant pass over every other task source.
        dispatched
    }

    /// Installs (or removes) the push sink for [`PageRecord`]s (ADR-0027 D6).
    ///
    /// While a sink is installed the four pull streams stay empty: a record
    /// goes to the sink *or* to its stream, never both. `None` restores the
    /// pull-only behavior, which is what the CLI and every direct embedder use.
    ///
    /// A rejected promise is pushed once the task that rejected it is over, for
    /// until then it may get a handler. Nothing is that the page says it handled
    /// itself (ADR-0057).
    pub fn set_event_sink(&self, sink: Option<EventSink>) {
        *self.hooks.event_sink.borrow_mut() = sink;
        // The net stack reports through the same bus, so its observer is
        // installed and removed with the sink.
        //
        // **Weak, and that is load-bearing.** The hooks own the net service, so
        // a strong `Rc` in its observer would be a cycle, and neither would
        // ever be freed.
        let hooks = Rc::downgrade(&self.hooks);
        self.net
            .set_observer(if self.hooks.event_sink.borrow().is_some() {
                Some(Rc::new(move |event, frame| {
                    if let Some(hooks) = hooks.upgrade() {
                        hooks.emit(PageRecord::Network { event, frame });
                    }
                }))
            } else {
                None
            });
    }

    /// Tells each window of its promises that were rejected and have no handler
    /// still, and of those that got one late (ADR-0057). The embedder hears of
    /// whatever the page leaves unhandled.
    fn notify_rejections(&self) -> bool {
        let mut told = false;
        for world in self.worlds.all() {
            if has_rejections(&world) {
                told |= self
                    .with_cx_in(world.id, oxidepage_bindings::notify_rejections)
                    .unwrap_or(false);
            }
        }
        told
    }

    /// Resolves a possibly-relative URL against the current document URL.
    fn resolve_against_document(&self, url: &str) -> String {
        let base = self.shared.dom.borrow().document_url().to_owned();
        url::Url::parse(&base)
            .and_then(|base| base.join(url))
            .map_or_else(|_| url.to_owned(), |u| u.to_string())
    }

    // === Navigation (ADR-0022) ===

    /// Performs `first`, then any navigation it chained off itself, up to
    /// [`MAX_CHAINED_NAVIGATIONS`].
    ///
    /// `navigating` is held for the whole chain: `load_document` runs the event
    /// loop internally, and the loop's own navigation drain must stay out of the
    /// way until this returns.
    fn run_navigation(
        &self,
        first: PendingNavigation,
        wait_until: WaitUntil,
        embedder: bool,
    ) -> Result<(), JsError> {
        if embedder {
            self.embedder_navigation_was_download.set(false);
        }
        // A suspended page does not load (ADR-0034 D3). Running it here would
        // *look* like it worked and be hollow: `wait_until` returns instantly
        // while suspended, so `await_subresources` and `await_pending_stylesheets`
        // would both no-op and the call would report a `WaitUntil::Load` load
        // with no stylesheets, no images and no `load` event. Queued instead —
        // the loop performs it on resume, which is what a driver that paused
        // the target and then navigated it actually asked for.
        if self.suspended.get() {
            self.shared.request_navigation(first);
            return Ok(());
        }
        let was_navigating = self.navigating.replace(true);
        let result = self.run_navigation_chain(first, wait_until, embedder);
        self.navigating.set(was_navigating);
        result
    }

    fn run_navigation_chain(
        &self,
        first: PendingNavigation,
        wait_until: WaitUntil,
        embedder: bool,
    ) -> Result<(), JsError> {
        let mut pending = Some(first);
        let mut performed = 0usize;
        while let Some(navigation) = pending.take() {
            performed += 1;
            // Only the first link is the navigation the caller asked for; the
            // rest were chained by the document it loaded. See `commit_document`.
            let requested = performed == 1;
            if performed > MAX_CHAINED_NAVIGATIONS {
                let url = self.shared.dom.borrow().document_url().to_owned();
                let message = format!(
                    "navigation: more than {MAX_CHAINED_NAVIGATIONS} consecutive \
                     script-driven navigations; the chain was stopped"
                );
                self.hooks
                    .engine_console(ConsoleLevel::Error, message.clone());
                self.record_navigation(NavigationEventKind::Failed, &url, Some(message));
                return Ok(());
            }
            match navigation {
                PendingNavigation::Load {
                    url,
                    replace,
                    body,
                    reload,
                    download,
                    initiator,
                } => {
                    let target = if replace {
                        HistoryTarget::Replace
                    } else {
                        HistoryTarget::Push
                    };
                    let load = LoadKind {
                        body,
                        reload,
                        download,
                        initiator,
                    };
                    // A fragment-only change, a form POST and a reload are three
                    // different things and only the first stays in the document.
                    // A `download` request is none of them: `<a download>` on a
                    // same-page fragment still has to fetch, because only the
                    // response has bytes to hand to the download path.
                    if load.is_plain() && self.is_same_document(&url) {
                        self.commit_same_document(&url, target, None);
                    } else {
                        self.commit_document(&url, target, load, wait_until, embedder, requested)?;
                    }
                }
                PendingNavigation::Traverse { delta } => {
                    self.commit_traversal(delta, wait_until, embedder, requested)?;
                }
                PendingNavigation::JavaScriptUrl { source } => {
                    self.run_javascript_url(&source, wait_until)?;
                }
                PendingNavigation::ReplaceDocument {
                    html,
                    preserve_contexts,
                } => {
                    // `preserve_contexts` comes from whoever queued it, not
                    // from the variant: HTML's `document.open()` keeps the
                    // `Document`, the `Window` and the environment settings
                    // object (ADR-0034 D2) — a driver's own `callFunctionOn` is
                    // what asked for that replacement, and tearing its context
                    // down under it would fail the very call that requested it
                    // — while an embedder's `load_html`, queued here only when
                    // the page is suspended, is a navigation and rebuilds them.
                    self.commit_replacement_document(&html, wait_until, preserve_contexts)?;
                }
            }
            pending = self.shared.take_pending_navigation();
        }
        Ok(())
    }

    /// HTML's "navigate to a `javascript:` URL": evaluate the payload as a
    /// classic script in the current realm, and replace the document **only**
    /// when the result is a string.
    ///
    /// That conditional is the whole behavior. `javascript:void 0`,
    /// `javascript:doThing()` and every `href="javascript:..."` handler on the
    /// real web return `undefined`, and must leave the page exactly as it was —
    /// treating the navigation as unconditional would blank the document on
    /// every such link.
    /// No `embedder` flag: it exists to suppress the `Referer` of an
    /// embedder-driven request, and this path issues none — the replacement
    /// document is the script's own return value.
    fn run_javascript_url(&self, source: &str, wait_until: WaitUntil) -> Result<(), JsError> {
        let html = self.with_cx(|cx| {
            let value = cx.scope.eval(source, "oxidepage:javascript-url");
            if let Err(error) = &value {
                // A throwing `javascript:` URL reports and navigates nowhere.
                report_own_script(cx, error, "oxidepage:javascript-url");
            }
            oxidepage_bindings::microtask_checkpoint(cx);
            match value {
                // Only a string navigates; everything else is discarded.
                Ok(JsValue::String(s)) => Some(s),
                _ => None,
            }
        });
        self.process_finalized();
        let Some(html) = html else {
            return Ok(());
        };
        // The replacement document keeps the current URL and replaces the
        // history entry — a `javascript:` URL is never itself a history entry.
        // The script ran in the old document's window; its markup gets a new
        // one, like any other document.
        self.commit_replacement_document(&html, wait_until, /* preserve_contexts */ false)
    }

    /// Performs whatever navigation script has queued, if any. The entry point
    /// for callers that are not themselves a navigation (`load_html`).
    fn run_chained_navigations(&self, wait_until: WaitUntil) {
        if let Some(navigation) = self.shared.take_pending_navigation() {
            self.run_queued_navigation(navigation, wait_until);
        }
    }

    /// Performs a navigation script asked for. There is nobody to hand its
    /// failure to, so it is reported here. (One of the network's has been
    /// already, and keeps the page on the document it has.)
    fn run_queued_navigation(&self, navigation: PendingNavigation, wait_until: WaitUntil) {
        if let Err(error) = self.run_navigation(navigation, wait_until, /* embedder */ false) {
            self.hooks
                .engine_console(ConsoleLevel::Error, format!("navigation failed: {error}"));
        }
    }

    /// HTML's fragment-navigation test: `url` differs from the current document
    /// URL only in its fragment, **and** has a fragment.
    ///
    /// The second half is not a detail. `location.href = "page.html"` from
    /// `page.html#x` has no fragment, and HTML makes that a real (re-)load, not
    /// a silent fragment removal.
    fn is_same_document(&self, url: &str) -> bool {
        let current = self.shared.dom.borrow().document_url().to_owned();
        let (Ok(target), Ok(mut current)) = (url::Url::parse(url), url::Url::parse(&current))
        else {
            return false;
        };
        if target.fragment().is_none() {
            return false;
        }
        let mut target = target;
        target.set_fragment(None);
        current.set_fragment(None);
        target == current
    }

    /// A same-document navigation: the URL moves, the document does not.
    ///
    /// `popstate` carries the state of the entry a traversal landed on;
    /// `hashchange` fires whenever the fragment actually changed. Both are
    /// dispatched after the scroll, per HTML's "apply the history step".
    fn commit_same_document(
        &self,
        url: &str,
        target: HistoryTarget,
        popstate: Option<Option<Arc<oxidepage_bindings::SerializedValue>>>,
    ) {
        let previous = self.shared.dom.borrow().document_url().to_owned();
        self.shared
            .dom
            .borrow_mut()
            .set_document_url(url.to_owned());
        {
            let mut history = self.shared.history();
            let seq = history.document_seq();
            match target {
                HistoryTarget::Push => history.push(url.to_owned(), None, seq),
                HistoryTarget::Replace => history.replace(url.to_owned(), None, seq),
                HistoryTarget::Traverse(index) => history.set_index(index),
            }
        }
        self.record_navigation(NavigationEventKind::SameDocument, url, None);
        self.scroll_to_fragment(url);

        if let Some(state) = popstate {
            // Delivered to every world, main first: each materializes the
            // serialized state itself, so a driver's utility world sees the
            // same navigation the page does.
            self.for_each_world(|cx| {
                if let Err(e) = oxidepage_bindings::fire_pop_state(cx, state.as_ref()) {
                    report_throw(&self.hooks, e);
                }
            });
        }
        if fragment_of(&previous) != fragment_of(url) {
            // `hashchange` is a plain `Event`: `HashChangeEvent` is not
            // implemented, so `e.oldURL` is honestly `undefined` (P6) rather
            // than a value we would have to invent.
            self.with_cx(|cx| {
                if let Err(e) = oxidepage_bindings::fire_simple_event(
                    cx,
                    EventTargetKey::Window(MAIN_FRAME),
                    "hashchange",
                    false,
                ) {
                    report_throw(&self.hooks, e);
                }
            });
        }
    }

    /// A cross-document navigation: fetch, decode, and replace the document.
    ///
    /// `embedder` describes the *chain* — who set it running — while
    /// `requested` marks the one link the caller actually asked for, the first.
    /// Everything after it was chained by the document that just committed, so
    /// its outcome is that document's business, not the answer to the embedder's
    /// call. The distinction is what keeps a page that commits and *then*
    /// auto-starts a download from reporting the navigation itself as a
    /// download (ADR-0032 D13a).
    fn commit_document(
        &self,
        url: &str,
        target: HistoryTarget,
        load: LoadKind,
        wait_until: WaitUntil,
        embedder: bool,
        requested: bool,
    ) -> Result<(), JsError> {
        let LoadKind {
            body,
            reload,
            download,
            initiator,
        } = load;
        self.record_navigation(NavigationEventKind::Started, url, None);
        // The initiator is the document that *asked*, as whoever queued the
        // navigation recorded it, and it is not derived here: a named target
        // (`window.open(url, '_top')` from a frame) is queued on a context the
        // initiator is not in, and a form the page submits while an embedder's
        // `navigate` still runs is a request from that page, not from nobody
        // (ADR-0047).
        let request = match body {
            Some(body) => NetRequest::form_navigation(
                url.to_owned(),
                body.bytes,
                body.content_type,
                initiator.as_ref(),
            ),
            None => NetRequest::navigation_with(url.to_owned(), initiator.as_ref(), reload),
        };
        let request = with_awaited_blob(&self.net, request);
        // Drop the outgoing document's retained bodies *before* the new
        // document is fetched, not in `reset_for_navigation`: that runs after
        // the fetch, so clearing there would throw away the body of the very
        // document just loaded — the one a driver most wants to read back.
        self.net.clear_log();
        let outcome = match self.net.fetch_blocking(request) {
            Ok(outcome) => outcome,
            Err(error) => {
                // `Host`, not `Engine`: this is the network layer's own text,
                // and it surfaces as `Page.navigate.errorText`, which a driver
                // compares against Chrome's `net::ERR_…` names.
                let error = JsError::Host(error.to_string());
                return self.fail_navigation(url, error, embedder && requested);
            }
        };

        let final_url = outcome.head.final_url.clone();

        // A download is a navigation that does **not** commit (ADR-0032 D13):
        // the bytes go to disk (or nowhere) and the current document stays,
        // which is what a browser does. Checked here rather than in `net`
        // because it is a *navigation* rule — the same `Content-Disposition` on
        // a subresource means nothing.
        if let Some(reason) = self.take_download(&final_url, &outcome, download.as_deref()) {
            self.record_navigation(NavigationEventKind::Failed, url, Some(reason));
            if embedder && requested {
                self.embedder_navigation_was_download.set(true);
            }
            return Ok(());
        }

        // The new document's window, before anything is said or done about the
        // document: one that cannot be had fails the navigation, and the page
        // stays where it was instead of being caught between two documents.
        let window = match self.new_realm() {
            Ok(window) => window,
            Err(error) => return self.fail_navigation(url, error, embedder && requested),
        };

        self.shared
            .set_last_modified(header_value(&outcome.head.headers, "last-modified"));
        self.shared.set_referrer(
            initiator
                .as_ref()
                .and_then(|initiator| initiator.referrer_for(&final_url))
                .unwrap_or_default(),
        );
        let left = self.shared.document_origin();
        self.shared
            .dom
            .borrow_mut()
            .set_document_url(final_url.clone());
        let origin = DocumentOrigin::of_url(&final_url);
        // HTML: a page takes its `window.name` along within its site only.
        if left != origin {
            self.shared.set_name("");
        }
        self.shared
            .set_document_origin(Sandbox::unrestricted(), origin);
        self.commit_history(final_url.clone(), target);
        self.shared.history().set_initiator(initiator);
        // This page listens to the storage of the origin it is at. Done at the
        // commit, after the document URL is final and before any script of the
        // new document can run.
        self.follow_storage_origin();
        self.record_navigation(NavigationEventKind::Committed, &final_url, None);
        if embedder
            && requested
            && let Some(tell) = self.on_commit.take()
        {
            tell();
        }

        // Decode with full spec sniffing (BOM > HTTP charset > `<meta charset>`)
        // rather than the transport charset alone.
        let transport = header_content_type(&outcome.head.headers)
            .as_deref()
            .and_then(content_type_charset)
            .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()));
        let decoded = oxidepage_dom::decode::decode_document_bytes(&outcome.body, transport);
        self.load_document(&decoded.text, Some(window), wait_until)?;
        self.scroll_to_fragment(&final_url);
        if let Some(owed) = self.owed_load.get() {
            self.owed_load.set(Some(OwedLoad {
                fragment_scroll: Some(self.shared.layout.borrow().viewport_scroll()),
                ..owed
            }));
        }
        Ok(())
    }

    /// Ends a navigation that never committed. `Err` only for the embedder,
    /// when it is the one who asked for this `url`.
    ///
    /// A failed script-initiated navigation keeps the current document — the
    /// page is not blanked, it simply did not move. A *chained* link is
    /// script-initiated too, whoever started the chain: the embedder's own
    /// navigation already committed, and a dead link the loaded document then
    /// followed is that document's problem, not the answer to the call (D13a).
    fn fail_navigation(&self, url: &str, error: JsError, asked: bool) -> Result<(), JsError> {
        let message = error.to_string();
        self.record_navigation(NavigationEventKind::Failed, url, Some(message.clone()));
        if asked {
            return Err(error);
        }
        self.hooks.engine_console(
            ConsoleLevel::Error,
            format!("navigation to `{url}` failed: {message}"),
        );
        Ok(())
    }

    /// Handles a response that is a download rather than a document.
    ///
    /// `Some(reason)` means the navigation must stop — the download was taken,
    /// or refused. `None` means this is an ordinary document, so commit it.
    ///
    /// The guid pairs the `InProgress` announcement with the terminal event.
    ///
    /// `requested` is `<a download>`'s value, and its presence alone makes this
    /// a download: the attribute says so, and the response's own
    /// `Content-Disposition` — usually absent on a static file server — does not
    /// get a veto. Its *value* is the author's suggested filename, which wins
    /// over the server's, per HTML; a bare `download` carries the empty string
    /// and falls through to the ordinary naming.
    fn take_download(
        &self,
        final_url: &str,
        outcome: &FetchOutcome,
        requested: Option<&str>,
    ) -> Option<String> {
        let disposition = header_value(&outcome.head.headers, "content-disposition")
            .map(|value| oxidepage_net::parse_content_disposition(&value))
            .unwrap_or_default();
        if !disposition.attachment && requested.is_none() {
            return None;
        }
        // Sanitized like every other attacker-influenced name: the value is the
        // page's, so `download="../../.ssh/authorized_keys"` must not become a
        // path. `write_download` checks containment again before writing.
        let suggested = requested
            .and_then(oxidepage_net::sanitize_filename)
            .or(disposition.filename)
            .or_else(|| filename_from_url(final_url))
            .unwrap_or_else(|| String::from("download"));
        let guid = next_download_guid();

        // Announced before it is written, so a driver sees a download start
        // even if the write then fails.
        self.hooks.emit(PageRecord::Download(DownloadEvent {
            guid: guid.clone(),
            url: final_url.to_owned(),
            suggested_filename: suggested.clone(),
            path: None,
            total_bytes: outcome.body.len() as u64,
            state: DownloadState::InProgress,
        }));

        let (state, path, reason) = match &*self.download_behavior.borrow() {
            DownloadBehavior::Deny => (
                DownloadState::Canceled,
                None,
                format!(
                    "download of `{suggested}` refused: no download directory is set for \
                     this page (Browser.setDownloadBehavior / --download-path)"
                ),
            ),
            DownloadBehavior::Allow(directory) => {
                match write_download(directory, &suggested, &outcome.body) {
                    Ok(written) => (
                        DownloadState::Completed,
                        Some(written.to_string_lossy().into_owned()),
                        format!("download: `{suggested}` written to `{}`", written.display()),
                    ),
                    Err(error) => (
                        DownloadState::Canceled,
                        None,
                        format!("download of `{suggested}` failed: {error}"),
                    ),
                }
            }
        };
        self.hooks.emit(PageRecord::Download(DownloadEvent {
            guid,
            url: final_url.to_owned(),
            suggested_filename: suggested,
            path,
            total_bytes: outcome.body.len() as u64,
            state,
        }));
        Some(reason)
    }

    /// `history.go(delta)`. The target entry is reachable without a load iff it
    /// belongs to the document currently loaded.
    ///
    /// There is no bfcache, so leaving the current document and coming back is
    /// a **reload** — correct, just slower than a browser, and the entry is
    /// re-stamped with the freshly loaded document so a second traversal back
    /// to it stays in-document.
    fn commit_traversal(
        &self,
        delta: i32,
        wait_until: WaitUntil,
        embedder: bool,
        requested: bool,
    ) -> Result<(), JsError> {
        let Some((index, url, state, initiator, same_document)) = ({
            let history = self.shared.history();
            history.target_of(delta).and_then(|index| {
                history.entry(index).map(|entry| {
                    (
                        index,
                        entry.url.clone(),
                        entry.state.clone(),
                        entry.initiator.clone(),
                        entry.document_seq == history.document_seq(),
                    )
                })
            })
        }) else {
            return Ok(());
        };
        if same_document {
            self.commit_same_document(&url, HistoryTarget::Traverse(index), Some(state));
            return Ok(());
        }
        // A traversal re-fetches a document, never a download: the entry it
        // returns to is one that committed. The request is made for whoever
        // asked for that document, not for the one being left.
        self.commit_document(
            &url,
            HistoryTarget::Traverse(index),
            LoadKind::plain(initiator),
            wait_until,
            embedder,
            requested,
        )
    }

    /// Records the session-history effect of a cross-document commit: a fresh
    /// document sequence, and the entry it belongs to.
    fn commit_history(&self, url: String, target: HistoryTarget) {
        let mut history = self.shared.history();
        let seq = history.next_document_seq();
        match target {
            // The initial `about:blank` entry is replaced, never left behind —
            // a fresh tab that loads a page has one entry, not two.
            HistoryTarget::Push if seq > 1 => history.push(url, None, seq),
            HistoryTarget::Push | HistoryTarget::Replace => {
                history.replace(url, None, seq);
            }
            HistoryTarget::Traverse(index) => {
                history.set_index(index);
                history.restamp(index, url, seq);
            }
        }
    }

    /// HTML's **"scroll to the fragment"**: `#id`, then `<a name>`, with an
    /// empty fragment and `#top` meaning the document origin.
    ///
    /// The `scroll` event goes through the *existing* path — a `None` target
    /// pushed onto `pending_scroll_targets`, which `drain_scroll_events`
    /// dispatches as a task. Firing it here would run script under the layout
    /// borrows this function takes.
    fn scroll_to_fragment(&self, url: &str) {
        let Ok(parsed) = url::Url::parse(url) else {
            return;
        };
        let Some(fragment) = parsed.fragment() else {
            return;
        };
        let fragment = percent_decode(fragment);
        self.flush_layout();
        let changed = if fragment.is_empty() || fragment.eq_ignore_ascii_case("top") {
            self.shared
                .layout
                .borrow_mut()
                .set_viewport_scroll(0.0, 0.0)
                .changed
        } else {
            let Some(node) = self.fragment_target(&fragment) else {
                return;
            };
            let layout = self.shared.layout.borrow();
            let Some(rect) = layout.border_box(node) else {
                return;
            };
            // `border_box` is viewport-relative, so adding the current scroll
            // gives the document-absolute position to scroll the element to.
            let current = layout.viewport_scroll();
            let (x, y) = (current.x + rect.origin.x, current.y + rect.origin.y);
            drop(layout);
            self.shared
                .layout
                .borrow_mut()
                .set_viewport_scroll(x, y)
                .changed
        };
        if changed {
            self.shared.queue_viewport_scroll_event();
        }
    }

    /// The fragment's target element: `id` first, then a named `<a>`.
    fn fragment_target(&self, fragment: &str) -> Option<NodeId> {
        let dom = self.shared.dom.borrow();
        if let Some(node) = dom.element_by_id(dom.document(), fragment) {
            return Some(node);
        }
        let document = dom.document();
        dom.inclusive_descendants(document).find(|&id| {
            dom.get(id).and_then(|n| n.as_element()).is_some_and(|el| {
                el.is_html_element()
                    && &**el.local_name() == "a"
                    && el
                        .attr(&oxidepage_dom::node::attr_name("name".into()))
                        .is_some_and(|v| v == fragment)
            })
        })
    }

    /// Tears down the previous document so a fresh parse starts clean: aborts
    /// every in-flight subresource, clears all pending/dedup bookkeeping and
    /// counters, resets the rAF time origin, and replaces the DOM tree plus the
    /// style/layout engines. A new parse would otherwise append into the old
    /// document (the sink's `get_document()` returns the existing root), and a
    /// stale completion would drive the in-flight counter negative (H-page-2).
    ///
    /// `window` is what the new document's window is made in (ADR-0053). `None`
    /// is the `document.open()` replacement, which keeps the one there is, with
    /// its global object and its execution contexts (ADR-0034 D2).
    ///
    /// `Err` when the window could not be made. By then the old document is
    /// gone, with every script of it: what is left is an empty document that
    /// runs none.
    fn reset_document_state(&self, window: Option<QuickJsRealm>) -> Result<(), JsError> {
        // Every nested browsing context the outgoing document owned goes with
        // it (ADR-0035 D1). Its `<iframe>` elements are about to stop existing,
        // and because a commit *replaces* the arena rather than mutating it, no
        // disconnection is ever queued for them — a frame left behind would
        // name a freed document, and this runs before anything below can start
        // a load into one.
        self.discard_frames(self.frames.detach_nested());
        // So do its workers. `document.open()` comes through here too and HTML
        // would keep them: like the timers and the listeners it drops, a worker
        // nobody listens to any more is not worth its thread (ADR-0049 D6).
        self.hooks.workers.stop_all();
        // The replaced arena takes its frame queue with it, so no drain will
        // ever settle what a host call recorded against it (ADR-0045).
        self.attached_early.borrow_mut().clear();
        // The outgoing top-level document's blob URLs die with it (ADR-0042).
        // The new document was fetched before this runs, so a navigation *to*
        // one of them has already resolved it.
        self.net
            .revoke_blob_urls_created_by(oxidepage_base::MAIN_FRAME);
        // Abort every in-flight subresource from the previous document so a
        // late completion cannot apply to — or corrupt the counters of — the
        // next one.
        let abort_ids: Vec<RequestId> = self
            .script_requests
            .borrow_mut()
            .drain()
            .map(|(id, _)| id)
            .chain(self.pending_sheets.borrow_mut().drain().map(|(id, _)| id))
            .chain(self.pending_images.borrow_mut().drain().map(|(id, _)| id))
            .chain(self.pending_fonts.borrow_mut().drain().map(|(id, _)| id))
            // Script-initiated `fetch`/XHR of the previous document; their
            // promises must never resolve into the new one. **Every** world's,
            // and before the worlds go: `release_js` drops `pending_net`
            // without ever reaching `net.abort`, and the request would keep
            // downloading across the commit.
            .chain(self.worlds.all().iter().filter_map(|w| w.state()).flat_map(
                |state| match window {
                    Some(_) => state.take_pending_net(),
                    None => state.reset_for_replacement(),
                },
            ))
            .collect();
        for id in abort_ids {
            self.net.abort(id);
        }
        // Timers, intervals and animation frames belong to the old document too.
        self.hooks.reset_for_navigation();
        self.shared.start_document(window.is_some());
        // The old window goes before anything of the new document exists, so
        // that nothing of the one can reach the other.
        let window = window.map(|realm| {
            // What siblings wrote until now was news to the old window only.
            self.storage_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            (realm, self.close_window())
        });
        // A request the outgoing document started must not be routed into the
        // new one; the ids were aborted just above.
        self.shared.global.clear_net_worlds();
        // Scripts that have not run. (The pins that they hold go with the arena.)
        self.deferred.borrow_mut().clear();
        self.in_order.borrow_mut().clear();
        self.ready_scripts.borrow_mut().clear();
        self.ready_in_turn.borrow_mut().clear();
        self.graphs.borrow_mut().clear();
        self.scans.borrow_mut().clear();
        self.import_scanner.clear();
        if let Some(modules) = self.modules_of(&self.frames.top()) {
            // Of a window that stays, for `document.open()`.
            modules.forget_awaited();
        }
        self.in_flight.set(0);
        self.link_sheets.borrow_mut().clear();
        self.requested_images.borrow_mut().clear();
        // The deferred nodes and image waiters belong to the outgoing document;
        // their ids go stale with it, and touching a stale id panics. (The pins
        // the waiters hold go with the arena.)
        self.deferred_images.borrow_mut().clear();
        self.image_waiters.borrow_mut().clear();
        self.last_lazy_scan.set(None);
        self.requested_fonts.borrow_mut().clear();
        self.last_fontface_scan.set(u64::MAX);
        self.last_bg_scan.set((u64::MAX, u64::MAX));
        self.last_inline_svg_scan
            .set((u64::MAX, u64::MAX, u64::MAX));
        self.load_fired.set(false);
        self.owed_load.set(None);
        self.network_idle_recorded.set(false);
        self.network_quiet_since.set(None);
        self.render.reset();
        // Every handle named a node of the outgoing document. Keeping them
        // would be harmless only by luck: the fresh arena is seeded above the
        // old generation high-water mark, so they resolve to nothing — but a
        // driver's node cache must go stale at a commit, not linger, and
        // `DOM.documentUpdated` is what tells it so.
        self.node_handles.borrow_mut().clear();
        self.next_render_at.set(Instant::now());

        // Replace the document tree and rebuild the style/layout engines so the
        // new parse begins from an empty document. The document node is always
        // arena slot (0, gen 1), so in a window that stays (`document.open()`)
        // the JS `document` wrapper keeps resolving; every *other* node of the
        // old document must go stale, which is what a successor buys: a plain
        // fresh tree would re-issue the same generations and the old ids would
        // alias unrelated new nodes rather than die.
        let viewport = self.viewport.get();
        {
            let mut dom = self.shared.dom.borrow_mut();
            let mut tree = dom.successor();
            tree.set_document_url(dom.document_url().to_owned());
            *dom = tree;
        }
        // Build the layout engine *first*: `font_metrics_factory` captures the
        // font collection of the engine it is called on, so taking it from the
        // outgoing engine would leave `ex`/`ch`/`ic` and `font-size-adjust`
        // resolving against the previous document's fonts — where the new
        // document's `@font-face` faces are never registered.
        let mut layout = LayoutEngine::new(viewport);
        layout.set_budget(self.layout_budget.get());
        let mut style = StyleEngine::new(&self.shared.dom.borrow(), viewport);
        style.set_font_metrics_provider(layout.font_metrics_factory());
        *self.shared.style.borrow_mut() = style;
        *self.shared.layout.borrow_mut() = layout;
        // Reset per-document timing and stamp the navigation start. v1 collapses
        // the network phases (no distinct DNS/connect/request for the injected
        // HTML); real per-phase URL-navigation timing is a refinement.
        if window.is_some() {
            self.shared.start_window_clock();
        }
        self.shared.mark_timing(TimingMilestone::NavigationStart);
        match window {
            Some((realm, isolated)) => self.open_window(realm, &isolated),
            None => Ok(()),
        }
    }

    /// Streaming parse + script timing + lifecycle events.
    ///
    /// Holds the `navigating` guard for its whole extent: this function runs the
    /// event loop (parser scripts, `await_subresources`, the trailing
    /// `run_until_stalled`), and a navigation started from there must not
    /// re-enter here under the borrows already held.
    ///
    /// `window` as for [`Self::reset_document_state`].
    fn load_document(
        &self,
        html: &str,
        window: Option<QuickJsRealm>,
        wait_until: WaitUntil,
    ) -> Result<(), JsError> {
        let was_navigating = self.navigating.replace(true);
        let result = self.load_document_inner(html, window, wait_until);
        self.navigating.set(was_navigating);
        result
    }

    fn load_document_inner(
        &self,
        html: &str,
        window: Option<QuickJsRealm>,
        wait_until: WaitUntil,
    ) -> Result<(), JsError> {
        let new_window = window.is_some();
        // Fully tear down any previous document before parsing the new one.
        if let Err(error) = self.reset_document_state(window) {
            let url = self.shared.dom.borrow().document_url().to_owned();
            self.record_navigation(NavigationEventKind::Failed, &url, Some(error.to_string()));
            return Err(error);
        }
        self.shared.set_parsing(true);
        // Init scripts run against the *fresh* global, before a single byte of
        // the document is parsed. That ordering is the whole contract of
        // `Page.addScriptToEvaluateOnNewDocument`: a driver installs a binding
        // or a stub here precisely so page script sees it already in place.
        //
        // **Not on a replacement that kept its globals** (ADR-0034 D2). There
        // is no fresh global to run against: the script already ran into this
        // one, and running it again is a `SyntaxError: redeclaration` for the
        // top-level `let`/`const`/`class` that a driver's injected bootstrap is
        // made of — swallowed into `report_script_error`, leaving the utility
        // world half-initialised. Chrome does not re-run them for
        // `document.open()` either, and for the same reason.
        if new_window {
            self.run_init_scripts();
        }
        // The (synchronous) response has fully arrived and parsing begins.
        self.shared
            .mark_timing(TimingMilestone::ResponseEndDomLoading);
        let mut parser =
            Parser::new_document_shared(Rc::clone(&self.shared.dom), ParseOptions::default());
        parser.push_input(html.into());
        loop {
            let signal = parser.run();
            // Apply stylesheet changes the parser produced (`<style>` closed,
            // `<link>` connected) before any script runs against them.
            self.drain_style_updates();
            match signal {
                ParseSignal::InputExhausted => break,
                ParseSignal::Script(node) => {
                    self.shared.set_parser_script_active(true);
                    self.execute_parsed_script(node);
                    self.shared.set_parser_script_active(false);
                    let written = self.shared.take_parser_write();
                    if !written.is_empty() {
                        parser.push_front_input(written.into());
                    }
                    self.prepare_scripts_before_parsing_on();
                    // Deliver any custom-element reactions the script (or the
                    // markup it wrote) queued before parsing resumes.
                    self.drain_custom_element_reactions();
                }
            }
        }
        let _parse_errors = parser.finish_shared();
        self.drain_style_updates();
        self.shared.set_parsing(false);
        self.process_finalized();

        // The parser has stopped: the document is now interactive. Per HTML
        // "the end", `domInteractive` is stamped before deferred scripts run,
        // so their runtime counts toward `domContentLoadedEventStart`, not
        // parsing.
        self.shared.mark_timing(TimingMilestone::DomInteractive);
        self.fire_ready_state_change(&self.frames.top());

        // Deferred classic + module scripts, in document order, before DCL.
        self.run_deferred_scripts();

        // DOMContentLoaded on the document (bubbles), then queued work.
        self.shared
            .mark_timing(TimingMilestone::DomContentLoadedStart);
        self.fire_document_event(&self.frames.top(), "DOMContentLoaded", true);
        self.shared
            .mark_timing(TimingMilestone::DomContentLoadedEnd);
        self.record_document_milestone(NavigationEventKind::DomContentLoaded);
        // With a driver on the port the loop above has the rest, commands
        // included: here they would wait for a page that never rests.
        if wait_until == WaitUntil::Load || self.cmd_rx.borrow().is_none() {
            self.run_until_stalled();
        }

        // What is left is waiting for async scripts and subresources, and then
        // `load` on the window.
        if wait_until == WaitUntil::DomContentLoaded {
            self.owed_load.set(Some(OwedLoad {
                due_by: Instant::now() + SUBRESOURCE_BUDGET,
                fragment_scroll: None,
            }));
            return Ok(());
        }
        self.await_subresources(SUBRESOURCE_BUDGET);
        self.finish_load();
        self.run_until_stalled();
        Ok(())
    }

    /// Fires `load` for a top-level document whose navigation returned at
    /// `DOMContentLoaded`, once nothing delays it any more. Returns whether it
    /// did.
    ///
    /// The counterpart of [`Self::complete_frame_loads`], and like it asked
    /// after every source that starts a load, or the document would complete in
    /// the turn before its images were asked for.
    fn complete_load(&self) -> bool {
        let Some(owed) = self.owed_load.get() else {
            return false;
        };
        // A navigation on the stack either replaces this document or leaves it
        // to the next turn.
        if self.navigating.get() || self.shared.parsing() {
            return false;
        }
        let delayed = self.in_flight.get() != 0
            || !self.ready_scripts.borrow().is_empty()
            || self.frames.has_loading_child(self.frames.top().id())
            || self.has_loads_to_start();
        if delayed && Instant::now() < owed.due_by {
            return false;
        }
        self.owed_load.set(None);
        self.finish_load();
        // What has loaded since may have moved the fragment's target. Unless
        // something else has scrolled, the document still wants to be there.
        if let Some(at) = owed.fragment_scroll
            && self.shared.layout.borrow().viewport_scroll() == at
        {
            let url = self.shared.dom.borrow().document_url().to_owned();
            self.scroll_to_fragment(&url);
        }
        true
    }

    /// The document and its subresources are complete: the `load` event.
    fn finish_load(&self) {
        self.shared
            .mark_timing(TimingMilestone::DomCompleteLoadStart);
        // `readyState` is already "complete" when `readystatechange` — and then
        // `load` — is dispatched, which is what a listener on either expects.
        self.fire_ready_state_change(&self.frames.top());
        self.fire_window_load(&self.frames.top());
        self.shared.mark_timing(TimingMilestone::LoadEnd);
        self.load_fired.set(true);
        self.record_document_milestone(NavigationEventKind::Load);
    }

    /// Records a lifecycle milestone of the document now loaded.
    fn record_document_milestone(&self, kind: NavigationEventKind) {
        let url = self.shared.dom.borrow().document_url().to_owned();
        self.record_navigation(kind, &url, None);
    }

    /// Dispatches `readystatechange` on the document after a readiness
    /// transition. Does not bubble (HTML "update the current document
    /// readiness"); `WorldState::mark_timing` has already moved the state, so a
    /// listener reads the new value.
    fn fire_ready_state_change(&self, frame: &frame::Frame) {
        self.fire_document_event(frame, "readystatechange", false);
    }

    /// Dispatches a lifecycle event on `frame`'s document, in its own realm.
    fn fire_document_event(&self, frame: &frame::Frame, kind: &str, bubbles: bool) {
        self.fire_lifecycle_event(frame, EventTargetKey::Node(frame.document()), kind, bubbles);
    }

    /// Dispatches `load` on `frame`'s window, in its own realm.
    fn fire_window_load(&self, frame: &frame::Frame) {
        self.fire_lifecycle_event(frame, EventTargetKey::Window(frame.id()), "load", false);
    }

    fn fire_lifecycle_event(
        &self,
        frame: &frame::Frame,
        target: EventTargetKey,
        kind: &str,
        bubbles: bool,
    ) {
        self.with_cx_in(frame.shared().default_world(), |cx| {
            if let Err(e) = oxidepage_bindings::fire_simple_event(cx, target, kind, bubbles) {
                report_throw(&self.hooks, e);
            }
            oxidepage_bindings::microtask_checkpoint(cx);
        });
    }

    /// Runs a `<script>` the parser has just finished, unless the parser goes on
    /// past it. Then its loading starts here, and it runs when it can.
    fn execute_parsed_script(&self, node: NodeId) {
        let Some((frame, script)) = self.prepare_parsed_script(node) else {
            return;
        };
        if let Some(turn) = turn_of_parsed(&script) {
            if turn == Turn::AfterTheParse {
                self.deferred.borrow_mut().push_back(node);
            }
            self.start_script(&frame, script, turn);
            return;
        }
        // A style sheet parsed before this script is render-blocking: the
        // script must see it (CSSOM) before running.
        self.await_pending_stylesheets(SUBRESOURCE_BUDGET);
        self.run_classic_script(script);
    }

    /// Prepares the `<script>` that a parser has just finished, if it is one
    /// that can run, and names the context it is to run in.
    fn prepare_parsed_script(&self, node: NodeId) -> Option<(Rc<frame::Frame>, PreparedScript)> {
        let script = {
            let mut dom = self.shared.dom.borrow_mut();
            oxidepage_bindings::prepare_script(&mut dom, node, /* by_parser */ true)?
        };
        Some((self.frame_to_run(&script)?, script))
    }

    /// The context that `script` is to run in, if anything is to run at all.
    /// When its `src` names nothing the element and the embedder are told so.
    fn frame_to_run(&self, script: &PreparedScript) -> Option<Rc<frame::Frame>> {
        let frame = self.frame_of_script(script.node, script.document)?;
        if !self.may_run_script(&frame) {
            return None;
        }
        if let PreparedSource::External { src, url: None } = &script.source {
            self.hooks
                .report_resource_error(format!("cannot resolve script src `{src}`"));
            self.finish_script(CompletedScript {
                node: script.node,
                document: script.document,
                script: None,
            });
            return None;
        }
        Some(frame)
    }

    /// The context of `document`, which the script of `node` was prepared for,
    /// unless that is gone, or the element is in another document by now. It is
    /// gone with its `<iframe>`, though the loop has not got to it yet.
    fn frame_of_script(&self, node: NodeId, document: NodeId) -> Option<Rc<frame::Frame>> {
        let is_in = self.shared.dom.borrow().containing_document(node);
        if is_in.is_some_and(|is_in| is_in != document) {
            return None;
        }
        let frame = self.frames.of_document(document)?;
        self.has_container(&frame).then_some(frame)
    }

    /// Starts to load a script that runs when it is there and it is its turn.
    /// Whoever keeps the order of the document has noted the element.
    fn start_script(&self, frame: &frame::Frame, script: PreparedScript, turn: Turn) {
        let (node, document) = (script.node, script.document);
        // Until it has run or is dropped. Where it is in the meantime, that has
        // the pin: a request, a graph or one of the lists of ready scripts.
        self.shared.dom.borrow_mut().pin(node);
        if turn == Turn::InOrder {
            self.in_order.borrow_mut().push_back((document, node));
        }
        match (script.kind, &script.source) {
            (ScriptKind::Module, _) => self.start_module(frame, script, turn),
            (ScriptKind::Classic, PreparedSource::External { url: Some(url), .. }) => {
                self.start_script_request(
                    self.classic_request(&script, url),
                    ScriptRequest {
                        element: Some((node, turn)),
                        document,
                        url: url.clone(),
                        load: ScriptLoad::default(),
                    },
                );
            }
            // `frame_to_run` lets no script through whose address is none, and
            // the parser and `start_inserted_script` run an inline one at once.
            (ScriptKind::Classic, _) => unreachable!("nothing to load"),
        }
    }

    fn start_script_request(&self, request: NetRequest, script: ScriptRequest) {
        let id = self.net.start_resource(request);
        self.in_flight.set(self.in_flight.get() + 1);
        self.script_requests.borrow_mut().insert(id, script);
    }

    /// Has a script that can run, or never will, wait until it is its turn.
    fn script_is_there(&self, completed: CompletedScript, turn: Turn) {
        match turn {
            Turn::Any => self.ready_scripts.borrow_mut().push_back(completed),
            Turn::InOrder | Turn::AfterTheParse => {
                self.ready_in_turn
                    .borrow_mut()
                    .insert(completed.node, completed);
            }
        }
    }

    /// Cancels the scripts of `document`, which is going away: those on their way
    /// and those that wait for their turn.
    fn drop_scripts_of(&self, document: NodeId) {
        let mut nodes = self.drop_graphs_of(document);
        let requests: Vec<RequestId> = {
            let requests = self.script_requests.borrow();
            let ours = requests.iter().filter(|(_, it)| it.document == document);
            ours.map(|(id, _)| *id).collect()
        };
        for id in requests {
            let request = self.script_requests.borrow_mut().remove(&id);
            self.decr_in_flight();
            self.net.abort(id);
            nodes.extend(
                request
                    .and_then(|request| request.element)
                    .map(|(node, _)| node),
            );
        }
        let mut drop_ready = |completed: &CompletedScript| {
            let is_ours = completed.document == document;
            if is_ours {
                nodes.push(completed.node);
            }
            !is_ours
        };
        self.ready_scripts.borrow_mut().retain(&mut drop_ready);
        self.ready_in_turn
            .borrow_mut()
            .retain(|_, completed| drop_ready(completed));
        self.in_order.borrow_mut().retain(|(of, _)| *of != document);
        for node in nodes {
            self.release_load_pin(node);
        }
    }

    /// Runs the top-level document's deferred classic + module scripts, each as
    /// soon as it is there and those before it have run.
    fn run_deferred_scripts(&self) {
        // Those of the markup hold up `DOMContentLoaded` even with no script to
        // see them.
        self.await_pending_stylesheets(SUBRESOURCE_BUDGET);
        while !self.deferred.borrow().is_empty() {
            if !self.await_deferred_script() {
                self.deferred.borrow_mut().clear();
                self.drop_scripts_of(self.shared.document());
                return;
            }
            let next = self.deferred.borrow_mut().pop_front();
            let completed = next.and_then(|node| self.ready_in_turn.borrow_mut().remove(&node));
            if let Some(completed) = completed {
                self.finish_queued_script(completed);
            }
        }
    }

    /// Runs the page until the next deferred script can run. `false` if the wait
    /// is for nothing, because the page is about to go.
    ///
    /// The one wait without a budget of its own: every request has one, and what
    /// a chain of imports can ask for is limited too.
    fn await_deferred_script(&self) -> bool {
        let is_there = |page: &Self| {
            let next = page.deferred.borrow().front().copied();
            next.is_none_or(|node| page.ready_in_turn.borrow().contains_key(&node))
        };
        // Without a port there is nobody to resume the page. Its script goes on
        // then, like that before the end of the parse.
        let is_held = |page: &Self| page.suspended.get() && page.cmd_rx.borrow().is_some();
        while !self.closing.get() {
            if !is_held(self) && is_there(self) {
                // It must see the sheets that were added in the meantime.
                self.await_pending_stylesheets(SUBRESOURCE_BUDGET);
                if !is_held(self) {
                    break;
                }
            }
            let suspended = self.suspended.get();
            let wake_at = if suspended {
                self.run_until_stalled();
                self.next_await_deadline()
            } else {
                self.run_until_stalled_or(Instant::now() + SUBRESOURCE_BUDGET, is_there);
                if is_there(self) {
                    continue;
                }
                self.next_wakeup()
            };
            // What has just run can have been the driver's word.
            if self.closing.get() || self.suspended.get() != suspended {
                continue;
            }
            if !self.wait_for_work(wake_at) {
                return false;
            }
        }
        !self.closing.get()
    }

    /// The request for the external classic script `script`.
    ///
    /// `crossorigin` has it made with CORS, so that it fails where the page may
    /// not read the script. Without it any script runs, and one the page may
    /// not read keeps its errors to itself ([`ScriptSource::muted`]).
    fn classic_request(&self, script: &PreparedScript, url: &str) -> NetRequest {
        let node = script.node;
        let mut request =
            NetRequest::subresource(url, &self.initiator_for(node)).of_type(ResourceType::Script);
        request.integrity.clone_from(&script.integrity);
        ask_with_cors(&mut request, script.crossorigin);
        // The frame the `<script>` is in, so the fetch is reported as that
        // frame's (ADR-0044) rather than the top-level document's.
        self.tag_frame(request, node)
    }

    /// Runs a classic script now, and fetches it first if it is external, which
    /// blocks the page. The caller has waited for the sheets it must see.
    ///
    /// **In the browsing context it was prepared for**: a script of a frame that
    /// ran in the page's main world would see the embedder's globals (ADR-0035
    /// D11).
    fn run_classic_script(&self, script: PreparedScript) {
        let (node, document) = (script.node, script.document);
        let url = match &script.source {
            PreparedSource::Inline(text) => {
                if let Some(frame) = self.frames.of_document(document) {
                    let url = self
                        .shared
                        .dom
                        .borrow()
                        .document_url_of(document)
                        .to_owned();
                    let source = ScriptSource::own(text.clone());
                    let world = frame.shared().default_world();
                    let names = (&*url, &*script.base);
                    self.eval_classic_in(frame.shared(), world, &source, names, Some(node));
                }
                return;
            }
            PreparedSource::External { url: Some(url), .. } => url,
            PreparedSource::External { url: None, .. } => return,
        };
        let response = self
            .net
            .fetch_blocking(self.classic_request(&script, url))
            .map(ScriptLoad::from)
            .map_err(|error| error.to_string());
        self.finish_script(CompletedScript {
            node,
            document,
            script: self.loaded_classic(url, response),
        });
    }

    /// The classic script at `url`, if that is what the response has.
    fn loaded_classic(
        &self,
        url: &str,
        response: Result<ScriptLoad, String>,
    ) -> Option<LoadedScript> {
        let reason = match response {
            // An error page is not a script.
            Ok(load) if load.status >= 400 => format!("HTTP {}", load.status),
            Ok(load) => {
                return Some(LoadedScript::Classic {
                    source: ScriptSource {
                        text: decode_charset(&load.body, load.content_type.as_deref()),
                        muted: load.response_type == ResponseType::Opaque,
                    },
                    url: url.to_owned(),
                });
            }
            Err(reason) => reason,
        };
        self.hooks
            .report_resource_error(format!("script `{url}`: {reason}"));
        None
    }

    /// Whether the document of `frame` may run script of its own. A sandbox
    /// without `allow-scripts` forbids it, and that is reported, so a page
    /// whose frame does nothing can find out why (ADR-0035 D11).
    fn may_run_script(&self, frame: &frame::Frame) -> bool {
        let may = frame.shared().sandbox().scripts;
        if !may {
            self.hooks.report_resource_error(
                "a sandboxed iframe without `allow-scripts` runs no script".to_owned(),
            );
        }
        may
    }

    /// Evaluates a classic script in one browsing context's world.
    ///
    /// `frame` and `world` travel together: `current_script` is that frame's
    /// document member, and the source must run in that frame's realm — a
    /// script in an iframe that evaluated in the page's world would see the
    /// wrong `document` and the wrong globals.
    fn eval_classic_in(
        &self,
        frame: &Rc<oxidepage_bindings::FrameShared>,
        world: oxidepage_bindings::WorldId,
        source: &ScriptSource,
        (url, base): (&str, &str),
        node: Option<NodeId>,
    ) {
        let previous = frame.current_script.replace(node);
        let _running = self.shared.global.enter_script(base);
        self.with_cx_in(world, |cx| {
            let result = oxidepage_bindings::eval_script(cx, &source.text, url, source.muted);
            // `document.currentScript` is null in promise reactions and other
            // microtasks queued by the script, so restore before the checkpoint.
            cx.state.frame.current_script.set(previous);
            if let Err(error) = result {
                let kind = ScriptErrorKind::Uncaught;
                oxidepage_bindings::report_script_exception(cx, kind, &error, url, source.muted);
            }
            oxidepage_bindings::microtask_checkpoint(cx);
        });
    }

    /// Evaluates a module in the default world of `frame`.
    ///
    /// `Some(false)` when the module itself or one it imports could not be
    /// loaded. The page is not told that by an exception, unlike all else that
    /// can be wrong with a module. `None` when the window could not be entered.
    fn eval_module(&self, frame: &frame::Frame, module: &ModuleScript) -> Option<bool> {
        let modules = self.modules_of(frame)?;
        let world = frame.shared().default_world();
        let _running = self.shared.global.enter_script(&match module {
            ModuleScript::External { url } => modules.found_at(url).unwrap_or_else(|| url.clone()),
            ModuleScript::Inline { url, .. } => url.clone(),
        });
        let failed_to_load = &self.hooks.module_failed_to_load;
        let loaded = self.with_cx_in(world, |cx| {
            failed_to_load.set(false);
            // A module that throws rejects its promise.
            let (evaluated, url) = match module {
                ModuleScript::Inline { source, url } => (cx.scope.eval_module(source, url), url),
                ModuleScript::External { url } => (cx.scope.import_module(url), url),
            };
            // Before a microtask runs, which can import something else.
            let loaded = !failed_to_load.get();
            let handled = match &evaluated {
                Ok(promise) if loaded => cx.report_rejection_of(promise),
                Ok(promise) => cx.handle_rejection_of(promise),
                Err(error) => {
                    if loaded {
                        report_own_script(cx, error, url);
                    }
                    Ok(())
                }
            };
            if let Err(throw) = handled {
                report_throw(&self.hooks, throw);
            }
            oxidepage_bindings::microtask_checkpoint(cx);
            loaded
        });
        if let Some(world) = self.worlds.get(world) {
            modules.leave_to(world.realm());
        }
        loaded
    }

    /// The rendered document `node` belongs to, falling back to the page's own.
    ///
    /// [`DomTree::containing_document`], never `node_document`: a node inside a
    /// shadow tree is owned by its shadow root, which is a `DocumentFragment`
    /// and names no document at all.
    fn document_of(&self, node: NodeId) -> NodeId {
        let dom = self.shared.dom.borrow();
        dom.containing_document(node)
            .unwrap_or_else(|| dom.document())
    }

    /// One number covering the stylesheet state of **every** browsing context.
    ///
    /// A **hash of `(frame, version)` pairs**, not a sum. A sum is not monotonic
    /// here — a frame that navigates gets a fresh engine whose version restarts,
    /// and one that is discarded removes its term — so two different states can
    /// add up alike, and the collision skips a scan outright rather than merely
    /// delaying it.
    ///
    /// Shared by every page-wide resource scan gated on styles
    /// (`@font-face`, `background-image`, the lazy-image visibility walk): each
    /// of them looks at all frames, so each needs the same key, and two
    /// hand-rolled copies is how one of them silently keeps gating on the top
    /// frame alone (ADR-0035 D1).
    ///
    /// A context that is not rendered yet is left out, so that the scan is made
    /// again when it is, also if the sheet that it waited for has not come.
    fn frames_style_hash(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for frame in self.frames_to_render() {
            for word in [
                u64::from(frame.id().index()),
                frame.shared().style.borrow().version(),
            ] {
                hash ^= word;
                hash = hash.wrapping_mul(0x100_0000_01b3);
            }
        }
        hash
    }

    /// Resolves `rel` against the base URL of the document `node` is in.
    ///
    /// Not the page's. A relative URL written in a frame is relative to *that
    /// frame's* document, and resolving it against the embedder's fetches the
    /// wrong resource — from a different origin, when the frame is not
    /// same-origin with the page (ADR-0035 D1).
    fn resolve_url_for(&self, node: NodeId, rel: &str) -> Option<String> {
        let base = {
            let dom = self.shared.dom.borrow();
            let doc = dom
                .containing_document(node)
                .unwrap_or_else(|| dom.document());
            dom.base_url_of(doc)
        };
        url::Url::parse(&base)
            .ok()?
            .join(rel)
            .ok()
            .map(|u| u.to_string())
    }

    /// Completes the request of a subresource of `node`: records which browsing
    /// context it belongs to, so a `Network.*` event can name the frame that
    /// initiated it (ADR-0035 D9), and what a `blob:` URL named when the
    /// element was queued (ADR-0042).
    fn tag_frame(&self, request: NetRequest, node: NodeId) -> NetRequest {
        let request = with_awaited_blob(&self.net, request);
        match self.frame_of(node) {
            Some(frame) => request.in_frame(frame.id()),
            None => request,
        }
    }

    /// The document `node` is in, as the initiator of a subresource request.
    fn initiator_for(&self, node: NodeId) -> Initiator {
        match self.frame_of(node) {
            Some(frame) => frame.shared().initiator(),
            // In no browsing context, so nothing gives it another origin.
            None => Initiator::new(self.document_url_for(node)),
        }
    }

    /// The URL of the document `node` is in.
    fn document_url_for(&self, node: NodeId) -> String {
        let doc = self.document_of(node);
        self.shared.dom.borrow().document_url_of(doc).to_owned()
    }

    /// Every node of every *rendered* document, each document's own subtree in
    /// document order.
    ///
    /// The whole-page walks — background images, inline SVG — used to start at
    /// `dom.document()`, which is the top-level document and reaches no frame's
    /// content at all (ADR-0035 D1). Collected rather than iterated lazily
    /// because the callers hold the borrow only long enough to gather.
    fn rendered_nodes(&self, dom: &oxidepage_dom::DomTree) -> Vec<NodeId> {
        let mut roots: Vec<NodeId> = dom.rendered_roots().collect();
        // Stable order: the arena's, so two runs collect the same list.
        roots.sort_by_key(|id| (id.index(), id.generation()));
        roots
            .into_iter()
            .flat_map(|root| dom.inclusive_descendants(root).collect::<Vec<_>>())
            .collect()
    }

    /// The browsing contexts that the page renders by itself, parents before their
    /// children: not one whose document is loading and still waits for a style
    /// sheet, nor what is inside of it.
    ///
    /// Not only because it would look wrong for a moment. The styles that are
    /// computed first are where transitions start from, so what the sheet says
    /// would be a change, and fade in (ADR-0061). Script that asks for a style or a
    /// size, and an embedder that asks for a picture, get what there is.
    fn frames_to_render(&self) -> Vec<Rc<frame::Frame>> {
        let mut frames = self.frames.pre_order();
        let mut held: HashSet<FrameId> = (self.pending_sheets.borrow().values())
            .filter(|sheet| sheet.holds_rendering)
            .filter_map(|sheet| self.frame_of(sheet.node))
            .map(|frame| frame.id())
            .collect();
        if !held.is_empty() {
            frames.retain(|frame| {
                let parent = frame.shared().parent_frame();
                if parent.is_some_and(|parent| held.contains(&parent)) {
                    held.insert(frame.id());
                }
                !held.contains(&frame.id())
            });
        }
        frames
    }

    /// Resolves styles in every browsing context of `frames`, without a reflow.
    fn resolve_styles_in(&self, frames: &[Rc<frame::Frame>]) {
        self.drain_style_updates();
        for frame in frames {
            let shared = frame.shared();
            let mut dom = self.shared.dom.borrow_mut();
            shared.style.borrow_mut().resolve_styles(&mut dom);
        }
    }

    /// Goes on with the scripts that were inserted: starts to load them, or runs
    /// those that could not run in the statement that inserted them, which is
    /// where a script is prepared (`bindings::script`).
    fn drain_script_updates(&self) -> bool {
        // What no script has inserted: the parser, whose scripts have had their
        // turn, or the embedder.
        let inserted = self.shared.dom.borrow_mut().take_script_updates();
        for node in inserted {
            let prepared = {
                let mut dom = self.shared.dom.borrow_mut();
                oxidepage_bindings::prepare_script(&mut dom, node, /* by_parser */ false)
            };
            self.shared.global.queue_inserted_script(node, prepared);
        }
        let scripts = self.shared.global.take_inserted_scripts();
        if scripts.is_empty() {
            return false;
        }
        for (node, script) in scripts {
            if let Some(script) = script {
                self.start_inserted_script(script);
            }
            self.release_load_pin(node);
        }
        true
    }

    /// Prepares what a parser script may have connected, at the boundary of the
    /// script's task, before the parser goes on; and again for the inline
    /// scripts that insert more.
    ///
    /// It also takes out of the queue what the parser itself has connected and
    /// had its turn with. Left there, an element that was no script would be
    /// prepared again, by whatever type it has when the next script runs.
    fn prepare_scripts_before_parsing_on(&self) {
        while self.drain_script_updates() {
            self.drain_style_updates();
        }
    }

    /// Whether a load that the page asks for already has still to start.
    fn has_loads_to_start(&self) -> bool {
        self.shared.dom.borrow().has_pending_resource_updates()
            || self.shared.global.has_inserted_scripts()
    }

    /// Loads or runs a script that was inserted. Its element may be out of the
    /// document again by now, which changes nothing.
    fn start_inserted_script(&self, script: PreparedScript) {
        let Some(frame) = self.frame_to_run(&script) else {
            return;
        };
        if script.kind == ScriptKind::Classic && matches!(script.source, PreparedSource::Inline(_))
        {
            self.run_classic_script(script);
            return;
        }
        let turn = if script.is_async {
            Turn::Any
        } else {
            Turn::InOrder
        };
        self.start_script(&frame, script, turn);
    }

    /// Task source: the scripts that nobody stands still for. Those of the
    /// markup that run after the parse are not among them.
    fn drain_ready_scripts(&self) -> bool {
        // One of them can insert another. That is for the next turn, or this
        // one might never end.
        let count = self.ready_scripts.borrow().len();
        for _ in 0..count {
            let Some(completed) = self.ready_scripts.borrow_mut().pop_front() else {
                break;
            };
            self.finish_queued_script(completed);
        }
        let mut ran = count > 0;
        while let Some(completed) = self.next_in_order() {
            self.finish_queued_script(completed);
            ran = true;
        }
        ran
    }

    /// Takes a script that is there with all that were inserted into its
    /// document before it.
    fn next_in_order(&self) -> Option<CompletedScript> {
        let mut in_order = self.in_order.borrow_mut();
        let mut ready = self.ready_in_turn.borrow_mut();
        let mut held_up = HashSet::new();
        let next = in_order.iter().position(|(document, node)| {
            if held_up.contains(document) {
                return false;
            }
            let is_there = ready.contains_key(node);
            if !is_there {
                held_up.insert(*document);
            }
            is_there
        })?;
        let (_, node) = in_order.remove(next)?;
        ready.remove(&node)
    }

    /// Fires a simple, non-bubbling event at an element — the `load`/`error` a
    /// `<script>` or `<link>` gets when its fetch settles.
    ///
    /// The id crossed a task boundary (it was captured when the fetch started),
    /// so it is re-validated here: the element may have been removed and freed in
    /// the meantime. A *detached but live* element still gets the event, as HTML
    /// requires — only a freed one is skipped.
    /// Fires a simple event at `node`, **in the world of the frame that node
    /// belongs to**.
    ///
    /// Not the page's main world. A listener is registered in the realm the
    /// script that added it ran in, and a frame's realm is its own — so an
    /// `<img onload>` written inside an iframe is invisible from here, and the
    /// event dispatched from the top world reaches nobody at all (ADR-0035 D4).
    fn fire_element_event(&self, node: NodeId, event_type: &str) {
        if self.shared.dom.borrow().get(node).is_none() {
            return;
        }
        self.with_cx_in(self.world_of_node(node), |cx| {
            if let Err(error) = oxidepage_bindings::fire_simple_event(
                cx,
                EventTargetKey::Node(node),
                event_type,
                false,
            ) {
                report_throw(&self.hooks, error);
            }
        });
    }

    /// The default world of the browsing context `node` belongs to, or the
    /// page's own for a node no rendered document holds.
    fn world_of_node(&self, node: NodeId) -> oxidepage_bindings::WorldId {
        self.frame_of(node)
            .map_or(MAIN_WORLD, |frame| frame.shared().default_world())
    }

    /// [`Self::finish_script`] for one that its element has waited for. Until
    /// then the element was pinned: it is routinely taken out of the document
    /// as soon as it was inserted, and is owed its event all the same.
    fn finish_queued_script(&self, completed: CompletedScript) {
        let node = completed.node;
        self.finish_script(completed);
        self.release_load_pin(node);
    }

    /// Runs an external script or an inline module, and tells its element how
    /// it was loaded. A script that throws has been loaded all the same.
    fn finish_script(&self, completed: CompletedScript) {
        let CompletedScript {
            node,
            document,
            script,
        } = completed;
        // It goes with the document it was prepared for.
        let Some(frame) = self.frame_of_script(node, document) else {
            return;
        };
        let event = match script {
            None => "error",
            Some(LoadedScript::Classic { source, url }) => {
                let world = frame.shared().default_world();
                self.eval_classic_in(frame.shared(), world, &source, (&url, &url), Some(node));
                "load"
            }
            Some(LoadedScript::Module(module)) => match self.eval_module(&frame, &module) {
                Some(true) if matches!(module, ModuleScript::External { .. }) => "load",
                Some(false) => "error",
                _ => return,
            },
        };
        self.fire_element_event(node, event);
    }

    /// Evaluates script in the page, running a microtask checkpoint after.
    pub fn eval(&self, source: &str) -> Result<JsValue, JsError> {
        let result = self.with_cx(|cx| {
            let result = cx.scope.eval(source, "oxidepage:eval");
            oxidepage_bindings::microtask_checkpoint(cx);
            result
        });
        self.process_finalized();
        result
    }

    /// Renders an eval result the way a REPL would.
    pub fn eval_to_string(&self, source: &str) -> Result<String, JsError> {
        let value = self.eval(source)?;
        self.with_cx(|cx| match &value {
            JsValue::Undefined => Ok("undefined".to_owned()),
            JsValue::Null => Ok("null".to_owned()),
            other => cx.scope.coerce_string(other),
        })
    }

    /// Runs tasks that are runnable *now* (due timers, delivered net events)
    /// to quiescence, without waiting for future deadlines.
    pub fn run_until_stalled(&self) {
        self.run_until_stalled_until(Instant::now() + SUBRESOURCE_BUDGET);
    }

    /// The end of an evaluation: runs what the script started and its caller
    /// may count on.
    ///
    /// Without a loop above, that is everything that is ready to run. In a job
    /// there is one, and it gets to the page's tasks as soon as the job is over
    /// — while a driver is waiting for the answer, and a page that always has a
    /// task ready would keep it waiting until the command timed out (ADR-0056).
    /// So a job does only what a browser has done by the time the script
    /// returns: microtasks, inserted scripts and custom elements, a document
    /// written or a fragment changed. What script told the driver goes out too,
    /// ahead of the answer.
    pub(crate) fn finish_command(&self) {
        if !self.in_job.get() {
            self.run_until_stalled();
            return;
        }
        let deadline = Instant::now() + COMMAND_TAIL_BUDGET;
        loop {
            let mut ran = false;
            if !self.suspended.get() {
                self.flush_unclosed_script_parser();
                let done_at_once = self
                    .shared
                    .take_pending_navigation_if(|next| self.is_synchronous(next));
                if let Some(navigation) = done_at_once {
                    self.run_queued_navigation(navigation, WaitUntil::DomContentLoaded);
                    ran = true;
                }
                ran |= self.drain_frame_navigations_if(is_document_written);
                self.drain_style_updates();
                ran |= self.drain_script_updates();
                ran |= self.drain_custom_element_reactions();
                // Those were followed by the microtasks of everything above,
                // which may have inserted a script themselves.
                ran |= self.drain_script_updates();
            }
            ran |= self.pump_non_main_jobs();
            ran |= self.deliver_mutation_records();
            ran |= self.drain_binding_events();
            if !ran || self.closing.get() || Instant::now() >= deadline {
                return;
            }
        }
    }

    /// The end of an input event: [`Page::finish_command`], and then the
    /// navigation the event has started, up to `DOMContentLoaded`.
    ///
    /// A browser answers before that and announces the navigation first, which
    /// is what makes a driver's `click()` wait for it. That announcement is not
    /// made here, so the answer waits instead.
    fn finish_input(&self) {
        self.finish_command();
        if self.in_job.get()
            && !self.stop_waiting()
            && let Some(navigation) = self.shared.take_pending_navigation()
        {
            self.run_queued_navigation(navigation, WaitUntil::DomContentLoaded);
        }
    }

    /// Whether script finds `navigation` done as soon as it has asked for it.
    fn is_synchronous(&self, navigation: &PendingNavigation) -> bool {
        match navigation {
            PendingNavigation::Load {
                url,
                body: None,
                reload: false,
                download: None,
                ..
            } => self.is_same_document(url),
            other => is_document_written(other),
        }
    }

    // === The embedder command port (ADR-0027 D2–D5) ===

    /// The one blocking wait: park until a net event arrives, a command
    /// arrives, or `deadline` passes. `None` parks indefinitely, so an idle
    /// page with a command port costs no CPU at all.
    ///
    /// This is the single point ADR-0004's "one blocking wait, never a
    /// busy-wait" property lives at — every waiting caller in this file goes
    /// through it, and it parks exactly once per call whether one channel is
    /// registered or two.
    ///
    /// Returns `false` when the command channel has disconnected, which is the
    /// driver dropping its handle: the caller must stop looping. Re-selecting a
    /// disconnected receiver would be the busy-wait this exists to prevent — a
    /// disconnected `Receiver` is permanently *ready* in a `Select`, so
    /// `select_deadline` would return instantly, forever.
    fn wait_for_work(&self, deadline: Option<Instant>) -> bool {
        let mut stats = self.stats.get();
        stats.blocking_waits += 1;
        self.stats.set(stats);
        let entered = Instant::now();
        let _park = ParkTimer {
            stats: &self.stats,
            entered,
        };

        // A `crossbeam_channel::Receiver` is a cheap `Arc` clone onto the same
        // channel, so cloning it out releases the `RefCell` borrow before the
        // (possibly very long) park — otherwise a control job that takes the
        // port away would hit a `BorrowMutError`.
        let cmd_rx = self.cmd_rx.borrow().clone();

        // Every arm stays registered, suspended or not (ADR-0034 D3). A
        // suspended page freezes its *own* sources — timers, rendering, queued
        // navigations, subresource loads — but keeps serving the driver, and a
        // net event is how a driver's own `fetch` interception makes progress.
        // Deregistering the net arm was what made a paused page unable to
        // finish the setup it was paused for.
        // Cloned out for the same reason `cmd_rx` is: the borrow must be
        // released before the park. A `crossbeam` receiver clone shares the
        // channel rather than duplicating the stream, and every clone feeds the
        // one consumer path, `NetService::apply_decision`.
        let decisions = self.net.decisions();
        let mut select = crossbeam_channel::Select::new();
        let net_op = select.recv(&self.net_rx);
        // Always registered, port or not: a `storage` write by a sibling page
        // must wake a page an embedder is driving by hand too.
        let wake_op = select.recv(&self.wake_rx);
        let cmd_op = cmd_rx.as_ref().map(|rx| select.recv(rx));
        // A driver's decision about a paused request (ADR-0032 D3), registered
        // for the same reason the net arm is: it *is* the driver's turn, not
        // the page's. A suspended page resolving a pause is the interception
        // setup a driver does before `runIfWaitingForDebugger` completing, not
        // the page running behind its back — and the response it synthesizes
        // arrives as a net event, which is already allowed through.
        let decision_op = select.recv(&decisions);
        // The workers' one channel (ADR-0049 D7). Read even while suspended,
        // into a queue nothing is taken from until the page resumes: an unread
        // channel is a ready one, and the park would become a spin.
        let workers = self.hooks.workers.events();
        let worker_op = select.recv(&workers);
        // Modules that were looked through for their imports, which are only
        // asked for. So this too can go on while the page is suspended.
        let scans = &self.import_scanner.results;
        let scan_op = select.recv(scans);
        let op = match deadline {
            Some(deadline) => match select.select_deadline(deadline) {
                Ok(op) => op,
                // Timed out: the caller re-runs whatever is now due.
                Err(_) => return true,
            },
            None => select.select(),
        };
        let index = op.index();
        if index == net_op {
            match op.recv(&self.net_rx) {
                Ok(event) => self.dispatch_net_event(event),
                // Unreachable: `NetService` owns the sender for as long as the
                // page owns the service. Returning `false` rather than `true`
                // anyway, because a disconnected receiver is permanently ready
                // in a `Select` — treating it as a spurious wakeup would turn
                // the one park into a pegged core if that invariant ever broke.
                Err(_) => {
                    debug_assert!(false, "net channel disconnected while the page owns it");
                    return false;
                }
            }
        } else if index == wake_op {
            // A level trigger: the work itself is picked up by the task source
            // that owns it on the next pass.
            let _ = op.recv(&self.wake_rx);
        } else if index == worker_op {
            match op.recv(&workers) {
                Ok(event) => self.hooks.workers.accept(event),
                // Unreachable: the table holds a sender of its own.
                Err(_) => {
                    debug_assert!(false, "worker channel disconnected while the page owns it");
                    return false;
                }
            }
        } else if index == scan_op {
            match op.recv(scans) {
                Ok(scanned) => self.module_was_scanned(scanned),
                // Unreachable: the scanner has a sender of its own.
                Err(_) => {
                    debug_assert!(false, "scan channel disconnected while the page owns it");
                    return false;
                }
            }
        } else if index == decision_op {
            match op.recv(&decisions) {
                Ok(command) => self.net.apply_decision(command),
                // Unreachable: the service owns a sender for as long as the
                // page owns the service, which is exactly what keeps a
                // permanently-ready receiver out of this `Select`.
                Err(_) => {
                    debug_assert!(
                        false,
                        "decision channel disconnected while the page owns it"
                    );
                    return false;
                }
            }
        } else {
            let cmd_rx = cmd_rx.as_ref().expect("command op registered");
            debug_assert_eq!(Some(index), cmd_op);
            match op.recv(cmd_rx) {
                Ok(job) => self.accept_job(job),
                Err(_) => return false,
            }
        }
        true
    }

    /// A handle other threads use to wake this page's event loop.
    fn waker(&self) -> Sender<()> {
        self.wake_tx.clone()
    }

    /// Whether the loop is at a point an ordinary job may run at.
    ///
    /// The `navigating`/`parsing` pair is the same guard the queued-navigation
    /// drain uses, and for the same reason: `await_subresources` and
    /// `await_pending_stylesheets` park *inside* `load_document`, which holds
    /// borrows on the DOM and style engines and live parser handles. A job that
    /// evaluated script there would panic on those borrows.
    /// A suspended page is deliberately **not** excluded (ADR-0034 D3): the
    /// point of the pause is to let a driver configure the page before it
    /// starts, so refusing its commands defeats it.
    fn can_run_jobs(&self) -> bool {
        !self.in_job.get() && !self.navigating.get() && !self.shared.parsing()
    }

    /// Runs `job` now if it is safe to, otherwise parks it for the top of the
    /// loop.
    fn accept_job(&self, job: PageJob) {
        if job.is_control() || self.can_run_jobs() {
            self.run_job(job);
        } else {
            let mut stats = self.stats.get();
            stats.jobs_deferred += 1;
            self.stats.set(stats);
            self.pending_jobs.borrow_mut().push_back(job);
        }
    }

    fn run_job(&self, job: PageJob) {
        let mut stats = self.stats.get();
        stats.jobs_run += 1;
        self.stats.set(stats);
        // A control job runs *inside* whatever is on the stack (possibly
        // another job), so it must not disturb the flag.
        if job.is_control() {
            job.run(self);
            return;
        }
        let outer = self.in_job.replace(true);
        job.run(self);
        self.in_job.set(outer);
    }

    /// Task source: the jobs a nested wait parked, and those that have arrived
    /// since the loop last waited. The second kind matters to a page that never
    /// runs out of work — a worker that posts without end is enough — because
    /// such a page never waits. Returns whether any ran.
    ///
    /// Bounded by the queue length on entry, so a job that enqueues another
    /// cannot starve the page's own task sources.
    fn drain_commands(&self) -> bool {
        // A page with no port pays exactly this one branch per loop iteration.
        let Some(port) = self.cmd_rx.borrow().clone() else {
            return false;
        };
        if !self.can_run_jobs() {
            // Inside a load or another job. What may run anywhere still does,
            // or a page that never rests could not be closed while it loads.
            let mut ran = false;
            for job in port.try_iter().take(port.len()) {
                ran |= job.is_control();
                self.accept_job(job);
            }
            return ran;
        }
        let mut budget = self.pending_jobs.borrow().len() + port.len();
        let mut ran = false;
        while budget > 0 {
            // Re-checked every iteration, not once for the batch: a job may
            // suspend the page or start a navigation, and the jobs behind it
            // must then park like any other.
            if !self.can_run_jobs() {
                break;
            }
            // The parked ones came first. One at a time from the port, too: a
            // request to close has to be there for the waits inside a job that
            // came before it.
            let parked = self.pending_jobs.borrow_mut().pop_front();
            let Some(job) = parked.or_else(|| port.try_recv().ok()) else {
                break;
            };
            self.run_job(job);
            ran = true;
            budget -= 1;
            if self.closing.get() {
                break;
            }
        }
        ran
    }

    /// Whether a *budgeted* wait can make progress at all.
    ///
    /// [`Self::stop_waiting`] is the give-up test, and it is also the answer to
    /// "would looping here spin": [`Self::wait_until`] returns instantly under
    /// it, so a caller that loops around `settle` would burn a core for its
    /// whole budget rather than park. Named separately because the caller reads
    /// better for it, and because getting this wrong is invisible except as CPU.
    #[must_use]
    fn cannot_progress(&self) -> bool {
        self.stop_waiting()
    }

    /// Runs the loop until `done`, or until `budget` elapses.
    ///
    /// The one place a *budgeted* wait is expressed. There used to be three
    /// copies of this loop, and they had already drifted: `settle` folded the
    /// next rendering opportunity into its deadline while the two `await_*`
    /// loops did not, so a page with a pending animation frame and no timer
    /// parked for the whole remaining budget instead of waking to service it.
    /// Worse, that shape is what let the suspend busy-wait be fixed in one
    /// waiter and survive in the others. A fifth waiter added later gets all
    /// three rules — give up on close/suspend, fold in every deadline, stop
    /// when the command port disconnects — by construction.
    fn wait_until(&self, budget: Duration, done: impl Fn(&Self) -> bool) {
        self.wait_until_or(budget, done, |_| false);
    }

    /// [`Self::wait_until`] for a caller that has no use for what the page does
    /// after `enough`: see [`Self::run_until_stalled_or`].
    fn wait_until_or(
        &self,
        budget: Duration,
        done: impl Fn(&Self) -> bool,
        enough: impl Fn(&Self) -> bool,
    ) {
        let end = Instant::now() + budget;
        loop {
            self.run_until_stalled_or(end, &enough);
            if done(self) || self.stop_waiting() {
                return;
            }
            if Instant::now() >= end {
                return;
            }
            if !self.wait_for_work(Some(self.next_wakeup().map_or(end, |at| at.min(end)))) {
                return;
            }
        }
    }

    /// The earliest moment the loop has work of its own to do: the next timer,
    /// the next rendering opportunity when an animation frame is pending, or the
    /// moment a paused request gives up waiting for a decision.
    ///
    /// The pause deadline has to be here, not only in `drain_decisions`: an
    /// asynchronously paused request is *nothing waiting on a clock*, so a page
    /// whose only outstanding work is one would park until the caller's whole
    /// budget elapsed and only then sweep. That would put the effective release
    /// at `SUBRESOURCE_BUDGET` (30 s) rather than `DEFAULT_INTERCEPT_TIMEOUT`
    /// (20 s) — losing the one property that constant exists for, which is
    /// giving up *before* the driver's own command timeout (ADR-0032 D7).
    fn next_wakeup(&self) -> Option<Instant> {
        let render_at = self.has_to_render().then(|| self.next_render_at.get());
        [
            self.hooks.timers.next_deadline(),
            render_at,
            self.next_animation_events(),
            self.net.next_pause_deadline(),
            // A deferred await is the same shape of work as a paused request:
            // nothing is waiting on a clock, so an otherwise idle page would
            // park indefinitely and answer only when something unrelated woke
            // it. The driver would see a command that never returns.
            self.next_await_deadline(),
            self.owed_load
                .get()
                .filter(|_| !self.navigating.get())
                .map(|owed| owed.due_by),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Whether script can hear of the next rendering.
    fn has_to_render(&self) -> bool {
        self.hooks.has_pending_raf() || self.awaits_autofocus()
    }

    /// Whether a waiting loop must give up rather than park again.
    ///
    /// Two reasons, and both have to be checked *in the loop* rather than only
    /// on entry, because a `control` job delivers either of them **at the wait
    /// point itself**:
    ///
    /// - closing: a `settle` that ran its full budget after a close request
    ///   would still be executing script when the driver's bounded join gave up
    ///   and detached the thread;
    /// - suspended: the page's own work cannot progress, so a *budgeted* wait
    ///   has nothing to wait for — and worse, `next_deadline` keeps yielding
    ///   the now-past deadline of a timer a suspended page will never fire, so
    ///   each iteration would park on an elapsed instant and return instantly.
    ///   That is a pegged core for the rest of the budget: the busy-wait
    ///   ADR-0004 exists to forbid, reached through the change that was meant
    ///   to freeze the page. (`run_command_loop` is not a budgeted wait and
    ///   keeps parking for commands — see [`Page::suspend`].)
    fn stop_waiting(&self) -> bool {
        self.closing.get() || self.suspended.get()
    }

    /// Asks the loop driven by [`Page::run_command_loop`] to stop.
    ///
    /// Safe from a control job: it sets a `Cell` and nothing else.
    pub fn request_close(&self) {
        self.closing.set(true);
    }

    /// Whether a close has been requested.
    #[must_use]
    pub fn is_closing(&self) -> bool {
        self.closing.get()
    }

    /// Freezes the page's **own** work: no timers fire, no rendering
    /// opportunity runs, no queued navigation starts, and no subresource load
    /// begins.
    ///
    /// Not script-free, and deliberately so: a net event delivered while
    /// suspended still resolves the `fetch`/XHR promise waiting on it and runs
    /// a microtask checkpoint, and a driver's evaluate runs page script by
    /// definition. The line is between the page's own scheduling and the
    /// driver's turn.
    ///
    /// The driver keeps being served (ADR-0034 D3). Embedder jobs run and net
    /// events are delivered, because that is what
    /// `Target.setAutoAttach { waitForDebuggerOnStart: true }` actually means:
    /// a page paused *for* a debugger, whose whole purpose is to be inspected
    /// and configured before it starts. Freezing the protocol too is what made
    /// this unusable — a driver sends its entire session setup
    /// (`addScriptToEvaluateOnNewDocument` among it) *before*
    /// `Runtime.runIfWaitingForDebugger`, so a page that defers those commands
    /// deadlocks its own setup until the command timeout.
    pub fn suspend(&self) {
        self.suspended.set(true);
    }

    /// Whether the page is [suspended](Page::suspend).
    ///
    /// Read by a driver to answer `waitingForDebugger` honestly rather than
    /// from a flag it merely asked for.
    #[must_use]
    pub fn is_suspended(&self) -> bool {
        self.suspended.get()
    }

    /// Resumes a [suspended](Page::suspend) page. Jobs parked meanwhile run at
    /// the next pass of the loop, in the order they arrived.
    pub fn resume(&self) {
        self.suspended.set(false);
    }

    /// Event-loop counters since construction (see [`LoopStats`]).
    #[must_use]
    pub fn loop_stats(&self) -> LoopStats {
        self.stats.get()
    }

    /// Announces the file-input activations queued since the last pass
    /// (ADR-0032 D12).
    ///
    /// The handle is minted **here**, not at the click: the table lives on this
    /// type, and a driver reads the value straight back as `backendNodeId` to
    /// adopt the element. The node id is re-validated first — it is a snapshot
    /// taken on another turn of the loop, and a `click()` followed by a
    /// navigation can retire it before this runs.
    fn drain_file_choosers(&self) -> bool {
        let queued = std::mem::take(&mut *self.hooks.pending_file_choosers.borrow_mut());
        if queued.is_empty() {
            return false;
        }
        for (input, multiple) in queued {
            if self.shared.dom.borrow().get(input).is_none() {
                continue;
            }
            self.hooks.emit(PageRecord::FileChooser(FileChooserEvent {
                input,
                backend_node_id: self.node_handle(input).ok(),
                multiple,
            }));
        }
        true
    }

    /// True when the loop has nothing left to do: no timer, no pending
    /// animation frame, no in-flight subresource, no in-flight `fetch`/XHR, no
    /// worker with any of that or with a message still to handle, and no `load`
    /// event still to fire. Exactly
    /// the condition [`Page::settle`] returns on.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        !self.hooks.timers.has_live()
            && !self.has_to_render()
            && !self.has_ending_animations()
            && !self.shared.dom.borrow().has_due_events()
            && self.in_flight.get() == 0
            && self.ready_scripts.borrow().is_empty()
            && !self.script_net_pending()
            && !self.worlds.any(has_rejections)
            && self.hooks.workers.is_idle()
            && self.owed_load.get().is_none()
    }

    /// Whether *any* world has a script-initiated `fetch`/XHR in flight.
    ///
    /// The bookkeeping is per world — the promise and the `XMLHttpRequest`
    /// wrapper are that world's values (ADR-0033 D5) — so a request started
    /// inside an `<iframe>`, or from an isolated world, lives in that world's
    /// `pending_net`, not the top-level main world's. Asking only
    /// the main world's let `settle` declare the page idle while a frame's XHR was
    /// still on the wire: the caller then read state the response had not yet
    /// written, a race that showed up only under load.
    fn script_net_pending(&self) -> bool {
        self.worlds
            .any(|world| world.state().is_some_and(|state| state.net_pending() != 0))
    }

    /// Records `NetworkIdle` once a loaded document has gone
    /// [`NETWORK_IDLE_AFTER`] without a request, and returns when to look again
    /// if that is still to come.
    ///
    /// For a page run by a driver, which waits for the event and sends nothing.
    /// [`Self::settle`] records the same milestone for whoever calls it. This
    /// asks about the network alone: a page with an interval never settles.
    fn note_quiet_network(&self) -> Option<Instant> {
        if self.network_idle_recorded.get()
            || !self.load_fired.get()
            || self.in_flight.get() != 0
            || self.script_net_pending()
        {
            self.network_quiet_since.set(None);
            return None;
        }
        let since = self.network_quiet_since.get().unwrap_or_else(Instant::now);
        self.network_quiet_since.set(Some(since));
        let due = since + NETWORK_IDLE_AFTER;
        if Instant::now() < due {
            return Some(due);
        }
        self.network_idle_recorded.set(true);
        self.record_document_milestone(NavigationEventKind::NetworkIdle);
        None
    }

    /// Drives the page from `rx` until the channel closes or a control job
    /// calls [`Page::request_close`] — the whole life of a page thread.
    ///
    /// The loop lives here rather than in the driver because only this crate
    /// can install the receiver into [`Page::wait_for_work`], which is what
    /// keeps a command and a net event sharing *one* park. What a command
    /// *means* stays with the driver: a job is an opaque closure, so this crate
    /// learns nothing about browsers or protocols.
    pub fn run_command_loop(&self, rx: Receiver<PageJob>) {
        *self.cmd_rx.borrow_mut() = Some(rx);
        while !self.closing.get() {
            self.run_until_stalled_until(Instant::now() + SUBRESOURCE_BUDGET);
            if self.closing.get() {
                break;
            }
            let quiet_at = self.note_quiet_network();
            // Park until something happens. With no timer, no pending frame and
            // no network, `None` is an indefinite park — the page sleeps until
            // the driver speaks.
            // A suspended page services none of its own deadlines, so waking at
            // a timer's would spin the loop at that timer's rate — the busy-wait
            // ADR-0004 exists to prevent, reached through the change that was
            // meant to freeze the page. It still wakes for an await whose budget
            // runs out, because that is a reply the driver is owed and the one
            // deadline a suspended page does honour.
            let deadline = if self.suspended.get() {
                self.next_await_deadline()
            } else {
                // The last is not in `next_wakeup`, which the budgeted waits
                // share: they do not note it, so a moment that has passed would
                // stay the earliest one and they would spin on it.
                [self.next_wakeup(), quiet_at].into_iter().flatten().min()
            };
            if !self.wait_for_work(deadline) {
                break;
            }
        }
        // Answer whatever is still parked on a promise before the port goes
        // (ADR-0034 D1). The thread is ending, so nothing will settle these —
        // and a driver told nothing waits out its own command timeout instead.
        self.fail_pending_awaits("Target closed", |_| true);
        // Drop the port so a late `send` fails fast rather than queueing into a
        // channel nobody will read.
        self.cmd_rx.borrow_mut().take();
        // Leave the shared storage areas' notify lists. They belong to the
        // browsing context, not to this page, so a browser that opens and
        // closes pages would otherwise accumulate one dead subscriber per page
        // for the life of the context.
        self.unsubscribe_storage();
    }

    /// [`Self::run_until_stalled`] bounded by a wall-clock `deadline`. The
    /// nesting clamp already keeps a zero-delay self-reposting timer from
    /// spinning; this deadline is a hard backstop so no now-runnable workload
    /// (timers, floods of net events) can keep the loop from returning.
    fn run_until_stalled_until(&self, deadline: Instant) {
        self.run_until_stalled_or(deadline, |_| false);
    }

    /// [`Self::run_until_stalled_until`] for a caller that waits for one thing:
    /// once `done` says it is there, the loop goes on for [`EXTRA_TURNS`].
    ///
    /// Not zero, because what is ready then has always had its turn, and markup
    /// relies on it: the script after an `<iframe>` finds the frame loaded. Not
    /// until nothing is left either. A page that always has a task ready would
    /// hold the parser at every script for as long as the wait may take.
    fn run_until_stalled_or(&self, deadline: Instant, done: impl Fn(&Self) -> bool) {
        let mut extra: Option<(u32, Instant)> = None;
        let mut enough = || {
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            if !done(self) {
                extra = None;
                return false;
            }
            let (turns, since) = extra.get_or_insert((0, now));
            *turns += 1;
            *turns > EXTRA_TURNS && now.duration_since(*since) >= EXTRA_TIME
        };
        // The driver and the page take turns. A command leaves the tasks of its
        // script to the page's turn, so without one a driver that always has
        // the next command ready would keep the page from ever running them.
        let mut drivers_turn = true;
        loop {
            let mut stats = self.stats.get();
            stats.turns += 1;
            self.stats.set(stats);
            // GC finalization is bookkeeping, not page work, so it keeps
            // running even suspended — otherwise the wrapper cache would grow
            // for as long as the page is held.
            self.process_finalized();
            self.collect_gone_windows(MAX_GONE_WINDOWS);
            // A suspended page runs none of its **own** sources, but it still
            // serves the driver (ADR-0034 D3): its commands, and the answers it
            // is owed. Everything below this branch is the page's own work.
            if self.suspended.get() {
                // `process_finalized` already ran at the top of this iteration
                // and runs again on the next one, so the branch does not repeat
                // it — the only path it would add coverage for is the `return`
                // below, and a finalization deferred to the next entry costs
                // nothing.
                //
                // These five are the driver's turn, in the order the main drain
                // runs them. Every one of them is a reply the driver is waiting
                // on, and dropping any reproduces inside D3 the deadlock D1 was
                // written to remove:
                //
                // * commands — the session setup a pause exists to allow;
                // * a utility world's promise jobs, because that is where a
                //   driver's injected surface lives and nothing else pumps
                //   them, so a deferred await there would never settle;
                // * mutation records, because a driver's own evaluate mutates
                //   the DOM and its injected observer must hear about it;
                // * binding payloads, without which `exposeBinding` deadlocks
                //   exactly as it did before D1 — the driver cannot resolve a
                //   promise it has not been told about;
                // * the awaits themselves.
                let mut ran = self.drain_commands();
                ran |= self.pump_non_main_jobs();
                ran |= self.deliver_mutation_records();
                ran |= self.drain_binding_events();
                ran |= self.drain_pending_awaits();
                if !ran || self.closing.get() || Instant::now() >= deadline {
                    return;
                }
                continue;
            }
            // A script-created parser the task opened and wrote to but never
            // closed (ADR-0034 D2). `document.open(); document.write(…)` with
            // no `close()` is the legacy idiom, and a browser shows that
            // content; queueing the replacement here is what makes it appear.
            // Immediately before the navigation drain, so it commits on this
            // pass rather than the next — and under the same `parsing` guard,
            // because this loop is re-entered from *inside* `load_document`
            // (`await_subresources`, `await_pending_stylesheets`) and closing a
            // buffer there would replace the document being parsed.
            if !self.shared.parsing() {
                self.flush_unclosed_script_parser();
            }
            // A navigation queued by script (ADR-0022). It comes first because
            // it invalidates everything below it: the document, and with it
            // every queued update keyed on a node of the outgoing tree.
            //
            // The `navigating` guard keeps `load_document`'s own internal loop
            // runs from starting a second load under the first; the `parsing`
            // guard keeps a parser-inserted script from pulling the tree out
            // from under the parser holding handles into it. In both cases the
            // request simply stays queued for the outer driver.
            if !self.navigating.get()
                && !self.shared.parsing()
                && let Some(navigation) = self.shared.take_pending_navigation()
            {
                // With a driver on the port the load is left to the loop, which
                // can take commands between its tasks.
                let wait_until = if self.cmd_rx.borrow().is_some() {
                    WaitUntil::DomContentLoaded
                } else {
                    WaitUntil::Load
                };
                self.run_queued_navigation(navigation, wait_until);
                // The deadline is checked here too, not only at the bottom of
                // the loop: `MAX_CHAINED_NAVIGATIONS` bounds one *chain*, and a
                // fresh chain starts with its counter at zero every time this
                // branch runs. Two documents whose `load` handlers navigate to
                // each other would otherwise loop forever, and `settle(budget)`
                // would never return however small the budget.
                if enough() {
                    break;
                }
                // The document is gone; restart the drain order against the
                // new one rather than finishing this pass over the old.
                continue;
            }
            // The embedder's task source. After the navigation drain, because a
            // queued navigation invalidates every node id a job might be
            // holding; before the page's own sources, because a job is the
            // driver's turn and must not be starved by page work.
            if drivers_turn && self.drain_commands() {
                if self.closing.get() || enough() {
                    break;
                }
                drivers_turn = false;
                // A job may have navigated or run script; restart the drain
                // order rather than finishing this pass against a stale view.
                continue;
            }
            // An `<iframe>` that entered or left the document gains or loses
            // its browsing context *before* anything routes work at it: a
            // style update or an image in the child document needs that
            // frame's engines to already exist.
            // Commands that were not looked for count as work that is left.
            let mut progressed = !std::mem::replace(&mut drivers_turn, true);
            progressed |= self.drain_frame_updates();
            // A nested context navigating *itself* — its own script, a link
            // with no `target`, a form submission. Immediately after the frame
            // updates, and for the same reason the page's own navigation drain
            // comes first: it replaces a document, and everything below is
            // keyed on nodes of the one it replaces.
            progressed |= self.drain_frame_navigations();
            // Tasks (timers, event handlers) may have inserted/removed
            // `<style>`/`<link>` elements; apply those to the style engine.
            self.drain_style_updates();
            // DOM-created classic scripts are prepared after the mutation task
            // returns, before other newly relevant subresources.
            progressed |= self.drain_script_updates();
            // Deliver queued custom-element reactions (may run author JS that
            // mutates the DOM, so it counts as progress).
            progressed |= self.drain_custom_element_reactions();
            // Promise jobs of **every** world. Job queues are per runtime
            // (ADR-0033 D1), so a promise created in a utility world — which is
            // where a driver's whole injected surface lives — would otherwise
            // never settle: the main world's checkpoint cannot see its queue.
            progressed |= self.pump_non_main_jobs();
            // A mutation queues the compound microtask on the queue of the
            // world that *made* it, so every other world's observers would
            // never hear about it. Delivering per world at the task boundary is
            // what makes an injected `MutationObserver` work at all — which is
            // what a driver's waiting is built on.
            progressed |= self.deliver_mutation_records();
            // Scripts that have come in, or had nothing to wait for.
            progressed |= self.drain_ready_scripts();
            // `postMessage` payloads queued by another frame's script. A task
            // source, not a synchronous hop: a listener that answers with a
            // `postMessage` back would otherwise ride the native stack
            // (ADR-0035 D4).
            progressed |= self.deliver_messages();
            // The same between threads: what the page's workers sent. Starts
            // the threads of new ones, too.
            progressed |= self.drain_workers();
            // Newly connected `<img>` elements (or `src` changes) start loads.
            self.drain_image_updates();
            // Deferred `<img>` elements that have reached the viewport (lazy mode).
            self.start_visible_image_loads();
            // Elements with `background-image: url(...)` start loads too.
            self.start_background_image_loads();
            // Every load an element had queued has started by now, unless one
            // of the steps above ran script that queued another.
            if !self.has_loads_to_start() && !self.shared.global.has_pending_navigation() {
                self.net.forget_awaited_blobs();
            }
            // Inline `<svg>` elements (logos, icons) rasterize locally.
            self.rasterize_inline_svgs(&self.frames_to_render());
            // `@font-face` rules fetch their `src:` fonts.
            self.start_font_face_loads();
            // Resolve any `document.fonts.ready` promises left pending by an
            // earlier read, now that this tick's font-face scan ran (a no-op
            // unless something is actually waiting).
            self.settle_font_ready();
            // Nested documents that only now have their next deferred script, or
            // the stylesheets it must see.
            progressed |= self.drain_frame_deferred_scripts();
            // Nested documents whose last subresource came in. After every
            // source above that *starts* a load, or a frame would complete in
            // the turn before its images were even asked for.
            progressed |= self.complete_frame_loads();
            // The page's own document, which waits for theirs.
            progressed |= self.complete_load();
            // A sibling page of this browsing context wrote to a shared storage
            // area; deliver the `storage` events it owes this document.
            progressed |= self.drain_storage_events();
            // What was opened or closed owes `toggle` and `close` events.
            progressed |= self.drain_due_events();
            // Script scrolls queue `scroll` events; dispatch them as tasks.
            progressed |= self.drain_scroll_events();
            // Payloads page script handed to an `add_binding` function.
            progressed |= self.drain_binding_events();
            // Evaluations parked on a promise (ADR-0034 D1). **After** the
            // binding drain: `exposeBinding` is the shape this exists for, and
            // the driver cannot resolve the promise before it has been told the
            // binding was called.
            progressed |= self.drain_pending_awaits();
            // File-input activations, announced with a protocol handle for the
            // input (ADR-0032 D12).
            progressed |= self.drain_file_choosers();
            // Deliver ResizeObserver/IntersectionObserver notifications. Driven
            // here (not in `update_the_rendering`, which only runs with a
            // pending rAF, nor in every microtask checkpoint) so the initial
            // delivery lands before `settle()` returns and RO-mutation chains
            // converge across loop iterations (ADR-0011).
            progressed |= self.deliver_observations();
            // `PerformanceObserver` callbacks: a task, so the `mark()` or the
            // fetch that produced an entry has fully returned.
            progressed |= self.deliver_performance_entries();
            // A driver's decisions about paused requests, immediately before
            // the net events they produce (ADR-0032 D3). After the suspended
            // early-out above, because resolving a pause runs page work.
            progressed |= self.net.drain_decisions();
            while let Ok(event) = self.net_rx.try_recv() {
                self.dispatch_net_event(event);
                progressed = true;
            }
            while let Ok(scanned) = self.import_scanner.results.try_recv() {
                self.module_was_scanned(scanned);
                progressed = true;
            }
            // Rejections that the tasks above left without a handler. Before the
            // next timer, which must find the page told: a handler that comes by
            // a timer comes late (ADR-0057).
            progressed |= self.notify_rejections();
            // The ends of animations, too, come before the next timer: a page
            // often sets one for the case that it will not hear of them.
            progressed |= self.run_animations();
            if let Some(timer) = self.hooks.timers.pop_due(Instant::now()) {
                self.fire_timer(timer);
                progressed = true;
            }
            // A rendering opportunity: fire animation-frame callbacks and
            // update the rendering when the 16 ms cadence is due (D8).
            if self.has_to_render() && Instant::now() >= self.next_render_at.get() {
                self.update_the_rendering();
                self.next_render_at
                    .set(Instant::now() + Duration::from_millis(16));
                progressed = true;
            }
            if !progressed || self.closing.get() || enough() {
                break;
            }
        }
        if !self.closing.get() {
            self.collect_gone_windows(1);
        }
        self.process_finalized();
    }

    /// Runs the loop until nothing is left to do — waiting for future timers
    /// and in-flight network — or `budget` elapses.
    ///
    /// [`Page::wait_for_work`] is the crux: one blocking wait that wakes on a
    /// net event OR an embedder command OR the next timer deadline OR the
    /// budget end.
    pub fn settle(&self, budget: Duration) {
        self.wait_until(budget, Self::is_idle);
        // Idle reached rather than the budget running out — the distinction a
        // `NetworkIdle` milestone is there to record. Once per document: an
        // embedder settles after every step it takes, and one milestone per
        // call is noise the stream would never stop growing by.
        if self.is_idle() && !self.network_idle_recorded.replace(true) {
            self.record_document_milestone(NavigationEventKind::NetworkIdle);
        }
    }

    /// Blocks (bounded by `budget`) until no network request is in flight.
    fn await_subresources(&self, budget: Duration) {
        self.wait_until(budget, |page| page.in_flight.get() == 0);
    }

    /// Routes a net event to its handler: page-level async scripts stay here;
    /// everything else (fetch/XHR) is delivered to the bindings.
    fn dispatch_net_event(&self, event: NetEvent) {
        let id = event.request_id();
        // Retention and observation first, before routing consumes the event.
        // This is the one point every asynchronous response passes through;
        // the synchronous path records itself inside `fetch_blocking`.
        if !self.net.note_event(&event) {
            // A redirect, which is in the record now and nobody else's
            // business; or an auth challenge the driver said it would answer:
            // the service re-parks the request under the same id and nothing
            // downstream ever learns the response arrived (ADR-0032 D8).
            self.net.begin_auth_pause(event);
            return;
        }
        if self.script_requests.borrow().contains_key(&id) {
            self.handle_script_event(id, event);
            return;
        }
        if self.pending_sheets.borrow().contains_key(&id) {
            self.handle_stylesheet_event(id, event);
            return;
        }
        if self.pending_images.borrow().contains_key(&id) {
            self.handle_image_event(id, event);
            return;
        }
        if self.pending_fonts.borrow().contains_key(&id) {
            self.handle_font_event(id, event);
            return;
        }
        let Some(event) = self.hooks.workers.route_net_event(event) else {
            return;
        };
        // Release the net service's cancel-flag entry once a fetch/XHR request
        // reaches a terminal event (otherwise the bookkeeping grows unbounded).
        let terminal = matches!(event, NetEvent::Done { .. } | NetEvent::Error { .. });
        // Delivered to the world that started it: the `fetch` promise and the
        // `XMLHttpRequest` wrapper are that world's values, and settling them
        // from another is impossible (ADR-0033 D5). A request whose world is
        // gone — torn down by a commit — falls back to the main world, where
        // `deliver_net_event` finds no pending entry and drops it.
        let world = self.shared.global.net_world_of(id).unwrap_or(MAIN_WORLD);
        self.with_cx_in(world, |cx| oxidepage_bindings::deliver_net_event(cx, event));
        if terminal {
            self.shared.global.forget_net_world(id);
            self.net.finish(id);
        }
    }

    /// Delivers any queued custom-element reactions (constructor upgrades and
    /// lifecycle callbacks) and runs a microtask checkpoint. During parsing,
    /// elements are created/connected between scripts without a checkpoint, so
    /// this must be pumped explicitly. Returns whether any reaction ran.
    fn drain_custom_element_reactions(&self) -> bool {
        let reacted = self.with_cx(|cx| {
            let reacted = oxidepage_bindings::drain_custom_element_reactions(cx);
            // Apply connect/disconnect wrapper-retention changes in the same
            // step: adds preserve expando state, drops let detached trees free.
            oxidepage_bindings::drain_pinned_connectivity(cx);
            oxidepage_bindings::microtask_checkpoint(cx);
            reacted
        });
        // Every other world's retention too (ADR-0033 D7). An isolated world
        // otherwise drains only from its own host calls, so an idle one — which
        // is what a driver's utility world is between commands — never advances
        // its cursor, and the page-level connectivity log is trimmed below the
        // *minimum* live cursor: the log then grows by one entry per pinned-node
        // connect/disconnect for the whole life of the document.
        for world in self.worlds.all() {
            // The one already drained just above — the top-level frame's main
            // world. Every other world needs pumping here, and that now
            // includes a *child frame's* default world: it has no host calls
            // of its own while it is idle either (ADR-0035 D3).
            if world.id == MAIN_WORLD {
                continue;
            }
            self.with_cx_in(world.id, oxidepage_bindings::drain_pinned_connectivity);
        }
        reacted
    }

    // === Images (Phase 6, WP-K) ===

    /// Starts loads for every `<img>` queued by the DOM (connect / `src`
    /// change). Loads are deduplicated by absolute URL and their `in_flight`
    /// count makes `load`/`settle` wait for them.
    /// Navigates the context an `<iframe>` owns to its `src` or `srcdoc`.
    ///
    /// A task source, never a step of the attribute setter (ADR-0035 D5): a
    /// load re-enters the event loop, and the setter holds a `dom` borrow.
    ///
    /// `initial_insertion` is HTML's flag of the same name: true for the
    /// navigation that follows creating the context, false for a later `src` /
    /// `srcdoc` change. It only matters when the element names no source.
    ///
    /// Returns whether anything happened, so the loop counts it as progress.
    fn navigate_frame(&self, owner: NodeId, initial_insertion: bool) -> bool {
        let Some(frame) = self.frames.of_owner(owner) else {
            return false;
        };
        let (srcdoc, src, parent_url) = {
            let dom = self.shared.dom.borrow();
            let Some(el) = dom.get(owner).and_then(|n| n.as_element()) else {
                return false;
            };
            let attr = |name: &str| {
                el.attrs()
                    .iter()
                    .find(|a| a.name.ns.is_empty() && &*a.name.local == name)
                    .map(|a| a.value.to_string())
            };
            // Not the node document: an `<iframe>` in a shadow tree is owned
            // by its shadow root, whose "URL" is `about:blank`, and a relative
            // `src` does not resolve against that.
            let parent = dom
                .containing_document(owner)
                .unwrap_or_else(|| dom.document());
            (
                attr("srcdoc"),
                attr("src"),
                dom.document_url_of(parent).to_owned(),
            )
        };

        // `srcdoc` wins over `src`, and inherits the embedder's origin rather
        // than deriving one from a URL it does not have (ADR-0035 D4).
        if let Some(html) = srcdoc {
            self.load_frame_document(
                &frame,
                owner,
                &html,
                &parent_url,
                None,
                FrameDocument::Inheriting,
            );
            return true;
        }

        // An absent or empty `src` means `about:blank` — HTML's "shared
        // attribute processing steps" — and what that costs depends on when.
        let Some(src) = src.filter(|s| !s.trim().is_empty()) else {
            if initial_insertion {
                // On insertion the context keeps the `about:blank` it was born
                // with, and HTML runs the iframe load event steps for it: the
                // element still gets its `load`. Returning without one is how
                // `<iframe onload=…>` and `createElement('iframe')` +
                // `appendChild` waited forever — the commonest way a page (and
                // a test harness) learns a fresh frame is ready to script.
                //
                // HTML fires it synchronously inside the insertion. Here it is
                // the task that created the context (ADR-0035 D5), so a handler
                // assigned just *after* `appendChild` still runs, where a
                // browser would have fired before it existed.
                self.fire_frame_event(owner, "load");
            } else {
                // Afterwards — `src` removed or emptied — it is a navigation
                // to `about:blank` like any other, replacing whatever the frame
                // shows and firing `load` when it commits.
                let inherited = self.inherited_blank_url(owner);
                self.load_frame_document(
                    &frame,
                    owner,
                    "",
                    &inherited,
                    None,
                    FrameDocument::Inheriting,
                );
            }
            return true;
        };
        let Ok(url) = url::Url::parse(&parent_url).and_then(|base| base.join(src.trim())) else {
            self.fire_frame_event(owner, "error");
            return true;
        };
        let url = url.to_string();
        // `about:blank` has no bytes to fetch, but it is still a navigation:
        // it replaces whatever the frame was showing with an empty document
        // and fires `load` on the element. Skipping it — on the grounds that a
        // fresh context already shows `about:blank` — leaves
        // `contentWindow.location = "about:blank"` silently doing nothing, and
        // a page waiting on that `load` waits forever.
        if url == "about:blank" {
            // …and it inherits the embedder's origin, exactly as the document
            // the context was born with does.
            self.load_frame_document(
                &frame,
                owner,
                "",
                &parent_url,
                None,
                FrameDocument::Inheriting,
            );
            return true;
        }

        self.load_frame_url(&frame, owner, &url, &self.initiator_for(owner), None);
        true
    }

    /// Gives a freshly created document the skeleton HTML says it has.
    ///
    /// The parser over an empty input, rather than three hand-built nodes:
    /// that is the same code path `load_frame_document` takes, so the initial
    /// `about:blank` and every later commit cannot disagree about what an empty
    /// document contains.
    fn seed_blank_document(&self, document: NodeId) {
        let mut parser = Parser::new_document_shared_at(
            Rc::clone(&self.shared.dom),
            document,
            ParseOptions::default(),
        );
        parser.push_input("".into());
        // No input means no `ParseSignal::Script`, so there is no loop to run.
        let _ = parser.run();
        let _parse_errors = parser.finish_shared();
        self.drain_style_updates();
    }

    /// The URL an `about:blank` document embedded by `owner` inherits.
    ///
    /// HTML gives such a document its creator's origin **and** its creator's
    /// base URL, and this engine spells both as the document's URL — the rule
    /// ADR-0035 D4 states and `srcdoc` already follows. Deriving them from
    /// `about:blank` instead is what made every src-less `<iframe>` read as
    /// cross-origin from a page with a real address, so `contentDocument` was
    /// null for `createElement('iframe')` + `appendChild` + write, the
    /// commonest idiom there is.
    fn inherited_blank_url(&self, owner: NodeId) -> String {
        let dom = self.shared.dom.borrow();
        let embedder = dom
            .containing_document(owner)
            .unwrap_or_else(|| dom.document());
        dom.document_url_of(embedder).to_owned()
    }

    /// Fetches `url` and commits it as the frame's document.
    ///
    /// Shared by the `src` attribute path and by a navigation the frame's own
    /// script asked for, so both produce the same milestones.
    fn load_frame_url(
        &self,
        frame: &Rc<frame::Frame>,
        owner: NodeId,
        url: &str,
        initiator: &Initiator,
        body: Option<oxidepage_bindings::NavigationBody>,
    ) {
        // `about:blank` has no bytes to fetch, but it is still a navigation —
        // and the document it commits inherits the embedder's origin rather
        // than deriving an opaque one from `about:`.
        if url == "about:blank" {
            let inherited = self.inherited_blank_url(owner);
            self.load_frame_document(
                frame,
                owner,
                "",
                &inherited,
                None,
                FrameDocument::Inheriting,
            );
            return;
        }
        // A form submission targeting this frame carries its entry list, and
        // dropping it would turn a POST into a GET of the same URL — a
        // different request with the same shape, which is the worst kind of
        // silent divergence.
        let request = match body {
            Some(body) => NetRequest {
                top_level: false,
                ..NetRequest::form_navigation(
                    url.to_owned(),
                    body.bytes,
                    body.content_type,
                    Some(initiator),
                )
            },
            None => NetRequest::frame_navigation(url, initiator),
        }
        .in_frame(frame.id());
        let request = with_awaited_blob(&self.net, request);
        match self.net.fetch_blocking(request) {
            Ok(outcome) => {
                let final_url = outcome.head.final_url.clone();
                let transport = header_content_type(&outcome.head.headers)
                    .as_deref()
                    .and_then(content_type_charset)
                    .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()));
                let decoded =
                    oxidepage_dom::decode::decode_document_bytes(&outcome.body, transport);
                let last_modified = header_value(&outcome.head.headers, "last-modified");
                frame
                    .shared()
                    .set_referrer(initiator.referrer_for(&final_url).unwrap_or_default());
                self.load_frame_document(
                    frame,
                    owner,
                    &decoded.text,
                    &final_url,
                    last_modified,
                    FrameDocument::Fetched,
                );
            }
            Err(error) => {
                self.hooks
                    .report_resource_error(format!("iframe `{url}`: {error}"));
                self.fire_frame_event(owner, "error");
            }
        }
    }

    /// Runs the navigations nested contexts have queued for themselves.
    ///
    /// A frame's own script navigating it — `location.href = ...`, a link with
    /// no `target`, a form submission — queues on **that frame's**
    /// `FrameShared`, and nothing drained it: the page reads the top-level
    /// frame's queue alone, so every such navigation was silently dropped
    /// (ADR-0035 D5).
    fn drain_frame_navigations(&self) -> bool {
        self.drain_frame_navigations_if(|_| true)
    }

    /// [`Self::drain_frame_navigations`], for the contexts whose next one is
    /// `wanted`.
    fn drain_frame_navigations_if(&self, wanted: fn(&PendingNavigation) -> bool) -> bool {
        let mut progressed = false;
        for frame in self.frames.pre_order() {
            // The list is a snapshot, and a navigation performed inside this
            // loop retires the whole subtree beneath the context it commits
            // (`load_frame_document` → `detach_below`). So a frame this `Vec`
            // still holds by `Rc` may already be gone by the time we reach it —
            // parent and child both queueing in one task batch is enough. The
            // re-check must come *first*: reading `frame.document()` for the
            // referrer panics on the freed id, and when a JS wrapper pinned that
            // document instead there is no panic at all — the load simply
            // commits into a context no longer in the table, adding a rendered
            // root nothing removes and a world `release_frame` never reclaims.
            if self.frames.get(frame.id()).is_none() {
                continue;
            }
            let Some(owner) = frame.owner() else {
                continue; // the top-level frame has its own drain
            };
            let Some(navigation) = frame.shared().take_pending_navigation_if(wanted) else {
                continue;
            };
            progressed = true;
            // This context's *own* current URL. It is the right answer for the
            // two arms that are not a fetch — `ReplaceDocument` keeps the URL
            // (`document.open()` does not move it) and a `javascript:` URL is
            // evaluated with this document as its base. Only `Load` needs the
            // initiator, and it carries its own.
            let current = self
                .shared
                .dom
                .borrow()
                .document_url_of(frame.document())
                .to_owned();
            match navigation {
                oxidepage_bindings::PendingNavigation::Load {
                    url,
                    body,
                    download,
                    initiator,
                    ..
                } => {
                    if download.is_some() {
                        // A download is the operator's decision and the page's
                        // machinery, neither of which is per frame yet.
                        self.hooks.report_resource_error(String::from(
                            "a download initiated inside a frame is not implemented",
                        ));
                        continue;
                    }
                    // The initiating document, not this frame's own previous
                    // URL: a `target="side"` link or form queues here from
                    // another context, and borrowing the target's URL made the
                    // `Referer` self-referential after the first such
                    // navigation (ADR-0035 D10).
                    let initiator = initiator.unwrap_or_else(|| frame.shared().initiator());
                    self.load_frame_url(&frame, owner, &url, &initiator, body);
                }
                oxidepage_bindings::PendingNavigation::ReplaceDocument { html, .. } => {
                    self.load_frame_document(
                        &frame,
                        owner,
                        &html,
                        &current,
                        None,
                        FrameDocument::Reopened,
                    );
                }
                oxidepage_bindings::PendingNavigation::JavaScriptUrl { source } => {
                    if self.may_run_script(&frame) {
                        let world = frame.shared().default_world();
                        let source = ScriptSource::own(source);
                        let names = (&*current, &*current);
                        self.eval_classic_in(frame.shared(), world, &source, names, None);
                    }
                }
                oxidepage_bindings::PendingNavigation::Traverse { delta } => {
                    // A frame's history is replace-only (ADR-0035 D10), so
                    // there is nothing to traverse. Reported rather than
                    // silently ignored: a page whose `history.back()` does
                    // nothing deserves to be told why.
                    self.hooks.report_resource_error(format!(
                        "history.go({delta}) inside a frame: a nested context has a \
                         replace-only history, so there is no entry to traverse to"
                    ));
                }
            }
        }
        progressed
    }

    /// Has a document that came with the page, and not from a request, say it
    /// was referred to by the one around it.
    fn refer_frame_to_embedder(&self, frame: &frame::Frame, owner: NodeId) {
        let embedder = self.initiator_for(owner);
        frame
            .shared()
            .set_referrer(embedder.referrer().unwrap_or_default());
    }

    /// Replaces a frame's document with one parsed from `html`.
    ///
    /// Always a *fresh* document node rather than a reparse into the existing
    /// one, so there is a single code path for the initial `about:blank`
    /// replacement and for every later navigation, and so every id the old
    /// document handed out dies by the ordinary generation bump when its slots
    /// are freed.
    fn load_frame_document(
        &self,
        frame: &Rc<frame::Frame>,
        owner: NodeId,
        html: &str,
        url: &str,
        last_modified: Option<String>,
        kind: FrameDocument,
    ) {
        if kind != FrameDocument::Reopened {
            frame.shared().end_window();
            let origin = match kind {
                FrameDocument::Fetched => DocumentOrigin::of_url(url),
                _ => self.origin_embedding(owner),
            };
            frame
                .shared()
                .set_document_origin(self.sandbox_of(owner), origin);
        }
        if kind == FrameDocument::Inheriting {
            self.refer_frame_to_embedder(frame, owner);
        }
        // The outgoing document's own nested contexts go with it. A commit
        // replaces the document rather than mutating it, so nothing queues a
        // disconnection for the `<iframe>`s it held — exactly the case
        // `reset_document_state` handles for the page (ADR-0035 D1).
        self.discard_frames(self.frames.detach_below(frame.id()));
        // And its workers.
        self.hooks.workers.stop_frame(frame.id());
        // The outgoing document's blob URLs, as for the top level in
        // `reset_document_state`; `html` is already fetched.
        self.net.revoke_blob_urls_created_by(frame.id());
        let previous = frame.document();
        let document = {
            let mut dom = self.shared.dom.borrow_mut();
            let document =
                dom.create_document(oxidepage_dom::node::DocumentData::html(url.to_owned()));
            dom.add_rendered_root(document);
            dom.set_content_document(owner, Some(document));
            dom.remove_rendered_root(previous);
            document
        };
        frame.shared().set_document(document);
        frame.shared().set_last_modified(last_modified);
        // The outgoing document's `load`, if still owed, is never coming, and
        // nor are its scripts; the new one starts its lifecycle over.
        frame.set_load_pending(false);
        frame.take_deferred();
        self.drop_scripts_of(previous);
        for image in self.pending_images.borrow_mut().values_mut() {
            if image.frame == Some(frame.id()) {
                // Still wanted by the store, but no longer by this document.
                image.frame = None;
            }
        }
        if kind != FrameDocument::Reopened {
            frame.shared().start_window_clock();
        }
        frame.shared().mark_timing(TimingMilestone::NavigationStart);
        self.shared.global.unregister_frame(previous);
        self.shared.global.register_frame(document, frame.shared());
        // Layout first: `font_metrics_factory` captures the font collection of
        // the engine it is called on, so a style engine built from the outgoing
        // one would resolve `ex`/`ch`/`ic` against the previous document's
        // fonts (the same ordering `reset_document_state` documents).
        let viewport = self.viewport.get();
        // Still the page's one image store (ADR-0035 D7): a load decodes into
        // that one, and an engine with its own would never see the pixels.
        let images = self.shared.layout.borrow().image_store();
        let mut layout = LayoutEngine::with_image_store(viewport, Some(images));
        layout.set_budget(self.layout_budget.get());
        let mut style = StyleEngine::for_document(&self.shared.dom.borrow(), document, viewport);
        style.set_font_metrics_provider(layout.font_metrics_factory());
        *frame.shared().style.borrow_mut() = style;
        *frame.shared().layout.borrow_mut() = layout;

        // `window.document` is a non-configurable data property, so it cannot
        // be re-pointed at the replacement — the frame's realm is rebuilt
        // instead. Two passes, as always: every doomed world's values are
        // released while its runtime is alive, and only then is the realm
        // dropped.
        let retired: Vec<u64> = self
            .worlds_in(frame.id())
            .into_iter()
            .map(|world| world.context_id)
            .collect();
        let realms = self.release_frame_worlds(frame.id(), previous);
        drop(realms);
        // The registry the table falls back on when no `WorldEnter` is
        // installed. Cleared *whole*, not merely of its isolated worlds: the
        // frame's default world is re-minted below, so keeping the outgoing one
        // would leave a dead id in `world_ids()` — and one more on every
        // subsequent navigation of this frame.
        frame.shared().forget_worlds();
        if let Err(error) = self.install_frame_main_world(frame) {
            self.hooks
                .report_resource_error(format!("iframe realm: {error}"));
            return;
        }
        // Before a byte of the document is parsed, exactly as for the top-level
        // frame: that ordering is the whole contract of an init script.
        self.ensure_init_script_worlds(frame.id());
        self.run_init_scripts_in(frame.id());

        frame
            .shared()
            .mark_timing(TimingMilestone::ResponseEndDomLoading);
        let mut parser = Parser::new_document_shared_at(
            Rc::clone(&self.shared.dom),
            document,
            ParseOptions::default(),
        );
        parser.push_input(html.into());
        // Local until the parse ends: a script of this document can load
        // another frame, or this one again.
        let mut deferred = VecDeque::new();
        loop {
            let signal = parser.run();
            self.drain_style_updates();
            match signal {
                ParseSignal::InputExhausted => break,
                ParseSignal::Script(node) => {
                    self.execute_frame_script(node, &mut deferred);
                    self.prepare_scripts_before_parsing_on();
                }
            }
        }
        let _parse_errors = parser.finish_shared();
        self.drain_style_updates();

        // The outgoing document may still be wrapped by the embedder, and a
        // pinned node pins its node document (ADR-0017 D3) — so this is a
        // request, not an order.
        if !self.shared.parsing() {
            let mut dom = self.shared.dom.borrow_mut();
            if !dom.observers().has_pending_records() {
                dom.free_detached_tree_if_unpinned(previous);
            }
        }
        // The realm was rebuilt, so the frame's execution context id moved.
        // A driver that cached the old one would evaluate into a context that
        // no longer exists (ADR-0035 D9).
        self.record_frame_retiring(FrameEventKind::Navigated, frame, retired);
        // Unless one of its scripts has replaced it, and the end is another's.
        if frame.document() == document {
            self.end_frame_parse(frame, deferred);
        }
    }

    /// HTML's "the end" for a nested document: its deferred scripts, then
    /// `DOMContentLoaded`, up to the point where it waits for its subresources
    /// ([`Self::complete_frame_loads`] does the rest).
    fn end_frame_parse(&self, frame: &Rc<frame::Frame>, deferred: VecDeque<NodeId>) {
        frame.shared().mark_timing(TimingMilestone::DomInteractive);
        self.fire_ready_state_change(frame);
        frame.set_load_pending(true);
        frame.set_deferred(deferred);
        self.run_frame_deferred_scripts(frame);
    }

    /// Runs what `frame` deferred, as far as it is there, and when that is over
    /// announces `DOMContentLoaded`. A stylesheet of the document that is still
    /// loading holds them up: such a script measures what it finds. Returns
    /// whether anything has run.
    ///
    /// The top-level document waits; a nested one is loaded from the event loop
    /// and cannot (ADR-0035 D5), so it is asked again on each turn. With nothing
    /// deferred there is nothing to hold up.
    fn run_frame_deferred_scripts(&self, frame: &Rc<frame::Frame>) -> bool {
        let mut progressed = false;
        while let Some(node) = frame.next_deferred() {
            if self.has_pending_sheet(frame.id()) {
                return progressed;
            }
            let Some(completed) = self.ready_in_turn.borrow_mut().remove(&node) else {
                return progressed;
            };
            frame.forget_deferred(node);
            self.finish_queued_script(completed);
            progressed = true;
            // It may have removed the `<iframe>`, or the one of another frame;
            // the context itself goes only when the loop gets to it, and with it
            // the scripts that are left.
            if !self.has_container(frame) {
                return true;
            }
        }
        if frame.take_deferred().is_none() || !self.has_container(frame) {
            return progressed;
        }
        frame
            .shared()
            .mark_timing(TimingMilestone::DomContentLoadedStart);
        self.fire_document_event(frame, "DOMContentLoaded", true);
        frame
            .shared()
            .mark_timing(TimingMilestone::DomContentLoadedEnd);
        true
    }

    /// Whether the `<iframe>` holding `frame` is still in its document, and that
    /// of every frame around it.
    fn has_container(&self, frame: &frame::Frame) -> bool {
        let dom = self.shared.dom.borrow();
        let is_in_place = |frame: &frame::Frame| {
            frame.owner().is_none_or(|owner| {
                dom.get(owner)
                    .is_some_and(oxidepage_dom::node::Node::is_connected)
            })
        };
        if !is_in_place(frame) {
            return false;
        }
        let mut parent = frame.shared().parent_frame();
        while let Some(id) = parent {
            match self.frames.get(id) {
                Some(around) if is_in_place(&around) => parent = around.shared().parent_frame(),
                _ => return false,
            }
        }
        true
    }

    /// Whether a stylesheet of `frame`'s document is still loading.
    fn has_pending_sheet(&self, frame: FrameId) -> bool {
        self.pending_sheets
            .borrow()
            .values()
            .any(|sheet| self.frame_of(sheet.node).is_some_and(|f| f.id() == frame))
    }

    /// Task source: the nested documents whose deferred scripts were waiting for
    /// a stylesheet, or for the script itself.
    fn drain_frame_deferred_scripts(&self) -> bool {
        let mut progressed = false;
        for frame in self.frames.pre_order() {
            progressed |= self.run_frame_deferred_scripts(&frame);
        }
        progressed
    }

    /// Task source: finishes every nested document that has nothing left to
    /// wait for — `complete`, `load` on its window, then `load` on the
    /// `<iframe>` in the embedder's realm.
    ///
    /// A drain and not a wait inside [`Self::load_frame_document`]: that runs
    /// from this loop, and waiting for the network there would re-enter it
    /// (ADR-0035 D5). The top-level document needs no part in this: it waits on
    /// the page-wide in-flight count, and a frame held up here is held up by a
    /// request that count includes.
    ///
    /// Not while the page's parser is stopped at a script, though the loop turns
    /// there too: `<iframe id=f …></iframe><script>f.onload = …</script>` is an
    /// everyday idiom, and it works because a browser gets to the script first.
    fn complete_frame_loads(&self) -> bool {
        if self.frames.len() == 1 || self.shared.parsing() {
            return false;
        }
        let mut progressed = false;
        // Reversed pre-order puts a nested context before its embedder, whose
        // own `load` waits for it.
        for frame in self.frames.pre_order().iter().rev() {
            // Asked per frame: the `load` handler of the one before may have
            // inserted an image into this one, and that load has not started.
            if self.has_loads_to_start() {
                break;
            }
            if !frame.load_pending() || self.frame_load_delayed(frame) {
                continue;
            }
            progressed = true;
            frame.set_load_pending(false);
            frame
                .shared()
                .mark_timing(TimingMilestone::DomCompleteLoadStart);
            self.fire_ready_state_change(frame);
            self.fire_window_load(frame);
            frame.shared().mark_timing(TimingMilestone::LoadEnd);
            // Its own `load` handler may have removed the element, and a context
            // without a container has nothing to report to.
            if let Some(owner) = frame.owner()
                && self.has_container(frame)
            {
                self.fire_frame_event(owner, "load");
            }
        }
        progressed
    }

    /// Whether something still delays `frame`'s `load`: a request made by its
    /// document, or a nested context that has not finished either.
    fn frame_load_delayed(&self, frame: &frame::Frame) -> bool {
        if self.frames.has_loading_child(frame.id()) || frame.has_deferred() {
            return true;
        }
        let ours = |node: NodeId| self.frame_of(node).is_some_and(|f| f.id() == frame.id());
        let document = frame.document();
        let waiters = self.image_waiters.borrow();
        self.has_pending_sheet(frame.id())
            || self
                .script_requests
                .borrow()
                .values()
                .any(|script| script.document == document)
            || self
                .graphs
                .borrow()
                .iter()
                .any(|graph| graph.document == document)
            || self
                .ready_in_turn
                .borrow()
                .values()
                .chain(&*self.ready_scripts.borrow())
                .any(|script| script.document == document)
            || self.pending_images.borrow().values().any(|image| {
                image.frame == Some(frame.id())
                    // One request serves every `<img>` of the page with that
                    // URL, whichever frame asked first.
                    || waiters
                        .get(&image.url)
                        .is_some_and(|nodes| nodes.iter().any(|&node| ours(node)))
            })
            || self
                .pending_fonts
                .borrow()
                .values()
                .any(|font| font.frame == frame.id())
    }

    /// The origin of the document an `<iframe>` element is in, which its
    /// `srcdoc` and `about:blank` documents share.
    fn origin_embedding(&self, owner: NodeId) -> DocumentOrigin {
        self.frame_of(owner)
            .map_or_else(DocumentOrigin::opaque, |frame| {
                frame.shared().document_origin()
            })
    }

    /// The `sandbox` restrictions the context of an `<iframe>` element runs
    /// under: the ones the element asks for, on top of those of the context it
    /// is in (ADR-0047). Without the second half a sandboxed document leaves
    /// its sandbox by embedding a frame that has none.
    ///
    /// The attribute's *presence* is what restricts; each token gives one
    /// restriction back. An absent attribute adds none.
    fn sandbox_of(&self, owner: NodeId) -> Sandbox {
        let embedder = self
            .frame_of(owner)
            .map_or_else(Sandbox::unrestricted, |frame| frame.shared().sandbox());
        let dom = self.shared.dom.borrow();
        let value = dom
            .get(owner)
            .and_then(|node| node.as_element())
            .and_then(|el| {
                el.attrs()
                    .iter()
                    .find(|a| a.name.ns.is_empty() && &*a.name.local == "sandbox")
                    .map(|a| a.value.to_string())
            });
        value
            .map_or_else(Sandbox::unrestricted, |value| Sandbox::parse(&value))
            .within(embedder)
    }

    /// Runs one parser-encountered `<script>` of a frame's document, or starts to
    /// load it, and notes in `deferred` what is to run after the parse.
    ///
    /// Unlike the top-level document's, a script that the parser waits for does
    /// not wait for the stylesheets before it, which is recorded as a limit.
    fn execute_frame_script(&self, node: NodeId, deferred: &mut VecDeque<NodeId>) {
        let Some((frame, script)) = self.prepare_parsed_script(node) else {
            return;
        };
        match turn_of_parsed(&script) {
            Some(turn) => {
                if turn == Turn::AfterTheParse {
                    deferred.push_back(node);
                }
                self.start_script(&frame, script, turn);
            }
            None => self.run_classic_script(script),
        }
    }

    /// Fires `load` or `error` on an `<iframe>` element, in the **embedding**
    /// document's world — the element lives there, not in the frame.
    /// `load`/`error` on an `<iframe>` element — dispatched in the world of the
    /// frame that *embeds* it, which for a nested `<iframe>` is not the page's.
    fn fire_frame_event(&self, owner: NodeId, kind: &str) {
        self.with_cx_in(self.world_of_node(owner), |cx| {
            if let Err(e) = oxidepage_bindings::fire_simple_event(
                cx,
                EventTargetKey::Node(owner),
                kind,
                /* bubbles */ false,
            ) {
                report_throw(&self.hooks, e);
            }
            oxidepage_bindings::microtask_checkpoint(cx);
        });
    }

    /// Delivers every queued `postMessage` into its target frame's world.
    ///
    /// Entered per target rather than dispatched from the sender's realm: the
    /// body is deserialized in the *receiver's* realm, which is what keeps each
    /// `JsValue` inside its own runtime (ADR-0035 D4).
    fn deliver_messages(&self) -> bool {
        // What a frame has to say to the page waits for the page to parse, for
        // the reason `complete_frame_loads` gives: `<iframe …></iframe><script>
        // onmessage = …</script>` works because a browser gets to the script
        // first, and here the loop turns before it with the frame loaded.
        let parsing = self.shared.parsing();
        let main = oxidepage_base::MAIN_FRAME;
        let messages = self
            .shared
            .global
            .take_messages(|m| !parsing || m.target != main || m.source == main);
        let mut delivered = false;
        for message in messages {
            let Some(state) = self.shared.global.frame_state(message.target) else {
                continue; // the target context went away between queue and drain
            };
            let world = state.default_world();
            if self
                .with_cx_in(world, |cx| {
                    oxidepage_bindings::deliver_message(cx, &message);
                })
                .is_some()
            {
                delivered = true;
            }
        }
        delivered
    }

    /// Creates and discards nested browsing contexts for the `<iframe>`
    /// elements the DOM reported entering or leaving a rendered document.
    ///
    /// A task source, never a step of `flush_layout`: creating a context
    /// evaluates `bootstrap.js` in a fresh realm, and layout is flushed from
    /// inside JS getters (`offsetWidth`) under live `RefCell` borrows.
    fn drain_frame_updates(&self) -> bool {
        let updates = self.shared.dom.borrow_mut().take_frame_updates();
        let mut progressed = false;
        // Elements already navigated by this batch. `navigate_frame` reads the
        // attributes as they are *now*, not as they were when the update was
        // queued, so a second `SourceChanged` for the same element in one
        // batch would navigate to the very same place again and fire a second
        // `load`. `a.src = x; a.src = y` is one navigation in a browser (the
        // second cancels the first), and so is `appendChild(a); a.src = x`.
        let mut navigated: HashSet<NodeId> = HashSet::new();
        for update in updates {
            progressed |= match update {
                oxidepage_dom::FrameUpdate::Connected(owner) => {
                    // A context first, then its initial navigation: an
                    // `<iframe src>` in the parsed markup gains both in one
                    // turn, in that order.
                    // Or already given one by the host call that inserted it
                    // (ADR-0045), in which case only the navigation is owed.
                    let early = self.attached_early.borrow_mut().remove(&owner);
                    let attached = early == Some(true) || self.attach_child_frame(owner);
                    if attached {
                        navigated.insert(owner);
                    }
                    attached && self.navigate_frame(owner, /* initial_insertion */ true)
                }
                oxidepage_dom::FrameUpdate::SourceChanged(owner) => {
                    navigated.insert(owner)
                        && self.navigate_frame(owner, /* initial_insertion */ false)
                }
                oxidepage_dom::FrameUpdate::Renamed(owner) => self.rename_frame(owner),
                oxidepage_dom::FrameUpdate::Disconnected(owner) => {
                    // A removed-and-reinserted element gets a new context,
                    // which its `Connected` will navigate.
                    navigated.remove(&owner);
                    self.attached_early.borrow_mut().remove(&owner);
                    self.detach_child_frame(owner)
                }
            };
            // The queue's pin (`push_frame_update`), released only after the
            // transition is done — the disconnect path reaches the element to
            // find which context to discard.
            self.release_load_pin(update.node());
        }
        progressed
    }

    /// Gives an `<iframe>` its nested browsing context: a document, a style and
    /// layout engine pair, and a realm.
    ///
    /// HTML creates the context when the element is inserted, independently of
    /// `src`, so the document here is always `about:blank`; navigating it is a
    /// separate task.
    fn attach_child_frame(&self, owner: NodeId) -> bool {
        // The element may have been removed and re-added, or freed, between the
        // queue and this drain.
        if self.frames.of_owner(owner).is_some() {
            return false;
        }
        let was_attaching = self.attaching_frame.replace(true);
        let attached = self.attach_child_frame_inner(owner);
        self.attaching_frame.set(was_attaching);
        attached
    }

    /// Creates the contexts of `<iframe>`s connected by the host call that is
    /// returning to script (ADR-0045), so `contentDocument` and
    /// `contentWindow` answer before the next statement — HTML creates the
    /// context during the insertion itself.
    ///
    /// The queued `Connected` entries stay where they are: their drain still
    /// navigates each frame to its `src`/`srcdoc` and releases its pin, and
    /// [`Self::attached_early`] tells that drain the context already exists.
    /// Nothing happens while another context is being built (see
    /// [`Self::attaching_frame`]), or for an element no longer connected by the
    /// time the call returned.
    fn attach_connected_frames_now(&self) {
        if self.attaching_frame.get() {
            return;
        }
        let owners = self.shared.dom.borrow().pending_frame_connects();
        for owner in owners {
            if self.attached_early.borrow().contains_key(&owner) {
                continue;
            }
            let connected = self
                .shared
                .dom
                .borrow()
                .get(owner)
                .is_some_and(oxidepage_dom::node::Node::is_connected);
            // Not connected any more: its own `Disconnected` follows in the
            // queue, and a reinsertion raises the signal again.
            if connected {
                let attached = self.attach_child_frame(owner);
                self.attached_early.borrow_mut().insert(owner, attached);
            }
        }
    }

    fn attach_child_frame_inner(&self, owner: NodeId) -> bool {
        let Some(parent) = self.frame_of(owner) else {
            return false;
        };
        if !self.frames.has_room_under(parent.id()) {
            self.hooks.report_resource_error(format!(
                "refusing to create a nested browsing context: a page may hold at most {} frames, \
                 nested at most {} deep",
                frame::MAX_FRAMES_PER_PAGE,
                frame::MAX_FRAME_DEPTH,
            ));
            return false;
        }

        // A fresh document in the shared arena, rendered from the moment it
        // exists — that is what makes style, layout and resource loading reach
        // it (ADR-0035 D1).
        let blank_url = self.inherited_blank_url(owner);
        let document = {
            let mut dom = self.shared.dom.borrow_mut();
            let document = dom.create_document(oxidepage_dom::node::DocumentData::html(blank_url));
            dom.add_rendered_root(document);
            document
        };
        let viewport = self.viewport.get();
        let parent_shared = Rc::clone(parent.shared());
        let frame = self.frames.attach(parent.id(), owner, |id| {
            parent_shared.new_child(id, document, viewport)
        });
        // `bindings` builds the engine and knows nothing of the page's budget,
        // so a nested context is bounded from the moment it exists rather than
        // from its first flush — the window in between is where a script's
        // `offsetWidth` reaches an unbudgeted reflow (ADR-0037 D1).
        frame
            .shared()
            .layout
            .borrow_mut()
            .set_budget(self.layout_budget.get());
        // What `iframe.contentDocument` reads. Recorded on the element rather
        // than looked up through the frame table, because `bindings` cannot see
        // the table and this is a plain structural fact — the mirror of an
        // element's `shadow_root`.
        self.shared
            .dom
            .borrow_mut()
            .set_content_document(owner, Some(document));
        // So a member reaching a node of this frame from *another* realm finds
        // the right engines (ADR-0035 D1).
        self.shared.global.register_frame(document, frame.shared());
        // Its sandboxing flags apply from the moment the context exists — not
        // from its first *load*. The initial `about:blank` document is
        // scriptable and reachable (`contentDocument`), so an unrestricted
        // window between attach and the `srcdoc`/`src` commit is long enough
        // for an embedder to append a `<script>` into a frame it declared
        // `sandbox` without `allow-scripts` (ADR-0035 D11). Before the realm,
        // which reads the document's origin as it is built.
        frame
            .shared()
            .set_document_origin(self.sandbox_of(owner), self.origin_embedding(owner));
        self.refer_frame_to_embedder(&frame, owner);
        if let Err(error) = self.install_frame_main_world(&frame) {
            // Roll the half-built context back rather than leave a frame whose
            // document is rendered but which can never run a script.
            // **Unannounced**: nothing has reported this frame yet — the
            // `Attached` event is emitted below, once the worlds exist — so a
            // `Detached` here would name an id no driver has ever seen.
            self.tear_down_frames(&self.frames.detach(frame.id()));
            self.hooks
                .report_resource_error(format!("nested browsing context: {error}"));
            return false;
        }
        // HTML seeds a fresh context's name from the attribute; `window.name`
        // may then change it from inside.
        frame.shared().set_name(&self.frame_name_attr(owner));
        // A fresh `about:blank` is an *HTML* document: `<html><head><body>`,
        // built by running the parser over no input at all. Without this the
        // document node has no children, so `contentDocument.body` is null and
        // the `createElement('iframe')` + `appendChild` + write idiom — the
        // whole point of a reachable initial document — cannot start.
        self.seed_blank_document(document);
        self.ensure_init_script_worlds(frame.id());
        self.run_init_scripts_in(frame.id());
        // Reported only once every world exists: the event carries them, and a
        // driver caching a context list that was still empty would never learn
        // about the frame's utility world. Reporting it last also means a frame
        // rolled back above was never announced at all.
        self.record_frame(FrameEventKind::Attached, &frame);
        true
    }

    /// Points a context's name at its `<iframe name>` attribute.
    ///
    /// HTML makes the attribute authoritative on change, and the name is what a
    /// `target="..."` link resolves against — so a rename has to reach the
    /// context, not just the element (ADR-0035 D10).
    fn rename_frame(&self, owner: NodeId) -> bool {
        let Some(frame) = self.frames.of_owner(owner) else {
            return false;
        };
        let name = self.frame_name_attr(owner);
        if frame.shared().name() == name {
            return false;
        }
        frame.shared().set_name(&name);
        true
    }

    /// The `<iframe name>` attribute value, or the empty string.
    fn frame_name_attr(&self, owner: NodeId) -> String {
        self.shared
            .dom
            .borrow()
            .get(owner)
            .and_then(|node| attr_value(node, "name"))
            .unwrap_or_default()
    }

    /// Builds the default world of a freshly attached frame.
    fn install_frame_main_world(&self, frame: &Rc<frame::Frame>) -> Result<(), String> {
        let (realm, group) = self
            .new_frame_realm(frame.shared())
            .map_err(|e| e.to_string())?;
        // A fresh id, not `MAIN_WORLD`: world ids are unique page-wide because
        // the table is flat, and id 0 is the *top-level* frame's default world
        // (ADR-0035 D3).
        let id = self.worlds.next_id();
        // **Before** the install, not after. `install_late_globals` gates the
        // main-world-only globals on `WorldState::is_main()`, which is
        // `id == frame.default_world()` — and a fresh child frame still says
        // `MAIN_WORLD` here. Installing first made every nested frame's own
        // default world read as isolated, so `customElements` was never
        // installed in any of them.
        frame.shared().set_default_world(id);
        let state = oxidepage_bindings::install_world(&realm, frame.shared(), id, "", group)
            .map_err(|e| e.to_string())?;
        self.add_world(id, frame.shared(), "", realm, state);
        Ok(())
    }

    /// Discards the browsing context an `<iframe>` owned, with everything
    /// nested inside it.
    fn detach_child_frame(&self, owner: NodeId) -> bool {
        let Some(frame) = self.frames.of_owner(owner) else {
            return false;
        };
        let doomed = self.frames.detach(frame.id());
        if doomed.is_empty() {
            return false;
        }
        self.discard_frames(doomed);
        true
    }

    /// Reports a browsing context appearing or going away.
    ///
    /// The worlds are read here, **including on a detach**: `discard_frames`
    /// reports before it tears anything down precisely so the ids of the
    /// contexts that are about to die can be named. A driver told nothing keeps
    /// them in its map forever and routes later work at a realm that is gone.
    fn record_frame(&self, kind: FrameEventKind, frame: &Rc<frame::Frame>) {
        self.record_frame_retiring(kind, frame, Vec::new());
    }

    /// The same, naming contexts that died just before the event.
    fn record_frame_retiring(
        &self,
        kind: FrameEventKind,
        frame: &Rc<frame::Frame>,
        retired: Vec<u64>,
    ) {
        let contexts = self.worlds_in(frame.shared().frame());
        let event = FrameEvent {
            kind,
            frame: frame.shared().frame(),
            parent: frame.shared().parent_frame(),
            url: self
                .shared
                .dom
                .borrow()
                .document_url_of(frame.document())
                .to_owned(),
            contexts,
            retired,
        };
        self.hooks.emit_or_push(
            &self.frame_events,
            MAX_NAVIGATION_EVENTS,
            event,
            PageRecord::Frame,
        );
    }

    /// Tears down already-detached frames, deepest first.
    ///
    /// **Two passes over the worlds, and the split is the same one
    /// `WorldTable::teardown` documents**: every doomed world's JS values are
    /// released while every runtime is still alive, and only then is a realm
    /// freed. A value can legitimately sit in another world's container
    /// mid-teardown.
    fn discard_frames(&self, doomed: Vec<Rc<frame::Frame>>) {
        // Reported before the teardown, while the context still has a URL to
        // name — a driver removing a frame from its set needs the id, and the
        // id is all that survives the discard.
        for frame in &doomed {
            self.record_frame(FrameEventKind::Detached, frame);
        }
        self.tear_down_frames(&doomed);
    }

    /// Releases every JS value of `frame`'s worlds, wherever it is held, and
    /// hands back the realms for the caller to drop — see
    /// [`worlds::WorldTable::release_frame`].
    ///
    /// `document` is the one they were for. The frame may have the next one
    /// already, and what listens in this one has to go with them (ADR-0054 D2).
    fn release_frame_worlds(
        &self,
        frame: oxidepage_base::FrameId,
        document: NodeId,
    ) -> Vec<Rc<worlds::World>> {
        let doomed = WorldEnter::world_ids_of(&*self.worlds, frame);
        self.fail_pending_awaits(remote::CONTEXT_DESTROYED, |world| doomed.contains(&world));
        // What the other windows have listening in the document goes on, for as
        // long as they have a node of it.
        for world in self.worlds.one_per_runtime_of(|world| world.frame != frame) {
            let Some(state) = world.state() else { continue };
            if state.note_windowless(document, &doomed) {
                WorldEnter::enter(&*self.worlds, world.id, &mut |cx| {
                    oxidepage_bindings::windowless::keep_listening(cx, document, &doomed);
                });
            }
        }
        self.worlds.release_frame(frame)
    }

    /// The same teardown, **unannounced**.
    ///
    /// For the one frame that was never announced: `attach_child_frame`'s
    /// rollback, where the realm failed to build. A `Page.frameDetached` for a
    /// frame that got no `Page.frameAttached` is an id a driver has never seen
    /// — Puppeteer and Playwright both look it up in their frame map and find
    /// nothing — so the reporting has to be the caller's choice, not something
    /// the teardown does unconditionally.
    fn tear_down_frames(&self, doomed: &[Rc<frame::Frame>]) {
        let mut realms = Vec::new();
        for frame in doomed {
            self.hooks.workers.stop_frame(frame.id());
            frame.take_deferred();
            self.drop_scripts_of(frame.document());
            realms.extend(self.release_frame_worlds(frame.id(), frame.document()));
            // A discarded context's document unloads, and its blob URLs with it.
            self.net.revoke_blob_urls_created_by(frame.id());
        }
        // Pass 2: the realms, once nothing holds a `Persistent` any more.
        drop(realms);
        for frame in doomed {
            let document = frame.document();
            let mut dom = self.shared.dom.borrow_mut();
            if let Some(owner) = frame.owner() {
                dom.set_content_document(owner, None);
            }
            self.shared.global.unregister_frame(document);
            // And the by-id entry, or `frames_by_id` grows for the life of the
            // page: `frame_by_name`, `child_frames` and `window.length` all
            // upgrade every `Weak` in it on each call.
            self.shared.global.forget_frame(frame.id());
            dom.remove_rendered_root(document);
            // Never an unconditional free: the embedding document may hold a
            // wrapper for this document, and a pinned node pins its node
            // document (ADR-0017 D3).
            if !self.shared.parsing() && !dom.observers().has_pending_records() {
                dom.free_detached_tree_if_unpinned(document);
            }
        }
    }

    fn drain_image_updates(&self) {
        let updates = self.shared.dom.borrow_mut().take_image_updates();
        // `img.src = …; box.append(img)` queues the element twice, and the load
        // reads the attribute as it is now: the second start could only fire a
        // second event.
        let mut started: HashSet<NodeId> = HashSet::new();
        for node in updates {
            // `start_image_load` takes its own pin for the in-flight window, so
            // the queue's pin (`push_image_update`) is released after it, never
            // before: the settled path fires an event, and a GC inside that
            // callback would find the node unpinned.
            if started.insert(node) {
                self.start_image_load(node);
            }
            self.release_load_pin(node);
        }
    }

    /// Releases the pin of an image's or a script's load and retries the
    /// collection the wrapper finalizer may already have been refused. Without
    /// the retry a node whose wrapper was GC'd while a load was queued or in
    /// flight would never be freed at all — this pin is the last one, and
    /// nothing else comes back.
    fn release_load_pin(&self, node: NodeId) {
        let mut dom = self.shared.dom.borrow_mut();
        dom.unpin(node);
        if !self.shared.parsing() && !dom.observers().has_pending_records() {
            dom.free_detached_tree_if_unpinned(node);
        }
    }

    /// Resolves `node`'s `src`, deduplicates, and either decodes a `data:` URL
    /// inline or starts a network load.
    ///
    /// In lazy mode the load is deferred to [`Self::start_visible_image_loads`]
    /// instead — but *before* [`Self::start_image_load_url`], never inside it:
    /// that method's first act is to insert the URL into `requested_images`, and
    /// a URL sitting in that set is one nothing will ever fetch again.
    fn start_image_load(&self, node: NodeId) {
        let (src, loading, detached) = {
            let dom = self.shared.dom.borrow();
            // The queued id is a snapshot taken before this drain: replacing a
            // subtree (`innerHTML`) frees the `<img>` outright, so the id can be
            // stale, not merely disconnected. Disconnected is fine and expected
            // — `new Image()` never enters the tree — but the node must still
            // belong to a rendered document and be outside any `<template>`
            // contents, the two things `IS_CONNECTED` used to stand in for.
            //
            // **A rendered document, not *the* one** (ADR-0035 D1). Spelling
            // this as `node_document(node) == dom.document()` — which is how
            // ADR-0028 D3 wrote it when there was one — left an `<img>` inside
            // a frame never firing `load` or `error`, and an `<img>` inside a
            // *shadow tree* the same, since `node_document` answers with the
            // shadow root.
            let Some(el) = dom
                .get(node)
                .filter(|_| dom.in_rendered_document(node) && !dom.in_template_contents(node))
            else {
                return;
            };
            (
                attr_value(el, "src"),
                attr_value(el, "loading"),
                !el.is_connected(),
            )
        };
        let Some(src) = src.filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(url) = self.resolve_url_for(node, &src) else {
            return;
        };

        // `data:` decodes inline (no network to save), and `loading="eager"` is
        // the author asking for exactly that: no deferral. A detached image is
        // eager for a harder reason — deferral is keyed on intersecting the
        // viewport, which a node outside the tree can never do, so deferring it
        // would be dropping it.
        let eager = detached || url.starts_with("data:") || loading.as_deref() == Some("eager");
        if self.lazy_images.get() && !eager {
            // Whatever this node was waiting on, it is not waiting now: the
            // queue is the only thing holding it, and a wait left behind would
            // hold a pin nothing will ever release.
            self.unregister_image_waiter(node);
            self.deferred_images.borrow_mut().insert(node);
            return;
        }
        // Undeferred (`loading` flipped to `eager`, or a `src` change on an
        // already-deferred node): it loads now, so it leaves the queue.
        self.deferred_images.borrow_mut().remove(&node);
        self.begin_image_load(node, &url);
    }

    /// Fires the already-settled event, or makes `node` the sole waiter for
    /// `url` and starts the fetch.
    ///
    /// The one place an `<img>` starts waiting, so the waiter entry, its pin
    /// and the fetch cannot drift apart. Every caller reaches it having already
    /// decided that this node loads this URL *now*.
    fn begin_image_load(&self, node: NodeId, url: &str) {
        // A URL the store has already resolved fires its event right now. The
        // load that filled it is long finished, and `requested_images` means no
        // second request will ever be made for it — so an element registered as
        // a waiter here would wait forever. (Two `<img>` with the same `src` is
        // the ordinary case, not a corner one.)
        let settled = {
            let layout = self.shared.layout.borrow();
            let images = layout.images();
            if images.get(url).is_some() {
                Some("load")
            } else if images.is_broken(url) {
                Some("error")
            } else {
                None
            }
        };
        if let Some(event) = settled {
            self.unregister_image_waiter(node);
            self.fire_image_event(node, event);
            return;
        }
        self.register_image_waiter(node, url);
        let frame = self.frame_of(node).map(|frame| frame.id());
        self.start_image_load_url(url, &self.initiator_for(node), frame);
    }

    /// Fires an `<img>`'s `load` or `error`, recording it as delivered *first*:
    /// the handler may insert the image, which must not queue it again.
    fn fire_image_event(&self, node: NodeId, event: &str) {
        self.shared.dom.borrow_mut().mark_image_settled(node);
        self.fire_element_event(node, event);
    }

    /// Registers `node` as a waiter on `url` and pins it for the wait.
    ///
    /// A load in flight keeps its `<img>` alive. `new Image()` is routinely
    /// written as `const i = new Image(); i.onload = …; i.src = …;` inside a
    /// function — the moment it returns, the only reference left is the
    /// wrapper, and a GC before the load settles would free the node and
    /// swallow the event. HTML says as much ("the img element must not be
    /// garbage collected while it has pending activity").
    ///
    /// Exactly one entry per node, so exactly one pin and exactly one event:
    /// `el.src = …` on a detached `<img>` followed by `appendChild` queues the
    /// update twice (attribute change, then connection), and a preloader
    /// counting `load`s must not see two.
    fn register_image_waiter(&self, node: NodeId, url: &str) {
        // Pin before releasing the old wait, so the node is never momentarily
        // unpinned — `release_load_pin` collects.
        self.shared.dom.borrow_mut().pin(node);
        self.unregister_image_waiter(node);
        self.image_waiters
            .borrow_mut()
            .entry(url.to_owned())
            .or_default()
            .push(node);
    }

    /// Drops every wait `node` holds, releasing a pin for each. A `src`
    /// reassigned mid-flight orphans the first wait: nothing will fetch that URL
    /// a second time, so its `notify_image_waiters` never comes.
    fn unregister_image_waiter(&self, node: NodeId) {
        let dropped = {
            let mut waiters = self.image_waiters.borrow_mut();
            let mut dropped = 0usize;
            waiters.retain(|_, nodes| {
                let before = nodes.len();
                nodes.retain(|waiter| *waiter != node);
                dropped += before - nodes.len();
                !nodes.is_empty()
            });
            dropped
        };
        for _ in 0..dropped {
            self.release_load_pin(node);
        }
    }

    /// Starts loads for deferred `<img>` elements that now intersect the
    /// viewport (plus margin). Runs once per event-loop iteration in lazy mode.
    ///
    /// Deliberately reports no progress to the loop, like the sibling resource
    /// scans: progress arrives on its own, as net events from the loads this
    /// starts. Saying "progressed" here would spin the loop on a page that has
    /// nothing left to do.
    ///
    /// The gate needs every input that can move an image into the viewport, and
    /// [`PaintStamp`] alone is not it. Its `style_version` is the one recorded at
    /// the *last reflow*, so an external sheet landing without a DOM mutation
    /// (the trap `start_background_image_loads` documents) would leave the gate
    /// shut while the first-screen layout it invalidates still has a hole in it.
    /// Document scroll is missing too — `PaintStamp` excludes it on purpose,
    /// because the rasterizer applies it after the display list. Hence the live
    /// `style.version()` and `document_scroll_version()` alongside the stamp.
    /// All of them are reads, so a shut gate costs nothing.
    fn start_visible_image_loads(&self) {
        if !self.lazy_images.get() || self.deferred_images.borrow().is_empty() {
            return;
        }
        if self.last_lazy_scan.get() == Some(self.lazy_scan_gate()) {
            return;
        }
        self.flush_layout_of(&self.frames_to_render());

        let visible: Vec<(NodeId, String)> = {
            let dom = self.shared.dom.borrow();
            let mut deferred = self.deferred_images.borrow_mut();
            // Nodes wait here indefinitely, so unlike a drain queue this set
            // outlives removals: an SPA that drops an `<img>` leaves a freed id
            // behind, and `bounding_client_rect` walks the DOM with it. Same
            // guard IntersectionObserver keeps over its targets.
            deferred.retain(|node| dom.get(*node).is_some());

            let mut visible = Vec::new();
            for &node in deferred.iter() {
                if !dom.node(node).is_connected() {
                    continue;
                }
                // The engine of the context the image is *in*. The deferred set
                // is page-wide but a frame has its own box tree and its own
                // viewport, so hit-testing a frame's node against the page's
                // engine found no box at all and every `loading="lazy"` image
                // inside a frame stayed deferred forever (ADR-0035 D1/D6).
                //
                // A frame's own viewport is the whole test: an image is
                // "visible" when it is inside the frame's scroll position, even
                // if the `<iframe>` itself is below the page's fold. Composing
                // the two viewports would need the frame's offset in the page,
                // which nothing here has; over-fetching one frame's first screen
                // is the honest v1 and errs towards a complete render.
                let Some(frame) = self.frames.of_node(&dom, node) else {
                    continue;
                };
                let layout = frame.shared().layout.borrow();
                let viewport = layout.viewport();
                // No box (`display: none`) — no load, exactly as a browser does.
                // The node stays queued: revealing it restyles the document,
                // which reopens the gate.
                let Some(rect) = layout.bounding_client_rect(&dom, node) else {
                    continue;
                };
                // `loading="lazy"` is the author asking for no margin. Anything
                // else gets one viewport of lookahead (Chrome's is distance- and
                // network-dependent; one screen is the honest middle).
                let margin = if attr_value(dom.node(node), "loading").as_deref() == Some("lazy") {
                    0.0
                } else {
                    viewport.height
                };
                if !intersects_viewport(rect, viewport, margin) {
                    continue;
                }
                // Read `src` now, not at deferral time: it may have changed
                // while the image waited.
                if let Some(src) = attr_value(dom.node(node), "src").filter(|s| !s.is_empty()) {
                    visible.push((node, src));
                }
            }
            visible
        };

        // Loads start with the borrows dropped: a `data:` URL decodes inline and
        // re-enters layout through `finish_image`.
        for (node, src) in visible {
            // Off the queue as it starts, or every open gate re-walks the
            // geometry of every image ever deferred.
            self.deferred_images.borrow_mut().remove(&node);
            if let Some(url) = self.resolve_url_for(node, &src) {
                // Through `begin_image_load`, not `start_image_load_url`: a
                // deferred image registers no waiter (it holds no pin while it
                // waits for the viewport), so this is where it starts waiting —
                // and where an already-settled URL fires its event instead.
                self.begin_image_load(node, &url);
            }
        }
        self.last_lazy_scan.set(Some(self.lazy_scan_gate()));
    }

    /// Every input to the visibility scan, read without a reflow.
    fn lazy_scan_gate(&self) -> LazyScanGate {
        let frames_style = self.frames_style_hash();
        let mut frames_paint: u64 = 0xcbf2_9ce4_8422_2325;
        for frame in self.frames.pre_order() {
            let layout = frame.shared().layout.borrow();
            for word in [
                u64::from(frame.id().index()),
                layout.paint_stamp().hash_value(),
                layout.document_scroll_version(),
            ] {
                frames_paint ^= word;
                frames_paint = frames_paint.wrapping_mul(0x100_0000_01b3);
            }
        }
        let dom = self.shared.dom.borrow();
        LazyScanGate {
            dom_style_version: dom.style_version(),
            dom_structure_version: dom.structure_version(),
            frames_style,
            frames_paint,
        }
    }

    /// Loads every `<img>` still deferred by lazy mode and waits for the loads to
    /// finish, leaving the page eager from here on.
    ///
    /// A lazy page is complete for its viewport and nowhere else, so this is a
    /// required step before full-page output (`screenshot_full_page`,
    /// `print_to_pdf`) — without it everything below the fold paints as a hole.
    /// A no-op on an eager page.
    pub fn load_deferred_images(&self, budget: Duration) {
        self.lazy_images.set(false);
        let deferred: Vec<NodeId> = self.deferred_images.borrow_mut().drain().collect();
        for node in deferred {
            // The queue can hold nodes freed since they were deferred.
            if self.shared.dom.borrow().get(node).is_none() {
                continue;
            }
            self.start_image_load(node);
        }
        self.await_subresources(budget);
    }

    /// Starts a load for an absolute image `url`, deduplicating and decoding
    /// `data:` URLs inline (shared by `<img>` and background images).
    fn start_image_load_url(
        &self,
        url: &str,
        initiator: &Initiator,
        frame: Option<oxidepage_base::FrameId>,
    ) {
        // Deduplicate: a URL already loaded or in flight is not re-fetched.
        if !self.requested_images.borrow_mut().insert(url.to_owned()) {
            return;
        }

        // `data:` URLs decode inline (no network), so the pixels are available
        // to layout in this same turn. The decoder is the fetch stack's, and it
        // is handed the whole serialized remainder — fragment included, which
        // `net::data::decode` drops for exactly this caller — so an inline
        // decode and one that went over `net` agree byte for byte.
        if let Some(rest) = url.strip_prefix("data:") {
            // The per-URL byte cap the fetch pipeline would have applied. This
            // path skips the pipeline entirely, so the limit has to be fetched
            // from the policy and passed by hand — an over-cap body is a broken
            // image, the same answer a malformed one gets.
            let cap = self.net.policy().max_response_bytes;
            match oxidepage_net::data::decode(rest, cap) {
                Ok(body) => {
                    self.finish_image(url, &body.bytes, Some(&body.content_type));
                }
                Err(_) => self.mark_image_broken(url),
            }
            return;
        }

        let mut request = NetRequest::subresource(url, initiator).of_type(ResourceType::Image);
        if let Some(frame) = frame {
            request = request.in_frame(frame);
        }
        let id = self
            .net
            .start_resource(with_awaited_blob(&self.net, request));
        self.in_flight.set(self.in_flight.get() + 1);
        self.pending_images.borrow_mut().insert(
            id,
            PendingImage {
                url: url.to_owned(),
                frame,
                content_type: None,
                status: 0,
                buffer: Vec::new(),
            },
        );
    }

    /// Scans resolved element styles for `background-image: url(...)` and starts
    /// loads for each (deduplicated), when styles changed since the last scan.
    ///
    /// The gate needs *both* version counters. Background images live in computed
    /// style, so a DOM mutation that restyles an element (a class toggle) bumps
    /// only `dom.style_version()`. But a sheet arriving without a DOM mutation —
    /// an external `<link>`/`@import` completing, or a CSSOM `insertRule` — bumps
    /// only `style.version()` (the same trap `start_font_face_loads` documents).
    /// Gating on either alone silently drops one of the two sources.
    ///
    /// The style term covers **every** browsing context, not just the top one.
    /// A sheet landing inside an `<iframe>` bumps that frame's engine and
    /// nothing else, so the top-level counter alone left the gate shut and the
    /// `background-image` that sheet introduced was never fetched, however often
    /// the frame restyled (ADR-0035 D1). Unlike `start_font_face_loads` the DOM
    /// counter stays in the key, because `@font-face` comes from sheets alone
    /// while a background image comes from the cascade — dropping it would lose
    /// the class-toggle source above. The per-frame term is a **hash** of
    /// `(frame, version)` pairs for the reason that function spells out: a sum
    /// is not monotonic across a frame navigating or being discarded, and a
    /// collision there skips a scan outright.
    fn start_background_image_loads(&self) {
        let version = (
            self.shared.dom.borrow().style_version(),
            self.frames_style_hash(),
        );
        if self.last_bg_scan.get() == version {
            return;
        }
        self.last_bg_scan.set(version);

        // Resolve styles so `background-image` is available (idempotent when
        // already current). Every browsing context's, since every one of them
        // can carry a `background-image` of its own.
        self.resolve_styles_in(&self.frames_to_render());

        // Paired with the node that declared them: a background image of a
        // frame's element is that frame's request, and the referrer says so.
        let urls: Vec<(NodeId, String)> = {
            let dom = self.shared.dom.borrow();
            let mut urls = Vec::new();
            for node in self.rendered_nodes(&dom) {
                let mut of_node = Vec::new();
                if let Some(style) = dom.primary_style(node) {
                    collect_background_image_urls(&style, &mut of_node);
                }
                // `::before`/`::after` can carry their own `background-image`.
                for pseudo in [&PseudoElement::Before, &PseudoElement::After] {
                    if let Some(style) = dom.pseudo_style(node, pseudo) {
                        collect_background_image_urls(&style, &mut of_node);
                    }
                }
                urls.extend(of_node.into_iter().map(|url| (node, url)));
            }
            urls
        };
        for (node, url) in urls {
            let frame = self.frame_of(node).map(|frame| frame.id());
            self.start_image_load_url(&url, &self.initiator_for(node), frame);
        }
    }

    /// Puts every inline `<svg>` element in the document into the image store,
    /// keyed by [`oxidepage_layout::images::inline_svg_key`]. Box construction
    /// sizes an `<svg>` as a replaced element from that entry, so without this
    /// pass an inline SVG — the way sites ship logos and icons — lays out 0×0
    /// and paints nothing.
    ///
    /// What is stored is the SVG *source*, not pixels: the backend rasterizes it
    /// at the size it paints at. The source is the element's `outer_html` with
    /// its computed `color` embedded ([`oxidepage_layout::images::inline_svg_source`]),
    /// which is what makes `fill="currentColor"` resolve — resvg renders the SVG
    /// in isolation and knows nothing of the surrounding cascade.
    ///
    /// The key covers markup *and* color, so the gate needs *both* DOM counters.
    /// `structure_version` alone is wrong: a style-only attribute write
    /// (`class`/`style`/`id`) changes an `<svg>`'s `outer_html` — or just its
    /// computed color — and so its key, without bumping `structure_version`
    /// (dom `is_style_only_attr`), yet every such write bumps `style_version`
    /// (via `note_subtree_mutation`). Gating on the pair therefore fires on every
    /// change to either input, so the new key is filled in before a box rebuild's
    /// `image_data()` looks it up and — on a miss — collapses the `<svg>` to 0×0.
    /// The store deduplicates repeated icons by key anyway.
    ///
    /// Looks only at `frames`, or those of the others would have to be laid out.
    fn rasterize_inline_svgs(&self, frames: &[Rc<frame::Frame>]) {
        let version = || {
            let dom = self.shared.dom.borrow();
            let styles = self.frames_style_hash();
            (dom.structure_version(), dom.style_version(), styles)
        };
        if self.last_inline_svg_scan.get() == version() {
            return;
        }

        // The key's color input comes from the cascade, so the styles have to be
        // resolved before it can be read — an unstyled `<svg>` would be skipped
        // here and never revisited, since the gate would already be shut.
        self.flush_layout_of(frames);
        self.last_inline_svg_scan.set(version());

        let sources: Vec<(NodeId, String, String)> = {
            let dom = self.shared.dom.borrow();
            self.rendered_nodes(&dom)
                .into_iter()
                .filter(|&node| {
                    dom.node(node)
                        .as_element()
                        .is_some_and(|el| &*el.name.local == "svg")
                })
                .filter_map(|node| {
                    let style = dom.primary_style(node)?;
                    let color = oxidepage_layout::images::current_color(&style);
                    let markup = oxidepage_layout::images::inline_svg_markup(&dom, node);
                    let vars = oxidepage_layout::images::svg_var_substitutions(&markup, &style);
                    let key = oxidepage_layout::images::inline_svg_key(&markup, color, &vars);
                    let source = oxidepage_layout::images::inline_svg_source(&markup, color, &vars);
                    Some((node, key, source))
                })
                .collect()
        };

        {
            let dom = self.shared.dom.borrow();
            let store = self.shared.layout.borrow().image_store();
            store
                .borrow_mut()
                .forget_inline_svgs(|node| dom.get(node).is_none());
        }
        for (node, key, source) in sources {
            {
                let layout = self.shared.layout.borrow();
                // While its color is animated an icon has another source in
                // every frame, and nobody will ask for the last one again.
                let store = layout.image_store();
                store.borrow_mut().set_inline_svg(node, &key);
                if layout.images().get(&key).is_some() || layout.images().is_broken(&key) {
                    continue;
                }
            }
            self.finish_image(&key, source.as_bytes(), Some("image/svg+xml"));
        }
    }

    fn handle_image_event(&self, id: RequestId, event: NetEvent) {
        match event {
            NetEvent::Headers {
                status, headers, ..
            } => {
                if let Some(image) = self.pending_images.borrow_mut().get_mut(&id) {
                    image.status = status;
                    image.content_type = header_content_type(&headers);
                }
            }
            NetEvent::Chunk { data, .. } => {
                if let Some(image) = self.pending_images.borrow_mut().get_mut(&id) {
                    image.buffer.extend_from_slice(&data);
                }
            }
            NetEvent::Done { .. } => {
                let pending = self.pending_images.borrow_mut().remove(&id);
                if let Some(pending) = pending {
                    if pending.status >= 400 {
                        self.mark_image_broken(&pending.url);
                    } else {
                        self.finish_image(
                            &pending.url,
                            &pending.buffer,
                            pending.content_type.as_deref(),
                        );
                    }
                    self.decr_in_flight();
                    self.net.finish(id);
                }
            }
            NetEvent::Error { error, .. } => {
                let pending = self.pending_images.borrow_mut().remove(&id);
                if let Some(pending) = pending {
                    self.hooks
                        .report_resource_error(format!("image `{}`: {error}", pending.url));
                    self.mark_image_broken(&pending.url);
                    self.decr_in_flight();
                    self.net.finish(id);
                }
            }
            // Consumed by the net service before routing (ADR-0032 D8), so
            // this is unreachable rather than merely unhandled.
            NetEvent::Redirected { .. } | NetEvent::AuthRequired { .. } => {}
        }
    }

    /// Decodes image `bytes` and inserts the result into the layout store, or
    /// marks the URL broken on a decode failure (never fatal). A raster image
    /// lands as pixels; an SVG lands as markup plus its intrinsic size, and is
    /// rasterized later by the backend at the size it paints at.
    fn finish_image(&self, url: &str, bytes: &[u8], content_type: Option<&str>) {
        use oxidepage_paint::DecodedImageData;

        match oxidepage_paint::decode_image(bytes, content_type) {
            Some(DecodedImageData::Raster(pixels)) => {
                self.shared.layout.borrow_mut().insert_raster_image(
                    url.to_owned(),
                    pixels.width,
                    pixels.height,
                    std::sync::Arc::new(pixels.rgba),
                );
            }
            Some(DecodedImageData::Vector(vector)) => {
                self.shared.layout.borrow_mut().insert_vector_image(
                    url.to_owned(),
                    vector.width,
                    vector.height,
                    std::sync::Arc::new(vector.svg),
                );
            }
            // Already reports `error` to the waiters, so this must not fall
            // through to the `load` below.
            None => {
                self.mark_image_broken(url);
                return;
            }
        }
        self.notify_image_waiters(url, "load");
    }

    fn mark_image_broken(&self, url: &str) {
        self.shared
            .layout
            .borrow_mut()
            .mark_image_broken(url.to_owned());
        self.notify_image_waiters(url, "error");
    }

    /// Fires `load`/`error` at every `<img>` that was waiting on `url`.
    ///
    /// Both funnels are also used for resources no element is waiting on — a
    /// `background-image`, or an inline `<svg>` rasterized under a synthesized
    /// key — which simply have no waiters and cost a missed map lookup.
    ///
    /// The element's *current* `src` is re-resolved before firing: a script that
    /// reassigns `src` while the first load is in flight leaves a stale waiter
    /// behind, and that element's `load` belongs to the URL it points at now,
    /// not to the one that happened to finish.
    fn notify_image_waiters(&self, url: &str, event: &str) {
        let Some(waiters) = self.image_waiters.borrow_mut().remove(url) else {
            return;
        };
        for node in waiters {
            let still_ours = {
                let dom = self.shared.dom.borrow();
                dom.get(node)
                    .and_then(|n| attr_value(n, "src"))
                    .and_then(|src| self.resolve_url_for(node, &src))
                    .is_some_and(|current| current == url)
            };
            if still_ours {
                self.fire_image_event(node, event);
            }
            // The other end of the pin `start_image_load` took, released after
            // dispatch.
            self.release_load_pin(node);
        }
    }

    // === Web fonts (Phase 7, WP-D) ===

    /// Scans the document's `@font-face` rules and starts a load for each rule's
    /// best-supported `src:` (deduplicated), when styles changed since the last
    /// scan. Fonts join `in_flight`, so screenshots/PDF/`load` wait for them.
    fn start_font_face_loads(&self) {
        // Gate on the style engine's version, not `dom.style_version()`: the
        // `@font-face` rules come from the author sheets, and a sheet arriving
        // without an accompanying DOM mutation (an external `<link>`/`@import`
        // completing, or a CSSOM `insertRule`) bumps only `style.version()`. A
        // dom-version gate would miss those and never fetch their web fonts.
        // Over every browsing context: a frame's own sheets carry `@font-face`
        // rules, and gating on the top frame's engine alone left them unfetched
        // however often the frame restyled (ADR-0035 D1).
        //
        let version = self.frames_style_hash();
        if self.last_fontface_scan.get() == version {
            return;
        }
        self.last_fontface_scan.set(version);

        // `@font-face` rules come from the author sheets directly (no computed
        // style needed), so — unlike the background-image scan — no style
        // resolution is required here.
        for frame in self.frames.pre_order() {
            let base = self
                .shared
                .dom
                .borrow()
                .base_url_of(frame.document())
                .to_owned();
            let faces = frame.shared().style.borrow().font_faces();
            for info in faces {
                let urls: Vec<String> = supported_font_srcs(&info.sources)
                    .filter_map(|src| {
                        url::Url::parse(&base)
                            .ok()?
                            .join(src)
                            .ok()
                            .map(|u| u.to_string())
                    })
                    .collect();
                let attrs = oxidepage_layout::WebFontAttrs::from_face(&info);
                self.start_font_load(&frame, &info.family, &urls, attrs);
            }
        }
    }

    /// Starts a load for the first of `urls` (a `@font-face` rule's supported
    /// `src:` entries, in declaration order), deduplicating by `(family, url)`
    /// and decoding `data:` URLs inline.
    ///
    /// The remaining entries ride along as fallbacks: a source that fails to
    /// download or parse hands off to the next one (CSS Fonts §4.3), which is
    /// what makes `src: url(a.woff2), url(b.woff2)` survive `a.woff2` 404ing.
    fn start_font_load(
        &self,
        frame: &Rc<frame::Frame>,
        family: &str,
        urls: &[String],
        attrs: oxidepage_layout::WebFontAttrs,
    ) {
        let mut remaining = urls;
        while let Some((url, fallbacks)) = remaining.split_first() {
            if !self
                .requested_fonts
                .borrow_mut()
                .insert((family.to_owned(), url.clone()))
            {
                // Already loaded or in flight; that attempt owns the fallbacks.
                return;
            }

            // `data:` URLs decode inline (no network), so success or failure is
            // known immediately and a failure falls straight through.
            if let Some(rest) = url.strip_prefix("data:") {
                // As in `start_image_load_url`: this path never enters the fetch
                // pipeline, so the per-URL cap comes from the policy directly.
                // Over the cap is a source that did not load, which is what the
                // fallback chain below already handles.
                let cap = self.net.policy().max_response_bytes;
                let decoded = oxidepage_net::data::decode(rest, cap)
                    .is_ok_and(|body| self.finish_font(frame, family, &body.bytes, attrs));
                if decoded {
                    return;
                }
                remaining = fallbacks;
                continue;
            }

            let id = self.net.start_resource(
                NetRequest::subresource(url, &frame.shared().initiator())
                    .of_type(ResourceType::Font)
                    .in_frame(frame.id()),
            );
            self.in_flight.set(self.in_flight.get() + 1);
            self.pending_fonts.borrow_mut().insert(
                id,
                PendingFont {
                    frame: frame.id(),
                    url: url.clone(),
                    family: family.to_owned(),
                    attrs,
                    fallbacks: fallbacks.to_vec(),
                    status: 0,
                    buffer: Vec::new(),
                },
            );
            self.shared.fonts_loading.set(true);
            return;
        }
        // Every source exhausted: the family never resolves and text keeps its
        // fallback font, which is the non-fatal spec behavior.
    }

    fn handle_font_event(&self, id: RequestId, event: NetEvent) {
        match event {
            NetEvent::Headers { status, .. } => {
                // The font decoder sniffs the sfnt/WOFF signature, so — unlike
                // images/sheets/scripts — the Content-Type header is not needed.
                if let Some(font) = self.pending_fonts.borrow_mut().get_mut(&id) {
                    font.status = status;
                }
            }
            NetEvent::Chunk { data, .. } => {
                if let Some(font) = self.pending_fonts.borrow_mut().get_mut(&id) {
                    font.buffer.extend_from_slice(&data);
                }
            }
            NetEvent::Done { .. } => {
                let pending = self.pending_fonts.borrow_mut().remove(&id);
                if let Some(pending) = pending {
                    // The frame whose sheet declared the rule. Gone means the
                    // context was discarded while its font was in flight —
                    // there is nothing left to register it into.
                    let frame = self.frames.get(pending.frame);
                    let loaded = pending.status < 400
                        && frame.as_ref().is_some_and(|frame| {
                            self.finish_font(frame, &pending.family, &pending.buffer, pending.attrs)
                        });
                    if !loaded {
                        // Downloaded but unusable (error status, or bytes we
                        // cannot decode): fall through to the next `src:`.
                        if let Some(frame) = frame {
                            self.start_font_load(
                                &frame,
                                &pending.family,
                                &pending.fallbacks,
                                pending.attrs,
                            );
                        }
                    }
                    self.decr_in_flight();
                    self.net.finish(id);
                    self.settle_font_ready();
                }
            }
            NetEvent::Error { error, .. } => {
                let pending = self.pending_fonts.borrow_mut().remove(&id);
                if let Some(pending) = pending {
                    self.hooks
                        .report_resource_error(format!("web font `{}`: {error}", pending.url));
                    if let Some(frame) = self.frames.get(pending.frame) {
                        self.start_font_load(
                            &frame,
                            &pending.family,
                            &pending.fallbacks,
                            pending.attrs,
                        );
                    }
                    self.decr_in_flight();
                    self.net.finish(id);
                    self.settle_font_ready();
                }
            }
            // Consumed by the net service before routing (ADR-0032 D8), so
            // this is unreachable rather than merely unhandled.
            NetEvent::Redirected { .. } | NetEvent::AuthRequired { .. } => {}
        }
    }

    /// Resolves any stashed `document.fonts.ready` promises
    /// (`imp::font_face_set::ready`) once every `@font-face` load this
    /// document started has settled: `pending_fonts` is empty *and* parsing
    /// has finished (mirrors `ready`'s own synchronous-resolve condition —
    /// a font-face rule further down an unparsed document could still start
    /// a load, so emptiness alone is not enough). Called after every point
    /// that could make `pending_fonts` newly empty or newly non-empty:
    /// `start_font_face_loads` (every `run_until_stalled_until` tick, which
    /// also covers "no `@font-face` rule ever needed loading") and here,
    /// after a font load's fallback chain is exhausted.
    fn settle_font_ready(&self) {
        let loading = !self.pending_fonts.borrow().is_empty();
        self.shared.fonts_loading.set(loading);
        if loading || self.shared.ready_state() == oxidepage_bindings::ReadyState::Loading {
            return;
        }
        // Per world: each world's `document.fonts.ready` promises are its own
        // values, and resolving them from another world is impossible.
        self.for_each_world(oxidepage_bindings::resolve_font_ready);
    }

    /// Decodes and registers font `bytes` under `family`, reporting whether the
    /// family now resolves to it. A decode failure is non-fatal: the caller
    /// either tries the next `src:` or leaves the text on its fallback font.
    ///
    /// Registered into **the frame whose sheet declared the rule**. Each
    /// browsing context owns its own `FontSystem` (only the `ImageStore` is
    /// shared), so registering into the page's would download an iframe's
    /// `@font-face`, bump the *embedder's* font collection, and leave the text
    /// it was declared for on its fallback family for ever.
    fn finish_font(
        &self,
        frame: &Rc<frame::Frame>,
        family: &str,
        bytes: &[u8],
        attrs: oxidepage_layout::WebFontAttrs,
    ) -> bool {
        let outcome = frame
            .shared()
            .layout
            .borrow_mut()
            .register_web_font(family, bytes, attrs);
        if outcome == oxidepage_layout::WebFontOutcome::Registered {
            // A new face changes what `ex`/`ch`/`ic` and `font-size-adjust`
            // resolve to; without this, stylo reuses the values cascaded before
            // it arrived.
            frame.shared().style.borrow_mut().note_fonts_changed();
        }
        outcome.is_usable()
    }

    fn handle_script_event(&self, id: RequestId, event: NetEvent) {
        let is_over = matches!(event, NetEvent::Done { .. } | NetEvent::Error { .. });
        let received = match self.script_requests.borrow_mut().get_mut(&id) {
            Some(script) => script.load.receive(event),
            None => return,
        };
        if is_over {
            self.complete_script_request(id, received.err());
        }
    }

    /// The request of an external script is over. The script itself runs as a
    /// task, and a module when all that it imports is there.
    fn complete_script_request(&self, id: RequestId, error: Option<String>) {
        let Some(request) = self.script_requests.borrow_mut().remove(&id) else {
            return;
        };
        self.decr_in_flight();
        self.net.finish(id);
        let ScriptRequest {
            element,
            document,
            url,
            load,
        } = request;
        let response = error.map_or(Ok(load), Err);
        let Some((node, turn)) = element else {
            self.module_arrived(document, url, response);
            return;
        };
        let completed = CompletedScript {
            node,
            document,
            script: self.loaded_classic(&url, response),
        };
        self.script_is_there(completed, turn);
    }

    fn decr_in_flight(&self) {
        self.in_flight.set(self.in_flight.get().saturating_sub(1));
    }

    // === Style loading (Phase 4) ===

    /// Reports binding payloads to the embedder.
    ///
    /// Returns whether anything was delivered, so the loop keeps turning while
    /// a page is producing them. Reporting cannot re-enter JS — it is a channel
    /// send — so it is safe at this point in the drain order.
    fn drain_binding_events(&self) -> bool {
        // Push and pull are alternatives, not a pipeline: without a sink the
        // queue belongs to `Page::drain_binding_calls`, and draining it here
        // would silently discard every payload an embedder using the pull API
        // is waiting for. The queue is bounded either way.
        if self.hooks.event_sink.borrow().is_none() {
            return false;
        }
        let calls: Vec<oxidepage_bindings::BindingCall> = self
            .shared
            .global
            .binding_calls
            .borrow_mut()
            .drain(..)
            .collect();
        if calls.is_empty() {
            return false;
        }
        for call in calls {
            self.hooks.emit(PageRecord::Binding {
                name: call.name,
                payload: call.payload,
                context_id: call.context_id,
            });
        }
        true
    }

    /// Commits a script-created parser that was written to and never closed
    /// (ADR-0034 D2).
    ///
    /// **Only when it holds something.** An empty buffer is an `open()` whose
    /// `write()`s have not happened yet, and flushing that would replace the
    /// document with nothing and leave the writes with no parser to reach.
    fn flush_unclosed_script_parser(&self) {
        // The parser stays **open**: a document opened by script stays open
        // until `close()` or a navigation, so a `write` from a later task still
        // has somewhere to go. Each flush commits everything written so far —
        // the replacement is whole-document, so re-committing the accumulated
        // buffer is what makes the document *grow* across tasks rather than
        // lose everything after the first flush.
        if let Some(html) = self.shared.unflushed_script_parser() {
            self.shared.queue_document_replacement(html);
        }
    }

    /// Answers the evaluations parked on a promise (ADR-0034 D1).
    ///
    /// A settled promise is described **in its own world** — the value is a
    /// `Persistent` of that runtime, and reading it from the main world reports
    /// `undefined` for a promise that really did fulfil (ADR-0033 D4). One that
    /// outlived its budget reports the pending promise itself, exactly as the
    /// blocking path does, so a driver waiting on a promise nothing will
    /// resolve gets an answer rather than silence.
    fn drain_pending_awaits(&self) -> bool {
        if self.pending_awaits.borrow().is_empty() {
            return false;
        }
        // Swapped out rather than held: describing a settled promise runs a
        // microtask checkpoint, which runs author JS, which can defer another
        // await — and that would be a `BorrowMutError` against this borrow.
        let parked = std::mem::take(&mut *self.pending_awaits.borrow_mut());
        let now = Instant::now();
        let mut answered = false;
        let mut still_waiting = Vec::new();
        for entry in parked {
            let settled = self.promise_is_settled(entry.world, &entry.promise);
            if !settled && now < entry.deadline {
                still_waiting.push(entry);
                continue;
            }
            let result = if settled {
                self.describe_settled(entry.world, &entry.promise, &entry.options)
            } else {
                self.describe_pending_await(&entry)
            };
            self.hooks.emit(PageRecord::AwaitSettled {
                token: entry.token,
                result,
            });
            answered = true;
        }
        // Appended, not assigned: a checkpoint above may have parked a new
        // entry, and overwriting would drop it — silently, since the only
        // symptom is a driver that never hears back.
        self.pending_awaits.borrow_mut().extend(still_waiting);
        answered
    }

    /// Reports every parked await of a `doomed` world with `text` as its
    /// exception, releasing the promises (ADR-0034 D1).
    ///
    /// Called wherever the answer can no longer arrive: the document is being
    /// replaced, a frame is going away, or the page is closing. Both halves
    /// matter — the driver would otherwise wait out its own timeout, and the
    /// `JsValue` would keep the whole heap it lives in.
    fn fail_pending_awaits(&self, text: &str, doomed: impl Fn(WorldId) -> bool) {
        let (parked, kept): (Vec<_>, Vec<_>) =
            std::mem::take(&mut *self.pending_awaits.borrow_mut())
                .into_iter()
                .partition(|entry| doomed(entry.world));
        *self.pending_awaits.borrow_mut() = kept;
        for entry in parked {
            self.hooks.emit(PageRecord::AwaitSettled {
                token: entry.token,
                result: remote::failed(text.to_owned()),
            });
            // `entry` drops here, and the promise with it. The emit may be
            // dropped for want of a sink — the value still has to go, or it
            // keeps the memory of a window that has ended.
        }
    }

    /// Dispatches what elements are owed for what has happened to them: `toggle`
    /// and `close` (`oxidepage_dom::due_events`). Not those of a document that is being parsed: its own script is to
    /// come first, which has yet to listen. Those of an element whose document is
    /// not rendered, or not any more, are dropped, as a task of such a document
    /// never runs.
    fn drain_due_events(&self) -> bool {
        if !self.shared.dom.borrow().has_due_events() {
            return false;
        }
        let mut progressed = false;
        let due = self.shared.dom.borrow().due_events();
        for (number, element) in due {
            let frame = self.frame_of(element);
            let is_main = |frame: &Rc<frame::Frame>| frame.id() == MAIN_FRAME;
            if self.shared.parsing() && frame.as_ref().is_some_and(is_main) {
                continue;
            }
            // Gone if a listener of an earlier one has navigated, or there is a
            // later `toggle` instead.
            let event = self.shared.dom.borrow_mut().take_due_event(number);
            let Some(event) = event else {
                continue;
            };
            progressed = true;
            if let Some(frame) = frame {
                self.with_cx_in(frame.shared().default_world(), |cx| {
                    if let Err(error) = oxidepage_bindings::fire_due_event(cx, &event) {
                        report_throw(&self.hooks, error);
                    }
                });
            }
            self.release_load_pin(element);
        }
        if progressed {
            self.microtask_checkpoint_all();
        }
        progressed
    }

    /// Dispatches `scroll` events for the targets whose position changed
    /// from script (WP-G2): elements get a non-bubbling `scroll`; a viewport
    /// scroll fires on the document (bubbling on to the window).
    fn drain_scroll_events(&self) -> bool {
        // Every browsing context, in its **own** world and against its **own**
        // document: the queue lives on `FrameShared`, so a scroll inside an
        // `<iframe>` is invisible to the top-level context's drain, and the
        // viewport target of a frame is that frame's document — not the page's.
        let mut fired = false;
        for frame in self.frames.pre_order() {
            let targets = frame.shared().take_scroll_targets();
            if targets.is_empty() {
                continue;
            }
            fired = true;
            let document = frame.document();
            self.with_cx_in(frame.shared().default_world(), |cx| {
                for target in targets {
                    let (key, bubbles) = match target {
                        Some(node) => (EventTargetKey::Node(node), false),
                        None => (EventTargetKey::Node(document), true),
                    };
                    if let Err(e) =
                        oxidepage_bindings::fire_simple_event(cx, key, "scroll", bubbles)
                    {
                        report_throw(&self.hooks, e);
                    }
                }
            });
        }
        if !fired {
            return false;
        }
        // One checkpoint across every world, because a scroll listener in one
        // world can queue a MutationObserver microtask in another.
        self.microtask_checkpoint_all();
        true
    }

    /// Delivers pending ResizeObserver/IntersectionObserver notifications
    /// (a `with_cx` wrapper over the bindings' `deliver_observations`).
    fn deliver_observations(&self) -> bool {
        // Each world owns its own `ResizeObserver`/`IntersectionObserver`
        // registrations and their callbacks, so delivery fans out. A utility
        // world observing the page's layout is exactly what a driver's
        // `waitForSelector` is built on.
        let mut delivered = false;
        let rendered = self.frames_to_render();
        for world in self.worlds.all() {
            if !rendered.iter().any(|frame| frame.id() == world.frame) {
                continue;
            }
            delivered |= self
                .with_cx_in(world.id, oxidepage_bindings::deliver_observations)
                .unwrap_or(false);
        }
        delivered
    }

    /// Runs the performance timeline task of every world that has one due
    /// (ADR-0048) — nested contexts included, each over its own timeline.
    fn deliver_performance_entries(&self) -> bool {
        let mut delivered = false;
        for world in self.worlds.all() {
            if !world
                .state()
                .is_some_and(|state| state.performance_task_due())
            {
                continue;
            }
            delivered |= self
                .with_cx_in(world.id, oxidepage_bindings::deliver_performance_entries)
                .unwrap_or(false);
        }
        delivered
    }

    /// Applies queued [`StyleUpdate`]s to the style engine: connects/removes
    /// `<style>` sheets and starts fetches for `<link rel=stylesheet>`.
    fn drain_style_updates(&self) {
        let updates = self.shared.dom.borrow_mut().take_style_updates();
        // A `<style>` queues an update when it is inserted and another when its
        // text arrives, usually in the same batch. Re-parsing reads the current
        // text, so the second parse can only repeat the first — and a parse is
        // where an `@import` is fetched, so it fetched twice.
        let mut parsed: HashSet<NodeId> = HashSet::new();
        for update in updates {
            if let StyleUpdate::StyleElement(node) = update
                && !parsed.insert(node)
            {
                continue;
            }
            // The queue is tree-wide because the arena is; each entry belongs
            // to the engine of the frame that renders its node document
            // (ADR-0035 D1). A new sheet whose node has been freed, or whose
            // frame has detached, has no engine to reach and is dropped.
            match update {
                StyleUpdate::StyleElement(node) => {
                    if let Some(frame) = self.frame_of(node) {
                        self.upsert_inline_stylesheet(&frame, node);
                    }
                }
                StyleUpdate::StyleElementRemoved(node) | StyleUpdate::LinkElementRemoved(node) => {
                    // A `<style>` moved within one task queues insert, remove,
                    // insert: the last one has a sheet to put back.
                    parsed.remove(&node);
                    self.shared.global.remove_sheet_of(node);
                    self.link_sheets.borrow_mut().remove(&node);
                }
                StyleUpdate::LinkElement(node) => {
                    if let Some(frame) = self.frame_of(node) {
                        self.start_link_stylesheet(&frame, node);
                    }
                }
            }
        }
    }

    /// The browsing context `node` belongs to, or `None` when its document is
    /// not rendered (an inert `DOMParser` document, or a detached frame).
    fn frame_of(&self, node: NodeId) -> Option<Rc<frame::Frame>> {
        let dom = self.shared.dom.borrow();
        self.frames.of_node(&dom, node)
    }

    /// Builds (or replaces) the stylesheet for a connected `<style>` element
    /// from its text content and `media` attribute.
    ///
    /// The sheet goes into the engine of the frame that renders the element's
    /// document, and `@import` resolves against *that* document's URL — a
    /// `<style>` in a frame belongs to the frame (ADR-0035 D1).
    fn upsert_inline_stylesheet(&self, frame: &Rc<frame::Frame>, node: NodeId) {
        let dom = self.shared.dom.borrow();
        // Snapshot id from the `StyleUpdate` queue: the `<style>` may have been
        // removed and freed between queueing and this drain.
        let Some(el) = dom.get(node).filter(|n| n.is_connected()) else {
            return;
        };
        let media = attr_value(el, "media");
        let css = dom.text_content(node);
        let url_data = dom.url_extra_data_of_node(node).clone();
        let fetcher = PageCssFetcher {
            net: Rc::clone(&self.net),
            initiator: frame.shared().initiator(),
            frame: frame.id(),
        };
        let style = &frame.shared().style;
        let loader = BlockingImportLoader::new(
            &fetcher,
            style.borrow().lock().clone(),
            Origin::Author,
            None,
        );
        let sheet = style.borrow().make_stylesheet_with_loader(
            &css,
            &url_data,
            media.as_deref(),
            Some(&loader),
        );
        style.borrow_mut().add_sheet_for_node(&dom, node, sheet);
    }

    /// Starts fetching an external stylesheet for a connected `<link>`; scripts
    /// block until it (and every other pending sheet) completes.
    fn start_link_stylesheet(&self, frame: &Rc<frame::Frame>, node: NodeId) {
        let (href, media, crossorigin, integrity) = {
            let dom = self.shared.dom.borrow();
            // Snapshot id from the `StyleUpdate` queue — see
            // `upsert_inline_stylesheet`.
            let Some(el) = dom.get(node).filter(|n| n.is_connected()) else {
                return;
            };
            (
                attr_value(el, "href"),
                attr_value(el, "media"),
                attr_value(el, "crossorigin"),
                attr_value(el, "integrity"),
            )
        };
        let Some(href) = href else {
            // A `<link>` that lost its `href` obtains nothing; forget any prior
            // resource so a later re-add re-fetches.
            self.link_sheets.borrow_mut().remove(&node);
            return;
        };
        let Some(url) = self.resolve_url_for(node, &href) else {
            self.hooks
                .report_resource_error(format!("cannot resolve stylesheet href `{href}`"));
            return;
        };
        let url = url.to_string();

        // The resource is obtained once per URL. A repeat update for the *same*
        // URL is a `media`/`disabled` change, not a new resource: re-apply from
        // the cached bytes (never re-fetch, never re-fire `load`). This is both
        // the HTML behaviour and what stops `<link media="print"
        // onload="this.media='all'">` from looping the load until the request
        // budget trips.
        // `Some(loaded)` iff this node already has the same URL: `Some(bytes)`
        // when obtained (re-apply), `None` while still in flight (the pending
        // fetch will apply). Cloned out so the borrow is dropped before re-apply.
        let same_url = {
            let cache = self.link_sheets.borrow();
            match cache.get(&node) {
                Some(cached) if cached.url == url => Some(cached.loaded.clone()),
                _ => None,
            }
        };
        if let Some(loaded) = same_url {
            if let Some((bytes, content_type)) = loaded {
                self.reapply_link_stylesheet(node, &url, &bytes, content_type, media);
            }
            return;
        }

        let mut request = NetRequest::subresource(&url, &frame.shared().initiator())
            .of_type(ResourceType::Stylesheet);
        request.integrity = integrity.unwrap_or_default();
        let crossorigin = crossorigin.map(|v| v.eq_ignore_ascii_case("use-credentials"));
        ask_with_cors(&mut request, crossorigin);
        let id = self.net.start_resource(self.tag_frame(request, node));
        self.in_flight.set(self.in_flight.get() + 1);
        self.link_sheets.borrow_mut().insert(
            node,
            LinkSheet {
                url: url.clone(),
                loaded: None,
            },
        );
        let holds_rendering = frame.shared().ready_state()
            != oxidepage_bindings::ReadyState::Complete
            && (media.as_deref())
                .is_none_or(|media| frame.shared().style.borrow().media_query_matches(media));
        self.pending_sheets.borrow_mut().insert(
            id,
            PendingSheet {
                node,
                url,
                content_type: None,
                media,
                holds_rendering,
                status: 0,
                buffer: Vec::new(),
            },
        );
    }

    /// Re-applies an already-obtained `<link>` stylesheet after a `media`/
    /// `disabled` change, re-parsing the cached bytes with the new media list.
    /// No network request and no `load` event — the resource was already
    /// obtained (see [`LinkSheet`]).
    fn reapply_link_stylesheet(
        &self,
        node: NodeId,
        url: &str,
        bytes: &[u8],
        content_type: Option<String>,
        media: Option<String>,
    ) {
        let dom = self.shared.dom.borrow();
        if !dom.get(node).is_some_and(|n| n.is_connected()) {
            return;
        }
        let Some(frame) = self.frames.of_node(&dom, node) else {
            return;
        };
        let url_data = url::Url::parse(url)
            .map(style::stylesheets::UrlExtraData::from)
            .unwrap_or_else(|_| dom.url_extra_data_of_node(node).clone());
        let fetcher = PageCssFetcher {
            net: Rc::clone(&self.net),
            initiator: frame.shared().initiator(),
            frame: frame.id(),
        };
        let style = &frame.shared().style;
        let engine = style.borrow();
        let loader =
            BlockingImportLoader::new(&fetcher, engine.lock().clone(), Origin::Author, None);
        let charset = content_type.as_deref().and_then(content_type_charset);
        let sheet = engine.make_stylesheet_from_bytes(
            bytes,
            url_data,
            charset.as_deref(),
            None,
            media.as_deref(),
            Some(&loader),
        );
        drop(engine);
        style.borrow_mut().add_sheet_for_node(&dom, node, sheet);
    }

    fn handle_stylesheet_event(&self, id: RequestId, event: NetEvent) {
        match event {
            NetEvent::Headers {
                status,
                headers,
                internal,
                ..
            } => {
                if let Some(sheet) = self.pending_sheets.borrow_mut().get_mut(&id) {
                    let (status, headers) = wire_head(status, &headers, internal.as_deref());
                    sheet.status = status;
                    sheet.content_type = header_content_type(headers);
                }
            }
            NetEvent::Chunk { data, .. } => {
                if let Some(sheet) = self.pending_sheets.borrow_mut().get_mut(&id) {
                    sheet.buffer.extend_from_slice(&data);
                }
            }
            NetEvent::Done { .. } => {
                let pending = self.pending_sheets.borrow_mut().remove(&id);
                if let Some(pending) = pending {
                    let node = pending.node;
                    // A non-success status delivers an error page, not CSS; per
                    // the HTML spec the sheet load is a network error (skip it).
                    let ok = if pending.status >= 400 {
                        self.hooks.report_resource_error(format!(
                            "stylesheet `{}`: HTTP {}",
                            pending.url, pending.status
                        ));
                        false
                    } else {
                        // Cache the obtained bytes so a later `media`/`disabled`
                        // change on this `<link>` re-applies without re-fetching.
                        if let Some(ls) = self.link_sheets.borrow_mut().get_mut(&node)
                            && ls.url == pending.url
                        {
                            ls.loaded =
                                Some((pending.buffer.clone(), pending.content_type.clone()));
                        }
                        self.finish_link_stylesheet(pending);
                        true
                    };
                    self.decr_stylesheet(id);
                    // Fire *after* `finish_link_stylesheet` has dropped its DOM
                    // borrow: a listener re-enters JS and will touch the tree.
                    self.fire_element_event(node, if ok { "load" } else { "error" });
                }
            }
            NetEvent::Error { error, .. } => {
                let pending = self.pending_sheets.borrow_mut().remove(&id);
                if let Some(pending) = pending {
                    // A broken stylesheet must not hang the load.
                    self.hooks
                        .report_resource_error(format!("stylesheet `{}`: {error}", pending.url));
                    self.decr_stylesheet(id);
                    self.fire_element_event(pending.node, "error");
                }
            }
            // Consumed by the net service before routing (ADR-0032 D8), so
            // this is unreachable rather than merely unhandled.
            NetEvent::Redirected { .. } | NetEvent::AuthRequired { .. } => {}
        }
    }

    /// Parses a completed external stylesheet and adds it to the engine.
    fn finish_link_stylesheet(&self, pending: PendingSheet) {
        let dom = self.shared.dom.borrow();
        // The `<link>` can be removed and freed while its sheet is in flight.
        if !dom.get(pending.node).is_some_and(|n| n.is_connected()) {
            return;
        }
        let Some(frame) = self.frames.of_node(&dom, pending.node) else {
            return;
        };
        let url_data = url::Url::parse(&pending.url)
            .map(style::stylesheets::UrlExtraData::from)
            .unwrap_or_else(|_| dom.url_extra_data_of_node(pending.node).clone());
        let fetcher = PageCssFetcher {
            net: Rc::clone(&self.net),
            initiator: frame.shared().initiator(),
            frame: frame.id(),
        };
        let style = &frame.shared().style;
        let engine = style.borrow();
        let loader =
            BlockingImportLoader::new(&fetcher, engine.lock().clone(), Origin::Author, None);
        // Spec-compliant charset detection on the raw bytes; the `media`
        // attribute becomes the sheet's real media list (not a textual wrapper,
        // which would break nested `@import`/`@charset` and CSSOM structure).
        let charset = pending
            .content_type
            .as_deref()
            .and_then(content_type_charset);
        let sheet = engine.make_stylesheet_from_bytes(
            &pending.buffer,
            url_data,
            charset.as_deref(),
            None,
            pending.media.as_deref(),
            Some(&loader),
        );
        drop(engine);
        style
            .borrow_mut()
            .add_sheet_for_node(&dom, pending.node, sheet);
    }

    fn decr_stylesheet(&self, id: RequestId) {
        self.decr_in_flight();
        self.net.finish(id);
    }

    /// Blocks (bounded by `budget`) until no stylesheet of the top-level
    /// document is loading, so a following script sees a consistent style set
    /// (render-blocking sheets).
    ///
    /// Of *that* document (ADR-0035 D5): waiting for a frame's as well let the
    /// frame run its scripts, and post what they had to say, before the
    /// `<script>` after the `<iframe>` had put up a listener.
    fn await_pending_stylesheets(&self, budget: Duration) {
        let loaded = |page: &Self| !page.has_pending_sheet(oxidepage_base::MAIN_FRAME);
        self.wait_until_or(budget, loaded, loaded);
    }

    fn fire_timer(&self, timer: Timer) {
        self.hooks.timers.run(timer, |timer| {
            // Fired in the world that scheduled it: the callback is that
            // world's value, and `restore` in any other would refuse it.
            self.with_cx_in(timer.world, |cx| {
                oxidepage_bindings::fire_timer_callback(cx, &timer.callback, &timer.args);
            });
        });
    }

    /// Every live world of this page, main world first.
    #[must_use]
    pub fn worlds(&self) -> Vec<WorldInfo> {
        self.worlds
            .all()
            .iter()
            .filter_map(|w| {
                let state = w.state()?;
                Some(WorldInfo {
                    name: w.name.borrow().clone(),
                    context_id: state.context_id,
                    // Per frame: every browsing context has a default world,
                    // and only the top-level one's is `MAIN_WORLD`.
                    is_default: state.is_main(),
                    frame: w.frame,
                })
            })
            .collect()
    }

    /// Every live world of one browsing context, its default world first.
    #[must_use]
    pub fn worlds_in(&self, frame: oxidepage_base::FrameId) -> Vec<WorldInfo> {
        let mut worlds: Vec<WorldInfo> = self
            .worlds()
            .into_iter()
            .filter(|world| world.frame == frame)
            .collect();
        // The default world first, whatever order the table holds: a driver
        // reads the frame's own context out of this list and an isolated world
        // arriving first would have it evaluating the driver's code as the
        // page's.
        worlds.sort_by_key(|world| !world.name.is_empty());
        worlds
    }

    /// Creates — or returns — the top-level frame's isolated world named
    /// `name`. A `frameId`-aware entry point arrives with the CDP frame
    /// surface; until then a driver's isolated world is the main frame's.
    ///
    /// **Idempotent by name within a document.** Chrome mints a fresh context
    /// per call, but drivers call this once per navigation expecting to rebind,
    /// and the protocol offers no way to destroy the surplus, so minting would
    /// leak a context per navigation for the life of the page (ADR-0033 D9).
    ///
    /// An empty name would collide with the main world, which is the one name a
    /// driver must never be able to take over.
    pub fn create_isolated_world(&self, name: &str) -> Result<WorldInfo, String> {
        self.create_isolated_world_in(oxidepage_base::MAIN_FRAME, name)
    }

    /// The same, for one browsing context.
    ///
    /// A driver asks per frame — Playwright evaluates every locator in a
    /// utility world **of that frame** — so this is not a convenience: an
    /// isolated world of the wrong frame sees the wrong `document` and the
    /// wrong tree (ADR-0035 D3).
    pub fn create_isolated_world_in(
        &self,
        frame: oxidepage_base::FrameId,
        name: &str,
    ) -> Result<WorldInfo, String> {
        if name.is_empty() {
            return Err("an isolated world needs a name".into());
        }
        if self.frames.get(frame).is_none() {
            return Err("no such frame".into());
        }
        if let Some(existing) = self.worlds.by_name(frame, name) {
            let state = existing
                .state()
                .ok_or_else(|| "the world is being torn down".to_owned())?;
            return Ok(WorldInfo {
                name: name.to_owned(),
                context_id: state.context_id,
                is_default: false,
                frame,
            });
        }
        // Per frame, not per page: each browsing context has its own set of
        // worlds, and a page with several frames would otherwise hit the cap
        // for reasons no single frame's driver could see (ADR-0035 D3).
        if self.worlds.count_in(frame) >= worlds::MAX_WORLDS {
            return Err(format!(
                "a frame may hold at most {} execution worlds",
                worlds::MAX_WORLDS
            ));
        }
        let info = self.install_isolated_world(frame, name)?;
        // A binding registered for this world (or for every world) must exist
        // in it from the moment it is created, not from the next commit.
        self.apply_bindings_to(name);
        Ok(info)
    }

    /// Builds a world's runtime, installs the bindings and registers it.
    fn install_isolated_world(
        &self,
        frame: oxidepage_base::FrameId,
        name: &str,
    ) -> Result<WorldInfo, String> {
        let shared = self
            .frames
            .get(frame)
            .ok_or_else(|| "no such frame".to_owned())?
            .shared()
            .clone();
        let realm = self.new_realm().map_err(|e| e.to_string())?;
        let id = self.worlds.next_id();
        let state = oxidepage_bindings::install_world(&realm, &shared, id, name, RealmGroup::new())
            .map_err(|e| e.to_string())?;
        let context_id = state.context_id;
        self.add_world(id, &shared, name, realm, state);
        Ok(WorldInfo {
            name: name.to_owned(),
            context_id,
            is_default: false,
            frame,
        })
    }

    fn new_realm(&self) -> Result<QuickJsRealm, JsError> {
        new_realm(self.realm_options, &self.script_budget)
    }

    /// Registers an installed world of `frame`, and lets it import modules.
    fn add_world(
        &self,
        id: WorldId,
        frame: &Rc<oxidepage_bindings::FrameShared>,
        name: &str,
        realm: QuickJsRealm,
        state: Rc<WorldState>,
    ) {
        let modules = ModuleLoader::install(&realm, &self.hooks, &self.net, frame);
        self.worlds
            .push(id, frame.frame(), name, realm, modules, state);
    }

    /// A realm for the window of a nested `frame`, and the group it is in.
    ///
    /// It shares the runtime of a window of the same origin, if the page has
    /// one, so that the two can use each other's objects as HTML has it
    /// (ADR-0054). The frame's document and its origin must be in place.
    fn new_frame_realm(
        &self,
        frame: &Rc<oxidepage_bindings::FrameShared>,
    ) -> Result<(QuickJsRealm, Rc<RealmGroup>), JsError> {
        let peer = self.worlds.all().into_iter().find_map(|world| {
            let state = world.state()?;
            let same_origin = state.is_main() && state.frame.is_same_origin(frame);
            same_origin.then_some((world, state))
        });
        let Some((world, state)) = peer else {
            return Ok((self.new_realm()?, RealmGroup::new()));
        };
        let realm = world.realm().new_sibling()?;
        Ok((realm, Rc::clone(&state.group)))
    }

    /// Ends every world of the top-level document and returns the names of the
    /// isolated ones, which a driver expects to find again in the next.
    fn close_window(&self) -> Vec<String> {
        // Evaluations parked on a promise of the outgoing document
        // (ADR-0034 D1): nothing will settle it any more.
        self.fail_pending_awaits(remote::CONTEXT_DESTROYED, |_| true);
        let isolated = self.worlds.isolated_names(oxidepage_base::MAIN_FRAME);
        self.worlds.teardown();
        self.shared.forget_worlds();
        isolated
    }

    /// Gives the top-level document a window of its own, in `realm`, with what
    /// a driver has standing orders to put there: its bindings, and its
    /// isolated worlds under the names they had.
    ///
    /// The document must already be in place. A window is bound to it, to its
    /// URL and to its origin, and never to another (ADR-0053).
    fn open_window(&self, realm: QuickJsRealm, isolated: &[String]) -> Result<(), JsError> {
        let installed = oxidepage_bindings::install_world(
            &realm,
            &self.shared,
            MAIN_WORLD,
            "",
            RealmGroup::new(),
        );
        let (state, installed) = match installed {
            Ok(state) => (state, Ok(())),
            // Out of memory, in all likelihood. The page has a main world all
            // the same, or everything that enters it would have to ask: an
            // empty one, whose document runs no scripts.
            Err(error) => {
                let name = String::new();
                let state =
                    WorldState::new(Rc::clone(&self.shared), MAIN_WORLD, name, RealmGroup::new());
                realm.set_state(Rc::clone(&state) as Rc<dyn std::any::Any>);
                (state, Err(error))
            }
        };
        self.add_world(MAIN_WORLD, &self.shared, "", realm, state);
        installed?;
        self.apply_bindings_to("");
        for name in isolated {
            match self.install_isolated_world(oxidepage_base::MAIN_FRAME, name) {
                Ok(_) => self.apply_bindings_to(name),
                Err(error) => self
                    .hooks
                    .report_resource_error(format!("could not rebuild world {name:?}: {error}")),
            }
        }
        Ok(())
    }

    /// Pumps the promise-job queue of every world but the main one.
    ///
    /// The main world's jobs are drained by its own microtask checkpoints,
    /// which run at every callback boundary; an isolated world has no such
    /// boundary of its own unless script is running in it, so the loop has to
    /// pump it as a task source.
    fn pump_non_main_jobs(&self) -> bool {
        let mut progressed = false;
        for world in self.worlds.one_per_runtime() {
            // Only the top-level frame's main world drains itself, and with it
            // every window that shares its runtime, through `with_cx`'s
            // checkpoints. Any other is pumped here, or a promise made in an
            // iframe never settles unless something happens to run script in
            // it.
            if world.id == MAIN_WORLD || !world.realm().has_pending_jobs() {
                continue;
            }
            progressed = true;
            self.with_cx_in(world.id, oxidepage_bindings::microtask_checkpoint);
        }
        progressed
    }

    /// Delivers every world's pending `MutationObserver` records.
    ///
    /// Records are partitioned by observer id, so a world only ever takes the
    /// ones belonging to observers it registered.
    fn deliver_mutation_records(&self) -> bool {
        let mut delivered = false;
        for world in self.worlds.all() {
            delivered |= self
                .with_cx_in(world.id, oxidepage_bindings::deliver_mutation_observers)
                .unwrap_or(false);
        }
        delivered
    }

    /// A microtask checkpoint across **every** world, run to quiescence.
    ///
    /// One pass per world is not enough: a mutation made in world A queues the
    /// MutationObserver compound microtask on world **B**'s own job queue, and
    /// B's reaction can mutate again. The loop is bounded because a runaway is
    /// the script budget's job, not this function's.
    fn microtask_checkpoint_all(&self) {
        const MAX_ROUNDS: usize = 16;
        for _ in 0..MAX_ROUNDS {
            let mut progressed = false;
            for world in self.worlds.all() {
                let had_jobs = world.realm().has_pending_jobs();
                self.with_cx_in(world.id, oxidepage_bindings::microtask_checkpoint);
                progressed |= had_jobs;
            }
            if !progressed {
                break;
            }
        }
    }

    /// Live world ids, main world first.
    pub(crate) fn world_ids(&self) -> Vec<oxidepage_bindings::WorldId> {
        self.worlds.all().iter().map(|w| w.id).collect()
    }

    /// The id of the world registered under `name` (`""` is the main world).
    /// The id of the **top-level frame's** world called `name`.
    ///
    /// A driver naming a world without naming a frame means the main one;
    /// `Page.createIsolatedWorld` carries a `frameId` and resolves through
    /// [`worlds::WorldTable::by_name`] directly.
    pub(crate) fn world_id_by_name(&self, name: &str) -> Option<oxidepage_bindings::WorldId> {
        self.worlds
            .by_name(oxidepage_base::MAIN_FRAME, name)
            .map(|w| w.id)
    }

    /// The id of the world a `Runtime.ExecutionContextId` names.
    pub(crate) fn world_id_by_context(
        &self,
        context_id: u64,
    ) -> Option<oxidepage_bindings::WorldId> {
        self.worlds
            .all()
            .iter()
            .find(|w| w.state().is_some_and(|s| s.context_id == context_id))
            .map(|w| w.id)
    }

    /// The **top-level** frame's main world, whose window the page's own script
    /// runs in. A nested context's default world is reached through its frame.
    ///
    /// Never hold on to it, or to its state: the next document has another.
    fn main_world(&self) -> Rc<worlds::World> {
        self.worlds
            .get(MAIN_WORLD)
            .expect("a page always has a main world")
    }

    /// The bindings state of [`Self::main_world`].
    fn main_state(&self) -> Rc<WorldState> {
        self.main_world()
            .state()
            .expect("a world in the table has its state")
    }

    /// Enters `world` and runs `f` against that world's bindings state.
    ///
    /// `None` when the world is gone, is already on the stack, or the nesting
    /// cap is hit — the same refusal [`WorldEnter::enter`] documents. Callers in
    /// the event loop treat that as "this world had nothing to do", which is
    /// correct: the work it would have done belongs to a world that is not in a
    /// state to do it.
    fn with_cx_in<T>(
        &self,
        world: oxidepage_bindings::WorldId,
        f: impl FnOnce(&BindCx<'_>) -> T,
    ) -> Option<T> {
        if world == MAIN_WORLD {
            // The main world takes the same latch as every other: `with_cx`
            // arms it for the duration of its scope, so a cross-world delivery
            // arriving back into main while main is live is **refused** here
            // rather than re-entering a borrowed `Context` and panicking.
            if self.worlds.is_entered(MAIN_WORLD) {
                return None;
            }
            return Some(self.with_cx(f));
        }
        let owns_budget = self.script_budget.arm();
        if owns_budget {
            self.note_animation_frame();
        }
        let mut slot = None;
        let mut once = Some(f);
        let entered = ENTERED_PAGE.set(self, || {
            WorldEnter::enter(&*self.worlds, world, &mut |cx| {
                if let Some(f) = once.take() {
                    self.sync_named_properties(cx);
                    slot = Some(f(cx));
                }
            })
        });
        if owns_budget {
            self.script_budget.disarm();
        }
        entered.then_some(slot).flatten()
    }

    /// Runs `f` in every live world, main world first (ADR-0033 D6).
    fn for_each_world(&self, mut f: impl FnMut(&BindCx<'_>)) {
        for world in self.worlds.all() {
            self.with_cx_in(world.id, &mut f);
        }
    }

    /// Enters JS with the per-task script budget armed (a no-op when an outer
    /// `with_cx` already armed it, so a task keeps one deadline throughout).
    fn with_cx<T>(&self, f: impl FnOnce(&BindCx<'_>) -> T) -> T {
        ENTERED_PAGE.set(self, || self.with_cx_entered(f))
    }

    fn with_cx_entered<T>(&self, f: impl FnOnce(&BindCx<'_>) -> T) -> T {
        let owns_budget = self.script_budget.arm();
        if owns_budget {
            self.note_animation_frame();
        }
        // Arms the main world's re-entry latch for the lifetime of this scope
        // (ADR-0033 D4). `with_cx` is the main world's only entry, so this is
        // where the guard has to live; `with_cx_in` checks it before delegating
        // here, and `WorldEnter::enter` checks it for a delivery from another
        // world.
        let _entered = self.worlds.mark_entered(MAIN_WORLD);
        let result = self.main_world().realm().with_scope(|scope| {
            let cx = BindCx {
                scope,
                state: self.main_state(),
            };
            self.sync_named_properties(&cx);
            f(&cx)
        });
        if owns_budget {
            self.script_budget.disarm();
        }
        result
    }

    /// Makes the parser's DOM mutations visible to Window named access. Part of
    /// every entry into JS from the event loop, whichever world it enters; a
    /// no-op unless the element ids changed.
    fn sync_named_properties(&self, cx: &BindCx<'_>) {
        if let Err(error) = oxidepage_bindings::sync_named_properties(cx) {
            self.hooks.report_resource_error(format!(
                "failed to sync window named properties: {error:?}"
            ));
        }
    }

    /// Runs a GC cycle and processes wrapper finalizations (pin bookkeeping).
    pub fn collect_garbage(&self) {
        // Every runtime first, then every finalizer queue: no value can cross
        // between runtimes (ADR-0033 D1), so a cycle through two cannot exist
        // and collecting each on its own is complete rather than approximate.
        for world in self.worlds.one_per_runtime() {
            world.realm().run_gc();
        }
        self.process_finalized();
    }

    /// Collects garbage where at least `enough` windows have ended and may be
    /// free to go: one costs as much as a small page, and the engine, which
    /// collects by itself when it has allocated enough, does not free them.
    fn collect_gone_windows(&self, enough: usize) {
        let due = |world: &worlds::World| world.realm().unexamined_realms() >= enough;
        if self.worlds.any(due) {
            for world in self.worlds.one_per_runtime() {
                if due(&world) && !world.realm().has_pending_jobs() {
                    world.realm().run_gc();
                }
            }
        }
    }

    /// Routes each runtime's finalized wrappers back to **its own** worlds.
    ///
    /// A slab key can only ever name an object of the runtime that minted it;
    /// handing one's queue to a world of another would free an unrelated object
    /// at the same key.
    fn process_finalized(&self) {
        for world in self.worlds.one_per_runtime() {
            let finalized = world.realm().take_finalized();
            if finalized.is_empty() {
                continue;
            }
            let Some(state) = world.state() else { continue };
            oxidepage_bindings::process_finalized(&state, finalized);
        }
    }

    /// Drains console output captured so far.
    pub fn drain_console(&self) -> Vec<ConsoleMessage> {
        drain_stream(&self.hooks.console)
    }

    /// Drains reported script errors: uncaught exceptions in scripts, listeners
    /// and timer callbacks, and promise rejections that nothing handled. What
    /// the page said it handled itself is not among them (ADR-0057).
    ///
    /// Rejections that the page has yet to be told of it is told of now, so this
    /// can run its `unhandledrejection` listeners: whoever runs no event loop
    /// would otherwise never learn of them.
    #[must_use]
    pub fn drain_errors(&self) -> Vec<ScriptError> {
        if !self.suspended.get() {
            self.notify_rejections();
        }
        drain_stream(&self.hooks.errors)
    }

    /// Drains the dialog stream: every `alert`/`confirm`/`prompt` the page
    /// opened, with the answer it got.
    #[must_use]
    pub fn drain_dialog_events(&self) -> Vec<DialogEvent> {
        drain_stream(&self.hooks.dialogs)
    }

    /// Installs (or removes) the handler that answers `alert`/`confirm`/
    /// `prompt`. `None` restores the auto-dismiss default.
    ///
    /// For a dialog raised by a *parse-time* inline script this is too late —
    /// `load_html`/`navigate` run those scripts inside the call. Use
    /// [`PageOptions::dialog_handler`] for that case; this mirrors
    /// [`Page::set_viewport`] for a page already alive.
    pub fn set_dialog_handler(&self, handler: Option<DialogHandler>) {
        *self.hooks.dialog_handler.borrow_mut() = handler;
    }

    /// The flag a driver reads to know this page is parked on a dialog.
    ///
    /// Shared, so the answer needs no round trip — which is the point: a page
    /// inside `run_dialog` answers nothing.
    #[must_use]
    pub fn dialog_open_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.hooks.dialog_open)
    }

    /// `Page.setInterceptFileChooserDialog` (ADR-0032 D12).
    pub fn set_intercept_file_chooser(&self, intercept: bool) {
        self.hooks.intercept_file_chooser.set(intercept);
    }

    /// Whether an embedder is listening to this page's events.
    ///
    /// The precondition for request interception: `set_event_sink(None)` also
    /// removes the net observer, so a pause could never be *announced* and
    /// every matching request would wait out the whole timeout with nobody able
    /// to release it. `Fetch.enable` refuses rather than accepting a switch it
    /// knows cannot work.
    #[must_use]
    pub fn has_event_sink(&self) -> bool {
        self.hooks.event_sink.borrow().is_some()
    }

    /// `DOM.setFileInputFiles`: selects `paths` into an `<input type=file>`
    /// (ADR-0032 D11).
    ///
    /// Reads through `std::fs`, **not** `net::file::load_file`. That helper is
    /// gated on `ResourcePolicy::allow_file` — off by default — and is about
    /// *page-initiated* loads. A driver setting file inputs is the operator, so
    /// conflating the two would either break this command on every default
    /// policy or silently widen the page's own `file://` reach.
    ///
    /// The whole file is read into memory: the same is already true of every
    /// response the net stack produces, and a form post has to buffer the body
    /// regardless.
    pub fn set_file_input_files(&self, input: NodeId, paths: &[String]) -> Result<(), JsError> {
        if !self.shared.dom.borrow().is_file_input(input) {
            return Err(JsError::Engine(String::from(
                "setFileInputFiles: the node is not an <input type=file>",
            )));
        }
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let path = std::path::Path::new(path);
            let bytes = std::fs::read(path).map_err(|e| {
                JsError::Engine(format!("setFileInputFiles: `{}`: {e}", path.display()))
            })?;
            let name = path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default()
                .to_owned();
            let last_modified = std::fs::metadata(path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |since| {
                    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
                });
            files.push(oxidepage_dom::SelectedFile {
                content_type: mime_for_path(&name),
                name,
                bytes: std::sync::Arc::new(bytes),
                last_modified,
            });
        }
        // Through the `DomTree` primitive, so the one invalidation code path is
        // preserved: `:valid`/`:invalid` on a `required` file input turn on
        // whether this list is empty.
        if !self
            .shared
            .dom
            .borrow_mut()
            .set_selected_files(input, files)
        {
            return Err(JsError::Engine(String::from(
                "setFileInputFiles: the node is not an <input type=file>",
            )));
        }
        // Trusted `input` then `change`, in that order — what a user selecting
        // files produces, and what every upload widget listens for.
        // Trusted, because the *driver* caused them — the same boundary
        // ADR-0023 drew for synthetic input. A throw from a listener is
        // reported, not propagated: the files are already selected, and failing
        // the command would tell the driver its selection did not happen.
        self.with_cx(|cx| {
            for name in ["input", "change"] {
                if let Err(e) = oxidepage_bindings::fire_trusted_event(cx, input, name, true, false)
                {
                    report_throw(&self.hooks, e);
                }
            }
        });
        Ok(())
    }

    /// `Browser.setDownloadBehavior` (ADR-0032 D13).
    ///
    /// `Deny` is the default and the honest one: with no directory to write to,
    /// a download can only be refused, and parsing an attachment as HTML — what
    /// the engine used to do — silently replaced the document with the bytes of
    /// a PDF.
    pub fn set_download_behavior(&self, behavior: DownloadBehavior) {
        *self.download_behavior.borrow_mut() = behavior;
    }

    /// What an attachment navigation currently does.
    #[must_use]
    pub fn download_behavior(&self) -> DownloadBehavior {
        self.download_behavior.borrow().clone()
    }

    /// Whether the last embedder-driven navigation ended as a download.
    ///
    /// A download does not commit, so [`Page::navigate`] answers `Ok` — this is
    /// how the boundary above tells that answer apart from an ordinary commit
    /// (ADR-0032 D13a). Only the navigation the embedder *asked for* counts: a
    /// script in the document that just committed can chain into a download,
    /// and that is the document's business, not the answer to the call.
    ///
    /// Consuming read so one navigation cannot taint the next.
    #[must_use]
    pub fn take_embedder_navigation_was_download(&self) -> bool {
        self.embedder_navigation_was_download.replace(false)
    }

    /// A driver's handle on this page's request interception (ADR-0032 D2).
    ///
    /// `Send`, unlike everything else about a page: the config behind it is a
    /// `Mutex` and the decisions travel on a channel, precisely so a driver
    /// thread can turn interception on and resolve a pause without a round trip
    /// through the command port — which would deadlock against the very
    /// navigation whose document fetch is paused.
    #[must_use]
    pub fn intercept(&self) -> oxidepage_net::InterceptControl {
        self.net.intercept()
    }

    /// Installs (or removes) the handler that opens sibling browsing contexts
    /// for `window.open` and `<a target=_blank>`.
    ///
    /// `None` restores the single-browsing-context default: `window.open`
    /// returns `null`, and a targeted link navigates in place with a warning.
    pub fn set_open_window_handler(&self, handler: Option<OpenWindowHandler>) {
        *self.hooks.open_window_handler.borrow_mut() = handler;
    }

    /// True once the `load` event has fired.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.load_fired.get()
    }

    /// Direct read access to the document tree.
    #[must_use]
    pub fn dom(&self) -> std::cell::Ref<'_, DomTree> {
        self.shared.dom.borrow()
    }

    /// The document serialized back to HTML (spec `outerHTML` of the document
    /// node, doctype included) — the DOM after every mutation the engine has run
    /// so far, not an echo of the input file.
    #[must_use]
    pub fn document_html(&self) -> String {
        let dom = self.shared.dom.borrow();
        oxidepage_dom::serialize::outer_html(&dom, dom.document())
    }

    /// The serialized computed value of `property` for `node` (resolving styles
    /// first). Mirrors `getComputedStyle(node).getPropertyValue(property)`.
    #[must_use]
    pub fn computed_style_value(&self, node: NodeId, property: &str) -> Option<String> {
        let mut dom = self.shared.dom.borrow_mut();
        let mut engine = self.shared.style.borrow_mut();
        let cv = oxidepage_style::computed_style_for(&mut engine, &mut dom, node, None)?;
        Some(oxidepage_style::serialize_property(&cv, property))
    }

    // === Layout access (Phase 5) ===

    /// Flushes styles and brings the layout up to date (cheap when clean).
    /// Reflows every browsing context, parents before their children.
    ///
    /// The order is load-bearing (ADR-0035 D6): a parent's layout fixes the
    /// content box its child lays out into. It needs no second pass because an
    /// `<iframe>` is sized as a replaced element — by CSS and attributes, never
    /// by its content — so a child cannot change its parent.
    ///
    /// The `dom` borrow is taken and released **once per frame** rather than
    /// held across the walk. Nesting it is how this becomes a `BorrowMutError`.
    fn flush_layout(&self) {
        self.flush_layout_of(&self.frames.pre_order());
    }

    /// [`Self::flush_layout`] for some of them.
    fn flush_layout_of(&self, frames: &[Rc<frame::Frame>]) {
        let is_next_frame = self.note_animation_frame();
        self.drain_style_updates();
        // One budget for the whole walk, not one per frame: fifty iframes must
        // not buy fifty deadlines (ADR-0037 D1). Each engine's own limit,
        // synced below, is the fallback for the reflow a geometry read from
        // script triggers, which never comes through here.
        let budget = self.layout_budget.get();
        let _budget = oxidepage_layout::arm_layout_budget(budget);
        let mut aborted = None;
        for frame in frames {
            self.size_frame_to_its_owner(frame);
            let shared = frame.shared();
            let mut dom = shared.dom.borrow_mut();
            let mut style = shared.style.borrow_mut();
            let mut layout = shared.layout.borrow_mut();
            // Frames are built by `bindings`, which knows nothing of the page's
            // budget; this is where every one of them — including an iframe
            // created a moment ago — learns the current limit.
            layout.set_budget(budget);
            // The walk continues past an abort, and reports the first cause.
            // Stopping here looked right — the budget is shared, so a frame
            // after a genuine trip dies at its first checkpoint anyway — but it
            // is wrong for the *cached* abort a fail-fast stamp returns, which
            // consumes no budget at all: one iframe that aborted once would
            // then keep every later frame from being sized or laid out for as
            // long as its own stamp stood still. Continuing costs a checkpoint
            // per frame in the case that was already lost.
            if let Err(reason) = layout.reflow(&mut dom, &mut style) {
                aborted.get_or_insert(reason);
            }
        }
        if is_next_frame {
            self.hold_animation_frame();
        }
        // Written in full either way: a `None` left standing from an abort
        // nobody collected would fail an unrelated later capture (D7).
        self.layout_aborted.set(aborted);
    }

    /// Replaces the layout budget for subsequent flushes.
    /// [`Duration::MAX`] disables it.
    ///
    /// Pushed into every existing frame's engine at once, not just recorded:
    /// the reflow a geometry read triggers is armed by the engine itself, and
    /// waiting for the next flush to sync it would leave that path on the old
    /// limit for as long as script keeps measuring.
    pub fn set_layout_budget(&self, limit: Duration) {
        self.layout_budget.set(limit);
        for frame in self.frames.pre_order() {
            frame.shared().layout.borrow_mut().set_budget(limit);
        }
    }

    /// Why the last layout flush ended without a layout, clearing it.
    ///
    /// `None` is the normal answer. `Some` means the page has **no** current
    /// layout: the box tree was discarded, so anything measured or painted
    /// since is the empty document, and a caller producing an artifact from it
    /// (a screenshot, a PDF, layout metrics) must report the failure rather
    /// than ship the blank result (ADR-0037 D7).
    #[must_use]
    pub fn take_layout_abort(&self) -> Option<oxidepage_layout::LayoutAborted> {
        self.layout_aborted.take()
    }

    /// Whether an abort is waiting to be taken, without taking it — paint
    /// reads this and must leave the flag for the artifact's caller.
    pub(crate) fn layout_abort_pending(&self) -> bool {
        let pending = self.layout_aborted.take();
        let answer = pending.is_some();
        self.layout_aborted.set(pending);
        answer
    }

    /// Records an abort raised outside [`Self::flush_layout`] — today only
    /// [`Page::page_boundaries`], which runs a budgeted layout pass of its own.
    pub(crate) fn note_layout_abort(&self, reason: oxidepage_layout::LayoutAborted) {
        self.layout_aborted.set(Some(reason));
    }

    /// Points a nested context's viewport at the content box of the `<iframe>`
    /// that embeds it.
    ///
    /// Safe to read here because the parent was reflowed earlier in the same
    /// pre-order walk, and an `<iframe>` is sized as a replaced element — by
    /// CSS and its attributes, never by what it contains — so the box is final
    /// and the child cannot feed back (ADR-0035 D6).
    fn size_frame_to_its_owner(&self, frame: &Rc<frame::Frame>) {
        let Some(owner) = frame.owner() else {
            return; // the top-level frame's viewport is the page's
        };
        let Some(parent) = self.frames.of_node(&self.shared.dom.borrow(), owner) else {
            return;
        };
        let Some(content) = parent.shared().layout.borrow().content_box(owner) else {
            return;
        };
        // The same rule a frame's own geometry read applies on demand.
        oxidepage_bindings::fit_frame_viewport(frame.shared(), content, self.viewport.get().dpr);
    }

    /// The current layout viewport, including its device pixel ratio.
    #[must_use]
    pub fn viewport(&self) -> Viewport {
        self.viewport.get()
    }

    /// Turns this page's HTTP cache use off (or back on).
    ///
    /// `Network.setCacheDisabled`. The cache itself is shared browser-wide, so
    /// this does not clear it — it makes *this page* neither read from nor
    /// write to it, which is what a driver asks for when it intercepts:
    /// a request served from cache never reaches the interceptor.
    pub fn set_cache_disabled(&self, disabled: bool) {
        self.net.set_cache_disabled(disabled);
    }

    /// Replaces `navigator.language`/`languages` **and** the `Accept-Language`
    /// header, together (ADR-0034 D6).
    ///
    /// Both halves or neither. A locale override that moved only the script
    /// side would leave every request advertising the old locale and every
    /// server answering in it — which is exactly the dishonesty
    /// `Emulation.setUserAgentOverride` is refused for, arrived at by a
    /// different road.
    ///
    /// Held to the same rules an embedder's [`NavigatorProfile`] is, so a
    /// driver cannot install a language list the profile API would reject.
    pub fn set_languages(&self, languages: Vec<String>) -> Result<(), JsError> {
        validate_languages(&languages)?;
        let header = accept_language_for(&languages);
        // The header is validated *before* anything is written, so a value the
        // net stack would refuse leaves both halves untouched rather than the
        // script side alone moved.
        self.net
            .set_accept_language(&header)
            .map_err(|error| JsError::Engine(error.to_string()))?;
        self.shared.set_navigator_languages(languages);
        // Every world caches the frozen `languages` array it handed out; each
        // must mint a fresh one or script would keep reading the old list.
        for world in self.worlds.all() {
            if let Some(state) = world.state() {
                state.forget_navigator_caches();
            }
        }
        Ok(())
    }

    /// Replaces the viewport: media queries re-evaluate and the next layout
    /// read reflows against the new size.
    pub fn set_viewport(&self, viewport: Viewport) {
        self.viewport.set(viewport);
        self.shared.style.borrow_mut().set_viewport(viewport);
        self.shared.layout.borrow_mut().set_viewport(viewport);
        self.with_cx(oxidepage_bindings::reevaluate_media_queries);
    }

    /// The border-box rect of `node` in viewport coordinates (reflows
    /// first). Mirrors `node.getBoundingClientRect()` for box-generating
    /// elements.
    #[must_use]
    pub fn layout_rect(&self, node: NodeId) -> Option<Rect> {
        self.flush_layout();
        self.shared.layout.borrow().border_box(node)
    }

    /// A debug dump of the box tree with computed layouts (reflows first).
    #[must_use]
    pub fn dump_layout(&self) -> String {
        self.flush_layout();
        self.shared.layout.borrow().dump()
    }

    /// The topmost element at viewport coordinates `(x, y)`, per
    /// `document.elementFromPoint` (reflows first).
    #[must_use]
    pub fn element_from_point(&self, x: f32, y: f32) -> Option<NodeId> {
        self.flush_layout();
        let dom = self.shared.dom.borrow();
        self.shared.layout.borrow().element_from_point(&dom, x, y)
    }

    /// The painted quads of `node` in viewport coordinates: one per client rect
    /// (so one per line for a wrapped inline), each as its four corners in
    /// top-left, top-right, bottom-right, bottom-left order — CDP's
    /// `DOM.getContentQuads`.
    ///
    /// Unlike [`Page::layout_rect`] this is not bounding-boxed, so a rotated or
    /// skewed element reports the quadrilateral an actionability check has to
    /// aim inside of rather than a rect that is mostly empty space.
    #[must_use]
    pub fn content_quads(&self, node: NodeId) -> Vec<[Point; 4]> {
        self.flush_layout();
        let dom = self.shared.dom.borrow();
        self.shared.layout.borrow().content_quads(&dom, node)
    }

    /// Scrolls `node` into view if it is not already fully visible, aligning
    /// `nearest` on both axes — CDP's `DOM.scrollIntoViewIfNeeded`, and the
    /// second primitive every actionability check is built from. `rect` is an
    /// optional sub-rectangle to reveal, relative to the element's border-box
    /// origin.
    ///
    /// Returns whether anything actually scrolled. Every scroll container on the
    /// chain is scrolled, innermost first, and a `scroll` event is queued for
    /// each one that moved — through the page's own event loop, *after* the
    /// layout borrow is released, because the algorithm itself must never
    /// re-enter JS.
    pub fn scroll_into_view_if_needed(&self, node: NodeId, rect: Option<Rect>) -> bool {
        self.flush_layout();
        let scrolled = {
            let dom = self.shared.dom.borrow();
            let mut layout = self.shared.layout.borrow_mut();
            oxidepage_layout::scroll_into_view(
                &mut layout,
                &dom,
                node,
                rect,
                oxidepage_layout::Align::Nearest,
                oxidepage_layout::Align::Nearest,
            )
        };
        for target in &scrolled {
            self.shared.queue_scroll_event(*target);
        }
        !scrolled.is_empty()
    }
}

/// Every input to [`Page::start_visible_image_loads`]'s gate, read live.
///
/// The two style/paint terms are folded hashes over **every** browsing context,
/// not the top one's values: the walk they gate hit-tests each deferred image
/// against its own frame's engine, so scrolling or restyling a frame has to
/// reopen the gate the same way scrolling the page does (ADR-0035 D1).
#[derive(Clone, Copy, PartialEq)]
struct LazyScanGate {
    dom_style_version: u64,
    dom_structure_version: u64,
    /// [`Page::frames_style_hash`] — every context's stylesheet version.
    frames_style: u64,
    /// Every context's [`oxidepage_layout::PaintStamp`] and document-scroll
    /// version, folded.
    frames_paint: u64,
}

/// Does `rect` (viewport-relative, as `bounding_client_rect` returns it) reach
/// the viewport expanded by `margin` on every side?
///
/// Inclusive on purpose. An image that has not loaded and carries no
/// `width`/`height`/`aspect-ratio` lays out 0×0, and a zero-area rect never
/// *overlaps* anything — a strict test would defer it forever, and it would
/// never load to gain the size that would undefer it.
fn intersects_viewport(rect: Rect, viewport: Viewport, margin: f32) -> bool {
    rect.min_y() <= viewport.height + margin
        && rect.max_y() >= -margin
        && rect.min_x() <= viewport.width + margin
        && rect.max_x() >= -margin
}

/// Reads a no-namespace attribute value off an element node.
fn attr_value(node: &oxidepage_dom::Node, name: &str) -> Option<String> {
    node.as_element()?
        .attrs()
        .iter()
        .find(|a| a.name.ns.is_empty() && &*a.name.local == name)
        .map(|a| a.value.to_string())
}

/// Collects absolute `background-image: url(...)` URLs from a computed style
/// into `out` (used to start background-image loads; WP-L).
fn collect_background_image_urls(style: &style::properties::ComputedValues, out: &mut Vec<String>) {
    for image in &style.get_background().background_image.0 {
        if let style::values::computed::image::Image::Url(url) = image
            && let Some(abs) = url.url()
        {
            out.push(abs.as_str().to_owned());
        }
    }
}

/// The `url()` sources of an `@font-face` rule that we could load, in
/// declaration order — the order the CSS Fonts algorithm tries them in, each
/// falling through to the next when it fails to download or parse.
///
/// `local()` sources and explicitly-unsupported formats (svg, embedded-opentype)
/// are skipped; we support WOFF2/WOFF/TrueType/OpenType and also try sources
/// with an unknown/absent `format(...)` hint (WP-D).
fn supported_font_srcs(
    sources: &[oxidepage_style::FontFaceSource],
) -> impl Iterator<Item = &str> + '_ {
    use oxidepage_style::FontFormatHint;

    sources.iter().filter_map(|source| {
        let url = source.url.as_deref()?;
        let format = source.format.or_else(|| format_from_ext(url));
        match format {
            // Supported, or an unknown/absent hint we still attempt.
            Some(
                FontFormatHint::Woff2
                | FontFormatHint::Woff
                | FontFormatHint::Truetype
                | FontFormatHint::Opentype,
            )
            | None => Some(url),
            // Explicitly unsupported (svg, embedded-opentype, …).
            Some(FontFormatHint::Other) => None,
        }
    })
}

/// Guesses a font format from a URL's file extension (`.woff2`/`.woff`/`.ttf`/
/// `.otf`), for `src:` entries that omit a `format(...)` hint.
fn format_from_ext(url: &str) -> Option<oxidepage_style::FontFormatHint> {
    use oxidepage_style::FontFormatHint;
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let ext = path.rsplit('.').next()?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "woff2" => FontFormatHint::Woff2,
        "woff" => FontFormatHint::Woff,
        "ttf" => FontFormatHint::Truetype,
        "otf" => FontFormatHint::Opentype,
        _ => return None,
    })
}

/// The status and headers the server sent, out of a [`NetEvent::Headers`]: a
/// loader asks what it *got*, not what CORS lets script see (ADR-0046).
fn wire_head<'a>(
    status: u16,
    headers: &'a [(String, String)],
    internal: Option<&'a oxidepage_net::InternalHead>,
) -> (u16, &'a [(String, String)]) {
    internal.map_or((status, headers), |wire| (wire.status, &wire.headers))
}

/// Extracts the `Content-Type` header value from a header list.
fn header_content_type(headers: &[(String, String)]) -> Option<String> {
    header_value(headers, "content-type")
}

/// A header value by case-insensitive name.
fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

/// A MIME type guessed from a filename extension.
///
/// Deliberately a short table rather than a dependency: the caller is an
/// embedder command, the value lands in a multipart `Content-Type`, and
/// `application/octet-stream` is the correct answer for anything unrecognised
/// — the Fetch multipart serializer says so.
fn mime_for_path(name: &str) -> String {
    let extension = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = match extension.as_str() {
        "txt" | "text" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    };
    mime.to_owned()
}

/// Mints a download guid, unique across every page in the process.
///
/// Process-wide rather than per-`Page`, which is what Chrome's UUID is in
/// effect: a driver keys downloads **browser-wide** by guid — Playwright's
/// `_onDownloadCreated` stores them on the browser, not the page — so two pages
/// each counting from 1 hand it the same key twice, and the second page's
/// terminal event completes the first page's entry.
fn next_download_guid() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "dl-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// The last path segment of a URL, as a filename.
fn filename_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let last = parsed.path_segments()?.next_back()?;
    // Percent-decoded so `my%20report.pdf` lands as `my report.pdf`, and
    // re-sanitized because decoding can reintroduce a separator.
    let decoded = percent_decode_path(last);
    oxidepage_net::sanitize_filename(&decoded)
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[index + 1..index + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Writes a download into `directory`, without overwriting anything.
///
/// The filename is attacker-influenced, so this is defended twice: `net`'s
/// [`oxidepage_net::sanitize_filename`] has already removed every path
/// separator, and the joined path is checked to still be *inside* the directory
/// before a byte is written. A name that is already taken gets a ` (n)` suffix
/// rather than replacing the file — a page must not be able to overwrite an
/// earlier download by naming it.
fn write_download(
    directory: &std::path::Path,
    filename: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, String> {
    // `std::fs`, deliberately, not `net::file::load_file`: that is gated on
    // `ResourcePolicy::allow_file` and is about *page-initiated* loads. A
    // download directory is the operator's choice, and conflating the two
    // would either break this or silently widen the page's own `file://`
    // reach (ADR-0032 D11's reasoning, applied the other way round).
    std::fs::create_dir_all(directory)
        .map_err(|e| format!("cannot create `{}`: {e}", directory.display()))?;
    let canonical = directory
        .canonicalize()
        .map_err(|e| format!("cannot resolve `{}`: {e}", directory.display()))?;

    let (stem, extension) = match filename.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (filename, String::new()),
    };
    for attempt in 0..MAX_DOWNLOAD_NAME_ATTEMPTS {
        let candidate = if attempt == 0 {
            filename.to_owned()
        } else {
            format!("{stem} ({attempt}){extension}")
        };
        let path = canonical.join(&candidate);
        // The separator strip should make this unreachable; it is here because
        // "should" is not a security property.
        if path.parent() != Some(canonical.as_path()) {
            return Err(String::from("the download filename escaped the directory"));
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::io::Write;
                file.write_all(bytes)
                    .map_err(|e| format!("cannot write `{}`: {e}", path.display()))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot create `{}`: {e}", path.display())),
        }
    }
    Err(format!(
        "`{filename}` and its first {MAX_DOWNLOAD_NAME_ATTEMPTS} alternatives are all taken"
    ))
}

/// Extracts the `charset` parameter from a `Content-Type` value.
fn content_type_charset(content_type: &str) -> Option<String> {
    content_type.split(';').find_map(|part| {
        part.trim()
            .strip_prefix("charset=")
            .map(|c| c.trim().trim_matches('"').to_owned())
    })
}

/// Whether [`Page::notify_rejections`] has anything to do in `world`.
fn has_rejections(world: &worlds::World) -> bool {
    world.state().is_some_and(|state| state.has_rejections())
}

/// Reports what a script of the page's own threw, or one that a driver has the
/// page run, under the name `url`.
fn report_own_script(cx: &BindCx<'_>, error: &JsError, url: &str) {
    let kind = ScriptErrorKind::Uncaught;
    oxidepage_bindings::report_script_exception(cx, kind, error, url, /* muted */ false);
}

/// Reports a throw escaping a lifecycle-event dispatch (`load`, `popstate`,
/// `scroll`, a synthesized input sequence).
///
/// `Callback`, not `Resource`: page script ran and raised this, even in the
/// `JsThrow::Value` arm where the value cannot be structured from here — the
/// dispatch helpers hand back a `JsThrow`, not a caught `JsError`.
fn report_throw(hooks: &LoopHooks, throw: oxidepage_js::JsThrow) {
    let message = match throw {
        oxidepage_js::JsThrow::Type(m) | oxidepage_js::JsThrow::Range(m) => m,
        oxidepage_js::JsThrow::Host { name, message, .. } => format!("{name}: {message}"),
        oxidepage_js::JsThrow::Value(_) => "exception while firing a lifecycle event".to_owned(),
        oxidepage_js::JsThrow::Interrupt => "interrupted".to_owned(),
    };
    hooks.report_error(ScriptError::engine(
        ScriptErrorKind::Callback,
        message,
        hooks.now_ms(),
    ));
}

/// Convenience: build a page and load `html` in one call.
pub fn load_html_page(html: &str, options: PageOptions) -> Result<Page, JsError> {
    let page = Page::new(options)?;
    page.load_html(html)?;
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::{format_from_ext, supported_font_srcs};
    use oxidepage_style::{FontFaceSource, FontFormatHint};

    fn src(
        url: Option<&str>,
        local: Option<&str>,
        format: Option<FontFormatHint>,
    ) -> FontFaceSource {
        FontFaceSource {
            url: url.map(str::to_owned),
            local: local.map(str::to_owned),
            format,
        }
    }

    #[test]
    fn supported_font_srcs_keeps_declaration_order() {
        // A `.ttf` declared before a `.woff2`: the CSS algorithm tries the first
        // supported source (the ttf) first, not the "preferred" woff2. The woff2
        // remains as the fallback if the ttf fails.
        let sources = vec![
            src(Some("a.ttf"), None, Some(FontFormatHint::Truetype)),
            src(Some("b.woff2"), None, Some(FontFormatHint::Woff2)),
        ];
        assert_eq!(
            supported_font_srcs(&sources).collect::<Vec<_>>(),
            ["a.ttf", "b.woff2"]
        );
    }

    #[test]
    fn supported_font_srcs_skips_local_and_unsupported_formats() {
        let sources = vec![
            src(None, Some("Local Font"), None), // local(): no url
            src(Some("i.svg"), None, Some(FontFormatHint::Other)), // svg: unsupported
            src(Some("c.woff"), None, Some(FontFormatHint::Woff)), // first supported
            src(Some("d.otf"), None, Some(FontFormatHint::Opentype)), // its fallback
        ];
        assert_eq!(
            supported_font_srcs(&sources).collect::<Vec<_>>(),
            ["c.woff", "d.otf"]
        );
    }

    #[test]
    fn format_from_ext_reads_the_extension() {
        assert_eq!(
            format_from_ext("https://x/y.woff2?v=1"),
            Some(FontFormatHint::Woff2)
        );
        assert_eq!(format_from_ext("x.ttf"), Some(FontFormatHint::Truetype));
        assert_eq!(format_from_ext("x.png"), None);
    }
}
