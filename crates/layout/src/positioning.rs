//! Out-of-flow positioning: gives absolutely positioned boxes the containing
//! block CSS asks for.
//!
//! CSS resolves `position: absolute` against the nearest *positioned* ancestor
//! (and `position: fixed` against the viewport), not against the DOM parent.
//! Taffy can walk that chain itself, but it knows neither our transforms nor
//! the multicol flow box as containing blocks, and it reports a box it moved
//! through a side list, while paint, geometry, hit testing and multicol all
//! read the box tree. So the box tree carries the answer.
//!
//! [`hoist_out_of_flow`] re-parents each out-of-flow box onto its real
//! containing block *before* layout, and `construct::taffy_style_for` tells
//! taffy that every box contains its own `Absolute` children — so taffy
//! resolves insets and percentage sizes against exactly that parent. A box whose
//! containing block already is its parent (the overwhelmingly common
//! `position: relative` wrapper) is left exactly where it was.
//!
//! A box without any such ancestor resolves against the *initial* containing
//! block, which has the size of the viewport and not that of the root box: a bar
//! at `bottom: 0` is at the edge of the screen, not at the end of the document.
//! It goes under the root box all the same, marked with
//! `LayoutBox::in_initial_block`, and keeps the one position no box of ours
//! claims (`taffy::Position::Fixed`), so that taffy hands it on to the pass over
//! the space the root was given.
//!
//! Hoisting loses one thing: the *static position* — the place a box with
//! `auto` insets would have taken in the flow. A box left where it was gets it
//! from the pass that laid out its parent. For a hoisted one
//! [`restore_static_positions`] approximates it after layout with the content
//! origin of the parent it was built under, on each axis whose insets are both
//! `auto`.

//!
//! The containing block can also be an *inline* element (`position: relative` on
//! an `<a>`, with an `absolute` underline inside), which has no box in this tree.
//! Such a box goes under the one holding the element's lines, tagged with a
//! [`ContainingInline`], and is laid out against the area the element covers in
//! them, once they are broken (`crate::inline`).

use std::collections::HashMap;

use oxidepage_base::{NodeId, Rect};

use crate::geometry::inline_item_rect;
use crate::tree::{BoxId, LayoutTree, TextBrush};

/// The inline element an out-of-flow box resolves against.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ContainingInline {
    pub node: NodeId,
    /// What the element covers, relative to the border box of the box holding
    /// its lines. Filled by the layout pass.
    pub area: Rect,
}

/// The positioned inline elements of one inline formatting context.
#[derive(Default)]
pub(crate) struct PositionedInlines {
    /// Each with the index of the one around it. In document order, so an outer
    /// one precedes everything it contains.
    entries: Vec<(NodeId, Option<usize>)>,
    /// The innermost entry at or around each inline element that has one.
    innermost: HashMap<NodeId, usize>,
}

impl PositionedInlines {
    /// Records a positioned inline element inside the entry `around`.
    pub(crate) fn push(&mut self, node: NodeId, around: Option<usize>) -> usize {
        self.entries.push((node, around));
        self.entries.len() - 1
    }

    /// Records that the inline element `node` is, or is inside, `entry`.
    pub(crate) fn note_member(&mut self, node: NodeId, entry: usize) {
        self.innermost.insert(node, entry);
    }

    /// The area each entry covers once the lines are broken, relative to the
    /// content box: from the start of its first fragment to the end of its last
    /// (CSS 2.1 §10.1). One pass over the items, whatever the nesting.
    pub(crate) fn areas(
        &self,
        tree: &LayoutTree,
        layout: &parley::Layout<TextBrush>,
    ) -> HashMap<NodeId, Rect> {
        let mut covered: Vec<Option<Fragments>> = vec![None; self.entries.len()];
        // Where an out-of-flow box sits in the text: all there is to go by for
        // an element that holds nothing else.
        let mut anchors: Vec<Option<Fragments>> = vec![None; self.entries.len()];
        for (index, line) in layout.lines().enumerate() {
            let metrics = line.metrics();
            for item in line.items() {
                let (owner, out_of_flow) = match &item {
                    parley::PositionedLayoutItem::GlyphRun(run) => {
                        (run.style().brush.node(), false)
                    }
                    parley::PositionedLayoutItem::InlineBox(ibox) => {
                        let b = tree.box_(BoxId::from(taffy::NodeId::from(ibox.id)));
                        (b.positioned_inline, b.style.position.is_out_of_flow())
                    }
                };
                let Some(&entry) = owner.and_then(|node| self.innermost.get(&node)) else {
                    continue;
                };
                let mut rect = inline_item_rect(metrics, &item);
                let fragments = if out_of_flow {
                    rect.origin.y = metrics.content_block_min_coord;
                    rect.size.height =
                        metrics.content_block_max_coord - metrics.content_block_min_coord;
                    &mut anchors[entry]
                } else {
                    &mut covered[entry]
                };
                Fragments::add(fragments, Fragments::one(index, rect));
            }
        }
        for fragments in [&mut covered, &mut anchors] {
            for index in (0..self.entries.len()).rev() {
                if let (_, Some(around)) = self.entries[index]
                    && let Some(inner) = fragments[index]
                {
                    Fragments::add(&mut fragments[around], inner);
                }
            }
        }
        self.entries
            .iter()
            .zip(covered.into_iter().zip(anchors))
            .filter_map(|(&(node, _), (covered, anchor))| Some((node, covered.or(anchor)?.area())))
            .collect()
    }
}

/// The first and last line an inline element is on, and what it covers of each.
#[derive(Clone, Copy)]
struct Fragments {
    first: (usize, Rect),
    last: (usize, Rect),
}

impl Fragments {
    fn one(line: usize, rect: Rect) -> Self {
        Self {
            first: (line, rect),
            last: (line, rect),
        }
    }

    fn add(into: &mut Option<Self>, other: Self) {
        let Some(this) = into else {
            *into = Some(other);
            return;
        };
        let join = |a: (usize, Rect), b: (usize, Rect), b_wins: bool| {
            if a.0 == b.0 {
                (a.0, a.1.union(&b.1))
            } else if b_wins {
                b
            } else {
                a
            }
        };
        this.first = join(this.first, other.first, other.first.0 < this.first.0);
        this.last = join(this.last, other.last, other.last.0 > this.last.0);
    }

    fn area(&self) -> Rect {
        let (start, end) = (self.first.1, self.last.1);
        Rect::from_xywh(
            start.min_x(),
            start.min_y(),
            // An element that wraps can end left of where it starts.
            (end.max_x() - start.min_x()).max(0.0),
            (end.max_y() - start.min_y()).max(0.0),
        )
    }
}

/// Whether `box_id` establishes the containing block an out-of-flow box with
/// the given positioning scheme resolves against. An `absolute` box is
/// contained by the nearest ancestor that is positioned (any `position` other
/// than `static`) *or* transformed; a `fixed` box only by a *transformed*
/// ancestor — a merely `relative`/`absolute` ancestor does not capture it, so
/// it stays fixed to the viewport. (Taffy's own style collapses
/// `static`/`relative`/`sticky`, so the position is read from the stylo value
/// the box tree keeps alongside it.)
///
/// "Transformed" is [`crate::LayoutBox::has_transform`], captured at
/// construction: any of `transform`/`translate`/`rotate`/`scale`. Paint applies
/// all four to descendants, so layout must resolve them against that box too,
/// or the layout containing block and paint parentage disagree. Anonymous boxes
/// carry no DOM node and cannot be transformed.
fn establishes_containing_block(tree: &LayoutTree, box_id: BoxId, fixed: bool) -> bool {
    // A multicol *flow* box contains every out-of-flow descendant, `fixed`
    // included (ADR-0016). Paint shows the flow through per-column clip +
    // translate views, and reaches a hoisted box through the static parent it
    // was built under — which is *inside* the flow. A box whose position was
    // resolved against a containing block outside the flow would still be
    // painted from in there, and the column transform would be applied to a
    // coordinate that never had it. Keeping every box under a multicol root in
    // one coordinate space is what lets paint, geometry and hit-testing share a
    // single mapping rule.
    if tree.multicol_root_of_flow(box_id).is_some() {
        return true;
    }
    if fixed {
        tree.box_(box_id).has_transform
    } else {
        tree.box_(box_id).position != style::computed_values::position::T::Static
            || tree.box_(box_id).has_transform
    }
}

/// What an out-of-flow box resolves against.
enum ContainingBlock {
    Box(BoxId),
    /// An inline element, and the box holding its lines.
    Inline(BoxId, NodeId),
    /// The initial containing block: at the origin of the document, and as large
    /// as the viewport whatever the size of the root box.
    Initial,
}

/// The containing block for an out-of-flow box: the nearest ancestor that
/// establishes one for its positioning scheme (see
/// [`establishes_containing_block`]), or else the initial one.
fn containing_block(tree: &LayoutTree, box_id: BoxId, root: BoxId) -> ContainingBlock {
    // Nothing around it matters to what is in the top layer.
    if tree.box_(box_id).in_top_layer {
        return ContainingBlock::Initial;
    }
    let fixed = tree.box_(box_id).position == style::computed_values::position::T::Fixed;
    let mut current = box_id;
    while let Some(ancestor) = tree.box_(current).parent {
        if !fixed && let Some(inline) = tree.box_(current).positioned_inline {
            return ContainingBlock::Inline(ancestor, inline);
        }
        if establishes_containing_block(tree, ancestor, fixed) {
            return ContainingBlock::Box(ancestor);
        }
        if ancestor == root || tree.box_(ancestor).in_top_layer {
            break;
        }
        current = ancestor;
    }
    ContainingBlock::Initial
}

/// Re-parents every out-of-flow box onto its CSS containing block. Runs once
/// per box-tree build, before the first layout pass.
pub(crate) fn hoist_out_of_flow(tree: &mut LayoutTree) {
    let Some(root) = tree.root() else { return };

    for index in 0..tree.boxes.len() {
        let box_id = BoxId(index as u32);
        if box_id == root {
            continue;
        }
        if !tree.box_(box_id).style.position.is_out_of_flow() {
            continue;
        }
        // An outside list marker is `absolute` only to stay out of its item's
        // flow — CSS does not position it against a containing block, and
        // `marker::place_markers` places it relative to the item itself. Hoisting
        // it onto some positioned ancestor would take that anchor away.
        if tree.box_(box_id).is_outside_marker() {
            continue;
        }
        let Some(parent) = tree.box_(box_id).parent else {
            continue;
        };
        let (target, inline) = match containing_block(tree, box_id, root) {
            ContainingBlock::Box(target) => (target, None),
            ContainingBlock::Inline(target, node) => (target, Some(node)),
            ContainingBlock::Initial => {
                let layout_box = tree.box_mut(box_id);
                layout_box.in_initial_block = true;
                layout_box.style = layout_box.adjust_style(layout_box.style.clone());
                (root, None)
            }
        };
        tree.box_mut(box_id).containing_inline = inline.map(|node| ContainingInline {
            node,
            area: Rect::default(),
        });
        if target == parent {
            continue;
        }

        tree.box_mut(parent).children.retain(|&c| c != box_id);
        tree.box_mut(parent).hoisted_children.push(box_id);
        tree.box_mut(target).children.push(box_id);
        let hoisted = tree.box_mut(box_id);
        hoisted.parent = Some(target);
        hoisted.static_parent = Some(parent);
    }
}

/// This box's border-box origin in the root's coordinate space.
fn absolute_origin(tree: &LayoutTree, box_id: BoxId) -> taffy::Point<f32> {
    let mut origin = taffy::Point::ZERO;
    let mut current = Some(box_id);
    while let Some(id) = current {
        let b = tree.box_(id);
        origin.x += b.unrounded_layout.location.x;
        origin.y += b.unrounded_layout.location.y;
        current = b.parent;
    }
    origin
}

/// The content-box origin (border + padding inside the border box), absolute.
fn absolute_content_origin(tree: &LayoutTree, box_id: BoxId) -> taffy::Point<f32> {
    let origin = absolute_origin(tree, box_id);
    let layout = &tree.box_(box_id).unrounded_layout;
    taffy::Point {
        x: origin.x + layout.border.left + layout.padding.left,
        y: origin.y + layout.border.top + layout.padding.top,
    }
}

/// Puts the static position back for hoisted boxes: on each axis where both
/// insets are `auto`, CSS places the box where it would have sat in the flow —
/// i.e. at the content origin of the parent it was *built* under, not of the
/// containing block taffy laid it out against. The box is moved there outright
/// (rather than by a relative nudge) because taffy's own placement for auto
/// insets is an approximation we are replacing, not a value to build on.
///
/// Runs after taffy's layout pass and before rounding, in the same
/// `post_layout_offset` regime as the float corrections (so the next
/// incremental reflow removes it before recomputing).
pub(crate) fn restore_static_positions(tree: &mut LayoutTree) {
    // Boxes are stored in build order, so every box precedes its descendants
    // and its containing block (both ancestors built earlier). Applying each
    // correction immediately, in that order, means a hoisted box whose
    // `static_parent`/containing-block chain runs through another corrected
    // box reads its already-corrected coordinates rather than stale ones.
    for index in 0..tree.boxes.len() {
        let box_id = BoxId(index as u32);
        let Some(static_parent) = tree.box_(box_id).static_parent else {
            continue;
        };
        let Some(parent) = tree.box_(box_id).parent else {
            continue;
        };

        let inset = &tree.box_(box_id).style.inset;
        let auto_x = inset.left.is_auto() && inset.right.is_auto();
        let auto_y = inset.top.is_auto() && inset.bottom.is_auto();
        if !auto_x && !auto_y {
            continue;
        }

        // Locations are relative to the containing block's border box, and
        // taffy has already offset the box by its own margin.
        let static_origin = absolute_content_origin(tree, static_parent);
        let cb_origin = absolute_origin(tree, parent);
        let layout = &tree.box_(box_id).unrounded_layout;
        let margin = layout.margin;
        let current = layout.location;

        let delta = taffy::Point {
            x: if auto_x {
                static_origin.x - cb_origin.x + margin.left - current.x
            } else {
                0.0
            },
            y: if auto_y {
                static_origin.y - cb_origin.y + margin.top - current.y
            } else {
                0.0
            },
        };
        if delta.x != 0.0 || delta.y != 0.0 {
            let b = tree.box_mut(box_id);
            b.unrounded_layout.location.x += delta.x;
            b.unrounded_layout.location.y += delta.y;
            b.post_layout_offset.x += delta.x;
            b.post_layout_offset.y += delta.y;
        }
    }
}
