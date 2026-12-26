# ADR-0049: One structured clone, and dedicated workers

- Status: accepted
- Date: 2026-12-25

## Context

The baseline left workers out of v1 (`docs/rust-engine-design.md` §1.2, §12).
Pages have moved: a script that hashes, parses or decodes off the main thread
no longer carries a fallback for a browser without `Worker`, so on such a page
the absence is a hard failure rather than a slower path.

A worker needs a structured clone that leaves its realm, and the engine had two
that did not add up to one. `structuredClone` handled every type but never left
the realm. `postMessage` and `history.state` left it as JSON, so a `Map` sent to
an `<iframe>` was refused (ADR-0035) and a `Date` in the history came back as a
string.

## Decision

### D1 — One walk, two carriers

`crates/bindings/src/clone.js` turns a value into a tree in which plain objects
and arrays stand for themselves and everything else is a node `{$: [tag, …]}`;
the same file turns the tree back, in place. A tree without nodes *is* the
clone, so `structuredClone` of ordinary data is a single walk.

- Between realms the tree travels as JSON text. Bytes and platform objects
  travel beside it, by index. The result is `SerializedValue`: no `JsValue` in
  it, `Send`, shared behind an `Arc` by the queue, the history entry and every
  world that reads it.
- It carries cycles and shared references, `undefined`, `NaN`, `-0`, `BigInt`,
  `Map`, `Set`, `Date`, `RegExp`, boxed primitives, errors with their `cause`,
  `DOMException`, `ArrayBuffer` (resizable ones too) and every view of one,
  `Blob`, `File` and `FileList`.
- `ArrayBuffer` is the one transferable object. Buffers are detached once the
  whole value has been serialized, every buffer on the list is known to be able
  to go, and the message has been accepted. Until then nothing is: a value that
  cannot be cloned and a message that is refused (D8) cost the sender nothing.
- An error keeps its `stack`, so a log on the receiving side names the place
  that failed.
- Neither walk recurses, or a linked list of a few hundred items would be too
  much for the stack. `structuredClone` has no limit of its own; between realms
  the engine's JSON gives up at about 2 500 levels.
- What an object *is* comes from the engine's class number
  (`JsScope::class_id`), not from `instanceof`: `Object.create(Date.prototype)`
  is an ordinary object, and a `Map` with a foreign prototype is still a `Map`.
- `clone.js` is loaded the first time a realm clones something. `bootstrap.js`
  is loaded for every realm, and an `<iframe>` that never clones should not pay.
  (Since ADR-0051 a realm loads bytecode and no longer parses either.)

`structuredClone`, `postMessage`, `history.state` and the user timing `detail`
all use it. Bytes are read by `JsScope::buffer_bytes`, which copies them out of
the engine in one step; the route it replaces went through a string.

### D2 — An event keeps the value it was given

`new MessageEvent(type, { data })`, `initMessageEvent` and `new PopStateEvent`
no longer clone. HTML does not, and a constructor that threw `DataCloneError`
for a function in `data` would be inventing an error. The value is live in the
world that made the event and is serialized only when a listener in another
world is about to see it; if it cannot be cloned, that world reads `null`.

A delivered message gets its own object, and `event.data === event.data`. The
cache used to be keyed by the text, so two messages with equal contents handed
out one object.

### D3 — A worker is a thread with a realm of its own

A worker's script runs on its own OS thread, in its own `Runtime`. On the page
thread a long computation would stall the page, which is what the worker is
there to avoid, and `terminate()` would wait behind the script it is meant to
stop. Only `Send` data crosses, so the rule of ADR-0033 holds: no `JsValue`
leaves its runtime.

`WorldState` is built over a DOM, a style engine and a layout engine, and
hundreds of places reach for them. A worker gets empty ones. None of their
interfaces is installed, so its script cannot tell. The cost is about 5 ms and
1.8 MB per worker, on the worker's own thread.

### D4 — The page makes the worker's requests

A worker has no `NetService`. Its thread sends each `NetRequest` to the page,
which starts it and sends the `NetEvent`s back. Request interception, the SSRF
filter, the per-page request and byte budgets, cookies, the cache and the
`blob:` store then apply without a second copy of any of them. A `NetService`
per worker would have been a way around the first three.

- The page stamps the owning frame on the request. It does not trust the
  worker's word for it.
- The worker numbers its requests; the page keeps the mapping to its own ids.
- `importScripts` and module imports block the worker's thread and no other.
- A worker's requests are in its own performance timeline and not in the
  document's; the request for its script is in the document's.
- A `blob:` URL a worker creates goes into the page's store, stamped with the
  owning frame, and is revoked when the worker ends.
- The price: while the page runs a long script, a worker's requests wait.
- A `blob:` URL is looked up when the request starts, not when script asks for
  it, so revoking one right after `fetch(url)` can lose the race. The page has
  the same gap (ADR-0042); a worker's request has further to go and loses more
  often.

### D5 — WebIDL says what a worker can see

`[Exposed=(Window,Worker)]` is understood on interfaces and members; without it
a construct belongs to `Window` alone. `register_interfaces` takes the kind of
global it is installing into. Globals that `bootstrap.js` adds by hand get the
same kind, and a test compares a worker's global names with an explicit list.
The members of `DedicatedWorkerGlobalScope` sit on the global object itself, as
`[Global]` has it, and `name` can be replaced: a worker's script is free to
declare a variable of that name.

### D6 — Life and death

- `new Worker(url)` parses the URL and reads a `blob:` **at once**, so revoking
  it on the next line does no harm. An `http(s)` script is fetched same-origin,
  redirects included, and the worker's address is the one it ended at. A `data:`
  script always loads, in an opaque origin. Any other scheme is refused, `file:`
  among them: such a document's origin is opaque and equals nothing.
- The static imports of a module worker are asked for with the origin of the
  document that starts it, a dynamic `import()` with the worker's own. The two
  differ for a `data:` script. The `credentials` option is for modules; a classic
  worker takes no notice of it.
- `importScripts` and every import insist on a JavaScript MIME type wherever the
  script comes from. The script a classic worker starts with is checked over HTTP
  only.
- `importScripts` asks other origins without CORS, so script learns only that a
  script could not be loaded. The status, the type or the network's reason goes to
  the embedder as a resource error.
- The thread starts at a task boundary, once the script is there. A worker
  terminated in the task that created it never gets one.
- Messages posted before that are queued and arrive in order.
- A script that is missing, of the wrong type, or does not parse never ran, and
  is a plain `error` event. One that threw is an `ErrorEvent` in the worker, then
  on the `Worker`, then at the window; what nobody handled is one of the page's
  script errors. *(Amended by ADR-0057 D3: what an imported script fails with that
  the worker may not read is told to neither of them.)*
- A worker belongs to the world that started it. Its messages and errors are
  events in that world and no other, at the window as well as at the `Worker`:
  what a driver's utility world hears from its worker is not the page's to read.
- A worker ends by `terminate()`, `close()`, or with the document that owns it.
  Nothing it sent is delivered after `terminate()`.
- A stopped worker's script does not return from the call into the engine it is
  in. The interpreter looks at the flag only every ten thousand steps, and a
  `postMessage` of a large buffer in a loop would copy it many times over by
  then. A loop that copies without such a call, as `slice` does, still runs until
  the interpreter looks.
- `document.open()` ends the document's workers, where HTML would keep them. It
  drops the page's timers and listeners already, and a worker nobody can hear is
  not worth its thread.
- Before its `Runtime` is freed, the thread releases every value it holds —
  timer callbacks, the promises of unfinished requests, handlers — on every way
  out, a panic included. QuickJS aborts the process over a value that outlives
  its runtime.

### D7 — The page's loop

Worker events are a task source right after `postMessage` delivery, taking no
more per turn than was queued when the turn began. That includes the workers
that failed: a handler may answer a failure with another worker that fails. The
loop takes a driver's commands every turn and not only when it waits, because
workers can see to it that it never does. Like a frame's messages, the events
wait while the owning document is parsing. The page still has one blocking wait:
the workers' channel joins the `Select` in `Page::wait_for_work`. A suspended
page goes on reading it, into a queue it takes nothing from until it resumes: an
unread channel is a ready one, and the wait would become a spin.

Before it sleeps, a worker reports how many messages it has handled. The page
calls it idle when that equals the number it sent. The channel keeps order, so
whatever the worker posted arrives before the report. `settle` waits for busy
workers within its budget; `load` does not wait for them. The page never blocks
on a worker except for a bounded join when it closes.

### D8 — Limits

| What | Limit | Beyond it |
|---|---|---|
| Live workers per page | 32 | `error` event and a console warning |
| Worker threads per page | 32, stopped ones that have not finished included | the next one waits to start |
| Worker heap | `RealmOptions::memory_limit`, else 256 MiB | the task ends with an error no `catch` sees |
| Bytes in flight to the page | 64 MiB per page | the posting worker waits |
| Bytes in flight to workers | 256 MiB per page | `DataCloneError`: a page cannot wait |
| Join when the page closes | 1 s | the thread is left to finish alone |

What a worker sends is charged for everything whose length its script chooses:
a request's headers as well as its body, the names and addresses in a stack, and
the whole buffer behind every blob, since the queue may be all that keeps it.

Two things on their way *to* a worker are not charged:

- **The bytes behind a blob.** They are shared with the page's own `Blob`. The
  page can keep any number of those without a worker, so refusing would limit
  nothing, and handing a few large files to a worker is what workers are for.
- **The responses to its requests.** They pile up while its script computes, as
  a page's own do while the page's script does.

## Consequences

- Three things the page does as well were wrong and are not any more. `fetch()`
  rejects for bad arguments where it threw, a module that cannot be resolved or
  loaded is a `TypeError`, and an object assigned to an event handler attribute
  reads back even when it cannot be called.
- A `Map`, a cycle or an `ArrayBuffer` now crosses between frames, and comes
  back out of `history.state`, as what it was. ADR-0035's JSON limit is gone.
- Two behaviours changed towards the standard. An object with a `null` prototype
  clones to an ordinary object, and an instance of the page's own class clones
  to its own properties instead of throwing.
- `structuredClone` of 20 000 small objects takes about 30% less time.
  `postMessage` of the same value takes about 40% more (33 ms against 23 ms):
  keeping identity and types costs a tree that plain JSON did not need. Making a
  `Blob` from a buffer went from 8 ms per megabyte to well under 0.1 ms.
- **Not cloned, though HTML or a neighbouring standard says it could be:**
  `DOMRect` and its relatives. A `Proxy` around a plain object or an array is
  cloned through its traps where a browser refuses it: telling them apart would
  cost a call into the engine for every object.
- **Absent, not faked (P6):** `MessageChannel` and `MessagePort`,
  `SharedWorker`, service workers, workers inside workers, `requestAnimationFrame`
  and `OffscreenCanvas` in a worker, and memory shared between threads.
  `Atomics.wait` throws, as it does on a page. Drivers see a worker's console
  lines, errors and requests through the page; it is not a target of its own.
- **Residual risk.** A worker has no CPU limit: a loop ends with `terminate()`,
  a navigation or the page. A hostile page can keep up to 32 threads busy for as
  long as it is open, and hold up to 32 × 256 MiB of heap with the default
  limits. Memory outside a heap has no limit, in a worker or on a page: the bytes
  behind `Blob` objects, responses nobody has read yet, and serialized values
  that wait in a frame's message queue or in `history.state`. No
  `RealmOptions::memory_limit` sees any of it.
