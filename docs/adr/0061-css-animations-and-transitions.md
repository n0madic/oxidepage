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
start over, and no transition begins at the style that it had before. The same goes for one that leaves the flat tree with
its slot, and for `::before` and `::after` of an element that is not displayed: stylo
keeps their styles, and would go on from there.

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
the cache of `getComputedStyle`. The one that does not ask is the stamp of a layout
that was given up (ADR-0037 D5). It leaves the animations out, or a page too large to
lay out would be tried again for ten seconds at every step of a spinner.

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
none for the new one, as the DOM Standard says. An `on…` handler is one, though it is
not called on the way down.

### D6 — We keep the animations, and stylo gets a picture of them

Stylo starts, updates and cancels animations and transitions while it computes a
style. At first this was left to it, and its mistakes were put right afterwards.
There were too many of them, and three could not be reached that way. So now none
of what it does there counts. `Animations::known` says what every element has:

- An animation is its time (delay, duration, direction, iterations, fill), when it
  was started or what time it is paused at, and its keyframes. Where it is follows
  from that and the time that it is now, so nothing has to be carried along when
  the style changes. One that is over is kept for as long as the style names it, and
  does not start again. Two of the same name are told apart by their order.
- A transition is one of stylo's, which computes when it starts, what it is
  shortened to when it is turned round, and its values.

What stylo is shown of it stands still: animations that are paused where they are
now, in a first iteration that runs forwards, and the transitions that have an
effect. It has only to interpolate, which it does well. After every restyle it is
shown the same again, whatever it has made of it, and where it has computed a style
with something else, another pass puts that right. There are three at most.

Keyframes that leave out a property start from the style without the animations, or
from what the animations before them in the list give, which changes all the time.
So they are computed again when that does: for a new style, for another value
inherited, for a style sheet, for the font size of the root, and at every step if it
is another animation that they lean on.

What starts and stops is worked out after the restyle, in
`crates/style/src/animations/matching.rs`, from two styles of an element that no
animation has touched: the one before, with its transitions where they are and
those around it, and the one after, as if all transitions were over. The CSS
Transitions specification calls them the before-change and the after-change style.
This is what makes `* { transition: color .3s }` work: an element inside of others
goes to the color that they are going to, once. By what stylo compares, which is
where the parent has got to, it set out again in every frame, and arrived long after
it. An element whose own style has not changed is looked at as well then, since
the transition of its parent hides from the restyle what will come of it.

Some of this is a choice:

- An animation never starts a transition, not in its own element when it begins,
  runs, ends or is taken away, nor in those that inherit from it. They follow it.
  Chrome starts transitions in descendants, one after the other for as long as the
  animation runs, each to a value that is out of date.
- A transition in an element whose parent has a longer one is over before it, and
  the element then follows its parent. Chrome starts it a second time. If the
  transition of the parent has a delay, that of the element begins without waiting for
  it, as its after-change style says. Chrome waits until the parent moves.
- An animation wins over a transition of the same property, even one that begins
  later. The transition goes on to its end meanwhile, and is seen if the animation
  ends first. The specifications can be read either way, and Chrome does this.

### D7 — A page is not rendered while a style sheet for it is on its way

The first style of an element is where its transitions start from. A page that was
rendered before its sheet had come faded in from what it looked like without. So
"update the rendering", and what else the page does by itself, leaves out a document
that is loading and waits for a sheet whose media apply, and the frames in it.
Script that asks for a style or a size gets what there is, and so does an embedder.

### D8 — An icon has one image at a time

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
- To start many animations at once takes about 15 % longer than when stylo's own were
  kept, as their keyframes are computed twice. What runs costs about the same as
  before, and a page without any pays nothing.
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
- A timing function in a keyframe also counts for the properties that this keyframe
  leaves out, and `steps()` do not know the exception for an animation that ends on
  its first moment while it runs backwards. Both are in how stylo interpolates.
- A listener for `animationiteration` anywhere in the page wakes it for the
  iterations of all of them.
