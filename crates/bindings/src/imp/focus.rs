//! `focus()` and `blur()`, `activeElement`, and `autofocus`.
//!
//! Focus is a single element on the DOM tree, which also knows who can have it
//! (`oxidepage_dom::focus`), and moving it fires the four-event sequence browsers
//! fire. The `:focus` and `:focus-within` element states follow from the DOM, not
//! from here.

use oxidepage_base::NodeId;
use oxidepage_dom::DomTree;
use oxidepage_dom::focus::IsShown;
use oxidepage_js::{JsThrow, JsValue};
use oxidepage_layout::Align;

use crate::cx::BindCx;
use crate::imp::element::reveal;
use crate::imp::geometry_support::flush_layout;
use crate::imp::interaction::fire;
use crate::imp::ui_event::member_bool;

/// `HTMLElement.focus()`: the element, or what has the focus in its place.
pub(crate) fn focus(cx: &BindCx<'_>, this: NodeId, options: JsValue) -> Result<(), JsThrow> {
    let scrolls = !member_bool(cx, &options, "preventScroll");
    // A label that cannot have it gives it to its control, as in every browser.
    let element = {
        let dom = cx.state.dom.borrow();
        let is_label = dom
            .get(this)
            .and_then(|node| node.as_element())
            .is_some_and(|el| el.is_html_element() && &**el.local_name() == "label");
        if is_label && !dom.is_focusable(this) {
            dom.label_control(this)
        } else {
            Some(this)
        }
    };
    match element.and_then(|element| focus_target(cx, element)) {
        Some(target) => give_focus(cx, target, scrolls),
        None => Ok(()),
    }
}

/// What has the focus after `element` is asked to have it, if anything can.
pub(crate) fn focus_target(cx: &BindCx<'_>, element: NodeId) -> Option<NodeId> {
    {
        // Most of what is refused needs no layout.
        let dom = cx.state.dom.borrow();
        if !dom.is_focusable(element) && !dom.delegates_focus(element) {
            return None;
        }
    }
    with_shown(cx, element, |dom, is_shown| {
        dom.focus_target(element, is_shown)
    })
}

/// Calls `f` with the test that the DOM cannot make, for the elements in the
/// document of `node`.
pub(crate) fn with_shown<R>(
    cx: &BindCx<'_>,
    node: NodeId,
    f: impl FnOnce(&DomTree, IsShown<'_>) -> R,
) -> R {
    use style::computed_values::visibility::T as Visibility;
    flush_layout(cx, node, |dom, layout| {
        f(dom, &|id| {
            layout.generates_box(id)
                && dom.primary_style(id).is_some_and(|style| {
                    style.get_inherited_box().get_visibility() == &Visibility::Visible
                })
        })
    })
}

/// Moves the focus to an element that can have it, and `scrolls` so that it can be
/// seen: to the middle, unless it is in sight already.
pub(crate) fn give_focus(cx: &BindCx<'_>, to: NodeId, scrolls: bool) -> Result<(), JsThrow> {
    move_focus(cx, Some(to))?;
    // A listener may have given it to something else.
    if scrolls && cx.state.dom.borrow().focused() == Some(to) {
        reveal(cx, to, Align::CenterIfNeeded, Align::CenterIfNeeded);
    }
    Ok(())
}

/// `autofocus` for `element`, whose turn it is, once the page is shown. Whether it
/// has the focus now, or something in it.
pub fn focus_automatically(cx: &BindCx<'_>, element: NodeId) -> Result<bool, JsThrow> {
    let Some(target) = focus_target(cx, element) else {
        return Ok(false);
    };
    cx.state.dom.borrow_mut().end_autofocus();
    give_focus(cx, target, /* scrolls */ true)?;
    Ok(true)
}

/// `HTMLElement.blur()`: only the element that has the focus can lose it, or the
/// shadow host that passes it on to what is in it.
pub(crate) fn blur(cx: &BindCx<'_>, this: NodeId) -> Result<(), JsThrow> {
    let has_focus = {
        let dom = cx.state.dom.borrow();
        dom.focused()
            .is_some_and(|focused| focused == this || dom.has_delegated_focus(this, focused))
    };
    if has_focus {
        move_focus(cx, None)?;
    }
    Ok(())
}

/// Moves the focus: to an element that can have it, or away.
pub(crate) fn move_focus(cx: &BindCx<'_>, to: Option<NodeId>) -> Result<(), JsThrow> {
    // The DOM performs the move and reports which elements changed, updating
    // `:focus`/`:focus-within` on both ancestor chains. The borrow is released
    // before any event fires — listeners will re-enter the DOM.
    let (blurred, focused) = cx.state.dom.borrow_mut().set_focused(to);

    // A text control fires `change` on **blur**, and only when the value
    // actually differs from the one it had when focus arrived — which is why
    // the snapshot is taken below rather than derived. Getting this wrong is
    // invisible to a unit test that only checks the final value, and breaks
    // every form that validates on `change`.
    //
    // It fires before `blur`, as the spec's "user agent must... fire change,
    // then unfocus" orders it.
    if let Some(old) = blurred {
        let owed = {
            let dom = cx.state.dom.borrow();
            dom.is_text_entry(old)
                .then(|| dom.value_at_focus(old))
                .flatten()
                .is_some_and(|before| before != dom.form_value(old))
        };
        cx.state.dom.borrow_mut().set_value_at_focus(old, None);
        if owed {
            fire(cx, old, "change", true, false)?;
        }
    }
    if let Some(new) = focused {
        let value = {
            let dom = cx.state.dom.borrow();
            dom.is_text_entry(new).then(|| dom.form_value(new))
        };
        if let Some(value) = value {
            cx.state
                .dom
                .borrow_mut()
                .set_value_at_focus(new, Some(value));
            // Focus places a collapsed caret at the end of the value, which is
            // where typing continues from — but only when nothing asked for a
            // selection by name. A driver may select *before* it focuses
            // (Playwright's `fill` runs `select()` then `focus()`), and
            // collapsing there would append its replacement text instead of
            // replacing the value.
            if !cx.state.dom.borrow().selection_explicit(new) {
                let end = cx.state.dom.borrow().form_value(new).encode_utf16().count();
                cx.state.dom.borrow_mut().collapse_selection_to(new, end);
            }
        }
    }

    // Each half names the other as `relatedTarget`: on `blur` that is the
    // element gaining focus, on `focus` the one that lost it. A focus manager
    // reads it to decide whether focus left its subtree at all.
    if let Some(old) = blurred {
        fire_focus(cx, old, "blur", false, focused)?;
        fire_focus(cx, old, "focusout", true, focused)?;
    }
    if let Some(new) = focused {
        fire_focus(cx, new, "focus", false, blurred)?;
        fire_focus(cx, new, "focusin", true, blurred)?;
    }
    crate::microtask_checkpoint(cx);
    Ok(())
}

/// Fires one half of a focus transfer as a real `FocusEvent`.
fn fire_focus(
    cx: &BindCx<'_>,
    target: NodeId,
    event_type: &str,
    bubbles: bool,
    related: Option<NodeId>,
) -> Result<(), JsThrow> {
    let mut data = crate::events::EventData::new(
        event_type.to_owned(),
        bubbles,
        /* cancelable */ false,
        /* composed */ true,
    );
    data.is_trusted = true;
    data.time_stamp = cx.now_ms();
    // The payload pins the related node for as long as the event lives, and
    // stores no wrapper — see `MouseFields::related`.
    let related = related.map(|id| crate::events::PinnedNode::new(&cx.state.dom, id));
    let mut payload = crate::events::UiPayload::new(crate::events::UiKind::Focus { related });
    payload.view = Some(cx.frame_for(target).frame());
    data.ui = Some(Box::new(payload));
    let data = cx.new_event_data("FocusEvent", data);
    crate::events::dispatch_event(cx, crate::events::EventTargetKey::Node(target), &data)?;
    Ok(())
}

/// `document.activeElement`, or that of a shadow root: the focused element as
/// `root` sees it. The page has one focus, but the answer is per tree: for what is
/// in a shadow tree it is the host, and for what is in a frame it is the `<iframe>`
/// (ADR-0035 D8), which lets a page tell "somewhere in there" from "nowhere".
fn focused_in(dom: &DomTree, root: NodeId) -> Option<NodeId> {
    let mut node = dom.focused()?;
    // Bounded, like every other frame-crossing walk here: a cycle is
    // impossible by construction — `content_document_owners` is an index
    // the page maintains — but this runs on the page thread with the
    // `dom` borrow held, so an unbounded loop over a corrupted index
    // would hang the process rather than answer wrongly.
    for _ in 0..=crate::state::MAX_FRAME_DESCENT {
        if let Some(seen) = dom.as_seen_from(node, root) {
            return Some(seen);
        }
        node = dom.owner_of_content_document(dom.containing_document(node)?)?;
    }
    None
}

/// `ShadowRoot.activeElement`.
pub(crate) fn active_element_of_shadow_root(cx: &BindCx<'_>, this: NodeId) -> Option<NodeId> {
    focused_in(&cx.state.dom.borrow(), this)
}

/// `document.activeElement`: the focused element, or `<body>` when nothing has
/// focus — the fallback every browser reports, and what jQuery's
/// `safeActiveElement()` expects.
pub(crate) fn active_element(cx: &BindCx<'_>, this: NodeId) -> Result<Option<NodeId>, JsThrow> {
    // Only a *rendered* document has a focus ring; an inert `DOMParser` /
    // `createHTMLDocument` document reports null (ADR-0017).
    let focused = {
        let dom = cx.state.dom.borrow();
        if !dom.is_rendered_root(this) {
            return Ok(None);
        }
        focused_in(&dom, this)
    };
    // The borrow must be released: `html_child_of_root` takes its own.
    Ok(focused.or_else(|| super::document::html_child_of_root(cx, this, &["body", "frameset"])))
}
