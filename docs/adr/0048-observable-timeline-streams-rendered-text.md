# ADR-0048: `PerformanceObserver`, Streams and rendered text

- Status: accepted
- Date: 2026-12-24

## Context

Three APIs that pages use as a matter of course were absent.

- **`PerformanceObserver`.** ADR-0012 left it out because its only observed
  consumers were analytics scripts, and ADR-0044 carried that forward. Both
  halves of the reason have expired: scripts now test for it as part of
  deciding whether a browser is supported at all, and since ADR-0044 the
  engine records a timeline worth observing.
- **`pipeTo` and `WritableStream`.** ADR-0012's `ReadableStream` was the
  smallest object `Response.body` needed: a queue behind a `getReader()`. It
  swallowed the source's errors, answered `done` from an empty queue that was
  not closed, and had nothing to pipe into.
- **`innerText`.** Listed in `docs/status.md` as not installed.

## Decision

1. **`PerformanceObserver` observes what the timeline records, and says so.**
   `supportedEntryTypes` is `["mark", "measure", "resource"]`. Observing any
   other type is a no-op, as in every browser, so a page can tell from the list
   that paint or navigation entries will never come (P6).
   - The observers live in `bootstrap.js` with the timeline, one set per world.
   - **Delivery is a task source of its own** in the page loop, after observer
     delivery. It is never part of the `mark()` that made an entry. The loop
     asks `WorldState::performance_task_due` first, which reads two `Cell`s and
     a sequence number, so a page without observers never enters JavaScript for
     it.
   - Resource entries appear as fetches complete, with no call from script. A
     world that observes them is due whenever its context's log has moved.
   - A document's observers and entries end with it. The realm survives a
     navigation, so the timeline compares a per-document epoch rather than
     `navigationStart`, which two quick navigations can share. (**Amended by
     ADR-0053:** the realm ends too, and the epoch is gone.)
   - `observe({ entryTypes, buffered })` ignores `buffered`. The standard
     throws; no browser does.

2. **Streams are one file implementing the standard, not a wrapper per use.**
   `crates/bindings/src/streams.js` holds `ReadableStream`, `WritableStream`,
   their default readers, writers and controllers, `pipeTo`/`pipeThrough`, and
   the two queuing strategies.
   - State lives in records that only the file can reach, and its algorithms
     never call a public method. A page that patches `getReader` cannot
     redirect a pipe.
   - A record hangs off its object through a private field, which doubles as
     the brand check.
   - **Absent, not faked:** byte streams and BYOB readers, `tee()`, async
     iteration, `ReadableStream.from()`, `TransformStream`, and transferring a
     stream. `type: "bytes"` throws a `TypeError`.

3. **`Response.body` is an instance of that class.** The response is buffered
   natively, so its stream yields the whole body as one `Uint8Array` on the
   first read. An empty body closes without a chunk. Reading or cancelling it
   marks the body used.

4. **`innerText` and `outerText` read the box-generating tree, not the box
   tree.** Layout collapses white space across node boundaries while it builds
   paragraphs, and keeps no mapping back that the algorithm could use.
   `layout::inner_text` therefore runs HTML's rendered text collection over the
   DOM with computed styles, in one linear pass, after a flush.
   - An element that is not being rendered reads its `textContent`.
   - `outerText` comes along because it is the same algorithm, and the upstream
     tests assert the two together.
   - `[LegacyNullToEmptyString]` is now part of the binding generator instead
     of being ignored. That also corrected `innerHTML = null`, which used to
     write the text "null".

## Consequences

- WPT runs five more groups: `performance-timeline`, `user-timing`, `streams`
  (with `piping`, `readable-streams` and `writable-streams`) and
  `the-innertext-and-outertext-properties`. What fails there is listed in the
  expectations, and is mostly the absent parts named above.
- `user-timing` had never been run. It shows that `performance.measure()`
  accepts argument combinations it should refuse and does not resolve
  navigation-timing names as marks. Neither is addressed here.
- `<pre>` had no `white-space: pre` in the user-agent stylesheet, so
  preformatted text rendered on one line. The `innerText` tests found it; it is
  fixed here.
- Each realm evaluates another script when it is created. That makes a realm
  about 40% more expensive (3.5 ms became 4.9 ms), which every iframe and
  isolated world pays, and starting a page 1–3% slower. All of it is parsing;
  running the script takes 0.05 ms. Deferring it behind accessors on the
  global would hide the cost, but a page could then see that the interface
  objects are not data properties.
- An observer that makes an entry in its own callback never lets the loop
  stall. `settle` still returns on its budget, but a page load waits out each
  of its own 30-second limits first, as it already did for a `postMessage`
  loop.
- `innerText` does not apply `::first-line` or `::first-letter`, does not know
  language-specific casing, and reads the content of a closed `<details>`
  because the engine renders it.
