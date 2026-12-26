# ADR-0046: Response heads carry the wire's answer beside script's

- Status: accepted
- Date: 2026-12-23

## Context

`net` applies Fetch's visibility filter at its own boundary. A `no-cors`
cross-origin response leaves it with status 0 and no headers, and a CORS one
with only the exposed headers. That is right for script, but three other
consumers read the same `ResponseHead` and are not script:

- **The driver.** `NetworkEvent::Responded` was built from the filtered head, so
  the `Network` domain reported status 0, no headers and no MIME type for every
  cross-origin script, stylesheet and image. Request interception could not see
  a cross-origin 401 either, so `Fetch.authRequired` was never raised for one.
- **The loaders.** A classic script or stylesheet must be refused when the server
  answered with an error, and decoded with the charset it declared. Status 0 is
  below 400, so a cross-origin 404 page ran as a script, and a `windows-1251`
  script decoded as UTF-8.
- **Frame navigations.** An `<iframe>` document was fetched as a `no-cors`
  subresource, so a cross-origin one lost its `Content-Type` as well.

Fetch models this as a *filtered response* that keeps its *internal response*.

## Decision

1. **A head the filter changed keeps the unfiltered one.** `ResponseHead` and
   `NetEvent::Headers` gain `internal: Option<Box<InternalHead>>` with the
   status, reason phrase and headers as the server sent them. It is `None` when
   nothing was filtered. The existing fields keep their meaning, so a consumer
   that does not know about `internal` still gets the safe view.

2. **Engine-side readers ask for the wire by name.** `wire_status()`,
   `wire_status_text()` and `wire_headers()` fall back to the visible fields.
   The script, stylesheet and `@import` loaders use them, and so does the auth
   challenge parser. Image loads do not check the status, as in browsers.

3. **The network record is the operator's.** `NetworkEvent::Responded` carries
   the wire's status, headers and MIME type.

4. **What Resource Timing may learn is a separate type.** The same record feeds
   `TimingRecorder`, and its entries are handed to script (ADR-0044). `Responded`
   therefore carries an `ExposedHead` — status, MIME type and header length of
   the *filtered* head, plus `Timing-Allow-Origin` — and the recorder reads
   nothing else about the head. A new wire field cannot reach script by being
   added to the record.

5. **A frame's document is a navigation.** `NetRequest::frame_navigation` uses
   `RequestMode::Navigate`, whose response is never filtered. Unlike a top-level
   navigation it keeps `initiator_origin`, which is what `SameSite` cookies are
   decided on.

6. **Why a request failed is the operator's too** (2026-12-25). The network's
   message can name where another origin's redirect led, or say how that origin
   answered. `fetch()` rejects with "Failed to fetch" and `import()` names the
   module it was asked for, and no more. The reason is reported as a resource
   error, on the page as in a worker. `importScripts` follows the same rule
   (ADR-0049). So do the redirects that were followed: the record has them, and
   neither script nor Resource Timing does (ADR-0055).

## Consequences

- A driver sees the real status, headers and MIME type of cross-origin
  responses, and can answer their auth challenges.
- A cross-origin script or stylesheet that answers 4xx/5xx now fires `error`
  instead of running or applying.
- `bindings` receives `internal` in `NetEvent::Headers` and must not read it. No
  type prevents that; the field's documentation and the opaque-response tests in
  `net` and `page` do.
- Every filtered response costs one extra copy of its headers.
