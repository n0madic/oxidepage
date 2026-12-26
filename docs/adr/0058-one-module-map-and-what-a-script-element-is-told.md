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
  script has. The text is handed over through the `ModuleSource`
  (**amended by ADR-0060:** and so are those of all that it imports), and `JsRealm::has_module` says when there is no need to fetch. It says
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

### D4 — A script is prepared once, in one place

`bindings::prepare_script` is HTML's "prepare the script element", for the parser
of the page, that of a frame and an insertion alike. There were four copies of
parts of it, and they disagreed.

It answers with a `PreparedScript`: what kind it is, its text or address, the
document it is for, and what its attributes said. That is all that anyone goes by
afterwards. The element may be changed, moved or taken out in the next statement,
as loaders do and jQuery with every module, and it makes no difference, except
that a script whose element is in another document when its turn comes is dropped.
The element is pinned until its event has fired, as an image is (ADR-0028).

An insertion prepares the element in the statement that makes it. Of several that
are inserted together each is prepared when the one before it has run, so one that
an earlier one takes out is no script. An inline classic one runs there and then;
the others wait in a queue of the page (`PageGlobal`), whichever world or window
inserted them.

- An element without `src` and text, or of a type that does not run, is not used
  up. It can still become a script, by being inserted anew or by getting a `src`
  or text, and that holds for one of the markup too. Another attribute has no such
  effect, and nor has taking `src` away.
- A copy of a script that has run does not run. Neither `cloneNode` nor
  `importNode` makes a new one of it. A script in a `<template>` has not run, and
  so every copy of it does.
- The type is that of the `type` attribute, without the spaces around it, or of
  `language` if there is no `type`. With `for` and `event` it has to be `window`
  and `onload`. Parameters make it a data block: `text/javascript; charset=utf-8`
  is no script in any browser.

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

### D6 — A bare name is not an address

`import "react"` names nothing without an import map, and is a `TypeError` as in a
browser. It was taken for a relative URL and asked for. Relative ones begin with
`/`, `./` or `../`. The same goes for workers.

### D7 — What is wrong with a module is remembered

A module that does not parse, or names an import that names nothing, never will
work. The realm keeps the exception by the module's URL and throws the same one at
every import of it, without asking for the text again.

One that imports such a module has nothing wrong with itself. Its text is kept
instead, and it is declared anew each time, because the error to be reported is the
first that is met on the way from the module that is asked for. Two that import
each other have a different one each.

### D8 — `import()` in a string is relative to the script that has made it

The engine names code from `eval` and `new Function` `<input>`, whoever compiled
it. `import()` in it now goes by the base URL of the script that is running as a
whole, with its microtasks (`PageGlobal::enter_script`), and by that of the
document when none is. Code given to a timer runs under the name of the script that
set the timer, which the engine can tell at that moment. Code of an event handler
attribute goes by the document, as HTML has it.

The engine has a hook that would tell the exact script, called for every promise
that is made. It costs a sixth of the time a promise takes, on every page, and
fires for `async` functions that a string has defined as well. It is not used.

## Consequences

- `ModuleSource::load` has another return type, `JsScope` two methods more and
  `JsRealm` one. `bindings` exports `prepare_script` and `is_javascript_mime_type`
  in place of `is_classic_script_type`. No new `unsafe`.
- `load` handlers in markup that never ran do now.
- The modules that an inserted one imports are fetched by the engine's loader,
  one by one, and that blocks the page, as it does for `import()`.
  (**Amended by ADR-0060:** only `import()` does.)
- A failed fetch is not remembered. The next element or `import` that names the
  module asks for it again, where HTML remembers the failure.
  (**Amended by ADR-0060:** it is.)
- The engine finds an inline module under its document's base URL. A module that
  imports that very URL gets the inline one.
- An error in code that was given to a timer names the script that set the timer,
  and no longer `oxidepage:timer`.
- `eval` in a callback, when no script is running as a whole, has its `import()`
  relative to the document.
- An inline script that is inserted through a method of another window than that of
  its document runs when the task is over.

Left as it was: import attributes are ignored, and there are no import maps. The MIME
type of a module, and `async` and `crossorigin` on one, came with ADR-0060.
