// The ECMAScript Internationalization API (https://tc39.es/ecma402/): what it
// says about options, their order and their errors, and what its objects do. The
// objects a page sees are made by `intl_names.js`; this is evaluated when one of
// them is first used, and yields a function that returns what is behind them
// (ADR-0062).
//
// What depends on a language is `native`, made of `crates/intl`. A native takes
// the resolved options as one string, `key`, and finds the formatter made for it
// in a cache of the runtime, so an object here owns nothing outside JavaScript.
//
// Not here, and therefore absent rather than faked (P6): `DisplayNames`,
// `DurationFormat` and units of measurement. `style: "unit"` is a `RangeError`.
//
// The page has long run and may have replaced any built-in. So nothing here
// reaches for one: it uses those captured before the page began, iterates over
// what a caller passes for that and nothing else, and builds every object it
// looks into without a prototype.
((native, captured) => {
    "use strict";

    const {
        ObjectCtor, StringCtor, TypeErrorCtor, RangeErrorCtor, SymbolCtor, DateCtor,
        toPrimitive, toStringTag, iterator, create, defineProperty, getPrototypeOf, setPrototypeOf,
        ownNames, apply, isNaN, isFinite, objectIs, min, max, floor, trunc, hasInstance,
        numberValueOf, bigintValueOf, now, dateValueOf, timezoneOffset, slice, isWellFormed,
        toWellFormed, codePointAt, toUpperCase, toLowerCase, ObjectProto, IteratorProto,
        typedArrayLength, typedArrayAt, constructors,
    } = captured;

    // === Objects ===

    const isObject = (value) =>
        (typeof value === "object" && value !== null) || typeof value === "function";

    // For names and indexes known at run time only: a literal defines its
    // properties as well, and an assignment calls the setters of a prototype.
    const put = (object, name, value) => {
        defineProperty(object, name, {
            __proto__: null, value, writable: true, enumerable: true, configurable: true,
        });
    };
    const append = (array, value) => put(array, array.length, value);

    // What only this file knows of its objects: a record kept in a private field
    // that `Holder` adds to an object made elsewhere. The field is the brand.
    class Returned {
        constructor(object) { return object; }
    }
    let recordIn;
    class Holder extends Returned {
        #record;
        constructor(object, record) {
            super(object);
            this.#record = record;
        }
        static {
            recordIn = (value) =>
                (isObject(value) && #record in value ? value.#record : undefined);
        }
    }
    const recordOf = (value, kind, method) => {
        const record = recordIn(value);
        if (record === undefined || record.kind !== kind) {
            throw new TypeErrorCtor(`Intl.${kind}.prototype.${method}: this is not an Intl.${kind}`);
        }
        return record;
    };

    // Makes an object of ours out of `self`, which `new` has made, or of a new one
    // for a constructor that was called without. The engine knows of no prototype
    // to fall back to if that of `newTarget` is none, and takes `Object`'s.
    const make = (self, newTarget, record) => {
        const { prototype } = constructors[record.kind];
        let object = self;
        if (newTarget === undefined) {
            object = create(prototype);
        } else if (getPrototypeOf(self) === ObjectProto && !isObject(newTarget.prototype)) {
            setPrototypeOf(self, prototype);
        }
        new Holder(object, record);
        return object;
    };

    // === Options ===

    // CoerceOptionsToObject.
    const coerceOptions = (options) =>
        (options === undefined ? create(null) : toObject(options));
    // GetOptionsObject.
    const optionsObject = (options) => {
        if (options === undefined) return create(null);
        if (!isObject(options)) throw new TypeErrorCtor("The options must be an object");
        return options;
    };
    const toObject = (value) => {
        if (value === undefined || value === null) {
            throw new TypeErrorCtor("Cannot convert undefined or null to object");
        }
        return ObjectCtor(value);
    };
    const quoted = (value) => `"${value}"`;

    const has = (list, value) => {
        for (let i = 0; i < list.length; i++) if (list[i] === value) return true;
        return false;
    };
    // GetOption for a string.
    const stringOption = (options, name, allowed, fallback) => {
        let value = options[name];
        if (value === undefined) return fallback;
        value = `${value}`;
        if (allowed !== undefined && !has(allowed, value)) {
            throw new RangeErrorCtor(`Invalid value ${quoted(value)} for the option ${name}`);
        }
        return value;
    };
    const booleanOption = (options, name, fallback) => {
        const value = options[name];
        return value === undefined ? fallback : !!value;
    };
    // DefaultNumberOption.
    const numberInRange = (value, name, least, greatest, fallback) => {
        if (value === undefined) return fallback;
        const number = +value;
        if (!(number >= least && number <= greatest)) {
            throw new RangeErrorCtor(`${name} must be from ${least} to ${greatest}`);
        }
        return floor(number);
    };
    const numberOption = (options, name, least, greatest, fallback) =>
        numberInRange(options[name], name, least, greatest, fallback);

    const readLocaleMatcher = (options) =>
        stringOption(options, "localeMatcher", ["lookup", "best fit"], "best fit");
    // An option whose value is that of a keyword in a locale.
    const keywordOption = (options, name, key) => {
        const value = stringOption(options, name, undefined, undefined);
        if (value === undefined) return undefined;
        const canonical = native.keyword(key, value);
        if (canonical === undefined) {
            throw new RangeErrorCtor(`Invalid value ${quoted(value)} for the option ${name}`);
        }
        return canonical;
    };

    // === Locales ===

    const canonicalTag = (tag) => {
        const canonical = native.canonicalize(tag);
        if (canonical === undefined) {
            throw new RangeErrorCtor(`Incorrect locale information provided: ${quoted(tag)}`);
        }
        return canonical;
    };
    // CanonicalizeLocaleList, as one text with commas between the tags.
    const localeList = (locales) => {
        if (locales === undefined) return "";
        if (typeof locales === "string") return canonicalTag(locales);
        const own = recordIn(locales);
        if (own !== undefined && own.kind === "Locale") return own.tag;
        const list = toObject(locales);
        const length = toLength(list.length);
        const seen = create(null);
        let tags = "";
        for (let i = 0; i < length; i++) {
            const at = StringCtor(i);
            if (!(at in list)) continue;
            const value = list[at];
            if (typeof value !== "string" && !isObject(value)) {
                throw new TypeErrorCtor("A locale must be a string or an object");
            }
            const record = recordIn(value);
            const tag = record !== undefined && record.kind === "Locale"
                ? record.tag : canonicalTag(`${value}`);
            if (seen[tag]) continue;
            seen[tag] = true;
            tags = tags === "" ? tag : `${tags},${tag}`;
        }
        return tags;
    };
    const toLength = (value) => {
        const length = trunc(+value);
        return length > 0 ? min(length, 2 ** 53 - 1) : 0;
    };
    // ResolveLocale. `keys` is `key=value` with commas in between, the value
    // being what an option asks for: `nu=latn,ca`. The answer begins with the
    // locale and the one whose data to use, and goes on with the values.
    const resolve = (locales, keys) => native.resolve(locales, keys);
    const keyFor = (key, value) => (value === undefined ? key : `${key}=${value}`);

    const supportedLocalesOf = (locales, options) => {
        const requested = localeList(locales);
        readLocaleMatcher(coerceOptions(options));
        return native.supported(requested);
    };

    // === Numbers ===

    // ToPrimitive with the hint "number".
    const primitive = (value) => {
        if (!isObject(value)) return value;
        const exotic = value[toPrimitive];
        if (exotic !== undefined && exotic !== null) {
            if (typeof exotic !== "function") {
                throw new TypeErrorCtor("Symbol.toPrimitive is not a function");
            }
            const result = apply(exotic, value, ["number"]);
            if (!isObject(result)) return result;
        } else {
            let method = value.valueOf;
            if (typeof method === "function") {
                const result = apply(method, value, []);
                if (!isObject(result)) return result;
            }
            method = value.toString;
            if (typeof method === "function") {
                const result = apply(method, value, []);
                if (!isObject(result)) return result;
            }
        }
        throw new TypeErrorCtor("Cannot convert object to primitive value");
    };
    // ToIntlMathematicalValue, as text: what a string says is taken exactly.
    const mathematical = (value) => {
        const plain = primitive(value);
        if (typeof plain === "bigint") return StringCtor(plain);
        if (typeof plain === "string") {
            const number = native.numeral(plain);
            if (number === undefined) throw new RangeErrorCtor("The number has too many digits");
            return number;
        }
        return numeral(+plain);
    };
    const numeral = (number) => (objectIs(number, -0) ? "-0" : StringCtor(number));

    const formatted = (answer) => {
        if (answer === undefined) throw new RangeErrorCtor("The number has too many digits");
        return answer;
    };
    // Natives give parts as one flat list: type, value and, for a range, which
    // end it belongs to.
    const partObjects = (flat, isRange) => {
        const parts = [];
        const step = isRange ? 3 : 2;
        for (let i = 0; i < flat.length; i += step) {
            const type = flat[i];
            const value = flat[i + 1];
            append(parts, isRange ? { type, value, source: flat[i + 2] } : { type, value });
        }
        return parts;
    };

    const INCREMENTS = [1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000, 2000, 2500, 5000];
    const ROUNDING_MODES = ["ceil", "floor", "expand", "trunc", "halfCeil", "halfFloor",
        "halfExpand", "halfTrunc", "halfEven"];

    // SetNumberFormatDigitOptions.
    const readDigits = (record, options, leastDefault, mostDefault, notation) => {
        record.minimumIntegerDigits = numberOption(options, "minimumIntegerDigits", 1, 21, 1);
        let minFraction = options.minimumFractionDigits;
        let maxFraction = options.maximumFractionDigits;
        let minSignificant = options.minimumSignificantDigits;
        let maxSignificant = options.maximumSignificantDigits;
        const increment = numberOption(options, "roundingIncrement", 1, 5000, 1);
        if (!has(INCREMENTS, increment)) {
            throw new RangeErrorCtor(`Invalid value ${increment} for the option roundingIncrement`);
        }
        record.roundingIncrement = increment;
        record.roundingMode = stringOption(options, "roundingMode", ROUNDING_MODES, "halfExpand");
        const priority = stringOption(options, "roundingPriority",
            ["auto", "morePrecision", "lessPrecision"], "auto");
        record.trailingZeroDisplay = stringOption(options, "trailingZeroDisplay",
            ["auto", "stripIfInteger"], "auto");
        if (increment !== 1) mostDefault = leastDefault;

        const hasSignificant = minSignificant !== undefined || maxSignificant !== undefined;
        const hasFraction = minFraction !== undefined || maxFraction !== undefined;
        let needSignificant = true;
        let needFraction = true;
        if (priority === "auto") {
            needSignificant = hasSignificant;
            if (needSignificant || (!hasFraction && notation === "compact")) needFraction = false;
        }
        if (needSignificant) {
            if (hasSignificant) {
                minSignificant = numberInRange(
                    minSignificant, "minimumSignificantDigits", 1, 21, 1);
                maxSignificant = numberInRange(
                    maxSignificant, "maximumSignificantDigits", minSignificant, 21, 21);
            } else {
                minSignificant = 1;
                maxSignificant = 21;
            }
        }
        if (needFraction) {
            if (hasFraction) {
                minFraction = numberInRange(
                    minFraction, "minimumFractionDigits", 0, 100, undefined);
                maxFraction = numberInRange(
                    maxFraction, "maximumFractionDigits", 0, 100, undefined);
                if (minFraction === undefined) {
                    minFraction = min(leastDefault, maxFraction);
                } else if (maxFraction === undefined) {
                    maxFraction = max(mostDefault, minFraction);
                } else if (minFraction > maxFraction) {
                    throw new RangeErrorCtor(
                        "minimumFractionDigits is greater than maximumFractionDigits");
                }
            } else {
                minFraction = leastDefault;
                maxFraction = mostDefault;
            }
        }
        let type;
        if (!needSignificant && !needFraction) {
            minFraction = 0;
            maxFraction = 0;
            minSignificant = 1;
            maxSignificant = 2;
            needSignificant = true;
            needFraction = true;
            type = "morePrecision";
        } else if (priority !== "auto") {
            type = priority;
        } else {
            type = hasSignificant ? "significantDigits" : "fractionDigits";
        }
        record.roundingType = type;
        record.roundingPriority =
            type === "morePrecision" || type === "lessPrecision" ? type : "auto";
        record.minimumFractionDigits = needFraction ? minFraction : undefined;
        record.maximumFractionDigits = needFraction ? maxFraction : undefined;
        record.minimumSignificantDigits = needSignificant ? minSignificant : undefined;
        record.maximumSignificantDigits = needSignificant ? maxSignificant : undefined;
        if (increment !== 1) {
            if (type !== "fractionDigits") {
                throw new TypeErrorCtor("roundingIncrement goes with fraction digits only");
            }
            if (maxFraction !== minFraction) {
                throw new RangeErrorCtor(
                    "roundingIncrement needs as many digits at the least as at the most");
            }
        }
    };
    const orEmpty = (value) => (value === undefined ? "" : value);
    // How the digits and the notation are told to `crates/intl`.
    const numberKey = (r) => `${r.data}|${r.numberingSystem ?? "latn"}|${r.style ?? "decimal"}|${
        orEmpty(r.currency)}|${orEmpty(r.currencyDisplay)}|${orEmpty(r.currencySign)}|${
        r.notation}|${orEmpty(r.compactDisplay)}|${r.useGrouping ?? false}|${
        r.signDisplay ?? "auto"}|${r.minimumIntegerDigits}|${orEmpty(r.minimumFractionDigits)}|${
        orEmpty(r.maximumFractionDigits)}|${orEmpty(r.minimumSignificantDigits)}|${
        orEmpty(r.maximumSignificantDigits)}|${r.roundingType}|${r.roundingIncrement}|${
        r.roundingMode}|${r.trailingZeroDisplay}`;

    // The units that ECMA-402 sanctions. We format none of them, but naming one
    // is no mistake unless it is to be used.
    const UNITS = ["acre", "bit", "byte", "celsius", "centimeter", "day", "degree", "fahrenheit",
        "fluid-ounce", "foot", "gallon", "gigabit", "gigabyte", "gram", "hectare", "hour", "inch",
        "kilobit", "kilobyte", "kilogram", "kilometer", "liter", "megabit", "megabyte", "meter",
        "microsecond", "mile", "mile-scandinavian", "milliliter", "millimeter", "millisecond",
        "minute", "month", "nanosecond", "ounce", "percent", "petabyte", "pound", "second",
        "stone", "terabit", "terabyte", "week", "yard", "year"];
    const isUnit = (unit) => {
        if (has(UNITS, unit)) return true;
        for (let i = 0; i < UNITS.length; i++) {
            for (let j = 0; j < UNITS.length; j++) {
                if (unit === `${UNITS[i]}-per-${UNITS[j]}`) return true;
            }
        }
        return false;
    };

    const NOTATIONS = ["standard", "scientific", "engineering", "compact"];

    const numberRecord = (locales, options) => {
        const requested = localeList(locales);
        const given = coerceOptions(options);
        const record = create(null);
        record.kind = "NumberFormat";
        readLocaleMatcher(given);
        const system = keywordOption(given, "numberingSystem", "nu");
        const resolved = resolve(requested, keyFor("nu", system));
        record.locale = resolved[0];
        record.data = resolved[1];
        record.numberingSystem = resolved[2];

        const style = stringOption(given, "style",
            ["decimal", "percent", "currency", "unit"], "decimal");
        let currency = stringOption(given, "currency", undefined, undefined);
        if (currency === undefined) {
            if (style === "currency") {
                throw new TypeErrorCtor("Currency code is required with currency style.");
            }
        } else {
            const code = native.currency(currency);
            if (code === undefined) {
                throw new RangeErrorCtor(`Invalid currency code: ${quoted(currency)}`);
            }
            currency = code;
        }
        const currencyDisplay = stringOption(given, "currencyDisplay",
            ["code", "symbol", "narrowSymbol", "name"], "symbol");
        const currencySign = stringOption(given, "currencySign",
            ["standard", "accounting"], "standard");
        const unit = stringOption(given, "unit", undefined, undefined);
        if (unit === undefined) {
            if (style === "unit") throw new TypeErrorCtor("Unit is required with unit style.");
        } else if (!isUnit(unit)) {
            throw new RangeErrorCtor(`Invalid unit: ${quoted(unit)}`);
        }
        stringOption(given, "unitDisplay", ["short", "narrow", "long"], "short");
        if (style === "unit") {
            throw new RangeErrorCtor("Units of measurement are not supported");
        }
        record.style = style;
        if (style === "currency") {
            record.currency = currency;
            record.currencyDisplay = currencyDisplay;
            record.currencySign = currencySign;
        }

        const notation = stringOption(given, "notation", NOTATIONS, "standard");
        record.notation = notation;
        let least = 0;
        let most = style === "percent" ? 0 : 3;
        if (style === "currency" && notation === "standard") {
            least = most = native.currencyDigits(currency);
        }
        readDigits(record, given, least, most, notation);
        const compactDisplay = stringOption(given, "compactDisplay", ["short", "long"], "short");
        let grouping = "auto";
        if (notation === "compact") {
            record.compactDisplay = compactDisplay;
            grouping = "min2";
        }
        const useGrouping = given.useGrouping;
        if (useGrouping === undefined) {
            // The default it is.
        } else if (useGrouping === true) {
            grouping = "always";
        } else if (!useGrouping) {
            grouping = false;
        } else {
            const value = `${useGrouping}`;
            if (!has(["min2", "auto", "always", "true", "false"], value)) {
                throw new RangeErrorCtor(`Invalid value ${quoted(value)} for the option useGrouping`);
            }
            if (value !== "true" && value !== "false") grouping = value;
        }
        record.useGrouping = grouping;
        record.signDisplay = stringOption(given, "signDisplay",
            ["auto", "never", "always", "exceptZero", "negative"], "auto");
        record.key = numberKey(record);
        record.format = undefined;
        return record;
    };

    const resolvedOptions = (record, names) => {
        const options = {};
        for (let i = 0; i < names.length; i++) {
            const value = record[names[i]];
            if (value !== undefined) put(options, names[i], value);
        }
        return options;
    };

    // What the two oldest constructors do when called as a method of one of
    // their own objects, as web pages did once.
    const fallback = SymbolCtor("IntlLegacyConstructedSymbol");
    const chain = (self, newTarget, record) => {
        const object = make(self, newTarget, record);
        if (newTarget !== undefined || !apply(hasInstance, constructors[record.kind], [self])) {
            return object;
        }
        const isDone = defineProperty(self, fallback, {
            __proto__: null, value: object, writable: false, enumerable: false, configurable: false,
        });
        if (!isDone) throw new TypeErrorCtor("Cannot define property");
        return self;
    };
    const unwrap = (value, kind, method) => {
        if (!isObject(value)) return recordOf(value, kind, method);
        const isOwn = recordIn(value)?.kind === kind;
        return recordOf(!isOwn && apply(hasInstance, constructors[kind], [value]) ? value[fallback] : value,
            kind, method);
    };

    const numberRange = (record, start, end, isParts) => {
        if (start === undefined || end === undefined) {
            throw new TypeErrorCtor("Both ends of the range are required");
        }
        const from = mathematical(start);
        const to = mathematical(end);
        if (from === "NaN" || to === "NaN") throw new RangeErrorCtor("A range cannot begin or end with NaN");
        return formatted(native.numberRange(record.key, from, to, isParts));
    };
    const NumberFormat = {
        create(self, newTarget, locales, options) {
            return chain(self, newTarget, numberRecord(locales, options));
        },
        resolvedOptions(self) {
            return resolvedOptions(unwrap(self, "NumberFormat", "resolvedOptions"),
                ["locale", "numberingSystem", "style", "currency", "currencyDisplay",
                    "currencySign", "minimumIntegerDigits", "minimumFractionDigits",
                    "maximumFractionDigits", "minimumSignificantDigits",
                    "maximumSignificantDigits", "useGrouping", "notation", "compactDisplay",
                    "signDisplay", "roundingIncrement", "roundingMode", "roundingPriority",
                    "trailingZeroDisplay"]);
        },
        formatToParts(self, value) {
            const record = recordOf(self, "NumberFormat", "formatToParts");
            return partObjects(
                formatted(native.number(record.key, mathematical(value), true)), false);
        },
        formatRange(self, start, end) {
            return numberRange(recordOf(self, "NumberFormat", "formatRange"), start, end, false);
        },
        formatRangeToParts(self, start, end) {
            const record = recordOf(self, "NumberFormat", "formatRangeToParts");
            return partObjects(numberRange(record, start, end, true), true);
        },
        format(self) {
            const record = unwrap(self, "NumberFormat", "format");
            if (record.format === undefined) {
                record.format = nameless((value) =>
                    formatted(native.number(record.key, mathematical(value), false)));
            }
            return record.format;
        },
    };
    const nameless = (bound) => {
        defineProperty(bound, "name", {
            __proto__: null, value: "", writable: false, enumerable: false, configurable: true,
        });
        return bound;
    };

    // === Plural rules ===

    const pluralRecord = (locales, options) => {
        const requested = localeList(locales);
        const given = coerceOptions(options);
        const record = create(null);
        record.kind = "PluralRules";
        readLocaleMatcher(given);
        record.type = stringOption(given, "type", ["cardinal", "ordinal"], "cardinal");
        record.notation = stringOption(given, "notation", NOTATIONS, "standard");
        const compactDisplay = stringOption(given, "compactDisplay", ["short", "long"], "short");
        if (record.notation === "compact") record.compactDisplay = compactDisplay;
        readDigits(record, given, 0, 3, record.notation);
        const resolved = resolve(requested, "");
        record.locale = resolved[0];
        record.data = resolved[1];
        record.key = `${record.type}|${numberKey(record)}`;
        return record;
    };
    const PluralRules = {
        create(self, newTarget, locales, options) {
            return make(self, newTarget, pluralRecord(locales, options));
        },
        resolvedOptions(self) {
            const record = recordOf(self, "PluralRules", "resolvedOptions");
            const known = create(record);
            known.pluralCategories = native.pluralCategories(record.key);
            return resolvedOptions(known, ["locale", "type", "notation", "compactDisplay",
                "minimumIntegerDigits", "minimumFractionDigits", "maximumFractionDigits",
                "minimumSignificantDigits", "maximumSignificantDigits", "pluralCategories",
                "roundingIncrement", "roundingMode", "roundingPriority", "trailingZeroDisplay"]);
        },
        select(self, value) {
            const record = recordOf(self, "PluralRules", "select");
            return formatted(native.plural(record.key, mathematical(value)));
        },
        selectRange(self, start, end) {
            const record = recordOf(self, "PluralRules", "selectRange");
            if (start === undefined || end === undefined) {
                throw new TypeErrorCtor("Both ends of the range are required");
            }
            const from = mathematical(start);
            const to = mathematical(end);
            if (from === "NaN" || to === "NaN") {
                throw new RangeErrorCtor("A range cannot begin or end with NaN");
            }
            return formatted(native.pluralRange(record.key, from, to));
        },
    };

    // === Dates and times ===

    const WIDTHS = ["narrow", "short", "long"];
    const DIGITS = ["2-digit", "numeric"];
    // The components of a date, in the order in which they are asked for.
    const COMPONENTS = {
        __proto__: null,
        weekday: WIDTHS,
        era: WIDTHS,
        year: DIGITS,
        month: ["2-digit", "numeric", "narrow", "short", "long"],
        day: DIGITS,
        dayPeriod: WIDTHS,
        hour: DIGITS,
        minute: DIGITS,
        second: DIGITS,
        fractionalSecondDigits: undefined,
        timeZoneName: ["short", "long", "shortOffset", "longOffset", "shortGeneric", "longGeneric"],
    };
    const COMPONENT_NAMES = ownNames(COMPONENTS);
    const DATE_COMPONENTS = ["weekday", "year", "month", "day"];
    const TIME_COMPONENTS = ["dayPeriod", "hour", "minute", "second", "fractionalSecondDigits"];
    const STYLES = ["full", "long", "medium", "short"];
    const CYCLES = ["h11", "h12", "h23", "h24"];

    const baseOf = (locale) => native.localePart(locale, "baseName");

    // CreateDateTimeFormat. `required` says of which kind there has to be a
    // component, and `defaults` which are added if there is none.
    const dateRecord = (locales, options, required, defaults) => {
        const requested = localeList(locales);
        const given = coerceOptions(options);
        const record = create(null);
        record.kind = "DateTimeFormat";
        readLocaleMatcher(given);
        const calendar = keywordOption(given, "calendar", "ca");
        const system = keywordOption(given, "numberingSystem", "nu");
        const hour12 = booleanOption(given, "hour12", undefined);
        const hourCycle = stringOption(given, "hourCycle", CYCLES, undefined);
        // `hour12` is above both the other option and what the locale says.
        const cycleKey = hour12 === undefined ? `,${keyFor("hc", hourCycle)}` : "";
        const resolved = resolve(requested,
            `${keyFor("ca", calendar)},${keyFor("nu", system)}${cycleKey}`);
        record.locale = resolved[0];
        record.calendar = resolved[2];
        record.numberingSystem = resolved[3];
        const base = baseOf(resolved[0]);
        const asksFor = hour12 === undefined ? resolved[4] : "";
        const cycle = asksFor === "" ? native.hourCycle(base, hour12) : asksFor;

        const zone = given.timeZone;
        if (zone === undefined) {
            record.timeZone = native.systemTimeZone();
            record.isSystemZone = true;
        } else {
            const name = `${zone}`;
            record.timeZone = native.timeZone(name);
            if (record.timeZone === undefined) {
                throw new RangeErrorCtor(`Invalid time zone specified: ${name}`);
            }
        }

        const asked = create(null);
        let isAny = false;
        for (let i = 0; i < COMPONENT_NAMES.length; i++) {
            const name = COMPONENT_NAMES[i];
            const value = name === "fractionalSecondDigits"
                ? numberOption(given, name, 1, 3, undefined)
                : stringOption(given, name, COMPONENTS[name], undefined);
            asked[name] = value;
            if (value !== undefined) isAny = true;
        }
        stringOption(given, "formatMatcher", ["basic", "best fit"], "best fit");
        const dateStyle = stringOption(given, "dateStyle", STYLES, undefined);
        const timeStyle = stringOption(given, "timeStyle", STYLES, undefined);
        if (dateStyle !== undefined || timeStyle !== undefined) {
            if (isAny) {
                throw new TypeErrorCtor("dateStyle and timeStyle do not go with single components");
            }
            if (required === "date" && timeStyle !== undefined) {
                throw new TypeErrorCtor("Invalid option: timeStyle");
            }
            if (required === "time" && dateStyle !== undefined) {
                throw new TypeErrorCtor("Invalid option: dateStyle");
            }
            record.dateStyle = dateStyle;
            record.timeStyle = timeStyle;
        } else {
            const hasOne = (names) => {
                for (let i = 0; i < names.length; i++) if (asked[names[i]] !== undefined) return true;
                return false;
            };
            const isEnough = (required !== "time" && hasOne(DATE_COMPONENTS))
                || (required !== "date" && hasOne(TIME_COMPONENTS));
            if (!isEnough && defaults !== "time") asked.year = asked.month = asked.day = "numeric";
            if (!isEnough && defaults !== "date") asked.hour = asked.minute = asked.second = "numeric";
        }
        let key = `${base}|${record.calendar}|${record.numberingSystem}|${
            record.isSystemZone ? "@" : ""}${record.timeZone}|${cycle}`;
        for (let i = 0; i < COMPONENT_NAMES.length; i++) {
            key += `|${orEmpty(asked[COMPONENT_NAMES[i]])}`;
        }
        record.cycle = cycle;
        record.key = `${key}|${orEmpty(dateStyle)}|${orEmpty(timeStyle)}`;
        record.format = undefined;
        return record;
    };
    const isShort = (cycle) => cycle === "h11" || cycle === "h12";

    // TimeClip of what a method was given, the time of the call for nothing.
    const timeOf = (date) => {
        const time = date === undefined ? now() : +date;
        if (!(time >= -864e13 && time <= 864e13)) throw new RangeErrorCtor("Invalid time value");
        return trunc(time) + 0;
    };
    // How far the clocks of the system are from those of Greenwich then, in
    // seconds. `Date` knows, and is not to be contradicted.
    const offsetAt = (record, time) =>
        (record.isSystemZone ? -60 * apply(timezoneOffset, new DateCtor(time), []) : 0);
    const formatDate = (record, time, isParts) => {
        const answer = native.date(record.key, time, offsetAt(record, time), isParts);
        return isParts ? partObjects(answer, false) : answer;
    };

    const dateRange = (record, start, end, isParts) => {
        if (start === undefined || end === undefined) {
            throw new TypeErrorCtor("Both ends of the range are required");
        }
        const first = +start;
        const last = +end;
        const from = timeOf(first);
        const to = timeOf(last);
        const answer = native.dateRange(
            record.key, from, offsetAt(record, from), to, offsetAt(record, to), isParts);
        return isParts ? partObjects(answer, true) : answer;
    };
    const DateTimeFormat = {
        create(self, newTarget, locales, options) {
            return chain(self, newTarget, dateRecord(locales, options, "any", "date"));
        },
        resolvedOptions(self) {
            const record = unwrap(self, "DateTimeFormat", "resolvedOptions");
            const known = create(record);
            const fields = native.dateFields(record.key);
            let hasHours = false;
            for (let i = 0; i < fields.length; i += 2) {
                const name = fields[i];
                hasHours ||= name === "hour";
                // Whoever asked for a style hears of the style only.
                if (record.dateStyle === undefined && record.timeStyle === undefined) {
                    known[name] = name === "fractionalSecondDigits" ? +fields[i + 1] : fields[i + 1];
                }
            }
            if (hasHours) {
                known.hourCycle = record.cycle;
                known.hour12 = isShort(record.cycle);
            }
            return resolvedOptions(known, ["locale", "calendar", "numberingSystem", "timeZone",
                "hourCycle", "hour12", "weekday", "era", "year", "month", "day", "dayPeriod", "hour",
                "minute", "second", "fractionalSecondDigits", "timeZoneName", "dateStyle",
                "timeStyle"]);
        },
        formatToParts(self, date) {
            const record = recordOf(self, "DateTimeFormat", "formatToParts");
            return formatDate(record, timeOf(date), true);
        },
        formatRange(self, startDate, endDate) {
            const record = recordOf(self, "DateTimeFormat", "formatRange");
            return dateRange(record, startDate, endDate, false);
        },
        formatRangeToParts(self, startDate, endDate) {
            const record = recordOf(self, "DateTimeFormat", "formatRangeToParts");
            return dateRange(record, startDate, endDate, true);
        },
        format(self) {
            const record = unwrap(self, "DateTimeFormat", "format");
            if (record.format === undefined) {
                record.format = nameless((date) => formatDate(record, timeOf(date), false));
            }
            return record.format;
        },
    };

    // === Locale ===

    const DAYS = ["sun", "mon", "tue", "wed", "thu", "fri", "sat", "sun"];

    const localeRecord = (tag) => {
        const record = create(null);
        record.kind = "Locale";
        record.tag = tag;
        return record;
    };
    const localeFrom = (tag, options) => {
        if (typeof tag !== "string" && !isObject(tag)) {
            throw new TypeErrorCtor("First argument to Intl.Locale constructor can't be empty or missing");
        }
        const own = recordIn(tag);
        const text = own !== undefined && own.kind === "Locale" ? own.tag : `${tag}`;
        const given = coerceOptions(options);
        let canonical = canonicalTag(text);
        // Each is checked right after it is read, before the next one is.
        const part = (name) => {
            const value = stringOption(given, name, undefined, undefined);
            if (value !== undefined && !native.isSubtag(name, value)) {
                throw new RangeErrorCtor(`Invalid value ${quoted(value)} for the option ${name}`);
            }
            return value;
        };
        const language = part("language");
        const script = part("script");
        const region = part("region");
        const variants = part("variants");
        canonical = native.withSubtags(canonical, language, script, region, variants);
        if (canonical === undefined) {
            throw new RangeErrorCtor(`Incorrect locale information provided: ${quoted(text)}`);
        }
        const calendar = keywordOption(given, "calendar", "ca");
        const collation = keywordOption(given, "collation", "co");
        let firstDay = stringOption(given, "firstDayOfWeek", undefined, undefined);
        if (firstDay !== undefined) {
            for (let i = 0; i < DAYS.length; i++) if (firstDay === `${i}`) firstDay = DAYS[i];
            const day = native.keyword("fw", firstDay);
            if (day === undefined) {
                throw new RangeErrorCtor(`Invalid value ${quoted(firstDay)} for the option firstDayOfWeek`);
            }
            firstDay = day;
        }
        const hourCycle = stringOption(given, "hourCycle", CYCLES, undefined);
        const caseFirst = stringOption(given, "caseFirst", ["upper", "lower", "false"], undefined);
        const numeric = booleanOption(given, "numeric", undefined);
        const system = keywordOption(given, "numberingSystem", "nu");
        canonical = native.withKeywords(canonical, calendar, collation, firstDay, hourCycle,
            caseFirst, numeric === undefined ? undefined : `${numeric}`, system);
        return localeRecord(canonical);
    };
    const localeTag = (self, method) => recordOf(self, "Locale", method).tag;
    const newLocale = (tag) => make(undefined, undefined, localeRecord(tag));
    const Locale = {
        create(self, newTarget, tag, options) {
            return make(self, newTarget, localeFrom(tag, options));
        },
        // The parts of a tag, asked for one at a time.
        part(self, name) { return native.localePart(localeTag(self, name), name); },
        numeric(self) {
            const value = native.localePart(localeTag(self, "numeric"), "numeric");
            return value === "" || value === "true";
        },
        maximize(self) { return newLocale(native.maximize(localeTag(self, "maximize"))); },
        minimize(self) { return newLocale(native.minimize(localeTag(self, "minimize"))); },
        toString(self) { return localeTag(self, "toString"); },
        info(self, what) { return native.localeInfo(localeTag(self, what), what); },
        textInfo(self) {
            const isRightToLeft = native.isRightToLeft(localeTag(self, "getTextInfo"));
            return {
                direction: isRightToLeft === undefined ? undefined : isRightToLeft ? "rtl" : "ltr",
            };
        },
        weekInfo(self) {
            const week = native.localeInfo(localeTag(self, "getWeekInfo"), "week");
            const weekend = [];
            for (let i = 1; i < week.length; i++) append(weekend, week[i]);
            return { firstDay: week[0], weekend };
        },
    };

    // === The order of texts ===

    const SENSITIVITIES = ["base", "accent", "case", "variant"];

    const collatorRecord = (locales, options) => {
        const requested = localeList(locales);
        const given = coerceOptions(options);
        const record = create(null);
        record.kind = "Collator";
        record.usage = stringOption(given, "usage", ["sort", "search"], "sort");
        readLocaleMatcher(given);
        const collation = keywordOption(given, "collation", "co");
        const numeric = booleanOption(given, "numeric", undefined);
        const caseFirst = stringOption(given, "caseFirst", ["upper", "lower", "false"], undefined);
        const resolved = resolve(requested,
            `${keyFor("co", collation)},${keyFor("kf", caseFirst)},${keyFor("kn", numeric)}`);
        record.locale = resolved[0];
        // To search there is one collation only, whatever was asked for.
        const isSearch = record.usage === "search";
        record.collation = isSearch || resolved[2] === "" ? "default" : resolved[2];
        record.caseFirst = resolved[3];
        record.numeric = resolved[4] === "true";
        record.sensitivity = stringOption(given, "sensitivity", SENSITIVITIES, "variant");
        const base = baseOf(resolved[0]);
        const ignorePunctuation = booleanOption(given, "ignorePunctuation", undefined);
        record.ignorePunctuation = ignorePunctuation ?? native.ignoresPunctuation(base);
        record.key = `${base}|${isSearch ? "search" : resolved[2]}|${record.numeric}|${record.caseFirst}|${
            record.sensitivity}|${record.ignorePunctuation}`;
        record.compare = undefined;
        return record;
    };
    const Collator = {
        create(self, newTarget, locales, options) {
            return make(self, newTarget, collatorRecord(locales, options));
        },
        resolvedOptions(self) {
            return resolvedOptions(recordOf(self, "Collator", "resolvedOptions"),
                ["locale", "usage", "sensitivity", "ignorePunctuation", "collation", "numeric",
                    "caseFirst"]);
        },
        compare(self) {
            const record = recordOf(self, "Collator", "compare");
            if (record.compare === undefined) {
                record.compare = nameless((x, y) => native.compare(record.key, `${x}`, `${y}`));
            }
            return record.compare;
        },
    };

    // === Lists ===

    const listRecord = (locales, options) => {
        const requested = localeList(locales);
        const given = optionsObject(options);
        const record = create(null);
        record.kind = "ListFormat";
        readLocaleMatcher(given);
        record.locale = resolve(requested, "")[0];
        record.type = stringOption(given, "type", ["conjunction", "disjunction", "unit"], "conjunction");
        record.style = stringOption(given, "style", ["long", "short", "narrow"], "long");
        record.key = `${record.locale}|${record.type}|${record.style}`;
        return record;
    };
    // StringListFromIterable.
    const stringList = (iterable) => {
        const texts = [];
        if (iterable === undefined) return texts;
        for (const text of iterable) {
            if (typeof text !== "string") throw new TypeErrorCtor("Iterable yielded a non-String value");
            append(texts, text);
        }
        return texts;
    };
    const ListFormat = {
        create(self, newTarget, locales, options) {
            return make(self, newTarget, listRecord(locales, options));
        },
        resolvedOptions(self) {
            return resolvedOptions(recordOf(self, "ListFormat", "resolvedOptions"),
                ["locale", "type", "style"]);
        },
        // The native says what stands before the first text, between each two of
        // them and after the last.
        format(self, list) {
            const record = recordOf(self, "ListFormat", "format");
            const texts = stringList(list);
            const literals = native.list(record.key, texts);
            let text = literals[0];
            for (let i = 0; i < texts.length; i++) text += texts[i] + literals[i + 1];
            return text;
        },
        formatToParts(self, list) {
            const record = recordOf(self, "ListFormat", "formatToParts");
            const texts = stringList(list);
            const literals = native.list(record.key, texts);
            const parts = [];
            for (let i = 0; i <= texts.length; i++) {
                if (literals[i] !== "") append(parts, { type: "literal", value: literals[i] });
                if (i < texts.length) append(parts, { type: "element", value: texts[i] });
            }
            return parts;
        },
    };

    // === Relative times ===

    const relativeRecord = (locales, options) => {
        const requested = localeList(locales);
        const given = coerceOptions(options);
        const record = create(null);
        record.kind = "RelativeTimeFormat";
        readLocaleMatcher(given);
        const system = keywordOption(given, "numberingSystem", "nu");
        const resolved = resolve(requested, keyFor("nu", system));
        record.locale = resolved[0];
        record.numberingSystem = resolved[2];
        record.style = stringOption(given, "style", ["long", "short", "narrow"], "long");
        record.numeric = stringOption(given, "numeric", ["always", "auto"], "always");
        record.key = `${baseOf(resolved[0])}|${resolved[1]}|${record.numberingSystem}|${
            record.style}|${record.numeric}`;
        return record;
    };
    const relative = (record, value, unit, isParts) => {
        const number = +value;
        const name = `${unit}`;
        if (!isFinite(number)) throw new RangeErrorCtor("The value must be a finite number");
        const singular = native.timeUnit(name);
        if (singular === undefined) throw new RangeErrorCtor(`Invalid unit: ${quoted(name)}`);
        const answer = native.relative(record.key, numeral(number), singular, isParts);
        if (!isParts) return answer;
        const parts = partObjects(answer, false);
        for (let i = 0; i < parts.length; i++) {
            if (parts[i].type !== "literal") put(parts[i], "unit", singular);
        }
        return parts;
    };
    const RelativeTimeFormat = {
        create(self, newTarget, locales, options) {
            return make(self, newTarget, relativeRecord(locales, options));
        },
        resolvedOptions(self) {
            return resolvedOptions(recordOf(self, "RelativeTimeFormat", "resolvedOptions"),
                ["locale", "style", "numeric", "numberingSystem"]);
        },
        format(self, value, unit) {
            return relative(recordOf(self, "RelativeTimeFormat", "format"), value, unit, false);
        },
        formatToParts(self, value, unit) {
            return relative(recordOf(self, "RelativeTimeFormat", "formatToParts"), value, unit, true);
        },
    };

    // === Characters, words and sentences ===

    const segmenterRecord = (locales, options) => {
        const requested = localeList(locales);
        const given = optionsObject(options);
        const record = create(null);
        record.kind = "Segmenter";
        readLocaleMatcher(given);
        record.locale = resolve(requested, "")[0];
        record.granularity = stringOption(given, "granularity",
            ["grapheme", "word", "sentence"], "grapheme");
        record.key = `${record.locale}|${record.granularity}`;
        return record;
    };
    // A text is taken apart as far as somebody looks, a piece of this size at a
    // time: a page may ask for the first word of a very long one. What follows
    // the end of such a piece has a say in where the last boundaries before it
    // are, so those are left for the next time.
    const PIECE = 4096;
    const UNSURE = 4;
    // `ends` has twice the place where each segment ends, and one more for one
    // that is like a word.
    const knownEnd = ({ ends }) => (ends.length === 0 ? 0 : ends[ends.length - 1] >> 1);
    const lookFurther = (record) => {
        const { text, ends, key } = record;
        const from = knownEnd(record);
        for (let size = PIECE; ; size *= 2) {
            const isRest = from + size >= text.length;
            const piece = apply(slice, text, [from, from + size]);
            const found = native.segment(key, apply(toWellFormed, piece, []));
            const count = isRest ? found.length : found.length - UNSURE;
            for (let i = 0; i < count; i++) append(ends, from * 2 + found[i]);
            if (count > 0 || isRest) return;
        }
    };
    const segmentData = (record, index) => {
        const { text, ends } = record;
        const start = index === 0 ? 0 : ends[index - 1] >> 1;
        const segment = apply(slice, text, [start, ends[index] >> 1]);
        return record.isWords
            ? { segment, index: start, input: text, isWordLike: (ends[index] & 1) === 1 }
            : { segment, index: start, input: text };
    };
    const addMethods = (object, methods, names) => {
        for (let i = 0; i < names.length; i++) {
            defineProperty(object, names[i], {
                __proto__: null, value: methods[names[i]], writable: true, enumerable: false,
                configurable: true,
            });
        }
    };
    const SegmentsProto = {};
    addMethods(SegmentsProto, {
        containing(index) {
            const record = recordOf(this, "Segments", "containing");
            const place = +index;
            const at = isNaN(place) ? 0 : trunc(place) + 0;
            if (at < 0 || at >= record.text.length) return undefined;
            while (knownEnd(record) <= at) lookFurther(record);
            // The first segment that ends behind it.
            let least = 0;
            let most = record.ends.length - 1;
            while (least < most) {
                const middle = (least + most) >> 1;
                if (record.ends[middle] >> 1 > at) most = middle;
                else least = middle + 1;
            }
            return segmentData(record, least);
        },
        [iterator]() {
            const record = create(null);
            record.kind = "Segment Iterator";
            record.of = recordOf(this, "Segments", "[Symbol.iterator]");
            record.next = 0;
            const object = create(SegmentIteratorProto);
            new Holder(object, record);
            return object;
        },
    }, ["containing", iterator]);
    const SegmentIteratorProto = create(IteratorProto);
    addMethods(SegmentIteratorProto, {
        next() {
            const record = recordOf(this, "Segment Iterator", "next");
            const { of, next } = record;
            if (next === of.ends.length && knownEnd(of) < of.text.length) lookFurther(of);
            if (next === of.ends.length) return { value: undefined, done: true };
            record.next = next + 1;
            return { value: segmentData(of, next), done: false };
        },
    }, ["next"]);
    defineProperty(SegmentIteratorProto, toStringTag, {
        __proto__: null, value: "Segmenter String Iterator", writable: false, enumerable: false,
        configurable: true,
    });
    const Segmenter = {
        create(self, newTarget, locales, options) {
            return make(self, newTarget, segmenterRecord(locales, options));
        },
        resolvedOptions(self) {
            return resolvedOptions(recordOf(self, "Segmenter", "resolvedOptions"),
                ["locale", "granularity"]);
        },
        segment(self, string) {
            const segmenter = recordOf(self, "Segmenter", "segment");
            const record = create(null);
            record.kind = "Segments";
            record.text = `${string}`;
            record.key = segmenter.key;
            record.isWords = segmenter.granularity === "word";
            record.ends = [];
            const object = create(SegmentsProto);
            new Holder(object, record);
            return object;
        },
    };

    // === What it replaces ===

    // Such a method takes the options with every call, and most calls take none.
    // What came of the last ones without is kept, by the method.
    const kept = create(null);
    const recordFor = (method, locales, options, read) => {
        if (options !== undefined || (locales !== undefined && typeof locales !== "string")) {
            return read(locales, options);
        }
        const asked = `${native.defaultLocale()}|${locales}`;
        const known = kept[method];
        if (known !== undefined && known.asked === asked) return known;
        const record = read(locales, options);
        record.asked = asked;
        kept[method] = record;
        return record;
    };

    const textOf = (value) => {
        if (value === undefined || value === null) {
            throw new TypeErrorCtor("Cannot convert undefined or null to object");
        }
        return `${value}`;
    };
    // Half a character that stands alone is as it is in capitals. The natives
    // know of whole ones only.
    const changePieces = (text, change) => {
        if (apply(isWellFormed, text, [])) return change(text);
        let changed = "";
        let from = 0;
        for (let i = 0; i < text.length; i++) {
            const point = apply(codePointAt, text, [i]);
            if (point >= 0xD800 && point <= 0xDFFF) {
                changed += change(apply(slice, text, [from, i])) + text[i];
                from = i + 1;
            } else if (point > 0xFFFF) {
                i++;
            }
        }
        return changed + change(apply(slice, text, [from]));
    };

    // What joins the elements of a list is up to us, and in every browser it is
    // a comma.
    const joinLocal = (list, length, locales, options) => {
        let text = "";
        for (let i = 0; i < length; i++) {
            if (i > 0) text += ",";
            const element = list[i];
            if (element === undefined || element === null) continue;
            text += `${apply(element.toLocaleString, element, [locales, options])}`;
        }
        return text;
    };
    // A list that has itself in it says nothing there.
    const joining = [];

    return {
        __proto__: null,
        Collator, DateTimeFormat, ListFormat, Locale, NumberFormat, PluralRules,
        RelativeTimeFormat, Segmenter, supportedLocalesOf,
        getCanonicalLocales(locales) { return native.split(localeList(locales)); },
        supportedValuesOf(key) {
            const name = `${key}`;
            if (!has(["calendar", "collation", "currency", "numberingSystem", "timeZone", "unit"], name)) {
                throw new RangeErrorCtor(`Invalid key: ${quoted(name)}`);
            }
            return native.supportedValues(name);
        },
        localeCompare(self, that, locales, options) {
            const text = textOf(self);
            const other = `${that}`;
            const record = recordFor("localeCompare", locales, options, collatorRecord);
            return native.compare(record.key, text, other);
        },
        changeCase(self, locales, isUpper) {
            const text = textOf(self);
            const tags = localeList(locales);
            // Few languages have rules of their own.
            if (!native.hasOwnCase(tags)) return apply(isUpper ? toUpperCase : toLowerCase, text, []);
            return changePieces(text, (piece) => native.changeCase(tags, piece, isUpper));
        },
        numberToLocaleString(self, locales, options) {
            const value = numeral(apply(numberValueOf, self, []));
            const record = recordFor("number", locales, options, numberRecord);
            return formatted(native.number(record.key, value, false));
        },
        bigintToLocaleString(self, locales, options) {
            const value = StringCtor(apply(bigintValueOf, self, []));
            const record = recordFor("number", locales, options, numberRecord);
            return formatted(native.number(record.key, value, false));
        },
        dateToLocaleString(self, locales, options, required, defaults) {
            const time = apply(dateValueOf, self, []);
            if (isNaN(time)) return "Invalid Date";
            const record = recordFor(required, locales, options,
                (of, given) => dateRecord(of, given, required, defaults));
            return formatDate(record, time, false);
        },
        arrayToLocaleString(self, locales, options) {
            const list = toObject(self);
            for (let i = 0; i < joining.length; i++) if (joining[i] === list) return "";
            append(joining, list);
            try {
                return joinLocal(list, toLength(list.length), locales, options);
            } finally {
                joining.length -= 1;
            }
        },
        typedArrayToLocaleString(self, locales, options) {
            // Throws for what is no such array, and for one without its buffer.
            apply(typedArrayAt, self, [0]);
            return joinLocal(self, apply(typedArrayLength, self, []), locales, options);
        },
    };
});
