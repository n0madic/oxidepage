//! `setTimeout` and `setInterval`: the queue one event loop fires from.
//!
//! A page has one and so does each worker (ADR-0049); the loops differ, the
//! timer rules do not.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::time::{Duration, Instant};

use oxidepage_bindings::WorldId;
use oxidepage_js::JsValue;

use crate::CANCELLED_SET_PRUNE_CAP;

/// HTML timer nesting level beyond which a sub-4ms timeout is clamped up to
/// 4ms ("timer initialization steps"). This also stops a zero-delay
/// self-reposting `setTimeout`/`setInterval` from starving the event loop: the
/// rescheduled timer stops being immediately due, so `run_until_stalled`
/// returns instead of spinning.
const MAX_TIMER_NESTING: u32 = 5;

/// Minimum timeout for a deeply nested timer (HTML clamps to 4ms).
const MIN_NESTED_TIMER_DELAY: Duration = Duration::from_millis(4);

/// Converts a script-supplied `delay_ms` into a scheduler `Duration`.
///
/// The HTML timeout is a signed 32-bit integer, so non-finite or out-of-range
/// values are clamped rather than panicking `Duration::from_secs_f64` /
/// `Instant::now() + delay` (e.g. `setTimeout(fn, Infinity)`). Deeply nested
/// timers are additionally raised to a 4ms floor.
fn clamp_delay(delay_ms: f64, nesting: u32) -> Duration {
    let ms = if delay_ms.is_finite() {
        delay_ms.clamp(0.0, f64::from(i32::MAX))
    } else {
        0.0
    };
    raise_nested(Duration::from_millis(ms as u64), nesting)
}

/// The 4ms floor of a deeply nested timer.
fn raise_nested(delay: Duration, nesting: u32) -> Duration {
    if nesting > MAX_TIMER_NESTING {
        delay.max(MIN_NESTED_TIMER_DELAY)
    } else {
        delay
    }
}

/// A scheduled timer task.
pub(crate) struct Timer {
    deadline: Instant,
    /// Tie-breaker preserving registration order for equal deadlines.
    seq: u64,
    id: u64,
    /// The world that scheduled it. `callback` and `args` are that world's
    /// values and can be invoked nowhere else (ADR-0033 D5), so the loop enters
    /// this world to fire them.
    pub(crate) world: WorldId,
    pub(crate) callback: JsValue,
    pub(crate) args: Vec<JsValue>,
    repeat: Option<Duration>,
    /// HTML "timer nesting level"; drives the 4ms clamp for nested timers.
    nesting: u32,
}

impl PartialEq for Timer {
    fn eq(&self, other: &Self) -> bool {
        (self.deadline, self.seq) == (other.deadline, other.seq)
    }
}
impl Eq for Timer {}
impl PartialOrd for Timer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Timer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.deadline, self.seq).cmp(&(other.deadline, other.seq))
    }
}

/// Every timer of one event loop.
///
/// Holds JS values, so whoever owns it must [`clear`](Self::clear) it while the
/// runtimes those belong to are alive.
#[derive(Default)]
pub(crate) struct TimerQueue {
    timers: RefCell<BinaryHeap<Reverse<Timer>>>,
    cleared: RefCell<HashSet<u64>>,
    last_id: Cell<u64>,
    last_seq: Cell<u64>,
    /// Nesting level of the timer whose callback is currently running (0 when
    /// no timer callback is on the stack). Timers scheduled during a callback
    /// inherit `current + 1`.
    nesting: Cell<u32>,
}

impl TimerQueue {
    pub(crate) fn schedule(
        &self,
        world: WorldId,
        callback: JsValue,
        args: Vec<JsValue>,
        delay_ms: f64,
        repeat: bool,
    ) -> f64 {
        let nesting = self.nesting.get().saturating_add(1);
        let delay = clamp_delay(delay_ms, nesting);
        let id = self.last_id.get() + 1;
        self.last_id.set(id);
        self.timers.borrow_mut().push(Reverse(Timer {
            deadline: Instant::now() + delay,
            seq: self.next_seq(),
            id,
            world,
            callback,
            args,
            repeat: repeat.then_some(delay),
            nesting,
        }));
        id as f64
    }

    pub(crate) fn cancel(&self, id: f64) {
        // Ignore ids that were never issued (spec no-op) so a bogus
        // `clearTimeout` cannot grow the set unboundedly.
        if id >= 1.0 && id.fract() == 0.0 && (id as u64) <= self.last_id.get() {
            let mut cleared = self.cleared.borrow_mut();
            cleared.insert(id as u64);
            if cleared.len() > CANCELLED_SET_PRUNE_CAP {
                let live: HashSet<u64> =
                    self.timers.borrow().iter().map(|Reverse(t)| t.id).collect();
                cleared.retain(|id| live.contains(id));
            }
        }
    }

    fn next_seq(&self) -> u64 {
        let seq = self.last_seq.get() + 1;
        self.last_seq.set(seq);
        seq
    }

    /// Pops the next due, non-cleared timer.
    pub(crate) fn pop_due(&self, now: Instant) -> Option<Timer> {
        let mut timers = self.timers.borrow_mut();
        loop {
            let due = matches!(timers.peek(), Some(Reverse(t)) if t.deadline <= now);
            if !due {
                return None;
            }
            let Reverse(timer) = timers.pop().expect("peeked a due timer");
            if self.cleared.borrow_mut().remove(&timer.id) {
                continue;
            }
            return Some(timer);
        }
    }

    /// Fires a popped timer through `call`, and puts an interval back.
    pub(crate) fn run(&self, timer: Timer, call: impl FnOnce(&Timer)) {
        // Expose this timer's nesting level so timers it schedules inherit
        // `current + 1` (HTML timer initialization steps).
        let outer = self.nesting.replace(timer.nesting);
        call(&timer);
        self.nesting.set(outer);
        let Some(interval) = timer.repeat else {
            return;
        };
        // An interval cleared during its own callback must not reschedule.
        if self.cleared.borrow_mut().remove(&timer.id) {
            return;
        }
        // Each iteration deepens the nesting level; once it passes the
        // threshold a sub-4ms interval is clamped to 4ms, so a
        // `setInterval(fn, 0)` cannot busy-loop the scheduler.
        let nesting = timer.nesting.saturating_add(1);
        let interval = raise_nested(interval, nesting);
        let seq = self.next_seq();
        self.timers.borrow_mut().push(Reverse(Timer {
            deadline: Instant::now() + interval,
            seq,
            repeat: Some(interval),
            nesting,
            ..timer
        }));
    }

    /// The earliest deadline still worth waiting for.
    ///
    /// `cancel` only records the id, so cleared timers sit in the heap until
    /// they come due. Discard them from the top here: otherwise a cleared
    /// far-future timer (`clearTimeout(setTimeout(f, 2e9))`) reports a deadline
    /// that keeps `settle` blocked for its whole budget instead of returning at
    /// quiescence. A cleared timer *below* a live one needs no pruning — the live
    /// one already governs the deadline.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        let mut timers = self.timers.borrow_mut();
        let mut cleared = self.cleared.borrow_mut();
        loop {
            let Reverse(top) = timers.peek()?;
            if !cleared.remove(&top.id) {
                return Some(top.deadline);
            }
            timers.pop();
        }
    }

    /// Whether any timer is scheduled and not cancelled.
    ///
    /// [`Self::next_deadline`]'s answer, without its side effect: that one
    /// prunes cancelled timers off the heap as it looks, which is right for the
    /// loop's own deadline computation and wrong for a public `is_idle`
    /// predicate an embedder may call from anywhere.
    pub(crate) fn has_live(&self) -> bool {
        let timers = self.timers.borrow();
        let cleared = self.cleared.borrow();
        timers.iter().any(|Reverse(t)| !cleared.contains(&t.id))
    }

    /// Drops every timer. Ids keep counting up, so a stale `clearTimeout` from
    /// before cannot cancel a timer scheduled after.
    pub(crate) fn clear(&self) {
        self.timers.borrow_mut().clear();
        self.cleared.borrow_mut().clear();
        self.nesting.set(0);
    }

    /// Drops the timers of one world, which is going away.
    pub(crate) fn forget_world(&self, world: WorldId) {
        self.timers
            .borrow_mut()
            .retain(|Reverse(timer)| timer.world != world);
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_TIMER_NESTING, MIN_NESTED_TIMER_DELAY, clamp_delay};
    use std::time::Duration;

    #[test]
    fn clamp_delay_handles_non_finite_and_overflow() {
        // Non-finite delays coerce to 0 (HTML `long`/ToInt32 semantics), never
        // panicking `Duration::from_secs_f64`.
        assert_eq!(clamp_delay(f64::INFINITY, 1), Duration::ZERO);
        assert_eq!(clamp_delay(f64::NEG_INFINITY, 1), Duration::ZERO);
        assert_eq!(clamp_delay(f64::NAN, 1), Duration::ZERO);
        assert_eq!(clamp_delay(-5.0, 1), Duration::ZERO);
        // A finite value far past i32::MAX ms is clamped, not overflowed.
        assert_eq!(clamp_delay(1e15, 1), Duration::from_millis(i32::MAX as u64));
    }

    #[test]
    fn clamp_delay_floors_nested_timers() {
        // A shallow zero-delay timer stays immediate.
        assert_eq!(clamp_delay(0.0, 1), Duration::ZERO);
        assert_eq!(clamp_delay(0.0, MAX_TIMER_NESTING), Duration::ZERO);
        // Past the nesting threshold, a sub-4ms delay is raised to 4ms so a
        // self-reposting zero-delay timer stops being immediately due.
        assert_eq!(
            clamp_delay(0.0, MAX_TIMER_NESTING + 1),
            MIN_NESTED_TIMER_DELAY
        );
        // A delay already ≥ 4ms is unaffected by the nesting floor.
        assert_eq!(
            clamp_delay(10.0, MAX_TIMER_NESTING + 1),
            Duration::from_millis(10)
        );
    }
}
