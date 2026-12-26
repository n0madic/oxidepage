# ADR-0056: Commands answer while the page works

- Status: accepted
- Date: 2026-12-26
- Amends: ADR-0023, ADR-0027 D4, ADR-0052 D2

## Context

An evaluation ended by running the page's loop until nothing was ready, and only
then did the driver get the answer, which had been there all along. For a quiet
page that is free. A page with a task always ready kept the driver waiting for
30 seconds, which is as long as a command may take, so the command failed: "Timed
out waiting for the target". A few intervals with a little work in each are
enough. On a page that was only busy for a while, a trivial `evaluate` took 29
seconds. Clicks and keys ended in the same way.

The parser had the same trait. Before each script it waits for the style sheets
the script must see, and the wait ran the loop to rest even with none to wait
for. Such a page held its own parser, and with it every command, for 30 seconds a
script.

## Decision

### D1 — A command does what is synchronous, and leaves the tasks

`Page::finish_command` ends an evaluation and a call. In a job there is a loop
above it, so it runs what a browser has done by the time script returns, and no
more:

- microtasks of every world, and the records their observers are owed;
- inserted scripts, custom-element reactions and styles;
- a document written with `document.open()`, and a change of the fragment, which
  are queued here and immediate in a browser;
- what script said through a binding, so that it is ahead of the answer.

Timers, messages, network events, loads, observers and animation frames are
tasks. They run when the job is over.

Without a job there is nobody else to run them. `Page::evaluate` and the input
methods called on a `Page` directly go on running the loop to rest.

### D2 — The driver and the page take turns

Commands used to run the page's tasks as they ended. Now that they do not, a
driver that always has the next command ready would keep the page from ever
running one. So after a batch of commands the loop makes a whole turn for the
page before it looks for more.

### D3 — Input waits for the navigation it started

An evaluation that navigates answers first, like in a browser. The loop performs
a queued navigation before it takes a command, so one sent after the answer never
runs in the old document. If it names no context it runs in the new one. Drivers
name the context they know, which is gone by then, and get "Execution context was
destroyed", as they do with Chrome. A script that counted on the old order has to
wait for the navigation (`waitForNavigation`).

A click does not answer first. Playwright's `click()` waits for a navigation it
is told of before the answer (`Page.frameRequestedNavigation`), and that event is
not sent; nor does this endpoint promise the order of an event and an answer. So
input performs the navigation it has queued, up to `DOMContentLoaded`, and then
answers. That is what it did before, without the wait for rest after it.

### D4 — The parser does not wait for the page to rest

The wait for style sheets stops the loop soon after they are there: after 16 more
turns, and not before 100 ms. Not at once, because markup relies on what was
ready having its turn, such as the script after an `<iframe>` that finds the frame
loaded. Turns are counted so that a slow machine gets as much done as a fast one.
`Page::settle` promises a page with nothing left to do, and still runs it to rest.

After `DOMContentLoaded` a load with a driver on the port returns to the loop
without running it to rest first.

### D5 — A world's microtask is for its own observers

A page also froze for ten seconds without being busy. Its script changed the DOM,
and only an observer of a driver's isolated world was watching. The page's "notify
mutation observers" microtask delivers to the observers of its own runtime. The
check whether to queue one asked for records of *any* observer, so the microtask
found nothing to deliver and was queued again as it returned, until the script
budget ran out. Puppeteer's `waitForSelector` watches in just that way, and
answered with nothing.

The check now asks for records of this runtime's observers. Another world gets its
own at the task boundary, as before (ADR-0033).

## Consequences

- `evaluate`, clicks and keys answer in milliseconds on a page that never rests.
- After an `evaluate` the tasks it started may not have run yet. A driver that
  relied on it has to wait for what it needs, as it has to with Chrome. An
  embedder has `PageHandle::settle`.
- A command that runs into a long task still waits for the task. Script cannot be
  interrupted for one.
- `WaitUntil::Load` still runs the loop to rest after `DOMContentLoaded`, while it
  waits for subresources and after `load`: 30 seconds each on a page that never
  rests. It is a promise about the whole load, and no driver uses it. A page of
  two scripts that is busy from the first took the command line 150 seconds, and
  takes 91 now. Its `DOMContentLoaded` came after 60 seconds and comes after one.

## Alternatives considered

- **Sending the answer first and draining after it**, as `start_navigation` does
  (ADR-0052 D1). The next command would wait for the drain of the one before.
- **A shorter limit on the drain.** It would still run tasks before the answer,
  as many as fit, and how many would depend on the machine.
- **Sending `Page.frameRequestedNavigation`** and answering input at once. It
  needs events and answers to keep their order, which they do not between the
  target's thread and a session's.
