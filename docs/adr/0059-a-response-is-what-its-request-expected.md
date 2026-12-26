# ADR-0059: A response is what its request expected, or a network error

- Status: accepted
- Date: 2026-12-26
- Amends: ADR-0004, ADR-0032

## Context

`integrity` on a `<script>` or a `<link>` did nothing. A page that names the hash
of what it loads from elsewhere does so because it does not trust that place, and
the engine ran whatever came. `fetch(url, { integrity })` was the same.

## Decision

### D1 — The check is where responses leave the network service

`NetRequest::integrity` holds the attribute as it was written, and
`net::integrity::verified` is asked at the two places through which every response
goes to whoever wanted it: `emit_outcome`, for those that arrive as events, and
the end of `fetch_blocking`. What is refused becomes a network error before
anyone has seen its status or a byte of it.

So it holds for a response from the cache, from a `data:` or a `blob:` URL, after
redirects, and for one that a driver made up (ADR-0032), without a consumer
having to think of it. `emit_outcome` takes the attribute as an argument, or a
new caller could forget it.

It is not in `FetchEngine`, where a response is first known. A server that asks
who is there answers 401 with a page of its own. That page has another hash than
the script, and the driver has to be asked for the password before it counts.

The cache keeps a response before it is checked. It is the right answer to its
URL, only not the one that this request wanted.

### D2 — What of the attribute counts

- SHA-256, SHA-384 and SHA-512. Of several the strongest one named counts, and
  any of its hashes will do.
- What names another function, or is no base64, is passed over. If nothing is
  left, nothing is checked: a page may be ahead of the browser that shows it.
- The name of a function is read in upper and lower case alike, as the standard has
  it. `SHA256-…` passed over would be a check that nobody makes.
- Both alphabets of base64 are read. An option after `?` is ignored.

### D3 — What the page may not read is refused unseen

A response of another origin that was not asked for with CORS fails if there is
anything to check, whatever its hash. The answer would tell the page something
about a text it may not read.

`crossorigin` on `<link rel="stylesheet">` was ignored. It makes a CORS request
now, as it does on `<script>`, because without it no style sheet of another
origin could be checked.

### D4 — Who hands it over

`<script>`, classic and module, `<link rel="stylesheet">`, and `fetch()`, whose
`Request` keeps it when `init` does not mention it. The attribute of a script
counts as it was when the script was prepared (ADR-0058 D4). For a module it
describes the module that the element names, and not what that one imports.

A window has a module once, and who asks for it first says what it has to be. An
element that names one which the window has, or which is on its way, gets that one
unchecked, as the standard has it.

`fetch()` and `new Request()` make a string of an `integrity` that is none, and
throw what goes wrong there. Passed over it would be a check that nobody makes.

The page learns that loading failed, by `error` or by a rejected promise with the
text it always has (ADR-0046). The reason goes to the embedder.

### D5 — `ring` is named as a dependency

The hash functions are those of `ring`, which `rustls` is built on here anyway.
No crate is new in `Cargo.lock`.

## Consequences

- A page whose `integrity` is wrong loses the script or the style sheet that it
  got before. That is what the attribute is for.
- `NetRequest` has one more public field.

Left out: `integrity` on `rel="preload"` and `rel="modulepreload"`, which load
nothing here, `integrity` in an import map, the `Integrity-Policy` header, and
signatures.
