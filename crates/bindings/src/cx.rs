//! `BindCx`: the per-call bindings context. Bundles the active JS scope with
//! the page state and provides WebIDL argument conversion, wrapper cache
//! management (§5.3 identity + pin contract), interface registration for the
//! generated glue, and exception construction.

use std::cell::RefCell;
use std::rc::Rc;

use oxidepage_base::{DomException, DomExceptionKind, FrameId, MAIN_FRAME, NO_FRAME, NodeId};
use oxidepage_dom::{NodeData, NodeKind};
use oxidepage_js::{HostCall, HostFn, JsObject, JsScope, JsThrow, JsValue, PropertyDef};

use crate::collections::CollectionData;
use crate::console::{ScriptError, ScriptErrorKind};
use crate::cssdata::{RuleData, RuleListData, SheetData, StyleDeclData};
use crate::events::{EventData, EventTargetKey};
use crate::filedata::{BlobData, FileInput, FileReaderData};
use crate::netdata::{
    FormDataData, HeadersData, RequestData, ResponseData, UrlData, UrlSearchParamsData, XhrData,
    XhrRef,
};
use crate::state::{
    AbortSignalData, AttrData, HostData, InterfaceEntry, IntersectionObserverData, IoEntryView,
    JsRefs, MediaQueryListData, NavigatorData, RecordView, RectData, ResizeObserverData,
    RoEntryView, ScreenData, TAG_NODE, TAG_SLAB, VisualViewportData, WorldId, WorldState,
};
use crate::storage::StorageHandle;
use crate::window_open::WindowProxyData;
use crate::worker::{WorkerData, WorkerEntry, WorkerId};

/// Glue-function signature emitted by the codegen.
pub(crate) type NativeFn = fn(&BindCx<'_>, &HostCall) -> Result<JsValue, JsThrow>;

/// Constructor behavior for [`BindCx::finish_interface`].
pub(crate) enum CtorSpec {
    /// `new X()` throws `TypeError: Illegal constructor`.
    Illegal,
    /// IDL-declared constructor.
    Native { length: u32, construct: NativeFn },
}

/// The bindings context: an entered scope plus the page state.
pub struct BindCx<'a> {
    pub scope: &'a dyn JsScope,
    pub state: Rc<WorldState>,
}

/// The page state installed in `scope`'s realm. Host callbacks recover it here
/// rather than capturing it, which keeps JS→Rust reference cycles impossible.
pub fn world_state(scope: &dyn JsScope) -> Result<Rc<WorldState>, JsThrow> {
    scope
        .state()
        .and_then(|s| s.downcast::<WorldState>().ok())
        .ok_or_else(|| JsThrow::Type("no page state installed in this realm".into()))
}

/// Makes the object of a [`BindCx::dom_throw`].
fn make_dom_exception(scope: &dyn JsScope, name: &str, message: &str) -> JsThrow {
    let made = world_state(scope)
        .and_then(|state| BindCx { scope, state }.make_dom_exception_value(name, message));
    match made {
        Ok(value) => JsThrow::Value(value),
        Err(_) => JsThrow::Type(format!("{name}: {message}")),
    }
}

/// Wraps a plain glue function into an engine `HostFn`. The closure captures
/// nothing stateful: the page state is recovered from the scope at call time.
pub(crate) fn native(f: NativeFn) -> HostFn {
    native_inner(f, false)
}

/// [`native`] for a `[CEReactions]` member: the call is scoped in a custom
/// element reactions stack entry, so every reaction it enqueues (upgrade,
/// connected, disconnected, attributeChanged) is invoked *before it returns to
/// script* — the spec's timing, and what `el.innerHTML = '<my-el>'` followed by
/// a method call on the new element depends on (ADR-0021).
pub(crate) fn native_ce(f: NativeFn) -> HostFn {
    native_inner(f, true)
}

fn native_inner(f: NativeFn, ce: bool) -> HostFn {
    Rc::new(move |scope, call| {
        let cx = BindCx {
            scope,
            state: world_state(scope)?,
        };
        // "Push a new element queue": a mark into the DOM's FIFO. A nested
        // `[CEReactions]` call marks above ours, so the slices cannot interleave.
        let mark = ce.then(|| cx.state.dom.borrow().custom_reaction_mark());
        let result = f(&cx, &call);
        // The interpreter asks whether to stop only every so many steps, and
        // each may be a call that copies a large buffer. Only a worker is
        // stopped from outside; on a page this is one check of an `Option`.
        if let Some(worker) = &cx.state.worker_scope
            && worker.host.is_stopped()
        {
            return Err(JsThrow::Interrupt);
        }
        if result.is_ok() {
            // A DOM mutation may have added or removed element ids; the names
            // must be visible to the script that resumes after this call, and
            // to any inline script the call connected.
            crate::sync_named_properties(&cx)?;
            // The script may be another window's, and have named this one.
            if cx.state.group.is_shared() {
                cx.sync_names_of(&cx.asking())?;
            }
            // "Pop the element queue and invoke its reactions." Gated on
            // `is_ok` like the sibling hooks: a DOM operation validates before
            // it mutates, so a throwing one enqueued nothing — and were that
            // ever untrue, the reactions are not lost, they fall through to the
            // enclosing operation's drain or to the microtask checkpoint.
            // Main world only (ADR-0033 D8): a definition's constructor is a
            // main-world function, so reactions cannot run anywhere else. From
            // another world they stay on the DOM's backup queue and the event
            // loop's own step drains them, in the main world — losing the
            // spec's "before the operation returns to script" timing for
            // utility-world mutations, which is a documented divergence.
            if let Some(mark) = mark
                && cx.state.is_main()
            {
                crate::invoke_custom_element_reactions(&cx, mark);
            }
            // …and if it queued a MutationObserver record, the spec queues the
            // compound microtask *now*, so it is ordered against promise
            // reactions queued later in this same task. This is the one point
            // where the DOM borrow is released but no further JS has run. It
            // runs after the reactions so that records *they* queued (a
            // connectedCallback that mutates the DOM) join this same microtask.
            cx.queue_mutation_microtask()?;
            // An `<iframe>` this call connected gets its browsing context
            // before the script resumes, so `contentDocument` and
            // `contentWindow` answer on the next line (ADR-0045). After the
            // reactions: a `connectedCallback` may insert one too.
            if cx.state.dom.borrow().take_frame_connect_signal() {
                cx.state.frame.global.attach_connected_frames();
            }
            // Apply wrapper retention for nodes this call connected/disconnected
            // *synchronously*: a later allocation in the same task could GC an
            // unretained wrapper — losing its expando state — before the event
            // loop's deferred drain runs. Cheap no-op unless the call moved a
            // pinned (JS-wrapped) node across the connectedness boundary.
            crate::drain_pinned_connectivity(&cx);
        }
        // The host-call boundary is where a DOM insertion has finished but the
        // calling script has not resumed: the point at which HTML prepares an
        // inserted script, and runs an inline classic one. A throwing operation
        // connected nothing, so nothing can be pending.
        if result.is_ok() && cx.state.dom.borrow().has_script_updates() {
            crate::script::prepare_inserted_scripts(&cx);
        }
        result
    })
}

/// `[SameObject]` member key for `CSSStyleSheet.cssRules`. Shared so the list's
/// cache and its invalidation cannot drift apart.
pub(crate) const CSS_RULES_MEMBER: &str = "cssom-cssRules";

/// The interface an HTML element with local name `local` is wrapped as.
///
/// One map, two consumers — [`BindCx::node_to_js`] picks the prototype and
/// [`BindCx::this_html_iface`] brand-checks against it — so a new per-tag
/// interface cannot be half-wired.
pub(crate) fn html_interface_for(local: &str) -> &'static str {
    match local {
        "a" => "HTMLAnchorElement",
        "area" => "HTMLAreaElement",
        "img" => "HTMLImageElement",
        "link" => "HTMLLinkElement",
        "form" => "HTMLFormElement",
        "script" => "HTMLScriptElement",
        "html" => "HTMLHtmlElement",
        "head" => "HTMLHeadElement",
        "body" => "HTMLBodyElement",
        "title" => "HTMLTitleElement",
        "meta" => "HTMLMetaElement",
        "base" => "HTMLBaseElement",
        "style" => "HTMLStyleElement",
        "template" => "HTMLTemplateElement",
        "div" => "HTMLDivElement",
        "span" => "HTMLSpanElement",
        "p" => "HTMLParagraphElement",
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "HTMLHeadingElement",
        "pre" => "HTMLPreElement",
        "blockquote" | "q" => "HTMLQuoteElement",
        "br" => "HTMLBRElement",
        "hr" => "HTMLHRElement",
        "ul" => "HTMLUListElement",
        "ol" => "HTMLOListElement",
        "li" => "HTMLLIElement",
        "dl" => "HTMLDListElement",
        "input" => "HTMLInputElement",
        "button" => "HTMLButtonElement",
        "select" => "HTMLSelectElement",
        "optgroup" => "HTMLOptGroupElement",
        "option" => "HTMLOptionElement",
        "textarea" => "HTMLTextAreaElement",
        "label" => "HTMLLabelElement",
        "fieldset" => "HTMLFieldSetElement",
        "legend" => "HTMLLegendElement",
        "table" => "HTMLTableElement",
        "thead" | "tbody" | "tfoot" => "HTMLTableSectionElement",
        "tr" => "HTMLTableRowElement",
        "td" | "th" => "HTMLTableCellElement",
        "col" | "colgroup" => "HTMLTableColElement",
        "caption" => "HTMLTableCaptionElement",
        "iframe" => "HTMLIFrameElement",
        "canvas" => "HTMLCanvasElement",
        "picture" => "HTMLPictureElement",
        "source" => "HTMLSourceElement",
        "video" => "HTMLVideoElement",
        "audio" => "HTMLAudioElement",
        "track" => "HTMLTrackElement",
        "object" => "HTMLObjectElement",
        "embed" => "HTMLEmbedElement",
        "map" => "HTMLMapElement",
        "datalist" => "HTMLDataListElement",
        "output" => "HTMLOutputElement",
        "progress" => "HTMLProgressElement",
        "meter" => "HTMLMeterElement",
        "details" => "HTMLDetailsElement",
        "dialog" => "HTMLDialogElement",
        "menu" => "HTMLMenuElement",
        "time" => "HTMLTimeElement",
        "data" => "HTMLDataElement",
        "ins" | "del" => "HTMLModElement",
        "slot" => "HTMLSlotElement",
        _ => "HTMLElement",
    }
}

fn pack_node(id: NodeId) -> u64 {
    (u64::from(id.index()) << 32) | u64::from(id.generation().get())
}

pub(crate) fn unpack_node(data: u64) -> Option<NodeId> {
    let index = (data >> 32) as u32;
    let generation = std::num::NonZeroU32::new((data & 0xFFFF_FFFF) as u32)?;
    Some(NodeId::from_parts(index, generation))
}

/// The backing record for one embedder-supplied file, with its MIME type
/// normalized. Shared by [`BindCx::new_file`] and [`BindCx::new_file_list`] so
/// the normalization cannot be applied on one path and forgotten on the other.
fn file_data(file: FileInput) -> Rc<BlobData> {
    Rc::new(BlobData::shared_file(
        file.bytes,
        crate::filedata::normalize_type(&file.content_type),
        file.name,
        file.last_modified,
    ))
}

impl BindCx<'_> {
    /// This realm's `window` as a value.
    pub(crate) fn global_value(&self) -> Result<JsValue, JsThrow> {
        Ok(JsValue::Object(self.scope.global()))
    }

    /// This realm's window as an event target.
    pub(crate) fn window_key(&self) -> EventTargetKey {
        EventTargetKey::Window(self.window_frame())
    }

    /// The browsing context of the window that the member this is for is of.
    pub(crate) fn window_frame(&self) -> FrameId {
        if self.window_is_gone() {
            NO_FRAME
        } else {
            self.state.frame.frame()
        }
    }

    /// Whether the member this is for is of a window that is gone (ADR-0054
    /// D5): its `<iframe>` has left the page, or the page has taken the window
    /// apart since, and the state is that of another which stands in for it.
    ///
    /// Reading and making things is all the same then. A member that starts
    /// something, or changes the window it is of, has to ask this first: there
    /// is nothing left for it to run in, or it would do so to the other window.
    pub(crate) fn window_is_gone(&self) -> bool {
        let frame = self.state.frame.frame();
        self.scope.stands_in() || (frame != MAIN_FRAME && self.live_frame(frame).is_none())
    }

    /// What a member throws that has no other answer for a window that is gone.
    pub(crate) fn gone_throw(&self, member: &str) -> JsThrow {
        self.dom_throw(
            DomExceptionKind::InvalidStateError,
            &format!("{member}: the window it belongs to is gone"),
        )
    }

    /// What `f` answers as `member`, a window that shares this one's runtime;
    /// `None` if it can no longer be entered.
    pub(crate) fn in_member<T>(
        &self,
        member: &Rc<WorldState>,
        f: impl FnOnce(&BindCx<'_>) -> T,
    ) -> Option<T> {
        self.in_member_world(member.id, f)
    }

    /// As [`Self::in_member`], for one known by its id only.
    pub(crate) fn in_member_world<T>(
        &self,
        member: WorldId,
        f: impl FnOnce(&BindCx<'_>) -> T,
    ) -> Option<T> {
        if member == self.state.id {
            return Some(f(self));
        }
        let mut f = Some(f);
        let mut answer = None;
        self.state.frame.global.in_world(member, |cx| {
            if let Some(f) = f.take() {
                answer = Some(f(cx));
            }
        });
        answer
    }

    /// The window whose document `node` is in, if that is another one and
    /// shares this one's runtime.
    pub(crate) fn window_with(&self, node: NodeId) -> Option<Rc<WorldState>> {
        if !self.state.group.is_shared() {
            return None;
        }
        let frame = self.frame_for(node).frame();
        (frame != self.state.frame.frame())
            .then(|| self.state.group.window_of(frame))
            .flatten()
    }

    /// The window of `frame` as the script that asks sees it: its own as its
    /// global object, any other as a `WindowProxy`.
    ///
    /// The one asking need not be of this realm. What a window hands to another
    /// that shares its runtime keeps the members it was made with, and
    /// `frame.contentDocument.defaultView` has to be the embedder's
    /// `frame.contentWindow` all the same.
    pub(crate) fn window_to_js(&self, frame: FrameId) -> Result<JsValue, JsThrow> {
        self.in_member(&self.asking(), |cx| cx.own_view_of(frame))
            .unwrap_or_else(|| self.own_view_of(frame))
    }

    /// The window whose script called the member this is for: another one, when
    /// that script got the member from a window it shares the runtime with.
    ///
    /// Script can hide behind another window by having one of its built-ins
    /// make the call (see [`JsScope::caller_state`]), but only behind one that
    /// it could act for anyway, as the two have one origin.
    pub(crate) fn asking(&self) -> Rc<WorldState> {
        self.scope
            .caller_state()
            .and_then(|state| state.downcast::<WorldState>().ok())
            .unwrap_or_else(|| Rc::clone(&self.state))
    }

    /// Brings the names that another window finds elements and frames by up to
    /// date. It is entered only if they are not.
    fn sync_names_of(&self, window: &Rc<WorldState>) -> Result<(), JsThrow> {
        let ids = Some(self.state.dom.borrow().id_version());
        if window.id == self.state.id
            || (window.named_props_version.get() == ids
                && window.frame_props_version.get() == Some(self.frames_version()))
        {
            return Ok(());
        }
        self.in_member(window, crate::sync_named_properties)
            .unwrap_or(Ok(()))
    }

    /// Changes whenever what a window knows of the frames in it may have.
    pub(crate) fn frames_version(&self) -> u64 {
        // Neither ever decreases, so neither can hide a change of the other.
        self.state.dom.borrow().frame_version() + self.state.frame.global.frames_version()
    }

    /// The global object that `frame` has now, if this realm shares its runtime.
    pub(crate) fn global_of(&self, frame: FrameId) -> Option<JsValue> {
        let window = self.state.group.window_of(frame)?;
        // Its names are brought up to date when its script is entered, or calls
        // the engine; a reader from outside does neither.
        self.sync_names_of(&window).ok()?;
        let js = window.js.borrow();
        js.as_ref().map(|js| JsValue::Object(js.global.clone()))
    }

    /// The browsing context whose window, as any realm of this runtime sees it,
    /// `value` is.
    pub(crate) fn frame_of_window(&self, value: &JsValue) -> Option<FrameId> {
        if let Ok(proxy) = self.this_window_proxy(value) {
            return match &*proxy {
                WindowProxyData::Frame(frame) => Some(*frame),
                WindowProxyData::Sibling(_) => None,
            };
        }
        let members = self.state.group.members();
        let window = members.into_iter().find(|member| {
            let js = member.js.borrow();
            js.as_ref().is_some_and(|js| {
                self.scope
                    .strict_equals(value, &JsValue::Object(js.global.clone()))
            })
        })?;
        Some(window.frame.frame())
    }

    /// The window that what the calling script adds to an event target is of:
    /// it runs there, and goes with it.
    pub(crate) fn adding(&self) -> WorldId {
        if self.state.group.is_shared() {
            self.asking().id
        } else {
            self.state.id
        }
    }

    /// To be called before something is made to listen for `event_type` at
    /// `target`: this is how a dispatch from another runtime finds it.
    pub(crate) fn before_listening(&self, target: EventTargetKey, event_type: &str) {
        let group = &self.state.group;
        group.sweep_listeners(&self.state.dom);
        if matches!(target, EventTargetKey::Node(_) | EventTargetKey::Window(_)) {
            self.state.frame.global.note_listening(event_type, group);
        }
    }

    /// The worlds to offer an event about `home`'s document in that is heard under
    /// any of `names`: `home`'s main one, whose content attributes may handle it,
    /// then one of every other runtime where something listens for it, `home`'s own
    /// first (ADR-0033 D6). Each speaks for all that share its runtime.
    pub(crate) fn worlds_hearing<'n>(
        &self,
        home: FrameId,
        names: impl Iterator<Item = &'n str>,
    ) -> Vec<WorldId> {
        let home = self
            .frame_state(home)
            .unwrap_or_else(|| Rc::clone(&self.state.frame));
        let main = home.default_world();
        let mut worlds = vec![main];
        for name in names {
            self.state.frame.global.for_each_listening(name, |group| {
                if !group.has(main)
                    && let Some(speaker) = group.speaker_for(home.frame())
                    && !worlds.contains(&speaker)
                {
                    worlds.push(speaker);
                }
            });
        }
        if worlds.len() > 1 {
            // A frame's worlds are listed in the order they were made.
            let own = home.world_ids();
            let position = |world| own.iter().position(|&w| w == world);
            worlds.sort_by_key(|&world| (position(world).unwrap_or(own.len()), world));
        }
        worlds
    }

    /// The state of one of this page's browsing contexts, or `None` once it has
    /// been discarded.
    pub(crate) fn frame_state(
        &self,
        frame: FrameId,
    ) -> Option<std::rc::Rc<crate::state::FrameShared>> {
        self.state.frame.global.frame_state(frame)
    }

    /// The state of a browsing context that is still part of the page.
    ///
    /// `None` as soon as its `<iframe>`, or one around that, has left its
    /// document. The page discards the context as a task (ADR-0035 D5), and
    /// that delay is not for script to see: HTML discards it with the removal.
    pub(crate) fn live_frame(&self, frame: FrameId) -> Option<Rc<crate::state::FrameShared>> {
        let state = self.frame_state(frame)?;
        let dom = self.state.dom.borrow();
        let mut current = Rc::clone(&state);
        while let Some(parent) = current.parent_frame() {
            let owner = dom.owner_of_content_document(current.document())?;
            if !dom.get(owner)?.is_connected() {
                return None;
            }
            current = self.frame_state(parent)?;
        }
        Some(state)
    }

    /// The contexts nested directly in `frame` that are still part of it, which
    /// is none once it has gone itself.
    pub(crate) fn live_child_frames(&self, frame: FrameId) -> Vec<FrameId> {
        if self.live_frame(frame).is_none() {
            return Vec::new();
        }
        let mut children = self.state.frame.global.child_frames(frame);
        let dom = self.state.dom.borrow();
        children.retain(|&child| {
            self.frame_state(child)
                .and_then(|state| dom.owner_of_content_document(state.document()))
                .and_then(|owner| dom.get(owner))
                .is_some_and(oxidepage_dom::Node::is_connected)
        });
        children
    }

    /// The same, each with the name by which it is found among them, or `""`.
    ///
    /// The first of a name has it, and one of another origin only if that is
    /// what its `<iframe>` calls it: a frame may rename itself to whatever its
    /// embedder is about to look up. HTML hides every one of another origin.
    /// Browsers do not, and `frames["name"].postMessage(…)` counts on it.
    pub(crate) fn named_child_frames(&self, frame: FrameId) -> Vec<(FrameId, String)> {
        let window = self.frame_state(frame);
        let mut seen = std::collections::HashSet::new();
        let children = self.live_child_frames(frame).into_iter();
        children
            .map(|child| {
                let name = self.frame_state(child).and_then(|state| {
                    let name = state.name();
                    let shown = seen.insert(name.clone())
                        && (window.as_ref().is_some_and(|w| w.is_same_origin(&state))
                            || self.name_given_to(child).as_deref() == Some(&*name));
                    shown.then_some(name)
                });
                (child, name.unwrap_or_default())
            })
            .collect()
    }

    /// The `name` of the `<iframe>` embedding `frame`.
    fn name_given_to(&self, frame: FrameId) -> Option<String> {
        let owner = self.frame_owner(frame)?;
        let dom = self.state.dom.borrow();
        let element = dom.get(owner)?.as_element()?;
        let name = element.attr(&oxidepage_dom::node::attr_name("name".into()))?;
        Some(name.to_string())
    }

    /// The `<iframe>` element embedding `frame`, in its parent's document.
    pub(crate) fn frame_owner(&self, frame: FrameId) -> Option<NodeId> {
        let state = self.frame_state(frame)?;
        let dom = self.state.dom.borrow();
        // The owner is the element whose `contentDocument` points here — the
        // pointer the page maintains, so no frame table is needed in `bindings`.
        dom.owner_of_content_document(state.document())
    }

    /// Whether `other` is same-origin with this realm's own document.
    pub(crate) fn same_origin_frame(&self, other: &crate::state::FrameShared) -> bool {
        self.state.frame.is_same_origin(other)
    }

    /// The browsing context `node` belongs to — **this** realm's frame unless
    /// the node lives in another one.
    ///
    /// Reach for this rather than `self.state.frame` wherever a member touches
    /// a node's *engines*: geometry, scrolling and computed style all have to
    /// use the engine of the frame that renders the node, and
    /// `iframe.contentDocument` hands the caller nodes of another frame
    /// (ADR-0035 D1). Falls back to this realm's frame for a node in an inert
    /// document, which has no engines of its own and never had.
    pub(crate) fn frame_for(&self, node: NodeId) -> std::rc::Rc<crate::state::FrameShared> {
        let document = self.state.dom.borrow().containing_document(node);
        document
            .and_then(|doc| self.state.frame.global.frame_of_document(doc))
            .unwrap_or_else(|| std::rc::Rc::clone(&self.state.frame))
    }

    /// Whether this realm may be given `node`: any but one of a document that
    /// another origin's window shows.
    ///
    /// Every node lives in one arena, whatever page or frame it is of, so no
    /// wall stands between them but this. A member that means to answer across
    /// a frame checks the origin itself, and says what the standard says; this
    /// is for the one that did not think it could.
    pub(crate) fn may_have(&self, node: NodeId) -> bool {
        let document = self.state.dom.borrow().containing_document(node);
        document
            .filter(|&document| document != self.state.frame.document())
            .and_then(|document| self.state.frame.global.frame_of_document(document))
            .is_none_or(|frame| self.same_origin_frame(&frame))
    }

    // === JS-side helper access ===

    pub(crate) fn with_js<T>(&self, f: impl FnOnce(&JsRefs) -> T) -> Result<T, JsThrow> {
        let js = self.state.js.borrow();
        let refs = js
            .as_ref()
            .ok_or_else(|| JsThrow::Type("bindings bootstrap not installed".into()))?;
        Ok(f(refs))
    }

    /// The DOM spec's "queue a mutation observer microtask", called from the
    /// host-call trampoline — i.e. at the moment a record was queued.
    ///
    /// This is what orders observer delivery *against* promise reactions
    /// instead of after all of them: `await Promise.resolve()` later in the
    /// same task must see records queued before it. Delivering observers only
    /// once `pump_jobs()` had drained the whole job queue inverted that.
    ///
    /// The trampoline is the one place where the mutating call has returned
    /// (so no `dom` borrow is held) and no further JS has run yet.
    pub(crate) fn queue_mutation_microtask(&self) -> Result<(), JsThrow> {
        if self.state.group.mutation_microtask_queued.get() {
            return Ok(());
        }
        {
            let dom = self.state.dom.borrow();
            let records = dom.observers();
            // The microtask delivers to the observers of this runtime. Those of
            // another one get theirs from the event loop, and a microtask
            // queued for them would find nothing to do and be queued again as
            // it returns, for as long as a script may run.
            if !records.has_pending_records()
                || !self.state.group.any(|world| {
                    let observers = world.observers.borrow();
                    observers
                        .iter()
                        .any(|entry| records.has_records_for(entry.id))
                })
            {
                return Ok(());
            }
        }
        let (enqueue, notify) =
            self.with_js(|js| (js.enqueue_microtask.clone(), js.mutation_notify.clone()))?;
        self.state.group.mutation_microtask_queued.set(true);
        self.call_helper(&enqueue, &[notify])?;
        Ok(())
    }

    /// `document.lastModified` for a `Last-Modified` header, or for now when
    /// there is none that names a date.
    pub(crate) fn format_last_modified(&self, header: Option<String>) -> Result<String, JsThrow> {
        let format = self.with_js(|js| js.format_last_modified.clone())?;
        let header = header.map_or(JsValue::Null, JsValue::String);
        match self.call_helper(&format, &[header])? {
            JsValue::String(text) => Ok(text),
            _ => Ok(String::new()),
        }
    }

    pub(crate) fn call_helper(
        &self,
        helper: &JsValue,
        args: &[JsValue],
    ) -> Result<JsValue, JsThrow> {
        self.scope
            .call(helper, &JsValue::Undefined, args)
            .map_err(JsThrow::from)
    }

    // === Exceptions ===

    /// Reports an unimplemented behavior to the console.
    ///
    /// P6 says an API we do not implement is *absent*; where the API is present
    /// but one of its effects is out of reach (a link's `target`, a
    /// `javascript:` URL), the page still runs — so the gap is announced rather
    /// than left as an unexplained non-event.
    pub(crate) fn warn(&self, message: &str) {
        self.state
            .hooks
            .console_message(crate::console::ConsoleMessage::engine(
                crate::console::ConsoleLevel::Warn,
                message.to_owned(),
                self.state.epoch_now_ms(),
            ));
    }

    /// Builds a real `DOMException` throw from an engine-side error.
    pub fn dom_exception(&self, error: DomException) -> JsThrow {
        self.dom_throw(error.kind, error.message)
    }

    /// Builds a `DOMException` throw by spec name.
    ///
    /// The object itself is made when the member has returned, so this may be
    /// called with the DOM or anything else borrowed.
    pub fn dom_throw(&self, kind: DomExceptionKind, message: &str) -> JsThrow {
        JsThrow::Host {
            name: kind.name(),
            message: message.to_owned(),
            make: make_dom_exception,
        }
    }

    /// Builds a `DOMException` value (not a throw) by spec name — for
    /// `AbortSignal.reason` and similar carried-as-value exceptions.
    pub(crate) fn make_dom_exception_value(
        &self,
        name: &str,
        message: &str,
    ) -> Result<JsValue, JsThrow> {
        let make = self.with_js(|js| js.make_dom_exception.clone())?;
        self.call_helper(
            &make,
            &[
                JsValue::String(name.to_owned()),
                JsValue::String(message.to_owned()),
            ],
        )
    }

    // === Wrapper cache (one wrapper per node per realm; wrapper pins node) ===

    /// Returns the unique JS wrapper for `id`, creating (and pinning) it on
    /// first access.
    ///
    /// The cache is keyed by arena *index*, so both the requested id and any hit
    /// must be checked against the generation. A freed node's index is reused by
    /// the next allocation, and a stale [`NodeId`] — one stored without a pin,
    /// such as a delivered `MutationRecord.target` or an `Event.target` — would
    /// otherwise resolve to the wrapper of whatever unrelated node now occupies
    /// that slot.
    pub fn node_to_js(&self, id: NodeId) -> Result<JsValue, JsThrow> {
        // A generation-checked liveness test, before the index-keyed lookup.
        if self.state.dom.borrow().get(id).is_none() {
            return Err(self.dom_throw(DomExceptionKind::InvalidStateError, "stale node"));
        }

        let (map, cache_get) = self.with_js(|js| (js.wrapper_map.clone(), js.cache_get.clone()))?;
        let key = JsValue::Number(f64::from(id.index()));
        let cached = self.call_helper(&cache_get, &[map.clone(), key.clone()])?;
        // A hit whose payload names a different generation belongs to a node that
        // used to live in this slot; drop it and mint a fresh wrapper.
        if !cached.is_undefined() && self.payload(&cached) == Some((TAG_NODE, pack_node(id))) {
            return Ok(cached);
        }

        if !self.may_have(id) {
            return Err(self.dom_throw(
                DomExceptionKind::SecurityError,
                "the node is of a document of another origin",
            ));
        }
        // A node looks like what it is in the window of its document, and it
        // is that window which sees to it that the wrapper stays.
        if let Some(window) = self.window_with(id)
            && let Some(made) = self.in_member(&window, |cx| cx.node_to_js(id))
        {
            return made;
        }

        // Create a fresh wrapper with the interface prototype for the node's
        // kind, cache it weakly, and pin the node.
        let iface = {
            let dom = self.state.dom.borrow();
            let node = dom
                .get(id)
                .ok_or_else(|| self.dom_throw(DomExceptionKind::InvalidStateError, "stale node"))?;
            match node.data() {
                // `createDocument()` exposes XMLDocument; `new Document()` does
                // not, though both are XML documents. The bit rides on the node.
                NodeData::Document(doc) => {
                    if doc.xml_document_interface {
                        "XMLDocument"
                    } else {
                        "Document"
                    }
                }
                NodeData::DocumentFragment {
                    shadow: Some(_), ..
                } => "ShadowRoot",
                NodeData::DocumentFragment { .. } => "DocumentFragment",
                NodeData::Doctype { .. } => "DocumentType",
                NodeData::Text(_) => "Text",
                NodeData::CdataSection(_) => "CDATASection",
                NodeData::Comment(_) => "Comment",
                NodeData::ProcessingInstruction { .. } => "ProcessingInstruction",
                NodeData::Element(el) => {
                    if el.is_html_element() {
                        html_interface_for(&el.name.local)
                    } else if el.is_svg_element() {
                        // `<a>` is the one SVG element with a member (`href`);
                        // every other SVG-namespace element, `<svg>` included,
                        // lands on the base interface, because the rest of the
                        // SVG DOM is not implemented.
                        match &*el.name.local {
                            "a" => "SVGAElement",
                            _ => "SVGElement",
                        }
                    } else {
                        "Element"
                    }
                }
            }
        };
        let proto = self.interface_proto(iface)?;
        let wrapper = self
            .scope
            .new_host_object(Some(&proto), TAG_NODE, pack_node(id))
            .map_err(JsThrow::from)?;
        let wrapper = JsValue::Object(wrapper);
        let cache_set = self.with_js(|js| js.cache_set.clone())?;
        self.call_helper(&cache_set, &[map, key, wrapper.clone()])?;
        self.state.dom.borrow_mut().pin(id);
        self.hold_with_document(id, &wrapper);
        // A wrapper minted for an already-connected node must be retained
        // strongly at once: the weak cache would otherwise let it — and any
        // author-set expando properties on it — be collected while the node
        // lives on in the tree. Later connect/disconnect transitions are handled
        // by the pinned-connectivity queue (see `drain_pinned_connectivity`).
        if self
            .state
            .dom
            .borrow()
            .get(id)
            .is_some_and(|node| node.is_connected())
        {
            self.state
                .connected_wrappers
                .borrow_mut()
                .insert(id, wrapper.clone());
        } else {
            // **Provisional retention** (ADR-0033 D7). The node is detached
            // *now*, so it gets no strong hold — but between here and this
            // world's next connectivity drain something else may connect it:
            // another world's script, or the parser. Either way the connect
            // transition lands in the shared log rather than running here, and
            // an allocation in the meantime could collect this wrapper and its
            // expandos first. Holding it until the next drain closes that
            // window; the drain then either promotes it into
            // `connected_wrappers` or drops it. Bounded by "detached nodes this
            // world has wrapped since its last drain".
            self.state
                .pending_conn
                .borrow_mut()
                .insert(id, wrapper.clone());
        }
        Ok(wrapper)
    }

    /// Returns the cached wrapper for `id` if one currently exists, without
    /// minting a new one. The generation check mirrors [`Self::node_to_js`]: a
    /// cache hit whose payload names a different generation belongs to a node
    /// that used to live in this slot and is ignored.
    pub(crate) fn peek_node_wrapper(&self, id: NodeId) -> Option<JsValue> {
        let (map, cache_get) = self
            .with_js(|js| (js.wrapper_map.clone(), js.cache_get.clone()))
            .ok()?;
        let key = JsValue::Number(f64::from(id.index()));
        let cached = self.call_helper(&cache_get, &[map, key]).ok()?;
        if !cached.is_undefined() && self.payload(&cached) == Some((TAG_NODE, pack_node(id))) {
            Some(cached)
        } else {
            None
        }
    }

    pub fn opt_node_to_js(&self, id: Option<NodeId>) -> Result<JsValue, JsThrow> {
        match id {
            Some(id) => self.node_to_js(id),
            None => Ok(JsValue::Null),
        }
    }

    /// Removes `key` from `obj` (`JsScope` exposes no property deletion).
    pub(crate) fn delete_property(&self, obj: &JsObject, key: &str) -> Result<(), JsThrow> {
        let delete = self.with_js(|js| js.delete_property.clone())?;
        self.call_helper(
            &delete,
            &[
                JsValue::Object(obj.clone()),
                JsValue::String(key.to_owned()),
            ],
        )?;
        Ok(())
    }

    pub(crate) fn interface_proto(&self, name: &str) -> Result<JsObject, JsThrow> {
        let interfaces = self.state.interfaces.borrow();
        interfaces
            .get(name)
            .map(|entry| entry.proto.clone())
            .ok_or_else(|| JsThrow::Type(format!("interface `{name}` is not registered")))
    }

    // === Host payload unwrapping (brand checks) ===

    fn payload(&self, value: &JsValue) -> Option<(u32, u64)> {
        self.scope.host_payload(value)
    }

    /// The slab key behind a host wrapper, which for `EventTarget`-bearing
    /// host objects is also their [`EventTargetKey::Host`] identity.
    pub(crate) fn slab_key(&self, value: &JsValue) -> Option<u64> {
        match self.payload(value) {
            Some((TAG_SLAB, key)) => Some(key),
            _ => None,
        }
    }

    /// `this` as a live node (any kind).
    pub fn this_node(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        let Some((TAG_NODE, data)) = self.payload(value) else {
            return Err(JsThrow::Type("receiver is not a Node".into()));
        };
        let id = unpack_node(data).ok_or_else(|| JsThrow::Type("corrupt node payload".into()))?;
        if self.state.dom.borrow().get(id).is_none() {
            return Err(
                self.dom_throw(DomExceptionKind::InvalidStateError, "node no longer exists")
            );
        }
        Ok(id)
    }

    fn this_node_of_kinds(
        &self,
        value: &JsValue,
        kinds: &[NodeKind],
        expected: &str,
    ) -> Result<NodeId, JsThrow> {
        let id = self.this_node(value)?;
        let kind = self.state.dom.borrow().node(id).data().kind();
        if kinds.contains(&kind) {
            Ok(id)
        } else {
            Err(JsThrow::Type(format!("receiver is not a {expected}")))
        }
    }

    pub fn this_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_node_of_kinds(value, &[NodeKind::Element], "Element")
    }

    /// `this` as an element whose tag maps to the per-tag interface `iface`.
    fn this_html_iface(&self, value: &JsValue, iface: &str) -> Result<NodeId, JsThrow> {
        let id = self.this_element(value)?;
        let matches = self
            .state
            .dom
            .borrow()
            .node(id)
            .as_element()
            .is_some_and(|el| el.is_html_element() && html_interface_for(&el.name.local) == iface);
        if matches {
            Ok(id)
        } else {
            Err(JsThrow::Type(format!("receiver is not an {iface}")))
        }
    }

    pub fn this_html_script_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLScriptElement")
    }

    pub fn this_html_anchor_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLAnchorElement")
    }

    pub fn this_html_area_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLAreaElement")
    }

    pub fn this_html_image_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLImageElement")
    }

    pub fn this_html_link_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLLinkElement")
    }

    pub fn this_html_form_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLFormElement")
    }

    pub fn this_html_input_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLInputElement")
    }

    pub fn this_html_text_area_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLTextAreaElement")
    }

    pub fn this_html_select_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLSelectElement")
    }

    pub fn this_html_option_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLOptionElement")
    }

    pub fn this_html_opt_group_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLOptGroupElement")
    }

    pub fn this_html_button_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLButtonElement")
    }

    pub fn this_html_label_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLLabelElement")
    }

    pub fn this_html_field_set_element(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_html_iface(value, "HTMLFieldSetElement")
    }

    pub fn this_document(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_node_of_kinds(value, &[NodeKind::Document], "Document")
    }

    pub fn this_document_type(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_node_of_kinds(value, &[NodeKind::Doctype], "DocumentType")
    }

    pub fn this_document_fragment(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_node_of_kinds(value, &[NodeKind::DocumentFragment], "DocumentFragment")
    }

    pub fn this_shadow_root(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        let id = self.this_node_of_kinds(value, &[NodeKind::DocumentFragment], "ShadowRoot")?;
        if self.state.dom.borrow().is_shadow_root(id) {
            Ok(id)
        } else {
            Err(JsThrow::Type("receiver is not a ShadowRoot".into()))
        }
    }

    pub fn this_character_data(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_node_of_kinds(
            value,
            &[
                NodeKind::Text,
                NodeKind::CdataSection,
                NodeKind::Comment,
                NodeKind::ProcessingInstruction,
            ],
            "CharacterData",
        )
    }

    /// `CDATASection : Text`, so `splitText`/`wholeText` accept one.
    pub fn this_text(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_node_of_kinds(value, &[NodeKind::Text, NodeKind::CdataSection], "Text")
    }

    pub fn this_cdata_section(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_node_of_kinds(value, &[NodeKind::CdataSection], "CDATASection")
    }

    pub fn this_comment(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_node_of_kinds(value, &[NodeKind::Comment], "Comment")
    }

    pub fn this_processing_instruction(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.this_node_of_kinds(
            value,
            &[NodeKind::ProcessingInstruction],
            "ProcessingInstruction",
        )
    }

    /// `this` as an event target: a node wrapper or the window (global).
    pub fn this_event_target(&self, value: &JsValue) -> Result<EventTargetKey, JsThrow> {
        // WebIDL's ES binding substitutes the realm's global object for a `null`
        // or `undefined` receiver, which is what an unqualified call passes —
        // `addEventListener("error", …)`, exactly how `testharness.js` installs
        // its own error handler. Without this the call throws mid-file, the
        // harness is left half-initialized, and every later `setup({…})` dies on
        // a null output handler. `this_window` has always applied the same rule.
        if matches!(value, JsValue::Undefined | JsValue::Null) {
            return Ok(self.window_key());
        }
        if let Some((TAG_NODE, _)) = self.payload(value) {
            return Ok(EventTargetKey::Node(self.this_node(value)?));
        }
        if let Some((TAG_SLAB, key)) = self.payload(value)
            && matches!(
                self.state.group.slab.borrow().get(key),
                Some(HostData::MediaQueryList(_))
            )
        {
            return Ok(EventTargetKey::MediaQueryList(key));
        }
        if let Some((TAG_SLAB, key)) = self.payload(value)
            && matches!(
                self.state.group.slab.borrow().get(key),
                Some(HostData::AbortSignal(_))
            )
        {
            return Ok(EventTargetKey::AbortSignal(key));
        }
        // `new EventTarget()`, `XMLHttpRequest`, `xhr.upload` and `FileReader`
        // share one identity scheme: the slab key *is* the event-target key,
        // and their listeners live in the shared registry rather than on the
        // object.
        if let Some((TAG_SLAB, key)) = self.payload(value)
            && matches!(
                self.state.group.slab.borrow().get(key),
                Some(
                    HostData::EventTarget(_)
                        | HostData::VisualViewport(_)
                        | HostData::Xhr(_)
                        | HostData::XhrUpload(_)
                        | HostData::FileReader(_)
                        | HostData::Worker(_)
                )
            )
        {
            return Ok(EventTargetKey::Host(key));
        }
        match self.frame_of_window(value) {
            Some(frame) if frame == self.state.frame.frame() => Ok(self.window_key()),
            // Only one that shares the runtime: it is the one to remember the
            // listeners, so that they end with it.
            Some(frame)
                if self.state.group.window_of(frame).is_some()
                    && self.live_frame(frame).is_some() =>
            {
                Ok(EventTargetKey::Window(frame))
            }
            _ if self.window_is_gone() => Ok(self.window_key()),
            _ => Err(JsThrow::Type("receiver is not an EventTarget".into())),
        }
    }

    /// `this` as the realm's one Window/global object.
    pub(crate) fn this_window(&self, value: &JsValue) -> Result<EventTargetKey, JsThrow> {
        self.this_global(value, "Window")
    }

    /// `this` as the global object of a worker.
    pub(crate) fn this_worker_scope(&self, value: &JsValue) -> Result<EventTargetKey, JsThrow> {
        self.this_global(value, "WorkerGlobalScope")
    }

    fn this_global(&self, value: &JsValue, expected: &str) -> Result<EventTargetKey, JsThrow> {
        // WebIDL's ES binding substitutes the current realm's global object for
        // a `null` or `undefined` receiver, which is what an unqualified call
        // (`matchMedia(...)`) passes. Any other foreign receiver still fails the
        // brand check.
        if matches!(value, JsValue::Undefined | JsValue::Null) {
            return Ok(self.window_key());
        }
        // By its proxy, too: that is what `frame.contentWindow.matchMedia(…)`
        // passes.
        if self.window_is_gone() || self.frame_of_window(value) == Some(self.state.frame.frame()) {
            Ok(self.window_key())
        } else {
            Err(JsThrow::Type(format!("receiver is not a {expected}")))
        }
    }

    fn slab_data<T>(
        &self,
        value: &JsValue,
        expected: &str,
        f: impl FnOnce(&HostData) -> Option<T>,
    ) -> Result<T, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type(format!("receiver is not a {expected}")));
        };
        let slab = self.state.group.slab.borrow();
        slab.get(key)
            .and_then(f)
            .ok_or_else(|| JsThrow::Type(format!("receiver is not a {expected}")))
    }

    pub fn this_event(
        &self,
        value: &JsValue,
    ) -> Result<Rc<std::cell::RefCell<EventData>>, JsThrow> {
        self.slab_data(value, "Event", |data| match data {
            HostData::Event(ev) => Some(Rc::clone(ev)),
            _ => None,
        })
    }

    /// Collection handle (`NodeList`/`HTMLCollection` share storage).
    pub fn this_node_list(&self, value: &JsValue) -> Result<u64, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type("receiver is not a NodeList".into()));
        };
        match self.state.group.slab.borrow().get(key) {
            Some(HostData::Collection(_)) => Ok(key),
            _ => Err(JsThrow::Type("receiver is not a NodeList".into())),
        }
    }

    pub fn this_html_collection(&self, value: &JsValue) -> Result<u64, JsThrow> {
        self.this_node_list(value)
    }

    pub fn this_token_list(&self, value: &JsValue) -> Result<u64, JsThrow> {
        self.this_node_list(value)
    }

    pub(crate) fn this_svg_animated_string(
        &self,
        value: &JsValue,
    ) -> Result<(NodeId, oxidepage_dom::LocalName), JsThrow> {
        self.slab_data(value, "SVGAnimatedString", |data| match data {
            HostData::SvgAnimatedString { element, attr } => Some((*element, attr.clone())),
            _ => None,
        })
    }

    pub(crate) fn this_named_node_map(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.slab_data(value, "NamedNodeMap", |data| match data {
            HostData::NamedNodeMap(owner) => Some(*owner),
            _ => None,
        })
    }

    pub(crate) fn this_attr(&self, value: &JsValue) -> Result<Rc<AttrData>, JsThrow> {
        self.slab_data(value, "Attr", |data| match data {
            HostData::Attr(attr) => Some(Rc::clone(attr)),
            _ => None,
        })
    }

    pub(crate) fn this_navigator(&self, value: &JsValue) -> Result<Rc<NavigatorData>, JsThrow> {
        self.slab_data(value, "Navigator", |data| match data {
            HostData::Navigator(navigator) => Some(Rc::clone(navigator)),
            _ => None,
        })
    }

    pub(crate) fn this_worker_navigator(
        &self,
        value: &JsValue,
    ) -> Result<Rc<NavigatorData>, JsThrow> {
        self.slab_data(value, "WorkerNavigator", |data| match data {
            HostData::WorkerNavigator(navigator) => Some(Rc::clone(navigator)),
            _ => None,
        })
    }

    pub(crate) fn new_worker_navigator(&self) -> Result<JsValue, JsThrow> {
        self.new_slab_object(
            "WorkerNavigator",
            HostData::WorkerNavigator(Rc::clone(&self.state.navigator)),
        )
    }

    /// The `location` of a worker; a brand, like [`Self::this_location`].
    pub(crate) fn this_worker_location(&self, value: &JsValue) -> Result<FrameId, JsThrow> {
        self.slab_data(value, "WorkerLocation", |data| match data {
            HostData::WorkerLocation => Some(self.state.frame.frame()),
            _ => None,
        })
    }

    pub(crate) fn new_worker_location(&self) -> Result<JsValue, JsThrow> {
        self.new_slab_object("WorkerLocation", HostData::WorkerLocation)
    }

    pub(crate) fn this_worker(&self, value: &JsValue) -> Result<Rc<WorkerData>, JsThrow> {
        self.slab_data(value, "Worker", |data| match data {
            HostData::Worker(worker) => Some(Rc::clone(worker)),
            _ => None,
        })
    }

    /// The `Worker` object of a worker the embedder has just accepted, kept
    /// alive until [`crate::worker::forget_worker`].
    pub(crate) fn new_worker(&self, id: WorkerId) -> Result<JsValue, JsThrow> {
        let data = Rc::new(WorkerData {
            id,
            key: std::cell::Cell::new(0),
            object: RefCell::new(None),
        });
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::Worker(Rc::clone(&data)));
        data.key.set(key);
        let proto = self.interface_proto("Worker")?;
        let object = JsValue::Object(
            self.scope
                .new_host_object(Some(&proto), TAG_SLAB, key)
                .map_err(JsThrow::from)?,
        );
        *data.object.borrow_mut() = Some(self.weak_ref(&object)?);
        self.state.workers.borrow_mut().insert(
            id,
            WorkerEntry {
                data,
                object: object.clone(),
            },
        );
        Ok(object)
    }

    pub(crate) fn weak_ref(&self, value: &JsValue) -> Result<JsValue, JsThrow> {
        let new_weak_ref = self.with_js(|js| js.new_weak_ref.clone())?;
        self.call_helper(&new_weak_ref, std::slice::from_ref(value))
    }

    /// What a [`Self::weak_ref`] refers to; `undefined` once it is collected.
    pub(crate) fn deref_weak(&self, weak: &JsValue) -> Result<JsValue, JsThrow> {
        let deref = self.with_js(|js| js.deref_weak_ref.clone())?;
        self.call_helper(&deref, std::slice::from_ref(weak))
    }

    pub(crate) fn this_screen(&self, value: &JsValue) -> Result<Rc<ScreenData>, JsThrow> {
        self.slab_data(value, "Screen", |data| match data {
            HostData::Screen(screen) => Some(Rc::clone(screen)),
            _ => None,
        })
    }

    pub(crate) fn this_visual_viewport(
        &self,
        value: &JsValue,
    ) -> Result<Rc<VisualViewportData>, JsThrow> {
        self.slab_data(value, "VisualViewport", |data| match data {
            HostData::VisualViewport(viewport) => Some(Rc::clone(viewport)),
            _ => None,
        })
    }

    pub(crate) fn this_performance(&self, value: &JsValue) -> Result<u64, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type("receiver is not a Performance".into()));
        };
        match self.state.group.slab.borrow().get(key) {
            Some(HostData::Performance) => Ok(key),
            _ => Err(JsThrow::Type("receiver is not a Performance".into())),
        }
    }

    /// The browsing context that a `location` is of.
    pub(crate) fn this_location(&self, value: &JsValue) -> Result<FrameId, JsThrow> {
        self.slab_data(value, "Location", |data| match data {
            HostData::Location(frame) => Some(*frame),
            _ => None,
        })
    }

    pub(crate) fn new_location(&self) -> Result<JsValue, JsThrow> {
        self.new_slab_object("Location", HostData::Location(self.window_frame()))
    }

    /// Checks that `value` is the `history` of this window (its state lives in
    /// [`crate::state::FrameShared::history`]). One that is kept from a window
    /// that is gone throws, as HTML has every member of it do.
    pub(crate) fn this_history(&self, value: &JsValue) -> Result<FrameId, JsThrow> {
        let frame = self.slab_data(value, "History", |data| match data {
            HostData::History(frame) => Some(*frame),
            _ => None,
        })?;
        if frame == self.state.frame.frame() && !self.window_is_gone() {
            return Ok(frame);
        }
        Err(self.dom_throw(
            DomExceptionKind::SecurityError,
            "History: its document is not the one that its window shows",
        ))
    }

    pub(crate) fn new_history(&self) -> Result<JsValue, JsThrow> {
        self.new_slab_object("History", HostData::History(self.window_frame()))
    }

    pub(crate) fn this_performance_timing(&self, value: &JsValue) -> Result<u64, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type("receiver is not a PerformanceTiming".into()));
        };
        match self.state.group.slab.borrow().get(key) {
            Some(HostData::PerformanceTiming) => Ok(key),
            _ => Err(JsThrow::Type("receiver is not a PerformanceTiming".into())),
        }
    }

    pub(crate) fn new_performance_timing(&self) -> Result<JsValue, JsThrow> {
        self.new_slab_object("PerformanceTiming", HostData::PerformanceTiming)
    }

    /// The `FontFaceSet` itself, which is what its promise resolves with.
    pub(crate) fn this_font_face_set(&self, value: &JsValue) -> Result<JsValue, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type("receiver is not a FontFaceSet".into()));
        };
        match self.state.group.slab.borrow().get(key) {
            Some(HostData::FontFaceSet) => Ok(value.clone()),
            _ => Err(JsThrow::Type("receiver is not a FontFaceSet".into())),
        }
    }

    pub(crate) fn new_font_face_set(&self) -> Result<JsValue, JsThrow> {
        self.new_slab_object("FontFaceSet", HostData::FontFaceSet)
    }

    /// Brand-checks the `customElements` receiver. The registry state lives in
    /// [`WorldState::custom_elements`], so the slab key is returned only as a
    /// brand token (the imp functions ignore it).
    pub(crate) fn this_custom_element_registry(&self, value: &JsValue) -> Result<u64, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type(
                "receiver is not a CustomElementRegistry".into(),
            ));
        };
        match self.state.group.slab.borrow().get(key) {
            Some(HostData::CustomElementRegistry) if self.window_is_gone() => {
                Err(self.gone_throw("CustomElementRegistry"))
            }
            Some(HostData::CustomElementRegistry) => Ok(key),
            _ => Err(JsThrow::Type(
                "receiver is not a CustomElementRegistry".into(),
            )),
        }
    }

    pub(crate) fn this_media_query_list(
        &self,
        value: &JsValue,
    ) -> Result<Rc<MediaQueryListData>, JsThrow> {
        self.slab_data(value, "MediaQueryList", |data| match data {
            HostData::MediaQueryList(list) => Some(Rc::clone(list)),
            _ => None,
        })
    }

    pub(crate) fn this_window_proxy(
        &self,
        value: &JsValue,
    ) -> Result<Rc<WindowProxyData>, JsThrow> {
        self.slab_data(value, "WindowProxy", |data| match data {
            HostData::WindowProxy(proxy) => Some(Rc::clone(proxy)),
            _ => None,
        })
    }

    pub(crate) fn this_storage(&self, value: &JsValue) -> Result<Rc<StorageHandle>, JsThrow> {
        self.slab_data(value, "Storage", |data| match data {
            HostData::Storage(storage) => Some(Rc::clone(storage)),
            _ => None,
        })
    }

    pub(crate) fn this_abort_signal(
        &self,
        value: &JsValue,
    ) -> Result<Rc<AbortSignalData>, JsThrow> {
        self.slab_data(value, "AbortSignal", |data| match data {
            HostData::AbortSignal(data) => Some(Rc::clone(data)),
            _ => None,
        })
    }

    pub(crate) fn this_abort_controller(
        &self,
        value: &JsValue,
    ) -> Result<Rc<AbortSignalData>, JsThrow> {
        self.slab_data(value, "AbortController", |data| match data {
            HostData::AbortController(data) => Some(Rc::clone(data)),
            _ => None,
        })
    }

    pub(crate) fn this_resize_observer(
        &self,
        value: &JsValue,
    ) -> Result<Rc<ResizeObserverData>, JsThrow> {
        self.slab_data(value, "ResizeObserver", |data| match data {
            HostData::ResizeObserver(data) => Some(Rc::clone(data)),
            _ => None,
        })
    }

    pub(crate) fn this_resize_observer_entry(
        &self,
        value: &JsValue,
    ) -> Result<Rc<RoEntryView>, JsThrow> {
        self.slab_data(value, "ResizeObserverEntry", |data| match data {
            HostData::ResizeObserverEntry(view) => Some(Rc::clone(view)),
            _ => None,
        })
    }

    /// Creates a `ResizeObserver`, registering it in the delivery registry and
    /// caching its wrapper on the shared data.
    pub(crate) fn new_resize_observer(&self, callback: JsValue) -> Result<JsValue, JsThrow> {
        let data = Rc::new(ResizeObserverData {
            callback,
            wrapper: RefCell::new(None),
            targets: RefCell::new(Vec::new()),
        });
        let wrapper =
            self.new_slab_object("ResizeObserver", HostData::ResizeObserver(Rc::clone(&data)))?;
        *data.wrapper.borrow_mut() = Some(wrapper.clone());
        self.state.resize_observers.borrow_mut().push(data);
        Ok(wrapper)
    }

    /// Creates a `ResizeObserverEntry` wrapper from precomputed member values.
    pub(crate) fn new_resize_observer_entry(&self, view: RoEntryView) -> Result<JsValue, JsThrow> {
        self.new_slab_object(
            "ResizeObserverEntry",
            HostData::ResizeObserverEntry(Rc::new(view)),
        )
    }

    pub(crate) fn this_intersection_observer(
        &self,
        value: &JsValue,
    ) -> Result<Rc<IntersectionObserverData>, JsThrow> {
        self.slab_data(value, "IntersectionObserver", |data| match data {
            HostData::IntersectionObserver(data) => Some(Rc::clone(data)),
            _ => None,
        })
    }

    pub(crate) fn this_intersection_observer_entry(
        &self,
        value: &JsValue,
    ) -> Result<Rc<IoEntryView>, JsThrow> {
        self.slab_data(value, "IntersectionObserverEntry", |data| match data {
            HostData::IntersectionObserverEntry(view) => Some(Rc::clone(view)),
            _ => None,
        })
    }

    /// Creates an `IntersectionObserver` from already-parsed init, registering
    /// it in the delivery registry and caching its wrapper.
    pub(crate) fn new_intersection_observer(
        &self,
        data: IntersectionObserverData,
    ) -> Result<JsValue, JsThrow> {
        let data = Rc::new(data);
        let wrapper = self.new_slab_object(
            "IntersectionObserver",
            HostData::IntersectionObserver(Rc::clone(&data)),
        )?;
        *data.wrapper.borrow_mut() = Some(wrapper.clone());
        self.state.intersection_observers.borrow_mut().push(data);
        Ok(wrapper)
    }

    /// Creates an `IntersectionObserverEntry` wrapper from precomputed values.
    pub(crate) fn new_intersection_observer_entry(
        &self,
        view: IoEntryView,
    ) -> Result<JsValue, JsThrow> {
        self.new_slab_object(
            "IntersectionObserverEntry",
            HostData::IntersectionObserverEntry(Rc::new(view)),
        )
    }

    pub(crate) fn this_plugin_array(&self, value: &JsValue) -> Result<u64, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type("receiver is not a PluginArray".into()));
        };
        match self.state.group.slab.borrow().get(key) {
            Some(HostData::PluginArray) => Ok(key),
            _ => Err(JsThrow::Type("receiver is not a PluginArray".into())),
        }
    }

    pub(crate) fn this_mime_type_array(&self, value: &JsValue) -> Result<u64, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type("receiver is not a MimeTypeArray".into()));
        };
        match self.state.group.slab.borrow().get(key) {
            Some(HostData::MimeTypeArray) => Ok(key),
            _ => Err(JsThrow::Type("receiver is not a MimeTypeArray".into())),
        }
    }

    pub fn this_observer(
        &self,
        value: &JsValue,
    ) -> Result<oxidepage_dom::MutationObserverId, JsThrow> {
        self.slab_data(value, "MutationObserver", |data| match data {
            HostData::Observer(id) => Some(*id),
            _ => None,
        })
    }

    pub(crate) fn this_mutation_record(&self, value: &JsValue) -> Result<Rc<RecordView>, JsThrow> {
        self.slab_data(value, "MutationRecord", |data| match data {
            HostData::MutationRecord(view) => Some(Rc::clone(view)),
            _ => None,
        })
    }

    // === Phase 3 network interface unwraps ===

    pub(crate) fn this_url(&self, value: &JsValue) -> Result<Rc<UrlData>, JsThrow> {
        self.slab_data(value, "URL", |data| match data {
            HostData::Url(u) => Some(Rc::clone(u)),
            _ => None,
        })
    }

    pub(crate) fn this_url_search_params(
        &self,
        value: &JsValue,
    ) -> Result<Rc<UrlSearchParamsData>, JsThrow> {
        self.slab_data(value, "URLSearchParams", |data| match data {
            HostData::UrlSearchParams(p) => Some(Rc::clone(p)),
            _ => None,
        })
    }

    pub(crate) fn this_form_data(&self, value: &JsValue) -> Result<Rc<FormDataData>, JsThrow> {
        self.slab_data(value, "FormData", |data| match data {
            HostData::FormData(f) => Some(Rc::clone(f)),
            _ => None,
        })
    }

    /// A non-throwing brand check, for the places that must *recognise* a
    /// `FormData` among other body types rather than demand one.
    pub(crate) fn as_form_data(&self, value: &JsValue) -> Option<Rc<FormDataData>> {
        self.this_form_data(value).ok()
    }

    pub(crate) fn this_headers(
        &self,
        value: &JsValue,
    ) -> Result<Rc<RefCell<HeadersData>>, JsThrow> {
        self.slab_data(value, "Headers", |data| match data {
            HostData::Headers(h) => Some(Rc::clone(h)),
            _ => None,
        })
    }

    pub(crate) fn this_request(&self, value: &JsValue) -> Result<Rc<RequestData>, JsThrow> {
        self.slab_data(value, "Request", |data| match data {
            HostData::Request(r) => Some(Rc::clone(r)),
            _ => None,
        })
    }

    pub(crate) fn this_response(&self, value: &JsValue) -> Result<Rc<ResponseData>, JsThrow> {
        self.slab_data(value, "Response", |data| match data {
            HostData::Response(r) => Some(Rc::clone(r)),
            _ => None,
        })
    }

    /// `this` as an `XMLHttpRequest`, **paired with the receiver object**.
    ///
    /// The wrapper is not a convenience: it is the XHR's `event.target`, and it
    /// is the self-root that keeps an in-flight but script-abandoned request
    /// alive. Every terminal transition releases that root, so `open()` has to
    /// put it back — and `open()` can only do that if it is handed the object
    /// the call came in on.
    pub(crate) fn this_xhr(&self, value: &JsValue) -> Result<XhrRef, JsThrow> {
        let data = self.slab_data(value, "XMLHttpRequest", |data| match data {
            HostData::Xhr(x) => Some(Rc::clone(x)),
            _ => None,
        })?;
        Ok(XhrRef {
            data,
            wrapper: value.clone(),
        })
    }

    /// `this` as an `XMLHttpRequestEventTarget`: the XHR itself or its upload
    /// object. Both are plain host event targets, so the members of the shared
    /// base need nothing but the identity.
    pub(crate) fn this_xhr_event_target(&self, value: &JsValue) -> Result<EventTargetKey, JsThrow> {
        if let Some((TAG_SLAB, key)) = self.payload(value)
            && matches!(
                self.state.group.slab.borrow().get(key),
                Some(HostData::Xhr(_) | HostData::XhrUpload(_))
            )
        {
            return Ok(EventTargetKey::Host(key));
        }
        Err(JsThrow::Type(
            "receiver is not an XMLHttpRequestEventTarget".into(),
        ))
    }

    // === File API unwraps / construction (ADR-0032 D10) ===

    /// `this` as a `Blob`. A `File` **is** a `Blob`, so this accepts either —
    /// the same accepts-both shape [`Self::this_xhr_event_target`] uses.
    pub(crate) fn this_blob(&self, value: &JsValue) -> Result<Rc<BlobData>, JsThrow> {
        self.slab_data(value, "Blob", |data| match data {
            HostData::Blob(b) => Some(Rc::clone(b)),
            _ => None,
        })
    }

    /// A non-throwing brand check, for the places that must *recognise* a
    /// `Blob` among other body types rather than demand one.
    pub(crate) fn as_blob(&self, value: &JsValue) -> Option<Rc<BlobData>> {
        self.this_blob(value).ok()
    }

    /// `this` as a `File`: the same record, with the file metadata demanded.
    /// A plain `Blob` receiver is a `TypeError`, which is what stops
    /// `File.prototype.name.call(blob)` from reporting a name it never had.
    pub(crate) fn this_file(&self, value: &JsValue) -> Result<Rc<BlobData>, JsThrow> {
        self.slab_data(value, "File", |data| match data {
            HostData::Blob(b) if b.file.is_some() => Some(Rc::clone(b)),
            _ => None,
        })
    }

    pub(crate) fn this_file_list(&self, value: &JsValue) -> Result<Rc<Vec<Rc<BlobData>>>, JsThrow> {
        self.slab_data(value, "FileList", |data| match data {
            HostData::FileList(l) => Some(Rc::clone(l)),
            _ => None,
        })
    }

    pub(crate) fn this_file_reader(&self, value: &JsValue) -> Result<Rc<FileReaderData>, JsThrow> {
        self.slab_data(value, "FileReader", |data| match data {
            HostData::FileReader(r) => Some(Rc::clone(r)),
            _ => None,
        })
    }

    /// Wraps a `BlobData` as a `Blob` or a `File`, whichever its metadata says
    /// it is — one entry point, so a `File` can never be handed back with the
    /// `Blob` prototype and lose its `name`.
    pub(crate) fn new_blob(&self, data: Rc<BlobData>) -> Result<JsValue, JsThrow> {
        let interface = if data.file.is_some() { "File" } else { "Blob" };
        self.new_slab_object(interface, HostData::Blob(data))
    }

    /// Wraps one embedder-supplied file as a `File`.
    ///
    /// Public, and taking plain data rather than a `BlobData`, because files
    /// enter only from the embedder (ADR-0032 D11): there is no
    /// `DataTransfer`, so nothing in page script can reach this. Going through
    /// here rather than building a `BlobData` by hand is also what applies
    /// [`crate::filedata::normalize_type`] — a `content_type` sniffed from a
    /// path and passed through unnormalized would carry straight into a
    /// `Content-Type` header.
    pub fn new_file(&self, file: FileInput) -> Result<JsValue, JsThrow> {
        self.new_blob(file_data(file))
    }

    /// Wraps a `FormData` file entry for the accessors.
    ///
    /// The entry's `filename` overrides whatever the underlying blob was
    /// called: `append(name, blob, "a.txt")` must hand back a `File` named
    /// `a.txt`, and a bare `Blob` entry comes back as a `File` called `blob` —
    /// both are what the Fetch spec's entry-creation steps produce. The bytes
    /// are shared, not copied.
    pub(crate) fn new_form_data_file(
        &self,
        data: &Rc<BlobData>,
        filename: &str,
    ) -> Result<JsValue, JsThrow> {
        self.new_blob(Rc::new(data.renamed(filename)))
    }

    /// Wraps embedder-supplied files as a `FileList` — the object an
    /// `<input type=file>`'s `files` member hands back. A fresh wrapper each
    /// call; the caller owns any `[SameObject]` caching.
    pub fn new_file_list(&self, files: Vec<FileInput>) -> Result<JsValue, JsThrow> {
        let files: Vec<Rc<BlobData>> = files.into_iter().map(file_data).collect();
        self.new_indexed("FileList", HostData::FileList(Rc::new(files)))
    }

    /// `new FileReader()`. Its slab key is its event-target identity for its
    /// whole life, exactly as an `XMLHttpRequest`'s is.
    pub(crate) fn new_file_reader(&self) -> Result<JsValue, JsThrow> {
        let data = Rc::new(FileReaderData::default());
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::FileReader(Rc::clone(&data)));
        let proto = self.interface_proto("FileReader")?;
        let wrapper = JsValue::Object(
            self.scope
                .new_host_object(Some(&proto), TAG_SLAB, key)
                .map_err(JsThrow::from)?,
        );
        data.slab_key.set(key);
        *data.wrapper.borrow_mut() = Some(wrapper.clone());
        Ok(wrapper)
    }

    /// Reads an `ArrayBuffer` or `ArrayBufferView` argument's bytes, or `None`
    /// when the value is neither.
    ///
    /// The IDL codegen rejects buffer types, so the caller declares an `any`
    /// and asks here.
    pub(crate) fn buffer_source_bytes(&self, value: &JsValue) -> Result<Option<Vec<u8>>, JsThrow> {
        if !matches!(value, JsValue::Object(_)) {
            return Ok(None);
        }
        let helper = self.with_js(|js| js.buffer_source.clone())?;
        let source = self.call_helper(&helper, std::slice::from_ref(value))?;
        Ok(self.scope.buffer_bytes(&source))
    }

    /// Whether `value` is one of this realm's `ReadableStream`s.
    pub(crate) fn is_readable_stream(&self, value: &JsValue) -> Result<bool, JsThrow> {
        if !matches!(value, JsValue::Object(_)) {
            return Ok(false);
        }
        let helper = self.with_js(|js| js.is_readable_stream.clone())?;
        let answer = self.call_helper(&helper, std::slice::from_ref(value))?;
        Ok(matches!(answer, JsValue::Bool(true)))
    }

    /// Normalizes a `sequence<BlobPart>` argument into a real JS array,
    /// throwing a `TypeError` for a non-iterable (an omitted `parts` is an
    /// empty list).
    pub(crate) fn blob_parts(&self, value: &JsValue) -> Result<Vec<JsValue>, JsThrow> {
        let helper = self.with_js(|js| js.blob_parts.clone())?;
        let array = self.call_helper(&helper, std::slice::from_ref(value))?;
        let JsValue::Object(array) = &array else {
            return Ok(Vec::new());
        };
        let len = self.scope.array_length(array).map_err(JsThrow::from)?;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(self.scope.array_get(array, i).map_err(JsThrow::from)?);
        }
        Ok(out)
    }

    /// Creates the `[SameObject]` `XMLHttpRequestUpload` for an XHR.
    ///
    /// The slab entry holds a **`Weak`** back-reference: the owning `XhrData`
    /// holds the upload *wrapper* strongly (that is what `[SameObject]` means),
    /// so a strong pointer here would close a cycle — the wrapper would keep
    /// the JS object alive, the live JS object would keep its slab entry, and
    /// the slab entry would keep the `XhrData` that holds the wrapper. With a
    /// `Weak`, dropping the `XhrData` drops the wrapper and the upload object
    /// becomes collectable.
    pub(crate) fn new_xhr_upload(
        &self,
        owner: std::rc::Weak<RefCell<XhrData>>,
    ) -> Result<JsValue, JsThrow> {
        self.new_slab_object("XMLHttpRequestUpload", HostData::XhrUpload(owner))
    }

    // === Phase 4 CSSOM unwraps / construction ===

    pub(crate) fn this_style_decl(&self, value: &JsValue) -> Result<Rc<StyleDeclData>, JsThrow> {
        self.slab_data(value, "CSSStyleDeclaration", |data| match data {
            HostData::StyleDecl(d) => Some(Rc::clone(d)),
            _ => None,
        })
    }

    /// Creates a `CSSStyleDeclaration` host object wrapped in the style proxy
    /// (camelCase/dashed/indexed property access).
    pub(crate) fn new_style_decl(&self, data: StyleDeclData) -> Result<JsValue, JsThrow> {
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::StyleDecl(Rc::new(data)));
        let proto = self.interface_proto("CSSStyleDeclaration")?;
        let target = self
            .scope
            .new_host_object(Some(&proto), TAG_SLAB, key)
            .map_err(JsThrow::from)?;
        let proxy_fn = self.with_js(|js| js.style_proxy.clone())?;
        self.call_helper(&proxy_fn, &[JsValue::Object(target)])
    }

    /// Creates the `DOMStringMap` for `element.dataset`: a Proxy over a bare
    /// object with the `DOMStringMap` prototype, closing over the element's
    /// wrapper. All `data-*` reads and writes flow through the element's own
    /// attribute methods (see the `datasetProxy` bootstrap helper), so there is
    /// no host object to unwrap.
    pub(crate) fn new_dataset(&self, node: NodeId) -> Result<JsValue, JsThrow> {
        let element = self.node_to_js(node)?;
        let proto = self.interface_proto("DOMStringMap")?;
        let proxy_fn = self.with_js(|js| js.dataset_proxy.clone())?;
        self.call_helper(&proxy_fn, &[element, JsValue::Object(proto)])
    }

    pub(crate) fn this_style_sheet(&self, value: &JsValue) -> Result<Rc<SheetData>, JsThrow> {
        self.slab_data(value, "CSSStyleSheet", |data| match data {
            HostData::StyleSheet(s) => Some(Rc::clone(s)),
            _ => None,
        })
    }

    pub(crate) fn this_style_sheet_list(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.slab_data(value, "StyleSheetList", |data| match data {
            HostData::StyleSheetList(node) => Some(*node),
            _ => None,
        })
    }

    /// A `DOMImplementation` carries the document it was minted for, so a saved
    /// `implementation` keeps creating documents against its own document.
    pub(crate) fn this_dom_implementation(&self, value: &JsValue) -> Result<NodeId, JsThrow> {
        self.slab_data(value, "DOMImplementation", |data| match data {
            HostData::DomImplementation(node) => Some(*node),
            _ => None,
        })
    }

    pub(crate) fn new_dom_implementation(&self, document: NodeId) -> Result<JsValue, JsThrow> {
        self.new_slab_object("DOMImplementation", HostData::DomImplementation(document))
    }

    /// A `DOMParser` brand. Stateless, so it yields its slab key, matching
    /// `this_performance`/`this_plugin_array`.
    pub(crate) fn this_dom_parser(&self, value: &JsValue) -> Result<u64, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type("receiver is not a DOMParser".into()));
        };
        match self.state.group.slab.borrow().get(key) {
            Some(HostData::DomParser) => Ok(key),
            _ => Err(JsThrow::Type("receiver is not a DOMParser".into())),
        }
    }

    /// An `XMLSerializer` brand. Stateless, exactly like `this_dom_parser`.
    pub(crate) fn this_xml_serializer(&self, value: &JsValue) -> Result<u64, JsThrow> {
        let Some((TAG_SLAB, key)) = self.payload(value) else {
            return Err(JsThrow::Type("receiver is not an XMLSerializer".into()));
        };
        match self.state.group.slab.borrow().get(key) {
            Some(HostData::XmlSerializer) => Ok(key),
            _ => Err(JsThrow::Type("receiver is not an XMLSerializer".into())),
        }
    }

    pub(crate) fn this_css_rule(&self, value: &JsValue) -> Result<Rc<RuleData>, JsThrow> {
        self.slab_data(value, "CSSRule", |data| match data {
            HostData::CssRule(r) => Some(Rc::clone(r)),
            _ => None,
        })
    }

    pub(crate) fn this_css_rule_list(&self, value: &JsValue) -> Result<Rc<RuleListData>, JsThrow> {
        self.slab_data(value, "CSSRuleList", |data| match data {
            HostData::CssRuleList(l) => Some(Rc::clone(l)),
            _ => None,
        })
    }

    /// The current author stylesheet owned by `owner` (a `<style>`/`<link>`
    /// node), if the sheet is still attached. Resolved live so a re-parsed
    /// `<style>` (a new underlying `Arc`) is followed, not a stale snapshot.
    pub(crate) fn sheet_for(
        &self,
        owner: NodeId,
    ) -> Option<style::stylesheets::DocumentStyleSheet> {
        let frame = self.frame_for(owner);
        frame.style.borrow().sheet_for_node(owner).cloned()
    }

    /// The browsing context whose cascade `sheet` takes part in, or may. It is
    /// that one's engine which has to hear of a change, whoever makes it.
    pub(crate) fn frame_of_sheet(
        &self,
        sheet: &crate::cssdata::SheetRef,
    ) -> Rc<crate::state::FrameShared> {
        match sheet {
            crate::cssdata::SheetRef::Node(owner) => self.frame_for(*owner),
            crate::cssdata::SheetRef::Constructed(handle) => handle
                .document
                .and_then(|document| self.state.frame.global.frame_of_document(document))
                .unwrap_or_else(|| Rc::clone(&self.state.frame)),
        }
    }

    /// A clone of the document's shared style lock (for CSSOM reads/writes of
    /// locked stylesheet/rule data).
    pub(crate) fn style_lock(&self) -> style::shared_lock::SharedRwLock {
        self.state.style.borrow().lock().clone()
    }

    /// The URL of this window's document as stylo URL data (for parsing CSSOM
    /// values/selectors).
    pub(crate) fn doc_url(&self) -> style::stylesheets::UrlExtraData {
        let dom = self.state.dom.borrow();
        dom.url_extra_data_of(self.state.frame.document()).clone()
    }

    /// Creates a `CSSStyleSheet` host object (identity is managed by the caller
    /// via `same_object`).
    pub(crate) fn new_style_sheet(&self, data: SheetData) -> Result<JsValue, JsThrow> {
        self.new_slab_object("CSSStyleSheet", HostData::StyleSheet(Rc::new(data)))
    }

    /// The live stylesheet a rule or rule list belongs to, if it still has one.
    pub(crate) fn sheet_of(
        &self,
        sheet: &crate::cssdata::SheetRef,
    ) -> Option<style::stylesheets::DocumentStyleSheet> {
        match sheet {
            crate::cssdata::SheetRef::Node(owner) => self.sheet_for(*owner),
            crate::cssdata::SheetRef::Constructed(handle) => Some(handle.sheet.clone()),
        }
    }

    /// The wrapper of a `<style>`/`<link>` node's sheet: `[SameObject]` per
    /// owner node, so `document.styleSheets[i]`, `el.sheet` and a rule's
    /// `parentStyleSheet` are one object.
    pub(crate) fn node_sheet_wrapper(&self, owner: NodeId) -> Result<JsValue, JsThrow> {
        self.same_object(owner, "cssom-sheet", move |cx| {
            cx.new_style_sheet(SheetData::Node { owner })
        })
    }

    /// A wrapper for a constructed sheet, remembered weakly in `handle` so
    /// the sheet's rules answer `parentStyleSheet` with this same object.
    pub(crate) fn new_constructed_sheet(
        &self,
        handle: Rc<crate::cssdata::ConstructedSheet>,
    ) -> Result<JsValue, JsThrow> {
        let wrapper = self.new_style_sheet(SheetData::Constructed {
            handle: Rc::clone(&handle),
            rules: RefCell::new(None),
        })?;
        *handle.wrapper.borrow_mut() = self.weak_ref(&wrapper)?;
        Ok(wrapper)
    }

    /// The wrapper of the sheet a rule belongs to.
    pub(crate) fn sheet_wrapper(
        &self,
        sheet: &crate::cssdata::SheetRef,
    ) -> Result<JsValue, JsThrow> {
        match sheet {
            crate::cssdata::SheetRef::Node(owner) => self.node_sheet_wrapper(*owner),
            crate::cssdata::SheetRef::Constructed(handle) => {
                let weak = handle.wrapper.borrow().clone();
                if !weak.is_undefined() {
                    let live = self.deref_weak(&weak)?;
                    if !live.is_undefined() {
                        return Ok(live);
                    }
                }
                self.new_constructed_sheet(Rc::clone(handle))
            }
        }
    }

    /// Creates a `StyleSheetList` host object wrapped in the indexing proxy.
    pub(crate) fn new_style_sheet_list(&self, document: NodeId) -> Result<JsValue, JsThrow> {
        self.new_indexed("StyleSheetList", HostData::StyleSheetList(document))
    }

    /// Creates a `CSSRule` host object: `CSSStyleRule` and `CSSPageRule` get
    /// their own prototypes, everything else the base `CSSRule` (v1).
    pub(crate) fn new_css_rule(&self, data: RuleData) -> Result<JsValue, JsThrow> {
        let interface = match data.rule {
            style::stylesheets::CssRule::Style(_) => "CSSStyleRule",
            style::stylesheets::CssRule::Page(_) => "CSSPageRule",
            _ => "CSSRule",
        };
        self.new_slab_object(interface, HostData::CssRule(Rc::new(data)))
    }

    /// Creates a `CSSRuleList` host object wrapped in the indexing proxy.
    pub(crate) fn new_css_rule_list(&self, data: RuleListData) -> Result<JsValue, JsThrow> {
        self.new_indexed("CSSRuleList", HostData::CssRuleList(Rc::new(data)))
    }

    /// Creates a slab-backed host object wrapped in the (unnamed) collection
    /// indexing proxy — for the CSSOM `*List` interfaces.
    pub(crate) fn new_indexed(&self, interface: &str, data: HostData) -> Result<JsValue, JsThrow> {
        self.new_indexed_with_names(interface, data, false)
    }

    fn new_indexed_with_names(
        &self,
        interface: &str,
        data: HostData,
        named: bool,
    ) -> Result<JsValue, JsThrow> {
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, data);
        let proto = self.interface_proto(interface)?;
        let target = self
            .scope
            .new_host_object(Some(&proto), TAG_SLAB, key)
            .map_err(JsThrow::from)?;
        let proxy_fn = self.with_js(|js| js.collection_proxy.clone())?;
        self.call_helper(&proxy_fn, &[JsValue::Object(target), JsValue::Bool(named)])
    }

    pub(crate) fn new_named_node_map(&self, owner: NodeId) -> Result<JsValue, JsThrow> {
        self.new_indexed_with_names("NamedNodeMap", HostData::NamedNodeMap(owner), true)
    }

    pub(crate) fn new_attr(
        &self,
        owner: NodeId,
        name: oxidepage_dom::QualName,
    ) -> Result<JsValue, JsThrow> {
        self.new_slab_object("Attr", HostData::Attr(Rc::new(AttrData { owner, name })))
    }

    pub(crate) fn new_navigator(&self) -> Result<JsValue, JsThrow> {
        self.new_slab_object(
            "Navigator",
            HostData::Navigator(Rc::clone(&self.state.navigator)),
        )
    }

    pub(crate) fn new_screen(&self) -> Result<JsValue, JsThrow> {
        self.new_slab_object("Screen", HostData::Screen(Rc::clone(&self.state.screen)))
    }

    /// The window's `visualViewport`, made when script first asks for it.
    pub(crate) fn visual_viewport(&self) -> Result<JsValue, JsThrow> {
        if let Some(made) = self.state.visual_viewport_js.borrow().clone() {
            return Ok(made);
        }
        let data = Rc::new(VisualViewportData {
            frame: self.state.frame.frame(),
            wrapper: RefCell::new(None),
        });
        let wrapper =
            self.new_slab_object("VisualViewport", HostData::VisualViewport(Rc::clone(&data)))?;
        *data.wrapper.borrow_mut() = Some(wrapper.clone());
        *self.state.visual_viewport_js.borrow_mut() = Some(wrapper.clone());
        Ok(wrapper)
    }

    pub(crate) fn new_performance(&self) -> Result<JsValue, JsThrow> {
        self.new_slab_object("Performance", HostData::Performance)
    }

    /// Wraps one storage area as a `Storage` instance.
    pub(crate) fn new_storage(&self, handle: Rc<StorageHandle>) -> Result<JsValue, JsThrow> {
        self.new_slab_object("Storage", HostData::Storage(handle))
    }

    /// Wraps the sibling browsing context the embedder just opened.
    pub(crate) fn new_window_proxy(
        &self,
        window: crate::window_open::OpenedWindow,
    ) -> Result<JsValue, JsThrow> {
        self.wrap_window(WindowProxyData::Sibling(window))
    }

    fn wrap_window(&self, data: WindowProxyData) -> Result<JsValue, JsThrow> {
        let target = self.new_slab_object("WindowProxy", HostData::WindowProxy(Rc::new(data)))?;
        let wrap = self.with_js(|js| js.window_proxy.clone())?;
        self.call_helper(&wrap, &[target])
    }

    /// Wraps one of this page's browsing contexts.
    ///
    /// Minted in the **accessing** realm, so what comes back is this realm's
    /// object over another frame's context — never the child's global, which
    /// could not cross a runtime boundary at all (ADR-0035 D4).
    ///
    /// **One object per (realm, context)**, cached: HTML gives a `WindowProxy`
    /// an identity, and every idiom that matters rests on it —
    /// `event.source === iframe.contentWindow` is *the* `postMessage` check,
    /// and `window.frames[i] === window[i]` has to hold for an index to be
    /// worth anything. Minting a fresh slab object per access made each of
    /// those false. For the realm's own context the one object is its global.
    pub(crate) fn own_view_of(&self, frame: FrameId) -> Result<JsValue, JsThrow> {
        if frame == self.state.frame.frame() {
            return self.global_value();
        }
        if let Some(cached) = self.state.frame_proxies.borrow().get(&frame) {
            return Ok(JsValue::Object(cached.clone()));
        }
        let value = self.wrap_window(WindowProxyData::Frame(frame))?;
        if let JsValue::Object(object) = &value {
            self.state
                .frame_proxies
                .borrow_mut()
                .insert(frame, object.clone());
        }
        Ok(value)
    }

    /// Drops the cached proxies of contexts that are gone.
    ///
    /// A `FrameId` is generation-checked, so a dead entry can never be handed
    /// out for a *different* context — it is only the object and its slab
    /// entry that would linger, and a page that creates and destroys frames in
    /// a loop would accumulate them for the life of the realm.
    pub(crate) fn prune_frame_proxies(&self) {
        self.state
            .frame_proxies
            .borrow_mut()
            .retain(|&frame, _| self.frame_state(frame).is_some());
    }

    pub(crate) fn new_media_query_list(
        &self,
        media: String,
        matches: bool,
    ) -> Result<JsValue, JsThrow> {
        let data = Rc::new(MediaQueryListData {
            media,
            matches: std::cell::Cell::new(matches),
            key: std::cell::Cell::new(None),
            wrapper: RefCell::new(None),
        });
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::MediaQueryList(Rc::clone(&data)));
        data.key.set(Some(key));
        let proto = self.interface_proto("MediaQueryList")?;
        let wrapper = JsValue::Object(
            self.scope
                .new_host_object(Some(&proto), TAG_SLAB, key)
                .map_err(JsThrow::from)?,
        );
        *data.wrapper.borrow_mut() = Some(wrapper.clone());
        self.state.media_queries.borrow_mut().push(data);
        Ok(wrapper)
    }

    /// Creates a fresh `AbortController` and its `AbortSignal`, sharing one
    /// [`AbortSignalData`]. Returns the controller wrapper; the signal wrapper
    /// is cached in the shared data (returned by `controller.signal`).
    /// The slab key behind an `AbortSignal` value, for a WebIDL argument typed
    /// `AbortSignal` (non-nullable): anything else — including `null` — is a
    /// conversion failure, i.e. a `TypeError`.
    pub(crate) fn abort_signal_key(&self, value: &JsValue) -> Result<u64, JsThrow> {
        if let Some((TAG_SLAB, key)) = self.payload(value)
            && matches!(
                self.state.group.slab.borrow().get(key),
                Some(HostData::AbortSignal(_))
            )
        {
            return Ok(key);
        }
        Err(JsThrow::Type("value is not an AbortSignal".into()))
    }

    /// Whether the `AbortSignal` behind `key` has already been aborted.
    pub(crate) fn abort_signal_aborted(&self, key: u64) -> bool {
        matches!(
            self.state.group.slab.borrow().get(key),
            Some(HostData::AbortSignal(data)) if data.aborted.get()
        )
    }

    /// `new EventTarget()`: a slab-backed target that is in no tree. It holds its
    /// own wrapper so `event.target` returns the object the script constructed.
    pub(crate) fn new_event_target(&self) -> Result<JsValue, JsThrow> {
        let data = Rc::new(crate::state::EventTargetData {
            wrapper: RefCell::new(None),
        });
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::EventTarget(Rc::clone(&data)));
        let proto = self.interface_proto("EventTarget")?;
        let wrapper = JsValue::Object(
            self.scope
                .new_host_object(Some(&proto), TAG_SLAB, key)
                .map_err(JsThrow::from)?,
        );
        *data.wrapper.borrow_mut() = Some(wrapper.clone());
        Ok(wrapper)
    }

    pub(crate) fn new_abort_controller(&self) -> Result<JsValue, JsThrow> {
        let data = Rc::new(AbortSignalData {
            aborted: std::cell::Cell::new(false),
            reason: RefCell::new(JsValue::Undefined),
            key: std::cell::Cell::new(None),
            wrapper: RefCell::new(None),
            pending_fetches: RefCell::new(Vec::new()),
        });
        let signal_key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::AbortSignal(Rc::clone(&data)));
        data.key.set(Some(signal_key));
        let signal_proto = self.interface_proto("AbortSignal")?;
        let signal_wrapper = JsValue::Object(
            self.scope
                .new_host_object(Some(&signal_proto), TAG_SLAB, signal_key)
                .map_err(JsThrow::from)?,
        );
        *data.wrapper.borrow_mut() = Some(signal_wrapper);
        let controller_key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::AbortController(Rc::clone(&data)));
        let controller_proto = self.interface_proto("AbortController")?;
        Ok(JsValue::Object(
            self.scope
                .new_host_object(Some(&controller_proto), TAG_SLAB, controller_key)
                .map_err(JsThrow::from)?,
        ))
    }

    pub(crate) fn new_plugin_array(&self) -> Result<JsValue, JsThrow> {
        self.new_indexed("PluginArray", HostData::PluginArray)
    }

    pub(crate) fn new_mime_type_array(&self) -> Result<JsValue, JsThrow> {
        self.new_indexed("MimeTypeArray", HostData::MimeTypeArray)
    }

    pub(crate) fn freeze(&self, value: &JsValue) -> Result<JsValue, JsThrow> {
        let freeze = self.with_js(|js| js.freeze.clone())?;
        self.call_helper(&freeze, std::slice::from_ref(value))
    }

    // === Phase 5 geometry unwraps / construction ===

    pub(crate) fn this_dom_rect(&self, value: &JsValue) -> Result<Rc<RefCell<RectData>>, JsThrow> {
        self.slab_data(value, "DOMRect", |data| match data {
            HostData::DomRect(r) => Some(Rc::clone(r)),
            _ => None,
        })
    }

    pub(crate) fn this_dom_rect_list(
        &self,
        value: &JsValue,
    ) -> Result<Rc<Vec<Rc<RefCell<RectData>>>>, JsThrow> {
        self.slab_data(value, "DOMRectList", |data| match data {
            HostData::DomRectList(l) => Some(Rc::clone(l)),
            _ => None,
        })
    }

    /// Creates a `DOMRect`/`DOMRectReadOnly` host object with the given
    /// interface prototype (a fresh wrapper; no identity caching).
    pub(crate) fn new_dom_rect(&self, interface: &str, data: RectData) -> Result<JsValue, JsThrow> {
        self.new_slab_object(interface, HostData::DomRect(Rc::new(RefCell::new(data))))
    }

    /// Creates a `DOMRectList` host object wrapped in the indexing proxy
    /// (backs `Element.getClientRects`).
    pub(crate) fn new_dom_rect_list(
        &self,
        rects: Vec<Rc<RefCell<RectData>>>,
    ) -> Result<JsValue, JsThrow> {
        self.new_indexed("DOMRectList", HostData::DomRectList(Rc::new(rects)))
    }

    // === Phase 3 network object construction ===

    /// Creates a slab-backed host object for one of the network interfaces.
    pub(crate) fn new_net_object(
        &self,
        interface: &str,
        data: HostData,
    ) -> Result<JsValue, JsThrow> {
        self.new_slab_object(interface, data)
    }

    /// The realm's global object.
    pub(crate) fn with_global(&self) -> Result<JsObject, JsThrow> {
        self.with_js(|js| js.global.clone())
    }

    /// Installs URLSearchParams pair iteration on `proto`, backed by the
    /// native `snapshot` function.
    pub(crate) fn install_params_iterable(
        &self,
        proto: &JsObject,
        snapshot: JsValue,
    ) -> Result<(), JsThrow> {
        let install = self.with_js(|js| js.install_params_iterable.clone())?;
        self.call_helper(&install, &[JsValue::Object(proto.clone()), snapshot])?;
        Ok(())
    }

    /// Builds a deferred promise: returns `(promise, resolve, reject)`.
    pub(crate) fn make_promise(&self) -> Result<(JsValue, JsValue, JsValue), JsThrow> {
        let make = self.with_js(|js| js.make_promise.clone())?;
        let obj = self.call_helper(&make, &[])?;
        let JsValue::Object(obj) = &obj else {
            return Err(JsThrow::Type("makePromise did not return an object".into()));
        };
        let promise = self.scope.get(obj, "promise").map_err(JsThrow::from)?;
        let resolve = self.scope.get(obj, "resolve").map_err(JsThrow::from)?;
        let reject = self.scope.get(obj, "reject").map_err(JsThrow::from)?;
        Ok((promise, resolve, reject))
    }

    /// `Promise.resolve(value)`.
    pub(crate) fn resolved_promise(&self, value: JsValue) -> Result<JsValue, JsThrow> {
        let make = self.with_js(|js| js.resolved_promise.clone())?;
        self.call_helper(&make, &[value])
    }

    /// A promise already rejected with `value`.
    pub(crate) fn rejected_promise(&self, value: JsValue) -> Result<JsValue, JsThrow> {
        let (promise, _resolve, reject) = self.make_promise()?;
        self.scope
            .call(&reject, &JsValue::Undefined, std::slice::from_ref(&value))
            .map_err(JsThrow::from)?;
        Ok(promise)
    }

    /// Copies `bytes` straight into a new `ArrayBuffer`.
    ///
    /// Straight, because the route it replaced went through one boxed
    /// `JsValue::Number` per byte plus a JS array of that length before
    /// `new Uint8Array(array).buffer` copied it again — for a 10 MB
    /// `responseType = "arraybuffer"` download, tens of megabytes of transient
    /// allocation and a visible pause, over data already contiguous in Rust.
    pub(crate) fn bytes_to_array_buffer(&self, bytes: &[u8]) -> Result<JsValue, JsThrow> {
        self.scope
            .new_array_buffer(bytes)
            .map(JsValue::Object)
            .map_err(JsThrow::from)
    }

    /// What a promise is rejected with when `thrown` was the outcome. An
    /// interrupt is no exception, and goes on ending the script.
    pub(crate) fn thrown_value(&self, thrown: JsThrow) -> Result<JsValue, JsThrow> {
        match thrown.made(self.scope) {
            JsThrow::Value(value) => Ok(value),
            JsThrow::Type(message) | JsThrow::Range(message) | JsThrow::Host { message, .. } => {
                Ok(self.type_error_value(&message))
            }
            JsThrow::Interrupt => Err(JsThrow::Interrupt),
        }
    }

    /// Builds a `TypeError` value (for rejecting a `fetch()` promise).
    pub(crate) fn type_error_value(&self, message: &str) -> JsValue {
        let safe: String = message
            .chars()
            .map(|c| match c {
                '"' => "\\\"".to_owned(),
                '\\' => "\\\\".to_owned(),
                '\n' | '\r' | '\t' => " ".to_owned(),
                c => c.to_string(),
            })
            .collect();
        self.scope
            .eval(
                &format!("new TypeError(\"{safe}\")"),
                "oxidepage:fetch-error",
            )
            .unwrap_or_else(|_| JsValue::String(message.to_owned()))
    }

    /// Normalizes a headers/params init value into `(name, value)` string
    /// pairs (record, array of pairs, or iterable).
    pub(crate) fn entries_of(&self, init: &JsValue) -> Result<Vec<(String, String)>, JsThrow> {
        let helper = self.with_js(|js| js.record_pairs.clone())?;
        let array = self.call_helper(&helper, std::slice::from_ref(init))?;
        let JsValue::Object(array) = &array else {
            return Ok(Vec::new());
        };
        let len = self.scope.array_length(array).map_err(JsThrow::from)?;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            let pair = self.scope.array_get(array, i).map_err(JsThrow::from)?;
            if let JsValue::Object(pair) = &pair {
                let name = self.scope.array_get(pair, 0).map_err(JsThrow::from)?;
                let value = self.scope.array_get(pair, 1).map_err(JsThrow::from)?;
                out.push((
                    self.scope.coerce_string(&name).map_err(JsThrow::from)?,
                    self.scope.coerce_string(&value).map_err(JsThrow::from)?,
                ));
            }
        }
        Ok(out)
    }

    // === WebIDL argument conversion ===

    /// WebIDL's argument-count check: a call that passes fewer than
    /// `required` arguments throws a `TypeError` naming the member.
    pub fn require_args(
        &self,
        call: &HostCall,
        required: usize,
        member: &str,
    ) -> Result<(), JsThrow> {
        let present = call.args.len();
        if present >= required {
            return Ok(());
        }
        let noun = if required == 1 {
            "argument"
        } else {
            "arguments"
        };
        Err(JsThrow::Type(format!(
            "{member}: {required} {noun} required, but only {present} present"
        )))
    }

    pub fn arg_dom_string(&self, call: &HostCall, i: usize) -> Result<String, JsThrow> {
        self.scope
            .coerce_string(&call.arg(i))
            .map_err(JsThrow::from)
    }

    /// `[LegacyNullToEmptyString] DOMString`: only `null` becomes `""`.
    pub fn arg_null_to_empty_string(&self, call: &HostCall, i: usize) -> Result<String, JsThrow> {
        match call.arg(i) {
            JsValue::Null => Ok(String::new()),
            value => self.scope.coerce_string(&value).map_err(JsThrow::from),
        }
    }

    pub fn arg_nullable_dom_string(
        &self,
        call: &HostCall,
        i: usize,
    ) -> Result<Option<String>, JsThrow> {
        let value = call.arg(i);
        if value.is_nullish() {
            return Ok(None);
        }
        self.scope
            .coerce_string(&value)
            .map(Some)
            .map_err(JsThrow::from)
    }

    pub fn arg_dom_string_or(
        &self,
        call: &HostCall,
        i: usize,
        default: &str,
    ) -> Result<String, JsThrow> {
        match call.arg(i) {
            JsValue::Undefined => Ok(default.to_owned()),
            value => self.scope.coerce_string(&value).map_err(JsThrow::from),
        }
    }

    pub fn arg_opt_dom_string(&self, call: &HostCall, i: usize) -> Result<Option<String>, JsThrow> {
        match call.arg(i) {
            JsValue::Undefined => Ok(None),
            value => self
                .scope
                .coerce_string(&value)
                .map(Some)
                .map_err(JsThrow::from),
        }
    }

    pub fn arg_bool(&self, call: &HostCall, i: usize) -> bool {
        call.arg(i).truthy()
    }

    pub fn arg_bool_or(&self, call: &HostCall, i: usize, default: bool) -> bool {
        match call.arg(i) {
            JsValue::Undefined => default,
            value => value.truthy(),
        }
    }

    pub fn arg_opt_bool(&self, call: &HostCall, i: usize) -> Option<bool> {
        match call.arg(i) {
            JsValue::Undefined => None,
            value => Some(value.truthy()),
        }
    }

    fn to_integer(&self, call: &HostCall, i: usize, modulus: f64) -> Result<f64, JsThrow> {
        let n = self
            .scope
            .coerce_number(&call.arg(i))
            .map_err(JsThrow::from)?;
        if !n.is_finite() {
            return Ok(0.0);
        }
        let n = n.trunc();
        Ok(n.rem_euclid(modulus))
    }

    pub fn arg_u32(&self, call: &HostCall, i: usize) -> Result<u32, JsThrow> {
        Ok(self.to_integer(call, i, 4_294_967_296.0)? as u32)
    }

    /// WebIDL `long`: ECMAScript ToInt32 — wrap modulo 2^32, then reinterpret
    /// the low 32 bits as signed. `select.selectedIndex = -1` is the reason
    /// this exists, and it must survive the round trip.
    pub fn arg_i32(&self, call: &HostCall, i: usize) -> Result<i32, JsThrow> {
        Ok(self.to_integer(call, i, 4_294_967_296.0)? as u32 as i32)
    }

    pub fn arg_u16(&self, call: &HostCall, i: usize) -> Result<u16, JsThrow> {
        Ok(self.to_integer(call, i, 65_536.0)? as u16)
    }

    /// WebIDL `long long`. The spec's modulo-2^64 wrap cannot be reproduced
    /// through an ECMAScript number — a value past 2^53 has already lost the
    /// bits that would wrap — so this truncates toward zero and *saturates*
    /// into `i64` (Rust's float→int cast). The one member taking one,
    /// `Blob.slice`, clamps against the blob's size immediately afterwards,
    /// and saturation is precisely the right answer there.
    pub fn arg_i64(&self, call: &HostCall, i: usize) -> Result<i64, JsThrow> {
        let n = self
            .scope
            .coerce_number(&call.arg(i))
            .map_err(JsThrow::from)?;
        if !n.is_finite() {
            return Ok(0);
        }
        Ok(n.trunc() as i64)
    }

    /// `optional long long` with no default: the caller must be able to tell
    /// "omitted" from an explicit `0` (`slice(0)` is not `slice(0, 0)`).
    pub fn arg_opt_i64(&self, call: &HostCall, i: usize) -> Result<Option<i64>, JsThrow> {
        match call.arg(i) {
            JsValue::Undefined => Ok(None),
            _ => self.arg_i64(call, i).map(Some),
        }
    }

    pub fn arg_u32_or(&self, call: &HostCall, i: usize, default: u32) -> Result<u32, JsThrow> {
        match call.arg(i) {
            JsValue::Undefined => Ok(default),
            _ => self.arg_u32(call, i),
        }
    }

    /// `optional unsigned long` with no default: the caller must be able to
    /// tell "omitted" from an explicit `0`.
    pub fn arg_opt_u32(&self, call: &HostCall, i: usize) -> Result<Option<u32>, JsThrow> {
        match call.arg(i) {
            JsValue::Undefined => Ok(None),
            _ => self.arg_u32(call, i).map(Some),
        }
    }

    pub fn arg_i32_or(&self, call: &HostCall, i: usize, default: i32) -> Result<i32, JsThrow> {
        match call.arg(i) {
            JsValue::Undefined => Ok(default),
            _ => self.arg_i32(call, i),
        }
    }

    pub fn arg_f64(&self, call: &HostCall, i: usize) -> Result<f64, JsThrow> {
        self.scope
            .coerce_number(&call.arg(i))
            .map_err(JsThrow::from)
    }

    pub fn arg_f64_or(&self, call: &HostCall, i: usize, default: f64) -> Result<f64, JsThrow> {
        match call.arg(i) {
            JsValue::Undefined => Ok(default),
            _ => self.arg_f64(call, i),
        }
    }

    /// An `Element`-typed argument. A node of any other kind is a `TypeError`,
    /// not a DOMException — `insertAdjacentElement(pos, doctype)` must throw
    /// before it ever reaches the hierarchy check.
    pub fn arg_element(&self, call: &HostCall, i: usize) -> Result<NodeId, JsThrow> {
        let node = self.arg_node(call, i)?;
        if self.state.dom.borrow().node(node).data().kind() == NodeKind::Element {
            Ok(node)
        } else {
            Err(JsThrow::Type(format!(
                "parameter {} is not of type Element",
                i + 1
            )))
        }
    }

    pub fn arg_node(&self, call: &HostCall, i: usize) -> Result<NodeId, JsThrow> {
        let value = call.arg(i);
        match self.payload(&value) {
            Some((TAG_NODE, _)) => self.this_node(&value),
            _ => Err(JsThrow::Type(format!(
                "parameter {} is not of type Node",
                i + 1
            ))),
        }
    }

    pub fn arg_nullable_node(&self, call: &HostCall, i: usize) -> Result<Option<NodeId>, JsThrow> {
        let value = call.arg(i);
        if value.is_nullish() {
            return Ok(None);
        }
        self.arg_node(call, i).map(Some)
    }

    /// Brand-checks an `Event` argument, returning the wrapper value itself.
    pub fn arg_event_value(&self, call: &HostCall, i: usize) -> Result<JsValue, JsThrow> {
        let value = call.arg(i);
        self.this_event(&value)?;
        Ok(value)
    }

    pub fn arg_rest_dom_strings(
        &self,
        call: &HostCall,
        start: usize,
    ) -> Result<Vec<String>, JsThrow> {
        call.args
            .get(start..)
            .unwrap_or_default()
            .iter()
            .map(|v| self.scope.coerce_string(v).map_err(JsThrow::from))
            .collect()
    }

    // === Host-object construction ===

    /// Creates an event host object with the given interface prototype.
    pub(crate) fn new_event_object(
        &self,
        interface: &'static str,
        mut data: EventData,
    ) -> Result<(JsValue, Rc<std::cell::RefCell<EventData>>), JsThrow> {
        // Recorded on the shared payload so any *other* world can mint its own
        // wrapper over the same `EventData` with the same prototype.
        data.iface = interface;
        let data = Rc::new(std::cell::RefCell::new(data));
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::Event(Rc::clone(&data)));
        let proto = self.interface_proto(interface)?;
        let wrapper = self
            .scope
            .new_host_object(Some(&proto), TAG_SLAB, key)
            .map_err(JsThrow::from)?;
        Ok((JsValue::Object(wrapper), data))
    }

    /// Creates a shared `EventData` **without** minting a wrapper.
    ///
    /// For events the engine fires and dispatches itself: since ADR-0033 D6
    /// every world's wrapper is minted lazily by the dispatch, so eagerly
    /// building one here would allocate a slab entry per dispatch that nothing
    /// reads. `new_event_object` remains for the paths where the wrapper *is*
    /// the result — `new CustomEvent(...)` and friends.
    pub(crate) fn new_event_data(
        &self,
        interface: &'static str,
        mut data: EventData,
    ) -> Rc<std::cell::RefCell<EventData>> {
        data.iface = interface;
        Rc::new(std::cell::RefCell::new(data))
    }

    /// Records that `data` carries a `JsValue` of this world, so this world's
    /// teardown can release it before its runtime dies (ADR-0033 D5).
    pub(crate) fn own_event_value(&self, data: &Rc<std::cell::RefCell<EventData>>) {
        let mut owned = self.state.owned_event_values.borrow_mut();
        // Amortised prune: entries are weak, so a page dispatching many
        // `CustomEvent`s with a detail would otherwise grow this by one dead
        // pointer each until navigation.
        if owned.len() >= 64 && owned.len().is_power_of_two() {
            owned.retain(|weak| weak.strong_count() > 0);
        }
        owned.push(Rc::downgrade(data));
    }

    /// Wraps an **existing** shared `EventData` in this world.
    ///
    /// One event, N wrappers (ADR-0033 D6): the propagation flags, target and
    /// path live in the one `RefCell<EventData>` behind every world's wrapper,
    /// so a `preventDefault()` in any world cancels for all of them — which is
    /// the spec behaviour, and free.
    pub(crate) fn wrap_event(
        &self,
        data: &Rc<std::cell::RefCell<EventData>>,
    ) -> Result<JsValue, JsThrow> {
        let iface = data.borrow().iface;
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::Event(Rc::clone(data)));
        let proto = self.interface_proto(iface)?;
        let wrapper = self
            .scope
            .new_host_object(Some(&proto), TAG_SLAB, key)
            .map_err(JsThrow::from)?;
        Ok(JsValue::Object(wrapper))
    }

    /// Creates a collection host object wrapped in the indexing proxy.
    pub(crate) fn new_collection(
        &self,
        interface: &str,
        data: CollectionData,
    ) -> Result<JsValue, JsThrow> {
        let named = matches!(
            data,
            CollectionData::Children(_)
                | CollectionData::ByTagName { .. }
                | CollectionData::ByTagNameNS { .. }
                | CollectionData::ByClassName { .. }
                | CollectionData::Document { .. }
        );
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::Collection(data));
        let proto = self.interface_proto(interface)?;
        let target = self
            .scope
            .new_host_object(Some(&proto), TAG_SLAB, key)
            .map_err(JsThrow::from)?;
        let proxy_fn = self.with_js(|js| js.collection_proxy.clone())?;
        self.call_helper(&proxy_fn, &[JsValue::Object(target), JsValue::Bool(named)])
    }

    /// Creates a `MutationRecord` host object.
    pub(crate) fn new_mutation_record(&self, view: RecordView) -> Result<JsValue, JsThrow> {
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, HostData::MutationRecord(Rc::new(view)));
        let proto = self.interface_proto("MutationRecord")?;
        let wrapper = self
            .scope
            .new_host_object(Some(&proto), TAG_SLAB, key)
            .map_err(JsThrow::from)?;
        Ok(JsValue::Object(wrapper))
    }

    /// Returns the `[SameObject]` wrapper for `(node, member)`, creating it
    /// with `make` on first access.
    pub(crate) fn same_object(
        &self,
        node: NodeId,
        member: &'static str,
        make: impl FnOnce(&Self) -> Result<JsValue, JsThrow>,
    ) -> Result<JsValue, JsThrow> {
        if let Some(cached) = self.state.group.same_object(node, member) {
            return Ok(cached);
        }
        let value = make(self)?;
        self.state
            .group
            .keep_same_object(self.state.id, node, member, value.clone());
        Ok(value)
    }

    /// The `[SameObject]` value cached for `node`'s `member`, without minting one.
    fn same_object_peek(&self, node: NodeId, member: &'static str) -> Option<JsValue> {
        self.state.group.same_object(node, member)
    }

    /// Drops the per-index wrapper cache of `sheet`'s `cssRules` list.
    ///
    /// `CSSRuleList::item` caches one wrapper per index, and the list itself is
    /// `[SameObject]`, so after `insertRule`/`deleteRule` shifts the underlying
    /// rules those wrappers would keep answering for the rules that *used* to sit
    /// at those indices.
    pub(crate) fn invalidate_css_rule_list(&self, sheet: &SheetData) {
        let list = match sheet {
            SheetData::Node { owner } => self.same_object_peek(*owner, CSS_RULES_MEMBER),
            SheetData::Constructed { rules, .. } => rules.borrow().clone(),
        };
        let Some(list) = list else {
            return;
        };
        if let Ok(data) = self.this_css_rule_list(&list) {
            data.items.borrow_mut().clear();
        }
    }

    // === Interface registration (called by generated code) ===

    pub(crate) fn begin_interface(
        &self,
        name: &str,
        parent: Option<&str>,
    ) -> Result<JsObject, JsThrow> {
        self.state.pending_consts.borrow_mut().clear();
        // WebIDL: an interface prototype object whose interface has no
        // inherited interface has `%Object.prototype%` as its prototype — not
        // `null`, which would cut `Object.prototype`'s methods out of the
        // chain of every root interface (`window.hasOwnProperty`, …).
        let parent_proto = match parent {
            Some(p) => self.interface_proto(p)?,
            None => self.with_js(|js| js.object_prototype.clone())?,
        };
        let proto = self
            .scope
            .new_object_with_proto(Some(&parent_proto))
            .map_err(JsThrow::from)?;
        self.set_to_string_tag(&proto, name)?;
        Ok(proto)
    }

    pub(crate) fn set_to_string_tag(&self, object: &JsObject, name: &str) -> Result<(), JsThrow> {
        let tag_fn = self.with_js(|js| js.set_to_string_tag.clone())?;
        self.call_helper(
            &tag_fn,
            &[
                JsValue::Object(object.clone()),
                JsValue::String(name.to_owned()),
            ],
        )?;
        Ok(())
    }

    /// Defines WebIDL's `@@unscopables` on an interface prototype, naming its
    /// `[Unscopable]` members. Emitted by the codegen.
    pub(crate) fn set_unscopables(&self, proto: &JsObject, names: &[&str]) -> Result<(), JsThrow> {
        let helper = self.with_js(|js| js.set_unscopables.clone())?;
        self.call_helper(
            &helper,
            &[
                JsValue::Object(proto.clone()),
                JsValue::String(names.join(",")),
            ],
        )?;
        Ok(())
    }

    pub(crate) fn define_method(
        &self,
        proto: &JsObject,
        name: &str,
        length: u32,
        f: NativeFn,
    ) -> Result<(), JsThrow> {
        self.define_method_with(proto, name, length, native(f))
    }

    /// [`Self::define_method`] for a `[CEReactions]` operation — see [`native_ce`].
    pub(crate) fn define_method_ce(
        &self,
        proto: &JsObject,
        name: &str,
        length: u32,
        f: NativeFn,
    ) -> Result<(), JsThrow> {
        self.define_method_with(proto, name, length, native_ce(f))
    }

    fn define_method_with(
        &self,
        proto: &JsObject,
        name: &str,
        length: u32,
        host: HostFn,
    ) -> Result<(), JsThrow> {
        let func = self
            .scope
            .new_function(name, length, host)
            .map_err(JsThrow::from)?;
        self.scope
            .define_property(
                proto,
                name,
                PropertyDef::Value {
                    value: &JsValue::Object(func),
                    writable: true,
                    enumerable: true,
                    configurable: true,
                },
            )
            .map_err(JsThrow::from)
    }

    pub(crate) fn define_getter(
        &self,
        proto: &JsObject,
        name: &str,
        getter: NativeFn,
    ) -> Result<(), JsThrow> {
        let get = self
            .scope
            .new_function(&format!("get {name}"), 0, native(getter))
            .map_err(JsThrow::from)?;
        self.scope
            .define_property(
                proto,
                name,
                PropertyDef::Accessor {
                    getter: Some(&JsValue::Object(get)),
                    setter: None,
                    enumerable: true,
                    configurable: true,
                },
            )
            .map_err(JsThrow::from)
    }

    pub(crate) fn define_accessor(
        &self,
        proto: &JsObject,
        name: &str,
        getter: NativeFn,
        setter: NativeFn,
    ) -> Result<(), JsThrow> {
        self.define_accessor_with(proto, name, native(getter), native(setter))
    }

    /// [`Self::define_accessor`] for a `[CEReactions]` attribute. Only the
    /// setter is scoped — a getter enqueues no reactions.
    pub(crate) fn define_accessor_ce(
        &self,
        proto: &JsObject,
        name: &str,
        getter: NativeFn,
        setter: NativeFn,
    ) -> Result<(), JsThrow> {
        self.define_accessor_with(proto, name, native(getter), native_ce(setter))
    }

    fn define_accessor_with(
        &self,
        proto: &JsObject,
        name: &str,
        getter: HostFn,
        setter: HostFn,
    ) -> Result<(), JsThrow> {
        let get = self
            .scope
            .new_function(&format!("get {name}"), 0, getter)
            .map_err(JsThrow::from)?;
        let set = self
            .scope
            .new_function(&format!("set {name}"), 1, setter)
            .map_err(JsThrow::from)?;
        self.scope
            .define_property(
                proto,
                name,
                PropertyDef::Accessor {
                    getter: Some(&JsValue::Object(get)),
                    setter: Some(&JsValue::Object(set)),
                    enumerable: true,
                    configurable: true,
                },
            )
            .map_err(JsThrow::from)
    }

    pub(crate) fn define_constant(
        &self,
        proto: &JsObject,
        name: &str,
        value: f64,
    ) -> Result<(), JsThrow> {
        self.state
            .pending_consts
            .borrow_mut()
            .push((name.to_owned(), value));
        self.scope
            .define_property(
                proto,
                name,
                PropertyDef::Value {
                    value: &JsValue::Number(value),
                    writable: false,
                    enumerable: true,
                    configurable: false,
                },
            )
            .map_err(JsThrow::from)
    }

    pub(crate) fn install_iterable(&self, proto: &JsObject) -> Result<(), JsThrow> {
        let install = self.with_js(|js| js.install_iterable.clone())?;
        self.call_helper(&install, &[JsValue::Object(proto.clone())])?;
        Ok(())
    }

    /// Installs @@iterator = %Array.prototype.values% only (WebIDL rule for
    /// indexed-getter interfaces without `iterable<>`).
    pub(crate) fn install_value_iterator(&self, proto: &JsObject) -> Result<(), JsThrow> {
        let install = self.with_js(|js| js.install_value_iterator.clone())?;
        self.call_helper(&install, &[JsValue::Object(proto.clone())])?;
        Ok(())
    }

    /// Mints the ObservableArray stand-in for `adoptedStyleSheets`: a Proxy
    /// over a plain array whose in-place mutations re-sync the style engine
    /// for `owner` (the ShadowRoot/Document wrapper). `initial` seeds the
    /// backing array without firing the sync.
    pub(crate) fn new_adopted_sheets_array(
        &self,
        owner: &JsValue,
        initial: Option<&JsValue>,
    ) -> Result<JsValue, JsThrow> {
        let helper = self.with_js(|js| js.adopted_sheets_proxy.clone())?;
        let sync = self
            .scope
            .new_function(
                "syncAdoptedStyleSheets",
                2,
                native(crate::imp::shadow_root::adopted_sheets_sync),
            )
            .map_err(JsThrow::from)?;
        let initial = initial.cloned().unwrap_or(JsValue::Undefined);
        self.call_helper(&helper, &[owner.clone(), JsValue::Object(sync), initial])
    }

    pub(crate) fn finish_interface(
        &self,
        name: &str,
        proto: &JsObject,
        ctor: CtorSpec,
    ) -> Result<(), JsThrow> {
        let (length, host_fn): (u32, HostFn) = match ctor {
            CtorSpec::Illegal => {
                let name = name.to_owned();
                (
                    0,
                    Rc::new(move |_scope, _call| -> Result<JsValue, JsThrow> {
                        Err(JsThrow::Type(format!("Illegal constructor: {name}")))
                    }),
                )
            }
            CtorSpec::Native { length, construct } => {
                let inner = native(construct);
                (
                    length,
                    Rc::new(move |scope, call| {
                        // Constructors must be invoked with `new`. The QuickJS
                        // trampoline passes new.target as `this`, so a function
                        // `this` is our proxy for "constructed". rquickjs 0.12
                        // exposes no separate new.target, so `Event.call(fn, …)`
                        // (where `fn` is any function) slips past this check and
                        // is treated as construction. That is a spec deviation
                        // only: the resulting object still fails interface brand
                        // checks, so it cannot be passed off as a real instance.
                        if !scope.is_function(&call.this) {
                            return Err(JsThrow::Type("Constructor requires 'new'".into()));
                        }
                        inner(scope, call)
                    }),
                )
            }
        };
        let ctor_obj = self
            .scope
            .new_constructor(name, length, proto, host_fn)
            .map_err(JsThrow::from)?;
        // Constants live on the constructor as well as the prototype.
        for (const_name, value) in self.state.pending_consts.borrow().iter() {
            self.scope
                .define_property(
                    &ctor_obj,
                    const_name,
                    PropertyDef::Value {
                        value: &JsValue::Number(*value),
                        writable: false,
                        enumerable: true,
                        configurable: false,
                    },
                )
                .map_err(JsThrow::from)?;
        }
        self.state.pending_consts.borrow_mut().clear();
        // Expose the interface object on the global.
        let global = self.with_js(|js| js.global.clone())?;
        self.scope
            .define_property(
                &global,
                name,
                PropertyDef::Value {
                    value: &JsValue::Object(ctor_obj.clone()),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            )
            .map_err(JsThrow::from)?;
        self.state.interfaces.borrow_mut().insert(
            name.to_owned(),
            InterfaceEntry {
                proto: proto.clone(),
                ctor: ctor_obj,
            },
        );
        Ok(())
    }

    /// Installs a WebIDL `[LegacyFactoryFunction]` — `new Image()` for
    /// `HTMLImageElement`. It is a global constructor sharing the interface's
    /// prototype, and deliberately *not* an interface object: it does not
    /// claim `proto.constructor`, and it is absent from `state.interfaces`, so
    /// brand checks and `this`-unwrapping keep naming the real interface.
    pub(crate) fn define_legacy_factory(
        &self,
        name: &str,
        proto: &JsObject,
        length: u32,
        construct: NativeFn,
    ) -> Result<(), JsThrow> {
        let inner = native(construct);
        let host_fn: HostFn = Rc::new(move |scope, call| {
            if !scope.is_function(&call.this) {
                return Err(JsThrow::Type("Constructor requires 'new'".into()));
            }
            inner(scope, call)
        });
        let factory = self
            .scope
            .new_legacy_factory(name, length, proto, host_fn)
            .map_err(JsThrow::from)?;
        let global = self.with_js(|js| js.global.clone())?;
        self.scope
            .define_property(
                &global,
                name,
                PropertyDef::Value {
                    value: &JsValue::Object(factory),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            )
            .map_err(JsThrow::from)?;
        Ok(())
    }

    /// Milliseconds since the window's time origin.
    pub fn now_ms(&self) -> f64 {
        self.state.frame.window_time_at(std::time::Instant::now())
    }

    /// Creates a slab-backed host object with the given interface prototype.
    pub(crate) fn new_slab_object(
        &self,
        interface: &str,
        data: HostData,
    ) -> Result<JsValue, JsThrow> {
        let key = self
            .state
            .group
            .slab
            .borrow_mut()
            .insert(self.state.id, data);
        let proto = self.interface_proto(interface)?;
        let wrapper = self
            .scope
            .new_host_object(Some(&proto), TAG_SLAB, key)
            .map_err(JsThrow::from)?;
        Ok(JsValue::Object(wrapper))
    }

    /// Frees detached, unpinned trees left behind by a mutation, unless the
    /// parser is active or mutation records may still reference them.
    pub(crate) fn free_detached(&self, nodes: &[NodeId]) {
        if self.state.frame.parsing.get() {
            return;
        }
        let mut dom = self.state.dom.borrow_mut();
        if dom.observers().has_pending_records() {
            return;
        }
        for &node in nodes {
            dom.free_detached_tree_if_unpinned(node);
        }
    }

    // === Error reporting ===

    /// Reports a callback exception without unwinding (spec "report the
    /// exception").
    pub(crate) fn report_callback_error(&self, error: &oxidepage_js::JsError) {
        crate::errors::report_exception(self, ScriptErrorKind::Callback, error);
    }

    /// Reports an engine-side failure — no JS exception to structure, only a
    /// reason the engine could not proceed (an observer entry object that
    /// would not build).
    ///
    /// `Resource`, not `Callback`: nothing threw. A driver routes this to a
    /// log entry, and telling it an exception was thrown when none was is
    /// exactly what the `kind` discriminant exists to prevent.
    pub(crate) fn report_engine_error(&self, message: String) {
        self.state.hooks.report_error(ScriptError::engine(
            ScriptErrorKind::Resource,
            message,
            self.state.epoch_now_ms(),
        ));
    }
}
