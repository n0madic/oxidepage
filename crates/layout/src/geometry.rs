//! Geometry queries for CSSOM-View APIs (`getBoundingClientRect`,
//! `getClientRects`, `offset*`/`client*`/`scroll*`, `elementFromPoint`) plus
//! used-value access for `getComputedStyle` resolved values.
//!
//! Positions are computed by walking up the box tree summing
//! `final_layout.location`, subtracting ancestor scroll offsets — no cached
//! absolute coordinates. Writing modes are ignored (ADR-0006 §6).
//!
//! **Transforms** are honored by the rects CSSOM-View defines on the *visual*
//! box — `getBoundingClientRect`, `getClientRects`, and hit testing — and
//! deliberately not by `offset*`, `client*` or `scrollWidth`/`scrollHeight`,
//! which CSSOM-View defines on the untransformed border/padding box
//! (ADR-0026). The matrix itself is resolved once per reflow and cached on
//! [`crate::LayoutBox::transform`]; nothing here re-derives it.
//!
//! Callers must reflow first (the bindings' `flush_layout` does).

use std::collections::HashMap;

use oxidepage_base::{NodeId, Point, Rect, Transform2D};
use oxidepage_dom::{DomTree, NodeKind};
use style::computed_values::position::T as Position;

use crate::engine::LayoutEngine;
use crate::scroll::ScrollResult;
use crate::tree::{BoxId, PseudoBox, TextBrush};

/// `clientLeft`/`clientTop`/`clientWidth`/`clientHeight`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClientBox {
    /// Left border width.
    pub left: f32,
    /// Top border width.
    pub top: f32,
    /// Padding-box width.
    pub width: f32,
    /// Padding-box height.
    pub height: f32,
}

/// The four CSS boxes of one element as quads — CDP's `DOM.getBoxModel`.
///
/// Each quad's corners are in [`Transform2D::map_quad`] order: top-left,
/// top-right, bottom-right, bottom-left of the *untransformed* box, so a
/// rotated element reports the quadrilateral it actually occupies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxQuads {
    /// Border box grown by the used margins.
    pub margin: [Point; 4],
    pub border: [Point; 4],
    /// Border box shrunk by the used border widths.
    pub padding: [Point; 4],
    /// Padding box shrunk by the used padding.
    pub content: [Point; 4],
    /// The **untransformed** border-box width — a `scale(2)` element is not
    /// twice as wide, and `DOM.getBoxModel`'s `width`/`height` mean the used
    /// value (same reasoning as [`LayoutEngine::border_box_size`]).
    pub width: f32,
    /// The untransformed border-box height.
    pub height: f32,
}

/// `offsetParent`/`offsetLeft`/`offsetTop`/`offsetWidth`/`offsetHeight`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OffsetBox {
    pub parent: Option<NodeId>,
    pub left: f32,
    pub top: f32,
    /// Border-box width.
    pub width: f32,
    /// Border-box height.
    pub height: f32,
}

/// Resolution of `Element.scrollParent()` (CSSOM-View, draft): either no
/// scroll parent, a concrete scroll-container ancestor, or "the
/// containing-block walk reached the initial containing block" — which the
/// caller resolves to `document.scrollingElement`. Layout has no notion of
/// scrolling-element promotion (quirks mode moves it to `<body>`), so that
/// resolution is left to the DOM/bindings layer that already implements it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollParent {
    None,
    Element(NodeId),
    DocumentScrollingElement,
}

/// The used values of `top`/`right`/`bottom`/`left`, whose resolved value is a
/// *different thing* for each `position` (CSSOM "resolved value", and CSS
/// Position §3; WPT's `getComputedStyle-insets-*` pins every case):
///
/// * `static` — the property does not apply. The resolved value is the computed
///   one, percentages and `auto` and all: `None` here, so the caller reports it.
/// * `relative` — the used value is the offset relative positioning *applied*,
///   and that follows from the specified insets alone: percentages against the
///   containing block, then `auto` on one side is the negative of the other, and
///   `auto` on both is zero. It must **not** be read off the box's position —
///   that would fold in where the box sits in flow, which is not an inset.
/// * `sticky` — as `relative` for lengths and percentages, but `auto` stays
///   `auto` (there is no offset to report until the box is actually stuck).
/// * `absolute`/`fixed` — the used value is where the box landed, which is what
///   `laid_out` carries (measured from the containing block's *padding* box).
///
/// An **over-constrained** axis is the one exception for absolute/fixed: CSSOM
/// says the resolved value is the used one only "if the property is not
/// over-constrained", so there the computed value (absolutized) is reported
/// instead of where the box actually landed.
///
/// Percentages resolve against the containing block: the parent's **content** box
/// for relative/sticky, its **padding** box for absolute/fixed.
fn used_insets(
    position: Position,
    inset: &taffy::Rect<taffy::LengthPercentageAuto>,
    size: &taffy::Size<taffy::Dimension>,
    cb_content: (f32, f32),
    cb_padding: (f32, f32),
    laid_out: [f32; 4],
) -> [Option<f32>; 4] {
    let resolve = |value: taffy::LengthPercentageAuto, basis: f32| {
        value.resolve_to_option(basis, crate::taffy_impl::resolve_calc_value)
    };
    match position {
        Position::Static => [None; 4],
        Position::Absolute | Position::Fixed => {
            // Over-constrained: both insets given, and either the size is fixed
            // too, or honouring both insets would give the box a negative size.
            let axis = |start: taffy::LengthPercentageAuto,
                        end: taffy::LengthPercentageAuto,
                        size: taffy::Dimension,
                        cb: f32,
                        used_start: f32,
                        used_end: f32|
             -> (Option<f32>, Option<f32>) {
                let (Some(s), Some(e)) = (resolve(start, cb), resolve(end, cb)) else {
                    return (Some(used_start), Some(used_end));
                };
                let over_constrained = !size.is_auto() || (cb - s - e) < 0.0;
                if over_constrained {
                    (Some(s), Some(e))
                } else {
                    (Some(used_start), Some(used_end))
                }
            };
            let (top, bottom) = axis(
                inset.top,
                inset.bottom,
                size.height,
                cb_padding.1,
                laid_out[0],
                laid_out[2],
            );
            let (left, right) = axis(
                inset.left,
                inset.right,
                size.width,
                cb_padding.0,
                laid_out[3],
                laid_out[1],
            );
            [top, right, bottom, left]
        }
        Position::Relative | Position::Sticky => {
            // Per axis: (start, end) = (top, bottom) and (left, right).
            let axis = |start: Option<f32>, end: Option<f32>| -> (Option<f32>, Option<f32>) {
                if position == Position::Sticky {
                    // `auto` is preserved; a length or percentage is absolutized.
                    return (start, end);
                }
                match (start, end) {
                    (Some(s), Some(e)) => (Some(s), Some(e)),
                    (Some(s), None) => (Some(s), Some(-s)),
                    (None, Some(e)) => (Some(-e), Some(e)),
                    (None, None) => (Some(0.0), Some(0.0)),
                }
            };
            let (top, bottom) = axis(
                resolve(inset.top, cb_content.1),
                resolve(inset.bottom, cb_content.1),
            );
            let (left, right) = axis(
                resolve(inset.left, cb_content.0),
                resolve(inset.right, cb_content.0),
            );
            [top, right, bottom, left]
        }
    }
}

/// Used (post-layout) box values for `getComputedStyle` resolved values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UsedBoxValues {
    /// Content-box size.
    pub width: f32,
    pub height: f32,
    /// Margins: top, right, bottom, left.
    pub margin: [f32; 4],
    /// Padding: top, right, bottom, left.
    pub padding: [f32; 4],
    /// Used inset offsets (top, right, bottom, left). `None` means "there is no
    /// used value" — the resolved value is the *computed* one, which is how
    /// CSSOM treats a static box's insets and an `auto` inset on a sticky box.
    /// Measured from the containing block, which can be an inline element.
    pub inset: [Option<f32>; 4],
    /// The computed `position`, so callers can keep `auto` for static boxes.
    pub position: Position,
}

impl LayoutEngine {
    /// The multi-column context of the container `box_id` is the flow box of,
    /// if it is one.
    fn multicol_of_flow(&self, box_id: BoxId) -> Option<&crate::multicol::MulticolContext> {
        let root = self.tree().multicol_root_of_flow(box_id)?;
        self.tree().box_(root).multicol.as_deref()
    }

    /// The multi-column frame `box_id` sits in, if any: the enclosing flow box,
    /// that flow's absolute origin, and `box_id`'s border-box offset *within* the
    /// flow's continuous coordinate space.
    ///
    /// Callers that need to place something at a sub-box granularity (a line box
    /// inside an IFC) need this rather than [`Self::absolute_origin`]: the latter
    /// maps the box's *own* origin into the column that shows it, but an IFC — or
    /// an anonymous block — may straddle a column break and put its lines in two
    /// different columns.
    fn multicol_frame(&self, box_id: BoxId, include_scroll: bool) -> Option<(BoxId, Point, Point)> {
        let mut offset = Point::ZERO;
        let mut current = box_id;
        loop {
            if self.multicol_of_flow(current).is_some() {
                return Some((
                    current,
                    self.absolute_origin(current, include_scroll),
                    offset,
                ));
            }
            let b = self.tree().box_(current);
            let parent = b.parent?;
            offset.x += b.final_layout.location.x;
            offset.y += b.final_layout.location.y;
            if include_scroll {
                let scroll = self.box_scroll_offset(parent);
                offset.x -= scroll.x;
                offset.y -= scroll.y;
            }
            current = parent;
        }
    }

    /// Absolute border-box origin of `box_id` (viewport coordinates when
    /// `include_scroll`; document coordinates ignoring scroll otherwise —
    /// the `offset*` family ignores scrolling).
    fn absolute_origin(&self, box_id: BoxId, include_scroll: bool) -> Point {
        let mut x = 0.0f32;
        let mut y = 0.0f32;
        let mut current = box_id;
        let mut scrolls_with_document = true;
        loop {
            let b = self.tree().box_(current);
            scrolls_with_document &= !self.tree().is_fixed_to_viewport(current);

            // Reaching a multicol flow box from below: `(x, y)` is a position in
            // the continuous flow, so shift it into the column that shows it —
            // the very transform paint applies (ADR-0016). Adding the flow's own
            // location afterwards lands in the container's border box, because
            // the flow sits at the container's content origin and a column's `x`
            // is measured from there.
            if current != box_id
                && let Some(mc) = self.multicol_of_flow(current)
            {
                (x, y) = crate::multicol::map_flow_point(mc, x, y);
            }

            x += b.final_layout.location.x;
            y += b.final_layout.location.y;
            let Some(parent) = b.parent else { break };
            if include_scroll {
                let off = self.box_scroll_offset(parent);
                x -= off.x;
                y -= off.y;
            }
            current = parent;
        }
        if include_scroll && scrolls_with_document {
            let vp = self.viewport_scroll();
            x -= vp.x;
            y -= vp.y;
        }
        Point::new(x, y)
    }

    /// Absolute border-box origin of `box_id` **and** the transform that maps
    /// that untransformed box into the space it is painted in — the composition
    /// of every `transform`/`translate`/`rotate`/`scale` on the box and its
    /// ancestors, innermost applied first, which is exactly the order the
    /// rasterizer's CTM stack applies them in.
    ///
    /// The origin is [`Self::absolute_origin`]'s, unchanged, and the second
    /// field is `None` whenever nothing on the chain is transformed — the
    /// overwhelming case, which therefore costs one `Option::is_some` per
    /// ancestor, no allocation, and nothing else.
    ///
    /// The composed matrix lives in the *same* space as the returned origin
    /// (element scroll subtracted along the way, document scroll subtracted at
    /// the end): conjugating each box's cached local matrix by its own origin in
    /// that space distributes over the composition, so a viewport-space matrix
    /// is exactly a document-space one conjugated by the scroll.
    fn absolute_frame(&self, box_id: BoxId, include_scroll: bool) -> (Point, Option<Transform2D>) {
        let origin = self.absolute_origin(box_id, include_scroll);

        // The transformed boxes on the chain, innermost first.
        let mut transformed: Vec<BoxId> = Vec::new();
        let mut current = Some(box_id);
        while let Some(id) = current {
            let b = self.tree().box_(id);
            if b.transform.is_some() {
                transformed.push(id);
            }
            // The root box is its parent, but no transform of that reaches it.
            current = b.parent.filter(|_| !b.in_initial_block);
        }
        if transformed.is_empty() {
            return (origin, None);
        }

        let mut acc = Transform2D::IDENTITY;
        for &id in &transformed {
            let Some(local) = self.tree().box_(id).transform else {
                continue;
            };
            // Innermost first, so `acc.then(&outer)` builds "apply mine, then my
            // ancestors'" — `a.then(&b).apply(p) == b.apply(a.apply(p))`.
            let box_origin = if id == box_id {
                origin
            } else {
                self.absolute_origin(id, include_scroll)
            };
            acc = acc.then(&local.at_origin(box_origin));
        }
        (origin, Some(acc))
    }

    /// The untransformed border-box rect of `node`'s principal box plus the
    /// transform mapping it into painted space (see [`Self::absolute_frame`]).
    fn border_frame(&self, node: NodeId) -> Option<(Rect, Option<Transform2D>)> {
        let box_id = self.tree().box_for_node(node)?;
        let (origin, transform) = self.absolute_frame(box_id, true);
        let size = self.tree().box_(box_id).final_layout.size;
        Some((
            Rect::from_xywh(origin.x, origin.y, size.width, size.height),
            transform,
        ))
    }

    /// The absolute (viewport-relative) border-box rect of `node`'s
    /// principal box, transformed: the axis-aligned bounding box of the painted
    /// quad, which is what a `DOMRect` reports.
    #[must_use]
    pub fn border_box(&self, node: NodeId) -> Option<Rect> {
        self.border_frame(node)
            .map(|(rect, transform)| map_rect(rect, transform))
    }

    /// Maps a **visual** rect back into the untransformed space `node`'s own
    /// scroll offset lives in, undoing the transforms on `node` and its
    /// ancestors. The identity when nothing on the chain is transformed.
    ///
    /// A scroll offset is measured in the scroller's own content px, while
    /// `border_box`/`padding_box` now report visual rects: under a `scale(2)`
    /// ancestor the visual delta is twice the scroll the container needs, and
    /// `scrollIntoView` would overshoot by exactly that factor. Rotation makes
    /// the axis-aligned answer approximate, as everywhere else here.
    #[must_use]
    pub fn unmap_into_scroll_space(&self, node: NodeId, rect: Rect) -> Rect {
        let Some(box_id) = self.tree().box_for_node(node) else {
            return rect;
        };
        match self
            .absolute_frame(box_id, true)
            .1
            .and_then(|t| t.inverse())
        {
            Some(inverse) => inverse.map_rect(rect),
            None => rect,
        }
    }

    /// `MouseEvent.offsetX`/`offsetY`: a viewport point expressed in `node`'s
    /// **own** coordinates, measured from its padding-box origin.
    ///
    /// The probe goes back through the inverse of the element's frame rather
    /// than being measured against its transformed bounding box: on a
    /// `scale(2)` element a click at the visual centre is 50 px into a 100 px
    /// box, not 100, and on a rotated one the bounding box's corner is not a
    /// corner of the element at all. `None` when the element has no box, or
    /// when its transform is singular and no point maps back.
    #[must_use]
    pub fn offset_in_element(&self, node: NodeId, x: f32, y: f32) -> Option<(f32, f32)> {
        let box_id = self.tree().box_for_node(node)?;
        let (origin, transform) = self.absolute_frame(box_id, true);
        let local = match transform {
            None => Point::new(x, y),
            Some(matrix) => matrix.inverse()?.apply(Point::new(x, y)),
        };
        let border = self.tree().box_(box_id).final_layout.border;
        Some((
            local.x - (origin.x + border.left),
            local.y - (origin.y + border.top),
        ))
    }

    /// The **untransformed** border-box size of `node`'s principal box.
    ///
    /// ResizeObserver observes this, not the visual box: `scale(2)` must not
    /// double the size an observer is told about, and changing a transform must
    /// not fire a resize notification at all (CSS Resize Observer, "observed
    /// box" — and the same reasoning as `offset*` in this module's header).
    #[must_use]
    pub fn border_box_size(&self, node: NodeId) -> Option<(f32, f32)> {
        let box_id = self.tree().box_for_node(node)?;
        let size = self.tree().box_(box_id).final_layout.size;
        Some((size.width, size.height))
    }

    /// The node's **padding box** in document coordinates — the origin
    /// `MouseEvent.offsetX/offsetY` are measured from. Transformed like the
    /// border box, so a click on a translated element reports an offset from
    /// where that element is *seen*.
    #[must_use]
    pub fn padding_box(&self, node: NodeId) -> Option<Rect> {
        let box_id = self.tree().box_for_node(node)?;
        let (origin, transform) = self.absolute_frame(box_id, true);
        let layout = &self.tree().box_(box_id).final_layout;
        let border = layout.border;
        let rect = Rect::from_xywh(
            origin.x + border.left,
            origin.y + border.top,
            (layout.size.width - border.left - border.right).max(0.0),
            (layout.size.height - border.top - border.bottom).max(0.0),
        );
        Some(map_rect(rect, transform))
    }

    /// `getClientRects()`: one rect for box-generating elements, one rect
    /// per line fragment for inline elements inside an IFC.
    #[must_use]
    pub fn client_rects(&self, dom: &DomTree, node: NodeId) -> Vec<Rect> {
        self.client_frames(dom, node)
            .into_iter()
            .map(|(rect, transform)| map_rect(rect, transform))
            .collect()
    }

    /// `DOM.getContentQuads`: the four corners of each client rect, in order
    /// top-left, top-right, bottom-right, bottom-left. The un-bounding-boxed
    /// form of [`Self::client_rects`], so a rotated element reports the
    /// quadrilateral a click has to aim inside of.
    #[must_use]
    pub fn content_quads(&self, dom: &DomTree, node: NodeId) -> Vec<[Point; 4]> {
        self.client_frames(dom, node)
            .into_iter()
            .map(|(rect, transform)| transform.unwrap_or(Transform2D::IDENTITY).map_quad(rect))
            .collect()
    }

    /// `DOM.getBoxModel`: the four CSS boxes of `node`'s principal box as
    /// quads, plus the used border-box size.
    ///
    /// One pass over [`Self::border_frame`], so the ancestor walk and the
    /// transform composition happen once for all four boxes rather than four
    /// times — and the result is a real quad per box, not a bounding box.
    ///
    /// Do **not** route this through [`Self::content_box`]: that one is
    /// deliberately element-local (its origin is the padding offset, not a
    /// viewport coordinate) because `ResizeObserverEntry.contentRect` is
    /// defined that way.
    #[must_use]
    pub fn box_quads(&self, node: NodeId) -> Option<BoxQuads> {
        let box_id = self.tree().box_for_node(node)?;
        let (rect, transform) = self.border_frame(node)?;
        let layout = &self.tree().box_(box_id).final_layout;
        let matrix = transform.unwrap_or(Transform2D::IDENTITY);

        // Each box is derived from the *untransformed* border rect and mapped
        // through the one matrix, so a rotated element reports four consistent
        // quadrilaterals rather than four independently bounding-boxed rects.
        let inset = |top: f32, right: f32, bottom: f32, left: f32| {
            Rect::from_xywh(
                rect.min_x() + left,
                rect.min_y() + top,
                (rect.size.width - left - right).max(0.0),
                (rect.size.height - top - bottom).max(0.0),
            )
        };
        let border = layout.border;
        let padding = layout.padding;
        let margin = layout.margin;

        Some(BoxQuads {
            margin: matrix.map_quad(inset(
                -margin.top,
                -margin.right,
                -margin.bottom,
                -margin.left,
            )),
            border: matrix.map_quad(rect),
            padding: matrix.map_quad(inset(border.top, border.right, border.bottom, border.left)),
            content: matrix.map_quad(inset(
                border.top + padding.top,
                border.right + padding.right,
                border.bottom + padding.bottom,
                border.left + padding.left,
            )),
            width: layout.size.width,
            height: layout.size.height,
        })
    }

    /// The untransformed client rects of `node` paired with the transform that
    /// maps each into painted space: the shared source of [`Self::client_rects`]
    /// (bounding boxes) and [`Self::content_quads`] (corners).
    fn client_frames(&self, dom: &DomTree, node: NodeId) -> Vec<(Rect, Option<Transform2D>)> {
        if let Some(frame) = self.border_frame(node) {
            return vec![frame];
        }
        self.inline_fragment_rects(dom, node, true)
    }

    /// `getBoundingClientRect()`: the border box, or the union of inline
    /// fragment rects; `None` when the element generates no boxes.
    #[must_use]
    pub fn bounding_client_rect(&self, dom: &DomTree, node: NodeId) -> Option<Rect> {
        let rects = self.client_rects(dom, node);
        let (first, rest) = rects.split_first()?;
        Some(rest.iter().fold(*first, |acc, r| acc.union(r)))
    }

    /// Per-line rects for an inline (non-box-generating) element: the runs
    /// and atomic inline boxes of the nearest ancestor IFC whose brush node
    /// is `node` or a descendant of it in the flat tree, which is the tree that
    /// boxes are made from: what is in a slot is in the line of the slot. Each is
    /// paired with the enclosing IFC's transform — a non-replaced inline box
    /// cannot itself be transformed (CSS Transforms §3), so the whole run shares
    /// one matrix. `include_scroll` is that of [`Self::absolute_origin`].
    fn inline_fragment_rects(
        &self,
        dom: &DomTree,
        node: NodeId,
        include_scroll: bool,
    ) -> Vec<(Rect, Option<Transform2D>)> {
        let Some(ifc_box_id) = self.box_with_lines_of(dom, node) else {
            return Vec::new();
        };
        let ifc_box = self.tree().box_(ifc_box_id);
        let Some(ifc) = ifc_box.ifc.as_ref() else {
            return Vec::new();
        };

        let ancestors = |of: NodeId| std::iter::successors(Some(of), |&n| dom.flat_tree_parent(n));
        let is_self_or_descendant =
            |candidate: NodeId| -> bool { ancestors(candidate).any(|a| a == node) };

        // Content-box origin of the IFC (parley coordinates are relative to it).
        // Inside a multi-column container this stays in the *flow*'s continuous
        // space: a line box is mapped into the column that shows it one at a time
        // (an inline spanning a column break therefore reports one rect per
        // column — a line never straddles a break, because line tops are exactly
        // where the breaks are taken).
        let frame = self.multicol_frame(ifc_box_id, include_scroll);
        // The box the placed rects are measured from — the multicol flow, or the
        // IFC box itself — is also the box whose ancestor chain carries the
        // transform they are painted under.
        let anchor = frame.map_or(ifc_box_id, |(flow, _, _)| flow);
        let (base, transform) = self.absolute_frame(anchor, include_scroll);
        let offset = frame.map_or(Point::ZERO, |(_, _, offset)| offset);
        // TODO: a box that scrolls its own lines does not move them, here, in the
        // hit test and in paint alike, nor do they count as its overflow.
        let content_x =
            offset.x + ifc_box.final_layout.border.left + ifc_box.final_layout.padding.left;
        let content_y =
            offset.y + ifc_box.final_layout.border.top + ifc_box.final_layout.padding.top;
        let columns = frame.and_then(|(flow, _, _)| self.multicol_of_flow(flow));

        let place = |rect: Rect| -> Rect {
            let (x, y) = (rect.origin.x + content_x, rect.origin.y + content_y);
            let (x, y) = match columns {
                Some(mc) => crate::multicol::map_flow_point(mc, x, y),
                None => (x, y),
            };
            Rect::new(Point::new(base.x + x, base.y + y), rect.size)
        };

        let mut rects = Vec::new();
        for line in ifc.layout.lines() {
            let metrics = line.metrics();
            let mut line_rect: Option<Rect> = None;
            for item in line.items() {
                let owner = match &item {
                    parley::PositionedLayoutItem::GlyphRun(run) => run.style().brush.node(),
                    parley::PositionedLayoutItem::InlineBox(ibox) => {
                        let child = BoxId::from(taffy::NodeId::from(ibox.id));
                        self.tree().box_(child).dom_node
                    }
                };
                if !owner.is_some_and(is_self_or_descendant) {
                    continue;
                }
                let rect = inline_item_rect(metrics, &item);
                line_rect = Some(match line_rect {
                    Some(acc) => acc.union(&rect),
                    None => rect,
                });
            }
            if let Some(rect) = line_rect {
                rects.push((place(rect), transform));
            }
        }
        rects
    }

    /// The box whose lines the inline element `node` is laid out in.
    fn box_with_lines_of(&self, dom: &DomTree, node: NodeId) -> Option<BoxId> {
        if dom.node(node).data().kind() != NodeKind::Element {
            return None;
        }
        // The nearest ancestor with a box of its own.
        let mut around =
            std::iter::successors(dom.flat_tree_parent(node), |&n| dom.flat_tree_parent(n));
        let boxed = around.find_map(|a| self.tree().box_for_node(a))?;
        // In a mixed container the inline run lives in an *anonymous* IFC
        // box: the nearest boxed ancestor is the container, so look for
        // the anonymous descendant whose contributors include `node`.
        match self.tree().box_(boxed).ifc.as_ref() {
            Some(ifc) => ifc.contributors.contains(&node).then_some(boxed),
            None => self.anonymous_ifc_of(boxed, node),
        }
    }

    /// The anonymous descendant box whose IFC lists `node` as a contributor.
    /// Only anonymous boxes are descended into: a *boxed* descendant owning an
    /// IFC that contained `node` would be a nearer boxed ancestor of `node`, so
    /// the search would never have started here. A multicol container puts one
    /// extra anonymous box (its flow) between the container and the anonymous
    /// wrappers, which is why this recurses rather than scanning one level.
    fn anonymous_ifc_of(&self, box_id: BoxId, node: NodeId) -> Option<BoxId> {
        for &child in &self.tree().box_(box_id).children {
            let b = self.tree().box_(child);
            if b.dom_node.is_some() {
                continue;
            }
            if b.ifc
                .as_ref()
                .is_some_and(|ifc| ifc.contributors.contains(&node))
            {
                return Some(child);
            }
            if let Some(found) = self.anonymous_ifc_of(child, node) {
                return Some(found);
            }
        }
        None
    }

    /// The client (padding-box) size of a box; the root box reports the
    /// viewport (CSSOM-View `documentElement` special case). Single source
    /// for `client_box`, `scroll_size`, and scroll clamping.
    fn client_size(&self, box_id: BoxId) -> (f32, f32) {
        if Some(box_id) == self.tree().root() {
            let viewport = self.viewport();
            return (viewport.width, viewport.height);
        }
        let layout = &self.tree().box_(box_id).final_layout;
        (
            layout.size.width - layout.border.left - layout.border.right,
            layout.size.height - layout.border.top - layout.border.bottom,
        )
    }

    /// The size of `node`'s padding box, the root's included: what
    /// `clientWidth`/`clientHeight` report for an element that does not stand
    /// for the viewport (the root in quirks mode is one).
    #[must_use]
    pub fn padding_box_size(&self, node: NodeId) -> Option<(f32, f32)> {
        let box_id = self.tree().box_for_node(node)?;
        let layout = &self.tree().box_(box_id).final_layout;
        Some((
            layout.size.width - layout.border.left - layout.border.right,
            layout.size.height - layout.border.top - layout.border.bottom,
        ))
    }

    /// `clientLeft/Top/Width/Height`. The `documentElement` reports the
    /// viewport size (CSSOM-View special case).
    #[must_use]
    pub fn client_box(&self, node: NodeId) -> Option<ClientBox> {
        let box_id = self.tree().box_for_node(node)?;
        let (width, height) = self.client_size(box_id);
        let (left, top) = if Some(box_id) == self.tree().root() {
            (0.0, 0.0)
        } else {
            let layout = &self.tree().box_(box_id).final_layout;
            (layout.border.left, layout.border.top)
        };
        Some(ClientBox {
            left,
            top,
            width,
            height,
        })
    }

    /// The `offset*` family (CSSOM-View `offsetParent` algorithm, without
    /// the `td/th/table` special cases beyond positioned/body ancestors).
    ///
    /// An inline element is where its first fragment is and as large as all of
    /// them together. One without any, an empty `<span>` or a `<br>`, has no
    /// answer: where in the line it stands is not recorded.
    #[must_use]
    pub fn offset_box(&self, dom: &DomTree, node: NodeId) -> Option<OffsetBox> {
        let (own, width, height, position) = match self.tree().box_for_node(node) {
            Some(box_id) => {
                let layout_box = self.tree().box_(box_id);
                let size = layout_box.final_layout.size;
                let own = self.absolute_origin(box_id, false);
                (own, size.width, size.height, layout_box.position)
            }
            None => {
                let fragments = self.inline_fragment_rects(dom, node, false);
                let (&(first, _), rest) = fragments.split_first()?;
                let all = rest.iter().fold(first, |all, (rect, _)| all.union(rect));
                let size = all.size;
                (first.origin, size.width, size.height, Position::Static)
            }
        };

        let is_body = |n: NodeId| -> bool {
            dom.node(n)
                .as_element()
                .is_some_and(|el| el.is_html_element() && &*el.name.local == "body")
        };
        let is_root_or_body = |n: NodeId| -> bool {
            dom.node(n).as_element().is_some_and(|el| {
                el.is_html_element() && matches!(&*el.name.local, "html" | "body")
            })
        };

        // offsetParent is null for fixed elements, the root, and the body.
        let parent = if position == Position::Fixed || is_root_or_body(node) {
            None
        } else {
            let mut found = None;
            for a in dom.ancestors(node) {
                let Some(a_box) = self.tree().box_for_node(a) else {
                    continue;
                };
                let a_positioned = self.tree().box_(a_box).position != Position::Static;
                let a_is_table_cellish = dom.node(a).as_element().is_some_and(|el| {
                    el.is_html_element() && matches!(&*el.name.local, "td" | "th" | "table")
                });
                if a_positioned || a_is_table_cellish || is_root_or_body(a) {
                    found = Some(a);
                    break;
                }
            }
            found
        };

        let (left, top) = match parent {
            // A statically-positioned body as offsetParent reports offsets
            // relative to the initial containing block, *not* to its own padding
            // edge: the body's margin is included. CSSOM-View's offsetTop step 3
            // says otherwise, but every engine has this legacy carve-out (Blink:
            // `AdjustedPositionRelativeTo`), and WPT is written against it — with
            // the default `body { margin: 8px }`, a plain `<div>` in the body has
            // `offsetTop === 8`, not 0.
            Some(p) if is_body(p) && self.node_position(p) == Some(Position::Static) => {
                (own.x, own.y)
            }
            Some(p) => {
                let p_box = self.tree().box_for_node(p).expect("parent has a box");
                let p_origin = self.absolute_origin(p_box, false);
                let p_layout = &self.tree().box_(p_box).final_layout;
                // Relative to the offsetParent's padding edge.
                (
                    own.x - (p_origin.x + p_layout.border.left),
                    own.y - (p_origin.y + p_layout.border.top),
                )
            }
            None => (own.x, own.y),
        };

        Some(OffsetBox {
            parent,
            left,
            top,
            width,
            height,
        })
    }

    /// The content-box rect of `node`'s principal box in **element-local**
    /// coordinates: origin = `(paddingLeft, paddingTop)`, size shrunk by border
    /// and padding (clamped to ≥ 0). This matches `ResizeObserverEntry.contentRect`,
    /// whose `x`/`y` are the padding offsets (not viewport coordinates).
    /// The **viewport-space** origin of `node`'s content box, with document
    /// scroll applied — the point a nested browsing context's own `(0, 0)`
    /// sits at (ADR-0035 D8).
    ///
    /// Composed through `absolute_frame`, so a transformed or scrolled
    /// ancestor is accounted for: an input hit test crossing into a frame must
    /// land where the frame is actually painted, not where its untransformed
    /// box would be.
    #[must_use]
    pub fn absolute_content_origin(&self, node: NodeId) -> Option<Point> {
        let box_id = self.tree().box_for_node(node)?;
        let (origin, _) = self.absolute_frame(box_id, /* include_scroll */ true);
        let layout = &self.tree().box_(box_id).final_layout;
        Some(Point::new(
            origin.x + layout.border.left + layout.padding.left,
            origin.y + layout.border.top + layout.padding.top,
        ))
    }

    #[must_use]
    pub fn content_box(&self, node: NodeId) -> Option<Rect> {
        let box_id = self.tree().box_for_node(node)?;
        let layout = &self.tree().box_(box_id).final_layout;
        let width = (layout.size.width
            - layout.border.left
            - layout.border.right
            - layout.padding.left
            - layout.padding.right)
            .max(0.0);
        let height = (layout.size.height
            - layout.border.top
            - layout.border.bottom
            - layout.padding.top
            - layout.padding.bottom)
            .max(0.0);
        Some(Rect::from_xywh(
            layout.padding.left,
            layout.padding.top,
            width,
            height,
        ))
    }

    /// `scrollWidth`/`scrollHeight`: the scrollable-overflow extent, floored
    /// by the padding box. The `documentElement` is floored by the viewport.
    ///
    /// Only the logical-end edge of each axis contributes — the logical-start
    /// edge's negative excess (e.g. from `align-items: center` overflowing a
    /// flex container's cross-start) is unreachable by scrolling and must not
    /// inflate the result (`crate::overflow`'s doc comment and
    /// `logical_end_is_positive`). Which physical edge is the end depends on
    /// `direction` and, for a flex main axis, `flex-direction`'s `-reverse`
    /// variants.
    #[must_use]
    pub fn scroll_size(&self, node: NodeId) -> Option<(f32, f32)> {
        let box_id = self.tree().box_for_node(node)?;
        let (client_w, client_h) = self.client_size(box_id);
        let b = self.tree().box_(box_id);
        let border = b.final_layout.border;
        let size = b.final_layout.size;
        let overflow = b.scrollable_overflow;
        let (x_end_positive, y_end_positive) = crate::overflow::logical_end_is_positive(&b.style);
        let width = if x_end_positive {
            overflow.max_x() - border.left
        } else {
            (size.width - border.right) - overflow.min_x()
        };
        let height = if y_end_positive {
            overflow.max_y() - border.top
        } else {
            (size.height - border.bottom) - overflow.min_y()
        };
        Some((width.max(client_w), height.max(client_h)))
    }

    /// Used box values for resolved `getComputedStyle` properties.
    #[must_use]
    pub fn used_box_values(&self, node: NodeId) -> Option<UsedBoxValues> {
        let box_id = self.tree().box_for_node(node)?;
        let b = self.tree().box_(box_id);
        let layout = &b.final_layout;

        // The padding box of the containing block, and its origin in the parent
        // box — which is the containing block, or holds the lines of it.
        let (parent_padding_box, parent_padding_origin) = match (b.containing_inline, b.parent) {
            (Some(inline), _) => {
                let area = inline.area;
                (
                    (area.size.width, area.size.height),
                    (area.origin.x, area.origin.y),
                )
            }
            (None, Some(root)) if b.in_initial_block => {
                let viewport = self.viewport();
                let location = self.tree().box_(root).final_layout.location;
                (
                    (viewport.width, viewport.height),
                    (-location.x, -location.y),
                )
            }
            (None, Some(p)) => {
                let pl = &self.tree().box_(p).final_layout;
                (
                    (
                        pl.size.width - pl.border.left - pl.border.right,
                        pl.size.height - pl.border.top - pl.border.bottom,
                    ),
                    (pl.border.left, pl.border.top),
                )
            }
            (None, None) => {
                let viewport = self.viewport();
                ((viewport.width, viewport.height), (0.0, 0.0))
            }
        };

        let margin = layout.margin;
        let left = layout.location.x - parent_padding_origin.0 - margin.left;
        let top = layout.location.y - parent_padding_origin.1 - margin.top;
        let right = parent_padding_box.0
            - (layout.location.x - parent_padding_origin.0 + layout.size.width + margin.right);
        let bottom = parent_padding_box.1
            - (layout.location.y - parent_padding_origin.1 + layout.size.height + margin.bottom);

        // The containing block for a *relative*/*sticky* box's percentages is the
        // parent's **content** box, while an absolutely-positioned box resolves
        // against its **padding** box (CSS Position §3; WPT's
        // `getComputedStyle-insets-*` pins both).
        let parent_content_box = match b.parent {
            Some(p) => {
                let pl = &self.tree().box_(p).final_layout;
                (
                    (pl.size.width
                        - pl.border.left
                        - pl.border.right
                        - pl.padding.left
                        - pl.padding.right)
                        .max(0.0),
                    (pl.size.height
                        - pl.border.top
                        - pl.border.bottom
                        - pl.padding.top
                        - pl.padding.bottom)
                        .max(0.0),
                )
            }
            None => parent_padding_box,
        };
        let inset = used_insets(
            b.position,
            &b.style.inset,
            &b.style.size,
            parent_content_box,
            parent_padding_box,
            [top, right, bottom, left],
        );

        Some(UsedBoxValues {
            width: layout.size.width
                - layout.border.left
                - layout.border.right
                - layout.padding.left
                - layout.padding.right,
            height: layout.size.height
                - layout.border.top
                - layout.border.bottom
                - layout.padding.top
                - layout.padding.bottom,
            margin: [margin.top, margin.right, margin.bottom, margin.left],
            padding: [
                layout.padding.top,
                layout.padding.right,
                layout.padding.bottom,
                layout.padding.left,
            ],
            inset,
            position: b.position,
        })
    }

    // === Hit testing ===

    /// `document.elementFromPoint(x, y)` (viewport CSS px).
    #[must_use]
    pub fn element_from_point(&self, dom: &DomTree, x: f32, y: f32) -> Option<NodeId> {
        self.elements_from_point(dom, x, y).into_iter().next()
    }

    /// `document.elementsFromPoint(x, y)`: hit elements in approximate paint
    /// order (topmost first), ending with the document element. Boxes with
    /// `pointer-events: none` are transparent to the test — the point falls
    /// through to whatever is behind them. Doesn't descend into iframes
    /// (ADR-0006 §6).
    #[must_use]
    pub fn elements_from_point(&self, dom: &DomTree, x: f32, y: f32) -> Vec<NodeId> {
        let viewport = self.viewport();
        if x < 0.0 || y < 0.0 || x >= viewport.width || y >= viewport.height {
            return Vec::new();
        }
        let Some(root) = self.tree().root() else {
            return Vec::new();
        };
        let vp = self.viewport_scroll();
        let root_layout = self.tree().box_(root).final_layout;
        let pt = Point::new(
            x + vp.x - root_layout.location.x,
            y + vp.y - root_layout.location.y,
        );

        let mut hits = Vec::new();
        // What is in an element of the top layer, but laid out against the viewport,
        // is not in its box.
        let mut hoisted: HashMap<BoxId, Vec<BoxId>> = HashMap::new();
        for &child in &self.tree().box_(root).children {
            if let Some(layer) = self.tree().top_layer_box_of(child).filter(|&l| l != child) {
                hoisted.entry(layer).or_default().push(child);
            }
        }
        for &layer in self.tree().top_layer().iter().rev() {
            let mut above = hoisted.remove(&layer).unwrap_or_default();
            above.sort_by_key(|&child| (self.tree().box_(child).z_index, child.index()));
            for child in above.into_iter().rev().chain([layer]) {
                let child_pt = self.point_in_child(root, child, pt);
                self.hit_box(dom, child, child_pt, &mut hits);
            }
        }
        self.hit_box(dom, root, pt, &mut hits);
        // The pointer goes through all that a modal dialog blocks, which is
        // below it.
        hits.retain(|&node| !dom.is_inert(node));

        // Always report the document element last.
        if let Some(root_node) = self.tree().box_(root).dom_node
            && hits.last() != Some(&root_node)
        {
            hits.push(root_node);
        }
        hits
    }

    /// The nearest DOM element enclosing `box_id`'s content: the box's own node,
    /// or — for an anonymous box, which has none — the node of its nearest
    /// non-anonymous ancestor box.
    fn containing_element(&self, box_id: BoxId) -> Option<NodeId> {
        let mut current = Some(box_id);
        while let Some(id) = current {
            let b = self.tree().box_(id);
            if b.dom_node.is_some() {
                return b.dom_node;
            }
            current = b.parent;
        }
        None
    }

    /// `pt`, which is relative to the border box of `parent`, relative to that of
    /// its child.
    fn point_in_child(&self, parent: BoxId, child: BoxId, pt: Point) -> Point {
        let mut scroll = self.box_scroll_offset(parent);
        // A point in the root box has the scroll of the document in it, which
        // such a child does not follow.
        if self.tree().is_fixed_to_viewport(child) {
            let vp = self.viewport_scroll();
            scroll = Point::new(scroll.x - vp.x, scroll.y - vp.y);
        }
        let location = self.tree().box_(child).final_layout.location;
        Point::new(pt.x + scroll.x - location.x, pt.y + scroll.y - location.y)
    }

    /// Recursive hit test. `pt` is relative to `box_id`'s border-box origin.
    fn hit_box(&self, dom: &DomTree, box_id: BoxId, pt: Point, out: &mut Vec<NodeId>) {
        let b = self.tree().box_(box_id);

        // A transformed box paints itself and its whole subtree through its
        // matrix, so the probe comes back through the inverse before anything is
        // compared against this box's own (untransformed) geometry — the same
        // shape, and the same place, as the multicol arm below inverts paint's
        // column mapping. The cached matrix is already box-local, which is the
        // space `pt` is in. A singular matrix (`scale(0)`) collapses the box to
        // a line: nothing in it is hit-testable, as in every browser.
        let pt = match b.transform {
            None => pt,
            Some(matrix) => match matrix.inverse() {
                Some(inverse) => inverse.apply(pt),
                None => return,
            },
        };

        let size = b.final_layout.size;
        let contains = pt.x >= 0.0 && pt.x < size.width && pt.y >= 0.0 && pt.y < size.height;

        let clips = b.style.overflow.x != taffy::Overflow::Visible
            || b.style.overflow.y != taffy::Overflow::Visible;
        // Overflow clips at the *padding* edge, so a point inside the border
        // strip hits this box but must not reach its clipped children.
        let border = b.final_layout.border;
        let within_clip = pt.x >= border.left
            && pt.x < size.width - border.right
            && pt.y >= border.top
            && pt.y < size.height - border.bottom;
        // Children that paint below this box's own text, to be asked after it.
        let mut below_text = Vec::new();
        // A multicol root shows its flow through per-column clipped views:
        // descend into the column the point falls in, in the flow's own
        // coordinate space (ADR-0016). A point in a column gap hits the
        // container but reaches no content.
        if let Some(mc) = b.multicol.as_deref() {
            if !clips || within_clip {
                let flow_location = self.tree().box_(mc.flow()).final_layout.location;
                let local = Point::new(pt.x - flow_location.x, pt.y - flow_location.y);
                if let Some((x, y)) = crate::multicol::unmap_content_point(mc, local.x, local.y) {
                    self.hit_box(dom, mc.flow(), Point::new(x, y), out);
                }
            }
        } else if !clips || within_clip {
            // Children in top-to-bottom paint order: positioned z ≥ 0 above
            // in-flow above positioned z < 0; later siblings above earlier.
            // The top layer has been asked before.
            let is_root = b.parent.is_none();
            let mut ordered: Vec<(i32, i32, usize, BoxId)> = b
                .children
                .iter()
                .enumerate()
                .filter(|&(_, &child)| !is_root || self.tree().top_layer_box_of(child).is_none())
                .map(|(idx, &child)| {
                    let cb = self.tree().box_(child);
                    let positioned = cb.position != Position::Static;
                    let priority = if positioned && cb.z_index >= 0 {
                        2
                    } else if positioned {
                        0
                    } else {
                        1
                    };
                    (priority, cb.z_index, idx, child)
                })
                .collect();
            ordered.sort_by_key(|entry| std::cmp::Reverse((entry.0, entry.1, entry.2)));

            // All hitting siblings contribute (elementsFromPoint reports the
            // full stack, not just the topmost branch), in paint order.
            for (priority, _, _, child) in ordered {
                let child_pt = self.point_in_child(box_id, child, pt);
                if priority == 0 {
                    below_text.push((child, child_pt));
                } else {
                    self.hit_box(dom, child, child_pt, out);
                }
            }
        }

        if contains {
            // A hit inside an IFC attributes text runs to their span.
            if out.is_empty()
                && let Some(ifc) = b.ifc.as_ref()
            {
                // The element the IFC belongs to. An anonymous block (the wrapper
                // for inline runs beside block siblings, and every flex/grid item's
                // text) has no `dom_node` of its own, so it borrows its nearest
                // non-anonymous ancestor's. Comparing against `b.dom_node` directly
                // made both the guard below and the ancestor-walk terminator
                // degenerate for anonymous boxes: the guard collapsed to
                // `brush_node != brush_node` and skipped attribution entirely.
                let ifc_element = self.containing_element(box_id);
                let content_pt = Point::new(
                    pt.x - b.final_layout.border.left - b.final_layout.padding.left,
                    pt.y - b.final_layout.border.top - b.final_layout.padding.top,
                );
                'lines: for line in ifc.layout.lines() {
                    let metrics = line.metrics();
                    let line_top = metrics.content_block_min_coord;
                    let line_bottom = metrics.content_block_max_coord;
                    if content_pt.y < line_top || content_pt.y >= line_bottom {
                        continue;
                    }
                    for item in line.items() {
                        if let parley::PositionedLayoutItem::GlyphRun(run) = item
                            && content_pt.x >= run.offset()
                            && content_pt.x < run.offset() + run.advance()
                            && let Some(brush_node) = run.style().brush.node()
                            && Some(brush_node) != ifc_element
                        {
                            // Push the span and its element ancestors up to
                            // (excluding) the IFC's element, which the enclosing
                            // frames push themselves.
                            let mut chain = vec![brush_node];
                            for a in dom.ancestors(brush_node) {
                                if Some(a) == ifc_element {
                                    break;
                                }
                                if dom.node(a).data().kind() == NodeKind::Element {
                                    chain.push(a);
                                }
                            }
                            out.extend(chain);
                            break 'lines;
                        }
                    }
                }
            }
        }

        for (child, child_pt) in below_text {
            self.hit_box(dom, child, child_pt, out);
        }

        if contains {
            // A `::before`/`::after` box lies inside its owner's principal box,
            // which reports the hit itself. There are two exceptions. One generated
            // by an *inline* element, which has no principal box to report for it.
            // And a list marker: an
            // outside marker sits *beyond* the item's border box, so the item's
            // own box never contains the point and the marker has to report it
            // (CSS-UI: the marker is part of the list item for hit-testing). The
            // dedup guard covers the overlap case — an item with enough
            // `padding-left` to swallow its own marker.
            let reports_hit = match b.pseudo {
                // A backdrop is that of the element, and all it can be hit by.
                None | Some(PseudoBox::Marker | PseudoBox::Backdrop) => true,
                Some(PseudoBox::Before | PseudoBox::After) => b
                    .dom_node
                    .is_some_and(|owner| self.tree().box_for_node(owner).is_none()),
            };
            // `pointer-events: none` makes the box transparent to hit testing:
            // the point falls through to whatever is behind it. Descendants are
            // *not* excluded — the property is inherited, so a child that sets
            // `pointer-events: auto` back is hit normally, and the recursion
            // above has already visited them.
            if let Some(node) = b.dom_node
                && reports_hit
                && !b.pointer_events_none
                && dom.node(node).data().kind() == NodeKind::Element
                && out.last() != Some(&node)
            {
                out.push(node);
            }
        }
    }

    // === Scroll offsets ===

    /// The clamped scroll offset of `node` (0,0 for non-scroll-containers).
    #[must_use]
    pub fn scroll_offset(&self, node: NodeId) -> Point {
        match self.tree().box_for_node(node) {
            Some(box_id) => self.box_scroll_offset(box_id),
            None => Point::ZERO,
        }
    }

    fn box_scroll_offset(&self, box_id: BoxId) -> Point {
        let Some(node) = self.tree().box_(box_id).dom_node else {
            return Point::ZERO;
        };
        let Some(&stored) = self.scroll.offsets.get(&node) else {
            return Point::ZERO;
        };
        let (max_x, max_y) = self.max_scroll(box_id);
        Point::new(stored.x.clamp(0.0, max_x), stored.y.clamp(0.0, max_y))
    }

    /// Max scroll offsets per axis (0 for non-scroll-container axes).
    fn max_scroll(&self, box_id: BoxId) -> (f32, f32) {
        let b = self.tree().box_(box_id);
        let node = match b.dom_node {
            Some(n) => n,
            None => return (0.0, 0.0),
        };
        let Some((scroll_w, scroll_h)) = self.scroll_size(node) else {
            return (0.0, 0.0);
        };
        let (client_w, client_h) = self.client_size(box_id);
        let max_x = if b.style.overflow.x.is_scroll_container() {
            (scroll_w - client_w).max(0.0)
        } else {
            0.0
        };
        let max_y = if b.style.overflow.y.is_scroll_container() {
            (scroll_h - client_h).max(0.0)
        } else {
            0.0
        };
        (max_x, max_y)
    }

    /// Sets `node`'s scroll offset (clamped). The caller queues a `scroll`
    /// event iff `changed`.
    pub fn set_scroll_offset(&mut self, node: NodeId, x: f32, y: f32) -> ScrollResult {
        let Some(box_id) = self.tree().box_for_node(node) else {
            return ScrollResult {
                x: 0.0,
                y: 0.0,
                changed: false,
            };
        };
        let before = self.box_scroll_offset(box_id);
        let (max_x, max_y) = self.max_scroll(box_id);
        let clamped = Point::new(x.clamp(0.0, max_x), y.clamp(0.0, max_y));
        self.scroll.offsets.insert(node, clamped);
        let changed = clamped != before;
        if changed {
            self.scroll.note_element_changed();
        }
        ScrollResult {
            x: clamped.x,
            y: clamped.y,
            changed,
        }
    }

    /// The clamped viewport (document) scroll offset.
    #[must_use]
    pub fn viewport_scroll(&self) -> Point {
        let (max_x, max_y) = self.max_viewport_scroll();
        Point::new(
            self.scroll.viewport.x.clamp(0.0, max_x),
            self.scroll.viewport.y.clamp(0.0, max_y),
        )
    }

    /// Far edge of the document's scrolling area, in viewport coordinates.
    ///
    /// The root's `scrollable_overflow` is seeded with its *padding* box (CSS
    /// Overflow §3.2), so it alone would drop a border on the root. The document
    /// scrolling area is bounded by the root's border box, hence the union here.
    #[must_use]
    pub fn document_content_extent(&self) -> (f32, f32) {
        let Some(root) = self.tree().root() else {
            return (0.0, 0.0);
        };
        let root_box = self.tree().box_(root);
        let layout = &root_box.final_layout;
        let border_box = Rect::from_xywh(0.0, 0.0, layout.size.width, layout.size.height);
        let extent = root_box.scrollable_overflow.union(&border_box);
        (
            extent.max_x() + layout.location.x,
            extent.max_y() + layout.location.y,
        )
    }

    fn max_viewport_scroll(&self) -> (f32, f32) {
        let viewport = self.viewport();
        // No `overflow` pins this. The viewport is always a scroll container
        // (a `visible` root means `auto`, `clip` means `hidden`), and CSS
        // Overflow lets script scroll a `hidden` one. Only the user is
        // stopped, in [`Self::scroll_viewport_by_user`].
        let (content_x, content_y) = self.document_content_extent();
        (
            (content_x - viewport.width).max(0.0),
            (content_y - viewport.height).max(0.0),
        )
    }

    /// Scrolls the viewport by a *user* gesture (a wheel), which a viewport
    /// whose propagated `overflow` is `hidden` refuses on that axis.
    pub fn scroll_viewport_by_user(&mut self, dx: f32, dy: f32) -> ScrollResult {
        let (user_x, user_y) = self.viewport_user_scrollable;
        let offset = self.viewport_scroll();
        let x = if user_x { offset.x + dx } else { offset.x };
        let y = if user_y { offset.y + dy } else { offset.y };
        self.set_viewport_scroll(x, y)
    }

    /// Sets the viewport scroll (clamped); `window.scrollTo` and
    /// `documentElement.scrollTop` route here.
    pub fn set_viewport_scroll(&mut self, x: f32, y: f32) -> ScrollResult {
        let before = self.viewport_scroll();
        let (max_x, max_y) = self.max_viewport_scroll();
        let clamped = Point::new(x.clamp(0.0, max_x), y.clamp(0.0, max_y));
        self.scroll.viewport = clamped;
        let changed = clamped != before;
        if changed {
            self.scroll.note_document_changed();
        }
        ScrollResult {
            x: clamped.x,
            y: clamped.y,
            changed,
        }
    }

    /// The computed `position` of `node`'s box, if it generates one.
    #[must_use]
    pub fn node_position(&self, node: NodeId) -> Option<Position> {
        self.tree()
            .box_for_node(node)
            .map(|b| self.tree().box_(b).position)
    }

    // === scrollParent ===

    /// Whether `node`'s own principal box is a scroll container on either axis.
    ///
    /// [`Self::scroll_parent`] answers a strictly *ancestor* question (it is
    /// `Element.scrollParent()`), so anything routing input to "the scroller
    /// under the pointer" has to ask this about the hit element first — a
    /// scrollable `<div>` whose children are all text nodes is the element
    /// `elements_from_point` returns, and is its own scroller.
    ///
    /// The root box is excluded: document scrolling goes through
    /// [`Self::set_viewport_scroll`], not through an element offset.
    #[must_use]
    pub fn is_scroll_container(&self, node: NodeId) -> bool {
        let Some(box_id) = self.tree().box_for_node(node) else {
            return false;
        };
        if self.tree().root() == Some(box_id) {
            return false;
        }
        let b = self.tree().box_(box_id);
        b.style.overflow.x.is_scroll_container() || b.style.overflow.y.is_scroll_container()
    }

    /// `Element.scrollParent()` (CSSOM-View, draft): the nearest ancestor
    /// along the containing-block chain that is a scroll container.
    ///
    /// The walk itself needs no bespoke containing-block logic: out-of-flow
    /// boxes (`position: absolute`/`fixed`) are already re-parented onto
    /// their resolved containing block by `hoist_out_of_flow` before the
    /// first layout (`positioning::containing_block`), so the plain
    /// box-tree `parent` chain used below *is* the containing-block chain,
    /// for in-flow and out-of-flow boxes alike — including the flat tree,
    /// since the box tree is built from `flat_tree_children`. An inline element
    /// starts at the box that its lines are in, which may scroll them itself.
    #[must_use]
    pub fn scroll_parent(&self, dom: &DomTree, element: NodeId) -> ScrollParent {
        let Some(root) = self.tree().root() else {
            return ScrollParent::None;
        };
        let mut ancestor = match self.tree().box_for_node(element) {
            Some(own) if own == root || self.tree().is_fixed_to_viewport(own) => {
                return ScrollParent::None;
            }
            Some(own) => self.tree().box_(own).parent,
            None => self.box_with_lines_of(dom, element),
        };
        loop {
            let Some(current) = ancestor else {
                return ScrollParent::None;
            };
            if current == root {
                return ScrollParent::DocumentScrollingElement;
            }
            let b = self.tree().box_(current);
            let is_container = b.style.overflow.x.is_scroll_container()
                || b.style.overflow.y.is_scroll_container();
            if is_container
                && let Some(node) = b.dom_node
                && is_shadow_reachable(dom, node, element)
            {
                return ScrollParent::Element(node);
            }
            if self.tree().is_fixed_to_viewport(current) {
                return ScrollParent::None;
            }
            ancestor = self.tree().box_(current).parent;
        }
    }
}

/// What one item of a line contributes to the fragment of an inline element
/// around it, relative to the content box of its formatting context. The single
/// definition `getClientRects` and paint (the background of an inline element)
/// both build a fragment from.
#[must_use]
pub fn inline_item_rect(
    line: &parley::LineMetrics,
    item: &parley::PositionedLayoutItem<'_, TextBrush>,
) -> Rect {
    match item {
        // The line's typographic content extent (ascent + descent, inline boxes
        // included), not the line box: leading is not part of an inline's
        // fragment.
        parley::PositionedLayoutItem::GlyphRun(run) => Rect::from_xywh(
            run.offset(),
            line.content_block_min_coord,
            run.advance(),
            line.content_block_max_coord - line.content_block_min_coord,
        ),
        parley::PositionedLayoutItem::InlineBox(ibox) => {
            Rect::from_xywh(ibox.x, ibox.y, ibox.width, ibox.height)
        }
    }
}

/// `rect` mapped through `transform`, or `rect` itself when there is none. The
/// result is the axis-aligned bounding box of the mapped quad — a `DOMRect`
/// cannot be anything else.
fn map_rect(rect: Rect, transform: Option<Transform2D>) -> Rect {
    transform.map_or(rect, |t| t.map_rect(rect))
}

/// Whether `candidate` is reachable from `element` by walking DOM parents and
/// shadow-host boundaries only, never through slot assignment — i.e. lies on
/// `element`'s own tree or one of its ancestor shadow trees (the DOM
/// "shadow-including ancestor" relation). `scrollParent`'s containing-block
/// walk runs over the *flat* tree, which can step from light-DOM content into
/// a shadow tree via slot assignment; a candidate only reachable that way is
/// invisible to `element` regardless of the shadow root's mode, matching WPT
/// `scrollParent-shadow-tree.html` (both `open` and `closed` components hide
/// their internal scroll container from slotted light-DOM content there).
fn is_shadow_reachable(dom: &DomTree, candidate: NodeId, element: NodeId) -> bool {
    let mut current = element;
    loop {
        if current == candidate {
            return true;
        }
        if let Some(parent) = dom.ancestors(current).next() {
            current = parent;
        } else if let Some(host) = dom.shadow_host(current) {
            current = host;
        } else {
            return false;
        }
    }
}
