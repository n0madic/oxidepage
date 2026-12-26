# ADR-0054: Windows of one origin share a runtime

- Status: accepted
- Date: 2026-12-25
- Amends: ADR-0033 D1, D2, D4, D6, D7; ADR-0035 D3, D4, D8; ADR-0050 D1

## Context

Every window had a JavaScript runtime of its own, and no value can pass from one
runtime to another. So `iframe.contentWindow` was an object with a dozen members
instead of the window: `contentWindow.eval`, `.Object`, `.getComputedStyle` and
every global that the frame's script had made were missing.

Pages count on them. A widely used idiom makes an empty `<iframe>` and takes the
built-ins from it, because the page's own may have been replaced; frameworks
render into a frame from outside; the suites this engine is measured with ask a
frame's window for its `DOMException`.

ADR-0035 D4 weighed proxies between runtimes and refused them: a callback cannot
cross back, and a cycle that runs through two collectors is never freed. What it
left open is the way browsers do it, with one heap for the windows that may reach
each other.

## Decision

### D1 — Who shares

The window of a frame is made in the runtime of a live window of the page that
is of the same origin, or in a runtime of its own when there is none. "Of the
same origin" is `DocumentOrigin` equality (ADR-0047), so two `data:` documents
never share, and a sandboxed one without `allow-same-origin` never does.

It is asked again for every document, as every document has a window of its own
(ADR-0053). An origin does not change while the document lives, so windows that
share a runtime never come to be of two origins.

A driver's isolated worlds and workers have a runtime each, as before.

### D2 — What is shared, and what is the window's own

What is keyed by an object, or told of its end by the one collector, exists once
per runtime (`RealmGroup`): the node wrappers, the slab of host objects with its
finalization queue, the `[SameObject]` cache, the registry of listeners and event
handlers, the "mutation observer microtask queued" flag, the marks that tell a
`DOMException` and a scripted interface. The job queue, the stack budget and the
memory limit are the runtime's too.

Everything else is the window's: observers, timers, requests, the hold on
wrappers with expandos, adopted sheets, remote handles, and the registry of custom
elements, whose names now count per document.

A style sheet belongs to a document, not to the window whose script holds it. That
of a `<style>` is found, and told of changes, in the frame the element is in. One
made by `new CSSStyleSheet()` is for the document of the window whose constructor
that was, and no other document adopts it (`NotAllowedError`, as in CSSOM).

**Listeners and handlers.** Each window had a registry of its own at first, and an
element that went from the document of one window to that of another left its
`onclick` behind: it read as `null`, could not be taken away, and ran beside the
new one. So there is one registry, and one handler of a type at a target. Every
entry names the window whose script added it, or whose document an `onclick="…"`
was in when it was compiled. It is called in that window, so `this` is what the
window's own script would call the target. Listeners run in the order they were
added, whoever added them.

An entry goes with the first of these to go:

- the window that added it;
- its target. A window is one: its `FrameId` stays, and the frame's next document
  may be another site's. A node is gone when script has no way to it any more; for
  those of a document that has lost its window, D10 says how that is found out.

### D3 — A node has one wrapper, made by the window of its document

So `contentDocument === contentWindow.document`, and `contentDocument.body` is an
instance of the *frame's* `HTMLElement` and not of the page's, as in a browser. A
document without a window is wrapped by whoever asks first.

Every node of a page lives in one arena, whatever its frame. `node_to_js`
therefore refuses to wrap a node of a document that another origin's window
shows, whichever member came up with it.

### D4 — `contentWindow` stays a `Proxy`, and forwards to the window

`contentWindow` must outlive the window: the frame navigates and the object is
the same, with another window behind it. On each access the proxy asks for the
window the frame has *now*, and gets it if the reader is of its origin and shares
its runtime. Then every operation is that window's. If not, what ADR-0050 D1 says
holds: the few members any origin sees, `SecurityError` for the others.

Because the check is made on each access, a reference that was kept while the
frame was of our origin opens nothing once it is not. The same goes for
`Location`, which names the frame, and asks for the origin each time.

A window is its global object to its own script and a proxy to everybody else's.
Members that answer with a window (`parent`, `defaultView`, `event.source`,
`event.view`) ask which window's script is calling. So do those for which HTML
says "the incumbent": who is the source of a message, whose address resolves a
relative URL given to another window's `location`. As `this`, a window is
accepted in both forms.

A frame of another origin is found by name (`frames["name"]`) only if its
`<iframe name>` says so. It can rename itself, and would otherwise choose what
its embedder's script finds under a name. HTML hides every such frame; browsers
do not, and pages count on `frames["name"].postMessage(…)`.

### D5 — A window that is gone

A window goes when its frame is removed or moves to another document. Script may
go on holding what it got from it. For script it goes with the `<iframe>`, though
the page takes the window apart a turn later (ADR-0050 D2). Then:

- Ordinary JavaScript of that window works: functions, classes, intrinsics.
- The engine's own functions run for the window that calls them, for making and
  reading things. They start nothing and change no window: no timer, frame
  callback, request, worker, message, dialog or navigation comes of them. Where
  the standard has an error for a document that is not active they throw it, and
  otherwise answer as for a window with nothing in it.
- The proxy says `closed`, and still leads to the last window for the rest.

### D6 — A context is freed only when no job can name it

QuickJS puts jobs in a queue with a pointer to their context, and does not count
it. A `FinalizationRegistry` does the same. While each window had a runtime that
could not matter; with a shared one, script that removes a frame with a promise
job outstanding would make the engine read freed memory.

So a context whose window is gone is held (`Gone` in `crates/js`), and let go only
in a collection made while no job is queued and no scope is open. The function
that a `FinalizationRegistry` is given is always wrapped by one of its own realm,
which holds the context for it. The page makes such a collection when sixteen
windows are waiting, or when it has nothing else to do.

### D7 — Entering a window that is on the stack

Within a runtime a scope may be opened inside another, of whichever window: the
engine is entered once, and its lock is not taken again. Between runtimes the rule
of ADR-0033 D4 stays: a world that is on the stack is refused. The depth limit
counts changes of runtime.

A microtask checkpoint runs only when no script of the runtime is on the stack.
This is what the standard says, and it was wrong before within one window too:
`el.click()` ran the page's promise reactions before it returned.

### D8 — `unsafe`

Three operations in `crates/js/src/quickjs.rs`, none elsewhere:

- making a context in a runtime that is running (`new_sibling`);
- using the lock that the outer scope holds (`enter_nested`), asserted in release
  builds as well;
- copying a reference to a value from one context to another of the same runtime
  (`rehome`).

An embedder's handle to a value (`JsObject`) holds its runtime, so one that is
forgotten costs memory and not the process.

### D9 — What script a failing call may run

`Error.prepareStackTrace` is the page's, and the engine calls it whenever an error
object is made. A member that fails has often the DOM borrowed at that moment, and
the hook may use the DOM: the page's thread panicked. So a member that throws a
`DOMException` returns only its name and message (`JsThrow::Host` in `crates/js`),
and the object is made when the member has returned and holds nothing. Who hands
such an exception on as a value, a promise's rejection for example, asks for it
with `JsThrow::made` first.

The engine's setter of `Error.stackTraceLimit` does not free the value it
replaces. An object lost that way is still there when the runtime is freed, and
the engine ends the process over it. Before windows shared a runtime it took the
end of the page, now a navigation is enough. Every realm therefore starts by
putting an accessor in front of the engine's, which passes on numbers only.

### D10 — What listens in a document without a window

A page may keep a node of a frame that it has removed, or that has gone on to
another document. What the page listens for in that old document goes on, as in a
browser, wherever in it the node is.

Rust holds the function of a listener in a way that the engine's collector does
not see. A function that refers to its own node, which most do, is then never
freed before the page moves on. For a node of the page that is little. Here it is
the document and the window that it had: sixty removed frames with one such
listener each kept sixty windows, 725 KiB apiece. So those listeners used to end
with the frame, and one that was added later leaked.

The functions that listen at the nodes of such a document are therefore in one
JavaScript object, the *bag*, and the wrapper of each of its nodes holds the bag,
in a private field. Rust has a weak reference to it. When the last wrapper goes, so
does the bag with everything in it, cycles included. One bag serves the document,
because any of its nodes leads to all others. The registry keeps the rest of an
entry: the order, the type, the owner (`crates/bindings/src/windowless.rs`).

- The functions go into the bag when the window ends, before anything of it is
  freed, and in every runtime that listens there, a driver's world included. One
  that is added later goes there at once.
- A node that leaves the document takes its functions back to the registry, and its
  wrapper lets go of the bag. One that comes in puts its own there. The DOM reports
  such nodes while there is a document of the kind (`DomTree::watch_adoptions_of`).
- What the ending window had in the bag of another document is taken out, or it
  would keep that window.
- An `onclick="…"` in the markup of such a document is not compiled, as HTML has it:
  there is no window to run it in. It ran in the page's before, also for a document
  that `DOMParser` made.
- A frozen wrapper takes no field. Rust then holds the bag itself: everything is
  heard, and a cycle lasts until the page moves on.

The private field needs no `unsafe`. Tracing from the host object would, with a new
argument for the lifetime of what it holds.

## Costs

Release builds on one machine, against the commit before (`26c5cca`):

| | before | now |
|---|---|---|
| a page's call of the engine (`getAttribute`) | 290 ns | 270 ns |
| the same with eight frames in the page | 770 ns | 270 ns |
| reading a member of `contentWindow` | — | 440 ns |
| making an `<iframe>` and reaching its window | 2.0 ms | 2.0 ms |
| memory of an empty frame | 960 KiB | 830 KiB |

Calls became faster because the frames of a window are looked over only when one
has changed; it used to be done after each call.

## Consequences

- `contentWindow` and `window.parent` give what they give in a browser.
- An endless loop, or a heap that is full, in one window of an origin is one for
  all of them. That is so in a browser.
- What keeps windows of different origins apart is what it was: a runtime each.

## Deliberate limits

- `contentWindow.eval("window") === contentWindow` is `false`. The left side is
  the global object itself, which stays with the old document when the frame
  moves on. The two are the same to every built-in that takes a window.
- `Object.defineProperty(contentWindow, name, { configurable: false, … })` is
  refused, with a `TypeError`, and defines nothing. A proxy may not say that it
  made a property that cannot be removed when its target has none, and the target
  cannot have it, because the window behind it changes. Without `configurable` the
  window gets a fixed property, as it should, and only the descriptor read through
  the proxy says that it is configurable.
- `this` in a sloppy function called as `contentWindow.f()` is the proxy, where a
  browser has it and the global object as one.
- What a page listens for at the window of a frame ends with that window, also when
  the page keeps `contentWindow`. In a browser it goes on.
- Of a document without a window, a node that only an event still names
  (`relatedTarget`, `submitter`) has no wrapper to hold the bag. If the page keeps
  no other node of it, what it listened for there is lost.
- Each runtime goes by the nodes that it has itself. What a driver's world listens
  for in such a document ends when that world has no node of it, though the page
  may have one. To know better, one collector would have to see into the other.
- The field that holds the bag can only be emptied by the window that made it. If
  that one has gone, a node that leaves the document keeps the bag, and with it the
  document, for as long as its own wrapper lives.
- An upgraded custom element is held until the page moves on (ADR-0018). One that is
  put into such a document keeps it, and what listens there, as long.
- `contentWindow.document.open()` and `write()` take effect as a task, as for the
  page itself, and not at once.
- An object with work under way (`XMLHttpRequest`, `Worker`, an observer) stops
  working with its window. `navigator` of a window that is gone is the caller's.
- An isolated world cannot listen at the window of another frame. A driver has a
  world in that frame for it.
- `Reflect.apply` and `f.call` of another window hide who is calling. Script gains
  nothing by it, as the two windows are of one origin. A listener that is added so
  goes with that other window.
- A context that is gone is freed after the task, not in it. A loop that makes and
  removes frames without returning meets the limit of 64 frames for a page
  first (ADR-0035 D3), which counts those not taken apart yet.
