//! `WorkerGlobalScope`: the part of a worker's global object every kind of
//! worker has.

use oxidepage_base::DomExceptionKind;
use oxidepage_js::{JsThrow, JsValue};

use crate::cx::BindCx;
use crate::events::EventTargetKey;
use crate::worker::{WorkerScope, WorkerType};

/// This realm's [`WorkerScope`]. The interfaces that need it exist only where
/// there is one.
pub(super) fn scope_of<'a>(cx: &'a BindCx<'_>) -> Result<&'a WorkerScope, JsThrow> {
    cx.state
        .worker_scope
        .as_ref()
        .ok_or_else(|| JsThrow::Type("not a worker".into()))
}

pub(crate) fn self_(cx: &BindCx<'_>, _this: EventTargetKey) -> Result<JsValue, JsThrow> {
    cx.global_value()
}

pub(crate) fn location(cx: &BindCx<'_>, _this: EventTargetKey) -> Result<JsValue, JsThrow> {
    let location = cx.state.location_js.borrow().clone();
    location.ok_or_else(|| JsThrow::Type("WorkerLocation is not installed".into()))
}

pub(crate) fn navigator(cx: &BindCx<'_>, _this: EventTargetKey) -> Result<JsValue, JsThrow> {
    let navigator = cx.state.navigator_js.borrow().clone();
    navigator.ok_or_else(|| JsThrow::Type("WorkerNavigator is not installed".into()))
}

/// Fetches and runs the scripts in order, waiting for each. The first that
/// cannot be fetched or that throws ends the call; those before it have run.
pub(crate) fn import_scripts(
    cx: &BindCx<'_>,
    _this: EventTargetKey,
    urls: Vec<String>,
) -> Result<(), JsThrow> {
    let scope = scope_of(cx)?;
    if scope.worker_type == WorkerType::Module {
        return Err(JsThrow::Type(
            "importScripts: a module worker imports with 'import'".into(),
        ));
    }
    // Every address is resolved before the first is fetched, and a `blob:` one
    // is attached to its blob as it is.
    let base = url::Url::parse(&cx.state.frame.document_url());
    let mut resolved = Vec::with_capacity(urls.len());
    for text in urls {
        let url = match &base {
            Ok(base) => base.join(&text),
            Err(_) => url::Url::parse(&text),
        };
        let url = url.map_err(|_| {
            cx.dom_throw(
                DomExceptionKind::SyntaxError,
                &format!("importScripts: '{text}' is not a valid URL"),
            )
        })?;
        let blob = scope.host.capture_blob(url.as_str());
        resolved.push((url, blob));
    }
    for (url, blob) in resolved {
        let network_error = |reason: &str| {
            cx.dom_throw(
                DomExceptionKind::NetworkError,
                &format!("importScripts: '{url}': {reason}"),
            )
        };
        let script = scope
            .host
            .import_script(url.as_str(), blob)
            .map_err(|reason| {
                // The request was made without CORS, so a status, a type or
                // where a redirect led may be another origin's to tell.
                cx.report_engine_error(format!("importScripts: '{url}': {reason}"));
                network_error("the script could not be loaded")
            })?;
        match crate::errors::eval_script(cx, &script.source, &script.url, script.muted_errors) {
            Ok(_) => {}
            Err(_) if script.muted_errors => {
                return Err(network_error("the script of another origin threw"));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
