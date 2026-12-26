//! What script throws and nothing catches, and the promises whose rejection
//! nothing handles: HTML's "report an exception" and "notify about rejected
//! promises" (ADR-0057).
//!
//! The page hears of both before the embedder does, as an `error` or an
//! `unhandledrejection` event at the window, and what it says it has handled
//! goes no further.
//!
//! What another site's script fails with is that site's own when the page may
//! not read the script: the page is told that something failed and no more
//! (HTML's "muted errors"), while the embedder gets all of it.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use oxidepage_js::{JsError, JsObject, JsThrow, JsValue, Rejection, StackFrame};

use crate::console::{ScriptError, ScriptErrorKind};
use crate::cx::BindCx;
use crate::events::{self, ErrorPayload, EventData, EventDetail, EventTargetKey};
use crate::state::WorldState;

/// The scripts of one runtime whose errors its pages may not see, by the
/// address each was run under.
///
/// An address stays here once it is: the functions of such a script live on,
/// and what they throw later is known only by where it was thrown.
#[derive(Default)]
pub(crate) struct MutedScripts {
    urls: HashSet<String>,
    /// There have been too many to remember, so every script is one of them.
    all: bool,
}

impl MutedScripts {
    /// Pages with a script of its own for every visitor or moment do exist;
    /// pages with this many do not.
    const MAX: usize = 4096;

    fn add(&mut self, url: &str) {
        if self.urls.len() >= Self::MAX && !self.urls.contains(url) {
            self.all = true;
            return;
        }
        self.urls.insert(url.to_owned());
    }

    /// Whether to keep from the page what was thrown in the script `place`, or
    /// nobody knows where. As long as there is no such script, all is told.
    fn hide(&self, place: Option<&str>) -> bool {
        match place {
            _ if self.all => true,
            _ if self.urls.is_empty() => false,
            Some(url) => self.urls.contains(url),
            None => true,
        }
    }
}

/// The script that `name` is of, for a name that says so. The engine gives code
/// out of `eval` and `new Function` one of its own, in angle brackets, and
/// whoever called that is further down the stack.
pub(crate) fn named(name: &str) -> Option<&str> {
    (!name.starts_with('<') && !crate::engine_scripts::is_engine_script(name)).then_some(name)
}

/// Where it was thrown: the innermost frame that is in a script of the page's.
fn place(stack: &[StackFrame]) -> Option<&StackFrame> {
    stack.iter().find(|frame| named(&frame.url).is_some())
}

fn hides(cx: &BindCx<'_>, stack: &[StackFrame]) -> bool {
    let muted = cx.state.group.muted.borrow();
    muted.hide(place(stack).map(|frame| frame.url.as_str()))
}

/// Runs a classic script that came from `url`. `muted` when the page may not
/// read it: its response was opaque to the page.
///
/// What such a script fails with says what is in it, which need not even be a
/// script, so then nothing of the page's runs before the caller has the error.
pub fn eval_script(
    cx: &BindCx<'_>,
    source: &str,
    url: &str,
    muted: bool,
) -> Result<JsValue, JsError> {
    if !muted {
        return cx.scope.eval(source, url);
    }
    cx.state.group.muted.borrow_mut().add(url);
    cx.scope.eval_muted(source, url)
}

/// Reports what a callback threw: a listener, a timer, a reaction. Whether the
/// page may see it goes by where it was thrown.
pub fn report_exception(cx: &BindCx<'_>, kind: ScriptErrorKind, error: &JsError) {
    report(cx, kind, error, None, hides(cx, error.stack()));
}

/// Reports what [`eval_script`] failed with, or another script as a whole,
/// which was run under the name `url`. Whether the page may see it goes by the
/// script.
pub fn report_script_exception(
    cx: &BindCx<'_>,
    kind: ScriptErrorKind,
    error: &JsError,
    url: &str,
    muted: bool,
) {
    report(cx, kind, error, Some(url), muted);
}

/// An `error` event at the global object first, and only what that leaves
/// unhandled goes on to the embedder, which for a worker's takes it to the
/// `Worker`.
///
/// An exception thrown while one is being reported skips the event, or a
/// handler that throws would report itself forever.
///
/// `script` is where it was thrown when it does not say so itself, as a value
/// that is no `Error` does not.
fn report(
    cx: &BindCx<'_>,
    kind: ScriptErrorKind,
    error: &JsError,
    script: Option<&str>,
    muted: bool,
) {
    let hooks = &cx.state.hooks;
    let now = cx.state.epoch_now_ms();
    if let Some(limit) = hooks.script_overran() {
        // No script of this task runs any more, a listener's included.
        report_overrun(cx, limit, error, muted);
        return;
    }
    let report = ScriptError {
        muted,
        ..ScriptError::from_js(kind, error, now)
    };
    if hears_errors(cx) && !cx.state.reporting_exception.replace(true) {
        let value = match error {
            JsError::Exception {
                value: Some(value), ..
            } => value.clone(),
            _ => JsValue::Undefined,
        };
        let event = fire_error(cx, cx.window_key(), &report, script, value);
        cx.state.reporting_exception.set(false);
        if event.borrow().canceled {
            return;
        }
    }
    hooks.report_error(report);
}

/// Tells the embedder that a task was stopped after `limit`, which `error` came
/// of. The engine says "interrupted", which does not say why; the frames of what
/// was stopped do name the function that looped.
fn report_overrun(cx: &BindCx<'_>, limit: Duration, error: &JsError, muted: bool) {
    let now = cx.state.epoch_now_ms();
    cx.state.hooks.report_error(ScriptError {
        name: None,
        message: format!(
            "script exceeded the {} ms execution budget",
            limit.as_millis()
        ),
        muted,
        ..ScriptError::from_js(ScriptErrorKind::ScriptBudget, error, now)
    });
}

/// Whether there is a page to tell: not in a driver's own world, and not in a
/// window that is gone.
fn hears_errors(cx: &BindCx<'_>) -> bool {
    cx.state.is_main() && !cx.window_is_gone()
}

/// Dispatches a cancelable `ErrorEvent` describing `error`. A listener that
/// handled it has canceled the event.
pub(crate) fn fire_error(
    cx: &BindCx<'_>,
    target: EventTargetKey,
    error: &ScriptError,
    script: Option<&str>,
    value: JsValue,
) -> Rc<RefCell<EventData>> {
    let (payload, value) = if error.muted {
        let payload = ErrorPayload {
            message: "Script error.".to_owned(),
            filename: String::new(),
            lineno: 0,
            colno: 0,
        };
        (payload, JsValue::Null)
    } else {
        let at = place(&error.stack);
        let script = at.map(|at| at.url.as_str()).or(script);
        let payload = ErrorPayload {
            message: format!("Uncaught {error}"),
            filename: script.map(|name| page_name(cx, name)).unwrap_or_default(),
            lineno: at.map_or(0, |at| at.line),
            colno: at.map_or(0, |at| at.column),
        };
        (payload, value)
    };
    let mut data = EventData::new("error".to_owned(), false, true, false);
    data.detail = EventDetail::Value {
        world: cx.state.id,
        value,
    };
    data.error = Some(Box::new(payload));
    fire(cx, target, "ErrorEvent", data)
}

/// The address the page knows a script by. Those of a timer's string or an
/// `on…` attribute have a name here that says so, and are of the document.
fn page_name(cx: &BindCx<'_>, name: &str) -> String {
    match url::Url::parse(name) {
        Ok(url) if url.scheme() != "oxidepage" => name.to_owned(),
        _ => cx.state.frame.document_url(),
    }
}

/// Dispatches an event of the engine's to the listeners of this runtime: the
/// value it carries is no other's.
fn fire(
    cx: &BindCx<'_>,
    target: EventTargetKey,
    interface: &'static str,
    mut data: EventData,
) -> Rc<RefCell<EventData>> {
    data.is_trusted = true;
    data.time_stamp = cx.now_ms();
    let data = cx.new_event_data(interface, data);
    cx.own_event_value(&data);
    if let Err(thrown) = events::dispatch_event_in_this_world(cx, target, &data, None) {
        cx.report_engine_error(format!("{interface}: {thrown:?}"));
    }
    data
}

// === Rejected promises ===

/// The promises of one window whose rejection has yet to be told of, and those
/// that got a handler when it had been.
#[derive(Default)]
pub(crate) struct Rejections {
    /// Oldest first.
    pending: RefCell<VecDeque<Rejection>>,
    /// The one the page is being told of, and whether it has got a handler
    /// since.
    telling: RefCell<Option<(JsObject, bool)>>,
    /// Those that got one, with the reason, if only the page was ever told of
    /// them: [`crate::state::JsRefs::take_told`] knows.
    handled: RefCell<VecDeque<(JsObject, JsValue)>>,
}

impl Rejections {
    /// How many of each are kept. A page that rejects in a loop does not get to
    /// hear of them all.
    const MAX: usize = 1024;

    /// Takes note of what the engine says, in the middle of whatever settled or
    /// handled the promise: nothing may run here.
    pub fn note(&self, rejection: Rejection, muted: &RefCell<MutedScripts>) {
        let JsValue::Object(promise) = &rejection.promise else {
            return;
        };
        if !rejection.is_handled {
            push(&self.pending, rejection);
            return;
        }
        let untold = {
            let mut pending = self.pending.borrow_mut();
            let of_it = |other: &Rejection| matches!(&other.promise, JsValue::Object(other) if other.is(promise));
            // Most get a handler right away.
            let at = pending.iter().rposition(of_it);
            at.and_then(|at| pending.remove(at))
        };
        if untold.is_some() {
            return;
        }
        if let Some((telling, handled)) = &mut *self.telling.borrow_mut()
            && telling.is(promise)
        {
            *handled = true;
            return;
        }
        let by = rejection.script.as_deref().and_then(named);
        if by.is_some_and(|by| muted.borrow().hide(Some(by))) {
            return;
        }
        push(&self.handled, (promise.clone(), rejection.reason));
    }

    pub fn is_empty(&self) -> bool {
        self.pending.borrow().is_empty() && self.handled.borrow().is_empty()
    }

    /// Forgets them all, and lets go of their values.
    pub fn clear(&self) {
        let dropped = (
            self.pending.take(),
            self.handled.take(),
            self.telling.take(),
        );
        drop(dropped);
    }
}

fn push<T>(queue: &RefCell<VecDeque<T>>, item: T) {
    let mut queue = queue.borrow_mut();
    let dropped = (queue.len() >= Rejections::MAX).then(|| queue.pop_front());
    queue.push_back(item);
    drop(queue);
    drop(dropped);
}

/// Tells this window of its promises that were rejected with nothing to handle
/// it, and of those that got a handler after it was told. True if there was
/// anything to tell anyone.
///
/// A task of the event loop's, and so later than the microtasks of whatever
/// rejected them.
pub fn notify_rejections(cx: &BindCx<'_>) -> bool {
    let rejections = &cx.state.rejections;
    if rejections.is_empty() {
        return false;
    }
    let handled = rejections.handled.take();
    for (promise, reason) in handled {
        if was_told(cx, &promise) {
            let data = EventData::new("rejectionhandled".to_owned(), false, false, false);
            fire_rejection(cx, data, promise, reason);
        }
    }
    // What is rejected meanwhile is for the next task.
    let count = rejections.pending.borrow().len();
    for _ in 0..count {
        // One that has got a handler from the listeners before it is gone.
        let Some(next) = rejections.pending.borrow_mut().pop_front() else {
            break;
        };
        notify_rejection(cx, next);
    }
    true
}

fn notify_rejection(cx: &BindCx<'_>, rejection: Rejection) {
    let JsValue::Object(promise) = rejection.promise else {
        return;
    };
    let hooks = &cx.state.hooks;
    let had_time = hooks.script_overran().is_none();
    let mut error = cx.scope.describe_unseen(&rejection.reason);
    let muted = match rejection.script.as_deref().and_then(named) {
        Some(script) => cx.state.group.muted.borrow().hide(Some(script)),
        // The engine rejected it by itself, for what a reaction or an `async`
        // function threw.
        None => hides(cx, error.stack()),
    };
    let visible = !muted && !rejection.stands_in;
    // Reading it the way script does calls script, and none runs once the time
    // is up.
    if visible && hooks.script_overran().is_none() {
        error = cx.thrown(&rejection.reason).unwrap_or(error);
    }
    // A getter of the page's can take all the time there is. Nobody else would
    // tell of that: whoever read the error just went without.
    let overran = hooks.script_overran();
    if let Some(limit) = overran.filter(|_| had_time) {
        report_overrun(cx, limit, &error, muted);
    }
    let told = visible && overran.is_none() && hears_errors(cx);
    let report = ScriptError {
        muted,
        ..ScriptError::from_js(
            ScriptErrorKind::UnhandledRejection,
            &error,
            cx.state.epoch_now_ms(),
        )
    };
    if told {
        let telling = &cx.state.rejections.telling;
        telling.replace(Some((promise.clone(), false)));
        let data = EventData::new("unhandledrejection".to_owned(), false, true, false);
        let event = fire_rejection(cx, data, promise.clone(), rejection.reason);
        let got_handler = telling.take().is_some_and(|(_, handled)| handled);
        if !got_handler {
            remember_told(cx, promise);
        }
        if event.borrow().canceled {
            return;
        }
    }
    hooks.report_error(report);
}

fn fire_rejection(
    cx: &BindCx<'_>,
    mut data: EventData,
    promise: JsObject,
    reason: JsValue,
) -> Rc<RefCell<EventData>> {
    data.detail = EventDetail::Rejection {
        world: cx.state.id,
        promise: JsValue::Object(promise),
        reason,
    };
    let event = fire(cx, cx.window_key(), "PromiseRejectionEvent", data);
    // Nothing of the page's is on the stack, so what a listener left to a
    // promise runs before anyone asks what came of the event.
    crate::microtask_checkpoint(cx);
    event
}

/// Notes that the page was told of `promise`, for as long as it exists.
fn remember_told(cx: &BindCx<'_>, promise: JsObject) {
    let _ = cx
        .with_js(|js| js.add_told.clone())
        .and_then(|add| cx.call_helper(&add, &[JsValue::Object(promise)]));
}

/// Whether the page was told of `promise`, which it is from now on no more.
fn was_told(cx: &BindCx<'_>, promise: &JsObject) -> bool {
    let told = cx
        .with_js(|js| js.take_told.clone())
        .and_then(|take| cx.call_helper(&take, &[JsValue::Object(promise.clone())]));
    matches!(told, Ok(JsValue::Bool(true)))
}

impl WorldState {
    /// Whether [`notify_rejections`] has anything to do in this world.
    #[must_use]
    pub fn has_rejections(&self) -> bool {
        !self.rejections.is_empty()
    }
}

impl BindCx<'_> {
    /// `value` as the exception it is when thrown; `None` if it cannot be.
    fn thrown(&self, value: &JsValue) -> Option<JsError> {
        let throw = self.with_js(|js| js.throw_value.clone()).ok()?;
        self.scope
            .call(&throw, &JsValue::Undefined, std::slice::from_ref(value))
            .err()
    }

    /// `reportError(value)`. Whoever calls it has the value to show, so it is
    /// shown whatever its stack says.
    pub(crate) fn report_thrown(&self, value: &JsValue) {
        if let Some(error) = self.thrown(value) {
            report(self, ScriptErrorKind::Uncaught, &error, None, false);
        }
    }

    /// What a callback threw that script called for the engine.
    pub(crate) fn report_thrown_by_callback(&self, value: &JsValue) {
        if let Some(error) = self.thrown(value) {
            report_exception(self, ScriptErrorKind::Callback, &error);
        }
    }

    /// Has what the evaluation of a module rejects `promise` with reported like
    /// what a classic script throws, now or when a top-level `await` is over.
    /// To be asked before any microtask runs, or the promise would be taken for
    /// one that nobody handles.
    pub fn report_rejection_of(&self, promise: &JsValue) -> Result<(), JsThrow> {
        let (when_rejected, report) =
            self.with_js(|js| (js.when_rejected.clone(), js.report_error.clone()))?;
        self.call_helper(&when_rejected, &[promise.clone(), report])?;
        Ok(())
    }

    /// Has a rejection of `promise` count as handled: whoever asked for it is
    /// going to be told.
    pub fn handle_rejection_of(&self, promise: &JsValue) -> Result<(), JsThrow> {
        let when_rejected = self.with_js(|js| js.when_rejected.clone())?;
        self.call_helper(&when_rejected, std::slice::from_ref(promise))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::MutedScripts;

    #[test]
    fn what_nobody_can_place_is_hidden_only_next_to_a_muted_script() {
        let mut muted = MutedScripts::default();
        assert!(!muted.hide(None) && !muted.hide(Some("a")));
        muted.add("a");
        assert!(muted.hide(None) && muted.hide(Some("a")));
        assert!(!muted.hide(Some("b")));
    }

    #[test]
    fn too_many_muted_scripts_hide_everything() {
        let mut muted = MutedScripts::default();
        for n in 0..MutedScripts::MAX {
            muted.add(&n.to_string());
        }
        muted.add("0");
        assert!(!muted.hide(Some("page")), "all of them are remembered");
        muted.add("one more");
        assert!(muted.hide(Some("page")));
        assert_eq!(muted.urls.len(), MutedScripts::MAX);
    }
}
