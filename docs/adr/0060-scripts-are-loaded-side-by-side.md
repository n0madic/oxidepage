# ADR-0060: Scripts are loaded side by side, and a module with all it imports

- Status: accepted
- Date: 2026-12-26
- Amends: ADR-0004, ADR-0035, ADR-0058

## Context

The scripts that run after the parse, those with `defer` and the modules, were
fetched when the parser was done, one after the other, each with the page standing
still. Five of them that take 300 ms each held up `DOMContentLoaded` for a second
and a half. An `async` script that had arrived long before waited for all of them.

What a module imports was fetched the same way, and by the engine: it asks for the
text of a module while it compiles the one that imports it, and wants it there and
then. So every page built of modules stood still for as many round trips as it has
modules.

## Decision

### D1 — The request leaves when the parser gets to the tag

Whatever the parser goes on past is asked for at once. What is kept for later is
the order: the elements of the scripts that run after the parse, on the `Page` and
on each `Frame`. A script that has come in waits until its element is the next.

All scripts that nobody stands still for take one way, whoever brought them, the
parser of the page, that of a frame, or an insertion. They differ in their `Turn`:

| Turn | Who | When it runs |
|---|---|---|
| `Any` | `async`, inserted ones | as soon as it is there |
| `InOrder` | inserted, `async` set false | after those that were inserted into its document so before it |
| `AfterTheParse` | `defer`, modules in the markup | after the parse, in the order of the document |

A script runs as a task of the event loop, never where its response comes in.
Those of a frame no longer wait for the ones inserted into another document.

A `data:` or `blob:` request has its answer with it. `NetService` gives that answer
as the request is made, by the same events as ever. On the pool several of them
overtook each other, and `async` scripts with such an address ran in any order.

### D2 — A module goes to the engine when all it imports is there

The page finds out what a module imports, asks for that, and so on. A
`<script type=module>` is a `ModuleGraph` until everything has come in, and then
the engine is given one text after the other from memory.

`ModuleMap` has the texts, by the address they were asked for with. It is the half
of HTML's module map that the engine cannot have, those on their way, those that
have come in, and those that failed. The other half is the engine's own list
(ADR-0058 D1). A text leaves the map when the engine has got the module. There is
one per world, like that list.

- Several elements that need one module on its way share the request.
- A module that failed to load is remembered as such, and is not asked for again
  in that window. The embedder hears of it once.
- A graph fails with the first module that does, and does not wait for the rest.
- What the engine does not find in the map it still fetches itself, and the page
  stands still for it: that is left for `import()`, D6.

### D3 — The engine's parser says what a module imports

`oxidepage_js::module_imports` compiles the text in a runtime of its own that has
nothing in it, with a loader that knows every module to be empty, and notes the
names it is asked for. Nothing of the module is run.

A scanner written here would have to know when a `/` begins a regular expression.
A wrong guess would be a request for a module that nobody imports, or a missed one
that brings the standing still back.

It takes as long as compiling the module does: 0.1 ms for 1 KiB, 2 ms for 50 KiB,
60 ms for 1 MiB. So it is done on another thread (`ImportScanner`), started when
there is something to do and gone when there is not. A text that has no `import`
and no `export … from` in it does not go there at all.

It knows no more than the texts. A page that closes leaves it behind. Its limit on
memory is that of the page's realms, and its limit on the stack its own, because an
embedder that allows more means the thread of the page. A module that it cannot make
sense of imports nothing, and what is wrong with it is for the engine to say.

### D4 — What a module's element says holds for all of it

`crossorigin` says for a module whether another origin is sent the cookies, and it
says so for what the module imports as well. `integrity` is about the module that
the element names (ADR-0059 D4).

A module has to have the MIME type of a script, wherever it comes from, as one in a
worker has had to. One without it is not run.

### D5 — The wait for a deferred script is part of the event loop

The page of a document that has been parsed runs on while the next script is on its
way: timers, `async` scripts and frames have their turn. The wait has no budget of
its own. Every request has one, and the number of requests that a page may make
ends a chain of imports without an end.

- While the page is suspended by its driver, no deferred script runs. It waits for
  `resume` like everything else of the page, and what comes in is kept.
- When the page closes, or the document goes, the requests are cancelled and the
  scripts dropped without an event. The document of a frame goes when its `<iframe>`
  is taken out, or that of a frame around it: no script of it runs any more, though
  the event loop has not got to it yet.
- A frame does not wait, it is loaded from the event loop. On each turn it is asked
  whether its next script is there (ADR-0035 D5).

A deferred script sees the style sheets that were added while it was on its way.

### D6 — Left as it was

- `import()` fetches with the page standing still, as does a module that a driver
  evaluates. The engine wants the text before it returns to anyone.
- A classic script without `defer` or `async` is fetched when the parser gets to
  it. To have it sooner takes a look ahead in the markup.
- A module that is on its way for an element, and asked for by an `import()` in the
  meantime, is fetched twice and run once. The second request has the `integrity` of
  the first (ADR-0059), or it would be the way around the check.
- What an inline module imports is asked for when its text has been looked through.
  An element that comes after it may be the first to ask for a module of both.
- An inline module keeps the base URL that it was found with, also for an `import()`
  while it runs. For one that it makes later the engine has the address of the
  document only, and that goes by the `<base>` of then.

## Consequences

- `DOMContentLoaded` comes after the slowest of the scripts, and not after the sum
  of them.
- `Page::load_html` and the CLI refuse a module whose server gives it another type,
  or none, where it ran before.
- An `async` module in the markup runs when it is there, and not with the deferred
  ones.
- `JsRealm` stays as it is. `oxidepage-js` exports one function more. No new
  `unsafe`.
- A page with modules has a thread more for as long as they are looked through.
- `wait_for_work` waits for one channel more, that of the scanner.
