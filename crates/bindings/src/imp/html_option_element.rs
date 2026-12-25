//! `HTMLOptionElement`.
//!
//! `selected` is form state (the dirty *selectedness* flag); `defaultSelected`
//! reflects the `selected` content attribute. Setting `selected` in a
//! single-selection `<select>` must deselect the siblings, which the DOM does.

use oxidepage_base::NodeId;
use oxidepage_js::{HostCall, JsThrow, JsValue};

use crate::cx::BindCx;
use crate::imp::reflect::{bool_reflector, set_string, string_reflector};

pub(crate) use crate::imp::form_support::form;

bool_reflector!(disabled, set_disabled, "disabled");
string_reflector!(label, set_label, "label");
bool_reflector!(default_selected, set_default_selected, "selected");

/// `new Option(text, value, defaultSelected, selected)`.
///
/// `selected` decides alone whether the option starts out selected: without it
/// one that is selected by default is not.
pub(crate) fn factory_option(
    cx: &BindCx<'_>,
    _call: &HostCall,
    text: String,
    value: Option<String>,
    default_selected: bool,
    selected: bool,
) -> Result<JsValue, JsThrow> {
    let document = cx.state.frame.document();
    let option = super::document::create_element(cx, document, "option".to_owned(), JsValue::Null)?;
    if !text.is_empty() {
        super::node::set_text_content(cx, option, Some(text))?;
    }
    if let Some(value) = value {
        set_string(cx, option, "value", value);
    }
    if default_selected {
        set_default_selected(cx, option, true)?;
    }
    // Set apart from the attribute only where the two differ. Being constructed
    // does not make an option dirty, so a `selected` attribute it gets later
    // still selects it.
    if selected != default_selected {
        cx.state
            .dom
            .borrow_mut()
            .set_option_selected(option, selected);
    }
    cx.node_to_js(option)
}

/// `option.value` falls back to the option's text when the attribute is absent
/// — handled in the DOM, so this is the shared getter.
pub(crate) use crate::imp::form_support::value;

pub(crate) fn set_value(cx: &BindCx<'_>, this: NodeId, value: String) -> Result<(), JsThrow> {
    // Unlike `<input>`, `option.value` is a plain reflection of the content
    // attribute — there is no dirty value flag on an option.
    set_string(cx, this, "value", value);
    Ok(())
}

pub(crate) fn text(cx: &BindCx<'_>, this: NodeId) -> Result<String, JsThrow> {
    Ok(cx.state.dom.borrow().option_text(this))
}

pub(crate) fn set_text(cx: &BindCx<'_>, this: NodeId, value: String) -> Result<(), JsThrow> {
    super::node::set_text_content(cx, this, Some(value))
}

pub(crate) fn selected(cx: &BindCx<'_>, this: NodeId) -> Result<bool, JsThrow> {
    Ok(cx.state.dom.borrow().checkedness(this))
}

pub(crate) fn set_selected(cx: &BindCx<'_>, this: NodeId, value: bool) -> Result<(), JsThrow> {
    cx.state.dom.borrow_mut().set_option_selected(this, value);
    Ok(())
}

/// The option's index in its `<select>`'s option list, or 0 when it has none.
pub(crate) fn index(cx: &BindCx<'_>, this: NodeId) -> Result<f64, JsThrow> {
    let dom = cx.state.dom.borrow();
    let Some(select) = dom.owner_select(this) else {
        return Ok(0.0);
    };
    let index = dom
        .select_options(select)
        .iter()
        .position(|&o| o == this)
        .unwrap_or(0);
    Ok(index as f64)
}
