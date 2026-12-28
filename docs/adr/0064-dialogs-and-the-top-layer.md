# ADR-0064: Dialogs and the top layer

- Status: accepted
- Date: 2026-12-28
- Amends: ADR-0019, ADR-0022, ADR-0026, ADR-0063

## Context

A closed `<dialog>` is hidden since ADR-0063, as it should be, but `showModal()` did not
exist. So the windows that pages open with it, to log in, to confirm, to ask for consent,
could not be seen at all.

A modal dialog is not a box like others. It is above everything, whatever the page has
done around it: `overflow`, `transform`, `opacity` and `z-index` of its ancestors do not
reach it. It stands in the middle of the viewport. And the rest of the document is there
to look at only.

The second of these did not work for anything. A `position: fixed` box was laid out
against the root box, which is as high as the page. `bottom: 0` was the end of the page,
and `inset: 0` covered all of it.

## Decision

### D1 — What nothing contains is placed in the viewport

An out-of-flow box that no box around it contains now has the *initial containing block*:
the viewport, at the top of the page. It stays a child of the root box, for want of
another place, but goes to taffy as `Position::Fixed`, which its root pass lays out
against the available space. `LayoutBox::in_initial_block` says so, `is_out_of_flow()` is
the question to ask of a taffy position, and `== Position::Absolute` is wrong.

`LayoutTree::is_fixed_to_viewport` is true of those among them that are `position: fixed`.
Paint, hit testing and geometry all go by it. They do not scroll with the document, and
add nothing to what can be scrolled to.

### D2 — The top layer is a list in the DOM

`DomTree::top_layer(document)`: the elements above everything, the one shown last at the
end. For a dialog, being in it is being modal, and `:modal` is derived from that. It is in
the DOM because all the others ask: style for `:modal`, layout for the boxes, the bindings
for the focus. An element leaves it when it leaves its document, and all of them when the
document is shown no longer.

A change of it counts as one of the structure, so the box tree is made anew.

### D3 — Its boxes are the last children of the root box

`rendered_children` leaves such an element out, so no parent makes a box for it. The
builder makes them at the end, each after its `::backdrop`, if everything around the
element is rendered. The standard has them as siblings of the root. Our tree has one root,
and so three places have to tell them apart from children, by `LayoutBox::in_top_layer`:
paint draws them after the root, hit testing asks them before it, and no transform of the
root applies to them.

Stylo computes the style of a `::backdrop` only when asked to. `resolve_styles` does so
for each element of the top layer after every change, and puts it beside the list: that a
rule for it matches now does not show in the style of the element. When it asks for
another layout, the box tree is made anew rather than patched.

### D4 — One answer to what is blocked

`DomTree::is_inert(node)`: everything in the document of the topmost modal dialog but the
dialog and what the flat tree has in it, and the documents of all the frames there. The
hit test leaves such nodes out, so the pointer goes through them to the backdrop, or to
`<html>`. `is_focusable`, and with it `Tab`, a click and `focus()`, go by the same answer,
and a key does not go to an element that is blocked. Script may still `click()` there.

### D5 — Opening and closing

As in the standard: `beforetoggle` at once, and it can refuse to open a dialog; `toggle`
and `close` as tasks. The focus goes to the first element in it with `autofocus`, else to
the first that `Tab` stops at, else to the dialog; and back when it closes. Both only
where they can be seen, for which `showModal()` lays the page out.

Escape asks the topmost modal dialog to close: a `cancel` event, which can refuse, and
`close()`. A `<form method=dialog>` closes the dialog it is in, with the value of the
button. Enter in a field is therefore a click on the default button of the form now,
with every method, and does nothing if that is disabled.

`toggle` of a `<details>`, `toggle` of a dialog and `close` wait in one queue
(`oxidepage_dom::due_events`), in the order they came about.

### D6 — On a picture of the document, a fixed box is where the viewport is

A picture of an element is a clip in coordinates of the document. Fixed boxes were
painted from the corner of the clip, whatever it was, so on a scrolled page the picture
of a dialog, or of a fixed bar, showed what is behind it. `render_clipped` and
`render_full_page` take the scroll of the document now and place such boxes by it, as
Chrome does.

## Consequences

Bars and overlays that are fixed to the viewport are where a browser has them. That
changes screenshots of ordinary pages, not only of those with a dialog.

Pages, windows and answers were compared with Chrome. Where it differs from the standard
we follow the standard: Chrome gives the focus to an element with `tabindex="-1"`, too,
and ignores `autofocus` of the dialog itself.

Not done:

- `popover`, which would be in the same list; the `inert` attribute; `requestClose()` and
  `closedby`; `fullscreen`.
- A page can refuse every Escape. Chrome lets it do so once between two uses of the page
  by the user, which we do not tell apart.
- Animations and transitions of a `::backdrop`: it gets the final style. The used values
  of its size are not in `getComputedStyle`.
- The focus in a shadow tree when a dialog opens: such a tree is passed over, as
  `delegatesFocus` is not implemented.
- `focus()` does not scroll, so a dialog that `show()` opens below the fold stays there.
- A click on the backdrop has the dialog as its target, as it should. `:hover` matches the
  dialog there as well, in Chrome nothing.
- In a PDF fixed boxes and dialogs are on the first page only. A browser repeats them on
  every page.
- A hit test knows no stacking contexts beyond siblings. It can find an unlayered
  positioned box where the picture shows one with a `z-index` from elsewhere in the page.
  That was so before.
