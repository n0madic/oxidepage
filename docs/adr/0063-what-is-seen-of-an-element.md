# ADR-0063: What is seen of an element

- Status: accepted
- Date: 2026-12-28
- Amends: ADR-0019, ADR-0022, ADR-0030, ADR-0032

## Context

A driver looks before it clicks. Playwright asks an element for `checkVisibility()`
and its rectangle, Puppeteer for a quad with an area. Our answers were wrong for
some of the plainest things on a page:

- A link in a sentence was not visible, nor was a `<span>` or a `<select>`. An
  inline element has no box of its own in our tree, and the answer was whether it has
  one. Nor did `scrollIntoView()` find one, so a link further down could not be
  reached.
- Checkboxes, radio buttons and `<input type=submit>` were 0 by 0 unless CSS gave
  them a size.
- A `<dialog>` and a `<details>` showed their contents whether open or not, on a
  screenshot too, and a click on a `<summary>` did nothing.
- `browser.newContext()` of Playwright failed at the first page. Such a context has a
  viewport unless told otherwise, and for that Playwright asks for the page's window.

## Decision

### D1 — An inline element generates a box, and the lines know it

`LayoutEngine::generates_box` is the question to ask, not `box_for_node`: it is true
of an element with a box in the tree and of one that is laid out in somebody's line.
The latter are in `IfcData::contributors`, `<br>` among them now. They come from the
walk that shapes the text, so what is not rendered is not there, whatever kept it out:
`display: none` further up, the fallback content of a `<canvas>`, a closed
`<details>`. Nothing works this out a second time.

The fragments of an inline element are looked for in the **flat tree**, where its box
was made. In the DOM an element in a slot had none, and so no rectangle.

`offsetLeft` and `offsetTop` are those of its first fragment, `offsetWidth` and
`offsetHeight` those of all of them together, as in browsers. `scrollParent()` starts
at the box that the lines are in, and `scrollIntoView()` reveals the fragments.

An inline element with no fragments, an empty `<span>` or a `<br>`, answers with zeros
and no `offsetParent`: where in the line it stands is not recorded. WPT's
`offsetTopLeft-*-inline.html` say so now. They passed as long as the element they
compare it with had zeros too.

### D2 — What a closed `<details>` hides gets no box

`DomTree::rendered_children` are the children that boxes are made for: those of the
flat tree, but of a closed `<details>` only its summary, the first `<summary>` child.
Box construction asks for them wherever it goes down. CSS cannot do it: text cannot be
selected, and `display` of the author's would show what is closed.

The flat tree still has everything, and styles are computed for it. That is what HTML
asks for, `content-visibility: hidden` on a slot: `getComputedStyle` answers with the
real `display`, and `innerText` of such an element is empty, not its `textContent`.
There is one difference. A browser lays the skipped contents out, and
`getBoundingClientRect` in there has a size. Ours is empty.

A closed `<dialog>` is a rule of the default style sheet, as in HTML. So is the
triangle of the summary, which is a list marker.

### D3 — `toggle` is a task, one for however many changes

`DomTree` notes when the `open` attribute of a `<details>` comes or goes, whoever does
it: the parser, script, a click. The page dispatches the `ToggleEvent` as a task of its
own. Several changes before that are one event, from the first state to the last. The
element is pinned until then. A document that is being parsed waits with it for its
own scripts, which are yet to listen. The event of an element whose document is not
rendered, or not any more, is dropped and goes to no other window.

A click on the summary changes the attribute, unless it began on something in there
that is itself for clicking (`is_on_interactive_content`, which `<label>` uses as well).

### D4 — Controls have a size, but no look yet

A checkbox and a radio button are 13 by 13 in each axis that CSS leaves `auto`, also
where a flex container would stretch them. An `<input>` that is a button is as large
as its label, which is its text: `value`, or `Submit` and `Reset`; one line high if
there is none. `type` is read the
way script reads it, so `CHECKBOX` is one and an unknown type is a text field. So is a
date or a time: there is no picker, and it is typed in.

Setting `value` of an `<input>` that is a button, a checkbox, a radio button or hidden
now writes the attribute, as HTML says. The label follows from the attribute alone.

`file`, `range`, `color` and `image` still have no size. Neither do controls have
frames or padding, and no value is painted. That changes every screenshot with a form
and is to be decided as a whole.

### D5 — The window of a page is a size

There is no screen. `Browser.getWindowForTarget` gives each page a window of its own,
as large as the page is when nothing emulates a device. `Browser.setWindowBounds`
changes the size; it refuses to move the window or to maximize it. While a device is
emulated the page has the size of the device, and that of the window comes back with
`Emulation.clearDeviceMetricsOverride`. It used to go back to the default of the
library, whatever `--viewport` said.

## Consequences

Inline links are clicked, forms are operated and closed parts are not visible, through
both drivers. Checks for it run in both suites, which had none and were green.

Pages look different: closed dialogs and details are gone from screenshots, buttons
that are inputs show their label.

A dialog that a page opens with `showModal()` could not be seen with this alone. The
method came with ADR-0064.

Not done:

- `<details name>`, which closes the others of its group. Opening a closed one for a
  fragment or for find-in-page.
- The line a browser shows for a `<details>` without a summary. Closed, ours shows
  nothing.
- Enter and Space on a summary, as on any button.
- `toggle` in one order with other tasks. It has a place in the loop, before the
  rejections that nobody handled, whichever came first.
- A box that scrolls lines of its own, without a block around them. The text counts as
  no overflow, and does not move on the picture, in a hit test or in these rectangles.
  That was so before.
- `ToggleEvent.source`.
