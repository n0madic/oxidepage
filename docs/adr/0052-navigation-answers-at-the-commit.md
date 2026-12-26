# ADR-0052: A navigation answers at the commit, and the load goes on in the loop

- Status: accepted
- Date: 2026-12-25

## Context

`Page.navigate` answered when the document had finished loading. The protocol
says it answers when the navigation has committed, but the load was one blocking
call on the page's thread (ADR-0027 D3), with no moment in it to answer from.

Three things followed:

- A page that loads for longer than a command may take failed `page.goto()` with
  "Timed out waiting for the target", though it had loaded and gone on to work.
- `goto(url, { waitUntil: 'domcontentloaded' })` took as long as `load`. With one
  script that takes 2.5 s to arrive, it took 2.5 s where a few milliseconds would
  do, and a command sent meanwhile waited too.
- `Page::navigate` with `WaitUntil::DomContentLoaded` returned early and then
  nothing was left to fire `load`: that document never got one.

`goto(url, { waitUntil: 'networkidle0' })` never returned at all. The milestone it
waits for was recorded by `Page::settle` only, and a driver that waits for an
event sends nothing that would settle the page.

## Decision

### D1 — The answer is sent from inside the navigation

`Page::telling_commit(tell, navigate)` runs a navigation and calls `tell` once
the new document has replaced the old one, before any of it is parsed.
`PageHandle::start_navigation` sends the driver's answer from there, and the job
goes on. Every other end is answered when the job returns: the navigation
failed, became a download, stayed in the document, had nowhere to go, or was put
off by a suspended page. The first answer counts, so there is always exactly one.

`tell` is not called for what the new document chains into. That is not the
navigation that was asked for (ADR-0032 D13a).

`Page.navigate`, `Page.reload` and `Page.navigateToHistoryEntry` use it. It
replaces `PageHandle::navigate_outcome`.

### D2 — `load` is a task of the event loop

A navigation run with `WaitUntil::DomContentLoaded` parses the document, runs its
deferred scripts, fires `DOMContentLoaded` and returns. The page then owes the
document its `load`. The loop fires it when no request is in flight, no nested
context is loading and no element has a load to start, or after the 30 seconds
the blocking wait allows. This is how a frame's `load` already worked.

The guard that keeps commands out of a load (`navigating`, `parsing`) holds until
`DOMContentLoaded` and no longer, because nothing of the parser is on the stack
after it. So a driver's commands run between the tasks of the rest of the load.
(**Amended by ADR-0056:** the navigation used to run the loop to rest once more
before it returned, which on a busy page kept them out for 30 seconds.)

A navigation that comes in the meantime replaces the document, whether the driver
or the document asked for it, and the `load` that was owed is owed no more. One
that fails leaves the document standing and the debt with it.

### D3 — Who still blocks

`WaitUntil::Load` is as it was: `Page::navigate`, `PageHandle::navigate` and the
command line return with the document loaded. A navigation that script starts is
left to the loop when a driver is on the command port, and blocks otherwise.

### D4 — A fragment is found again at `load`

Scrolling to the fragment of the URL happens at `DOMContentLoaded` for such a
document. What loads later can move the target, so it is done again at `load`,
unless the viewport has moved since.

### D5 — A quiet network is noticed without `settle`

The command loop records `NetworkIdle` once a loaded document has gone half a
second without a request, which is Chrome's measure. It asks about requests only:
a page with an interval never comes to rest, and its network still does.

## Consequences

- `goto` with `domcontentloaded` returns in 5 to 8 ms on the page above, and
  `networkidle0` works.
- A command sent right after `Page.navigate` may find the document
  `interactive`. One that relied on finding it complete has to wait for the
  event, as it has to with Chrome.
- A document that navigates before its `load` no longer gets one under a driver.
  Browsers do the same.
- Parsing still holds the page's thread, scripts included. A command sent during
  it waits, and can still run out of time.
- `Page.stopLoading` still drops queued navigations only. It does not cut the
  rest of a load short.
