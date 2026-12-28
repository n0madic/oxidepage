//! The target registry: what a `targetId` names, and how a page's events reach
//! the sockets watching it.
//!
//! Three things live here because they are one problem:
//!
//! 1. **Identity.** CDP addresses everything by opaque hex ids. The engine
//!    addresses pages by [`PageId`] and contexts by [`ContextId`], both `u64`
//!    counters. The registry is the only place the two vocabularies meet.
//! 2. **The event pump.** [`PageHandle::events`] hands back a *clone of one
//!    receiver*, and cloning a `crossbeam` receiver splits the stream instead of
//!    duplicating it (`crates/engine/src/page.rs:173`). So there must be exactly
//!    one reader per page, forever, and it cannot be a connection — connections
//!    come and go while the page keeps running. The pump is that reader: one OS
//!    thread per page, started with the target, ended by `PageEvent::Closed`.
//! 3. **Fan-out.** The pump republishes onto a broadcast bus that every open
//!    connection subscribes to. A connection decides for itself which of those
//!    signals its sessions care about, because "is `Page` enabled" is per
//!    session, not per page.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};

use crossbeam_channel::{Receiver, Sender};
use oxidepage_engine::page_api::{NavigationEventKind, NetworkEvent, RequestId, ResourceType};
use oxidepage_engine::{
    Browser, BrowserContext, ContextId, EngineError, NewPageOptions, PageEvent, PageHandle, PageId,
};
use serde::Serialize;

use crate::frame::Frame;
use crate::token::random_hex;
use crate::window::Window;

/// What a driver sees when it enumerates targets.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TargetInfo {
    pub target_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub url: String,
    pub attached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_context_id: Option<String>,
}

/// A signal broadcast to every connection.
///
/// Deliberately *not* a protocol event: whether it becomes one — and with which
/// `sessionId` — is a per-connection decision that depends on which domains that
/// connection has enabled.
#[derive(Debug, Clone)]
pub enum TargetSignal {
    Created(TargetInfo),
    InfoChanged(TargetInfo),
    Destroyed {
        target_id: String,
    },
    /// One page event, tagged with the target it came from.
    Page {
        target_id: String,
        event: PageEvent,
    },
}

struct TargetEntry {
    info: TargetInfo,
    page: PageHandle,
    context: BrowserContext,
    /// The target's **top-level** frame — the loader bookkeeping of the
    /// document a `Page.navigate` produces, and that frame's URL, live there
    /// (see [`crate::frame`]).
    frame: Frame,
    /// The committed loader of each *nested* frame, by its CDP `frameId`.
    ///
    /// A loader identifies one **document load**, and a nested frame commits
    /// its own — so reporting the top frame's, as this did while frames were
    /// new, tells a driver that every frame of the page is showing the same
    /// document. Puppeteer's `isNavigationRequest` and Playwright's document
    /// bookkeeping both key on the pair, and a shared id makes a child frame's
    /// navigation indistinguishable from its embedder's.
    ///
    /// A plain map rather than a tree of [`Frame`]s: the engine owns the frame
    /// tree and answers `Page.getFrameTree` from it, so the only thing missing
    /// on this side is the one string the protocol invented. Entries go when
    /// the frame does.
    child_loaders: HashMap<String, String>,
    /// How many navigations of this target's top frame the **pump** has seen
    /// end, counting commits, same-document commits and failures alike.
    ///
    /// The one thing a command handler can wait on. `Page.navigate` runs on a
    /// session lane and returns as soon as the *page thread* is done, while the
    /// loader it must answer with is folded in by the pump thread reading that
    /// page's event stream — so reading the loader straight after the call
    /// races, and the answer is the **outgoing** document's id whenever the
    /// pump has not caught up (see [`TargetRegistry::await_navigation_end`]).
    ///
    /// Counted on the *terminal* kinds only. Counting `Started` too would let
    /// the wait finish between the mint and the commit, which is the same stale
    /// read with extra steps.
    navigations_ended: u64,
    window: Window,
}

struct Registry {
    targets: HashMap<String, TargetEntry>,
    /// Insertion order, so `Target.getTargets` is stable across calls.
    order: Vec<String>,
    /// Protocol id -> engine context, the default context included: every
    /// target reports the id of the context it is in, and only
    /// `Target.getBrowserContexts` hides the default one.
    contexts: HashMap<String, BrowserContext>,
    subscribers: Vec<(SubscriptionId, Sender<TargetSignal>)>,
    next_subscription: u64,
    /// The number of the window made last.
    last_window: u32,
}

/// Identifies one connection's subscription so it can be cancelled.
///
/// Cancellation has to be explicit: the registry holds the `Sender`, so the
/// `Receiver` never sees a disconnect on its own and a thread blocked in
/// `recv()` would never wake. Dropping the receiver is not enough either — the
/// registry would only notice on the next `publish`, which may never come for
/// an idle browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionId(u64);

/// A connection's handle on the broadcast bus.
pub struct Subscription {
    pub id: SubscriptionId,
    pub signals: Receiver<TargetSignal>,
}

/// Shared, `Send + Sync` state behind every connection.
#[derive(Clone)]
pub struct TargetRegistry(Arc<Shared>);

struct Shared {
    browser: Browser,
    /// The context the browser was born with.
    ///
    /// Read from the browser rather than assumed: contexts are numbered from
    /// **1** (`Browser::new` seeds `next_context` at 1), so a hardcoded
    /// `ContextId(0)` matches nothing and would report the default context as a
    /// disposable one — which a driver would then dispose, taking the browser's
    /// own pages with it.
    default_context: ContextId,
    inner: Mutex<Registry>,
    /// Signalled by the pump whenever a navigation ends, so a command handler
    /// can wait for its own navigation to be folded in rather than poll for it
    /// (ADR-0004's no-busy-wait rule applies here too). One condvar for the
    /// whole registry: a wait is rare — one command, once — and per-target
    /// condvars would be a map to keep in sync with `targets` for no gain.
    navigation_ended: Condvar,
}

impl TargetRegistry {
    /// Wraps a browser, adopting any pages it already has.
    #[must_use]
    pub fn new(browser: Browser) -> Self {
        let default_context = browser.default_context().id();
        let registry = TargetRegistry(Arc::new(Shared {
            browser,
            default_context,
            inner: Mutex::new(Registry {
                targets: HashMap::new(),
                order: Vec::new(),
                contexts: HashMap::new(),
                subscribers: Vec::new(),
                next_subscription: 0,
                last_window: 0,
            }),
            navigation_ended: Condvar::new(),
        }));
        for context in registry.0.browser.contexts() {
            let id = registry.adopt_context(&context);
            for page in context.pages() {
                // `None`: a pre-existing page may be anywhere, so its URL is
                // read back by the pump instead of guessed at here.
                registry.adopt_page(page, context.clone(), Some(id.clone()), None);
            }
        }
        registry
    }

    #[must_use]
    pub fn browser(&self) -> &Browser {
        &self.0.browser
    }

    /// Subscribes a connection to the broadcast bus.
    ///
    /// Unbounded on purpose: the alternative is dropping protocol events, and a
    /// driver that misses a `loadEventFired` waits for it until its own timeout
    /// fires. The engine's bus upstream is already bounded
    /// (`BrowserOptions::event_capacity`), so the backpressure that matters is
    /// applied where a page can be told about it — `PageEvent::Dropped`.
    #[must_use]
    pub fn subscribe(&self) -> Subscription {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut inner = self.lock();
        inner.next_subscription += 1;
        let id = SubscriptionId(inner.next_subscription);
        inner.subscribers.push((id, tx));
        Subscription { id, signals: rx }
    }

    /// Ends a subscription, disconnecting the receiver so the connection's
    /// event thread returns from `recv()`.
    pub fn unsubscribe(&self, id: SubscriptionId) {
        self.lock()
            .subscribers
            .retain(|(existing, _)| *existing != id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        // A poisoned registry means a connection thread panicked mid-update.
        // The map is still structurally sound (every mutation under this lock
        // is a single insert or remove), and refusing to serve any further
        // request would turn one bad command into a dead server.
        self.0.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(inner: &mut Registry, signal: TargetSignal) {
        inner
            .subscribers
            .retain(|(_, tx)| tx.send(signal.clone()).is_ok());
    }

    /// Registers a context under a protocol id, returning it.
    pub fn adopt_context(&self, context: &BrowserContext) -> String {
        let mut inner = self.lock();
        if let Some((id, _)) = inner
            .contexts
            .iter()
            .find(|(_, existing)| existing.id() == context.id())
        {
            return id.clone();
        }
        let id = random_hex();
        inner.contexts.insert(id.clone(), context.clone());
        id
    }

    #[must_use]
    pub fn context(&self, id: &str) -> Option<BrowserContext> {
        self.lock().contexts.get(id).cloned()
    }

    /// Every browsing context, the default one included.
    ///
    /// Unlike [`TargetRegistry::context_ids`], which deliberately hides the
    /// default context from `Target.getBrowserContexts`, a browser-level
    /// command with no `browserContextId` means *all* of them.
    #[must_use]
    pub fn all_contexts(&self) -> Vec<BrowserContext> {
        self.lock().contexts.values().cloned().collect()
    }

    /// Every context id except the default one's — Chrome does not list the
    /// default context in `Target.getBrowserContexts`, and Puppeteer treats a
    /// listed id as a disposable incognito context.
    #[must_use]
    pub fn context_ids(&self) -> Vec<String> {
        let default_context = self.0.default_context;
        let inner = self.lock();
        inner
            .contexts
            .iter()
            .filter(|(_, context)| context.id() != default_context)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Closes a context and every target in it.
    ///
    /// The default context is refused: it is the one context the browser cannot
    /// live without (`Browser::default_context` is documented never to panic),
    /// and it is never handed out by `getBrowserContexts`, so a request to
    /// dispose it means the driver is confused rather than deliberate.
    pub fn dispose_context(&self, id: &str) -> Result<(), EngineError> {
        let context = {
            let mut inner = self.lock();
            match inner.contexts.get(id) {
                Some(context) if context.id() == self.0.default_context => {
                    return Err(EngineError::Closed);
                }
                _ => inner.contexts.remove(id),
            }
        };
        let Some(context) = context else {
            return Err(EngineError::Closed);
        };
        for page in context.pages() {
            self.destroy(&self.target_id_for(page.id()).unwrap_or_default());
        }
        context.close();
        Ok(())
    }

    /// Creates a page target in `context` and starts its pump.
    pub fn create_page(
        &self,
        context: &BrowserContext,
        options: NewPageOptions,
    ) -> Result<String, EngineError> {
        let context_id = self.adopt_context(context);
        // The document URL of a page that has not navigated is exactly what was
        // asked for, so it is known without a round trip.
        let initial_url = options
            .url
            .clone()
            .unwrap_or_else(|| String::from("about:blank"));
        let page = context.new_page(options)?;
        // **Every** page reports a `browserContextId`, the default context's
        // included, which is what Chrome does — and Playwright asserts on it in
        // `_onAttachedToTarget`, so an absent one makes `connectOverCDP` throw
        // before a single check can run. What keeps a driver from *disposing*
        // the default context is that `Target.getBrowserContexts` still does
        // not list it (see `context_ids`), and `dispose_context` refuses it
        // outright.
        Ok(self.adopt_page(page, context.clone(), Some(context_id), Some(initial_url)))
    }

    /// Registers an already-running page and spawns its pump thread.
    ///
    /// `initial_url` is taken on trust rather than read back from the page. A
    /// probe would be a blocking `PageHandle::with`, and an ordinary job on a
    /// **suspended** page is deferred until `resume()` — which a driver using
    /// `setAutoAttach { waitForDebuggerOnStart: true }` can only send *after*
    /// `Target.createTarget` answers. That deadlock resolves only when the
    /// 30 s command timeout expires, long past the driver's own. The pump
    /// corrects the URL asynchronously for pages that were adopted rather than
    /// created here.
    fn adopt_page(
        &self,
        page: PageHandle,
        context: BrowserContext,
        browser_context_id: Option<String>,
        initial_url: Option<String>,
    ) -> String {
        let target_id = random_hex();
        let info = TargetInfo {
            target_id: target_id.clone(),
            kind: String::from("page"),
            title: String::new(),
            url: initial_url.clone().unwrap_or_default(),
            attached: false,
            browser_context_id: browser_context_id.clone(),
        };

        {
            let mut inner = self.lock();
            inner.last_window += 1;
            let window = Window::new(inner.last_window);
            inner.order.push(target_id.clone());
            inner.targets.insert(
                target_id.clone(),
                TargetEntry {
                    info: info.clone(),
                    page: page.clone(),
                    context,
                    frame: Frame::new(target_id.clone(), info.url.clone()),
                    child_loaders: HashMap::new(),
                    navigations_ended: 0,
                    window,
                },
            );
            Self::publish(&mut inner, TargetSignal::Created(info));
        }

        // Only a page whose URL the caller could not supply needs the probe.
        self.spawn_pump(target_id.clone(), page, initial_url.is_none());
        target_id
    }

    /// The one reader of a page's event stream.
    ///
    /// It must outlive every connection and must never be duplicated — see the
    /// module header. The thread ends when the stream ends, which the engine
    /// guarantees by making `Closed` (or `Crashed`) the last event.
    fn spawn_pump(&self, target_id: String, page: PageHandle, probe_url: bool) {
        let events = page.events();
        let registry = self.clone();
        let name = format!("cdp-pump-{}", page.id());
        let pumped = target_id.clone();
        let probe = page.clone();
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            // Reconcile the URL of a page this registry *adopted* rather than
            // created, where the caller could not know it. Blocking is fine
            // here — this thread has nothing else to do yet, and a suspended
            // page simply answers once it resumes. That is precisely why the
            // probe does not belong on the creation path, which must answer
            // `Target.createTarget` promptly.
            if probe_url
                && let Ok(url) = probe.with(|p| p.dom().document_url().to_owned())
                && !url.is_empty()
            {
                registry.update_info(&pumped, Some(&url), None);
            }
            while let Ok(event) = events.recv() {
                let terminal = matches!(event, PageEvent::Closed | PageEvent::Crashed { .. });
                // A committed navigation changes what the target *is*, which
                // is registry state rather than per-connection state — so it
                // is folded in once, here, instead of by every connection.
                if let PageEvent::Navigation(navigation) = &event {
                    match navigation.kind {
                        // A navigation *starting* mints the loader its document
                        // will have (ADR-0032 D6a). It has to happen here,
                        // before the signal is published, because the `init`
                        // lifecycle event built from this very signal must
                        // carry it — an `init` naming the outgoing loader hangs
                        // `page.goto()` outright.
                        NavigationEventKind::Started => {
                            registry.begin_navigation(&pumped);
                        }
                        // A cross-document commit is a *new document*: it
                        // adopts the pending loader. Folded in once, here,
                        // rather than by every connection, so every session
                        // sees the same id.
                        NavigationEventKind::Committed => {
                            registry.update_info(&pumped, Some(&navigation.url), None);
                            registry.new_loader(&pumped);
                            registry.note_navigation_ended(&pumped);
                        }
                        // Classified *before* the URL moves: the
                        // `navigationType` a driver reads is a statement about
                        // the difference between the outgoing URL and this one,
                        // and `update_info` is about to overwrite the outgoing
                        // one. Folded in here, once, for the same reason the
                        // loader is — every session must see the same answer.
                        NavigationEventKind::SameDocument => {
                            registry.note_same_document(&pumped, &navigation.url);
                            registry.update_info(&pumped, Some(&navigation.url), None);
                            registry.note_navigation_ended(&pumped);
                        }
                        // A navigation that never committed — it failed, or it
                        // turned out to be a download — must not leave its
                        // loader pending. `loading_loader_id` would keep
                        // reporting an id no document ever had, so every later
                        // lifecycle event for the document that *is* current
                        // would carry a phantom loader: exactly what D6a says a
                        // driver telling documents apart by loader must not see.
                        NavigationEventKind::Failed => {
                            registry.abandon_navigation(&pumped);
                            registry.note_navigation_ended(&pumped);
                        }
                        _ => {}
                    }
                }
                // The top-level document request is the one whose protocol id
                // *is* the loader; this records which request that is. A
                // *nested* frame's document request is not — it belongs to that
                // frame's loader, and claiming it here would make a frame's
                // load look like the page's (ADR-0035 D9).
                if let PageEvent::Network {
                    event:
                        NetworkEvent::Requested {
                            id,
                            resource_type: ResourceType::Document,
                            ..
                        },
                    frame,
                } = &event
                    && frame.is_none_or(|frame| frame == oxidepage_engine::page_api::MAIN_FRAME)
                {
                    registry.begin_document_load(&pumped, *id);
                }
                {
                    let mut inner = registry.lock();
                    Self::publish(
                        &mut inner,
                        TargetSignal::Page {
                            target_id: pumped.clone(),
                            event,
                        },
                    );
                }
                if terminal {
                    break;
                }
            }
            registry.destroy(&pumped);
        });
        if spawned.is_err() {
            // Out of threads: the target exists but will never report an event.
            // Destroying it immediately is more honest than leaving a target a
            // driver can attach to and then wait on forever.
            self.destroy(&target_id);
        }
    }

    /// Removes a target and announces it. Idempotent — the pump and an explicit
    /// `Target.closeTarget` both call it, and they race by design.
    pub fn destroy(&self, target_id: &str) {
        let mut inner = self.lock();
        if inner.targets.remove(target_id).is_none() {
            return;
        }
        inner.order.retain(|id| id != target_id);
        Self::publish(
            &mut inner,
            TargetSignal::Destroyed {
                target_id: target_id.to_owned(),
            },
        );
    }

    #[must_use]
    pub fn page(&self, target_id: &str) -> Option<PageHandle> {
        self.lock().targets.get(target_id).map(|t| t.page.clone())
    }

    #[must_use]
    pub fn context_of(&self, target_id: &str) -> Option<BrowserContext> {
        self.lock()
            .targets
            .get(target_id)
            .map(|t| t.context.clone())
    }

    #[must_use]
    pub fn info(&self, target_id: &str) -> Option<TargetInfo> {
        self.lock().targets.get(target_id).map(|t| t.info.clone())
    }

    /// The window of a target, as of now (see [`crate::window`]).
    #[must_use]
    pub fn window(&self, target_id: &str) -> Option<Window> {
        self.lock().targets.get(target_id).map(|t| t.window)
    }

    pub fn update_window(&self, target_id: &str, change: impl FnOnce(&mut Window)) {
        if let Some(target) = self.lock().targets.get_mut(target_id) {
            change(&mut target.window);
        }
    }

    /// The target that is in the window `id`.
    #[must_use]
    pub fn target_of_window(&self, id: u32) -> Option<String> {
        let inner = self.lock();
        let mut targets = inner.targets.iter();
        targets
            .find(|(_, target)| target.window.id == id)
            .map(|(target_id, _)| target_id.clone())
    }

    /// A snapshot of a target's frame.
    ///
    /// A clone rather than a borrow, because the frame lives behind the
    /// registry's mutex and every caller is on a connection thread. The rest of
    /// the loader accessors below are thin delegates onto the same state — the
    /// rules they enforce are documented on [`Frame`], where they now live.
    #[must_use]
    pub fn frame(&self, target_id: &str) -> Option<Frame> {
        self.lock().targets.get(target_id).map(|t| t.frame.clone())
    }

    /// Mints and records the loader of a nested frame's fresh document.
    ///
    /// Called once per frame event, **outside** the per-session fan-out: two
    /// sessions watching one page must be told the same loader, and minting
    /// inside the loop would give each its own.
    pub fn commit_child_loader(&self, target_id: &str, frame_id: &str) -> String {
        let loader = crate::token::random_hex();
        let mut inner = self.lock();
        if let Some(entry) = inner.targets.get_mut(target_id) {
            entry
                .child_loaders
                .insert(frame_id.to_owned(), loader.clone());
        }
        loader
    }

    /// The committed loader of a nested frame, if it has one.
    #[must_use]
    pub fn child_loader(&self, target_id: &str, frame_id: &str) -> Option<String> {
        self.lock()
            .targets
            .get(target_id)?
            .child_loaders
            .get(frame_id)
            .cloned()
    }

    /// Forgets a nested frame's loader once the frame is gone.
    pub fn forget_child_loader(&self, target_id: &str, frame_id: &str) {
        if let Some(entry) = self.lock().targets.get_mut(target_id) {
            entry.child_loaders.remove(frame_id);
        }
    }

    /// The id of the document currently **committed** in `target_id`
    /// ([`Frame::loader_id`]).
    #[must_use]
    pub fn loader_id(&self, target_id: &str) -> Option<String> {
        self.lock()
            .targets
            .get(target_id)
            .map(|t| t.frame.loader_id().to_owned())
    }

    /// The loader every event of the load in flight belongs to
    /// ([`Frame::loading_loader_id`]) — what `Page.lifecycleEvent` must carry.
    #[must_use]
    pub fn loading_loader_id(&self, target_id: &str) -> Option<String> {
        self.lock()
            .targets
            .get(target_id)
            .map(|t| t.frame.loading_loader_id().to_owned())
    }

    /// Mints the loader for a navigation that is *starting*, and returns it
    /// ([`Frame::begin_navigation`]).
    pub fn begin_navigation(&self, target_id: &str) -> Option<String> {
        let mut inner = self.lock();
        Some(inner.targets.get_mut(target_id)?.frame.begin_navigation())
    }

    /// Commits the pending loader, or mints one for a commit that had no
    /// navigation of its own ([`Frame::commit_loader`]).
    pub fn new_loader(&self, target_id: &str) -> Option<String> {
        let mut inner = self.lock();
        Some(inner.targets.get_mut(target_id)?.frame.commit_loader())
    }

    /// How many navigations of this target the pump has seen *end*.
    ///
    /// Read before a command starts a navigation and waited on afterwards; see
    /// [`TargetRegistry::await_navigation_end`].
    #[must_use]
    pub fn navigations_ended(&self, target_id: &str) -> u64 {
        self.lock()
            .targets
            .get(target_id)
            .map_or(0, |t| t.navigations_ended)
    }

    /// Records that a navigation ended, waking whoever is waiting for it.
    fn note_navigation_ended(&self, target_id: &str) {
        if let Some(entry) = self.lock().targets.get_mut(target_id) {
            entry.navigations_ended += 1;
        }
        // Broadcast, not `notify_one`: the condvar is shared by every target,
        // so the waiter this wakes may belong to a different one.
        self.0.navigation_ended.notify_all();
    }

    /// Blocks until this target's navigation count passes `seen`, or `timeout`
    /// runs out.
    ///
    /// The barrier between a command and the pump. `Page.navigate` answers on a
    /// session lane the moment the *page thread* is done, but the `loaderId` it
    /// must report is minted and adopted by the pump thread as it reads that
    /// page's event stream — two threads, no ordering between them. Reading the
    /// loader straight after the call therefore reports the **outgoing**
    /// document's id whenever the pump has not caught up, which is a stale
    /// answer to `Page.navigate` and two identical ids for two navigations.
    ///
    /// `seen` must be taken **before** the navigation is started: taken after,
    /// the pump may already have folded everything in and the wait would be for
    /// an event that has been and gone.
    ///
    /// A timeout is not an error. The answer then carries whatever the registry
    /// holds — today's behaviour — because a degraded `loaderId` is a better
    /// answer to a navigation that genuinely happened than a failed command.
    /// The same is true of a target that vanished while we waited: it is gone
    /// from the map, so the wait ends and the caller's `unwrap_or_default`
    /// applies.
    pub fn await_navigation_end(&self, target_id: &str, seen: u64, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = self.lock();
        loop {
            match inner.targets.get(target_id) {
                Some(entry) if entry.navigations_ended > seen => return,
                // Gone: nothing left to wait for.
                None => return,
                Some(_) => {}
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return;
            };
            let (guard, _) = self
                .0
                .navigation_ended
                .wait_timeout(inner, remaining)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    /// Drops the pending loader of a navigation that never committed
    /// ([`Frame::abandon_navigation`]).
    pub fn abandon_navigation(&self, target_id: &str) {
        let mut inner = self.lock();
        if let Some(entry) = inner.targets.get_mut(target_id) {
            entry.frame.abandon_navigation();
        }
    }

    /// Records which request is the document request of the load in flight, so
    /// its protocol id can be the loader ([`Frame::begin_document_load`]).
    pub fn begin_document_load(&self, target_id: &str, request: RequestId) -> Option<String> {
        let mut inner = self.lock();
        Some(
            inner
                .targets
                .get_mut(target_id)?
                .frame
                .begin_document_load(request),
        )
    }

    /// The substituted protocol id for `request`, iff it is the document
    /// request of the load now in flight ([`Frame::document_loader`]).
    #[must_use]
    pub fn document_loader(&self, target_id: &str, request: RequestId) -> Option<String> {
        self.lock()
            .targets
            .get(target_id)?
            .frame
            .document_loader(request)
    }

    /// The inverse of [`TargetRegistry::document_loader`]
    /// ([`Frame::request_for_loader`]).
    #[must_use]
    pub fn request_for_loader(&self, target_id: &str, loader: &str) -> Option<RequestId> {
        self.lock()
            .targets
            .get(target_id)?
            .frame
            .request_for_loader(loader)
    }

    /// Classifies a same-document navigation to `url` against the URL the frame
    /// still has, so `Page.navigatedWithinDocument` can carry a
    /// `navigationType` ([`SameDocumentType`]).
    ///
    /// **Must run before [`TargetRegistry::update_info`] moves the URL** — the
    /// frame's own URL is the only record of the outgoing one.
    pub fn note_same_document(&self, target_id: &str, url: &str) {
        let mut inner = self.lock();
        if let Some(entry) = inner.targets.get_mut(target_id) {
            entry.frame.note_same_document(url);
        }
    }

    #[must_use]
    pub fn target_id_for(&self, page_id: PageId) -> Option<String> {
        let inner = self.lock();
        inner
            .order
            .iter()
            .find(|id| {
                inner
                    .targets
                    .get(*id)
                    .is_some_and(|t| t.page.id() == page_id)
            })
            .cloned()
    }

    /// Every live target, in creation order.
    #[must_use]
    pub fn infos(&self) -> Vec<TargetInfo> {
        let inner = self.lock();
        inner
            .order
            .iter()
            .filter_map(|id| inner.targets.get(id).map(|t| t.info.clone()))
            .collect()
    }

    /// Records a new URL/title for a target and broadcasts `InfoChanged` — but
    /// only when something actually changed, so a page that fires several
    /// lifecycle events for one navigation does not produce four identical
    /// `Target.targetInfoChanged` events.
    pub fn update_info(&self, target_id: &str, url: Option<&str>, attached: Option<bool>) {
        let mut inner = self.lock();
        let Some(entry) = inner.targets.get_mut(target_id) else {
            return;
        };
        let mut changed = false;
        if let Some(url) = url
            && entry.frame.url() != url
        {
            // A URL belongs to a *frame*. `TargetInfo::url` mirrors the top
            // frame's, which is the only frame there is until stage 11 — so the
            // two move together, from here and nowhere else.
            entry.frame.set_url(url);
            entry.info.url = url.to_owned();
            changed = true;
        }
        if let Some(attached) = attached
            && entry.info.attached != attached
        {
            entry.info.attached = attached;
            changed = true;
        }
        if !changed {
            return;
        }
        let info = entry.info.clone();
        Self::publish(&mut inner, TargetSignal::InfoChanged(info));
    }
}
