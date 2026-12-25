//! `History`: the session history of **this realm's** browsing context.
//!
//! Every read and write here is scoped to `cx.state.frame` — the context the
//! calling realm belongs to, not the page's top-level one. A nested context has
//! its own entry list and its own document URL (ADR-0035 D1/D10), and reading
//! the page's instead let a script inside an `<iframe>` rewrite its embedder's
//! URL.
//!
//! The entry list lives in [`crate::state::SessionHistory`]; `this` here is
//! only a brand token, checked to be of this window. Two halves, with different rules:
//!
//! * `pushState`/`replaceState` change the document URL **without** loading, so
//!   they are same-origin-restricted and happen inline.
//! * `go`/`back`/`forward` may have to *leave* the current document, which is a
//!   navigation and therefore a task — they queue a
//!   [`PendingNavigation::Traverse`] the page's event loop performs (ADR-0022).
//!
//! There is no bfcache, so traversing out of the current document reloads it.
//! `HistoryEntry::document_seq` is what tells the two cases apart: an entry
//! stamped with the current document's sequence is reachable without a load.

use std::sync::Arc;

use oxidepage_base::{DomExceptionKind, FrameId};
use oxidepage_js::{JsThrow, JsValue};
use url::Url;

use crate::clone::SerializedValue;
use crate::cx::BindCx;
use crate::state::PendingNavigation;

pub(crate) fn length(cx: &BindCx<'_>, _this: FrameId) -> Result<f64, JsThrow> {
    Ok(cx.state.frame.history.borrow().len() as f64)
}

pub(crate) fn scroll_restoration(cx: &BindCx<'_>, _this: FrameId) -> Result<String, JsThrow> {
    Ok(cx
        .state
        .frame
        .history
        .borrow()
        .scroll_restoration()
        .to_owned())
}

/// Stored and reflected, nothing more: there is no bfcache whose scroll
/// position could be restored, and the value is observable, so recording it is
/// honest where silently discarding it would not be.
pub(crate) fn set_scroll_restoration(
    cx: &BindCx<'_>,
    _this: FrameId,
    value: String,
) -> Result<(), JsThrow> {
    cx.state
        .frame
        .history
        .borrow_mut()
        .set_scroll_restoration(&value);
    Ok(())
}

pub(crate) fn state(cx: &BindCx<'_>, _this: FrameId) -> Result<JsValue, JsThrow> {
    let serialized = cx
        .state
        .frame
        .history
        .borrow()
        .current()
        .and_then(|entry| entry.state.clone());
    match serialized {
        Some(state) => materialize(cx, &state),
        None => Ok(JsValue::Null),
    }
}

/// Materializes a serialized history state **in this world**.
///
/// The value is cached per world so `history.state === history.state` holds
/// within a world, which is what script that stashes it expects; across worlds
/// the objects are necessarily distinct, since no value can cross (ADR-0033 D5).
pub(crate) fn materialize(
    cx: &BindCx<'_>,
    state: &Arc<SerializedValue>,
) -> Result<JsValue, JsThrow> {
    if let Some((cached, value)) = cx.state.history_state_cache.borrow().as_ref()
        && Arc::ptr_eq(cached, state)
    {
        return Ok(value.clone());
    }
    let value = cx.deserialize(state)?;
    *cx.state.history_state_cache.borrow_mut() = Some((Arc::clone(state), value.clone()));
    Ok(value)
}

/// `history.go(delta)`. `0` means "reload the current entry" — the one case
/// that is a real navigation even though the index does not move.
pub(crate) fn go(cx: &BindCx<'_>, _this: FrameId, delta: i32) -> Result<(), JsThrow> {
    if delta == 0 {
        return crate::imp::location::reload(cx, cx.state.frame.frame());
    }
    // Out of range is a silent no-op, per HTML's "traverse the history by a
    // delta": if there is no such entry, return.
    if cx.state.frame.history.borrow().target_of(delta).is_none() {
        return Ok(());
    }
    cx.state
        .frame
        .request_navigation(PendingNavigation::Traverse { delta });
    Ok(())
}

pub(crate) fn back(cx: &BindCx<'_>, this: FrameId) -> Result<(), JsThrow> {
    go(cx, this, -1)
}

pub(crate) fn forward(cx: &BindCx<'_>, this: FrameId) -> Result<(), JsThrow> {
    go(cx, this, 1)
}

pub(crate) fn push_state(
    cx: &BindCx<'_>,
    _this: FrameId,
    data: JsValue,
    _unused: String,
    url: Option<String>,
) -> Result<(), JsThrow> {
    shared_history_push(cx, data, url, /* replace */ false)
}

pub(crate) fn replace_state(
    cx: &BindCx<'_>,
    _this: FrameId,
    data: JsValue,
    _unused: String,
    url: Option<String>,
) -> Result<(), JsThrow> {
    shared_history_push(cx, data, url, /* replace */ true)
}

/// HTML's "shared history push/replace state steps": clone the state, check
/// the URL is same-origin, move the document URL, and push or overwrite.
fn shared_history_push(
    cx: &BindCx<'_>,
    data: JsValue,
    url: Option<String>,
    replace: bool,
) -> Result<(), JsThrow> {
    let method = if replace { "replaceState" } else { "pushState" };
    // **This realm's** document, not the page's. `pushState` moves the URL of
    // the browsing context that called it; reading `dom.document_url()` made a
    // script inside a frame resolve against — and then overwrite — its
    // embedder's URL, and made the same-origin check compare against the wrong
    // origin as well (ADR-0035 D1).
    let document = cx.state.frame.document();
    let current = cx.state.dom.borrow().document_url_of(document).to_owned();
    let target = match url {
        None => current.clone(),
        Some(url) => {
            let (from, to) = Url::parse(&current)
                .and_then(|base| base.join(&url).map(|to| (base, to)))
                .map_err(|_| {
                    cx.dom_throw(
                        DomExceptionKind::SecurityError,
                        &format!("Failed to execute '{method}' on 'History': invalid URL `{url}`"),
                    )
                })?;
            if !can_be_rewritten(&from, &to) {
                return Err(cx.dom_throw(
                    DomExceptionKind::SecurityError,
                    &format!("Failed to execute '{method}' on 'History': cross-origin URL"),
                ));
            }
            to.to_string()
        }
    };
    // Serializing may throw (DataCloneError on a DOM node), and must do so
    // before anything is mutated. `undefined` reads back as `null`.
    let serialized = if data.is_nullish() {
        None
    } else {
        Some(cx.serialize(&data)?)
    };

    cx.state
        .dom
        .borrow_mut()
        .set_document_url_of(document, target.clone());
    let mut history = cx.state.frame.history.borrow_mut();
    let seq = history.document_seq();
    if replace {
        history.replace(target, serialized, seq);
    } else {
        history.push(target, serialized, seq);
    }
    Ok(())
}

/// HTML's "can have its URL rewritten": whether a document at `from` may take
/// the address `to` without a load. One whose address has no host may change the
/// fragment only, `file:` aside: this engine lets it move among local files.
fn can_be_rewritten(from: &Url, to: &Url) -> bool {
    use url::Position::{AfterQuery, BeforeScheme};
    if from.scheme() != to.scheme() {
        return false;
    }
    match (from.host_str(), to.host_str()) {
        (Some(ours), Some(theirs)) => {
            ours == theirs && from.port_or_known_default() == to.port_or_known_default()
        }
        (None, None) => {
            from.scheme() == "file"
                || from[BeforeScheme..AfterQuery] == to[BeforeScheme..AfterQuery]
        }
        _ => false,
    }
}
