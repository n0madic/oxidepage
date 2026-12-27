//! `TransitionEvent`.

use oxidepage_js::{HostCall, JsThrow, JsValue};

use crate::cx::BindCx;
use crate::events::{AnimationFields, UiKind};
use crate::imp::animation_event::{construct, parse_fields};
use crate::imp::event::EventRef;
use crate::imp::ui_event::payload;

pub(crate) fn constructor(
    cx: &BindCx<'_>,
    _call: &HostCall,
    event_type: String,
    init: JsValue,
) -> Result<JsValue, JsThrow> {
    let fields = parse_fields(cx, &init, "propertyName")?;
    construct(
        cx,
        event_type,
        &init,
        "TransitionEvent",
        UiKind::Transition(fields),
    )
}

fn fields<T>(this: &EventRef, read: impl FnOnce(&AnimationFields) -> T) -> Result<T, JsThrow> {
    payload(this, "TransitionEvent", |p| match &p.kind {
        UiKind::Transition(fields) => Some(read(fields)),
        _ => None,
    })
}

pub(crate) fn property_name(_cx: &BindCx<'_>, this: EventRef) -> Result<String, JsThrow> {
    fields(&this, |f| f.name.clone())
}

pub(crate) fn elapsed_time(_cx: &BindCx<'_>, this: EventRef) -> Result<f64, JsThrow> {
    fields(&this, |f| f.elapsed)
}

pub(crate) fn pseudo_element(_cx: &BindCx<'_>, this: EventRef) -> Result<String, JsThrow> {
    fields(&this, |f| f.pseudo_element.clone())
}
