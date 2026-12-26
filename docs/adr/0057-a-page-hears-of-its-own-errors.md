# ADR-0057: A page hears of its own errors

- Status: accepted
- Date: 2026-12-26
- Amends: ADR-0005 decision 1, ADR-0025, ADR-0049

## Context

An exception that nothing caught went to the embedder and to nobody else. The
page had an `onerror` that could be set and was never called, and there was no
`unhandledrejection` at all. Pages use both: to report what broke, to show
something in its place, and, by returning `true`, to say that it was expected.

A worker did have its `error` event (ADR-0049), and it told too much. A worker
may import a script from another origin that it may not read. If a function of
that script threw later, the worker's `onerror` and the page's got the message,
which can quote what the script holds.

## Decision

### D1 — One way for every error

`bindings::errors` is HTML's "report an exception", for the page, a frame and a
worker. It dispatches a cancelable `ErrorEvent` at the global object, and only
what comes back unhandled goes on to the embedder. For a worker that is the page,
where the event is fired at the `Worker` and then at the window.

- It happens where the exception does. A listener that throws is reported before
  `click()` returns.
- An exception while one is being reported skips the event. A handler that throws
  would otherwise report itself without end.
- Nobody but the embedder is told in a driver's isolated world, for a window that
  is gone, and of a script that ran out of its time. In the last case any
  listener would be stopped too.
- `onerror` on `<body>` is the window's and has its five arguments.
- An exception out of `queueMicrotask()` is one. It used to be a rejection.
- A module's exception is one too, though its evaluation is a promise.
- An external script that throws, or does not parse, has been loaded: its element
  gets `load`. It used to get `error`. An empty `src` does get `error`; it used to
  load the document as a script.

### D2 — Rejections are told of when the task is over

The engine says when a promise is rejected with no handler, and when it gets one
later. Each window keeps the promises that were not told of yet, at most 1024. A
task source ahead of the timers fires `unhandledrejection` for those that still
have none. If one gets a handler later, `rejectionhandled` follows. Which promises
were told of is kept in a `WeakSet`, so that no promise stays for it.

The embedder used to wait: for the page to be idle, or two seconds. What had got a
handler by then was dropped. It is told at once now, as a browser's is, and what
the page canceled it never hears of.

A promise that a driver awaits is handled: the rejection is the answer.

### D3 — A script the page may not read keeps its errors to itself

A classic script of another origin is fetched without CORS and runs, but its text
is not the page's to see, and its errors quote it. What it fails with is told to
the page as `Script error.`, with no address, line or value. The embedder gets all
of it. This is HTML's "muted errors".

- A response that is opaque makes the script one of those. The `crossorigin`
  attribute did nothing so far. It now has the script fetched with CORS, so that
  the server decides: either its errors are visible, or it does not run.
- While such a script runs for the first time, the page's `Error.prepareStackTrace`
  is out of the way. A text that is not even script would otherwise be shown to it
  piece by piece, as syntax errors.
- Its functions live on. What is thrown later is judged by where it was thrown, so
  each runtime remembers the addresses of such scripts, up to 4096. After that it
  hides everything.
- When the place is not known, as when a string is thrown, a page with such a
  script is not told either.
- A rejection that is hidden fires no event at all.
- Before it is decided who may know of an error, the engine reads its text without
  showing it to the page: it looks for data properties only, and stops at a proxy.
  The time limit of a script holds meanwhile all the same. The engine can fail on
  the way itself, and calls `Error.prepareStackTrace` with what it fails with. If
  the time runs out over a rejection, the embedder is told of both.
- Where a rejection's error was thrown is what the engine recorded when the error
  was made. A `stack` property does not count, because the page can give one to
  every error. An error without a record, such as that of `Promise.any()`, is from
  an unknown place.
- A muted script does not run at all if the hook cannot be taken away first, as
  deep in a recursion.

### D4 — What a page may lay itself out by

`matchMedia('(hover: hover)')` and `(pointer: fine)` are true, and so are the same
features in style sheets. ADR-0005 had them say that there is no pointing device.
But the input a driver sends is a mouse's, and a page that is told of none may
leave out the very menu the driver is about to open. There is still no touch
screen.

A `<canvas>` has `width` and `height`, and without attributes it is 300×150, in
script and in layout. It used to be 0×0. Nothing can draw on it yet.

## Consequences

- `pageerror` and `Page::drain_errors` leave out what the page handled. A
  rejection arrives even if it gets a handler a moment after the task.
- `Page::drain_errors` tells the page of its rejections first, so it can run
  script. An embedder without an event loop would otherwise never hear of them.
- Page script runs in places where only the engine did. All of them already ran
  script of the page's, so nothing is borrowed there.
- `queueMicrotask()` goes through the engine now, and one call takes 19 thousand
  instructions instead of 10. A timer takes 2% more. Loading a page and
  dispatching an event cost what they did.
- `HostHooks` has a new method, `script_overran`, and `JsRealm::set_rejection_tracker`
  passes the promise and its reason, not a rendered error.

## Known limits

- **A page that replaces built-ins can see what a muted script throws after its
  first run**, in a function that the page calls or in a timer or listener of the
  script's own. `Error.prepareStackTrace` and accessors on `Error.prototype` are
  shown the error, and a `stack` put there makes an exception pass for the page's.
  In any browser the page can call such a function in a `try`, or replace
  `setTimeout` before the script runs, and see everything.
- **A rejection with something other than an `Error` after an `await`** is told to
  the embedder only while the page has a muted script.
- **An address stays muted** for its runtime. If the page loads it again with
  `crossorigin`, what its functions throw later is still hidden.
- **Whose window hears of a listener's exception** is decided by who added the
  listener. In a browser it is the window the function is from. The two differ
  only if one window adds a function that it took from another.
- **Handlers come after listeners.** `onerror` runs after every `addEventListener`
  listener, wherever it was set. That is true of all handlers here.
- **Lines of an inline script** count from its first one (ADR-0025).
- **`rejectionhandled` and tasks.** A browser queues one task per notification.
  Here one turn of the loop tells of all, ahead of the timers.

## Alternatives considered

- **Keeping the wait before the embedder is told.** The page has to be told at
  once, and an embedder that is told something else, later, is of no use to
  whoever compares the two.
- **Asking the page's own `reportError`.** The page can replace it.
- **Reading the place of an error from its stack only when a listener asks.** By
  then the page's code runs, and could change what is read.
