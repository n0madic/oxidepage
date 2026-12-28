//! `<details>`: which child is its summary, and what it hides while it is closed
//! (ADR-0063).

use html5ever::local_name;
use oxidepage_base::NodeId;

use crate::tree::DomTree;

impl DomTree {
    fn is_details(&self, id: NodeId) -> bool {
        self.is_html_element(id, &local_name!("details"))
    }

    /// Whether `id` is a `<details>` that is open.
    #[must_use]
    pub fn is_open_details(&self, id: NodeId) -> bool {
        self.is_details(id)
            && self
                .get(id)
                .and_then(|node| node.as_element())
                .is_some_and(|el| el.has_attr(local_name!("open")))
    }

    /// Whether `id` is a `<details>` that shows its summary only.
    #[must_use]
    pub fn is_closed_details(&self, id: NodeId) -> bool {
        self.is_details(id) && !self.is_open_details(id)
    }

    /// The summary of a `<details>`: the first `<summary>` among its children.
    #[must_use]
    pub fn details_summary(&self, details: NodeId) -> Option<NodeId> {
        if !self.is_details(details) {
            return None;
        }
        self.children(details)
            .find(|&child| self.is_html_element(child, &local_name!("summary")))
    }

    /// The `<details>` that `id` is the summary of.
    #[must_use]
    pub fn details_of_summary(&self, id: NodeId) -> Option<NodeId> {
        let details = self.get(id)?.parent()?;
        (self.details_summary(details) == Some(id)).then_some(details)
    }

    /// The children of `node` that boxes are made for inside its own: those of
    /// the flat tree, but for what a closed `<details>` hides, and what is in the
    /// top layer, whose boxes are elsewhere.
    ///
    /// The flat tree itself has them all. They keep their computed styles, as
    /// the skipped contents of `content-visibility: hidden` do, which is how
    /// HTML hides them.
    #[must_use]
    pub fn rendered_children(&self, node: NodeId) -> Vec<NodeId> {
        let mut children = if self.is_closed_details(node) {
            self.details_summary(node).into_iter().collect()
        } else {
            self.flat_tree_children(node)
        };
        if self.has_top_layer() {
            children.retain(|&child| !self.is_in_top_layer(child));
        }
        children
    }

    /// Whether `node` is in a part of a `<details>` that is closed.
    #[must_use]
    pub fn is_hidden_by_details(&self, node: NodeId) -> bool {
        let mut child = node;
        while let Some(parent) = self.flat_tree_parent(child) {
            if self.is_closed_details(parent) && self.details_summary(parent) != Some(child) {
                return true;
            }
            child = parent;
        }
        false
    }

    /// An attribute of `element`, which was a `<details>` that was open or was
    /// not, has changed.
    pub(crate) fn note_details_attr(&mut self, element: NodeId, was_open: bool) {
        let is_open = self.is_open_details(element);
        if is_open != was_open {
            self.note_toggle(element, is_open);
        }
    }
}
