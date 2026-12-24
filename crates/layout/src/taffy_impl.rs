//! Taffy tree traits on [`LayoutTree`] plus the compute dispatcher (adapted
//! from blitz-dom `layout/mod.rs`).
//!
//! This module (and its siblings `inline`/`replaced`/`overflow`) never
//! touches the DOM or stylo styles: everything was captured on the boxes at
//! construction time.

use style::Atom;
use taffy::{
    AvailableSpace, BlockContext, Layout, LayoutOutput, LayoutPartialTree, NodeId, OofCandidate,
    Point, Position, Rect, ResolveOrZero as _, RunMode, ScrollableOverflow, Size, Style,
    TraversePartialTree, TraverseTree, compute_block_layout, compute_cached_layout,
    compute_flexbox_layout, compute_grid_lanes_layout, compute_grid_layout, compute_leaf_layout,
    compute_oof_layout,
};

use crate::replaced::replaced_measure_function;
use crate::tree::{BoxId, BoxKind, LayoutTree, ReplacedContent};

/// Resolves a taffy `calc()` handle back to the stylo expression it wraps: a
/// pointer into the `ComputedValues` the style was converted from, which the
/// box keeps alive for the whole layout pass.
pub(crate) use stylo_taffy::convert::resolve_calc_value;

/// The scrollable-overflow rectangle of content that stays within `size`.
/// Taffy only accumulates these; what script and paint see is our own
/// post-layout pass (`crate::overflow`).
pub(crate) fn overflow_within(size: Size<f32>) -> ScrollableOverflow {
    ScrollableOverflow::new(
        Rect {
            left: 0.0,
            right: size.width.max(0.0),
            top: 0.0,
            bottom: size.height.max(0.0),
        },
        Point { x: false, y: false },
    )
}

impl LayoutTree {
    fn layout_box_from_taffy(&self, node_id: NodeId) -> &crate::tree::LayoutBox {
        self.box_(BoxId::from(node_id))
    }

    fn layout_box_from_taffy_mut(&mut self, node_id: NodeId) -> &mut crate::tree::LayoutBox {
        self.box_mut(BoxId::from(node_id))
    }

    /// Removes corrections from the previous pass before taffy consults its
    /// layout cache. Cached children otherwise accumulate the same relative
    /// inset on every incremental reflow.
    pub(crate) fn reset_post_layout_offsets(&mut self) {
        for layout_box in &mut self.boxes {
            layout_box.unrounded_layout.location.x -= layout_box.post_layout_offset.x;
            layout_box.unrounded_layout.location.y -= layout_box.post_layout_offset.y;
            layout_box.post_layout_offset = Point::ZERO;
        }
    }

    /// Caps each flex item's intrinsic main-size contribution at its flex base
    /// size, by zeroing `flex-grow` for the duration of one `compute_flexbox_layout`
    /// call. Returns the items it touched, for the caller to restore.
    ///
    /// CSS Flexbox §9.9.1 says an item's max-content contribution is clamped by
    /// its flex base size only when the item cannot grow, and taffy implements
    /// exactly that (`flex_basis_max` is gated on `flex_grow == 0.0`,
    /// flexbox.rs:1023). Gecko, Blink and WebKit all clamp by the flex base size
    /// regardless of the grow factor, and `flex-one-sets-flex-basis-to-zero-px.html`
    /// tests for the shipped behaviour, not the spec's: `flex: 1 1 0px` and
    /// `flex: 0.5 1 0px` in an auto-height column flex container both collapse to
    /// 0, where the spec would give the item's 14px max-content size (and, for the
    /// 0.5 factor, an interpolated 7px). The test says so in as many words.
    ///
    /// Zeroing the grow factor is sound *only* under the conditions checked here.
    /// The latch is live for the whole call, so it also reaches
    /// `resolve_flexible_lengths` — but with the container's main size gone to the
    /// sum of the flex base sizes there is no free space left to distribute, so
    /// growing was already a no-op. That equivalence breaks the moment the
    /// container's own `min`/`max` main size can clamp that sum into a different
    /// number: a `min-height` container *does* open up free space its items must
    /// grow into, and a zeroed factor would strand them at their base size. Hence
    /// the guard, and hence this must never fire when taffy is being handed a main
    /// size rather than deriving one.
    ///
    /// Items whose flex basis is `auto`, `content` or an unresolved percentage are
    /// untouched: taffy derives their base size from content, so capping at it is
    /// what it already does.
    fn hide_flex_grow_for_intrinsic_main_size(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
    ) -> Vec<(BoxId, f32)> {
        let children = {
            let this = self.layout_box_from_taffy(node_id);
            let style = &this.style;
            let is_row = matches!(
                style.flex_direction,
                taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse
            );
            let (main_known, main_available, main_size, main_min, main_max) = if is_row {
                (
                    inputs.known_dimensions.width,
                    inputs.available_space.width,
                    style.size.width,
                    style.min_size.width,
                    style.max_size.width,
                )
            } else {
                (
                    inputs.known_dimensions.height,
                    inputs.available_space.height,
                    style.size.height,
                    style.min_size.height,
                    style.max_size.height,
                )
            };
            // `known_dimensions` alone is not the test: `compute_flexbox_layout`
            // *derives* a known main size from the container's own `size` style
            // when the caller left it open (`clamped_style_size`, flexbox.rs:192),
            // and a container sized that way distributes free space exactly like
            // one handed a size. Missing this let the latch fire on
            // `image-as-flexitem-size-006.html`'s `height: 40px` column, where it
            // stranded a `flex: 1 1 30px` image at 30px instead of letting it grow.
            let deriving_main_size = main_known.is_none()
                && main_size.is_auto()
                && matches!(
                    main_available,
                    AvailableSpace::MinContent | AvailableSpace::MaxContent
                );
            if !deriving_main_size || !main_min.is_auto() || !main_max.is_auto() {
                return Vec::new();
            }
            this.children.clone()
        };

        let mut hidden = Vec::new();
        for child in children {
            let style = &mut self.box_mut(child).style;
            let basis_is_a_length =
                style.flex_basis.into_raw().tag() == taffy::CompactLength::LENGTH_TAG;
            if style.flex_grow == 0.0 || !basis_is_a_length {
                continue;
            }
            hidden.push((child, std::mem::replace(&mut style.flex_grow, 0.0)));
        }
        hidden
    }

    /// Lays out one box, then the out-of-flow boxes it contains — its own
    /// `Absolute` children, since hoisting already moved each one under its
    /// containing block. Runs inside the cache wrapper, so a cache hit does not
    /// repeat the second half.
    fn compute_box_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        let mut output = self.dispatch_box_layout(node_id, inputs, block_ctx);
        if inputs.run_mode == RunMode::PerformLayout {
            compute_oof_layout(self, node_id, &mut output);
        }
        output
    }

    /// The compute dispatcher (blitz-dom `compute_child_layout_internal`).
    fn dispatch_box_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        // The one funnel into taffy's recursion: `compute_child_layout` and
        // `compute_block_child_layout` both land here, and `TableTreeWrapper`
        // delegates to it, so one checkpoint budgets the whole compute pass
        // (ADR-0037 D2).
        crate::budget::checkpoint();
        let layout_box = self.layout_box_from_taffy(node_id);
        let kind = layout_box.kind;
        let has_ifc = layout_box.ifc.is_some();
        let font_size = layout_box.font_size;
        let line_height = layout_box.line_height;
        let replaced = layout_box.replaced.clone();

        match kind {
            BoxKind::Replaced => match replaced.expect("Replaced box without replaced content") {
                // An `<iframe>` sizes by exactly the replaced-element rules an
                // `<img>` does; only the intrinsic size's origin differs.
                ReplacedContent::Image(context) | ReplacedContent::Document(context) => {
                    let style = &self.layout_box_from_taffy(node_id).style;
                    let computed = replaced_measure_function(inputs, &context, style);
                    LayoutOutput::from_sizes(computed, overflow_within(computed))
                }
                ReplacedContent::TextInput {
                    rows,
                    cols,
                    multiline,
                } => {
                    let style = &self.layout_box_from_taffy(node_id).style;
                    // CSS Sizing 3 §replaced-percentage-min-contribution: a
                    // replaced element's min-content contribution resolves a
                    // percentage in that axis against *zero*, not against the
                    // containing block. So `width: 100%` contributes 0 and
                    // `calc(140px + 100%)` contributes 140px. `replaced.rs`
                    // already does this for images (`basis_for_max_and_preferred`),
                    // but the form-control leaves bypass `replaced_measure_function`
                    // and never read `style.size` at all — they reported a bare
                    // intrinsic guess, and taffy's automatic-minimum-size clamp
                    // (`min(min_content, specified)`, flexbox.rs:838) then floored
                    // the item at the wrong value. `auto` keeps the intrinsic
                    // guess: the rule only speaks about a *specified* size.
                    let specified_min_content_width = (!style.size.width.is_auto()).then(|| {
                        style
                            .size
                            .width
                            .resolve_or_zero(Some(0.0), resolve_calc_value)
                    });
                    compute_leaf_layout(
                        inputs,
                        style,
                        resolve_calc_value,
                        |_known_size, available_space| {
                            let intrinsic_width = if multiline {
                                cols.map(|cols| cols * font_size * 0.6).unwrap_or(300.0)
                            } else {
                                match available_space.width {
                                    AvailableSpace::Definite(limit) => limit.min(300.0),
                                    AvailableSpace::MinContent => 0.0,
                                    AvailableSpace::MaxContent => 300.0,
                                }
                            };
                            taffy::Size {
                                width: if available_space.width == AvailableSpace::MinContent {
                                    specified_min_content_width.unwrap_or(intrinsic_width)
                                } else {
                                    intrinsic_width
                                },
                                height: line_height * rows,
                            }
                        },
                    )
                }
                ReplacedContent::Checkbox => {
                    let style = &self.layout_box_from_taffy(node_id).style;
                    compute_leaf_layout(
                        inputs,
                        style,
                        resolve_calc_value,
                        |_known_size, available_space| {
                            // Same §replaced-percentage-min-contribution rule as
                            // the text-control arm above.
                            let width_basis = if available_space.width == AvailableSpace::MinContent
                            {
                                Some(0.0)
                            } else {
                                inputs.parent_size.width
                            };
                            let width = style
                                .size
                                .width
                                .resolve_or_zero(width_basis, resolve_calc_value);
                            let height = style
                                .size
                                .height
                                .resolve_or_zero(inputs.parent_size.height, resolve_calc_value);
                            let min_size = width.min(height);
                            taffy::Size {
                                width: min_size,
                                height: min_size,
                            }
                        },
                    )
                }
            },

            BoxKind::TableRoot => {
                let ctx = self
                    .layout_box_from_taffy(node_id)
                    .table
                    .clone()
                    .expect("TableRoot without table context");
                let mut wrapper = crate::table::TableTreeWrapper { tree: self, ctx };
                let mut output = compute_grid_layout(&mut wrapper, node_id, inputs);

                // Cap the overflow at the node's size to prevent scrolling
                // (blitz-dom's table hack).
                output.scrollable_overflow_rect = overflow_within(output.size);

                // Out-of-flow boxes take no part in the table grid, which only
                // sees the cells: they enter here, statically placed at the
                // table's content origin.
                if inputs.run_mode == RunMode::PerformLayout {
                    let content_origin = self.content_origin(node_id, inputs.parent_size.width);
                    for candidate in self.out_of_flow_children(node_id, |_| content_origin) {
                        output.oof_candidates.push(candidate);
                    }
                }

                output
            }

            // A multicol container establishes its own formatting context, so it
            // does not join the parent's float/margin-collapse context.
            BoxKind::MulticolRoot => self.compute_multicol_layout(node_id, inputs),

            BoxKind::InlineRoot | BoxKind::AnonymousBlock if has_ifc => {
                self.compute_inline_layout(node_id, inputs, block_ctx)
            }

            _ => match self.layout_box_from_taffy(node_id).style.display {
                display @ (taffy::Display::Block | taffy::Display::FlowRoot) => {
                    // A flow root starts its own block formatting context.
                    let block_ctx = block_ctx.filter(|_| display == taffy::Display::Block);
                    compute_block_layout(self, node_id, inputs, block_ctx)
                }
                taffy::Display::Flex => {
                    let hidden_grow = self.hide_flex_grow_for_intrinsic_main_size(node_id, inputs);
                    let output = compute_flexbox_layout(self, node_id, inputs);
                    for (child, flex_grow) in hidden_grow {
                        self.box_mut(child).style.flex_grow = flex_grow;
                    }
                    output
                }
                taffy::Display::Grid => compute_grid_layout(self, node_id, inputs),
                taffy::Display::GridLanes => compute_grid_lanes_layout(self, node_id, inputs),
                taffy::Display::None => LayoutOutput::HIDDEN,
            },
        }
    }

    /// The content-box origin of a box relative to its border box.
    fn content_origin(&self, node_id: NodeId, parent_width: Option<f32>) -> Point<f32> {
        let style = &self.layout_box_from_taffy(node_id).style;
        let padding = style
            .padding
            .resolve_or_zero(parent_width, resolve_calc_value);
        let border = style
            .border
            .resolve_or_zero(parent_width, resolve_calc_value);
        Point {
            x: padding.left + border.left,
            y: padding.top + border.top,
        }
    }

    /// A box's out-of-flow children as candidates for taffy's positioning pass,
    /// for the two layouts of ours (inline and table) taffy does not walk
    /// itself. `static_position` places the child's margin box, in the box's own
    /// border-box space.
    pub(crate) fn out_of_flow_children(
        &self,
        node_id: NodeId,
        static_position: impl Fn(BoxId) -> Point<f32>,
    ) -> Vec<OofCandidate> {
        let children = &self.layout_box_from_taffy(node_id).children;
        children
            .iter()
            .enumerate()
            .filter(|&(_, &child)| self.box_(child).style.position == Position::Absolute)
            .map(|(order, &child)| OofCandidate {
                node: child.into(),
                order: order as u32,
                position: Position::Absolute,
                static_position: static_position(child).map(|offset| {
                    taffy::AxisStaticPosition::from_edge(offset, taffy::AxisStaticEdge::Start)
                }),
            })
            .collect()
    }
}

/// Child iterator over a box's `children` (cloned ids; boxes are stored in a
/// flat arena, so no borrow gymnastics are needed).
pub struct ChildIter {
    children: Vec<BoxId>,
    idx: usize,
}

impl Iterator for ChildIter {
    type Item = NodeId;
    fn next(&mut self) -> Option<Self::Item> {
        let id = self.children.get(self.idx)?;
        self.idx += 1;
        Some((*id).into())
    }
}

impl TraversePartialTree for LayoutTree {
    type ChildIter<'a> = ChildIter;

    fn child_ids(&self, node_id: NodeId) -> Self::ChildIter<'_> {
        ChildIter {
            children: self.layout_box_from_taffy(node_id).children.clone(),
            idx: 0,
        }
    }

    fn child_count(&self, node_id: NodeId) -> usize {
        self.layout_box_from_taffy(node_id).children.len()
    }

    fn get_child_id(&self, node_id: NodeId, index: usize) -> NodeId {
        self.layout_box_from_taffy(node_id).children[index].into()
    }
}

impl TraverseTree for LayoutTree {}

impl LayoutPartialTree for LayoutTree {
    type CoreContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, node_id: NodeId) -> &Style<Atom> {
        &self.layout_box_from_taffy(node_id).style
    }

    fn set_unrounded_layout(&mut self, node_id: NodeId, layout: &Layout) {
        self.layout_box_from_taffy_mut(node_id).unrounded_layout = *layout;
    }

    fn resolve_calc_value(&self, calc: taffy::CalcHandle, parent_size: f32) -> f32 {
        resolve_calc_value(calc, parent_size)
    }

    #[inline(always)]
    fn compute_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::LayoutInput,
    ) -> LayoutOutput {
        compute_cached_layout(self, node_id, inputs, |tree, node_id, inputs| {
            tree.compute_box_layout(node_id, inputs, None)
        })
    }
}

impl taffy::CacheTree for LayoutTree {
    #[inline]
    fn cache_get(&self, node_id: NodeId, inputs: &taffy::LayoutInput) -> Option<LayoutOutput> {
        self.layout_box_from_taffy(node_id).cache.get(inputs)
    }

    #[inline]
    fn cache_store(
        &mut self,
        node_id: NodeId,
        inputs: &taffy::LayoutInput,
        layout_output: LayoutOutput,
    ) {
        self.layout_box_from_taffy_mut(node_id)
            .cache
            .store(inputs, layout_output);
    }

    #[inline]
    fn cache_clear(&mut self, node_id: NodeId) {
        self.layout_box_from_taffy_mut(node_id).cache.clear();
    }
}

impl taffy::LayoutBlockContainer for LayoutTree {
    type BlockContainerStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    type BlockItemStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    fn get_block_container_style(&self, node_id: NodeId) -> Self::BlockContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_block_child_style(&self, child_node_id: NodeId) -> Self::BlockItemStyle<'_> {
        self.get_core_container_style(child_node_id)
    }

    #[inline(always)]
    fn compute_block_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        compute_cached_layout(self, node_id, inputs, |tree, node_id, inputs| {
            tree.compute_box_layout(node_id, inputs, block_ctx)
        })
    }
}

impl taffy::LayoutFlexboxContainer for LayoutTree {
    type FlexboxContainerStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    type FlexboxItemStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    fn get_flexbox_container_style(&self, node_id: NodeId) -> Self::FlexboxContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_flexbox_child_style(&self, child_node_id: NodeId) -> Self::FlexboxItemStyle<'_> {
        self.get_core_container_style(child_node_id)
    }
}

impl taffy::LayoutGridContainer for LayoutTree {
    type GridContainerStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    type GridItemStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    fn get_grid_container_style(&self, node_id: NodeId) -> Self::GridContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_grid_child_style(&self, child_node_id: NodeId) -> Self::GridItemStyle<'_> {
        self.get_core_container_style(child_node_id)
    }

    fn set_detailed_grid_info(
        &mut self,
        node_id: NodeId,
        info: taffy::DetailedGridInfo<Self::CustomIdent>,
    ) {
        self.set_grid_info(node_id, || taffy::DetailedLayoutInfo::Grid(Box::new(info)));
    }

    fn set_detailed_grid_lanes_info(
        &mut self,
        node_id: NodeId,
        info: taffy::DetailedGridLanesInfo<Self::CustomIdent>,
    ) {
        self.set_grid_info(node_id, || {
            taffy::DetailedLayoutInfo::GridLanes(Box::new(info))
        });
    }
}

impl LayoutTree {
    fn set_grid_info(
        &mut self,
        node_id: NodeId,
        info: impl FnOnce() -> taffy::DetailedLayoutInfo<Atom>,
    ) {
        let contains_out_of_flow = self
            .layout_box_from_taffy(node_id)
            .children
            .iter()
            .any(|&child| self.box_(child).style.position == Position::Absolute);
        self.layout_box_from_taffy_mut(node_id).grid_info = if contains_out_of_flow {
            info()
        } else {
            taffy::DetailedLayoutInfo::None
        };
    }
}

/// Taffy hoists out-of-flow boxes to their containing block; this tree has
/// done that before layout (`crate::positioning`), so a box's `children` *are*
/// the list taffy would keep and there is nothing to record.
impl taffy::LayoutContainingBlock for LayoutTree {
    type OofItemStyle<'a>
        = &'a Style<Atom>
    where
        Self: 'a;

    fn get_oof_item_style(&self, node_id: NodeId) -> Self::OofItemStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn clear_hoisted_children(&mut self, _node_id: NodeId) {}

    fn add_hoisted_children(&mut self, node_id: NodeId, hoisted: &[NodeId]) {
        debug_assert!(
            hoisted
                .iter()
                .all(|&child| self.layout_box_from_taffy(child).parent == Some(node_id.into())),
            "an out-of-flow box was claimed by a box that is not its parent"
        );
    }

    fn get_detailed_layout_info(
        &self,
        node_id: NodeId,
    ) -> &taffy::DetailedLayoutInfo<Self::CustomIdent> {
        let layout_box = self.layout_box_from_taffy(node_id);
        match layout_box.style.display {
            taffy::Display::Grid | taffy::Display::GridLanes => &layout_box.grid_info,
            _ => &taffy::DetailedLayoutInfo::None,
        }
    }
}

impl taffy::RoundTree for LayoutTree {
    fn get_unrounded_layout(&self, node_id: NodeId) -> Layout {
        self.layout_box_from_taffy(node_id).unrounded_layout
    }

    fn set_final_layout(&mut self, node_id: NodeId, layout: &Layout) {
        self.layout_box_from_taffy_mut(node_id).final_layout = *layout;
    }

    // Every box is some box's child exactly once, out-of-flow ones included
    // (see `LayoutContainingBlock` above), so rounding follows `children` alone.
    fn is_out_of_flow(&self, _node_id: NodeId) -> bool {
        false
    }

    fn hoisted_child_count(&self, _node_id: NodeId) -> usize {
        0
    }

    fn get_hoisted_child_id(&self, _node_id: NodeId, _index: usize) -> NodeId {
        unreachable!("hoisted_child_count is always zero")
    }
}
