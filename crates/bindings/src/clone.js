// Structured clone (HTML "safe passing of structured data"): one walk behind
// `structuredClone`, `postMessage`, `history.state` and the user timing
// `detail` (ADR-0049). Evaluated in a realm the first time it clones anything;
// the function it yields takes the pristine built-ins `bootstrap.js` captured
// before the page ran. The page may have replaced any global since, so nothing
// here may reach for one.
((primordials) => {
    "use strict";

    const {
        native, global, scriptedInterfaces, viewCtors, errorCtorByName, isDomException, DOMException,
        MapCtor, mapGet, mapSet, mapHas, mapForEach, SetCtor, setAdd, setHas, setForEach,
        ObjectCtor, ObjectProto, ArrayProto, getPrototypeOf, objectKeys, defineProp,
        getOwnPropDesc, hasOwn, arrayIsArray, arrayFrom, jsonStringify, jsonParse,
        DateCtor, dateGetTime, RegExpCtor, reSourceGet, reFlagsGet, ErrorCtor, errorStackGet,
        NumberCtor, BigIntCtor, StringCtor, boolValueOf, numValueOf, strValueOf, bigintValueOf,
        ArrayBufferCtor, abSlice, abResize, abTransfer, abByteLengthGet, abMaxByteLengthGet,
        abResizableGet, abDetachedGet, abImmutableGet, dvBufferGet, dvByteOffsetGet, dvByteLengthGet,
        Uint8ArrayCtor, taBufferGet, taByteOffsetGet, taLengthGet, taKeys, taSet,
    } = primordials;
    const { TypeError } = errorCtorByName;

    // `encode` turns a value into a *tree*: a plain object or array of plain
    // values stands for itself, and everything else is a node `{$: [tag, …]}`.
    // `decode` turns the tree back, in place. A tree without a single node is
    // its own clone, so ordinary data skips the second walk altogether.
    //
    // Between realms the tree travels as JSON text, and what JSON has no word
    // for (`undefined`, `NaN`, `-0`, a `BigInt`) becomes a node as well. Bytes
    // and platform objects travel beside the text, by index. Inside one realm
    // (`s.local`) nothing is turned into text.
    //
    // Both walks number the objects they enter in the same order, which is what
    // a node of a repeated or cyclic reference counts on.
    //
    // Neither recurses: a linked list is an ordinary value, and a few hundred
    // links of one would be the end of the stack. The containers a walk is
    // inside are a chain of frames instead, kept and reused from one container
    // to the next at the same depth. `beginEncode` and `beginDecode` deal with
    // one value: they return what became of it, or `OPEN` when it is a
    // container and its frame has just become the innermost.
    const TAG = "$";
    const cloneError = (what) =>
        new DOMException(what + " could not be cloned.", "DataCloneError");
    // Defines rather than assigns when the name means something on the fresh
    // object already: `out["__proto__"] = v` would set its prototype.
    const put = (out, key, value) => {
        if (key in out) {
            defineProp(out, key, { value, writable: true, enumerable: true, configurable: true });
        } else {
            out[key] = value;
        }
    };
    // What an object *is* rather than what its prototype says: the engine's
    // class number of a sample of each kind.
    const kindByClass = new MapCtor();
    const sample = (kind, object) => { mapSet.call(kindByClass, native.classId(object), kind); };
    const bufferClass = native.classId(new ArrayBufferCtor(0));
    mapSet.call(kindByClass, bufferClass, "buffer");
    sample("object", {});
    sample("map", new MapCtor());
    sample("set", new SetCtor());
    sample("date", new DateCtor(0));
    sample("regexp", /./);
    sample("error", new ErrorCtor());
    sample("boolean", ObjectCtor(true));
    sample("number", ObjectCtor(0));
    sample("string", ObjectCtor(""));
    sample("bigint", ObjectCtor(0n));
    for (const name in viewCtors) sample(name, new viewCtors[name](new ArrayBufferCtor(0)));

    const node = (s, payload) => { s.nodes = true; return { $: payload }; };
    const OPEN = { __proto__: null };
    // Makes a frame the innermost one. Its members are `from[i]`, or
    // `from[keys[i]]` when there are keys, for every `i` from here to `end`. The
    // first of them may have been read already, and is `next` if so: reading it
    // twice would run a getter twice.
    const push = (walk, kind, from, keys, i, end, out, payload, next) => {
        const outer = walk.frame;
        let f = outer.inner;
        if (f === null) {
            f = {
                outer, inner: null, kind, from, keys, i, end, out, payload, next, key: null,
            };
            outer.inner = f;
        } else {
            f.kind = kind; f.from = from; f.keys = keys; f.i = i; f.end = end;
            f.out = out; f.payload = payload; f.next = next;
        }
        walk.frame = f;
        return OPEN;
    };
    // Below the outermost container: never a container itself.
    const bottom = () => ({ outer: null, inner: null, kind: null });

    // An object, or an array when there are no keys. Most contain nothing but
    // primitives and are done here and now; a frame is for the rest of one that
    // turns out not to.
    const openPlain = (s, value, keys, end, out) => {
        for (let i = 0; i < end; i++) {
            const key = keys === null ? i : keys[i];
            const v = value[key];
            const t = typeof v;
            let e = v;
            // Neither a string, nor a boolean, nor a positive finite number.
            if (t !== "string" && t !== "boolean" && !(t === "number" && v > 0 && v < Infinity)) {
                // A getter that ran before this one may have removed the property.
                if (v === undefined && keys !== null && !hasOwn.call(value, key)) continue;
                if (t === "object" && v !== null) {
                    return push(s, keys === null ? "array" : "object", value, keys, i, end, out, null, v);
                }
                e = v === null ? null : encodePrimitive(s, v);
            }
            if (key in out) put(out, key, e); else out[key] = e;
        }
        return keys !== null && TAG in out ? node(s, ["object", out]) : out;
    };
    const openArray = (s, value) => {
        const { length } = value;
        const keys = objectKeys(value);
        // Index keys come first and ascending, so this says there are no holes
        // and no named properties.
        if (keys.length === length && (length === 0 || keys[length - 1] === StringCtor(length - 1))) {
            return openPlain(s, value, null, length, []);
        }
        const out = [];
        return push(s, "sparse", value, keys, 0, keys.length, out, ["array", length, out], undefined);
    };
    // A list of our own making, encoded in place.
    const openList = (s, list, payload) =>
        push(s, "list", list, null, 0, list.length, list, payload, undefined);
    const encodeBuffer = (s, value) => {
        const max = abResizableGet.call(value) ? abMaxByteLengthGet.call(value) : null;
        const index = s.buffers.length;
        if (s.transfer !== null && mapHas.call(s.transfer, value)) {
            // Filled in once the whole value is known to be cloneable.
            mapSet.call(s.transfer, value, index);
            s.buffers[index] = null;
        } else {
            if (abDetachedGet.call(value)) throw cloneError("A detached ArrayBuffer");
            s.buffers[index] = abSlice.call(value, 0);
        }
        return node(s, ["buffer", index, max]);
    };
    // Whether a view over a resizable buffer follows its length. Nothing says
    // so directly, so the buffer is resized by one element and back; no script
    // runs in between, and the bytes a shrink drops are put back.
    const tracksLength = (view, buffer, lengthGet, step) => {
        if (!abResizableGet.call(buffer)) return false;
        const size = abByteLengthGet.call(buffer);
        const before = lengthGet.call(view);
        const grows = size + step <= abMaxByteLengthGet.call(buffer);
        if (!grows && size < step) return false;
        const other = grows ? size + step : size - step;
        const tail = grows ? null : abSlice.call(buffer, other);
        abResize.call(buffer, other);
        let after;
        // A view of fixed length no longer fits a shrunken buffer.
        try { after = lengthGet.call(view); } catch (e) { after = 0; }
        abResize.call(buffer, size);
        if (tail !== null) taSet.call(new Uint8ArrayCtor(buffer, other), new Uint8ArrayCtor(tail));
        return after === before + (grows ? 1 : -1) * (lengthGet === taLengthGet ? 1 : step);
    };
    const encodeView = (s, value, name) => {
        const isDataView = name === "DataView";
        const lengthGet = isDataView ? dvByteLengthGet : taLengthGet;
        const buffer = (isDataView ? dvBufferGet : taBufferGet).call(value);
        let offset, length;
        try {
            // Both throw for a view its buffer no longer covers.
            if (!isDataView) taKeys.call(value);
            length = lengthGet.call(value);
            offset = (isDataView ? dvByteOffsetGet : taByteOffsetGet).call(value);
        } catch (e) {
            throw cloneError("A view outside the bounds of its ArrayBuffer");
        }
        if (native.classId(buffer) !== bufferClass) throw cloneError("A SharedArrayBuffer");
        const step = isDataView ? 1 : viewCtors[name].BYTES_PER_ELEMENT;
        if (tracksLength(value, buffer, lengthGet, step)) length = null;
        // Never `OPEN`: a buffer contains nothing to walk.
        return node(s, ["view", name, beginEncode(s, buffer), offset, length]);
    };
    // Own when somebody assigned to it; else the engine's record of where the
    // error was made.
    const stackOf = (value) => {
        const desc = getOwnPropDesc(value, "stack");
        const stack = desc !== undefined && "value" in desc ? desc.value : errorStackGet.call(value);
        return typeof stack === "string" ? stack : null;
    };
    const encodeError = (s, value) => {
        if (isDomException(value)) {
            return node(s, ["exception", StringCtor(value.message), StringCtor(value.name), stackOf(value)]);
        }
        const name = StringCtor(value.name);
        const message = getOwnPropDesc(value, "message");
        const payload = [
            "error",
            hasOwn.call(errorCtorByName, name) ? name : "Error",
            message !== undefined && "value" in message ? `${message.value}` : null,
            stackOf(value),
        ];
        if (!hasOwn.call(value, "cause")) return node(s, payload);
        return openList(s, [value.cause], payload);
    };
    const encodePrimitive = (s, value) => {
        switch (typeof value) {
            case "string":
            case "boolean":
                return value;
            case "number":
                // Finite and not `-0`: JSON has a word for it.
                if (s.local || (value - value === 0 && (value !== 0 || 1 / value > 0))) return value;
                return node(s, ["number", value === 0 ? "-0" : StringCtor(value)]);
            case "undefined":
                return s.local ? value : node(s, ["undefined"]);
            case "bigint":
                return s.local ? value : node(s, ["bigint", StringCtor(value)]);
            default:
                throw cloneError("A " + typeof value);
        }
    };
    const beginEncode = (s, value) => {
        if (typeof value !== "object") return encodePrimitive(s, value);
        if (value === null) return null;
        const seen = mapGet.call(s.seen, value);
        if (seen !== undefined) return node(s, ["ref", seen]);
        mapSet.call(s.seen, value, s.count++);
        const proto = getPrototypeOf(value);
        if (proto === ObjectProto || proto === null) {
            const keys = objectKeys(value);
            return openPlain(s, value, keys, keys.length, {});
        }
        if (arrayIsArray(value)) return openArray(s, value);
        const kind = mapGet.call(kindByClass, native.classId(value));
        switch (kind) {
            case "object": {
                if (value === global) throw cloneError("The global object");
                // An instance of a class of the page's own is ordinary data: its
                // own properties travel, its prototype does not.
                for (let p = proto; p !== null; p = getPrototypeOf(p)) {
                    if (setHas.call(scriptedInterfaces, p)) throw cloneError("This object");
                }
                const keys = objectKeys(value);
                return openPlain(s, value, keys, keys.length, {});
            }
            case "map": {
                const list = [];
                mapForEach.call(value, (v, k) => { put(list, list.length, k); put(list, list.length, v); });
                return openList(s, list, ["map"]);
            }
            case "set": {
                const list = [];
                setForEach.call(value, (v) => { put(list, list.length, v); });
                return openList(s, list, ["set"]);
            }
            case "date": return node(s, ["date", encodePrimitive(s, dateGetTime.call(value))]);
            case "regexp": return node(s, ["regexp", reSourceGet.call(value), reFlagsGet.call(value)]);
            case "boolean": return node(s, ["boxed", boolValueOf.call(value)]);
            case "number": return node(s, ["boxed", encodePrimitive(s, numValueOf.call(value))]);
            case "string": return node(s, ["boxed", strValueOf.call(value)]);
            case "bigint": return node(s, ["boxed", encodePrimitive(s, bigintValueOf.call(value))]);
            case "error": return encodeError(s, value);
            case "buffer": return encodeBuffer(s, value);
            case undefined:
                if (!native.isSerializable(value)) throw cloneError("This object");
                s.hosts[s.hosts.length] = value;
                return node(s, ["host", s.hosts.length - 1]);
            default: return encodeView(s, value, kind);
        }
    };
    // What a container became, once everything in it is encoded.
    const closeEncode = (s, f) => {
        const { kind, out, payload } = f;
        switch (kind) {
            case "object": return TAG in out ? node(s, ["object", out]) : out;
            case "array": return out;
            case "sparse": return node(s, payload);
            // The list goes last, behind however many members its kind has.
            case "list": put(payload, payload.length, out); return node(s, payload);
        }
    };
    const store = (f, key, e) => {
        const { kind, out } = f;
        if (kind === "list") {
            out[key] = e;
        } else if (kind === "sparse") {
            put(out, out.length, key);
            put(out, out.length, e);
        } else if (key in out) {
            put(out, key, e);
        } else {
            out[key] = e;
        }
    };
    const encode = (s, value) => {
        const outermost = s.frame;
        let e = beginEncode(s, value);
        while (s.frame !== outermost) {
            const f = s.frame;
            const { kind, from, keys, end, out } = f;
            const isPlain = kind === "object" || kind === "array";
            e = undefined;
            for (let i = f.i, v = f.next; i < end; i++, v = undefined) {
                const key = keys === null ? i : keys[i];
                if (v === undefined) {
                    v = from[key];
                    if (v === undefined && keys !== null && !hasOwn.call(from, key)) continue;
                }
                e = typeof v === "string" ? v : beginEncode(s, v);
                if (e === OPEN) {
                    f.i = i + 1;
                    f.key = key;
                    f.next = undefined;
                    break;
                }
                if (isPlain && !(key in out)) out[key] = e; else store(f, key, e);
            }
            if (e === OPEN) continue;
            e = closeEncode(s, f);
            s.frame = f.outer;
            if (s.frame !== outermost) store(s.frame, s.frame.key, e);
        }
        return e;
    };

    const enter = (d, object) => { d.objects[d.objects.length] = object; return object; };
    // Its own data properties, all of them, so an assignment writes to them and
    // does nothing else.
    const openTree = (d, kind, tree, out) => {
        const keys = arrayIsArray(tree) ? null : objectKeys(tree);
        const end = (keys === null ? tree : keys).length;
        if (kind !== "tree") return push(d, kind, tree, keys, 0, end, out, null, undefined);
        // As in `openPlain`: nothing but primitives needs nothing done.
        for (let i = 0; i < end; i++) {
            const v = tree[keys === null ? i : keys[i]];
            if (typeof v === "object" && v !== null) {
                return push(d, kind, tree, keys, i, end, out, null, undefined);
            }
        }
        return out;
    };
    const decodeBuffer = (d, index, max) => {
        const bytes = d.buffers[index];
        if (max === null || abResizableGet.call(bytes)) return enter(d, bytes);
        const out = new ArrayBufferCtor(abByteLengthGet.call(bytes), { maxByteLength: max });
        taSet.call(new Uint8ArrayCtor(out), new Uint8ArrayCtor(bytes));
        return enter(d, out);
    };
    const defineHidden = (out, key, value) =>
        defineProp(out, key, { value, writable: true, enumerable: false, configurable: true });
    // The stack it was cloned with, or none. Not the one it has just been given
    // for being made here, which names this file.
    const withStack = (d, out, stack) => {
        defineHidden(out, "stack", stack === null ? undefined : stack);
        return enter(d, out);
    };
    const beginDecode = (d, tree) => {
        if (typeof tree !== "object" || tree === null) return tree;
        if (arrayIsArray(tree) || !hasOwn.call(tree, TAG)) {
            return openTree(d, "tree", tree, enter(d, tree));
        }
        const payload = tree[TAG];
        const tag = payload[0], a = payload[1], b = payload[2], c = payload[3], e = payload[4];
        switch (tag) {
            case "undefined": return undefined;
            case "number": return NumberCtor(a);
            case "bigint": return BigIntCtor(a);
            case "ref": return d.objects[a];
            case "object": return openTree(d, "tree", a, enter(d, a));
            case "array": {
                const out = enter(d, []);
                out.length = a;
                return openTree(d, "array", b, out);
            }
            case "map": return openTree(d, "map", a, enter(d, new MapCtor()));
            case "set": return openTree(d, "set", a, enter(d, new SetCtor()));
            // Neither of these two holds a container: only a primitive.
            case "date": return enter(d, new DateCtor(beginDecode(d, a)));
            case "boxed": return enter(d, ObjectCtor(beginDecode(d, a)));
            case "regexp": return enter(d, new RegExpCtor(a, b));
            case "buffer": return decodeBuffer(d, a, b);
            case "host": return enter(d, d.hosts[a]);
            case "view": {
                // Numbered before its buffer, as `encode` numbered it.
                const at = d.objects.length;
                enter(d, null);
                const buffer = beginDecode(d, b);
                return d.objects[at] = e === null
                    ? new viewCtors[a](buffer, c) : new viewCtors[a](buffer, c, e);
            }
            case "exception": return withStack(d, new DOMException(a, b), c);
            case "error": {
                const Ctor = errorCtorByName[a];
                const out = withStack(d, b === null ? new Ctor() : new Ctor(b), c);
                return payload.length === 5 ? openTree(d, "error", e, out) : out;
            }
        }
    };
    // Fills a container with what its tree's members turned into.
    const closeDecode = ({ kind, from, out }) => {
        switch (kind) {
            case "tree": break;
            case "array":
                for (let i = 0; i < from.length; i += 2) put(out, from[i], from[i + 1]);
                break;
            case "map":
                for (let i = 0; i < from.length; i += 2) mapSet.call(out, from[i], from[i + 1]);
                break;
            case "set":
                for (let i = 0; i < from.length; i++) setAdd.call(out, from[i]);
                break;
            case "error":
                defineHidden(out, "cause", from[0]);
                break;
        }
        return out;
    };
    const decode = (d, tree) => {
        const outermost = d.frame;
        let value = beginDecode(d, tree);
        while (d.frame !== outermost) {
            const f = d.frame;
            const { from, keys, end } = f;
            value = undefined;
            for (let i = f.i; i < end; i++) {
                const key = keys === null ? i : keys[i];
                const v = from[key];
                if (typeof v !== "object" || v === null) continue;
                value = beginDecode(d, v);
                if (value === OPEN) {
                    f.i = i + 1;
                    f.key = key;
                    break;
                }
                from[key] = value;
            }
            if (value === OPEN) continue;
            value = closeDecode(f);
            d.frame = f.outer;
            if (d.frame !== outermost) d.frame.from[d.frame.key] = value;
        }
        return value;
    };

    // The `transfer` member or argument: WebIDL's `sequence<object>`, then the
    // checks HTML makes before it serializes anything. Only an `ArrayBuffer` is
    // transferable here.
    const transferList = (list) => {
        if (list === undefined) return null;
        const isObject = (v) => v !== null && (typeof v === "object" || typeof v === "function");
        if (!isObject(list) || typeof list[Symbol.iterator] !== "function") {
            throw new TypeError("transfer is not a sequence");
        }
        const items = arrayFrom(list);
        if (items.length === 0) return null;
        const out = new MapCtor();
        for (let i = 0; i < items.length; i++) {
            if (!isObject(items[i])) throw new TypeError("transfer: an item is not an object");
        }
        for (let i = 0; i < items.length; i++) {
            if (native.classId(items[i]) !== bufferClass) {
                throw new DOMException("An item of the transfer list is not transferable.", "DataCloneError");
            }
            if (mapHas.call(out, items[i])) {
                throw new DOMException("The transfer list names an object twice.", "DataCloneError");
            }
            mapSet.call(out, items[i], null);
        }
        return out;
    };
    // Encodes `value`, then checks that everything the list names can be given
    // up. No script runs between that and the giving up, so either all of it
    // goes or, for a value that cannot be cloned, none.
    const encodeWithTransfer = (value, transfer, local) => {
        const s = {
            local, nodes: false, seen: new MapCtor(), count: 0, frame: bottom(),
            buffers: [], hosts: [], transfer: transferList(transfer), tree: undefined,
        };
        s.tree = encode(s, value);
        if (s.transfer !== null) {
            mapForEach.call(s.transfer, (index, buffer) => {
                if (abDetachedGet.call(buffer)) throw cloneError("A detached ArrayBuffer");
                if (abImmutableGet.call(buffer)) throw cloneError("An immutable ArrayBuffer");
            });
        }
        return s;
    };
    const cloneLocally = (value, transfer) => {
        const s = encodeWithTransfer(value, transfer, true);
        const { tree, nodes, buffers, hosts } = s;
        if (s.transfer !== null) {
            mapForEach.call(s.transfer, (index, buffer) => {
                const moved = abTransfer.call(buffer);
                if (index !== null) buffers[index] = moved;
            });
        }
        if (!nodes) return tree;
        return decode({
            objects: [], frame: bottom(), buffers,
            hosts: hosts.length === 0 ? hosts : native.cloneHosts(hosts),
        }, tree);
    };
    // A page may have given arrays or objects a `toJSON`, which
    // `JSON.stringify` would call. Everything in the tree then says for itself
    // that it has none.
    const hideToJson = (tree) => {
        const containers = new SetCtor();
        const visit = (v) => {
            if (typeof v === "object" && v !== null) setAdd.call(containers, v);
        };
        visit(tree);
        // A set's walk comes to what is added on the way.
        setForEach.call(containers, (v) => {
            const keys = objectKeys(v);
            for (let i = 0; i < keys.length; i++) visit(v[keys[i]]);
            if (!hasOwn.call(v, "toJSON")) defineHidden(v, "toJSON", undefined);
        });
    };
    // For Rust, which keeps the result until some realm asks for the value
    // back: the text alone when it says everything, else with the bytes and the
    // platform objects its nodes name (`null` when it has none) and the buffers
    // the sender is giving up. Those are still whole. Rust copies them, and
    // calls `detach` once it knows that the message is going out.
    const serialize = (value, transfer) => {
        const s = encodeWithTransfer(value, transfer, false);
        const { tree, nodes, buffers, hosts } = s;
        if ("toJSON" in ArrayProto) hideToJson(tree);
        const text = jsonStringify(tree);
        if (s.transfer === null) return nodes ? [text, buffers, hosts, null] : text;
        const given = [];
        mapForEach.call(s.transfer, (index, buffer) => {
            if (index !== null) buffers[index] = buffer;
            put(given, given.length, buffer);
        });
        return [text, nodes ? buffers : null, hosts, given];
    };
    const detach = (given) => {
        for (let i = 0; i < given.length; i++) abTransfer.call(given[i]);
    };
    const deserialize = (text, buffers, hosts) =>
        decode({ objects: [], frame: bottom(), buffers, hosts }, jsonParse(text));

    return { cloneLocally, serialize, detach, deserialize };
})
