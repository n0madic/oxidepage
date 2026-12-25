//! Promise rejections that nothing has handled *yet*.
//!
//! Reporting one is a judgement call this engine cannot make perfectly. A
//! browser reports at the end of the task and retracts later with
//! `rejectionhandled`; the push sink has no retraction, so a premature report
//! is a lie a driver cannot un-hear. The two obvious rules both fail: reporting
//! at the first quiescent point blames
//! `p = Promise.reject(); setTimeout(() => p.catch(f))`, and waiting for full
//! idleness never reports anything at all on a page with a live `setInterval`.
//! Counting loop iterations does not help either — *any* wakeup ends one, so a
//! polling driver's own commands would age a rejection past its handler.
//!
//! So: report when the loop is idle (nothing can still attach a handler), or
//! once [`UNHANDLED_REJECTION_GRACE`] of wall clock has passed. A handler
//! attached later than that is reported as an error it briefly was.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use oxidepage_bindings::{ScriptError, ScriptErrorKind};
use oxidepage_js::JsError;

use crate::{MAX_SCRIPT_ERRORS, push_bounded};

/// How long a rejection is given to acquire a handler in a loop that never goes
/// idle, before it is reported.
///
/// A browser reports at the end of the task that rejected — zero grace — and
/// takes it back with `rejectionhandled`. With no retraction event to offer,
/// this errs the other way, by a factor of a couple of thousand. A handler
/// attached later than this is a page keeping a rejection alive for seconds,
/// which is worth reporting either way.
const UNHANDLED_REJECTION_GRACE: Duration = Duration::from_secs(2);

struct PendingRejection {
    /// `JsError::rendered()`, the key the tracker retracts by.
    key: String,
    error: ScriptError,
    queued_at: Instant,
}

/// The unhandled rejections of one event loop.
///
/// Keyed by `JsError::rendered()`: the engine-neutral tracker carries no
/// promise identity, and message plus stack is exactly the discriminating
/// power it does have. (The bare message alone would retract more aggressively
/// than the engine rejected.)
#[derive(Default)]
pub(crate) struct PendingRejections {
    pending: RefCell<VecDeque<PendingRejection>>,
}

impl PendingRejections {
    /// What a realm's rejection tracker says: `reason` lost its last chance of
    /// a handler for now, or (`is_handled`) has just acquired one.
    pub(crate) fn track(&self, reason: &JsError, is_handled: bool, now_ms: f64) {
        let key = reason.rendered();
        if is_handled {
            // A handler attached after the fact: retract the rejection.
            let mut pending = self.pending.borrow_mut();
            if let Some(at) = pending.iter().position(|p| p.key == key) {
                pending.remove(at);
            }
            return;
        }
        // Bounded like every other stream: these are held until they are
        // reported, and a page that rejects in a loop must not grow them
        // without limit. Dropping the oldest costs the ability to retract it,
        // which is the same trade the other streams make.
        push_bounded(
            &self.pending,
            MAX_SCRIPT_ERRORS,
            PendingRejection {
                key,
                error: ScriptError::from_js(ScriptErrorKind::UnhandledRejection, reason, now_ms),
                queued_at: Instant::now(),
            },
        );
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.borrow().is_empty()
    }

    /// Takes what is ready to be reported: everything in an `idle` loop, else
    /// what has waited out its grace.
    pub(crate) fn take_ripe(&self, idle: bool) -> Vec<ScriptError> {
        let mut ripe = Vec::new();
        self.pending.borrow_mut().retain(|entry| {
            let keep = !idle && entry.queued_at.elapsed() < UNHANDLED_REJECTION_GRACE;
            if !keep {
                ripe.push(entry.error.clone());
            }
            keep
        });
        ripe
    }

    /// When the oldest one will have waited out its grace. A loop that never
    /// goes idle has to wake for that by itself: nothing else may be coming.
    pub(crate) fn next_ripe(&self) -> Option<Instant> {
        let pending = self.pending.borrow();
        // In the order they came, so the front is the oldest.
        let oldest = pending.front()?;
        Some(oldest.queued_at + UNHANDLED_REJECTION_GRACE)
    }

    pub(crate) fn clear(&self) {
        self.pending.borrow_mut().clear();
    }
}
