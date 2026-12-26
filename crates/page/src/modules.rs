//! The modules of a window, and how those of a `<script>` get there (ADR-0060).
//!
//! The engine asks for a module when it compiles one that imports it, and wants
//! the text there and then: the page would stand still for the length of every
//! request, one after the other. So a `<script type=module>` does not go to the
//! engine until all that it imports is there. The page asks for the module,
//! has a thread find out what it imports ([`ImportScanner`]), asks for that, and
//! so on ([`ModuleGraph`]). What comes in is kept by its address
//! ([`ModuleMap`]), and the engine is served from there ([`ModuleLoader`]).
//!
//! The rest still stops the page: an `import()`, of which nobody knows before it
//! is called.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::catch_unwind;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};

use crossbeam_channel::{Receiver, Sender};
use oxidepage_bindings::{FrameShared, PreparedScript, ScriptKind};
use oxidepage_dom::NodeId;
use oxidepage_js::{JsRealm, ModuleSource, ModuleText, QuickJsRealm, RealmOptions, module_imports};
use oxidepage_net::{Credentials, NetRequest, NetService};

use crate::frame::Frame;
use crate::script_load::ScriptLoad;
use crate::worlds::WORLD_STACK_BYTES;
use crate::{
    CompletedScript, LoadedScript, LoopHooks, ModuleScript, Page, ScriptRequest, Turn, is_address,
    module_of, resolve_module, unloaded_module, with_awaited_blob,
};

/// What a world knows of its modules by their address: HTML's module map, of
/// which the engine has the other half. A module it has got is no longer here.
#[derive(Default)]
pub(crate) struct ModuleMap(RefCell<HashMap<String, Known>>);

/// How far a module has come.
enum Known {
    /// It is on its way, or being looked through for what it imports. It was
    /// asked for with this `integrity`.
    Awaited { integrity: String },
    /// It did not load, and is not asked for again.
    Failed,
    /// It is here, and these are the addresses of what it imports.
    Here {
        text: ModuleText,
        imports: Rc<[String]>,
    },
}

impl ModuleMap {
    /// Where the module at `url` was found, if it is here.
    pub(crate) fn found_at(&self, url: &str) -> Option<String> {
        match self.0.borrow().get(url) {
            Some(Known::Here { text, .. }) => Some(text.url.clone()),
            _ => None,
        }
    }

    /// Lets go of the modules that `realm` has got.
    pub(crate) fn leave_to(&self, realm: &QuickJsRealm) {
        self.0
            .borrow_mut()
            .retain(|url, known| !matches!(known, Known::Here { .. }) || !realm.has_module(url));
    }

    /// Forgets what is on its way, because it no longer is.
    pub(crate) fn forget_awaited(&self) {
        self.0
            .borrow_mut()
            .retain(|_, known| !matches!(known, Known::Awaited { .. }));
    }
}

/// The module loader of one realm.
pub(crate) struct ModuleLoader {
    hooks: Rc<LoopHooks>,
    net: Rc<NetService>,
    /// The context this realm belongs to.
    frame: Rc<FrameShared>,
    modules: Rc<ModuleMap>,
}

impl ModuleLoader {
    /// Lets `realm`, a world of `frame`, import modules, and returns the map of
    /// them.
    pub(crate) fn install(
        realm: &QuickJsRealm,
        hooks: &Rc<LoopHooks>,
        net: &Rc<NetService>,
        frame: &Rc<FrameShared>,
    ) -> Rc<ModuleMap> {
        let modules = Rc::new(ModuleMap::default());
        realm.set_module_loader(Rc::new(Self {
            hooks: Rc::clone(hooks),
            net: Rc::clone(net),
            frame: Rc::clone(frame),
            modules: Rc::clone(&modules),
        }));
        modules
    }
}

impl ModuleSource for ModuleLoader {
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, String> {
        resolve_import(&self.frame, referrer, specifier)
    }

    fn load(&self, url: &str) -> Result<ModuleText, String> {
        // `None` when it is not to be asked for.
        let integrity = match self.modules.0.borrow().get(url) {
            // It stays until it is known that the engine has kept it.
            Some(Known::Here { text, .. }) => return Ok(text.clone()),
            Some(Known::Failed) => None,
            // The engine does not wait for the one on its way. What it gets
            // instead is run in its place, and has to pass the same check.
            Some(Known::Awaited { integrity }) => Some(integrity.clone()),
            None => Some(String::new()),
        };
        let fetched = if let Some(integrity) = integrity {
            let mut request = module_request(&self.net, &self.frame, url, Credentials::SameOrigin);
            request.integrity = integrity;
            let response = self.net.fetch_blocking(request);
            response
                .map_err(|error| error.to_string())
                .and_then(|outcome| ScriptLoad::from(outcome).into_script())
                .map_err(Some)
        } else {
            Err(None)
        };
        fetched
            .map(|script| ModuleText {
                source: script.source,
                url: script.url,
            })
            .map_err(|reason| {
                self.hooks.module_failed_to_load.set(true);
                if let Some(reason) = reason {
                    self.hooks.report_unloaded_module(url, &reason);
                    let mut modules = self.modules.0.borrow_mut();
                    modules.entry(url.to_owned()).or_insert(Known::Failed);
                }
                unloaded_module(url)
            })
    }
}

/// The address that `specifier` names in what was run under the name
/// `referrer`, in a world of `frame`.
fn resolve_import(frame: &FrameShared, referrer: &str, specifier: &str) -> Result<String, String> {
    let dom = frame.dom.borrow();
    let document = frame.document();
    let document_url = dom.document_url_of(document);
    let running = frame.global.running_script();
    let base = if referrer.starts_with('<') {
        // Out of `eval` or `new Function`. Who called it is the running
        // script, as far as anyone can tell.
        running.as_deref()
    } else if is_address(referrer) && referrer != document_url {
        Some(referrer)
    } else {
        // A script in the document goes by the document's name. While it runs it
        // is known whether that was its base URL too, and then a `<base>` that
        // has come since is not for it.
        running.as_deref().filter(|base| *base == document_url)
    };
    match base {
        Some(base) => resolve_module(base, specifier),
        None => resolve_module(&dom.base_url_of(document), specifier),
    }
}

/// The request for the module at `url`.
///
/// The frame's document is the initiator and referrer, so that a module of
/// another origin is known for one, and CORS decides about it.
fn module_request(
    net: &NetService,
    frame: &FrameShared,
    url: &str,
    credentials: Credentials,
) -> NetRequest {
    // Tagged with the context (ADR-0044): an untagged fetch would count as the
    // top-level document's.
    let request = NetRequest {
        credentials,
        ..NetRequest::module(url, &frame.initiator())
    };
    with_awaited_blob(net, request.in_frame(frame.frame()))
}

/// A `<script type=module>` whose module is not all there yet.
pub(crate) struct ModuleGraph {
    pub(crate) node: NodeId,
    /// [`PreparedScript::document`].
    pub(crate) document: NodeId,
    turn: Turn,
    module: ModuleScript,
    /// How all of it is asked for, which is for the element to say.
    credentials: Credentials,
    /// The addresses that have been looked at.
    seen: HashSet<String>,
    /// Those of them that have still to come.
    awaited: HashSet<String>,
    /// Whether the text of the element itself is being looked through.
    is_scanned: bool,
    has_failed: bool,
}

impl ModuleGraph {
    fn is_complete(&self) -> bool {
        self.has_failed || (self.awaited.is_empty() && !self.is_scanned)
    }
}

/// What a module was looked through for.
pub(crate) enum ScanFor {
    /// The module of this document that was asked for with `url`.
    Module {
        document: NodeId,
        url: String,
        found_at: String,
    },
    /// The [`ModuleGraph`] of this element, whose text it is.
    Element { node: NodeId },
}

impl Page {
    /// The modules of the window that `frame` shows.
    pub(crate) fn modules_of(&self, frame: &Frame) -> Option<Rc<ModuleMap>> {
        let world = self.worlds.get(frame.shared().default_world())?;
        Some(Rc::clone(&world.modules))
    }

    /// Whether the window of `frame` has the module that is known by `url`.
    fn has_module(&self, frame: &Frame, url: &str) -> bool {
        self.worlds
            .get(frame.shared().default_world())
            .is_some_and(|world| world.realm().has_module(url))
    }

    /// Gets the module of `script` and all that it imports. When that is there
    /// the script is complete.
    pub(crate) fn start_module(&self, frame: &Frame, script: PreparedScript, turn: Turn) {
        let (node, document) = (script.node, script.document);
        let integrity = script.integrity.clone();
        let mut graph = ModuleGraph {
            node,
            document,
            turn,
            credentials: match script.crossorigin {
                Some(true) => Credentials::Include,
                Some(false) | None => Credentials::SameOrigin,
            },
            module: module_of(script),
            seen: HashSet::new(),
            awaited: HashSet::new(),
            is_scanned: false,
            has_failed: false,
        };
        match &graph.module {
            ModuleScript::External { url } => {
                let url = url.clone();
                self.want_modules(frame, &mut graph, vec![url], &integrity);
            }
            ModuleScript::Inline { source, .. } if may_import(source) => {
                graph.is_scanned = true;
                self.scan(ScanFor::Element { node }, source.clone());
            }
            ModuleScript::Inline { .. } => {}
        }
        // The graph counts as a load of its own: between two requests there is
        // none, only a text that is looked through.
        self.in_flight.set(self.in_flight.get() + 1);
        self.graphs.borrow_mut().push(graph);
        self.complete_graphs();
    }

    /// Adds the modules at `urls` to `graph`, with all that they are known to
    /// import, and asks for those that nobody has asked for. `integrity` is for
    /// the module that the element names itself.
    fn want_modules(
        &self,
        frame: &Frame,
        graph: &mut ModuleGraph,
        urls: Vec<String>,
        integrity: &str,
    ) {
        let Some(modules) = self.modules_of(frame) else {
            graph.has_failed = true;
            return;
        };
        let mut urls = VecDeque::from(urls);
        while let Some(url) = urls.pop_front() {
            // What the engine has is whole, or it knows what is wrong with it.
            if !graph.seen.insert(url.clone()) || self.has_module(frame, &url) {
                continue;
            }
            let mut known = modules.0.borrow_mut();
            match known.get(&url) {
                Some(Known::Here { imports, .. }) => urls.extend(imports.iter().cloned()),
                Some(Known::Failed) => {
                    graph.has_failed = true;
                    return;
                }
                Some(Known::Awaited { .. }) => {
                    graph.awaited.insert(url);
                }
                None => {
                    let integrity = integrity.to_owned();
                    let awaited = Known::Awaited {
                        integrity: integrity.clone(),
                    };
                    known.insert(url.clone(), awaited);
                    drop(known);
                    let mut request =
                        module_request(&self.net, frame.shared(), &url, graph.credentials);
                    request.integrity = integrity;
                    self.start_script_request(
                        request,
                        ScriptRequest {
                            element: None,
                            document: graph.document,
                            url: url.clone(),
                            load: ScriptLoad::default(),
                        },
                    );
                    graph.awaited.insert(url);
                }
            }
        }
    }

    /// The request for the module at `url` is over.
    pub(crate) fn module_arrived(
        &self,
        document: NodeId,
        url: String,
        loaded: Result<ScriptLoad, String>,
    ) {
        match loaded.and_then(ScriptLoad::into_script) {
            Ok(script) if may_import(&script.source) => {
                let found_at = script.url;
                let scan = ScanFor::Module {
                    document,
                    url,
                    found_at,
                };
                self.scan(scan, script.source);
            }
            Ok(script) => {
                let text = ModuleText {
                    source: script.source,
                    url: script.url,
                };
                self.module_is_here(document, url, Some((text, Vec::new())));
            }
            Err(reason) => {
                self.hooks.report_unloaded_module(&url, &reason);
                self.module_is_here(document, url, None);
            }
        }
    }

    /// The module at `url`, with the addresses of what it imports, is there, or
    /// it is known that it will not be. Tells those who wait for it.
    fn module_is_here(
        &self,
        document: NodeId,
        url: String,
        module: Option<(ModuleText, Vec<String>)>,
    ) {
        let Some(frame) = self.frames.of_document(document) else {
            return;
        };
        let Some(modules) = self.modules_of(&frame) else {
            return;
        };
        let (known, imports) = match module {
            Some((text, imports)) => {
                let known = Known::Here {
                    text,
                    imports: imports.as_slice().into(),
                };
                (known, Some(imports))
            }
            None => (Known::Failed, None),
        };
        modules.0.borrow_mut().insert(url.clone(), known);
        for graph in &mut *self.graphs.borrow_mut() {
            if graph.document != document || !graph.awaited.remove(&url) {
                continue;
            }
            match &imports {
                Some(imports) => self.want_modules(&frame, graph, imports.clone(), ""),
                None => graph.has_failed = true,
            }
        }
        self.complete_graphs();
    }

    /// Has the scripts whose modules are all there wait for their turn.
    fn complete_graphs(&self) {
        let complete: Vec<ModuleGraph> = {
            let mut graphs = self.graphs.borrow_mut();
            let (complete, rest) = std::mem::take(&mut *graphs)
                .into_iter()
                .partition(ModuleGraph::is_complete);
            *graphs = rest;
            complete
        };
        for graph in complete {
            self.decr_in_flight();
            let completed = CompletedScript {
                node: graph.node,
                document: graph.document,
                script: (!graph.has_failed).then_some(LoadedScript::Module(graph.module)),
            };
            self.script_is_there(completed, graph.turn);
        }
    }

    /// Has `source` looked through for what it imports.
    fn scan(&self, scan: ScanFor, source: String) {
        let ticket = self.next_scan.get();
        self.next_scan.set(ticket + 1);
        self.scans.borrow_mut().insert(ticket, scan);
        self.import_scanner.scan(ticket, source);
    }

    /// A module has been looked through. Whoever wanted to know may be gone.
    pub(crate) fn module_was_scanned(&self, scanned: Scanned) {
        let Some(scan) = self.scans.borrow_mut().remove(&scanned.ticket) else {
            return;
        };
        // By the base URL of the module, as the engine will, and not by that of
        // the document, which can be another by now.
        let imports_of = |base: &str| -> Vec<String> {
            let resolved = scanned
                .imports
                .iter()
                .map(|specifier| resolve_module(base, specifier));
            // With one that names nothing the module is broken, and what else
            // it imports is not needed. The engine says what is wrong with it.
            resolved.collect::<Result<_, _>>().unwrap_or_default()
        };
        match scan {
            ScanFor::Module {
                document,
                url,
                found_at,
            } => {
                let imports = imports_of(&found_at);
                let text = ModuleText {
                    source: scanned.source,
                    url: found_at,
                };
                self.module_is_here(document, url, Some((text, imports)));
            }
            ScanFor::Element { node } => {
                let mut graphs = self.graphs.borrow_mut();
                let Some(graph) = graphs.iter_mut().find(|graph| graph.node == node) else {
                    return;
                };
                graph.is_scanned = false;
                match self.frames.of_document(graph.document) {
                    Some(frame) => {
                        let ModuleScript::Inline { url, .. } = &graph.module else {
                            unreachable!("only the text of an inline module is an element's");
                        };
                        let imports = imports_of(url);
                        self.want_modules(&frame, graph, imports, "");
                    }
                    None => graph.has_failed = true,
                }
                drop(graphs);
                self.complete_graphs();
            }
        }
    }

    /// Drops the modules on their way to `document`, and returns the elements
    /// that waited for them.
    pub(crate) fn drop_graphs_of(&self, document: NodeId) -> Vec<NodeId> {
        let mut graphs = self.graphs.borrow_mut();
        let (dropped, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *graphs)
            .into_iter()
            .partition(|graph| graph.document == document);
        *graphs = rest;
        let nodes: Vec<NodeId> = dropped.into_iter().map(|graph| graph.node).collect();
        self.scans.borrow_mut().retain(|_, scan| match scan {
            ScanFor::Module { document: of, .. } => *of != document,
            ScanFor::Element { node } => !nodes.contains(node),
        });
        for _ in &nodes {
            self.decr_in_flight();
        }
        if let Some(modules) = self
            .frames
            .of_document(document)
            .and_then(|f| self.modules_of(&f))
        {
            modules.forget_awaited();
        }
        nodes
    }
}

/// Whether the module `source` can have an `import` or `export … from`. Most
/// modules that import nothing are found out here.
fn may_import(source: &str) -> bool {
    source.contains("import") || (source.contains("export") && source.contains("from"))
}

/// Finds out what modules import, on a thread of its own: only the engine's
/// parser can tell, and it takes as long over a big module as it does when the
/// module is run.
///
/// The thread is there only as long as there is something to do. It has nothing
/// of the page but the texts, so a page that closes does not wait for it.
pub(crate) struct ImportScanner {
    queue: Arc<Mutex<ScanQueue>>,
    limits: RealmOptions,
    /// Kept, so that the channel is never closed: a closed one is always ready.
    done: Sender<Scanned>,
    pub(crate) results: Receiver<Scanned>,
}

#[derive(Default)]
struct ScanQueue {
    waiting: VecDeque<(u64, String)>,
    has_thread: bool,
}

/// What [`ImportScanner::scan`] was called with, and what it imports: nothing if
/// that could not be found out, which the engine will do then.
pub(crate) struct Scanned {
    ticket: u64,
    source: String,
    imports: Vec<String>,
}

/// The stack of the thread, of which the engine may have [`WORLD_STACK_BYTES`].
const SCANNER_STACK_BYTES: usize = 2 * 1024 * 1024;

impl ImportScanner {
    /// `limits` are those of the realms that the modules are for. Only what they
    /// say of the stack is about another thread, whose stack can be any size.
    pub(crate) fn new(limits: RealmOptions) -> Self {
        let limits = RealmOptions {
            max_stack_size: Some(WORLD_STACK_BYTES),
            ..limits
        };
        let (done, results) = crossbeam_channel::unbounded();
        Self {
            queue: Arc::default(),
            limits,
            done,
            results,
        }
    }

    fn scan(&self, ticket: u64, source: String) {
        let mut queue = lock(&self.queue);
        queue.waiting.push_back((ticket, source));
        if queue.has_thread {
            return;
        }
        let (shared, limits, done) = (Arc::clone(&self.queue), self.limits, self.done.clone());
        let thread = std::thread::Builder::new()
            .name("module-imports".to_owned())
            .stack_size(SCANNER_STACK_BYTES)
            .spawn(move || run_scanner(&shared, limits, &done));
        queue.has_thread = thread.is_ok();
        if !queue.has_thread {
            for (ticket, source) in queue.waiting.drain(..) {
                let _ = self.done.send(Scanned {
                    ticket,
                    source,
                    imports: Vec::new(),
                });
            }
        }
    }

    /// Forgets the texts that nobody has got to.
    pub(crate) fn clear(&self) {
        lock(&self.queue).waiting.clear();
    }
}

/// The scanner's thread. It ends when there is nothing left to do, or nobody to
/// do it for.
fn run_scanner(queue: &Mutex<ScanQueue>, limits: RealmOptions, done: &Sender<Scanned>) {
    loop {
        let next = {
            let mut queue = lock(queue);
            let next = queue.waiting.pop_front();
            queue.has_thread = next.is_some();
            next
        };
        let Some((ticket, source)) = next else {
            return;
        };
        // A panic must not leave a script waiting for its answer.
        let imports = catch_unwind(|| module_imports(&source, limits)).unwrap_or_default();
        let scanned = Scanned {
            ticket,
            source,
            imports,
        };
        if done.send(scanned).is_err() {
            return;
        }
    }
}

fn lock(queue: &Mutex<ScanQueue>) -> MutexGuard<'_, ScanQueue> {
    queue.lock().unwrap_or_else(|error| error.into_inner())
}

/// Whether the parser goes on past `script`, and when that is to run then.
pub(crate) fn turn_of_parsed(script: &PreparedScript) -> Option<Turn> {
    use oxidepage_bindings::PreparedSource;
    match (script.kind, &script.source) {
        (ScriptKind::Classic, PreparedSource::Inline(_)) => None,
        _ if script.is_async => Some(Turn::Any),
        (ScriptKind::Module, _) => Some(Turn::AfterTheParse),
        (ScriptKind::Classic, PreparedSource::External { .. }) => {
            script.defer.then_some(Turn::AfterTheParse)
        }
    }
}
