//! When CSS animations and transitions move, and when their events are
//! dispatched (ADR-0061).
//!
//! The page is not woken to move them. A style or a layout says where they are
//! when it is asked for; the page wakes for what script can hear of, and that is
//! where one begins, goes round or ends.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use oxidepage_base::MAIN_FRAME;

use crate::frame::Frame;
use crate::{Page, report_throw};

/// How far apart two moments are that animations are seen at. Within one, all
/// that is read and painted agrees.
const FRAME: Duration = Duration::from_millis(16);

/// More than a time loses on the way from seconds to a moment and back. A moment
/// that comes before the time it stands for would find nothing to do.
const ROUNDING: Duration = Duration::from_micros(1);

pub(crate) struct AnimationClock {
    /// The moment that the time of animations is counted from. That of the page
    /// and not of a window: an animation of a frame is painted with those around
    /// it.
    start: Instant,
    /// Not before this does the time move on by itself.
    next_frame: Cell<Instant>,
    /// Nor are events dispatched before this, or an animation of a microsecond
    /// would keep the page from resting.
    next_events: Cell<Instant>,
}

impl AnimationClock {
    pub(crate) fn new() -> Self {
        let start = Instant::now();
        Self {
            start,
            next_frame: Cell::new(start),
            next_events: Cell::new(start),
        }
    }
}

impl Page {
    /// Moves the time of animations on to `now`.
    pub(crate) fn set_animation_time(&self, now: Instant) {
        self.animations.next_frame.set(now + FRAME);
        let time = now.saturating_duration_since(self.animations.start);
        self.shared
            .dom
            .borrow()
            .set_animation_time(time.as_secs_f64());
    }

    /// The same if the last moment is a frame ago, at the start of a task or
    /// where the embedder asks for something. Returns whether it is.
    pub(crate) fn note_animation_frame(&self) -> bool {
        let now = Instant::now();
        let is_next = now >= self.animations.next_frame.get();
        if is_next {
            self.set_animation_time(now);
        }
        is_next
    }

    /// Has the moment that was just begun last for a frame from now on. It took
    /// long to lay out what it looks like, and another one would again.
    pub(crate) fn hold_animation_frame(&self) {
        self.animations.next_frame.set(Instant::now() + FRAME);
    }

    /// The frames whose animations may be heard of now.
    ///
    /// Those of a document that is still being parsed wait: in `<div
    /// class=fades></div><script>…addEventListener('animationstart', …)</script>` a
    /// browser gets to the script first, and here the loop turns before it.
    fn frames_heard(&self) -> impl Iterator<Item = Rc<Frame>> {
        let parsing = self.shared.parsing();
        let frames = self.frames.pre_order().into_iter();
        frames.filter(move |frame| !parsing || frame.id() != MAIN_FRAME)
    }

    /// When there is an event of an animation or a transition to dispatch.
    pub(crate) fn next_animation_events(&self) -> Option<Instant> {
        let iterations = oxidepage_bindings::hears_animation_iterations(&self.shared.global);
        let due = self
            .frames_heard()
            .filter_map(|frame| {
                let style = frame.shared().style.borrow();
                style.next_animation_event(iterations)
            })
            .min_by(f64::total_cmp)?;
        // What began before the page did is due; what is further away than there
        // is time never will be.
        let due = Duration::try_from_secs_f64(due.max(0.0)).ok()?;
        let due = self.animations.start.checked_add(due)?;
        Some(
            due.checked_add(ROUNDING)?
                .max(self.animations.next_events.get()),
        )
    }

    /// Whether an animation or a transition is under way that will end.
    pub(crate) fn has_ending_animations(&self) -> bool {
        let frames = self.frames.pre_order();
        frames
            .iter()
            .any(|frame| frame.shared().style.borrow().has_ending_animations())
    }

    /// Dispatches the events of animations and transitions that are due.
    pub(crate) fn run_animations(&self) -> bool {
        let now = Instant::now();
        if self.next_animation_events().is_none_or(|due| now < due) {
            return false;
        }
        self.animations.next_events.set(now + FRAME);
        self.set_animation_time(now);
        // All of them first: script that hears of one may do anything.
        let events: Vec<_> = self
            .frames_heard()
            .map(|frame| {
                let shared = frame.shared();
                let mut style = shared.style.borrow_mut();
                style.advance_animations(&mut shared.dom.borrow_mut());
                (shared.default_world(), style.take_animation_events())
            })
            .filter(|(_, events)| !events.is_empty())
            .collect();
        for (world, events) in &events {
            self.with_cx_in(*world, |cx| {
                for event in events {
                    if let Err(error) = oxidepage_bindings::fire_animation_event(cx, event) {
                        report_throw(&self.hooks, error);
                    }
                }
            });
        }
        // A listener in one world may have left work for another.
        self.microtask_checkpoint_all();
        true
    }
}
