//! `DedicatedWorkerGlobalScope`: the worker's end of the pair `Worker` is the
//! page's end of.

use oxidepage_js::{JsThrow, JsValue};

use super::worker_global_scope::scope_of;
use crate::cx::BindCx;
use crate::events::EventTargetKey;

pub(crate) fn name(cx: &BindCx<'_>, _this: EventTargetKey) -> Result<String, JsThrow> {
    Ok(scope_of(cx)?.name.clone())
}

pub(crate) fn post_message(
    cx: &BindCx<'_>,
    _this: EventTargetKey,
    message: JsValue,
    transfer_or_options: JsValue,
) -> Result<(), JsThrow> {
    // Given up before the message goes: the worker waits when too much is on
    // its way, but it is never refused.
    let message = cx
        .serialize_posted(&message, &transfer_or_options)?
        .detach(cx)?;
    scope_of(cx)?.host.post_message(message);
    Ok(())
}

pub(crate) fn close(cx: &BindCx<'_>, _this: EventTargetKey) -> Result<(), JsThrow> {
    scope_of(cx)?.host.close();
    Ok(())
}
