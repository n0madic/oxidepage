//! What windows that share a runtime share beside it (ADR-0054).
//!
//! The windows of one origin are realms of one runtime, so script passes
//! objects between them as it likes. Whatever is keyed by such an object, or is
//! told of its end by the runtime's one collector, exists once for all of them:
//! it is here, the listeners at a node included. Everything else — timers,
//! requests, the hold on a node's wrapper — belongs to the window that made it,
//! and goes with it.
//!
//! A world that shares its runtime with no other is alone in its group.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use oxidepage_base::{FrameId, NodeId};
use oxidepage_dom::DomTree;
use oxidepage_js::JsValue;

use crate::events::{EventTargetKey, ListenerRegistry};
use crate::state::{HostData, WorldId, WorldState};

type SameObjects = HashMap<(NodeId, &'static str), (WorldId, JsValue)>;

/// The worlds of one runtime, and what they have in common.
#[derive(Default)]
pub struct RealmGroup {
    /// Oldest first. A world is taken out when it ends ([`Self::leave`]).
    members: RefCell<Vec<Weak<WorldState>>>,
    pub(crate) slab: RefCell<Slab>,
    /// `[SameObject]` wrapper cache: (node, member) → the world that made the
    /// wrapper, and the wrapper. The generation in the [`NodeId`] guards
    /// against a freed node's slot being reused by a node that would inherit
    /// the cached wrapper.
    same_object: RefCell<SameObjects>,
    pub(crate) listeners: RefCell<ListenerRegistry>,
    /// The DOM spec's "mutation observer microtask queued" flag, one per agent.
    /// Set when a record is queued and the compound microtask is enqueued;
    /// cleared when that microtask runs, so at most one is outstanding.
    pub(crate) mutation_microtask_queued: Cell<bool>,
}

impl RealmGroup {
    #[must_use]
    pub fn new() -> Rc<Self> {
        Rc::default()
    }

    pub(crate) fn join(&self, world: &Rc<WorldState>) {
        self.members.borrow_mut().push(Rc::downgrade(world));
    }

    /// The live worlds, oldest first.
    pub(crate) fn members(&self) -> Vec<Rc<WorldState>> {
        let members = self.members.borrow();
        members.iter().filter_map(Weak::upgrade).collect()
    }

    /// Whether `world` is one of these, and so may be given their values.
    pub(crate) fn has(&self, world: WorldId) -> bool {
        self.any(|member| member.id == world)
    }

    /// Whether any world but one is here.
    pub(crate) fn is_shared(&self) -> bool {
        self.members.borrow().len() > 1
    }

    /// The world here that is the window of `frame`'s document.
    pub(crate) fn window_of(&self, frame: FrameId) -> Option<Rc<WorldState>> {
        let members = self.members.borrow();
        members
            .iter()
            .filter_map(Weak::upgrade)
            .find(|member| member.frame.frame() == frame && member.is_main())
    }

    /// The world here to deliver an event about `frame`'s document in: one of
    /// that frame, or else the oldest. `None` once all are gone.
    pub(crate) fn speaker_for(&self, frame: FrameId) -> Option<WorldId> {
        let members = self.members();
        let own = members.iter().find(|m| m.frame.frame() == frame);
        own.or(members.first()).map(|member| member.id)
    }

    /// The world here whose definition the custom element `node` is of. `None`
    /// once that window is gone, and its callbacks with it.
    pub(crate) fn maker_of(&self, node: NodeId) -> Option<Rc<WorldState>> {
        let members = self.members();
        members
            .into_iter()
            .find(|member| member.custom_wrappers.borrow().contains_key(&node))
    }

    fn any(&self, test: impl Fn(&WorldState) -> bool) -> bool {
        let members = self.members.borrow();
        members
            .iter()
            .filter_map(Weak::upgrade)
            .any(|member| test(&member))
    }

    /// Lets go of every value that is here on account of `world`, which is
    /// ending while the runtime lives on.
    ///
    /// The objects it made that are only data stay usable by whoever still has
    /// them; those that would call script, or give out a value of it, do not.
    ///
    /// What listens goes with the window that added it, and with the one it
    /// listens *to*: a `FrameId` outlives the window, and the frame's next
    /// document may be another site's. That of the nodes in the document that
    /// ends is for [`Self::forget_document`], as only the embedder knows which
    /// one that is.
    pub(crate) fn leave(&self, world: &WorldState) {
        self.members
            .borrow_mut()
            .retain(|member| member.upgrade().is_some_and(|member| member.id != world.id));
        if self.members.borrow().is_empty() {
            let dropped = (self.slab.borrow_mut().take(), self.listeners.take());
            self.same_object.take();
            // Outside the borrows: dropping an event unpins a node.
            drop(dropped);
            return;
        }
        self.same_object
            .borrow_mut()
            .retain(|_, (owner, _)| *owner != world.id);
        let objects = self.slab.borrow_mut().take_values_of(world.id);
        let window = EventTargetKey::Window(world.frame.frame());
        let callbacks = self.listeners.borrow_mut().remove_where(|target, owner| {
            owner == world.id
                || target == window
                || target
                    .slab_key()
                    .is_some_and(|key| objects.iter().any(|(gone, _)| *gone == key))
        });
        drop((objects, callbacks));
    }

    /// Lets go of what listens at the nodes in `document`, which a window of
    /// this runtime has shown until now.
    ///
    /// Script of another window put some of it there, and what that refers to
    /// is mostly the document itself, which would then never be freed.
    pub(crate) fn forget_document(&self, dom: &DomTree, document: NodeId) {
        let callbacks = self
            .listeners
            .borrow_mut()
            .remove_where(|target, _| match target {
                EventTargetKey::Node(node) => {
                    dom.get(node).is_none() || dom.shadow_including_root(node) == document
                }
                _ => false,
            });
        drop(callbacks);
    }

    /// Lets go of what listened at nodes that are gone, if there may be enough
    /// of it to be worth looking for.
    ///
    /// [`Self::forget_node`] sees only the nodes whose own wrapper was the last
    /// thing to hold them, and not those that were freed along with it.
    pub(crate) fn sweep_listeners(&self, dom: &RefCell<DomTree>) {
        if !self.listeners.borrow().has_grown() {
            return;
        }
        let callbacks = {
            let dom = dom.borrow();
            self.listeners.borrow_mut().remove_where(
                |target, _| matches!(target, EventTargetKey::Node(node) if dom.get(node).is_none()),
            )
        };
        drop(callbacks);
    }

    pub(crate) fn same_object(&self, node: NodeId, member: &'static str) -> Option<JsValue> {
        let cache = self.same_object.borrow();
        cache.get(&(node, member)).map(|(_, value)| value.clone())
    }

    pub(crate) fn keep_same_object(
        &self,
        world: WorldId,
        node: NodeId,
        member: &'static str,
        value: JsValue,
    ) {
        self.same_object
            .borrow_mut()
            .insert((node, member), (world, value));
    }

    /// Forgets the wrappers cached for a node that is gone, and what listened
    /// at it.
    pub(crate) fn forget_node(&self, node: NodeId) {
        self.same_object
            .borrow_mut()
            .retain(|(owner, _), _| *owner != node);
        self.forget_target(EventTargetKey::Node(node));
    }

    /// Forgets what listened at a target that is gone.
    pub(crate) fn forget_target(&self, target: EventTargetKey) {
        let callbacks = self.listeners.borrow_mut().remove_target(target);
        drop(callbacks);
    }
}

/// Key-addressed storage for non-node host data.
#[derive(Default)]
pub(crate) struct Slab {
    next: u64,
    entries: HashMap<u64, Entry>,
}

struct Entry {
    /// The world whose values the data may hold.
    world: WorldId,
    data: HostData,
}

impl Slab {
    pub fn insert(&mut self, world: WorldId, data: HostData) -> u64 {
        let key = self.next;
        self.next += 1;
        self.entries.insert(key, Entry { world, data });
        key
    }

    pub fn get(&self, key: u64) -> Option<&HostData> {
        self.entries.get(&key).map(|entry| &entry.data)
    }

    pub fn remove(&mut self, key: u64) -> Option<HostData> {
        self.entries.remove(&key).map(|entry| entry.data)
    }

    /// Everything, with the runtime about to go. The keys are not used again.
    fn take(&mut self) -> Vec<HostData> {
        self.entries.drain().map(|(_, entry)| entry.data).collect()
    }

    /// The objects of `world` that are nothing without its values, with their
    /// keys. The rest forget what they had cached.
    fn take_values_of(&mut self, world: WorldId) -> Vec<(u64, HostData)> {
        self.entries
            .extract_if(|_, entry| entry.world == world && !entry.data.forget_values())
            .map(|(key, entry)| (key, entry.data))
            .collect()
    }
}
