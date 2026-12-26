//! `HTMLCanvasElement`: `getContext` reports unsupported contexts as `null`.
//!
//! The engine implements no canvas rendering context — neither `2d` nor any
//! WebGL flavour. The HTML spec still requires the *method* to exist and to
//! return `null` when the requested contextId is not supported; that null is
//! exactly what pages' feature-detection idioms
//! (`canvas.getContext('webgl') || …`) branch on, so a page degrades
//! gracefully instead of dying on a `TypeError` from an absent member.
//!
//! `width` and `height` are the size of the bitmap that there would be, which
//! the element is laid out by whether or not anything can draw on it.

use oxidepage_base::NodeId;
use oxidepage_dom::LocalName;
use oxidepage_dom::node::{DEFAULT_CANVAS_SIZE, attr_name, parse_non_negative_integer};
use oxidepage_js::{JsThrow, JsValue};

use crate::cx::BindCx;

pub(crate) fn get_context(
    _cx: &BindCx<'_>,
    _this: NodeId,
    _context_id: String,
    _options: JsValue,
) -> Result<JsValue, JsThrow> {
    Ok(JsValue::Null)
}

pub(crate) fn width(cx: &BindCx<'_>, this: NodeId) -> Result<f64, JsThrow> {
    Ok(f64::from(dimension(
        cx,
        this,
        "width",
        DEFAULT_CANVAS_SIZE.0,
    )))
}

pub(crate) fn set_width(cx: &BindCx<'_>, this: NodeId, value: u32) -> Result<(), JsThrow> {
    set_dimension(cx, this, "width", value, DEFAULT_CANVAS_SIZE.0);
    Ok(())
}

pub(crate) fn height(cx: &BindCx<'_>, this: NodeId) -> Result<f64, JsThrow> {
    Ok(f64::from(dimension(
        cx,
        this,
        "height",
        DEFAULT_CANVAS_SIZE.1,
    )))
}

pub(crate) fn set_height(cx: &BindCx<'_>, this: NodeId, value: u32) -> Result<(), JsThrow> {
    set_dimension(cx, this, "height", value, DEFAULT_CANVAS_SIZE.1);
    Ok(())
}

fn dimension(cx: &BindCx<'_>, this: NodeId, name: &str, default: u32) -> u32 {
    let dom = cx.state.dom.borrow();
    dom.node(this)
        .as_element()
        .and_then(|el| el.attr(&attr_name(LocalName::from(name))))
        .and_then(|value| parse_non_negative_integer(value))
        .unwrap_or(default)
}

/// A number that the attribute could not give back becomes the default.
fn set_dimension(cx: &BindCx<'_>, this: NodeId, name: &str, value: u32, default: u32) {
    let value = i32::try_from(value).map_or(default, i32::unsigned_abs);
    crate::imp::reflect::set_u32(cx, this, name, value);
}
