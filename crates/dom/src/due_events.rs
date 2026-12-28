//! Events that elements are owed for what has happened to them, each of them a
//! task of its own: `toggle` of a `<details>` or a `<dialog>`, and `close` of a
//! dialog (ADR-0063, ADR-0064).

use std::collections::{BTreeMap, HashMap};

use oxidepage_base::NodeId;

use crate::tree::DomTree;

/// An element that was opened or closed, for the `toggle` event of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Toggle {
    pub element: NodeId,
    pub was_open: bool,
    pub is_open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DueEvent {
    Toggle(Toggle),
    /// `close`, of a dialog.
    Close(NodeId),
}

/// The events nobody has been told of yet, by number. There is one `toggle` for
/// an element, however often it was opened and closed since the last, at the
/// place of its latest change.
#[derive(Debug, Default)]
pub(crate) struct DueEvents {
    in_order: BTreeMap<u64, DueEvent>,
    toggles: HashMap<NodeId, u64>,
    next: u64,
}

impl DueEvents {
    fn push(&mut self, event: DueEvent) -> u64 {
        let number = self.next;
        self.in_order.insert(number, event);
        self.next += 1;
        number
    }

    /// Whether no `toggle` was due for the element before.
    fn push_toggle(&mut self, element: NodeId, is_open: bool) -> bool {
        let earlier = self
            .toggles
            .get(&element)
            .copied()
            .and_then(|number| self.take(number));
        let was_open = match earlier {
            Some(DueEvent::Toggle(earlier)) => earlier.was_open,
            _ => !is_open,
        };
        let number = self.push(DueEvent::Toggle(Toggle {
            element,
            was_open,
            is_open,
        }));
        self.toggles.insert(element, number);
        earlier.is_none()
    }

    fn take(&mut self, number: u64) -> Option<DueEvent> {
        let event = self.in_order.remove(&number)?;
        if let DueEvent::Toggle(toggle) = event {
            self.toggles.remove(&toggle.element);
        }
        Some(event)
    }
}

impl DomTree {
    /// `element` was opened or closed just now. Pins it, for nothing may refer to
    /// it any more, until [`Self::take_due_event`].
    pub fn note_toggle(&mut self, element: NodeId, is_open: bool) {
        if self.due_events.push_toggle(element, is_open) {
            self.pin(element);
        }
    }

    /// `dialog` was closed just now. Pins it as [`Self::note_toggle`] does.
    pub fn note_closed(&mut self, dialog: NodeId) {
        self.due_events.push(DueEvent::Close(dialog));
        self.pin(dialog);
    }

    /// The numbers of the events that are due, in their order, and the elements
    /// they are for.
    #[must_use]
    pub fn due_events(&self) -> Vec<(u64, NodeId)> {
        let events = self.due_events.in_order.iter();
        events
            .map(|(&number, event)| match *event {
                DueEvent::Toggle(toggle) => (number, toggle.element),
                DueEvent::Close(dialog) => (number, dialog),
            })
            .collect()
    }

    /// Whether [`Self::due_events`] has any.
    #[must_use]
    pub fn has_due_events(&self) -> bool {
        !self.due_events.in_order.is_empty()
    }

    /// Takes an event out of the queue: right before it is dispatched, or what
    /// script does until then would be told of twice. `None` if there is a later
    /// one instead of it. It carries a pin that the caller must release.
    #[must_use]
    pub fn take_due_event(&mut self, number: u64) -> Option<DueEvent> {
        self.due_events.take(number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::Arena;
    use crate::node::{Node, NodeData};

    #[test]
    fn the_last_of_several_changes_is_told_from_the_first_state() {
        let mut arena = Arena::with_generation_base(std::num::NonZeroU32::MIN);
        let mut node = || arena.alloc(Node::new(NodeData::Text("".into())));
        let (a, b) = (node(), node());
        let mut queue = DueEvents::default();
        assert!(queue.push_toggle(a, true));
        assert!(queue.push_toggle(b, false));
        assert!(!queue.push_toggle(a, false));
        queue.push(DueEvent::Close(a));
        assert!(!queue.push_toggle(a, true));
        let told = |element, was_open, is_open| {
            DueEvent::Toggle(Toggle {
                element,
                was_open,
                is_open,
            })
        };
        let in_order: Vec<_> = queue.in_order.values().copied().collect();
        assert_eq!(
            in_order,
            [
                told(b, true, false),
                DueEvent::Close(a),
                told(a, false, true)
            ]
        );
        assert_eq!(queue.take(0), None, "there is a later one");
        let last = queue.next - 1;
        assert_eq!(queue.take(last), Some(told(a, false, true)));
        assert_eq!(queue.take(last), None);
        assert!(queue.push_toggle(a, false), "it starts anew");
        assert_eq!(queue.take(last + 1), Some(told(a, true, false)));
        assert_eq!((queue.in_order.len(), queue.toggles.len()), (2, 1));
    }
}
