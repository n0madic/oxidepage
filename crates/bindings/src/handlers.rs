//! Event handler *content* attributes (`<body onload="…">`, `<div onclick="…">`).
//!
//! HTML installs an event handler two ways: the IDL attribute (`el.onclick = fn`)
//! and the content attribute, whose value is author source compiled into a
//! function. Both feed the same slot, an [`HandlerSlot`] of the listener
//! registry, which dispatch consults. This module decides when a slot is stale
//! with respect to the attribute, and compiles the source when it is.
//!
//! There is one slot for all the windows of a runtime, so that an element keeps
//! its handler when it goes from the document of one to that of another. It is
//! compiled in the window of the document that the element is in when it is
//! first asked for, as the standard has it.
//!
//! Compilation is lazy (spec: the handler is an "internal raw uncompiled
//! handler" until first use) and cached against the source it came from:
//! [`HandlerSlot::reflected`] records the attribute value the slot answers for.
//! A dispatch therefore recompiles only when the attribute actually changed, and
//! that same record is what lets an IDL assignment win over an unchanged content
//! attribute — while a *later* edit of the attribute wins back, as the spec
//! requires.
//!
//! Because the DOM never has to notify anyone, this stays entirely inside
//! `bindings`: parser-set and script-set attributes are picked up by the same
//! lookup, with no queue to drain and no new hook in the tree's mutation path.

use oxidepage_base::NodeId;
use oxidepage_dom::LocalName;
use oxidepage_dom::node::attr_name;
use oxidepage_js::JsValue;

use crate::cx::BindCx;
use crate::events::{Callback, EventTargetKey, HandlerSlot};
use crate::state::WorldId;

/// Event types that have an event-handler content attribute (`on` + type).
///
/// Generated from the `EventHandler` attributes in the IDL, so the content
/// attribute and the IDL attribute always cover the same set — the two halves of
/// HTML's "install an event handler" cannot drift. Types outside it have no
/// handler: `<div onfoo="…">` is an ordinary attribute, not a handler, and must
/// not be compiled.
const HANDLER_EVENT_TYPES: &[&str] = crate::generated::EVENT_HANDLER_TYPES;

/// Types whose content attribute *on `<body>`/`<frameset>`* installs the
/// **Window's** handler rather than the element's: HTML's "Window-reflecting
/// body element event handler set" (`blur`, `error`, `focus`, `load`, `resize`,
/// `scroll`) plus every `WindowEventHandlers` member.
///
/// This is what makes `<body onload="…">` work: the `load` event is fired at the
/// window ([`EventTargetKey::Window`]), never at the body, so a
/// handler filed under the body element would never run.
const WINDOW_REFLECTED: &[&str] = &[
    "afterprint",
    "beforeprint",
    "beforeunload",
    "blur",
    "error",
    "focus",
    "hashchange",
    "languagechange",
    "load",
    "message",
    "messageerror",
    "offline",
    "online",
    "pagehide",
    "pageshow",
    "popstate",
    "rejectionhandled",
    "resize",
    "scroll",
    "storage",
    "unhandledrejection",
    "unload",
];

/// The slot an event-handler *IDL* attribute really addresses.
///
/// Normally the target itself. But `<body>`/`<frameset>` reflect the types in
/// [`WINDOW_REFLECTED`] onto the Window — `document.body.onload = fn` installs
/// the *Window's* `load` handler, because the `load` event is fired at the window
/// and never at the body, so a handler filed under the body would never run.
///
/// Content attributes reach the same conclusion from the other end: the Window's
/// slot resolves its source back to the body (see [`source_element`]). Both paths
/// therefore agree on one slot, and `<body onload>` and `document.body.onload`
/// are the same handler.
pub(crate) fn handler_key(
    cx: &BindCx<'_>,
    key: EventTargetKey,
    event_type: &str,
) -> EventTargetKey {
    let EventTargetKey::Node(id) = key else {
        return key;
    };
    if !WINDOW_REFLECTED.contains(&event_type) {
        return key;
    }
    let is_body = cx
        .state
        .dom
        .borrow()
        .get(id)
        .and_then(|node| node.as_element())
        .is_some_and(|el| el.is_html_element() && matches!(&*el.name.local, "body" | "frameset"));
    if is_body {
        EventTargetKey::Window(cx.frame_for(id).frame())
    } else {
        key
    }
}

/// The handler installed for `key`/`event_type`, with the window it runs in,
/// compiling the content attribute first if the slot no longer reflects it.
///
/// This is the single read path for event handlers: both dispatch and the IDL
/// getter go through it, so a handler set in markup and one assigned from script
/// are indistinguishable afterwards.
pub(crate) fn resolve(
    cx: &BindCx<'_>,
    key: EventTargetKey,
    event_type: &str,
) -> Option<(WorldId, JsValue)> {
    let (installed, reflected) = {
        let registry = cx.state.group.listeners.borrow();
        let slot = registry.handler(key, event_type);
        (
            slot.and_then(|slot| Some((slot.id, slot.owner, slot.function.clone()?))),
            slot.and_then(|slot| slot.reflected.clone()),
        )
    };
    let installed =
        installed.and_then(|(id, owner, function)| Some((owner, cx.callback(id, &function)?)));
    if !HANDLER_EVENT_TYPES.contains(&event_type) {
        return installed;
    }
    let Some(element) = source_element(cx, key, event_type) else {
        return installed;
    };
    // The content-attribute half is for the main world only (ADR-0033 D6). An
    // inline `onclick="…"` is *page* script: it is compiled once, in the window
    // of its own document, against that window's globals. Compiling it again per
    // world would give a driver's utility world its own copy of the page's
    // handler — running author code the driver never asked for, with a different
    // `this` chain. Chrome does the same. An IDL assignment made *from* such a
    // world is a different thing and stays visible above.
    let window = window_showing(cx, element).filter(|&window| cx.state.group.has(window));
    let Some(window) = window else {
        return installed;
    };
    let source = attribute_source(cx, element, event_type);
    if source == reflected {
        // The slot is already in sync with the attribute (including "both
        // absent", and an IDL assignment that superseded this exact value).
        return installed;
    }
    cx.in_member_world(window, |cx| {
        install_from_attribute(cx, key, element, event_type, source)
    })
    .flatten()
    .map(|function| (window, function))
}

/// Whether there is a handler at `key` for [`resolve`] to find, without compiling it.
pub(crate) fn is_set(cx: &BindCx<'_>, key: EventTargetKey, event_type: &str) -> bool {
    let (is_installed, reflected) = {
        let registry = cx.state.group.listeners.borrow();
        let slot = registry.handler(key, event_type);
        (
            slot.is_some_and(|slot| slot.function.is_some()),
            slot.and_then(|slot| slot.reflected.clone()),
        )
    };
    let source = source_element(cx, key, event_type)
        .filter(|&element| {
            window_showing(cx, element).is_some_and(|window| cx.state.group.has(window))
        })
        .map(|element| attribute_source(cx, element, event_type));
    match source {
        Some(source) if source != reflected => source.is_some(),
        _ => is_installed,
    }
}

/// Whether `world` has yet to compile a content attribute that handles
/// `event_type` at `key`: a handler nobody has asked for so far, which no
/// registry knows of.
pub(crate) fn awaits_compilation(
    cx: &BindCx<'_>,
    world: WorldId,
    key: EventTargetKey,
    event_type: &str,
) -> bool {
    HANDLER_EVENT_TYPES.contains(&event_type)
        && source_element(cx, key, event_type).is_some_and(|element| {
            attribute_source(cx, element, event_type).is_some()
                && window_showing(cx, element) == Some(world)
        })
}

/// The window that shows the document `element` is in. A document without one, a
/// `DOMParser`'s or that of a removed frame, runs no script of its own.
fn window_showing(cx: &BindCx<'_>, element: NodeId) -> Option<WorldId> {
    let document = cx.state.dom.borrow().containing_document(element)?;
    let own = &cx.state.frame;
    if document == own.document() {
        return Some(own.default_world());
    }
    let frame = own.global.frame_of_document(document)?;
    Some(frame.default_world())
}

/// Puts `handler` in the slot for the script that is calling (`el.onclick = fn`),
/// or empties it.
///
/// Per spec the assignment replaces the handler even though the content
/// attribute is untouched, and only a later edit of the attribute replaces it
/// back. So the slot answers from now on for the attribute's *current* value,
/// and [`resolve`] leaves it alone until that changes.
pub(crate) fn assign(
    cx: &BindCx<'_>,
    key: EventTargetKey,
    event_type: &str,
    handler: Option<JsValue>,
) {
    let reflected = HANDLER_EVENT_TYPES
        .contains(&event_type)
        .then(|| source_element(cx, key, event_type))
        .flatten()
        .and_then(|element| attribute_source(cx, element, event_type));
    if handler.is_some() {
        cx.before_listening(key, event_type);
    }
    install(cx, key, event_type, cx.adding(), handler, reflected);
}

fn install(
    cx: &BindCx<'_>,
    key: EventTargetKey,
    event_type: &str,
    owner: WorldId,
    function: Option<JsValue>,
    reflected: Option<String>,
) {
    let slot = HandlerSlot {
        id: 0,
        owner,
        function: function.map(Callback::Here),
        reflected,
    };
    let mut registry = cx.state.group.listeners.borrow_mut();
    let before = registry.set_handler(key, event_type, slot);
    drop(registry);
    cx.state.group.let_go(before);
    cx.after_listening(key);
}

/// Compiles `source` (or clears the slot when the attribute is gone) and records
/// what the slot now reflects.
fn install_from_attribute(
    cx: &BindCx<'_>,
    key: EventTargetKey,
    element: NodeId,
    event_type: &str,
    source: Option<String>,
) -> Option<JsValue> {
    // Compile before taking any borrow: this re-enters JS.
    let compiled = source
        .as_deref()
        .and_then(|src| compile(cx, key, element, event_type, src));
    cx.before_listening(key, event_type);
    // A removed attribute clears the handler — and so does one whose source does
    // not compile: the spec reports the syntax error and leaves the handler null
    // rather than throwing at dispatch. What it reflects is recorded even then,
    // so a broken handler is not recompiled (and re-reported) on every dispatch.
    install(cx, key, event_type, cx.state.id, compiled.clone(), source);
    compiled
}

/// The element whose content attribute backs this slot: the target itself, or —
/// for a window-reflected type — the `<body>`/`<frameset>` element.
fn source_element(cx: &BindCx<'_>, key: EventTargetKey, event_type: &str) -> Option<NodeId> {
    match key {
        EventTargetKey::Node(id) => {
            let dom = cx.state.dom.borrow();
            dom.get(id)?.as_element().map(|_| id)
        }
        EventTargetKey::Window(frame) if WINDOW_REFLECTED.contains(&event_type) => {
            // The Window reflects **its own** browsing context's document body.
            // `dom.document()` is the top-level document, so a frame's
            // `<body onload>` would be looked for in the embedder's tree
            // (ADR-0035 D1).
            let document = cx.frame_state(frame)?.document();
            crate::imp::document::html_child_of_root(cx, document, &["body", "frameset"])
        }
        _ => None,
    }
}

/// The element's `on<type>` attribute value, if present and if script may run
/// in the element's document.
fn attribute_source(cx: &BindCx<'_>, element: NodeId, event_type: &str) -> Option<String> {
    if !cx.frame_for(element).sandbox().scripts {
        return None;
    }
    // The types of events with a prefix have capitals, attributes have none.
    let name = format!("on{event_type}").to_ascii_lowercase();
    let name = attr_name(LocalName::from(name));
    let dom = cx.state.dom.borrow();
    dom.get(element)?
        .as_element()?
        .attr(&name)
        .map(std::string::ToString::to_string)
}

/// Compiles an event-handler content attribute into a callable function.
///
/// The body is evaluated with the spec's scope chain — the element, then the
/// document, then the global — which is what makes `<body onload="checkLayout()">`
/// find a global function and `<button onclick="disabled = true">` find the
/// element's own property. A `with` chain around the *function expression*
/// (rather than around its body) reproduces that chain through the closure's
/// captured environment, and keeps the attribute's source the function's whole
/// body, so a stray `}` in it is the syntax error it is in a browser.
///
/// `this` is bound by the dispatcher, not here: it is the handler's target, so a
/// body handler that reflects onto the window sees the window, as the spec says.
///
/// The window's `onerror` has names for the five things it is called with, the
/// first of which is a message, `event` though it is called.
fn compile(
    cx: &BindCx<'_>,
    key: EventTargetKey,
    element: NodeId,
    event_type: &str,
    source: &str,
) -> Option<JsValue> {
    let parameters = match key {
        EventTargetKey::Window(_) if event_type == "error" => "event, source, lineno, colno, error",
        _ => "event",
    };
    let element_js = cx.node_to_js(element).ok()?;
    // The realm's **own** document, not `dom.document()`: the scope chain the
    // spec gives a handler is element → *its* document → global, so an
    // `<img onload="document.title = …">` inside a frame must reach the frame's
    // document. Naming the top-level one made the handler quietly write to the
    // embedder's tree (ADR-0035 D1).
    let document_js = cx.node_to_js(cx.state.frame.document()).ok()?;
    let factory_source = format!(
        "(function (element, document) {{ \
           with (document) with (element) {{ \
             return function ({parameters}) {{\n{source}\n}}; \
           }} \
         }})"
    );
    let filename = format!("on{event_type} attribute");
    let factory = match cx.scope.eval(&factory_source, &filename) {
        Ok(factory) => factory,
        Err(error) => {
            // Spec: a handler that does not compile is reported and left null.
            cx.report_callback_error(&error);
            return None;
        }
    };
    match cx
        .scope
        .call(&factory, &JsValue::Undefined, &[element_js, document_js])
    {
        Ok(handler) if cx.scope.is_function(&handler) => Some(handler),
        Ok(_) => None,
        Err(error) => {
            cx.report_callback_error(&error);
            None
        }
    }
}
