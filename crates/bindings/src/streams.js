// The Streams Standard (https://streams.spec.whatwg.org/): `ReadableStream`,
// `WritableStream`, their default readers, writers and controllers, piping and
// the two queuing strategies. Evaluated once per realm; the function it yields
// installs the globals and returns what the engine builds its own streams with
// (ADR-0048).
//
// Not here, and therefore absent rather than faked (P6): byte streams (`type:
// "bytes"`, BYOB readers), `tee()`, async iteration, `ReadableStream.from()`,
// `TransformStream` and transferring a stream through `postMessage`.
//
// Every public object is a thin handle. Its state is a *record* — a plain
// object only this file can reach — kept in a private field, which is also the
// brand check. The algorithms below work on records and never go through a
// public method, so a page that patches a prototype cannot redirect a pipe.
((platform) => {
    "use strict";

    const {
        AbortController, AbortSignal, addEventListener, removeEventListener, markInterface,
    } = platform;

    const PromiseCtor = Promise;
    const promiseThen = Promise.prototype.then;
    const weakMapGet = WeakMap.prototype.get;
    const weakMapSet = WeakMap.prototype.set;
    const defineProperty = Reflect.defineProperty;
    const apply = Reflect.apply;
    const StringCtor = String;
    const abortedGetter = Object.getOwnPropertyDescriptor(AbortSignal.prototype, "aborted").get;
    const reasonGetter = Object.getOwnPropertyDescriptor(AbortSignal.prototype, "reason").get;
    const signalGetter = Object.getOwnPropertyDescriptor(AbortController.prototype, "signal").get;
    const controllerAbort = AbortController.prototype.abort;

    // === Promises ===

    const noop = () => {};

    // A promise with its settling functions kept beside it, and whether either
    // has been called: the standard asks "is it still pending" in places.
    const deferred = () => {
        const d = { promise: undefined, pending: true, resolve: undefined, reject: undefined };
        d.promise = new PromiseCtor((resolve, reject) => {
            d.resolve = (value) => { d.pending = false; resolve(value); };
            d.reject = (reason) => { d.pending = false; reject(reason); };
        });
        return d;
    };
    // "A promise resolved with" / "rejected with" (WebIDL). Not
    // `Promise.resolve`: that returns a native promise unchanged and looks up a
    // patchable method.
    const resolvedWith = (value) => new PromiseCtor((resolve) => resolve(value));
    const rejectedWith = (reason) => new PromiseCtor((_resolve, reject) => reject(reason));
    const react = (promise, onFulfilled, onRejected) =>
        apply(promiseThen, promise, [onFulfilled, onRejected]);
    const markHandled = (promise) => { react(promise, undefined, noop); };
    // Runs steps that the standard says cannot fail, on settlement.
    const upon = (promise, onFulfilled, onRejected) => {
        markHandled(react(promise, onFulfilled, onRejected));
    };
    const settledDeferred = () => {
        const d = deferred();
        d.resolve(undefined);
        return d;
    };
    const rejectedDeferred = (reason) => {
        const d = deferred();
        d.reject(reason);
        markHandled(d.promise);
        return d;
    };

    // "Ensure [the promise] is rejected": a pending one is, in place, so its
    // holders see it; a settled one gives way to a fresh rejection.
    const rejectOrReplace = (d, reason) => {
        if (!d.pending) return rejectedDeferred(reason);
        d.reject(reason);
        markHandled(d.promise);
        return d;
    };

    // Calls an underlying source/sink callback that returns a promise.
    const callForPromise = (fn, thisArg, args) => {
        try {
            return resolvedWith(apply(fn, thisArg, args));
        } catch (e) {
            return rejectedWith(e);
        }
    };

    // === Queue with sizes ===
    //
    // A deque over an array: `head` advances and the consumed prefix is dropped
    // once it dominates, so draining a long queue stays linear.

    const newQueue = () => ({ items: [], head: 0, size: 0 });
    const queueIsEmpty = (q) => q.head === q.items.length;
    const queuePush = (q, value, size) => {
        const n = +size;
        if (!(n >= 0) || n === Infinity) {
            throw new RangeError("The chunk size must be a finite, non-negative number");
        }
        define(q.items, q.items.length, { value, size: n });
        q.size += n;
    };
    const queuePeek = (q) => q.items[q.head].value;
    const queueShift = (q) => {
        const entry = q.items[q.head];
        q.items[q.head] = undefined;
        q.head++;
        if (q.head === q.items.length) {
            q.items = [];
            q.head = 0;
        } else if (q.head >= 64 && q.head * 2 >= q.items.length) {
            const rest = [];
            for (let i = q.head; i < q.items.length; i++) define(rest, rest.length, q.items[i]);
            q.items = rest;
            q.head = 0;
        }
        q.size -= entry.size;
        // Rounding errors must not leave an empty queue with a negative size.
        if (q.size < 0) q.size = 0;
        return entry.value;
    };
    const queueReset = (q) => {
        q.items = [];
        q.head = 0;
        q.size = 0;
    };
    // An own element, whatever a page has put on `Array.prototype`.
    const define = (array, index, value) => {
        defineProperty(array, index, {
            value, writable: true, enumerable: true, configurable: true,
        });
    };

    // === Interfaces ===

    // One reader of the private field per class, filled in by its static block.
    const brands = Object.create(null);
    const recordOf = (object, kind) => {
        const isObject = (typeof object === "object" && object !== null)
            || typeof object === "function";
        const record = isObject ? brands[kind](object) : undefined;
        if (record === undefined) throw new TypeError("Illegal invocation: not a " + kind);
        return record;
    };
    // The record the engine is constructing an object for. A constructor that
    // finds one skips the public steps (or, for a controller, the refusal).
    let minting = null;
    const mint = (ctor, record) => {
        minting = record;
        try {
            new ctor();
        } finally {
            minting = null;
        }
        return record;
    };
    const takeMinted = (object) => {
        const record = minting;
        minting = null;
        if (record !== null) record.object = object;
        return record;
    };

    const expose = (ctor) => {
        markInterface(ctor); // none of these is serializable
        const proto = ctor.prototype;
        for (const name of Reflect.ownKeys(proto)) {
            if (name === "constructor") continue;
            const desc = Object.getOwnPropertyDescriptor(proto, name);
            desc.enumerable = true;
            defineProperty(proto, name, desc);
        }
        defineProperty(proto, Symbol.toStringTag, {
            value: ctor.name, writable: false, enumerable: false, configurable: true,
        });
        defineProperty(globalThis, ctor.name, {
            value: ctor, writable: true, enumerable: false, configurable: true,
        });
    };

    // === WebIDL conversions ===

    const dictionary = (value, what) => {
        if (value === undefined || value === null) return {};
        if (typeof value !== "object" && typeof value !== "function") {
            throw new TypeError(what + " is not an object");
        }
        return value;
    };
    const callback = (value, what) => {
        if (value !== undefined && typeof value !== "function") {
            throw new TypeError(what + " is not a function");
        }
        return value;
    };
    // `QueuingStrategy`, members read in lexicographical order.
    const convertStrategy = (strategy) => {
        const dict = dictionary(strategy, "The queuing strategy");
        const rawMark = dict.highWaterMark;
        const highWaterMark = rawMark === undefined ? undefined : +rawMark;
        const size = callback(dict.size, "The queuing strategy's 'size'");
        return { highWaterMark, size };
    };
    const highWaterMarkOf = (strategy, fallback) => {
        const mark = strategy.highWaterMark;
        if (mark === undefined) return fallback;
        if (!(mark >= 0)) throw new RangeError("Invalid highWaterMark");
        return mark;
    };
    const sizeAlgorithmOf = (strategy) => {
        const size = strategy.size;
        return size === undefined ? () => 1 : (chunk) => size(chunk);
    };
    const underlyingObject = (value, what) => {
        if (value === undefined) return {};
        if (value === null || (typeof value !== "object" && typeof value !== "function")) {
            throw new TypeError(what + " is not an object");
        }
        return value;
    };

    // === Queuing strategies ===

    const defineStrategy = (name, sizeOf) => {
        // One function per realm, with no `prototype`, as the standard asks.
        const size = sizeOf;
        const marks = new WeakMap();
        const markOf = (strategy) => {
            const mark = apply(weakMapGet, marks, [strategy]);
            if (mark === undefined) throw new TypeError("Illegal invocation: not a " + name);
            return mark;
        };
        const ctor = {
            [name]: class {
                constructor(init) {
                    if (arguments.length < 1) {
                        throw new TypeError("Failed to construct '" + name + "': 1 argument required");
                    }
                    const raw = dictionary(init, "The strategy's init").highWaterMark;
                    if (raw === undefined) {
                        throw new TypeError("Failed to construct '" + name + "': highWaterMark is required");
                    }
                    apply(weakMapSet, marks, [this, +raw]);
                }
                get highWaterMark() { return markOf(this); }
                get size() { markOf(this); return size; }
            },
        }[name];
        expose(ctor);
    };
    defineStrategy("ByteLengthQueuingStrategy", { size: (chunk) => chunk.byteLength }.size);
    defineStrategy("CountQueuingStrategy", { size: () => 1 }.size);

    // === ReadableStream: records and algorithms ===

    const newReadable = () => ({
        object: null,
        state: "readable", storedError: undefined,
        reader: null, controller: null, disturbed: false,
    });

    const readableIsLocked = (stream) => stream.reader !== null;

    const readableClose = (stream) => {
        stream.state = "closed";
        const reader = stream.reader;
        if (reader === null) return;
        reader.closed.resolve(undefined);
        const requests = reader.requests;
        reader.requests = newQueue();
        while (!queueIsEmpty(requests)) queueShift(requests).close();
    };

    const readableError = (stream, error) => {
        stream.state = "errored";
        stream.storedError = error;
        const reader = stream.reader;
        if (reader === null) return;
        reader.closed.reject(error);
        markHandled(reader.closed.promise);
        errorReadRequests(reader, error);
    };

    const errorReadRequests = (reader, error) => {
        const requests = reader.requests;
        reader.requests = newQueue();
        while (!queueIsEmpty(requests)) queueShift(requests).error(error);
    };

    const readableCancel = (stream, reason) => {
        stream.disturbed = true;
        if (stream.state === "closed") return resolvedWith(undefined);
        if (stream.state === "errored") return rejectedWith(stream.storedError);
        readableClose(stream);
        const controller = stream.controller;
        queueReset(controller.queue);
        const result = controller.cancelAlgorithm(reason);
        clearReadableAlgorithms(controller);
        return react(result, noop, undefined);
    };

    const clearReadableAlgorithms = (controller) => {
        controller.pullAlgorithm = undefined;
        controller.cancelAlgorithm = undefined;
        controller.sizeAlgorithm = undefined;
    };

    const readableDesiredSize = (controller) => {
        const state = controller.stream.state;
        if (state === "errored") return null;
        if (state === "closed") return 0;
        return controller.highWaterMark - controller.queue.size;
    };

    const readableCanCloseOrEnqueue = (controller) =>
        !controller.closeRequested && controller.stream.state === "readable";

    const readableShouldPull = (controller) => {
        if (!readableCanCloseOrEnqueue(controller) || !controller.started) return false;
        const reader = controller.stream.reader;
        if (reader !== null && !queueIsEmpty(reader.requests)) return true;
        return readableDesiredSize(controller) > 0;
    };

    const readablePullIfNeeded = (controller) => {
        if (!readableShouldPull(controller)) return;
        if (controller.pulling) {
            controller.pullAgain = true;
            return;
        }
        controller.pulling = true;
        upon(controller.pullAlgorithm(), () => {
            controller.pulling = false;
            if (controller.pullAgain) {
                controller.pullAgain = false;
                readablePullIfNeeded(controller);
            }
        }, (e) => readableControllerError(controller, e));
    };

    const readableControllerError = (controller, error) => {
        if (controller.stream.state !== "readable") return;
        queueReset(controller.queue);
        clearReadableAlgorithms(controller);
        readableError(controller.stream, error);
    };

    const readableControllerClose = (controller) => {
        if (!readableCanCloseOrEnqueue(controller)) return;
        controller.closeRequested = true;
        if (queueIsEmpty(controller.queue)) {
            clearReadableAlgorithms(controller);
            readableClose(controller.stream);
        }
    };

    const readableControllerEnqueue = (controller, chunk) => {
        if (!readableCanCloseOrEnqueue(controller)) return;
        const reader = controller.stream.reader;
        if (reader !== null && !queueIsEmpty(reader.requests)) {
            queueShift(reader.requests).chunk(chunk);
        } else {
            try {
                queuePush(controller.queue, chunk, controller.sizeAlgorithm(chunk));
            } catch (e) {
                readableControllerError(controller, e);
                throw e;
            }
        }
        readablePullIfNeeded(controller);
    };

    // Reads one chunk into `request` (`{ chunk, close, error }`).
    const readerRead = (reader, request) => {
        const stream = reader.stream;
        stream.disturbed = true;
        if (stream.state === "closed") {
            request.close();
        } else if (stream.state === "errored") {
            request.error(stream.storedError);
        } else {
            const controller = stream.controller;
            if (queueIsEmpty(controller.queue)) {
                queuePush(reader.requests, request, 0);
                readablePullIfNeeded(controller);
                return;
            }
            const chunk = queueShift(controller.queue);
            if (controller.closeRequested && queueIsEmpty(controller.queue)) {
                clearReadableAlgorithms(controller);
                readableClose(stream);
            } else {
                readablePullIfNeeded(controller);
            }
            request.chunk(chunk);
        }
    };

    const setUpReader = (reader, stream) => {
        if (readableIsLocked(stream)) {
            throw new TypeError("The stream is already locked to a reader");
        }
        reader.stream = stream;
        stream.reader = reader;
        reader.closed = stream.state === "readable" ? deferred()
            : stream.state === "closed" ? settledDeferred()
                : rejectedDeferred(stream.storedError);
    };
    const newReader = () => ({
        object: null,
        stream: null, closed: null, requests: newQueue(),
    });

    const readerRelease = (reader) => {
        const stream = reader.stream;
        const error = new TypeError("The reader was released");
        reader.closed = rejectOrReplace(reader.closed, error);
        stream.reader = null;
        reader.stream = null;
        errorReadRequests(reader, error);
    };

    // Attaches a default controller and runs `start`. `start` may throw, which
    // is the constructor throwing.
    const setUpReadable = (stream, algorithms, highWaterMark, sizeAlgorithm) => {
        const controller = mint(ReadableStreamDefaultController, {
            object: null,
            stream, queue: newQueue(), started: false,
            closeRequested: false, pullAgain: false, pulling: false,
            highWaterMark, sizeAlgorithm,
            pullAlgorithm: algorithms.pull, cancelAlgorithm: algorithms.cancel,
        });
        stream.controller = controller;
        const startResult = algorithms.start(controller);
        upon(resolvedWith(startResult), () => {
            controller.started = true;
            readablePullIfNeeded(controller);
        }, (e) => readableControllerError(controller, e));
    };

    // === WritableStream: records and algorithms ===

    const newWritable = () => ({
        object: null,
        state: "writable", storedError: undefined,
        writer: null, controller: null,
        writeRequests: newQueue(), inFlightWrite: null,
        closeRequest: null, inFlightClose: null,
        pendingAbort: null, backpressure: false,
    });

    // Marks the queue entry `close()` leaves behind the last chunk.
    const CLOSE = {};

    const writableIsLocked = (stream) => stream.writer !== null;

    const closeQueuedOrInFlight = (stream) =>
        stream.closeRequest !== null || stream.inFlightClose !== null;

    const writableAbort = (stream, reason) => {
        if (stream.state === "closed" || stream.state === "errored") return resolvedWith(undefined);
        signalAbort(stream.controller, reason);
        // Signalling runs listeners, which may have settled the stream.
        const state = stream.state;
        if (state === "closed" || state === "errored") return resolvedWith(undefined);
        if (stream.pendingAbort !== null) return stream.pendingAbort.promise;
        const wasErroring = state === "erroring";
        const abort = deferred();
        abort.reason = wasErroring ? undefined : reason;
        abort.wasErroring = wasErroring;
        stream.pendingAbort = abort;
        if (!wasErroring) writableStartErroring(stream, reason);
        return abort.promise;
    };

    const writableClose = (stream) => {
        if (stream.state === "closed" || stream.state === "errored") {
            return rejectedWith(new TypeError("The stream is " + stream.state + " and cannot be closed"));
        }
        const close = deferred();
        stream.closeRequest = close;
        const writer = stream.writer;
        if (writer !== null && stream.backpressure && stream.state === "writable") {
            writer.ready.resolve(undefined);
        }
        const controller = stream.controller;
        queuePush(controller.queue, CLOSE, 0);
        writableAdvance(controller);
        return close.promise;
    };

    const writableStartErroring = (stream, reason) => {
        stream.state = "erroring";
        stream.storedError = reason;
        const writer = stream.writer;
        if (writer !== null) writer.ready = rejectOrReplace(writer.ready, reason);
        const inFlight = stream.inFlightWrite !== null || stream.inFlightClose !== null;
        if (!inFlight && stream.controller.started) writableFinishErroring(stream);
    };

    const writableDealWithRejection = (stream, error) => {
        if (stream.state === "writable") writableStartErroring(stream, error);
        else writableFinishErroring(stream);
    };

    const writableFinishErroring = (stream) => {
        stream.state = "errored";
        const controller = stream.controller;
        queueReset(controller.queue);
        const error = stream.storedError;
        const requests = stream.writeRequests;
        stream.writeRequests = newQueue();
        while (!queueIsEmpty(requests)) queueShift(requests).reject(error);
        const abort = stream.pendingAbort;
        if (abort === null) {
            rejectCloseAndClosed(stream);
            return;
        }
        stream.pendingAbort = null;
        if (abort.wasErroring) {
            abort.reject(error);
            rejectCloseAndClosed(stream);
            return;
        }
        const result = controller.abortAlgorithm(abort.reason);
        clearWritableAlgorithms(controller);
        upon(result, () => {
            abort.resolve(undefined);
            rejectCloseAndClosed(stream);
        }, (reason) => {
            abort.reject(reason);
            rejectCloseAndClosed(stream);
        });
    };

    const rejectCloseAndClosed = (stream) => {
        if (stream.closeRequest !== null) {
            stream.closeRequest.reject(stream.storedError);
            stream.closeRequest = null;
        }
        if (stream.writer !== null) {
            stream.writer.closed.reject(stream.storedError);
            markHandled(stream.writer.closed.promise);
        }
    };

    const clearWritableAlgorithms = (controller) => {
        controller.writeAlgorithm = undefined;
        controller.closeAlgorithm = undefined;
        controller.abortAlgorithm = undefined;
        controller.sizeAlgorithm = undefined;
    };

    const writableDesiredSize = (controller) => controller.highWaterMark - controller.queue.size;

    const writableUpdateBackpressure = (stream, backpressure) => {
        const writer = stream.writer;
        if (writer !== null && backpressure !== stream.backpressure) {
            if (backpressure) {
                writer.ready = deferred();
            } else {
                writer.ready.resolve(undefined);
            }
        }
        stream.backpressure = backpressure;
    };

    const writableControllerError = (controller, error) => {
        clearWritableAlgorithms(controller);
        writableStartErroring(controller.stream, error);
    };
    const writableErrorIfNeeded = (controller, error) => {
        if (controller.stream.state === "writable") writableControllerError(controller, error);
    };

    // Starts the next write or the close, unless one is already running.
    const writableAdvance = (controller) => {
        const stream = controller.stream;
        if (!controller.started || stream.inFlightWrite !== null) return;
        if (stream.state === "erroring") {
            writableFinishErroring(stream);
            return;
        }
        if (queueIsEmpty(controller.queue)) return;
        const next = queuePeek(controller.queue);
        if (next === CLOSE) writableProcessClose(controller);
        else writableProcessWrite(controller, next.chunk);
    };

    const writableProcessClose = (controller) => {
        const stream = controller.stream;
        stream.inFlightClose = stream.closeRequest;
        stream.closeRequest = null;
        queueShift(controller.queue);
        const result = controller.closeAlgorithm();
        clearWritableAlgorithms(controller);
        upon(result, () => {
            stream.inFlightClose.resolve(undefined);
            stream.inFlightClose = null;
            if (stream.state === "erroring") {
                // The sink closed in spite of the error, so the error is moot.
                stream.storedError = undefined;
                if (stream.pendingAbort !== null) {
                    stream.pendingAbort.resolve(undefined);
                    stream.pendingAbort = null;
                }
            }
            stream.state = "closed";
            if (stream.writer !== null) stream.writer.closed.resolve(undefined);
        }, (reason) => {
            stream.inFlightClose.reject(reason);
            stream.inFlightClose = null;
            if (stream.pendingAbort !== null) {
                stream.pendingAbort.reject(reason);
                stream.pendingAbort = null;
            }
            writableDealWithRejection(stream, reason);
        });
    };

    const writableProcessWrite = (controller, chunk) => {
        const stream = controller.stream;
        stream.inFlightWrite = queueShift(stream.writeRequests);
        upon(controller.writeAlgorithm(chunk), () => {
            stream.inFlightWrite.resolve(undefined);
            stream.inFlightWrite = null;
            queueShift(controller.queue);
            if (!closeQueuedOrInFlight(stream) && stream.state === "writable") {
                writableUpdateBackpressure(stream, writableDesiredSize(controller) <= 0);
            }
            writableAdvance(controller);
        }, (reason) => {
            if (stream.state === "writable") clearWritableAlgorithms(controller);
            stream.inFlightWrite.reject(reason);
            stream.inFlightWrite = null;
            writableDealWithRejection(stream, reason);
        });
    };

    const setUpWriter = (writer, stream) => {
        if (writableIsLocked(stream)) {
            throw new TypeError("The stream is already locked to a writer");
        }
        writer.stream = stream;
        stream.writer = writer;
        if (stream.state === "writable") {
            const waits = !closeQueuedOrInFlight(stream) && stream.backpressure;
            writer.ready = waits ? deferred() : settledDeferred();
            writer.closed = deferred();
        } else if (stream.state === "erroring") {
            writer.ready = rejectedDeferred(stream.storedError);
            writer.closed = deferred();
        } else if (stream.state === "closed") {
            writer.ready = settledDeferred();
            writer.closed = settledDeferred();
        } else {
            writer.ready = rejectedDeferred(stream.storedError);
            writer.closed = rejectedDeferred(stream.storedError);
        }
    };
    const newWriter = () => ({
        object: null,
        stream: null, closed: null, ready: null,
    });

    const writerRelease = (writer) => {
        const stream = writer.stream;
        const error = new TypeError("The writer was released");
        writer.ready = rejectOrReplace(writer.ready, error);
        writer.closed = rejectOrReplace(writer.closed, error);
        stream.writer = null;
        writer.stream = null;
    };

    const writerWrite = (writer, chunk) => {
        const stream = writer.stream;
        const controller = stream.controller;
        let size = 1;
        // A stream that is no longer writable has dropped its algorithms.
        if (controller.sizeAlgorithm !== undefined) {
            try {
                size = controller.sizeAlgorithm(chunk);
            } catch (e) {
                writableErrorIfNeeded(controller, e);
            }
        }
        // `size` is author code: it may have released the writer.
        if (stream !== writer.stream) return rejectedWith(new TypeError("The writer was released"));
        if (stream.state === "errored") return rejectedWith(stream.storedError);
        if (closeQueuedOrInFlight(stream) || stream.state === "closed") {
            return rejectedWith(new TypeError("The stream is closing or closed and cannot be written to"));
        }
        if (stream.state === "erroring") return rejectedWith(stream.storedError);
        const request = deferred();
        queuePush(stream.writeRequests, request, 0);
        try {
            queuePush(controller.queue, { chunk }, size);
        } catch (e) {
            writableErrorIfNeeded(controller, e);
            return request.promise;
        }
        if (!closeQueuedOrInFlight(stream) && stream.state === "writable") {
            writableUpdateBackpressure(stream, writableDesiredSize(controller) <= 0);
        }
        writableAdvance(controller);
        return request.promise;
    };

    const writerCloseWithErrorPropagation = (writer) => {
        const stream = writer.stream;
        if (closeQueuedOrInFlight(stream) || stream.state === "closed") return resolvedWith(undefined);
        if (stream.state === "errored") return rejectedWith(stream.storedError);
        return writableClose(stream);
    };

    // The controller's `AbortSignal` is made on first use: most sinks never
    // look at it.
    const signalAbort = (controller, reason) => {
        controller.aborted = { reason };
        if (controller.abortController !== null) {
            apply(controllerAbort, controller.abortController, [reason]);
        }
    };

    const setUpWritable = (stream, algorithms, highWaterMark, sizeAlgorithm) => {
        const controller = mint(WritableStreamDefaultController, {
            object: null,
            stream, queue: newQueue(), started: false,
            highWaterMark, sizeAlgorithm,
            writeAlgorithm: algorithms.write, closeAlgorithm: algorithms.close,
            abortAlgorithm: algorithms.abort,
            abortController: null, aborted: null,
        });
        stream.controller = controller;
        writableUpdateBackpressure(stream, writableDesiredSize(controller) <= 0);
        const startResult = algorithms.start(controller);
        upon(resolvedWith(startResult), () => {
            controller.started = true;
            writableAdvance(controller);
        }, (e) => {
            controller.started = true;
            writableDealWithRejection(stream, e);
        });
    };

    // === Piping ===

    const convertPipeOptions = (options) => {
        const dict = dictionary(options, "The pipe options");
        const preventAbort = !!dict.preventAbort;
        const preventCancel = !!dict.preventCancel;
        const preventClose = !!dict.preventClose;
        const signal = dict.signal;
        // The getter is the brand check: anything but an `AbortSignal` throws.
        if (signal !== undefined) apply(abortedGetter, signal, []);
        return { preventAbort, preventCancel, preventClose, signal };
    };

    const pipe = (source, dest, { preventAbort, preventCancel, preventClose, signal }) => {
        const reader = mint(ReadableStreamDefaultReader, newReader());
        setUpReader(reader, source);
        const writer = mint(WritableStreamDefaultWriter, newWriter());
        setUpWriter(writer, dest);
        source.disturbed = true;

        const result = deferred();
        let shuttingDown = false;
        // The last write handed to `dest`: a shutdown waits for it, so no chunk
        // already read is lost.
        let currentWrite = resolvedWith(undefined);

        const waitForWrites = () => {
            const last = currentWrite;
            return react(last, () => (last === currentWrite ? undefined : waitForWrites()), undefined);
        };
        const finalize = (failure) => {
            writerRelease(writer);
            readerRelease(reader);
            if (signal !== undefined) {
                apply(removeEventListener, signal, ["abort", onAbort]);
            }
            if (failure === null) result.resolve(undefined);
            else result.reject(failure.error);
        };
        // `failure` is `{ error }` or `null`, because the error may be undefined.
        const shutdown = (action, failure) => {
            if (shuttingDown) return;
            shuttingDown = true;
            const act = () => {
                if (action === null) {
                    finalize(failure);
                    return;
                }
                upon(action(), () => finalize(failure), (error) => finalize({ error }));
            };
            if (dest.state === "writable" && !closeQueuedOrInFlight(dest)) upon(waitForWrites(), act, act);
            else act();
        };

        const onAbort = () => {
            // Only the signal's own abort counts, not an event a page made up.
            if (!apply(abortedGetter, signal, [])) return;
            const error = apply(reasonGetter, signal, []);
            shutdown(() => {
                const actions = [];
                if (!preventAbort) {
                    define(actions, actions.length, dest.state === "writable"
                        ? writableAbort(dest, error) : resolvedWith(undefined));
                }
                if (!preventCancel) {
                    define(actions, actions.length, source.state === "readable"
                        ? readableCancel(source, error) : resolvedWith(undefined));
                }
                return all(actions);
            }, { error });
        };
        if (signal !== undefined) {
            if (apply(abortedGetter, signal, [])) {
                onAbort();
                return result.promise;
            }
            apply(addEventListener, signal, ["abort", onAbort]);
        }

        const whenErrored = (stream, closed, action) => {
            if (stream.state === "errored") action(stream.storedError);
            else upon(closed, undefined, action);
        };
        whenErrored(source, reader.closed.promise, (error) => {
            shutdown(preventAbort ? null : () => writableAbort(dest, error), { error });
        });
        whenErrored(dest, writer.closed.promise, (error) => {
            shutdown(preventCancel ? null : () => readableCancel(source, error), { error });
        });
        const onSourceClosed = () => {
            shutdown(preventClose ? null : () => writerCloseWithErrorPropagation(writer), null);
        };
        if (source.state === "closed") onSourceClosed();
        else upon(reader.closed.promise, onSourceClosed, undefined);
        if (closeQueuedOrInFlight(dest) || dest.state === "closed") {
            const error = new TypeError("The destination is closing or closed and cannot be piped to");
            shutdown(preventCancel ? null : () => readableCancel(source, error), { error });
        }

        const step = () => {
            if (shuttingDown) return;
            // Backpressure: nothing is read until the destination wants it.
            upon(writer.ready.promise, () => {
                if (shuttingDown) return;
                readerRead(reader, {
                    // A microtask later: a chunk may arrive from inside the
                    // source's own `enqueue()`, which must not run the sink.
                    // It counts as a write from now on, so a shutdown waits.
                    chunk(value) {
                        currentWrite = react(resolvedWith(undefined), () => {
                            // The destination failed and the pipe is over.
                            if (writer.stream === null) return undefined;
                            const written = react(writerWrite(writer, value), undefined, noop);
                            step();
                            return written;
                        }, undefined);
                    },
                    close: noop,
                    error: noop,
                });
            }, undefined);
        };
        step();
        return result.promise;
    };

    // "Get a promise to wait for all", for the at most two actions of an abort.
    const all = (promises) => {
        const d = deferred();
        let left = promises.length;
        if (left === 0) d.resolve(undefined);
        for (let i = 0; i < promises.length; i++) {
            upon(promises[i], () => {
                left--;
                if (left === 0) d.resolve(undefined);
            }, d.reject);
        }
        return d.promise;
    };

    // === The classes ===

    // Runs a promise-returning operation: WebIDL turns whatever it throws, the
    // brand check included, into a rejection.
    const promising = (steps) => {
        try {
            return steps();
        } catch (e) {
            return rejectedWith(e);
        }
    };

    class ReadableStream {
        #record;
        static { brands.ReadableStream = (o) => (#record in o ? o.#record : undefined); }
        constructor(underlyingSource = undefined, strategy = {}) {
            const minted = takeMinted(this);
            if (minted !== null) {
                this.#record = minted;
                return;
            }
            const source = underlyingObject(underlyingSource, "The underlying source");
            const converted = convertStrategy(strategy);
            const cancel = callback(source.cancel, "The underlying source's 'cancel'");
            const pull = callback(source.pull, "The underlying source's 'pull'");
            const start = callback(source.start, "The underlying source's 'start'");
            const type = source.type;
            if (type !== undefined) {
                // `"bytes"` included: a byte stream is not something to imitate
                // with a default one.
                throw new TypeError("Unsupported underlying source type '" + StringCtor(type) + "'");
            }
            const highWaterMark = highWaterMarkOf(converted, 1);
            const stream = newReadable();
            stream.object = this;
            this.#record = stream;
            setUpReadable(stream, {
                start: (c) => (start === undefined ? undefined : apply(start, source, [c.object])),
                pull: () => (pull === undefined
                    ? resolvedWith(undefined)
                    : callForPromise(pull, source, [stream.controller.object])),
                cancel: (reason) => (cancel === undefined
                    ? resolvedWith(undefined) : callForPromise(cancel, source, [reason])),
            }, highWaterMark, sizeAlgorithmOf(converted));
        }
        get locked() { return readableIsLocked(recordOf(this, "ReadableStream")); }
        cancel(reason = undefined) {
            return promising(() => {
                const stream = recordOf(this, "ReadableStream");
                if (readableIsLocked(stream)) {
                    throw new TypeError("Cannot cancel a stream that is locked to a reader");
                }
                return readableCancel(stream, reason);
            });
        }
        getReader(options = {}) {
            const stream = recordOf(this, "ReadableStream");
            const mode = dictionary(options, "The reader options").mode;
            if (mode !== undefined) {
                throw new TypeError("Unsupported reader mode '" + StringCtor(mode) + "'");
            }
            const reader = mint(ReadableStreamDefaultReader, newReader());
            setUpReader(reader, stream);
            return reader.object;
        }
        pipeThrough(transform, options = {}) {
            const source = recordOf(this, "ReadableStream");
            if (arguments.length < 1) {
                throw new TypeError("Failed to execute 'pipeThrough' on 'ReadableStream': 1 argument required");
            }
            const pair = dictionary(transform, "The transform");
            const readable = pair.readable;
            recordOf(readable, "ReadableStream");
            const dest = recordOf(pair.writable, "WritableStream");
            const converted = convertPipeOptions(options);
            if (readableIsLocked(source)) throw new TypeError("The stream is already locked to a reader");
            if (writableIsLocked(dest)) throw new TypeError("The writable side is already locked to a writer");
            markHandled(pipe(source, dest, converted));
            return readable;
        }
        pipeTo(destination, options = {}) {
            return promising(() => {
                const source = recordOf(this, "ReadableStream");
                if (arguments.length < 1) {
                    throw new TypeError("Failed to execute 'pipeTo' on 'ReadableStream': 1 argument required");
                }
                const dest = recordOf(destination, "WritableStream");
                const converted = convertPipeOptions(options);
                if (readableIsLocked(source)) throw new TypeError("The stream is already locked to a reader");
                if (writableIsLocked(dest)) throw new TypeError("The destination is already locked to a writer");
                return pipe(source, dest, converted);
            });
        }
    }

    class ReadableStreamDefaultReader {
        #record;
        static { brands.ReadableStreamDefaultReader = (o) => (#record in o ? o.#record : undefined); }
        constructor(stream) {
            const minted = takeMinted(this);
            if (minted !== null) {
                this.#record = minted;
                return;
            }
            const target = recordOf(stream, "ReadableStream");
            const reader = newReader();
            setUpReader(reader, target);
            reader.object = this;
            this.#record = reader;
        }
        get closed() {
            return promising(() => recordOf(this, "ReadableStreamDefaultReader").closed.promise);
        }
        cancel(reason = undefined) {
            return promising(() => {
                const reader = recordOf(this, "ReadableStreamDefaultReader");
                if (reader.stream === null) throw new TypeError("The reader was released");
                return readableCancel(reader.stream, reason);
            });
        }
        read() {
            return promising(() => {
                const reader = recordOf(this, "ReadableStreamDefaultReader");
                if (reader.stream === null) throw new TypeError("The reader was released");
                const result = deferred();
                readerRead(reader, {
                    chunk: (value) => result.resolve({ value, done: false }),
                    close: () => result.resolve({ value: undefined, done: true }),
                    error: result.reject,
                });
                return result.promise;
            });
        }
        releaseLock() {
            const reader = recordOf(this, "ReadableStreamDefaultReader");
            if (reader.stream !== null) readerRelease(reader);
        }
    }

    class ReadableStreamDefaultController {
        #record;
        static { brands.ReadableStreamDefaultController = (o) => (#record in o ? o.#record : undefined); }
        constructor() {
            const minted = takeMinted(this);
            if (minted === null) throw new TypeError("Illegal constructor");
            this.#record = minted;
        }
        get desiredSize() {
            return readableDesiredSize(recordOf(this, "ReadableStreamDefaultController"));
        }
        close() {
            const controller = recordOf(this, "ReadableStreamDefaultController");
            if (!readableCanCloseOrEnqueue(controller)) {
                throw new TypeError("The stream is not in a state that permits close");
            }
            readableControllerClose(controller);
        }
        enqueue(chunk = undefined) {
            const controller = recordOf(this, "ReadableStreamDefaultController");
            if (!readableCanCloseOrEnqueue(controller)) {
                throw new TypeError("The stream is not in a state that permits enqueue");
            }
            readableControllerEnqueue(controller, chunk);
        }
        error(e = undefined) {
            readableControllerError(recordOf(this, "ReadableStreamDefaultController"), e);
        }
    }

    class WritableStream {
        #record;
        static { brands.WritableStream = (o) => (#record in o ? o.#record : undefined); }
        constructor(underlyingSink = undefined, strategy = {}) {
            const minted = takeMinted(this);
            if (minted !== null) {
                this.#record = minted;
                return;
            }
            const sink = underlyingObject(underlyingSink, "The underlying sink");
            const converted = convertStrategy(strategy);
            const abort = callback(sink.abort, "The underlying sink's 'abort'");
            const close = callback(sink.close, "The underlying sink's 'close'");
            const start = callback(sink.start, "The underlying sink's 'start'");
            if (sink.type !== undefined) throw new RangeError("Invalid underlying sink type");
            const write = callback(sink.write, "The underlying sink's 'write'");
            const highWaterMark = highWaterMarkOf(converted, 1);
            const stream = newWritable();
            stream.object = this;
            this.#record = stream;
            setUpWritable(stream, {
                start: (c) => (start === undefined ? undefined : apply(start, sink, [c.object])),
                write: (chunk) => (write === undefined
                    ? resolvedWith(undefined)
                    : callForPromise(write, sink, [chunk, stream.controller.object])),
                close: () => (close === undefined
                    ? resolvedWith(undefined) : callForPromise(close, sink, [])),
                abort: (reason) => (abort === undefined
                    ? resolvedWith(undefined) : callForPromise(abort, sink, [reason])),
            }, highWaterMark, sizeAlgorithmOf(converted));
        }
        get locked() { return writableIsLocked(recordOf(this, "WritableStream")); }
        abort(reason = undefined) {
            return promising(() => {
                const stream = recordOf(this, "WritableStream");
                if (writableIsLocked(stream)) {
                    throw new TypeError("Cannot abort a stream that is locked to a writer");
                }
                return writableAbort(stream, reason);
            });
        }
        close() {
            return promising(() => {
                const stream = recordOf(this, "WritableStream");
                if (writableIsLocked(stream)) {
                    throw new TypeError("Cannot close a stream that is locked to a writer");
                }
                if (closeQueuedOrInFlight(stream)) throw new TypeError("The stream is already closing");
                return writableClose(stream);
            });
        }
        getWriter() {
            const stream = recordOf(this, "WritableStream");
            const writer = mint(WritableStreamDefaultWriter, newWriter());
            setUpWriter(writer, stream);
            return writer.object;
        }
    }

    class WritableStreamDefaultWriter {
        #record;
        static { brands.WritableStreamDefaultWriter = (o) => (#record in o ? o.#record : undefined); }
        constructor(stream) {
            const minted = takeMinted(this);
            if (minted !== null) {
                this.#record = minted;
                return;
            }
            const target = recordOf(stream, "WritableStream");
            const writer = newWriter();
            setUpWriter(writer, target);
            writer.object = this;
            this.#record = writer;
        }
        get closed() {
            return promising(() => recordOf(this, "WritableStreamDefaultWriter").closed.promise);
        }
        get desiredSize() {
            const writer = recordOf(this, "WritableStreamDefaultWriter");
            const stream = writer.stream;
            if (stream === null) throw new TypeError("The writer was released");
            if (stream.state === "errored" || stream.state === "erroring") return null;
            if (stream.state === "closed") return 0;
            return writableDesiredSize(stream.controller);
        }
        get ready() {
            return promising(() => recordOf(this, "WritableStreamDefaultWriter").ready.promise);
        }
        abort(reason = undefined) {
            return promising(() => {
                const writer = recordOf(this, "WritableStreamDefaultWriter");
                if (writer.stream === null) throw new TypeError("The writer was released");
                return writableAbort(writer.stream, reason);
            });
        }
        close() {
            return promising(() => {
                const writer = recordOf(this, "WritableStreamDefaultWriter");
                if (writer.stream === null) throw new TypeError("The writer was released");
                if (closeQueuedOrInFlight(writer.stream)) throw new TypeError("The stream is already closing");
                return writableClose(writer.stream);
            });
        }
        releaseLock() {
            const writer = recordOf(this, "WritableStreamDefaultWriter");
            if (writer.stream !== null) writerRelease(writer);
        }
        write(chunk = undefined) {
            return promising(() => {
                const writer = recordOf(this, "WritableStreamDefaultWriter");
                if (writer.stream === null) throw new TypeError("The writer was released");
                return writerWrite(writer, chunk);
            });
        }
    }

    class WritableStreamDefaultController {
        #record;
        static { brands.WritableStreamDefaultController = (o) => (#record in o ? o.#record : undefined); }
        constructor() {
            const minted = takeMinted(this);
            if (minted === null) throw new TypeError("Illegal constructor");
            this.#record = minted;
        }
        get signal() {
            const controller = recordOf(this, "WritableStreamDefaultController");
            if (controller.abortController === null) {
                controller.abortController = new AbortController();
                if (controller.aborted !== null) {
                    apply(controllerAbort, controller.abortController, [controller.aborted.reason]);
                }
            }
            return apply(signalGetter, controller.abortController, []);
        }
        error(e = undefined) {
            const controller = recordOf(this, "WritableStreamDefaultController");
            if (controller.stream.state === "writable") writableControllerError(controller, e);
        }
    }

    [
        ReadableStream, ReadableStreamDefaultReader, ReadableStreamDefaultController,
        WritableStream, WritableStreamDefaultWriter, WritableStreamDefaultController,
    ].forEach(expose);

    // A stream of the engine's own that yields one chunk, asked for on the
    // first read: `take()` returns a promise of it (`undefined` for no chunk),
    // `drop()` runs when the stream is cancelled instead.
    const oneChunkStream = (take, drop) => {
        const stream = mint(ReadableStream, newReadable());
        setUpReadable(stream, {
            start: noop,
            pull: () => react(take(), (chunk) => {
                if (chunk !== undefined) readableControllerEnqueue(stream.controller, chunk);
                readableControllerClose(stream.controller);
            }, undefined),
            cancel: () => {
                drop();
                return resolvedWith(undefined);
            },
        }, 0, () => 1);
        return stream.object;
    };

    const isReadableStream = (object) => brands.ReadableStream(object) !== undefined;

    return { oneChunkStream, isReadableStream };
})
