# ADR-0053: A window ends with its document

- Status: accepted
- Date: 2026-12-25

## Context

A page had one main-world runtime for its whole life. A navigation replaced the
document under it and reset, container by container, what the bindings knew of
the old one. The global object, the intrinsics and the prototypes stayed.

So script of one site went on running at the next:

- A `fetch` that site A had replaced was the `fetch` site B called. A's function
  saw the address, headers and body of every request B made, tokens included.
- A's listeners on `window` heard B's events, and its globals, its changes to
  `Array.prototype` and its expandos on `document` were there for B to trip over.
- A top-level `const` of A made the same `const` of B a `SyntaxError`.

It took no trick: `location.href = …` was enough, and so was a driver's
`page.goto()` from one site to another. Only the main world of the top-level
document was affected. A frame got a new realm with every document (ADR-0035),
and so did every isolated world (ADR-0033 D9).

ADR-0009, ADR-0022, ADR-0027 and ADR-0048 each worked around the surviving realm
in their own corner. None of them asked whether it should survive.

## Decision

### D1 — Every new document gets a new window

A navigation ends every world of the outgoing document, the main one too, and
makes new ones for the next: a runtime, a global object, a wrapper cache, a
listener registry and an execution context id of their own. This holds for a
navigation by script or by the embedder, within a site or to another, for a
reload, for a move through the history, for the document a `javascript:` URL
makes and for `Page::load_html`.

Two things keep the window, as HTML has it: a navigation inside the document (a
fragment, `pushState`), and `document.open()` (ADR-0034 D2).

HTML also keeps it when the first document of a browsing context, still the
initial `about:blank`, is replaced by one of the same origin. We do not: nothing
here depends on it, and an exception to this rule is one more place to be wrong.

### D2 — A realm for the new document is made before the old one is touched

The order at a commit is:

1. The response has arrived and is a document. A bare realm is made for it. If
   that fails, the navigation fails, and the page stays where it was.
2. The URL, the history entry and the referrer change, and the commit is
   announced.
3. The old document's frames, workers, requests and timers end. Every world lets
   go of its values, and then every realm is dropped, in two passes as ever
   (ADR-0033 D4).
4. The new tree and the new style and layout engines are put in place.
5. The window is installed into the realm of step 1, over the new document, its
   URL and its origin. A driver's bindings go in, then its isolated worlds under
   their old names, then the init scripts run.

Step 5 can still run out of memory. The old window is gone by then, and going
back is not an option: its script would be running at the new address. The
navigation reports a failure and leaves an empty document in a window without
any of the web's interfaces, which runs nothing. The next navigation makes a new
one.

Nothing of a window is reused for the next, so nothing is reset either.
`WorldState::reset_for_replacement` is what remains of the old reset, for
`document.open()` alone; what belongs to the browsing context and not to a world
is `FrameShared::start_document`.

### D3 — The page asks its table of worlds for the main one

`Page` no longer has a `WorldState` of its own to go stale. State that belongs to
the frame is read from the frame. The main world keeps the id `MAIN_WORLD` and
the first place in the table, so an id does not tell one window from the next;
the execution context id does, and it no longer changes under a living world.

### D4 — A value may outlive its window

A value that Rust held on to while its runtime was freed used to abort the
process. A navigation now frees the main world's, and a value of it may be
anywhere: `Page::eval` hands one to the embedder. So a `JsObject` holds the
runtime it belongs to. One that is forgotten costs the memory of that heap until
it is dropped, and nothing else; it can still not be used in another runtime.

Whatever the page itself holds, it lets go of in step 3.
`oxidepage_js::live_runtimes()` counts the runtimes of a thread, so a test can
tell when it does not.

An evaluation that waits for a promise when its window ends is answered
"Execution context was destroyed.", at once.

### D5 — What waits for a window ends with it

Some of what a document asks for waits in a queue of its browsing context, which
outlives it. The next window must not get any of it, and it used to get all:

- A `javascript:` URL or a `document.open()` that was queued behind a load ran in
  the document that load brought, which could be another site's. A
  `javascript:` URL goes before a queued load now, as in a browser, where it runs
  while the load is under way; what is still queued at the commit is dropped.
- A `postMessage` is for the window that was there when it was sent. Its
  `targetOrigin` was compared then, and it was delivered to whatever document had
  come since.
- The buffer of a `document.write()` that was never closed, the resource timeline
  and the storage events of sibling pages.

`FrameShared::end_window` drops these, for a frame as for the page. A queued load
or traversal stays: it names a place to go, not a window.

`window.name` is emptied when the page goes to another origin, as HTML has it for
a page without an opener.

### D6 — The clock of a window starts with it

*Added 2026-12-26.* The time origin was that of the browsing context, and nothing
moved it at a navigation. `performance.now()` and `Event.timeStamp` counted from
the opening of the tab, while `performance.timing` and the timestamps of
animation frames started over. So `t - start` in an animation frame was negative
by the age of the tab, and `performance.timeOrigin`, the same to a fraction of a
millisecond on every site, told them that they were in one tab.

`FrameShared::start_window_clock` now moves the origin wherever a document gets a
window, for a frame as for the page, and `navigationStart` *is* the origin.
`document.open()` keeps both: `performance.now()` must not go back in a window
that stays. A frame of animation is one moment, which each window reads off its
own clock, that of `performance.now()`.

The embedder's timestamps go on without a step. The new origin is the old one plus
the time that has passed on the monotonic clock, and the wall clock is not read
again (ADR-0011 D4).

## Consequences

- Script of one document cannot reach the next one. The storage handles of a
  window belong to one origin for good, so the re-pointing of ADR-0027 D13 is
  gone, and so is the per-document epoch of the performance timeline
  (ADR-0048).
- A navigation takes about 2.4 ms longer, the price of a realm (ADR-0051):
  5.5 ms instead of 3.1 for a tiny page from loopback, over the protocol. A new
  page pays it with its first document, as the window of the initial
  `about:blank` is thrown away: 11.3 ms instead of 8.8 to open one and load that
  page, 42 instead of 39 for a whole run of `oxidepage eval`.
- An embedder that kept something on `window` across navigations loses it, as it
  would in a browser. `Page::add_init_script` and `Page::add_binding` are for
  that.
- A document that a `javascript:` URL makes is now announced like any other
  replacement, or a driver would go on using contexts that are gone.
