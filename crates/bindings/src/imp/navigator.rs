//! Practical, immutable `Navigator` identity and capability surface.

use std::rc::Rc;

use oxidepage_js::{JsThrow, JsValue};
use oxidepage_net::{Credentials, NetRequest, RequestMode, ResourceType};

use crate::cx::BindCx;
use crate::netdata::PendingNet;
use crate::state::NavigatorData;

/// How many bytes of beacons may be on their way at once (Fetch's quota for
/// `keepalive` requests).
const MAX_BEACON_BYTES: usize = 64 * 1024;

macro_rules! string_getter {
    ($name:ident, $field:ident) => {
        pub(crate) fn $name(_cx: &BindCx<'_>, this: Rc<NavigatorData>) -> Result<String, JsThrow> {
            Ok(this.$field.clone())
        }
    };
}

pub(crate) fn app_code_name(_cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<String, JsThrow> {
    Ok("Mozilla".to_owned())
}

pub(crate) fn app_name(_cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<String, JsThrow> {
    Ok("Netscape".to_owned())
}

pub(crate) fn app_version(_cx: &BindCx<'_>, this: Rc<NavigatorData>) -> Result<String, JsThrow> {
    if this.user_agent.starts_with("Mozilla/5.0 (") {
        Ok(this.user_agent["Mozilla/".len()..].to_owned())
    } else {
        Ok(String::new())
    }
}

string_getter!(platform, platform);

pub(crate) fn product(_cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<String, JsThrow> {
    Ok("Gecko".to_owned())
}

pub(crate) fn product_sub(_cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<String, JsThrow> {
    Ok("20030107".to_owned())
}

string_getter!(user_agent, user_agent);
string_getter!(vendor, vendor);

pub(crate) fn vendor_sub(_cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<String, JsThrow> {
    Ok(String::new())
}

pub(crate) fn language(_cx: &BindCx<'_>, this: Rc<NavigatorData>) -> Result<String, JsThrow> {
    Ok(this.languages.borrow().first().cloned().unwrap_or_default())
}

pub(crate) fn languages(cx: &BindCx<'_>, this: Rc<NavigatorData>) -> Result<JsValue, JsThrow> {
    if let Some(value) = cx.state.languages_js.borrow().clone() {
        return Ok(value);
    }
    let values: Vec<JsValue> = this
        .languages
        .borrow()
        .iter()
        .cloned()
        .map(JsValue::String)
        .collect();
    let array = JsValue::Object(cx.scope.new_array(&values).map_err(JsThrow::from)?);
    let frozen = cx.freeze(&array)?;
    *cx.state.languages_js.borrow_mut() = Some(frozen.clone());
    Ok(frozen)
}

pub(crate) fn on_line(_cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<bool, JsThrow> {
    Ok(true)
}

pub(crate) fn cookie_enabled(_cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<bool, JsThrow> {
    Ok(true)
}

pub(crate) fn hardware_concurrency(
    _cx: &BindCx<'_>,
    this: Rc<NavigatorData>,
) -> Result<f64, JsThrow> {
    Ok(this.hardware_concurrency as f64)
}

pub(crate) fn webdriver(_cx: &BindCx<'_>, this: Rc<NavigatorData>) -> Result<bool, JsThrow> {
    Ok(this.webdriver)
}

pub(crate) fn max_touch_points(_cx: &BindCx<'_>, this: Rc<NavigatorData>) -> Result<f64, JsThrow> {
    Ok(f64::from(this.max_touch_points))
}

pub(crate) fn pdf_viewer_enabled(
    _cx: &BindCx<'_>,
    _this: Rc<NavigatorData>,
) -> Result<bool, JsThrow> {
    Ok(false)
}

pub(crate) fn plugins(cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<JsValue, JsThrow> {
    if let Some(value) = cx.state.plugins_js.borrow().clone() {
        return Ok(value);
    }
    let value = cx.new_plugin_array()?;
    *cx.state.plugins_js.borrow_mut() = Some(value.clone());
    Ok(value)
}

pub(crate) fn mime_types(cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<JsValue, JsThrow> {
    if let Some(value) = cx.state.mime_types_js.borrow().clone() {
        return Ok(value);
    }
    let value = cx.new_mime_type_array()?;
    *cx.state.mime_types_js.borrow_mut() = Some(value.clone());
    Ok(value)
}

pub(crate) fn java_enabled(_cx: &BindCx<'_>, _this: Rc<NavigatorData>) -> Result<bool, JsThrow> {
    Ok(false)
}

/// `sendBeacon(url, data)`: a `POST` nobody reads the answer to, which outlives
/// the document that sent it. `false` when too much is on its way already.
pub(crate) fn send_beacon(
    cx: &BindCx<'_>,
    _this: Rc<NavigatorData>,
    url: String,
    data: JsValue,
) -> Result<bool, JsThrow> {
    if cx.window_is_gone() {
        return Ok(false);
    }
    let base = cx.state.dom.borrow().base_url_of(cx.state.frame.document());
    let url = url::Url::parse(&base)
        .and_then(|base| base.join(&url))
        .or_else(|_| url::Url::parse(&url))
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .ok_or_else(|| {
            JsThrow::Type(format!(
                "Failed to execute 'sendBeacon' on 'Navigator': '{url}' is not an HTTP(S) URL"
            ))
        })?;
    let (body, content_type) = match super::body::extract(cx, &data)? {
        Some(body) => (body.bytes, body.content_type),
        None => (Vec::new(), None),
    };
    let size = body.len();
    let on_the_way = cx
        .state
        .pending_net
        .borrow()
        .values()
        .map(|pending| match pending {
            PendingNet::Beacon { size, .. } => *size,
            _ => 0,
        })
        .sum::<usize>();
    if on_the_way + size > MAX_BEACON_BYTES {
        return Ok(false);
    }
    // The types a form could send need no one's leave. Any other goes by CORS,
    // which asks another origin with a preflight. There is none here yet, so
    // such a beacon fails, and the embedder hears of it.
    let simple = content_type.as_deref().is_none_or(|content_type| {
        let essence = content_type.split(';').next().unwrap_or_default().trim();
        [
            "application/x-www-form-urlencoded",
            "multipart/form-data",
            "text/plain",
        ]
        .iter()
        .any(|simple| essence.eq_ignore_ascii_case(simple))
    });
    let initiator = cx.state.frame.initiator();
    let request = NetRequest {
        method: "POST".to_owned(),
        headers: content_type
            .map(|content_type| ("content-type".to_owned(), content_type))
            .into_iter()
            .collect(),
        body: Some(body),
        credentials: Credentials::Include,
        mode: if simple {
            RequestMode::NoCors
        } else {
            RequestMode::Cors
        },
        resource_type: ResourceType::Other,
        frame: Some(cx.state.frame.frame()),
        ..NetRequest::subresource(url, &initiator)
    };
    let url = request.url.clone();
    let id = cx.state.hooks.start_fetch(request);
    cx.state.frame.global.note_net_world(id, cx.state.id);
    cx.state
        .pending_net
        .borrow_mut()
        .insert(id, PendingNet::Beacon { url, size });
    Ok(true)
}
