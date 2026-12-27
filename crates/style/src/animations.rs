//! CSS animations and transitions: the part that stylo leaves to its embedder
//! (ADR-0061).
//!
//! Stylo starts and cancels them, while it computes a style, and says what values
//! they give at a time. It moves nothing on by itself: which of them have begun,
//! gone round or ended is worked out here, along with the events that say so.
//! Those are only collected. They run script, and this runs under a read of
//! `offsetWidth` as well; the page dispatches them from its event loop.
//!
//! It also gets five things wrong, which [`Animations::note_restyle`] puts right:
//! an animation that has ended is forgotten and started over; of several that an
//! element has only the first is updated; the time of one whose style has changed is
//! off; what an animation does to a property starts a transition of it; and a
//! transition that is under way wins over an animation, even in its keyframes. The
//! specifications can be read that way in the last case. Chrome does not.

use std::collections::HashMap;

use oxidepage_dom::stylo::node_id_from_opaque;
use oxidepage_dom::{DomTree, NodeId};
use servo_arc::Arc as ServoArc;
use style::Atom;
use style::animation::{
    Animation, AnimationSetKey, AnimationState, DocumentAnimationSet, ElementAnimationSet,
    KeyframesIterationState, Transition,
};
use style::properties::{ComputedValues, OwnedPropertyDeclarationId};
use style::selector_parser::PseudoElement;
use style::values::specified::animation::{
    AnimationDirection, AnimationFillMode, AnimationPlayState,
};

/// What an [`AnimationEvent`] says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnimationEventKind {
    AnimationStart,
    AnimationIteration,
    AnimationEnd,
    AnimationCancel,
    TransitionRun,
    TransitionStart,
    TransitionEnd,
    TransitionCancel,
}

impl AnimationEventKind {
    /// The type of the event.
    #[must_use]
    pub fn event_type(self) -> &'static str {
        match self {
            Self::AnimationStart => "animationstart",
            Self::AnimationIteration => "animationiteration",
            Self::AnimationEnd => "animationend",
            Self::AnimationCancel => "animationcancel",
            Self::TransitionRun => "transitionrun",
            Self::TransitionStart => "transitionstart",
            Self::TransitionEnd => "transitionend",
            Self::TransitionCancel => "transitioncancel",
        }
    }

    /// Whether it is about a transition, and not an animation.
    #[must_use]
    pub fn is_transition(self) -> bool {
        matches!(
            self,
            Self::TransitionRun
                | Self::TransitionStart
                | Self::TransitionEnd
                | Self::TransitionCancel
        )
    }
}

/// An event that is due at an element.
#[derive(Clone, PartialEq, Debug)]
pub struct AnimationEvent {
    /// The element, or the one that the pseudo-element is of. It may be gone by
    /// the time the event is dispatched.
    pub node: NodeId,
    /// `::before` and the like, or empty.
    pub pseudo_element: &'static str,
    pub kind: AnimationEventKind,
    /// The name of the animation, or of the property.
    pub name: String,
    /// How long it has been running, in seconds, without its delay.
    pub elapsed: f64,
    /// When it happened, which is what the events are sorted by. What is canceled
    /// comes first.
    at: f64,
}

/// The animations and transitions of a document.
pub(crate) struct Animations {
    pub(crate) sets: DocumentAnimationSet,
    document: NodeId,
    /// [`DomTree::structure_version`] when it was last seen who is in it.
    structure: u64,
    /// What time [`Self::sets`] is at.
    now: f64,
    /// What has happened, and was not taken yet.
    events: Vec<AnimationEvent>,
    /// When the next one begins or ends.
    next_change: Option<f64>,
    /// When the next one goes round, if that is all it does then.
    next_iteration: Option<f64>,
    /// Whether any of them comes to an end by itself.
    ending: bool,
    known: HashMap<AnimationSetKey, Known>,
}

/// What stylo does not keep of the animations of an element, or a pseudo-element.
struct Known {
    /// The style that they were last matched against.
    style: ServoArc<ComputedValues>,
    /// Where each was when it was last looked at.
    places: Vec<(Atom, Place)>,
    /// Those that have ended and leave nothing behind, but are still in the style.
    over: Vec<Animation>,
    /// What was taken out so that stylo starts all animations, and finds no
    /// transition when it does.
    aside: Option<(Vec<Animation>, Vec<Transition>)>,
    /// The properties that an animation has let go of, until a restyle has found
    /// nothing more to do.
    let_go: Vec<OwnedPropertyDeclarationId>,
    /// The transitions of properties that an animation sets. They go on, but have no
    /// effect before it lets go; stylo would have them win.
    masked: Vec<Transition>,
    /// Whether stylo had any of them when it matched the style.
    in_set: bool,
}

/// Where an animation is in its time.
#[derive(Clone, Copy, PartialEq)]
struct Place {
    phase: Phase,
    /// How many iterations it has behind it.
    iteration: f64,
    clock: Clock,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// Held up by its delay.
    Before,
    Active,
    After,
}

/// What time it is for an animation. Its delay counts as well.
#[derive(Clone, Copy, PartialEq)]
enum Clock {
    /// It was started then, and has not stopped since.
    Since(f64),
    /// It is paused there.
    Held(f64),
}

impl Place {
    /// That of an animation, unless it was canceled.
    fn of(animation: &Animation, now: f64) -> Option<Self> {
        let iteration = iterations_done(animation);
        let before = animation.delay + iteration * animation.duration;
        let clock = match animation.state {
            AnimationState::Paused(progress) => Clock::Held(before + progress * animation.duration),
            _ => Clock::Since(animation.started_at - before),
        };
        let phase = match animation.state {
            AnimationState::Canceled => return None,
            AnimationState::Finished => Phase::After,
            AnimationState::Pending => Phase::Before,
            AnimationState::Running => Phase::Active,
            AnimationState::Paused(progress) if progress < 0.0 => Phase::Before,
            AnimationState::Paused(_) if animation.has_ended(now) => Phase::After,
            AnimationState::Paused(_) => Phase::Active,
        };
        Some(Self {
            phase,
            iteration,
            clock,
        })
    }

    /// Has the clock of `animation`, whose style may be another one now, go on from
    /// here. Returns whether it was anywhere else.
    fn go_on(self, animation: &mut Animation, is_paused: bool, now: f64) -> bool {
        let clock = match (self.clock, is_paused) {
            (Clock::Since(origin), true) => Clock::Held(now - origin),
            (Clock::Held(time), false) => Clock::Since(now - time),
            (clock, _) => clock,
        };
        let time = match clock {
            Clock::Since(origin) => now - origin,
            Clock::Held(time) => time,
        };
        let limit = match animation.iteration_state {
            KeyframesIterationState::Infinite(_) => f64::INFINITY,
            KeyframesIterationState::Finite(_, limit) => limit,
        };
        let total = (time - animation.delay) / animation.duration;
        // The last one is not left.
        let iteration = total.floor().min(limit.ceil() - 1.0).max(0.0);
        let state = match clock {
            Clock::Held(_) => AnimationState::Paused(total - iteration),
            Clock::Since(_) if total < 0.0 => AnimationState::Pending,
            // One that ends only now is left to `Look::step`.
            Clock::Since(_) if total >= limit && self.phase == Phase::After => {
                AnimationState::Finished
            }
            Clock::Since(_) => AnimationState::Running,
        };
        let started_at = now - (total - iteration) * animation.duration;
        let direction = direction_of(animation, iteration);
        let is_there = match (&animation.state, &state) {
            (AnimationState::Paused(a), AnimationState::Paused(b)) => is_same_time(*a, *b),
            // The start is that of an iteration, and may be on its way to the next.
            (a, b) => a == b && is_same_time(animation.started_at, started_at),
        } && iterations_done(animation) == iteration
            && animation.current_direction == direction;
        if is_there {
            return false;
        }
        animation.state = state;
        animation.started_at = started_at;
        animation.current_direction = direction;
        *iterations_done_mut(animation) = iteration;
        true
    }
}

/// Whether times are the same but for rounding.
fn is_same_time(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

/// What has to follow a restyle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Next {
    Nothing,
    /// Another one, as something has changed that the styles were computed with.
    Restyle,
    /// The same, and the animations have to be matched against the styles again.
    Rematch,
}

impl Animations {
    /// Those of `document`, which has none yet.
    pub(crate) fn new(tree: &DomTree, document: NodeId) -> Self {
        Self {
            sets: DocumentAnimationSet::default(),
            document,
            structure: tree.structure_version(),
            now: tree.animation_time(),
            events: Vec::new(),
            next_change: None,
            next_iteration: None,
            ending: false,
            known: HashMap::new(),
        }
    }

    pub(crate) fn now(&self) -> f64 {
        self.now
    }

    /// Moves everything on to the time of `tree`, and has the styles computed
    /// again that change with it. Cancels what was of elements that were taken out,
    /// even if they are in again: they have lost their style.
    pub(crate) fn advance(&mut self, tree: &mut DomTree) {
        let now = tree.animation_time();
        let structure = tree.structure_version();
        if now <= self.now && structure == self.structure {
            return;
        }
        self.now = now.max(self.now);
        self.structure = structure;
        let from = self.events.len();
        self.each_set(tree, |look| {
            // Before it moves: one that ends now has to give its place back.
            let moves = moves_by(look.set, now);
            look.step();
            if moves {
                look.tree.note_animation_moved(look.of.node);
            }
        });
        self.sort_events(tree, from);
    }

    /// How many events have not been taken yet.
    pub(crate) fn event_count(&self) -> usize {
        self.events.len()
    }

    /// Puts those events in order that came after the first `from`, which are all of
    /// what has happened at once.
    pub(crate) fn sort_events(&mut self, tree: &DomTree, from: usize) {
        sort_events(tree, &mut self.events[from..]);
    }

    /// Takes note of what a restyle has started and canceled. `rematched` says
    /// that it was one for which the rules had changed, `first` that it was not
    /// one that this has asked for.
    pub(crate) fn note_restyle(
        &mut self,
        tree: &mut DomTree,
        rematched: bool,
        first: bool,
    ) -> Next {
        let mut next = Next::Nothing;
        let has_dropped = self.each_set(tree, |look| {
            let mut again = look.take_back();
            let is_wrong = first
                && (look.were_not_all_matched(rematched)
                    || look.matched_over_transitions(rematched));
            // The style was computed with what the restyle has canceled.
            again |= has_canceled(look.set);
            let canceled = (look.set.animations.iter())
                .filter(|animation| animation.state == AnimationState::Canceled);
            look.known.let_go.extend(properties_of(canceled));
            again |= look.drop_echoes();
            if is_wrong {
                look.set_aside();
                next = Next::Rematch;
                again = true;
            } else {
                again |= look.step();
            }
            if again {
                look.tree.note_animation_moved(look.of.node);
                if next == Next::Nothing {
                    next = Next::Restyle;
                }
            } else {
                look.known.let_go.clear();
            }
        });
        if has_dropped && next == Next::Nothing {
            next = Next::Restyle;
        }
        next
    }

    /// Calls `f` for the set of every element and pseudo-element that is rendered.
    /// Has the events of what `f` and stylo have done to it, and drops what is
    /// left of the others. Returns whether one of those has a style nevertheless,
    /// which is `display: none` and has to be computed again.
    fn each_set(&mut self, tree: &mut DomTree, mut f: impl FnMut(&mut Look<'_>)) -> bool {
        let mut sets = self.sets.sets.write();
        // An element whose animations are all over has no set any more.
        for key in self.known.keys() {
            if !sets.contains_key(key) {
                sets.insert(key.clone(), ElementAnimationSet::default());
            }
        }
        let now = self.now;
        let (mut next_change, mut next_iteration) = (None, None);
        self.ending = false;
        let mut has_dropped = false;
        let mut events = Vec::new();
        for (key, set) in sets.iter_mut() {
            let of = Of::from(key);
            let Some(style) = shown_style(tree, self.document, of) else {
                if !set.is_empty()
                    && tree.containing_document(of.node) == Some(self.document)
                    && tree.primary_style(of.node).is_some()
                {
                    tree.note_animation_moved(of.node);
                    has_dropped = true;
                }
                let mut known = self.known.remove(key);
                if let Some(known) = &mut known {
                    set.transitions.append(&mut known.masked);
                }
                set.cancel_all_animations();
                let places = known.as_ref().map_or(&[][..], |known| &known.places);
                cancel_events(set, now, of, places, &mut events);
                set.clear_canceled_animations();
                continue;
            };
            let known = self.known.entry(key.clone()).or_insert_with(|| Known {
                style: style.clone(),
                places: Vec::new(),
                over: Vec::new(),
                aside: None,
                let_go: Vec::new(),
                masked: Vec::new(),
                in_set: false,
            });
            let mut look = Look {
                set,
                of,
                style,
                known,
                tree,
                now,
                events: &mut events,
            };
            look.unmask();
            f(&mut look);
            look.finish();

            let hears_iterations = has_iteration_handler(tree, of.node, set);
            let known = self.known.get(key);
            let masked = known.map_or(&[][..], |known| &known.masked);
            for due in set
                .transitions
                .iter()
                .chain(masked)
                .filter_map(transition_due)
                .chain(set.animations.iter().filter_map(animation_due))
            {
                self.ending |= due.ends;
                let slot = if due.iterates && !hears_iterations {
                    &mut next_iteration
                } else {
                    &mut next_change
                };
                earliest(slot, due.at);
                if let Some(end) = due.end {
                    earliest(&mut next_change, end);
                }
            }
        }
        sets.retain(|_, set| !set.is_empty());
        drop(sets);
        self.known.retain(|_, known| !known.is_empty());
        self.next_change = next_change;
        self.next_iteration = next_iteration;
        self.events.append(&mut events);
        has_dropped
    }

    /// When there is an event to dispatch, as a time of [`DomTree`]. With
    /// `iterations`, one that only says that an animation goes round counts.
    pub(crate) fn next_event(&self, iterations: bool) -> Option<f64> {
        if !self.events.is_empty() {
            return Some(self.now);
        }
        let iteration = self.next_iteration.filter(|_| iterations);
        match (self.next_change, iteration) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub(crate) fn ending(&self) -> bool {
        self.ending || !self.events.is_empty()
    }

    pub(crate) fn take_events(&mut self) -> Vec<AnimationEvent> {
        std::mem::take(&mut self.events)
    }
}

impl Known {
    fn is_empty(&self) -> bool {
        self.places.is_empty()
            && self.over.is_empty()
            && self.aside.is_none()
            && self.let_go.is_empty()
            && self.masked.is_empty()
    }
}

/// The animations and transitions of one element, or pseudo-element.
struct Look<'a> {
    set: &'a mut ElementAnimationSet,
    of: Of<'a>,
    style: ServoArc<ComputedValues>,
    known: &'a mut Known,
    tree: &'a mut DomTree,
    now: f64,
    events: &'a mut Vec<AnimationEvent>,
}

impl Look<'_> {
    /// Puts back those animations that stylo did not know of when it started them
    /// again. Returns whether there were any.
    fn take_back(&mut self) -> bool {
        // What the new ones have set in this restyle.
        let started = self.set.animations.iter().filter(|a| a.is_new);
        let set = properties_of(started);
        let aside = self.known.aside.take();
        let mut any = aside.is_some();
        let (mut aside, transitions) = aside.unwrap_or_default();
        // Without them stylo has started others in their place.
        for transition in transitions {
            let of = transition.property_animation.property_id();
            let mine = &mut self.set.transitions;
            mine.retain(|t| !t.is_new || t.property_animation.property_id() != of);
            mine.push(transition);
        }
        let ui = self.style.get_ui();
        let mut places = self.known.places.clone();
        for animation in &mut self.set.animations {
            if animation.state == AnimationState::Canceled {
                continue;
            }
            if animation.is_new {
                let is_it = |known: &Animation| known.name == animation.name;
                for known in [&mut aside, &mut self.known.over] {
                    if let Some(at) = known.iter().position(is_it) {
                        known.remove(at);
                        any = true;
                        break;
                    }
                }
            }
            // Stylo has its own ideas of how time goes on when a style changes, and
            // gets it wrong with a pause and in the middle of several iterations.
            if let Some(place) = take_place(&mut places, &animation.name) {
                let index = (ui.animation_name_iter())
                    .position(|name| name.as_atom() == Some(&animation.name));
                let is_paused = index.is_some_and(|index| {
                    ui.animation_play_state_mod(index) == AnimationPlayState::Paused
                });
                any |= place.go_on(animation, is_paused, self.now);
            }
        }
        if any {
            self.known.let_go.extend(set);
        }
        // There are no keyframes of that name any more.
        self.set
            .animations
            .extend(aside.into_iter().map(|mut animation| {
                animation.state = AnimationState::Canceled;
                animation
            }));
        self.known.over.retain(|animation| {
            let mut names = self.style.get_ui().animation_name_iter();
            names.any(|name| name.as_atom() == Some(&animation.name))
        });
        any
    }

    /// Whether the style has several animations, of which stylo has passed over
    /// some: it stops at the first that it knows already.
    fn were_not_all_matched(&self, rematched: bool) -> bool {
        let ui = self.style.get_ui();
        self.known.in_set
            && ui.animation_name_iter().count() > 1
            && (rematched || !ui.animations_equals(self.known.style.get_ui()))
    }

    /// Whether the keyframes of an animation were computed while a transition of one
    /// of its properties was under way.
    fn matched_over_transitions(&self, rematched: bool) -> bool {
        let mut transitions = (self.set.transitions.iter())
            .filter(|t| !t.is_new && is_under_way(t))
            .map(|t| t.property_animation.property_id().to_owned())
            .peekable();
        if transitions.peek().is_none() {
            return false;
        }
        let old = self.known.style.get_ui();
        let all = rematched || !self.style.get_ui().animations_equals(old);
        let matched = self.set.animations.iter().filter(|a| all || a.is_new);
        let set = properties_of(matched);
        transitions.any(|property| set.contains(&property))
    }

    /// Takes all animations out, so that stylo starts every one of the style. What
    /// is known of them comes back with [`Self::take_back`].
    fn set_aside(&mut self) {
        let (canceled, mut aside): (Vec<_>, Vec<_>) = std::mem::take(&mut self.set.animations)
            .into_iter()
            .partition(|animation| animation.state == AnimationState::Canceled);
        self.set.animations = canceled;
        aside.append(&mut self.known.over);
        let (canceled, transitions) = std::mem::take(&mut self.set.transitions)
            .into_iter()
            .partition(|transition| transition.state == AnimationState::Canceled);
        self.set.transitions = canceled;
        self.known.aside = Some((aside, transitions));
    }

    /// Drops the transitions that were started because an animation has set a
    /// property, or does not set it any longer. Returns whether there were any.
    ///
    /// They are kept as ended ones until the next restyle, which would start them
    /// again: it finds the value that they began with.
    fn drop_echoes(&mut self) -> bool {
        if !self.set.transitions.iter().any(|t| t.is_new) {
            return false;
        }
        let animated = self.set.get_value_map_for_active_animations(self.now);
        let mut any = false;
        for transition in self.set.transitions.iter_mut().filter(|t| t.is_new) {
            let property = transition.property_animation.property_id().to_owned();
            if self.known.let_go.contains(&property)
                || (animated.as_ref()).is_some_and(|map| map.contains_key(&property))
            {
                transition.is_new = false;
                transition.state = AnimationState::Finished;
                any = true;
            }
        }
        any
    }

    /// Brings the transitions back that [`Self::mask`] has hidden from stylo.
    fn unmask(&mut self) {
        if self.known.masked.is_empty() {
            return;
        }
        let mut masked = std::mem::take(&mut self.known.masked);
        for transition in &mut masked {
            let property = transition.property_animation.property_id();
            // Nothing else can be of the property, for as long as it was animated.
            (self.set.transitions).retain(|t| t.property_animation.property_id() != property);
            let mut listed = self.style.transition_properties();
            if !listed.any(|of| of.property.as_borrowed() == property) {
                transition.state = AnimationState::Canceled;
            }
        }
        self.set.transitions.append(&mut masked);
    }

    /// Hides the transitions of the properties that an animation sets now.
    fn mask(&mut self) {
        if !self.set.transitions.iter().any(is_under_way) {
            return;
        }
        let Some(animated) = self.set.get_value_map_for_active_animations(self.now) else {
            return;
        };
        (self.known.masked, self.set.transitions) = std::mem::take(&mut self.set.transitions)
            .into_iter()
            .partition(|t| {
                is_under_way(t)
                    && animated.contains_key(&t.property_animation.property_id().to_owned())
            });
    }

    /// Moves everything on to the time that it is now. Returns whether one of them
    /// has come to its end.
    fn step(&mut self) -> bool {
        let (now, of) = (self.now, self.of);
        // A transition says that it is there even while it is held up by its delay.
        // One that a restyle has made and dropped again never was.
        self.set
            .transitions
            .retain(|t| !(t.is_new && t.state == AnimationState::Canceled));
        for transition in self.set.transitions.iter_mut().filter(|t| t.is_new) {
            transition.is_new = false;
            self.events.push(of.event(
                AnimationEventKind::TransitionRun,
                &transition_name(transition),
                skipped(transition.delay, transition.property_animation.duration),
                transition.start_time - transition.delay,
            ));
        }
        let mut ended = false;
        for transition in &mut self.set.transitions {
            let duration = transition.property_animation.duration;
            if transition.state == AnimationState::Pending && transition.start_time <= now {
                transition.state = AnimationState::Running;
                let skipped = skipped(transition.delay, duration);
                self.events.push(of.event(
                    AnimationEventKind::TransitionStart,
                    &transition_name(transition),
                    skipped,
                    transition.start_time + skipped,
                ));
            }
            if transition.state == AnimationState::Running && transition.has_ended(now) {
                transition.state = AnimationState::Finished;
                ended = true;
                self.events.push(of.event(
                    AnimationEventKind::TransitionEnd,
                    &transition_name(transition),
                    duration,
                    transition.start_time + duration,
                ));
            }
        }

        let ends = |animation: &mut Animation| {
            if animation.state == AnimationState::Pending && animation.started_at <= now {
                animation.state = AnimationState::Running;
            }
            animation.state == AnimationState::Running && {
                go_round(animation, now);
                animation.has_ended(now)
            }
        };
        let ending: Vec<bool> = self.set.animations.iter_mut().map(ends).collect();
        if ending.contains(&true) {
            ended = true;
            let all = self.set.animations.iter().zip(&ending);
            let ended = all
                .filter(|(_, ends)| **ends)
                .map(|(animation, _)| animation);
            self.known.let_go.extend(properties_of(ended));
            for (animation, _) in
                (self.set.animations.iter_mut().zip(&ending)).filter(|(_, ends)| **ends)
            {
                animation.state = AnimationState::Finished;
            }
        }
        ended
    }

    /// Takes note of where everything is now, with the events of the animations.
    fn finish(&mut self) {
        let (now, of) = (self.now, self.of);
        cancel_events(self.set, now, of, &self.known.places, self.events);
        self.set.clear_canceled_animations();
        self.mask();
        self.known.style = self.style.clone();
        if self.known.aside.is_some() {
            // Nobody can tell yet.
            return;
        }
        let mut before = std::mem::take(&mut self.known.places);
        for animation in &mut self.set.animations {
            animation.is_new = false;
            if let Some(place) = Place::of(animation, now) {
                let before = take_place(&mut before, &animation.name);
                say(of, before, place, animation, now, self.events);
                self.known.places.push((animation.name.clone(), place));
            }
        }
        for animation in &self.known.over {
            let place = Place::of(animation, now).map(|place| (animation.name.clone(), place));
            self.known.places.extend(place);
        }
        // Stylo would forget those at the next restyle, and start them over at
        // the one after it.
        let animations = std::mem::take(&mut self.set.animations);
        for animation in animations {
            let fills = matches!(
                animation.fill_mode,
                AnimationFillMode::Forwards | AnimationFillMode::Both
            );
            if animation.state == AnimationState::Finished && !fills {
                self.known.over.push(animation);
            } else {
                self.set.animations.push(animation);
            }
        }
        self.known.in_set = !self.set.animations.is_empty();
    }
}

/// The properties that `animations` set while they are active.
fn properties_of<'a>(
    animations: impl Iterator<Item = &'a Animation>,
) -> Vec<OwnedPropertyDeclarationId> {
    // They only say so of a time when they have an effect.
    let animations: Vec<_> = animations
        .cloned()
        .map(|mut animation| {
            animation.state = AnimationState::Paused(0.0);
            animation.fill_mode = AnimationFillMode::Both;
            animation
        })
        .collect();
    let set = ElementAnimationSet {
        animations,
        ..ElementAnimationSet::default()
    };
    let map = set.get_value_map_for_active_animations(0.0);
    map.into_iter().flatten().map(|(id, _)| id).collect()
}

/// Whether a transition has not come to its end, in one way or the other.
fn is_under_way(transition: &Transition) -> bool {
    let state = &transition.state;
    !matches!(state, AnimationState::Finished | AnimationState::Canceled)
}

fn take_place(places: &mut Vec<(Atom, Place)>, name: &Atom) -> Option<Place> {
    // The same name may be there twice.
    let at = places.iter().position(|(of, _)| of == name)?;
    Some(places.remove(at).1)
}

/// The events of an animation that has gone from one place to another. The table
/// is that of CSS Animations 2, "Event dispatch".
fn say(
    of: Of<'_>,
    before: Option<Place>,
    after: Place,
    animation: &Animation,
    now: f64,
    events: &mut Vec<AnimationEvent>,
) {
    use AnimationEventKind::{AnimationEnd, AnimationIteration, AnimationStart};
    let duration = active_duration(animation);
    let first = skipped(animation.delay, duration);
    let mut say = |kind, elapsed: f64| {
        let at = match after.clock {
            Clock::Held(_) => now,
            // Later than now if its end was moved away.
            Clock::Since(origin) => (origin + animation.delay + elapsed).min(now),
        };
        events.push(of.event(kind, &animation.name, elapsed, at));
    };
    let phase = before.map_or(Phase::Before, |place| place.phase);
    match (phase, after.phase) {
        (Phase::Before, Phase::Active) => say(AnimationStart, first),
        (Phase::Before, Phase::After) => {
            say(AnimationStart, first);
            say(AnimationEnd, duration);
        }
        (Phase::Active, Phase::Active) => {
            let was = before.map_or(0.0, |place| place.iteration);
            if was != after.iteration {
                let boundary = after.iteration + f64::from(u8::from(was > after.iteration));
                say(AnimationIteration, boundary * animation.duration);
            }
        }
        (Phase::Active, Phase::After) => say(AnimationEnd, duration),
        (Phase::Active, Phase::Before) => say(AnimationEnd, first),
        (Phase::After, Phase::Active) => say(AnimationStart, duration),
        (Phase::After, Phase::Before) => {
            say(AnimationStart, duration);
            say(AnimationEnd, first);
        }
        (Phase::Before, Phase::Before) | (Phase::After, Phase::After) => {}
    }
}

/// What a set is of.
#[derive(Clone, Copy)]
struct Of<'a> {
    node: NodeId,
    pseudo: Option<&'a PseudoElement>,
}

impl<'a> From<&'a AnimationSetKey> for Of<'a> {
    fn from(key: &'a AnimationSetKey) -> Self {
        Self {
            node: node_id_from_opaque(key.node),
            pseudo: key.pseudo_element.as_ref(),
        }
    }
}

impl Of<'_> {
    fn event(&self, kind: AnimationEventKind, name: &str, elapsed: f64, at: f64) -> AnimationEvent {
        AnimationEvent {
            node: self.node,
            pseudo_element: match self.pseudo {
                Some(PseudoElement::Before) => "::before",
                Some(PseudoElement::After) => "::after",
                _ => "",
            },
            kind,
            name: name.to_owned(),
            elapsed,
            at,
        }
    }
}

/// The style of the element, or of its pseudo-element, if it is still rendered in
/// `document`. What is not has no animations: it was taken out or is
/// `display: none`.
fn shown_style(tree: &DomTree, document: NodeId, of: Of<'_>) -> Option<ServoArc<ComputedValues>> {
    if !tree.get(of.node)?.is_connected() || tree.containing_document(of.node) != Some(document) {
        return None;
    }
    let shown = |style: &ServoArc<ComputedValues>| !style.get_display().is_none();
    let style = tree.primary_style(of.node).filter(shown)?;
    match of.pseudo {
        None => Some(style),
        Some(pseudo) => tree.pseudo_style(of.node, pseudo).filter(shown),
    }
}

/// Whether markup at the element or around it asks for `animationiteration`. What
/// script asks for is known to the page.
fn has_iteration_handler(tree: &DomTree, node: NodeId, set: &ElementAnimationSet) -> bool {
    if set.animations.is_empty() {
        return false;
    }
    let mut current = tree.get(node).map(|_| node);
    while let Some(id) = current {
        let node = tree.node(id);
        if node.as_element().is_some_and(|el| {
            el.attrs().iter().any(|attr| {
                matches!(
                    &*attr.name.local,
                    "onanimationiteration" | "onwebkitanimationiteration"
                )
            })
        }) {
            return true;
        }
        current = node.parent();
    }
    false
}

/// Whether the style of the element is another one at `now` than before. Of what is
/// held up by its delay it is the same all the time.
fn moves_by(set: &ElementAnimationSet, now: f64) -> bool {
    let moves = |state: &AnimationState, start: f64| match state {
        AnimationState::Running => true,
        AnimationState::Pending => start <= now,
        _ => false,
    };
    set.transitions
        .iter()
        .any(|t| moves(&t.state, t.start_time))
        || set.animations.iter().any(|a| moves(&a.state, a.started_at))
}

fn has_canceled(set: &ElementAnimationSet) -> bool {
    let mut states = set
        .transitions
        .iter()
        .map(|transition| &transition.state)
        .chain(set.animations.iter().map(|animation| &animation.state));
    states.any(|state| *state == AnimationState::Canceled)
}

/// Moves a running animation to the iteration it is in at `now`, whatever number
/// of them nobody has looked at.
fn go_round(animation: &mut Animation, now: f64) {
    let over = ((now - animation.started_at) / animation.duration).floor();
    let times = match animation.iteration_state {
        KeyframesIterationState::Infinite(_) => over,
        // The last one is not left.
        KeyframesIterationState::Finite(current, max) => over.min((max - current).ceil() - 1.0),
    };
    // Not `times < 1.0`: it may be no number.
    if !(times >= 1.0 && times.is_finite()) {
        return;
    }
    let iteration = iterations_done(animation) + times;
    *iterations_done_mut(animation) = iteration;
    animation.started_at += animation.duration * times;
    animation.current_direction = direction_of(animation, iteration);
}

/// Which way an iteration runs.
fn direction_of(animation: &Animation, iteration: f64) -> AnimationDirection {
    let is_odd = iteration % 2.0 == 1.0;
    match (animation.direction, is_odd) {
        (AnimationDirection::Normal, _)
        | (AnimationDirection::Alternate, false)
        | (AnimationDirection::AlternateReverse, true) => AnimationDirection::Normal,
        (AnimationDirection::Reverse, _)
        | (AnimationDirection::Alternate, true)
        | (AnimationDirection::AlternateReverse, false) => AnimationDirection::Reverse,
    }
}

/// The events of those that were canceled, which had begun or been announced.
fn cancel_events(
    set: &ElementAnimationSet,
    now: f64,
    of: Of<'_>,
    known: &[(Atom, Place)],
    events: &mut Vec<AnimationEvent>,
) {
    let canceled = |state: &AnimationState| *state == AnimationState::Canceled;
    let transitions = set.transitions.iter();
    for transition in transitions.filter(|t| canceled(&t.state) && !t.is_new) {
        let ran = now - transition.start_time;
        events.push(of.event(
            AnimationEventKind::TransitionCancel,
            &transition_name(transition),
            ran.clamp(0.0, transition.property_animation.duration.max(0.0)),
            f64::NEG_INFINITY,
        ));
    }
    for animation in set.animations.iter().filter(|a| canceled(&a.state)) {
        let mut places = known.iter().filter(|(name, _)| *name == animation.name);
        let time = match places.next() {
            // It had come to its end, and has said so. Or nobody ever saw it.
            None => continue,
            Some((_, place)) if place.phase == Phase::After => continue,
            Some((_, place)) => match place.clock {
                Clock::Held(time) => time,
                Clock::Since(origin) => now - origin,
            },
        };
        events.push(of.event(
            AnimationEventKind::AnimationCancel,
            &animation.name,
            (time - animation.delay).clamp(0.0, active_duration(animation).max(0.0)),
            f64::NEG_INFINITY,
        ));
    }
}

/// When a running animation or transition has something to say.
struct Due {
    at: f64,
    /// Whether that is only that it goes round.
    iterates: bool,
    /// When it ends, if `at` is something else.
    end: Option<f64>,
    /// Whether it comes to an end at all.
    ends: bool,
}

fn transition_due(transition: &Transition) -> Option<Due> {
    let at = match transition.state {
        AnimationState::Pending => transition.start_time,
        AnimationState::Running => transition.start_time + transition.property_animation.duration,
        _ => return None,
    };
    Some(Due {
        at,
        iterates: false,
        end: None,
        ends: true,
    })
}

fn animation_due(animation: &Animation) -> Option<Due> {
    let end = match animation.iteration_state {
        KeyframesIterationState::Infinite(_) => None,
        KeyframesIterationState::Finite(current, max) => {
            Some(animation.started_at + (max - current) * animation.duration)
        }
    };
    let (at, iterates) = match animation.state {
        AnimationState::Pending => (animation.started_at, false),
        AnimationState::Running => {
            let round = animation.started_at + animation.duration;
            match end {
                Some(end) if end <= round => (end, false),
                _ => (round, true),
            }
        }
        _ => return None,
    };
    Some(Due {
        at,
        iterates,
        end,
        ends: end.is_some(),
    })
}

fn earliest(slot: &mut Option<f64>, at: f64) {
    if slot.is_none_or(|known| at < known) {
        *slot = Some(at);
    }
}

fn transition_name(transition: &Transition) -> String {
    transition
        .property_animation
        .property_id()
        .name()
        .into_owned()
}

/// What a negative delay leaves out.
fn skipped(delay: f64, duration: f64) -> f64 {
    // Not `-delay`, which may be a zero with a sign.
    (0.0 - delay).clamp(0.0, duration.max(0.0))
}

fn iterations_done(animation: &Animation) -> f64 {
    match animation.iteration_state {
        KeyframesIterationState::Infinite(current)
        | KeyframesIterationState::Finite(current, _) => current,
    }
}

fn iterations_done_mut(animation: &mut Animation) -> &mut f64 {
    match &mut animation.iteration_state {
        KeyframesIterationState::Infinite(current)
        | KeyframesIterationState::Finite(current, _) => current,
    }
}

/// How long an animation runs from its beginning to its end.
fn active_duration(animation: &Animation) -> f64 {
    match animation.iteration_state {
        KeyframesIterationState::Infinite(_) => f64::INFINITY,
        KeyframesIterationState::Finite(_, max) => max * animation.duration,
    }
}

/// By the time they happened; at the same time those of transitions first, then
/// by the order of the elements in the document, and those of the properties of
/// one element by name.
fn sort_events(tree: &DomTree, events: &mut [AnimationEvent]) {
    if events.len() < 2 {
        return;
    }
    let mut places: Vec<NodeId> = events.iter().map(|event| event.node).collect();
    places.sort_unstable_by_key(|node| (node.index(), node.generation()));
    places.dedup();
    let mut places: Vec<_> = places
        .into_iter()
        .map(|node| {
            let place = tree
                .get(node)
                .map(|_| crate::engine::tree_order_key(tree, node));
            (node, place)
        })
        .collect();
    places.sort_by(|a, b| a.1.cmp(&b.1));
    let place = |node| places.iter().position(|(known, _)| *known == node);
    events.sort_by_cached_key(|event| {
        let name = event.kind.is_transition().then(|| event.name.clone());
        (
            Moment(event.at),
            !event.kind.is_transition(),
            place(event.node),
            pseudo_rank(event.pseudo_element),
            name,
        )
    });
}

fn pseudo_rank(pseudo: &str) -> u8 {
    match pseudo {
        "" => 0,
        "::before" => 1,
        _ => 2,
    }
}

/// A time to sort by.
#[derive(PartialEq)]
struct Moment(f64);

impl Eq for Moment {}

impl PartialOrd for Moment {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Moment {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}
