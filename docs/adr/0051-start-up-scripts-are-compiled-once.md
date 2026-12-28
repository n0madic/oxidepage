# ADR-0051: The engine's own scripts are compiled once per process

- Status: accepted; D4 superseded by ADR-0062 D5
- Date: 2026-12-25

## Context

Every realm runs `bootstrap.js` and `streams.js` before any page script, and
`clone.js` the first time it clones something. A realm is a page, an `<iframe>`,
an isolated world or a dedicated worker, and each of them parsed the same
160 KiB of text again. That was more than half of what starting a realm costs,
and it grew with every API written in JavaScript: ADR-0050 alone added 5%.

QuickJS can write a compiled script out as bytecode and read it back in another
runtime. Reading takes about a tenth of the time parsing does. The engine
trusts what it reads. Upstream's security policy says that loading bytecode from
elsewhere "is equivalent to executing untrusted native code".

## Decision

### D1 — A compiled script is a type, not bytes

`oxidepage_js::CompiledScript` holds the bytecode of one classic script, and
`JsScope::run` runs it with the effect `eval` of its source would have.
`CompiledScript::compile` is the only way to get one. Nothing takes bytes and
nothing gives them out, so bytecode from a file, a build step, the network or
another version of the engine cannot reach the reader. That is what makes the
new `unsafe` in `crates/js/src/quickjs.rs` sound, and it is why the bytecode is
not made at build time, which would also save the first compilation.

### D2 — Compiling happens in a runtime of its own

QuickJS does not check whether its bytecode writer ran out of memory. What comes
back then has a hole in it and a checksum computed afterwards, which matches. In
a realm with a `memory_limit` that is within reach, and the result would be kept
for every later realm. So `compile` makes a runtime without a limit, uses it
once and drops it, which costs about 0.1 ms.

### D3 — One copy per process, made on first use

`crates/bindings/src/engine_scripts.rs` keeps each script's text, name and
compiled form in a `static`. The compiled form is immutable and shared by all
threads. The first realm that needs a script compiles it; a failure is returned
to that realm and not kept. Two threads that start together may both compile,
and one result is dropped: waiting for each other would gain nothing.

Every realm loads the bytecode, the first one included. There is one path, and
every test takes it.

### D4 — The source text stays in the bytecode

**Superseded by ADR-0062 D5**, which leaves it out.

`Function.prototype.toString` of a function written in these files returns its
text, as before. Leaving the text out would make the bytecode less than a fifth of its size
and save about 440 KiB per realm, and the functions would then read
`[native code]`, which is what ECMAScript asks of built-in functions. Pages can
see that change, so it is a decision of its own and not part of this one.

## Consequences

- Starting a realm takes 2.5 ms where it took 5.3 ms, and starting a page
  2.9 ms where it took 6.0 ms (`crates/page/benches/structured_clone.rs`).
- The first realm of a process does more than before: it compiles, writes and
  reads. That costs a one-page command such as `oxidepage eval` between 1 and
  2 ms of processor time, once.
- A process keeps about 550 KiB of bytecode for as long as it lives.
- The size of the scripts still counts per realm, at a tenth of the old rate:
  what they do when they run is not saved.
- A second engine behind the `js` traits has to provide a `CompiledScript` too.
  One that cannot write compiled code can keep the source in it.
