//! `Location`: the document URL, readable component-wise and writable as a
//! navigation.
//!
//! A Location holds no state but the browsing context it is of, and every
//! getter reads the URL of the document that is there now. That is deliberate:
//! the document URL is one value with one owner, and a `<base href>` never moves
//! it.
//!
//! The document need not be the one the Location was made with. Script of
//! another window can keep it while the frame moves on, so each member asks
//! whether the document is of the reader's origin, as HTML says. Once the frame
//! is gone it is at `about:blank` and goes nowhere.
//!
//! Every setter *navigates*. It cannot navigate inline — the call runs under
//! live `RefCell` borrows on the DOM/style/layout engines, and committing a
//! document replaces all three — so it queues a [`PendingNavigation`] that the
//! page's event loop performs (ADR-0022). A fragment-only write comes out of
//! here indistinguishable from any other load; the page's classifier is what
//! turns it into a same-document navigation.
//!
//! Cross-origin writes are allowed. Navigating away from the current origin is
//! what a Location is *for*; the same-origin restriction belongs to
//! `History.pushState`, which changes the URL without loading.

use std::rc::Rc;

use oxidepage_base::{DomExceptionKind, FrameId};
use oxidepage_js::JsThrow;
use url::Url;

use crate::cx::BindCx;
use crate::imp::url_parts as parts;
use crate::state::{FrameShared, PendingNavigation};

/// What `this` is the location of, or `None` once it is gone.
///
/// The page itself is never gone while its script runs, and is asked no
/// further: there may be no table of frames to find it in.
fn place(cx: &BindCx<'_>, this: FrameId) -> Result<Option<Rc<FrameShared>>, JsThrow> {
    let own = &cx.state.frame;
    let place = if this == own.frame() && own.parent_frame().is_none() {
        Some(Rc::clone(own))
    } else {
        cx.live_frame(this)
    };
    match place {
        Some(place) if !cx.asking().frame.is_same_origin(&place) => Err(cx.dom_throw(
            DomExceptionKind::SecurityError,
            "Location: blocked a frame from accessing the address of a cross-origin frame",
        )),
        place => Ok(place),
    }
}

/// The URL of the document there, parsed. `None` for an opaque or unparseable
/// one (`about:blank` predecessors, embedder-supplied strings), which the whole
/// decomposition surface reports as `""` — a browser's opaque-origin Location.
fn part(cx: &BindCx<'_>, this: FrameId, f: impl FnOnce(&Url) -> String) -> Result<String, JsThrow> {
    let url = Url::parse(&href(cx, this)?).ok();
    Ok(url.map(|url| f(&url)).unwrap_or_default())
}

/// Queues a navigation of `place` to `url`. `replace` overwrites the current
/// session history entry instead of pushing one.
fn navigate_to(cx: &BindCx<'_>, place: &FrameShared, url: String, replace: bool, reload: bool) {
    place.request_navigation(PendingNavigation::Load {
        url,
        replace,
        body: None,
        reload,
        download: None,
        initiator: Some(cx.asking().frame.initiator()),
    });
}

/// Applies `f` to the parsed document URL and navigates to the result. An
/// unparseable document URL leaves nothing to modify, so the setter is a
/// silent no-op — the same "on failure, do nothing" the URL standard gives the
/// decomposition setters.
fn update(cx: &BindCx<'_>, this: FrameId, f: impl FnOnce(&mut Url)) -> Result<(), JsThrow> {
    if let Some(place) = place(cx, this)?
        && let Ok(mut url) = Url::parse(&place.document_url())
    {
        f(&mut url);
        navigate_to(cx, &place, url.to_string(), false, false);
    }
    Ok(())
}

/// The document URL as a string. Also `toString`, via the IDL stringifier.
pub(crate) fn href(cx: &BindCx<'_>, this: FrameId) -> Result<String, JsThrow> {
    Ok(place(cx, this)?.map_or_else(|| String::from("about:blank"), |place| place.document_url()))
}

/// `location.href = "..."` — resolved against the document URL, exactly like
/// `assign()`.
pub(crate) fn set_href(cx: &BindCx<'_>, this: FrameId, value: String) -> Result<(), JsThrow> {
    assign(cx, this, value)
}

pub(crate) fn origin(cx: &BindCx<'_>, this: FrameId) -> Result<String, JsThrow> {
    part(cx, this, parts::origin)
}

pub(crate) fn protocol(cx: &BindCx<'_>, this: FrameId) -> Result<String, JsThrow> {
    part(cx, this, parts::protocol)
}

pub(crate) fn set_protocol(cx: &BindCx<'_>, this: FrameId, value: String) -> Result<(), JsThrow> {
    update(cx, this, |url| parts::set_protocol(url, &value))
}

pub(crate) fn host(cx: &BindCx<'_>, this: FrameId) -> Result<String, JsThrow> {
    part(cx, this, parts::host)
}

pub(crate) fn set_host(cx: &BindCx<'_>, this: FrameId, value: String) -> Result<(), JsThrow> {
    update(cx, this, |url| parts::set_host(url, &value))
}

pub(crate) fn hostname(cx: &BindCx<'_>, this: FrameId) -> Result<String, JsThrow> {
    part(cx, this, parts::hostname)
}

pub(crate) fn set_hostname(cx: &BindCx<'_>, this: FrameId, value: String) -> Result<(), JsThrow> {
    update(cx, this, |url| parts::set_hostname(url, &value))
}

pub(crate) fn port(cx: &BindCx<'_>, this: FrameId) -> Result<String, JsThrow> {
    part(cx, this, parts::port)
}

pub(crate) fn set_port(cx: &BindCx<'_>, this: FrameId, value: String) -> Result<(), JsThrow> {
    update(cx, this, |url| parts::set_port(url, &value))
}

pub(crate) fn pathname(cx: &BindCx<'_>, this: FrameId) -> Result<String, JsThrow> {
    part(cx, this, parts::pathname)
}

pub(crate) fn set_pathname(cx: &BindCx<'_>, this: FrameId, value: String) -> Result<(), JsThrow> {
    update(cx, this, |url| parts::set_pathname(url, &value))
}

pub(crate) fn search(cx: &BindCx<'_>, this: FrameId) -> Result<String, JsThrow> {
    part(cx, this, parts::search)
}

pub(crate) fn set_search(cx: &BindCx<'_>, this: FrameId, value: String) -> Result<(), JsThrow> {
    update(cx, this, |url| parts::set_search(url, &value))
}

pub(crate) fn hash(cx: &BindCx<'_>, this: FrameId) -> Result<String, JsThrow> {
    part(cx, this, parts::hash)
}

/// `location.hash = "#x"`. Queued as an ordinary load whose URL differs from
/// the current one only in the fragment; the page's classifier recognises that
/// and performs a same-document navigation (`hashchange`, no request).
///
/// **Not** `url_parts::set_hash`, which is the *URL* standard's setter and maps
/// `""` to a null fragment. HTML's Location setter always leaves a fragment —
/// the empty one for `""` — and that difference is load-bearing here: a null
/// fragment would make `location.hash = ""` fail the fragment test and reload
/// the document instead of scrolling to the top of it.
///
/// It also returns early when the fragment is unchanged, so re-assigning the
/// same hash is not a navigation at all (and grows neither the history nor the
/// `hashchange` stream).
pub(crate) fn set_hash(cx: &BindCx<'_>, this: FrameId, value: String) -> Result<(), JsThrow> {
    let Some(place) = place(cx, this)? else {
        return Ok(());
    };
    let Ok(mut url) = Url::parse(&place.document_url()) else {
        return Ok(());
    };
    let fragment = value.strip_prefix('#').unwrap_or(&value);
    if url.fragment().unwrap_or_default() == fragment {
        return Ok(());
    }
    url.set_fragment(Some(fragment));
    navigate_to(cx, &place, url.to_string(), false, false);
    Ok(())
}

/// `location.assign(url)`: navigate, pushing a session-history entry.
pub(crate) fn assign(cx: &BindCx<'_>, this: FrameId, url: String) -> Result<(), JsThrow> {
    go(cx, this, &url, false)
}

/// `location.replace(url)`: navigate *without* growing the session history.
pub(crate) fn replace(cx: &BindCx<'_>, this: FrameId, url: String) -> Result<(), JsThrow> {
    go(cx, this, &url, true)
}

/// `location.reload()`: re-fetch the current URL, bypassing the HTTP cache and
/// replacing the current entry rather than pushing a duplicate.
pub(crate) fn reload(cx: &BindCx<'_>, this: FrameId) -> Result<(), JsThrow> {
    if let Some(place) = place(cx, this)? {
        navigate_to(cx, &place, place.document_url(), true, true);
    }
    Ok(())
}

fn go(cx: &BindCx<'_>, this: FrameId, url: &str, replace: bool) -> Result<(), JsThrow> {
    if let Some(place) = place(cx, this)? {
        navigate_to(cx, &place, resolve(cx, url)?, replace, false);
    }
    Ok(())
}

/// Resolves `url` against the URL of the document whose script navigates, which
/// may be another window's. A value that will not parse is a `SyntaxError`, as
/// HTML's "location-object navigate" specifies.
fn resolve(cx: &BindCx<'_>, url: &str) -> Result<String, JsThrow> {
    let base = cx.asking().frame.document_url();
    let joined = Url::parse(&base)
        .and_then(|base| base.join(url))
        .or_else(|_| Url::parse(url));
    joined.map(|u| u.to_string()).map_err(|_| {
        cx.dom_throw(
            DomExceptionKind::SyntaxError,
            &format!("Location: `{url}` is not a valid URL"),
        )
    })
}
