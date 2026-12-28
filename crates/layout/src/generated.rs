//! Generated content: what a `::before`/`::after` pseudo-element contributes.
//!
//! Box construction and shaping are separate passes that must agree on which
//! pseudo-elements get a box of their own and which are a run of text in their
//! element's line — a box nothing places, or a place without a box, is lost
//! content. Both therefore ask [`generated_content`].

use oxidepage_base::NodeId;
use oxidepage_dom::DomTree;
use servo_arc::Arc as ServoArc;
use style::computed_values::position::T as Position;
use style::properties::ComputedValues;
use style::selector_parser::PseudoElement;
use style::values::computed::{Content, ContentItem, Float};
use style::values::specified::box_::{DisplayInside, DisplayOutside};

use crate::text;
use crate::tree::PseudoBox;

/// The computed style of `node`, or of one of its pseudo-elements. A list
/// marker has none of its own: it takes the item's (see [`crate::marker`]).
#[must_use]
pub fn computed_style(
    dom: &DomTree,
    node: NodeId,
    pseudo: Option<PseudoBox>,
) -> Option<ServoArc<ComputedValues>> {
    match pseudo {
        None | Some(PseudoBox::Marker) => dom.primary_style(node),
        Some(PseudoBox::Before) => dom.pseudo_style(node, &PseudoElement::Before),
        Some(PseudoBox::After) => dom.pseudo_style(node, &PseudoElement::After),
        Some(PseudoBox::Backdrop) => dom.pseudo_style(node, &PseudoElement::Backdrop),
    }
}

/// The string content and computed style of a `::before`/`::after`
/// pseudo-element.
pub(crate) struct GeneratedContent {
    pub style: ServoArc<ComputedValues>,
    /// `text-transform` applied. Empty for `content: ""`, which still generates
    /// a box, and for the content items that are not implemented (counters,
    /// quotes, images).
    pub text: String,
}

/// The content `which` generates on `node`, or `None` when the cascade produced
/// no such pseudo-element or it generates no box at all.
pub(crate) fn generated_content(
    dom: &DomTree,
    node: NodeId,
    which: PseudoBox,
) -> Option<GeneratedContent> {
    // A marker's content comes from `list-style-type`, not from the `content`
    // cascade, and a backdrop has none.
    if matches!(which, PseudoBox::Marker | PseudoBox::Backdrop) {
        return None;
    }
    let style = computed_style(dom, node, Some(which))?;
    if style.get_display().inside() == DisplayInside::None {
        return None;
    }
    let Content::Items(item_data) = &style.get_counters().content else {
        return None;
    };
    let mut content = String::new();
    for item in &item_data.items[..item_data.alt_start] {
        if let ContentItem::String(s) = item {
            content.push_str(s);
        }
    }
    let text = text::transform_case(&content, *style.get_text_transform()).into_owned();
    Some(GeneratedContent { style, text })
}

impl GeneratedContent {
    /// Whether the pseudo-element is a plain run of text in the line, as
    /// opposed to a box the line only makes room for (`inline-block`) or that is
    /// taken out of it (`float`, `position: absolute`).
    pub(crate) fn is_text_run(&self) -> bool {
        let display = self.style.get_display();
        matches!(
            (display.outside(), display.inside()),
            (DisplayOutside::Inline, DisplayInside::Flow)
                | (DisplayOutside::None, DisplayInside::Contents)
        )
    }

    /// Whether the pseudo-element is a block-level box in the normal flow, which
    /// breaks the line it would otherwise be on.
    pub(crate) fn is_in_flow_block(&self) -> bool {
        !matches!(
            self.style.get_display().outside(),
            DisplayOutside::Inline | DisplayOutside::InternalRuby | DisplayOutside::None
        ) && !matches!(
            *self.style.get_box().get_position(),
            Position::Absolute | Position::Fixed
        ) && *self.style.get_float() == Float::None
    }
}
