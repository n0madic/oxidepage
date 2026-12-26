// Dedicated workers (https://html.spec.whatwg.org/multipage/workers.html,
// ADR-0049), and the events that tell a global object what went wrong in its
// script: `ErrorEvent`, which is also how a worker's uncaught exception reaches
// the `Worker` that started it, and `PromiseRejectionEvent` (ADR-0057).
//
// This file is where `[Exposed]` matters: an interface with no attribute exists
// on `Window` only, so what a worker can see is what the IDL says it can.
//
// Absent rather than stubbed (P6): `MessagePort` and everything built on it
// (`SharedWorker`, the `ports` of a message), a `Worker` inside a worker,
// `requestAnimationFrame` in a worker, and the handler attributes for events
// this engine never fires at a worker (`onlanguagechange`, `onoffline`,
// `ononline`).

dictionary ErrorEventInit : EventInit {
  DOMString message = "";
  USVString filename = "";
  unsigned long lineno = 0;
  unsigned long colno = 0;
  any error;
};

[Exposed=(Window,Worker)]
interface ErrorEvent : Event {
  constructor(DOMString type, optional ErrorEventInit eventInitDict = {});

  readonly attribute DOMString message;
  readonly attribute USVString filename;
  readonly attribute unsigned long lineno;
  readonly attribute unsigned long colno;
  readonly attribute any error;
};

dictionary PromiseRejectionEventInit : EventInit {
  required object promise;
  any reason;
};

[Exposed=(Window,Worker)]
interface PromiseRejectionEvent : Event {
  constructor(DOMString type, PromiseRejectionEventInit eventInitDict);

  // `object` in the standard, which the generator has no return type for.
  readonly attribute any promise;
  readonly attribute any reason;
};

// The page's end. Installed only where the embedder can start a thread for it
// (`HostHooks::worker_host`), so a bare realm answers `typeof Worker` with
// "undefined".
[Exposed=Window]
interface Worker : EventTarget {
  // `scriptURL` is `(TrustedScriptURL or USVString)`; there are no trusted
  // types here. `options` is a `WorkerOptions`, read by the imp: the generator
  // has no enumeration check, and an unknown `type` must throw.
  constructor(USVString scriptURL, optional any options);

  undefined terminate();
  // `(message, transfer)` and `(message, { transfer })` in one: the generator
  // has no overloads, so the imp tells them apart.
  undefined postMessage(any message, optional any transferOrOptions);

  attribute EventHandler onmessage;
  attribute EventHandler onmessageerror;
  attribute EventHandler onerror;
};

// The worker's end.
[Exposed=Worker]
interface WorkerGlobalScope : EventTarget {
  readonly attribute any self;
  readonly attribute any location;
  readonly attribute any navigator;
  undefined importScripts(USVString... urls);

  attribute EventHandler onerror;
  attribute EventHandler onrejectionhandled;
  attribute EventHandler onunhandledrejection;
};

// `[Global]`: the bootstrap moves these members from the prototype to the global
// object itself, and makes `name` `[Replaceable]`.
[Exposed=Worker]
interface DedicatedWorkerGlobalScope : WorkerGlobalScope {
  readonly attribute DOMString name;

  undefined postMessage(any message, optional any transferOrOptions);
  undefined close();

  attribute EventHandler onmessage;
  attribute EventHandler onmessageerror;
};

// The script's own URL, after redirects. Read-only, unlike `Location`.
[Exposed=Worker]
interface WorkerLocation {
  stringifier readonly attribute USVString href;
  readonly attribute USVString origin;
  readonly attribute USVString protocol;
  readonly attribute USVString host;
  readonly attribute USVString hostname;
  readonly attribute USVString port;
  readonly attribute USVString pathname;
  readonly attribute USVString search;
  readonly attribute USVString hash;
};

// What `Navigator` has that the standard gives a worker too: no `vendor`,
// `cookieEnabled`, `plugins` or `webdriver`.
[Exposed=Worker]
interface WorkerNavigator {
  readonly attribute DOMString appCodeName;
  readonly attribute DOMString appName;
  readonly attribute DOMString appVersion;
  readonly attribute DOMString platform;
  readonly attribute DOMString product;
  readonly attribute DOMString userAgent;
  readonly attribute DOMString language;
  readonly attribute any languages;
  readonly attribute boolean onLine;
  readonly attribute unsigned long long hardwareConcurrency;
};
