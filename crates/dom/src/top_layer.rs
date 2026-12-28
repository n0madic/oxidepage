//! The top layer: the elements that a document shows above all the others,
//! whatever these are, and what a modal dialog among them takes from the rest
//! (ADR-0064).

use std::collections::HashMap;

use oxidepage_base::NodeId;
use servo_arc::Arc as ServoArc;
use style::properties::ComputedValues;

use crate::tree::{DomTree, MAX_FRAME_HOPS};

/// One element of a top layer.
struct TopLayerItem {
    element: NodeId,
    /// The style of its `::backdrop`. Stylo computes this one only when it is asked
    /// to, so it is kept here. The style engine puts it in
    /// (`StyleEngine::resolve_styles`).
    backdrop: Option<ServoArc<ComputedValues>>,
    /// The versions that the engine has computed it at.
    backdrop_computed_at: Option<(u64, u64)>,
}

/// The top layer of each document that has one, the element shown last at the end.
/// There are only modal dialogs so far.
#[derive(Default)]
pub(crate) struct TopLayers(HashMap<NodeId, Vec<TopLayerItem>>);

impl DomTree {
    /// The top layer of `document`, from the bottom up.
    pub fn top_layer(&self, document: NodeId) -> impl DoubleEndedIterator<Item = NodeId> + '_ {
        let items = self.top_layers.0.get(&document).into_iter().flatten();
        items.map(|item| item.element)
    }

    pub(crate) fn has_top_layer(&self) -> bool {
        !self.top_layers.0.is_empty()
    }

    fn top_layer_item(&self, element: NodeId) -> Option<&TopLayerItem> {
        let mut items = self.top_layers.0.values().flatten();
        items.find(|item| item.element == element)
    }

    /// Whether `element` is in the top layer of its document.
    #[must_use]
    pub fn is_in_top_layer(&self, element: NodeId) -> bool {
        self.top_layer_item(element).is_some()
    }

    /// Shows `element`, which has to be in a document that is rendered, above
    /// everything else there. For a dialog this is what makes it a modal one.
    pub fn add_to_top_layer(&mut self, element: NodeId) {
        let Some(document) = self
            .containing_document(element)
            .filter(|_| self.node(element).is_connected())
        else {
            return;
        };
        self.remove_from_top_layer(element);
        self.top_layers
            .0
            .entry(document)
            .or_default()
            .push(TopLayerItem {
                element,
                backdrop: None,
                backdrop_computed_at: None,
            });
        self.note_top_layer_changed(element);
    }

    pub fn remove_from_top_layer(&mut self, element: NodeId) {
        if self.forget_in_top_layer(element) {
            self.note_top_layer_changed(element);
        }
    }

    /// [`Self::remove_from_top_layer`] for an element that leaves its document,
    /// whose states are derived anew anyway.
    pub(crate) fn forget_in_top_layer(&mut self, element: NodeId) -> bool {
        if !self.is_in_top_layer(element) {
            return false;
        }
        self.top_layers.0.retain(|_, items| {
            items.retain(|item| item.element != element);
            !items.is_empty()
        });
        true
    }

    fn note_top_layer_changed(&mut self, element: NodeId) {
        // Its boxes go elsewhere, even if no style of it changes.
        self.bump_structure_version();
        self.update_element_state(element);
        self.note_subtree_mutation(element);
    }

    /// The modal dialog that nothing in `document` can be used beside: the one
    /// that was shown last.
    #[must_use]
    pub fn blocking_dialog(&self, document: NodeId) -> Option<NodeId> {
        self.top_layer(document).next_back()
    }

    /// Whether `node` is `ancestor` or shown in it, be it in a shadow tree or in
    /// the document of a frame there.
    #[must_use]
    pub fn is_shown_within(&self, node: NodeId, ancestor: NodeId) -> bool {
        self.documents_around(node)
            .any(|(node, _)| self.has_flat_tree_ancestor(node, ancestor))
    }

    fn has_flat_tree_ancestor(&self, node: NodeId, ancestor: NodeId) -> bool {
        std::iter::successors(Some(node), |&id| self.flat_tree_parent(id)).any(|id| id == ancestor)
    }

    /// `node` and its document, then the element that shows this document and the
    /// document of that, and so on, as far as any walk out of frames goes.
    fn documents_around(&self, node: NodeId) -> impl Iterator<Item = (NodeId, NodeId)> + '_ {
        let with_document = |node| Some((node, self.containing_document(node)?));
        std::iter::successors(with_document(node), move |&(_, document)| {
            with_document(self.owner_of_content_document(document)?)
        })
        .take(MAX_FRAME_HOPS + 1)
    }

    /// Whether a modal dialog takes `node` away from the user: it can be seen, but
    /// neither the pointer nor the focus gets to it. So it is with all of the
    /// document but the dialog and what is in it, and with the documents of the
    /// frames there.
    #[must_use]
    pub fn is_inert(&self, node: NodeId) -> bool {
        self.has_top_layer()
            && self.documents_around(node).any(|(node, document)| {
                self.blocking_dialog(document)
                    .is_some_and(|dialog| !self.has_flat_tree_ancestor(node, dialog))
            })
    }

    /// The computed style of the `::backdrop` of an element of a top layer.
    #[must_use]
    pub fn backdrop_style(&self, element: NodeId) -> Option<&ServoArc<ComputedValues>> {
        self.top_layer_item(element)?.backdrop.as_ref()
    }

    /// When [`Self::set_backdrop_style`] was last called for the element.
    #[must_use]
    pub fn backdrop_computed_at(&self, element: NodeId) -> Option<(u64, u64)> {
        self.top_layer_item(element)?.backdrop_computed_at
    }

    /// `None` if there is no style for one. `computed_at` is for the caller to tell
    /// whether it has to do this again.
    pub fn set_backdrop_style(
        &mut self,
        element: NodeId,
        computed_at: (u64, u64),
        style: Option<ServoArc<ComputedValues>>,
    ) {
        let mut items = self.top_layers.0.values_mut().flatten();
        if let Some(item) = items.find(|item| item.element == element) {
            item.backdrop = style;
            item.backdrop_computed_at = Some(computed_at);
        }
    }
}
