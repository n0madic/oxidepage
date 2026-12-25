# ADR-0047: A document's origin is derived once, and opaque is not absent

- Status: accepted
- Date: 2026-12-24

## Context

A same-origin decision needs the origin of the document that asks. The engine
derived it from the document's URL, separately, at about ten places: `fetch`,
XHR, every subresource request, `document.cookie`, Web Storage, `postMessage`,
blob URLs, Resource Timing. Three things were wrong with that.

- **Opaque and absent had one spelling.** `NetRequest::initiator_origin` was an
  `Option<String>`. An opaque origin serializes to `"null"`, which does not
  parse as a URL, so `net` read it as `None`: a request no document made, which
  is same-origin with everything. A `data:` frame read any response with no
  `Access-Control-Allow-Origin`, with the target's cookies attached.
- **A URL does not give the origin.** A document in a sandbox without
  `allow-same-origin` has an opaque origin at an ordinary address (ADR-0035
  D11). Only access through `contentDocument` consulted the sandbox. The
  sandboxed document's requests, cookies and messages were its embedder's.
- **The wrong document was asked.** Web Storage took the URL of the *page*, so a
  frame of any other site read and wrote the embedder's `localStorage`.

Two paths led around whatever the checks did: a frame nested in a sandbox had no
restrictions of its own, and a navigation the page queued while it loaded was
sent as its embedder's, with no `Origin` and with `SameSite` cookies.

## Decision

1. **`net::Initiator` is the document a request is made for**: its URL and its
   `url::Origin`. Every constructor of a document's request takes one, so a new
   call site does not compile without saying whose request it is.
   `initiator_origin` is an `Option<url::Origin>`. `None` is nobody. An opaque
   origin is cross-origin and cross-site to every target, sends `Origin: null`
   and no `Referer`, and passes CORS on `*` or a literal `null`.
2. **`FrameShared::initiator` is the one place an origin is derived**, from the
   document's URL and the context's sandbox. Requests, `document.cookie`,
   storage areas, message origins, blob URLs and Resource Timing ask it.
   Whether two *contexts* may reach each other remains
   `BindCx::same_origin_frame` (ADR-0035 D4), which compares addresses by
   parts. Two addresses with no host do not agree by both having none: apart from
   `file:`, they have to be the same address, which is what a document that
   inherited its embedder's origin has. For the same reason a `data:` document's
   `pushState` may change its fragment only.

   **Amended (2026-12-25).** Two loads of one `data:` URL have the same address
   and nothing else in common, and could read each other's documents. The origin
   is not derived any more: a document is given a `DocumentOrigin` when it is
   loaded, its address's or its embedder's, and keeps it. An opaque one equals
   itself and its copies only, which is what inheriting it means. Two contexts
   may reach each other iff theirs are equal, and `document.open()` changes
   neither the origin nor the sandbox.
3. **A sandbox is inherited.** A context's restrictions are its `<iframe>`'s on
   top of its embedder's.
4. **Storage belongs to the frame's origin.** `FrameShared::storage_key` is the
   origin, or for an opaque one a key only that document has. A frame that is
   same-origin with its embedder although neither has an origin to name — an
   inherited one, or `file:` in `file:` — shares the embedder's. A `storage`
   event is dispatched only in the worlds over the area that changed.
5. **A navigation keeps its initiator, origin included**, from the queue to the
   request. It is recorded by whoever asks and never derived later: `None` means
   the embedder asked. A page that opens another (`window.open`, `target=_blank`,
   `w.location`) hands its own over, so `OpenWindowRequest` and
   `WindowOp::Navigate` carry an `Initiator` and `Page::navigate_for` takes one.
   `document.referrer` is what the request said in `Referer`.
6. **There is no exemption for the top-level document.** One the embedder
   supplied without an address (`load_html`, `Page.setContent`), one at `file:`
   and one a script sent to `data:` are held to CORS like any other, as in a
   browser. An exemption by address would hand the hole to any page that can
   navigate itself to a `data:` URL. An embedder that wants its markup to act for
   a site gives it that site's address (`PageOptions::url`).
7. **`Lax` and `Strict` are different rules.** The jar is asked with a
   `SameSiteContext`. Another site taking the whole page somewhere with a safe
   method sends `Lax` cookies and withholds `Strict` ones; any other cross-site
   request sends neither. Each hop is judged by its own method, so the page a
   cross-site `POST` redirects to is fetched with `Lax`.
8. **A session-history entry has the initiator of its document.** Going back to
   it, or an embedder's reload, repeats the first request: the same `Referer`,
   the same cookies. `location.reload()` is asked by the document itself.
9. **`noreferrer` hides the address and nothing else**
   (`Initiator::without_referrer`). Popups send a `Referer` now, so a link or
   `window.open` that asks for none has to be heard.

## Consequences

- A local or address-less page that called an API without CORS headers no longer
  reads the answer. There is still no preflight (ADR-0004), so a request that
  needs one, a JSON `POST` for example, is refused from such a page as it
  already was from any other cross-origin one.
- `document.cookie` in a sandboxed document throws `SecurityError`, as HTML says.
  `localStorage` there works and is private, where a browser throws: the rule
  ADR-0027 set for opaque documents, now also for frames.
- A cross-origin frame does not hear `storage` events from pages of its own
  origin: a page subscribes to its own area only.
- `storage_origin_of` is gone from the public API of `bindings`, and the
  signatures of the `NetRequest` constructors changed.
- A page reached from another site is neither stored in the HTTP cache nor
  served from it: it was made without the `Strict` cookies, and a visit that has
  them must not be shown it.
- **Not covered: the site of the page around a frame.** `SameSite` compares the
  target with the document that asks. A browser also compares it with the
  top-level page, so what a frame of another site requests from its own site
  carries cookies here and not there. `SameSite` is not enforced when a
  cross-site response *sets* a cookie either.
- **Not covered: `file://` with `allow_file` on.** The design baseline (§8) says
  a network document never reads local files; `net` checks the policy and the
  jail, not who asks. `allow_file` is off by default and nothing in the CLI or
  the CDP endpoint turns it on.
