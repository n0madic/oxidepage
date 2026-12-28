//! `HTMLDialogElement`: opening and closing it, and where the focus goes
//! (ADR-0064). Being modal is being in the top layer of the document, which
//! `oxidepage_dom::top_layer` knows about, with all that follows from it.

use oxidepage_base::{DomExceptionKind, NodeId};
use oxidepage_dom::DomTree;
use oxidepage_js::JsThrow;

use crate::cx::BindCx;
use crate::events::fire_toggle_event;
use crate::imp::geometry_support::flush_layout;
use crate::imp::interaction::{fire_trusted_event, set_focus_from_input};
use crate::imp::reflect::bool_reflector;

bool_reflector!(open, set_open, "open");

pub(crate) fn return_value(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    Ok(cx.state.dom.borrow().dialog_return_value(this).to_owned())
}

pub(crate) fn set_return_value(
    cx: &BindCx<'_>,
    this: NodeId,
    value: String,
) -> Result<(), JsThrow> {
    cx.state
        .dom
        .borrow_mut()
        .set_dialog_return_value(this, value);
    Ok(())
}

pub(crate) fn show(cx: &BindCx<'_>, this: NodeId) -> Result<(), JsThrow> {
    let (is_open, is_modal) = state(cx, this);
    if is_open {
        return if is_modal {
            Err(invalid_state(
                cx,
                "show",
                "the dialog is open as a modal one",
            ))
        } else {
            Ok(())
        };
    }
    if !tell_before(cx, this, true)? || state(cx, this).0 {
        return Ok(());
    }
    open_it(cx, this, false);
    focus_in(cx, this)
}

pub(crate) fn show_modal(cx: &BindCx<'_>, this: NodeId) -> Result<(), JsThrow> {
    let throw = |why| Err(invalid_state(cx, "showModal", why));
    match state(cx, this) {
        (true, true) => return Ok(()),
        (true, false) => return throw("the dialog is open already, and not as a modal one"),
        (false, _) => {}
    }
    if !is_rendered(cx, this) {
        return throw("the dialog is not in a document that is shown");
    }
    if !tell_before(cx, this, true)? || state(cx, this).0 || !is_rendered(cx, this) {
        return Ok(());
    }
    open_it(cx, this, true);
    focus_in(cx, this)
}

pub(crate) fn close(
    cx: &BindCx<'_>,
    this: NodeId,
    return_value: Option<String>,
) -> Result<(), JsThrow> {
    if !state(cx, this).0 {
        return Ok(());
    }
    tell_before(cx, this, false)?;
    let (is_open, was_modal) = state(cx, this);
    if !is_open {
        return Ok(());
    }
    // Where the focus goes: back, unless the user has taken it out of the dialog
    // themselves. It may have nowhere to go back to.
    let refocus = {
        let mut dom = cx.state.dom.borrow_mut();
        dom.note_toggle(this, false);
        dom.remove_attribute(this, &open_name());
        dom.remove_from_top_layer(this);
        if let Some(value) = return_value {
            dom.set_dialog_return_value(this, value);
        }
        let was_inside = dom
            .focused()
            .is_some_and(|focused| dom.is_shown_within(focused, this));
        let previous = dom.take_previously_focused(this);
        let previous = previous.filter(|&previous| dom.is_focusable(previous));
        (was_inside || (was_modal && previous.is_some())).then_some(previous)
    };
    if let Some(to) = refocus {
        set_focus_from_input(cx, to)?;
    }
    cx.state.dom.borrow_mut().note_closed(this);
    Ok(())
}

/// What the user's wish to close `dialog` does, which is a press of Escape: the
/// page may refuse it.
pub(crate) fn request_close(cx: &BindCx<'_>, dialog: NodeId) -> Result<(), JsThrow> {
    if fire_trusted_event(cx, dialog, "cancel", false, true)? {
        close(cx, dialog, None)?;
    }
    Ok(())
}

/// Whether it is open, and whether it is a modal one.
fn state(cx: &BindCx<'_>, dialog: NodeId) -> (bool, bool) {
    let dom = cx.state.dom.borrow();
    (dom.is_open_dialog(dialog), dom.is_in_top_layer(dialog))
}

/// Whether it is in the document of a page or a frame.
fn is_rendered(cx: &BindCx<'_>, dialog: NodeId) -> bool {
    let dom = cx.state.dom.borrow();
    dom.get(dialog)
        .is_some_and(oxidepage_dom::Node::is_connected)
}

fn invalid_state(cx: &BindCx<'_>, member: &str, why: &str) -> JsThrow {
    cx.dom_throw(
        DomExceptionKind::InvalidStateError,
        &format!("{member}: {why}"),
    )
}

fn open_name() -> oxidepage_dom::QualName {
    oxidepage_dom::node::attr_name("open".into())
}

/// Fires `beforetoggle`. Whether to go on; there is no stopping a dialog from
/// being closed.
fn tell_before(cx: &BindCx<'_>, dialog: NodeId, opens: bool) -> Result<bool, JsThrow> {
    let toggle = oxidepage_dom::Toggle {
        element: dialog,
        was_open: !opens,
        is_open: opens,
    };
    fire_toggle_event(cx, "beforetoggle", &toggle, /* cancelable */ opens)
}

fn open_it(cx: &BindCx<'_>, dialog: NodeId, modal: bool) {
    let mut dom = cx.state.dom.borrow_mut();
    dom.note_toggle(dialog, true);
    dom.set_attribute(dialog, open_name(), "".into());
    if modal {
        dom.add_to_top_layer(dialog);
    }
    dom.remember_focused(dialog);
}

/// The standard's "dialog focusing steps".
fn focus_in(cx: &BindCx<'_>, dialog: NodeId) -> Result<(), JsThrow> {
    let candidates = cx.state.dom.borrow().dialog_focus_candidates(dialog);
    let to = flush_layout(cx, dialog, |dom, layout| {
        candidates
            .into_iter()
            .chain([dialog])
            .find(|&id| dom.is_focusable(id) && layout.generates_box(id) && is_visible(dom, id))
    });
    let lost = {
        let dom = cx.state.dom.borrow();
        dom.focused().is_some_and(|focused| dom.is_inert(focused))
    };
    if to.is_some() || lost {
        set_focus_from_input(cx, to)?;
    }
    Ok(())
}

fn is_visible(dom: &DomTree, id: NodeId) -> bool {
    use style::computed_values::visibility::T as Visibility;
    dom.primary_style(id)
        .is_some_and(|style| style.get_inherited_box().get_visibility() == &Visibility::Visible)
}
