# ADR-0050: Window proxies answer like windows, and requests keep what they name

- Status: accepted
- Date: 2026-12-25
- Amends: ADR-0035 D4 (the members of a frame's `WindowProxy`), ADR-0042 (when
  a `blob:` URL is resolved), ADR-0045 ("removal is still a task"), ADR-0012
  (`navigator.sendBeacon` omitted)

## Context

Comparing one page that builds frames, workers and binary requests from script
in this engine and in Chrome turned up a set of defects that share no mechanism
but one symptom: the page asks the platform a small question and gets an answer
no browser gives.

- ADR-0035 D4 promised `parent`, `top`, `frames`, `length`, `name` and `blur` on
  a frame's `WindowProxy`. They were never installed, and a member that is absent
  read as `undefined` from another origin's window too, where a browser throws.
- `fetch()` and XHR sent a `Uint8Array` as the text `0,37,74` and an
  `ArrayBuffer` as `[object ArrayBuffer]`.
- `fetch(url); URL.revokeObjectURL(url)` raced: the request read the store on a
  network thread, usually after the revocation.
- A removed `<iframe>` went on answering `contentWindow` until the next turn.
- A failed lookup of a host object built a real JS exception inside the engine
  and threw it away, so the page's own `Error.prepareStackTrace` ran for errors
  it never caused.
- `SharedArrayBuffer` was visible on pages where every browser hides it.

## Decision

### D1. A `WindowProxy` is a `Proxy` over one native object, and says who may ask

The native object still belongs to the accessing realm and names a context, not
a global (ADR-0035 D4 stands: no `JsValue` crosses). Around it goes a JS `Proxy`
that decides per access by how far the caller reaches:

| Reach | What it sees |
|---|---|
| Same origin | every member we implement; an unknown one is absent |
| Another origin | `window`, `self`, `frames`, `parent`, `top`, `opener`, `length`, `closed`, `location` (write), `postMessage`, `focus`, `blur`, `close` and child frames by index or name; anything else, read or written, is a `SecurityError` |
| A page of its own (`window.open`) | what ADR-0027 D12 gives it; a member only a frame has reads as absent |
| Discarded | `closed` is `true`, `parent`/`top`/`opener`/`frameElement` are `null`, `length` is 0 |

The check is repeated in each native getter, so taking a getter off
`WindowProxy.prototype` does not go around the `Proxy`. The `location` object of
a frame checks at every read as well. Script can keep it, and it used to go on
telling the frame's address after the frame had moved to another origin.

A child frame answers to its name only while it is of its own window's origin,
as in HTML. The window's own members come first. What HTML calls `[Replaceable]`
(`self`, `frames`, `parent`, `length`, `origin`; `opener` behaves alike) gives
way to a value the reader assigns, on the reader's proxy alone.

A frame's globals (`contentWindow.eval`, `contentWindow.Array`,
`contentWindow.myVar`) are still unreachable.

**Amended (2026-12-25, ADR-0054).** They are not: the first row of the table is
the frame's window itself now, and a value that is assigned to one of its members
is assigned for everybody. The other rows are unchanged, but for two things that
HTML asks for: listing the keys of another origin's window throws nothing, and
its prototype is `null`. A child frame of another origin does answer to a name,
if its `<iframe>` gives it that name (ADR-0054 D4).

### D2. Removing an `<iframe>` discards its window at once, for script

`contentWindow`, `contentDocument`, `closed`, `length` and indexed access look at
whether the frame's element, and every element above it, is still in a document.
The context itself is torn down in the next turn as before: that has to release a
realm, and a realm cannot be released under the script that removed it.

### D3. A request holds the blob its URL named when it was made

`NetRequest` carries an optional `BlobCapture`. The URL Standard attaches the
blob as a URL is parsed; here `NetService` attaches it as it accepts the request,
and a worker as it sends one to the page. `importScripts` attaches all of its
addresses before it runs the first script, which may revoke the second. A load an element or a navigation
queued earlier in the same task has not made its request yet, so
`revokeObjectURL` then moves the entry aside (`BlobUrlStore::revoke_awaited`)
instead of dropping it: only those loads find it, it counts against the store's
cap, and it goes when the last of them has started. A capture is ignored if the
request has since been sent elsewhere.

### D4. A body is the bytes it was given

One function extracts the body for `fetch`, `Request`, `Response`, XHR and
`sendBeacon`. An `ArrayBuffer` or a view is its bytes and sets no
`Content-Type`. A `ReadableStream` as a *request* body is a `TypeError`:
uploading one piece by piece is not implemented, and sending
`[object ReadableStream]` is worse than refusing.

### D5. `SharedArrayBuffer` is not a global

Browsers show the constructor to cross-origin isolated pages only.
`crossOriginIsolated` is `false` here for every page and worker, since nothing
reads `Cross-Origin-Opener-Policy`, and nothing could share the memory anyway
(ADR-0049). `Atomics` stays: it works on ordinary buffers.

### D6. `navigator.sendBeacon` exists

ADR-0012 left it out because only analytics used it. Pages do more than call it:
they test for it, and take its absence for a sign of a broken browser, as they
did with `PerformanceObserver` (ADR-0048). It is a real `POST` through the page's
`NetService`, so interception, the SSRF filter and the page's budgets apply. At
most 64 KiB may be on the way at once, beyond which it returns `false`. The
request outlives the document that sent it, not the page. One that fails is
reported to the embedder, as script has only the `true` it got. That includes
every beacon to another origin of a type no form could send, such as
`application/json`: it takes a CORS preflight, which is not implemented.

### D7. The small members

On `window` and in workers: `isSecureContext` (the URL's own trustworthiness, and
that of every document above it; a worker has its creator's),
`origin`, `crossOriginIsolated`, `reportError`. On `window`: `opener`,
`outerWidth`/`outerHeight` (the top document's viewport, as there is no window
frame), `screenX`/`screenY` and their aliases (0), `status`, `focus`, `blur`,
and `[Replaceable]` where HTML says so. On documents: `hidden`,
`visibilityState`, `onvisibilitychange` (a page here is always visible, so the
event never fires by itself), `lastModified`, `getElementsByName`. On elements:
`draggable`, `spellcheck`, `nonce` as a slot apart from the attribute, and the
`Option` constructor. `Crypto` is an interface with checked receivers.

`window.focus()` and `window.blur()` do nothing, a deliberate exception to P6:
there is no window to raise, a browser ignores most such calls as well, and a
page that calls them must not stop on a `TypeError`.

### D8. A failed host lookup throws nothing

`crates/js` compares the class id before asking the engine to unwrap, so a value
that is not a host object costs no exception.

## Consequences

- `HostHooks::revoke_blob_url` takes a second argument, `WorkerRequest` carries
  `is_secure_context`, and `report_worker_exception` is now `report_exception`,
  shared with `reportError`. `NetRequest` has a new public field.
- A page that used `SharedArrayBuffer` for its own arithmetic loses it, as it
  would in a browser.
- `import(blobUrl)` followed by a revocation in the same task still fails: the
  module loader makes its request later, and no element is queued for it. A
  `blob:` image that waits for lazy loading does not keep a revoked URL either.
- Reading `contentWindow.location` across origins throws; a browser gives a
  `Location` that only allows writing.
- Uncaught errors of the page itself still fire no `error` event on `window`
  (ADR-0025). `reportError` does.
