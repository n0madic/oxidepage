# ADR-0055: Requests say what they are, and redirects are on the record

- Status: accepted
- Date: 2026-12-26
- Amends: ADR-0030 D5, ADR-0046

## Context

Every request went out with `Accept: */*`, whatever it was for, and with nothing
that says what it is for. Servers read both. One that negotiates by `Accept`
answered a navigation with less markup than it gives a browser: two scripts were
missing from it.

`fetch()` sent `Origin` with a `GET` of the page's own origin, which no browser
does. A server that takes the header for the mark of a cross-origin request
refuses such a one.

And a driver could not see a redirect. `/a` → 302 → `/b` was reported as one
request for `/a` answered 200: `redirectChain()` was empty, and a chain that
failed on its second URL failed without naming it.

## Decision

### D1 — `Accept` follows the destination

A request whose maker named no `Accept` gets the value the Fetch Standard gives
for its destination. Browsers send longer lists of their own. Those name image
formats this engine cannot decode, and a server that negotiates would send them.

The destination is derived (`metadata::Destination::of`) from what the request
already carries, its resource type, mode and level, and is not a field to keep
in step.

### D2 — `Sec-Fetch-*` say what the loader does

`Sec-Fetch-Site`, `-Mode`, `-Dest` and `-User` go to every URL that is
potentially trustworthy, on every hop.

- *Site* counts every URL of the chain, so a request that was sent to another
  site and back is `cross-site`. `none` means nobody's document asked: a
  navigation by the embedder or the driver.
- *Mode* is the mode the engine uses. A font is fetched without CORS here, and
  its header says `no-cors` where a browser's says `cors`.
- *User* goes with a navigation no document made. User activation is not
  tracked, so a link that was clicked does not claim to have been.

Script cannot set them; the headers a driver gives `Fetch.continueRequest` can
(ADR-0032).

`Upgrade-Insecure-Requests` is not sent. It announces support for a CSP
directive that is not implemented.

### D3 — `Origin` follows CORS tainting

A request with a method other than `GET` and `HEAD` names its origin, as before.
A cors-mode one names it when it is, or has been, at another origin. Chrome also
sends it with a module script of the page's own origin; the standard does not,
and neither does this engine.

### D4 — A redirect is an event of the request

`FetchEngine::fetch_reporting` tells of each redirect as it is followed, and
`NetworkEvent::Redirected` puts it on the record between `Requested` and
`Responded`, under the same id: who answered, with what, and the request that
goes out instead. A chain that fails later is told as far as it got. A redirect
that a driver makes up is told like any other.

The protocol has no event for it. As in Chrome, `Network.requestWillBeSent` is
sent again with `redirectResponse`.

### D5 — Script learns nothing new

Where another origin's redirect led is the operator's to know (ADR-0046). The
hop travels to the page's thread as an internal `NetEvent`, which
`NetService::note_event` consumes, so that nothing that waits for a response can
see it, a worker included. Resource Timing does not read the record's redirects.

## Consequences

- Servers that vary by `Accept` or by Fetch Metadata treat the engine as they
  treat a browser in this respect. The HTTP cache needs no change: a response
  with `Vary` was never stored.
- **Under interception a chain is still not shown by a driver.** The engine
  pauses a request once, at its first URL. Puppeteer and Playwright hold every
  announcement until its pause arrives, so they keep the second one to
  themselves. The load is not held up, and the response is reported for the
  first request, as it was. Pausing at every hop means following redirects above
  the pause point, and is a change of ADR-0032 of its own.
- `NetEvent`, `NetworkEvent` and `Redirect` are public, and an embedder that
  matches them exhaustively has an arm to add.
- `is_potentially_trustworthy` moved from `bindings` to `net`; both ask the one.

## Alternatives considered

- **Chrome's own `Accept` values.** See D1.
- **A `destination` field on `NetRequest`.** Each of the fifteen places that make
  a request would have to set it, and it could disagree with the resource type.
- **Reporting hops with the response.** Simpler, but a chain that fails has no
  response, and that is the one worth reading.
