//! Box tree construction: classify DOM children into block/inline formatting
//! contexts, insert anonymous blocks, and shape inline content with parley
//! (adapted from blitz-dom `layout/construct.rs`, restructured onto the
//! separate box tree of ADR-0006).
//!
//! Construction happens in two phases so parley contexts are never borrowed
//! re-entrantly (an inline-block inside an IFC starts its *own* IFC):
//!
//! 1. [`Builder`] walks the resolved DOM and builds the structural box tree,
//!    capturing taffy styles and recording every inline-formatting-context
//!    root together with its participating DOM nodes.
//! 2. [`build_ifc`] shapes each recorded IFC with parley, pushing
//!    `InlineBox` placeholders whose ids are the [`BoxId`]s of the atomic
//!    inline child boxes built in phase 1.
//!
//! The caller must hold an `enter_active_tree` scope for the whole build
//! (anonymous-box styling may create `NodeRef`s; ADR-0005). The compute
//! modules never touch the DOM — everything they need is captured here.

use std::collections::HashMap;

use html5ever::local_name;
use oxidepage_base::NodeId;
use oxidepage_dom::node::{
    DEFAULT_CANVAS_SIZE, attr_name, is_text_kind, parse_non_negative_integer,
};
use oxidepage_dom::{DomTree, NodeData, NodeKind, input_type};
use oxidepage_style::{StyleEngine, Viewport};
use parley::{
    InlineBox, InlineBoxKind, StyleProperty, TreeBuilder, VerticalAlign, WhiteSpaceCollapse,
};
use servo_arc::Arc as ServoArc;
use style::computed_values::pointer_events::T as PointerEvents;
use style::computed_values::position::T as Position;
use style::properties::ComputedValues;
use style::values::computed::font::LineHeight;
use style::values::computed::{
    Clear, Display, Float, MaxSize as StyloMaxSize, Size as StyloSize, TextIndent, TextTransform,
};
use style::values::specified::box_::{DisplayInside, DisplayOutside};

use crate::fonts::FontSystem;
use crate::generated::{GeneratedContent, computed_style, generated_content};
use crate::marker::MarkerPosition;
use crate::positioning::PositionedInlines;
use crate::text;
use crate::tree::{
    BoxId, BoxKind, IfcData, InlineOwner, IntrinsicSizeKeyword, IntrinsicSizeTarget, LayoutBox,
    LayoutTree, PseudoBox, ReplacedContent, ReplacedContext, TextBrush,
};

/// Builds the whole box tree for `dom` (styles must already be resolved).
#[must_use]
pub fn build_layout_tree(
    dom: &DomTree,
    style_engine: &StyleEngine,
    fonts: &mut FontSystem,
    viewport: Viewport,
    images: &crate::images::ImageStore,
) -> LayoutTree {
    let mut builder = Builder {
        dom,
        style: style_engine,
        tree: LayoutTree::new(viewport),
        ifc_sources: Vec::new(),
        contains_block_memo: HashMap::new(),
        list_ordinals: HashMap::new(),
        images,
        depth: 0,
    };

    // The style engine names the rendered document this box tree belongs to,
    // so the two cannot disagree about which frame is being laid out
    // (ADR-0035 D1).
    if let Some(root) = dom.document_element_of(style_engine.document()) {
        let root_box = builder.build_box(root);
        builder.tree.set_root(root_box);
        if root_box.is_some() {
            for element in dom.top_layer(style_engine.document()) {
                builder.build_in_top_layer(element, root);
            }
        }
    }

    let sources = std::mem::take(&mut builder.ifc_sources);
    let mut tree = builder.tree;
    for (box_id, source) in sources {
        crate::budget::checkpoint();
        build_ifc(dom, &mut tree, fonts, box_id, &source);
    }
    tree
}

/// One recorded inline formatting context, shaped in phase 2.
enum IfcSource {
    /// The IFC spans all children of `root`, its generated content included.
    Element {
        root: NodeId,
        root_style: ServoArc<ComputedValues>,
        /// A `list-style-position: inside` marker: the first inline content of
        /// the item, shaped in the item's own style (see [`crate::marker`]).
        marker: Option<String>,
    },
    /// An anonymous block wrapping the inline-level `items` (children of a
    /// mixed container); `root_style` is the ServoAnonymousBox style.
    Anonymous {
        root_style: ServoArc<ComputedValues>,
        items: Vec<NodeId>,
    },
    /// A box with a string of its own: a standalone pseudo-element's `content`,
    /// or the label of an `<input>` that is a button.
    OwnText {
        root_style: ServoArc<ComputedValues>,
        text: String,
        is_label: bool,
    },
}

struct Builder<'a> {
    dom: &'a DomTree,
    style: &'a StyleEngine,
    tree: LayoutTree,
    ifc_sources: Vec<(BoxId, IfcSource)>,
    /// Memo for [`Self::is_or_contains_block`] (an inline with an in-flow
    /// block descendant is treated as a block child; ADR-0006 §4).
    contains_block_memo: HashMap<NodeId, bool>,
    /// Marker ordinal per list item, filled a whole list at a time (see
    /// [`Self::list_item_ordinal`]).
    list_ordinals: HashMap<NodeId, i32>,
    /// Decoded images for intrinsic sizing of `<img>` replaced boxes (WP-J).
    images: &'a crate::images::ImageStore,
    /// Current `build_box` recursion depth, capped at [`MAX_CONSTRUCT_DEPTH`].
    depth: usize,
}

/// Hard cap on box-construction recursion depth. Matches paint's
/// `MAX_PAINT_DEPTH`: a box tree deeper than this would not paint anyway, so
/// there is nothing to gain by building it and risking a stack overflow.
const MAX_CONSTRUCT_DEPTH: usize = 256;

impl Builder<'_> {
    fn primary_style(&self, node: NodeId) -> Option<ServoArc<ComputedValues>> {
        self.dom.primary_style(node)
    }

    fn display_of(&self, node: NodeId) -> Display {
        self.primary_style(node)
            .map(|s| *s.get_display())
            .unwrap_or(Display::inline())
    }

    fn attr(&self, node: NodeId, name: html5ever::LocalName) -> Option<&str> {
        self.dom
            .node(node)
            .as_element()
            .and_then(|el| el.attr(&attr_name(name)))
            .map(|v| &**v)
    }

    fn is_hidden_input(&self, node: NodeId) -> bool {
        self.dom.node(node).as_element().is_some_and(|el| {
            el.is_html_element()
                && el.name.local == local_name!("input")
                && input_type(el) == "hidden"
        })
    }

    /// Whether `node` is an in-flow block or an inline that (transitively)
    /// contains one (mirrors blitz-dom `Node::is_or_contains_block`).
    fn is_or_contains_block(&mut self, node: NodeId) -> bool {
        if let Some(&memo) = self.contains_block_memo.get(&node) {
            return memo;
        }
        let result = (|| {
            if self.dom.node(node).data().kind() != NodeKind::Element {
                return false;
            }
            let (display, position, float) = flow_triple(self.primary_style(node).as_ref());
            let in_flow = matches!(
                position,
                Position::Static | Position::Relative | Position::Sticky
            ) && float == Float::None;
            if !in_flow {
                return false;
            }
            match display.outside() {
                DisplayOutside::None => false,
                DisplayOutside::Block
                | DisplayOutside::TableCaption
                | DisplayOutside::InternalTable => true,
                // Ruby is behind a pref that stays off.
                DisplayOutside::Inline | DisplayOutside::InternalRuby => {
                    display.inside() == DisplayInside::Flow && {
                        let children = self.dom.rendered_children(node);
                        children.iter().any(|&c| self.is_or_contains_block(c))
                            || self.generates_block(node)
                    }
                }
            }
        })();
        self.contains_block_memo.insert(node, result);
        result
    }

    /// Whether the inline element `node` has an in-flow block-level
    /// `::before`/`::after`.
    fn generates_block(&self, node: NodeId) -> bool {
        has_inline_content(self.dom, node)
            && [PseudoBox::Before, PseudoBox::After]
                .into_iter()
                .filter_map(|which| generated_content(self.dom, node, which))
                .any(|content| content.is_in_flow_block())
    }

    /// Collects `node`'s layout-participating children, flattening
    /// `display: contents` elements (their children join `node`'s formatting
    /// context directly). Comments/doctypes/PIs generate no boxes.
    fn expanded_children(&self, node: NodeId, out: &mut Vec<NodeId>) {
        // Children come from the flat tree (shadow host -> shadow root's
        // children; <slot> -> assigned nodes or fallback), so shadow trees
        // lay out in place of the host's light children.
        for child in self.dom.rendered_children(node) {
            match self.dom.node(child).data().kind() {
                NodeKind::Element => {
                    if self.display_of(child).inside() == DisplayInside::Contents {
                        self.expanded_children(child, out);
                    } else {
                        out.push(child);
                    }
                }
                kind if is_text_kind(kind) => out.push(child),
                _ => {}
            }
        }
    }

    /// Builds the principal box for element `node` (and its subtree).
    /// Returns `None` for `display: none` and unstyled elements.
    fn build_box(&mut self, node: NodeId) -> Option<BoxId> {
        // One per box, before taffy ever runs: construction is what a deeply
        // nested DOM makes expensive, and the compute pass it feeds never
        // starts if the budget is already gone (ADR-0037 D2).
        crate::budget::checkpoint();
        debug_assert_eq!(self.dom.node(node).data().kind(), NodeKind::Element);
        let style = self.primary_style(node)?;
        let display = *style.get_display();
        if display.inside() == DisplayInside::None {
            return None;
        }
        if self.is_hidden_input(node) {
            return None;
        }

        // Replaced elements and leaf-sized form controls first (they never
        // lay out their DOM children; blitz-dom `collect_layout_children`).
        if let Some(replaced) = self.replaced_content_for(node) {
            let taffy_style = taffy_style_for(&style);
            let mut layout_box = LayoutBox::new(BoxKind::Replaced, Some(node), taffy_style);
            capture_text_fields(&mut layout_box, &style);
            layout_box.replaced = Some(replaced);
            layout_box.style = layout_box.adjust_style(layout_box.style.clone());
            return Some(self.tree.push_box(layout_box));
        }

        let mut layout_box = LayoutBox::new(BoxKind::Block, Some(node), taffy_style_for(&style));
        capture_text_fields(&mut layout_box, &style);
        let box_id = self.tree.push_box(layout_box);

        // A button that is an `<input>` has no children, but a label.
        if let Some(label) = self.dom.button_label(node) {
            self.tree.box_mut(box_id).kind = BoxKind::InlineRoot;
            self.ifc_sources.push((
                box_id,
                IfcSource::OwnText {
                    root_style: style,
                    text: label,
                    is_label: true,
                },
            ));
            return Some(box_id);
        }

        // Box construction recurses once per DOM nesting level
        // (build_box → collect_*_children → build_box). A pathologically deep
        // DOM (e.g. 100k nested elements) would overflow the stack, so past the
        // cap we keep the box but stop descending — mirroring paint's
        // `MAX_PAINT_DEPTH` guard and keeping every downstream pass (taffy,
        // rounding, paint) within a bounded tree depth.
        if self.depth >= MAX_CONSTRUCT_DEPTH {
            return Some(box_id);
        }
        self.depth += 1;

        // `display: list-item` generates a marker. An *outside* marker is a box
        // of its own (built here, so it is the item's first child in every
        // container type); an *inside* marker is inline content, and is handed
        // to the child collector to place ahead of `::before`.
        let marker = self.list_marker(node, &style, display);
        let inside_marker = match marker {
            Some((MarkerPosition::Outside, text)) => {
                let marker_box = self.build_marker_box(node, &style, text, MarkerPosition::Outside);
                self.attach_child(box_id, marker_box);
                None
            }
            Some((MarkerPosition::Inside, text)) => Some(text),
            None => None,
        };

        match display.inside() {
            DisplayInside::Flex | DisplayInside::Grid => {
                self.collect_flex_grid_children(box_id, node, &style, inside_marker);
            }
            // Tables lay out as CSS grid (WP-M, blitz-dom `table.rs`).
            DisplayInside::Table => {
                self.collect_table_children(box_id, node, &style);
            }
            // Flow / FlowRoot / TableCell, `display: contents` reaching here as
            // the document root, and any table-internal or ruby inside-value
            // used as a principal box all lay out as a flow container in v1.
            // (`None` returned early above.)
            _ => {
                // A block container with a non-`auto` `column-count`/`column-width`
                // is a multi-column container: its content goes into one anonymous
                // flow box that the compute pass slices into columns (ADR-0016).
                // Table cells and the like are deliberately excluded.
                if matches!(
                    display.inside(),
                    DisplayInside::Flow | DisplayInside::FlowRoot
                ) && crate::multicol::is_multicol(&style)
                {
                    self.collect_multicol_children(box_id, node, &style, inside_marker);
                } else {
                    self.collect_flow_children(box_id, node, &style, inside_marker);
                }
            }
        }

        self.depth -= 1;
        Some(box_id)
    }

    /// Builds the box of an element in the top layer, and that of its backdrop
    /// below it, as the last children of the root box: siblings of the root in the
    /// standard's terms, which this tree has no place for.
    fn build_in_top_layer(&mut self, element: NodeId, root: NodeId) {
        if !self.is_rendered_below(element, root) {
            return;
        }
        let backdrop = self
            .primary_style(element)
            .filter(|style| style.get_display().inside() != DisplayInside::None)
            .and_then(|_| computed_style(self.dom, element, Some(PseudoBox::Backdrop)))
            .filter(|style| style.get_display().inside() != DisplayInside::None);
        if let Some(style) = backdrop {
            let content = GeneratedContent {
                style,
                text: String::new(),
            };
            let backdrop = self.build_pseudo_box(element, PseudoBox::Backdrop, content);
            self.tree.push_to_top_layer(backdrop);
        }
        if let Some(layout_box) = self.build_box(element) {
            self.tree.push_to_top_layer(layout_box);
        }
    }

    /// Whether `element` is below `root` in the flat tree and every element between
    /// them has its contents rendered, which a column of a table does not. One that
    /// is `display: none` leaves nothing in it with a style.
    fn is_rendered_below(&self, element: NodeId, root: NodeId) -> bool {
        let mut above = std::iter::successors(self.dom.flat_tree_parent(element), |&id| {
            self.dom.flat_tree_parent(id)
        });
        let hides_contents = |id| {
            self.replaced_content_for(id).is_some()
                || self.primary_style(id).is_some_and(|style| {
                    matches!(
                        style.get_display().inside(),
                        DisplayInside::TableColumn | DisplayInside::TableColumnGroup
                    )
                })
        };
        !self.dom.is_hidden_by_details(element)
            && above.find(|&id| id == root || hides_contents(id)) == Some(root)
    }

    /// The captured replaced-content data for `node`, if it is a replaced
    /// element or a leaf-sized form control.
    fn replaced_content_for(&self, node: NodeId) -> Option<ReplacedContent> {
        let el = self.dom.node(node).as_element()?;
        if !el.is_html_element() && &*el.name.local != "svg" {
            return None;
        }
        let parse_f32 = |name: html5ever::LocalName| -> Option<f32> {
            self.attr(node, name).and_then(|v| v.parse::<f32>().ok())
        };
        let image_or_name = if el.is_image_button() {
            "img"
        } else {
            &*el.name.local
        };
        match image_or_name {
            // The attributes give the size of the bitmap, which is what the
            // element has of its own; they are no hints for its box.
            "canvas" => {
                let size = |name: html5ever::LocalName, default: u32| {
                    self.attr(node, name)
                        .and_then(parse_non_negative_integer)
                        .unwrap_or(default) as f32
                };
                let (width, height) = DEFAULT_CANVAS_SIZE;
                Some(ReplacedContent::Image(ReplacedContext {
                    inherent_size: taffy::Size {
                        width: size(local_name!("width"), width),
                        height: size(local_name!("height"), height),
                    },
                    attr_size: taffy::Size::NONE,
                    data: None,
                }))
            }
            "img" | "svg" => {
                // A decoded image (WP-J) supplies the intrinsic size; until it
                // loads the box is 0×0 unless attribute sizes apply.
                let decoded = self.image_data(node);
                let inherent_size = match &decoded {
                    Some(image) => taffy::Size {
                        width: image.width as f32,
                        height: image.height as f32,
                    },
                    None => taffy::Size::ZERO,
                };
                Some(ReplacedContent::Image(ReplacedContext {
                    inherent_size,
                    attr_size: taffy::Size {
                        width: parse_f32(local_name!("width")),
                        height: parse_f32(local_name!("height")),
                    },
                    data: decoded,
                }))
            }
            "iframe" => Some(ReplacedContent::Document(ReplacedContext {
                // CSS 2.2 §10.3.2 / HTML rendering: an `<iframe>` with no
                // specified size is 300×150. Never derived from the frame's
                // content, so the child cannot resize its embedder.
                inherent_size: taffy::Size {
                    width: 300.0,
                    height: 150.0,
                },
                attr_size: taffy::Size {
                    width: parse_f32(local_name!("width")),
                    height: parse_f32(local_name!("height")),
                },
                data: None,
            })),
            "textarea" => Some(ReplacedContent::TextInput {
                // Per HTML, rows/cols must be positive; invalid values fall
                // back to the defaults (rows 2), never zero/negative sizes.
                rows: parse_f32(local_name!("rows"))
                    .filter(|v| *v >= 1.0)
                    .unwrap_or(2.0),
                cols: parse_f32(local_name!("cols")).filter(|v| *v >= 1.0),
                multiline: true,
            }),
            "input" => match input_type(el) {
                // There are no pickers: a date is typed in like any text.
                "text" | "password" | "email" | "number" | "search" | "tel" | "url" | "date"
                | "month" | "week" | "time" | "datetime-local" => {
                    Some(ReplacedContent::TextInput {
                        rows: 1.0,
                        cols: None,
                        multiline: false,
                    })
                }
                "checkbox" | "radio" => Some(ReplacedContent::Checkbox),
                _ => None,
            },
            _ => None,
        }
    }

    /// The decoded image for `node`'s `src`, resolved against the document base
    /// URL and looked up in the store (WP-J). An inline `<svg>` has no `src`:
    /// it is keyed by its markup and its computed `color` (which the page embeds
    /// in the source it stores, so `currentColor` resolves), and the page fills
    /// that entry in (WP-K). Both sides must compute the key identically.
    fn image_data(&self, node: NodeId) -> Option<std::sync::Arc<crate::images::DecodedImage>> {
        let src = self
            .attr(node, local_name!("src"))
            .filter(|s| !s.is_empty());
        match src {
            Some(src) => {
                let url = self.dom.url_extra_data().0.join(src).ok()?;
                self.images.get(url.as_str())
            }
            None => {
                let el = self.dom.node(node).as_element()?;
                if &*el.name.local != "svg" {
                    return None;
                }
                let style = self.primary_style(node)?;
                let markup = crate::images::inline_svg_markup(self.dom, node);
                let color = crate::images::current_color(&style);
                let vars = crate::images::svg_var_substitutions(&markup, &style);
                let key = crate::images::inline_svg_key(&markup, color, &vars);
                self.images.get_inline_svg(node, &key)
            }
        }
    }

    /// Child collection for flow containers: classify children as all-inline
    /// / all-block / mixed and construct accordingly (blitz-dom
    /// `collect_layout_children`, `DisplayInside::Flow` arm).
    fn collect_flow_children(
        &mut self,
        container_box: BoxId,
        container_node: NodeId,
        container_style: &ServoArc<ComputedValues>,
        inside_marker: Option<String>,
    ) {
        let before = generated_content(self.dom, container_node, PseudoBox::Before);
        let after = generated_content(self.dom, container_node, PseudoBox::After);

        let mut children = Vec::new();
        self.expanded_children(container_node, &mut children);
        if children.is_empty() && before.is_none() && after.is_none() {
            // An empty list item still shows its marker: promote the item to an
            // IFC root whose only content is the inside marker's text.
            if let Some(marker) = inside_marker {
                self.make_inline_root(
                    container_box,
                    container_node,
                    container_style.clone(),
                    Some(marker),
                );
            }
            return;
        }

        let contains_float = children.iter().any(|&child| {
            self.primary_style(child)
                .is_some_and(|style| *style.get_float() != Float::None)
        });
        let contains_clear = before
            .as_ref()
            .is_some_and(|pseudo| *pseudo.style.get_clear() != Clear::None)
            || after
                .as_ref()
                .is_some_and(|pseudo| *pseudo.style.get_clear() != Clear::None)
            || children.iter().any(|&child| {
                self.primary_style(child)
                    .is_some_and(|style| *style.get_clear() != Clear::None)
            });
        if contains_float && contains_clear {
            let container = self.tree.box_mut(container_box);
            container.force_bfc = true;
            container.style = container.adjust_style(container.style.clone());
        }

        let mut all_block = true;
        let mut all_inline = true;
        let mut all_out_of_flow = true;
        // An inside marker is in-flow inline content of the item.
        if inside_marker.is_some() {
            all_out_of_flow = false;
            all_block = false;
        }
        // Pseudo-element boxes participate like children with their own
        // display (they are always in flow in v1).
        for pseudo in [&before, &after].into_iter().flatten() {
            all_out_of_flow = false;
            match pseudo.style.get_display().outside() {
                DisplayOutside::Inline => all_block = false,
                DisplayOutside::None => {}
                _ => all_inline = false,
            }
        }
        for &child in &children {
            let (display, position, float) = flow_triple(self.primary_style(child).as_ref());

            // Ignore nodes that are entirely whitespace.
            if self.dom.is_whitespace_text(child) {
                continue;
            }

            let is_in_flow = matches!(
                position,
                Position::Static | Position::Relative | Position::Sticky
            ) && float == Float::None;
            if !is_in_flow {
                continue;
            }

            all_out_of_flow = false;
            match display.outside() {
                DisplayOutside::None => {}
                DisplayOutside::Block
                | DisplayOutside::TableCaption
                | DisplayOutside::InternalTable => all_inline = false,
                // Ruby is behind a pref that stays off.
                DisplayOutside::Inline | DisplayOutside::InternalRuby => {
                    all_block = false;
                    // Block-in-inline is treated as a block child (no inline
                    // splitting; ADR-0006 §4).
                    if self.is_or_contains_block(child) {
                        all_inline = false;
                    }
                }
            }
        }

        if all_out_of_flow {
            self.push_element_boxes(container_box, &children, /* skip_whitespace */ true);
            return;
        }

        if all_inline {
            self.make_inline_root(
                container_box,
                container_node,
                container_style.clone(),
                inside_marker,
            );
            return;
        }

        // Block-level or mixed content: the marker and pseudo-element content
        // each get their own box at the edges (v1: a pseudo adjacent to an
        // inline run is not merged into that run's anonymous block).
        if let Some(marker) = inside_marker {
            let marker_box = self.build_marker_box(
                container_node,
                container_style,
                marker,
                MarkerPosition::Inside,
            );
            self.attach_child(container_box, marker_box);
        }
        if let Some(before) = before {
            let pseudo_box = self.build_pseudo_box(container_node, PseudoBox::Before, before);
            self.attach_child(container_box, pseudo_box);
        }

        if all_block {
            self.push_element_boxes(container_box, &children, /* skip_whitespace */ true);
        } else {
            // Mixed content: wrap runs of inline-level children in anonymous
            // blocks.
            self.collect_complex_children(
                container_box,
                children,
                container_style,
                /* hide_whitespace */ false,
                |builder, child, child_kind, display_outside| {
                    is_text_kind(child_kind)
                        || (display_outside == DisplayOutside::Inline
                            && !builder.is_or_contains_block(child))
                },
            );
        }

        if let Some(after) = after {
            let pseudo_box = self.build_pseudo_box(container_node, PseudoBox::After, after);
            self.attach_child(container_box, pseudo_box);
        }
    }

    /// Child collection for a multi-column container (ADR-0016): the element's
    /// content is built under one anonymous *flow* box — exactly as it would
    /// have been built under the element itself, including `::before`/`::after`,
    /// anonymous wrapping of inline runs, and promotion to an IFC root when the
    /// content is all-inline. The compute pass lays that flow out once at the
    /// used column width and slices it; paint shows each slice through a clip +
    /// translate.
    ///
    /// The flow box carries none of the element's box properties (padding,
    /// border, width, the `column-*` themselves) — only its inherited text
    /// properties, so an IFC it may become shapes with the right font. `column-*`
    /// do not inherit, so the anonymous style cannot recurse into a second
    /// multicol.
    fn collect_multicol_children(
        &mut self,
        container_box: BoxId,
        container_node: NodeId,
        container_style: &ServoArc<ComputedValues>,
        inside_marker: Option<String>,
    ) {
        let anon_style = self.style.anonymous_box_style(container_style);
        let mut flow = LayoutBox::new(BoxKind::AnonymousBlock, None, taffy_style_for(&anon_style));
        flow.style.display = taffy::Display::Block;
        capture_text_fields(&mut flow, &anon_style);
        // `dom_node: None`, so `push_box` leaves `node_to_box` alone: the element
        // still maps to its multicol *root* box.
        let flow_id = self.tree.push_box(flow);
        self.attach_child(container_box, flow_id);

        self.collect_flow_children(flow_id, container_node, container_style, inside_marker);

        crate::multicol::make_multicol_root(
            &mut self.tree,
            container_box,
            flow_id,
            container_style,
        );
    }

    /// Child collection for flex/grid containers: element children become
    /// items directly; text runs get anonymous wrappers.
    fn collect_flex_grid_children(
        &mut self,
        container_box: BoxId,
        container_node: NodeId,
        container_style: &ServoArc<ComputedValues>,
        inside_marker: Option<String>,
    ) {
        let mut children = Vec::new();
        self.expanded_children(container_node, &mut children);

        // An inside marker becomes the first flex/grid item.
        if let Some(marker) = inside_marker {
            let marker_box = self.build_marker_box(
                container_node,
                container_style,
                marker,
                MarkerPosition::Inside,
            );
            self.attach_child(container_box, marker_box);
        }

        // Pseudo-element content becomes a flex/grid item at the edges.
        if let Some(before) = generated_content(self.dom, container_node, PseudoBox::Before) {
            let pseudo_box = self.build_pseudo_box(container_node, PseudoBox::Before, before);
            self.attach_child(container_box, pseudo_box);
        }

        let has_text_node = children.iter().any(|&c| self.dom.node(c).is_text());
        if has_text_node {
            self.collect_complex_children(
                container_box,
                children,
                container_style,
                /* hide_whitespace */ true,
                |_, _, child_kind, _| is_text_kind(child_kind),
            );
        } else {
            self.push_element_boxes(container_box, &children, /* skip_whitespace */ true);
        }

        if let Some(after) = generated_content(self.dom, container_node, PseudoBox::After) {
            let pseudo_box = self.build_pseudo_box(container_node, PseudoBox::After, after);
            self.attach_child(container_box, pseudo_box);
        }

        // CSS `order` (default 0): affects flex/grid layout and paint order
        // only — never DOM/accessibility/tab order, since only this
        // layout-tree-internal `children` list is reordered (DOM/`NodeId`
        // lookups elsewhere stay keyed by identity, not position). Taffy has
        // no `order` field itself; it expects the caller to pre-sort
        // children, which is what this does. `sort_by_key` is stable,
        // matching the spec's "same `order` → source order" tiebreak with no
        // extra field needed.
        let mut ordered: Vec<(i32, BoxId)> = self
            .tree
            .box_(container_box)
            .children
            .iter()
            .map(|&child| (self.tree.box_(child).order, child))
            .collect();
        ordered.sort_by_key(|&(order, _)| order);
        self.tree.box_mut(container_box).children =
            ordered.into_iter().map(|(_, child)| child).collect();
    }

    /// Builds boxes for `children` and attaches them to `container_box`.
    fn push_element_boxes(&mut self, container_box: BoxId, children: &[NodeId], skip_ws: bool) {
        for &child in children {
            match self.dom.node(child).data().kind() {
                NodeKind::Element => {
                    if let Some(child_box) = self.build_box(child) {
                        self.attach_child(container_box, child_box);
                    }
                }
                kind if is_text_kind(kind) => {
                    debug_assert!(
                        !skip_ws || self.dom.is_whitespace_text(child),
                        "non-whitespace text must go through anonymous wrapping"
                    );
                }
                _ => {}
            }
        }
    }

    fn attach_child(&mut self, parent: BoxId, child: BoxId) {
        self.tree.box_mut(child).parent = Some(parent);
        self.tree.box_mut(parent).children.push(child);
    }

    /// Marks `container_box` as an IFC root: finds the atomic inline boxes
    /// embedded in the inline subtree (phase 1) and records the IFC for
    /// shaping (phase 2).
    fn make_inline_root(
        &mut self,
        container_box: BoxId,
        container_node: NodeId,
        root_style: ServoArc<ComputedValues>,
        marker: Option<String>,
    ) {
        self.tree.box_mut(container_box).kind = BoxKind::InlineRoot;
        self.find_embedded_inline_boxes(container_box, container_node, None);
        self.ifc_sources.push((
            container_box,
            IfcSource::Element {
                root: container_node,
                root_style,
                marker,
            },
        ));
    }

    /// The marker a `display: list-item` element generates: where it goes and
    /// what it says (see [`crate::marker`]). `None` when the element is not a
    /// list item, when `list-style-type: none`, or for the container kinds whose
    /// child lists are index-sensitive (tables) — an extra box there would
    /// desync the grid translation.
    fn list_marker(
        &mut self,
        node: NodeId,
        style: &ServoArc<ComputedValues>,
        display: Display,
    ) -> Option<(MarkerPosition, String)> {
        if !display.is_list_item()
            || !matches!(
                display.inside(),
                DisplayInside::Flow
                    | DisplayInside::FlowRoot
                    | DisplayInside::Flex
                    | DisplayInside::Grid
            )
        {
            return None;
        }
        let position = MarkerPosition::of(style);
        let ordinal = self.list_item_ordinal(node);
        let text = crate::marker::marker_text(
            style,
            ordinal,
            // An inside marker is separated from the item's text by the counter
            // style's suffix space; an outside one by its placement gap.
            /* trailing_space */
            position == MarkerPosition::Inside,
        )?;
        Some((position, text))
    }

    /// A list item's ordinal: its 1-based position among the list items of its
    /// flat-tree parent, honouring `<ol start>`, `<ol reversed>` and `<li value>`
    /// (HTML "ordinal value"). Numbering is derived from the list *structure* —
    /// CSS counters (`counter-reset`/`counter-increment`) are not implemented —
    /// so a nested list restarts simply by having a different parent.
    ///
    /// The whole sibling list is numbered on the first query and memoized, so a
    /// list of *n* items costs one pass, not *n*.
    fn list_item_ordinal(&mut self, node: NodeId) -> i32 {
        if let Some(&ordinal) = self.list_ordinals.get(&node) {
            return ordinal;
        }
        let Some(parent) = self.dom.flat_tree_parent(node) else {
            return 1;
        };

        let items: Vec<NodeId> = self
            .dom
            .flat_tree_children(parent)
            .into_iter()
            .filter(|&child| {
                self.primary_style(child)
                    .is_some_and(|style| style.get_display().is_list_item())
            })
            .collect();

        let reversed =
            self.tag_is(parent, "ol") && self.attr(parent, local_name!("reversed")).is_some();
        let start = self
            .tag_is(parent, "ol")
            .then(|| self.attr(parent, local_name!("start")))
            .flatten()
            .and_then(|value| value.trim().parse::<i32>().ok());

        let step = if reversed { -1 } else { 1 };
        // `<ol reversed>` without `start` counts down from the number of items.
        let mut counter = start.unwrap_or(if reversed {
            i32::try_from(items.len()).unwrap_or(i32::MAX)
        } else {
            1
        });

        for &item in &items {
            if self.tag_is(item, "li")
                && let Some(value) = self
                    .attr(item, local_name!("value"))
                    .and_then(|v| v.trim().parse::<i32>().ok())
            {
                counter = value;
            }
            self.list_ordinals.insert(item, counter);
            counter = counter.saturating_add(step);
        }

        self.list_ordinals.get(&node).copied().unwrap_or(1)
    }

    /// Builds the marker box of a list item. `dom_node` is the *owning* element
    /// (as for `::before`/`::after`), so geometry APIs — which look up principal
    /// boxes only — never see it, while hit-testing still resolves a point on the
    /// marker to the list item.
    ///
    /// The box is styled as an anonymous box of the item: it inherits the item's
    /// font, colour and line-height (so the marker matches the text and shares
    /// its first baseline) but none of its box properties — an item's own
    /// `padding`/`border`/`width` must not be replayed on its marker.
    fn build_marker_box(
        &mut self,
        owner: NodeId,
        owner_style: &ServoArc<ComputedValues>,
        text: String,
        position: MarkerPosition,
    ) -> BoxId {
        let style = self.style.anonymous_box_style(owner_style);
        let mut layout_box =
            LayoutBox::new(BoxKind::InlineRoot, Some(owner), taffy_style_for(&style));
        layout_box.style.display = taffy::Display::Block;
        layout_box.style.item_is_table = false;
        capture_text_fields(&mut layout_box, &style);
        // `text-indent` inherits; indenting a shrink-to-fit marker box would
        // just push the bullet off its own line.
        layout_box.text_indent = TextIndent::zero();
        layout_box.pseudo = Some(PseudoBox::Marker);
        if position == MarkerPosition::Outside {
            // Out of the item's flow in every container kind. `inset` stays
            // `auto`; `marker::place_markers` does the placement.
            layout_box.style.position = taffy::Position::Absolute;
        }
        let box_id = self.tree.push_box(layout_box);
        self.ifc_sources.push((
            box_id,
            IfcSource::OwnText {
                root_style: style,
                text,
                is_label: false,
            },
        ));
        box_id
    }

    /// Builds a standalone box for a `::before`/`::after` pseudo-element.
    /// `dom_node` is the *owning* element with the pseudo tag set, so
    /// geometry APIs (which look up principal boxes only) never see it.
    fn build_pseudo_box(
        &mut self,
        owner: NodeId,
        which: PseudoBox,
        pseudo: GeneratedContent,
    ) -> BoxId {
        let box_id = self
            .tree
            .push_box(pseudo_box_for(owner, which, &pseudo.style));
        if !pseudo.text.is_empty() {
            self.tree.box_mut(box_id).kind = BoxKind::InlineRoot;
            self.ifc_sources.push((
                box_id,
                IfcSource::OwnText {
                    root_style: pseudo.style,
                    text: pseudo.text,
                    is_label: false,
                },
            ));
        }
        box_id
    }

    /// Wraps runs of inline-level children in anonymous blocks; other
    /// children get their own boxes (blitz-dom
    /// `collect_complex_layout_children`).
    fn collect_complex_children(
        &mut self,
        container_box: BoxId,
        children: Vec<NodeId>,
        container_style: &ServoArc<ComputedValues>,
        hide_whitespace: bool,
        needs_wrap: impl Fn(&mut Self, NodeId, NodeKind, DisplayOutside) -> bool,
    ) {
        let mut inline_run: Vec<NodeId> = Vec::new();

        for child in children {
            let child_kind = self.dom.node(child).data().kind();
            let is_whitespace = self.dom.is_whitespace_text(child);
            if hide_whitespace && is_whitespace {
                continue;
            }

            let display_outside = if child_kind == NodeKind::Element {
                self.display_of(child).outside()
            } else {
                DisplayOutside::Inline
            };
            // Taffy handles `Display::None` children itself in blitz; with a
            // separate box tree we simply generate no box for them, but they
            // must not break an open inline run.
            if child_kind == NodeKind::Element
                && self.display_of(child).inside() == DisplayInside::None
            {
                continue;
            }

            if needs_wrap(self, child, child_kind, display_outside) {
                inline_run.push(child);
            } else {
                self.flush_inline_run(container_box, &mut inline_run, container_style);
                if child_kind == NodeKind::Element
                    && let Some(child_box) = self.build_box(child)
                {
                    self.attach_child(container_box, child_box);
                }
            }
        }
        self.flush_inline_run(container_box, &mut inline_run, container_style);
    }

    /// Closes an open inline run: wraps it in an anonymous block box that is
    /// itself an IFC root (runs that are only whitespace are dropped).
    fn flush_inline_run(
        &mut self,
        container_box: BoxId,
        run: &mut Vec<NodeId>,
        container_style: &ServoArc<ComputedValues>,
    ) {
        let items = std::mem::take(run);
        if items.is_empty() || items.iter().all(|&n| self.dom.is_whitespace_text(n)) {
            return;
        }

        let anon_style = self.style.anonymous_box_style(container_style);
        let mut anon = LayoutBox::new(BoxKind::AnonymousBlock, None, taffy_style_for(&anon_style));
        capture_text_fields(&mut anon, &anon_style);
        let anon_id = self.tree.push_box(anon);
        self.attach_child(container_box, anon_id);

        for &item in &items {
            if self.dom.node(item).data().kind() == NodeKind::Element {
                self.find_embedded_inline_boxes_for_node(anon_id, item, None);
            }
        }
        self.ifc_sources.push((
            anon_id,
            IfcSource::Anonymous {
                root_style: anon_style,
                items,
            },
        ));
    }

    /// Walks the inline subtree under `root`, building boxes for atomic
    /// inlines (and out-of-flow elements) that participate in `ifc_box`'s
    /// inline layout as `InlineBox` placeholders (blitz-dom
    /// `find_inline_layout_embedded_boxes`). `positioned` is the innermost
    /// positioned inline element around them.
    fn find_embedded_inline_boxes(
        &mut self,
        ifc_box: BoxId,
        root: NodeId,
        positioned: Option<NodeId>,
    ) {
        self.embed_generated_box(ifc_box, root, PseudoBox::Before, positioned);
        for child in self.dom.rendered_children(root) {
            self.find_embedded_inline_boxes_for_node(ifc_box, child, positioned);
        }
        self.embed_generated_box(ifc_box, root, PseudoBox::After, positioned);
    }

    fn find_embedded_inline_boxes_for_node(
        &mut self,
        ifc_box: BoxId,
        node: NodeId,
        positioned: Option<NodeId>,
    ) {
        match self.dom.node(node).data().kind() {
            NodeKind::Element => {}
            _ => return,
        }
        if self.is_hidden_input(node) {
            return;
        }

        let (display, position, _) = flow_triple(self.primary_style(node).as_ref());
        match (display.outside(), display.inside()) {
            (DisplayOutside::None, DisplayInside::None) => {}
            (DisplayOutside::None, DisplayInside::Contents) => {
                for child in self.dom.rendered_children(node) {
                    self.find_embedded_inline_boxes_for_node(ifc_box, child, positioned);
                }
            }
            (DisplayOutside::Inline, DisplayInside::Flow) if has_inline_content(self.dom, node) => {
                let positioned = if position == Position::Static {
                    positioned
                } else {
                    Some(node)
                };
                self.find_embedded_inline_boxes(ifc_box, node, positioned);
            }
            // No box; contributes a preserved "\n" during shaping.
            (DisplayOutside::Inline, DisplayInside::Flow) if self.tag_is(node, "br") => {}
            // Atomic inline (replaced, inline-block/-flex/-grid) or out-of-flow
            // block.
            (_, _) => {
                if let Some(child_box) = self.build_box(node) {
                    self.embed_box(ifc_box, child_box, positioned);
                }
            }
        }
    }

    /// Builds the box of a pseudo-element that is not plain text in the line
    /// (see [`GeneratedContent::is_text_run`]; those are pushed during shaping).
    fn embed_generated_box(
        &mut self,
        ifc_box: BoxId,
        owner: NodeId,
        which: PseudoBox,
        positioned: Option<NodeId>,
    ) {
        if let Some(content) = generated_content(self.dom, owner, which)
            && !content.is_text_run()
        {
            let child_box = self.build_pseudo_box(owner, which, content);
            self.embed_box(ifc_box, child_box, positioned);
        }
    }

    fn embed_box(&mut self, ifc_box: BoxId, child_box: BoxId, positioned: Option<NodeId>) {
        self.tree.box_mut(child_box).positioned_inline = positioned;
        self.attach_child(ifc_box, child_box);
    }

    /// Builds the grid translation of a table (WP-M): collects cells into a
    /// [`TableContext`], attaching each cell's box as a child of the table
    /// root box.
    fn collect_table_children(
        &mut self,
        table_box: BoxId,
        table_node: NodeId,
        table_style: &ServoArc<ComputedValues>,
    ) {
        let mut state = crate::table::TableBuildState::new(table_style);
        let children = self.dom.rendered_children(table_node);
        // A run of stray children — anything that is not a table-internal box —
        // is wrapped in an anonymous cell (occupying its own anonymous row) per
        // CSS 2.1 §17.2.1, so `display: table` used as a plain container (e.g.
        // Bootstrap's `.tab-content { display: table }`, whose `.tab-pane` is a
        // block) lays its content out instead of dropping it to a 0-height box.
        let mut stray: Vec<NodeId> = Vec::new();
        for child in children {
            if self.is_table_internal(child) {
                self.flush_anonymous_cell(table_box, &mut stray, &mut state, table_style);
                self.collect_table_cells(table_box, child, &mut state);
            } else {
                stray.push(child);
            }
        }
        self.flush_anonymous_cell(table_box, &mut stray, &mut state, table_style);
        let ctx = state.finish(table_style);
        let table = self.tree.box_mut(table_box);
        table.kind = BoxKind::TableRoot;
        table.table = Some(std::rc::Rc::new(ctx));
    }

    /// True for an element whose display makes it a table-internal box that
    /// [`Self::collect_table_cells`] handles directly (row groups, rows, cells,
    /// and the transparent `display: contents`). Everything else — blocks,
    /// inline content, text — is stray content that needs an anonymous cell.
    fn is_table_internal(&mut self, node: NodeId) -> bool {
        self.primary_style(node).is_some_and(|style| {
            matches!(
                style.get_display().inside(),
                DisplayInside::TableRowGroup
                    | DisplayInside::TableHeaderGroup
                    | DisplayInside::TableFooterGroup
                    | DisplayInside::TableRow
                    | DisplayInside::TableCell
                    | DisplayInside::Contents
            )
        })
    }

    /// Wraps a run of stray table children in an anonymous cell that occupies
    /// its own anonymous row, building their content as ordinary flow (inline
    /// runs get their own anonymous IFC blocks). Whitespace-only runs between
    /// real rows generate nothing.
    fn flush_anonymous_cell(
        &mut self,
        table_box: BoxId,
        stray: &mut Vec<NodeId>,
        state: &mut crate::table::TableBuildState,
        table_style: &ServoArc<ComputedValues>,
    ) {
        let items = std::mem::take(stray);
        if items.is_empty() || items.iter().all(|&n| self.dom.is_whitespace_text(n)) {
            return;
        }
        let anon_style = self.style.anonymous_box_style(table_style);
        let mut cell = LayoutBox::new(BoxKind::Block, None, taffy_style_for(&anon_style));
        // The anonymous cell is a block container for its flow content, whatever
        // the anonymous style's own outer display resolves to.
        cell.style.display = taffy::Display::Block;
        capture_text_fields(&mut cell, &anon_style);
        let cell_box = self.tree.push_box(cell);
        self.attach_child(table_box, cell_box);
        self.collect_complex_children(
            cell_box,
            items,
            &anon_style,
            /* hide_whitespace */ true,
            |builder, child, child_kind, display_outside| {
                is_text_kind(child_kind)
                    || (display_outside == DisplayOutside::Inline
                        && !builder.is_or_contains_block(child))
            },
        );
        state.row += 1;
        state.col = 0;
        state.push_cell(cell_box, &anon_style, 1, 1);
    }

    fn collect_table_cells(
        &mut self,
        table_box: BoxId,
        node: NodeId,
        state: &mut crate::table::TableBuildState,
    ) {
        if self.dom.node(node).data().kind() != NodeKind::Element {
            return;
        }
        let Some(style) = self.primary_style(node) else {
            return;
        };
        let display = *style.get_display();
        if display.outside() == DisplayOutside::None {
            return;
        }

        match display.inside() {
            DisplayInside::TableRowGroup
            | DisplayInside::TableHeaderGroup
            | DisplayInside::TableFooterGroup
            | DisplayInside::Contents => {
                let children = self.dom.rendered_children(node);
                for child in children {
                    self.collect_table_cells(table_box, child, state);
                }
            }
            DisplayInside::TableRow => {
                state.row += 1;
                state.col = 0;
                let children = self.dom.rendered_children(node);
                for child in children {
                    self.collect_table_cells(table_box, child, state);
                }
            }
            DisplayInside::TableCell => {
                let colspan: u16 = self
                    .attr(node, local_name!("colspan"))
                    .and_then(|val| val.parse::<u16>().ok())
                    // Browsers clamp colspan to [1, 1000].
                    .map(|v| v.clamp(1, 1000))
                    .unwrap_or(1);
                let rowspan: u16 = self
                    .attr(node, local_name!("rowspan"))
                    .and_then(|val| val.parse::<u16>().ok())
                    .map(|v| v.clamp(1, 65534))
                    .unwrap_or(1);
                if let Some(cell_box) = self.build_box(node) {
                    self.attach_child(table_box, cell_box);
                    state.push_cell(cell_box, &style, colspan, rowspan);
                }
            }
            // Captions, column groups, and stray non-table content generate
            // no boxes in v1.
            _ => {}
        }
    }

    fn tag_is(&self, node: NodeId, tag: &str) -> bool {
        self.dom
            .node(node)
            .as_element()
            .is_some_and(|el| el.is_html_element() && &*el.name.local == tag)
    }
}

/// Elements that always participate in inline layout as atomic boxes even
/// with `display: inline` (replaced elements and form controls).
fn is_atomic_inline_tag(dom: &DomTree, node: NodeId) -> bool {
    dom.node(node).as_element().is_some_and(|el| {
        matches!(
            &*el.name.local,
            "img" | "svg" | "canvas" | "iframe" | "input" | "textarea" | "button"
        )
    })
}

/// Whether an element that is inline by its style lays its children out in the
/// line. Replaced elements, form controls and `<br>` do not, and generate no
/// `::before`/`::after` in it either.
fn has_inline_content(dom: &DomTree, node: NodeId) -> bool {
    !is_atomic_inline_tag(dom, node)
        && !dom
            .node(node)
            .as_element()
            .is_some_and(|el| el.is_html_element() && el.name.local == local_name!("br"))
}

/// The `(display, position, float)` a box-generating node contributes, using
/// the CSS initial values (`inline`, `static`, `none`) when the node has no
/// primary style. Read at the three sites that classify a child as in-flow /
/// block / inline. The default position is immaterial to the in-flow test
/// (both `static` and `relative` are in-flow) but `static` is the CSS initial.
fn flow_triple(style: Option<&ServoArc<ComputedValues>>) -> (Display, Position, Float) {
    (
        style
            .map(|s| *s.get_display())
            .unwrap_or_else(Display::inline),
        style
            .map(|s| *s.get_box().get_position())
            .unwrap_or(Position::Static),
        style.map(|s| *s.get_float()).unwrap_or(Float::None),
    )
}

/// The taffy style of one box: `stylo_taffy`'s conversion plus what it leaves
/// to the box tree.
///
/// Two seams are ours. **Position**: taffy keeps CSS's five values and finds
/// each out-of-flow box's containing block itself, but our tree has already
/// re-parented every such box onto it (`positioning::hoist_out_of_flow`), so
/// the only rule taffy may apply is "the parent contains it". Folding `static`
/// into `relative` (a no-op without insets, which the conversion reports as
/// `auto` for a static box) makes every box a containing block, and folding
/// `fixed` into `absolute` makes that parent claim it. **Stretch**: taffy has
/// no sizing keywords on `min-*`/`max-*`, where `stretch` resolves against
/// exactly what `100%` does.
pub(crate) fn taffy_style_for(style: &ComputedValues) -> taffy::Style<style::Atom> {
    let mut converted = stylo_taffy::to_taffy_style(style);

    converted.position = match converted.position {
        taffy::Position::Static => taffy::Position::Relative,
        taffy::Position::Fixed => taffy::Position::Absolute,
        position => position,
    };

    let pos = style.get_position();
    let full = taffy::LengthPercentageAuto::percent(1.0);
    let is_stretch_size =
        |val: &StyloSize| matches!(val, StyloSize::Stretch | StyloSize::WebkitFillAvailable);
    let is_stretch_max_size = |val: &StyloMaxSize| {
        matches!(
            val,
            StyloMaxSize::Stretch | StyloMaxSize::WebkitFillAvailable
        )
    };
    if is_stretch_size(&pos.min_width) {
        converted.min_size.width = full;
    }
    if is_stretch_size(&pos.min_height) {
        converted.min_size.height = full;
    }
    if is_stretch_max_size(&pos.max_width) {
        converted.max_size.width = full;
    }
    if is_stretch_max_size(&pos.max_height) {
        converted.max_size.height = full;
    }

    clamp_grid_tracks(&mut converted);

    converted
}

/// The box of a pseudo-element of `owner`, without its content.
pub(crate) fn pseudo_box_for(owner: NodeId, which: PseudoBox, style: &ComputedValues) -> LayoutBox {
    let mut layout_box = LayoutBox::new(BoxKind::Block, Some(owner), taffy_style_for(style));
    // Pseudo boxes are blocks or lines of text, and never receive the TableRoot
    // context used for principal `display: table` elements. Advertising them as
    // table items sends clearfix pseudos through a separate BFC path in Taffy that
    // does not apply their `clear`.
    layout_box.style.display = taffy::Display::Block;
    layout_box.style.item_is_table = false;
    capture_text_fields(&mut layout_box, style);
    layout_box.pseudo = Some(which);
    layout_box
}

/// The number of grid tracks one axis may generate, per side of the explicit
/// grid. CSS Grid 2 [§Limiting Large Grids][spec] lets a UA cap implicit track
/// generation, which is what makes this a conformant limit rather than a
/// workaround.
///
/// It was introduced when taffy allocated a byte per grid cell up front. Taffy
/// stores occupancy sparsely now and stops at 10 000 tracks by itself, which is
/// also what bounds `repeat(auto-fill, …)`, resolved at layout time and out of
/// reach here. This lower limit is what ADR-0036 decided for *authored* counts.
///
/// [spec]: https://drafts.csswg.org/css-grid-2/#overlarge-grids
const MAX_GRID_TRACKS_PER_AXIS: u16 = 1000;

/// The matching line-number cap. Grid lines are 1-based and may be negative
/// (counted back from the end of the explicit grid), and 0 is not a valid
/// line — so `MAX_GRID_TRACKS_PER_AXIS` tracks span lines `±(MAX + 1)`.
const MAX_GRID_LINE: i16 = MAX_GRID_TRACKS_PER_AXIS as i16 + 1;

/// Applies [`MAX_GRID_TRACKS_PER_AXIS`] to a converted style. A ceiling only:
/// a grid at or under the limit is left exactly as the upstream conversion
/// produced it.
fn clamp_grid_tracks(converted: &mut taffy::Style<style::Atom>) {
    clamp_grid_placement(&mut converted.grid_row);
    clamp_grid_placement(&mut converted.grid_column);
    clamp_template_tracks(
        &mut converted.grid_template_rows,
        &mut converted.grid_template_row_names,
    );
    clamp_template_tracks(
        &mut converted.grid_template_columns,
        &mut converted.grid_template_column_names,
    );
    clamp_grid_areas(&mut converted.grid_template_areas);
}

/// Clamps one item's placement on one axis. A placement is what generates
/// implicit tracks, so this is the half of the limit that bounds an item in an
/// otherwise unremarkable grid.
fn clamp_grid_placement(placement: &mut taffy::Line<taffy::GridPlacement<style::Atom>>) {
    for side in [&mut placement.start, &mut placement.end] {
        match side {
            taffy::GridPlacement::Line(index) => {
                *index = index.as_i16().clamp(-MAX_GRID_LINE, MAX_GRID_LINE).into();
            }
            taffy::GridPlacement::NamedLine(_, index) => {
                *index = (*index).clamp(-MAX_GRID_LINE, MAX_GRID_LINE);
            }
            taffy::GridPlacement::Span(span) | taffy::GridPlacement::NamedSpan(_, span) => {
                *span = (*span).min(MAX_GRID_TRACKS_PER_AXIS);
            }
            taffy::GridPlacement::Auto => {}
        }
    }
}

/// Truncates one axis's explicit track list to [`MAX_GRID_TRACKS_PER_AXIS`].
///
/// The budget is spent across the whole axis, not per `repeat()`: a
/// per-repetition cap is evaded by `repeat(600, 1px) repeat(600, 1px)` or by a
/// long list of single tracks — both linear in stylesheet bytes but quadratic
/// in occupancy-matrix cells.
///
/// `auto-fill`/`auto-fit` counts pass through, because taffy resolves those
/// from the container size at layout time and a style-level cap cannot reach
/// them (ADR-0036 D5); each is charged one repetition's worth of tracks here.
fn clamp_template_tracks(
    tracks: &mut Vec<taffy::GridTemplateComponent<style::Atom>>,
    line_names: &mut Vec<Vec<style::Atom>>,
) {
    let budget = u64::from(MAX_GRID_TRACKS_PER_AXIS);
    let mut used = 0_u64;
    let mut kept = tracks.len();
    for (index, component) in tracks.iter_mut().enumerate() {
        let remaining = budget - used;
        match component {
            taffy::GridTemplateComponent::Single(_) => {
                if remaining == 0 {
                    kept = index;
                    break;
                }
                used += 1;
            }
            taffy::GridTemplateComponent::Repeat(repetition) => {
                // A `repeat()` with no track sizes generates nothing and cannot
                // be divided by; CSS has no syntax for one, but the arithmetic
                // below must not depend on that.
                let per_repetition = repetition.tracks.len() as u64;
                if per_repetition == 0 {
                    continue;
                }
                match repetition.count {
                    taffy::RepetitionCount::Count(count) => {
                        let allowed = remaining / per_repetition;
                        if allowed == 0 {
                            kept = index;
                            break;
                        }
                        let count = u64::from(count).min(allowed);
                        repetition.count = taffy::RepetitionCount::Count(count as u16);
                        used += count * per_repetition;
                    }
                    taffy::RepetitionCount::AutoFill | taffy::RepetitionCount::AutoFit => {
                        if remaining < per_repetition {
                            kept = index;
                            break;
                        }
                        used += per_repetition;
                    }
                }
            }
        }
    }
    if kept < tracks.len() {
        tracks.truncate(kept);
        // Upstream emits one line-name set per line — N + 1 sets for N
        // components — and taffy pairs set `i` with component `i` while
        // walking both (`taffy::compute::grid::types::named`). Dropping tracks
        // without dropping their names would shift that pairing.
        line_names.truncate(kept + 1);
    }
}

/// Clamps the explicit grid implied by `grid-template-areas` to the same limit.
///
/// Taffy sizes the explicit grid per axis as `max(template tracks, area
/// extent)`, so an area count on one axis multiplies against the *clamped*
/// track count on the other: 30 000 named columns (60 KB of CSS, all of it
/// paid for) against one item's capped 1000 rows is 30 M occupancy cells. The
/// cross-axis product is the amplification — within a single axis the names
/// really are their own bound.
fn clamp_grid_areas(template: &mut Option<taffy::GridTemplateAreas<style::Atom>>) {
    let Some(template) = template else { return };
    let max_line = MAX_GRID_LINE as u16;
    template.row_count = template.row_count.min(MAX_GRID_TRACKS_PER_AXIS);
    template.column_count = template.column_count.min(MAX_GRID_TRACKS_PER_AXIS);
    // An area that starts past the capped grid has nowhere to land.
    template
        .areas
        .retain(|area| area.row_start <= max_line && area.column_start <= max_line);
    for area in template.areas.iter_mut() {
        // `start <= max_line` above keeps each area non-empty.
        area.row_end = area.row_end.min(max_line);
        area.column_end = area.column_end.min(max_line);
    }
}

/// Captures the text-related computed values the compute phase needs.
pub(crate) fn capture_text_fields(layout_box: &mut LayoutBox, style: &ComputedValues) {
    let font = style.get_font();
    let font_size = font.font_size.used_size.0.px();
    let line_height = match font.line_height {
        LineHeight::Normal => font_size * text::NORMAL_LINE_HEIGHT,
        LineHeight::Number(num) => font_size * num.0,
        LineHeight::Length(value) => value.0.px(),
    };
    layout_box.font_size = font_size;
    layout_box.line_height = line_height;
    layout_box.text_align = text::text_align(style);
    layout_box.text_indent = style.get_text_indent().clone();
    layout_box.position = *style.get_box().get_position();
    layout_box.z_index = style.get_z_index().integer_or(0);
    layout_box.pointer_events_none =
        *style.get_inherited_ui().get_pointer_events() == PointerEvents::None;
    layout_box.has_transform = crate::transform::has_transform(style);
    layout_box.order = *style.get_order();
    layout_box.intrinsic_size_keywords = intrinsic_size_keywords_for(style);
}

/// `stylo_taffy` collapses `min-content`/`max-content` on `min-*`/`max-*` to
/// `auto` (taffy has no keyword there — the same seam as `stretch` in
/// [`taffy_style_for`]). Recorded here, resolved by
/// `intrinsic_size::resolve_intrinsic_size_keywords`.
fn intrinsic_size_keywords_for(
    style: &ComputedValues,
) -> smallvec::SmallVec<[(IntrinsicSizeTarget, IntrinsicSizeKeyword); 2]> {
    let pos = style.get_position();
    let mut keywords = smallvec::SmallVec::new();
    for (target, size) in [
        (IntrinsicSizeTarget::MinWidth, &pos.min_width),
        (IntrinsicSizeTarget::MinHeight, &pos.min_height),
    ] {
        match size {
            StyloSize::MinContent => keywords.push((target, IntrinsicSizeKeyword::MinContent)),
            StyloSize::MaxContent => keywords.push((target, IntrinsicSizeKeyword::MaxContent)),
            _ => {}
        }
    }
    for (target, size) in [
        (IntrinsicSizeTarget::MaxWidth, &pos.max_width),
        (IntrinsicSizeTarget::MaxHeight, &pos.max_height),
    ] {
        match size {
            StyloMaxSize::MinContent => keywords.push((target, IntrinsicSizeKeyword::MinContent)),
            StyloMaxSize::MaxContent => keywords.push((target, IntrinsicSizeKeyword::MaxContent)),
            _ => {}
        }
    }
    keywords
}

// === Phase 2: parley shaping ===

/// Shapes one inline formatting context into `box_id`'s [`IfcData`]
/// (blitz-dom `build_inline_layout_into`). Runs at scale 1.0 — all values
/// are CSS px (ADR-0006).
fn build_ifc(
    dom: &DomTree,
    tree: &mut LayoutTree,
    fonts: &mut FontSystem,
    box_id: BoxId,
    source: &IfcSource,
) {
    let (root_style, root_brush) = match source {
        IfcSource::Element {
            root, root_style, ..
        } => (root_style, TextBrush::from_node(*root)),
        IfcSource::Anonymous { root_style, .. } | IfcSource::OwnText { root_style, .. } => {
            (root_style, TextBrush::default())
        }
    };

    // The atomic inline and out-of-flow boxes built in phase 1. Keyed by the
    // pseudo tag too: a pseudo box carries its *owner*'s node and must not be
    // mistaken for that element's own.
    let boxes: HashMap<InlineOwner, BoxId> = tree
        .box_(box_id)
        .children
        .iter()
        .filter_map(|&child| {
            let b = tree.box_(child);
            let owner = InlineOwner {
                node: b.dom_node?,
                pseudo: b.pseudo,
            };
            Some((owner, child))
        })
        .collect();

    let mut parley_style = text::style(root_brush, root_style);
    // The IFC root's own `vertical-align` places *it* in an outer line (when
    // it is an inline-block); it must not shift the content inside it.
    parley_style.vertical_align = VerticalAlign::BASELINE;
    let root_line_height =
        text::resolve_line_height(parley_style.line_height, parley_style.font_size);
    let text_transform = *root_style.get_text_transform();

    let mut walker = IfcWalker {
        dom,
        boxes: &boxes,
        root_line_height,
        contributors: Vec::new(),
        generated: Vec::new(),
        positioned_inlines: PositionedInlines::default(),
        positioned: None,
    };
    let (layout, ifc_text) = fonts.with_contexts(|font_cx, layout_cx| {
        // `white-space-collapse` travels in each span's style (the root's
        // included), so parley collapses across span boundaries itself.
        let mut builder = layout_cx.tree_builder(font_cx, 1.0, true, &parley_style);

        match source {
            IfcSource::Element { root, marker, .. } => {
                // The inside marker leads the item's content, ahead of
                // `::before`. It shapes in the item's own (root) style — and
                // so carries the item's brush, which is exactly right: a hit
                // on the bullet resolves to the item, and the bullet paints
                // in the item's colour.
                if let Some(marker) = marker {
                    builder.push_text(marker);
                }
                walker.walk_content(&mut builder, *root, text_transform);
            }
            IfcSource::Anonymous { items, .. } => {
                for &item in items {
                    walker.walk(&mut builder, item, text_transform);
                }
            }
            IfcSource::OwnText { text, .. } => {
                builder.push_text(text);
            }
        }

        let mut layout = parley::Layout::default();
        let ifc_text = builder.build_into(&mut layout);
        (layout, ifc_text)
    });

    tree.box_mut(box_id).ifc = Some(Box::new(IfcData {
        layout,
        text: ifc_text,
        contributors: walker.contributors,
        generated: walker.generated,
        positioned_inlines: walker.positioned_inlines,
        min_height: match source {
            IfcSource::OwnText { is_label: true, .. } => root_line_height,
            _ => 0.0,
        },
    }));
}

/// Feeds the content of one IFC to parley, collecting what the later passes
/// need to know about where it came from (see [`IfcData`]).
struct IfcWalker<'a> {
    dom: &'a DomTree,
    boxes: &'a HashMap<InlineOwner, BoxId>,
    root_line_height: f32,
    contributors: Vec<NodeId>,
    generated: Vec<InlineOwner>,
    positioned_inlines: PositionedInlines,
    /// The innermost positioned inline element around the current node.
    positioned: Option<usize>,
}

impl IfcWalker<'_> {
    /// The content of an element laid out in this IFC: its children between its
    /// `::before` and `::after`.
    fn walk_content(
        &mut self,
        builder: &mut TreeBuilder<'_, TextBrush>,
        element: NodeId,
        text_transform: TextTransform,
    ) {
        self.push_generated(builder, element, PseudoBox::Before);
        for child in self.dom.rendered_children(element) {
            self.walk(builder, child, text_transform);
        }
        self.push_generated(builder, element, PseudoBox::After);
    }

    /// Pushes what a pseudo-element of `node` contributes to the line: a span of
    /// text, or the placeholder of the box built for it.
    fn push_generated(
        &mut self,
        builder: &mut TreeBuilder<'_, TextBrush>,
        node: NodeId,
        which: PseudoBox,
    ) {
        let Some(content) = generated_content(self.dom, node, which) else {
            return;
        };
        let owner = InlineOwner {
            node,
            pseudo: Some(which),
        };
        if !content.is_text_run() {
            self.push_box(builder, owner, Some(&content.style));
        } else if !content.text.is_empty() {
            self.push_span(builder, TextBrush::from_pseudo(node, which), &content.style);
            builder.push_text(&content.text);
            builder.pop_style_span();
            self.generated.push(owner);
        }
    }

    /// Opens the span of an inline element or a pseudo-element.
    fn push_span(
        &self,
        builder: &mut TreeBuilder<'_, TextBrush>,
        brush: TextBrush,
        style: &ComputedValues,
    ) {
        let mut span_style = text::style(brush, style);
        // Floor the span's line-height by the inline context's (CSS 2.1
        // §10.8.1).
        let font_size = span_style.font_size;
        span_style.line_height = text::parley::LineHeight::Absolute(
            text::resolve_line_height(span_style.line_height, font_size).max(self.root_line_height),
        );
        builder.push_style_span(span_style);
    }

    /// Pushes the placeholder of a box built in phase 1.
    fn push_box(
        &self,
        builder: &mut TreeBuilder<'_, TextBrush>,
        owner: InlineOwner,
        style: Option<&ServoArc<ComputedValues>>,
    ) {
        let Some(&child_box) = self.boxes.get(&owner) else {
            return;
        };
        let (_, position, float) = flow_triple(style);
        let kind = if position.is_absolutely_positioned() {
            InlineBoxKind::OutOfFlow
        } else if float != Float::None {
            InlineBoxKind::CustomOutOfFlow
        } else {
            InlineBoxKind::InFlow
        };
        builder.push_inline_box(InlineBox {
            id: u64::from(child_box.0),
            kind,
            // Overridden by push_inline_box
            index: 0,
            // Width and height are set during layout
            width: 0.0,
            height: 0.0,
            // v1 aligns every atomic inline by its
            // bottom margin edge (`None`): an
            // inline-block's own last-line baseline is
            // not reported yet.
            baseline: None,
            vertical_align: style
                .map(|s| text::vertical_align(s, text::style_line_height(s)))
                .unwrap_or_default(),
        });
    }

    fn walk(
        &mut self,
        builder: &mut TreeBuilder<'_, TextBrush>,
        node: NodeId,
        parent_text_transform: TextTransform,
    ) {
        match self.dom.node(node).data() {
            // A CDATASection is a Text node; it can reach the page's box tree
            // by being adopted out of an XML document.
            NodeData::Text(content) | NodeData::CdataSection(content) => {
                builder.push_text(&text::transform_case(content, parent_text_transform));
            }
            NodeData::Element(el) => {
                if el.is_html_element()
                    && el.name.local == local_name!("input")
                    && input_type(el) == "hidden"
                {
                    return;
                }

                let style = self.dom.primary_style(node);
                let text_transform = style
                    .as_ref()
                    .map(|s| *s.get_text_transform())
                    .unwrap_or(TextTransform::NONE);

                let (display, position, _) = flow_triple(style.as_ref());

                match (display.outside(), display.inside()) {
                    (DisplayOutside::None, DisplayInside::None) => {}
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        // No box, so no span of its own — but its text
                        // children still collapse by *its* computed
                        // `white-space-collapse`, which may differ from the
                        // enclosing span's.
                        let collapse = style
                            .as_ref()
                            .map(|s| text::white_space_collapse(*s.get_white_space_collapse()));
                        if let Some(collapse) = collapse {
                            builder.push_style_modification_span(&[
                                StyleProperty::WhiteSpaceCollapse(collapse),
                            ]);
                        }
                        let children = self.dom.rendered_children(node);
                        for child in children {
                            self.walk(builder, child, text_transform);
                        }
                        if collapse.is_some() {
                            builder.pop_style_span();
                        }
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow)
                        if !is_atomic_inline_tag(self.dom, node) =>
                    {
                        self.contributors.push(node);
                        if el.is_html_element() && el.name.local == local_name!("br") {
                            builder.push_style_modification_span(&[
                                StyleProperty::WhiteSpaceCollapse(WhiteSpaceCollapse::Preserve),
                            ]);
                            builder.push_text("\n");
                            builder.pop_style_span();
                        } else {
                            match &style {
                                Some(style) => {
                                    self.push_span(builder, TextBrush::from_node(node), style);
                                }
                                None => builder.push_style_span(Default::default()),
                            }

                            let around = self.positioned;
                            if position != Position::Static {
                                self.positioned = Some(self.positioned_inlines.push(node, around));
                            }
                            if let Some(entry) = self.positioned {
                                self.positioned_inlines.note_member(node, entry);
                            }
                            self.walk_content(builder, node, text_transform);
                            self.positioned = around;

                            builder.pop_style_span();
                        }
                    }
                    // Atomic inline boxes (replaced, inline-block, …) and
                    // out-of-flow elements: placeholder referencing the box
                    // built in phase 1.
                    (_, _) => {
                        let owner = InlineOwner { node, pseudo: None };
                        self.push_box(builder, owner, style.as_ref());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Unit coverage for the two halves of the grid limit that layout geometry
/// cannot observe. `grid-template-areas` sizes taffy's occupancy matrix but
/// contributes no *tracks* to an axis, so an over-wide area shows up only as
/// allocated memory; a truncated track list's trailing line names likewise
/// change nothing a rect can report.
#[cfg(test)]
mod tests {
    use super::*;
    use taffy::style_helpers::TaffyAuto as _;

    fn single() -> taffy::GridTemplateComponent<style::Atom> {
        taffy::GridTemplateComponent::Single(taffy::TrackSizingFunction::AUTO)
    }

    fn repetition(
        count: taffy::RepetitionCount,
        tracks: usize,
    ) -> taffy::GridTemplateComponent<style::Atom> {
        taffy::GridTemplateComponent::Repeat(taffy::GridTemplateRepetition {
            count,
            tracks: vec![taffy::TrackSizingFunction::AUTO; tracks],
            line_names: Vec::new(),
        })
    }

    fn track_count(tracks: &[taffy::GridTemplateComponent<style::Atom>]) -> u64 {
        tracks
            .iter()
            .map(|component| match component {
                taffy::GridTemplateComponent::Single(_) => 1,
                taffy::GridTemplateComponent::Repeat(repetition) => {
                    let per_repetition = repetition.tracks.len() as u64;
                    match repetition.count {
                        taffy::RepetitionCount::Count(count) => u64::from(count) * per_repetition,
                        // Resolved from the container size at layout time.
                        _ => per_repetition,
                    }
                }
            })
            .sum()
    }

    fn area(
        name: &str,
        column_start: u16,
        column_end: u16,
    ) -> taffy::GridTemplateArea<style::Atom> {
        taffy::GridTemplateArea {
            name: style::Atom::from(name),
            row_start: 1,
            row_end: 2,
            column_start,
            column_end,
        }
    }

    #[test]
    fn a_partial_repetition_is_reduced_rather_than_dropped() {
        let mut tracks = vec![single(), repetition(taffy::RepetitionCount::Count(3000), 2)];
        let mut names = vec![Vec::new(); 3];
        clamp_template_tracks(&mut tracks, &mut names);
        assert_eq!(tracks.len(), 2, "the crossing repetition survives");
        // One single, then as many whole 2-track repetitions as the budget fits.
        assert_eq!(track_count(&tracks), 999);
    }

    #[test]
    fn truncation_keeps_one_line_name_set_per_line() {
        let mut tracks = vec![single(); 1200];
        let mut names = vec![Vec::new(); 1201];
        clamp_template_tracks(&mut tracks, &mut names);
        assert_eq!(tracks.len(), usize::from(MAX_GRID_TRACKS_PER_AXIS));
        assert_eq!(names.len(), tracks.len() + 1);
    }

    #[test]
    fn an_auto_repetition_passes_through() {
        let mut tracks = vec![repetition(taffy::RepetitionCount::AutoFill, 1)];
        let mut names = vec![Vec::new(); 2];
        clamp_template_tracks(&mut tracks, &mut names);
        assert!(matches!(
            &tracks[..],
            [taffy::GridTemplateComponent::Repeat(repetition)]
                if repetition.count == taffy::RepetitionCount::AutoFill
        ));
    }

    #[test]
    fn named_areas_are_clamped_to_the_track_limit() {
        let max_line = MAX_GRID_LINE as u16;
        let areas = vec![
            area("wide", 1, 30_001),
            area("far", 20_000, 20_001),
            area("small", 2, 4),
        ];
        // Through `clamp_grid_tracks`, so the wiring is covered too: an area
        // clamp that is never called is the same bug as one that is wrong.
        let mut converted = taffy::Style {
            grid_template_areas: Some(taffy::GridTemplateAreas {
                areas,
                row_count: 30_000,
                column_count: 30_000,
            }),
            ..taffy::Style::DEFAULT
        };
        clamp_grid_tracks(&mut converted);
        let template = converted.grid_template_areas.expect("set above");
        // The template's own size counts even where every cell is a `.`.
        assert_eq!(
            (template.row_count, template.column_count),
            (MAX_GRID_TRACKS_PER_AXIS, MAX_GRID_TRACKS_PER_AXIS)
        );
        let areas = template.areas;
        assert_eq!(
            areas.iter().map(|area| &*area.name).collect::<Vec<_>>(),
            ["wide", "small"],
            "an area starting past the capped grid has nowhere to land"
        );
        assert_eq!(areas[0].column_end, max_line);
        assert_eq!((areas[1].column_start, areas[1].column_end), (2, 4));
    }
}
