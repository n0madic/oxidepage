//! `MediaQueryList` state, handler property, and legacy listener aliases.

use std::rc::Rc;

use oxidepage_js::{JsThrow, JsValue};

use crate::cx::BindCx;
use crate::events::EventTargetKey;
use crate::imp::{event_target, xhr_event_target};
use crate::state::MediaQueryListData;

fn target(this: &MediaQueryListData) -> Result<EventTargetKey, JsThrow> {
    this.key
        .get()
        .map(EventTargetKey::MediaQueryList)
        .ok_or_else(|| JsThrow::Type("MediaQueryList is not installed".into()))
}

pub(crate) fn media(_cx: &BindCx<'_>, this: Rc<MediaQueryListData>) -> Result<String, JsThrow> {
    Ok(this.media.clone())
}

pub(crate) fn matches(_cx: &BindCx<'_>, this: Rc<MediaQueryListData>) -> Result<bool, JsThrow> {
    Ok(this.matches.get())
}

pub(crate) fn onchange(cx: &BindCx<'_>, this: Rc<MediaQueryListData>) -> Result<JsValue, JsThrow> {
    Ok(xhr_event_target::get(cx, target(&this)?, "change"))
}

pub(crate) fn set_onchange(
    cx: &BindCx<'_>,
    this: Rc<MediaQueryListData>,
    value: JsValue,
) -> Result<(), JsThrow> {
    let handler = cx.scope.is_function(&value).then_some(value);
    crate::handlers::assign(cx, target(&this)?, "change", handler);
    Ok(())
}

pub(crate) fn add_listener(
    cx: &BindCx<'_>,
    this: Rc<MediaQueryListData>,
    callback: JsValue,
) -> Result<(), JsThrow> {
    event_target::add_event_listener(
        cx,
        target(&this)?,
        "change".to_owned(),
        callback,
        JsValue::Bool(false),
    )
}

pub(crate) fn remove_listener(
    cx: &BindCx<'_>,
    this: Rc<MediaQueryListData>,
    callback: JsValue,
) -> Result<(), JsThrow> {
    event_target::remove_event_listener(
        cx,
        target(&this)?,
        "change".to_owned(),
        callback,
        JsValue::Bool(false),
    )
}
