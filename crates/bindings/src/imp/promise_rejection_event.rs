//! `PromiseRejectionEvent`: a promise that nothing handles the rejection of, as
//! an event.

use oxidepage_js::{HostCall, JsThrow, JsValue};

use crate::cx::BindCx;
use crate::events::{EventData, EventDetail};
use crate::imp::event::{EventRef, parse_event_init};
use crate::imp::ui_event::member;

pub(crate) fn constructor(
    cx: &BindCx<'_>,
    _call: &HostCall,
    event_type: String,
    init: JsValue,
) -> Result<JsValue, JsThrow> {
    let (bubbles, cancelable, composed) = parse_event_init(cx, &init);
    let promise = match member(cx, &init, "promise") {
        Some(promise @ JsValue::Object(_)) => promise,
        _ => {
            return Err(JsThrow::Type(
                "PromiseRejectionEvent constructor: member promise is required and must be an \
                 object"
                    .into(),
            ));
        }
    };
    let mut data = EventData::new(event_type, bubbles, cancelable, composed);
    data.time_stamp = cx.now_ms();
    data.detail = EventDetail::Rejection {
        world: cx.state.id,
        promise,
        reason: member(cx, &init, "reason").unwrap_or(JsValue::Undefined),
    };
    let (value, data) = cx.new_event_object("PromiseRejectionEvent", data)?;
    cx.own_event_value(&data);
    Ok(value)
}

/// One of the two values; `null` in a world they do not belong to, and once the
/// window they were of is gone.
fn field(
    cx: &BindCx<'_>,
    this: &EventRef,
    pick: impl Fn(&JsValue, &JsValue) -> JsValue,
) -> Result<JsValue, JsThrow> {
    let event = this.borrow();
    if event.iface != "PromiseRejectionEvent" {
        return Err(JsThrow::Type(
            "receiver is not a PromiseRejectionEvent".into(),
        ));
    }
    Ok(match &event.detail {
        EventDetail::Rejection {
            world,
            promise,
            reason,
        } if cx.state.group.has(*world) => pick(promise, reason),
        _ => JsValue::Null,
    })
}

pub(crate) fn promise(cx: &BindCx<'_>, this: EventRef) -> Result<JsValue, JsThrow> {
    field(cx, &this, |promise, _| promise.clone())
}

pub(crate) fn reason(cx: &BindCx<'_>, this: EventRef) -> Result<JsValue, JsThrow> {
    field(cx, &this, |_, reason| reason.clone())
}
