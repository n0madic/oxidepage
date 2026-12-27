# Script loading roadmap: `import()`, import maps, a look ahead

What is left to do before no script holds up a page that a browser would keep
running. Written down on 2026-12-27 and **put off**: nothing here is implemented.

This is a planning document, not a decision record. Each stage names the ADR it
must produce; the ADR is what wins when reality disagrees with this file
(`docs/README.md`). The stages do not depend on one another. The order is that of
what they are worth to a page.

## Where we stand today

| What | Today | Where |
|---|---|---|
| `import()` | the page stands still for every module it needs, one after the other | `ModuleLoader::load` in `crates/page/src/modules.rs` (ADR-0060 D6) |
| `<script src>` without `defer` or `async` | asked for when the parser gets to it, and the page stands still | `Page::run_classic_script` |
| the same in an `<iframe>` | as above, and it is the whole page that stands still | `Page::execute_frame_script` |
| import maps | none: a bare `import "react"` is a `TypeError` (ADR-0058 D6) | `resolve_module` in `crates/page/src/lib.rs` |

Five classic scripts that take 300 ms each hold up `DOMContentLoaded` for 1520 ms.
With `defer` it is 307 ms, and that is what stage 3 should come to.

## Stage 1: `import()` lets the page run

*Produces an ADR that amends ADR-0058 and ADR-0060.*

**The engine can do it.** QuickJS-NG has a hook for an asynchronous `import()`:
`JS_SetDynamicImportFunc` sets it, it is given a token, and
`JS_FinishDynamicImport` settles the promise. rquickjs 0.15.0 binds the functions in
`qjs` and has no safe wrapper for them. A prototype outside the repository showed
that:

- a call can wait for as long as it takes, and the page runs on;
- a call can be finished inside the hook. The promise then settles after 5
  microtasks instead of 4;
- one hook gets the calls of every context of the runtime (the engine hands it the
  context of the call, by its source; the prototype did not check which one it was);
- calls that failed, and one that was dropped unfinished, left no object behind.

**New `unsafe` in `crates/js`, which has to be approved first**, four places:

1. setting the hook (`JS_SetDynamicImportFunc`);
2. the hook, an `extern "C"` function: `Ctx::from_raw`, `Value::from_raw` for the
   token, which it owns, and `CStr::from_ptr` for the two names;
3. finishing (`JS_FinishDynamicImport`), which takes over all three values;
4. an `unsafe impl JsLifetime` for the reference to the `Heap`, kept as the
   runtime's userdata. A raw pointer as the hook's `opaque` could outlive the heap.

**How it goes.**

- The hook resolves the specifier: which script is running, and what `<base>` says,
  is of that moment.
- It finishes there and then if the specifier names nothing, or if
  `JsRealm::has_module` says that there is nothing to load. WPT's
  `dynamic-import/microtasks/basic.any.js` needs both answers within the same drain
  of the job queue, and they pass today.
- Otherwise it takes a note, the URL and the token. The event loop makes a
  `ModuleGraph` of it, which so far belongs to a `<script>` and has to be able to
  belong to a call, in any world and not only the default one of its frame. When all
  is there, `import_module` and the finish run in that world.
- A module that is on its way for an element is waited for, and not asked for twice.
- A graph that failed never gets to the engine: that would ask for what is still on
  its way, and stand still for it. The call is rejected with the `TypeError` of
  `unloaded_module`, and the reason goes to the embedder.

**What is easy to get wrong.**

- A panic must not leave an `extern "C"` function, or the process ends. The body goes
  into a `catch_unwind`. `Module::import` resumes a panic of a host function that
  the module has called, so this one is real. rquickjs's own way to store the
  payload is private: keep it in the `Heap` and resume it when the jobs are done.
- A token is a value, and holds its runtime (ADR-0053 D4). The notes and the graphs
  let go of theirs before the realm goes, on every way a window ends: a navigation,
  `document.open()`, a removed frame, `Drop for Page`. The promise of a window that
  is gone is dropped and not settled. `live_runtimes()` shows what is left.
- A call that waits counts for `is_idle` and `note_quiet_network`, and not for
  `in_flight`, which holds up `load`. `start_script_request` and `start_module` both
  count in `in_flight` today.
- The hook is there for every runtime that has a `ModuleSource`. A worker drains no
  notes, so there the source answers that the module is to be loaded at once, as
  now: only the worker's thread waits.

## Stage 2: import maps

*Produces an ADR of its own.*

In: `imports`, `scopes` and `integrity`, several maps in one document, merged as HTML
says, `HTMLScriptElement.supports()` and `import.meta.resolve()`. Out: a map with
`src`, which is an `error` event by the standard, and maps in workers, which have
none.

- **State.** The map, and the set of specifiers that have been resolved already,
  belong to the window's `ModuleMap`. A map that comes later changes nothing in what
  that set has. HTML needs the set for this, and we need it twice over: a specifier
  is resolved by the page when a module has been looked through
  (`module_was_scanned`), and again by the engine (`SourceResolver`). If the two
  disagree, the engine asks for a module that nobody has loaded, and the page stands
  still.
- **An address is no specifier.** `import_module(url)` goes through the resolver as
  well, and a map may have a rule for a URL. The realm has to say that this one is
  final, or it is mapped twice.
- **Preparation.** `ScriptKind` gets a third kind. A map is registered where an
  inline classic script would run: in the parser at the end tag, or in the statement
  that inserts it.
- **JSON.** A helper in `bootstrap.js`, with the `JSON.parse` of before the page's
  scripts, so that the page cannot replace it. `serde_json` stays with `crates/cdp`.
  What is wrong with a map goes to the window's `error` event through
  `bindings::errors` (ADR-0057).
- **`supports()`** is a static member, which the code generator does not know. It is
  defined in `bootstrap.js`, like `AbortSignal.abort`.

## Stage 3: a look ahead, and a parser that waits without holding the page

*Produces an ADR that amends ADR-0035 and ADR-0060.*

**The look ahead.** When the parser first has to wait for a script, the rest of the
markup is gone through once, with html5ever's tokenizer and a sink that knows only
which elements have raw text. `BufferQueue` is `Clone`, so the parser's own input is
not touched. What it finds is asked for at once: external scripts and style sheets.
It takes 11 ms for 1 MiB of dense markup, 4.5 ms for 1 MiB of inline scripts.

- Not looked at: `<template>`, `nomodule`, data blocks, the document of a sandbox
  without `allow-scripts`, images, and what `document.write` writes. After an import
  map no module is asked for ahead: the map may have an `integrity` for it.
- `<base>` counts from where it stands in the markup.
- **An element takes a request over only if it would have made the very same one**:
  address, mode, credentials, `integrity`, initiator and frame. Then the look ahead
  cannot be a way around any check. Until then the events of the request are kept,
  and handed to whoever takes it over.
- What nobody has taken over by the end of the parse is cancelled, and closed with
  the network service like any other request.

**The wait.** The top-level parser waits as it does for deferred scripts, in the
event loop (`await_deferred_script`), and not in `fetch_blocking`. It never goes on
without its script: while the page is suspended it stands, and when the page closes
the parse ends.

**Frames.** A frame is loaded from the event loop and cannot wait there (ADR-0035
D5), and a loop within the loop would have one frame wait for another. So the parser
of a frame is put away in its `Frame`, with the scripts deferred so far, and taken up
again when the script and the style sheets before it are there. That ends a limit of
today, too: a script of a frame does not wait for style sheets. The parser goes with
its document. `load` of the embedder has to wait for it (`has_loading_child`), and
`Navigated` is announced before the scripts have run.

**What pages and drivers will notice.** Timers and `async` scripts can run between
two classic ones, as in a browser. Requests go out earlier, and some for nothing;
those count against the limits of the page.

## Failures

| What | Then |
|---|---|
| a module does not load | `import()` is rejected with a `TypeError`; the reason goes to the embedder only |
| the window ends first | the request is cancelled, the promise never settles |
| the server does not answer | the time limit of the request (30 s), then `error`, and the parser goes on |
| the page is suspended or closes | the parser does not go on without its script |
| an import map is wrong | the window's `error` event; the other maps count |

## How to tell that it works

- Tests for every row above, and for a window that ends with an `import()` on its way.
- The five scripts of 300 ms, and a page without any, which must not get slower.
- WPT `import-maps`, 93 files at the pinned revision, is not in the repository yet.
  `html/syntax/speculative-parsing` is of no use: it asks a Python handler what was
  requested, and our server has none. The look ahead needs tests of our own.

## Not in this plan

- The document of an `<iframe>` is fetched with the page standing still.
- An `import()` that an inline module makes after it has run goes by the `<base>` of
  then (ADR-0060 D6).
- `import()` does not take on the credentials mode of the script that calls it.
- `modulepreload`, `<link rel=preload>`, and modules of JSON and CSS.
- `import()` in a worker holds up that worker.
