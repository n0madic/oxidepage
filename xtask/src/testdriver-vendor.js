// What WPT's `testdriver.js` asks of the browser under test. It is served in the place
// of `/resources/testdriver-vendor.js`; `testdriver.rs` is the other half.
//
// Nothing is done from in here. A request is a list of steps for the runner, which takes
// them once the page has nothing to do and settles the promise, as a browser's driver
// does from outside. What is not in here is refused at once by `testdriver.js`, because
// of `in_automation`, instead of waiting for a person.
(function () {
  "use strict";
  const ask = window.__wpt_driver;
  if (typeof ask !== "function") return;

  const waiting = new Map();
  let last = 0;

  window.__wpt_driver_done = (id, error) => {
    const { resolve, reject } = waiting.get(id);
    waiting.delete(id);
    if (error === null) resolve();
    else reject(new Error(error));
  };

  const perform = (steps) => new Promise((resolve, reject) => {
    // Points are of the page's viewport, and a frame does not know where it is in it.
    if (window !== window.top) throw new Error("test_driver is for the page, not for its frames");
    waiting.set(++last, { resolve, reject });
    ask(JSON.stringify({ id: last, steps }));
  });

  // The keys that WebDriver has code points for.
  const KEYS = {
    "\uE003": "Backspace", "\uE004": "Tab", "\uE006": "Enter", "\uE007": "Enter",
    "\uE008": "Shift", "\uE009": "Control", "\uE00A": "Alt", "\uE00C": "Escape",
    "\uE00D": " ", "\uE00E": "PageUp", "\uE00F": "PageDown", "\uE010": "End",
    "\uE011": "Home", "\uE012": "ArrowLeft", "\uE013": "ArrowUp", "\uE014": "ArrowRight",
    "\uE015": "ArrowDown", "\uE016": "Insert", "\uE017": "Delete", "\uE03D": "Meta",
  };
  const keyOf = (value) => {
    if (value in KEYS) return KEYS[value];
    if (value >= "\uE000" && value <= "\uF8FF") {
      throw new Error("no key for U+" + value.charCodeAt(0).toString(16));
    }
    return value;
  };

  // Where the corner of the viewport of `element` is in that of the page.
  const cornerOf = (element) => {
    let x = 0, y = 0;
    for (let view = element.ownerDocument.defaultView; view !== window; view = view.parent) {
      const frame = view.frameElement;
      const rect = frame.getBoundingClientRect();
      x += rect.left + frame.clientLeft;
      y += rect.top + frame.clientTop;
    }
    return { x, y };
  };

  const pointIn = ({ x, y, origin }) => {
    if (origin === "viewport" || origin === undefined) return { x, y };
    if (origin === "pointer") return { x, y, relative: true };
    const corner = cornerOf(origin);
    const rect = origin.getClientRects()[0];
    if (!rect) throw new Error("the origin of an action has no box");
    const view = origin.ownerDocument.defaultView;
    const middle = (from, to, size) => Math.floor((Math.max(0, from) + Math.min(size, to)) / 2);
    return {
      x: corner.x + middle(rect.left, rect.right, view.innerWidth) + x,
      y: corner.y + middle(rect.top, rect.bottom, view.innerHeight) + y,
    };
  };

  const stepOf = (source, action) => {
    switch (action.type) {
      case "pause": return null;
      case "keyDown": case "keyUp": return { type: action.type, key: keyOf(action.value) };
      case "pointerMove": return { type: "move", ...pointIn(action) };
      case "pointerDown": return { type: "down", button: action.button };
      case "pointerUp": return { type: "up", button: action.button };
      case "scroll":
        return { type: "wheel", dx: action.deltaX, dy: action.deltaY, ...pointIn(action) };
      default: throw new Error(`no action ${action.type} of a ${source.type}`);
    }
  };

  Object.assign(window.test_driver_internal, {
    in_automation: true,

    async click(element, { x, y }) {
      const corner = cornerOf(element);
      await perform([
        // WebDriver rounds the middle of an element down.
        { type: "move", x: corner.x + Math.floor(x), y: corner.y + Math.floor(y) },
        { type: "down", button: 0 },
        { type: "up", button: 0 },
      ]);
    },

    async send_keys(element, keys) {
      // Of no effect where there is nothing to focus: keys for `<html>` go to whatever
      // has the focus.
      if (element.ownerDocument.activeElement !== element) element.focus();
      await perform(Array.from(keys, keyOf).flatMap((key) => [
        { type: "keyDown", key },
        { type: "keyUp", key },
      ]));
    },

    async action_sequence(sources, context) {
      if (context && context !== window) throw new Error("actions are for the page only");
      for (const { type, parameters } of sources) {
        if (type === "pointer" && parameters.pointerType !== "mouse") {
          throw new Error(`there is no ${parameters.pointerType} input`);
        }
      }
      const ticks = Math.max(0, ...sources.map((source) => source.actions.length));
      for (let tick = 0; tick < ticks; tick++) {
        // One at a time: what an element is at is asked when its turn has come.
        const now = sources.filter((source) => tick < source.actions.length);
        const pause = Math.max(0, ...now.map((source) => source.actions[tick].duration ?? 0));
        const steps = now.map((source) => stepOf(source, source.actions[tick])).filter(Boolean);
        await perform([...steps, { type: "pause", ms: pause }]);
      }
    },
  });
})();
