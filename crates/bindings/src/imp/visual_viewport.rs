//! `VisualViewport`: the part of the page that is seen. Nothing zooms the page,
//! so that is all of its layout viewport, wherever the document is scrolled to.

use std::rc::Rc;

use oxidepage_base::Size;
use oxidepage_js::JsThrow;

use crate::cx::BindCx;
use crate::imp::geometry_support::{flush_layout, size_frame_to_owner};
use crate::state::{FrameShared, VisualViewportData};

type This = Rc<VisualViewportData>;

pub(crate) fn offset_left(_cx: &BindCx<'_>, _this: This) -> Result<f64, JsThrow> {
    Ok(0.0)
}

pub(crate) fn offset_top(_cx: &BindCx<'_>, _this: This) -> Result<f64, JsThrow> {
    Ok(0.0)
}

pub(crate) fn page_left(cx: &BindCx<'_>, this: This) -> Result<f64, JsThrow> {
    Ok(f64::from(scroll(cx, &this).0))
}

pub(crate) fn page_top(cx: &BindCx<'_>, this: This) -> Result<f64, JsThrow> {
    Ok(f64::from(scroll(cx, &this).1))
}

pub(crate) fn width(cx: &BindCx<'_>, this: This) -> Result<f64, JsThrow> {
    Ok(f64::from(size(cx, &this).width))
}

pub(crate) fn height(cx: &BindCx<'_>, this: This) -> Result<f64, JsThrow> {
    Ok(f64::from(size(cx, &this).height))
}

pub(crate) fn scale(cx: &BindCx<'_>, this: This) -> Result<f64, JsThrow> {
    Ok(if frame_of(cx, &this).is_some() {
        1.0
    } else {
        0.0
    })
}

/// The frame whose viewport this is, unless its window is gone: a frame shows
/// other documents after that one, each with a viewport object of its own.
fn frame_of(cx: &BindCx<'_>, this: &VisualViewportData) -> Option<Rc<FrameShared>> {
    this.wrapper.borrow().as_ref()?;
    cx.frame_state(this.frame)
}

fn scroll(cx: &BindCx<'_>, this: &VisualViewportData) -> (f32, f32) {
    frame_of(cx, this).map_or((0.0, 0.0), |frame| {
        flush_layout(cx, frame.document(), |_, layout| {
            let scroll = layout.viewport_scroll();
            (scroll.x, scroll.y)
        })
    })
}

fn size(cx: &BindCx<'_>, this: &VisualViewportData) -> Size {
    frame_of(cx, this).map_or(Size::ZERO, |frame| {
        size_frame_to_owner(cx, &frame);
        let viewport = frame.layout.borrow().viewport();
        Size::new(viewport.width, viewport.height)
    })
}
