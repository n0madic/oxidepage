//! `autofocus`: the first element with it that can have the focus gets it when the
//! page is shown for the first time, unless something else had it before. HTML's
//! "flush autofocus candidates", a part of "update the rendering".

use oxidepage_base::NodeId;

use crate::{Page, fragment_of, percent_decode, report_throw};

impl Page {
    /// The element whose turn it is. `None` as long as its document waits for a
    /// style sheet, which may be what hides it.
    fn autofocus_candidate(&self) -> Option<NodeId> {
        let candidate = self.shared.dom.borrow().autofocus_candidate()?;
        let is_ready = match self.frame_of(candidate) {
            Some(frame) => self
                .frames_to_render()
                .iter()
                .any(|ready| ready.id() == frame.id()),
            // It has gone, and is passed over.
            None => true,
        };
        is_ready.then_some(candidate)
    }

    /// Whether the page has to be rendered for an element to get the focus.
    pub(crate) fn awaits_autofocus(&self) -> bool {
        self.autofocus_candidate().is_some()
    }

    pub(crate) fn flush_autofocus(&self) {
        while let Some(candidate) = self.autofocus_candidate() {
            if self.shared.dom.borrow().focused().is_some() || self.has_fragment_target() {
                self.shared.dom.borrow_mut().end_autofocus();
                return;
            }
            self.shared.dom.borrow_mut().drop_autofocus_candidate();
            if !self.may_focus_automatically(candidate) {
                continue;
            }
            let world = self.world_of_node(candidate);
            let given = self
                .with_cx_in(world, |cx| {
                    oxidepage_bindings::focus_automatically(cx, candidate)
                })
                .unwrap_or(Ok(false));
            match given {
                Ok(false) => {}
                Ok(true) => return,
                Err(throw) => {
                    report_throw(&self.hooks, throw);
                    return;
                }
            }
        }
    }

    /// Whether `element` is shown in this page, and nowhere in a document of
    /// another site.
    fn may_focus_automatically(&self, element: NodeId) -> bool {
        let is_connected = self
            .shared
            .dom
            .borrow()
            .get(element)
            .is_some_and(oxidepage_dom::Node::is_connected);
        if !is_connected {
            return false;
        }
        let Some(frame) = self.frame_of(element) else {
            return false;
        };
        let frames = self.frames.pre_order();
        let parent_of = |id| frames.iter().find(|frame| frame.id() == id);
        let mut above = frame.shared().parent_frame();
        while let Some(parent) = above.and_then(parent_of) {
            if !frame.shared().is_same_origin(parent.shared()) {
                return false;
            }
            above = parent.shared().parent_frame();
        }
        true
    }

    /// Whether the address of the page points at an element of it, which the user
    /// means to see.
    fn has_fragment_target(&self) -> bool {
        let fragment = {
            let dom = self.shared.dom.borrow();
            fragment_of(dom.document_url_of(dom.document()))
        };
        fragment.is_some_and(|fragment| self.fragment_target(&percent_decode(&fragment)).is_some())
    }
}
