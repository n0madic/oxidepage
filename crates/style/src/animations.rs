//! CSS animations and transitions: the part that stylo leaves to its embedder
//! (ADR-0061).
//!
//! Stylo computes what an animation or transition makes of a style at a time, and
//! would start and cancel them too. What it does there goes wrong in many ways, so
//! that is all done here and in [`matching`]: [`Animations::known`] says what every
//! element has. Stylo is shown a picture of it, which stands still
//! ([`Animations::sets`]). It is taken anew whenever time has moved, and after every
//! restyle, whatever stylo has made of it.
//!
//! The events that say what has happened are only collected. They run script, and
//! this runs under a read of `offsetWidth` as well; the page dispatches them from
//! its event loop.

mod matching;

use oxidepage_dom::stylo::node_id_from_opaque;
use oxidepage_dom::{DomTree, NodeId};
use servo_arc::Arc as ServoArc;
use style::animation::{
    Animation, AnimationSetKey, AnimationState, DocumentAnimationSet, ElementAnimationSet,
    KeyframesIterationState, Transition,
};
use style::properties::ComputedValues;
use style::rule_tree::StrongRuleNode;
use style::selector_parser::PseudoElement;
use style::values::specified::animation::{AnimationDirection, AnimationFillMode};
use style::{Atom, FxHashMap, FxHashSet};

pub(crate) use matching::{Matching, Restyle, Restyled, is_animated, refresh_pseudos};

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
    /// What stylo gets to see of [`Self::known`]: values, and no time that passes.
    pub(crate) sets: DocumentAnimationSet,
    document: NodeId,
    /// [`DomTree::structure_version`] when it was last seen who is in it.
    structure: u64,
    /// What time everything here is at.
    now: f64,
    /// What has happened, and was not taken yet.
    events: Vec<AnimationEvent>,
    /// When the next one begins or ends.
    next_change: Option<f64>,
    /// When the next one goes round, if that is all it does then.
    next_iteration: Option<f64>,
    /// Whether any of them comes to an end by itself.
    ending: bool,
    known: FxHashMap<AnimationSetKey, Known>,
    /// The elements that have to be styled again for no other reason than that one
    /// of theirs has moved.
    moved: FxHashSet<NodeId>,
    /// How many [`Track::picture`] have been made.
    pictures: u64,
}

/// What an element has, or a pseudo-element.
#[derive(Default)]
struct Known {
    base: Option<Base>,
    /// The animations, in the order of `animation-name`. One that is over is here
    /// for as long as it is named: it must not start again.
    tracks: Vec<Track>,
    /// Those that are over are here as well, until the property gets another value
    /// or is not listed any more. They must not start again either.
    transitions: Vec<Transition>,
}

/// What the keyframes of an element were computed from: its style as it would be
/// without any animation or transition of its own.
struct Base {
    rules: StrongRuleNode,
    parent: Option<ServoArc<ComputedValues>>,
    style: ServoArc<ComputedValues>,
}

/// One of the animations that a style names.
struct Track {
    name: Atom,
    /// Where it is in the list.
    index: usize,
    timing: Timing,
    clock: Clock,
    place: Place,
    /// The keyframes, for stylo to find a value between them. It is paused, in a
    /// first iteration that runs forwards; [`Self::shown_at`] says where.
    picture: Animation,
    /// Whether one before it sets any of them. Then a value that its keyframes leave
    /// out is the one that that gives, and changes all the time.
    leans: bool,
}

/// What the style says about the time of an animation, in seconds.
#[derive(Clone, Copy)]
struct Timing {
    duration: f64,
    delay: f64,
    /// How many iterations there are, if there is an end of them.
    limit: Option<f64>,
    direction: AnimationDirection,
    fill: AnimationFillMode,
}

/// What time it is for an animation. Its delay counts as well.
#[derive(Clone, Copy)]
enum Clock {
    /// It was started then, and has not stopped since.
    Since(f64),
    /// It is paused there.
    Held(f64),
}

/// Where an animation is in its time.
#[derive(Clone, Copy, PartialEq)]
struct Place {
    phase: Phase,
    /// How many iterations it has behind it.
    iteration: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// Held up by its delay.
    Before,
    Active,
    After,
}

impl Clock {
    fn time(self, now: f64) -> f64 {
        match self {
            Self::Since(origin) => now - origin,
            Self::Held(time) => time,
        }
    }

    /// The same time from now on, whether it was paused or goes on again.
    fn turn(self, is_paused: bool, now: f64) -> Self {
        match (self, is_paused) {
            (Self::Since(origin), true) => Self::Held(now - origin),
            (Self::Held(time), false) => Self::Since(now - time),
            (clock, _) => clock,
        }
    }
}

impl Timing {
    /// How long it runs from its beginning to its end.
    fn active(&self) -> f64 {
        self.limit
            .map_or(f64::INFINITY, |limit| limit * self.duration)
    }

    /// How many iterations it is past its delay. Negative before that.
    fn iterations(&self, clock: Clock, now: f64) -> f64 {
        (clock.time(now) - self.delay) / self.duration
    }

    fn place(&self, clock: Clock, now: f64) -> Place {
        // It is compared with the very times that `Track::due` names, or rounding may
        // have it never get there.
        let (time, begins) = match clock {
            Clock::Since(origin) => (now, origin + self.delay),
            Clock::Held(time) => (time, self.delay),
        };
        let phase = if time < begins {
            Phase::Before
        } else if self.limit.is_some() && time >= begins + self.active() {
            Phase::After
        } else {
            Phase::Active
        };
        let mut iteration = self.iterations(clock, now).floor().max(0.0);
        if time >= begins + (iteration + 1.0) * self.duration {
            iteration += 1.0;
        }
        // The last one is not left.
        let last = self.limit.map_or(f64::INFINITY, |limit| limit.ceil() - 1.0);
        Place {
            phase,
            iteration: iteration.min(last).max(0.0),
        }
    }

    /// How far it is between its keyframes, unless it has no effect.
    fn progress(&self, place: Place, clock: Clock, now: f64) -> Option<f64> {
        use AnimationFillMode::{Backwards, Both, Forwards};
        let limit = self.limit.unwrap_or(f64::INFINITY);
        let total = match (place.phase, self.fill) {
            (Phase::Before, Backwards | Both) => 0.0,
            (Phase::Active, _) => self.iterations(clock, now),
            (Phase::After, Forwards | Both) => limit,
            _ => return None,
        };
        let progress = total - place.iteration;
        // Times out of all proportion may be infinite.
        let progress = if progress.is_finite() {
            progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let is_odd = place.iteration % 2.0 == 1.0;
        let runs_back = match self.direction {
            AnimationDirection::Normal => false,
            AnimationDirection::Reverse => true,
            AnimationDirection::Alternate => is_odd,
            AnimationDirection::AlternateReverse => !is_odd,
        };
        Some(if runs_back { 1.0 - progress } else { progress })
    }
}

impl Track {
    /// What stylo is to show of it.
    fn shown_at(&self, now: f64) -> Option<AnimationState> {
        let progress = self.timing.progress(self.place, self.clock, now)?;
        Some(AnimationState::Paused(progress))
    }

    /// Whether it looks different at `now` than when it was last looked at.
    fn moves_by(&self, now: f64) -> bool {
        matches!(self.clock, Clock::Since(_))
            && (self.place.phase == Phase::Active
                || self.timing.place(self.clock, now) != self.place)
    }

    /// Goes on to where it is at `now`, and says so.
    fn step(
        &mut self,
        before: Option<Place>,
        of: Of<'_>,
        now: f64,
        events: &mut Vec<AnimationEvent>,
    ) {
        self.place = self.timing.place(self.clock, now);
        self.say(before, of, now, events);
    }

    /// The events of having gone from one place to another. The table is that of CSS
    /// Animations 2, "Event dispatch".
    fn say(&self, before: Option<Place>, of: Of<'_>, now: f64, events: &mut Vec<AnimationEvent>) {
        use AnimationEventKind::{AnimationEnd, AnimationIteration, AnimationStart};
        let (timing, after) = (&self.timing, self.place);
        let duration = timing.active();
        let first = skipped(timing.delay, duration);
        let mut say = |kind, elapsed: f64| {
            let at = match self.clock {
                Clock::Held(_) => now,
                // Later than now if its end was moved away.
                Clock::Since(origin) => (origin + timing.delay + elapsed).min(now),
            };
            events.push(of.event(kind, &self.name, elapsed, at));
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
                    say(AnimationIteration, boundary * timing.duration);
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

    /// The event of having been taken away, unless it had come to its end.
    fn cancel(&self, of: Of<'_>, now: f64, events: &mut Vec<AnimationEvent>) {
        if self.place.phase == Phase::After {
            return;
        }
        let ran = self.clock.time(now) - self.timing.delay;
        events.push(of.event(
            AnimationEventKind::AnimationCancel,
            &self.name,
            ran.clamp(0.0, self.timing.active().max(0.0)),
            f64::NEG_INFINITY,
        ));
    }

    fn due(&self) -> Option<Due> {
        let Clock::Since(origin) = self.clock else {
            return None;
        };
        let begins = origin + self.timing.delay;
        let end = self.timing.limit.map(|_| begins + self.timing.active());
        let (at, iterates) = match self.place.phase {
            Phase::Before => (begins, false),
            Phase::Active => {
                let round = begins + (self.place.iteration + 1.0) * self.timing.duration;
                match end {
                    Some(end) if end <= round => (end, false),
                    _ => (round, true),
                }
            }
            Phase::After => return None,
        };
        Some(Due {
            at,
            iterates,
            end,
            ends: end.is_some(),
        })
    }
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
            known: FxHashMap::default(),
            moved: FxHashSet::default(),
            pictures: 0,
        }
    }

    pub(crate) fn now(&self) -> f64 {
        self.now
    }

    /// Moves everything on to the time of `tree`, and has the styles computed
    /// again that change with it. Cancels what was of elements that were taken out,
    /// even if they are in again: they have lost their style.
    ///
    /// Returns whether [`Self::lean`] has to be called.
    pub(crate) fn advance(&mut self, tree: &mut DomTree) -> bool {
        let now = tree.animation_time();
        let structure = tree.structure_version();
        if now <= self.now && structure == self.structure {
            return false;
        }
        self.now = now.max(self.now);
        self.structure = structure;
        tree.forget_unslotted(self.document);
        if self.known.is_empty() {
            return false;
        }
        let from = self.events.len();
        self.drop_hidden(tree);
        // There may have been no restyle since they were noted, and what was taken out
        // of the document in the meantime may not exist any more.
        let document = self.document;
        self.moved.retain(|&node| has_style(tree, document, node));
        let now = self.now;
        let mut leans = false;
        for (key, known) in &mut self.known {
            // Before it moves: one that ends now has to give its place back.
            if !known.moves_by(now) {
                continue;
            }
            let of = Of::from(key);
            for track in &mut known.tracks {
                track.step(Some(track.place), of, now, &mut self.events);
                leans |= track.leans;
            }
            known.step_transitions(of, now, &mut self.events);
            show(&self.sets, key, Some(known), now);
            tree.note_animation_moved(of.node);
            self.moved.insert(of.node);
        }
        self.survey(tree);
        self.sort_events(tree, from);
        leans
    }

    /// Has the styles of `elements` computed again, for no other reason than that
    /// they do not look like their animations and transitions.
    pub(crate) fn note_moved(&mut self, tree: &mut DomTree, elements: Vec<NodeId>) {
        for element in elements {
            tree.note_animation_moved(element);
            self.moved.insert(element);
        }
    }

    /// Undoes [`Self::take_moved`]: no restyle has been told.
    pub(crate) fn put_back_moved(&mut self, moved: FxHashSet<NodeId>) {
        self.moved = moved;
    }

    /// Whether there are any such elements that have not been styled yet.
    pub(crate) fn have_moved(&self) -> bool {
        !self.moved.is_empty()
    }

    /// Takes note of who they are. The next restyle has to be told.
    pub(crate) fn take_moved(&mut self) -> FxHashSet<NodeId> {
        std::mem::take(&mut self.moved)
    }

    /// Whether no element has any animation or transition.
    pub(crate) fn is_empty(&self) -> bool {
        self.known.is_empty()
    }

    /// Cancels what is of elements that are not rendered any more. Those that still
    /// have a style, for script to read, are to get one without.
    pub(crate) fn drop_hidden(&mut self, tree: &mut DomTree) {
        let (document, now) = (self.document, self.now);
        let (events, moved, sets) = (&mut self.events, &mut self.moved, &self.sets);
        self.known.retain(|key, known| {
            let of = Of::from(key);
            if shown_style(tree, document, of).is_some() {
                return true;
            }
            for track in &known.tracks {
                track.cancel(of, now, events);
            }
            for transition in known.transitions.iter().filter(|t| is_under_way(t)) {
                events.push(of.canceled(transition, now));
            }
            show(sets, key, None, now);
            if has_style(tree, document, of.node) {
                tree.note_animation_moved(of.node);
                moved.insert(of.node);
            }
            false
        });
    }

    /// Finds out when something happens next.
    pub(crate) fn survey(&mut self, tree: &DomTree) {
        (self.next_change, self.next_iteration) = (None, None);
        self.ending = false;
        for (key, known) in &self.known {
            let mut hears_iterations = None;
            let transitions = known.transitions.iter().filter_map(transition_due);
            for due in transitions.chain(known.tracks.iter().filter_map(Track::due)) {
                self.ending |= due.ends;
                let slot = if due.iterates
                    && !*hears_iterations
                        .get_or_insert_with(|| has_iteration_handler(tree, Of::from(key).node))
                {
                    &mut self.next_iteration
                } else {
                    &mut self.next_change
                };
                earliest(slot, due.at);
                if let Some(end) = due.end {
                    earliest(&mut self.next_change, end);
                }
            }
        }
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
        self.tracks.is_empty() && self.transitions.is_empty()
    }

    /// Whether the style of the element is another one at `now` than before.
    fn moves_by(&self, now: f64) -> bool {
        let moves = |transition: &Transition| match transition.state {
            AnimationState::Running => true,
            AnimationState::Pending => transition.start_time <= now,
            _ => false,
        };
        self.transitions.iter().any(moves) || self.tracks.iter().any(|track| track.moves_by(now))
    }

    /// Moves the transitions on to the time that it is now, and drops those that were
    /// canceled.
    fn step_transitions(&mut self, of: Of<'_>, now: f64, events: &mut Vec<AnimationEvent>) {
        self.transitions.retain(|transition| {
            let is_canceled = transition.state == AnimationState::Canceled;
            if is_canceled && !transition.is_new {
                events.push(of.canceled(transition, now));
            }
            !is_canceled
        });
        for transition in &mut self.transitions {
            let duration = transition.property_animation.duration;
            // One that turns another round is shorter, and leaves out less.
            let delay = match transition.delay {
                delay if delay < 0.0 => delay * transition.reversing_shortening_factor,
                delay => delay,
            };
            let skipped = skipped(delay, duration);
            let mut say = |kind, transition: &Transition, elapsed, at| {
                events.push(of.event(kind, &transition_name(transition), elapsed, at));
            };
            // It says that it is there even while it is held up by its delay.
            if std::mem::take(&mut transition.is_new) {
                let at = transition.start_time - delay;
                say(AnimationEventKind::TransitionRun, transition, skipped, at);
            }
            if transition.state == AnimationState::Pending && transition.start_time <= now {
                transition.state = AnimationState::Running;
                let at = transition.start_time + skipped;
                say(AnimationEventKind::TransitionStart, transition, skipped, at);
            }
            if transition.state == AnimationState::Running && transition.has_ended(now) {
                transition.state = AnimationState::Finished;
                let at = transition.start_time + duration;
                say(AnimationEventKind::TransitionEnd, transition, duration, at);
            }
        }
    }

    /// The animations that have an effect at `now`, for stylo to see.
    fn pictures(&self, now: f64) -> ElementAnimationSet {
        pictures(&self.tracks, now)
    }
}

fn pictures(tracks: &[Track], now: f64) -> ElementAnimationSet {
    let picture = |track: &Track| {
        let state = track.shown_at(now)?;
        let mut picture = track.picture.clone();
        picture.state = state;
        Some(picture)
    };
    ElementAnimationSet {
        animations: tracks.iter().filter_map(picture).collect(),
        ..ElementAnimationSet::default()
    }
}

/// Has stylo see what there is of `known` at `now`.
///
/// A transition of a property that an animation sets is not there: it goes on, but
/// has no effect before the animation lets go. Stylo would have it win. The
/// specifications can be read that way as well, but Chrome does not.
fn show(sets: &DocumentAnimationSet, key: &AnimationSetKey, known: Option<&Known>, now: f64) {
    let mut sets = sets.sets.write();
    let Some(known) = known else {
        sets.remove(key);
        return;
    };
    // The keyframes are not copied each time that they move.
    let shown = known
        .tracks
        .iter()
        .filter_map(|t| Some((t, t.shown_at(now)?)));
    let mut old = sets.remove(key).map_or_else(Vec::new, |set| set.animations);
    let is_same = shown.clone().count() == old.len()
        && (shown.clone().zip(&old)).all(|((track, _), old)| is_same_picture(&track.picture, old));
    let mut set = if is_same {
        for ((_, state), old) in shown.zip(&mut old) {
            old.state = state;
        }
        ElementAnimationSet {
            animations: old,
            ..ElementAnimationSet::default()
        }
    } else {
        known.pictures(now)
    };
    if known.transitions.iter().any(is_under_way) {
        let animated = set.get_value_map_for_active_animations(now);
        let is_masked = |transition: &Transition| {
            let property = transition.property_animation.property_id().to_owned();
            animated
                .as_ref()
                .is_some_and(|map| map.contains_key(&property))
        };
        let shown = known
            .transitions
            .iter()
            .filter(|t| is_under_way(t) && !is_masked(t));
        set.transitions = shown.cloned().collect();
    }
    if !set.is_empty() {
        sets.insert(key.clone(), set);
    }
}

/// Whether stylo has left one alone since it was shown it. [`Track::picture`] says
/// how they are told apart.
fn is_same_picture(track: &Animation, shown: &Animation) -> bool {
    track.started_at == shown.started_at
        && !shown.is_new
        && matches!(shown.state, AnimationState::Paused(_))
        && matches!(shown.iteration_state, KeyframesIterationState::Infinite(done) if done == 0.0)
}

/// Whether a transition has not come to its end, in one way or the other.
fn is_under_way(transition: &Transition) -> bool {
    let state = &transition.state;
    !matches!(state, AnimationState::Finished | AnimationState::Canceled)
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

    fn canceled(&self, transition: &Transition, now: f64) -> AnimationEvent {
        let duration = transition.property_animation.duration.max(0.0);
        self.event(
            AnimationEventKind::TransitionCancel,
            &transition_name(transition),
            (now - transition.start_time).clamp(0.0, duration),
            f64::NEG_INFINITY,
        )
    }
}

/// Whether `node` still is an element of `document` that a style was computed for. It
/// may be the id of one that is gone.
fn has_style(tree: &DomTree, document: NodeId, node: NodeId) -> bool {
    tree.get(node).is_some()
        && tree.containing_document(node) == Some(document)
        && tree.primary_style(node).is_some()
}

/// The style of the element, or of its pseudo-element, if it is still rendered in
/// `document`. What is not has no animations: it was taken out or is
/// `display: none`.
fn shown_style(tree: &DomTree, document: NodeId, of: Of<'_>) -> Option<ServoArc<ComputedValues>> {
    if !tree.get(of.node)?.is_connected() || tree.rendering_document(of.node) != Some(document) {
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
fn has_iteration_handler(tree: &DomTree, node: NodeId) -> bool {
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

fn earliest(slot: &mut Option<f64>, at: f64) {
    if at.is_finite() && slot.is_none_or(|known| at < known) {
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

/// By the time they happened; at the same time those of transitions first, then
/// by the order of the elements in the document, and those of the properties of
/// one element by name.
fn sort_events(tree: &DomTree, events: &mut [AnimationEvent]) {
    if events.len() < 2 {
        return;
    }
    let places = places(tree, events);
    events.sort_by_cached_key(|event| {
        let name = event.kind.is_transition().then(|| event.name.clone());
        (
            Moment(event.at),
            !event.kind.is_transition(),
            places.get(&event.node),
            pseudo_rank(event.pseudo_element),
            name,
        )
    });
}

/// Where the elements of the events are in the order of the document, counted among
/// themselves. All children of an element may be there, so that they are not counted
/// anew for each.
fn places(tree: &DomTree, events: &[AnimationEvent]) -> FxHashMap<NodeId, usize> {
    let mut indices: FxHashMap<NodeId, usize> = FxHashMap::default();
    let mut paths: FxHashMap<NodeId, Vec<usize>> = FxHashMap::default();
    for event in events {
        if paths.contains_key(&event.node) {
            continue;
        }
        let mut path = Vec::new();
        let mut current = tree.get(event.node).map(|_| event.node);
        while let Some(node) = current {
            current = tree.node(node).parent();
            if let Some(parent) = current {
                if !indices.contains_key(&node) {
                    indices.extend(tree.children(parent).zip(0..));
                }
                path.push(indices.get(&node).copied().unwrap_or_default());
            }
        }
        path.reverse();
        paths.insert(event.node, path);
    }
    let mut nodes: Vec<_> = paths.into_iter().collect();
    nodes.sort_by(|a, b| a.1.cmp(&b.1));
    nodes.into_iter().map(|(node, _)| node).zip(0..).collect()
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
