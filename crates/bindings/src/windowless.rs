//! What listens in a document that has lost its window (ADR-0054 D10).
//!
//! Script may keep a node of a frame that was removed, or that went on to
//! another document. What it listens for there goes on, as long as there is a
//! way for it to come by a node of that document.
//!
//! Rust cannot tell how long that is. The engine's collector can, but does not
//! see what Rust holds: a listener that refers to its own node would keep the
//! document, and the window it had, until the page moves on. So the functions
//! are not held from here. They are in one object per document, the *bag*, and
//! the wrapper of every node of that document holds it, in a field that script
//! does not see. Once the last wrapper goes, so do the bag and what is in it,
//! however they refer to each other.
//!
//! All of a document's functions are in one bag, because any of its nodes leads
//! to every other. The registry keeps all else about a listener, its place among
//! the others included.
//!
//! A bag is of one runtime, like the wrappers and the registry.

use std::cell::RefCell;
use std::collections::HashMap;

use oxidepage_base::NodeId;
use oxidepage_dom::DomTree;
use oxidepage_js::{JsObject, JsValue};

use crate::cx::BindCx;
use crate::events::{Callback, EventTargetKey, Taken};
use crate::group::RealmGroup;
use crate::state::{WorldId, WorldState};

/// The documents without a window that a runtime may still have nodes of.
#[derive(Default)]
pub(crate) struct Windowless {
    /// Each with its bag, if anything listens there.
    documents: RefCell<HashMap<NodeId, Option<Bag>>>,
    /// Nodes that have come into such a document or left one, and have not been
    /// seen to yet.
    readopted: RefCell<Vec<NodeId>>,
    /// Functions that nothing in the registry names any more, by the document
    /// in whose bag they are.
    stale: RefCell<Vec<(NodeId, u64)>>,
    /// The worlds that are about to end while [`keep_listening`] is at work.
    leaving: RefCell<Vec<WorldId>>,
}

enum Bag {
    /// Held by the wrappers; this is a weak reference to it.
    Weak(JsValue),
    /// Held from here: there is a wrapper that cannot hold it, being frozen. The
    /// document is not freed before the page moves on, if a function in the bag
    /// refers to it.
    Kept(JsObject),
}

impl Windowless {
    pub(crate) fn is_empty(&self) -> bool {
        self.documents.borrow().is_empty()
    }

    fn has(&self, document: NodeId) -> bool {
        self.documents.borrow().contains_key(&document)
    }

    pub(crate) fn note_readopted(&self, nodes: &[NodeId]) {
        self.readopted.borrow_mut().extend_from_slice(nodes);
    }

    /// Everything, for the caller to drop.
    #[must_use]
    pub(crate) fn take(&self) -> Self {
        Self {
            documents: RefCell::new(self.documents.take()),
            readopted: RefCell::new(self.readopted.take()),
            stale: RefCell::new(self.stale.take()),
            leaving: RefCell::default(),
        }
    }
}

impl RealmGroup {
    /// Drops what was taken out of the registry. To be called with the registry
    /// unborrowed.
    pub(crate) fn let_go(&self, taken: impl IntoIterator<Item = Taken>) {
        for (id, callback) in taken {
            // It takes script to get at a bag: `BindCx::tidy_windowless`.
            if let Callback::With(document) = callback {
                self.windowless.stale.borrow_mut().push((document, id));
            }
        }
    }

    /// Forgets the documents without a window that are gone.
    pub(crate) fn forget_dead_documents(&self, dom: &RefCell<DomTree>) {
        if self.windowless.is_empty() {
            return;
        }
        let dead: Vec<(NodeId, Option<Bag>)> = {
            let dom = dom.borrow();
            let mut documents = self.windowless.documents.borrow_mut();
            documents
                .extract_if(|&document, _| dom.get(document).is_none())
                .collect()
        };
        for (document, _bag) in dead {
            self.forget_functions_of(document);
        }
    }

    /// Takes the entries out of the registry whose function was in the bag of
    /// `document`, which is gone.
    fn forget_functions_of(&self, document: NodeId) {
        let mut registry = self.listeners.borrow_mut();
        let gone = registry.remove_where(
            |_, _, callback| matches!(callback, Callback::With(of) if *of == document),
        );
        drop(registry);
        drop(gone);
        let mut stale = self.windowless.stale.borrow_mut();
        stale.retain(|(of, _)| *of != document);
    }
}

impl WorldState {
    /// Notes for this world's runtime that `document` has lost its window, whose
    /// worlds, `leaving`, are about to end. Answers whether others have anything
    /// listening there, which is for [`keep_listening`] then.
    #[must_use]
    pub fn note_windowless(&self, document: NodeId, leaving: &[WorldId]) -> bool {
        let group = &self.group;
        group.forget_dead_documents(&self.dom);
        let mut documents = group.windowless.documents.borrow_mut();
        documents.entry(document).or_default();
        drop(documents);
        self.dom.borrow_mut().watch_adoptions_of(document);
        self.frame.global.note_windowless(group);
        let registry = group.listeners.borrow();
        registry.any(|target, owner, _| {
            !leaving.contains(&owner) && is_in(&self.dom.borrow(), target, document)
        })
    }
}

/// Whether `target` is a node of `document`.
fn is_in(dom: &DomTree, target: EventTargetKey, document: NodeId) -> bool {
    matches!(target, EventTargetKey::Node(node) if dom.containing_document(node) == Some(document))
}

/// Gives what the windows that stay have listening in `document` to its nodes to
/// hold. What the `leaving` ones have, there or in another such document, goes
/// with them in a moment ([`RealmGroup::leave`]).
pub fn keep_listening(cx: &BindCx<'_>, document: NodeId, leaving: &[WorldId]) {
    let group = &cx.state.group;
    let nodes = {
        let (registry, dom) = (group.listeners.borrow(), cx.state.dom.borrow());
        let targets = registry.targets().filter_map(|target| match target {
            EventTargetKey::Node(node) if is_in(&dom, target, document) => Some(node),
            _ => None,
        });
        targets.collect::<Vec<_>>()
    };
    group.windowless.leaving.replace(leaving.to_vec());
    cx.gather(document, &nodes, |owner| !leaving.contains(&owner));
    group.windowless.leaving.take();
}

impl BindCx<'_> {
    /// The function of the entry `id` of the registry. `None` if it is gone,
    /// with all else that listened in its document.
    ///
    /// Not to be called with the registry borrowed.
    pub(crate) fn callback(&self, id: u64, callback: &Callback) -> Option<JsValue> {
        match callback {
            Callback::Here(function) => Some(function.clone()),
            Callback::With(document) => {
                let bag = self.bag_of(*document)?;
                let function = self.scope.get(&bag, &id.to_string()).ok()?;
                (!function.is_undefined()).then_some(function)
            }
        }
    }

    /// To be called when something has been made to listen at `target`: if that
    /// is in a document without a window, the document's nodes hold it.
    pub(crate) fn after_listening(&self, target: EventTargetKey) {
        if let EventTargetKey::Node(node) = target
            && let Some(document) = self.windowless_document_of(node)
        {
            self.gather(document, &[node], |_| true);
        }
    }

    /// To be called with every new wrapper of a node.
    pub(crate) fn hold_with_document(&self, node: NodeId, wrapper: &JsValue) {
        if let Some(document) = self.windowless_document_of(node)
            && let Some(bag) = self.bag_of(document)
        {
            self.have_hold(document, &bag, vec![wrapper.clone()]);
        }
    }

    /// Sees to the nodes that have gone from one document to another, and to the
    /// functions that are not wanted any more.
    pub(crate) fn tidy_windowless(&self) {
        let windowless = &self.state.group.windowless;
        if windowless.is_empty() {
            return;
        }
        let fresh = self.state.dom.borrow_mut().take_readopted();
        if !fresh.is_empty() {
            // The DOM tells it once, and every runtime has to know.
            self.state.frame.global.note_readopted(&fresh);
        }
        let nodes = windowless.readopted.take();
        if !nodes.is_empty() {
            self.follow(&nodes);
        }
        for (document, id) in windowless.stale.take() {
            if let Some(bag) = self.bag_of(document) {
                let _ = self.delete_property(&bag, &id.to_string());
            }
        }
    }

    /// The document of `node`, if it is one without a window.
    fn windowless_document_of(&self, node: NodeId) -> Option<NodeId> {
        let windowless = &self.state.group.windowless;
        if windowless.is_empty() {
            return None;
        }
        let document = self.state.dom.borrow().containing_document(node)?;
        windowless.has(document).then_some(document)
    }

    /// The bag of `document`, if it has one. If it had, and nothing held it any
    /// more, the entries whose functions were in it go too.
    fn bag_of(&self, document: NodeId) -> Option<JsObject> {
        let group = &self.state.group;
        let weak = match group.windowless.documents.borrow().get(&document)? {
            Some(Bag::Weak(weak)) => weak.clone(),
            Some(Bag::Kept(bag)) => return Some(bag.clone()),
            None => return None,
        };
        if let Ok(JsValue::Object(bag)) = self.deref_weak(&weak) {
            return Some(bag);
        }
        self.set_bag(document, None);
        group.forget_functions_of(document);
        None
    }

    fn set_bag(&self, document: NodeId, bag: Option<Bag>) {
        let mut documents = self.state.group.windowless.documents.borrow_mut();
        let before = documents.insert(document, bag);
        drop(documents);
        drop(before);
    }

    /// An empty bag for `document`, held by the wrappers that its nodes have.
    fn new_bag(&self, document: NodeId) -> Option<JsObject> {
        // Without a prototype: that would be of some window, and keep it.
        let bag = self.scope.new_object_with_proto(None).ok()?;
        let weak = self.weak_ref(&JsValue::Object(bag.clone())).ok()?;
        let nodes = self.state.dom.borrow().pinned_in(document);
        let wrappers = nodes
            .into_iter()
            .filter_map(|node| self.peek_node_wrapper(node))
            .collect();
        self.set_bag(document, Some(Bag::Weak(weak)));
        self.have_hold(document, &bag, wrappers);
        Some(bag)
    }

    /// Has `wrappers` hold `bag`, that of `document`. If one cannot, it is held
    /// from here.
    fn have_hold(&self, document: NodeId, bag: &JsObject, wrappers: Vec<JsValue>) {
        if !self.give(wrappers, JsValue::Object(bag.clone())) {
            self.set_bag(document, Some(Bag::Kept(bag.clone())));
        }
    }

    /// Has each of `wrappers` hold `held` in place of what it holds, and answers
    /// whether they all do.
    ///
    /// The oldest window does it, as it stays the longest: the field an object
    /// got from one window is closed to the others. A node that leaves such a
    /// document when that window has gone keeps the bag, until it goes itself.
    fn give(&self, wrappers: Vec<JsValue>, held: JsValue) -> bool {
        if wrappers.is_empty() {
            return true;
        }
        let group = &self.state.group;
        let mut members = group.members().into_iter();
        let oldest = members.find(|m| !group.windowless.leaving.borrow().contains(&m.id));
        let give = |cx: &BindCx<'_>| {
            let give = cx.with_js(|js| js.give_to_hold.clone())?;
            let wrappers = cx.scope.new_array(&wrappers)?;
            cx.call_helper(&give, &[JsValue::Object(wrappers), held])
        };
        oldest
            .and_then(|oldest| self.in_member(&oldest, give))
            .is_some_and(|all| matches!(all, Ok(JsValue::Bool(true))))
    }

    /// Puts the functions that listen at `nodes`, all of `document`, in its bag,
    /// as far as they are of windows that `of` is true for.
    fn gather(&self, document: NodeId, nodes: &[NodeId], of: impl Fn(WorldId) -> bool) {
        let group = &self.state.group;
        let mut here = Vec::new();
        let registry = group.listeners.borrow();
        for &node in nodes {
            registry.for_each_at(EventTargetKey::Node(node), |id, owner, callback| {
                if let Callback::Here(function) = callback
                    && of(owner)
                {
                    here.push((node, id, function.clone()));
                }
            });
        }
        drop(registry);
        if here.is_empty() {
            return;
        }
        let Some(bag) = self.bag_of(document).or_else(|| self.new_bag(document)) else {
            return;
        };
        for (node, id, function) in here {
            // One that does not go in stays where it is, and listens all the
            // same.
            if self.scope.set(&bag, &id.to_string(), &function).is_ok() {
                self.place(node, id, Callback::With(document));
            }
        }
    }

    /// Sees to nodes that have gone from one document to another, of which at
    /// least one has no window.
    fn follow(&self, nodes: &[NodeId]) {
        let group = &self.state.group;
        // Their functions come first: the wrapper that holds the bag may be one
        // of those that leave the document.
        let mut moved = Vec::new();
        for &node in nodes {
            let document = self.windowless_document_of(node);
            let registry = group.listeners.borrow();
            registry.for_each_at(EventTargetKey::Node(node), |id, _, callback| {
                if let Callback::With(before) = callback
                    && Some(*before) != document
                {
                    moved.push((node, id, *before));
                }
            });
        }
        for (node, id, before) in moved {
            if let Some(function) = self.callback(id, &Callback::With(before)) {
                self.place(node, id, Callback::Here(function));
                group.windowless.stale.borrow_mut().push((before, id));
            }
        }
        for &node in nodes {
            let Some(wrapper) = self.peek_node_wrapper(node) else {
                continue;
            };
            let document = self.windowless_document_of(node);
            match document.and_then(|document| Some((document, self.bag_of(document)?))) {
                Some((document, bag)) => self.have_hold(document, &bag, vec![wrapper]),
                None => {
                    self.give(vec![wrapper], JsValue::Undefined);
                }
            }
        }
        for &node in nodes {
            self.after_listening(EventTargetKey::Node(node));
        }
    }

    /// Notes where the function of the entry `id` at `node` is now.
    fn place(&self, node: NodeId, id: u64, callback: Callback) {
        let mut registry = self.state.group.listeners.borrow_mut();
        let before = registry.place(node.into(), id, callback);
        drop(registry);
        drop(before);
    }
}
