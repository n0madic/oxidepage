//! CSS animations and transitions at given moments (ADR-0061): what they make of
//! a style, and what they say has happened.

use oxidepage_dom::node::attr_name;
use oxidepage_dom::select::{NodeRef, enter_active_tree};
use oxidepage_dom::{DomTree, LocalName, NodeId, ParseOptions, parse_document};
use oxidepage_style::{AnimationEvent, AnimationEventKind, StyleEngine, Viewport};
use style::dom::TElement;
use style::properties::{LonghandId, PropertyDeclarationId};
use style::selector_parser::PseudoElement;

struct Fixture {
    tree: DomTree,
    engine: StyleEngine,
    target: NodeId,
}

/// A document with `css` and an element `#t`, seen for the first time at 0.
fn fixture(css: &str) -> Fixture {
    fixture_of("<div id=t></div>", css)
}

/// The same with a body of its own.
fn fixture_of(body: &str, css: &str) -> Fixture {
    let tree = parse_document(body, ParseOptions::default()).tree;
    let engine = StyleEngine::new(&tree, Viewport::default());
    let target = tree
        .element_by_id(tree.document(), "t")
        .expect("no #t in the document");
    let mut fixture = Fixture {
        tree,
        engine,
        target,
    };
    fixture.add_sheet(css);
    fixture.engine.resolve_styles(&mut fixture.tree);
    fixture
}

impl Fixture {
    fn add_sheet(&mut self, css: &str) {
        let sheet = self.engine.make_stylesheet(css, self.tree.url_extra_data());
        self.engine
            .add_sheet_for_node(&self.tree, self.target, sheet);
    }

    fn set(&mut self, name: &str, value: &str) {
        self.set_at(self.target, name, value);
    }

    fn set_at(&mut self, node: NodeId, name: &str, value: &str) {
        let name = attr_name(LocalName::from(name));
        self.tree.set_attribute(node, name, value.into());
    }

    fn at(&mut self, seconds: f64) -> &mut Self {
        self.tree.set_animation_time(seconds);
        self.engine.resolve_styles(&mut self.tree);
        self
    }

    /// Moves the animations on without a restyle, as the page does for their events.
    fn only_advance(&mut self, seconds: f64) {
        self.tree.set_animation_time(seconds);
        self.engine.advance_animations(&mut self.tree);
    }

    /// Takes `node` out of the document, for good.
    fn free(&mut self, node: NodeId) {
        self.tree.remove(node);
        assert!(self.tree.free_detached_tree_if_unpinned(node));
    }

    fn get(&self, longhand: LonghandId) -> String {
        self.get_at(self.target, longhand)
    }

    fn get_at(&self, node: NodeId, longhand: LonghandId) -> String {
        let scope = enter_active_tree(&self.tree);
        let node = NodeRef::new(&scope, node);
        let data = node.borrow_data().expect("the element has no style");
        data.styles
            .primary()
            .computed_value_to_string(PropertyDeclarationId::Longhand(longhand))
    }

    fn id(&self, id: &str) -> NodeId {
        let node = self.tree.element_by_id(self.tree.document(), id);
        node.unwrap_or_else(|| panic!("no #{id} in the document"))
    }

    /// The red of the color of each, and of their `::before` if they have one.
    fn reds(&self, ids: &[&str]) -> Vec<String> {
        let mut reds = Vec::new();
        for id in ids {
            let node = self.id(id);
            reds.push(self.get_at(node, LonghandId::Color));
            let before = self.tree.pseudo_style(node, &PseudoElement::Before);
            let color = PropertyDeclarationId::Longhand(LonghandId::Color);
            reds.extend(before.map(|style| style.computed_value_to_string(color)));
        }
        let red = |color: String| {
            let (_, color) = color.split_once('(').expect("a color");
            color.split(',').next().expect("its red").to_owned()
        };
        reds.into_iter().map(red).collect()
    }

    fn opacity(&self) -> f64 {
        let value: f64 = self.get(LonghandId::Opacity).parse().unwrap();
        // They are computed as `f32`.
        (value * 1000.0).round() / 1000.0
    }

    /// The events since the last call, as `type name elapsed`.
    fn events(&mut self) -> Vec<String> {
        let say = |e: AnimationEvent| {
            let elapsed = (e.elapsed * 1000.0).round() / 1000.0;
            format!("{} {} {elapsed}", e.kind.event_type(), e.name)
        };
        let events = self.engine.take_animation_events();
        events.into_iter().map(say).collect()
    }
}

const FADE: &str = "@keyframes fade { from { opacity: 0 } to { opacity: 1 } }";

#[test]
fn a_transition_goes_from_the_old_value_to_the_new_one() {
    let mut f = fixture("#t { opacity: 0; transition: opacity 2s linear 1s } #t.on { opacity: 1 }");
    f.at(1.0).set("class", "on");
    assert_eq!(f.at(1.0).opacity(), 0.0);
    assert_eq!(f.events(), ["transitionrun opacity 0"]);
    assert_eq!(f.engine.next_animation_event(false), Some(2.0));
    assert_eq!(f.at(1.5).opacity(), 0.0, "it is held up by its delay");
    assert_eq!(f.events(), [""; 0]);

    assert_eq!(f.at(2.5).opacity(), 0.25);
    assert_eq!(f.events(), ["transitionstart opacity 0"]);
    assert_eq!(f.engine.next_animation_event(false), Some(4.0));
    assert!(f.engine.has_ending_animations());

    assert_eq!(f.at(9.0).opacity(), 1.0);
    assert_eq!(f.events(), ["transitionend opacity 2"]);
    assert_eq!(f.engine.next_animation_event(true), None);
    assert!(!f.engine.has_ending_animations());
}

#[test]
fn a_transition_that_is_turned_round_starts_from_where_it_is() {
    let mut f = fixture("#t { opacity: 0; transition: opacity 2s linear } #t.on { opacity: 1 }");
    f.set("class", "on");
    f.at(0.0);
    assert_eq!(f.at(0.5).opacity(), 0.25);
    f.events();
    f.set("class", "");
    assert_eq!(f.at(0.5).opacity(), 0.25);
    assert_eq!(
        f.events(),
        [
            "transitioncancel opacity 0.5",
            "transitionrun opacity 0",
            "transitionstart opacity 0"
        ]
    );
    // Back in the time that it took to get there.
    assert_eq!(f.engine.next_animation_event(false), Some(1.0));
    assert_eq!(f.at(1.0).opacity(), 0.0);
}

#[test]
fn an_animation_goes_round_and_ends() {
    let css = format!("{FADE} #t {{ animation: fade 2s linear 1s 2 alternate }}");
    let mut f = fixture(&css);
    assert_eq!(f.opacity(), 1.0, "it has not begun");
    assert_eq!(f.events(), [""; 0]);
    assert_eq!(f.at(2.0).opacity(), 0.5);
    assert_eq!(f.events(), ["animationstart fade 0"]);
    assert_eq!(f.at(3.5).opacity(), 0.75, "it goes back");
    assert_eq!(f.events(), ["animationiteration fade 2"]);
    assert_eq!(f.at(5.0).opacity(), 1.0, "it is over and does not fill");
    assert_eq!(f.events(), ["animationend fade 4"]);
    assert_eq!(f.engine.next_animation_event(true), None);
}

#[test]
fn iterations_that_nobody_saw_are_left_out() {
    let css = format!("{FADE} #t {{ animation: fade 2s linear infinite alternate }}");
    let mut f = fixture(&css);
    f.events();
    // In the 501st iteration, which goes back like every second one.
    assert_eq!(f.at(1002.5).opacity(), 0.75);
    assert_eq!(f.events(), ["animationiteration fade 1002"]);
    assert_eq!(f.engine.next_animation_event(true), Some(1004.0));
    assert_eq!(f.engine.next_animation_event(false), None);
    assert!(!f.engine.has_ending_animations());
}

#[test]
fn a_part_of_an_iteration_is_the_last_one() {
    let css = format!("{FADE} #t {{ animation: fade 2s linear 2.5 forwards }}");
    let mut f = fixture(&css);
    f.events();
    assert_eq!(f.engine.next_animation_event(false), Some(5.0));
    assert_eq!(f.at(60.0).opacity(), 0.5);
    assert_eq!(f.events(), ["animationend fade 5"]);
}

#[test]
fn an_animation_may_fill_before_and_after() {
    let css = format!("{FADE} #t {{ opacity: .7; animation: fade 2s linear 1s both reverse }}");
    let mut f = fixture(&css);
    assert_eq!(f.opacity(), 1.0);
    assert_eq!(f.at(9.0).opacity(), 0.0);
    // It says nothing when it is taken away after its end.
    f.events();
    f.set("style", "animation: none");
    assert_eq!(f.at(9.0).opacity(), 0.7);
    assert_eq!(f.events(), [""; 0]);
}

#[test]
fn an_animation_can_be_over_when_it_starts() {
    let css = format!("{FADE} #t {{ opacity: .7 }} #t.on {{ animation: fade 1s -5s }}");
    let mut f = fixture(&css);
    f.set("class", "on");
    assert_eq!(f.at(3.0).opacity(), 0.7);
    assert_eq!(f.events(), ["animationstart fade 1", "animationend fade 1"]);
}

#[test]
fn a_paused_animation_stays_where_it_is() {
    let css = format!("{FADE} #t {{ animation: fade 4s linear -1s paused }}");
    let mut f = fixture(&css);
    assert_eq!(f.opacity(), 0.25);
    assert_eq!(f.events(), ["animationstart fade 1"]);
    assert_eq!(f.engine.next_animation_event(true), None);
    assert!(!f.engine.has_ending_animations());
    f.set("style", "animation-play-state: running");
    f.at(10.0);
    assert_eq!(f.at(11.0).opacity(), 0.5);
    f.set("style", "animation-play-state: paused");
    f.at(11.0);
    assert_eq!(f.at(50.0).opacity(), 0.5);
    f.set("style", "animation: none");
    f.at(50.0);
    assert_eq!(f.events(), ["animationcancel fade 2"]);
}

#[test]
fn what_is_not_rendered_is_canceled() {
    let css = format!("{FADE} #t {{ animation: fade 4s linear }}");
    for how in ["display", "removed", "ancestor"] {
        let mut f = fixture(&css);
        f.at(1.0);
        f.events();
        let body = f.tree.node(f.target).parent().unwrap();
        match how {
            "display" => f.set("style", "display: none"),
            "removed" => f.tree.remove(f.target),
            _ => f.set_at(body, "style", "display: none"),
        }
        f.at(1.0);
        assert_eq!(f.events(), ["animationcancel fade 1"], "{how}");
        assert_eq!(f.engine.next_animation_event(true), None, "{how}");
        f.at(60.0);
        assert_eq!(f.events(), [""; 0], "{how}");
    }
}

#[test]
fn keyframes_may_come_after_what_names_them() {
    let mut f = fixture("#t { animation: fade 2s linear }");
    assert_eq!(f.engine.next_animation_event(true), None);
    let head = f
        .tree
        .node(f.tree.node(f.target).parent().unwrap())
        .parent();
    let sheet = f.engine.make_stylesheet(FADE, f.tree.url_extra_data());
    f.engine.add_sheet_for_node(&f.tree, head.unwrap(), sheet);
    f.at(1.0);
    assert_eq!(f.events(), ["animationstart fade 0"]);
    assert_eq!(f.at(2.0).opacity(), 0.5);
}

#[test]
fn times_out_of_all_proportion_do_no_harm() {
    let css = format!(
        "{FADE} #t {{ animation: fade 1e38s 1e38s infinite, fade 1e-9s infinite, \
         fade 1s -1e38s 1e30, fade 1e38s 1e38 }}"
    );
    let mut f = fixture(&css);
    for at in [0.0, 1e-9, 1.0, 1e9, 1e300] {
        f.at(at);
        assert!(f.opacity().is_finite());
        assert!(
            f.engine
                .next_animation_event(true)
                .is_none_or(f64::is_finite)
        );
    }
}

/// Stylo forgets an animation that has ended, and starts whatever a style names
/// when a rule was added.
#[test]
fn an_animation_that_has_ended_does_not_start_over() {
    let css = format!(
        "{FADE} #t {{ opacity: .7; animation: fade 1s; transition: opacity 5s }}\
         #t.more {{ animation: fade 1s, wide 4s linear }} #t.long {{ animation: fade 8s linear }}\
         @keyframes wide {{ from {{ width: 0 }} to {{ width: 100px }} }}"
    );
    let mut f = fixture(&css);
    f.at(3.0);
    assert_eq!(f.events(), ["animationstart fade 0", "animationend fade 1"]);
    f.add_sheet(&format!("{css} #t {{ color: red }}"));
    assert_eq!(f.at(4.0).opacity(), 0.7);
    assert_eq!(f.get(LonghandId::Color), "rgb(255, 0, 0)");
    assert_eq!(f.events(), [""; 0]);

    // Next to another one it is still the same.
    f.set("class", "more");
    f.at(4.0);
    assert_eq!(f.events(), ["animationstart wide 0"]);
    assert_eq!(f.at(5.0).opacity(), 0.7);
    assert_eq!(f.get(LonghandId::Width), "25px");

    // It is not over any more when it lasts longer.
    f.set("class", "long");
    assert_eq!(f.at(6.0).opacity(), 0.75);
    assert_eq!(
        f.events(),
        ["animationcancel wide 2", "animationstart fade 8"]
    );

    // The way to have it start over is to take it away. That is no transition.
    f.set("style", "animation: none");
    assert_eq!(f.at(6.0).opacity(), 0.7);
    f.set("style", "");
    f.set("class", "");
    assert_eq!(f.at(6.0).opacity(), 0.0);
}

/// Stylo looks no further than the first that it knows already.
#[test]
fn all_animations_of_an_element_are_updated() {
    let css = format!(
        "{FADE} @keyframes wide {{ from {{ width: 0 }} to {{ width: 100px }} }}\
         #t {{ animation: fade 4s linear, wide 4s linear }}\
         #t.held {{ animation-play-state: paused }}\
         #t.one {{ animation: wide 4s linear }}\
         #t.three {{ animation: gone 4s, wide 4s linear, fade 4s linear }}"
    );
    let look = |f: &Fixture| (f.opacity(), f.get(LonghandId::Width));
    let mut f = fixture(&css);
    f.at(1.0).set("class", "held");
    f.at(1.0);
    assert_eq!(look(f.at(9.0)), (0.25, "25px".to_owned()));
    f.set("class", "");
    f.at(9.0);
    assert_eq!(look(f.at(10.0)), (0.5, "50px".to_owned()));
    f.events();

    f.set("class", "one");
    f.at(10.0);
    assert_eq!(f.events(), ["animationcancel fade 2"]);
    f.set("class", "three");
    f.at(10.0);
    assert_eq!(f.events(), ["animationstart fade 0"]);
    assert_eq!(look(f.at(11.0)), (0.25, "75px".to_owned()));
    assert_eq!(look(f.at(12.0)), (0.5, f.get(LonghandId::Width)));
    assert_eq!(f.events(), ["animationend wide 4"]);
}

/// What an animation does to a property is no change that a transition follows.
#[test]
fn an_animation_does_not_start_transitions() {
    let css = format!(
        "{FADE} #t {{ opacity: .7; transition: all 1s linear }} #t.on {{ animation: fade 4s linear }}\
         #t.over {{ animation: fade 4s -9s }} #t.less {{ opacity: .3 }}"
    );
    let mut f = fixture(&css);
    f.set("class", "on");
    assert_eq!(f.at(0.0).opacity(), 0.0);
    assert_eq!(f.at(1.0).opacity(), 0.25);
    f.set("class", "on less");
    assert_eq!(f.at(2.0).opacity(), 0.5);
    assert_eq!(f.at(5.0).opacity(), 0.3);
    assert_eq!(f.at(5.5).opacity(), 0.3);
    assert_eq!(f.events(), ["animationstart fade 0", "animationend fade 4"]);
    f.set("class", "less over");
    assert_eq!(f.at(5.5).opacity(), 0.3);
    assert_eq!(f.events(), [""; 0], "the same animation, which has ended");

    // Without one they are as ever.
    f.set("class", "");
    f.at(6.0);
    assert_eq!(f.at(6.5).opacity(), 0.5);
}

/// The other changes go over the bounds of its time as well.
#[test]
fn an_animation_can_be_moved_by_its_delay() {
    let css = format!("{FADE} #t {{ animation: fade 100s linear 2 }}");
    let mut f = fixture(&css);
    f.at(1.0);
    f.events();
    let mut to = |delay| {
        f.set("style", &format!("animation-delay: {delay}s"));
        f.at(1.0);
        f.events()
    };
    assert_eq!(to(-150), ["animationiteration fade 100"]);
    assert_eq!(to(-50), ["animationiteration fade 100"]);
    assert_eq!(to(20), ["animationend fade 0"]);
    assert_eq!(
        to(-300),
        ["animationstart fade 200", "animationend fade 200"]
    );
}

/// It takes the property over at once. The transition goes on behind it, and may be
/// seen again. All of this is as in Chrome.
#[test]
fn an_animation_masks_a_transition_that_is_under_way() {
    let css = format!(
        "{FADE} #t {{ opacity: .8 }} #t, #t::before {{ transition: opacity 4s linear }}\
         #t.less {{ opacity: 0 }}\
         #t.on {{ animation: fade 4s linear }} #t.later {{ animation: fade 4s linear 1s }}\
         #t.short {{ animation: fade 1s linear }} #t.none {{ transition: none }}"
    );
    let start = |class: &str| {
        let mut f = fixture(&css);
        f.set("class", "less");
        f.at(0.0);
        assert_eq!(f.at(2.0).opacity(), 0.4);
        f.events();
        f.set("class", &format!("less {class}"));
        f.at(2.0);
        f
    };
    let mut f = start("on");
    assert_eq!(f.opacity(), 0.0);
    assert_eq!(f.at(3.0).opacity(), 0.25);
    assert_eq!(f.events(), ["animationstart fade 0"]);
    assert_eq!(f.at(5.0).opacity(), 0.75);
    assert_eq!(f.events(), ["transitionend opacity 4"]);
    assert_eq!(f.at(6.0).opacity(), 0.0);
    assert_eq!(f.events(), ["animationend fade 4"]);

    // One that has not begun leaves it alone until then.
    let mut f = start("later");
    assert_eq!(f.opacity(), 0.4);
    assert_eq!(f.at(2.5).opacity(), 0.3);
    assert_eq!(f.events(), [""; 0]);
    assert_eq!(f.at(3.5).opacity(), 0.125);

    let mut f = start("short");
    assert_eq!(f.at(2.5).opacity(), 0.5);
    assert_eq!(f.at(3.0).opacity(), 0.2);
    assert_eq!(f.at(3.5).opacity(), 0.1);
    assert_eq!(f.events(), ["animationstart fade 0", "animationend fade 1"]);

    let mut f = start("on");
    f.events();
    f.set("class", "less on none");
    assert_eq!(f.at(3.0).opacity(), 0.25);
    assert_eq!(f.events(), ["transitioncancel opacity 3"]);
}

/// Not in that of the passes that it takes to compute the styles.
#[test]
fn what_starts_at_once_is_in_the_order_of_the_document() {
    let names = ["wide", "tall"].map(|name| format!("@keyframes {name} {{ to {{ top: 9px }} }}"));
    let css = format!(
        "{FADE} {} #t {{ animation: fade 9s }} #t.on {{ animation: fade 9s, wide 9s }}\
         #t.on::before {{ content: ''; animation: tall 9s }}",
        names.concat()
    );
    let mut f = fixture(&css);
    f.at(1.0).events();
    f.set("class", "on");
    f.at(1.0);
    assert_eq!(
        f.events(),
        ["animationstart wide 0", "animationstart tall 0"]
    );
}

/// It loses its style when it is taken out, if only for a moment.
#[test]
fn what_is_moved_starts_over() {
    let css = format!(
        "{FADE} #t {{ opacity: .8; transition: opacity 2s linear }} #t.less {{ opacity: 0 }}\
         #t.on {{ animation: fade 2s linear }}"
    );
    let moved = |f: &mut Fixture| {
        let parent = f.tree.node(f.target).parent().unwrap();
        f.tree.remove(f.target);
        f.tree.append_child(parent, f.target).unwrap();
    };
    let mut f = fixture(&css);
    f.set("class", "on");
    assert_eq!(f.at(1.0).at(2.0).opacity(), 0.5);
    f.events();
    moved(&mut f);
    assert_eq!(f.at(2.0).opacity(), 0.0);
    assert_eq!(
        f.events(),
        ["animationcancel fade 1", "animationstart fade 0"]
    );
    f.at(5.0).events();
    moved(&mut f);
    assert_eq!(f.at(5.0).opacity(), 0.0, "one that had ended does as well");

    let mut f = fixture(&css);
    f.set("class", "less");
    assert_eq!(f.at(0.0).at(1.0).opacity(), 0.4);
    f.events();
    moved(&mut f);
    assert_eq!(f.at(1.0).opacity(), 0.0);
    assert_eq!(f.events(), ["transitioncancel opacity 1"]);
    // Nor does a transition begin at the style of before.
    f.set("class", "");
    moved(&mut f);
    assert_eq!(f.at(1.0).opacity(), 0.8);
    assert_eq!(f.events(), [""; 0]);
}

/// Whatever changes about it, and also while it is paused. As in Chrome.
#[test]
fn a_changed_animation_goes_on_from_where_it_is() {
    let css = format!("{FADE} #t {{ animation: fade 4s linear 2 }}");
    let start = |style: &str| {
        let mut f = fixture(&css);
        f.at(1.0).events();
        f.set("style", style);
        f.at(1.0);
        f
    };
    let mut f = start("animation-direction: reverse");
    assert_eq!(f.opacity(), 0.75);
    assert_eq!(f.at(5.0).opacity(), 0.75);
    f.set("style", "animation-direction: alternate");
    assert_eq!(f.at(5.0).opacity(), 0.75);
    assert_eq!(f.at(6.0).opacity(), 0.5);

    let mut f = start("animation-play-state: paused");
    f.at(2.0);
    f.set("style", "animation-delay: -1s");
    assert_eq!(f.at(2.0).opacity(), 0.5);
    assert_eq!(f.at(3.0).opacity(), 0.75);
    assert_eq!(f.events(), [""; 0]);
    f.at(9.0);
    assert_eq!(f.events(), ["animationend fade 8"]);

    let mut f = start("animation-play-state: paused; animation-delay: -5s");
    assert_eq!(f.opacity(), 0.5);
    assert_eq!(f.events(), ["animationiteration fade 4"]);
    // That was of the second iteration, and this is of the first.
    f.set("style", "animation-duration: 2s");
    assert_eq!(f.at(7.0).opacity(), 0.5);
    assert_eq!(f.events(), ["animationiteration fade 2"]);
    f.set(
        "style",
        "animation-iteration-count: 1.5; animation-duration: 2s",
    );
    assert_eq!(f.at(8.0).opacity(), 0.0);
    assert_eq!(f.at(9.0).opacity(), 1.0);
    assert_eq!(
        f.events(),
        ["animationiteration fade 2", "animationend fade 3"]
    );
}

/// Script can still ask for its style.
#[test]
fn what_is_not_displayed_has_the_style_without_an_animation() {
    let css = format!(
        "{FADE} #t {{ opacity: .8 }} #t.on {{ animation: fade 2s linear }}\
         #t.tr {{ opacity: 0; transition: opacity 2s linear }}"
    );
    for (class, event) in [
        ("on", "animationcancel fade 1"),
        ("tr", "transitioncancel opacity 1"),
    ] {
        let mut f = fixture(&css);
        f.set("class", class);
        f.at(0.0);
        f.at(1.0).events();
        f.set("style", "display: none");
        f.at(1.0);
        assert_eq!(f.opacity(), if class == "on" { 0.8 } else { 0.0 });
        assert_eq!(f.events(), [event]);
    }
}

/// Or every read of a geometry would compute the styles again.
#[test]
fn styles_come_to_rest() {
    let css = format!(
        "{FADE} @keyframes wide {{ to {{ width: 9px }} }} #t, #t::before {{ transition: all 9s }}\
         #t.over {{ animation: fade 1s }} #t.fills {{ animation: fade 1s both }}\
         #t.held {{ animation: fade 3s 2 -4s paused }} #t.held-over {{ animation: fade 1s -5s paused }}\
         #t.masks {{ animation: fade 5s }} #t.two {{ animation: fade 5s, wide 1s }}\
         #t.twice {{ animation: fade 5s, fade 1s }} #t.later {{ animation: fade 1s 5s backwards }}\
         #t.less {{ opacity: .1 }} #t.none {{ display: none }}"
    );
    for class in [
        "over",
        "fills",
        "held",
        "held-over",
        "masks",
        "two",
        "twice",
        "later",
        "over none",
        "",
    ] {
        let mut f = fixture(&css);
        f.set("class", "less");
        f.at(1.0);
        f.set("class", &format!("less {class}"));
        for time in [1.0, 1.5, 3.0] {
            f.at(time);
            let version = f.tree.style_version();
            f.at(time);
            assert_eq!(f.tree.style_version(), version, "{class} at {time}");
        }
        // Nor does a new rule keep it busy.
        f.add_sheet(&format!("{css} p {{ color: red }}"));
        f.at(3.0);
        let version = f.tree.style_version();
        f.at(3.0);
        assert_eq!(f.tree.style_version(), version, "{class} with a new rule");
        f.events();
        f.at(3.0);
        assert_eq!(f.events(), [""; 0], "{class}");
    }
}

/// What `::before` looked like while the element was hidden is where nothing starts
/// from: it was not there.
#[test]
fn a_pseudo_element_begins_when_its_element_is_shown() {
    let css = format!(
        "{FADE} #t::before {{ content: 'x'; animation: fade 1s linear }}\
         #t::after {{ content: 'x'; opacity: 0; transition: opacity 1s }}\
         #t {{ display: none }} #t.on {{ display: block }} #t.on::after {{ opacity: 1 }}"
    );
    for by_class in [true, false] {
        let mut f = fixture(&css);
        f.at(1.0);
        assert_eq!(f.events(), [""; 0]);
        let (name, value) = if by_class {
            ("class", "on")
        } else {
            ("style", "display: block")
        };
        f.set(name, value);
        f.at(1.0);
        assert_eq!(f.events(), ["animationstart fade 0"], "{name}");
        f.at(3.0);
        assert_eq!(f.events(), ["animationend fade 1"], "{name}");
    }
}

/// It has set nothing yet, so what changes with it is a change like any other.
#[test]
fn an_animation_in_its_delay_holds_no_transition_back() {
    let css = format!(
        "{FADE} #t {{ opacity: 0; transition: opacity 1s linear; animation: fade 1s 5s }}\
         #t.on {{ opacity: 1; animation: none }}"
    );
    let mut f = fixture(&css);
    f.at(1.0).set("class", "on");
    assert_eq!(f.at(1.0).opacity(), 0.0);
    assert_eq!(f.at(1.5).opacity(), 0.5);
    f.at(3.0);
    assert_eq!(
        f.events(),
        [
            "animationcancel fade 0",
            "transitionrun opacity 0",
            "transitionstart opacity 0",
            "transitionend opacity 1"
        ]
    );
}

#[test]
fn a_transition_named_after_the_direction_of_text_is_one_like_any_other() {
    let mut f = fixture(
        "@keyframes wide { from, to { width: 500px } }\
         #t { inline-size: 0; transition: inline-size 4s linear }\
         #t.on { inline-size: 100px } #t.over { animation: wide 1s }",
    );
    f.set("class", "on");
    f.at(0.0);
    f.at(1.0).set("class", "on over");
    f.at(1.0);
    f.at(1.5);
    assert_eq!(f.get(LonghandId::Width), "500px");
    f.at(2.5);
    assert_eq!(f.get(LonghandId::Width), "62.5px");
    f.at(4.0);
    assert_eq!(
        f.events(),
        [
            "transitionrun width 0",
            "transitionstart width 0",
            "animationstart wide 0",
            "animationend wide 1",
            "transitionend width 4"
        ]
    );
}

/// Whatever comes first is computed again, and never from what the animation has
/// made of it. The values are those of Chrome.
#[test]
fn a_missing_keyframe_is_the_style_without_the_animation() {
    let css = "@keyframes in { from { opacity: 0 } } @keyframes out { to { opacity: 0 } }\
               #t { animation: in 4s linear } #t.held { animation-play-state: paused }\
               #t.half { opacity: .5 } #t.out { animation-name: out }";
    let mut f = fixture(css);
    assert_eq!(f.at(1.0).at(2.0).opacity(), 0.5);
    f.add_sheet(&format!("{css} p {{ color: red }}"));
    assert_eq!(f.at(2.0).opacity(), 0.5);
    assert_eq!(f.at(3.0).opacity(), 0.75);
    f.set("class", "held");
    f.at(3.0);
    f.set("class", "");
    f.at(3.0);
    assert_eq!(f.at(3.6).opacity(), 0.9);
    // It goes to what the style is by then.
    f.set("class", "half");
    assert_eq!(f.at(3.6).opacity(), 0.45);
    assert_eq!(f.at(4.0).opacity(), 0.5);
    assert_eq!(f.events(), ["animationstart in 0", "animationend in 4"]);

    f.set("class", "out");
    assert_eq!(f.at(4.0).at(5.0).opacity(), 0.75);
    f.set("class", "out half");
    assert_eq!(f.at(5.0).opacity(), 0.375);
}

/// The timing function is that of the keyframes, whichever way they are gone
/// through. The values are those of Chrome.
#[test]
fn what_runs_backwards_eases_backwards() {
    for (animation, opacity) in [
        ("ease -.25s reverse", 0.96),
        ("ease-in -.25s reverse", 0.622),
        ("steps(3) -.25s reverse", 0.667),
        ("ease -1.25s 2 alternate", 0.96),
        ("ease -.25s 2 alternate-reverse", 0.96),
        ("ease -1.25s 2 alternate-reverse", 0.409),
    ] {
        for state in ["paused", "running"] {
            let css = format!("{FADE} #t {{ animation: fade 1s {animation} {state} }}");
            let ours = fixture(&css).opacity();
            let is_close = (ours - opacity).abs() < 0.0015;
            assert!(is_close, "{animation} {state}: {ours}, not {opacity}");
        }
    }
}

#[test]
fn an_animation_goes_with_its_keyframes() {
    let css = "#t { width: 50px; animation: wide 2s linear }";
    let mut f = fixture(&format!(
        "{css} @keyframes wide {{ from {{ width: 100px }} to {{ width: 300px }} }}"
    ));
    assert_eq!(f.at(1.0).get(LonghandId::Width), "200px");
    f.events();
    f.add_sheet(css);
    assert_eq!(f.at(1.0).get(LonghandId::Width), "50px");
    assert_eq!(f.events(), ["animationcancel wide 1"]);
    assert_eq!(f.engine.next_animation_event(true), None);
}

/// Other keyframes of the same name take their place without a word.
#[test]
fn keyframes_can_be_exchanged() {
    let css = |to: u32| {
        format!(
            "#t {{ animation: wide 2s linear }}\
             @keyframes wide {{ from {{ width: 0 }} to {{ width: {to}px }} }}"
        )
    };
    let mut f = fixture(&css(100));
    assert_eq!(f.at(1.0).get(LonghandId::Width), "50px");
    f.events();
    f.add_sheet(&css(300));
    assert_eq!(f.at(1.0).get(LonghandId::Width), "150px");
    assert_eq!(f.events(), [""; 0]);
}

#[test]
fn the_same_name_may_be_there_twice() {
    let mut f = fixture(
        "@keyframes a { to { width: 7px } } @keyframes b { to { width: 100px } }\
         #t { width: 0; animation: a 2s linear, a 2s 4s linear, b 4s linear forwards }",
    );
    // A quarter of the way from where the first has got to.
    assert_eq!(f.at(1.0).get(LonghandId::Width), "27.625px");
    assert_eq!(
        f.events(),
        ["animationstart a 0", "animationstart b 0"],
        "the second is held up"
    );
    assert_eq!(f.at(5.0).get(LonghandId::Width), "100px");
    assert_eq!(
        f.events(),
        ["animationend a 2", "animationstart a 0", "animationend b 4"]
    );
    assert_eq!(f.at(9.0).get(LonghandId::Width), "100px");
    assert_eq!(f.events(), ["animationend a 2"]);
    // The first of them is the one that stays.
    f.set("style", "animation: a 20s linear");
    f.at(9.0);
    assert_eq!(f.events(), ["animationstart a 20"]);
}

/// What a keyframe leaves out is what the animations before it make of the style.
/// The values are those of Chrome.
#[test]
fn an_animation_starts_from_the_one_before_it() {
    let css = format!(
        "{FADE} @keyframes out {{ to {{ opacity: 0 }} }}\
         #t {{ animation: fade 1s linear -.5s paused, out 1s linear -.25s paused }}\
         #t.runs {{ animation-play-state: running }}"
    );
    let mut f = fixture(&css);
    assert_eq!(f.opacity(), 0.375);
    f.set("class", "runs");
    assert_eq!(f.at(0.0).opacity(), 0.375);
    assert_eq!(f.at(0.25).opacity(), 0.375, "half of three quarters");
    // The first is over and does not fill.
    assert_eq!(f.at(0.65).opacity(), 0.1);
}

const RED: &str = "body { color: rgb(0, 0, 0) } body.on { color: rgb(200, 0, 0) }";

fn nested(css: &str) -> Fixture {
    let body = "<div id=a><div id=b><p id=t></p></div></div>";
    fixture_of(body, &format!("{RED} {css}"))
}

/// Each starts one of its own, once, and all are over together.
#[test]
fn nested_elements_change_together() {
    let mut f = nested("* { transition: color 1s linear }");
    let body = f.tree.node(f.id("a")).parent().unwrap();
    f.set_at(body, "class", "on");
    f.at(0.0);
    assert_eq!(f.reds(&["a", "b", "t"]), ["0", "0", "0"]);
    let begins = ["transitionrun color 0", "transitionstart color 0"];
    assert_eq!(f.events(), begins.repeat(4));
    for (at, red) in [(0.1, "20"), (0.25, "50"), (0.5, "100"), (0.9, "180")] {
        assert_eq!(f.at(at).reds(&["a", "b", "t"]), [red; 3]);
        assert_eq!(f.events(), [""; 0], "at {at}");
    }
    assert_eq!(f.at(1.0).reds(&["a", "b", "t"]), ["200"; 3]);
    assert_eq!(f.events(), ["transitionend color 1"; 4]);
    assert!(!f.engine.has_ending_animations());

    // And back again from the middle of it.
    f.set_at(body, "class", "");
    f.at(2.0);
    assert_eq!(f.at(2.25).reds(&["a", "b", "t"]), ["150"; 3]);
    f.events();
    f.set_at(body, "class", "on");
    assert_eq!(f.at(2.25).reds(&["a", "b", "t"]), ["150"; 3]);
    let said = f.events();
    assert_eq!(said.len(), 12, "{said:?}");
    assert_eq!(f.at(2.375).reds(&["a", "b", "t"]), ["175"; 3]);
    assert_eq!(f.at(2.5).reds(&["a", "b", "t"]), ["200"; 3]);
    assert_eq!(f.events(), ["transitionend color 0.25"; 4]);
}

/// That of a child goes to where the one of its parent is going, and not to where
/// it is.
#[test]
fn a_nested_transition_has_a_time_of_its_own() {
    let css = "body { transition: color 4s linear } #b, #t::before { transition: color 1s linear }\
               #t { transition: width 1s linear; width: 0 } #t.wide { width: 100px }\
               #t::before { content: 'x' }";
    let mut f = nested(css);
    let body = f.tree.node(f.id("a")).parent().unwrap();
    let all = ["a", "b", "t"];
    f.set_at(body, "class", "on");
    f.at(0.0);
    // `#t` follows `#b`, and `::before` has got one that is as long.
    assert_eq!(f.at(0.5).reds(&all), ["25", "100", "100", "100"]);
    f.events();
    // What else happens to them does not matter.
    f.set("class", "wide");
    f.set_at(f.id("b"), "title", "x");
    f.at(0.5);
    assert_eq!(
        f.events(),
        ["transitionrun width 0", "transitionstart width 0"]
    );
    assert_eq!(f.at(0.7).reds(&all), ["35", "140", "140", "140"]);
    assert_eq!(f.get(LonghandId::Width), "20px");
    assert_eq!(f.events(), [""; 0]);
    // It is over, and the property is inherited again.
    assert_eq!(f.at(2.0).reds(&all), ["100"; 4]);
    assert_eq!(
        f.events(),
        [
            "transitionend color 1",
            "transitionend color 1",
            "transitionend width 1"
        ]
    );
    f.set("class", "");
    assert_eq!(f.at(2.0).at(3.5).reds(&all), ["175"; 4]);
    assert_eq!(f.at(4.0).reds(&all), ["200"; 4]);
    let said = f.events();
    assert!(!said[..said.len() - 1].contains(&"transitionrun color 0".to_owned()));
    assert_eq!(said.last().unwrap(), "transitionend color 4");
}

/// It follows it instead, or it would never catch up.
#[test]
fn an_animation_of_a_parent_starts_no_transitions() {
    let css = "* { transition: all 1s linear } #t::before { content: 'x' }\
               @keyframes redden { from { color: rgb(0, 0, 0) } to { color: rgb(200, 0, 0) } }\
               body.on { animation: redden 4s linear infinite }\
               #t { width: 0 } #t.wide { width: 100px }";
    let mut f = nested(css);
    let body = f.tree.node(f.id("a")).parent().unwrap();
    f.set_at(body, "style", "color: rgb(0, 0, 0)");
    f.at(0.0);
    f.set_at(body, "class", "on");
    f.at(0.0);
    let all = ["a", "b", "t"];
    assert_eq!(f.at(1.0).reds(&all), ["50"; 4]);
    assert_eq!(f.at(1.5).reds(&all), ["75"; 4]);
    assert_eq!(f.events(), ["animationstart redden 0"]);
    assert!(!f.engine.has_ending_animations());
    // Nor when it is the style that changes just now.
    f.set("class", "wide");
    assert_eq!(f.at(2.0).reds(&all), ["100"; 4]);
    assert_eq!(f.at(2.5).reds(&all), ["125"; 4]);
    f.set_at(body, "class", "");
    assert_eq!(f.at(2.5).reds(&all), ["0"; 4]);
    assert_eq!(
        f.events(),
        [
            "transitionrun width 0",
            "transitionstart width 0",
            "animationcancel redden 2.5"
        ]
    );
}

/// Not even if the style that it was laid over is another one by then.
#[test]
fn an_animation_that_is_taken_away_starts_no_transition() {
    let css = format!(
        "{FADE} #t {{ transition: opacity 1s linear; opacity: .2; animation: fade 4s linear }}\
         #t.off {{ animation: none; opacity: .8 }}"
    );
    let mut f = fixture(&css);
    assert_eq!(f.at(1.0).opacity(), 0.25);
    f.set("class", "off");
    assert_eq!(f.at(1.0).opacity(), 0.8);
    assert_eq!(
        f.events(),
        ["animationstart fade 0", "animationcancel fade 1"]
    );
    // Nor does one that comes.
    f.set("class", "");
    assert_eq!(f.at(1.0).opacity(), 0.0);
    assert_eq!(f.events(), ["animationstart fade 0"]);
}

/// Nothing about the element itself says that they are others by then.
#[test]
fn keyframes_follow_the_units_that_they_are_in() {
    let css = "html { font-size: 10px } html.big { font-size: 20px }\
               #a { font-size: 10px } #a.big { font-size: 30px }\
               @keyframes wide { from, to { width: 10rem; height: 10em } }\
               #t { animation: wide 4s }";
    let mut f = fixture_of("<div id=a><div id=t></div></div>", css);
    let size = |f: &Fixture| (f.get(LonghandId::Width), f.get(LonghandId::Height));
    assert_eq!(size(&f), ("100px".into(), "100px".into()));
    let root = f.tree.document_element_of(f.tree.document()).unwrap();
    f.set_at(root, "class", "big");
    f.at(0.0);
    assert_eq!(size(&f), ("200px".into(), "100px".into()));
    f.set_at(f.id("a"), "class", "big");
    f.at(0.0);
    assert_eq!(size(&f), ("200px".into(), "300px".into()));
}

/// The first of a name goes on, and the others are canceled in their order.
#[test]
fn animations_are_canceled_in_order() {
    let mut names = String::new();
    let mut css = String::new();
    let mut expected = Vec::new();
    for i in 0..12 {
        css.push_str(&format!("@keyframes k{i} {{ to {{ width: {i}px }} }}"));
        names.push_str(&format!("{}k{i} 4s", if i == 0 { "" } else { "," }));
        expected.push(format!("animationcancel k{i} 1"));
    }
    let mut f = fixture(&format!(
        "{css} #t {{ animation: {names} }} #t.off {{ animation: none }}"
    ));
    f.at(1.0);
    f.events();
    f.set("class", "off");
    f.at(1.0);
    assert_eq!(f.events(), expected);
}

/// What an animation of the parent does to them is not worth a look at those that
/// inherit nothing of it.
#[test]
fn children_of_an_animated_element_are_left_alone() {
    let css = "@keyframes wide { from { width: 0 } to { width: 100px } }\
               #a { animation: wide 1s linear } #b { width: inherit }";
    let mut f = fixture_of("<div id=a><div id=b></div><div id=t></div></div>", css);
    let style = f.tree.primary_style(f.target).unwrap();
    f.at(0.5);
    assert_eq!(f.get_at(f.id("b"), LonghandId::Width), "50px");
    let same = f.tree.primary_style(f.target).unwrap();
    assert!(std::ptr::eq(&*style, &*same), "it was computed again");
}

/// The part that a negative delay leaves out is shorter as well.
#[test]
fn a_transition_that_is_turned_round_leaves_out_less() {
    let css = "#t { opacity: 0; transition: opacity 1s linear -.2s } #t.on { opacity: 1 }";
    let mut f = fixture(css);
    f.set("class", "on");
    assert_eq!(f.at(0.0).opacity(), 0.2);
    assert_eq!(f.at(0.3).opacity(), 0.5);
    f.events();
    f.set("class", "");
    // There is half of it to go, so that half of the delay counts.
    assert_eq!(f.at(0.3).opacity(), 0.4);
    assert_eq!(
        f.events(),
        [
            "transitioncancel opacity 0.5",
            "transitionrun opacity 0.1",
            "transitionstart opacity 0.1"
        ]
    );
    f.at(0.75);
    assert_eq!(f.events(), ["transitionend opacity 0.5"]);
}

/// It has moved, no restyle has come to it since, and now there is no such element.
#[test]
fn an_element_may_be_gone_before_its_animation_is_seen() {
    // One that leans on the animation before it, so that all that have moved are
    // looked at again.
    let css = "@keyframes a { from { opacity: 0 } } @keyframes b { to { opacity: .5 } }\
        #t { animation: a 4s linear, b 4s linear } p { animation: a 4s linear }";
    let mut f = fixture_of("<div id=t></div><p id=p></p><p id=q></p>", css);
    f.at(0.0);
    f.only_advance(1.0);
    let (freed, removed) = (f.id("p"), f.id("q"));
    f.free(freed);
    f.tree.remove(removed);
    f.only_advance(2.0);
    f.only_advance(3.0);
    // From .75 to .5, of which three quarters are over.
    assert_eq!(f.at(3.0).opacity(), 0.563);
    let events = f.events();
    let canceled = |e: &&String| e.as_str() == "animationcancel a 2";
    assert_eq!(events.iter().filter(canceled).count(), 2, "{events:?}");
}

/// Whatever happens in between, all that has begun ends, once, and the styles are in
/// the end what they are in a document that nothing has happened to.
#[test]
fn everything_comes_to_rest() {
    const BODY: &str = "<div id=a><div id=b><p id=c></p></div><p id=t></p></div>";
    const IDS: [&str; 4] = ["a", "b", "c", "t"];
    const CSS: &str = "@keyframes in { from { opacity: 0 } }\
        @keyframes wide { to { width: 300px; color: rgb(9, 9, 9) } }\
        @keyframes both { 50% { opacity: .1; width: 9px } }\
        * { transition: color .5s, width .3s linear .2s }\
        #c::before { content: 'x'; transition: all .7s -.1s }\
        .x0 { color: rgb(200, 0, 0); animation: in 1s, both .4s 3 alternate }\
        .x1 { color: rgb(0, 200, 0); width: 90px; transition: all .2s }\
        .x2 { width: 20px; opacity: .5; animation: wide .3s .2s, in .8s reverse }\
        .x3 { color: rgb(0, 0, 200); animation: none }\
        .x4 { display: none }\
        .x5 { transition: none; animation: both .5s, both .5s -.2s, wide 1s }";
    let look = |f: &Fixture| {
        let mut all = Vec::new();
        for id in IDS {
            let node = f.id(id);
            for longhand in [LonghandId::Color, LonghandId::Width, LonghandId::Opacity] {
                // What is not displayed may have no style at all.
                let style = f.tree.primary_style(node);
                let property = PropertyDeclarationId::Longhand(longhand);
                all.push(style.map(|style| style.computed_value_to_string(property)));
            }
        }
        all
    };

    let names = |classes: &[bool; 6]| {
        let on = (0..6).filter(|&class| classes[class]);
        let names: Vec<_> = on.map(|class| format!("x{class}")).collect();
        names.join(" ")
    };

    let mut seed = 1_u32;
    let mut random = move |below: usize| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 16) as usize % below
    };
    for round in 0..80 {
        let mut f = fixture_of(BODY, CSS);
        let mut classes = [const { [false; 6] }; 4];
        let mut now = 0.0;
        let mut heard = Vec::new();
        for _ in 0..12 {
            for _ in 0..=random(2) {
                let (element, class) = (random(4), random(6));
                classes[element][class] ^= true;
                f.set_at(f.id(IDS[element]), "class", &names(&classes[element]));
            }
            if random(6) == 0 {
                f.add_sheet(CSS);
            }
            match random(6) {
                // Another element in its place.
                0 => {
                    let (old, parent) = (f.id("c"), f.id("b"));
                    f.free(old);
                    let name = f.tree.node(parent).as_element().unwrap().name.clone();
                    let new = f.tree.create_element(name, Vec::new());
                    f.set_at(new, "id", "c");
                    f.set_at(new, "class", &names(&classes[2]));
                    f.tree.append_child(parent, new).unwrap();
                }
                1 => {
                    let (moved, parent) = (f.id("b"), f.id("a"));
                    f.tree.append_child(parent, moved).unwrap();
                }
                _ => {}
            }
            now += random(5) as f64 * 0.1;
            if random(3) == 0 {
                f.only_advance(now);
            } else {
                f.at(now);
            }
            heard.append(&mut f.engine.take_animation_events());
        }
        // What the last changes start begins here.
        f.at(now).at(now + 10.0);
        heard.append(&mut f.engine.take_animation_events());
        assert!(!f.engine.has_ending_animations(), "round {round}");
        assert_eq!(f.engine.next_animation_event(true), None, "round {round}");

        let mut under_way = std::collections::HashMap::new();
        for event in &heard {
            let key = (event.node, event.pseudo_element, event.name.clone());
            let count: &mut i32 = under_way.entry(key).or_default();
            match event.kind {
                AnimationEventKind::AnimationStart | AnimationEventKind::TransitionRun => {
                    *count += 1;
                }
                AnimationEventKind::AnimationEnd | AnimationEventKind::TransitionEnd => {
                    *count -= 1;
                }
                // One that was still held up has not started, and says so all the same.
                AnimationEventKind::AnimationCancel => *count = (*count - 1).max(0),
                AnimationEventKind::TransitionCancel => *count -= 1,
                _ => {}
            }
            assert!(*count >= 0, "round {round}: {event:?} came out of nothing");
        }
        let left: Vec<_> = under_way.iter().filter(|(_, count)| **count != 0).collect();
        assert!(left.is_empty(), "round {round}: {left:?} never ended");

        let mut fresh = fixture_of(BODY, CSS);
        for (id, classes) in IDS.iter().zip(&classes) {
            fresh.set_at(fresh.id(id), "class", &names(classes));
        }
        fresh.at(0.0).at(10.0);
        assert_eq!(look(&f), look(&fresh), "round {round}");
    }
}
