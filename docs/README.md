# Developer documentation

This directory holds documentation for people building or contributing to
OxidePage. If you just want to use the engine, see the [main
README](../README.md) instead.

- [`development.md`](development.md) — prerequisites, build/test/lint
  commands, and the workspace's crate layout.
- [`testing.md`](testing.md) — the conformance test suites (WPT, html5lib,
  goldens, reftests) and the `cargo xtask` runners that drive them.
- [`status.md`](status.md) — implementation status by phase, with links to
  the ADR that recorded each phase's design decisions.
- [`automation-roadmap.md`](automation-roadmap.md) — the staged plan from
  today's engine to a CDP endpoint that Puppeteer, and then Playwright,
  drive unchanged.
- [`script-loading-roadmap.md`](script-loading-roadmap.md) — the plan, put
  off for now, for an `import()` that does not hold up the page, import maps
  and scripts that are asked for ahead of the parser.
- [`adr/`](adr/) — architecture decision records. ADRs record deviations from
  and refinements of the design baseline, and **win over it where they
  conflict**.

The architecture baseline itself — design principles, pipeline, threading
model, security posture, and the phase plan — lives in
[`rust-engine-design.md`](rust-engine-design.md).
