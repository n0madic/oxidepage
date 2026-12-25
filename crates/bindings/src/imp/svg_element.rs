//! `SVGElement` implementation: `dataset` and `nonce`, the `HTMLOrSVGElement`
//! mixin's, backed exactly like [`crate::imp::html_element`]'s.

use oxidepage_base::NodeId;
use oxidepage_js::{JsThrow, JsValue};

use crate::cx::BindCx;
pub(crate) use crate::imp::html_element::{nonce, set_nonce};

/// `svgElement.dataset` — the live `DOMStringMap` over the element's `data-*`
/// attributes. `[SameObject]`, so repeated reads return one cached Proxy.
pub(crate) fn dataset(cx: &BindCx<'_>, this: NodeId) -> Result<JsValue, JsThrow> {
    cx.same_object(this, "dataset", |cx| cx.new_dataset(this))
}
