//! `ErrorEvent`: an uncaught exception, as an event.

use oxidepage_js::{HostCall, JsThrow, JsValue};

use crate::cx::BindCx;
use crate::events::{ErrorPayload, EventData, EventDetail};
use crate::imp::event::{EventRef, parse_event_init};
use crate::imp::ui_event::{member, member_string, member_u32};

pub(crate) fn constructor(
    cx: &BindCx<'_>,
    _call: &HostCall,
    event_type: String,
    init: JsValue,
) -> Result<JsValue, JsThrow> {
    let (bubbles, cancelable, composed) = parse_event_init(cx, &init);
    let mut data = EventData::new(event_type, bubbles, cancelable, composed);
    data.time_stamp = cx.now_ms();
    data.error = Some(Box::new(ErrorPayload {
        message: member_string(cx, &init, "message"),
        filename: member_string(cx, &init, "filename"),
        lineno: member_u32(cx, &init, "lineno"),
        colno: member_u32(cx, &init, "colno"),
    }));
    data.detail = EventDetail::Value {
        world: cx.state.id,
        value: member(cx, &init, "error").unwrap_or(JsValue::Undefined),
    };
    let (value, data) = cx.new_event_object("ErrorEvent", data)?;
    cx.own_event_value(&data);
    Ok(value)
}

/// Reads one field, or throws for an event that is not an `ErrorEvent`.
fn field<T>(this: &EventRef, read: impl FnOnce(&ErrorPayload) -> T) -> Result<T, JsThrow> {
    this.borrow()
        .error
        .as_deref()
        .map(read)
        .ok_or_else(|| JsThrow::Type("receiver is not an ErrorEvent".into()))
}

pub(crate) fn message(_cx: &BindCx<'_>, this: EventRef) -> Result<String, JsThrow> {
    field(&this, |error| error.message.clone())
}

pub(crate) fn filename(_cx: &BindCx<'_>, this: EventRef) -> Result<String, JsThrow> {
    field(&this, |error| error.filename.clone())
}

pub(crate) fn lineno(_cx: &BindCx<'_>, this: EventRef) -> Result<f64, JsThrow> {
    field(&this, |error| f64::from(error.lineno))
}

pub(crate) fn colno(_cx: &BindCx<'_>, this: EventRef) -> Result<f64, JsThrow> {
    field(&this, |error| f64::from(error.colno))
}

/// The thrown value itself; `null` in a world it does not belong to.
pub(crate) fn error(cx: &BindCx<'_>, this: EventRef) -> Result<JsValue, JsThrow> {
    field(&this, |_| ())?;
    Ok(this.borrow().detail.value_in(cx.state.id))
}
