# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

OxidePage is a modular, embeddable **headless web engine** in Rust, assembled from production-grade components (html5ever, stylo, taffy, parley, QuickJS-NG, tiny-skia). It targets headless automation and offscreen rendering (PNG, PDF).

## Authority of documents

1. `docs/rust-engine-design.md` — the architecture baseline (design principles **P1–P7** in §2, pipeline §4, threading §7, security §8, phase plan §10, deliberate v1 limits §12).
2. `docs/adr/` — ADRs record deviations from and refinements of the baseline. **ADRs win over the design document where they conflict.**
3. `docs/status.md` — current phase status; keep it in sync with behavior changes. `README.md` itself is user-facing (what the project does, install, CLI/library usage) — don't put implementation status or dev workflow there.

Write a new ADR (copy `docs/adr/0000-template.md`) for any change to crate boundaries, public API shape, dependency selection, security posture, or a design principle. ADR-0003…0027 cover the phases already landed and are the fastest way to learn *why* a subsystem looks the way it does.

## Build & test

**Prerequisites:** `python3` must be on `PATH` — stylo's `build.rs` runs a mako code generator. On **Linux** you also need fontconfig's development files (`libfontconfig1-dev` on Debian/Ubuntu): `parley/system`, on by default through `layout`'s `system_fonts`, links it, and its `build.rs` panics rather than degrades when `pkg-config` cannot find it. macOS and Windows use their own font APIs and need nothing.

```sh
cargo build --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check

# The optional paint decoders are off by default; CI builds and tests them separately.
cargo clippy -p oxidepage-paint --all-targets --features svg,webp -- -D warnings
cargo test -p oxidepage-paint --features svg,webp

# `Intl` is on by default and always on in a build of the workspace (xtask asks for it),
# so what a build without it does has to be asked of single packages. Features: intl,
# intl-words, intl-currency-names (ADR-0062, D11); CI does it for "" and for "intl".
cargo test -p oxidepage-bindings -p oxidepage-page --no-default-features --features "" --test worker_scope --test page --test intl

# CI also runs these two, which nothing else covers:
cargo audit                                    # RustSec gate over Cargo.lock
cargo +1.96.0 check --workspace --all-targets  # the declared MSRV

# Size-optimized binary (29.9 MiB vs release's 38.2 MiB, <1% slower):
cargo build --profile min-size -p oxidepage-cli   # -> target/min-size/oxidepage
# ... and without `Intl` (18.3 MiB): add --no-default-features
```

The `min-size` profile keeps `opt-level = 3` and `panic = "unwind"` **on purpose**, and the reasons are load-bearing — read the comment above it in `Cargo.toml` before touching it. In short: a whole-binary `opt-level = "s"` measured **2x slower** end-to-end (the engine is compute-bound in raster/shaping/cascade/JS), and `panic = "abort"` would defeat `layout::webfont`'s `catch_unwind` trust boundary, turning a hostile web font into a remote process kill. Per-crate `opt-level = "s"` entries are each measured, not guessed; `psl` is deliberately absent because "s" changes it by zero bytes (it is a compiled data table).

A `cargo audit` finding is fixed by bumping `Cargo.lock`, never by an ignore entry. GitHub Actions are SHA-pinned with the version in a trailing comment and moved by Dependabot, so `dtolnay/rust-toolchain` needs an explicit `toolchain:` at every use.

Single tests (integration binaries are named by file stem):

```sh
cargo test -p oxidepage-layout                                   # one crate
cargo test -p oxidepage-dom --test html5lib                      # one test binary
cargo test -p oxidepage-page --test geometry -- --exact <name>   # one test fn
cargo test --workspace shadow                                    # substring across all binaries
```

`crates/layout/tests/profile_incremental.rs` is `#[ignore]`d (ad-hoc profiler): run with `-- --ignored --nocapture`.

Benchmarks (criterion, not run in CI but compiled by `--all-targets`):

```sh
cargo bench -p oxidepage-layout --bench reflow
cargo bench -p oxidepage-page --bench geometry_rmw
```

## Conformance runners (`cargo xtask`)

`xtask` is aliased in `.cargo/config.toml`. Its arg parser is hand-rolled — flag syntax is exact (`--filter <substr>` as two argv items).

```sh
cargo xtask codegen [--check]        # regenerate crates/bindings/src/generated.rs from WebIDL
cargo run --release -p xtask -- wpt  # WPT subsets; ALWAYS --release (debug takes ~11 min)
cargo xtask wpt --filter <substr>    # substring of the full test path
cargo xtask wpt-single tests/wpt/vendor/dom/nodes/Node-appendChild.html ['?variant']
cargo xtask wpt --update             # rebaseline expectations.tsv
cargo xtask golden [--update] [--filter <stem>]   # display-list JSON goldens
cargo xtask reftest [--filter <stem>]             # Ahem pixel reftests
cargo run --release -p xtask -- test262           # ECMA-402, the tests of `Intl`; --update, --filter
cargo xtask intl-data [--from <unpacked CLDR>]    # regenerate crates/intl/data
cargo xtask puppeteer [--update] [--filter <substr>]  # real Puppeteer over the CDP endpoint
cargo xtask playwright [--update] [--filter <substr>] # real Playwright over the CDP endpoint
```

`puppeteer` and `playwright` both need a Node toolchain and install their
directory's pinned driver (`puppeteer-core`, `playwright-core`) on first run.
Each starts the endpoint **in process** and serves fixtures from loopback, so CI
still touches no network. Everything not driver-specific is shared in
`xtask/src/nodeharness.rs`, so a fix to the harness contract cannot apply to one
runner and not the other.

`tests/wpt/vendor/` and `tests/html5lib-tests/` are committed, so a fresh clone needs no fetch. `fetch-wpt` / `fetch-html5lib` exist only to bump the pinned upstream revisions.

**The expectation files are a two-sided contract, not a suppression list.** Both runners fail CI on regressions **and on unexpected passes and stale entries**:

- `tests/wpt/expectations.tsv` — only non-PASS outcomes are listed; absent means expected PASS. Regenerate with `cargo xtask wpt --update` (it refuses `--filter`, since an update rewrites the whole file, and refuses to write if the run had any HANG/CRASH — re-run until clean). A script test runs once per global it asks for: `x.any.js` in a window under its own name, and in a dedicated worker as `x.any.worker.html`, unless `// META: global=` leaves one out.
- `tests/html5lib-expectations.txt` — enforced by a plain `#[test]` in `crates/dom/tests/html5lib.rs`, not by xtask. Hand-delete the lines you fixed.
- `tests/automation/expectations.tsv` — one `name<TAB>FAIL` line per Puppeteer check that is expected to fail. Regenerate with `cargo xtask puppeteer --update` (it refuses `--filter`, for the same reason `wpt` does).
- `tests/playwright/expectations.tsv` — the same, for `cargo xtask playwright --update`.
- `tests/test262/expectations.tsv` — the same, for `cargo xtask test262 --update`.

So **fixing a bug breaks CI until you update the expectation**. The expectation edit lands in the same commit as the behavior change; diff the regenerated TSV and confirm every line that vanished is one you meant to fix.

**Goldens** are byte-compared display-list JSON; on mismatch, actual output lands in `target/golden-out/`. **Reftests** have no `--update` — the expectation is a hand-written `-ref.html`; on failure inspect `target/reftest-out/{name}-{test,ref,diff}.png` and either fix the code or edit the reference.

**Determinism:** the WPT **Ahem** font is bundled (`crates/layout/assets/Ahem.ttf`) and registered unconditionally — every glyph is a 1em square, so `font: 100px Ahem` + `"AAA"` is exactly 300px on every platform. The golden and reftest runners additionally call `disable_system_fonts()` (a process-wide runtime latch, since Cargo feature unification makes the `system_fonts` feature impossible to turn off per-runner), which makes Ahem back every generic family. `crates/layout/tests/deterministic_fonts.rs` guards that latch and must stay in its own test binary.

## CLI

```sh
cargo run -p oxidepage-cli -- eval <file.html | http(s)://URL> [expr] [--viewport WxH] [--settle-ms N]
cargo run -p oxidepage-cli -- dump <file|url> [--format layout|display-list] [-o out]
cargo run -p oxidepage-cli -- render <file|url> -o out.{png,jpg,pdf,html} [--dpr N] [--full-page] [--paper A4]
```

```sh
cargo run -p oxidepage-cli -- serve [--port N] [--viewport WxH] [--allow-private]
```

`--allow-private` is needed to hit loopback/private hosts (SSRF filter is on by default).

`serve` starts the CDP endpoint and prints its WebSocket URL on **stdout** (the banner goes to stderr). Five defences, all structural: it binds `127.0.0.1` only; every request must carry a loopback `Host` (without that check a hostile page rebinds its own domain to `127.0.0.1` and drives the endpoint through the user's browser); a request carrying an `Origin` is refused, because a browser applies no CORS to `new WebSocket` and such a request has a genuinely loopback `Host`; `/json/new` takes `PUT` only, since `GET`/`POST` are CORS-simple and an `<img src=…>` would otherwise let any page open and navigate a target; and the WebSocket path carries a 128-bit CSPRNG token. The token is **not** secret from anything that can reach the port and read a reply — `/json/version` publishes it, as Chrome's does, because that is how `puppeteer.connect({ browserURL })` finds the socket. The SSRF filter protects the content the engine loads, not the operator: reaching the port is equivalent to owning the process.

## Architecture

### Layering (strictly acyclic)

```
base ──┬─ dom ── style ── layout ── paint ─┬─ raster-skia ─┐
       │                                   └─ export-pdf ──┤
       ├─ net ─────────────────────────────────────────────┤
js, intl ┴──────────── bindings ─────────────────────────────┴── page ─┬─ engine ── cdp ─┬─ cli
                                                                      └─────────────────┘
idl (build-time only: consumed by xtask codegen, not by any runtime crate)
```

- **`idl` is not a dependency of `bindings`.** It is a codegen library driven only by `cargo xtask codegen`; its output is checked in as `crates/bindings/src/generated.rs`.
- **`page` is the only crate that sees the whole stack.** `bindings` deliberately does not depend on `paint`/`raster`/`page` — the render cache lives on `Page`, not on `PageState`.
- **A world has a global object of its own, and `page` owns the table of them** (ADR-0033, ADR-0054). A driver's isolated world is a whole `Runtime`; the main worlds of frames of one origin are contexts of *one* `Runtime`, a `RealmGroup`. `WorldTable` lives in `crates/page`; `bindings` reaches another world only through the `WorldEnter` trait it defines, held as a **`Weak`** on `PageShared` so the `Page → WorldTable → realm → WorldState → PageShared` chain stays acyclic. Entering a world whose runtime is already on the stack *under another runtime* is refused, not queued: `Context::with` is a `RefCell::borrow_mut`, so re-entry would panic. Windows that share a runtime enter each other freely.
- **`engine` is above `page`, and `cli` does not go through it** (ADR-0027). `Browser` → `BrowserContext` → `PageHandle` are `Send + Sync` façades over one OS thread per `Page` — `Page` is permanently `!Send` (rquickjs without `parallel`, stylo's thread-locals), so only messages cross. The edge points one way and stays that way: `page` learns nothing about browsers or protocols because a command is an opaque `Box<dyn FnOnce(&Page) + Send>`. Adding a `page → engine` dependency is how that inverts.
- **`cdp` is above `engine`, and only `oxidepage serve` reaches it** (ADR-0030). It owns the WebSocket, the target registry and the command lanes; nothing below it knows the protocol exists. Every other CLI subcommand still drives one `Page` synchronously and depends on neither `engine` nor `cdp`.
- `capi` and `raster-vello` are documented **stubs** for later phases.

### Pipeline

`Page::navigate` → `NetService::fetch_blocking` → byte decode (BOM > HTTP charset > `<meta charset>`) → **streaming parse loop**: `Parser::run()` returns `ParseSignal::Script(node)` at each suspension point, where the loop drains style updates, runs the script, then resumes.

`Page::flush_layout()` is the single funnel into layout: `drain_style_updates()` then `LayoutEngine::reflow()`, which early-outs on a `ReflowStamp`, runs the stylo restyle traversal, then either incrementally patches the box tree or rebuilds it, then runs taffy.

`build_display_list()` walks the box tree in stacking-context order. The `DisplayList` is flat, backend-neutral, `Send` and JSON-dumpable — raster (`tiny-skia`) and PDF (`pdf-writer`) are dumb consumers of the same list (**P5**).

The cached display list is keyed on a `PaintStamp` (dom/style/element-scroll/images/fonts versions) and is built **unscrolled** — document scroll is applied at *raster* time, so `position: fixed` stays pinned and the cache survives scrolling. Full-page lists are never cached (the stamp can't distinguish the two paint origins).

### Invariants you will silently break if unaware

**Generation-checked ids.** `NodeId` is `{u32 index, NonZeroU32 generation}`. `Arena::free` bumps the generation; a slot whose generation would wrap is retired, not recycled. `Arena::node`/`node_mut` **panic** on stale ids — use them only where liveness is established, else `get`/`get_mut`. Any `NodeId` stored across a task boundary is a snapshot and **must be re-validated at the drain boundary** (`StyleUpdate`, image updates, `MutationRecord.target`, `Event.target`).

**One invalidation code path** (`crates/dom/src/tree.rs`). Every mutation goes through `insert_internal` / `remove_internal` / the attribute and character-data primitives, which mutate, queue MutationObserver records, and run the invalidation hook (dirty bits + stylo `RestyleHint`/`ServoElementSnapshot`). Public spec algorithms validate and *delegate*. **Never mutate node fields directly** — invalidation, `propagate_connectedness`, `note_stylo_restyle`, and `snapshot_element` would be skipped silently. Downstream consumers key on `style_version` / `structure_version` / `id_version` / `frame_version`.

**Wrapper cache identity + pin contract** (design §5.3, ADR-0033, `crates/bindings/src/cx.rs`). **The wrapper cache, the slab, the pins and the listener registry are per runtime** (`RealmGroup`), and the rest is per world: the global, the prototypes, the remote-object store. The DOM under them is one, so a node has a wrapper per *runtime*, and no `JsValue` can cross from one to another (`Persistent::restore` compares runtime pointers, which is what makes a leaked wrapper a typed error rather than silent corruption). Within a runtime: the cache is keyed by arena *index*, so `node_to_js` generation-checks both the incoming id and the cache hit's payload — otherwise a stale id returns the wrapper of an unrelated node now in that slot. Creating a wrapper **pins** the node; `DomTree::pin` is a refcount, so *N* runtimes hold *N* pins and the node frees only when the last one goes. The cache is weak, and GC finalization flows back through `Page::process_finalized` → `dom.unpin(id)` → `free_detached_tree_if_unpinned`; `take_finalized` is per runtime, so slab keys can only ever reach their own `RealmGroup`. Freeing is refused while the parser is active or mutation records are pending. A wrapper is not the only pin holder: **pending activity pins too** — a queued or in-flight `<img>` load holds one from `push_image_update` / `start_image_load` until the drain and `notify_image_waiters` release it (ADR-0028), because the preload idiom keeps no JS reference to the element. So does a `<script>` from the moment it is queued for preparation until its event has fired (ADR-0058). **Exception:** upgraded custom elements are held strongly in `WorldState::custom_wrappers`, main world only. Connected-wrapper retention (ADR-0018) is a page-level **log** with a per-world cursor, because the DOM's own queue is destructive and the first world to drain would starve the rest. `WorldState` is recovered from the JS scope, never captured — that is what makes JS→Rust cycles structurally impossible, and it is why `WorldTable::teardown` releases every world's values before freeing any runtime: a value holds its runtime (ADR-0053 D4), so one left behind anywhere costs the whole heap of a document that is gone. `oxidepage_js::live_runtimes()` is how a test sees that.

**Windows of one origin share a runtime, and four things follow** (ADR-0054). *Whose window?* A host function runs in the realm it was *made* in, not in the caller's, so `cx.state` is the window the member is of; a member whose answer depends on who asks (`parent`, `event.source`, whose URL resolves an address) uses `BindCx::asking()`. *Does it still exist?* Script keeps functions of a removed frame, and once the page has taken the window apart another one stands in for it: a member that *starts* something or *changes* its window must first test `BindCx::window_is_gone()`, or it does so to the caller. *Whose origin?* All nodes of a page are in one arena, so any member that hands out a node must go through `node_to_js`, which refuses a node of another origin's document; an origin is checked at every use of a `WindowProxy` or a `Location`, never once when it is made. *Who keeps it?* What a window adds to something shared has to name that window (`BindCx::adding`) and is taken out in `RealmGroup::leave`; so is what listens *at* a window, because a `FrameId` outlives the document. What others listen for at the nodes of the document it showed goes on, and its functions are then held by those nodes' wrappers, not by Rust, whose references the collector cannot follow (`windowless.rs`, D10): a `Callback` of the registry may be there, so read it through `BindCx::callback`, and hand what you take out of the registry to `RealmGroup::let_go`. And a context is never freed by dropping it: QuickJS keeps uncounted pointers to contexts in its job queue, so `crates/js` parks it (`Gone`) until `Heap::collect` runs with no job queued.

**One transform, resolved once** (ADR-0026). `layout::transform::resolve` is the only place a CSS `transform`/`translate`/`rotate`/`scale` becomes a matrix, and it lives in `layout` — not `paint` — because geometry and hit testing need it and `paint` depends on `layout`, not the reverse. The matrix it returns is in the space of the `border_box` handed in (origin baked), which is what lets paint pass an absolute box and layout a local one. A post-layout pass caches the **local** matrix on `LayoutBox::transform` (geometry has no access to computed styles); `geometry::absolute_frame` composes the chain, `hit_box` inverts it. Writing a second resolver is how paint and geometry drift apart — the same reason `multicol::map_flow_point` exists. Note the deliberate carve-out: `offset*`, `client*` and `scrollWidth`/`scrollHeight` stay **untransformed** per CSSOM-View, and a WPT file pins that.

**Animations are at the time of the tree, and that has to be asked first** (ADR-0061). `DomTree::animation_time` is the moment styles are computed for; only `Page::set_animation_time` moves it, 16 ms apart at the least, at the start of a task, in "update the rendering" and before a flush. `StyleEngine::advance_animations` takes the animations there and changes `style_version` if one of them moved, so call it *before* you compare anything with that version, as `reflow` and `computed_value` do; a cache that is asked without it shows an animation where it was. Nothing wakes the page to move an animation, only what script can hear of (`next_animation_events`). `style` and `layout` collect the events and never dispatch them: they run under a geometry getter. What ends by itself counts in `is_idle`, what repeats for ever must not, or `settle` runs out its budget on every page with a spinner. What an element has is in `Animations::known` and nowhere else: stylo's `DocumentAnimationSet` is a picture of it that stands still, shown anew after every restyle, and what stylo starts or cancels in there is thrown away. What starts is worked out afterwards (`animations/matching.rs`) from styles that no animation has touched, so an animation never starts a transition and a nested one goes to where its parent is going. `DomTree::note_animation_moved` therefore asks only for the animation levels to be replaced: a stronger hint makes a step of an animation look like a change of the style. An element that leaves a rendered document loses its computed style there and then (`set_connectedness_composed`), which is what makes a moved one start over.

**The flat tree is the one authoritative tree.** `DomTree::flat_tree_children`/`flat_tree_parent` implement shadow-DOM slot projection, and **both** consumers — stylo's restyle traversal (`dom/src/stylo.rs`) and box-tree construction (`layout/src/construct.rs`) — use it and nothing else. A new traversal written against `children()` silently desyncs style from layout under shadow DOM. Box construction goes down through `DomTree::rendered_children` (ADR-0063), which is the flat tree without what a closed `<details>` hides: styles are computed for that too, boxes are not made. And whether an element generates a box is `LayoutEngine::generates_box`, not `box_for_node`, which knows no inline elements. The way up has to match: `mark_dirty_ancestors` goes through the `<slot>` that an element is assigned to, or the restyle, which comes down through it, never gets to the element.

**The top layer is a list in the DOM, and its boxes hang from the root** (ADR-0064). `DomTree::top_layer(document)` has the modal dialogs, the topmost last; `rendered_children` leaves them out, and `construct.rs` adds their boxes, each after its `::backdrop`, as the last children of the root box with `LayoutBox::in_top_layer`. They are nobody's children in any other sense: a walk over the children of the root that paints or hits has to pass them over and take `LayoutTree::top_layer` instead. What a modal dialog blocks is `DomTree::is_inert` and nothing else; whoever hands out the focus or a target of the pointer asks it. A box that nothing contains (`in_initial_block`) is laid out against the viewport as taffy's `Position::Fixed`, whatever its CSS position, so test a taffy position with `is_out_of_flow()`, and whether a box scrolls with the document with `LayoutTree::is_fixed_to_viewport`.

**What can have the focus is said in one place** (ADR-0065): `crates/dom/src/focus.rs`, which goes by the flat tree and is told by the caller, through `IsShown`, what layout shows. Move the focus with `imp/focus.rs::move_focus` only, which fires the events. `document.activeElement` is not `DomTree::focused()`: that may be in a shadow tree or a frame, and is retargeted on the way out.

**There are many documents, and one *rendered* one per browsing context** (ADR-0017, ADR-0035). `new Document()` / `DOMParser` / `createHTMLDocument` create real Document nodes. They are inert **structurally**, not defensively: `propagate_connectedness` grants `NodeFlags::IS_CONNECTED` only to a member of `DomTree::rendered_roots`, and style, layout, resource loading, custom-element upgrades, the `getElementById` index and event bubbling to the `Window` all gate on that flag. An `<iframe>`'s document joins that set through `add_rendered_root`; a `DOMParser` document never does, which is why it is still inert. So `IS_CONNECTED` means "in *a* rendered document" — and every consumer of it is a **routing** question, not a boolean: *which* engine, *which* frame. `DomTree::in_rendered_document` is the image-loading gate ADR-0028 D3 used to spell as `node_document(el) == dom.document()`; the *spec's* `isConnected` is `DomTree::is_spec_connected`, and only the JS getter uses it. A document member that reflects the browsing context (`defaultView`, `currentScript`, `styleSheets`, `readyState`, anything that flushes layout) must check `this == cx.state.frame.document()`, **not** `dom.document()` — `imp/document.rs::is_page_document` is exactly that, and getting it wrong is how a script in an iframe silently mutates the page's tree. Reaching a node's *engines* from another realm (`iframe.contentDocument.body.offsetWidth`) goes through `BindCx::frame_for`. **"Which document" is `containing_document`, never `node_document`**: a node inside a shadow tree is owned by its shadow root, so `node_document` can answer with a `DocumentFragment`. **A `document::` member takes a *document*** — `scrollParent` once passed an Element and got away with it only because the parameter was ignored.

**A pinned node pins its node document** (`DomTree::pin`/`unpin`/`adopt`). A node created by `doc2.createElement()` and never inserted is its *own* detached root, so it is not in doc2's subtree and `subtree_has_pins(doc2)` cannot see it — without the owner pin, GC of the doc2 wrapper would free doc2 and leave `el.ownerDocument` naming a freed slot. `pins[doc]` therefore counts the document's own wrappers **plus** one per pinned node it owns, and adoption *moves* the pin. `Node.owner` is `None` **iff** the node is a Document; `insert_internal` re-owns the inserted subtree (the spec's adopt-on-insert), which is why the parser, cloning and grafting get adoption for free.

**`CDATASection` is a Text node for every rule** — hierarchy validity, `:empty`, whitespace, layout. Test with `Node::is_text` / `is_text_kind`, never `NodeKind::Text` alone; the compiler will demand a new `match` arm and happily accept the wrong (permissive) answer. `normalize()` is the one deliberate exception (it merges *exclusive* Text nodes, which a CDATASection is not).

**Reflow must never re-enter JS** — callers hold `RefCell` borrows on dom/style/layout.

**Making an error object runs script** — the page's `Error.prepareStackTrace` (ADR-0054 D9). Throw a `DOMException` with `cx.dom_throw`/`dom_exception`, which leave the object to be made after the member has returned; `make_dom_exception_value` and `JsThrow::made` make it on the spot, so call them with nothing borrowed.

**Every exception goes through `bindings::errors`** (ADR-0057): the page's `error` event first, the embedder with what that leaves unhandled. Never hand a script's error to `HostHooks::report_error` yourself, and never show one to the page: that of another origin's script fetched without CORS quotes text the page may not read, and `errors` knows which those are. A script's text goes through `errors::eval_script` with whether the page may read it. Reporting runs script, so do it with nothing borrowed.

**Reflow can fail, and a failure throws the whole tree away** (ADR-0037). `LayoutEngine::reflow` returns `Result<(), LayoutAborted>`: a 10 s wall-clock deadline is polled on a stride (`layout::budget::checkpoint`, at taffy's `compute_box_layout` funnel and at every unbounded loop the crate owns), and a `catch_unwind` around the whole pass turns both a tripped deadline and a panic *inside* layout — an assertion in taffy or parley — into that error instead of a dead page thread. There is no half-laid-out state to salvage, and that is exactly the unwind-safety argument: the box tree, the build snapshot and the success stamp are all discarded, so recovery is a full rebuild (the restyle set was already drained before the abort was possible). Adding a new unbounded loop in `layout` means adding a `checkpoint()`; adding one that can be reached from a `Drop` impl is a panic-during-unwind, i.e. an abort. `aborted_stamp` makes a retry at the same stamp fail fast, so a bad page burns one budget, not one per caller (it leaves out steps of animations, `DomTree::mutation_version`, or a spinner would burn one each time) — and `set_budget` clears that gate when the limit *changes*, which is the only way a static document ever recovers from an abort. Upward the abort travels out-of-band — `Page::take_layout_abort()`, overwritten in full by every flush — because a geometry getter answers zeros (the `display: none` answer, never half a rectangle) and paint keeps the **previous** display list rather than caching a blank one. An artifact built from an aborted flush (screenshot, PDF, layout metrics, a CLI dump) must report the failure, not ship the empty result.

**A `<script>` is prepared in one place** (ADR-0058 D4): `bindings::prepare_script`, for the parser, a frame's parser and an insertion. Go by the `PreparedScript` it returns, never by the element again: script may have changed it, moved it or taken it out since.

**A module goes through the engine's own list** (ADR-0058). Import the module of a `<script src>` with `JsScope::import_module`: `eval_module` adds a second module of the same name, and that runs twice. It is only for inline ones and the one a worker starts with.

**The engine gets a module when all it imports is there** (ADR-0060, `crates/page/src/modules.rs`). A fetch that the engine asks for stops the page and is on the script's time limit, so a `<script type=module>` is a `ModuleGraph` until its last import is in the world's `ModuleMap`, from which `ModuleLoader` serves the engine. An entry that says `Awaited` has to have a request or a scan behind it, or the next script that needs the module waits for ever: whoever cancels those calls `forget_awaited`. A script that nobody stands still for starts in `Page::start_script`, whatever brought it, and is over in one place: `finish_queued_script` when it is its turn, or `drop_scripts_of` when its document goes. Between the two its element is pinned once, and every request and every graph counts once in `in_flight`.

**`unsafe` is denied workspace-wide.** `crates/js/src/quickjs.rs` allows it function by function, each with a `SAFETY` note (ADR-0049, ADR-0054 D8), and `crates/dom/src/stylo.rs` is the single `#![allow(unsafe_code)]` module (stylo mutates through `&self`; soundness rests on interior mutability plus stylo's exclusive per-node access). A `NodeRef` is a pointer-sized handle valid only inside an `enter_active_tree` scope.

**Navigation: a window ends with its document** (ADR-0053). A commit retires every world of the outgoing document, the main one included, and installs new ones over the next, so nothing may hold on to a world, its `WorldState` or a value of it across a navigation: the main world is always `MAIN_WORLD`, and only its `context_id` tells one window from the next. The bare realm is made *before* anything of the commit is announced, because a navigation that fails afterwards cannot go back; the window is installed into it *after* the new tree, engines and origin are in place. Whatever waits in a queue of the browsing context *for* a window has to be dropped in `FrameShared::end_window`, or the next site gets it: ids do not protect it, `MAIN_WORLD` and the `FrameId` stay the same. The window's clock starts with it (`FrameShared::start_window_clock`): `performance.now()`, `Event.timeStamp`, `navigationStart` and an animation frame's timestamp count from one origin, so read them all through `BindCx::now_ms` / `FrameShared::window_time_at`. Only `document.open()` keeps the window, its clock included, through `WorldState::reset_for_replacement`, and that is also why the top-level document node is always arena slot `(0, gen 1)`: the JS `document` wrapper has to keep resolving there. Every *other* old id goes stale only because the replacement arena is seeded above the outgoing one's generation high-water mark (`DomTree::successor`) — a plain fresh arena would re-issue the same generations, and an id the old document handed to script would silently **alias** an unrelated new node instead of dying. `RenderState::reset()` must be called on navigation, or the fresh engine's all-zero stamp matches the stale cached list.

### Event loop (`crates/page/src/lib.rs`)

`run_until_stalled_until(deadline)` drains task sources in a fixed order: finalized wrappers → queued navigation → **embedder commands** → style updates → script updates → custom-element reactions → scripts that have come in, `async` ones and those inserted in order (ADR-0060) → messages between frames → what dedicated workers sent (ADR-0049) → image updates → visible/background image loads → inline-SVG raster → font-face loads → completed frame documents (`load` inside a frame, then on its `<iframe>`) → the top-level document's own `load`, when its navigation did not wait for it (ADR-0052) → sibling `storage` events → `toggle` of `<details>` and dialogs, and `close` of these (`dom::due_events`, ADR-0064) → scroll events → observer delivery (ResizeObserver/IntersectionObserver — deliberately *outside* "update the rendering", per ADR-0011) → performance-timeline tasks (`PerformanceObserver`, per world, gated on `WorldState::performance_task_due` so no page pays a JS entry for it; ADR-0048) → net events → rejections nobody handled (`unhandledrejection`, per world; ADR-0057) → the events of CSS animations and transitions (ADR-0061) → one due timer → a rendering opportunity on a 16 ms cadence.

`Page::settle(budget)` is the **settle budget**: run to stall, return iff no timer, no pending rAF, no animation or transition that will end, no in-flight net and no busy dedicated worker. Otherwise it does exactly **one blocking wait** — `wait_for_work(min(next_timer, next_render, budget_end))`, a `crossbeam::Select` over the net receiver, the embedder's command port, the workers' channel and that of the thread that finds out what modules import (ADR-0060). That single call unifies the async net thread, the timer heap and a driver's commands with the synchronous page thread (ADR-0004, ADR-0027 D4): no busy-wait, no polling. It is the *only* park — `await_subresources`, `await_pending_stylesheets` and `await_deferred_script` call the same helper, so the count of blocking waits per iteration stays one. **A disconnected `Receiver` is permanently ready in a `Select`**, so `wait_for_work` returns `false` on command-port disconnect and the caller must stop looping; re-registering it converts the one park into a 100%-CPU spin visible only as a CPU graph.

**A dedicated worker is a thread with a `Runtime` of its own, and everything between it and the page is `Send`** (ADR-0049, `crates/page/src/worker/`). Three rules keep it that way. *The thread's values die before its runtime on every way out* — that is `Drop for Worker` in `thread.rs`, which a panic and an interrupted task reach too; a new field holding a `JsValue` has to be let go there, or the runtime is never freed. *Every wait on the worker's thread watches the stop channel*, because the flag only stops the interpreter: a bare `recv()` in a hook is a worker `terminate()` cannot reach. *The page makes the worker's requests* (`WorkerTable::start_request`), which is what puts them under interception, the SSRF filter and the page's budgets; giving a worker a `NetService` would go around all three. `WorkerTable` answers script with script on the stack, so it only takes notes: entering a realm, starting a request and starting a thread all belong in `Page::drain_workers`.

**The command port is a task source, and ordinary jobs obey the navigation guard.** A `PageJob` arriving mid-wait runs immediately only if `!in_job && !navigating && !state.parsing()`; otherwise it parks in `pending_jobs` and drains at the top of the loop — which also takes what has reached the port since the last wait, because a page that never runs out of work never waits — after the navigation drain (which invalidates every node id a job might hold) and before the page's own sources (a job is the driver's turn and must not be starved). **A job leaves the page's tasks to the loop** (ADR-0056): it ends in `Page::finish_command` (input in `finish_input`), which runs only what a browser has done by the time script returns, and never in `run_until_stalled`, which on a page that never rests holds the driver's answer for 30 s. In return the loop gives the page one whole turn between two batches of jobs, so a flood of commands cannot starve it. **A suspended page is deliberately not excluded** (ADR-0034 D3): a pause for a debugger stops the page's own scheduling, not the protocol, and a driver sends its whole session setup before `Runtime.runIfWaitingForDebugger` — deferring that deadlocks the setup the pause exists to allow. So the suspended branch of the loop runs the driver's turn and nothing else: commands, non-main job queues, mutation records, binding payloads and deferred awaits. Anything reachable from a job that *waits* on the page's own work is the sharp edge here — `wait_until` returns instantly while suspended, so a loop around `settle` must test `cannot_progress()` or it spins. This is the same guard ADR-0022 gave script navigation, for the same reason: `await_subresources` and `await_pending_stylesheets` re-enter the loop from *inside* `load_document`, holding `RefCell` borrows on dom and style plus live parser handles, so a job that evaluated script there is a deterministic `BorrowMutError`, not a race. **`control` jobs are the exception and run at any wait point** — today `Page::request_close`, `Page::suspend`, `Page::resume` and `Page::is_suspended`, which is what keeps a page interruptible while it is blocked on a slow load. (The protocol reads `is_suspended` off an atomic mirrored on `PageHandle` instead, because its caller is a connection's event thread and even a control round trip can stall behind a page spinning in script.) `PageJob::control` is public, so the bar is a convention you must hold: `Cell`s and channels only. Anything that enters JS, borrows the DOM or flushes layout is a `BorrowMutError` waiting for the right timing. A dialog answer is the related case that is *not* a job at all — it travels on its own rendezvous channel, because a page parked in `run_dialog` services no ordinary job and an answer queued on the command port would sit behind the very block it is meant to release.

**A load has two halves, and only the first keeps the driver out** (ADR-0052). Up to `DOMContentLoaded` it is one blocking call under `navigating`/`parsing`. After that, `WaitUntil::DomContentLoaded` returns and `Page::complete_load` fires `load` from the loop, so commands and new navigations run in between; `WaitUntil::Load` still waits in place. Anything a load leaves for later belongs in `OwedLoad`, which `reset_document_state` drops with the document, and must be folded into `next_wakeup` and `is_idle`, or the page parks on it or settles without it.

`Page::with_cx` is the single entry into JS; it arms the `ScriptBudget` (10 s default, enforced via the engine interrupt callback) at the outermost call, so a task and its microtasks share one deadline. Microtask checkpoints run after every callback into JS.

**MutationObserver delivery is a real microtask, not a checkpoint sweep.** The compound microtask is enqueued onto the *engine's own promise-job queue* the moment a record is queued — from the host-call trampoline (`cx::native`), the one point where the mutating call has released its `dom` borrow and no further JS has run. That is what orders delivery **against** promise reactions: `await Promise.resolve()` later in the same task must not overtake records queued before it. It is queued only for records of *this* runtime's observers (ADR-0056 D5): for another world's it would deliver nothing and re-queue itself until the script budget ran out. Delivering observers only after `pump_jobs()` had drained the whole job queue inverted that ordering. `microtask_checkpoint`'s trailing `deliver_mutation_observers` remains the fallback for records queued outside JS (the parser).

`NetService` owns a multi-thread tokio runtime *living on the page thread*; requests are spawned and progress comes back as `NetEvent::{Headers, Chunk, Done, Error}` over a crossbeam channel, tagged by `RequestId`. `dispatch_net_event` routes by id through the page-owned maps (async scripts → sheets → images → fonts), falling through to `bindings::deliver_net_event` for script-initiated `fetch`/XHR. It **must** call `finish` on every terminal event or the bookkeeping grows unbounded.

**`data:` is decoded above the scheme gate, not by widening it** (ADR-0029). `fetch_inner` returns early for `data:` beside `file://`, so every consumer — scripts of all four flavours, modules, sheets, `@import`, images, fonts, `fetch`/XHR — gets it for free and the async ones keep their `NetEvent` timing. Do **not** add `data` to `ResourcePolicy::allowed_schemes`: the early return is deliberately *outside* the redirect loop, which re-checks the gate per hop, and that is the only thing keeping an `http:` → `data:` redirect a network error. `net::data::decode` is the one decoder — it percent-decodes *before* base64, per the Fetch data: URL processor, and `page`'s inline image/`@font-face` paths call it rather than rolling their own. It takes a **required** `max_bytes` and refuses over it before allocating, checked on the *encoded* length (ADR-0038 D2); the required parameter is the point — a new call site cannot compile without deciding its limit. The cumulative `max_requests`/`max_total_bytes` counters stay uncharged for `data:` on purpose, but `file://` **is** charged against both (D1), so do not read the two early returns as one rule. `blob:` is the third early return and follows the same rule (ADR-0042): answered from the page's `BlobUrlStore` above the gate, never added to `allowed_schemes`, so an `http:` → `blob:` redirect is blocked too.

### Adding a DOM interface or method

`crates/bindings/src/generated.rs` is `@generated` — **never edit it**. Hand-written implementations live one-module-per-interface in `crates/bindings/src/imp/`, where function names are snake-cased member names (`set_*` for setters, `constructor` for IDL constructors). The generated glue *calls* these, so an IDL change surfaces as a compile error in `imp/` — that is the drift protection.

1. Add the interface/member to the right `crates/idl/webidl/*.webidl`.
2. For a *new* interface, add it to `NODE_INTERFACES` and/or the `this_unwrap` match in `crates/idl/src/lib.rs`. Every registered interface needs a `this`-unwrap, even with zero members. An unsupported IDL construct is a **build-time error, not a silent gap**.
3. If node-backed, map tag → interface in `html_interface_for` (`crates/bindings/src/cx.rs`).
4. `cargo xtask codegen` (CI gates freshness with `--check`).
5. Implement the now-missing `imp::<module>::<fn>`; the compiler dictates the exact signature.

JS-side helpers (the `WeakMap` wrapper cache, proxy traps) live in `crates/bindings/src/bootstrap.js`, `include_str!`d and evaluated at realm install; the Streams Standard is its sibling `streams.js` (ADR-0048), and structured clone is `clone.js`. The process compiles each once and every realm loads the bytecode (ADR-0051, `engine_scripts.rs`), so what they *do* when they run is the per-iframe cost, and their size a tenth of what it was. `Intl` is two of them (ADR-0062): every realm runs `intl_names.js`, only names and shells, and the first use loads `intl.js`. By then the page has run, so `intl.js` may use nothing of the page's realm but what `intl_names.js` has put into `captured`. The bytecode has no source text, so these functions print `[native code]`. `CompiledScript` has no way in or out for bytes on purpose: the engine runs bytecode unchecked.

## Conventions

- **P6 "Absent beats fake":** APIs we do not implement are **not installed**. Feature detection must work. No always-failing stubs, no silent no-ops — deliberate, documented exceptions only.
- **P7 "Conformance is automated":** correctness is measured against WPT, not against recollection of the spec.
- Deps in `[workspace.dependencies]` carry comments explaining every `=x.y.z` pin (the `icu_*` crates go with the release of CLDR in `xtask/src/cldr.rs`, whose tables `crates/intl/data` holds; stylo ↔ selectors/cssparser/html5ever ↔ `stylo_taffy` ↔ taffy move in lockstep, and `stylo_taffy` sets the `rust-version` floor; rquickjs is pinned to `=0.15.0` for the nested-module `meta()` path). Read the comment before bumping.
- Testing has no shared helper crate: tests that need HTTP hand-roll a loopback server on `127.0.0.1:0`. Net tests reach it via `ResourcePolicy::permissive_localhost()`; the default policy blocks private hosts, and **CI never touches the real internet**.
