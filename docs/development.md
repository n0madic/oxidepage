# Development

## Prerequisites

Building the style engine (Servo's `stylo`) requires **`python3`** on `PATH`
— `stylo`'s `build.rs` runs a mako code generator. No other native toolchain
is needed.

## Build & test

```sh
cargo build --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check

# The optional paint decoders are off by default; CI builds and tests them separately.
cargo clippy -p oxidepage-paint --all-targets --features svg,webp -- -D warnings
cargo test -p oxidepage-paint --features svg,webp

# `Intl` and two parts of it are on by default, and always on in a build of the
# workspace, since xtask asks for them. So a build without them has to name its
# packages; CI does it for "" and for "intl" (ADR-0062, D11).
cargo clippy -p oxidepage-intl -p oxidepage-bindings -p oxidepage-page -p oxidepage-engine \
    -p oxidepage-cdp -p oxidepage-cli --all-targets --no-default-features --features "" -- -D warnings
cargo test -p oxidepage-intl -p oxidepage-bindings -p oxidepage-page --no-default-features \
    --features "" --lib --test every_locale --test worker_scope --test page --test intl
```

Single tests (integration binaries are named by file stem):

```sh
cargo test -p oxidepage-layout                                   # one crate
cargo test -p oxidepage-dom --test html5lib                      # one test binary
cargo test -p oxidepage-page --test geometry -- --exact <name>   # one test fn
cargo test --workspace shadow                                    # substring across all binaries
```

`crates/layout/tests/profile_incremental.rs` is `#[ignore]`d (ad-hoc
profiler): run it with `-- --ignored --nocapture`.

Benchmarks (criterion, not run in CI but compiled by `--all-targets`):

```sh
cargo bench -p oxidepage-layout --bench reflow
cargo bench -p oxidepage-page --bench geometry_rmw
```

## Size-optimized binary

```sh
cargo build --profile min-size -p oxidepage-cli   # -> target/min-size/oxidepage
```

29.9 MiB vs. release's 38.2 MiB (macOS/arm64, measured 2026-12-28 — a
snapshot that drifts up with every dependency), for well under 1% wall-clock
cost; build time roughly triples. With `--no-default-features` it is 18.3 MiB,
and has no `Intl`; the README lists what is between the two. The `min-size`
profile keeps `opt-level = 3` and `panic = "unwind"` **on purpose**, and the
reasons are load-bearing — read the comment above the profile in `Cargo.toml`
before touching it. In short: a
whole-binary `opt-level = "s"` measured **2x slower** end-to-end (the engine
is compute-bound in raster/shaping/cascade/JS), and `panic = "abort"` would
defeat *two* `catch_unwind` trust boundaries — `layout::webfont` around a
hostile web font (ADR-0008 D1) and the whole layout pass (ADR-0037) — turning
a hostile font, a hostile grid declaration or a taffy panic into a remote
process kill. Per-crate `opt-level = "s"` entries are
each measured, not guessed.

## Regenerating WebIDL bindings

After editing `crates/idl/webidl/*.webidl`:

```sh
cargo xtask codegen            # --check verifies freshness (runs in CI)
```

`crates/bindings/src/generated.rs` is `@generated` and must never be
hand-edited; see "Adding a DOM interface or method" in the architecture
notes below for the full workflow.

## Regenerating the language data

`crates/intl/data/*.txt` are made of a pinned release of CLDR (ADR-0062):

```sh
cargo xtask intl-data [--from <unpacked release>]   # fetches it without --from
```

That release has to be the one that the data of the `icu_*` crates in `Cargo.lock`
was made of, so the two are bumped together.

## Workspace layout

```
crates/
├── base          # ids, geometry primitives, error types, atom re-exports
├── dom           # arena DOM, TreeSink, events, MutationObserver, serializer,
│                 # selectors integration (querySelector*)
├── js            # JsEngine/JsRealm/JsScope traits + QuickJS-NG backend
├── idl           # WebIDL sources + codegen (weedle2 → bindings glue)
├── intl          # what `Intl` says: ICU4X, tables of CLDR; no JS, no DOM
├── bindings      # wrapper cache & pins, generated + hand-written DOM glue,
│                 # JS event dispatch, observers, console, globals
├── net           # fetch stack: SSRF connector, HTTP(S) client, cookies,
│                 # cache, redirect/referrer pipeline, NetService bridge
├── page          # event loop, timers, lifecycle, navigation, rAF, command
│                 # port, Page API
├── engine        # Browser / BrowserContext / PageHandle: one thread per page,
│                 # Send+Sync handles over command channels, shared net pool
├── cli           # `oxidepage eval | dump | render | serve`
├── style         # stylo integration: stylesheet set, cascade, CSSOM ops
├── layout        # box tree, taffy driver, parley IFCs, geometry, transforms,
│                 # page breaks, image store
├── paint         # box tree → display list (backgrounds, borders, text, images)
├── raster-skia   # display list → tiny-skia CPU raster → RGBA / PNG / JPEG
├── export-pdf    # display list → paginated PDF (pdf-writer)
├── cdp           # CDP endpoint: WebSocket, target registry, command lanes
├── raster-vello, capi                     # stubs for later phases
xtask/            # cargo xtask: vendoring, codegen, WPT / golden / reftest runners
tests/
├── html5lib-tests/   # vendored html5lib tree-construction suite
├── test262/          # vendored tests of ECMA-402 + expectations.tsv
├── wpt/              # vendored WPT subsets + expectations.tsv
├── goldens/          # display-list JSON goldens (cargo xtask golden)
└── reftests/         # Ahem pixel-compare reftests (cargo xtask reftest)
docs/adr/         # architecture decision records
```

`page` is the only crate that sees the whole stack — it is the natural entry
point for embedding one page as a Rust library, and what the CLI drives.
`engine` sits above it for embedders that want several: it owns the page
threads and hands out `Send + Sync` handles, so it depends on `page` and
nothing depends on it (`cli` does **not**). `bindings` deliberately does not
depend on `paint`/`raster-skia`/`page`; the render cache lives on `Page`, not
on `PageState`. `cdp` sits above `engine` and is reached only by
`oxidepage serve`; nothing below it knows the protocol exists. `capi` and
`raster-vello` are documented stubs for later phases.

## Adding a DOM interface or method

`crates/bindings/src/generated.rs` is `@generated` — **never edit it**.
Hand-written implementations live one-module-per-interface in
`crates/bindings/src/imp/`, where function names are snake-cased member names
(`set_*` for setters, `constructor` for IDL constructors). The generated glue
*calls* these, so an IDL change surfaces as a compile error in `imp/` — that
is the drift protection.

1. Add the interface/member to the right `crates/idl/webidl/*.webidl`.
2. For a *new* interface, add it to `NODE_INTERFACES` and/or the
   `this_unwrap` match in `crates/idl/src/lib.rs`. Every registered interface
   needs a `this`-unwrap, even with zero members. An unsupported IDL
   construct is a **build-time error, not a silent gap**.
3. If node-backed, map tag → interface in `html_interface_for`
   (`crates/bindings/src/cx.rs`).
4. `cargo xtask codegen` (CI gates freshness with `--check`).
5. Implement the now-missing `imp::<module>::<fn>`; the compiler dictates the
   exact signature.

JS-side helpers (the `WeakMap` wrapper cache, proxy traps) live in
`crates/bindings/src/bootstrap.js`, `include_str!`d and evaluated at realm
install.

## Conventions

- **Absent beats fake.** APIs we do not implement are **not installed**.
  Feature detection must work. No always-failing stubs, no silent no-ops —
  deliberate, documented exceptions only.
- **Conformance is automated.** Correctness is measured against WPT, not
  against recollection of the spec — see [`testing.md`](testing.md).
- Deps in `[workspace.dependencies]` (root `Cargo.toml`) carry comments
  explaining every pinned version (stylo ↔ selectors/cssparser/html5ever ↔
  `stylo_taffy` ↔ taffy move in lockstep, and `stylo_taffy` sets the
  `rust-version` floor; rquickjs is pinned for the nested-module `meta()`
  path). Read the comment before bumping.
- Testing has no shared helper crate: tests that need HTTP hand-roll a
  loopback server on `127.0.0.1:0`. Net tests reach it via
  `ResourcePolicy::permissive_localhost()`; the default policy blocks
  private hosts, and **CI never touches the real internet**.

## Further reading

- [`rust-engine-design.md`](rust-engine-design.md) — the architecture
  baseline: design principles, pipeline, threading model, security posture,
  phase plan.
- [`adr/`](adr/) — decisions and deviations recorded per phase. **ADRs win
  over the design document where they conflict.**
- [`status.md`](status.md) — what is implemented today, phase by phase.
