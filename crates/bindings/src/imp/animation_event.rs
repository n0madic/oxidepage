//! `AnimationEvent`, and what it has in common with `TransitionEvent`.

use oxidepage_js::{HostCall, JsThrow, JsValue};

use crate::cx::BindCx;
use crate::events::{AnimationFields, EventData, UiKind, UiPayload};
use crate::imp::event::{EventRef, parse_event_init};
use crate::imp::ui_event::{member, member_string, payload};

pub(crate) fn constructor(
    cx: &BindCx<'_>,
    _call: &HostCall,
    event_type: String,
    init: JsValue,
) -> Result<JsValue, JsThrow> {
    let fields = parse_fields(cx, &init, "animationName")?;
    construct(
        cx,
        event_type,
        &init,
        "AnimationEvent",
        UiKind::Animation(fields),
    )
}

pub(crate) fn construct(
    cx: &BindCx<'_>,
    event_type: String,
    init: &JsValue,
    interface: &'static str,
    kind: UiKind,
) -> Result<JsValue, JsThrow> {
    let (bubbles, cancelable, composed) = parse_event_init(cx, init);
    let mut data = EventData::new(event_type, bubbles, cancelable, composed);
    data.time_stamp = cx.now_ms();
    data.ui = Some(Box::new(UiPayload::new(kind)));
    let (value, _) = cx.new_event_object(interface, data)?;
    Ok(value)
}

/// The members of both dictionaries, of which only the first differs in name.
pub(crate) fn parse_fields(
    cx: &BindCx<'_>,
    init: &JsValue,
    name: &str,
) -> Result<Box<AnimationFields>, JsThrow> {
    let elapsed = match member(cx, init, "elapsedTime") {
        None => 0.0,
        Some(value) => {
            let number = cx.scope.coerce_number(&value).map_err(JsThrow::from)?;
            if !number.is_finite() {
                return Err(JsThrow::Type("elapsedTime is not a finite number".into()));
            }
            number
        }
    };
    Ok(Box::new(AnimationFields {
        name: member_string(cx, init, name),
        elapsed,
        pseudo_element: member_string(cx, init, "pseudoElement"),
    }))
}

fn fields<T>(this: &EventRef, read: impl FnOnce(&AnimationFields) -> T) -> Result<T, JsThrow> {
    payload(this, "AnimationEvent", |p| match &p.kind {
        UiKind::Animation(fields) => Some(read(fields)),
        _ => None,
    })
}

pub(crate) fn animation_name(_cx: &BindCx<'_>, this: EventRef) -> Result<String, JsThrow> {
    fields(&this, |f| f.name.clone())
}

pub(crate) fn elapsed_time(_cx: &BindCx<'_>, this: EventRef) -> Result<f64, JsThrow> {
    fields(&this, |f| f.elapsed)
}

pub(crate) fn pseudo_element(_cx: &BindCx<'_>, this: EventRef) -> Result<String, JsThrow> {
    fields(&this, |f| f.pseudo_element.clone())
}
