# ADR-0065: Focus as in a browser, and what WPT's dialog tests found

- Status: accepted
- Date: 2026-12-28
- Amends: ADR-0006, ADR-0013, ADR-0019, ADR-0022, ADR-0023, ADR-0026, ADR-0030, ADR-0063, ADR-0064

## Context

Dialogs (ADR-0064) had only tests of our own. WPT has a set for them,
`html/semantics/interactive-elements/the-dialog-element`, and more than half of it did
not pass. Little of that was about dialogs. Much of the set is about the focus, which went
by the tree of the document and knew no shadow trees, scrolled nothing and ignored
`autofocus`. Other tests press keys and click, which the runner could not do. And what is
`position: fixed` in a dialog was not to be seen.

## Decision

### D1 — The runner has hands

WPT's `testdriver.js` leaves it to the browser to provide `testdriver-vendor.js`. The test
server hands out one of ours. It turns `click`, `send_keys` and `action_sequence` into
steps and asks for them through a binding of the page, as a driver's would be; `xtask`
takes them between two turns of the page with `dispatch_mouse`, `dispatch_key` and
`dispatch_wheel`. So such a test goes through the input path of the protocol, and the
engine knows nothing of it. What we have no counterpart for, such as touch, is refused.

Tests in other sets that were waiting for this run now, too.

### D2 — One place says what can have the focus

`crates/dom/src/focus.rs` has all rules that the tree alone can answer; whether an element
is shown is asked of layout, through a function that the caller hands in (`IsShown`). It
goes by the *flat* tree. The set grows by frames, media with controls and what is
`contenteditable`. A `<label>` passes `focus()` on to its control.

- **Shadow trees.** `attachShadow({ delegatesFocus })` is in, and so is
  `ShadowRoot.activeElement`. `document.activeElement` is the host when the focus is
  inside of one. `:focus` matches a host that delegates, and `blur()` of it takes the
  focus from what is in there. `DomTree::attach_shadow` takes a `ShadowInit` for this,
  which a bare `ShadowMode` turns into.
- **Scrolling.** `focus()` brings the element into view, to the middle if it was out of
  it, and `preventScroll` keeps it from that. A dialog that closes gives the focus back
  without scrolling.
- **What is not shown** cannot get it: not by script, a click or `Tab`.

### D3 — `autofocus` is a part of "update the rendering"

Candidates are noted as they are connected, and the first that can have the focus gets it
before the animation frames run. This waits for style sheets the document waits for, since
one may be what hides the element, and it ends when anything else has got the focus, when
the address points at an element of the page, or when a dialog has opened. A frame takes
part only if it and all around it are of one origin.

`Page::has_to_render` counts a candidate as work, so `settle` does not return before it.

### D4 — A clip is that of the containing block

A box is clipped by what is around its containing block (ADR-0013 recorded that we did
otherwise). The painter comes to an out-of-flow box from the parent it was built under,
with all the clips of the way open. It now closes those that are inside the containing
block, paints, and opens them again; boxes in a row that leave the same clips do so once,
and a clip under which nothing is painted is not put into the list. Hit testing always went
by the containing block, so the pointer found boxes that could not be seen.

### D5 — `<input type=image>`

It is an image: it loads, and has the size of its picture or of its attributes. A click
sends the form with `name.x` and `name.y`, or closes the dialog with `x,y`.

### D6 — `window.visualViewport`

Nothing zooms the page, so it is all of the layout viewport, at `scale` 1, and `pageLeft`
and `pageTop` are where the document is scrolled to. It is an `EventTarget`, but `onresize`,
`onscroll` and `onscrollend` are absent: no such event is ever fired. (`resize` of the
window is not either, when the viewport changes. That was so before.) Puppeteer asks this
object where to cut out the picture of an element.

### D7 — Smaller ones

- `:open` matches open dialogs and `<details>`. A rule with it was dropped before.
- `visibility: hidden` around a modal dialog does not hide it, and one inside of a table
  column generates no box.
- A form of a dialog that is sent without a button sets `returnValue` to `""`, as in
  browsers and in WPT. The text of the standard can be read otherwise.
- An argument `null` of `Runtime.callFunctionOn` arrives as `null`, not as `undefined`.

## Consequences

Pages are seen as they were not: a menu that is `position: absolute` in an `overflow:
hidden` element that does not contain it is no longer cut off.

Not done, and therefore failing in the set:

- `popover`, `closedby`, `requestClose()`, the effect of `inert`, `Selection` and typing
  into `contenteditable`, touch, `moveBefore()`, the `overlay` property, `<frameset>`.
- An empty `<button>` has no size, as form controls have no look yet, and cannot be
  clicked at a point.
- Some tests need helpers from other directories of WPT, which are not vendored: those of
  `close-watcher`, `popovers` and `the-autofocus-attribute`.
- An element inside of an `opacity` layer is still clipped by what is *around* the layer,
  even if that does not contain it. In CSS it is not. A list of items that open and close
  in turn cannot say so.
- A dialog in the fallback of an `<object>` or in an element with `content: url()` is
  shown, and one in a `<foreignObject>` is not.
- The focus stays with an element that is hidden later. A browser takes it away with the
  next frame. Scroll containers, `<object>` and SVG elements cannot have it.
