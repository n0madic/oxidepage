# ADR-0035: Nested browsing contexts — one arena, N rendered documents

- Status: accepted
- Date: 2026-08-09
- Builds on: ADR-0017 (real `Document` nodes), ADR-0022 (navigation), ADR-0027
  (browser contexts), ADR-0030 (CDP), ADR-0033 (isolated worlds), ADR-0034
  (frame plumbing)
- Supersedes: ADR-0017 D4's "only one *rendered* document" invariant; ADR-0028
  D3's `node_document(el) == dom.document()` image gate; ADR-0034 D5's deferral
  of `Page.frameAttached`/`frameDetached`; ADR-0033's deferral of
  `Runtime.executionContextDestroyed`; ADR-0027 D12's deferral of `postMessage`
  and named targets; ADR-0022 §8's "there is one browsing context, so a `target`
  link navigates in place"
- Constrained by: design §2 P4/P5/P6/P7, §5.3, §7, §12

## Context

`docs/automation-roadmap.md` stage 11 is the last item on the plan and the
largest: "sites that hide content in an iframe". Today `HTMLIFrameElement` is an
empty interface, an `<iframe>` gets an ordinary `BoxKind::Block` and lays out its
DOM children like a `<div>`, and design §12 lists iframes as an explicit v1
limit.

The obstacle is not the element. It is the sentence CLAUDE.md states plainly —
"there are many documents, but only one *rendered* one". `NodeFlags::IS_CONNECTED`
means "in *the* rendered document" and gates style, layout, resource loading,
custom-element upgrades, the `getElementById` index and event bubbling to the
`Window`. ADR-0017 D4 chose that narrowness deliberately: it is what makes a
`DOMParser` document inert *structurally* rather than defensively, and it warned
that "widening it would turn a second document into a live one". Widening it is
precisely this stage's job — but it must widen to "in *a* rendered document, and
here is which one", never to "in some document".

Two shapes were available.

**One `DomTree` per frame** looks like the obvious isolation boundary and is
not viable. `enter_active_tree` (`crates/dom/src/select.rs:127-139`) refuses to
nest a *different* tree — the `debug_assert` is there because outer `NodeRef`
handles would silently resolve against the inner arena, and `NodeRef`'s
pointer-sized-handle soundness (ADR-0005) rests on that. Parent hit testing and
parent paint must descend into a child document on the same stack, so the
refusal is not incidental. Separate arenas also seed generations from
`FIRST_GENERATION` each, so `(index 5, gen 3)` in frame A aliases the same id in
frame B — the exact silent aliasing the generation checks exist to prevent — and
every layer that keys on a bare `NodeId` (wrapper cache, `NodeHandle`, CDP
`backendNodeId`, listener and observer registries) would have to carry
`(FrameId, NodeId)`, a change with no way to prove completeness.

**One arena holding N rendered documents** turns out to cost far less than it
looks. The style engine and the stylo glue are not structurally tied to arena
slot 0; they are tied to it by four literal call sites and two hardcoded
constants. Upstream stylo is fully root-relative: `RecalcStyle::pre_traverse`
and `driver::traverse_dom` take an arbitrary element, `TDocument` is four
methods, and only `shared_lock()` comes from a document at all — correctly
tree-global, since one `SharedRwLock` across N documents is what stylo wants.
`DomTree` already carries a `*_of(doc)` accessor family and a real `adopt`, so
cross-document node movement keeps wrapper identity for free. And because the
wrapper cache is keyed by arena index, a parent realm can wrap a child
document's nodes with no new machinery — which is exactly what
`iframe.contentDocument` needs.

## Decision

### D1 — One arena, N rendered documents; `IS_CONNECTED` becomes membership

`DomTree` gains `rendered_roots: HashSet<NodeId>`. `propagate_connectedness`
changes its parentless case from `node == self.document` to
`self.rendered_roots.contains(&node)`, and `add_rendered_root` /
`remove_rendered_root` are the only ways in and out — each running
`set_connectedness_composed` over the whole subtree so the id index, the pin
connectivity log and shadow trees stay correct.

`IS_CONNECTED` keeps meaning "in a rendered document"; what changes is that
there are now several. Every consumer that used the flag as a *boolean* must be
re-read as a *routing question* — "which engine, which frame" — because the
answer is no longer unique. That re-audit is the real cost of this decision and
it is enumerable rather than open-ended: `note_style_element_closed`, the script
push in `note_children_changed`, the id index in `set_connectedness_composed`,
custom-element upgrades, ADR-0028 D3's image gate (which becomes
`is_rendered_root(containing_document(el))`, restoring the rule the flag was
standing in for), and bubbling to the `Window`. On the bindings side the checklist anchor
is `imp/document.rs::is_page_document`, which CLAUDE.md already names as the
"does this member reflect a browsing context" test: each of its call sites
becomes "route to *this document's* frame".

Documents with no browsing context — `DOMParser`, `createHTMLDocument`,
`new Document()` — are unaffected, because they are simply not in
`rendered_roots`. ADR-0017's structural inertness survives intact; it just stops
being spelled "is not slot 0".

The eleven remaining single-document sites are parameterization, not design:
`TNode::owner_doc`, `TDocument::is_html_document` and `quirks_mode` and
`is_html_document_body_element` in the stylo glue; the traversal root of
`StyleEngine::resolve_styles`; the `build_layout_tree` and `take_snapshot` roots
in layout; the `ids` index key; `url_extra_data`'s home; and the page crate's
update-queue routing. One of them is a correctness landmine rather than a
rename: `resolve_styles` ends with `tree.clear_snapshots()`, which is
tree-global, so with N engines the first to finish would destroy snapshots the
others have not consumed and silently lose their invalidation. It must filter by
document.

**"Which document" is not `node_document`.** A node inside a shadow tree is
owned by its *shadow root* — `attach_shadow` allocates the fragment as its own
owner root so an unattached shadow tree stays self-contained — so
`node_document` can answer with a `DocumentFragment` that carries no
`DocumentData` and no browsing context. Every routing question added by this ADR
therefore goes through `DomTree::containing_document`, which crosses shadow
hosts and is HTML's node document. Getting this wrong is silent in the worst
way: routing style updates by `node_document` drops every shadow-scoped
`<style>`, and the stylo glue answers `is_html_document = false` for shadow
content, changing the cascade with nothing to show for it.

`style_version` and `structure_version` become **per document**, bumped by the
same invalidation hook. Tree-global counters are correct but pathological here:
a mutation in frame B moves frame A's `ReflowStamp` *and* fails the
`structure_version` equality that incremental patching turns on, so every frame
does a full box-tree rebuild on any mutation anywhere. They also have to land
with the per-frame engines rather than after — retrofitting means touching every
stamp site a second time.

The tree-wide **queues** need the opposite treatment, and the distinction is
easy to get backwards. `style_updates`, `image_updates`, `script_updates`,
`custom_reactions` and `pinned_connectivity` are each one shared `Vec`, and a
per-frame `drain()` inside the reflow walk would let the first frame eat entries
belonging to the rest, which are then never applied. Each drain takes the
**whole** queue once and routes every entry to the frame of its containing
document — the same shape as the `clear_snapshots` landmine above, and the same
silent failure if missed.

### D2 — A frame owns its engines; `PageShared` splits

`crates/bindings/src/state.rs` documents `PageShared` as "everything that is
one-per-*document* rather than one-per-*world*". That was already the right
partition; there was simply one document. It becomes **`FrameShared`**, one per
browsing context, keeping `style`, `layout`, `pending_navigation`, `history`,
`referrer`, `parsing`, `ready_state`, `current_script`, `timing`,
`script_parser_buffer`, `pending_scroll_targets`, `storage_subscriber` and
`worlds`, and gaining `document: NodeId` and `frame: FrameId`.

What is left is genuinely page-level and moves to a new `PageGlobal`: the shared
`dom`, `hooks`, `navigator`, `screen`, the monotonic `next_context_id` and
`next_object_id`, `object_worlds`, `binding_calls`, `init_scripts`, `bindings`,
`net_world`, and the `Weak<dyn WorldEnter>`. `WorldState` holds one of each, so
the ~334 `cx.state.dom` / `.style` / `.layout` sites in `imp/` keep reading
identically.

A `LayoutEngine` bakes its viewport into the stylist's `Device`, and an iframe
needs its own viewport, so one engine pair per frame is a fit rather than a
workaround. `FrameId` lives in `oxidepage-base` beside `NodeId`, because
`bindings` needs it and cannot depend on `page`.

`WorldEnter` (`crates/bindings/src/state.rs:908`) grows the frame dimension —
`enter(frame, world, f)`, `world_ids_of(frame)`, `has_listener(frame, …)`. It is
the **only** path by which `bindings` reaches another frame's realm, which keeps
`postMessage` and `contentWindow` on the one audited edge rather than spread
across `imp/`.

### D3 — A realm per (frame × world), and frames are capped

Each frame gets its own main world and, on demand, its own isolated worlds; a
world is still a whole `rquickjs::Runtime` (ADR-0033 D1), so the count of
runtimes is `frames × worlds` and the JS memory ceiling multiplies with it.

ADR-0033 could leave `MAX_WORLDS` as a bound on a buggy *driver*, because page
script cannot create a world. Frames are different: page script creates them
freely, so the cap is a bound on a hostile *page* and has to behave like
ADR-0027's `max_pages_per_context`. Three limits: `MAX_FRAMES_PER_PAGE = 64`,
`MAX_FRAME_DEPTH = 10`, and HTML's matching-nested-browsing-context rule — a
frame whose ancestors already show the same URL loads `about:blank` and warns,
which is what stops `<iframe src="self.html">` from being an exhaustion
primitive.

The `ScriptBudget` is armed at the **outermost** entry into JS and a frame hop
must not re-arm it, or a page buys itself another ten seconds every time it
bounces through a child. Same for the native-stack anchor: it is taken once per
runtime entry, and re-anchoring mid-stack would hand a nested frame a fresh full
stack budget.

**"Main world" stops being an id and becomes a property.** `MAIN_WORLD` is the
constant `WorldId` 0, and roughly fifteen sites read it as "the default world" —
`customElements` installs only there, `forget_isolated_worlds` retains it across
a commit, job pumping and `with_cx` special-case it, and CDP reports it as
`isDefault`. Every frame has a default world, and `WorldId`s must stay unique
page-wide because the world table is flat, so a child frame's default world
cannot also be 0.

The split: `WorldId` 0 stays the **top-level** frame's default world, which is
what keeps every existing check and every driver expectation correct where they
already are; a child frame's default world takes a fresh id and is marked
default on the world itself. `FrameShared` learns its own default world's id, so
"is this the frame's main world" and "keep the default world, drop the isolated
ones" are answered per frame rather than by comparing against a constant.
Leaving the constant to mean both is the kind of thing that reads fine and
installs `customElements` in exactly one frame.

**Amended (2026-12-25, ADR-0054).** A frame's main world has a runtime of its own
only when no window of its origin is live. The heap limit and the stack budget
are then one for all the windows that share it.

### D4 — Cross-frame DOM is real; cross-frame JS object graphs are not

The shared arena makes `iframe.contentDocument` a real Document the parent realm
can walk, mutate and query — `node_to_js` wraps a node of any document, and the
wrapper it returns belongs to the *accessing* realm.

`contentWindow` cannot work the same way. A child frame's global lives in
another `Runtime`, and `Persistent::restore` compares runtime pointers, so
handing it to the parent is the leak ADR-0033 D1 exists to make impossible.
Instead `contentWindow` is a `WindowProxy` **in the accessing realm** —
extending the type `window.open` already returns (ADR-0027 D12) with a
same-thread backing, so `document`, `location`, `parent`, `top`, `frames`,
`length`, `name`, `postMessage`, `focus`, `blur` and `closed` are all real and
synchronous, and the getters that had to throw for a cross-thread sibling do not
have to here.

Two consequences are accepted and documented rather than worked around: an
object reached across a frame boundary carries the *accessing* realm's
prototypes, so `childDoc.body instanceof parentWindow.HTMLElement` is true where
a browser says false; and a child's globals (`contentWindow.myVar`) are not
reachable. Neither touches automation — a driver's `frame.evaluate()` runs
through CDP in the frame's own realm.

**Amended after implementation.** `contentDocument` returns `null` for a frame
this realm may not reach, rather than throwing — that is what browsers do, and
one predicate (`same_origin_frame`) decides it for every member, so the sandbox
rule below lands there too rather than being re-derived per member.

**Amended (2026-12-25, ADR-0050).** Of the members named above, `parent`, `top`,
`frames`, `length`, `name` and `blur` were not installed until ADR-0050, which
also made another origin's window throw a `SecurityError` for everything it does
not show.

**The alternative is a real fork in the road, and it is closed.** Making
`contentWindow` the child's actual global means the two realms share a
`Runtime`, because `Persistent::restore` compares runtime pointers and would
otherwise reject every value that crossed. Sharing one is worse than it looks:
`Context::with` is a `RefCell::borrow_mut` on the runtime, so reaching a
sibling frame's realm while the calling frame's scope is live would **panic** —
and that is the only situation such a hop exists for. The way past that panic
is to enter through a raw `Ctx` when the runtime is already entered, which
means `unsafe` in `crates/js`; `unsafe` is denied workspace-wide with exactly
one audited exception, and buying cross-frame object identity is not a reason
to open a second.

Separate runtimes are what make the hop *legal* rather than merely tolerable —
the same argument ADR-0033 D1 made for worlds, one level down. It is also why
`RealmInner::fin` stays per realm: a finalizer payload is a slab key into one
realm's slab, and a queue spanning a world's frames would route
`process_finalized` at the wrong one — a missed unpin at best, and at worst an
unrelated node unpinned on an index collision, silently.

Origin comparison is `(scheme, host, port)`, as `pushState` already does
(ADR-0022 §4) — `Url::origin()` yields an opaque origin for `file:`, which is
wrong here. **`srcdoc` and `about:blank` frames inherit the embedder's origin**
rather than deriving one from their URL; without that rule the commonest
same-origin idiom there is would read as cross-origin.

**Amended (2026-12-24, ADR-0047).** That comparison decides whether one context
may reach into another. Everything a document does *by its own origin* — its
requests, cookies, storage, the origin its messages carry — goes through
`FrameShared::initiator`, which knows the sandbox as well as the URL.

`postMessage` reuses the `serialize_state` / `deserialize_state` pair
`history.rs` already uses for `SessionHistory` (ADR-0033 D3): serialize in the
sender's realm, deserialize in the receiver's. That is a JSON subset of
structured clone — no `Map`, `Set`, typed arrays, cycles or transferables — and
it is stated as a limit rather than approximated silently. Delivery is a
**task**, never a synchronous entry into the other realm, or a two-frame
ping-pong would ride the native stack until `MAX_WORLD_DEPTH` caught it.

**Amended (2026-12-25, ADR-0053).** A message is for the window its target had
when it was sent. It is dropped if that context has another document by the time
it would be delivered.

**Amended (2026-12-25, ADR-0049).** The JSON subset is gone: `postMessage` and
`history.state` carry a full structured clone, and an `ArrayBuffer` can be
transferred. Serializing in one realm and deserializing in the other, and
delivery as a task, are unchanged.

**Amended (2026-12-25, ADR-0054). The fork is reopened, and the other branch
taken.** Windows of one origin share a `Runtime`, with the `unsafe` in
`crates/js` that this section declined. `contentWindow` forwards to the frame's
window, its globals included; an object has the prototypes of the window that
made it, and a node those of the window of its document. What decided it is that
real pages depend on it, and that proxies between runtimes, the only other way,
can neither call back nor free a cycle. Between origins all of the above stands.

### D5 — A frame load is a task source, and teardown is a checklist

Loading a frame's document from an attribute hook would run under live `RefCell`
borrows on dom and style, and `load_document` re-enters the event loop through
`await_subresources` — a deterministic `BorrowMutError`, the same reason
ADR-0022 §1 made navigation a task source. `PendingNavigation` therefore carries
a target `FrameId` and the loop drains per frame in pre-order.

`reset_frame_state` is the per-frame analogue of `reset_document_state`, and
every item on it is a leak or an abort if missed: abort **only** this frame's
in-flight requests (a `RequestId → FrameId` side table, since ids are unique
within a `NetService`) and cancel only its timers and rAF callbacks by
`WorldId`; tear down its worlds in reverse creation order, releasing each
world's values before any runtime is freed; emit
`Runtime.executionContextDestroyed` per context; drop the storage subscription;
`remove_rendered_root` and then `free_detached_tree_if_unpinned` — never an
unconditional free, because a parent-held `contentDocument` wrapper pins the
document (ADR-0017 D3); allocate the replacement with `create_document` plus
`add_rendered_root`; and rebuild the engine pair layout-before-style so
`StyleEngine` can take the new `LayoutEngine`'s font-metrics factory.
`DomTree::successor` has no role here — the arena lives on, and stale
ids die by the ordinary generation bump when their slots are freed.

Loading counters become per frame. `await_pending_stylesheets` waits on **its
own** frame only, because a child's render-blocking sheet must not block the
parent's scripts; `await_subresources` for the top document waits on the **sum**
over the tree, because `waitUntil: load` is meant to include the iframes.

**Amended (2026-12-23): two items above shipped late.**

- *A frame's document completes from the event loop.* `load_frame_document` ends
  at `DOMContentLoaded` and leaves `load` owed (`Frame::load_pending`). The
  `complete_frame_loads` task source pays it, children before embedders, once no
  request of that document is pending: `complete`, `load` on the frame's window,
  then `load` on the `<iframe>`. There are no counters. What delays a frame is
  read off the maps that already route its responses, so nothing can drift.
- *A frame's timers and rAF callbacks leave with its worlds.* They wait on the
  page's heap and queue, so `WorldState::release_js` asks for them through
  `HostHooks::forget_world`, and evaluations a driver holds in the frame are
  failed first (`Page::release_frame_worlds`). Without it, removing an `<iframe>`
  with a live timer aborted the process in `JS_FreeRuntime`.

**Amended (2026-12-24): deferred scripts, and whose stylesheets a script waits
for.**

- *Modules and `defer` scripts run after the frame's parse.* They are collected
  while it parses and handed to the `Frame` (`Frame::deferred`), then run before
  `DOMContentLoaded` through the same code as the page's, in the frame's world
  and with its document as the initiator. They must see the frame's stylesheets,
  and a frame load cannot wait for the network, so while one is pending the list
  stays on the frame and a task source (`drain_frame_deferred_scripts`) asks
  again each turn; the frame's `load` waits for it. Navigating the frame drops
  the list.
- *Modules that script inserts* were ignored here as in the page. Since ADR-0058
  (2026-12-26) they run, in the window of the document they were inserted into,
  and `load` of the frame waits for them.
- *`await_pending_stylesheets` counts the page's own sheets only*, as decided
  above. It had kept one page-wide counter.
- *A message from a frame to the page waits for the page's parse*, as `load` on
  the `<iframe>` does. A frame loads within one turn of the loop here, so it
  could post before the `<script>` after the `<iframe>` had put up a listener.

### D6 — Reflow is a pre-order walk, and a child never feeds back

`Page::flush_layout` becomes a loop over the frame tree in pre-order. A parent
reflows first, which fixes its iframe box's content box; the child's viewport is
read from that box and its own reflow follows. Because an `<iframe>` is sized as
a replaced element — CSS and attributes, defaulting to 300×150, never its
content — the child cannot change the parent, so one pass suffices and there is
no iteration to converge.

The `dom` borrow is taken and released **once per frame**, never nested. That is
what keeps the loop free of `BorrowMutError`, and it is the reason the ordering
lives in `page` rather than as a callback from inside `LayoutEngine::reflow`.

A frame's viewport moves in **both** engines or in neither: the layout engine
lays out to it and the stylist's `Device` evaluates media queries against it, so
a child whose content box changed and only had its layout viewport updated
answers `@media (max-width: …)` for the size it used to be. `Page::set_viewport`
already pairs them; the frame loop has to as well.

### D7 — Paint splices the child's display list

`build_display_list` stays a whole-document function and `paint` stays a dumb
consumer (P5): `page` builds child lists first, post-order, and hands them down
through `PaintOptions`. At the iframe box, `paint_replaced` emits the child's
items between a `PushClip` on the content box and a `PushLayer` translating by
the content origin less the child's scroll.

**Amended: `ResourceTable::merge` needs no id rebasing at all**, because the
store below became page-wide. What follows is why that decision was taken.

Two details are load-bearing. `ImageId` is minted by an `ImageStore`'s own
counter, and a store per frame would mean two frames both minting `1` — so
merging resource tables would have to rebase every image id, and getting that
wrong yields silently wrong pictures rather than a crash. Rather than do that
work per build and hope it is right, **the `ImageStore` is shared page-wide**:
`LayoutEngine` takes an `Rc<RefCell<ImageStore>>` instead of owning one, so
there is one id space, no merge step at all, and a URL used in two frames
decodes once. The cost is that any decode bumps the images version for every
frame's stamp, which is a repaint we would mostly have done anyway. (`FontId` is
content-hashed and merges safely either way.)

And a child's scroll behaves like *element* scroll, not document scroll: there
is exactly one raster-time scroll translation, the top document's, so the
child's has to be baked into the parent's list at build time. The parent's cache
must therefore be keyed on its descendants' stamps **and their document
scrolls** — the one place the rule "document scroll is deliberately outside the
paint stamp" inverts. That fold lives in `page`'s `RenderState`, leaving
`PaintStamp` — and therefore `layout` — unaware that frames exist.

`position: fixed` inside a frame is the sharp edge. The child's list contains
`PushViewportAnchor` pairs, and splicing them unchanged is wrong twice over: the
anchor would suppress the *page's* scroll translation, when the iframe box itself
must move with page scroll; and the splice layer would make the fixed content
move with the *child's* scroll, when it must pin to the iframe's viewport.
The anchor is therefore **dropped** inside the splice: the child's fixed content
is emitted at the content origin with no child-scroll term, still inside the
content-box clip, and with no marker exempting it from the page's scroll — so
the banner stays put inside its frame and the frame itself scrolls with the
page. An anchor wraps the *whole* splice only when the `<iframe>` box is itself
viewport-anchored.

Rasterizing the child to an image was the alternative. It is simpler and it is
what inline SVG does today, but it would put a bitmap in every PDF and turn text
into pixels in the display-list goldens, so it was rejected.

### D8 — Events stop at a document boundary; hit testing does not

An event's propagation path ends at its own frame's `Window`, per spec;
`composed` crosses shadow boundaries and does not change this.

**Amended: `EventTargetKey::Window` stays a unit variant.** This ADR predicted
`Window(FrameId)`; the listener registry turned out to be per *world*, and a
frame has its own worlds, so entering the target's world already disambiguates.
The frame in the key would have been ceremony.

**Amended (2026-12-25): it is `Window(FrameId)` after all.** Entering the
target's world does not disambiguate when the dispatch starts in another one.
`contentDocument` hands a page the nodes of its frame, and an event at such a
node went to the worlds of whoever dispatched it: a page clicking a button in
its frame reached none of the frame's listeners and ended at the page's own
window, and a listener the page had put on that button never heard the frame's
clicks. An event is now offered to the worlds of its *target's* document, then to
those of other contexts that listen for its type. The path ends at the window of
the target's document. A link followed or a form submitted that way navigates the
frame it is in. A content attribute (`onclick="…"`) is compiled and run in the
window of its element's document only.

Input is the other half, and it has a second step that is easy to miss: finding
the right node is not enough. A hit that crossed into a frame must be
**dispatched in that frame's world** — firing it in the embedder's reaches a
realm whose listeners are not the ones the page registered, so the event is
found, dispatched, and silently never arrives.

Hit testing does cross. `hit_box` already threads a point in each box's own
space with inverse transforms applied, so the crossing is a subtraction of the
border and padding at the iframe box followed by the child engine's own
`elements_from_point`, which applies the child's scroll itself. `page` drives
the crossing, because a `LayoutEngine` knows nothing of its neighbours. Input
synthesis reports `(FrameId, NodeId)`; a pointer leaving an iframe produces
`mouseout` in the child and `mouseover` in the parent as two chains, not one.

Focus stays page-global — one element is focused at a time — while
`document.activeElement` is derived per document, so an ancestor document
reports the `<iframe>` element. `:hover` needs one hop across the boundary so
the owning `<iframe>` matches while the pointer is inside it.

### D9 — CDP: frames get ids of their own

A target owns a tree of `Frame`s rather than one, which is the change
`crates/cdp/src/frame.rs` was split out to receive (ADR-0034 D5). `loader_id`
and `pending_loader` become honestly per frame. The main frame keeps the target
id — minting a new one would churn expectations for no gain — and children get a
fresh random id.

`Page.frameAttached` and `frameDetached` are implemented now that there is
something to describe. Per-frame ordering is a hard requirement, not a detail:
`frameAttached` → `frameStartedLoading` → `frameNavigated` → `lifecycleEvent`,
because Playwright's `_onFrameAttached` *creates* the object every later event
indexes into. `Runtime.executionContextCreated` fires per (frame, world) with
`auxData { frameId, isDefault }`, and `executionContextDestroyed` finally has a
sender. `DOM` gains node `frameId`, `getFrameOwner`, and `contentDocument` under
`pierce`.

ADR-0034 warned that a third caller of the two commit paths — the one that
renumbers execution contexts and the one that preserves them — "will produce a
driver that either drops every later event or rejects every command in flight".
A frame commit is that third caller, and it takes the renumbering path.

### D10 — Frame history is replace-only

A frame navigation replaces the frame's current entry and adds nothing to the
top-level history; `history.back()` inside a frame is a no-op that warns.

HTML's joint session history would have a top-level entry hold the state of
every frame, with traversal restoring all of them at once. That is a phase of
its own, it interacts with `MAX_HISTORY_ENTRIES` and with the absence of a
bfcache (ADR-0022 §3), and no part of the automation run reaches it. Stated as a
limit, not left ambiguous.

### D11 — `sandbox` implements the two tokens that mean something here

Without `allow-scripts`, the frame runs no script — reported once rather than
silently, so a page whose frame does nothing can find out why. Without
`allow-same-origin`, the frame gets an opaque origin, so `contentDocument` is
`null` and every cross-frame member refuses. (This ADR first said
`SecurityError`; browsers answer `null`, and matching them costs nothing.)
Those two are enforceable and are enforced.

**Amended (2026-12-24, ADR-0047).** The opaque origin governed only access
between contexts: a sandboxed document still fetched, read cookies and posted
messages as its embedder. It now acts with that origin everywhere. The
restrictions are also inherited, so a frame nested in a sandbox has at least the
sandbox's own.

`sandbox` reflects as a **string**, not a `DOMTokenList`: a `sandbox.add(
"allow-forms")` that appeared to grant something would be exactly the fake the
paragraph below refuses.

The rest — `allow-forms`, `allow-popups`, `allow-top-navigation`,
`allow-modals`, `allow-downloads` — are **not** implemented and do not pretend
to be: the attribute reflects, the unimplemented tokens are listed as limits, and
nothing silently claims a restriction it does not apply. Implementing the two
that work and rejecting the rest by name is P6; parsing all of them and
enforcing two would be the silent no-op it forbids.

### D12 — A navigation records its initiator

`PendingNavigation::Load` carries an `initiator: Option<String>` — the document
URL of the realm that asked for the navigation — populated at queue time and
used by the page as the request's `Referer`.

It cannot be recovered at drain time. A *named* target (`window.open(url,
"side")`, `<a target="side">`, `<form target="side">`) queues onto a context the
initiator is not in (D10), so deriving the referrer from the frame about to be
navigated reported that frame's **own previous URL** — self-referential after
the first such navigation, and the wrong origin for any server doing
referrer-based access control. `None` means embedder-driven, which has no
initiating document and therefore sends no referrer.

Only the `Load` variant carries it: `ReplaceDocument` keeps the URL it already
has (`document.open()` does not move it) and `JavaScriptUrl` is evaluated with
the target document as its base, so for both of those the target context's own
URL is the correct answer, not the initiator's.

## Consequences

The invariant in CLAUDE.md changes text: an arena holds N rendered documents,
one per browsing context, and `IS_CONNECTED` means membership in
`rendered_roots`. Design §12's "Iframes: not loaded" is struck.

Costs taken on deliberately:

- **Two shapes of "which document" now exist in the codebase** — membership in
  `rendered_roots`, and `node_document(x) == some_frame.document`. They answer
  different questions and a call site that picks the wrong one fails silently.
  The first asks "is this rendered at all", the second "is this *that* frame's".
- **Cross-frame prototypes come from the accessing realm** (D4). This is a real
  spec divergence and the first one in this engine that a same-origin page can
  observe directly.
- **A tree-global `structure_version` means cross-frame reflow interference**
  (D1). Correct, slower; per-document counters are the follow-up if a benchmark
  shows it.
- **The frame caps are a policy, not a spec** (D3). A page legitimately building
  65 frames will be refused, and told.

**Verification.** `crates/dom/tests/documents.rs` pins that "which document" is
`containing_document` and not `node_document`, for a shadow tree and for a
second document. `crates/page/tests/frames.rs` (22) covers context creation and
discard, `src`/`srcdoc` loading, scripts running in the frame's own realm,
`contentDocument`, replaced-element sizing, the frame laying out in its own
viewport, and the display-list splice — structurally, walking
`PushClip → PushLayer → the frame's own fill → PopLayer`, with a frameless page
asserted to gain no splice at all. The splice is pinned twice more outside
Rust: `tests/goldens/iframe.json` fixes the exact
`PushClip → PushLayer → the child's items → PopLayer → PopClip` sequence, and
the `tests/reftests/iframe-basic{,-ref}.html` pair asserts the pixels it
produces — including that the clip holds content taller than the frame. `crates/page/tests/frame_scripting.rs` (20)
covers the window family, `postMessage` in both directions and its
`DataCloneError` refusals, a child's globals staying unreachable, the
`sandbox` slice, a frame navigating itself, a context being named and renamed,
`_top` reaching out of a frame, all three callers of the target resolution — a
`target="<name>"` link, `<form target>` and `window.open(url, "<name>")` —
driving the frame that answers to the name, a `<script>` appended into a
sandboxed frame not running while one appended into an unsandboxed frame runs
in *that* frame's realm, `postMessage` honouring `targetOrigin`, a repeated
(non-cyclic) reference surviving the clone, and a frame's navigation discarding
the contexts it embedded. `crates/page/tests/frame_input.rs` (7) covers a click landing
inside a frame, the crossing accounting for the frame's position, the
embedder's capturing listener seeing nothing, an `<iframe>` matching `:hover`
while the pointer is inside it **and stopping when it leaves**,
`activeElement` answered per document, and typing reaching the focused frame.
`crates/page/tests/frame_subresources.rs` (3) covers a frame's relative `<img>`,
`<link>` and `<script>` reaching the **server** at the frame-relative path and
never the embedder-relative one, plus an `<img>` firing `load` inside a frame
and inside a shadow tree. `crates/cdp/tests/{page,dom}.rs`
covers the frame tree and the `DOM` additions — including that each frame's
execution context has an id of its own, that a `worldName` init script reaches
every frame, that each frame reports a `loaderId` of its own, that a detached
frame's contexts are retired before the frame is, that a *navigating* frame's
are retired too, and that `Page.frameAttached` names a nested frame's real
parent rather than the page.
`crates/cdp/tests/network.rs` pins that a request reports the frame that
started it. Both driver runners grew iframe fixtures and checks, and
both are green: `cargo xtask puppeteer` 50/50 and `cargo xtask playwright`
23/23. `tests/wpt/expectations.tsv` was rebaselined once, and the
diff is dominated by suites whose `<iframe>` fixtures could not load before and
now run — no line moved from PASS to a failure.

Indexed and named access to a child context — `window[0]`, `window.frames[0]`,
`window.frames['inner']` — **is** implemented, after being recorded here as a
limit for one round. The limit was the wrong call under P6: `window.length`
answering 1 while `window.frames[0]` was `undefined` breaks the universal
`for (let i = 0; i < window.length; i++) window.frames[i]…` idiom *worse* than
absence would, because it throws on the first iteration instead of running zero
times. The indices are own accessors on the global (HTML's indexed window
properties); the names go on the named-properties object, so an own member of
`Window` still shadows a context sharing its name. Both are ordered by the
frame tree, not by a `HashMap` walk, or the same page would index its frames
differently between two runs. A `WindowProxy` is cached per (realm, context)
for the same reason: `window.frames[i] === window[i]` and
`event.source === iframe.contentWindow` are what the access is *for*.

**Not implemented, and tracked rather than hidden:** a download started inside
a frame, which is reported and refused rather than performed; and a nested
frame's document request keeping its own protocol id rather than taking its
`loaderId`. Chrome makes those two equal for a frame as it does for the page,
and Puppeteer's `isNavigationRequest` is `requestId === loaderId` — so a
frame's document load reads to it as an ordinary subresource. Nothing in either
driver suite exercises it, which is exactly why it is written down.

## Deliberate limits (P6 — absent beats fake)

- **No out-of-process iframes and no frame targets.** One OS thread per page
  (design §7, ADR-0027 D1) and one session per page; a frame is not a `Target`.
- **A child's globals are unreachable from another frame** and cross-frame
  objects carry the accessing realm's prototypes (D4).
- **`postMessage` clones a JSON subset** (lifted by ADR-0049, except for
  `MessageChannel`): no `Map`, `Set`, `Date`, `ArrayBuffer`,
  typed arrays or cycles. `MessageChannel` is not installed, and a non-empty
  `transfer` list is **rejected with `DataCloneError`** rather than ignored —
  silently not transferring is the fake P6 forbids.
- **`sandbox` enforces `allow-scripts` and `allow-same-origin` only** (D11).
- **No Permissions Policy (`allow`), no `csp` attribute, no per-frame CSP** — no
  CSP is enforced anywhere (ADR-0034 D6).
- **No `<frameset>`, `<frame>`, `<object>`, `<embed>`, `<portal>` or
  `<fencedframe>`.** `<iframe>` is the only embedder.
- **No `loading="lazy"` on iframes.** Every frame loads eagerly.
- **No COOP/COEP, no `crossOriginIsolated`, no `document.domain`.**
- **No `unload` or `beforeunload` on frame detach** — neither event exists
  (ADR-0022), so a frame's outgoing document observes nothing.
- **No joint session history and no bfcache**; a frame navigation is
  replace-only (D10).
- **No scrollbars in frames**, as nowhere else (design §12). A frame's overflow
  scrolls through the same clamped offsets the document does.
- **Events do not cross a document boundary** (D8): what happens in a frame does
  not bubble to its `<iframe>`. A page that wants it listens at the frame's
  nodes, or gets a `postMessage`.
- **An `about:blank` or `srcdoc` frame reports its embedder's URL** as its
  `location.href` / `document.URL`, where a browser says `about:blank` and
  `about:srcdoc`. Origin inheritance and base-URL inheritance are both spelled
  as *the document's URL* here (D4), and one field cannot hold both answers.
  The inheritance is what the common idioms need; the printed URL is what is
  given up for it.
- **A nested context is attached by the event loop, not by `appendChild`.**
  `iframe.contentDocument` is null until the next turn, where a browser has it
  synchronously — the same task-source rule D5 states for the load, one step
  earlier. The document it then finds is a real empty HTML document
  (`<html><head></head><body></body>`), so writing into it works.
- **A named `target` that answers to nothing navigates in place** rather than
  creating a context under that name. There is no registry of *page* names, so
  opening one page per click would be unbounded and would change behaviour once
  the popup cap was reached; `_blank` still opens.
- **`document.location` and `document.styleSheets` answer for the realm that
  asks, and only for it.** Both compare `this` against `cx.state.frame.document()`,
  so a frame's own script gets its own `Location` and its own sheet list — but a
  *parent* realm reading `iframe.contentDocument.location` still gets `null`, and
  `.styleSheets` an empty list, because the `Location` object and the stylist
  they would have to return belong to the child's realm and this one cannot
  reach them. Null beats the embedder's own `Location` wearing the child's name.
- **A lazy `<img>` inside a frame is judged against that frame's viewport**, not
  against the frame's position on the page. An image at the top of a frame's own
  scroll counts as visible even when the `<iframe>` is below the page's fold.
  Composing the two would need the frame's offset in the embedder, which the
  visibility walk does not have; over-fetching one frame's first screen errs
  towards a complete render, which is what lazy mode is for.
