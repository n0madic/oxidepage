// Realm bootstrap, evaluated once at install time. Returns an object of
// helper functions the Rust side keeps private references to — nothing here
// is reachable from page script except the globals installed explicitly
// (DOMException, queueMicrotask).
//
// `native` is what the script itself needs from Rust while it runs, and `kin`
// what an earlier window of this runtime returned as such, if there is one: see
// `install_bootstrap`.
((native, kin) => {
    "use strict";

    // === Pristine built-in references ===
    // Capture the built-ins the engine's bookkeeping (wrapper cache, collection
    // / style proxies, header normalization) relies on, so page script that
    // later reassigns e.g. `Map.prototype.set`, `WeakRef.prototype.deref`, or
    // `Reflect.get` cannot hijack that bookkeeping. Called as `fn.call(recv, …)`.
    const MapCtor = Map;
    const mapGet = Map.prototype.get;
    const mapSet = Map.prototype.set;
    const mapHas = Map.prototype.has;
    const mapDelete = Map.prototype.delete;
    const WeakRefCtor = WeakRef;
    const weakRefDeref = WeakRef.prototype.deref;
    const WeakMapCtor = WeakMap;
    const weakMapGet = WeakMap.prototype.get;
    const weakMapSet = WeakMap.prototype.set;
    const weakSetAdd = WeakSet.prototype.add;
    const weakSetHas = WeakSet.prototype.has;
    const weakSetDelete = WeakSet.prototype.delete;
    const promiseThen = Promise.prototype.then;
    const reflectGet = Reflect.get;
    const reflectSet = Reflect.set;
    const reflectHas = Reflect.has;
    const reflectOwnKeys = Reflect.ownKeys;
    const reflectGetOwnPropertyDescriptor = Reflect.getOwnPropertyDescriptor;
    const reflectDefineProperty = Reflect.defineProperty;
    const reflectDeleteProperty = Reflect.deleteProperty;
    const reflectConstruct = Reflect.construct;
    const arrayIsArray = Array.isArray;
    const arrayFrom = Array.from;
    const arrayMap = Array.prototype.map;
    const objectEntries = Object.entries;
    const objectFreeze = Object.freeze;
    const objectIsExtensible = Object.isExtensible;

    // Pristine `JSON`, captured before page script runs. `history.state` is
    // serialized so it can be materialized separately in each world (ADR-0033
    // D3/D5); a page that replaces `JSON.stringify` must not be able to see —
    // or corrupt — that round trip.
    const Uint8ArrayCtor = Uint8Array;
    const jsonStringify = JSON.stringify;
    const jsonParse = JSON.parse;

    // Extra pristine references for `structuredClone` (page script may later
    // reassign any of these globals or their prototype methods).
    const ObjectCtor = Object;
    const ObjectProto = Object.prototype;
    const getPrototypeOf = Object.getPrototypeOf;
    const objectCreate = Object.create;
    const objectSetPrototypeOf = Object.setPrototypeOf;
    const objectKeys = Object.keys;
    const defineProp = Object.defineProperty;
    const getOwnPropDesc = Object.getOwnPropertyDescriptor;
    const hasOwn = Object.prototype.hasOwnProperty;
    const ArrayProto = Array.prototype;

    const SetCtor = Set;
    const setAdd = Set.prototype.add;
    const setHas = Set.prototype.has;
    const setForEach = Set.prototype.forEach;
    const mapForEach = Map.prototype.forEach;
    const DateCtor = Date;
    const dateGetTime = Date.prototype.getTime;
    const RegExpCtor = RegExp;
    const reSourceGet = getOwnPropDesc(RegExp.prototype, "source").get;
    const reFlagsGet = getOwnPropDesc(RegExp.prototype, "flags").get;
    const ArrayBufferCtor = ArrayBuffer;
    const abSlice = ArrayBuffer.prototype.slice;
    const abIsView = ArrayBuffer.isView;
    const abResize = ArrayBuffer.prototype.resize;
    const abTransfer = ArrayBuffer.prototype.transfer;
    const abByteLengthGet = getOwnPropDesc(ArrayBuffer.prototype, "byteLength").get;
    const abMaxByteLengthGet = getOwnPropDesc(ArrayBuffer.prototype, "maxByteLength").get;
    const abResizableGet = getOwnPropDesc(ArrayBuffer.prototype, "resizable").get;
    const abDetachedGet = getOwnPropDesc(ArrayBuffer.prototype, "detached").get;
    const abImmutableGet = getOwnPropDesc(ArrayBuffer.prototype, "immutable").get;
    const dvBufferGet = getOwnPropDesc(DataView.prototype, "buffer").get;
    const dvByteOffsetGet = getOwnPropDesc(DataView.prototype, "byteOffset").get;
    const dvByteLengthGet = getOwnPropDesc(DataView.prototype, "byteLength").get;
    const typedArrayProto = getPrototypeOf(Uint8Array.prototype);
    const taBufferGet = getOwnPropDesc(typedArrayProto, "buffer").get;
    const taByteOffsetGet = getOwnPropDesc(typedArrayProto, "byteOffset").get;
    const taLengthGet = getOwnPropDesc(typedArrayProto, "length").get;
    const taKeys = typedArrayProto.keys;
    const taSet = typedArrayProto.set;
    const viewCtors = { __proto__: null };
    for (const Ctor of [
        DataView, Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array,
        Uint32Array, BigInt64Array, BigUint64Array, Float16Array, Float32Array, Float64Array,
    ]) {
        viewCtors[Ctor.name] = Ctor;
    }
    const NumberCtor = Number;
    const BigIntCtor = BigInt;
    const StringCtor = String;
    const boolValueOf = Boolean.prototype.valueOf;
    const numValueOf = Number.prototype.valueOf;
    const strValueOf = String.prototype.valueOf;
    const bigintValueOf = BigInt.prototype.valueOf;
    const ErrorCtor = Error;
    const errorStackGet = getOwnPropDesc(Error.prototype, "stack").get;
    const errorCtorByName = {
        Error, EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError,
    };

    // What the windows that share a runtime know of each other's objects: which
    // node has what wrapper (weakly: node-slot index → WeakRef), and which
    // objects are of a kind that only JavaScript here can tell.
    //
    // Nothing in it may refer to the window that put it there, as a prototype
    // of its does: that would keep the window for as long as the others live.
    const strip = (object) => objectSetPrototypeOf(object, null);
    const shared = kin ?? strip({
        wrappers: strip(new MapCtor()),
        exceptions: strip(new WeakSet()),
        // Prototypes of the interfaces written in JavaScript. To the engine
        // their instances are ordinary objects; to a page they are platform
        // objects, which cannot be cloned.
        interfaces: strip(new WeakSet()),
    });

    // === DOMException (WebIDL: inherits Error) ===
    const legacyCodes = {
        IndexSizeError: 1, HierarchyRequestError: 3, WrongDocumentError: 4,
        InvalidCharacterError: 5, NoModificationAllowedError: 7,
        NotFoundError: 8, NotSupportedError: 9, InUseAttributeError: 10,
        InvalidStateError: 11, SyntaxError: 12, InvalidModificationError: 13,
        NamespaceError: 14, InvalidAccessError: 15, SecurityError: 18,
        NetworkError: 19, AbortError: 20, URLMismatchError: 21,
        QuotaExceededError: 22, TimeoutError: 23, InvalidNodeTypeError: 24,
        DataCloneError: 25,
    };
    const isDomException = (value) => weakSetHas.call(shared.exceptions, value);
    class DOMException extends Error {
        #name;
        constructor(message = "", name = "Error") {
            super(String(message));
            this.#name = String(name);
            weakSetAdd.call(shared.exceptions, this);
        }
        get name() { return this.#name; }
        get code() { return legacyCodes[this.#name] ?? 0; }
    }
    const constants = {
        INDEX_SIZE_ERR: 1, DOMSTRING_SIZE_ERR: 2, HIERARCHY_REQUEST_ERR: 3,
        WRONG_DOCUMENT_ERR: 4, INVALID_CHARACTER_ERR: 5, NO_DATA_ALLOWED_ERR: 6,
        NO_MODIFICATION_ALLOWED_ERR: 7, NOT_FOUND_ERR: 8, NOT_SUPPORTED_ERR: 9,
        INUSE_ATTRIBUTE_ERR: 10, INVALID_STATE_ERR: 11, SYNTAX_ERR: 12,
        INVALID_MODIFICATION_ERR: 13, NAMESPACE_ERR: 14, INVALID_ACCESS_ERR: 15,
        VALIDATION_ERR: 16, TYPE_MISMATCH_ERR: 17, SECURITY_ERR: 18,
        NETWORK_ERR: 19, ABORT_ERR: 20, URL_MISMATCH_ERR: 21,
        QUOTA_EXCEEDED_ERR: 22, TIMEOUT_ERR: 23, INVALID_NODE_TYPE_ERR: 24,
        DATA_CLONE_ERR: 25,
    };
    for (const [key, value] of Object.entries(constants)) {
        const desc = { value, writable: false, enumerable: true, configurable: false };
        Object.defineProperty(DOMException, key, desc);
        Object.defineProperty(DOMException.prototype, key, desc);
    }
    globalThis.DOMException = DOMException;

    // === Microtasks (they ride the engine's promise-job queue so ordering
    // with promise reactions is exact) ===
    const resolved = Promise.resolve();

    // `queueMicrotask`: a callback of the page's, and what it throws is an
    // exception like any other, not the rejection of a promise.
    const queueCallback = (callback, report) => {
        promiseThen.call(resolved, () => {
            try {
                callback();
            } catch (error) {
                report(error);
            }
        });
    };

    // The engine's own microtask enqueuer, over the *pristine* resolved promise
    // so page script cannot intercept it by reassigning `globalThis.
    // queueMicrotask` or patching `Promise.prototype.then`. Used to queue the
    // mutation-observer compound microtask at the exact point the DOM spec
    // says: when the first record is queued, so it is ordered against promise
    // reactions rather than draining after all of them.
    const enqueueMicrotask = (callback) => { promiseThen.call(resolved, callback); };

    // === Helpers returned to the Rust side ===

    const DetachedRef = function () {};
    DetachedRef.prototype = objectCreate(null);
    const detachedRef = (value) => reflectConstruct(WeakRefCtor, [value], DetachedRef);
    const cacheGet = (map, key) => {
        const ref = mapGet.call(map, key);
        if (ref === undefined) return undefined;
        const value = weakRefDeref.call(ref);
        if (value === undefined) mapDelete.call(map, key);
        return value;
    };
    const cacheSet = (map, key, value) => { mapSet.call(map, key, detachedRef(value)); };
    // A lone weak reference, for a Rust-held back-pointer that must not keep
    // its target alive (a constructed sheet's wrapper, seen from its rules). It
    // may outlive this window, and does not keep it either.
    const newWeakRef = detachedRef;
    const derefWeakRef = (ref) => weakRefDeref.call(ref);

    // Gives an object something to hold, in a field that no script finds and
    // the collector follows. What Rust holds it cannot follow, so a cycle that
    // goes through there is never freed.
    //
    // The field is this window's: another one can neither read nor empty it.
    // Answers `false` if the object takes no new field, being frozen.
    class Holder extends (function (object) { return object; }) {
        #held;
        constructor(object, held) {
            super(object);
            this.#held = held;
        }
        static give(object, held) {
            if (#held in object) {
                object.#held = held;
            } else if (held !== undefined) {
                if (!objectIsExtensible(object)) return false;
                new Holder(object, held);
            }
            return true;
        }
    }
    const giveToHold = (objects, held) => {
        let taken = true;
        for (let i = 0; i < objects.length; i++) {
            if (!Holder.give(objects[i], held)) taken = false;
        }
        return taken;
    };

    // Indexed collections: a Proxy over the host object adds the WebIDL
    // indexed-property behavior; methods and getters resolve through the
    // target's prototype chain (the Rust side unwraps proxies for brand
    // checks, so `this` may be either the proxy or the target).
    const indexOf = (prop) => {
        if (typeof prop !== "string") return null;
        const n = +prop;
        return Number.isInteger(n) && n >= 0 && String(n) === prop ? n : null;
    };
    const collectionProxy = (target, named) => new Proxy(target, {
        get(t, prop, receiver) {
            const i = indexOf(prop);
            if (i !== null) {
                const v = t.item(i);
                return v === null ? undefined : v;
            }
            if (named && typeof prop === "string" && !reflectHas(t, prop)) {
                const getter = typeof t.namedItem === "function" ? t.namedItem : t.getNamedItem;
                const v = getter.call(t, prop);
                if (v !== null) return v;
            }
            // Read own/inherited members with the target as the receiver, not the
            // proxy: a native accessor invoked via `Reflect.get(target, prop,
            // proxy)` brand-checks its `this`, and a host object's accessor does
            // not accept the wrapping proxy there (Angular Material reads
            // `querySelectorAll(...).length` this way when caching SVG external
            // references). Collections are leaf host objects, so the receiver
            // distinction is not otherwise observable.
            return reflectGet(t, prop, t);
        },
        has(t, prop) {
            const i = indexOf(prop);
            if (i !== null) return t.item(i) !== null;
            if (named && typeof prop === "string" && !reflectHas(t, prop)) {
                return t.namedItem(prop) !== null;
            }
            return reflectHas(t, prop);
        },
        ownKeys(t) {
            const keys = [];
            const len = t.length;
            for (let i = 0; i < len; i++) keys.push(String(i));
            for (const key of reflectOwnKeys(t)) keys.push(key);
            return keys;
        },
        getOwnPropertyDescriptor(t, prop) {
            const i = indexOf(prop);
            if (i !== null) {
                const v = t.item(i);
                if (v === null) return undefined;
                return { value: v, writable: false, enumerable: true, configurable: true };
            }
            return reflectGetOwnPropertyDescriptor(t, prop);
        },
        set(t, prop, value, receiver) {
            if (indexOf(prop) !== null) return false;
            // Target (not the wrapping proxy) as the receiver — see the `get`
            // trap: a host object's native setter rejects the proxy on that path.
            return reflectSet(t, prop, value, t);
        },
        defineProperty(t, prop, desc) {
            if (indexOf(prop) !== null) return false;
            return reflectDefineProperty(t, prop, desc);
        },
    });

    // What a window shows whoever holds its proxy, beside `window`, `self`,
    // `frames` and its child windows by index or name (HTML's cross-origin
    // properties); what only the window's own thread could answer; and what is
    // `[Replaceable]`: assigning one makes it an ordinary property.
    const nameSet = (...names) => {
        const set = objectCreate(null);
        for (const name of names) set[name] = true;
        return set;
    };
    const ITSELF = nameSet("window", "self", "frames");
    const SHOWN_TO_ALL = nameSet("closed", "close", "focus", "blur", "location",
        "postMessage", "parent", "top", "opener", "length");
    // What a removed frame's proxy says of the frame, not of the window.
    const SHOWN_WHEN_GONE = nameSet("window", "self", "frames", "closed", "close", "focus",
        "blur", "location", "postMessage", "parent", "top", "opener", "length", "name",
        "frameElement", "origin", "isSecureContext");
    const UNKNOWN_OF_SIBLING = nameSet("opener", "length", "name", "frameElement",
        "origin", "isSecureContext");
    const REPLACED_BY_READER = nameSet("self", "frames", "parent", "length", "opener",
        "origin");
    const { toStringTag, hasInstance, isConcatSpreadable } = Symbol;

    // `iframe.contentWindow` and its kind: a Proxy over the `WindowProxy` host
    // object. `reach(target)` is the window itself, which the frame has at this
    // moment, for a reader who may have it; else it says why not. Everything is
    // then the window's to answer (ADR-0054). `child(target, key)` is its child
    // window at an index or, for a string, of that name.
    //
    // Without the window the checks here decide what reads as absent, refused
    // or `undefined`; the members of the host object themselves check again, so
    // nothing rests on this layer (ADR-0035 D4).
    const OPEN = 0, OTHER_ORIGIN = 1, SIBLING = 2, DISCARDED = 3;
    const windowProxies = (reach, child) => (target) => {
        // The window that script of its own origin works with through this, as
        // if it held it; and once the frame is gone, the last one it had.
        let last;
        // That window, or the constant that says why there is none.
        const windowOf = (t, prop) => {
            const how = reach(t);
            if (typeof how === "object") {
                last = how;
            } else if (how !== DISCARDED) {
                last = undefined;
            } else if (last !== undefined && !(prop in SHOWN_WHEN_GONE)) {
                return last;
            }
            return how;
        };
        const refused = (prop) => new DOMException(
            `Failed to access '${StringCtor(prop)}' on 'Window': blocked a frame `
            + "from accessing a cross-origin frame", "SecurityError");
        // An expando is the reader's own: it lives on the proxy's target.
        const setOwn = (t, prop, value) => reflectDefineProperty(t, prop, {
            value, writable: true, enumerable: true, configurable: true,
        });
        // Whether script of another origin is told anything of the member at
        // all, be it only that there is none.
        const isShown = (prop) => prop in SHOWN_TO_ALL || prop in ITSELF || prop === "then"
            || prop === toStringTag || prop === hasInstance || prop === isConcatSpreadable
            || indexOf(prop) !== null;
        const isAbsent = (how, prop) => how === SIBLING && prop in UNKNOWN_OF_SIBLING;
        const isOwn = (t, prop) => reflectGetOwnPropertyDescriptor(t, prop) !== undefined;
        const named = (t, prop) => (typeof prop === "string" ? child(t, prop) : undefined);
        const proxy = new Proxy(target, {
            get(t, prop) {
                const how = windowOf(t, prop);
                const i = indexOf(prop);
                if (typeof how === "object") {
                    if (i !== null) return child(t, i);
                    const value = reflectGet(how, prop, how);
                    if (value === undefined && !reflectHas(how, prop)) return named(t, prop);
                    // A window calls itself what others call by its proxy.
                    return value === how ? proxy : value;
                }
                if (prop in ITSELF && !isOwn(t, prop)) return proxy;
                if (i !== null && how !== SIBLING) {
                    const found = child(t, i);
                    if (found === undefined && how === OTHER_ORIGIN) throw refused(prop);
                    return found;
                }
                if (how === OTHER_ORIGIN && !(prop in SHOWN_TO_ALL)) {
                    if (prop in ITSELF) return proxy;
                    const found = named(t, prop);
                    if (found !== undefined) return found;
                    if (isShown(prop)) return undefined;
                    throw refused(prop);
                }
                if (isOwn(t, prop)) return reflectGet(t, prop, t);
                if (prop === toStringTag) return "Window";
                if (how === SIBLING) {
                    // `window.open` makes top-level windows only.
                    if (prop === "parent" || prop === "top") return proxy;
                    if (prop in UNKNOWN_OF_SIBLING) return undefined;
                }
                // The window's own members come before its children's names.
                return reflectHas(t, prop) ? reflectGet(t, prop, t) : named(t, prop);
            },
            set(t, prop, value) {
                const how = windowOf(t, prop);
                if (how === OTHER_ORIGIN && prop !== "location") throw refused(prop);
                if (prop === "window" || indexOf(prop) !== null) return false;
                if (typeof how === "object") {
                    return reflectSet(how, prop, value === proxy ? how : value, how);
                }
                if (prop in REPLACED_BY_READER || isAbsent(how, prop)) {
                    return setOwn(t, prop, value);
                }
                return reflectSet(t, prop, value, t);
            },
            has(t, prop) {
                if (prop in ITSELF) return true;
                const how = windowOf(t, prop);
                const i = indexOf(prop);
                if (i !== null && how !== SIBLING) return child(t, i) !== undefined;
                if (typeof how === "object") {
                    return reflectHas(how, prop) || named(t, prop) !== undefined;
                }
                if (how === OTHER_ORIGIN && !(prop in SHOWN_TO_ALL)) {
                    if (named(t, prop) !== undefined) return true;
                    if (prop === "then") return false;
                    throw refused(prop);
                }
                if (isAbsent(how, prop)) return isOwn(t, prop);
                return reflectHas(t, prop) || named(t, prop) !== undefined;
            },
            deleteProperty(t, prop) {
                const how = windowOf(t, prop);
                if (how === OTHER_ORIGIN) throw refused(prop);
                if (typeof how !== "object") return reflectDeleteProperty(t, prop);
                return indexOf(prop) === null && reflectDeleteProperty(how, prop);
            },
            defineProperty(t, prop, desc) {
                const how = windowOf(t, prop);
                if (how === OTHER_ORIGIN) throw refused(prop);
                if (typeof how !== "object") return reflectDefineProperty(t, prop, desc);
                // The engine would refuse a `true` for a property that is to be
                // fixed and that the target lacks, after the window got it.
                return indexOf(prop) === null && desc.configurable !== false
                    && reflectDefineProperty(how, prop, desc);
            },
            getOwnPropertyDescriptor(t, prop) {
                const how = windowOf(t, prop);
                if (how === OTHER_ORIGIN && !isShown(prop) && named(t, prop) === undefined) {
                    throw refused(prop);
                }
                if (typeof how !== "object") return reflectGetOwnPropertyDescriptor(t, prop);
                const desc = reflectGetOwnPropertyDescriptor(how, prop);
                if (desc !== undefined) {
                    if (desc.value === how) desc.value = proxy;
                    // A proxy may not claim that of a property its target lacks.
                    desc.configurable = true;
                }
                return desc;
            },
            ownKeys(t) {
                const how = windowOf(t, "document");
                return reflectOwnKeys(typeof how === "object" ? how : t);
            },
            getPrototypeOf(t) {
                const how = windowOf(t, "document");
                if (how === OTHER_ORIGIN) return null;
                return getPrototypeOf(typeof how === "object" ? how : t);
            },
            // HTML makes the prototype immutable, and the object extensible.
            setPrototypeOf(t, proto) {
                return proto === getPrototypeOf(proxy);
            },
            preventExtensions() {
                return false;
            },
        });
        windowOf(target, "document");
        return proxy;
    };

    // CSSStyleDeclaration: a Proxy adding CSS-property access by IDL attribute
    // (style.backgroundColor), by dashed name (style["background-color"]), and
    // by index (style[0] === the declared property name). `initStyleProps`
    // seeds the shared key → dashed-property map once at install; keys not in
    // the map fall through to the prototype (methods, cssText, length).
    let styleProps = null;
    const initStyleProps = (pairs) => { styleProps = new MapCtor(pairs); };
    const isCssKey = (t, prop) =>
        typeof prop === "string" && mapHas.call(styleProps, prop) && !reflectHas(t, prop);
    const styleProxy = (target) => new Proxy(target, {
        get(t, prop, receiver) {
            const i = indexOf(prop);
            if (i !== null) return i < t.length ? t.item(i) : undefined;
            if (isCssKey(t, prop)) return t.getPropertyValue(mapGet.call(styleProps, prop));
            // Target as the receiver (not the proxy): a native accessor (e.g.
            // `cssText`, `length`) brand-checks `this` and rejects the wrapping
            // proxy. `CSSStyleDeclaration` is a leaf host object.
            return reflectGet(t, prop, t);
        },
        has(t, prop) {
            const i = indexOf(prop);
            if (i !== null) return i < t.length;
            if (isCssKey(t, prop)) return true;
            return reflectHas(t, prop);
        },
        set(t, prop, value, receiver) {
            if (indexOf(prop) !== null) return false;
            if (isCssKey(t, prop)) {
                t.setProperty(mapGet.call(styleProps, prop), value === null ? "" : String(value));
                return true;
            }
            return reflectSet(t, prop, value, t);
        },
        ownKeys(t) {
            const keys = [];
            const len = t.length;
            for (let i = 0; i < len; i++) keys.push(String(i));
            for (const key of reflectOwnKeys(t)) keys.push(key);
            return keys;
        },
        getOwnPropertyDescriptor(t, prop) {
            const i = indexOf(prop);
            if (i !== null) {
                if (i >= t.length) return undefined;
                return { value: t.item(i), writable: false, enumerable: true, configurable: true };
            }
            return reflectGetOwnPropertyDescriptor(t, prop);
        },
    });

    // DOMStringMap (`element.dataset`): a Proxy exposing the element's `data-*`
    // content attributes as camelCased properties. It is backed by the element
    // wrapper's own attribute methods, so every read/write flows through the one
    // attribute code path (invalidation, custom-element reactions) for free.
    //
    // Name mapping (HTML "domstringmap"): a property name maps to `data-` plus
    // the name with each ASCII uppercase letter replaced by `-` + its lowercase;
    // a `-` immediately before an ASCII lowercase letter is invalid (SyntaxError
    // on write). The reverse drops `data-` and uppercases each letter after a
    // `-`; an attribute whose name has any uppercase does not qualify.
    const propToDataAttr = (prop) => {
        let out = "data-";
        for (let i = 0; i < prop.length; i++) {
            const c = prop.charCodeAt(i);
            if (c === 0x2d && i + 1 < prop.length) {
                const n = prop.charCodeAt(i + 1);
                if (n >= 0x61 && n <= 0x7a) return null; // "-" + a–z
            }
            out += c >= 0x41 && c <= 0x5a ? "-" + prop[i].toLowerCase() : prop[i];
        }
        return out;
    };
    const dataAttrToProp = (attr) => {
        // `attr` is a lowercased content-attribute name starting with `data-`.
        let out = "";
        for (let i = 5; i < attr.length; i++) {
            const c = attr.charCodeAt(i);
            if (c >= 0x41 && c <= 0x5a) return null; // uppercase disqualifies
            if (c === 0x2d && i + 1 < attr.length) {
                const n = attr.charCodeAt(i + 1);
                if (n >= 0x61 && n <= 0x7a) {
                    out += attr[i + 1].toUpperCase();
                    i++;
                    continue;
                }
            }
            out += attr[i];
        }
        return out;
    };
    const syntaxError = () =>
        new DOMException(
            "dataset name must not contain '-' before an ASCII lowercase letter",
            "SyntaxError",
        );
    const datasetProxy = (el, proto) => {
        const target = Object.create(proto);
        // A "data property" is any string key not shadowed by the prototype
        // chain (constructor, toString, Symbol.* stay on the prototype).
        const isData = (prop) => typeof prop === "string" && !reflectHas(target, prop);
        return new Proxy(target, {
            get(t, prop) {
                if (isData(prop)) {
                    const attr = propToDataAttr(prop);
                    const v = attr === null ? null : el.getAttribute(attr);
                    return v === null ? undefined : v;
                }
                return reflectGet(t, prop, t);
            },
            has(t, prop) {
                if (isData(prop)) {
                    const attr = propToDataAttr(prop);
                    return attr !== null && el.hasAttribute(attr);
                }
                return reflectHas(t, prop);
            },
            set(t, prop, value) {
                if (isData(prop)) {
                    const attr = propToDataAttr(prop);
                    if (attr === null) throw syntaxError();
                    el.setAttribute(attr, String(value));
                    return true;
                }
                return reflectSet(t, prop, value, t);
            },
            deleteProperty(t, prop) {
                if (isData(prop)) {
                    const attr = propToDataAttr(prop);
                    if (attr !== null) el.removeAttribute(attr);
                    return true;
                }
                return reflectDeleteProperty(t, prop);
            },
            ownKeys() {
                const keys = [];
                for (const attr of el.getAttributeNames()) {
                    if (attr.length > 5 && attr.startsWith("data-")) {
                        const prop = dataAttrToProp(attr);
                        if (prop !== null) keys.push(prop);
                    }
                }
                return keys;
            },
            getOwnPropertyDescriptor(t, prop) {
                if (isData(prop)) {
                    const attr = propToDataAttr(prop);
                    const v = attr === null ? null : el.getAttribute(attr);
                    if (v === null) return undefined;
                    return { value: v, writable: true, enumerable: true, configurable: true };
                }
                return reflectGetOwnPropertyDescriptor(t, prop);
            },
            defineProperty(t, prop, desc) {
                if (isData(prop)) {
                    if ("get" in desc || "set" in desc) return false;
                    if ("value" in desc) {
                        const attr = propToDataAttr(prop);
                        if (attr === null) throw syntaxError();
                        el.setAttribute(attr, String(desc.value));
                    }
                    return true;
                }
                return reflectDefineProperty(t, prop, desc);
            },
        });
    };

    // WebIDL `iterable<>` members, built on length + indexed access.
    const installIterable = (proto) => {
        const arrayProto = Array.prototype;
        const desc = (value) => ({ value, writable: true, enumerable: true, configurable: true });
        Object.defineProperty(proto, Symbol.iterator, {
            value: arrayProto.values, writable: true, enumerable: false, configurable: true,
        });
        Object.defineProperty(proto, "values", desc(arrayProto.values));
        Object.defineProperty(proto, "keys", desc(arrayProto.keys));
        Object.defineProperty(proto, "entries", desc(arrayProto.entries));
        Object.defineProperty(proto, "forEach", desc(arrayProto.forEach));
    };

    // Interfaces with an indexed property getter but no `iterable<>`
    // declaration (NamedNodeMap, HTMLCollection) still get
    // @@iterator = %Array.prototype.values% per WebIDL — and nothing else
    // (no keys/values/entries/forEach).
    const installValueIterator = (proto) => {
        Object.defineProperty(proto, Symbol.iterator, {
            value: Array.prototype.values, writable: true, enumerable: false, configurable: true,
        });
    };

    // `adoptedStyleSheets` is an ObservableArray: in-place mutations
    // (push, indexed writes, length truncation, delete) must reach the style
    // engine, not only full reassignment. Writes forward to the plain target
    // array, then the native sync re-reads it for the owner scope.
    // WebIDL ObservableArray semantics, which keep the backing list dense:
    // an index may be written only at or below `length`, only the last
    // index may be deleted, and `length` may only shrink. `sync` validates
    // the whole list before applying it; a write it rejects is undone and its
    // exception (a TypeError for a non-sheet, a NotAllowedError for a sheet
    // that was not constructed) propagates, so the list never holds a value
    // the style engine refused.
    const adoptedSheetsProxy = (owner, sync, initial) => {
        const target = Array.isArray(initial) ? Array.prototype.slice.call(initial) : [];
        const write = (t, key, value) => {
            if (key === "length") {
                const length = +value;
                if (!(length >>> 0 === length)) throw new RangeError("Invalid array length");
                if (length > t.length) return false;
                // `push`/`unshift` end by re-setting the length they already
                // reached; syncing again would restyle every scope twice.
                if (length === t.length) return true;
                t.length = length;
                sync(owner, t);
                return true;
            }
            const i = indexOf(key);
            if (i > t.length) return false;
            const replaced = i < t.length;
            const old = t[i];
            t[i] = value;
            try {
                sync(owner, t);
            } catch (e) {
                if (replaced) t[i] = old; else t.length = i;
                throw e;
            }
            return true;
        };
        const managed = (key) => key === "length" || indexOf(key) !== null;
        return new Proxy(target, {
            set(t, key, value, receiver) {
                if (!managed(key)) return Reflect.set(t, key, value, receiver);
                return write(t, key, value);
            },
            // `Object.defineProperty(list, 0, {value})` is a write too, and
            // must not slip a value past `sync`. An accessor, or a descriptor
            // that would make an entry read-only or hidden, is refused: the
            // list's entries stay plain data the engine mirrors.
            defineProperty(t, key, desc) {
                if (!managed(key)) return Reflect.defineProperty(t, key, desc);
                if ("get" in desc || "set" in desc || desc.writable === false) return false;
                if (key !== "length"
                    && (desc.enumerable === false || desc.configurable === false)) return false;
                if (!("value" in desc)) return true;
                return write(t, key, desc.value);
            },
            deleteProperty(t, key) {
                const i = indexOf(key);
                if (i === null) return Reflect.deleteProperty(t, key);
                if (i >= t.length) return true;
                if (i !== t.length - 1) return false;
                t.length = i;
                sync(owner, t);
                return true;
            },
        });
    };

    const setToStringTag = (proto, name) => {
        Object.defineProperty(proto, Symbol.toStringTag, {
            value: name, writable: false, enumerable: false, configurable: true,
        });
    };

    // WebIDL `@@unscopables`: a null-prototype object naming the interface's
    // `[Unscopable]` members, each `true`. An event handler content attribute
    // is compiled inside `with (document) with (element)`, and this is what
    // keeps `onclick="remove()"` calling a global `remove` rather than the
    // element's. `names` arrives comma-joined (identifiers never hold one).
    const setUnscopables = (proto, names) => {
        const object = Object.create(null);
        for (const name of names.split(",")) object[name] = true;
        Object.defineProperty(proto, Symbol.unscopables, {
            value: object, writable: false, enumerable: false, configurable: true,
        });
    };

    const makeDomException = (name, message) => new DOMException(message, name);

    // === Structured clone ===
    // The walk itself is `clone.js`, parsed the first time a realm clones
    // anything: most never do, and an `<iframe>` pays for every byte of this
    // file again (ADR-0049). It gets the built-ins captured above, not the ones
    // the page may have replaced by then.
    //
    const markInterface = (ctor) => { weakSetAdd.call(shared.interfaces, ctor.prototype); };
    const isScriptedInterface = (proto) => weakSetHas.call(shared.interfaces, proto);
    let loadedCloner = null;
    const cloner = () => {
        if (loadedCloner === null) {
            loadedCloner = native.loadCloner()({
                native, global: globalThis, isScriptedInterface, viewCtors, errorCtorByName, isDomException, DOMException,
                MapCtor, mapGet, mapSet, mapHas, mapForEach, SetCtor, setAdd, setForEach,
                ObjectCtor, ObjectProto, ArrayProto, getPrototypeOf, objectKeys, defineProp,
                getOwnPropDesc, hasOwn, arrayIsArray, arrayFrom, jsonStringify, jsonParse,
                DateCtor, dateGetTime, RegExpCtor, reSourceGet, reFlagsGet, ErrorCtor, errorStackGet,
                NumberCtor, BigIntCtor, StringCtor, boolValueOf, numValueOf, strValueOf, bigintValueOf,
                ArrayBufferCtor, abSlice, abResize, abTransfer, abByteLengthGet, abMaxByteLengthGet,
                abResizableGet, abDetachedGet, abImmutableGet, dvBufferGet, dvByteOffsetGet, dvByteLengthGet,
                Uint8ArrayCtor, taBufferGet, taByteOffsetGet, taLengthGet, taKeys, taSet,
            });
        }
        return loadedCloner;
    };
    const serialize = (value, transfer) => cloner().serialize(value, transfer);
    const detach = (given) => cloner().detach(given);
    const deserialize = (text, buffers, hosts) => cloner().deserialize(text, buffers, hosts);
    // `postMessage(message, transfer)` and `postMessage(message, { transfer })`
    // are two overloads; WebIDL picks the list for whatever is iterable.
    const throwValue = (value) => { throw value; };
    const whenRejected = (promise, callback = () => {}) => {
        promiseThen.call(promise, undefined, callback);
    };
    const toldRejections = new WeakSet();
    const addTold = (promise) => { weakSetAdd.call(toldRejections, promise); };
    const takeTold = (promise) => weakSetDelete.call(toldRejections, promise);

    // HTML's `lastModified`: the date in the page's own time zone.
    const formatLastModified = (header) => {
        let date = new DateCtor(header ?? NaN);
        if (dateGetTime.call(date) !== dateGetTime.call(date)) date = new DateCtor();
        const two = (n) => (n < 10 ? "0" : "") + n;
        const year = date.getFullYear();
        return `${two(date.getMonth() + 1)}/${two(date.getDate())}/`
            + `${year < 1000 ? "0" : ""}${year < 100 ? "0" : ""}${two(year)} `
            + `${two(date.getHours())}:${two(date.getMinutes())}:${two(date.getSeconds())}`;
    };

    const transferOf = (list) => {
        if (list === undefined || list === null) return undefined;
        if (typeof list !== "object" && typeof list !== "function") {
            throw new TypeError("postMessage: the second argument is neither a sequence nor an object");
        }
        const iterator = list[Symbol.iterator];
        return iterator === undefined || iterator === null ? list.transfer : list;
    };
    globalThis.structuredClone = function structuredClone(value, options = undefined) {
        if (arguments.length === 0) {
            throw new TypeError("structuredClone: 1 argument required, but only 0 present");
        }
        if (options === undefined || options === null) return cloner().cloneLocally(value, undefined);
        if (typeof options !== "object" && typeof options !== "function") {
            throw new TypeError("structuredClone: options is not an object");
        }
        return cloner().cloneLocally(value, options.transfer);
    };

    // Deferred-promise construction: fetch/XHR completions (delivered from
    // Rust) call the captured resolve/reject.
    const makePromise = () => {
        let resolve, reject;
        const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
        return { promise, resolve, reject };
    };
    const resolvedPromise = (value) => Promise.resolve(value);

    // Normalizes a headers/params init (record, array of pairs, or iterable)
    // into an array of [name, value] string pairs.
    const recordPairs = (o) => {
        if (o === null || o === undefined) return [];
        if (arrayIsArray(o)) return arrayMap.call(o, (p) => [String(p[0]), String(p[1])]);
        if (typeof o[Symbol.iterator] === "function") {
            return arrayFrom(o, (p) => [String(p[0]), String(p[1])]);
        }
        return arrayMap.call(objectEntries(o), ([k, v]) => [k, String(v)]);
    };

    const freeze = (value) => objectFreeze(value);

    // === File API argument marshalling ===
    // The IDL codegen rejects `sequence<T>` arguments and every buffer type
    // outright (ADR-0032 D10), so `new Blob(parts)` takes an `any` and these
    // two helpers do the conversion the generated glue cannot.

    // `sequence<BlobPart>`: WebIDL's sequence conversion, which demands an
    // *object* with an iterator. The object check is not redundant with the
    // iterator check — a primitive string has `Symbol.iterator`, so without it
    // `new Blob("abc")` would quietly become three one-character parts instead
    // of the TypeError every browser answers with.
    const blobParts = (parts) => {
        if (parts === undefined) return [];
        const isObject =
            parts !== null && (typeof parts === "object" || typeof parts === "function");
        if (!isObject || typeof parts[Symbol.iterator] !== "function") {
            throw new TypeError("Blob parts must be an iterable of BlobPart");
        }
        return arrayFrom(parts);
    };

    // `JsScope::buffer_bytes` reads an `ArrayBuffer` or a typed array; a
    // `DataView` goes to it as the typed array over the same bytes. WebIDL's
    // `BufferSource` has no room for shared memory, and a view of some is not
    // an object to be turned into text either.
    const bufferSource = (value) => {
        if (!abIsView(value)) return value;
        const isDataView = value instanceof viewCtors.DataView;
        const buffer = (isDataView ? dvBufferGet : taBufferGet).call(value);
        // Throws for any other kind of buffer, and only for that.
        try { abByteLengthGet.call(buffer); } catch (e) {
            throw new TypeError("A view of a SharedArrayBuffer cannot be used here");
        }
        if (!isDataView) return value;
        return new Uint8ArrayCtor(buffer, dvByteOffsetGet.call(value), dvByteLengthGet.call(value));
    };

    // Filled in by `installLateGlobals`, where the streams are installed.
    let readableStreamCheck = () => false;
    const isReadableStream = (object) => readableStreamCheck(object);

    // Runs a custom-element constructor as an upgrade: `Reflect.construct(C,
    // [], C)` sets `new.target = C`, so the QuickJS subclass trampoline pins
    // the resulting object's prototype to `C.prototype`. The native
    // `HTMLElement` base constructor binds it to the pre-created node via the
    // construction stack in `PageState`.
    const ceConstruct = (ctor) => Reflect.construct(ctor, [], ctor);

    // Property removal, which the `JsScope` trait does not expose. Used to
    // retire stale accessors from the Window named properties object.
    const deleteProperty = (o, k) => reflectDeleteProperty(o, k);

    // Globals that depend on generated interface classes / other globals, so
    // they cannot be installed while the bootstrap script first runs. Rust
    // calls this once, after `register_interfaces` and `install_window`.
    // Rust's way into the `PerformanceObserver` delivery task; filled in by
    // `installLateGlobals`, where the timeline lives.
    let nextPerformanceNotification = () => null;
    const performanceNotification = (first) => nextPerformanceNotification(first);

    // `isWindow` is false for a worker's global object, which gets the shared
    // part only: what `[Exposed=Window]` is for the interfaces the IDL installs.
    const installLateGlobals = (installStreams, isWindow) => {
        // Makes a class a WebIDL interface object of this global.
        const interfaceOf = (ctor) => {
            for (const name of reflectOwnKeys(ctor.prototype)) {
                if (name === "constructor") continue;
                const desc = getOwnPropDesc(ctor.prototype, name);
                desc.enumerable = true;
                defineProp(ctor.prototype, name, desc);
            }
            defineProp(ctor.prototype, Symbol.toStringTag, {
                value: ctor.name, writable: false, enumerable: false, configurable: true,
            });
            reflectDefineProperty(globalThis, ctor.name, {
                value: ctor, writable: true, enumerable: false, configurable: true,
            });
        };

        // HTML exposes it only to an agent cluster that is isolated from other
        // origins (`crossOriginIsolated`), which no document here ever is.
        reflectDeleteProperty(globalThis, "SharedArrayBuffer");

        // `[Replaceable]` attributes: assigning one, or declaring a variable of
        // its name, makes it an ordinary property.
        const REPLACEABLE = ["origin", "performance", "screen", "parent", "length",
            "innerWidth", "innerHeight", "outerWidth", "outerHeight", "devicePixelRatio",
            "screenX", "screenY", "screenLeft", "screenTop",
            "scrollX", "scrollY", "pageXOffset", "pageYOffset"];
        const replaceable = (name) => {
            const member = getOwnPropDesc(globalThis, name);
            if (member === undefined) return;
            member.set = { set(value) {
                reflectDefineProperty(globalThis, name, {
                    value, writable: true, enumerable: true, configurable: true,
                });
            } }.set;
            defineProp(member.set, "name", { value: `set ${name}` });
            reflectDefineProperty(globalThis, name, member);
        };
        for (const name of REPLACEABLE) replaceable(name);

        if (isWindow) {
            // `null`, as this engine tracks no opener. Assigning `null` disowns
            // an opener, so it leaves the attribute alone; any other value
            // replaces it.
            replaceable("opener");
            const opener = getOwnPropDesc(globalThis, "opener");
            const replaceOpener = opener.set;
            opener.set = { set opener(value) {
                if (value !== null) replaceOpener(value);
            } };
            opener.set = getOwnPropDesc(opener.set, "opener").set;
            reflectDefineProperty(globalThis, "opener", opener);

            // The status bar's text: HTML has it hold what was last assigned.
            let status = "";
            const holder = {
                get status() { return status; },
                set status(value) { status = `${value}`; },
            };
            reflectDefineProperty(globalThis, "status", getOwnPropDesc(holder, "status"));
        }

        // WebIDL puts the members of a `[Global]` interface on the global object
        // itself.
        if (!isWindow) {
            const scope = globalThis.DedicatedWorkerGlobalScope.prototype;
            for (const key of Object.keys(scope)) {
                reflectDefineProperty(globalThis, key, getOwnPropDesc(scope, key));
                delete scope[key];
            }
            replaceable("name");
        }

        // `AbortSignal.abort()` / `AbortSignal.timeout()` are static factories
        // (the codegen emits no static operations). Both build a controller and
        // return its signal; the default abort reason (AbortError) is supplied
        // by the native abort algorithm.
        const AbortSignal = globalThis.AbortSignal;
        const AbortController = globalThis.AbortController;
        if (typeof AbortController === "function" && typeof AbortSignal === "function") {
            Object.defineProperty(AbortSignal, "abort", {
                value: function abort(reason) {
                    const controller = new AbortController();
                    controller.abort(reason);
                    return controller.signal;
                },
                writable: true, enumerable: false, configurable: true,
            });
            Object.defineProperty(AbortSignal, "timeout", {
                value: function timeout(milliseconds) {
                    const controller = new AbortController();
                    globalThis.setTimeout(() => {
                        controller.abort(new DOMException("signal timed out", "TimeoutError"));
                    }, milliseconds);
                    return controller.signal;
                },
                writable: true, enumerable: false, configurable: true,
            });
        }

        // The `performance` timeline: user timing (`mark`/`measure`) kept here
        // in JS over `performance.now()`, and resource timing pulled from the
        // context's native log (`__oxide_resourceTimings`, ADR-0044). The
        // navigation and paint entry types are not tracked: they read back
        // as empty, and `PerformanceObserver.supportedEntryTypes` omits them.
        const performance = globalThis.performance;
        const Performance = globalThis.Performance;
        const nativeResourceTimings = globalThis.__oxide_resourceTimings;
        const nativeQueuePerformanceTask = globalThis.__oxide_queuePerformanceTask;
        const nativeObserveResources = globalThis.__oxide_observeResources;
        if (performance && typeof Performance === "function") {
            const proto = Performance.prototype;
            // Every entry's state, keyed by the entry object: the getters read
            // it, so a page cannot forge an entry by writing own properties.
            const slots = new WeakMapCtor();
            // The entry type each subclass's members require: a getter of
            // `PerformanceResourceTiming` called on a mark is an illegal
            // invocation, not `undefined`.
            const BRANDS = {
                PerformanceMark: "mark",
                PerformanceMeasure: "measure",
                PerformanceResourceTiming: "resource",
            };
            const slotOf = (entry, what) => {
                const s = weakMapGet.call(slots, entry);
                if (s === undefined || (what in BRANDS && s.entryType !== BRANDS[what])) {
                    throw new TypeError("Illegal invocation: not a " + what);
                }
                return s;
            };
            let constructing = false;
            const illegal = () => {
                if (!constructing) throw new TypeError("Illegal constructor");
            };
            const getters = (cls, names, what) => {
                for (const name of names) {
                    defineProp(cls.prototype, name, {
                        get: { [name]() { return slotOf(this, what)[name]; } }[name],
                        enumerable: true, configurable: true,
                    });
                }
            };
            const jsonOf = (entry, names) => {
                const s = slotOf(entry, "PerformanceEntry");
                const out = {};
                for (const name of names) out[name] = s[name];
                return out;
            };
            const ENTRY_FIELDS = ["name", "entryType", "startTime", "duration"];

            const PerformanceEntry = function PerformanceEntry() { illegal(); };
            markInterface(PerformanceEntry);
            getters(PerformanceEntry, ENTRY_FIELDS, "PerformanceEntry");
            reflectDefineProperty(globalThis, "PerformanceEntry", {
                value: PerformanceEntry, writable: true, enumerable: false, configurable: true,
            });
            defineProp(PerformanceEntry.prototype, "toJSON", {
                value: function toJSON() { return jsonOf(this, ENTRY_FIELDS); },
                writable: true, enumerable: true, configurable: true,
            });
            const subclass = (name, ctor) => {
                ctor.prototype = objectCreate(PerformanceEntry.prototype, {
                    constructor: { value: ctor, writable: true, configurable: true },
                });
                Object.setPrototypeOf(ctor, PerformanceEntry);
                // An interface object: a writable, configurable, non-enumerable
                // global, like every generated interface.
                reflectDefineProperty(globalThis, name, {
                    value: ctor, writable: true, enumerable: false, configurable: true,
                });
                return ctor;
            };
            const mint = (ctor, slot) => {
                constructing = true;
                let entry;
                try { entry = new ctor(); } finally { constructing = false; }
                weakMapSet.call(slots, entry, objectFreeze(slot));
                return entry;
            };

            // PerformanceTiming attribute names, which a mark may not take and
            // a measure may reference — in a document. A worker has no
            // `performance.timing`: there the names are ordinary mark names,
            // and referring to one that was never marked is a TypeError.
            const timingAttrs = {
                navigationStart: 1, unloadEventStart: 1, unloadEventEnd: 1,
                redirectStart: 1, redirectEnd: 1, fetchStart: 1,
                domainLookupStart: 1, domainLookupEnd: 1, connectStart: 1,
                connectEnd: 1, secureConnectionStart: 1, requestStart: 1,
                responseStart: 1, responseEnd: 1, domLoading: 1, domInteractive: 1,
                domContentLoadedEventStart: 1, domContentLoadedEventEnd: 1,
                domComplete: 1, loadEventStart: 1, loadEventEnd: 1,
            };
            const cloneDetail = (detail) =>
                detail === undefined || detail === null ? null : cloner().cloneLocally(detail, undefined);

            const PerformanceMark = subclass("PerformanceMark", function PerformanceMark(markName, markOptions) {
                if (constructing) return;
                if (new.target === undefined) {
                    throw new TypeError("Failed to construct 'PerformanceMark': Please use the 'new' operator");
                }
                if (arguments.length < 1) {
                    throw new TypeError("Failed to construct 'PerformanceMark': 1 argument required");
                }
                const name = String(markName);
                if (isWindow && timingAttrs[name] === 1) {
                    throw new DOMException(
                        "'" + name + "' is part of the PerformanceTiming interface, and cannot be used as a mark name.",
                        "SyntaxError");
                }
                const options = markOptions === undefined || markOptions === null ? {} : markOptions;
                let startTime = performance.now();
                if (options.startTime !== undefined) {
                    startTime = Number(options.startTime);
                    if (!(startTime >= 0)) {
                        throw new TypeError("Failed to construct 'PerformanceMark': '" + startTime
                            + "' cannot have a negative start time.");
                    }
                }
                weakMapSet.call(slots, this, objectFreeze({
                    name, entryType: "mark", startTime, duration: 0,
                    detail: cloneDetail(options.detail),
                }));
            });
            getters(PerformanceMark, ["detail"], "PerformanceMark");
            const PerformanceMeasure = subclass("PerformanceMeasure", function PerformanceMeasure() { illegal(); });
            getters(PerformanceMeasure, ["detail"], "PerformanceMeasure");

            const RESOURCE_FIELDS = [
                "initiatorType", "deliveryType", "nextHopProtocol", "workerStart",
                "redirectStart", "redirectEnd", "fetchStart", "domainLookupStart",
                "domainLookupEnd", "connectStart", "connectEnd", "secureConnectionStart",
                "requestStart", "firstInterimResponseStart", "responseStart", "responseEnd",
                "transferSize", "encodedBodySize", "decodedBodySize", "responseStatus",
                "renderBlockingStatus", "contentType",
            ];
            const PerformanceResourceTiming = subclass("PerformanceResourceTiming",
                function PerformanceResourceTiming() { illegal(); });
            getters(PerformanceResourceTiming, RESOURCE_FIELDS, "PerformanceResourceTiming");
            defineProp(PerformanceResourceTiming.prototype, "serverTiming", {
                get: function serverTiming() {
                    slotOf(this, "PerformanceResourceTiming");
                    return objectFreeze([]);
                },
                enumerable: true, configurable: true,
            });
            defineProp(PerformanceResourceTiming.prototype, "toJSON", {
                value: function toJSON() {
                    const out = jsonOf(this, ENTRY_FIELDS.concat(RESOURCE_FIELDS));
                    out.serverTiming = [];
                    return out;
                },
                writable: true, enumerable: true, configurable: true,
            });

            // A native record → a `PerformanceResourceTiming`. Without
            // `detailed` (a cross-origin response that failed the timing-allow
            // check) every phase but fetchStart/responseEnd is 0, and so are
            // the sizes, as Resource Timing requires.
            const resourceEntry = (r) => {
                const fetchStart = r.startTime;
                const d = r.detailed;
                const phase = d ? fetchStart : 0;
                const secure = d && /^https:/i.test(r.name) ? fetchStart : 0;
                return mint(PerformanceResourceTiming, {
                    name: r.name, entryType: "resource", startTime: fetchStart,
                    duration: r.responseEnd - fetchStart,
                    initiatorType: r.initiatorType, deliveryType: "", nextHopProtocol: "",
                    workerStart: 0, redirectStart: 0, redirectEnd: 0, fetchStart,
                    domainLookupStart: phase, domainLookupEnd: phase,
                    connectStart: phase, connectEnd: phase, secureConnectionStart: secure,
                    requestStart: phase, firstInterimResponseStart: 0,
                    responseStart: r.responseStart, responseEnd: r.responseEnd,
                    transferSize: r.transferSize, encodedBodySize: r.encodedBodySize,
                    decodedBodySize: r.encodedBodySize, responseStatus: r.responseStatus,
                    renderBlockingStatus: "non-blocking", contentType: r.contentType,
                });
            };

            let userEntries = [];        // mark + measure entries, in order
            let marksByName = new MapCtor();
            let resources = [];
            let resourceLimit = 250;
            let resourceCursor = 0;
            // Registered observers' records, in registration order; how many
            // entries of each type the timeline had no room for.
            let observers = [];
            let dropped = { mark: 0, measure: 0, resource: 0 };
            const navigationStart =
                isWindow ? performance.timing.navigationStart : performance.timeOrigin;
            // Hands a new entry to every observer of its type. Delivery is a
            // task of its own, never part of the call that made the entry.
            const publish = (entry) => {
                const type = slotOf(entry, "PerformanceEntry").entryType;
                let wanted = false;
                for (let i = 0; i < observers.length; i++) {
                    if (observers[i].types.includes(type)) {
                        observers[i].buffer.push(entry);
                        wanted = true;
                    }
                }
                if (wanted) nativeQueuePerformanceTask();
            };
            // Pulls what the context recorded since the last read. An entry
            // started before this document's navigation belongs to the one it
            // replaced; one past the buffer limit is dropped, as Resource
            // Timing does once the buffer is full.
            const pullResources = () => {
                if (typeof nativeResourceTimings !== "function") return;
                const fresh = nativeResourceTimings(resourceCursor);
                const navRel = navigationStart - performance.timeOrigin - 1;
                for (let i = 0; i < fresh.length; i++) {
                    const r = fresh[i];
                    resourceCursor = r.seq;
                    if (r.startTime < navRel) continue;
                    const entry = resourceEntry(r);
                    publish(entry);
                    if (resources.length >= resourceLimit) dropped.resource++;
                    else resources.push(entry);
                }
            };
            // Chronological, stable for equal start times.
            const chronological = (entries) => entries
                .map((e, i) => [e, i])
                .sort((a, b) => (a[0].startTime - b[0].startTime) || (a[1] - b[1]))
                .map((p) => p[0]);
            const timeline = () => {
                pullResources();
                return chronological(userEntries.concat(resources));
            };

            // Resolves a string mark reference to a timestamp: a non-zero
            // PerformanceTiming attribute, a recorded mark, else a SyntaxError.
            // The attribute goes first: no mark on a page can have its name, and
            // a worker's mark that does is still not what the name refers to.
            const resolveMark = (ref) => {
                const name = String(ref);
                if (timingAttrs[name] === 1) {
                    if (!isWindow) {
                        throw new TypeError(
                            "Failed to execute 'measure' on 'Performance': '" + name
                            + "' is part of the PerformanceTiming interface, which a worker does not have.");
                    }
                    const v = performance.timing[name];
                    if (v === 0) {
                        throw new DOMException(
                            "Failed to execute 'measure' on 'Performance': The mark '"
                            + name + "' does not have a non-zero value.", "SyntaxError");
                    }
                    return v - performance.timeOrigin;
                }
                const m = mapGet.call(marksByName, name);
                if (m !== undefined) return m.startTime;
                throw new DOMException(
                    "Failed to execute 'measure' on 'Performance': The mark '"
                    + name + "' does not exist.", "SyntaxError");
            };
            const defMethod = (name, value) => {
                Object.defineProperty(proto, name, {
                    value, writable: true, enumerable: true, configurable: true,
                });
            };
            defMethod("mark", function mark(name, options) {
                if (arguments.length < 1) {
                    throw new TypeError("Failed to execute 'mark' on 'Performance': "
                        + "1 argument required, but only 0 present.");
                }
                const entry = new PerformanceMark(name, options);
                publish(entry);
                userEntries.push(entry);
                mapSet.call(marksByName, entry.name, entry);
                return entry;
            });
            defMethod("measure", function measure(name, startOrOptions, endMark) {
                if (arguments.length < 1) {
                    throw new TypeError("Failed to execute 'measure' on 'Performance': "
                        + "1 argument required, but only 0 present.");
                }
                let startTime = 0;
                let endTime = performance.now();
                let detail = null;
                if (typeof startOrOptions === "string") {
                    startTime = resolveMark(startOrOptions);
                    if (endMark !== undefined) endTime = resolveMark(endMark);
                } else if (startOrOptions && typeof startOrOptions === "object") {
                    const o = startOrOptions;
                    if (typeof o.start === "number") startTime = o.start;
                    else if (typeof o.start === "string") startTime = resolveMark(o.start);
                    if (typeof o.end === "number") endTime = o.end;
                    else if (typeof o.end === "string") endTime = resolveMark(o.end);
                    if (typeof o.duration === "number") {
                        if (o.start !== undefined) endTime = startTime + o.duration;
                        else startTime = endTime - o.duration;
                    }
                    detail = cloneDetail(o.detail);
                }
                const entry = mint(PerformanceMeasure, {
                    name: String(name), entryType: "measure", startTime,
                    duration: endTime - startTime, detail,
                });
                publish(entry);
                userEntries.push(entry);
                return entry;
            });
            defMethod("getEntries", function getEntries() {
                return timeline();
            });
            defMethod("getEntriesByType", function getEntriesByType(type) {
                const t = String(type);
                return timeline().filter((e) => e.entryType === t);
            });
            defMethod("getEntriesByName", function getEntriesByName(name, type) {
                const n = String(name);
                return timeline().filter((e) =>
                    e.name === n && (type === undefined || e.entryType === String(type)));
            });
            const clearBy = (entryType, name) => {
                for (let i = userEntries.length - 1; i >= 0; i--) {
                    const e = userEntries[i];
                    if (e.entryType === entryType && (name === undefined || e.name === String(name))) {
                        userEntries.splice(i, 1);
                        if (entryType === "mark") mapDelete.call(marksByName, e.name);
                    }
                }
            };
            defMethod("clearMarks", function clearMarks(name) { clearBy("mark", name); });
            defMethod("clearMeasures", function clearMeasures(name) { clearBy("measure", name); });
            defMethod("clearResourceTimings", function clearResourceTimings() {
                // Pull first, so what is cleared includes everything finished
                // so far and the next read does not resurrect it.
                pullResources();
                resources = [];
            });
            defMethod("setResourceTimingBufferSize", function setResourceTimingBufferSize(maxSize) {
                if (arguments.length < 1) {
                    throw new TypeError("Failed to execute 'setResourceTimingBufferSize' on "
                        + "'Performance': 1 argument required, but only 0 present.");
                }
                // What has already completed is judged by the old limit.
                pullResources();
                // WebIDL `unsigned long`: ToUint32, so -1 wraps to 2^32 - 1
                // and a non-finite value is 0.
                resourceLimit = Number(maxSize) >>> 0;
            });

            // === PerformanceObserver (ADR-0048) ===
            // Exactly the types this timeline records, so a page can tell that
            // paint, navigation or layout-shift entries will never come.
            const OBSERVABLE = objectFreeze(["mark", "measure", "resource"]);
            let listEntries = null;
            const newEntryList = (entries) => {
                listEntries = entries;
                try { return new PerformanceObserverEntryList(); } finally { listEntries = null; }
            };
            class PerformanceObserverEntryList {
                #entries;
                constructor() {
                    if (listEntries === null) throw new TypeError("Illegal constructor");
                    this.#entries = chronological(listEntries);
                }
                getEntries() { return this.#entries.slice(); }
                getEntriesByType(type) {
                    if (arguments.length < 1) {
                        throw new TypeError("Failed to execute 'getEntriesByType' on "
                            + "'PerformanceObserverEntryList': 1 argument required.");
                    }
                    const t = String(type);
                    return this.#entries.filter((e) => e.entryType === t);
                }
                getEntriesByName(name, type = undefined) {
                    if (arguments.length < 1) {
                        throw new TypeError("Failed to execute 'getEntriesByName' on "
                            + "'PerformanceObserverEntryList': 1 argument required.");
                    }
                    const n = String(name);
                    const t = type === undefined ? undefined : String(type);
                    return this.#entries.filter((e) =>
                        e.name === n && (t === undefined || e.entryType === t));
                }
            }
            interfaceOf(PerformanceObserverEntryList);
            markInterface(PerformanceObserverEntryList);

            // `observe({ entryTypes })` and `observe({ type })` are two modes an
            // observer may not mix. `types` is the union of what it asked for.
            const watchResources = () => {
                nativeObserveResources(observers.some((o) => o.types.includes("resource")));
            };
            class PerformanceObserver {
                #record;
                constructor(callback) {
                    if (typeof callback !== "function") {
                        throw new TypeError("Failed to construct 'PerformanceObserver': "
                            + "The callback provided is not a function.");
                    }
                    this.#record = {
                        observer: this, callback, mode: null, types: [], buffer: [],
                        reportsDropped: false,
                    };
                }
                observe(options = {}) {
                    const record = this.#record;
                    if (options === null) options = {};
                    if (typeof options !== "object" && typeof options !== "function") {
                        throw new TypeError("Failed to execute 'observe' on 'PerformanceObserver': "
                            + "The options are not an object.");
                    }
                    const buffered = options.buffered;
                    let entryTypes = options.entryTypes;
                    if (entryTypes !== undefined) {
                        if (entryTypes === null || (typeof entryTypes !== "object"
                            && typeof entryTypes !== "function")
                            || typeof entryTypes[Symbol.iterator] !== "function") {
                            throw new TypeError("Failed to execute 'observe' on "
                                + "'PerformanceObserver': 'entryTypes' is not a sequence.");
                        }
                        entryTypes = arrayFrom(entryTypes, (t) => String(t));
                    }
                    const type = options.type === undefined ? undefined : String(options.type);
                    if (entryTypes === undefined && type === undefined) {
                        throw new TypeError("Failed to execute 'observe' on 'PerformanceObserver': "
                            + "An observe() call must include either entryTypes or type.");
                    }
                    // `buffered` beside `entryTypes` is ignored, not refused:
                    // the standard throws, but no browser does and pages
                    // written against them pass it.
                    if (entryTypes !== undefined && type !== undefined) {
                        throw new TypeError("Failed to execute 'observe' on 'PerformanceObserver': "
                            + "An observe() call must not include both entryTypes and type.");
                    }
                    const mode = type === undefined ? "multiple" : "single";
                    if (record.mode !== null && record.mode !== mode) {
                        throw new DOMException("This PerformanceObserver has performed observe({"
                            + (record.mode === "single" ? "type" : "entryTypes")
                            + "}), and cannot switch modes.", "InvalidModificationError");
                    }
                    record.mode = mode;
                    // Entries finished before this call are not news to it.
                    pullResources();
                    record.reportsDropped = true;
                    const wanted = (mode === "single" ? [type] : entryTypes)
                        .filter((t) => OBSERVABLE.includes(t));
                    // Nothing this engine records: the call changes nothing.
                    if (wanted.length === 0) return;
                    if (mode === "multiple") record.types = wanted;
                    else if (!record.types.includes(type)) record.types = record.types.concat(wanted);
                    if (!observers.includes(record)) observers.push(record);
                    watchResources();
                    if (mode === "single" && buffered) {
                        const past = timeline().filter((e) => e.entryType === type);
                        record.buffer = record.buffer.concat(past);
                        nativeQueuePerformanceTask();
                    }
                }
                disconnect() {
                    const record = this.#record;
                    observers = observers.filter((o) => o !== record);
                    record.types = [];
                    record.buffer = [];
                    watchResources();
                }
                takeRecords() {
                    const record = this.#record;
                    pullResources();
                    const taken = record.buffer;
                    record.buffer = [];
                    return taken;
                }
            }
            interfaceOf(PerformanceObserver);
            markInterface(PerformanceObserver);
            defineProp(PerformanceObserver, "supportedEntryTypes", {
                get: { supportedEntryTypes() { return OBSERVABLE; } }.supportedEntryTypes,
                enumerable: true, configurable: true,
            });

            // One notification at a time, because a callback may disconnect an
            // observer whose turn has not come. `[callback, observer, list,
            // options]`, or `null` once every observer registered at the start
            // of the task has had its turn.
            let queue = [];
            nextPerformanceNotification = (first) => {
                if (first) {
                    pullResources();
                    queue = observers.slice();
                }
                while (queue.length > 0) {
                    const record = queue.shift();
                    if (record.buffer.length === 0) continue;
                    const list = newEntryList(record.buffer);
                    record.buffer = [];
                    const options = {};
                    if (record.reportsDropped) {
                        record.reportsDropped = false;
                        options.droppedEntriesCount =
                            record.types.reduce((sum, t) => sum + dropped[t], 0);
                    }
                    return [record.callback, record.observer, list, options];
                }
                return null;
            };
        }

        // Native helpers installed by `install_native_helpers`, captured here and
        // deleted from the global so page script never sees the `__oxide_*`
        // surface. `randomBytes` backs `crypto`.
        const nativeRandomBytes = globalThis.__oxide_randomBytes;
        const nativeCssSupports = globalThis.__oxide_cssSupports;
        const nativeCreateObjectURL = globalThis.__oxide_createObjectURL;
        const nativeRevokeObjectURL = globalThis.__oxide_revokeObjectURL;

        const def = (target, name, value) => {
            reflectDefineProperty(target, name, {
                value, writable: true, enumerable: true, configurable: true,
            });
        };
        const defGlobal = (name, value) => {
            if (globalThis[name] === undefined) {
                reflectDefineProperty(globalThis, name, {
                    value, writable: true, enumerable: true, configurable: true,
                });
            }
        };

        // === crypto (getRandomValues + randomUUID) ===
        // A non-cryptographic-strength note does not apply: `__oxide_randomBytes`
        // draws from the OS CSPRNG. `crypto.subtle` is not implemented (v1).
        if (typeof nativeRandomBytes === "function" && globalThis.crypto === undefined) {
            const hex = [];
            for (let i = 0; i < 256; i++) hex.push((i < 16 ? "0" : "") + i.toString(16));
            let making = true;
            class Crypto {
                #brand;
                constructor() {
                    if (!making) throw new TypeError("Illegal constructor");
                }
                getRandomValues(array) {
                    // The read is the brand check: it throws for anything that
                    // is not a `Crypto`.
                    this.#brand;
                    if (arguments.length < 1) {
                        throw new TypeError("Failed to execute 'getRandomValues' on 'Crypto': "
                            + "1 argument required, but only 0 present.");
                    }
                    if (!abIsView(array)) {
                        throw new TypeError("Failed to execute 'getRandomValues' on 'Crypto': "
                            + "parameter 1 is not of type 'ArrayBufferView'.");
                    }
                    if (array instanceof DataView || array instanceof Float16Array
                        || array instanceof Float32Array || array instanceof Float64Array) {
                        throw new DOMException(
                            "Failed to execute 'getRandomValues' on 'Crypto': The provided "
                            + "ArrayBufferView is not an integer-typed array.", "TypeMismatchError");
                    }
                    const byteLength = array.byteLength;
                    if (byteLength > 65536) {
                        throw new DOMException(
                            "Failed to execute 'getRandomValues' on 'Crypto': The ArrayBufferView's "
                            + "byte length exceeds the number of bytes of entropy available.",
                            "QuotaExceededError");
                    }
                    const bytes = nativeRandomBytes(byteLength);
                    const dest = new Uint8Array(array.buffer, array.byteOffset, byteLength);
                    for (let i = 0; i < byteLength; i++) dest[i] = bytes[i];
                    return array;
                }
                randomUUID() {
                    this.#brand;
                    const b = nativeRandomBytes(16);
                    b[6] = (b[6] & 0x0f) | 0x40; // version 4
                    b[8] = (b[8] & 0x3f) | 0x80; // variant 10xx
                    return hex[b[0]] + hex[b[1]] + hex[b[2]] + hex[b[3]] + "-"
                        + hex[b[4]] + hex[b[5]] + "-" + hex[b[6]] + hex[b[7]] + "-"
                        + hex[b[8]] + hex[b[9]] + "-"
                        + hex[b[10]] + hex[b[11]] + hex[b[12]] + hex[b[13]] + hex[b[14]] + hex[b[15]];
                }
            }
            interfaceOf(Crypto);
            markInterface(Crypto);
            const cryptoObj = new Crypto();
            making = false;
            defineProp(globalThis, "crypto",
                getOwnPropDesc({ get crypto() { return cryptoObj; } }, "crypto"));
        }

        // === CSS namespace (escape + supports) ===
        // A WebIDL `namespace`, which the codegen does not emit, so it is built
        // here: a plain object off %Object.prototype%, a non-enumerable global,
        // enumerable operations. `escape` is pure string work and lives in JS
        // on purpose — it must see UTF-16 code units, and a lone surrogate has
        // to come back unchanged, which a round trip through a Rust `String`
        // would turn into U+FFFD. `supports` is stylo's own `@supports`
        // evaluator, so the method and the at-rule cannot disagree.
        if (typeof nativeCssSupports === "function" && globalThis.CSS === undefined) {
            const hexEscape = (unit) => "\\" + unit.toString(16) + " ";
            // WebIDL's DOMString conversion, which throws on a Symbol. A
            // template literal runs ToString; `String(x)` would not throw, and
            // would turn `Symbol("a")` into the string "Symbol(a)".
            const domString = (value) => `${value}`;
            // CSSOM "serialize an identifier".
            const escape = function escape(ident) {
                if (arguments.length < 1) {
                    throw new TypeError("CSS.escape: 1 argument required, but only 0 present.");
                }
                const s = domString(ident);
                const length = s.length;
                const first = length > 0 ? s.charCodeAt(0) : 0;
                let out = "";
                for (let i = 0; i < length; i++) {
                    const unit = s.charCodeAt(i);
                    if (unit === 0) {
                        out += "\uFFFD";
                    } else if ((unit >= 0x01 && unit <= 0x1f) || unit === 0x7f
                        || (i === 0 && unit >= 0x30 && unit <= 0x39)
                        || (i === 1 && unit >= 0x30 && unit <= 0x39 && first === 0x2d)) {
                        out += hexEscape(unit);
                    } else if (i === 0 && length === 1 && unit === 0x2d) {
                        out += "\\" + s[i];
                    } else if (unit >= 0x80 || unit === 0x2d || unit === 0x5f
                        || (unit >= 0x30 && unit <= 0x39)
                        || (unit >= 0x41 && unit <= 0x5a)
                        || (unit >= 0x61 && unit <= 0x7a)) {
                        out += s[i];
                    } else {
                        out += "\\" + s[i];
                    }
                }
                return out;
            };
            // Overloaded on argument count: `supports(property, value)` and
            // `supports(conditionText)`. Both stringify like a DOMString. One
            // declared parameter, because an overload set's `length` is its
            // shortest form's required count.
            const supports = function supports(propertyOrCondition) {
                if (arguments.length < 1) {
                    throw new TypeError("CSS.supports: 1 argument required, but only 0 present.");
                }
                const first = domString(propertyOrCondition);
                if (arguments.length === 1) {
                    return nativeCssSupports(first, null);
                }
                return nativeCssSupports(first, domString(arguments[1]));
            };
            const cssObj = objectCreate(ObjectProto);
            def(cssObj, "escape", escape);
            def(cssObj, "supports", supports);
            reflectDefineProperty(cssObj, Symbol.toStringTag,
                { value: "CSS", writable: false, enumerable: false, configurable: true });
            reflectDefineProperty(globalThis, "CSS", {
                value: cssObj, writable: true, enumerable: false, configurable: true,
            });
        }

        // === URL.createObjectURL / revokeObjectURL (ADR-0042) ===
        // WebIDL static operations, which the codegen does not emit, so they
        // are defined on the generated constructor here: writable,
        // enumerable, configurable, like any operation.
        if (typeof nativeCreateObjectURL === "function" && typeof globalThis.URL === "function") {
            const URLCtor = globalThis.URL;
            def(URLCtor, "createObjectURL", function createObjectURL(obj) {
                if (arguments.length < 1) {
                    throw new TypeError("URL.createObjectURL: 1 argument required, but only 0 present.");
                }
                return nativeCreateObjectURL(obj);
            });
            def(URLCtor, "revokeObjectURL", function revokeObjectURL(url) {
                if (arguments.length < 1) {
                    throw new TypeError("URL.revokeObjectURL: 1 argument required, but only 0 present.");
                }
                nativeRevokeObjectURL(`${url}`);
            });
        }

        // === TextEncoder / TextDecoder (UTF-8 only) ===
        if (globalThis.TextEncoder === undefined) {
            class TextEncoder {
                get encoding() { return "utf-8"; }
                encode(input) {
                    const str = input === undefined ? "" : StringCtor(input);
                    const out = [];
                    for (let i = 0; i < str.length; i++) {
                        let cp = str.charCodeAt(i);
                        if (cp >= 0xD800 && cp <= 0xDBFF) {
                            const lo = i + 1 < str.length ? str.charCodeAt(i + 1) : 0;
                            if (lo >= 0xDC00 && lo <= 0xDFFF) {
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                i++;
                            } else { cp = 0xFFFD; }
                        } else if (cp >= 0xDC00 && cp <= 0xDFFF) {
                            cp = 0xFFFD;
                        }
                        if (cp < 0x80) {
                            out.push(cp);
                        } else if (cp < 0x800) {
                            out.push(0xC0 | (cp >> 6), 0x80 | (cp & 0x3F));
                        } else if (cp < 0x10000) {
                            out.push(0xE0 | (cp >> 12), 0x80 | ((cp >> 6) & 0x3F), 0x80 | (cp & 0x3F));
                        } else {
                            out.push(0xF0 | (cp >> 18), 0x80 | ((cp >> 12) & 0x3F),
                                0x80 | ((cp >> 6) & 0x3F), 0x80 | (cp & 0x3F));
                        }
                    }
                    return Uint8Array.from(out);
                }
                encodeInto(source, dest) {
                    const bytes = this.encode(source);
                    const n = Math.min(bytes.length, dest.length);
                    for (let i = 0; i < n; i++) dest[i] = bytes[i];
                    // `read` (code units consumed) ≈ written when it all fits; the
                    // partial-fill code-unit accounting is approximate (v1).
                    return objectFreeze({ read: source === undefined ? 0 : StringCtor(source).length, written: n });
                }
            }
            reflectDefineProperty(TextEncoder.prototype, Symbol.toStringTag,
                { value: "TextEncoder", writable: false, enumerable: false, configurable: true });
            defGlobal("TextEncoder", TextEncoder);
            markInterface(TextEncoder);
        }
        if (globalThis.TextDecoder === undefined) {
            const toBytes = (input) => {
                if (input === undefined) return new Uint8Array(0);
                if (input instanceof ArrayBufferCtor) return new Uint8Array(input);
                if (abIsView(input)) return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
                throw new TypeError("TextDecoder.decode: input is not a BufferSource");
            };
            class TextDecoder {
                #fatal; #ignoreBOM; #label;
                constructor(label, options) {
                    this.#label = label === undefined ? "utf-8" : StringCtor(label).toLowerCase().trim();
                    if (this.#label !== "utf-8" && this.#label !== "utf8" && this.#label !== "unicode-1-1-utf-8") {
                        throw new RangeError("TextDecoder: only utf-8 is supported");
                    }
                    this.#fatal = !!(options && options.fatal);
                    this.#ignoreBOM = !!(options && options.ignoreBOM);
                }
                get encoding() { return "utf-8"; }
                get fatal() { return this.#fatal; }
                get ignoreBOM() { return this.#ignoreBOM; }
                decode(input) {
                    const bytes = toBytes(input);
                    let out = "";
                    let i = 0;
                    const n = bytes.length;
                    while (i < n) {
                        const b0 = bytes[i];
                        let cp, len;
                        if (b0 < 0x80) { cp = b0; len = 1; }
                        else if ((b0 & 0xE0) === 0xC0) { cp = b0 & 0x1F; len = 2; }
                        else if ((b0 & 0xF0) === 0xE0) { cp = b0 & 0x0F; len = 3; }
                        else if ((b0 & 0xF8) === 0xF0) { cp = b0 & 0x07; len = 4; }
                        else { if (this.#fatal) throw new TypeError("TextDecoder: invalid UTF-8"); out += "�"; i++; continue; }
                        if (i + len > n) { if (this.#fatal) throw new TypeError("TextDecoder: truncated UTF-8"); out += "�"; break; }
                        let ok = true;
                        for (let k = 1; k < len; k++) {
                            const bk = bytes[i + k];
                            if ((bk & 0xC0) !== 0x80) { ok = false; break; }
                            cp = (cp << 6) | (bk & 0x3F);
                        }
                        if (!ok || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF)
                            || (len === 2 && cp < 0x80) || (len === 3 && cp < 0x800)
                            || (len === 4 && cp < 0x10000)) {
                            if (this.#fatal) throw new TypeError("TextDecoder: malformed UTF-8");
                            out += "�"; i++; continue;
                        }
                        out += String.fromCodePoint(cp);
                        i += len;
                    }
                    if (!this.#ignoreBOM && out.charCodeAt(0) === 0xFEFF) out = out.slice(1);
                    return out;
                }
            }
            reflectDefineProperty(TextDecoder.prototype, Symbol.toStringTag,
                { value: "TextDecoder", writable: false, enumerable: false, configurable: true });
            defGlobal("TextDecoder", TextDecoder);
            markInterface(TextDecoder);
        }

        // === requestIdleCallback / cancelIdleCallback ===
        // Shim over `setTimeout`; the deadline reports a fixed 50 ms budget.
        if (isWindow && globalThis.requestIdleCallback === undefined) {
            const idleTimers = new MapCtor();
            let idleHandle = 0;
            defGlobal("requestIdleCallback", function requestIdleCallback(callback, options) {
                if (typeof callback !== "function") {
                    throw new TypeError("requestIdleCallback: callback is not a function");
                }
                const id = ++idleHandle;
                const start = performance.now();
                const timeout = options && typeof options.timeout === "number" ? options.timeout : 0;
                const timerId = globalThis.setTimeout(() => {
                    mapDelete.call(idleTimers, id);
                    const didTimeout = timeout > 0 && (performance.now() - start) >= timeout;
                    callback(objectFreeze({
                        didTimeout,
                        timeRemaining() { return Math.max(0, 50 - (performance.now() - start)); },
                    }));
                }, 1);
                mapSet.call(idleTimers, id, timerId);
                return id;
            });
            defGlobal("cancelIdleCallback", function cancelIdleCallback(id) {
                const timerId = mapGet.call(idleTimers, id);
                if (timerId !== undefined) {
                    globalThis.clearTimeout(timerId);
                    mapDelete.call(idleTimers, id);
                }
            });
        }

        // === Web Storage: the named-property surface ===
        // `Storage`, `localStorage` and `sessionStorage` are installed from Rust
        // (ADR-0027 D13) — the data lives in a `StorageArea` a whole browsing
        // context can share, and `Storage` is a real IDL interface, so
        // `localStorage instanceof Storage` (VueUse's `useStorage` brand-checks)
        // and monkey-patching `Storage.prototype.setItem` (every analytics
        // wrapper) work because that is genuinely the prototype in use.
        //
        // What stays here is the part WebIDL calls a named getter/setter/deleter
        // and this codegen has no way to express: `s.foo`, `delete s.foo`,
        // `Object.keys(s)`. It is a Proxy *over the Rust-backed instance*, so
        // every trap goes through the same `getItem`/`setItem`/`key` the methods
        // do — one source of truth, no shadow copy to drift.
        //
        // `Storage` has no `[LegacyOverrideBuiltIns]`, so anything on the
        // prototype chain wins over a stored key of the same name:
        // `localStorage.length` is the item count even after
        // `setItem("length", …)`.
        if (isWindow) wrapStorageGlobals();

        // === StorageEvent ===
        // Constructible by script (VueUse mints one on every `useStorage` write)
        // *and* fired by the engine: when a sibling page of the same browsing
        // context and origin writes, `dispatch_storage_event` mints one through
        // this constructor and dispatches it at the window (ADR-0027 D13). Still
        // a bootstrap class rather than a generated interface because it carries
        // no host state — it is an `Event` subclass with five readonly fields.
        if (isWindow && globalThis.StorageEvent === undefined && typeof globalThis.Event === "function") {
            const orNull = (v) => v === undefined || v === null ? null : StringCtor(v);
            class StorageEvent extends globalThis.Event {
                #key; #oldValue; #newValue; #url; #storageArea;
                constructor(type, init) {
                    super(type, init);
                    const d = init === undefined || init === null ? {} : init;
                    this.#key = orNull(d.key);
                    this.#oldValue = orNull(d.oldValue);
                    this.#newValue = orNull(d.newValue);
                    this.#url = d.url === undefined || d.url === null ? "" : StringCtor(d.url);
                    this.#storageArea = d.storageArea === undefined ? null : d.storageArea;
                }
                get key() { return this.#key; }
                get oldValue() { return this.#oldValue; }
                get newValue() { return this.#newValue; }
                get url() { return this.#url; }
                get storageArea() { return this.#storageArea; }
            }
            reflectDefineProperty(StorageEvent.prototype, Symbol.toStringTag,
                { value: "StorageEvent", writable: false, enumerable: false, configurable: true });
            defGlobal("StorageEvent", StorageEvent);
        }
        // Capture whatever `StorageEvent` ended up global, before page script
        // can replace it — this is what the engine dispatches through.
        captureStorageEvent();

        // === NodeIterator / TreeWalker ===
        // Pure-JS DOM traversal over the existing Node navigation accessors,
        // required by Angular hydration (`createNodeIterator` over SHOW_COMMENT
        // markers). Direct construction is illegal (WebIDL: no constructor); the
        // guard token lets only `createNodeIterator`/`createTreeWalker` build one.
        if (globalThis.NodeIterator === undefined && globalThis.Document !== undefined) {
            const TOKEN = {};
            const FILTER_ACCEPT = 1, FILTER_REJECT = 2, FILTER_SKIP = 3;
            const showBit = (nodeType) => (nodeType >= 1 && nodeType <= 32) ? (1 << (nodeType - 1)) : 0;
            const normalizeWhatToShow = (v) => v === undefined ? 0xFFFFFFFF : (v >>> 0);
            const normalizeFilter = (f) => {
                if (f === undefined || f === null) return null;
                if (typeof f === "function" || typeof f === "object") return f;
                return null;
            };
            // `1 << (nodeType-1) & whatToShow`; `whatToShow` is masked to 32 bits.
            const bitMatch = (whatToShow, nodeType) => (showBit(nodeType) & whatToShow) !== 0;

            class NodeIterator {
                #root; #ref; #before; #show; #filter; #active = false;
                constructor(token, root, whatToShow, filter) {
                    if (token !== TOKEN) throw new TypeError("Illegal constructor");
                    this.#root = root; this.#ref = root; this.#before = true;
                    this.#show = whatToShow; this.#filter = filter;
                }
                get root() { return this.#root; }
                get referenceNode() { return this.#ref; }
                get pointerBeforeReferenceNode() { return this.#before; }
                get whatToShow() { return this.#show; }
                get filter() { return this.#filter; }
                #accept(node) {
                    if (!bitMatch(this.#show, node.nodeType)) return FILTER_SKIP;
                    if (this.#filter === null) return FILTER_ACCEPT;
                    if (this.#active) {
                        throw new DOMException("NodeIterator filter is already running", "InvalidStateError");
                    }
                    this.#active = true;
                    try {
                        return typeof this.#filter === "function"
                            ? this.#filter(node) : this.#filter.acceptNode(node);
                    } finally { this.#active = false; }
                }
                #following(node) {
                    if (node.firstChild) return node.firstChild;
                    let n = node;
                    while (n) {
                        if (n === this.#root) return null;
                        if (n.nextSibling) return n.nextSibling;
                        n = n.parentNode;
                    }
                    return null;
                }
                #preceding(node) {
                    if (node === this.#root) return null;
                    if (node.previousSibling) {
                        let n = node.previousSibling;
                        while (n.lastChild) n = n.lastChild;
                        return n;
                    }
                    return node.parentNode;
                }
                #traverse(next) {
                    let node = this.#ref;
                    let before = this.#before;
                    for (;;) {
                        if (next) {
                            if (!before) { node = this.#following(node); if (node === null) return null; }
                            before = false;
                        } else {
                            if (before) { node = this.#preceding(node); if (node === null) return null; }
                            before = true;
                        }
                        if (this.#accept(node) === FILTER_ACCEPT) break;
                    }
                    this.#ref = node; this.#before = before;
                    return node;
                }
                nextNode() { return this.#traverse(true); }
                previousNode() { return this.#traverse(false); }
                detach() {}
            }

            class TreeWalker {
                #root; #current; #show; #filter; #active = false;
                constructor(token, root, whatToShow, filter) {
                    if (token !== TOKEN) throw new TypeError("Illegal constructor");
                    this.#root = root; this.#current = root;
                    this.#show = whatToShow; this.#filter = filter;
                }
                get root() { return this.#root; }
                get whatToShow() { return this.#show; }
                get filter() { return this.#filter; }
                get currentNode() { return this.#current; }
                set currentNode(node) {
                    if (node === null || node === undefined) throw new TypeError("currentNode cannot be null");
                    this.#current = node;
                }
                #accept(node) {
                    if (!bitMatch(this.#show, node.nodeType)) return FILTER_SKIP;
                    if (this.#filter === null) return FILTER_ACCEPT;
                    if (this.#active) {
                        throw new DOMException("TreeWalker filter is already running", "InvalidStateError");
                    }
                    this.#active = true;
                    try {
                        return typeof this.#filter === "function"
                            ? this.#filter(node) : this.#filter.acceptNode(node);
                    } finally { this.#active = false; }
                }
                parentNode() {
                    let node = this.#current;
                    while (node !== null && node !== this.#root) {
                        node = node.parentNode;
                        if (node !== null && this.#accept(node) === FILTER_ACCEPT) {
                            this.#current = node; return node;
                        }
                    }
                    return null;
                }
                #child(first) {
                    let node = first ? this.#current.firstChild : this.#current.lastChild;
                    while (node !== null) {
                        const result = this.#accept(node);
                        if (result === FILTER_ACCEPT) { this.#current = node; return node; }
                        if (result === FILTER_SKIP) {
                            const child = first ? node.firstChild : node.lastChild;
                            if (child !== null) { node = child; continue; }
                        }
                        for (;;) {
                            const sibling = first ? node.nextSibling : node.previousSibling;
                            if (sibling !== null) { node = sibling; break; }
                            const parent = node.parentNode;
                            if (parent === null || parent === this.#root || parent === this.#current) return null;
                            node = parent;
                        }
                    }
                    return null;
                }
                firstChild() { return this.#child(true); }
                lastChild() { return this.#child(false); }
                #sibling(next) {
                    let node = this.#current;
                    if (node === this.#root) return null;
                    for (;;) {
                        let sibling = next ? node.nextSibling : node.previousSibling;
                        while (sibling !== null) {
                            node = sibling;
                            const result = this.#accept(node);
                            if (result === FILTER_ACCEPT) { this.#current = node; return node; }
                            sibling = next ? node.firstChild : node.lastChild;
                            if (result === FILTER_REJECT || sibling === null) {
                                sibling = next ? node.nextSibling : node.previousSibling;
                            }
                        }
                        node = node.parentNode;
                        if (node === null || node === this.#root) return null;
                        if (this.#accept(node) === FILTER_ACCEPT) return null;
                    }
                }
                nextSibling() { return this.#sibling(true); }
                previousSibling() { return this.#sibling(false); }
                nextNode() {
                    let node = this.#current;
                    let result = FILTER_ACCEPT;
                    for (;;) {
                        while (result !== FILTER_REJECT && node.firstChild !== null) {
                            node = node.firstChild;
                            result = this.#accept(node);
                            if (result === FILTER_ACCEPT) { this.#current = node; return node; }
                        }
                        let temporary = node;
                        let sibling = null;
                        while (temporary !== null) {
                            if (temporary === this.#root) return null;
                            sibling = temporary.nextSibling;
                            if (sibling !== null) { node = sibling; break; }
                            temporary = temporary.parentNode;
                        }
                        if (temporary === null) return null;
                        result = this.#accept(node);
                        if (result === FILTER_ACCEPT) { this.#current = node; return node; }
                    }
                }
                previousNode() {
                    let node = this.#current;
                    while (node !== this.#root) {
                        let sibling = node.previousSibling;
                        while (sibling !== null) {
                            node = sibling;
                            let result = this.#accept(node);
                            while (result !== FILTER_REJECT && node.lastChild !== null) {
                                node = node.lastChild;
                                result = this.#accept(node);
                            }
                            if (result === FILTER_ACCEPT) { this.#current = node; return node; }
                            sibling = node.previousSibling;
                        }
                        if (node === this.#root || node.parentNode === null) return null;
                        node = node.parentNode;
                        if (this.#accept(node) === FILTER_ACCEPT) { this.#current = node; return node; }
                    }
                    return null;
                }
            }

            for (const [Ctor, tag] of [[NodeIterator, "NodeIterator"], [TreeWalker, "TreeWalker"]]) {
                reflectDefineProperty(Ctor.prototype, Symbol.toStringTag,
                    { value: tag, writable: false, enumerable: false, configurable: true });
                defGlobal(tag, Ctor);
                markInterface(Ctor);
            }

            const docProto = globalThis.Document.prototype;
            def(docProto, "createNodeIterator", function createNodeIterator(root, whatToShow, filter) {
                if (root === undefined || root === null) {
                    throw new TypeError("createNodeIterator: root is not a Node");
                }
                return new NodeIterator(TOKEN, root, normalizeWhatToShow(whatToShow), normalizeFilter(filter));
            });
            def(docProto, "createTreeWalker", function createTreeWalker(root, whatToShow, filter) {
                if (root === undefined || root === null) {
                    throw new TypeError("createTreeWalker: root is not a Node");
                }
                return new TreeWalker(TOKEN, root, normalizeWhatToShow(whatToShow), normalizeFilter(filter));
            });
        }

        // === Streams, and `Response.body` over them (ADR-0048) ===
        const { oneChunkStream, isReadableStream } = installStreams({
            AbortController, AbortSignal, markInterface,
            addEventListener: globalThis.EventTarget.prototype.addEventListener,
            removeEventListener: globalThis.EventTarget.prototype.removeEventListener,
        });
        readableStreamCheck = isReadableStream;
        // The body is buffered natively, so the stream yields it as one chunk
        // on the first read; taking (or cancelling) it marks the body used.
        const ResponseProto = globalThis.Response.prototype;
        const responseArrayBuffer = ResponseProto.arrayBuffer;
        const responseBodyUsed = getOwnPropDesc(ResponseProto, "bodyUsed").get;
        const bodies = new WeakMapCtor(); // `[SameObject]`
        const bodyOf = (response) => {
            const known = weakMapGet.call(bodies, response);
            if (known !== undefined) return known;
            const take = () => promiseThen.call(responseArrayBuffer.call(response),
                (buffer) => (buffer.byteLength === 0 ? undefined : new Uint8ArrayCtor(buffer)));
            const stream = oneChunkStream(take, () => {
                promiseThen.call(responseArrayBuffer.call(response), undefined, () => {});
            });
            weakMapSet.call(bodies, response, stream);
            return stream;
        };
        reflectDefineProperty(ResponseProto, "body", {
            get: { body() {
                // The brand check: throws for anything but a `Response`.
                responseBodyUsed.call(this);
                return bodyOf(this);
            } }.body,
            enumerable: true, configurable: true,
        });

        // The `__oxide_*` helpers have been captured into locals; hide them.
        reflectDeleteProperty(globalThis, "__oxide_randomBytes");
        reflectDeleteProperty(globalThis, "__oxide_cssSupports");
        reflectDeleteProperty(globalThis, "__oxide_createObjectURL");
        reflectDeleteProperty(globalThis, "__oxide_revokeObjectURL");
        reflectDeleteProperty(globalThis, "__oxide_resourceTimings");
        reflectDeleteProperty(globalThis, "__oxide_queuePerformanceTask");
        reflectDeleteProperty(globalThis, "__oxide_observeResources");
    };

    // URLSearchParams pair iteration, built on a native `snapshot(params)`
    // that returns the current `[[name, value], …]` list.
    const installParamsIterable = (proto, snapshot) => {
        const entries = function () { return snapshot(this)[Symbol.iterator](); };
        const keys = function () { return snapshot(this).map((e) => e[0])[Symbol.iterator](); };
        const values = function () { return snapshot(this).map((e) => e[1])[Symbol.iterator](); };
        const forEach = function (cb, thisArg) {
            if (typeof cb !== "function") {
                throw new TypeError("URLSearchParams.forEach: callback is not a function");
            }
            for (const [k, v] of snapshot(this)) cb.call(thisArg, v, k, this);
        };
        const desc = (value) => ({ value, writable: true, enumerable: true, configurable: true });
        Object.defineProperty(proto, "entries", desc(entries));
        Object.defineProperty(proto, "keys", desc(keys));
        Object.defineProperty(proto, "values", desc(values));
        Object.defineProperty(proto, "forEach", desc(forEach));
        Object.defineProperty(proto, Symbol.iterator, {
            value: entries, writable: true, enumerable: false, configurable: true,
        });
    };

    // Wraps the Rust-installed `localStorage`/`sessionStorage` in the Proxy that
    // provides their named-property surface. Called once, from
    // `installLateGlobals`: a navigation re-points the Rust-side handle these
    // wrap rather than replacing them, so the globals never need redefining.
    // `storageKeys(store)` is a native helper passed in from Rust, never
    // exposed as a property: it returns the whole key list in one pass.
    let storageKeys = null;
    const setStorageKeys = (fn) => { storageKeys = fn; };

    const wrapStorageGlobals = () => {
        // Pristine references to the host methods, captured once. The traps
        // implement the *named property* surface, which in a browser is defined
        // directly on the storage object and is independent of `getItem`/
        // `setItem`. Routing the traps through the patchable prototype would
        // make `Storage.prototype.getItem = function (k) { return this[k]; }` —
        // a plausible polyfill — recurse into the `get` trap until the stack
        // blows, and would make a write-counting wrapper double-count
        // `localStorage.x = 1`.
        const StorageProto = globalThis.Storage && globalThis.Storage.prototype;
        if (!StorageProto) return;
        const rawGet = StorageProto.getItem;
        const rawSet = StorageProto.setItem;
        const rawRemove = StorageProto.removeItem;
        for (const name of ["localStorage", "sessionStorage"]) {
            const backing = globalThis[name];
            if (backing === undefined || backing === null) continue;
            const proxy = new Proxy(backing, {
                get(t, prop, receiver) {
                    if (typeof prop === "symbol" || reflectHas(t, prop)) {
                        return reflectGet(t, prop, receiver);
                    }
                    const v = rawGet.call(t, prop);
                    return v === null ? undefined : v;
                },
                set(t, prop, value) {
                    // A member name is never shadowed by a stored key.
                    if (typeof prop === "symbol" || reflectHas(t, prop)) return true;
                    rawSet.call(t, StringCtor(prop), StringCtor(value));
                    return true;
                },
                has(t, prop) {
                    if (typeof prop === "symbol" || reflectHas(t, prop)) return true;
                    return rawGet.call(t, prop) !== null;
                },
                deleteProperty(t, prop) {
                    if (typeof prop !== "symbol") rawRemove.call(t, StringCtor(prop));
                    return true;
                },
                // One native call, not `length` + n × `key(i)`: the backing
                // store is a BTreeMap, so `key(i)` is a walk from the start and
                // takes the area's lock each time — enumerating 5000 keys that
                // way is ~12.5M steps and 5000 lock round trips on a mutex a
                // whole browsing context contends on.
                ownKeys(t) {
                    return storageKeys(t);
                },
                getOwnPropertyDescriptor(t, prop) {
                    if (typeof prop !== "symbol") {
                        const v = rawGet.call(t, prop);
                        if (v !== null) {
                            return { value: v, writable: true, enumerable: true, configurable: true };
                        }
                    }
                    return reflectGetOwnPropertyDescriptor(t, prop);
                },
            });
            reflectDefineProperty(globalThis, name, {
                value: proxy, writable: false, enumerable: true, configurable: true,
            });
        }
    };

    // `new StorageEvent("storage", init)` from Rust: the engine fires one at a
    // page when a *sibling* of the same context and origin writes (ADR-0027
    // D13). Captured here so a page that replaces the global `StorageEvent`
    // cannot change what the engine dispatches.
    // Captured at install time, not read from the global on each dispatch:
    // `defGlobal` leaves `StorageEvent` writable, so resolving it lazily would
    // let page script substitute its own constructor and have it invoked from a
    // Rust-driven dispatch point. `installLateGlobals` fills this in, because
    // that is where `StorageEvent` is defined.
    let StorageEventCtor = null;
    const captureStorageEvent = () => { StorageEventCtor = globalThis.StorageEvent; };
    const newStorageEvent = (init) => new StorageEventCtor("storage", init);

    return {
        kin: shared, wrapperMap: shared.wrappers, cacheGet, cacheSet, newWeakRef, derefWeakRef,
        giveToHold,
        collectionProxy, windowProxies, installIterable, installValueIterator, adoptedSheetsProxy,
        setToStringTag, setUnscopables, makeDomException,
        jsonParse, serialize, detach, deserialize, transferOf,
        makePromise, resolvedPromise, recordPairs, installParamsIterable,
        freeze, initStyleProps, styleProxy, datasetProxy, deleteProperty,
        blobParts, bufferSource, isReadableStream, throwValue, formatLastModified,
        whenRejected, addTold, takeTold, queueCallback,
        ceConstruct, installLateGlobals, enqueueMicrotask, newStorageEvent,
        setStorageKeys, performanceNotification,
        objectPrototype: Object.prototype,
    };
})
