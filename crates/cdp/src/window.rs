//! The window of a page target (ADR-0063).
//!
//! There is no screen, so a window is nothing but a size: the one the page has
//! while nothing emulates a device. Each page is alone in its own. A driver asks
//! for it before it sets a viewport, since in a browser with windows the two have
//! to agree, and it counts on the size to come back when the emulation ends.

use oxidepage_engine::page_api::Viewport;
use oxidepage_engine::{EngineError, PageHandle};

use crate::target::TargetRegistry;

#[derive(Clone, Copy, Debug)]
pub struct Window {
    /// From 1: a driver takes 0 for "none".
    pub id: u32,
    /// `None` until someone asks, and then the page is.
    pub size: Option<Viewport>,
    /// Whether the page has the size of an emulated device instead.
    pub emulating: bool,
}

impl Window {
    #[must_use]
    pub fn new(id: u32) -> Self {
        Self {
            id,
            size: None,
            emulating: false,
        }
    }
}

/// The size of the window of `target_id`, whose page is `page`.
pub fn size(
    registry: &TargetRegistry,
    target_id: &str,
    page: &PageHandle,
) -> Result<Viewport, EngineError> {
    if let Some(size) = registry.window(target_id).and_then(|window| window.size) {
        return Ok(size);
    }
    // Nothing has emulated a device so far, which asks for the size first.
    let size = page.viewport()?;
    registry.update_window(target_id, |window| window.size = Some(size));
    Ok(size)
}

/// Gives the window another size, and the page too unless it emulates a device.
pub fn resize(
    registry: &TargetRegistry,
    target_id: &str,
    page: &PageHandle,
    size: Viewport,
) -> Result<(), EngineError> {
    registry.update_window(target_id, |window| window.size = Some(size));
    if registry
        .window(target_id)
        .is_some_and(|window| window.emulating)
    {
        return Ok(());
    }
    page.set_viewport(size)
}

/// Gives the page the size of a device, or with `None` that of its window again.
pub fn emulate(
    registry: &TargetRegistry,
    target_id: &str,
    page: &PageHandle,
    device: Option<Viewport>,
) -> Result<(), EngineError> {
    let own = size(registry, target_id, page)?;
    registry.update_window(target_id, |window| window.emulating = device.is_some());
    page.set_viewport(device.unwrap_or(own))
}
