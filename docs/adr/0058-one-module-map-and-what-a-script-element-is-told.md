# ADR-0058: One module map per window, and what a script element is told

- Status: accepted
- Date: 2026-12-26
- Amends: ADR-0004, ADR-0035

## Context

Three things that pages count on did not happen.

- `load` and `error` fired at a `<script src>` that script had inserted, and at
  none that was in the markup.
- A module that two `<script type="module">` elements named, or an element and an
  `import`, ran twice. State that a module keeps for all of its importers was
  there in two copies.
- A `<script type="module">` that script inserted did not run at all, and said
  nothing. Loaders and bundlers insert modules that way.

## Decision

### D1 — The engine's list of modules is the module map

QuickJS keeps, per context, the modules it was given by name, and `import` goes
by that list. The page went around it: it compiled the module of an element
itself, which adds a second one of the same name. Now an element's module is
imported like any other (`JsScope::import_module`), so there is one list, one
evaluation and one outcome, and no second map in `page` to keep in step.

- The page still fetches the module of an element itself, before it enters
  script. Asked for by the engine, the fetch would be on the time limit that
  script has. The text is handed over through the `ModuleSource`, for that one
  import, and `JsRealm::has_module` says when there is no need to fetch. It says
  so of a module that has got all it imports: of two that import each other the
  inner one goes again when the outer one fails.
- An inline module is not in the map, and is compiled for its element each time.
- The map is a window's. A frame has its own, and a navigation starts anew.

### D2 — Known by the URL it was asked for, at home where it was found

The key is the requested URL, as in HTML. What a module imports is relative to
the URL that a redirect led to, and `import.meta.url` answers that one.
`ModuleSource::load` therefore returns a `ModuleText`, the text and its URL, and
the realm keeps the pair of URLs. Imported modules resolved against the requested
URL before, unlike the module of an element.

### D3 — An inserted module waits its turn

- It is fetched without holding up the page. Several elements that name one
  module on its way share the request.
- One that needs no fetching, inline or in the map already, runs as a task and
  not in the statement that inserts it.
- `async = false` puts it in one order with the classic scripts inserted so.
- `load` of its document waits for it.
- It belongs to the document it was inserted into. When that is gone, or the
  element is in another document by the time it could run, it is dropped without
  an event. A document that runs no script (a sandbox without `allow-scripts`,
  one with no window) fetches nothing for it either.

### D4 — An element is a script from the moment it is inserted

Loaders take the element out again in the next statement, and jQuery inserts
every module that way. The page prepares external scripts and modules only when
the task is over, found the element disconnected, and did nothing. A queued
element is now pinned, as an image is (ADR-0028), and prepared wherever it is by
then; and it stays pinned until its event has fired. This holds for classic
scripts too.

An element with neither `src` nor text is not a script yet, and becomes one when
it gets either.

### D5 — `error` is for what could not be loaded

Every external script tells its element, wherever it comes from.

| What happened | The element | The window |
|---|---|---|
| the script ran, whatever it threw | `load` | `error`, if it threw |
| a module does not parse, or an import names nothing | `load` | `error` |
| `src` names nothing, no response, HTTP 400 and up | `error` | nothing |
| the same for a module that it imports | `error` | nothing |

An inline module hears of the last row only, and is never told `load`. The reason
goes to the embedder: a page learns no more than that it failed (ADR-0046).

Whether something could not be loaded is a flag that the module loader sets. The
exception that the engine makes of it looks like any other to the page, and the
page could make one like it.

## Consequences

- `ModuleSource::load` has another return type, and `JsScope` and `JsRealm` a
  method more each. No new `unsafe`.
- `load` handlers in markup that never ran do now.
- The modules that an inserted one imports are fetched by the engine's loader,
  one by one, and that blocks the page, as it does for `import()`.
- A failed fetch is not remembered. The next element or `import` that names the
  module asks for it again, where HTML remembers the failure.
- The engine finds an inline module under its document's base URL. A module that
  imports that very URL gets the inline one.
- The element's attributes, its text and its document are read when the task that
  inserted it is over, and not in the statement that did. One that is moved to
  another document in the same task is that document's. One that was inserted
  empty and taken out again, and gets its `src` or text later in the same task,
  runs, where HTML would have it wait to be inserted again.

Left as it was: the MIME type of a module is not checked; `async` on a module in
the markup has no effect, and it runs with the deferred ones; `crossorigin` on a
module is ignored, as are import attributes; there are no import maps.
