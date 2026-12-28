//! Every locale we say we support has all that its formatters ask for.
//!
//! The tables of `data/` and the data of the `icu_*` crates are made of the same
//! release of CLDR, but not of the same locales. A name that is missing on
//! either side is a panic or an empty text here, and not on somebody's page.

use oxidepage_intl::collate::Collator;
use oxidepage_intl::date::DateFormat;
use oxidepage_intl::list::ListFormat;
use oxidepage_intl::locale;
use oxidepage_intl::number::NumberFormat;
use oxidepage_intl::plural::PluralRules;
use oxidepage_intl::relative::RelativeTimeFormat;

/// 2024-03-10T15:05:07.089Z.
const TIME: i64 = 1_710_083_107_089;
const DAY: i64 = 86_400_000;

const CALENDARS: [&str; 5] = ["gregory", "hebrew", "chinese", "japanese", "islamic-civil"];
/// Everything after the numbering system, for a time in full.
const WAYS_OF_DATES: [&str; 2] = [
    "UTC|h23||||||||||||full|full",
    "Europe/Kyiv|h12|long|long|numeric|long|numeric|long|numeric|2-digit|2-digit|3|longGeneric||",
];
/// Everything after the numbering system.
const WAYS_OF_NUMBERS: [&str; 5] = [
    "decimal||||standard||auto|auto|1|0|3|1|21|fractionDigits|1|halfExpand|auto",
    "percent||||standard||auto|always|1|0|0|1|21|fractionDigits|1|halfExpand|auto",
    "currency|EUR|name|standard|standard||auto|auto|1|2|2|1|21|fractionDigits|1|halfExpand|auto",
    "currency|USD|symbol|accounting|standard||auto|auto|1|2|2|1|21|fractionDigits|1|halfExpand|auto",
    "decimal||||compact|long|min2|auto|1|0|0|1|2|morePrecision|1|halfExpand|auto",
];

/// Goes through the locales on some threads, each with formatters of its own:
/// those of ICU4X stay on the thread they were made on.
fn for_every_locale(check: fn(&str)) {
    const THREADS: usize = 4;
    let all = locale::supported();
    assert!(all.len() > 700, "{}", all.len());
    std::thread::scope(|scope| {
        for first in 0..THREADS {
            scope.spawn(move || {
                for tag in all.iter().skip(first).step_by(THREADS) {
                    check(tag);
                }
            });
        }
    });
}

/// What a formatter is given for a locale: the one its data is of, its digits
/// and its calendar.
fn resolved(tag: &str) -> [String; 3] {
    let resolved = locale::resolve(&[tag], "en-US", &[("nu", None), ("ca", None)]);
    assert_eq!(resolved.locale, tag);
    let [numbers, calendar] = <[String; 2]>::try_from(resolved.values).expect("two");
    [resolved.data.to_owned(), numbers, calendar]
}

#[test]
fn dates() {
    for_every_locale(|tag| {
        let [_, numbers, own] = resolved(tag);
        for calendar in CALENDARS.into_iter().chain([&*own]) {
            for way in WAYS_OF_DATES {
                let key = format!("{tag}|{calendar}|{numbers}|{way}");
                let format = DateFormat::new(&key).unwrap_or_else(|| panic!("no {key}"));
                let one = format.format(TIME, 0);
                let range = format.format_range((TIME, 0), (TIME + 40 * DAY, 0));
                for text in [one.to_string(), range.to_string()] {
                    assert!(text.chars().count() > 12, "{key}: {text}");
                    assert!(!text.contains(['{', '}']), "{key}: {text}");
                }
                for part in one.0 {
                    assert!(!part.text.is_empty(), "{key}: no {}", part.kind);
                    // What ICU4X has for a language that it does not know.
                    let is_nobodys = part.kind == "month" && part.text == "M03";
                    assert!(calendar != "gregory" || !is_nobodys, "{key} has no names");
                }
            }
        }
    });
}

#[test]
fn numbers() {
    for_every_locale(|tag| {
        let [data, numbers, _] = resolved(tag);
        for way in WAYS_OF_NUMBERS {
            let key = format!("{data}|{numbers}|{way}");
            let format = NumberFormat::new(&key).unwrap_or_else(|| panic!("no {key}"));
            let text = format.format("-1234567.5").expect("a number").to_string();
            assert!(text.chars().count() > 2, "{key}: {text}");
            assert!(!text.contains(['¤', '{']), "{key}: {text}");
            assert!(format.format_range("1", "2500000").is_some(), "{key}");
        }
        for kind in ["cardinal", "ordinal"] {
            let key = format!("{kind}|{data}|{numbers}|{}", WAYS_OF_NUMBERS[0]);
            let rules = PluralRules::new(&key).unwrap_or_else(|| panic!("no {key}"));
            let categories = rules.categories();
            for number in ["0", "1", "2", "3", "11", "1.5"] {
                let category = rules.select(number).expect("a number");
                assert!(
                    categories.contains(&category),
                    "{key}: {number}, {category}"
                );
            }
        }
    });
}

#[test]
fn texts() {
    for_every_locale(|tag| {
        let [data, numbers, _] = resolved(tag);
        for kind in ["conjunction", "disjunction", "unit"] {
            let key = format!("{tag}|{kind}|long");
            let list = ListFormat::new(&key).unwrap_or_else(|| panic!("no {key}"));
            let texts = ["A", "B", "C"].map(str::to_owned);
            assert_eq!(list.around(&texts).len(), 4, "{key}");
        }
        for numeric in ["always", "auto"] {
            let key = format!("{tag}|{data}|{numbers}|long|{numeric}");
            let relative = RelativeTimeFormat::new(&key).unwrap_or_else(|| panic!("no {key}"));
            for unit in [
                "second", "minute", "hour", "day", "week", "month", "quarter", "year",
            ] {
                let text = relative.format("-1", unit).expect("a number").to_string();
                assert!(!text.is_empty(), "{key} {unit}");
                assert!(!text.contains('{'), "{key} {unit}: {text}");
            }
        }
        for usage in ["", "search"] {
            let key = format!("{tag}|{usage}|false|false|variant|false");
            assert!(Collator::new(&key).is_some(), "no {key}");
        }
    });
}
