//! The focus: which elements take it, where it goes when an element is asked to
//! have it that cannot, and what waits to have it when the page has loaded
//! (`autofocus`).
//!
//! What this cannot know is whether an element is shown, which takes its box and
//! its style: whoever asks says so.

use std::collections::{HashSet, VecDeque};

use html5ever::local_name;
use oxidepage_base::NodeId;

use crate::shadow::ShadowInit;
use crate::tree::DomTree;

/// The elements with `autofocus` that have come into the page, until one of them
/// has the focus, or something else had it first: HTML's "autofocus candidates"
/// and "autofocus processed flag" of the top-level document, whatever frame they
/// are in.
#[derive(Default)]
pub(crate) struct Autofocus {
    candidates: VecDeque<NodeId>,
    is_over: bool,
}

/// Whether an element is shown: it has a box, and is not `visibility: hidden`.
pub type IsShown<'a> = &'a dyn Fn(NodeId) -> bool;

impl DomTree {
    /// The focused element. Only a *connected* element can hold focus, so this
    /// can never hand back a detached (or freed) node — see
    /// [`clear_focus_if_disconnected`](Self::clear_focus_if_disconnected).
    #[must_use]
    pub fn focused(&self) -> Option<NodeId> {
        self.focused
            .filter(|&id| self.get(id).is_some_and(|n| n.is_connected()))
    }

    /// Moves focus, returning `(blurred, focused)` so the caller can fire the
    /// events. Re-deriving the state of both elements (and their ancestors, for
    /// `:focus-within`) is done here so `:focus` can never go stale.
    ///
    /// Focusing a disconnected element is a no-op, as in a browser.
    pub fn set_focused(&mut self, id: Option<NodeId>) -> (Option<NodeId>, Option<NodeId>) {
        let old = self.focused();
        let new = id.filter(|&id| self.get(id).is_some_and(|n| n.is_connected()));
        if old == new {
            return (None, None);
        }
        self.focused = new;
        for id in [old, new].into_iter().flatten() {
            self.note_focus_moved_around(id);
        }
        (old, new)
    }

    /// Drops focus if the focused element is no longer connected — removing the
    /// focused element must not leave `document.activeElement` naming a detached
    /// node (and, once its wrapper is collected, a freed one). Browsers move
    /// focus back to the body, which is what `focused() == None` then reports.
    ///
    /// Called from `remove_internal` *after* the detach, with the parent the
    /// subtree was removed from: the focused element's own ancestor chain no
    /// longer reaches that parent, so it cannot be used to find the elements
    /// that just lost `:focus-within`.
    ///
    /// The focused element itself needs nothing here — `remove_internal` already
    /// re-derives the removed subtree, and by then `focused()` reports `None`
    /// (it filters on connectedness), so its `:focus` bit is dropped.
    pub(crate) fn clear_focus_if_disconnected(&mut self, old_parent: NodeId) {
        let Some(focused) = self.focused else { return };
        if self.get(focused).is_some_and(|n| n.is_connected()) {
            return;
        }
        self.focused = None;
        self.note_focus_moved_around(old_parent);
    }

    /// Derives the states anew of everything that `:focus-within` may match while
    /// `id` has the focus: that goes up the flat tree. What is around it in the
    /// document goes along, for an element may leave its slot with the focus.
    fn note_focus_moved_around(&mut self, id: NodeId) {
        let mut around: Vec<NodeId> = self.flat_tree_ancestors(id).collect();
        for inner in self.with_shadow_hosts(id) {
            around.extend(self.inclusive_ancestors(inner));
        }
        for id in around {
            self.update_element_state(id);
        }
    }

    /// `id` and everything around it in the flat tree, the innermost first.
    pub(crate) fn flat_tree_ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(Some(id), |&id| self.flat_tree_parent(id))
    }

    /// `id`, then the host of the shadow tree that it is in, and so on outwards.
    pub fn with_shadow_hosts(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(Some(id), |&id| {
            self.shadow_host(self.containing_shadow_root(id)?)
        })
    }

    /// `id` as `tree` sees it: itself, or the host of the shadow tree in `tree`
    /// that it is in. `None` if it is not in there.
    #[must_use]
    pub fn as_seen_from(&self, id: NodeId, tree: NodeId) -> Option<NodeId> {
        self.with_shadow_hosts(id)
            .find(|&id| self.inclusive_ancestors(id).last() == Some(tree))
    }

    /// Whether `host` leaves the focus to what is in its shadow tree
    /// (`delegatesFocus`).
    #[must_use]
    pub fn delegates_focus(&self, host: NodeId) -> bool {
        self.shadow_root(host)
            .and_then(|root| self.shadow_init(root))
            .is_some_and(
                |ShadowInit {
                     delegates_focus, ..
                 }| delegates_focus,
            )
    }

    /// Whether `host` has the focus because an element of its shadow tree does,
    /// or of a shadow tree in there.
    pub fn has_delegated_focus(&self, host: NodeId, focused: NodeId) -> bool {
        self.delegates_focus(host)
            && self
                .with_shadow_hosts(focused)
                .skip(1)
                .any(|around| around == host)
    }

    /// Whether the element itself can have the focus, if it is shown.
    ///
    /// The set is deliberately the one this engine actually implements: form
    /// controls that are not `actually_disabled`, hyperlinks with an `href`,
    /// the summary of a `<details>`, an open `<dialog>`, frames, media with
    /// controls, what can be edited, and anything carrying a `tabindex`
    /// attribute, unless a modal dialog is in the way. An element with
    /// `tabindex="-1"` *is* focusable (script and clicks can focus it) but
    /// is not in the sequential order — see [`DomTree::tab_index`]. The host of a
    /// shadow tree with `delegatesFocus` never is ([`Self::focus_target`]).
    #[must_use]
    pub fn is_focusable(&self, id: NodeId) -> bool {
        self.takes_part_in_focus(id) && !self.delegates_focus(id)
    }

    fn takes_part_in_focus(&self, id: NodeId) -> bool {
        let Some(el) = self.get(id).and_then(|n| n.as_element()) else {
            return false;
        };
        if !self.get(id).is_some_and(|n| n.is_connected()) || self.is_inert(id) {
            return false;
        }
        if el.has_attr(local_name!("tabindex")) {
            return !self.is_actually_disabled(id);
        }
        if !el.is_html_element() {
            return false;
        }
        if self.is_editing_host(id) {
            return true;
        }
        match &**el.local_name() {
            "input" => {
                // A hidden input has no box and cannot be focused; every other
                // type can, unless disabled.
                crate::input_type(el) != "hidden" && !self.is_actually_disabled(id)
            }
            "button" | "select" | "textarea" => !self.is_actually_disabled(id),
            "a" | "area" => el.has_attr(local_name!("href")),
            "summary" => self.details_of_summary(id).is_some(),
            // It takes a click that nothing in it does, and the focus when there
            // is nothing in it to have it.
            "dialog" => self.is_open_dialog(id),
            "iframe" => el.content_document.is_some(),
            "audio" | "video" => el.has_attr(local_name!("controls")),
            _ => false,
        }
    }

    /// What has the focus after `id` is asked to have it: HTML's "get the
    /// focusable area", which for the host of a shadow tree with `delegatesFocus`
    /// is in there. `None` if there is nothing.
    #[must_use]
    pub fn focus_target(&self, id: NodeId, is_shown: IsShown<'_>) -> Option<NodeId> {
        if self.is_focusable(id) {
            return is_shown(id).then_some(id);
        }
        if !self.delegates_focus(id) {
            return None;
        }
        self.focused()
            .filter(|&focused| self.has_delegated_focus(id, focused))
            .or_else(|| self.focus_delegate(id, is_shown))
    }

    /// HTML's "focus delegate": what in `id` has the focus for it. In a dialog that
    /// is something that `Tab` stops at. A shadow tree in there is not looked
    /// into, but by way of a host that delegates.
    ///
    /// How deep such hosts are in each other is up to the page, so this does not
    /// recurse, and it looks into each of them once.
    #[must_use]
    pub fn focus_delegate(&self, id: NodeId, is_shown: IsShown<'_>) -> Option<NodeId> {
        let focused = self.focused();
        let around_focused: HashSet<NodeId> = focused
            .into_iter()
            .flat_map(|focused| self.with_shadow_hosts(focused).skip(1))
            .collect();
        let mut open = vec![self.focus_candidates(id)];
        while let Some(candidates) = open.last_mut() {
            let Some(id) = candidates.next() else {
                open.pop();
                continue;
            };
            if self.is_focusable(id) {
                if is_shown(id) {
                    return Some(id);
                }
            } else if self.delegates_focus(id) {
                if around_focused.contains(&id) {
                    return focused;
                }
                open.push(self.focus_candidates(id));
            }
        }
        None
    }

    /// What in `id` may have the focus for it, in the order of preference: what has
    /// `autofocus`, then the rest. Nothing comes twice: a host that has nothing to
    /// focus has nothing the second time either.
    fn focus_candidates(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let tab_stops_only = self.is_dialog(id);
        let within = self.shadow_root(id).unwrap_or(id);
        let inside = move || self.inclusive_descendants(within).skip(1);
        let preferred = inside().filter(|&id| self.has_autofocus(id));
        let others = inside().filter(move |&id| {
            !self.has_autofocus(id)
                && (!tab_stops_only || self.delegates_focus(id) || self.tab_index(id).is_some())
        });
        preferred.chain(others)
    }

    /// The element's `tabindex` for sequential navigation: the parsed attribute,
    /// or the default for a natively focusable element (0). `None` means the
    /// element is not reachable by Tab at all.
    #[must_use]
    pub fn tab_index(&self, id: NodeId) -> Option<i32> {
        let el = self.get(id).and_then(|n| n.as_element())?;
        if let Some(attr) = el.attr(&crate::node::attr_name(local_name!("tabindex"))) {
            // A malformed value is ignored, leaving the native default.
            if let Ok(value) = attr.trim().parse::<i32>() {
                return (value >= 0 && self.takes_part_in_focus(id)).then_some(value);
            }
        }
        // A dialog has the focus only if nothing in it can.
        let is_stop = !self.is_dialog(id) || self.is_editing_host(id);
        (is_stop && self.takes_part_in_focus(id)).then_some(0)
    }

    /// Whether the user may edit what is in the element, by its own word.
    fn is_editing_host(&self, id: NodeId) -> bool {
        self.get(id)
            .and_then(|node| node.as_element())
            .filter(|el| el.is_html_element())
            .and_then(|el| el.attr(&crate::node::attr_name("contenteditable".into())))
            .is_some_and(|value| !value.eq_ignore_ascii_case("false"))
    }

    /// The sequential focus order: the elements `Tab` visits, in order.
    ///
    /// HTML's rule, and the ordering real pages depend on: **positive
    /// `tabindex` first, ascending**, ties broken by document order; then
    /// everything with `tabindex="0"` or a native default, in document order.
    /// `tabindex="-1"` is focusable but absent here — that is exactly what the
    /// negative value means.
    #[must_use]
    pub fn sequential_focus_order(&self) -> Vec<NodeId> {
        let Some(root) = self.document_element() else {
            return Vec::new();
        };
        let mut ordered: Vec<(i32, usize, NodeId)> = Vec::new();
        for (position, id) in self.inclusive_descendants(root).enumerate() {
            if let Some(index) = self.tab_index(id) {
                ordered.push((index, position, id));
            }
        }
        // Positive indices sort before the zero/native group, ascending; within
        // a group, document order.
        ordered.sort_by_key(|&(index, position, _)| {
            let group = if index > 0 { 0 } else { 1 };
            (group, if index > 0 { index } else { 0 }, position)
        });
        ordered.into_iter().map(|(_, _, id)| id).collect()
    }

    pub(crate) fn has_autofocus(&self, id: NodeId) -> bool {
        self.get(id)
            .and_then(|node| node.as_element())
            .is_some_and(|el| el.has_attr(local_name!("autofocus")))
    }

    /// An element has come into a rendered document.
    pub(crate) fn note_autofocus(&mut self, id: NodeId) {
        if !self.autofocus.is_over && self.has_autofocus(id) {
            self.autofocus.candidates.push_back(id);
        }
    }

    /// The first of the elements that wait to have the focus, if any does.
    #[must_use]
    pub fn autofocus_candidate(&self) -> Option<NodeId> {
        self.autofocus.candidates.front().copied()
    }

    /// Passes over [`Self::autofocus_candidate`].
    pub fn drop_autofocus_candidate(&mut self) {
        self.autofocus.candidates.pop_front();
    }

    /// Nothing has the focus for its `autofocus` any more on this page.
    pub fn end_autofocus(&mut self) {
        self.autofocus = Autofocus {
            candidates: VecDeque::new(),
            is_over: true,
        };
    }
}
