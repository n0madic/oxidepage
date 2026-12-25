//! `Document` implementation (DOM core plus the trimmed HTML additions).

use oxidepage_base::{DomExceptionKind, NodeId};
use oxidepage_dom::node::{DocumentData, html_name};
use oxidepage_dom::{LocalName, Namespace, NodeKind, Prefix, QualName, QuirksMode};
use oxidepage_js::{HostCall, JsThrow, JsValue};

use crate::collections::{CollectionData, DocumentElements};
use crate::cx::BindCx;
use crate::events::{EventData, UiKind, UiPayload};
use crate::imp::names::{NameKind, validate, validate_and_extract, validate_xml_name};

/// Whether `this` is **this realm's** rendered document.
///
/// Members that reflect the browsing context — `defaultView`, `currentScript`,
/// `styleSheets`, `readyState`, layout geometry — belong to a document that has
/// one; an inert `DOMParser` or `createHTMLDocument` document does not, and the
/// spec says so.
///
/// Compared against the *frame's* document rather than `dom.document()`: with
/// nested browsing contexts there are several rendered documents (ADR-0035 D1),
/// and a script in an iframe asking `document.readyState` means its own.
pub(crate) fn is_page_document(cx: &BindCx<'_>, this: NodeId) -> bool {
    this == cx.state.frame.document()
}

/// `new Document()`: an XML document with no browsing context. It exposes
/// `Document`, not `XMLDocument` — only `createDocument()` does that.
pub(crate) fn constructor(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    let document = cx.state.dom.borrow_mut().create_document(DocumentData::xml(
        "about:blank".to_owned(),
        "application/xml".to_owned(),
        /* xml_document_interface */ false,
    ));
    cx.node_to_js(document)
}

pub(crate) fn implementation(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    cx.same_object(this, "implementation", move |cx| {
        cx.new_dom_implementation(this)
    })
}

/// One of HTML's document collections, under `[SameObject]` key `member`.
///
/// Rooted at `this` and not at the page's document: every document has its own,
/// rendered or not.
fn document_collection(
    cx: &BindCx<'_>,
    this: NodeId,
    member: &'static str,
    kind: DocumentElements,
) -> Result<JsValue, JsThrow> {
    cx.same_object(this, member, |cx| {
        cx.new_collection(
            "HTMLCollection",
            CollectionData::Document { root: this, kind },
        )
    })
}

pub(crate) fn images(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    document_collection(cx, this, "images", DocumentElements::Named("img"))
}

pub(crate) fn embeds(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    document_collection(cx, this, "embeds", DocumentElements::Named("embed"))
}

/// The same object as `embeds`, as HTML says.
pub(crate) fn plugins(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    embeds(cx, this)
}

pub(crate) fn links(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    document_collection(cx, this, "links", DocumentElements::Links)
}

pub(crate) fn forms(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    document_collection(cx, this, "forms", DocumentElements::Named("form"))
}

pub(crate) fn scripts(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    document_collection(cx, this, "scripts", DocumentElements::Named("script"))
}

fn write_text(cx: &BindCx<'_>, this: NodeId, text: String) -> Result<(), JsThrow> {
    // A script-created parser takes precedence, and only on the rendered
    // document — that is the one `open()` can have opened (ADR-0034 D2).
    //
    // **Except while a parser-inserted script runs.** `open()` refuses to open
    // a buffer there, but a buffer opened *earlier* — by a timer or an async
    // script, both of which reach the event loop from inside `load_document` —
    // would otherwise swallow the writes of the parser that is still streaming,
    // and the buffer would then replace the document that parser built. Same
    // failure as the `open()` guard prevents, arrived at from the other side.
    if is_page_document(cx, this) && !cx.state.parser_script_is_active() {
        match cx.state.append_script_parser(&text) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(message) => return Err(JsThrow::Range(message.to_owned())),
        }
    }
    match cx.state.queue_parser_write(&text) {
        Ok(true) => Ok(()),
        Ok(false) => {
            cx.warn("document.write outside an active parser script was ignored");
            Ok(())
        }
        Err(message) => Err(JsThrow::Range(message.to_owned())),
    }
}

/// `document.write` on an XML document throws; on a second HTML document there
/// is no parser to write into, so it warns and no-ops as it already did off the
/// parser path.
fn ensure_writable(cx: &BindCx<'_>, this: NodeId) -> Result<(), JsThrow> {
    if cx.state.dom.borrow().is_html_document(this) {
        Ok(())
    } else {
        Err(cx.dom_throw(
            DomExceptionKind::InvalidStateError,
            "document.write on an XML document",
        ))
    }
}

/// `document.open()`: throws away the current document and starts a
/// **script-created parser** collecting its replacement (ADR-0034 D2).
///
/// Only on the rendered document, and only for HTML. A `DOMParser` or
/// `createHTMLDocument` document has no browsing context to replace — the
/// same rule that gates `defaultView` and `readyState`. The replacement is
/// applied at the task boundary rather than here, because this runs inside JS
/// with live `RefCell` borrows on the DOM, style and layout.
pub(crate) fn open(cx: &BindCx<'_>, this: NodeId) -> Result<NodeId, JsThrow> {
    ensure_writable(cx, this)?;
    if !is_page_document(cx, this) {
        return Err(cx.dom_throw(
            DomExceptionKind::InvalidStateError,
            "document.open on a document with no browsing context",
        ));
    }
    // HTML's document-open steps return early when the document has an active
    // parser and a script of that parser is running. Not a nicety: without it
    // `<script>document.open(); document.write('…')</script>` inline in a page
    // being parsed diverts its own writes away from the parser into a buffer,
    // and the buffer then replaces the very document the parser is building.
    if cx.state.parser_script_is_active() {
        return Ok(this);
    }
    cx.state.open_script_parser();
    // The spec returns the document, so `document.open().write(…)` chains.
    Ok(this)
}

/// `document.close()`: hands the collected markup to the page, which replaces
/// the document at the task boundary.
///
/// A `close()` with nothing open is a no-op rather than an error — the spec
/// says so, and a driver that closes twice must not throw.
pub(crate) fn close(cx: &BindCx<'_>, this: NodeId) -> Result<(), JsThrow> {
    ensure_writable(cx, this)?;
    if !is_page_document(cx, this) {
        return Ok(());
    }
    if let Some(html) = cx.state.take_script_parser() {
        cx.state.frame.queue_document_replacement(html);
    }
    Ok(())
}

pub(crate) fn write(cx: &BindCx<'_>, this: NodeId, text: Vec<String>) -> Result<(), JsThrow> {
    ensure_writable(cx, this)?;
    write_text(cx, this, text.concat())
}

pub(crate) fn writeln(cx: &BindCx<'_>, this: NodeId, text: Vec<String>) -> Result<(), JsThrow> {
    ensure_writable(cx, this)?;
    let mut text = text.concat();
    text.push('\n');
    write_text(cx, this, text)
}

/// The document URL, not the base URL: `<base href>` moves `document.baseURI`
/// and relative-URL resolution, never `document.URL`/`documentURI`.
pub(crate) fn url(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    Ok(cx.state.dom.borrow().document_url_of(this).to_owned())
}

/// The referrer of the navigation that created this document: the URL of the
/// document it was navigated *from*, written by the page at commit time
/// (ADR-0022). `""` when the navigation had no predecessor — an embedder
/// `Page::navigate`, or the initial document.
///
/// Only the rendered document has a browsing context to have been navigated
/// within; an inert `DOMParser`/`createHTMLDocument` document reports `""`.
pub(crate) fn referrer(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    if !is_page_document(cx, this) {
        return Ok(String::new());
    }
    Ok(cx.state.referrer())
}

/// A second document's sheets are never registered with the page's stylist, so
/// its `styleSheets` is honestly empty rather than reporting the page's
/// (see `style_sheet_list::sheet_owners`).
pub(crate) fn style_sheets(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    cx.same_object(this, "styleSheets", |cx| cx.new_style_sheet_list(this))
}

pub(crate) fn document_uri(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    url(cx, this)
}

pub(crate) fn compat_mode(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    Ok(match cx.state.dom.borrow().quirks_mode_of(this) {
        QuirksMode::Quirks => "BackCompat".to_owned(),
        _ => "CSS1Compat".to_owned(),
    })
}

pub(crate) fn character_set(_cx: &BindCx<'_>, _this: NodeId) -> Result<String, JsThrow> {
    Ok("UTF-8".to_owned())
}

/// Legacy aliases of `characterSet`, both required by the DOM standard.
pub(crate) fn charset(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    character_set(cx, this)
}

pub(crate) fn input_encoding(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    character_set(cx, this)
}

/// `"loading"` while the parser runs, `"interactive"` from `domInteractive`
/// (so deferred scripts and `DOMContentLoaded` listeners see it), `"complete"`
/// from `domComplete` — the `load` event fires with it already set.
pub(crate) fn ready_state(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    // The context that renders `this`, which need not be the asking realm's:
    // an embedder polls `iframe.contentDocument.readyState`.
    let ready = match cx.state.frame.global.frame_of_document(this) {
        Some(frame) => frame.ready_state(),
        None if is_page_document(cx, this) => cx.state.frame.ready_state(),
        // Nothing is ever loading in a document with no browsing context.
        None => crate::state::ReadyState::Complete,
    };
    Ok(ready.as_str().to_owned())
}

pub(crate) fn onreadystatechange(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    Ok(crate::imp::event_handler(cx, this, "readystatechange"))
}

pub(crate) fn set_onreadystatechange(
    cx: &BindCx<'_>,
    this: NodeId,
    value: JsValue,
) -> Result<(), JsThrow> {
    crate::imp::set_event_handler(cx, this, "readystatechange", value);
    Ok(())
}

pub(crate) fn onvisibilitychange(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    Ok(crate::imp::event_handler(cx, this, "visibilitychange"))
}

pub(crate) fn set_onvisibilitychange(
    cx: &BindCx<'_>,
    this: NodeId,
    value: JsValue,
) -> Result<(), JsThrow> {
    crate::imp::set_event_handler(cx, this, "visibilitychange", value);
    Ok(())
}

/// The browsing context rendering `this`, whichever realm is asking.
fn frame_of(cx: &BindCx<'_>, this: NodeId) -> Option<std::rc::Rc<crate::state::FrameShared>> {
    cx.state.frame.global.frame_of_document(this)
}

/// A page here is visible; a document with no browsing context is not.
pub(crate) fn hidden(cx: &BindCx<'_>, this: NodeId) -> Result<bool, JsThrow> {
    Ok(frame_of(cx, this).is_none())
}

pub(crate) fn visibility_state(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    let state = if hidden(cx, this)? {
        "hidden"
    } else {
        "visible"
    };
    Ok(state.to_owned())
}

/// When the document last changed as its response says, or the time of asking.
pub(crate) fn last_modified(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    let header = frame_of(cx, this).and_then(|frame| frame.last_modified.borrow().clone());
    cx.format_last_modified(header)
}

pub(crate) fn get_elements_by_name(
    cx: &BindCx<'_>,
    this: NodeId,
    name: String,
) -> Result<JsValue, JsThrow> {
    cx.new_collection("NodeList", CollectionData::ByName { root: this, name })
}

pub(crate) fn content_type(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    Ok(cx
        .state
        .dom
        .borrow()
        .document_data(this)
        .map_or_else(|| "text/html".to_owned(), |d| d.content_type.clone()))
}

pub(crate) fn doctype(cx: &BindCx<'_>, this: NodeId) -> Result<Option<NodeId>, JsThrow> {
    let dom = cx.state.dom.borrow();
    Ok(dom
        .children(this)
        .find(|&c| dom.node(c).data().kind() == NodeKind::Doctype))
}

pub(crate) fn document_element(cx: &BindCx<'_>, this: NodeId) -> Result<Option<NodeId>, JsThrow> {
    Ok(cx.state.dom.borrow().document_element_of(this))
}

pub(crate) use crate::imp::interaction::active_element;

pub(crate) fn get_elements_by_tag_name(
    cx: &BindCx<'_>,
    this: NodeId,
    name: String,
) -> Result<JsValue, JsThrow> {
    super::element::by_tag_name(cx, this, name)
}

pub(crate) fn get_elements_by_tag_name_ns(
    cx: &BindCx<'_>,
    this: NodeId,
    namespace: Option<String>,
    local_name: String,
) -> Result<JsValue, JsThrow> {
    super::element::by_tag_name_ns(cx, this, namespace, local_name)
}

pub(crate) fn get_elements_by_class_name(
    cx: &BindCx<'_>,
    this: NodeId,
    classes: String,
) -> Result<JsValue, JsThrow> {
    super::element::by_class_name(cx, this, classes)
}

/// Spec `createElement`. The two document-dependent rules:
///
/// * the name is ASCII-lowercased **only** in an HTML document, and
/// * the namespace is HTML only for an HTML document or an XHTML content type;
///   in a plain XML document (`new Document()`) it is **null**.
///
/// So `xmlDoc.createElement("DIV")` keeps its case and gets the `Element`
/// prototype, while `document.createElement("DIV")` is an `HTMLDivElement`.
pub(crate) fn create_element(
    cx: &BindCx<'_>,
    this: NodeId,
    local: String,
    _options: JsValue,
) -> Result<NodeId, JsThrow> {
    validate(cx, NameKind::Element, &local)?;
    let (is_html_document, html_namespace) = {
        let dom = cx.state.dom.borrow();
        let is_html = dom.is_html_document(this);
        let xhtml = dom
            .document_data(this)
            .is_some_and(|d| d.content_type == "application/xhtml+xml");
        (is_html, is_html || xhtml)
    };
    let local = if is_html_document {
        LocalName::from(local.to_ascii_lowercase())
    } else {
        LocalName::from(local)
    };
    let name = if html_namespace {
        html_name(local.clone())
    } else {
        QualName::new(None, Namespace::from(""), local.clone())
    };
    let element = {
        let mut dom = cx.state.dom.borrow_mut();
        let element = dom.create_element_in(this, name, Vec::new());
        if html_namespace {
            if &*local == "template" {
                dom.ensure_template_contents(element);
            } else if &*local == "script" {
                dom.set_script_force_async(element, true);
            }
        }
        element
    };
    // Spec: create a custom element with the synchronous flag — if the name is
    // defined, run its constructor now rather than deferring to the reaction
    // queue. Only a document with a browsing context has definitions to look
    // up, so a second document never upgrades (and never strands a strong
    // wrapper in `custom_wrappers` keyed by a node that document outlives).
    if is_page_document(cx, this) {
        crate::upgrade_element(cx, element);
    }
    Ok(element)
}

pub(crate) fn create_element_ns(
    cx: &BindCx<'_>,
    this: NodeId,
    namespace: Option<String>,
    qualified: String,
) -> Result<NodeId, JsThrow> {
    let (prefix, local) =
        validate_and_extract(cx, NameKind::Element, namespace.as_deref(), &qualified)?;
    let ns = namespace.filter(|ns| !ns.is_empty()).unwrap_or_default();
    let name = QualName::new(
        prefix.map(Prefix::from),
        Namespace::from(ns),
        LocalName::from(local),
    );
    let (element, is_html) = {
        let mut dom = cx.state.dom.borrow_mut();
        let element = dom.create_element_in(this, name, Vec::new());
        let is_html = dom
            .node(element)
            .as_element()
            .is_some_and(|el| el.is_html_element());
        if is_html
            && dom
                .node(element)
                .as_element()
                .is_some_and(|el| &*el.name.local == "script")
        {
            dom.set_script_force_async(element, true);
        }
        (element, is_html)
    };
    // Spec: create an element with the synchronous custom elements flag set, so
    // a defined custom element in the HTML namespace runs its constructor now
    // rather than deferring to the reaction queue. Only HTML-namespace elements
    // can be custom, and only a document with a browsing context has
    // definitions to find.
    if is_html && is_page_document(cx, this) {
        crate::upgrade_element(cx, element);
    }
    Ok(element)
}

pub(crate) fn create_document_fragment(cx: &BindCx<'_>, this: NodeId) -> Result<NodeId, JsThrow> {
    Ok(cx.state.dom.borrow_mut().create_document_fragment_in(this))
}

pub(crate) fn create_text_node(
    cx: &BindCx<'_>,
    this: NodeId,
    data: String,
) -> Result<NodeId, JsThrow> {
    Ok(cx.state.dom.borrow_mut().create_text_in(this, data.into()))
}

/// Spec `createCDATASection`: `NotSupportedError` in an HTML document (a
/// CDATA section cannot occur in HTML), `InvalidCharacterError` if the data
/// would close the section early.
pub(crate) fn create_cdata_section(
    cx: &BindCx<'_>,
    this: NodeId,
    data: String,
) -> Result<NodeId, JsThrow> {
    if cx.state.dom.borrow().is_html_document(this) {
        return Err(cx.dom_throw(
            DomExceptionKind::NotSupportedError,
            "createCDATASection on an HTML document",
        ));
    }
    if data.contains("]]>") {
        return Err(cx.dom_throw(
            DomExceptionKind::InvalidCharacterError,
            "CDATA section data must not contain \"]]>\"",
        ));
    }
    Ok(cx
        .state
        .dom
        .borrow_mut()
        .create_cdata_section_in(this, data.into()))
}

pub(crate) fn create_comment(
    cx: &BindCx<'_>,
    this: NodeId,
    data: String,
) -> Result<NodeId, JsThrow> {
    Ok(cx
        .state
        .dom
        .borrow_mut()
        .create_comment_in(this, data.into()))
}

pub(crate) fn create_processing_instruction(
    cx: &BindCx<'_>,
    this: NodeId,
    target: String,
    data: String,
) -> Result<NodeId, JsThrow> {
    // The one entry point still held to the strict XML `Name` production.
    validate_xml_name(cx, &target)?;
    if data.contains("?>") {
        return Err(cx.dom_throw(
            DomExceptionKind::InvalidCharacterError,
            "processing instruction data must not contain \"?>\"",
        ));
    }
    Ok(cx
        .state
        .dom
        .borrow_mut()
        .create_processing_instruction_in(this, target.into(), data.into()))
}

/// Spec `importNode`: clone `node` **into this document**, leaving the source
/// where it is. A Document or a ShadowRoot cannot be imported.
pub(crate) fn import_node(
    cx: &BindCx<'_>,
    this: NodeId,
    node: NodeId,
    deep: bool,
) -> Result<NodeId, JsThrow> {
    let mut dom = cx.state.dom.borrow_mut();
    if dom.is_shadow_root(node) {
        return Err(cx.dom_throw(
            DomExceptionKind::NotSupportedError,
            "cannot import a ShadowRoot",
        ));
    }
    dom.clone_subtree_into(node, deep, this)
        .map_err(|e| cx.dom_exception(e))
}

/// Spec `adoptNode`: move `node` into this document, detaching it from its old
/// parent. No longer "just removal" — the node's whole subtree changes node
/// document, and its owner pin moves with it.
pub(crate) fn adopt_node(cx: &BindCx<'_>, this: NodeId, node: NodeId) -> Result<NodeId, JsThrow> {
    let mut dom = cx.state.dom.borrow_mut();
    if dom.node(node).data().kind() == NodeKind::Document {
        return Err(cx.dom_throw(
            DomExceptionKind::NotSupportedError,
            "cannot adopt a Document",
        ));
    }
    if dom.is_shadow_root(node) {
        return Err(cx.dom_throw(
            DomExceptionKind::HierarchyRequestError,
            "cannot adopt a ShadowRoot",
        ));
    }
    dom.adopt(node, this);
    Ok(node)
}

pub(crate) fn create_event(
    cx: &BindCx<'_>,
    _this: NodeId,
    interface: String,
) -> Result<JsValue, JsThrow> {
    // DOM's `createEvent` table, restricted to the interfaces this engine has.
    // The legacy plural aliases are part of it — `"MouseEvents"` is what every
    // pre-constructor test and library passes, and it is the only spelling some
    // of them know.
    let lowered = interface.to_ascii_lowercase();
    let (iface, ui) = match lowered.as_str() {
        "event" | "events" | "htmlevents" | "svgevents" => ("Event", None),
        // In the table and implemented (ADR-0035 D4). It carries a message
        // payload rather than a UI one, so it is built below.
        "messageevent" => ("MessageEvent", None),
        "customevent" => ("CustomEvent", None),
        "uievent" | "uievents" => ("UIEvent", Some(UiKind::Plain)),
        "mouseevent" | "mouseevents" => ("MouseEvent", Some(UiKind::Mouse(Box::default()))),
        "keyboardevent" => ("KeyboardEvent", Some(UiKind::Keyboard(Box::default()))),
        "focusevent" => ("FocusEvent", Some(UiKind::Focus { related: None })),
        // The spec maps `"textevent"` to CompositionEvent, not to a `TextEvent`
        // interface — there is none.
        "compositionevent" | "textevent" => (
            "CompositionEvent",
            Some(UiKind::Composition {
                data: String::new(),
            }),
        ),
        // `ProgressEvent` is deliberately **not** here. It exists as an
        // interface, but DOM's `createEvent` table is a closed legacy list and
        // WPT asserts that every event interface outside it throws — including
        // this one by name (`Document-createEvent.https.html`). Adding it would
        // trade a passing conformance test for a constructor that
        // `new ProgressEvent()` already provides (ADR-0024).
        _ => {
            return Err(cx.dom_throw(
                DomExceptionKind::NotSupportedError,
                "unsupported event interface",
            ));
        }
    };
    let mut data = EventData::uninitialized();
    data.time_stamp = cx.now_ms();
    // A `createEvent` event is uninitialized but *not* payload-less: its
    // getters must answer their defaults before `initUIEvent` is called, and a
    // missing payload would make them throw instead.
    if let Some(kind) = ui {
        data.ui = Some(Box::new(UiPayload::new(kind)));
    }
    if iface == "MessageEvent" {
        data.message = Some(Box::new(crate::events::MessagePayload {
            origin: String::new(),
            source: None,
            last_event_id: String::new(),
        }));
    }
    let (value, _) = cx.new_event_object(iface, data)?;
    Ok(value)
}

// === HTML additions ===

/// The `Window`, but only for the document that *has* a browsing context.
pub(crate) fn default_view(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    if is_page_document(cx, this) {
        return cx.window_to_js(cx.state.frame.frame());
    }
    match cx.state.frame.global.frame_of_document(this) {
        Some(frame) => cx.window_to_js(frame.frame()),
        None => Ok(JsValue::Null),
    }
}

pub(crate) fn current_script(cx: &BindCx<'_>, this: NodeId) -> Result<Option<NodeId>, JsThrow> {
    if !is_page_document(cx, this) {
        // No script ever runs in a document without a browsing context.
        return Ok(None);
    }
    Ok(cx.state.frame.current_script.get())
}

fn title_element(cx: &BindCx<'_>, document: NodeId) -> Option<NodeId> {
    let dom = cx.state.dom.borrow();
    dom.inclusive_descendants(document).find(|&id| {
        dom.node(id)
            .as_element()
            .is_some_and(|el| el.is_html_element() && &*el.name.local == "title")
    })
}

pub(crate) fn title(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    let Some(title) = title_element(cx, this) else {
        return Ok(String::new());
    };
    let text = cx.state.dom.borrow().text_content(title);
    // Spec: strip and collapse ASCII whitespace.
    Ok(text.split_ascii_whitespace().collect::<Vec<_>>().join(" "))
}

pub(crate) fn set_title(cx: &BindCx<'_>, this: NodeId, value: String) -> Result<(), JsThrow> {
    let title = match title_element(cx, this) {
        Some(title) => title,
        None => {
            // Create <title> in <head> when a head exists; otherwise no-op.
            let Some(head) = head(cx, this)? else {
                return Ok(());
            };
            let mut dom = cx.state.dom.borrow_mut();
            let title =
                dom.create_element_in(this, html_name(LocalName::from("title")), Vec::new());
            dom.append_child(head, title)
                .map_err(|e| cx.dom_exception(e))?;
            title
        }
    };
    super::node::replace_all_with_text(cx, title, &value)
}

pub(crate) fn html_child_of_root(
    cx: &BindCx<'_>,
    document: NodeId,
    names: &[&str],
) -> Option<NodeId> {
    html_child_of_root_in(&cx.state.dom.borrow(), document, names)
}

/// The first HTML child of `document`'s root element named one of `names`:
/// `["body", "frameset"]` is "the body element", the one definition both
/// `document.body` and the CSSOM-View scroll members use.
pub(crate) fn html_child_of_root_in(
    dom: &oxidepage_dom::DomTree,
    document: NodeId,
    names: &[&str],
) -> Option<NodeId> {
    let root = dom.document_element_of(document)?;
    dom.children(root).find(|&c| {
        dom.node(c)
            .as_element()
            .is_some_and(|el| el.is_html_element() && names.contains(&&*el.name.local))
    })
}

pub(crate) fn body(cx: &BindCx<'_>, this: NodeId) -> Result<Option<NodeId>, JsThrow> {
    Ok(html_child_of_root(cx, this, &["body", "frameset"]))
}

/// `document.hasFocus()`. Always `true` for the rendered document: there is one
/// browsing context and it is never backgrounded. A second document (from
/// `DOMParser`/`createHTMLDocument`) has no browsing context and reports
/// `false`, which is what makes the answer honest rather than a constant.
pub(crate) fn has_focus(cx: &BindCx<'_>, this: NodeId) -> Result<bool, JsThrow> {
    Ok(is_page_document(cx, this))
}

pub(crate) fn head(cx: &BindCx<'_>, this: NodeId) -> Result<Option<NodeId>, JsThrow> {
    Ok(html_child_of_root(cx, this, &["head"]))
}

// === CSSOM-View geometry (Phase 5) ===

/// Hit testing is a property of the viewport. A second document has none, so
/// these return empty **without flushing layout** — reflowing the page for a
/// document that is not in it would be wrong and expensive.
pub(crate) fn element_from_point(
    cx: &BindCx<'_>,
    this: NodeId,
    x: f64,
    y: f64,
) -> Result<Option<NodeId>, JsThrow> {
    if !is_page_document(cx, this) {
        return Ok(None);
    }
    Ok(crate::imp::geometry_support::flush_layout(
        cx,
        this,
        |dom, layout| layout.element_from_point(dom, x as f32, y as f32),
    ))
}

pub(crate) fn elements_from_point(
    cx: &BindCx<'_>,
    this: NodeId,
    x: f64,
    y: f64,
) -> Result<JsValue, JsThrow> {
    if !is_page_document(cx, this) {
        return cx
            .scope
            .new_array(&[])
            .map(JsValue::Object)
            .map_err(JsThrow::from);
    }
    let hits = crate::imp::geometry_support::flush_layout(cx, this, |dom, layout| {
        layout.elements_from_point(dom, x as f32, y as f32)
    });
    let wrapped = hits
        .into_iter()
        .map(|node| cx.node_to_js(node))
        .collect::<Result<Vec<JsValue>, JsThrow>>()?;
    cx.scope
        .new_array(&wrapped)
        .map(JsValue::Object)
        .map_err(JsThrow::from)
}

/// `document.scrollingElement`. Standards mode: always the document element.
/// Quirks mode: the body element, unless it is "potentially scrollable"
/// (CSSOM-View: both it and the root have a non-`visible` overflow, so the
/// body scrolls itself rather than the viewport), and then `null`. The same
/// test decides what the body's own scroll members address
/// (`geometry_support::scroll_target`), so the two cannot disagree.
///
/// Any rendered document answers, not only this realm's: `iframe.
/// contentDocument.scrollingElement` asks about the frame's viewport, and the
/// layout flush below already routes to the frame that renders `this`.
pub(crate) fn scrolling_element(cx: &BindCx<'_>, this: NodeId) -> Result<Option<NodeId>, JsThrow> {
    if cx.state.frame.global.frame_of_document(this).is_none() {
        // No viewport, and layout must not be flushed for a document outside it.
        return Ok(None);
    }
    if cx.state.dom.borrow().quirks_mode_of(this) != QuirksMode::Quirks {
        return Ok(cx.state.dom.borrow().document_element_of(this));
    }
    let Some(body) = html_child_of_root(cx, this, &["body", "frameset"]) else {
        return Ok(None);
    };
    let potentially_scrollable =
        crate::imp::geometry_support::flush_layout(cx, this, |dom, layout| {
            crate::imp::geometry_support::body_is_potentially_scrollable(dom, layout, body)
        });
    Ok((!potentially_scrollable).then_some(body))
}

/// `[SameObject] readonly attribute any fonts;` (CSS Font Loading). The page
/// document's `FontFaceSet` is the engine's one real font state, cached in a
/// `WorldState` cell so `document.fonts === document.fonts` holds.
///
/// A second document gets its own `[SameObject]` wrapper (so identity still
/// holds per document) over that same state — font loading is a property of
/// the browsing context this document does not have. Documented in ADR-0017
/// rather than faked as a separate, always-empty set.
pub(crate) fn fonts(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    if !is_page_document(cx, this) {
        return cx.same_object(this, "fonts", |cx| cx.new_font_face_set());
    }
    if let Some(cached) = cx.state.font_face_set_js.borrow().clone() {
        return Ok(cached);
    }
    let value = cx.new_font_face_set()?;
    *cx.state.font_face_set_js.borrow_mut() = Some(value.clone());
    Ok(value)
}

pub(crate) fn adopted_style_sheets(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    super::shadow_root::adopted_sheets_get(cx, this)
}

pub(crate) fn set_adopted_style_sheets(
    cx: &BindCx<'_>,
    this: NodeId,
    value: JsValue,
) -> Result<(), JsThrow> {
    super::shadow_root::adopted_sheets_set(cx, this, value)
}
