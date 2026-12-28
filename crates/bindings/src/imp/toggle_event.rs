//! `ToggleEvent`.

use oxidepage_js::{HostCall, JsThrow, JsValue};

use crate::cx::BindCx;
use crate::events::{ToggleFields, UiKind};
use crate::imp::animation_event::construct;
use crate::imp::event::EventRef;
use crate::imp::ui_event::{member_string, payload};

pub(crate) fn constructor(
    cx: &BindCx<'_>,
    _call: &HostCall,
    event_type: String,
    init: JsValue,
) -> Result<JsValue, JsThrow> {
    let fields = Box::new(ToggleFields {
        old_state: member_string(cx, &init, "oldState"),
        new_state: member_string(cx, &init, "newState"),
    });
    construct(cx, event_type, &init, "ToggleEvent", UiKind::Toggle(fields))
}

fn fields<T>(this: &EventRef, read: impl FnOnce(&ToggleFields) -> T) -> Result<T, JsThrow> {
    payload(this, "ToggleEvent", |p| match &p.kind {
        UiKind::Toggle(fields) => Some(read(fields)),
        _ => None,
    })
}

pub(crate) fn old_state(_cx: &BindCx<'_>, this: EventRef) -> Result<String, JsThrow> {
    fields(&this, |f| f.old_state.clone())
}

pub(crate) fn new_state(_cx: &BindCx<'_>, this: EventRef) -> Result<String, JsThrow> {
    fields(&this, |f| f.new_state.clone())
}
