//! Inline-content painting: glyph runs, text color, and decorations
//! (ADR-0007 D1/D3). Parley coordinates are relative to the IFC content box,
//! so glyph positions are shifted by the box's border + padding, matching
//! `layout::geometry`.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use oxidepage_base::{NodeId, Point, Rect};
use oxidepage_dom::DomTree;
use oxidepage_layout::{
    BoxId, IfcData, InlineOwner, LayoutBox, LayoutEngine, TextBrush, computed_style,
    inline_item_rect,
};
use servo_arc::Arc as ServoArc;
use style::computed_values::position::T as Position;
use style::properties::ComputedValues;
use style::values::computed::text::TextDecorationLength;
use style::values::computed::{Length, LengthPercentageOrAuto};
use style::values::specified::text::TextDecorationLine;

use crate::background;
use crate::builder::PaintBuilder;
use crate::convert;
use crate::display_list::{
    BorderRadii, Brush, Color, DisplayItem, FontId, FontResource, PlacedGlyphs, PositionedGlyph,
    TextClip,
};

/// Which slice of an IFC to paint. CSS 2.1 Appendix E paints in-flow inline
/// content (step 5) *before* positioned descendants (steps 6–8), and a
/// `position: relative` inline element is a positioned descendant — its text
/// therefore sits above an absolutely positioned sibling, not under it. Sites
/// rely on this: mgid.com underlines its section headings with an absolutely
/// positioned `::before` bar and keeps the words readable by wrapping them in a
/// relative `<span>`.
///
/// The IFC is one parley layout, so the two slices are separated by the owning
/// node of each glyph run rather than by box.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlinePhase {
    /// Text (and atomic inline boxes) not inside a positioned inline element.
    InFlow,
    /// Text inside a positioned inline element.
    Positioned,
}

/// Paints the inline formatting context of `box_id`, if any. Emits a
/// [`DisplayItem::GlyphRun`] per shaped run plus underline/strikethrough
/// fills, and recurses into atomic inline boxes at their IFC positions.
pub(crate) fn paint_ifc(
    builder: &mut PaintBuilder<'_>,
    box_id: BoxId,
    abs_origin: Point,
    phase: InlinePhase,
) {
    // `engine`/`dom` borrow the underlying objects for the builder's whole
    // life, so they can be read while `builder` is mutated below.
    let engine = builder.engine();
    let dom = builder.dom();
    let tree = engine.tree();
    let b = tree.box_(box_id);
    let Some(ifc) = b.ifc.as_ref() else {
        return;
    };

    let content_origin = content_origin(b, abs_origin);
    let ifc_node = ifc_element(tree, box_id);
    let root_style = root_style(builder, box_id);
    let mut positioned_owner = PositionedOwnerCache::default();

    let mut backgrounds = inline_text_backgrounds(
        builder,
        ifc,
        content_origin,
        ifc_node,
        phase,
        &mut positioned_owner,
    )
    .into_iter()
    .peekable();

    let stacked = stacked_boxes(tree, b, ifc);
    if phase == InlinePhase::InFlow {
        for &(_, child) in stacked.iter().filter(|(z_index, _)| *z_index < 0) {
            builder.paint_inline_box(child);
        }
    }

    let items = ifc.layout.lines().flat_map(|line| line.items());
    for (ordinal, item) in items.enumerate() {
        // Before the phase check: the first item of an in-flow element can
        // itself be a positioned one.
        while let Some(background) = backgrounds.next_if(|b| b.before_item == ordinal) {
            background.paint(builder);
        }
        match item {
            parley::PositionedLayoutItem::GlyphRun(glyph_run) => {
                let owner = glyph_run.style().brush.owner();
                let in_positioned_inline = owner.is_some_and(|owner| {
                    positioned_owner.is_inside_positioned_inline(dom, owner, ifc_node)
                });
                let run_phase = if in_positioned_inline {
                    InlinePhase::Positioned
                } else {
                    InlinePhase::InFlow
                };
                if run_phase != phase {
                    continue;
                }
                paint_glyph_run(
                    builder,
                    dom,
                    &ifc.text,
                    content_origin,
                    &glyph_run,
                    root_style.as_ref(),
                );
            }
            parley::PositionedLayoutItem::InlineBox(ibox) => {
                // An atomic inline is a box of its own carrying its
                // `position` into the stacking order. It paints in the
                // phase of its innermost positioned-inline ancestor
                // (self-inclusive, like a glyph run's owner): an <img>
                // inside a `position: relative` span is a positioned
                // descendant and must stack with that span's text, not
                // with the in-flow content (CSS 2.1 Appendix E).
                let child = BoxId::from(taffy::NodeId::from(ibox.id));
                if has_z_index(tree.box_(child)) {
                    continue; // one of `stacked`
                }
                let in_positioned_inline = box_owner(tree.box_(child)).is_some_and(|owner| {
                    positioned_owner.is_inside_positioned_inline(dom, owner, ifc_node)
                });
                let box_phase = if in_positioned_inline {
                    InlinePhase::Positioned
                } else {
                    InlinePhase::InFlow
                };
                if box_phase != phase {
                    continue;
                }
                builder.paint_inline_box(child);
            }
        }
    }

    if phase == InlinePhase::Positioned {
        for &(_, child) in stacked.iter().filter(|(z_index, _)| *z_index > 0) {
            builder.paint_inline_box(child);
        }
    }
}

/// Whether a `z-index` takes the box out of its place in the text: below the
/// in-flow content or above the positioned (CSS 2.1 Appendix E, steps 3 and 9).
fn has_z_index(b: &LayoutBox) -> bool {
    b.position != Position::Static && b.z_index != 0
}

/// The boxes of an IFC that have a `z-index`, bottom to top. Equal ones stay in
/// the order of the text.
fn stacked_boxes(
    tree: &oxidepage_layout::LayoutTree,
    b: &LayoutBox,
    ifc: &IfcData,
) -> Vec<(i32, BoxId)> {
    if b.children.is_empty() && b.hoisted_children.is_empty() {
        return Vec::new(); // nothing but text, as most are
    }
    let items = ifc.layout.lines().flat_map(|line| line.items());
    let mut stacked: Vec<(i32, BoxId)> = items
        .filter_map(|item| match item {
            parley::PositionedLayoutItem::InlineBox(ibox) => {
                let child = BoxId::from(taffy::NodeId::from(ibox.id));
                let b = tree.box_(child);
                has_z_index(b).then_some((b.z_index, child))
            }
            parley::PositionedLayoutItem::GlyphRun(_) => None,
        })
        .collect();
    stacked.sort_by_key(|(z_index, _)| *z_index);
    stacked
}

/// Whether `box_id`'s own inline formatting context emits any content in the
/// [`InlinePhase::Positioned`] slice — a glyph run or atomic inline box whose
/// owner sits inside a positioned inline element. The paint builder uses this
/// to skip the positioned-inline paint pass over subtrees that have none (the
/// common case), instead of re-walking every in-flow IFC for nothing.
pub(crate) fn ifc_has_positioned_inline(
    engine: &LayoutEngine,
    dom: &DomTree,
    box_id: BoxId,
) -> bool {
    let tree = engine.tree();
    let b = tree.box_(box_id);
    let Some(ifc) = b.ifc.as_ref() else {
        return false;
    };
    let ifc_node = ifc_element(tree, box_id);
    let mut positioned_owner = PositionedOwnerCache::default();
    for line in ifc.layout.lines() {
        for item in line.items() {
            let owner = match item {
                parley::PositionedLayoutItem::GlyphRun(run) => run.style().brush.owner(),
                parley::PositionedLayoutItem::InlineBox(ibox) => {
                    box_owner(tree.box_(BoxId::from(taffy::NodeId::from(ibox.id))))
                }
            };
            if owner.is_some_and(|owner| {
                positioned_owner.is_inside_positioned_inline(dom, owner, ifc_node)
            }) {
                return true;
            }
        }
    }
    false
}

/// The element or pseudo-element a box was generated for.
fn box_owner(b: &LayoutBox) -> Option<InlineOwner> {
    Some(InlineOwner {
        node: b.dom_node?,
        pseudo: b.pseudo,
    })
}

/// The nearest DOM element enclosing an IFC box's content: its own node, or —
/// for an anonymous box, which has none — the node of its nearest boxed
/// ancestor. The `InlinePhase` split walks *up* from a glyph run's owner and
/// must stop here; `b.dom_node` (`None` on an anonymous box: the wrapper for an
/// inline run beside block siblings, and a multicol container's flow) would let
/// the walk run all the way to the document root, so any `<span>` under any
/// positioned ancestor would be mis-flagged as positioned-inline and painted in
/// the wrong phase. Mirrors `layout::geometry`'s `containing_element`.
fn ifc_element(tree: &oxidepage_layout::LayoutTree, box_id: BoxId) -> Option<NodeId> {
    let mut current = Some(box_id);
    while let Some(id) = current {
        let b = tree.box_(id);
        if b.dom_node.is_some() {
            return b.dom_node;
        }
        current = b.parent;
    }
    None
}

/// Memoizes "does this text node sit inside a positioned inline element (below
/// the IFC root)?" — the answer is the same for every run of a given node, and
/// an IFC can hold many runs.
#[derive(Default)]
struct PositionedOwnerCache {
    answers: HashMap<InlineOwner, bool>,
}

impl PositionedOwnerCache {
    /// The phase an inline element or pseudo-element paints in.
    fn phase_of(
        &mut self,
        dom: &DomTree,
        owner: InlineOwner,
        ifc_node: Option<NodeId>,
    ) -> InlinePhase {
        if self.is_inside_positioned_inline(dom, owner, ifc_node) {
            InlinePhase::Positioned
        } else {
            InlinePhase::InFlow
        }
    }

    fn is_inside_positioned_inline(
        &mut self,
        dom: &DomTree,
        owner: InlineOwner,
        ifc_node: Option<NodeId>,
    ) -> bool {
        if let Some(cached) = self.answers.get(&owner) {
            return *cached;
        }
        let is_positioned =
            |style: ServoArc<ComputedValues>| *style.get_box().get_position() != Position::Static;
        // A pseudo-element is inside its element, even where that is the IFC's.
        let mut answer = owner.pseudo.is_some()
            && computed_style(dom, owner.node, owner.pseudo).is_some_and(is_positioned);
        let mut current = (!answer).then_some(owner.node);
        while let Some(id) = current {
            if Some(id) == ifc_node {
                break;
            }
            if dom.primary_style(id).is_some_and(is_positioned) {
                answer = true;
                break;
            }
            current = dom.flat_tree_parent(id);
        }
        self.answers.insert(owner, answer);
        answer
    }
}

/// The style of the text directly inside `box_id`'s IFC: the box's own or, for
/// an anonymous box — an inline run beside block siblings, a multicol flow —
/// that of the element around it, which is what its text inherits from.
fn root_style(builder: &PaintBuilder<'_>, box_id: BoxId) -> Option<ServoArc<ComputedValues>> {
    let tree = builder.engine().tree();
    let b = tree.box_(box_id);
    builder
        .style_for(b.dom_node, b.pseudo)
        .or_else(|| builder.dom().primary_style(ifc_element(tree, box_id)?))
}

/// The style a glyph run paints with: that of its element or pseudo-element or,
/// for a run without either (an anonymous box's text), [`root_style`].
fn run_style(
    dom: &DomTree,
    glyph_run: &parley::GlyphRun<'_, TextBrush>,
    root_style: Option<&ServoArc<ComputedValues>>,
) -> Option<ServoArc<ComputedValues>> {
    glyph_run
        .style()
        .brush
        .owner()
        .and_then(|owner| computed_style(dom, owner.node, owner.pseudo))
        .or_else(|| root_style.cloned())
}

/// The content-box origin of `box_id`: what parley coordinates are relative to.
fn content_origin(b: &LayoutBox, abs_origin: Point) -> Point {
    Point::new(
        abs_origin.x + b.final_layout.border.left + b.final_layout.padding.left,
        abs_origin.y + b.final_layout.border.top + b.final_layout.padding.top,
    )
}

/// The glyphs of one shaped run in display-list coordinates, with its font
/// recorded as a resource. Painted text and text clips are both built from this,
/// so a background shows through exactly where the glyphs would be.
fn place_glyphs(
    builder: &mut PaintBuilder<'_>,
    content_origin: Point,
    glyph_run: &parley::GlyphRun<'_, TextBrush>,
) -> PlacedGlyphs {
    let run = glyph_run.run();
    let font = run.font();
    let font_id = FontId {
        blob: font.data.id(),
        index: font.index,
    };
    builder.add_font(FontResource {
        id: font_id,
        data: font.data.clone(),
    });
    PlacedGlyphs {
        font: font_id,
        size: run.font_size(),
        normalized_coords: run.normalized_coords().iter().map(|c| c.to_f32()).collect(),
        glyphs: glyph_run
            .positioned_glyphs()
            .map(|g| PositionedGlyph {
                id: g.id,
                x: content_origin.x + g.x,
                y: content_origin.y + g.y,
            })
            .collect(),
    }
}

/// The underline and line-through of one run, as bars.
fn decoration_bars(
    content_origin: Point,
    glyph_run: &parley::GlyphRun<'_, TextBrush>,
    style: &ComputedValues,
) -> Vec<Rect> {
    let text = style.get_text();
    let lines = *text.get_text_decoration_line();
    let advance = glyph_run.advance();
    let mut bars = Vec::new();
    if advance <= 0.0 {
        return bars;
    }
    let run = glyph_run.run();
    let metrics = run.font_metrics();
    // Percentages of both properties are of 1em.
    let em = Length::new(run.font_size());
    let thickness = match text.get_text_decoration_thickness() {
        TextDecorationLength::LengthPercentage(lp) => Some(lp.resolve(em).px()),
        TextDecorationLength::Auto | TextDecorationLength::FromFont => None,
    };
    let mut bar = |below_baseline: f32, thickness: f32| {
        if thickness > 0.0 {
            bars.push(Rect::from_xywh(
                content_origin.x + glyph_run.offset(),
                content_origin.y + glyph_run.baseline() + below_baseline,
                advance,
                thickness,
            ));
        }
    };
    if lines.contains(TextDecorationLine::UNDERLINE) {
        let offset = match style.get_inherited_text().get_text_underline_offset() {
            LengthPercentageOrAuto::LengthPercentage(lp) => Some(lp.resolve(em).px()),
            LengthPercentageOrAuto::Auto => None,
        };
        bar(
            offset.unwrap_or(-metrics.underline_offset),
            thickness.unwrap_or(metrics.underline_size),
        );
    }
    if lines.contains(TextDecorationLine::LINE_THROUGH) {
        bar(
            -metrics.strikethrough_offset,
            thickness.unwrap_or(metrics.strikethrough_size),
        );
    }
    bars
}

fn paint_glyph_run(
    builder: &mut PaintBuilder<'_>,
    dom: &DomTree,
    ifc_text: &str,
    content_origin: Point,
    glyph_run: &parley::GlyphRun<'_, TextBrush>,
    root_style: Option<&ServoArc<ComputedValues>>,
) {
    let style = run_style(dom, glyph_run, root_style);
    let style = style.as_deref();
    if !style.is_none_or(convert::is_visible) {
        return;
    }

    let PlacedGlyphs {
        font,
        size,
        normalized_coords,
        glyphs,
    } = place_glyphs(builder, content_origin, glyph_run);
    builder.push(DisplayItem::GlyphRun {
        font,
        size,
        color: style.map_or(Color::BLACK, convert::text_fill_color),
        normalized_coords,
        glyphs,
        debug_text: ifc_text
            .get(glyph_run.run().text_range())
            .map(str::to_string),
    });

    // Decorations (underline / line-through) as thin fills. Their initial color
    // is `currentColor` — `color`, not the glyphs' fill color.
    if let Some(style) = style {
        let color = convert::resolve_color(
            style.get_text().get_text_decoration_color(),
            &convert::current_color(style),
        );
        for rect in decoration_bars(content_origin, glyph_run, style) {
            builder.push(DisplayItem::Fill {
                rect,
                radii: BorderRadii::ZERO,
                brush: Brush::Solid(color),
            });
        }
    }
}

/// Adds one run to a text clip, unless it is hidden. Its color does not matter:
/// the usual companion of `background-clip: text` is a transparent one.
fn clip_glyph_run(
    builder: &mut PaintBuilder<'_>,
    clip: &mut TextClip,
    content_origin: Point,
    glyph_run: &parley::GlyphRun<'_, TextBrush>,
    root_style: Option<&ServoArc<ComputedValues>>,
) {
    let style = run_style(builder.dom(), glyph_run, root_style);
    let style = style.as_deref();
    if !builder.has_text_clip_budget() || !style.is_none_or(convert::is_visible) {
        return;
    }
    let placed = place_glyphs(builder, content_origin, glyph_run);
    if !builder.charge_text_clip(placed.glyphs.len()) {
        return;
    }
    clip.runs.push(placed);
    if let Some(style) = style {
        clip.bars
            .extend(decoration_bars(content_origin, glyph_run, style));
    }
}

/// The text `background-clip: text` shows the background of `box_id` through:
/// its own and that of its in-flow and floated descendants (CSS Backgrounds 4
/// §background-clip).
///
/// Two kinds of descendant are left out, because a clip in this box's space
/// cannot follow them: one with its own `transform` (Chrome leaves those out as
/// well), and the flow of a multi-column container, whose columns are translated
/// at paint time.
pub(crate) fn block_text_clip(builder: &mut PaintBuilder<'_>, box_id: BoxId) -> Arc<TextClip> {
    let mut clip = TextClip::default();
    clip_box_text(builder, &mut clip, box_id);
    Arc::new(clip)
}

/// Adds the text of `root` and its in-flow descendants to `clip`.
fn clip_box_text(builder: &mut PaintBuilder<'_>, clip: &mut TextClip, root: BoxId) {
    let tree = builder.engine().tree();
    let mut stack = vec![root];
    while let Some(box_id) = stack.pop().filter(|_| builder.has_text_clip_budget()) {
        let b = tree.box_(box_id);
        if let Some(ifc) = b.ifc.as_ref() {
            let origin = content_origin(b, builder.origin(box_id));
            let style = root_style(builder, box_id);
            for line in ifc.layout.lines() {
                for item in line.items() {
                    if let parley::PositionedLayoutItem::GlyphRun(run) = item {
                        clip_glyph_run(builder, clip, origin, &run, style.as_ref());
                    }
                }
            }
        }
        if b.multicol.is_some() {
            continue;
        }
        stack.extend(b.children.iter().copied().filter(|&child| {
            let child = tree.box_(child);
            !matches!(child.position, Position::Absolute | Position::Fixed)
                && child.transform.is_none()
        }));
    }
}

/// One line's worth of the background an inline element shows through its text.
struct InlineTextBackground {
    /// Paints right before this item of the IFC (counted over all its lines),
    /// the first one of the element on that line: above whatever precedes the
    /// element, below its own content.
    before_item: usize,
    style: ServoArc<ComputedValues>,
    /// The positioning area. Wider than what the element covers of the line when
    /// it is broken across several.
    area: Rect,
    clip: Arc<TextClip>,
}

impl InlineTextBackground {
    fn paint(&self, builder: &mut PaintBuilder<'_>) {
        let edges = background::Edges {
            border: taffy::Rect::zero(),
        };
        background::paint(
            builder,
            self.area,
            edges,
            BorderRadii::ZERO,
            &self.style,
            true,
            Some(&self.clip),
        );
    }
}

/// A text-clipped inline element or pseudo-element, being collected.
struct ClippedInline {
    style: ServoArc<ComputedValues>,
    /// What it covers of each line it appears on, in line order.
    fragments: Vec<InlineFragment>,
}

struct InlineFragment {
    line: usize,
    first_item: usize,
    /// Relative to the IFC's content box.
    rect: Rect,
    clip: TextClip,
}

/// The text-clipped inline elements of one IFC, found while walking its items.
#[derive(Default)]
struct ClippedInlines {
    /// Outer before inner: an element is met no later than what it contains.
    found: Vec<ClippedInline>,
    index: HashMap<InlineOwner, usize>,
    /// The elements of `found` around an item, by the item's owner. An IFC can
    /// hold many runs of the same few owners.
    around: HashMap<InlineOwner, Rc<[usize]>>,
}

impl ClippedInlines {
    /// The text-clipped inline elements from `start` up to the IFC's own
    /// element, outermost first, that paint in `phase`.
    fn around(
        &mut self,
        dom: &DomTree,
        start: InlineOwner,
        ifc_node: Option<NodeId>,
        phase: InlinePhase,
        positioned: &mut PositionedOwnerCache,
    ) -> Rc<[usize]> {
        if let Some(cached) = self.around.get(&start) {
            return Rc::clone(cached);
        }
        let mut chain = Vec::new();
        let mut visit = |owner: InlineOwner| {
            if let Some(style) = computed_style(dom, owner.node, owner.pseudo)
                && background::is_clipped_to_text(&style)
                && positioned.phase_of(dom, owner, ifc_node) == phase
            {
                chain.push((owner, style));
            }
        };
        if start.pseudo.is_some() {
            visit(start);
        }
        let mut current = Some(start.node);
        while let Some(node) = current.filter(|&node| Some(node) != ifc_node) {
            visit(InlineOwner { node, pseudo: None });
            current = dom.flat_tree_parent(node);
        }
        let around: Rc<[usize]> = chain
            .into_iter()
            .rev()
            .map(|(owner, style)| {
                *self.index.entry(owner).or_insert_with(|| {
                    self.found.push(ClippedInline {
                        style,
                        fragments: Vec::new(),
                    });
                    self.found.len() - 1
                })
            })
            .collect();
        self.around.insert(start, Rc::clone(&around));
        around
    }
}

/// The backgrounds the inline elements of one IFC show through their text, in the
/// order [`paint_ifc`] comes to them.
///
/// `TODO:` every other background of a non-atomic inline element is still not
/// painted, nor are its borders: layout gives it no padding or border of its own.
fn inline_text_backgrounds(
    builder: &mut PaintBuilder<'_>,
    ifc: &IfcData,
    content_origin: Point,
    ifc_node: Option<NodeId>,
    phase: InlinePhase,
    positioned: &mut PositionedOwnerCache,
) -> Vec<InlineTextBackground> {
    let dom = builder.dom();
    // Nearly every IFC stops here, so ask before walking its items.
    let elements = ifc
        .contributors
        .iter()
        .map(|&node| InlineOwner { node, pseudo: None });
    let any = elements.chain(ifc.generated.iter().copied()).any(|owner| {
        computed_style(dom, owner.node, owner.pseudo)
            .is_some_and(|style| background::is_clipped_to_text(&style))
    });
    if !any || !builder.paints_backgrounds() {
        return Vec::new();
    }
    let tree = builder.engine().tree();
    let mut inlines = ClippedInlines::default();

    let items = ifc
        .layout
        .lines()
        .enumerate()
        .flat_map(|(index, line)| line.items().map(move |item| (index, line, item)));
    for (ordinal, (line_index, line, item)) in items.enumerate() {
        // An atomic inline paints its own background as a box, so only the
        // elements *around* it are looked for here.
        let start = match &item {
            parley::PositionedLayoutItem::GlyphRun(run) => run.style().brush.owner(),
            parley::PositionedLayoutItem::InlineBox(ibox) => {
                box_owner(tree.box_(BoxId::from(taffy::NodeId::from(ibox.id))))
                    .and_then(|owner| match owner.pseudo {
                        None => dom.flat_tree_parent(owner.node),
                        Some(_) => Some(owner.node),
                    })
                    .map(|node| InlineOwner { node, pseudo: None })
            }
        };
        let Some(start) = start else { continue };
        if !builder.has_text_clip_budget() {
            break;
        }
        // Charged per element around the item, on top of the glyphs: hidden and
        // empty items take fragments and time too, and nesting multiplies them.
        let around = inlines.around(dom, start, ifc_node, phase, positioned);
        if around.is_empty() || !builder.charge_text_clip(around.len()) {
            continue;
        }
        let rect = inline_item_rect(line.metrics(), &item);
        for &index in around.iter() {
            let fragments = &mut inlines.found[index].fragments;
            if fragments.last().is_none_or(|last| last.line != line_index) {
                fragments.push(InlineFragment {
                    line: line_index,
                    first_item: ordinal,
                    rect,
                    clip: TextClip::default(),
                });
            }
            let Some(fragment) = fragments.last_mut() else {
                continue;
            };
            fragment.rect = fragment.rect.union(&rect);
            match &item {
                parley::PositionedLayoutItem::GlyphRun(run) => {
                    clip_glyph_run(builder, &mut fragment.clip, content_origin, run, None);
                }
                parley::PositionedLayoutItem::InlineBox(ibox) => {
                    let child = BoxId::from(taffy::NodeId::from(ibox.id));
                    clip_box_text(builder, &mut fragment.clip, child);
                }
            }
        }
    }

    let mut backgrounds = Vec::new();
    for ClippedInline { style, fragments } in inlines.found {
        // `box-decoration-break: slice`: the background is laid out over the
        // fragments joined end to end, and each line shows its slice.
        let total: f32 = fragments.iter().map(|f| f.rect.size.width).sum();
        let mut before = 0.0;
        for fragment in fragments {
            let InlineFragment { rect, clip, .. } = fragment;
            backgrounds.push(InlineTextBackground {
                before_item: fragment.first_item,
                style: style.clone(),
                area: Rect::from_xywh(
                    content_origin.x + rect.origin.x - before,
                    content_origin.y + rect.origin.y,
                    total,
                    rect.size.height,
                ),
                clip: Arc::new(clip),
            });
            before += rect.size.width;
        }
    }
    // Stable, so an outer background stays below an inner one it starts with.
    backgrounds.sort_by_key(|background| background.before_item);
    backgrounds
}
