//! Display-list construction, the "update the rendering" step, and raster /
//! screenshot / PDF output on the [`Page`] (Phase 6, ADR-0007 D6/D8;
//! ADR-0026).
//!
//! The display list is cached and rebuilt only when the [`PaintStamp`] changes
//! (DOM, style, viewport, or scroll). A rendering opportunity fires pending
//! `requestAnimationFrame` callbacks, flushes layout, and — when a consumer
//! (screenshot / PDF / display list) has asked for output — refreshes the
//! cached display list.
//!
//! Capture options come in two layers, and that split is deliberate:
//! [`ScreenshotOptions`] and `PdfOptions` describe the *output* (area, format,
//! paper), while `PaintOptions` describes what the paint walk emits at all —
//! `print_background` has to be decided there, because by export time a
//! background is an ordinary fill.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::Instant;

use oxidepage_base::Rect;
use oxidepage_export_pdf::PdfOptions;
use oxidepage_layout::PaintStamp;
use oxidepage_paint::{Color, DisplayList, PaintOptions, build_display_list};
use oxidepage_raster_skia::{
    RasterImage, RasterOptions, encode_jpeg, encode_png, render_clipped, render_full_page,
    render_scrolled,
};

use crate::Page;

/// Encoding of a screenshot (`Page.captureScreenshot`'s `format`). WebP is a
/// documented non-goal (ADR-0026).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

/// Everything a screenshot can be asked for, in one struct — the shape CDP's
/// `Page.captureScreenshot` takes. [`Page::screenshot`] and
/// [`Page::screenshot_full_page`] stay as the two-argument-free wrappers.
#[derive(Clone, Copy, Debug)]
pub struct ScreenshotOptions {
    /// Device pixel ratio: the output is `ceil(area × dpr)` device px.
    pub dpr: f32,
    /// Capture the whole document rather than the viewport. Ignored when
    /// `clip` is set — a clip already names the area, in the same coordinates.
    pub full_page: bool,
    /// The area to capture, in **document** CSS px. `None` captures the
    /// viewport (or the document, with `full_page`).
    pub clip: Option<Rect>,
    pub format: ImageFormat,
    /// JPEG quality, 1..=100; ignored for PNG.
    pub quality: u8,
    /// The opaque base color painted under the page.
    pub background: Color,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            dpr: 1.0,
            full_page: false,
            clip: None,
            format: ImageFormat::Png,
            quality: 80,
            background: Color::WHITE,
        }
    }
}

/// Cached display list plus the paint stamp it was built for. Lives on the
/// [`Page`] (not the bindings' `WorldState`) so it survives realm teardown.
#[derive(Default)]
pub(crate) struct RenderState {
    cache: RefCell<Option<Arc<DisplayList>>>,
    stamp: Cell<Option<PaintStamp>>,
    /// A rolling key over every nested context's paint stamp and document
    /// scroll (ADR-0035 D7). A child's scroll is *baked* into this list, so the
    /// embedder's own stamp cannot see it move.
    subframe_key: Cell<Option<u64>>,
    /// Set once a consumer asked for rendered output, so a rendering
    /// opportunity refreshes the cached display list.
    consumer: Cell<bool>,
}

impl RenderState {
    /// Drops the cached display list and stamp on navigation so a fresh
    /// document (whose new layout engine restarts its version counters at 0)
    /// cannot match a previous all-zero stamp and serve a stale display list.
    pub(crate) fn reset(&self) {
        *self.cache.borrow_mut() = None;
        self.stamp.set(None);
        self.subframe_key.set(None);
    }
}

impl Page {
    /// The current display list. Forces a rendering opportunity (firing any
    /// pending animation-frame callbacks and flushing layout) and rebuilds
    /// only when the paint stamp changed since the last build.
    #[must_use]
    pub fn display_list(&self) -> Arc<DisplayList> {
        self.render.consumer.set(true);
        self.update_the_rendering();
        self.build_cached_display_list()
    }

    /// The stable JSON dump of the current display list (for
    /// `dump --format display-list` and golden tests).
    #[must_use]
    pub fn display_list_json(&self) -> String {
        self.display_list().to_json()
    }

    /// Rasterizes the current display list to an RGBA image (for reftests).
    ///
    /// The list is built unscrolled and cached across scroll positions; the
    /// live document (viewport) scroll is applied here at raster time, so a
    /// scrolled viewport shifts document content while `position: fixed` content
    /// stays pinned.
    #[must_use]
    pub fn render_pixels(&self, options: &RasterOptions) -> RasterImage {
        let list = self.display_list();
        let scroll = self.shared.layout.borrow().viewport_scroll();
        render_scrolled(&list, options, scroll)
    }

    /// Rasterizes the whole document — not just the viewport — to an RGBA image
    /// (see [`Page::screenshot_full_page`]).
    #[must_use]
    pub fn render_pixels_full_page(&self, options: &RasterOptions) -> RasterImage {
        let list = self.full_page_display_list(&PaintOptions::default());
        let scroll = self.shared.layout.borrow().viewport_scroll();
        render_full_page(&list, options, scroll)
    }

    /// Renders a PNG screenshot of the viewport at device-pixel-ratio `dpr`
    /// (opaque white background).
    #[must_use]
    pub fn screenshot(&self, dpr: f32) -> Vec<u8> {
        let image = self.render_pixels(&RasterOptions {
            scale: dpr,
            background: Color::WHITE,
        });
        encode_png(&image).unwrap_or_default()
    }

    /// Renders a PNG screenshot of the whole document at device-pixel-ratio
    /// `dpr` (opaque white background).
    ///
    /// Like the PDF export, the image is sized to the document's `content_size`
    /// and painted from its top-left, ignoring the current viewport (document)
    /// scroll (ADR-0007 D8), but for `position: fixed` content, which is where the
    /// viewport is; element `overflow` scroll offsets still apply.
    /// Absurdly tall documents are clamped by the rasterizer's device-size caps.
    #[must_use]
    pub fn screenshot_full_page(&self, dpr: f32) -> Vec<u8> {
        let image = self.render_pixels_full_page(&RasterOptions {
            scale: dpr,
            background: Color::WHITE,
        });
        encode_png(&image).unwrap_or_default()
    }

    /// Renders a screenshot under the full [`ScreenshotOptions`] surface:
    /// viewport, whole document or an arbitrary document-space `clip`, as PNG
    /// or JPEG. An encoding failure yields an empty `Vec` — the same signal
    /// [`Page::screenshot`] gives.
    #[must_use]
    pub fn screenshot_with(&self, options: &ScreenshotOptions) -> Vec<u8> {
        let image = self.render_pixels_with(options);
        match options.format {
            ImageFormat::Png => encode_png(&image).unwrap_or_default(),
            ImageFormat::Jpeg => encode_jpeg(&image, options.quality).unwrap_or_default(),
        }
    }

    /// The RGBA pixels [`Page::screenshot_with`] encodes.
    ///
    /// A `clip` takes precedence over `full_page`: both name a capture area in
    /// document coordinates, and the explicit one wins.
    #[must_use]
    pub fn render_pixels_with(&self, options: &ScreenshotOptions) -> RasterImage {
        let raster = RasterOptions {
            scale: options.dpr,
            background: options.background,
        };
        match options.clip {
            // A clip names a region of the *document*, which can be anywhere —
            // so it takes the whole-document list, for the same reason
            // `render_pixels_full_page` does: the paint stamp cannot tell the
            // two paint origins apart, so the viewport cache must not serve a
            // capture that is not the viewport's.
            Some(clip) => {
                let list = self.full_page_display_list(&PaintOptions::default());
                let scroll = self.shared.layout.borrow().viewport_scroll();
                render_clipped(&list, &raster, clip, scroll)
            }
            None if options.full_page => self.render_pixels_full_page(&raster),
            None => self.render_pixels(&raster),
        }
    }

    /// Exports the current page to a PDF byte stream with the default options:
    /// paginated A4, 0.4 in margins, backgrounds printed (ADR-0026).
    ///
    /// The PDF covers the whole document, so — unlike a viewport screenshot —
    /// it is painted from the document's top-left and ignores the current
    /// viewport (document) scroll (ADR-0007 D8). Element `overflow` scroll
    /// offsets still apply.
    #[must_use]
    pub fn print_to_pdf(&self) -> Vec<u8> {
        self.pdf(&PdfOptions::default(), &PaintOptions::default())
    }

    /// Exports the current page to PDF under explicit options.
    ///
    /// Two structs rather than one because they belong to different layers, and
    /// that is the point: `PdfOptions` is paper geometry, while
    /// `print_background` is a *paint*-time decision — by export time a
    /// background is an ordinary fill, indistinguishable from any other
    /// (ADR-0026).
    ///
    /// Where the pages break comes from layout, not from the display list:
    /// `DisplayItem`s carry baselines, never line tops, so the boundaries are
    /// `layout::pagination`'s class-A break points — the same "never cut a line
    /// in half" rule multi-column uses (ADR-0016).
    #[must_use]
    pub fn pdf(&self, options: &PdfOptions, paint: &PaintOptions) -> Vec<u8> {
        let options = &self.pdf_options_with_css_page(options);
        // One budget for the whole export, armed before the flush inside
        // `full_page_display_list` and still owning the deadline when
        // pagination runs under it. Two nested passes each arming their own
        // would let one `printToPDF` spend twice the limit, which is the very
        // thing D1 refused when it said fifty iframes must not buy fifty
        // deadlines.
        let _budget = oxidepage_layout::arm_layout_budget(self.layout_budget.get());
        let list = self.full_page_display_list(paint);
        if !options.paginate {
            return oxidepage_export_pdf::export(&list, options);
        }
        // The same width the exporter's document box uses, so the slice height
        // layout fills against is the one the pages are actually drawn at.
        let page_height =
            options.page_content_height(list.content_size.width.max(list.viewport.width));
        let boundaries = self.budgeted_page_boundaries(page_height);
        oxidepage_export_pdf::export_paginated(&list, options, &boundaries)
    }

    /// `options` with the document's `@page` rules applied (ADR-0041): their
    /// margins always, their `size` when [`PdfOptions::prefer_css_page_size`]
    /// asks for it — Chrome's split, where `@page` margins override the print
    /// settings' and the paper is the caller's unless it prefers the CSS one.
    ///
    /// Only selector-less `@page` rules count, since every page of an export
    /// shares one paper and one set of margins. A percentage margin resolves
    /// against the final paper: its width for left and right, its height for
    /// top and bottom.
    #[must_use]
    pub fn pdf_options_with_css_page(&self, options: &PdfOptions) -> PdfOptions {
        use oxidepage_style::page_rules::{Orientation, PageSize};

        let style = self.shared.style.borrow().page_style();
        let mut out = *options;
        if options.prefer_css_page_size {
            match style.size {
                None | Some(PageSize::Auto) => {}
                Some(PageSize::Orientation(orientation)) => {
                    out.landscape = orientation == Orientation::Landscape;
                }
                Some(PageSize::Lengths { width, height }) if width > 0.0 && height > 0.0 => {
                    out.paper = oxidepage_export_pdf::PaperSize { width, height };
                    out.landscape = false;
                }
                Some(PageSize::Lengths { .. }) => {}
                Some(PageSize::Named { size, orientation }) => {
                    let (width, height) = size.size_px();
                    out.paper = oxidepage_export_pdf::PaperSize { width, height };
                    out.landscape = orientation == Some(Orientation::Landscape);
                }
            }
        }
        let (width, height) = out.paper_size();
        let [top, right, bottom, left] = style.margins;
        if let Some(m) = top {
            out.margins.top = m.resolve(height);
        }
        if let Some(m) = right {
            out.margins.right = m.resolve(width);
        }
        if let Some(m) = bottom {
            out.margins.bottom = m.resolve(height);
        }
        if let Some(m) = left {
            out.margins.left = m.resolve(width);
        }
        out
    }

    /// Where the current document would break onto pages for a slice of
    /// `page_height` document CSS px (reflows first): `n + 1` offsets for `n`
    /// pages. [`Page::pdf`] feeds these to the exporter; an embedder laying out
    /// its own print preview wants the same numbers.
    #[must_use]
    pub fn page_boundaries(&self, page_height: f32) -> Vec<f32> {
        // Armed here so the flush and the pagination pass share one deadline,
        // exactly as in [`Page::pdf`].
        let _budget = oxidepage_layout::arm_layout_budget(self.layout_budget.get());
        self.flush_layout();
        self.budgeted_page_boundaries(page_height)
    }

    /// [`layout::pagination`](oxidepage_layout::pagination)'s pass, under the
    /// page's layout budget and its own landing pad.
    ///
    /// It needs one of each: the pass walks the box tree and checks the same
    /// deadline every other loop in the crate does (ADR-0037 D2), and it runs
    /// *outside* `reflow`, so nothing else would catch the abort — an
    /// uncaught one would kill the page thread, the failure mode this whole
    /// boundary exists to remove. Unwind safety: the pass only reads the tree
    /// and builds a `Vec`, which is dropped, so an abort leaves nothing behind.
    ///
    /// Both callers above arm the budget first, so the `arm` here is a no-op
    /// for them and the fallback for a future direct one.
    fn budgeted_page_boundaries(&self, page_height: f32) -> Vec<f32> {
        let _budget = oxidepage_layout::arm_layout_budget(self.layout_budget.get());
        let layout = self.shared.layout.borrow();
        match oxidepage_layout::catch_layout_abort(|| layout.page_boundaries(page_height)) {
            Ok(boundaries) => boundaries,
            Err(reason) => {
                self.note_layout_abort(reason);
                // The document on one page — the same answer pagination itself
                // gives for a degenerate `page_height`. The caller's artifact
                // is failed by the recorded abort, not by these numbers.
                let (_, extent) = layout.document_content_extent();
                vec![0.0, extent.max(layout.viewport().height).max(0.0)]
            }
        }
    }

    /// Builds a display list covering the whole document (unscrolled), after
    /// forcing a rendering opportunity. Not cached: the cache holds the
    /// list keyed by the paint stamp, which knows nothing about
    /// [`PaintOptions`] and cannot tell a `print_background: false` build from
    /// the ordinary one.
    fn full_page_display_list(&self, options: &PaintOptions) -> DisplayList {
        self.update_the_rendering();
        let options = PaintOptions {
            subframes: self.build_subframe_lists(options),
            ..options.clone()
        };
        let dom = self.shared.dom.borrow();
        let engine = self.shared.layout.borrow();
        build_display_list(&dom, &engine, &options)
    }

    /// Builds every nested browsing context's display list, deepest first, so a
    /// frame that itself embeds frames already carries them when its embedder
    /// splices it (ADR-0035 D7).
    ///
    /// `paint` stays a dumb consumer: it knows nothing of the frame tree and
    /// only splices the lists it is handed.
    fn build_subframe_lists(
        &self,
        options: &PaintOptions,
    ) -> std::collections::HashMap<oxidepage_base::NodeId, oxidepage_paint::SubframeList> {
        let mut lists = std::collections::HashMap::new();
        // `pre_order` is parents-first; reversing it makes it deepest-first.
        for frame in self.frames.pre_order().into_iter().rev() {
            let Some(owner) = frame.owner() else {
                continue; // the top-level context is the one being painted into
            };
            let shared = frame.shared();
            let list = {
                let dom = shared.dom.borrow();
                let engine = shared.layout.borrow();
                let nested = PaintOptions {
                    subframes: lists.clone(),
                    ..options.clone()
                };
                Arc::new(build_display_list(&dom, &engine, &nested))
            };
            let scroll = shared.layout.borrow().viewport_scroll();
            lists.insert(owner, oxidepage_paint::SubframeList { list, scroll });
        }
        lists
    }

    /// A rolling key over every nested context's paint stamp **and document
    /// scroll**.
    ///
    /// A child's scroll is baked into its embedder's list at build time — there
    /// is only one raster-time scroll — so the embedder's cache must notice it
    /// moving. This is the one place the rule "document scroll stays out of the
    /// paint stamp" inverts, and it lives here rather than in `PaintStamp` so
    /// `layout` keeps knowing nothing about frames.
    fn subframe_key(&self) -> u64 {
        let mut key: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |value: u64| {
            key ^= value;
            key = key.wrapping_mul(0x100_0000_01b3);
        };
        for frame in self.frames.pre_order() {
            if frame.owner().is_none() {
                continue;
            }
            let engine = frame.shared().layout.borrow();
            let stamp = engine.paint_stamp();
            mix(stamp.hash_value());
            let scroll = engine.viewport_scroll();
            mix(scroll.x.to_bits().into());
            mix(scroll.y.to_bits().into());
        }
        key
    }

    /// The HTML "update the rendering" step (ADR-0007 D8): give the focus to what
    /// has `autofocus`, fire pending animation-frame callbacks with the time of the
    /// frame, run a microtask checkpoint, flush layout, and refresh the cached
    /// display list when a consumer wants output.
    pub(crate) fn update_the_rendering(&self) {
        self.flush_autofocus();
        let callbacks = self.hooks.take_raf_callbacks();
        if !callbacks.is_empty() {
            // One moment for them all, which every window reads off its own
            // clock: that of `performance.now()`.
            let frame_time = Instant::now();
            self.set_animation_time(frame_time);
            // Grouped by world so each is entered once, main world first.
            // A callback is a `JsValue` of the world that registered it and can
            // be invoked nowhere else (ADR-0033 D5).
            for world in self.worlds.all() {
                if !callbacks.iter().any(|(_, w, _)| *w == world.id) {
                    continue;
                }
                self.with_cx_in(world.id, |cx| {
                    for (id, w, callback) in &callbacks {
                        if *w != world.id || self.hooks.take_raf_cancelled(*id) {
                            continue;
                        }
                        oxidepage_bindings::fire_raf_callback(cx, callback, frame_time);
                    }
                });
            }
        }
        self.flush_layout();
        // Animations have moved since the event loop did this, and the color of
        // an icon may be one of the things that they change.
        self.rasterize_inline_svgs(&self.frames.pre_order());
        self.flush_layout();
        if self.render.consumer.get() {
            self.build_cached_display_list();
        }
    }

    /// Returns the cached display list, rebuilding it if the paint stamp
    /// changed. Assumes layout is already flushed.
    fn build_cached_display_list(&self) -> Arc<DisplayList> {
        // The cache check comes **first**, and `subframe_key` is built from the
        // frames' stamps and scrolls alone — it needs none of their lists. The
        // other order repainted every nested context on every rendering
        // opportunity and every screenshot, which is exactly the work the key
        // was introduced to skip.
        // An aborted flush discarded the box tree, so painting now would put a
        // blank picture in the cache and hand it to every later consumer. The
        // previous list is stale but honest, and the abort travels to the
        // caller separately (ADR-0037 D7); with no previous list there is
        // nothing to keep and the empty document is the answer.
        if self.layout_abort_pending()
            && let Some(cached) = self.render.cache.borrow().clone()
        {
            return cached;
        }
        let subframe_key = self.subframe_key();
        let stamp = self.shared.layout.borrow().paint_stamp();
        if self.render.stamp.get() == Some(stamp)
            && self.render.subframe_key.get() == Some(subframe_key)
            && let Some(cached) = self.render.cache.borrow().clone()
        {
            return cached;
        }

        let subframes = self.build_subframe_lists(&PaintOptions::default());
        let dom = self.shared.dom.borrow();
        let engine = self.shared.layout.borrow();

        let options = PaintOptions {
            subframes,
            ..PaintOptions::default()
        };
        let list = Arc::new(build_display_list(&dom, &engine, &options));
        *self.render.cache.borrow_mut() = Some(Arc::clone(&list));
        self.render.stamp.set(Some(stamp));
        self.render.subframe_key.set(Some(subframe_key));
        list
    }
}
