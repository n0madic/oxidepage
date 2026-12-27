//! Which animations and transitions the elements have, once their styles have been
//! computed.
//!
//! What starts and stops is decided by how styles would be without any of them, and
//! not by what they look like in the middle of one. [`Matching::before`] and
//! [`Matching::after`] say how: they are what CSS Transitions calls the before-change
//! and the after-change style, less the animations. So a transition goes to where that
//! of the parent is going, and nothing that an animation does gives rise to one.

use oxidepage_dom::select::{ActiveTreeGuard, NodeRef};
use oxidepage_dom::stylo::node_id_from_opaque;
use oxidepage_dom::{DomTree, NodeId};
use servo_arc::Arc as ServoArc;
use style::animation::{
    Animation, AnimationSetKey, AnimationState, ElementAnimationSet, KeyframesIterationState,
    Transition, maybe_start_animations,
};
use style::computed_value_flags::ComputedValueFlags;
use style::context::{CascadeInputs, SharedStyleContext, StyleContext, ThreadLocalStyleContext};
use style::data::{ElementData, ElementStyles};
use style::dom::{TDocument, TElement, TNode};
use style::invalidation::element::restyle_hints::RestyleHint;
use style::matching::StyleChange;
use style::properties::animated_properties::AnimationValue;
use style::properties::cascade::CascadeReparenting;
use style::properties::{ComputedValues, OwnedPropertyDeclarationId};
use style::rule_tree::{CascadeLevel, CascadeOrigin, StrongRuleNode};
use style::selector_parser::PseudoElement;
use style::servo::restyle_damage::ServoRestyleDamage;
use style::style_resolver::{
    PrimaryStyle, PseudoElementResolution, ResolvedStyle, StyleResolverForElement,
};
use style::stylesheets::layer_rule::LayerOrder;
use style::stylist::RuleInclusion;
use style::values::specified::animation::{
    AnimationDirection, AnimationFillMode, AnimationPlayState,
};
use style::{FxHashMap, FxHashSet};

use super::{
    Animations, Base, Clock, Known, Of, Timing, Track, is_under_way, pictures, show, shown_style,
};

type Style = ServoArc<ComputedValues>;

/// The parts of an element that can have animations. The element comes first, as the
/// others inherit from it.
const PARTS: [Option<PseudoElement>; 3] = [
    None,
    Some(PseudoElement::Before),
    Some(PseudoElement::After),
];

/// An element that a restyle came by.
pub(crate) struct Restyled {
    pub(crate) node: NodeId,
    /// The styles that it had, if they may be others.
    pub(crate) old: ElementStyles,
    pub(crate) why: Restyle,
    /// Whether there is anything about it that has to do with animations.
    pub(crate) is_animated: bool,
}

/// What a restyle had to do at an element.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Restyle {
    /// Nothing, it was on the way to others.
    Nothing,
    /// An animation or transition of it has moved.
    Moved,
    /// One of an ancestor has, in a property that is inherited.
    Followed,
    /// Its style may be another one.
    Changed,
}

impl Restyle {
    /// What there is to do at an element, before it is done. `moved` are the elements
    /// that [`Animations::moved`] has named, and `still` are those that the restyle
    /// has come by and that had no other reason.
    ///
    /// A child that only follows its parent is made to look like one with an animation
    /// of its own. Or stylo would go by what the parent looks like at the moment, and
    /// start a transition to there each time that it moves.
    pub(crate) fn of<E: TElement>(
        el: &E,
        data: &mut ElementData,
        moved: &FxHashSet<NodeId>,
        still: &mut FxHashSet<NodeId>,
    ) -> Self {
        if !data.has_styles() {
            return Self::Changed;
        }
        if data.hint.is_empty() {
            return Self::Nothing;
        }
        if moved.is_empty() {
            return Self::Changed;
        }
        let id = |el: &E| node_id_from_opaque(el.as_node().opaque());
        let rest = data.hint - RestyleHint::for_animations();
        let why = if rest.is_empty() {
            Self::Moved
        } else if RestyleHint::recascade_self().contains(rest)
            && (el.inheritance_parent()).is_some_and(|parent| still.contains(&id(&parent)))
        {
            let inherits_reset =
                (data.styles.primary().flags).contains(ComputedValueFlags::INHERITS_RESET_STYLE);
            let has_moved = data.hint.intersects(RestyleHint::for_animations());
            if !has_moved && !inherits_reset && !rest.contains(RestyleHint::RECASCADE_SELF) {
                // The parent has changed in nothing that matters to it.
                return Self::Nothing;
            }
            // Without either it starts none, and this is the faster way.
            if inherits_reset || is_animated(el, data) {
                data.hint = RestyleHint::for_animations();
            }
            Self::Followed
        } else {
            return Self::Changed;
        };
        still.insert(id(el));
        why
    }
}

/// Whether an element has or had any animation or transition, or may start one.
pub(crate) fn is_animated<E: TElement>(el: &E, data: &ElementData) -> bool {
    let asks = |style: &Style| {
        let ui = style.get_ui();
        ui.specifies_transitions() || ui.specifies_animations()
    };
    el.may_have_animations()
        || data.styles.get_primary().is_some_and(asks)
        || (PARTS.iter().flatten()).any(|part| data.styles.pseudos.get(part).is_some_and(asks))
}

/// Has the pseudo-elements of an element look like their animations do now. Stylo only
/// does that along with starting some.
pub(crate) fn refresh_pseudos<E: TElement>(
    context: &mut StyleContext<'_, E>,
    el: E,
    data: &mut ElementData,
) {
    if !el.may_have_animations() || data.styles.is_display_none() {
        return;
    }
    for pseudo in PARTS.into_iter().flatten() {
        let Some(style) = data.styles.pseudos.get(&pseudo).cloned() else {
            continue;
        };
        let shared = context.shared;
        let declarations = shared.animations.get_all_declarations(
            &AnimationSetKey::new_for_pseudo(el.as_node().opaque(), pseudo),
            shared.current_time_for_animations,
            el.as_node().owner_doc().shared_lock(),
        );
        let mut rules = style.rules().clone();
        for (origin, block) in [
            (CascadeOrigin::Transitions, &declarations.transitions),
            (CascadeOrigin::Animations, &declarations.animations),
        ] {
            shared.stylist.rule_tree().replace_single_rule_at_level(
                CascadeLevel::new(origin),
                LayerOrder::root(),
                block.as_ref().map(ServoArc::borrow_arc),
                &mut rules,
            );
        }
        if rules == *style.rules() {
            continue;
        }
        let inputs = CascadeInputs {
            rules: Some(rules),
            ..CascadeInputs::new_from_style(&style)
        };
        let primary = PrimaryStyle {
            style: ResolvedStyle(data.styles.primary().clone()),
            reused_via_rule_node: false,
        };
        let mut resolver = StyleResolverForElement::new(
            el,
            context,
            RuleInclusion::All,
            PseudoElementResolution::IfApplicable,
        );
        let style = resolver
            .cascade_style_and_visited_for_pseudo_with_default_parents(inputs, &pseudo, &primary);
        data.styles.pseudos.set(&pseudo, style.0);
    }
}

/// A style that differs from the one that the element had or has, for its children to
/// inherit from.
#[derive(Clone)]
struct Link {
    style: Style,
    /// Whether what differs is not inherited, unless a child asks for it.
    reset_only: bool,
}

impl Link {
    /// From `style` to `other`, if they are not the same.
    fn between(style: &ComputedValues, other: Style) -> Option<Self> {
        let difference = ServoRestyleDamage::compute_style_difference::<NodeRef<'_>>(style, &other);
        match difference.change {
            StyleChange::Unchanged => None,
            StyleChange::Changed { reset_only, .. } => Some(Self {
                style: other,
                reset_only,
            }),
        }
    }

    /// Whether it makes a difference to a child with that style.
    fn reaches(&self, child: &ComputedValues) -> bool {
        !self.reset_only || (child.flags).contains(ComputedValueFlags::INHERITS_RESET_STYLE)
    }
}

/// Whether a child with `style` inherits the same from both.
fn inherits_the_same(style: &Style, a: Option<&Style>, b: Option<&Style>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            ServoArc::ptr_eq(a, b)
                || Link::between(a, b.clone()).is_none_or(|link| !link.reaches(style))
        }
        _ => false,
    }
}

/// Where the numbers of the pictures begin. They are where the time is that one was
/// started at, which nobody looks at, and no time that a page comes to.
const FIRST_PICTURE: f64 = 1e15;

/// The longer an animation runs, the more exact stylo is about its curves.
const PICTURE_DURATION: f64 = 1000.0;

/// Goes over the elements after a restyle.
pub(crate) struct Matching<'a, 'c> {
    animations: &'a mut Animations,
    tree: &'a DomTree,
    scope: &'a ActiveTreeGuard<'a>,
    context: &'a SharedStyleContext<'c>,
    restyled: &'a [Restyled],
    /// Where the elements are in [`Self::restyled`] whose style may be another one.
    changed: FxHashMap<NodeId, usize>,
    /// The elements of which an animation or transition has moved.
    moved: &'a FxHashSet<NodeId>,
    /// Made when there are keyframes to compute.
    local: Option<ThreadLocalStyleContext<NodeRef<'a>>>,
    before: FxHashMap<NodeId, Option<Link>>,
    after: FxHashMap<NodeId, Option<Link>>,
    /// The transitions that elements had before this has changed them.
    had: FxHashMap<NodeId, Vec<Transition>>,
    /// The properties that were animated before this has changed that.
    animated: FxHashMap<AnimationSetKey, Vec<OwnedPropertyDeclarationId>>,
    /// What stylo has to be shown again.
    touched: FxHashSet<AnimationSetKey>,
    /// The elements that [`Self::follow`] has come by.
    followed: FxHashSet<NodeId>,
    /// Whether there is anything that an element could inherit a change of.
    is_quiet: bool,
}

impl<'a, 'c> Matching<'a, 'c> {
    pub(crate) fn new(
        animations: &'a mut Animations,
        tree: &'a DomTree,
        scope: &'a ActiveTreeGuard<'a>,
        context: &'a SharedStyleContext<'c>,
        restyled: &'a [Restyled],
        moved: &'a FxHashSet<NodeId>,
    ) -> Self {
        let is_quiet = animations.known.is_empty() && moved.is_empty();
        Self {
            animations,
            tree,
            scope,
            context,
            restyled,
            changed: FxHashMap::default(),
            moved,
            local: None,
            before: FxHashMap::default(),
            after: FxHashMap::default(),
            had: FxHashMap::default(),
            animated: FxHashMap::default(),
            touched: FxHashSet::default(),
            followed: FxHashSet::default(),
            is_quiet,
        }
    }

    /// Starts, updates and cancels the animations and transitions of the elements that
    /// were restyled, and where the rules have changed, those of all. Returns the
    /// elements that do not look the way they should with that.
    pub(crate) fn run(mut self, rules_changed: bool) -> Vec<NodeId> {
        let restyled = self.restyled;
        // Keyframes may be in `rem`.
        let rules_changed = rules_changed || self.root_has_changed();
        self.changed = (restyled.iter().enumerate())
            .filter(|(_, restyled)| restyled.why == Restyle::Changed)
            .map(|(at, restyled)| (restyled.node, at))
            .collect();
        for restyled in restyled.iter().filter(|restyled| restyled.is_animated) {
            if matches!(restyled.why, Restyle::Changed | Restyle::Followed) {
                self.match_animations_of(restyled.node, rules_changed);
            }
        }
        if rules_changed {
            let rest: FxHashSet<NodeId> = (self.animations.known.keys())
                .map(|key| node_id_from_opaque(key.node))
                .filter(|node| !self.changed.contains_key(node))
                .collect();
            for node in rest {
                self.match_animations_of(node, true);
            }
        }
        for restyled in restyled.iter().filter(|restyled| restyled.is_animated) {
            // Nothing changes that was not there.
            if restyled.why == Restyle::Changed
                && restyled.old.primary.is_some()
                && self.match_transitions_of(restyled.node)
            {
                self.follow(restyled.node);
            }
        }
        self.settle()
    }

    fn root_has_changed(&self) -> bool {
        let Some(Restyled { node, old, why, .. }) = self.restyled.first() else {
            return false;
        };
        *why == Restyle::Changed
            && self.parent(*node).is_none()
            && (old.primary.as_ref().zip(self.tree.primary_style(*node)))
                .is_some_and(|(old, new)| Link::between(old, new).is_some())
    }

    fn el(&self, node: NodeId) -> NodeRef<'a> {
        NodeRef::new(self.scope, node)
    }

    fn style(&self, of: Of<'_>) -> Option<Style> {
        match of.pseudo {
            None => self.tree.primary_style(of.node),
            Some(pseudo) => self.tree.pseudo_style(of.node, pseudo),
        }
    }

    /// The style before the restyle.
    fn style_then(&self, of: Of<'_>) -> Option<Style> {
        let Some(at) = self.changed.get(&of.node) else {
            return self.style(of);
        };
        let old = &self.restyled[*at].old;
        match of.pseudo {
            None => old.primary.clone(),
            Some(pseudo) => old.pseudos.get(pseudo).cloned(),
        }
    }

    fn parent(&self, node: NodeId) -> Option<NodeId> {
        let parent = self.el(node).inheritance_parent()?;
        Some(node_id_from_opaque(TNode::opaque(&parent)))
    }

    // ---- Animations ----

    fn match_animations_of(&mut self, node: NodeId, rules_changed: bool) {
        // Most elements have none, and nothing is looked up for them.
        let has_any = self.el(node).may_have_animations();
        for pseudo in PARTS {
            let of = Of {
                node,
                pseudo: pseudo.as_ref(),
            };
            let Some(style) = self.style(of) else {
                continue;
            };
            if has_any || style.get_ui().specifies_animations() {
                let key = AnimationSetKey::new(TNode::opaque(&self.el(node)), pseudo);
                self.match_animations(of, &key, rules_changed);
            }
        }
    }

    fn match_animations(&mut self, of: Of<'_>, key: &AnimationSetKey, rules_changed: bool) {
        let Some(style) = shown_style(self.tree, self.animations.document, of) else {
            return;
        };
        let now = self.animations.now;
        let known = self.animations.known.get(key);
        let has_tracks = known.is_some_and(|known| !known.tracks.is_empty());
        if !has_tracks && !style.get_ui().specifies_animations() {
            return;
        }
        let parent = match of.pseudo {
            None => (self.parent(of.node)).and_then(|parent| self.tree.primary_style(parent)),
            Some(_) => self.tree.primary_style(of.node),
        };
        let stripped = self.strip(&style);
        let rules = stripped.as_ref().unwrap_or_else(|| style.rules());
        if let Some(base) = known.and_then(|known| known.base.as_ref())
            && !rules_changed
            && base.rules == *rules
            && inherits_the_same(&style, base.parent.as_ref(), parent.as_ref())
        {
            return;
        }
        let base = match &stripped {
            None => style.clone(),
            Some(rules) => self.cascade(of, &style, rules, parent.as_ref()),
        };

        let mut known = (self.animations.known.remove(key)).unwrap_or_default();
        let animated = known.pictures(now).get_value_map_for_active_animations(now);
        let animated = animated.into_iter().flatten().map(|(id, _)| id).collect();
        self.animated.entry(key.clone()).or_insert(animated);

        let mut old: Vec<Option<Track>> = (known.tracks.drain(..)).map(Some).collect();
        let mut one = with_one_animation(&base);
        let ui = base.get_ui();
        let mut set = FxHashSet::default();
        for (at, name) in ui.animation_name_iter().enumerate() {
            let Some(name) = name.as_atom() else {
                continue;
            };
            pick_animation(&mut one, &base, at);
            let Some((picture, timing)) = self.picture(of, &one) else {
                continue;
            };
            // The first of a name is what the first of that name was.
            let was = (old.iter_mut())
                .find(|track| track.as_ref().is_some_and(|track| track.name == *name))
                .and_then(Option::take);
            let is_paused = ui.animation_play_state_mod(at) == AnimationPlayState::Paused;
            let clock = (was.as_ref())
                .map_or(Clock::Since(now), |track| track.clock)
                .turn(is_paused, now);
            let mut leans = false;
            for property in properties_of(&picture) {
                leans |= !set.insert(property);
            }
            let track = Track {
                name: name.clone(),
                index: at,
                timing,
                clock,
                place: timing.place(clock, now),
                picture,
                leans,
            };
            let before = was.map(|track| track.place);
            track.say(before, of, now, &mut self.animations.events);
            known.tracks.push(track);
        }
        for track in old.into_iter().flatten() {
            track.cancel(of, now, &mut self.animations.events);
        }
        known.base = Some(Base {
            rules: rules.clone(),
            parent,
            style: base,
        });
        self.lean(of, &mut known);
        self.is_quiet = false;
        self.animations.known.insert(key.clone(), known);
        self.touched.insert(key.clone());
    }

    /// The keyframes of the animation that `style` names, if there are any.
    fn picture(&mut self, of: Of<'_>, style: &Style) -> Option<(Animation, Timing)> {
        let el = self.el(of.node);
        let mut context = StyleContext {
            shared: self.context,
            thread_local: self.local.get_or_insert_with(ThreadLocalStyleContext::new),
        };
        // Stylo asserts that this is where the caller has got to.
        context.thread_local.current_dom_depth = TNode::depth(&el);
        let mut resolver = StyleResolverForElement::new(
            el,
            &mut context,
            RuleInclusion::All,
            PseudoElementResolution::IfApplicable,
        );
        let mut set = ElementAnimationSet::default();
        maybe_start_animations(el, self.context, style, &mut set, &mut resolver);
        let mut picture = set.animations.pop()?;
        let timing = Timing {
            duration: picture.duration,
            delay: picture.delay,
            limit: match picture.iteration_state {
                KeyframesIterationState::Infinite(_) => None,
                KeyframesIterationState::Finite(_, limit) => Some(limit),
            },
            direction: picture.direction,
            fill: picture.fill_mode,
        };
        // All that is left for it to say is how exactly the curves are to be solved.
        picture.duration = PICTURE_DURATION;
        self.animations.pictures += 1;
        // Nothing looks at the start of one that is paused.
        picture.started_at = FIRST_PICTURE + self.animations.pictures as f64;
        picture.state = AnimationState::Paused(0.0);
        picture.iteration_state = KeyframesIterationState::Infinite(0.0);
        picture.direction = AnimationDirection::Normal;
        picture.current_direction = AnimationDirection::Normal;
        picture.fill_mode = AnimationFillMode::Both;
        picture.is_new = false;
        Some((picture, timing))
    }

    /// Computes the keyframes again of those animations that go by what the ones
    /// before them give now.
    fn lean(&mut self, of: Of<'_>, known: &mut Known) {
        let Some(last) = known.tracks.iter().rposition(|track| track.leans) else {
            return;
        };
        let Some(base) = &known.base else {
            return;
        };
        let now = self.animations.now;
        let mut under = with_one_animation(&base.style);
        for track in &mut known.tracks[..=last] {
            if track.leans {
                let mut one = under.clone();
                pick_animation(&mut one, &base.style, track.index);
                if let Some((picture, _)) = self.picture(of, &one) {
                    track.picture = picture;
                }
            }
            pictures(std::slice::from_ref(track), now)
                .apply_active_animations(self.context, &mut under);
        }
    }

    /// Does [`Self::lean`] for all of the elements that have moved.
    pub(crate) fn lean_all(mut self) {
        let leans = |known: &Known| known.tracks.iter().any(|track| track.leans);
        let keys: Vec<AnimationSetKey> = (self.animations.known.iter())
            .filter(|(key, known)| {
                leans(known) && self.moved.contains(&node_id_from_opaque(key.node))
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if let Some(mut known) = self.animations.known.remove(&key) {
                self.lean(Of::from(&key), &mut known);
                show(
                    &self.animations.sets,
                    &key,
                    Some(&known),
                    self.animations.now,
                );
                self.animations.known.insert(key, known);
            }
        }
    }

    // ---- Transitions ----

    /// Starts, updates and cancels the transitions of an element. Returns whether that
    /// has changed anything about its own, and not only those of pseudo-elements.
    fn match_transitions_of(&mut self, node: NodeId) -> bool {
        let (el, mut has_changed) = (self.el(node), false);
        for pseudo in PARTS {
            let of = Of {
                node,
                pseudo: pseudo.as_ref(),
            };
            let Some(style) = self.style(of) else {
                continue;
            };
            if el.may_have_animations() || style.get_ui().specifies_transitions() {
                let key = AnimationSetKey::new(TNode::opaque(&el), pseudo);
                has_changed |= self.match_transitions(of, &key) && of.pseudo.is_none();
            }
        }
        has_changed
    }

    /// Does so for the descendants of an element whose transitions have changed. As
    /// long as they hide it from them what the style has changed to, those were not
    /// restyled.
    fn follow(&mut self, node: NodeId) {
        let mut next = vec![node];
        while let Some(node) = next.pop() {
            let Some(link) = self.after(node) else {
                continue;
            };
            for child in self.el(node).traversal_children() {
                let id = node_id_from_opaque(child.opaque());
                let style = child.as_element().and_then(|_| self.tree.primary_style(id));
                if style.is_none_or(|style| !link.reaches(&style)) || !self.followed.insert(id) {
                    continue;
                }
                // The others have their turn.
                if !self.changed.contains_key(&id) {
                    self.match_transitions_of(id);
                }
                next.push(id);
            }
        }
    }

    fn match_transitions(&mut self, of: Of<'_>, key: &AnimationSetKey) -> bool {
        let is_shown = |style: &Style| !style.get_display().is_none();
        let style = shown_style(self.tree, self.animations.document, of);
        let (Some(style), Some(then)) = (style, self.style_then(of).filter(is_shown)) else {
            return false;
        };
        let before = self.own_before(of, &then);
        let now = self.animations.now;
        let known = self.animations.known.remove(key);
        let Some(mut known) = known else {
            // Nor has anything around it, so that stylo has got it right.
            let started = if ServoArc::ptr_eq(&before, &then) && self.parent_after(of).is_none() {
                let set = self.animations.sets.sets.write().remove(key);
                let mut started = set.map_or_else(Vec::new, |set| set.transitions);
                started.retain(|transition| transition.state != AnimationState::Canceled);
                started
            } else {
                let after = self.own_after(of, &style);
                self.update_transitions(Vec::new(), &before, &after)
            };
            if started.is_empty() {
                return false;
            }
            let known = Known {
                base: None,
                tracks: Vec::new(),
                transitions: started,
            };
            self.take(of, key, known, Vec::new());
            return true;
        };
        if known.transitions.is_empty() && !style.get_ui().specifies_transitions() {
            self.animations.known.insert(key.clone(), known);
            return false;
        }

        let after = self.own_after(of, &style);
        let mut animated: FxHashSet<_> =
            (self.animated.get(key).into_iter().flatten().cloned()).collect();
        let map = known.pictures(now).get_value_map_for_active_animations(now);
        animated.extend(map.into_iter().flatten().map(|(id, _)| id));
        let listed: FxHashSet<_> = (after.transition_properties())
            .map(|of| (of.property.as_borrowed().to_physical(after.writing_mode)).to_owned())
            .collect();

        // One that is over keeps another from starting until the property has got
        // another value. Then it is forgotten, or that would start from its end.
        let had = known.transitions.clone();
        known.transitions.retain(|transition| {
            let property = transition.property_animation.property_id();
            is_under_way(transition)
                || (listed.contains(&property.to_owned())
                    && AnimationValue::from_computed_values(property, &after)
                        .is_some_and(|value| value == value_at_end(transition)))
        });
        // Under an animation they go on as they are, and none starts.
        let (mut held, free) = (known.transitions.into_iter())
            .partition::<Vec<_>, _>(|transition| animated.contains(&property_of(transition)));
        let mut transitions = self.update_transitions(free, &before, &after);
        transitions.retain(|t| !(t.is_new && animated.contains(&property_of(t))));
        for transition in &mut held {
            if is_under_way(transition) && !listed.contains(&property_of(transition)) {
                transition.state = AnimationState::Canceled;
            }
        }
        transitions.append(&mut held);
        let has_changed = (transitions.iter())
            .any(|transition| transition.is_new || transition.state == AnimationState::Canceled);
        known.transitions = transitions;
        if has_changed {
            self.take(of, key, known, had);
        } else {
            self.animations.known.insert(key.clone(), known);
        }
        has_changed
    }

    /// What becomes of `transitions` when a style changes.
    fn update_transitions(
        &self,
        transitions: Vec<Transition>,
        before: &Style,
        after: &Style,
    ) -> Vec<Transition> {
        if transitions.is_empty() && ServoArc::ptr_eq(before, after) {
            return transitions;
        }
        let mut set = ElementAnimationSet {
            transitions,
            ..ElementAnimationSet::default()
        };
        set.update_transitions_for_new_style(true, self.context, Some(before), after);
        set.transitions
    }

    /// Takes note of what an element has now, which had other transitions.
    fn take(&mut self, of: Of<'_>, key: &AnimationSetKey, known: Known, had: Vec<Transition>) {
        if of.pseudo.is_none() {
            self.had.entry(of.node).or_insert(had);
        }
        self.is_quiet = false;
        self.animations.known.insert(key.clone(), known);
        self.touched.insert(key.clone());
    }

    // ---- The styles that transitions go between ----

    /// What the children of an element have inherited before its style has changed, if
    /// that is anything else than what it looked like.
    fn before(&mut self, node: NodeId) -> Option<Link> {
        if self.is_quiet {
            return None;
        }
        for node in self.unknown_ancestors(node, &self.before) {
            let link = self.link_before(node);
            self.before.insert(node, link);
        }
        self.before.get(&node).cloned().flatten()
    }

    fn link_before(&mut self, node: NodeId) -> Option<Link> {
        let of = Of { node, pseudo: None };
        let then = self.style_then(of)?;
        let mut before = self.own_before(of, &then);
        if ServoArc::ptr_eq(&before, &then) {
            return None;
        }
        let key = AnimationSetKey::new_for_non_pseudo(TNode::opaque(&self.el(node)));
        let known = self.animations.known.get(&key);
        let had = (self.had.get(&node)).or_else(|| known.map(|known| &known.transitions));
        let running = had.into_iter().flatten().filter(|t| is_under_way(t));
        let set = ElementAnimationSet {
            transitions: running.cloned().collect(),
            ..ElementAnimationSet::default()
        };
        if !set.transitions.is_empty() {
            set.apply_active_animations(self.context, &mut before);
        }
        Link::between(&then, before)
    }

    /// What the children of an element are going to inherit when its transitions are
    /// over, if that is anything else than what it looks like.
    fn after(&mut self, node: NodeId) -> Option<Link> {
        if self.is_quiet {
            return None;
        }
        for node in self.unknown_ancestors(node, &self.after) {
            let of = Of { node, pseudo: None };
            let link = self.tree.primary_style(node).and_then(|style| {
                let after = self.own_after(of, &style);
                (!ServoArc::ptr_eq(&after, &style)).then(|| Link::between(&style, after))?
            });
            self.after.insert(node, link);
        }
        self.after.get(&node).cloned().flatten()
    }

    /// The element and those that it inherits from which are not in `links`, the
    /// outermost first.
    fn unknown_ancestors(
        &self,
        node: NodeId,
        links: &FxHashMap<NodeId, Option<Link>>,
    ) -> Vec<NodeId> {
        let mut path = Vec::new();
        let mut next = Some(node);
        while let Some(node) = next.filter(|node| !links.contains_key(node)) {
            path.push(node);
            next = self.parent(node);
        }
        path.reverse();
        path
    }

    /// The style that an element had, without its own animations and transitions.
    fn own_before(&mut self, of: Of<'_>, then: &Style) -> Style {
        let link = match of.pseudo {
            None => self.parent(of.node).and_then(|parent| self.before(parent)),
            Some(_) => self.before(of.node),
        };
        let link = link.filter(|link| link.reaches(then));
        let rules = self.strip(then);
        if link.is_none() && rules.is_none() {
            return then.clone();
        }
        let parent = link.map(|link| link.style).or_else(|| {
            let node = match of.pseudo {
                None => self.parent(of.node)?,
                Some(_) => of.node,
            };
            self.style_then(Of { node, pseudo: None })
        });
        let rules = rules.as_ref().unwrap_or_else(|| then.rules());
        self.cascade(of, then, rules, parent.as_ref())
    }

    fn parent_after(&mut self, of: Of<'_>) -> Option<Link> {
        match of.pseudo {
            None => self.parent(of.node).and_then(|parent| self.after(parent)),
            Some(_) => self.after(of.node),
        }
    }

    /// The style that an element has got, without its own animations and transitions.
    fn own_after(&mut self, of: Of<'_>, style: &Style) -> Style {
        let link = self.parent_after(of).filter(|link| link.reaches(style));
        let rules = self.strip(style);
        if link.is_none() && rules.is_none() {
            return style.clone();
        }
        let parent = link.map(|link| link.style).or_else(|| {
            let node = match of.pseudo {
                None => self.parent(of.node)?,
                Some(_) => of.node,
            };
            self.tree.primary_style(node)
        });
        let rules = rules.as_ref().unwrap_or_else(|| style.rules());
        self.cascade(of, style, rules, parent.as_ref())
    }

    /// The rules of a style without those that are what animations and transitions
    /// give, if it has any.
    fn strip(&self, style: &Style) -> Option<StrongRuleNode> {
        let rules = self.context.stylist.rule_tree();
        rules.remove_animation_rules(style.rules())
    }

    /// What `rules` make of an element that has or had `style`.
    fn cascade(
        &self,
        of: Of<'_>,
        style: &Style,
        rules: &StrongRuleNode,
        parent: Option<&Style>,
    ) -> Style {
        // The one whose box is around its own.
        let mut layout_parent = parent.cloned();
        let mut next = match of.pseudo {
            None => self.parent(of.node),
            Some(_) => Some(of.node),
        };
        while layout_parent
            .as_ref()
            .is_some_and(|style| style.is_display_contents())
        {
            next = next.and_then(|node| self.parent(node));
            layout_parent = next.and_then(|node| self.tree.primary_style(node));
        }
        let inputs = CascadeInputs {
            rules: Some(rules.clone()),
            ..CascadeInputs::new_from_style(style)
        };
        self.context.stylist.cascade_style_and_visited(
            Some(self.el(of.node)),
            of.pseudo,
            &inputs,
            &self.context.guards,
            parent.map(|style| &**style),
            layout_parent.as_deref(),
            CascadeReparenting::No,
            &Default::default(),
            None,
            &mut Default::default(),
            &mut Default::default(),
        )
    }

    // ---- What stylo makes of it ----

    /// Shows stylo what there is now, and says so. Returns the elements that it has
    /// computed with anything else.
    fn settle(mut self) -> Vec<NodeId> {
        for Restyled { node, why, .. } in self.restyled {
            // It may have started or canceled something there.
            if *why == Restyle::Changed && self.el(*node).may_have_animations() {
                let node = TNode::opaque(&self.el(*node));
                let keys = PARTS.map(|pseudo| AnimationSetKey::new(node, pseudo));
                self.touched.extend(keys);
            }
        }
        let now = self.animations.now;
        let mut wrong = Vec::new();
        for key in std::mem::take(&mut self.touched) {
            let of = Of::from(&key);
            let el = self.el(of.node);
            let Animations {
                known,
                events,
                sets,
                ..
            } = &mut *self.animations;
            if let Some(known) = known.get_mut(&key) {
                known.step_transitions(of, now, events);
            }
            if known.get(&key).is_some_and(Known::is_empty) {
                known.remove(&key);
            }
            let known = known.get(&key);
            if known.is_some() {
                el.set_may_have_animations();
            }
            show(sets, &key, known, now);
            if self
                .style(of)
                .is_some_and(|style| !self.looks_right(&style, &key))
            {
                wrong.push(of.node);
            }
        }
        wrong
    }

    /// Whether a style was computed with what stylo is shown now.
    fn looks_right(&self, style: &Style, key: &AnimationSetKey) -> bool {
        let sets = self.animations.sets.sets.read();
        let set = sets.get(key);
        let now = self.animations.now;
        let map = set.and_then(|set| set.get_value_map_for_active_animations(now));
        let mut animations: Vec<AnimationValue> =
            map.into_iter().flatten().map(|(_, value)| value).collect();
        let mut transitions: Vec<AnimationValue> = (set.into_iter())
            .flat_map(|set| &set.transitions)
            .map(|transition| transition.calculate_value(now))
            .collect();
        for rule in style.rules().self_and_ancestors() {
            let values = match rule.cascade_level().origin() {
                CascadeOrigin::Transitions => &mut transitions,
                CascadeOrigin::Animations => &mut animations,
                _ if rule.importance().important() => continue,
                // They come before all others.
                _ => break,
            };
            let Some(block) = rule.style_source() else {
                continue;
            };
            for declaration in block.read(self.context.guards.author).declarations() {
                let is_it = |value: &AnimationValue| value.uncompute() == *declaration;
                let Some(at) = values.iter().position(is_it) else {
                    return false;
                };
                values.swap_remove(at);
            }
        }
        animations.is_empty() && transitions.is_empty()
    }
}

fn property_of(transition: &Transition) -> OwnedPropertyDeclarationId {
    transition.property_animation.property_id().to_owned()
}

fn value_at_end(transition: &Transition) -> AnimationValue {
    transition.calculate_value(transition.start_time + transition.property_animation.duration)
}

/// The properties that an animation sets.
fn properties_of(picture: &Animation) -> Vec<OwnedPropertyDeclarationId> {
    let set = ElementAnimationSet {
        animations: vec![picture.clone()],
        ..ElementAnimationSet::default()
    };
    let map = set.get_value_map_for_active_animations(0.0);
    map.into_iter().flatten().map(|(id, _)| id).collect()
}

/// A copy of a style that names only its first animation.
fn with_one_animation(style: &Style) -> Style {
    let mut one = style.clone();
    pick_animation(&mut one, style, 0);
    one
}

/// Has `one` name that animation of `style` which is at `index` in the list, and no
/// other.
fn pick_animation(one: &mut Style, style: &Style, index: usize) {
    let from = style.get_ui();
    let ui = ServoArc::make_mut(one).mutate_ui();
    macro_rules! pick {
        ($($list:ident = $value:ident;)*) => {
            $(ui.$list.0.clear();
            ui.$list.0.push(from.$value(index));)*
        };
    }
    pick! {
        animation_name = animation_name_mod;
        animation_duration = animation_duration_mod;
        animation_timing_function = animation_timing_function_mod;
        animation_delay = animation_delay_mod;
        animation_iteration_count = animation_iteration_count_mod;
        animation_direction = animation_direction_mod;
        animation_fill_mode = animation_fill_mode_mod;
        animation_play_state = animation_play_state_mod;
        animation_composition = animation_composition_mod;
    }
}
