// Asks for what a page asks `Intl` for, in the languages most pages are in, and
// answers with a line for each. `crates/page/tests/intl.rs` compares the lines
// with those of node, whose ICU is that of Chrome. They are in `node.txt`, made
// once with `node crates/page/tests/intl/cases.js > crates/page/tests/intl/node.txt`
// (26.x, CLDR 49), and again when the data of `crates/intl` is that of another
// release of CLDR.
//
// Runs in both, so it uses nothing but the language itself.
(() => {
    "use strict";
    const LOCALES = ["en-US", "en-GB", "en-IN", "de-DE", "de-AT", "de-CH", "fr-FR", "fr-CA",
        "es-ES", "es-MX", "it-IT", "pt-BR", "pt-PT", "nl-NL", "sv-SE", "da-DK", "nb-NO", "fi-FI",
        "pl-PL", "cs-CZ", "sk-SK", "hu-HU", "ro-RO", "bg-BG", "el-GR", "ru-RU", "uk-UA", "sr-RS",
        "hr-HR", "lt-LT", "lv-LV", "et-EE", "tr-TR", "ar-EG", "ar-AE", "fa-IR", "he-IL", "hi-IN",
        "bn-BD", "ta-IN", "th-TH", "vi-VN", "id-ID", "ja-JP", "ko-KR", "zh-CN", "zh-TW", "zh-HK"];
    const lines = [];
    const line = (...words) => lines.push(words.join("\t").replace(/[\u00a0\u061c\u200e\u200f\u2009\u202f]/g,
        (mark) => `<${mark.codePointAt(0).toString(16)}>`));
    const parts = (list) => list.map(({ type, value, source, unit }) =>
        `${type}${source === undefined ? "" : ` ${source}`}${unit === undefined ? "" : ` ${unit}`}[${value}]`).join("");

    const time = Date.UTC(2024, 2, 5, 14, 7, 9, 45);
    const later = Date.UTC(2024, 2, 7, 22, 30);
    const zone = { timeZone: "Europe/Berlin" };
    const NUMBERS = [
        [1234567.891, {}],
        [-0.256, { style: "percent", maximumFractionDigits: 1 }],
        [1234.5, { style: "currency", currency: "EUR" }],
        [-1234.5, { style: "currency", currency: "USD", currencySign: "accounting" }],
        [1234.5, { style: "currency", currency: "JPY", currencyDisplay: "name" }],
        [1, { style: "currency", currency: "UAH", currencyDisplay: "name" }],
        [15300, { notation: "compact" }],
        [2500000, { notation: "compact", compactDisplay: "long" }],
        [98765, { maximumSignificantDigits: 2, signDisplay: "always" }],
        [0.00012, { notation: "scientific" }],
    ];
    const DATES = [
        {},
        { dateStyle: "full", timeStyle: "long" },
        { dateStyle: "long" },
        { dateStyle: "medium", timeStyle: "short" },
        { dateStyle: "short", timeStyle: "medium" },
        { weekday: "short", month: "short", day: "numeric" },
        { year: "numeric", month: "long" },
        { month: "2-digit", day: "2-digit" },
        { hour: "numeric" },
        { hour: "2-digit", minute: "2-digit", hour12: true },
        { hour: "numeric", minute: "numeric", timeZoneName: "short" },
        { weekday: "long" },
        { era: "short", year: "numeric" },
        { minute: "numeric", second: "numeric", fractionalSecondDigits: 2 },
    ];
    const WORDS = ["zebra", "Zoë", "äpfel", "Apfel", "apfel", "öl", "ol", "çelik", "cihaz", "chata",
        "cena", "čaj", "ñu", "nube", "ночь", "яма", "ёлка", "ель", "ґанок", "гай", "10", "9", "一", "丁",
        "あ", "ア", "가", "ا", "ب"];

    for (const locale of LOCALES) {
        for (const [number, options] of NUMBERS) {
            line(locale, "number", JSON.stringify(options), new Intl.NumberFormat(locale, options).format(number));
        }
        const amount = new Intl.NumberFormat(locale, { style: "currency", currency: "USD" });
        line(locale, "number parts", parts(amount.formatToParts(-1234.5)));
        line(locale, "number range", new Intl.NumberFormat(locale).formatRange(1000, 2500));
        for (const options of DATES) {
            const format = new Intl.DateTimeFormat(locale, { ...options, ...zone });
            line(locale, "date", JSON.stringify(options), format.format(time));
        }
        const short = new Intl.DateTimeFormat(locale, { dateStyle: "medium", ...zone });
        line(locale, "date parts", parts(short.formatToParts(time)));
        line(locale, "date range", short.formatRange(time, later));
        const month = new Intl.DateTimeFormat(locale, { month: "long", day: "numeric", ...zone });
        line(locale, "date range parts", parts(month.formatRangeToParts(time, later)));
        const clock = new Intl.DateTimeFormat(locale, { hour: "numeric", minute: "numeric", ...zone });
        line(locale, "time range", clock.formatRange(time, time + 5400000));
        for (const type of ["cardinal", "ordinal"]) {
            const rules = new Intl.PluralRules(locale, { type });
            line(locale, type, [0, 1, 2, 3, 5, 11, 21, 1.5, 1e6].map((n) => rules.select(n)).join());
        }
        for (const type of ["conjunction", "disjunction", "unit"]) {
            const list = new Intl.ListFormat(locale, { type });
            line(locale, type, list.format(["A", "B"]), list.format(["A", "B", "C"]));
        }
        for (const numeric of ["always", "auto"]) {
            const relative = new Intl.RelativeTimeFormat(locale, { numeric });
            line(locale, `relative ${numeric}`, relative.format(-1, "day"), relative.format(1, "week"),
                relative.format(-5, "month"), relative.format(2.5, "hours"));
        }
        line(locale, "relative parts",
            parts(new Intl.RelativeTimeFormat(locale, { style: "narrow" }).formatToParts(-1200, "minute")));
        line(locale, "order", [...WORDS].sort(new Intl.Collator(locale).compare).join(" "));
        line(locale, "order of numbers",
            [...WORDS].sort(new Intl.Collator(locale, { numeric: true, caseFirst: "upper" }).compare).join(" "));
        line(locale, "case", "iI ıİ άς ß".toLocaleUpperCase(locale), "iI ıİ ΆΣ".toLocaleLowerCase(locale));
    }

    const TEXTS = {
        en: "Mr. Smith can't pay $3.50. \"Really?\" she asked.",
        de: "Die Straße ist z. B. 3,5 km lang. Ja!",
        ru: "Привет, мир! Это тест – 5-й по счёту.",
        ja: "吾輩は猫である。名前はまだ無い。",
        zh: "我是中国人。今天天气很好。",
        th: "ประเทศไทยไม่มีการเว้นวรรค",
        hi: "नमस्ते दुनिया। क्षत्रिय",
        ko: "안녕하세요 세계. 좋네요.",
        ar: "مرحبا بالعالم. كيف حالك؟",
        und: "👨‍👩‍👧‍👦🇺🇦🇩🇪e\u0301 ok",
    };
    for (const locale in TEXTS) {
        for (const granularity of ["grapheme", "word", "sentence"]) {
            const segments = new Intl.Segmenter(locale, { granularity }).segment(TEXTS[locale]);
            line(locale, granularity,
                [...segments].map(({ segment, isWordLike }) => (isWordLike ? `[${segment}]` : segment)).join("|"));
        }
    }
    const answer = lines.join("\n");
    if (typeof process === "object") console.log(answer);
    return answer;
})();
