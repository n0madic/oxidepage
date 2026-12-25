//! `Worker`: the page's handle on a dedicated worker (ADR-0049). The worker
//! itself is the embedder's; see [`crate::worker`].

use std::rc::Rc;
use std::sync::Arc;

use oxidepage_base::DomExceptionKind;
use oxidepage_js::{HostCall, JsThrow, JsValue};
use oxidepage_net::Credentials;

use crate::cx::BindCx;
use crate::events::EventTargetKey;
use crate::worker::{WorkerData, WorkerRequest, WorkerType};

pub(crate) fn constructor(
    cx: &BindCx<'_>,
    _call: &HostCall,
    script_url: String,
    options: JsValue,
) -> Result<JsValue, JsThrow> {
    let options = Options::read(cx, &options)?;
    if cx.window_is_gone() {
        return Err(cx.gone_throw("Worker"));
    }
    let Some(host) = cx.state.hooks.worker_host() else {
        // Not reachable by name: the global is absent without a host.
        return Err(JsThrow::Type("workers are not available".into()));
    };
    let base = cx.state.dom.borrow().base_url_of(cx.state.frame.document());
    let url = url::Url::parse(&base)
        .and_then(|base| base.join(&script_url))
        .or_else(|_| url::Url::parse(&script_url))
        .map_err(|_| {
            cx.dom_throw(
                DomExceptionKind::SyntaxError,
                &format!("Failed to construct 'Worker': '{script_url}' is not a valid URL"),
            )
        })?;
    let id = host.start(WorkerRequest {
        world: cx.state.id,
        frame: cx.state.frame.frame(),
        url: url.into(),
        worker_type: options.worker_type,
        name: options.name,
        credentials: options.credentials,
        initiator: cx.state.frame.initiator(),
        is_secure_context: cx.state.is_secure_context(),
    });
    cx.new_worker(id).inspect_err(|_| host.terminate(id))
}

/// A `WorkerOptions` dictionary.
#[derive(Default)]
struct Options {
    worker_type: WorkerType,
    name: String,
    credentials: Credentials,
}

impl Options {
    fn read(cx: &BindCx<'_>, value: &JsValue) -> Result<Self, JsThrow> {
        let dict = match value {
            JsValue::Undefined | JsValue::Null => return Ok(Self::default()),
            JsValue::Object(dict) => dict,
            _ => {
                return Err(JsThrow::Type(
                    "Failed to construct 'Worker': the options are not an object".into(),
                ));
            }
        };
        // WebIDL reads a dictionary's members in lexicographical order, and
        // that is observable.
        let member = |name: &str| -> Result<Option<String>, JsThrow> {
            let value = cx.scope.get(dict, name)?;
            if value.is_undefined() {
                return Ok(None);
            }
            Ok(Some(cx.scope.coerce_string(&value)?))
        };
        let not_a_value = |member: &str, value: &str| {
            JsThrow::Type(format!(
                "Failed to construct 'Worker': '{value}' is not a valid value for '{member}'"
            ))
        };
        let credentials = match member("credentials")?.as_deref() {
            None | Some("same-origin") => Credentials::SameOrigin,
            Some("omit") => Credentials::Omit,
            Some("include") => Credentials::Include,
            Some(other) => return Err(not_a_value("credentials", other)),
        };
        let name = member("name")?.unwrap_or_default();
        let worker_type = match member("type")?.as_deref() {
            None | Some("classic") => WorkerType::Classic,
            Some("module") => WorkerType::Module,
            Some(other) => return Err(not_a_value("type", other)),
        };
        Ok(Self {
            worker_type,
            name,
            credentials,
        })
    }
}

/// Stops the worker. What it posted and has not been delivered never is.
pub(crate) fn terminate(cx: &BindCx<'_>, this: Rc<WorkerData>) -> Result<(), JsThrow> {
    if cx.state.workers.borrow().contains_key(&this.id)
        && let Some(host) = cx.state.hooks.worker_host()
    {
        host.terminate(this.id);
        crate::worker::forget_worker(&cx.state, this.id);
    }
    Ok(())
}

pub(crate) fn post_message(
    cx: &BindCx<'_>,
    this: Rc<WorkerData>,
    message: JsValue,
    transfer_or_options: JsValue,
) -> Result<(), JsThrow> {
    // Before asking whether anyone is listening: that a value cannot be cloned
    // and that a transferred buffer is gone do not depend on it.
    let posted = cx.serialize_posted(&message, &transfer_or_options)?;
    if let Some(host) = cx.state.hooks.worker_host() {
        host.post_message(this.id, Arc::clone(posted.value()))
            .map_err(|_| {
                cx.dom_throw(
                    DomExceptionKind::DataCloneError,
                    "Failed to execute 'postMessage' on 'Worker': too much is waiting for the \
                     page's workers already",
                )
            })?;
    }
    // Only now that it is on its way: a page that is refused can try again.
    posted.detach(cx)?;
    Ok(())
}

impl From<Rc<WorkerData>> for EventTargetKey {
    fn from(worker: Rc<WorkerData>) -> Self {
        worker.target()
    }
}
