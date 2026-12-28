//! JS bindings: DOM ↔ JavaScript glue (design doc §5.3).
//!
//! - [`install`] wires a realm: bootstrap script (DOMException, wrapper
//!   cache, collection proxies), generated interface registration
//!   ([`generated`]), and the global scope (window/document/console/timers).
//! - [`microtask_checkpoint`] drains promise jobs and delivers
//!   `MutationObserver` records; the page event loop calls it after every
//!   task and every callback into JS.
//! - [`process_finalized`] consumes GC'd wrapper notifications, maintaining
//!   the pin contract: unpinned detached trees are freed.

mod clone;
mod collections;
pub mod console;
mod cssdata;
mod customreg;
pub mod cx;
pub mod dialog;
mod engine_scripts;
pub mod errors;
pub mod events;
mod filedata;
mod generated;
pub mod group;
mod handlers;
pub mod imp;
#[cfg(feature = "intl")]
mod intl;
mod netdata;
mod origin;
pub mod preview;
pub mod remote;
mod script;
pub mod state;
pub mod storage;
pub mod window_open;
pub mod windowless;
pub mod worker;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use oxidepage_js::{HostCall, JsError, JsObject, JsRealm, JsScope, JsThrow, JsValue, PropertyDef};
use oxidepage_net::{
    Credentials, NetEvent, NetRequest, RedirectChain, RequestMode, ResourceType, ResponseType,
};
use oxidepage_style::Viewport;

pub use clone::SerializedValue;
pub use console::{ConsoleLevel, ConsoleMessage, ScriptError, ScriptErrorKind};
pub use cx::BindCx;
pub use dialog::{DialogEvent, DialogHandler, DialogKind, DialogRequest, DialogResponse};
pub use errors::{eval_script, notify_rejections, report_exception, report_script_exception};
pub use events::{
    EventTargetKey, Modifiers, deliver_message, dispatch_event, dispatch_event_in_this_world,
    dispatch_event_with, fire_animation_event, fire_due_event, fire_pop_state, fire_simple_event,
    hears_animation_iterations,
};
pub use filedata::FileInput;
pub use group::RealmGroup;
pub use imp::focus::focus_automatically;
pub use imp::geometry_support::fit_frame_viewport;
pub use imp::input_synth::{
    KeyEventKind, KeyInput, MouseEventKind, MouseInput, WheelInput,
    dispatch_key as imp_dispatch_key, dispatch_mouse as imp_dispatch_mouse,
    dispatch_wheel as imp_dispatch_wheel, insert_text as imp_insert_text, resolve_input_frame,
};
pub use imp::interaction::fire_trusted_event;
pub use imp::keys::key_for_code;
pub use origin::DocumentOrigin;
pub use preview::{
    PREVIEW_MAX_DEPTH, PREVIEW_MAX_ENTRIES, PREVIEW_MAX_NODES, PREVIEW_MAX_STRING, ValuePreview,
    format_message, render as render_preview, render_top as render_preview_top,
};
pub use script::{
    PreparedScript, PreparedSource, ScriptKind, is_javascript_mime_type, prepare_script,
};
pub use state::{
    BindingCall, FrameHost, FrameShared, GlobalKind, HostHooks, InitScript, MAIN_WORLD,
    MAX_HISTORY_ENTRIES, NavigationBody, NavigatorData, PageGlobal, PendingMessage,
    PendingNavigation, ReadyState, Sandbox, ScreenData, SessionHistory, TimingMilestone,
    WorldEnter, WorldId, WorldState,
};
pub use storage::{
    MAX_STORAGE_ORIGINS, PrivateStorageAreas, QuotaExceeded, STORAGE_QUOTA_BYTES, SharedStorage,
    StorageArea, StorageAreaKind, StorageNotification, StorageSubscriber, evict_unreferenced_areas,
};
pub use window_open::{OpenWindowRequest, OpenedWindow, WindowOp, target_is_current};
pub use worker::{
    ImportedScript, MessageQueueFull, WorkerHost, WorkerId, WorkerRequest, WorkerScope,
    WorkerScopeHost, WorkerType, deliver_from_worker, deliver_to_worker, deliver_worker_error,
    deliver_worker_failure, forget_worker, install_worker,
};

use netdata::{HeadersData, PendingNet, PendingResponse, ResponseData};
use state::{AbortSignalData, HostData, JsRefs, TAG_NODE, TAG_SLAB};

fn engine_error(throw: JsThrow) -> JsError {
    match throw {
        JsThrow::Type(m) | JsThrow::Range(m) => JsError::Engine(m),
        JsThrow::Host { name, message, .. } => JsError::Engine(format!("{name}: {message}")),
        JsThrow::Value(_) => JsError::Engine("exception during bindings install".into()),
        JsThrow::Interrupt => JsError::Engine("interrupted during bindings install".into()),
    }
}

/// Installs the full bindings surface into `realm` over `dom`.
///
/// The returned [`WorldState`] is also installed as the realm's host state;
/// the embedder must drop its own strong reference before the realm.
pub fn install<R: JsRealm>(
    realm: &R,
    dom: Rc<std::cell::RefCell<oxidepage_dom::DomTree>>,
    hooks: Rc<dyn HostHooks>,
    viewport: Viewport,
) -> Result<Rc<WorldState>, JsError> {
    install_with_profiles(
        realm,
        dom,
        hooks,
        viewport,
        NavigatorData::default(),
        ScreenData::from_viewport(viewport),
    )
}

/// Installs bindings with an embedder-provided immutable Navigator profile.
pub fn install_with_navigator<R: JsRealm>(
    realm: &R,
    dom: Rc<std::cell::RefCell<oxidepage_dom::DomTree>>,
    hooks: Rc<dyn HostHooks>,
    viewport: Viewport,
    navigator: NavigatorData,
) -> Result<Rc<WorldState>, JsError> {
    install_with_profiles(
        realm,
        dom,
        hooks,
        viewport,
        navigator,
        ScreenData::from_viewport(viewport),
    )
}

/// Installs bindings with embedder-provided immutable Navigator and Screen
/// profiles, creating the page and its main world in one step.
///
/// The two halves are [`install_frame`] and [`install_world`]; this is the
/// single-world shorthand every direct embedder and most tests use.
pub fn install_with_profiles<R: JsRealm>(
    realm: &R,
    dom: Rc<std::cell::RefCell<oxidepage_dom::DomTree>>,
    hooks: Rc<dyn HostHooks>,
    viewport: Viewport,
    navigator: NavigatorData,
    screen: ScreenData,
) -> Result<Rc<WorldState>, JsError> {
    let document = dom.borrow().document();
    let page = install_frame(
        crate::state::PageGlobal::new(),
        oxidepage_base::MAIN_FRAME,
        document,
        dom,
        hooks,
        viewport,
        navigator,
        screen,
    );
    install_world(
        realm,
        &page,
        crate::state::MAIN_WORLD,
        "",
        RealmGroup::new(),
    )
}

/// Creates one browsing context's bindings state (ADR-0033 D3, ADR-0035 D2).
///
/// One per frame. Every world of that frame is then installed over it with
/// [`install_world`], which is what gives N globals one shared DOM, style
/// engine and layout tree.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn install_frame(
    global: Rc<crate::state::PageGlobal>,
    frame: oxidepage_base::FrameId,
    document: oxidepage_base::NodeId,
    dom: Rc<std::cell::RefCell<oxidepage_dom::DomTree>>,
    hooks: Rc<dyn HostHooks>,
    viewport: Viewport,
    navigator: NavigatorData,
    screen: ScreenData,
) -> Rc<crate::state::FrameShared> {
    crate::state::FrameShared::new(
        global, frame, document, dom, hooks, viewport, navigator, screen,
    )
}

/// Installs one world's globals into `realm` over shared page state.
///
/// `name` is `""` for the main world. An isolated world gets the same
/// interfaces, prototypes and globals — its own copies of all of them, since it
/// is a whole separate `Runtime` (ADR-0033 D1) — with exactly one deliberate
/// omission: `customElements` is **not installed**, because a definition's
/// constructor is a main-world function that no other world could ever invoke
/// (D8, and P6 "absent beats fake").
///
/// `group` is that of the worlds `realm` shares its runtime with, a new one if
/// there are none.
pub fn install_world<R: JsRealm>(
    realm: &R,
    page: &Rc<crate::state::FrameShared>,
    id: crate::state::WorldId,
    name: &str,
    group: Rc<RealmGroup>,
) -> Result<Rc<WorldState>, JsError> {
    let state = WorldState::new(Rc::clone(page), id, name.to_owned(), group);
    install_realm(realm, state, |cx| {
        generated::register_interfaces(cx, GlobalKind::Window)?;
        if cx.state.hooks.worker_host().is_none() {
            // Nothing could run one, and feature detection must say so (P6).
            cx.delete_property(&cx.with_global()?, "Worker")?;
        }
        install_value_iterators(cx)?;
        install_window(cx)?;
        // Native helper functions the late globals build on (randomness for
        // `crypto`, same-origin URL updates for `history`). Installed before
        // `installLateGlobals`, which captures and deletes them.
        install_native_helpers(cx)?;
        // `localStorage`/`sessionStorage`, before `installLateGlobals` wraps
        // each in the `Proxy` that gives it its named-property surface.
        install_storage(cx)?;
        // Globals that need the generated classes and other globals in place
        // (`AbortSignal.abort`/`timeout`, `performance` entries).
        install_late_globals(cx)
    })
}

/// What every realm goes through whatever its global object is: the state and
/// the bootstrap first, then `install_globals`, then the page-wide records.
fn install_realm<R: JsRealm>(
    realm: &R,
    state: Rc<WorldState>,
    install_globals: impl FnOnce(&BindCx<'_>) -> Result<(), JsThrow>,
) -> Result<Rc<WorldState>, JsError> {
    realm.set_state(Rc::clone(&state) as Rc<dyn std::any::Any>);
    // Weak: the realm holds the state, which holds values of the realm.
    let told = Rc::downgrade(&state);
    realm.set_rejection_tracker(Some(Box::new(move |rejection| {
        if let Some(state) = told.upgrade() {
            state.rejections.note(rejection, &state.group.muted);
        }
    })));
    realm.with_scope(|scope| -> Result<(), JsError> {
        install_bootstrap(scope, &state)?;
        let cx = BindCx {
            scope,
            state: Rc::clone(&state),
        };
        install_globals(&cx).map_err(engine_error)
    })?;
    let page = &state.frame;
    page.worlds.borrow_mut().push(state.id);
    // A fresh world holds no wrapper, so it needs none of the log's history —
    // and starting it at 0 would pin every entry until its first drain, since
    // the log is trimmed below the *minimum* live cursor.
    page.global
        .set_conn_cursor(state.id, page.global.connectivity_seq.get());
    Ok(state)
}

fn install_bootstrap(scope: &dyn JsScope, state: &Rc<WorldState>) -> Result<(), JsError> {
    let bootstrap = engine_scripts::BOOTSTRAP.run(scope)?;
    let natives = clone::bootstrap_natives(scope)?;
    // Whoever made it may go first, so each world keeps it by a reference of
    // its own.
    let kin = state.group.members().iter().find_map(|member| {
        let js = member.js.borrow();
        js.as_ref().map(|js| js.kin.clone())
    });
    let kin = kin.map_or(Ok(JsValue::Undefined), |kin| scope.own(&kin))?;
    let helpers = scope.call(&bootstrap, &JsValue::Undefined, &[natives, kin])?;
    let JsValue::Object(helpers) = helpers else {
        return Err(JsError::Engine(
            "bootstrap script did not return an object".into(),
        ));
    };
    let get = |name: &str| scope.get(&helpers, name);

    // Seed the `styleProxy` property map: every supported CSS property name in
    // both its dashed and camelCase (IDL-attribute) forms, mapped to the dashed
    // name `getPropertyValue`/`setProperty` expect. Built once, shared by all
    // `CSSStyleDeclaration` proxies. A worker has none.
    if state.global_kind() == GlobalKind::Window {
        let init = get("initStyleProps")?;
        let mut pairs: Vec<JsValue> = Vec::new();
        for css in oxidepage_style::supported_property_names() {
            // Dashed (the property name itself), camel-cased, and — for
            // `-webkit-` properties — the extra lowercase-first webkit form.
            let mut keys = vec![css.to_owned(), oxidepage_style::css_to_idl_attribute(css)];
            keys.extend(oxidepage_style::webkit_idl_attribute(css));
            for key in keys {
                let pair =
                    scope.new_array(&[JsValue::String(key), JsValue::String(css.to_owned())])?;
                pairs.push(JsValue::Object(pair));
            }
        }
        let pairs = scope.new_array(&pairs)?;
        scope.call(&init, &JsValue::Undefined, &[JsValue::Object(pairs)])?;
    }

    let JsValue::Object(object_prototype) = get("objectPrototype")? else {
        return Err(JsError::Engine(
            "bootstrap did not expose Object.prototype".into(),
        ));
    };

    let native = |name, f| scope.new_function(name, 1, cx::native(f));
    *state.js.borrow_mut() = Some(JsRefs {
        global: scope.global(),
        kin: get("kin")?,
        wrapper_map: get("wrapperMap")?,
        cache_get: get("cacheGet")?,
        cache_set: get("cacheSet")?,
        new_weak_ref: get("newWeakRef")?,
        deref_weak_ref: get("derefWeakRef")?,
        give_to_hold: get("giveToHold")?,
        collection_proxy: get("collectionProxy")?,
        window_proxy: {
            let reach = native("reach", imp::window_proxy::reach_glue)?;
            let child = native("child", imp::window_proxy::child_glue)?;
            scope.call(
                &get("windowProxies")?,
                &JsValue::Undefined,
                &[JsValue::Object(reach), JsValue::Object(child)],
            )?
        },
        install_iterable: get("installIterable")?,
        install_value_iterator: get("installValueIterator")?,
        adopted_sheets_proxy: get("adoptedSheetsProxy")?,
        set_to_string_tag: get("setToStringTag")?,
        set_unscopables: get("setUnscopables")?,
        make_dom_exception: get("makeDomException")?,
        serialize: get("serialize")?,
        detach: get("detach")?,
        deserialize: get("deserialize")?,
        transfer_of: get("transferOf")?,
        throw_value: get("throwValue")?,
        when_rejected: get("whenRejected")?,
        report_error: JsValue::Object(native("reportError", |cx, call| {
            cx.report_thrown(&call.arg(0));
            Ok(JsValue::Undefined)
        })?),
        queue_callback: get("queueCallback")?,
        report_callback: JsValue::Object(native("reportCallback", |cx, call| {
            cx.report_thrown_by_callback(&call.arg(0));
            Ok(JsValue::Undefined)
        })?),
        add_told: get("addTold")?,
        take_told: get("takeTold")?,
        format_last_modified: get("formatLastModified")?,
        json_parse: get("jsonParse")?,
        make_promise: get("makePromise")?,
        resolved_promise: get("resolvedPromise")?,
        record_pairs: get("recordPairs")?,
        install_params_iterable: get("installParamsIterable")?,
        freeze: get("freeze")?,
        blob_parts: get("blobParts")?,
        buffer_source: get("bufferSource")?,
        is_readable_stream: get("isReadableStream")?,
        style_proxy: get("styleProxy")?,
        dataset_proxy: get("datasetProxy")?,
        delete_property: get("deleteProperty")?,
        object_prototype,
        ce_construct: get("ceConstruct")?,
        install_late_globals: get("installLateGlobals")?,
        new_storage_event: get("newStorageEvent")?,
        set_storage_keys: get("setStorageKeys")?,
        performance_notification: get("performanceNotification")?,
        enqueue_microtask: get("enqueueMicrotask")?,
        mutation_notify: JsValue::Object(scope.new_function(
            "notifyMutationObservers",
            0,
            cx::native(mutation_notify_glue),
        )?),
    });
    Ok(())
}

/// Installs `localStorage` and `sessionStorage` as real `Storage` instances
/// (ADR-0027 D13).
///
/// The area comes from the embedder, keyed by the document's origin — which is
/// how every page of one browsing context at one origin ends up sharing one
/// `localStorage`. `bootstrap.js` then wraps each of these in the `Proxy` that
/// provides the named-property surface.
fn install_storage(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let global = {
        let js = cx.state.js.borrow();
        js.as_ref().expect("bootstrap installed").global.clone()
    };
    install_storage_keys_helper(cx)?;
    let origin = cx.state.frame.storage_key();
    for kind in [StorageAreaKind::Local, StorageAreaKind::Session] {
        let handle = Rc::new(storage::StorageHandle::new(
            cx.state.hooks.storage(kind, &origin),
            origin.clone(),
            kind,
            cx.state.frame.storage_subscriber(),
        ));
        let value = cx.new_storage(handle)?;
        cx.scope
            .define_property(
                &global,
                kind.global_name(),
                PropertyDef::Value {
                    value: &value,
                    writable: false,
                    enumerable: true,
                    // The bootstrap replaces this with a `Proxy` over it.
                    configurable: true,
                },
            )
            .map_err(JsThrow::from)?;
    }
    Ok(())
}

/// Gives the storage proxy's `ownKeys` trap a native one-pass key lister.
///
/// A captured function, never a property: the trap needs the whole key list at
/// once. Called once per realm, from `install_storage`.
fn install_storage_keys_helper(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let setter = {
        let js = cx.state.js.borrow();
        js.as_ref()
            .map(|refs| refs.set_storage_keys.clone())
            .ok_or_else(|| JsThrow::Type("bootstrap not installed".into()))?
    };
    let lister = cx
        .scope
        .new_function("storageKeys", 1, cx::native(storage_keys_glue))
        .map_err(JsThrow::from)?;
    cx.scope
        .call(&setter, &JsValue::Undefined, &[JsValue::Object(lister)])
        .map_err(JsThrow::from)?;
    Ok(())
}

fn storage_keys_glue(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let this = call.args.first().unwrap_or(&JsValue::Undefined);
    let handle = cx.this_storage(this)?;
    let keys = handle.keys();
    let values: Vec<JsValue> = keys.iter().cloned().map(JsValue::String).collect();
    Ok(JsValue::Object(
        cx.scope.new_array(&values).map_err(JsThrow::from)?,
    ))
}

/// Fires a `storage` event at the `Window` (ADR-0027 D13).
///
/// Called when a *sibling* document of the same browsing context and origin
/// wrote — never for this document's own write, which the area's subscriber id
/// filters out before the notification ever reaches here (HTML fires at the
/// *other* documents).
///
/// `StorageEvent` is a `bootstrap.js` class rather than a generated interface,
/// so the event is minted through a captured reference to its constructor and
/// then dispatched like any other engine-generated event.
pub fn dispatch_storage_event(
    cx: &BindCx<'_>,
    notification: &storage::StorageNotification,
) -> Result<(), JsThrow> {
    let (make_event, global) = {
        let js = cx.state.js.borrow();
        let js = js
            .as_ref()
            .ok_or_else(|| JsThrow::Type("bootstrap not installed".into()))?;
        (js.new_storage_event.clone(), js.global.clone())
    };

    let init = cx.scope.new_object().map_err(JsThrow::from)?;
    let text = |value: &Option<String>| match value {
        Some(value) => JsValue::String(value.clone()),
        None => JsValue::Null,
    };
    let set = |key: &str, value: JsValue| -> Result<(), JsThrow> {
        cx.scope.set(&init, key, &value).map_err(JsThrow::from)
    };
    set("key", text(&notification.key))?;
    set("oldValue", text(&notification.old_value))?;
    set("newValue", text(&notification.new_value))?;
    // The *writer's* URL, carried on the notification — HTML's
    // `StorageEvent.url` names the document whose storage changed, not the one
    // being told about it.
    set("url", JsValue::String(notification.url.clone()))?;
    // `storageArea` is *this* document's handle on the area, which is what a
    // listener compares against its own `localStorage`.
    let area = cx
        .scope
        .get(&global, notification.kind.global_name())
        .unwrap_or(JsValue::Null);
    set("storageArea", area)?;

    let event = cx
        .scope
        .call(&make_event, &JsValue::Undefined, &[JsValue::Object(init)])
        .map_err(JsThrow::from)?;
    let data = cx.this_event(&event)?;
    // Minting the event through the page-visible constructor runs the ordinary
    // `Event` path, which defaults `isTrusted` to false. Every other
    // engine-fired event sets it (`fire_simple_event`, `fire_pop_state`), and a
    // `storage` event the engine dispatched is as trusted as those are.
    data.borrow_mut().is_trusted = true;
    // Local: `Page::drain_storage_events` already calls this once per world,
    // and this event's members live on the wrapper `newStorageEvent` built.
    events::dispatch_event_in_this_world(cx, cx.window_key(), &data, Some(&event))?;
    // A Rust-driven dispatch at a task boundary: the JS stack is empty now, so
    // the checkpoint `invoke_listeners` skips per-listener happens here.
    microtask_checkpoint(cx);
    Ok(())
}

/// Runs the bootstrap's `installLateGlobals`, wiring globals that depend on the
/// generated interface classes or on other globals installed by `install_window`.
fn install_late_globals(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let helper = {
        let js = cx.state.js.borrow();
        js.as_ref()
            .map(|refs| refs.install_late_globals.clone())
            .ok_or_else(|| JsThrow::Type("bootstrap not installed".into()))?
    };
    let install_streams = engine_scripts::STREAMS
        .run(cx.scope)
        .map_err(JsThrow::from)?;
    let is_window = JsValue::Bool(cx.state.global_kind() == GlobalKind::Window);
    #[cfg(feature = "intl")]
    intl::install(cx.scope).map_err(JsThrow::from)?;
    cx.scope
        .call(&helper, &JsValue::Undefined, &[install_streams, is_window])
        .map_err(JsThrow::from)?;
    Ok(())
}

/// Installs the native helper functions the late globals (`installLateGlobals`)
/// build on: `__oxide_randomBytes` (entropy for `crypto`),
/// `__oxide_cssSupports` (stylo's evaluator behind `CSS.supports`) and
/// `__oxide_setDocumentUrl` (same-origin URL replacement for `history`). The
/// bootstrap captures these into locals and deletes them from the global, so
/// page script never sees the `__oxide_*` surface.
fn install_native_helpers(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let global = {
        let js = cx.state.js.borrow();
        js.as_ref().expect("bootstrap installed").global.clone()
    };

    // `__oxide_randomBytes(n)` → `[byte, …]` of `n` uniformly random bytes.
    // `crypto.getRandomValues`/`randomUUID` copy these into typed arrays JS-side,
    // so this never needs native typed-array access. Capped at the 65536-byte
    // `getRandomValues` quota.
    define_fn(cx, &global, "__oxide_randomBytes", 1, |cx, call| {
        let n = call.arg(0).as_number().unwrap_or(0.0);
        let n = if n.is_finite() { n as i64 } else { 0 };
        let n = n.clamp(0, 65536) as usize;
        let mut buf = vec![0u8; n];
        getrandom::fill(&mut buf)
            .map_err(|e| JsThrow::Type(format!("random source unavailable: {e}")))?;
        let items: Vec<JsValue> = buf.into_iter().map(|b| JsValue::Number(b as f64)).collect();
        Ok(JsValue::Object(
            cx.scope.new_array(&items).map_err(JsThrow::from)?,
        ))
    })?;

    // `__oxide_createObjectURL(blob)` and `__oxide_revokeObjectURL(url)` back
    // the `URL` statics (ADR-0042); the bootstrap defines those, because the
    // codegen emits no static operations.
    // `__oxide_resourceTimings(after)` feeds the resource timeline the
    // bootstrap's `performance` layer keeps (ADR-0044).
    define_fn(cx, &global, "__oxide_resourceTimings", 1, resource_timings)?;
    // The two ways the timeline asks for a `PerformanceObserver` delivery task
    // (ADR-0048): now, and whenever a fetch completes.
    define_fn(cx, &global, "__oxide_queuePerformanceTask", 0, |cx, _| {
        cx.state.performance.due.set(true);
        Ok(JsValue::Undefined)
    })?;
    define_fn(cx, &global, "__oxide_observeResources", 1, |cx, call| {
        let watching = matches!(call.arg(0), JsValue::Bool(true));
        cx.state.performance.watches_resources.set(watching);
        Ok(JsValue::Undefined)
    })?;
    define_fn(cx, &global, "__oxide_createObjectURL", 1, create_object_url)?;
    define_fn(cx, &global, "__oxide_revokeObjectURL", 1, revoke_object_url)?;

    if cx.state.global_kind() == GlobalKind::Worker {
        return Ok(());
    }
    // `__oxide_cssSupports(a, b)` backs `CSS.supports`. The bootstrap resolves
    // the WebIDL overload by argument count and stringifies both arguments, so
    // a `null` second argument here means the one-argument `conditionText`
    // form, never a value.
    define_fn(cx, &global, "__oxide_cssSupports", 2, |cx, call| {
        let first = cx.arg_dom_string(call, 0)?;
        let url = cx.doc_url();
        let supported = match call.arg(1) {
            JsValue::Null => oxidepage_style::cssom::supports_condition(&first, &url),
            value => {
                let value = cx.scope.coerce_string(&value).map_err(JsThrow::from)?;
                oxidepage_style::cssom::supports_declaration(&first, &value, &url)
            }
        };
        Ok(JsValue::Bool(supported))
    })?;

    Ok(())
}

/// WebIDL: an interface with an indexed property getter but no `iterable<>`
/// declaration still exposes `@@iterator` = %Array.prototype.values% (and
/// nothing else). Sites spread these (`[...element.attributes]` in Swiper).
///
/// **Every** such interface, not a chosen few — the rule is uniform and an
/// interface missing from this list is a spread that throws "value is not
/// iterable" for no reason a page author can see. `DOMRectList` was exactly
/// that: Puppeteer's `clickablePoint` is `[...element.getClientRects()]`, so
/// its absence made `page.click` and `page.type` fail while every other query
/// worked. `NodeList` and `DOMTokenList` are absent here because they declare
/// `iterable<>` and the codegen installs the full protocol for them.
fn install_value_iterators(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    for interface in [
        "NamedNodeMap",
        "HTMLCollection",
        "DOMRectList",
        // The one a worker has too (`worker::install_worker`).
        "FileList",
        "CSSStyleDeclaration",
        "StyleSheetList",
        "CSSRuleList",
        "PluginArray",
        "MimeTypeArray",
    ] {
        let proto = cx.interface_proto(interface)?;
        cx.install_value_iterator(&proto)?;
    }
    Ok(())
}

/// Global scope: window/self/document/location, EventTarget-ness of the
/// window, console, and timers.
fn install_window(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let global = {
        let js = cx.state.js.borrow();
        js.as_ref().expect("bootstrap installed").global.clone()
    };
    let global_value = JsValue::Object(global.clone());

    // The realm global is the Window object. Window.prototype already chains
    // through EventTarget.prototype, so event methods resolve through the
    // standard interface hierarchy.
    {
        let interfaces = cx.state.interfaces.borrow();
        if let Some(entry) = interfaces.get("Window") {
            cx.scope
                .set_prototype(&global, Some(&entry.proto))
                .map_err(JsThrow::from)?;
        }
    }
    cx.set_to_string_tag(&global, "Window")?;

    cx.scope
        .set(&global, "window", &global_value)
        .map_err(JsThrow::from)?;
    cx.scope
        .set(&global, "self", &global_value)
        .map_err(JsThrow::from)?;
    // `window.frames` is this context's own proxy, per HTML — it is the
    // *indexed* access on it that reaches children.
    cx.scope
        .set(&global, "frames", &global_value)
        .map_err(JsThrow::from)?;
    // `parent` and `top` walk the frame tree, so they are getters rather than
    // aliases for `window`: for the top-level context they still answer with
    // it, which is why the old aliasing was right while a page had one
    // context (ADR-0035 D4).
    cx.define_getter(&global, "parent", window_parent)?;
    cx.define_getter(&global, "top", window_top)?;
    cx.define_getter(&global, "length", window_length)?;
    cx.define_getter(&global, "frameElement", window_frame_element)?;
    // This engine tracks no opener. The bootstrap adds the setter.
    cx.define_getter(&global, "opener", |_, _| Ok(JsValue::Null))?;

    let navigator = cx.new_navigator()?;
    *cx.state.navigator_js.borrow_mut() = Some(navigator);
    for name in ["navigator", "clientInformation"] {
        cx.define_getter(&global, name, window_navigator)?;
    }

    let screen = cx.new_screen()?;
    *cx.state.screen_js.borrow_mut() = Some(screen);
    cx.define_getter(&global, "screen", window_screen)?;

    // **This frame's** document, not the top-level one (ADR-0035 D1). The
    // property is a non-configurable data value, so it cannot be re-pointed
    // later, and need not be: every document gets a window of its own
    // (ADR-0053). `document.open()` keeps the window *and* the node, because
    // the top-level document is always arena slot `(0, gen 1)`.
    let document = {
        let id = cx.state.frame.document();
        cx.node_to_js(id)?
    };
    cx.scope
        .define_property(
            &global,
            "document",
            PropertyDef::Value {
                value: &document,
                writable: false,
                enumerable: true,
                configurable: false,
            },
        )
        .map_err(JsThrow::from)?;

    // `document.cookie` (get/set through the page cookie jar; HttpOnly hidden).
    {
        let doc_proto = {
            let interfaces = cx.state.interfaces.borrow();
            interfaces.get("Document").map(|e| e.proto.clone())
        };
        if let Some(proto) = doc_proto {
            cx.define_accessor(&proto, "cookie", cookie_get, cookie_set)?;
        }
    }

    install_location(cx, &global)?;
    install_shared_globals(cx, &global)?;
    install_animation_frames(cx, &global)?;
    install_cssom(cx, &global)?;
    install_viewport(cx, &global)?;
    install_named_properties(cx)?;
    // Main world only (ADR-0033 D8). A definition's constructor is a main-world
    // function, so an isolated world's registry could never invoke it — and a
    // present-but-always-failing `customElements` is exactly the fake P6
    // forbids. Absent is detectable; feature detection works.
    if cx.state.is_main() {
        install_custom_elements(cx, &global)?;
    }
    Ok(())
}

/// What a document's global object and a worker's have in common: HTML's
/// `WindowOrWorkerGlobalScope`, plus the statics the codegen cannot express.
fn install_shared_globals(cx: &BindCx<'_>, global: &JsObject) -> Result<(), JsThrow> {
    let performance = cx.new_performance()?;
    *cx.state.performance_js.borrow_mut() = Some(performance);
    cx.define_getter(global, "performance", window_performance)?;
    cx.define_getter(global, "isSecureContext", |cx, _| {
        Ok(JsValue::Bool(cx.state.is_secure_context()))
    })?;
    cx.define_getter(global, "origin", |cx, _| {
        Ok(JsValue::String(cx.state.frame.origin()))
    })?;
    // It takes `Cross-Origin-Opener-Policy` and `-Embedder-Policy` to be
    // isolated, and neither is implemented.
    cx.define_getter(global, "crossOriginIsolated", |_, _| {
        Ok(JsValue::Bool(false))
    })?;
    define_fn(cx, global, "reportError", 1, |cx, call| {
        cx.require_args(call, 1, "reportError")?;
        cx.report_thrown(&call.arg(0));
        Ok(JsValue::Undefined)
    })?;
    define_fn(cx, global, "queueMicrotask", 1, |cx, call| {
        let callback = call.arg(0);
        if !cx.scope.is_function(&callback) {
            return Err(JsThrow::Type(
                "queueMicrotask: callback is not a function".into(),
            ));
        }
        let (queue, report) =
            cx.with_js(|js| (js.queue_callback.clone(), js.report_callback.clone()))?;
        cx.call_helper(&queue, &[callback, report])?;
        Ok(JsValue::Undefined)
    })?;
    install_console(cx, global)?;
    install_timers(cx, global)?;
    install_fetch(cx, global)?;
    install_url_statics(cx)?;
    install_dom_rect_statics(cx)?;
    install_pair_iteration(cx)
}

/// Installs `window.customElements` — a single `CustomElementRegistry` brand
/// object (its state lives in `WorldState::custom_elements`). Non-writable, like
/// `document`.
fn install_custom_elements(cx: &BindCx<'_>, global: &JsObject) -> Result<(), JsThrow> {
    let registry = cx.new_slab_object("CustomElementRegistry", HostData::CustomElementRegistry)?;
    cx.scope
        .define_property(
            global,
            "customElements",
            PropertyDef::Value {
                value: &registry,
                writable: false,
                enumerable: true,
                configurable: true,
            },
        )
        .map_err(JsThrow::from)?;
    Ok(())
}

/// Creates the HTML *named properties object* and splices it into the window's
/// prototype chain: `window` → `Window.prototype` → *named properties* →
/// `EventTarget.prototype`.
///
/// That position gives the spec's priority for free — an own property of the
/// window (`document`, `location`) shadows an element id that collides with it,
/// because own properties are found before the chain is walked — while
/// `Window.prototype instanceof EventTarget` still holds.
///
/// A plain object, deliberately: a `Proxy` here breaks bare-identifier
/// resolution. QuickJS resolves a global identifier with `[[Get]]` and never
/// consults a `has` trap on the chain, so an undeclared variable would silently
/// evaluate to `undefined` instead of throwing `ReferenceError`.
fn install_named_properties(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let event_target_proto = cx.interface_proto("EventTarget")?;
    let named_props = cx
        .scope
        .new_object_with_proto(Some(&event_target_proto))
        .map_err(JsThrow::from)?;

    let window_proto = cx.interface_proto("Window")?;
    cx.scope
        .set_prototype(&window_proto, Some(&named_props))
        .map_err(JsThrow::from)?;

    *cx.state.named_props.borrow_mut() = Some(named_props);
    // The document may already be parsed by the time bindings are installed.
    sync_named_properties(cx)
}

/// Brings the named properties object in step with the document's element ids.
///
/// Cheap to call: the tree's `id_version` is a `u64` cache key, so a document
/// whose ids did not change costs one comparison. Called at every host-call
/// boundary and on every entry into JS from the page's event loop, which
/// together cover both script-driven and parser-driven mutations.
pub fn sync_named_properties(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    // The child browsing contexts first: their names outrank element ids in
    // HTML's named-property order, and the id pass below needs to know which
    // names a frame has taken.
    sync_frame_properties(cx)?;
    let version = cx.state.dom.borrow().id_version();
    if cx.state.named_props_version.get() == Some(version) {
        return Ok(());
    }
    let Some(named_props) = cx.state.named_props.borrow().clone() else {
        return Ok(());
    };

    // Named properties are per browsing context, so the ids are this realm's
    // document's — not every rendered document's (ADR-0035 D1).
    let document = cx.state.frame.document();
    let taken: std::collections::HashSet<String> = cx
        .state
        .frame_props
        .borrow()
        .iter()
        .map(|(_, name)| name.clone())
        .collect();
    let wanted: std::collections::HashSet<String> = cx
        .state
        .dom
        .borrow()
        .id_names_in(document)
        // `<div id="">` carries an id atom but names nothing.
        .filter(|name| !name.is_empty())
        .map(|name| name.to_owned())
        // A child browsing context of the same name wins (HTML orders the
        // contexts before the ids), and its accessor already sits there.
        .filter(|name| !taken.contains(name))
        .collect();
    let (added, removed) = {
        let live = cx.state.named_prop_keys.borrow();
        let added: Vec<String> = wanted.difference(&live).cloned().collect();
        let removed: Vec<String> = live.difference(&wanted).cloned().collect();
        (added, removed)
    };

    for name in added {
        define_named_property(cx, &named_props, &name)?;
    }
    for name in removed {
        cx.delete_property(&named_props, &name)?;
    }

    *cx.state.named_prop_keys.borrow_mut() = wanted;
    cx.state.named_props_version.set(Some(version));
    Ok(())
}

/// Brings the window's *frame* properties in step with its child contexts:
/// `window[0]` / `window.frames[0]` by index, and `window.inner` /
/// `window.frames['inner']` by the context's name.
///
/// Without these `window.length` was a count of things nothing could reach —
/// the fake P6 forbids, and worse than absence, because
/// `for (let i = 0; i < window.length; i++) window.frames[i].postMessage(…)`
/// then throws on the first iteration instead of running zero times.
///
/// Indices are own properties of the global, as HTML's indexed window
/// properties are; names go on the *named properties object*, so an own
/// property of `Window` still shadows a frame that happens to share its name.
///
/// Cheap to call while no frame of the page moves: it compares one number.
fn sync_frame_properties(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let version = Some(cx.frames_version());
    if cx.state.frame_props_version.replace(version) == version {
        return Ok(());
    }
    // Some frame moved, so this is the cheap moment to drop the cached proxies
    // of contexts that are gone. Before asking whether the children are others:
    // they were as soon as the `<iframe>` left, and the context goes later.
    cx.prune_frame_proxies();
    let children = cx.named_child_frames(cx.state.frame.frame());
    if *cx.state.frame_props.borrow() == children {
        return Ok(());
    }

    let global = cx.scope.global();
    let previous = std::mem::replace(&mut *cx.state.frame_props.borrow_mut(), children.clone());

    // Indices that no longer name a context. The rest are redefined below, so
    // a frame that merely moved position needs no deletion.
    for index in children.len()..previous.len() {
        cx.delete_property(&global, &index.to_string())?;
    }
    for (index, (frame, _)) in children.iter().enumerate() {
        define_frame_property(cx, &global, &index.to_string(), *frame)?;
    }

    let Some(named_props) = cx.state.named_props.borrow().clone() else {
        return Ok(());
    };
    let mut ids_are_stale = false;
    for (_, name) in &previous {
        if !name.is_empty() && !children.iter().any(|(_, live)| live == name) {
            cx.delete_property(&named_props, name)?;
            // The name may belong to an element id that the frame was
            // outranking; force the id pass to rebuild rather than trust its
            // version cache, which never saw the name leave.
            ids_are_stale = true;
        }
    }
    let mut defined: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (frame, name) in &children {
        // First in tree order wins, as HTML's family search does — so two
        // siblings sharing a name resolve to the same one every run.
        if name.is_empty() || !defined.insert(name.as_str()) {
            continue;
        }
        define_frame_property(cx, &named_props, name, *frame)?;
        // Likewise: an element id of this name is now shadowed and must be
        // dropped from `named_prop_keys`, or removing the frame later would
        // leave the id un-restorable.
        ids_are_stale |= cx.state.named_prop_keys.borrow_mut().remove(name);
    }
    if ids_are_stale {
        cx.state.named_props_version.set(None);
    }
    Ok(())
}

/// Defines one lazy accessor answering with `frame`'s `WindowProxy`.
///
/// A getter rather than a stored value: a `WindowProxy` is a slab object, and
/// minting one per child on every sync would churn the slab for a window nobody
/// indexes. Non-enumerable, like the named-property accessors.
fn define_frame_property(
    cx: &BindCx<'_>,
    target: &JsObject,
    key: &str,
    frame: oxidepage_base::FrameId,
) -> Result<(), JsThrow> {
    let getter = cx
        .scope
        .new_function(
            &format!("get {key}"),
            0,
            Rc::new(move |scope: &dyn JsScope, _call| {
                let cx = BindCx {
                    scope,
                    state: cx::world_state(scope)?,
                };
                // Discarded between the sync and the read: `undefined`, which
                // is what an index past the end answers with anyway.
                match cx.frame_state(frame) {
                    Some(_) => cx.window_to_js(frame),
                    None => Ok(JsValue::Undefined),
                }
            }),
        )
        .map_err(JsThrow::from)?;
    cx.scope
        .define_property(
            target,
            key,
            PropertyDef::Accessor {
                getter: Some(&JsValue::Object(getter)),
                setter: None,
                enumerable: false,
                configurable: true,
            },
        )
        .map_err(JsThrow::from)
}

/// Defines one named-access accessor for element id `name`.
///
/// Non-enumerable, per WebIDL. The getter is lazy, so materializing a name does
/// not mint a wrapper — and therefore does not pin the element.
///
/// Spec deviation: when several elements share `name`, HTML hands back an
/// `HTMLCollection`. This returns the first element in tree order, matching
/// `getElementById`.
fn define_named_property(
    cx: &BindCx<'_>,
    named_props: &JsObject,
    name: &str,
) -> Result<(), JsThrow> {
    let id = name.to_owned();
    let getter = cx
        .scope
        .new_function(
            &format!("get {name}"),
            0,
            Rc::new(move |scope: &dyn JsScope, _call| {
                let cx = BindCx {
                    scope,
                    state: cx::world_state(scope)?,
                };
                if cx.window_is_gone() {
                    return Ok(JsValue::Undefined);
                }
                let document = cx.state.frame.document();
                let node = cx.state.dom.borrow().element_by_id(document, &id);
                match node {
                    Some(node) => cx.node_to_js(node),
                    None => Ok(JsValue::Undefined),
                }
            }),
        )
        .map_err(JsThrow::from)?;

    let key = name.to_owned();
    let setter = cx
        .scope
        .new_function(
            &format!("set {name}"),
            1,
            Rc::new(move |scope: &dyn JsScope, call: HostCall| {
                // `[[GetOwnProperty]]` on the spec's named properties object
                // yields a *data* descriptor, so `window.someId = 1` creates an
                // own property on the window that shadows the name. An accessor
                // in the prototype chain would otherwise swallow the write, so
                // the setter installs that own property itself.
                let JsValue::Object(receiver) = &call.this else {
                    return Ok(JsValue::Undefined);
                };
                scope.define_property(
                    receiver,
                    &key,
                    PropertyDef::Value {
                        value: &call.arg(0),
                        writable: true,
                        enumerable: true,
                        configurable: true,
                    },
                )?;
                Ok(JsValue::Undefined)
            }),
        )
        .map_err(JsThrow::from)?;

    cx.scope
        .define_property(
            named_props,
            name,
            PropertyDef::Accessor {
                getter: Some(&JsValue::Object(getter)),
                setter: Some(&JsValue::Object(setter)),
                enumerable: false,
                configurable: true,
            },
        )
        .map_err(JsThrow::from)
}

fn window_navigator(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    cx.state
        .navigator_js
        .borrow()
        .clone()
        .ok_or_else(|| JsThrow::Type("Navigator is not installed".into()))
}

fn window_screen(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    cx.state
        .screen_js
        .borrow()
        .clone()
        .ok_or_else(|| JsThrow::Type("Screen is not installed".into()))
}

fn window_performance(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    cx.state
        .performance_js
        .borrow()
        .clone()
        .ok_or_else(|| JsThrow::Type("Performance is not installed".into()))
}

/// Installs the CSSOM-View window surface: viewport metrics, scroll
/// positions, and the `scroll`/`scrollTo`/`scrollBy` methods (WP-G2).
fn install_viewport(cx: &BindCx<'_>, global: &JsObject) -> Result<(), JsThrow> {
    cx.define_getter(global, "innerWidth", window_inner_width)?;
    cx.define_getter(global, "innerHeight", window_inner_height)?;
    cx.define_getter(global, "devicePixelRatio", window_device_pixel_ratio)?;
    cx.define_getter(global, "visualViewport", |cx, _| {
        if cx.window_is_gone() {
            return Ok(JsValue::Null);
        }
        cx.visual_viewport()
    })?;
    // There is no window frame, so the window is the page's viewport, and it is
    // at the corner of the screen.
    cx.define_getter(global, "outerWidth", |cx, _| {
        Ok(JsValue::Number(outer_size(cx).0))
    })?;
    cx.define_getter(global, "outerHeight", |cx, _| {
        Ok(JsValue::Number(outer_size(cx).1))
    })?;
    for name in ["screenX", "screenY", "screenLeft", "screenTop"] {
        cx.define_getter(global, name, |_, _| Ok(JsValue::Number(0.0)))?;
    }
    cx.define_getter(global, "scrollX", window_scroll_x)?;
    cx.define_getter(global, "scrollY", window_scroll_y)?;
    cx.define_getter(global, "pageXOffset", window_scroll_x)?;
    cx.define_getter(global, "pageYOffset", window_scroll_y)?;
    define_fn(cx, global, "scroll", 2, window_scroll_to)?;
    define_fn(cx, global, "scrollTo", 2, window_scroll_to)?;
    define_fn(cx, global, "scrollBy", 2, window_scroll_by)?;
    Ok(())
}

fn window_inner_width(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Number(0.0));
    }
    crate::imp::geometry_support::size_frame_to_owner(cx, &cx.state.frame);
    Ok(JsValue::Number(f64::from(
        cx.state.layout.borrow().viewport().width,
    )))
}

fn window_inner_height(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Number(0.0));
    }
    crate::imp::geometry_support::size_frame_to_owner(cx, &cx.state.frame);
    Ok(JsValue::Number(f64::from(
        cx.state.layout.borrow().viewport().height,
    )))
}

/// The size of the page's own viewport, whichever frame asks.
fn outer_size(cx: &BindCx<'_>) -> (f64, f64) {
    let mut frame = Rc::clone(&cx.state.frame);
    while let Some(parent) = frame.parent_frame().and_then(|id| cx.frame_state(id)) {
        frame = parent;
    }
    let viewport = frame.layout.borrow().viewport();
    (f64::from(viewport.width), f64::from(viewport.height))
}

fn window_device_pixel_ratio(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    Ok(JsValue::Number(f64::from(
        cx.state.layout.borrow().viewport().dpr,
    )))
}

/// `URL.createObjectURL(blob)`: `blob:<origin>/<uuid v4>`, registered in the
/// page's blob URL store for this realm's frame (ADR-0042).
///
/// The bytes are copied once, here: the store is read from the network
/// threads, and a `Blob`'s buffer is a page-thread `Rc`. A blob is immutable,
/// so the copy is the same value for its whole life. `MediaSource` is the
/// other argument HTML allows; there is none here, so anything that is not a
/// `Blob` is a `TypeError`.
/// The context's Resource Timing entries recorded after sequence number
/// `call.arg(0)`, as plain records the bootstrap wraps in
/// `PerformanceResourceTiming` (ADR-0044).
///
/// Times are made relative to this realm's time origin. A cross-origin entry
/// whose response did not pass the timing-allow check keeps only its start
/// and end: the network phases and sizes read 0, as Resource Timing requires,
/// so a page cannot time or size another origin's response.
fn resource_timings(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let after = match call.arg(0) {
        JsValue::Number(n) if n.is_finite() && n >= 0.0 => n as u64,
        _ => 0,
    };
    let origin = cx.state.frame.origin();
    let time_origin = cx.state.frame.time_origin_epoch_ms();
    let mut out = Vec::new();
    for (seq, entry) in cx.state.frame.resource_timings_after(after) {
        // An opaque origin ("null") is same-origin with nothing, itself
        // included.
        let same_origin = origin != "null"
            && crate::imp::htmli_frame_element::origin_of(&entry.url) == origin
            && crate::imp::htmli_frame_element::origin_of(&entry.final_url) == origin;
        let detailed = same_origin
            || oxidepage_net::timing_allowed(entry.timing_allow_origin.as_deref(), &origin);
        let rel = |t: f64| (t - time_origin).max(0.0);
        let record = cx.scope.new_object().map_err(JsThrow::from)?;
        let num = |v: f64| JsValue::Number(v);
        let fields: [(&str, JsValue); 11] = [
            ("seq", num(seq as f64)),
            ("name", JsValue::String(entry.url.clone())),
            (
                "initiatorType",
                JsValue::String(entry.initiator_type().to_owned()),
            ),
            // As it is: a negative one is how the timeline knows an entry of
            // the document before.
            ("startTime", num(entry.start - time_origin)),
            ("responseEnd", num(rel(entry.end))),
            (
                "responseStart",
                num(if detailed {
                    rel(entry.response_start)
                } else {
                    0.0
                }),
            ),
            (
                "transferSize",
                num(if detailed {
                    entry.transfer_len as f64
                } else {
                    0.0
                }),
            ),
            (
                "encodedBodySize",
                num(if detailed {
                    entry.encoded_len as f64
                } else {
                    0.0
                }),
            ),
            // Status and type follow CORS, not the timing-allow check: an
            // opaque response already reports 0 and no `Content-Type`.
            ("responseStatus", num(f64::from(entry.status))),
            ("contentType", JsValue::String(entry.mime_type.clone())),
            ("detailed", JsValue::Bool(detailed)),
        ];
        for (key, value) in &fields {
            cx.scope.set(&record, key, value).map_err(JsThrow::from)?;
        }
        out.push(JsValue::Object(record));
    }
    cx.scope
        .new_array(&out)
        .map(JsValue::Object)
        .map_err(JsThrow::from)
}

fn create_object_url(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let blob = cx
        .this_blob(&call.arg(0))
        .map_err(|_| JsThrow::Type("URL.createObjectURL: argument is not a Blob".to_owned()))?;
    let bytes = blob.bytes[blob.start..blob.end].to_vec();
    let origin = cx.state.frame.origin();
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw)
        .map_err(|e| JsThrow::Type(format!("random source unavailable: {e}")))?;
    // RFC 9562 version 4, variant 10.
    raw[6] = (raw[6] & 0x0f) | 0x40;
    raw[8] = (raw[8] & 0x3f) | 0x80;
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    let url = format!(
        "blob:{origin}/{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    );
    let registered =
        cx.state
            .hooks
            .register_blob_url(&url, bytes, blob.type_.clone(), cx.state.frame.frame());
    if !registered {
        return Err(cx.dom_throw(
            oxidepage_base::DomExceptionKind::QuotaExceededError,
            "URL.createObjectURL: the page's blob URL store is full",
        ));
    }
    Ok(JsValue::String(url))
}

/// `URL.revokeObjectURL(url)`: forgets a blob URL **this origin** made. Any
/// other string — not a URL, not `blob:`, another origin's — is ignored, as
/// the File API says, so no page can revoke what it did not create.
fn revoke_object_url(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let text = cx.arg_dom_string(call, 0)?;
    let Ok(parsed) = url::Url::parse(&text) else {
        return Ok(JsValue::Undefined);
    };
    if parsed.scheme() != "blob" {
        return Ok(JsValue::Undefined);
    }
    let own = cx.state.frame.origin();
    if crate::imp::htmli_frame_element::origin_of(parsed.as_str()) != own {
        return Ok(JsValue::Undefined);
    }
    let key = &parsed[..url::Position::AfterQuery];
    // An element inserted, or a link clicked, earlier in this task loads what
    // the URL named then, though the load has yet to start.
    let awaited = cx.state.dom.borrow().has_queued_load_of(key)
        || cx.state.frame.global.has_inserted_script_at(key)
        || cx.state.frame.global.has_pending_navigation_to(key);
    cx.state.hooks.revoke_blob_url(key, awaited);
    Ok(JsValue::Undefined)
}

/// `window.parent`: the embedding context's proxy, or this window for the
/// top-level one (HTML: a context with no parent is its own parent).
fn window_parent(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Null);
    }
    match cx.state.frame.parent_frame() {
        Some(parent) => cx.window_to_js(parent),
        None => cx.global_value(),
    }
}

/// `window.top`: the outermost context's proxy. Walks rather than assuming one
/// hop — a frame nested three deep still reports the page.
fn window_top(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Null);
    }
    let mut current = cx.state.frame.parent_frame();
    let mut top = None;
    // Bounded by the frame-depth cap; a cycle is impossible by construction but
    // the loop is finite either way.
    for _ in 0..64 {
        let Some(frame) = current else { break };
        top = Some(frame);
        current = cx.frame_state(frame).and_then(|state| state.parent_frame());
    }
    match top {
        Some(frame) => cx.window_to_js(frame),
        None => cx.global_value(),
    }
}

/// `window.length`: how many contexts are nested directly in this one.
fn window_length(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    let count = cx.live_child_frames(cx.window_frame()).len();
    Ok(JsValue::Number(count as f64))
}

/// `window.frameElement`: the `<iframe>` embedding this context, or `null` for
/// the top-level one and for a cross-origin embedder (HTML returns null there
/// rather than throwing).
fn window_frame_element(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Null);
    }
    let Some(parent) = cx.state.frame.parent_frame() else {
        return Ok(JsValue::Null);
    };
    let Some(parent_state) = cx.frame_state(parent) else {
        return Ok(JsValue::Null);
    };
    if !cx.same_origin_frame(&parent_state) {
        return Ok(JsValue::Null);
    }
    match cx.frame_owner(cx.state.frame.frame()) {
        Some(owner) => cx.node_to_js(owner),
        None => Ok(JsValue::Null),
    }
}

fn window_scroll_x(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Number(0.0));
    }
    let x = imp::geometry_support::flush_layout(cx, cx.state.frame.document(), |_, layout| {
        layout.viewport_scroll().x
    });
    Ok(JsValue::Number(f64::from(x)))
}

fn window_scroll_y(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Number(0.0));
    }
    let y = imp::geometry_support::flush_layout(cx, cx.state.frame.document(), |_, layout| {
        layout.viewport_scroll().y
    });
    Ok(JsValue::Number(f64::from(y)))
}

/// Reads the `(x, y)` target of `scroll()`/`scrollTo()`/`scrollBy()`,
/// following the spec's two-overload resolution by argument *count* (not by
/// the shape of the first argument): exactly two arguments is the `(x, y)`
/// numeric overload, each normalized (non-finite becomes 0); zero or one
/// argument is the `ScrollToOptions` overload, whose `left`/`top` — missing,
/// or the argument absent or not an object — default to `fallback`.
///
/// A lone non-object argument (e.g. `scroll(5)`) is spec'd to throw a
/// `TypeError` from failed overload resolution; that exception path is not
/// implemented, so it falls back like an empty options object instead of
/// being misread as an x with no y.
fn scroll_args(
    cx: &BindCx<'_>,
    call: &HostCall,
    fallback: (f32, f32),
) -> Result<(f32, f32), JsThrow> {
    let as_f32 = |v: &JsValue| -> Option<f32> {
        match v {
            JsValue::Number(n) if n.is_finite() => Some(*n as f32),
            _ => None,
        }
    };
    if call.args.len() >= 2 {
        let x = cx.arg_f64(call, 0).unwrap_or(0.0);
        let y = cx.arg_f64(call, 1).unwrap_or(0.0);
        return Ok((
            if x.is_finite() { x as f32 } else { 0.0 },
            if y.is_finite() { y as f32 } else { 0.0 },
        ));
    }
    if let JsValue::Object(options) = &call.arg(0) {
        let left = cx.scope.get(options, "left").ok();
        let top = cx.scope.get(options, "top").ok();
        Ok((
            left.as_ref().and_then(as_f32).unwrap_or(fallback.0),
            top.as_ref().and_then(as_f32).unwrap_or(fallback.1),
        ))
    } else {
        Ok(fallback)
    }
}

fn window_scroll_to(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Undefined);
    }
    let current =
        imp::geometry_support::flush_layout(cx, cx.state.frame.document(), |_, layout| {
            layout.viewport_scroll()
        });
    let (x, y) = scroll_args(cx, call, (current.x, current.y))?;
    let changed =
        imp::geometry_support::flush_layout_mut(cx, cx.state.frame.document(), |_, layout| {
            layout.set_viewport_scroll(x, y)
        })
        .changed;
    imp::geometry_support::note_scroll(cx, cx.state.frame.document(), None, changed);
    Ok(JsValue::Undefined)
}

fn window_scroll_by(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Undefined);
    }
    let current =
        imp::geometry_support::flush_layout(cx, cx.state.frame.document(), |_, layout| {
            layout.viewport_scroll()
        });
    // For scrollBy, options members default to a **delta** of zero.
    let (dx, dy) = scroll_args(cx, call, (0.0, 0.0))?;
    let changed =
        imp::geometry_support::flush_layout_mut(cx, cx.state.frame.document(), |_, layout| {
            layout.set_viewport_scroll(current.x + dx, current.y + dy)
        })
        .changed;
    imp::geometry_support::note_scroll(cx, cx.state.frame.document(), None, changed);
    Ok(JsValue::Undefined)
}

/// `Element.scroll()`/`scrollTo()`: sets the element's scroll offsets
/// absolutely. Hand-registered like `Window.scrollTo` (see its comment
/// above `install_viewport`) since the two-form overload (numbers or a
/// `ScrollToOptions` dict) isn't codegen-expressible; `behavior` is read by
/// `scroll_args`' object-form branch but ignored (smooth scrolling is out of
/// scope, ADR-0006).
fn element_scroll_to(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let this = cx.this_element(&call.this)?;
    let current = imp::geometry_support::flush_layout(cx, this, |dom, layout| {
        imp::geometry_support::scroll_offset_of(dom, layout, this)
    });
    let (x, y) = scroll_args(cx, call, current)?;
    let (target, changed) = imp::geometry_support::flush_layout_mut(cx, this, |dom, layout| {
        imp::geometry_support::set_scroll_offset_of(dom, layout, this, x, y)
    });
    imp::geometry_support::note_scroll(cx, this, target, changed);
    Ok(JsValue::Undefined)
}

/// `Element.scrollBy()`: adds to the element's current scroll offsets.
fn element_scroll_by(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let this = cx.this_element(&call.this)?;
    let current = imp::geometry_support::flush_layout(cx, this, |dom, layout| {
        imp::geometry_support::scroll_offset_of(dom, layout, this)
    });
    // For scrollBy, options members default to a **delta** of zero.
    let (dx, dy) = scroll_args(cx, call, (0.0, 0.0))?;
    let (target, changed) = imp::geometry_support::flush_layout_mut(cx, this, |dom, layout| {
        imp::geometry_support::set_scroll_offset_of(
            dom,
            layout,
            this,
            current.0 + dx,
            current.1 + dy,
        )
    });
    imp::geometry_support::note_scroll(cx, this, target, changed);
    Ok(JsValue::Undefined)
}

/// Installs the CSSOM entry points that the codegen cannot express: the
/// `Element.style` accessor (with its `PutForwards=cssText` string setter),
/// `Element.scroll`/`scrollTo`/`scrollBy` (two-form overloads, mirroring
/// `Window.scroll`/`scrollTo`/`scrollBy`), and the global `getComputedStyle`.
fn install_cssom(cx: &BindCx<'_>, global: &JsObject) -> Result<(), JsThrow> {
    let el_proto = {
        let interfaces = cx.state.interfaces.borrow();
        interfaces.get("Element").map(|e| e.proto.clone())
    };
    if let Some(proto) = el_proto {
        cx.define_accessor(&proto, "style", element_style_get, element_style_set)?;
        define_fn(cx, &proto, "scroll", 2, element_scroll_to)?;
        define_fn(cx, &proto, "scrollTo", 2, element_scroll_to)?;
        define_fn(cx, &proto, "scrollBy", 2, element_scroll_by)?;
    }
    define_fn(cx, global, "getComputedStyle", 1, get_computed_style)?;
    Ok(())
}

fn element_style_get(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let el = cx.this_element(&call.this)?;
    cx.same_object(el, "style", |cx| {
        cx.new_style_decl(cssdata::StyleDeclData::Inline {
            element: el,
            block: std::cell::RefCell::new(None),
        })
    })
}

/// `Element.style = "..."` forwards the string to `cssText` (PutForwards).
fn element_style_set(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let el = cx.this_element(&call.this)?;
    let value = cx.arg_dom_string(call, 0)?;
    cx.state
        .dom
        .borrow_mut()
        .set_attribute(el, cssdata::style_attr_name(), value.into());
    Ok(JsValue::Undefined)
}

fn get_computed_style(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let arg = call.arg(0);
    let element = cx.this_element(&arg)?;
    // `pseudoElt` is `optional DOMString? = null`: both an absent argument and
    // an explicit `null` select the element's own style. Coercing `null` to the
    // string "null" would instead parse as an unsupported pseudo-element, and
    // `getComputedStyle(el, null)` is what several widely used libraries call.
    let pseudo_arg = match call.arg(1) {
        JsValue::Undefined | JsValue::Null => None,
        value => Some(cx.scope.coerce_string(&value).map_err(JsThrow::from)?),
    };
    let pseudo = match oxidepage_style::cssom::parse_pseudo(pseudo_arg.as_deref()) {
        Ok(pseudo) => pseudo,
        // An unsupported pseudo-element yields an empty declaration (v1: null).
        Err(_) => return Ok(JsValue::Null),
    };
    cx.new_style_decl(cssdata::StyleDeclData::Computed {
        element,
        pseudo,
        cache: std::cell::RefCell::new(None),
    })
}

/// Hand-registers the `iterable<name, value>` pair iteration that both
/// `URLSearchParams` and `FormData` declare (the generic `iterable<>` codegen
/// only supports single-value lists). Each is backed by its own native
/// `snapshot(obj)` → `[[name, value], …]`.
fn install_pair_iteration(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    for (interface, snapshot_fn) in [
        (
            "URLSearchParams",
            cx::native(imp::url_search_params::snapshot),
        ),
        ("FormData", cx::native(imp::form_data::snapshot)),
    ] {
        let proto = {
            let interfaces = cx.state.interfaces.borrow();
            interfaces.get(interface).map(|e| e.proto.clone())
        };
        let Some(proto) = proto else {
            continue;
        };
        let snapshot = cx
            .scope
            .new_function("snapshot", 1, snapshot_fn)
            .map_err(JsThrow::from)?;
        cx.install_params_iterable(&proto, JsValue::Object(snapshot))?;
    }
    Ok(())
}

// Cookies are keyed on **this realm's** document URL, not the page's: a frame's
// jar is its own document's, and `dom.document_url()` gave a cross-origin frame
// the embedder's cookies (ADR-0035 D1).
fn cookie_url(cx: &BindCx<'_>) -> Result<String, JsThrow> {
    let document = cx.state.frame.initiator();
    // A sandboxed document is not the site its address names (ADR-0047). One
    // whose URL has no cookies at all is HTML's "cookie-averse", which reads as
    // empty rather than throwing.
    let has_cookies =
        url::Url::parse(&document.url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
    if has_cookies && !document.origin.is_tuple() {
        return Err(cx.dom_throw(
            oxidepage_base::DomExceptionKind::SecurityError,
            "document.cookie: the document is sandboxed and lacks the 'allow-same-origin' flag",
        ));
    }
    Ok(document.url)
}

fn cookie_get(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    cx.this_document(&call.this)?;
    let url = cookie_url(cx)?;
    Ok(JsValue::String(cx.state.hooks.get_cookie(&url)))
}

fn cookie_set(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    cx.this_document(&call.this)?;
    let value = cx.arg_dom_string(call, 0)?;
    let url = cookie_url(cx)?;
    cx.state.hooks.set_cookie(&url, &value);
    Ok(JsValue::Undefined)
}

/// Installs the global `fetch()` function.
fn install_fetch(cx: &BindCx<'_>, global: &JsObject) -> Result<(), JsThrow> {
    define_fn(cx, global, "fetch", 1, |cx, call| {
        // An operation that returns a promise never throws: WebIDL turns what
        // goes wrong on the way, an argument that does not convert included,
        // into a rejection.
        start_fetch(cx, call).or_else(|thrown| {
            let reason = cx.thrown_value(thrown)?;
            cx.rejected_promise(reason)
        })
    })
}

fn start_fetch(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Err(JsThrow::Type(
            "fetch: the window it belongs to is gone".into(),
        ));
    }
    let input = call.arg(0);
    let init = call.arg(1);

    // A `Request` as input seeds the whole request; a URL string / `URL` seeds
    // only the URL and takes the rest from `init`. When both a `Request` and an
    // `init` are given, `init` overrides (v1: only the URL is inherited from the
    // request — an omitted `init` member falls back to the RequestInit default,
    // not the request's value).
    let mut integrity = String::new();
    let (method, url, headers, body, credentials, mode, signal) = if let Ok(req) =
        cx.this_request(&input)
    {
        integrity.clone_from(&req.integrity);
        if init.is_nullish() {
            // v1: `Request.signal` is not yet plumbed, so an omitted `init`
            // carries no abort signal (documented follow-up).
            (
                req.method.clone(),
                req.url.clone(),
                req.headers.borrow().entries.clone(),
                req.body.clone(),
                request_credentials(&req.credentials),
                request_mode(&req.mode),
                None,
            )
        } else {
            let (method, headers, body, credentials, mode, signal) = parse_request_init(cx, &init)?;
            (
                method,
                req.url.clone(),
                headers,
                body,
                credentials,
                mode,
                signal,
            )
        }
    } else {
        let url = if let Ok(u) = cx.this_url(&input) {
            u.borrow().to_string()
        } else {
            cx.arg_dom_string(call, 0)?
        };
        let (method, headers, body, credentials, mode, signal) = parse_request_init(cx, &init)?;
        (method, url, headers, body, credentials, mode, signal)
    };
    // Unlike the rest, a `Request` keeps this one beside an `init` that does not
    // mention it: leaving it out would drop a check that the page asked for.
    if let JsValue::Object(init) = &init
        && let Some(given) = crate::imp::request::init_integrity(cx, init)?
    {
        integrity = given;
    }

    // The calling realm's document URL, not the page's: the request is already
    // tagged with this frame, and resolving it against the top-level document
    // aimed a frame's `fetch('/api')` at the embedder's origin — with
    // credentials — and reported the embedder's origin as the initiator.
    let doc_url = cx.state.frame.document_url();
    let absolute = match url::Url::parse(&url) {
        Ok(u) => u.to_string(),
        Err(_) => url::Url::parse(&doc_url)
            .and_then(|base| base.join(&url))
            .map(|u| u.to_string())
            .map_err(|_| JsThrow::Type(format!("fetch: invalid URL `{url}`")))?,
    };
    let initiator = cx.state.frame.initiator();

    let request = NetRequest {
        // Script-initiated: no driver override.
        header_overrides: None,
        blob: None,
        chain: RedirectChain::default(),
        integrity,
        method,
        url: absolute,
        headers,
        body,
        credentials,
        mode,
        referrer: initiator.referrer(),
        initiator_origin: Some(initiator.origin),
        top_level: false,
        bypass_cache: false,
        resource_type: ResourceType::Fetch,
        // The realm doing the asking is the frame doing the asking, which is
        // what a driver reads off `Network.*` (ADR-0035 D9).
        frame: Some(cx.state.frame.frame()),
        // The user agent's own credentials only; script has no way to set this.
        auth: None,
    };
    let (promise, resolve, reject) = cx.make_promise()?;
    // An already-aborted signal rejects synchronously; the request never
    // starts.
    if let Some(signal) = &signal
        && signal.aborted.get()
    {
        let reason = signal.reason.borrow().clone();
        let _ = cx
            .scope
            .call(&reject, &JsValue::Undefined, std::slice::from_ref(&reason));
        return Ok(promise);
    }
    let url = request.url.clone();
    let id = cx.state.hooks.start_fetch(request);
    // Tag the request with this world, so its completion is delivered here
    // and not to whichever world happens to be current (ADR-0033 D10).
    cx.state.frame.global.note_net_world(id, cx.state.id);
    cx.state.pending_net.borrow_mut().insert(
        id,
        PendingNet::Fetch {
            url,
            resolve,
            reject,
            response: PendingResponse::default(),
            signal: signal.clone(),
        },
    );
    // Register the in-flight id so a later `signal.abort()` can cancel it.
    if let Some(signal) = &signal {
        signal.pending_fetches.borrow_mut().push(id);
    }
    Ok(promise)
}

type RequestInit = (
    String,
    Vec<(String, String)>,
    Option<Vec<u8>>,
    Credentials,
    RequestMode,
    Option<Rc<AbortSignalData>>,
);

/// Removes a settled fetch's id from its `AbortSignal`'s pending list, keeping
/// the list bounded when one signal is reused across many fetches.
fn prune_signal_fetch(signal: &Option<Rc<AbortSignalData>>, id: oxidepage_base::RequestId) {
    if let Some(signal) = signal {
        signal.pending_fetches.borrow_mut().retain(|&i| i != id);
    }
}

/// Maps a serialized request-credentials mode back onto the net enum.
fn request_credentials(mode: &str) -> Credentials {
    match mode {
        "include" => Credentials::Include,
        "omit" => Credentials::Omit,
        _ => Credentials::SameOrigin,
    }
}

/// Maps a serialized request mode back onto the net enum.
fn request_mode(mode: &str) -> RequestMode {
    match mode {
        "no-cors" => RequestMode::NoCors,
        "same-origin" => RequestMode::SameOrigin,
        _ => RequestMode::Cors,
    }
}

fn parse_request_init(cx: &BindCx<'_>, init: &JsValue) -> Result<RequestInit, JsThrow> {
    let JsValue::Object(obj) = init else {
        return Ok((
            "GET".to_owned(),
            Vec::new(),
            None,
            Credentials::SameOrigin,
            RequestMode::Cors,
            None,
        ));
    };
    let method = cx
        .scope
        .get(obj, "method")
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_ascii_uppercase()))
        .unwrap_or_else(|| "GET".to_owned());
    let mut headers = {
        let h = cx.scope.get(obj, "headers").unwrap_or(JsValue::Undefined);
        if h.is_nullish() {
            Vec::new()
        } else if let Ok(hd) = cx.this_headers(&h) {
            hd.borrow().entries.clone()
        } else {
            // A plain object or record: run it through the same validation the
            // `Headers` constructor applies, so an invalid name/value is a
            // synchronous `TypeError` (per Fetch) rather than a rejected promise
            // from the net layer's own header check.
            let mut data = HeadersData::default();
            for (name, value) in cx.entries_of(&h)? {
                data.append(&name, &value)?;
            }
            data.entries
        }
    };
    let body = {
        let b = cx.scope.get(obj, "body").unwrap_or(JsValue::Undefined);
        if method == "GET" || method == "HEAD" {
            None
        } else {
            match crate::imp::body::extract(cx, &b)? {
                None => None,
                Some(extracted) => {
                    // The body's default `Content-Type` loses to one the caller
                    // supplied — but for `FormData` it is the only place the
                    // multipart boundary can come from.
                    if let Some(content_type) = extracted.content_type
                        && !headers
                            .iter()
                            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                    {
                        headers.push(("content-type".to_owned(), content_type));
                    }
                    Some(extracted.bytes)
                }
            }
        }
    };
    let credentials = match cx
        .scope
        .get(obj, "credentials")
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .as_deref()
    {
        Some("include") => Credentials::Include,
        Some("omit") => Credentials::Omit,
        _ => Credentials::SameOrigin,
    };
    let mode = match cx
        .scope
        .get(obj, "mode")
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .as_deref()
    {
        Some("no-cors") => RequestMode::NoCors,
        Some("same-origin") => RequestMode::SameOrigin,
        _ => RequestMode::Cors,
    };
    // `signal`: an `AbortSignal`, `null`/`undefined` (none), or a type error.
    let signal = {
        let s = cx.scope.get(obj, "signal").unwrap_or(JsValue::Undefined);
        if s.is_nullish() {
            None
        } else if let Ok(data) = cx.this_abort_signal(&s) {
            Some(data)
        } else {
            return Err(JsThrow::Type(
                "fetch: `signal` is not an AbortSignal".into(),
            ));
        }
    };
    Ok((method, headers, body, credentials, mode, signal))
}

/// Adds the static `URL.parse` / `URL.canParse` (the codegen registers the
/// `URL` constructor and instance members; statics are hand-registered).
fn install_url_statics(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let global = cx.with_global()?;
    let ctor = match cx.scope.get(&global, "URL") {
        Ok(JsValue::Object(o)) => o,
        _ => return Ok(()),
    };
    define_fn(cx, &ctor, "parse", 1, url_parse_static)?;
    define_fn(cx, &ctor, "canParse", 1, url_can_parse_static)?;
    Ok(())
}

fn parse_with_base(url: &str, base: Option<String>) -> Result<url::Url, url::ParseError> {
    match base {
        Some(base) => url::Url::parse(&base).and_then(|b| b.join(url)),
        None => url::Url::parse(url),
    }
}

fn url_parse_static(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let url = cx.arg_dom_string(call, 0)?;
    let base = cx.arg_opt_dom_string(call, 1)?;
    match parse_with_base(&url, base) {
        Ok(u) => cx.new_net_object(
            "URL",
            HostData::Url(Rc::new(crate::netdata::UrlData::new(u))),
        ),
        Err(_) => Ok(JsValue::Null),
    }
}

fn url_can_parse_static(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let url = cx.arg_dom_string(call, 0)?;
    let base = cx.arg_opt_dom_string(call, 1)?;
    Ok(JsValue::Bool(parse_with_base(&url, base).is_ok()))
}

/// Adds the static `DOMRect.fromRect` / `DOMRectReadOnly.fromRect` (the codegen
/// registers constructors and instance members, but not static ops).
fn install_dom_rect_statics(cx: &BindCx<'_>) -> Result<(), JsThrow> {
    let global = cx.with_global()?;
    for (iface, from_rect) in [
        ("DOMRect", dom_rect_from_rect_static as cx::NativeFn),
        ("DOMRectReadOnly", dom_rect_read_only_from_rect_static),
    ] {
        if let Ok(JsValue::Object(ctor)) = cx.scope.get(&global, iface) {
            define_fn(cx, &ctor, "fromRect", 0, from_rect)?;
        }
    }
    Ok(())
}

fn dom_rect_from_rect_static(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    imp::dom_rect::from_rect(cx, &call.arg(0), "DOMRect")
}

fn dom_rect_read_only_from_rect_static(
    cx: &BindCx<'_>,
    call: &HostCall,
) -> Result<JsValue, JsThrow> {
    imp::dom_rect::from_rect(cx, &call.arg(0), "DOMRectReadOnly")
}

fn define_fn(
    cx: &BindCx<'_>,
    target: &oxidepage_js::JsObject,
    name: &str,
    length: u32,
    f: cx::NativeFn,
) -> Result<(), JsThrow> {
    let func = cx
        .scope
        .new_function(name, length, cx::native(f))
        .map_err(JsThrow::from)?;
    cx.scope
        .set(target, name, &JsValue::Object(func))
        .map_err(JsThrow::from)
}

/// Installs `window.location` / `window.history`, and the `Document.location`
/// alias.
///
/// Both are real IDL interfaces (`imp::location`, `imp::history`); what is left
/// here is realm plumbing — minting the one wrapper each (the `navigator_js`
/// pattern, so each is one object) and defining the window properties as
/// **accessors**.
///
/// `location` needs its setter because `window.location = "/x"` is a common
/// idiom and means `location.assign("/x")`, not "replace the Location object".
fn install_location(cx: &BindCx<'_>, global: &oxidepage_js::JsObject) -> Result<(), JsThrow> {
    let location = cx.new_location()?;
    *cx.state.location_js.borrow_mut() = Some(location);
    cx.define_accessor(global, "location", window_location, window_set_location)?;

    let history = cx.new_history()?;
    *cx.state.history_js.borrow_mut() = Some(history);
    cx.define_getter(global, "history", window_history)?;

    // `document.location` returns the same Location object as `window.location`
    // — but only for the document that *has* a browsing context. A document from
    // `createDocument`/`createHTMLDocument`/`new Document()` reports `null`, and
    // `DOMImplementation-createDocument.html` asserts exactly that.
    //
    // Compared against **this realm's** document, not the page's: with nested
    // contexts there are several rendered documents (ADR-0035 D1), and the
    // page-wide comparison made `document.location` null inside every frame.
    // A world of another runtime that reads `iframe.contentDocument.location`
    // gets `null` rather than its own — documented limit, not a silent wrong
    // answer.
    let doc_proto = {
        let interfaces = cx.state.interfaces.borrow();
        interfaces.get("Document").map(|entry| entry.proto.clone())
    };
    if let Some(proto) = doc_proto {
        cx.define_getter(&proto, "location", |cx, call| {
            let this = cx.this_document(&call.this)?;
            if !imp::document::is_page_document(cx, this) {
                return Ok(JsValue::Null);
            }
            window_location(cx, call)
        })?;
    }
    Ok(())
}

fn window_location(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return cx.new_location();
    }
    cx.state
        .location_js
        .borrow()
        .clone()
        .ok_or_else(|| JsThrow::Type("Location is not installed".into()))
}

/// `window.location = "/x"` — HTML's `[PutForwards=href]`, i.e. an
/// `assign()`, not a rebinding of the property.
fn window_set_location(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let url = cx.arg_dom_string(call, 0)?;
    // The window that it is called on. One that is gone goes nowhere, and has
    // this run for whoever calls it: the caller must not go in its place.
    let window = match &call.this {
        JsValue::Undefined | JsValue::Null => Some(cx.window_frame()),
        this => cx.frame_of_window(this),
    };
    if let Some(frame) = window {
        imp::location::assign(cx, frame, url)?;
    }
    Ok(JsValue::Undefined)
}

fn window_history(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return cx.new_history();
    }
    cx.state
        .history_js
        .borrow()
        .clone()
        .ok_or_else(|| JsThrow::Type("History is not installed".into()))
}

/// Snapshots every argument, renders the line, and records it.
///
/// `formatted` is false for the methods the console spec does not run its
/// Formatter over (`console.dir`), where a leading `"%s"` is data, not a
/// directive.
fn console_write(
    cx: &BindCx<'_>,
    args: &[JsValue],
    level: ConsoleLevel,
    formatted: bool,
) -> Result<JsValue, JsThrow> {
    let previews: Vec<ValuePreview> = args.iter().map(|arg| preview::encode(cx, arg)).collect();
    let message = if formatted {
        preview::format_message(&previews)
    } else {
        previews
            .iter()
            .map(preview::render)
            .collect::<Vec<_>>()
            .join(" ")
    };
    record_console(cx, level, message, previews);
    Ok(JsValue::Undefined)
}

/// Records one console line at the call site's location and group depth.
fn record_console(cx: &BindCx<'_>, level: ConsoleLevel, message: String, args: Vec<ValuePreview>) {
    // The innermost *script* frame: the console host function itself is a
    // native frame, which the capture already drops. Only one frame is kept,
    // so only one is parsed — this runs on every console call.
    let location = cx.scope.capture_location();
    cx.state.hooks.console_message(ConsoleMessage {
        level,
        message,
        args,
        location,
        group_depth: cx.state.frame.console_group_depth.get(),
        timestamp: cx.state.epoch_now_ms(),
        // A worker's number would name some other context of the page: the
        // two count separately.
        context_id: match cx.state.global_kind() {
            GlobalKind::Window => Some(cx.state.context_id),
            GlobalKind::Worker => None,
        },
    });
}

fn install_console(cx: &BindCx<'_>, global: &oxidepage_js::JsObject) -> Result<(), JsThrow> {
    let console = cx.scope.new_object().map_err(JsThrow::from)?;
    define_fn(cx, &console, "log", 0, |cx, call| {
        console_write(cx, &call.args, ConsoleLevel::Log, true)
    })?;
    define_fn(cx, &console, "info", 0, |cx, call| {
        console_write(cx, &call.args, ConsoleLevel::Info, true)
    })?;
    define_fn(cx, &console, "warn", 0, |cx, call| {
        console_write(cx, &call.args, ConsoleLevel::Warn, true)
    })?;
    define_fn(cx, &console, "error", 0, |cx, call| {
        console_write(cx, &call.args, ConsoleLevel::Error, true)
    })?;
    define_fn(cx, &console, "debug", 0, |cx, call| {
        console_write(cx, &call.args, ConsoleLevel::Debug, true)
    })?;
    // `trace` is `log` at its own level: the stack every message now carries
    // is exactly what the method exists to show.
    define_fn(cx, &console, "trace", 0, |cx, call| {
        let args = if call.args.is_empty() {
            vec![JsValue::String("console.trace".to_owned())]
        } else {
            call.args.clone()
        };
        console_write(cx, &args, ConsoleLevel::Trace, true)
    })?;
    define_fn(cx, &console, "assert", 0, |cx, call| {
        if call.arg(0).truthy() {
            return Ok(JsValue::Undefined);
        }
        // Spec: "Assertion failed" alone, or with the rest appended after a
        // colon — and when the first of the rest is a format string, it is
        // *prefixed*, not passed through as an argument.
        let rest = call.args.get(1..).unwrap_or_default();
        let previews: Vec<ValuePreview> = rest.iter().map(|arg| preview::encode(cx, arg)).collect();
        let message = if previews.is_empty() {
            "Assertion failed".to_owned()
        } else {
            format!("Assertion failed: {}", preview::format_message(&previews))
        };
        record_console(cx, ConsoleLevel::Error, message, previews);
        Ok(JsValue::Undefined)
    })?;
    // `dir` shows the object's structure, so no format pass and no
    // string shortcut.
    define_fn(cx, &console, "dir", 0, |cx, call| {
        console_write(
            cx,
            &call.args[..call.args.len().min(1)],
            ConsoleLevel::Log,
            false,
        )
    })?;
    define_fn(cx, &console, "group", 0, console_group)?;
    define_fn(cx, &console, "groupCollapsed", 0, console_group)?;
    define_fn(cx, &console, "groupEnd", 0, |cx, _call| {
        let depth = cx.state.frame.console_group_depth.get();
        cx.state
            .frame
            .console_group_depth
            .set(depth.saturating_sub(1));
        Ok(JsValue::Undefined)
    })?;
    cx.scope
        .set(global, "console", &JsValue::Object(console))
        .map_err(JsThrow::from)
}

/// `console.group` / `groupCollapsed`: emit the label at the *outer* depth,
/// then indent. Collapsing is a devtools affordance with no headless meaning,
/// so the two methods are the same method.
fn console_group(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    if !call.args.is_empty() {
        console_write(cx, &call.args, ConsoleLevel::Log, true)?;
    }
    let depth = cx.state.frame.console_group_depth.get();
    cx.state
        .frame
        .console_group_depth
        .set(depth.saturating_add(1));
    Ok(JsValue::Undefined)
}

fn schedule_timer(cx: &BindCx<'_>, call: &HostCall, repeat: bool) -> Result<JsValue, JsThrow> {
    if cx.window_is_gone() {
        return Ok(JsValue::Number(NOT_SCHEDULED));
    }
    let callback = call.arg(0);
    let delay = match call.arg(1) {
        JsValue::Undefined => 0.0,
        value => {
            let n = cx.scope.coerce_number(&value).unwrap_or(0.0);
            if n.is_finite() { n.max(0.0) } else { 0.0 }
        }
    };
    let args: Vec<JsValue> = call
        .args
        .get(2..)
        .map(<[JsValue]>::to_vec)
        .unwrap_or_default();
    let args = match callback {
        JsValue::String(_) => vec![JsValue::String(calling_script(cx))],
        _ => args,
    };
    let id = cx
        .state
        .hooks
        .schedule_timer(cx.state.id, callback, args, delay, repeat);
    Ok(JsValue::Number(id))
}

/// The address of the script that is calling. What it compiles goes by that
/// address in turn, and `import()` in it is relative to it.
fn calling_script(cx: &BindCx<'_>) -> String {
    let mut scripts = cx.scope.scripts_on_stack().into_iter();
    scripts
        .find(|name| crate::errors::named(name).is_some())
        .unwrap_or_else(|| UNKNOWN_CALLER.to_owned())
}

/// The handle of what a window that is gone asks for: no timer has it.
const NOT_SCHEDULED: f64 = 0.0;

fn install_timers(cx: &BindCx<'_>, global: &oxidepage_js::JsObject) -> Result<(), JsThrow> {
    define_fn(cx, global, "setTimeout", 1, |cx, call| {
        schedule_timer(cx, call, false)
    })?;
    define_fn(cx, global, "setInterval", 1, |cx, call| {
        schedule_timer(cx, call, true)
    })?;
    define_fn(cx, global, "clearTimeout", 1, |cx, call| {
        if let Ok(id) = cx.arg_f64(call, 0) {
            cx.state.hooks.clear_timer(id);
        }
        Ok(JsValue::Undefined)
    })?;
    define_fn(cx, global, "clearInterval", 1, |cx, call| {
        if let Ok(id) = cx.arg_f64(call, 0) {
            cx.state.hooks.clear_timer(id);
        }
        Ok(JsValue::Undefined)
    })?;
    Ok(())
}

/// Not in a worker: it has no rendering to be called before.
fn install_animation_frames(
    cx: &BindCx<'_>,
    global: &oxidepage_js::JsObject,
) -> Result<(), JsThrow> {
    define_fn(cx, global, "requestAnimationFrame", 1, |cx, call| {
        if cx.window_is_gone() {
            return Ok(JsValue::Number(NOT_SCHEDULED));
        }
        let callback = call.arg(0);
        let id = cx
            .state
            .hooks
            .request_animation_frame(cx.state.id, callback);
        Ok(JsValue::Number(id))
    })?;
    define_fn(cx, global, "cancelAnimationFrame", 1, |cx, call| {
        if let Ok(id) = cx.arg_f64(call, 0) {
            cx.state.hooks.cancel_animation_frame(id);
        }
        Ok(JsValue::Undefined)
    })?;
    Ok(())
}

/// Invokes one animation-frame `callback` with `frame_time` on the clock of its
/// window, then runs a microtask checkpoint (as after a task).
pub fn fire_raf_callback(cx: &BindCx<'_>, callback: &JsValue, frame_time: std::time::Instant) {
    if cx.scope.is_function(callback) {
        let timestamp = cx.state.frame.window_time_at(frame_time);
        let result = cx
            .scope
            .call(callback, &JsValue::Undefined, &[JsValue::Number(timestamp)]);
        if let Err(error) = result {
            cx.report_callback_error(&error);
        }
    }
    microtask_checkpoint(cx);
}

/// Spec "perform a microtask checkpoint": drains engine promise jobs, invokes
/// custom-element reactions, and delivers pending `MutationObserver` records,
/// looping until all three settle.
///
/// Does nothing while script of this runtime is on the stack: jobs run when it
/// is empty, and the caller of a function that ends in a checkpoint may be the
/// middle of a statement, of this window or of one it shares the runtime with.
pub fn microtask_checkpoint(cx: &BindCx<'_>) {
    if !cx.scope.is_outermost() {
        return;
    }
    loop {
        for error in cx.scope.pump_jobs() {
            cx.report_callback_error(&error);
        }
        // Reactions run before observer delivery: an upgrade or lifecycle
        // callback may mutate the DOM, and those mutations must be visible to
        // the observers delivered in the same checkpoint.
        //
        // **Main world only** (ADR-0033 D8), for the same reason `cx::native`
        // gates its own drain: the reaction queue is the *shared DOM's*, while
        // the definitions live in `WorldState::custom_elements`, which an
        // isolated world never has. Draining it from another world therefore
        // pops the page's `connectedCallback`/`attributeChangedCallback`
        // intents and silently discards them — and since the loop now pumps
        // every world's job queue, a utility world's settling promise was
        // enough to eat them.
        let reacted = cx.state.is_main() && drain_custom_element_reactions(cx);
        let delivered = deliver_mutation_observers_of_group(cx);
        if !reacted && !delivered {
            break;
        }
    }
}

/// Applies queued connectedness changes for pinned (JS-wrapped) nodes to the
/// strong `connected_wrappers` retention: a connected node's wrapper is held so
/// its author-set expando properties survive GC (jQuery/Angular store data
/// there), and the hold is dropped on disconnect so detached subtrees still
/// free. Returns whether any change was applied.
pub fn drain_pinned_connectivity(cx: &BindCx<'_>) -> bool {
    cx.tidy_windowless();
    let frame = Rc::clone(&cx.state.frame);
    // Move whatever the DOM has queued into the page-level log *first*.
    // `DomTree::take_pinned_connectivity` is `std::mem::take`, so with more than
    // one world the first to reach it would consume changes every other world
    // still needs, and ADR-0018's expando guarantee would silently hold for
    // exactly one world (ADR-0033 D7).
    {
        let fresh = cx.state.dom.borrow_mut().take_pinned_connectivity();
        if !fresh.is_empty() {
            let mut log = frame.global.connectivity.borrow_mut();
            let mut seq = frame.global.connectivity_seq.get();
            for (id, connected) in fresh {
                seq += 1;
                log.push_back((seq, id, connected));
            }
            frame.global.connectivity_seq.set(seq);
        }
    }

    let cursor = frame.global.conn_cursor(cx.state.id);
    let changes: Vec<(u64, oxidepage_base::NodeId, bool)> = frame
        .global
        .connectivity
        .borrow()
        .iter()
        .filter(|(seq, _, _)| *seq > cursor)
        .copied()
        .collect();

    // Even with nothing new to apply, a wrapper minted for a node that was
    // detached at mint time and has since been connected by a path that queued
    // no change for us must not sit in `pending_conn` forever.
    let had_provisional = !cx.state.pending_conn.borrow().is_empty();
    if changes.is_empty() && !had_provisional {
        return false;
    }

    for (_, id, connected) in &changes {
        let (id, connected) = (*id, *connected);
        if connected {
            // Revalidate at the drain boundary (L3): retain only if the node is
            // still connected and still has a live wrapper to hold.
            let still_connected = cx
                .state
                .dom
                .borrow()
                .get(id)
                .is_some_and(|node| node.is_connected());
            if still_connected && let Some(wrapper) = cx.peek_node_wrapper(id) {
                cx.state.connected_wrappers.borrow_mut().insert(id, wrapper);
            }
        } else {
            cx.state.connected_wrappers.borrow_mut().remove(&id);
        }
    }

    // Settle provisional retentions: a wrapper minted while its node was
    // detached is promoted if the node is connected now, and released
    // otherwise — at which point the weak cache governs it again and a detached
    // subtree can still be freed.
    if had_provisional {
        let provisional: Vec<(oxidepage_base::NodeId, JsValue)> =
            cx.state.pending_conn.borrow_mut().drain().collect();
        for (id, wrapper) in provisional {
            let connected = cx
                .state
                .dom
                .borrow()
                .get(id)
                .is_some_and(|node| node.is_connected());
            if connected {
                cx.state.connected_wrappers.borrow_mut().insert(id, wrapper);
            }
        }
    }

    if let Some((last, _, _)) = changes.last() {
        frame.global.set_conn_cursor(cx.state.id, *last);
    }
    // Trim below the slowest world's cursor, in whichever frame it is: they all
    // read one log. A world that has been torn down has none, and a fresh one
    // starts at the end of the log.
    let low = frame.global.lowest_conn_cursor();
    frame
        .global
        .connectivity
        .borrow_mut()
        .retain(|(seq, _, _)| *seq > low);

    !changes.is_empty() || had_provisional
}

/// Invokes the **backup element queue**: every reaction queued with no
/// `[CEReactions]` operation on the stack (the parser's). Returns whether any
/// reaction ran (the caller loops, since reactions may enqueue further work).
pub fn drain_custom_element_reactions(cx: &BindCx<'_>) -> bool {
    invoke_custom_element_reactions(cx, 0)
}

/// The spec's "invoke custom element reactions": runs every reaction the
/// element queue opened at `mark` accumulated, in FIFO order, until the queue
/// drains back down to `mark`. Returns whether any reaction ran.
///
/// Called from two places (ADR-0021):
///
/// - the `[CEReactions]` trampoline ([`cx::native_ce`]) with the mark it took on
///   entry, which is what makes the reactions an operation enqueued run *before
///   that operation returns to script*;
/// - the microtask checkpoint and the event loop with `mark == 0`, which is the
///   spec's **backup element queue** — reactions enqueued with no `[CEReactions]`
///   operation on the stack (the parser's).
///
/// A reaction may enqueue more work (a `connectedCallback` that appends another
/// custom element), so this pops rather than takes: the new entries land above
/// the mark and are handled by the same loop.
pub fn invoke_custom_element_reactions(cx: &BindCx<'_>, mark: usize) -> bool {
    let mut ran = false;
    loop {
        // Bind in its own statement: a `while let` scrutinee holds the borrow
        // guard for the whole body, and every reaction below re-enters the DOM.
        let next = cx.state.dom.borrow_mut().pop_custom_reaction_from(mark);
        let Some(reaction) = next else { break };
        ran = true;
        match &reaction {
            // The definition is looked up in the window the element is in.
            oxidepage_dom::CustomElementReaction::Upgrade(node) => match cx.window_with(*node) {
                Some(window) => drop(cx.in_member(&window, |cx| react(cx, &reaction))),
                None => react(cx, &reaction),
            },
            // From then on it is the one that made the element, wherever the
            // element goes.
            _ => {
                if let Some(maker) = cx.state.group.maker_of(reaction.node()) {
                    cx.in_member(&maker, |cx| react(cx, &reaction));
                }
            }
        }
    }
    ran
}

fn react(cx: &BindCx<'_>, reaction: &oxidepage_dom::CustomElementReaction) {
    match reaction {
        oxidepage_dom::CustomElementReaction::Upgrade(node) => upgrade_element(cx, *node),
        oxidepage_dom::CustomElementReaction::Connected(node) => {
            deliver_lifecycle(cx, *node, Lifecycle::Connected);
        }
        oxidepage_dom::CustomElementReaction::Disconnected(node) => {
            deliver_lifecycle(cx, *node, Lifecycle::Disconnected);
        }
        oxidepage_dom::CustomElementReaction::AttributeChanged {
            node,
            name,
            namespace,
            old,
            new,
        } => deliver_attribute_changed(
            cx,
            *node,
            name,
            namespace.as_deref(),
            old.clone(),
            new.clone(),
        ),
    }
}

enum Lifecycle {
    Connected,
    Disconnected,
}

/// The local name of a live element node, or `None` if it is gone / not an
/// element.
fn element_local_name(cx: &BindCx<'_>, node: oxidepage_base::NodeId) -> Option<String> {
    cx.state
        .dom
        .borrow()
        .get(node)
        .and_then(oxidepage_dom::Node::as_element)
        .map(|el| el.name.local.to_string())
}

/// Runs a defined constructor against a pre-created `Undefined` element.
///
/// Also invoked synchronously by `document.createElement` for a defined custom
/// element (spec "synchronous custom elements flag").
pub(crate) fn upgrade_element(cx: &BindCx<'_>, node: oxidepage_base::NodeId) {
    use oxidepage_dom::custom_element::CustomElementState;

    // Revalidate: the node may be gone, or already handled by another intent.
    if cx.state.dom.borrow().custom_state(node) != CustomElementState::Undefined {
        return;
    }
    let Some(local) = element_local_name(cx, node) else {
        return;
    };
    let Some(def) = cx.state.custom_elements.borrow().by_name(&local) else {
        return;
    };
    let Some(ce_construct) = cx
        .state
        .js
        .borrow()
        .as_ref()
        .map(|js| js.ce_construct.clone())
    else {
        return;
    };

    cx.state
        .custom_elements
        .borrow_mut()
        .construction_stack
        .push(node);
    let result = cx.scope.call(
        &ce_construct,
        &JsValue::Undefined,
        std::slice::from_ref(&def.constructor),
    );
    // Whether or not the base constructor popped it, ensure our entry is gone.
    {
        let mut reg = cx.state.custom_elements.borrow_mut();
        if reg.construction_stack.last() == Some(&node) {
            reg.construction_stack.pop();
        }
    }

    if let Err(error) = result {
        cx.state
            .dom
            .borrow_mut()
            .set_custom_state(node, CustomElementState::Failed);
        cx.report_callback_error(&error);
        return;
    }
    cx.state
        .dom
        .borrow_mut()
        .set_custom_state(node, CustomElementState::Custom);
    // The upgraded wrapper carries JS state that cannot be rebuilt; hold it
    // strongly so the weak node-wrapper cache can't drop it (see the field doc).
    retain_custom_wrapper(cx, node);

    // Initial reactions after a successful upgrade: attributeChanged for each
    // present observed attribute (in any namespace), then connectedCallback if
    // connected. Iterate the element's actual attribute list so a namespaced
    // attribute whose local name is observed gets its initial callback with the
    // correct namespace; looking up only the null namespace would miss it.
    let observed: Vec<(String, Option<String>, String)> = {
        let dom = cx.state.dom.borrow();
        dom.get(node)
            .and_then(oxidepage_dom::Node::as_element)
            .map(|el| {
                el.attrs()
                    .iter()
                    .filter(|a| {
                        def.observed_attributes
                            .iter()
                            .any(|observed| observed.as_str() == &*a.name.local)
                    })
                    .map(|a| {
                        let ns = a.name.ns.to_string();
                        let namespace = (!ns.is_empty()).then_some(ns);
                        (a.name.local.to_string(), namespace, a.value.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    for (name, namespace, value) in observed {
        deliver_attribute_changed(cx, node, &name, namespace.as_deref(), None, Some(value));
    }
    if cx
        .state
        .dom
        .borrow()
        .get(node)
        .is_some_and(|n| n.is_connected())
    {
        deliver_lifecycle(cx, node, Lifecycle::Connected);
    }
}

/// Strongly retains `node`'s JS wrapper (an upgraded/constructed custom
/// element) so the weak node-wrapper cache cannot free it, taking its
/// subclass prototype and instance fields with it.
pub(crate) fn retain_custom_wrapper(cx: &BindCx<'_>, node: oxidepage_base::NodeId) {
    if let Ok(wrapper) = cx.node_to_js(node) {
        cx.state.custom_wrappers.borrow_mut().insert(node, wrapper);
    }
}

/// Invokes a `connectedCallback`/`disconnectedCallback` on a custom element.
fn deliver_lifecycle(cx: &BindCx<'_>, node: oxidepage_base::NodeId, which: Lifecycle) {
    let Some(local) = element_local_name(cx, node) else {
        return;
    };
    let Some(def) = cx.state.custom_elements.borrow().by_name(&local) else {
        return;
    };
    let callback = match which {
        Lifecycle::Connected => def.connected.clone(),
        Lifecycle::Disconnected => def.disconnected.clone(),
    };
    let Some(callback) = callback else { return };
    let Ok(wrapper) = cx.node_to_js(node) else {
        return;
    };
    if let Err(error) = cx.scope.call(&callback, &wrapper, &[]) {
        cx.report_callback_error(&error);
    }
}

/// Invokes `attributeChangedCallback(name, oldValue, newValue, namespace)` when
/// the element observes `name`.
fn deliver_attribute_changed(
    cx: &BindCx<'_>,
    node: oxidepage_base::NodeId,
    name: &str,
    namespace: Option<&str>,
    old: Option<String>,
    new: Option<String>,
) {
    let Some(local) = element_local_name(cx, node) else {
        return;
    };
    let Some(def) = cx.state.custom_elements.borrow().by_name(&local) else {
        return;
    };
    if !def.observes(name) {
        return;
    }
    let Some(callback) = def.attribute_changed.clone() else {
        return;
    };
    let Ok(wrapper) = cx.node_to_js(node) else {
        return;
    };
    let to_js = |v: Option<String>| v.map_or(JsValue::Null, JsValue::String);
    let args = [
        JsValue::String(name.to_owned()),
        to_js(old),
        to_js(new),
        namespace.map_or(JsValue::Null, |ns| JsValue::String(ns.to_owned())),
    ];
    if let Err(error) = cx.scope.call(&callback, &wrapper, &args) {
        cx.report_callback_error(&error);
    }
}

/// Re-evaluates every live `MediaQueryList` after the embedding viewport
/// changes and dispatches `change` for results that flipped.
pub fn reevaluate_media_queries(cx: &BindCx<'_>) {
    let lists = cx.state.media_queries.borrow().clone();
    for list in lists {
        let next = cx.state.style.borrow().media_query_matches(&list.media);
        if next == list.matches.replace(next) {
            continue;
        }
        let Some(key) = list.key.get() else {
            continue;
        };
        if let Err(error) =
            fire_simple_event(cx, EventTargetKey::MediaQueryList(key), "change", false)
        {
            cx.report_engine_error(format!("MediaQueryList change dispatch failed: {error:?}"));
        }
    }
}

/// One `ResizeObserverEntry`'s geometry, computed under the layout borrow (no
/// JS): the observed node plus its content rect and the three box sizes.
struct RoEntryData {
    node: oxidepage_base::NodeId,
    content_rect: oxidepage_base::Rect,
    border_box: (f32, f32),
    content_box: (f32, f32),
    device_pixel: (f32, f32),
}

/// The current O(1) delivery gate (live DOM versions + the layout paint stamp).
fn compute_obs_gate(cx: &BindCx<'_>) -> state::ObsGate {
    let (style_version, structure_version) = {
        let dom = cx.state.dom.borrow();
        (dom.style_version(), dom.structure_version())
    };
    let (paint, document_scroll_version) = {
        let layout = cx.state.layout.borrow();
        (layout.paint_stamp(), layout.document_scroll_version())
    };
    (
        style_version,
        structure_version,
        paint,
        document_scroll_version,
    )
}

/// True if any observer has at least one target.
fn has_observer_targets(cx: &BindCx<'_>) -> bool {
    cx.state
        .resize_observers
        .borrow()
        .iter()
        .any(|o| !o.targets.borrow().is_empty())
        || cx
            .state
            .intersection_observers
            .borrow()
            .iter()
            .any(|o| !o.targets.borrow().is_empty())
}

/// Delivers pending `ResizeObserver` (and, in Phase 5, `IntersectionObserver`)
/// notifications. Returns whether any callback ran, so the page event loop can
/// keep iterating until the observations converge.
///
/// Three phases keep JS out of the layout borrow (borrow-discipline risk):
/// gate → geometry (reflow + compute plain-Rust entry data, updating each
/// target's `last`/`initial_pending`) → JS (build wrappers, invoke callbacks).
/// The gate is re-stamped after the reflow so an unchanged next call fast-outs.
pub fn deliver_observations(cx: &BindCx<'_>) -> bool {
    // (a) Fast-out: nothing observed.
    if !has_observer_targets(cx) {
        return false;
    }
    // (b) Gate: skip when neither the DOM nor the layout changed since the last
    // pass and no `observe()` forced a fresh pass. A boxless observed target
    // does not keep the gate bypassed — `obs_dirty` is a one-shot, cleared after
    // the geometry pass below, and the target's eventual box appearance is a
    // layout change that moves the gate.
    let gate = compute_obs_gate(cx);
    if !cx.state.obs_dirty.get() && Some(gate) == cx.state.obs_gate.get() {
        return false;
    }

    // Snapshot observer handles outside the layout borrow.
    let observers: Vec<Rc<state::ResizeObserverData>> = cx
        .state
        .resize_observers
        .borrow()
        .iter()
        .map(Rc::clone)
        .collect();
    let io_observers: Vec<Rc<state::IntersectionObserverData>> = cx
        .state
        .intersection_observers
        .borrow()
        .iter()
        .map(Rc::clone)
        .collect();
    let now = cx.now_ms();

    // (c) Geometry phase: reflow, then compute entry data with no JS.
    let mut work: Vec<(Rc<state::ResizeObserverData>, Vec<RoEntryData>)> = Vec::new();
    let mut io_work: Vec<(Rc<state::IntersectionObserverData>, Vec<IoEntryData>)> = Vec::new();
    imp::geometry_support::flush_layout(cx, cx.state.frame.document(), |dom, layout| {
        let dpr = layout.viewport().dpr;
        for observer in &io_observers {
            let entries = io_compute_entries(&cx.state, observer, dom, layout, now);
            if !entries.is_empty() {
                io_work.push((Rc::clone(observer), entries));
            }
        }
        for observer in &observers {
            // Drop targets whose node has been freed (removed + wrapper GC'd):
            // querying layout with a stale NodeId would panic.
            observer
                .targets
                .borrow_mut()
                .retain(|t| dom.get(t.node).is_some());
            let mut entries = Vec::new();
            for target in observer.targets.borrow().iter() {
                // `border_box_size`, not `border_box`: a ResizeObserver observes
                // the *untransformed* border box, so `scale(2)` must not double
                // the reported size and a transform change must not notify
                // (ADR-0026).
                match (
                    layout.content_box(target.node),
                    layout.border_box_size(target.node),
                ) {
                    (Some(content), Some(border_size)) => {
                        let content_size = (content.size.width, content.size.height);
                        let device = (content_size.0 * dpr, content_size.1 * dpr);
                        let chosen = match target.box_kind {
                            state::RoBoxKind::ContentBox => content_size,
                            state::RoBoxKind::BorderBox => border_size,
                            state::RoBoxKind::DevicePixelContentBox => device,
                        };
                        if target.initial_pending.get() || target.last.get() != Some(chosen) {
                            target.last.set(Some(chosen));
                            target.initial_pending.set(false);
                            entries.push(RoEntryData {
                                node: target.node,
                                content_rect: content,
                                border_box: border_size,
                                content_box: content_size,
                                device_pixel: device,
                            });
                        }
                    }
                    _ => {
                        // No box (display:none / removed): report 0×0 once, only
                        // if the element previously had a non-zero box. An
                        // initial observation on a boxless element waits for a
                        // box to appear (matching browsers).
                        if let Some((w, h)) = target.last.get()
                            && (w > 0.0 || h > 0.0)
                        {
                            target.last.set(Some((0.0, 0.0)));
                            entries.push(RoEntryData {
                                node: target.node,
                                content_rect: oxidepage_base::Rect::from_xywh(0.0, 0.0, 0.0, 0.0),
                                border_box: (0.0, 0.0),
                                content_box: (0.0, 0.0),
                                device_pixel: (0.0, 0.0),
                            });
                        }
                    }
                }
            }
            if !entries.is_empty() {
                work.push((Rc::clone(observer), entries));
            }
        }
    });

    // (d) The one-shot observe() force is spent; re-stamp the gate against the
    // post-reflow state.
    cx.state.obs_dirty.set(false);
    cx.state.obs_gate.set(Some(compute_obs_gate(cx)));

    if work.is_empty() && io_work.is_empty() {
        return false;
    }

    // (e) JS phase: build entry wrappers and invoke callbacks (no borrows held).
    let mut delivered = false;
    for (observer, entries) in io_work {
        let mut entry_values = Vec::with_capacity(entries.len());
        let mut build_failed = false;
        for entry in &entries {
            match build_io_entry(cx, entry) {
                Ok(value) => entry_values.push(value),
                Err(_) => {
                    build_failed = true;
                    break;
                }
            }
        }
        if build_failed {
            cx.report_engine_error("failed to build IntersectionObserverEntry".into());
            continue;
        }
        let array = match cx.scope.new_array(&entry_values) {
            Ok(array) => JsValue::Object(array),
            Err(_) => continue,
        };
        let wrapper = observer
            .wrapper
            .borrow()
            .clone()
            .unwrap_or(JsValue::Undefined);
        delivered = true;
        if let Err(error) = cx
            .scope
            .call(&observer.callback, &wrapper, &[array, wrapper.clone()])
        {
            cx.report_callback_error(&error);
        }
    }
    for (observer, entries) in work {
        let mut entry_values = Vec::with_capacity(entries.len());
        let mut build_failed = false;
        for entry in &entries {
            match build_ro_entry(cx, entry) {
                Ok(value) => entry_values.push(value),
                Err(_) => {
                    build_failed = true;
                    break;
                }
            }
        }
        if build_failed {
            cx.report_engine_error("failed to build ResizeObserverEntry".into());
            continue;
        }
        let array = match cx.scope.new_array(&entry_values) {
            Ok(array) => JsValue::Object(array),
            Err(_) => continue,
        };
        let wrapper = observer
            .wrapper
            .borrow()
            .clone()
            .unwrap_or(JsValue::Undefined);
        delivered = true;
        if let Err(error) = cx
            .scope
            .call(&observer.callback, &wrapper, &[array, wrapper.clone()])
        {
            cx.report_callback_error(&error);
        }
    }
    delivered
}

/// The performance timeline task: calls every `PerformanceObserver` of this
/// world that has entries waiting (ADR-0048). Returns whether any was called.
///
/// Call it only when [`WorldState::performance_task_due`] says so; that check
/// needs no JS scope.
pub fn deliver_performance_entries(cx: &BindCx<'_>) -> bool {
    cx.state.begin_performance_task();
    let next = {
        let js = cx.state.js.borrow();
        let Some(refs) = js.as_ref() else {
            return false;
        };
        refs.performance_notification.clone()
    };
    let mut delivered = false;
    loop {
        let first = JsValue::Bool(!delivered);
        let notification = match cx.scope.call(&next, &JsValue::Undefined, &[first]) {
            Ok(JsValue::Object(notification)) => notification,
            Ok(_) => break,
            Err(error) => {
                cx.report_callback_error(&error);
                break;
            }
        };
        let part = |name: &str| cx.scope.get(&notification, name);
        let (Ok(callback), Ok(observer), Ok(list), Ok(options)) =
            (part("0"), part("1"), part("2"), part("3"))
        else {
            break;
        };
        delivered = true;
        if let Err(error) = cx
            .scope
            .call(&callback, &observer, &[list, observer.clone(), options])
        {
            cx.report_callback_error(&error);
        }
        // Each callback is a script run of its own.
        microtask_checkpoint(cx);
    }
    delivered
}

/// Builds a `ResizeObserverSize` frozen array (`[{inlineSize, blockSize}]`).
fn ro_size_array(cx: &BindCx<'_>, inline_size: f32, block_size: f32) -> Result<JsValue, JsThrow> {
    let obj = cx.scope.new_object().map_err(JsThrow::from)?;
    cx.scope
        .set(&obj, "inlineSize", &JsValue::Number(f64::from(inline_size)))
        .map_err(JsThrow::from)?;
    cx.scope
        .set(&obj, "blockSize", &JsValue::Number(f64::from(block_size)))
        .map_err(JsThrow::from)?;
    let size = cx.freeze(&JsValue::Object(obj))?;
    let array = cx
        .scope
        .new_array(std::slice::from_ref(&size))
        .map_err(JsThrow::from)?;
    cx.freeze(&JsValue::Object(array))
}

/// Builds a `ResizeObserverEntry` wrapper from precomputed geometry.
fn build_ro_entry(cx: &BindCx<'_>, entry: &RoEntryData) -> Result<JsValue, JsThrow> {
    let target = cx.node_to_js(entry.node)?;
    let content_rect = cx.new_dom_rect(
        "DOMRectReadOnly",
        imp::geometry_support::rect_data(entry.content_rect),
    )?;
    let border_box_size = ro_size_array(cx, entry.border_box.0, entry.border_box.1)?;
    let content_box_size = ro_size_array(cx, entry.content_box.0, entry.content_box.1)?;
    let device_pixel_content_box_size =
        ro_size_array(cx, entry.device_pixel.0, entry.device_pixel.1)?;
    cx.new_resize_observer_entry(state::RoEntryView {
        target,
        content_rect,
        border_box_size,
        content_box_size,
        device_pixel_content_box_size,
    })
}

/// One `IntersectionObserverEntry`'s geometry, computed under the layout borrow.
struct IoEntryData {
    node: oxidepage_base::NodeId,
    time: f64,
    root_bounds: oxidepage_base::Rect,
    bounding: oxidepage_base::Rect,
    intersection: oxidepage_base::Rect,
    is_intersecting: bool,
    ratio: f64,
}

/// The intersection root rectangle (viewport for an implicit/`Document` root,
/// else the root element's padding box), in viewport coordinates.
///
/// Under [`WorldState::whole_document_visible`] the implicit root spans the whole
/// document instead: the embedder is rendering all of it, so none of it is
/// below a fold.
fn io_root_rect(
    state: &WorldState,
    dom: &oxidepage_dom::DomTree,
    layout: &oxidepage_layout::LayoutEngine,
    root: Option<oxidepage_base::NodeId>,
) -> Option<oxidepage_base::Rect> {
    match root {
        None => {
            let vp = layout.viewport();
            let (mut width, mut height) = (vp.width, vp.height);
            if state.frame.whole_document_visible.get()
                && let Some(root) = dom.document_element()
                && let Some((scroll_w, scroll_h)) = layout.scroll_size(root)
            {
                // The document never scrolls here, so the root rect grows to the
                // scrollable content instead — clamped up to the viewport, which
                // is the floor for a document shorter than one screen.
                width = width.max(scroll_w);
                height = height.max(scroll_h);
            }
            Some(oxidepage_base::Rect::from_xywh(0.0, 0.0, width, height))
        }
        Some(node) => {
            // padding box = border box inset by the border widths.
            let border = layout.border_box(node)?;
            let client = layout.client_box(node)?;
            Some(oxidepage_base::Rect::from_xywh(
                border.origin.x + client.left,
                border.origin.y + client.top,
                client.width,
                client.height,
            ))
        }
    }
}

/// Computes the intersection entries for one observer, updating each target's
/// `last`/`initial_pending`. No JS is called (runs under the layout borrow).
fn io_compute_entries(
    state: &WorldState,
    observer: &state::IntersectionObserverData,
    dom: &oxidepage_dom::DomTree,
    layout: &oxidepage_layout::LayoutEngine,
    now: f64,
) -> Vec<IoEntryData> {
    // Drop targets whose node has been freed: `bounding_client_rect` walks the
    // DOM and would panic on a stale NodeId.
    observer
        .targets
        .borrow_mut()
        .retain(|t| dom.get(t.node).is_some());
    let Some(root_rect) = io_root_rect(state, dom, layout, observer.root) else {
        return Vec::new();
    };
    // Expand the root rect by `rootMargin` (% resolved against the root axis).
    let top = observer.root_margin[0].resolve(root_rect.size.height);
    let right = observer.root_margin[1].resolve(root_rect.size.width);
    let bottom = observer.root_margin[2].resolve(root_rect.size.height);
    let left = observer.root_margin[3].resolve(root_rect.size.width);
    let r_x1 = root_rect.origin.x - left;
    let r_y1 = root_rect.origin.y - top;
    let r_x2 = root_rect.origin.x + root_rect.size.width + right;
    let r_y2 = root_rect.origin.y + root_rect.size.height + bottom;
    let root_bounds =
        oxidepage_base::Rect::from_xywh(r_x1, r_y1, (r_x2 - r_x1).max(0.0), (r_y2 - r_y1).max(0.0));

    let mut entries = Vec::new();
    for target in observer.targets.borrow().iter() {
        let (t_rect, rendered) = match layout.bounding_client_rect(dom, target.node) {
            Some(r) => (r, true),
            None => (oxidepage_base::Rect::from_xywh(0.0, 0.0, 0.0, 0.0), false),
        };
        let t_x1 = t_rect.origin.x;
        let t_y1 = t_rect.origin.y;
        let t_x2 = t_rect.origin.x + t_rect.size.width;
        let t_y2 = t_rect.origin.y + t_rect.size.height;
        let ix1 = t_x1.max(r_x1);
        let iy1 = t_y1.max(r_y1);
        let ix2 = t_x2.min(r_x2);
        let iy2 = t_y2.min(r_y2);
        let iw = ix2 - ix1;
        let ih = iy2 - iy1;
        // Touching edges (a zero-width/height overlap) still counts as
        // intersecting, per spec.
        let is_intersecting = rendered && iw >= 0.0 && ih >= 0.0;
        let intersection = if is_intersecting {
            oxidepage_base::Rect::from_xywh(ix1, iy1, iw.max(0.0), ih.max(0.0))
        } else {
            oxidepage_base::Rect::from_xywh(0.0, 0.0, 0.0, 0.0)
        };
        let target_area = f64::from(t_rect.size.width) * f64::from(t_rect.size.height);
        let ratio = if !is_intersecting {
            0.0
        } else if target_area <= 0.0 {
            // A zero-area target that touches the root is fully "intersecting".
            1.0
        } else {
            (f64::from(iw.max(0.0)) * f64::from(ih.max(0.0))) / target_area
        };
        let bucket = observer.thresholds.iter().filter(|&&t| t <= ratio).count();
        let state = (is_intersecting, bucket);
        if target.initial_pending.get() || target.last.get() != Some(state) {
            target.last.set(Some(state));
            target.initial_pending.set(false);
            entries.push(IoEntryData {
                node: target.node,
                time: now,
                root_bounds,
                bounding: t_rect,
                intersection,
                is_intersecting,
                ratio,
            });
        }
    }
    entries
}

/// Builds an `IntersectionObserverEntry` wrapper from precomputed geometry.
fn build_io_entry(cx: &BindCx<'_>, entry: &IoEntryData) -> Result<JsValue, JsThrow> {
    let target = cx.node_to_js(entry.node)?;
    let rect = |r: oxidepage_base::Rect| {
        cx.new_dom_rect("DOMRectReadOnly", imp::geometry_support::rect_data(r))
    };
    cx.new_intersection_observer_entry(state::IoEntryView {
        time: entry.time,
        root_bounds: rect(entry.root_bounds)?,
        bounding_client_rect: rect(entry.bounding)?,
        intersection_rect: rect(entry.intersection)?,
        is_intersecting: entry.is_intersecting,
        intersection_ratio: entry.ratio,
        target,
    })
}

/// `IntersectionObserver.takeRecords()`: runs this observer's geometry phase
/// (updating `last`, without invoking the callback) and returns the entries.
pub(crate) fn io_take_records(
    cx: &BindCx<'_>,
    observer: &state::IntersectionObserverData,
) -> Result<JsValue, JsThrow> {
    let now = cx.now_ms();
    let entries =
        imp::geometry_support::flush_layout(cx, cx.state.frame.document(), |dom, layout| {
            io_compute_entries(&cx.state, observer, dom, layout, now)
        });
    let mut values = Vec::with_capacity(entries.len());
    for entry in &entries {
        values.push(build_io_entry(cx, entry)?);
    }
    cx.scope
        .new_array(&values)
        .map(JsValue::Object)
        .map_err(JsThrow::from)
}

/// Notifies mutation observers with queued records. Returns whether any
/// callback ran (more microtasks may now be pending).
/// Body of the mutation-observer compound microtask (queued by
/// [`BindCx::queue_mutation_microtask`]).
fn mutation_notify_glue(
    cx: &BindCx<'_>,
    _call: &oxidepage_js::HostCall,
) -> Result<JsValue, JsThrow> {
    // Cleared first: a record queued by an observer callback below must be able
    // to queue a *fresh* microtask rather than be folded into this one.
    cx.state.group.mutation_microtask_queued.set(false);
    deliver_mutation_observers_of_group(cx);
    Ok(JsValue::Undefined)
}

/// Delivers the records of every window that shares this one's job queue: the
/// microtask is one for all of them.
fn deliver_mutation_observers_of_group(cx: &BindCx<'_>) -> bool {
    if !cx.state.group.is_shared() {
        return deliver_mutation_observers(cx);
    }
    let mut delivered = false;
    for member in cx.state.group.members() {
        cx.in_member(&member, |cx| delivered |= deliver_mutation_observers(cx));
    }
    delivered
}

/// Delivers this world's `MutationObserver` records.
///
/// Public because the event loop must call it **per world**: a mutation queues
/// the compound microtask on the queue of the world that made it (ADR-0011),
/// and with N worlds that leaves every other world's observers untold. Records
/// are partitioned by observer id, so a world only ever takes its own.
pub fn deliver_mutation_observers(cx: &BindCx<'_>) -> bool {
    if !cx.state.dom.borrow().observers().has_pending_records() {
        return false;
    }
    let entries: Vec<(oxidepage_dom::MutationObserverId, JsValue, JsValue)> = cx
        .state
        .observers
        .borrow()
        .iter()
        .map(|e| (e.id, e.wrapper.clone(), e.callback.clone()))
        .collect();
    let mut delivered = false;
    for (id, wrapper, callback) in entries {
        let records = cx
            .state
            .dom
            .borrow_mut()
            .observers_mut()
            .take_records_for_notify(id);
        if records.is_empty() {
            continue;
        }
        delivered = true;
        match imp::mutation_observer::records_to_js(cx, records) {
            Ok(array) => {
                if let Err(error) = cx
                    .scope
                    .call(&callback, &wrapper, &[array, wrapper.clone()])
                {
                    cx.report_callback_error(&error);
                }
            }
            Err(_) => cx.report_engine_error("failed to build MutationRecord array".into()),
        }
    }
    delivered
}

/// Consumes the finalized-wrapper notifications of the runtime that `state` is
/// a world of, whichever of its worlds made the wrappers: decrements
/// pins and freeing fully-unpinned detached trees (unless the parser holds
/// tree handles or observers still reference removed nodes).
pub fn process_finalized(state: &Rc<WorldState>, finalized: Vec<(u32, u64)>) {
    for (tag, data) in finalized {
        match tag {
            TAG_NODE => {
                let Some(id) = cx::unpack_node(data) else {
                    continue;
                };
                {
                    let mut dom = state.dom.borrow_mut();
                    dom.unpin(id);
                    if !state.frame.parsing.get() && !dom.observers().has_pending_records() {
                        dom.free_detached_tree_if_unpinned(id);
                    }
                }
                // Purge this node's `[SameObject]` children only once the exact
                // node (index AND generation) is gone from the tree. A finalized
                // wrapper for a still-live node — or a newer node that reused the
                // slot with a different generation — keeps its cached children.
                if state.dom.borrow().get(id).is_none() {
                    state.group.forget_node(id);
                }
            }
            TAG_SLAB => {
                let object = state.group.slab.borrow_mut().remove(data);
                // Outside the borrow: an event unpins a node as it goes.
                drop(object);
                // A host event target (`new EventTarget()`, `XMLHttpRequest`)
                // keeps its listeners and `onX` handlers in the shared
                // registry under its slab key. Nothing else will ever ask for
                // them once the object is gone, and slab keys are never
                // recycled, so they would simply accumulate.
                state
                    .group
                    .forget_target(crate::events::EventTargetKey::Host(data));
            }
            _ => {}
        }
    }
    state.group.forget_dead_documents(&state.dom);
}

/// Routes a completed net event to the fetch/XHR waiting on it: accumulates
/// the response, resolves/rejects the fetch promise, or advances the XHR
/// readyState and fires its events. Runs a microtask checkpoint after (so
/// promise reactions run).
pub fn deliver_net_event(cx: &BindCx<'_>, event: NetEvent) {
    let id = event.request_id();
    match event {
        NetEvent::Headers {
            status,
            status_text,
            headers,
            final_url,
            redirected,
            response_type,
            ..
        } => {
            let xhr = {
                let mut pending = cx.state.pending_net.borrow_mut();
                match pending.get_mut(&id) {
                    Some(PendingNet::Fetch { response, .. }) => {
                        response.status = status;
                        response.status_text = status_text;
                        response.headers = headers;
                        response.url = final_url;
                        response.redirected = redirected;
                        response.response_type = response_type;
                        None
                    }
                    Some(PendingNet::Xhr { xhr }) => {
                        let mut x = xhr.borrow_mut();
                        x.status = status;
                        x.status_text = status_text;
                        // `responseURL` is the final post-redirect URL with its
                        // fragment stripped; it used to be discarded here.
                        x.response_url = strip_fragment(&final_url);
                        x.total = content_length_total(&headers);
                        x.response_headers = headers;
                        x.ready_state = 2; // HEADERS_RECEIVED
                        Some(Rc::clone(xhr))
                    }
                    Some(PendingNet::Beacon { .. }) | None => None,
                }
            };
            if let Some(xhr) = xhr
                && let Some(xhr) = imp::xml_http_request::rehydrate(&xhr)
            {
                // The response head is the earliest proof the request body went
                // out, so the upload half completes here.
                imp::xml_http_request::upload_finished(cx, &xhr);
                imp::xml_http_request::fire_plain(cx, &xhr, "readystatechange");
            }
        }
        NetEvent::Chunk { data, .. } => {
            let xhr = {
                let mut pending = cx.state.pending_net.borrow_mut();
                match pending.get_mut(&id) {
                    Some(PendingNet::Fetch { response, .. }) => {
                        response.body.extend_from_slice(&data);
                        None
                    }
                    Some(PendingNet::Xhr { xhr }) => Some(Rc::clone(xhr)),
                    Some(PendingNet::Beacon { .. }) | None => None,
                }
            };
            if let Some(xhr) = xhr
                && let Some(xhr) = imp::xml_http_request::rehydrate(&xhr)
            {
                imp::xml_http_request::chunk_received(cx, &xhr, &data);
            }
        }
        NetEvent::Done { .. } => {
            let entry = cx.state.pending_net.borrow_mut().remove(&id);
            match entry {
                Some(PendingNet::Fetch {
                    resolve,
                    reject,
                    response,
                    signal,
                    ..
                }) => {
                    // Settled: drop this id from its signal's pending list.
                    prune_signal_fetch(&signal, id);
                    match finalize_fetch_response(cx, response) {
                        Ok(resp) => {
                            let _ = cx.scope.call(&resolve, &JsValue::Undefined, &[resp]);
                        }
                        // Building the Response failed: reject rather than leave the
                        // promise pending forever.
                        Err(thrown) => {
                            if let Ok(reason) = cx.thrown_value(thrown) {
                                let _ = cx.scope.call(&reject, &JsValue::Undefined, &[reason]);
                            }
                        }
                    }
                }
                Some(PendingNet::Xhr { xhr }) => {
                    if let Some(xhr) = imp::xml_http_request::rehydrate(&xhr) {
                        // The entry is already gone from `pending_net`, so
                        // `terminate` only has the timeout timer left to disarm.
                        imp::xml_http_request::terminate(cx, &xhr);
                        imp::xml_http_request::upload_finished(cx, &xhr);
                        imp::xml_http_request::request_done(cx, &xhr);
                    }
                }
                Some(PendingNet::Beacon { .. }) | None => {}
            }
        }
        NetEvent::Error { error, .. } => {
            let entry = cx.state.pending_net.borrow_mut().remove(&id);
            match entry {
                Some(PendingNet::Fetch {
                    url,
                    reject,
                    signal,
                    ..
                }) => {
                    prune_signal_fetch(&signal, id);
                    // Not for script: it can name where another origin's
                    // redirect led.
                    cx.report_engine_error(format!("fetch `{url}`: {error}"));
                    let err = cx.type_error_value("Failed to fetch");
                    let _ = cx.scope.call(&reject, &JsValue::Undefined, &[err]);
                }
                Some(PendingNet::Xhr { xhr }) => {
                    if let Some(xhr) = imp::xml_http_request::rehydrate(&xhr) {
                        imp::xml_http_request::terminate(cx, &xhr);
                        imp::xml_http_request::request_error(cx, &xhr, "error");
                    }
                }
                Some(PendingNet::Beacon { url, .. }) => {
                    cx.report_engine_error(format!("sendBeacon `{url}`: {error}"));
                }
                None => {}
            }
        }
        // Never routed here: `Page::dispatch_net_event` hands this back to the
        // net service, which re-parks the request (ADR-0032 D8). The arm exists
        // because the compiler demands it, and it is the honest no-op.
        NetEvent::Redirected { .. } | NetEvent::AuthRequired { .. } => {}
    }
    microtask_checkpoint(cx);
}

/// A URL with its fragment removed — what `XMLHttpRequest.responseURL` is
/// defined to expose.
fn strip_fragment(url: &str) -> String {
    match url.split_once('#') {
        Some((head, _)) => head.to_owned(),
        None => url.to_owned(),
    }
}

/// `ProgressEvent.total` for a download: the response's `Content-Length`, and
/// nothing else. A cached or compressed response has none, and then `total`
/// stays absent (`lengthComputable === false`) rather than being invented from
/// the bytes that happen to have arrived.
///
/// Parsed as the `unsigned long long` the IDL says it is. Parsing it as `f64`
/// accepted `NaN`, `inf`, `-1` and `1e999` straight off a hostile or broken
/// wire and then reported `lengthComputable === true` for them, so every
/// `e.loaded / e.total` progress bar read `NaN`.
fn content_length_total(headers: &[(String, String)]) -> Option<f64> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<u64>().ok())
        .map(|len| len as f64)
}

/// Builds a `Response` object from an accumulated fetch. A cross-origin opaque
/// response exposes nothing to script (status 0, empty status text/url/headers,
/// no body); a CORS response is `type: "cors"` with headers already pruned by
/// the net layer.
fn finalize_fetch_response(cx: &BindCx<'_>, resp: PendingResponse) -> Result<JsValue, JsThrow> {
    let data = match resp.response_type {
        ResponseType::Opaque => ResponseData {
            status: 0,
            status_text: String::new(),
            url: String::new(),
            redirected: false,
            resp_type: "opaque".to_owned(),
            headers: Rc::new(RefCell::new(HeadersData::default())),
            body: Vec::new(),
            body_used: Cell::new(false),
        },
        ty => ResponseData {
            status: resp.status,
            status_text: resp.status_text,
            url: resp.url,
            redirected: resp.redirected,
            resp_type: if ty == ResponseType::Cors {
                "cors"
            } else {
                "basic"
            }
            .to_owned(),
            headers: Rc::new(RefCell::new(HeadersData::from_pairs(&resp.headers))),
            body: resp.body,
            body_used: Cell::new(false),
        },
    };
    cx.new_net_object("Response", HostData::Response(Rc::new(data)))
}

/// Resolves every stashed `document.fonts.ready` promise (`imp::font_face_set::ready`
/// stashes one whenever it cannot resolve synchronously) with the cached
/// `FontFaceSet`. Called by the page event loop once `fonts_loading` goes
/// false and parsing has finished — see `Page::settle_font_ready`. A no-op
/// (no JS entered) when nothing is waiting or `document.fonts` was never
/// read.
pub fn resolve_font_ready(cx: &BindCx<'_>) {
    let ready = std::mem::take(&mut *cx.state.font_ready_resolvers.borrow_mut());
    let load = std::mem::take(&mut *cx.state.font_load_resolvers.borrow_mut());
    if ready.is_empty() && load.is_empty() {
        return;
    }
    // `ready` resolves with the `FontFaceSet` itself; `load` with an (empty)
    // `sequence<FontFace>`.
    if let Some(value) = cx.state.font_face_set_js.borrow().clone() {
        for resolve in ready {
            if let Err(error) =
                cx.scope
                    .call(&resolve, &JsValue::Undefined, std::slice::from_ref(&value))
            {
                cx.report_callback_error(&error);
            }
        }
    }
    for resolve in load {
        let empty = cx
            .scope
            .eval("[]", "oxidepage:font-load")
            .unwrap_or(JsValue::Undefined);
        if let Err(error) =
            cx.scope
                .call(&resolve, &JsValue::Undefined, std::slice::from_ref(&empty))
        {
            cx.report_callback_error(&error);
        }
    }
    microtask_checkpoint(cx);
}

/// What code given to a timer runs under when no script is known to have given
/// it.
const UNKNOWN_CALLER: &str = "oxidepage:timer";

/// Fires a timer callback: a function is called; a string is evaluated
/// (legacy `setTimeout("code", ms)` behavior).
pub fn fire_timer_callback(cx: &BindCx<'_>, callback: &JsValue, args: &[JsValue]) {
    let result = match callback {
        JsValue::String(code) => {
            let name = match args.first() {
                Some(JsValue::String(script)) => script,
                _ => UNKNOWN_CALLER,
            };
            if let Err(error) = cx.scope.eval(code, name) {
                // A script of the page's own, whoever set the timer.
                report_script_exception(cx, ScriptErrorKind::Callback, &error, name, false);
            }
            Ok(JsValue::Undefined)
        }
        value if cx.scope.is_function(value) => cx.scope.call(value, &JsValue::Undefined, args),
        _ => Ok(JsValue::Undefined),
    };
    if let Err(error) = result {
        cx.report_callback_error(&error);
    }
    microtask_checkpoint(cx);
}

#[cfg(test)]
mod tests {
    use super::content_length_total;

    fn headers(value: &str) -> Vec<(String, String)> {
        vec![("Content-Length".to_owned(), value.to_owned())]
    }

    #[test]
    fn content_length_accepts_only_an_unsigned_integer() {
        assert_eq!(content_length_total(&headers(" 1024 ")), Some(1024.0));
        assert_eq!(content_length_total(&headers("0")), Some(0.0));
        assert_eq!(content_length_total(&[]), None);

        // Everything a `f64` parse used to wave through, each of which made
        // `lengthComputable` true with an unusable `total`.
        for hostile in ["NaN", "inf", "Infinity", "-1", "1e999", "1.5", "0x10", ""] {
            assert_eq!(
                content_length_total(&headers(hostile)),
                None,
                "`Content-Length: {hostile}` must not be reported as a length"
            );
        }
    }
}
