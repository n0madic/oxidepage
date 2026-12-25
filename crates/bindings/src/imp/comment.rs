//! `Comment` implementation.

use oxidepage_js::{HostCall, JsThrow, JsValue};

use crate::cx::BindCx;

pub(crate) fn constructor(
    cx: &BindCx<'_>,
    _call: &HostCall,
    data: String,
) -> Result<JsValue, JsThrow> {
    let document = cx.state.frame.document();
    let mut dom = cx.state.dom.borrow_mut();
    let node = dom.create_comment_in(document, data.into());
    drop(dom);
    cx.node_to_js(node)
}
