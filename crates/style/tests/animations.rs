//! CSS animations and transitions at given moments (ADR-0061): what they make of
//! a style, and what they say has happened.

use oxidepage_dom::node::attr_name;
use oxidepage_dom::select::{NodeRef, enter_active_tree};
use oxidepage_dom::{DomTree, LocalName, NodeId, ParseOptions, parse_document};
use oxidepage_style::{AnimationEvent, StyleEngine, Viewport};
use style::dom::TElement;
use style::properties::{LonghandId, PropertyDeclarationId};

struct Fixture {
    tree: DomTree,
    engine: StyleEngine,
    target: NodeId,
}

/// A document with `css` and an element `#t`, seen for the first time at 0.
fn fixture(css: &str) -> Fixture {
    let tree = parse_document("<div id=t></div>", ParseOptions::default()).tree;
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

    fn get(&self, longhand: LonghandId) -> String {
        let scope = enter_active_tree(&self.tree);
        let node = NodeRef::new(&scope, self.target);
        let data = node.borrow_data().expect("the element has no style");
        data.styles
            .primary()
            .computed_value_to_string(PropertyDeclarationId::Longhand(longhand))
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
