//! `DocumentFragment` implementation.

use oxidepage_js::{HostCall, JsThrow, JsValue};

use crate::cx::BindCx;

pub(crate) fn constructor(cx: &BindCx<'_>, _call: &HostCall) -> Result<JsValue, JsThrow> {
    let document = cx.state.frame.document();
    let mut dom = cx.state.dom.borrow_mut();
    let node = dom.create_document_fragment_in(document);
    drop(dom);
    cx.node_to_js(node)
}
