//! `<dialog>`: what it remembers besides its attributes, and where the focus goes
//! when it is shown (ADR-0064).

use html5ever::local_name;
use oxidepage_base::NodeId;

use crate::focus::IsShown;
use crate::tree::DomTree;

/// What a dialog has that no attribute says.
#[derive(Clone, Debug, Default)]
pub struct DialogState {
    /// `returnValue`.
    return_value: String,
    /// What had the focus when the dialog was shown, to give it back to.
    previously_focused: Option<NodeId>,
}

impl DomTree {
    #[must_use]
    pub fn is_dialog(&self, id: NodeId) -> bool {
        self.is_html_element(id, &local_name!("dialog"))
    }

    /// Whether `id` is a `<dialog>` that is open, as a modal one or not.
    #[must_use]
    pub fn is_open_dialog(&self, id: NodeId) -> bool {
        self.is_dialog(id) && self.has_plain_attr(id, local_name!("open"))
    }

    /// The innermost `<dialog>` that `node` is in.
    #[must_use]
    pub fn dialog_around(&self, node: NodeId) -> Option<NodeId> {
        self.ancestors(node).find(|&id| self.is_dialog(id))
    }

    fn dialog_state(&self, dialog: NodeId) -> Option<&DialogState> {
        self.get(dialog)?.as_element()?.dialog.as_deref()
    }

    fn dialog_state_mut(&mut self, dialog: NodeId) -> Option<&mut DialogState> {
        let el = self.arena.node_mut(dialog).as_element_mut()?;
        Some(el.dialog.get_or_insert_default())
    }

    #[must_use]
    pub fn dialog_return_value(&self, dialog: NodeId) -> &str {
        self.dialog_state(dialog)
            .map_or("", |state| &state.return_value)
    }

    pub fn set_dialog_return_value(&mut self, dialog: NodeId, value: String) {
        if let Some(state) = self.dialog_state_mut(dialog) {
            state.return_value = value;
        }
    }

    /// Remembers what has the focus now, for [`Self::take_previously_focused`]. It
    /// is not for a dialog to give it back to another document.
    pub fn remember_focused(&mut self, dialog: NodeId) {
        let document = self.containing_document(dialog);
        let focused = self
            .focused()
            .filter(|&focused| self.containing_document(focused) == document);
        if let Some(state) = self.dialog_state_mut(dialog) {
            state.previously_focused = focused;
        }
    }

    /// What had the focus when `dialog` was shown, if it is still there.
    pub fn take_previously_focused(&mut self, dialog: NodeId) -> Option<NodeId> {
        let previous = self.dialog_state_mut(dialog)?.previously_focused.take()?;
        self.get(previous)?.is_connected().then_some(previous)
    }

    /// What to give the focus to when `dialog` is shown: HTML's "dialog focusing
    /// steps". `None` if not even the dialog can have it.
    #[must_use]
    pub fn dialog_focus_target(&self, dialog: NodeId, is_shown: IsShown<'_>) -> Option<NodeId> {
        let inside = if self.has_autofocus(dialog) {
            None
        } else {
            self.focus_delegate(dialog, is_shown)
        };
        inside.or_else(|| self.focus_target(dialog, is_shown))
    }

    fn has_plain_attr(&self, id: NodeId, name: html5ever::LocalName) -> bool {
        self.get(id)
            .and_then(|node| node.as_element())
            .is_some_and(|el| el.has_attr(name))
    }
}
