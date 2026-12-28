// The Internationalization API as a page finds it (ADR-0062): the constructors
// of `Intl`, their prototypes and the methods of other built-ins that ECMA-402
// replaces, with the names, lengths and attributes the standard gives them.
//
// None of it does anything itself. Most pages never format a date, so all this
// realm pays for is the names: what is behind them, `intl.js`, is evaluated the
// first time one of them is used. By then the page may have replaced any
// built-in, which is why those that `intl.js` works with are captured here.
((load) => {
    "use strict";

    const { create, defineProperty, getPrototypeOf } = Object;
    const TypedArrayProto = getPrototypeOf(Uint8Array.prototype);
    const captured = {
        __proto__: null,
        ObjectCtor: Object, StringCtor: String, TypeErrorCtor: TypeError,
        RangeErrorCtor: RangeError, SymbolCtor: Symbol, DateCtor: Date,
        toPrimitive: Symbol.toPrimitive, toStringTag: Symbol.toStringTag,
        iterator: Symbol.iterator,
        create, defineProperty: Reflect.defineProperty, getPrototypeOf,
        setPrototypeOf: Object.setPrototypeOf, ownNames: Object.getOwnPropertyNames,
        apply: Reflect.apply, isNaN: Number.isNaN, isFinite: Number.isFinite, objectIs: Object.is,
        min: Math.min, max: Math.max, floor: Math.floor, trunc: Math.trunc,
        hasInstance: Function.prototype[Symbol.hasInstance],
        numberValueOf: Number.prototype.valueOf, bigintValueOf: BigInt.prototype.valueOf,
        now: Date.now, dateValueOf: Date.prototype.valueOf,
        timezoneOffset: Date.prototype.getTimezoneOffset,
        slice: String.prototype.slice, isWellFormed: String.prototype.isWellFormed,
        toWellFormed: String.prototype.toWellFormed, codePointAt: String.prototype.codePointAt,
        toUpperCase: String.prototype.toUpperCase, toLowerCase: String.prototype.toLowerCase,
        ObjectProto: Object.prototype, IteratorProto: Iterator.prototype,
        typedArrayLength: Object.getOwnPropertyDescriptor(TypedArrayProto, "length").get,
        typedArrayAt: TypedArrayProto.at,
        constructors: create(null),
    };
    let loaded;
    const intl = () => (loaded ??= load(captured));

    // A parameter with a default ends what counts for the `length` of a
    // function: the standard has none of the optional ones in there.
    function Collator(locales = undefined, options) {
        return intl().Collator.create(this, new.target, locales, options);
    }
    function DateTimeFormat(locales = undefined, options) {
        return intl().DateTimeFormat.create(this, new.target, locales, options);
    }
    function NumberFormat(locales = undefined, options) {
        return intl().NumberFormat.create(this, new.target, locales, options);
    }
    // These three work without `new` as well, which a class does not. Their
    // methods come from one all the same: it makes them hidden.
    const members = [Collator, class {
        static supportedLocalesOf(locales, options = undefined) {
            return intl().supportedLocalesOf(locales, options);
        }
        get compare() { return intl().Collator.compare(this); }
        resolvedOptions() { return intl().Collator.resolvedOptions(this); }
    }, DateTimeFormat, class {
        static supportedLocalesOf(locales, options = undefined) {
            return intl().supportedLocalesOf(locales, options);
        }
        get format() { return intl().DateTimeFormat.format(this); }
        formatToParts(date) { return intl().DateTimeFormat.formatToParts(this, date); }
        formatRange(startDate, endDate) {
            return intl().DateTimeFormat.formatRange(this, startDate, endDate);
        }
        formatRangeToParts(startDate, endDate) {
            return intl().DateTimeFormat.formatRangeToParts(this, startDate, endDate);
        }
        resolvedOptions() { return intl().DateTimeFormat.resolvedOptions(this); }
    }, NumberFormat, class {
        static supportedLocalesOf(locales, options = undefined) {
            return intl().supportedLocalesOf(locales, options);
        }
        get format() { return intl().NumberFormat.format(this); }
        formatToParts(value) { return intl().NumberFormat.formatToParts(this, value); }
        formatRange(start, end) { return intl().NumberFormat.formatRange(this, start, end); }
        formatRangeToParts(start, end) {
            return intl().NumberFormat.formatRangeToParts(this, start, end);
        }
        resolvedOptions() { return intl().NumberFormat.resolvedOptions(this); }
    }];

    class ListFormat {
        constructor(locales = undefined, options) {
            return intl().ListFormat.create(this, new.target, locales, options);
        }
        static supportedLocalesOf(locales, options = undefined) {
            return intl().supportedLocalesOf(locales, options);
        }
        format(list) { return intl().ListFormat.format(this, list); }
        formatToParts(list) { return intl().ListFormat.formatToParts(this, list); }
        resolvedOptions() { return intl().ListFormat.resolvedOptions(this); }
    }
    class Locale {
        constructor(tag, options = undefined) {
            return intl().Locale.create(this, new.target, tag, options);
        }
        get baseName() { return intl().Locale.part(this, "baseName"); }
        get calendar() { return intl().Locale.part(this, "calendar"); }
        get caseFirst() { return intl().Locale.part(this, "caseFirst"); }
        get collation() { return intl().Locale.part(this, "collation"); }
        get firstDayOfWeek() { return intl().Locale.part(this, "firstDayOfWeek"); }
        get hourCycle() { return intl().Locale.part(this, "hourCycle"); }
        get language() { return intl().Locale.part(this, "language"); }
        get numberingSystem() { return intl().Locale.part(this, "numberingSystem"); }
        get numeric() { return intl().Locale.numeric(this); }
        get region() { return intl().Locale.part(this, "region"); }
        get script() { return intl().Locale.part(this, "script"); }
        get variants() { return intl().Locale.part(this, "variants"); }
        getCalendars() { return intl().Locale.info(this, "calendars"); }
        getCollations() { return intl().Locale.info(this, "collations"); }
        getHourCycles() { return intl().Locale.info(this, "hourCycles"); }
        getNumberingSystems() { return intl().Locale.info(this, "numberingSystems"); }
        getTextInfo() { return intl().Locale.textInfo(this); }
        getTimeZones() { return intl().Locale.info(this, "timeZones"); }
        getWeekInfo() { return intl().Locale.weekInfo(this); }
        maximize() { return intl().Locale.maximize(this); }
        minimize() { return intl().Locale.minimize(this); }
        toString() { return intl().Locale.toString(this); }
    }
    class PluralRules {
        constructor(locales = undefined, options) {
            return intl().PluralRules.create(this, new.target, locales, options);
        }
        static supportedLocalesOf(locales, options = undefined) {
            return intl().supportedLocalesOf(locales, options);
        }
        resolvedOptions() { return intl().PluralRules.resolvedOptions(this); }
        select(value) { return intl().PluralRules.select(this, value); }
        selectRange(start, end) { return intl().PluralRules.selectRange(this, start, end); }
    }
    class RelativeTimeFormat {
        constructor(locales = undefined, options) {
            return intl().RelativeTimeFormat.create(this, new.target, locales, options);
        }
        static supportedLocalesOf(locales, options = undefined) {
            return intl().supportedLocalesOf(locales, options);
        }
        format(value, unit) { return intl().RelativeTimeFormat.format(this, value, unit); }
        formatToParts(value, unit) {
            return intl().RelativeTimeFormat.formatToParts(this, value, unit);
        }
        resolvedOptions() { return intl().RelativeTimeFormat.resolvedOptions(this); }
    }
    class Segmenter {
        constructor(locales = undefined, options) {
            return intl().Segmenter.create(this, new.target, locales, options);
        }
        static supportedLocalesOf(locales, options = undefined) {
            return intl().supportedLocalesOf(locales, options);
        }
        resolvedOptions() { return intl().Segmenter.resolvedOptions(this); }
        segment(string) { return intl().Segmenter.segment(this, string); }
    }

    // One descriptor for all, which only has its value changed.
    const hidden = {
        __proto__: null, value: undefined, writable: true, enumerable: false, configurable: true,
    };
    const put = (object, name, value) => {
        hidden.value = value;
        defineProperty(object, name, hidden);
    };
    const fixed = {
        __proto__: null, value: undefined, writable: false, enumerable: false, configurable: false,
    };
    for (let i = 0; i < members.length; i += 2) {
        const Ctor = members[i];
        const { prototype, supportedLocalesOf } = members[i + 1];
        put(prototype, "constructor", Ctor);
        put(Ctor, "supportedLocalesOf", supportedLocalesOf);
        fixed.value = prototype;
        defineProperty(Ctor, "prototype", fixed);
    }
    const tag = {
        __proto__: null, value: "Intl", writable: false, enumerable: false, configurable: true,
    };
    const { getCanonicalLocales, supportedValuesOf } = {
        getCanonicalLocales(locales) { return intl().getCanonicalLocales(locales); },
        supportedValuesOf(key) { return intl().supportedValuesOf(key); },
    };
    const object = {};
    defineProperty(object, Symbol.toStringTag, tag);
    put(object, "getCanonicalLocales", getCanonicalLocales);
    put(object, "supportedValuesOf", supportedValuesOf);
    const all = [Collator, DateTimeFormat, ListFormat, Locale, NumberFormat, PluralRules,
        RelativeTimeFormat, Segmenter];
    for (let i = 0; i < all.length; i++) {
        const Ctor = all[i];
        const { name } = Ctor;
        captured.constructors[name] = Ctor;
        tag.value = `Intl.${name}`;
        defineProperty(Ctor.prototype, Symbol.toStringTag, tag);
        put(object, name, Ctor);
    }
    put(globalThis, "Intl", object);

    // === What it replaces ===

    const StringProto = String.prototype;
    const { localeCompare, toLocaleLowerCase, toLocaleUpperCase } = {
        localeCompare(that, locales = undefined, options) {
            return intl().localeCompare(this, that, locales, options);
        },
        toLocaleLowerCase(locales = undefined) {
            return intl().changeCase(this, locales, false);
        },
        toLocaleUpperCase(locales = undefined) {
            return intl().changeCase(this, locales, true);
        },
    };
    put(StringProto, "localeCompare", localeCompare);
    put(StringProto, "toLocaleLowerCase", toLocaleLowerCase);
    put(StringProto, "toLocaleUpperCase", toLocaleUpperCase);
    put(Number.prototype, "toLocaleString", {
        toLocaleString(locales = undefined, options) {
            return intl().numberToLocaleString(this, locales, options);
        },
    }.toLocaleString);
    put(BigInt.prototype, "toLocaleString", {
        toLocaleString(locales = undefined, options) {
            return intl().bigintToLocaleString(this, locales, options);
        },
    }.toLocaleString);
    const { toLocaleString, toLocaleDateString, toLocaleTimeString } = {
        toLocaleString(locales = undefined, options) {
            return intl().dateToLocaleString(this, locales, options, "any", "all");
        },
        toLocaleDateString(locales = undefined, options) {
            return intl().dateToLocaleString(this, locales, options, "date", "date");
        },
        toLocaleTimeString(locales = undefined, options) {
            return intl().dateToLocaleString(this, locales, options, "time", "time");
        },
    };
    put(Date.prototype, "toLocaleString", toLocaleString);
    put(Date.prototype, "toLocaleDateString", toLocaleDateString);
    put(Date.prototype, "toLocaleTimeString", toLocaleTimeString);
    put(Array.prototype, "toLocaleString", {
        toLocaleString(locales = undefined, options) {
            return intl().arrayToLocaleString(this, locales, options);
        },
    }.toLocaleString);
    put(TypedArrayProto, "toLocaleString", {
        toLocaleString(locales = undefined, options) {
            return intl().typedArrayToLocaleString(this, locales, options);
        },
    }.toLocaleString);
});
