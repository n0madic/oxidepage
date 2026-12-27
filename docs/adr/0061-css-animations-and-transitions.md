# ADR-0061: CSS animations and transitions run, in real time

- Status: accepted
- Date: 2026-12-27
- Amends: ADR-0004, ADR-0005, ADR-0013

## Context

ADR-0005 left animations out and said that stylo's set of them was empty. It was
not. Stylo starts animations and transitions itself, while it computes a style. It
was told that the time was zero, always, and nothing ever moved them on. So an
element with a `transition` kept the style it had before a change for good: a menu
that was opened stayed at `opacity: 0`, a dialog stayed `visibility: hidden`, and
neither was in the picture. An animation held its first frame. And no event said
that anything had ended, which pages wait for.

## Decision

### D1 — The animations of a document are in its `StyleEngine`

Stylo's `DocumentAnimationSet` holds them, by element and pseudo-element. What
stylo leaves to its embedder is in `crates/style/src/animations.rs`: which have
begun, gone round and ended, what events say so, and when there is something to do
next. A document that is gone takes its animations along. An element that is not
rendered any more has its own canceled.

An element that is taken out of a rendered document loses its computed style at
once, in `DomTree`. Put back in, even in the same task, it is as new: its animations
start over, and no transition begins at the style that it had before.

### D2 — The time is a number on the `DomTree`

`DomTree::animation_time` is the moment that styles are computed for. It is on the
tree because everything that reads a style or the layout has the tree at hand:
`getComputedStyle`, `offsetWidth`, a hit test, the painting. None of them may find
an animation where it was before, and none has to be told by the page.

The page moves it on, at the start of a task, in "update the rendering" and where
the embedder asks for a layout or a picture, and only if the last move is 16 ms
ago. So what one task reads agrees, however long it runs. A layout that takes
longer than that does not make the next one necessary: the 16 ms count from its
end. The time never goes back, and it is one for all the documents of the page,
which are painted together. It is no clock that script can read.

`StyleEngine::advance_animations` moves the animations on to that time and has the
elements concerned restyled. It changes `DomTree::style_version` if it does, so it
comes before anything that is compared with that version: the stamp of a reflow,
the cache of `getComputedStyle`.

### D3 — Nobody is woken to move anything

This engine has no screen. An animation that nobody looks at costs nothing: its
values are worked out when they are read or painted, for the moment that is then.
The page wakes for what script can hear of, a beginning, an end, and an iteration
if there is a listener for `animationiteration`. A spinner that turns for ever
leaves an idle page asleep.

### D4 — `settle` waits for an end, if there is one

An animation or a transition that comes to an end by itself keeps the page from
being idle, as a timer does, within the budget. One that repeats for ever or is
paused does not. A picture taken after `settle` therefore shows a menu open and not
on its way.

### D5 — Events are a task source of the page

Style and layout only collect them. They run under a read of `offsetWidth` as well,
where no script may run. `Page::run_animations` dispatches them, after the
rejections and before the next timer: a page often sets a timer in case that
`transitionend` never comes, a little later than it is due, and that one must not
win. All that are due are taken before the first is dispatched, since a listener
may do anything, and there is at most one round of them in 16 ms.

Those of the top-level document wait until it is parsed. A script below an element
that is animated from the start may listen for `animationstart`, and a browser gets
to it before the first frame, while here the loop turns in between.

What an animation says follows from the place it was seen at last and the one it is
at now, before, in or after its time, and in which iteration: the table of CSS
Animations 2. So a changed `animation-delay` gives events as well. One that went
round many times since anybody looked says so once.

They are sorted by when they happened, then transitions before animations, by the
place of the element in the document, and by property.

`webkitAnimationEnd` and its like are not events of their own. A trusted
`animationend` is offered to the listeners for the old name where an object has
none for the new one, as the DOM Standard says.

### D6 — What stylo gets wrong is put right after it, in another pass

What a style computation starts may be over already, by a negative delay, and what
it cancels has still been in the values that it computed. `resolve_styles` then goes
over the document again, three times at most. This is also how five mistakes of
stylo are made up for. What is right was compared with Chrome where the
specifications leave it open.

- It forgets an animation that has ended, and starts it over when a style sheet is
  added. `Animations` remembers it for as long as the style names it.
- Of several animations of an element it updates the first that it knows already,
  and none after it. They are all taken out, so that it starts every one, and what
  is known of them is given to the new ones.
- What an animation does to a property starts a transition of it, with `transition:
  all` in every frame. Such a transition is dropped, also when the animation has
  ended or was taken away.
- A transition that is under way wins over an animation that comes later, even in
  its keyframes. It is hidden from stylo while the animation has the property. It
  still goes on to its end, and is seen again if the animation ends first.
- How time goes on for an animation whose style has changed is wrong for several
  combinations of delay, duration, direction and pause; one never moved again. We
  keep when an animation was started, or what time it is paused at, and work the
  rest out from that and the new style.

### D7 — An icon has one image at a time

An inline `<svg>` is an image, with a key made of its markup and its color (ADR-0013
D5). One whose color is animated has another key in each frame, and all those images
stayed in the store. The store now knows which key an element needs, and drops the
one it needed before if no other element does. Until the new image is made, the
element has the old one, or it would have no size.

## Consequences

- The result of a script or a picture in the middle of an animation depends on when
  it is taken, as in a browser. A picture that has to be the same every time is
  taken after `settle`, or with `animation: none; transition: none`.
- `settle` takes longer on a page with animations that end.
- `AnimationEvent`, `TransitionEvent` and their event handlers exist, so a page that
  tests for them takes the way that waits for the events.

## Limits

- There is no Web Animations API: no `element.animate()`, `getAnimations()`,
  `document.timeline`, nor the `animation` member of the events.
- `display` is neither animated in keyframes nor by `transition-behavior:
  allow-discrete`: stylo's own implementation of animations, which this is, leaves
  it out. An element that becomes `display: none` is gone at once.
- `::marker` is not animated; `::before` and `::after` are.
- An animation of zero duration does not run at all, so it neither fills nor says
  that it has ended.
- Scroll-driven animations and `@starting-style` are not supported. Smooth scrolling
  still jumps (ADR-0023).
- `requestAnimationFrame` is not driven by animations, nor are the observers: what
  they see of an animation is what there is when they are looked at for another
  reason.
- A listener for `animationiteration` anywhere in the page wakes it for the
  iterations of all of them.
