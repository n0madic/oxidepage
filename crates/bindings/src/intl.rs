//! What `intl.js` asks of `crates/intl` (ADR-0062).
//!
//! The script checks the options of a caller and sums up those it settles on in
//! one string. The formatter for such a string is made when it is first used and
//! kept in the runtime, so that no object of script owns one: it can be made
//! again at any time, and none has to be told of a collected object.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use oxidepage_intl::case;
use oxidepage_intl::collate::{self, Collator};
use oxidepage_intl::date::DateFormat;
use oxidepage_intl::list::ListFormat;
use oxidepage_intl::number::{self, NumberFormat};
use oxidepage_intl::parts::Parts;
use oxidepage_intl::plural::PluralRules;
use oxidepage_intl::relative::{self, RelativeTimeFormat};
use oxidepage_intl::segment::Segmenter;
use oxidepage_intl::{guarded, locale, zone};
use oxidepage_js::{HostCall, HostFn, JsError, JsObject, JsScope, JsThrow, JsValue};

use crate::cx::world_state;
use crate::state::WorldState;

/// The formatters that were used last, by the options they were made of.
#[derive(Default)]
pub(crate) struct Formatters {
    collators: Cache<Collator>,
    dates: Cache<DateFormat>,
    lists: Cache<ListFormat>,
    numbers: Cache<NumberFormat>,
    plurals: Cache<PluralRules>,
    relative_times: Cache<RelativeTimeFormat>,
    segmenters: Cache<Segmenter>,
    /// What `navigator.language` was when the default locale was last asked
    /// for, and which locale of ours that is.
    default_locale: RefCell<Option<(String, String)>>,
}

/// How many of a kind are kept. A page has a handful; one that goes through all
/// languages is slower for it, and no larger.
const KEPT: usize = 32;

struct Cache<T> {
    /// With the time of its last use.
    entries: RefCell<HashMap<String, (u64, Rc<T>)>>,
    clock: Cell<u64>,
}

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self {
            entries: RefCell::default(),
            clock: Cell::new(0),
        }
    }
}

impl<T> Cache<T> {
    /// Does `work` with the formatter for `key`.
    ///
    /// The libraries underneath may fail an assertion on input that nobody
    /// thought of. The formatter it happened in is not used again.
    fn with<R>(
        &self,
        key: &str,
        make: impl FnOnce(&str) -> Option<T>,
        work: impl FnOnce(&T) -> R,
    ) -> Result<R, JsThrow> {
        let now = self.clock.get() + 1;
        self.clock.set(now);
        let known = self.entries.borrow_mut().get_mut(key).map(|entry| {
            entry.0 = now;
            entry.1.clone()
        });
        let formatter = match known {
            Some(formatter) => formatter,
            None => {
                let made = guarded(|| make(key)).ok().flatten().map(Rc::new);
                let made = made.ok_or_else(broken)?;
                let mut entries = self.entries.borrow_mut();
                if entries.len() >= KEPT {
                    let oldest = entries.iter().min_by_key(|(_, (used, _))| *used);
                    if let Some(oldest) = oldest.map(|(key, _)| key.clone()) {
                        entries.remove(&oldest);
                    }
                }
                entries.insert(key.to_owned(), (now, made.clone()));
                made
            }
        };
        guarded(|| work(&formatter)).map_err(|_| {
            self.entries.borrow_mut().remove(key);
            broken()
        })
    }
}

fn broken() -> JsThrow {
    JsThrow::Range("Internal error of the Intl implementation".to_owned())
}

/// Installs `Intl` and what belongs to it in the realm of `scope`. That is only
/// names (`intl_names.js`); what is behind them comes when one is first used.
pub(crate) fn install(scope: &dyn JsScope) -> Result<(), JsError> {
    // Straight to the engine: none of the natives can touch the DOM, which is
    // what `cx::native` looks after once a member returns.
    let load: HostFn = Rc::new(|scope: &dyn JsScope, call: HostCall| {
        // The page has run, and what it did to `Object.prototype` is not to
        // concern these.
        let natives = scope.new_object_with_proto(None)?;
        for (name, function) in NATIVES {
            let function: HostFn = Rc::new(function);
            let function = scope.new_function(name, 0, function)?;
            scope.set(&natives, name, &JsValue::Object(function))?;
        }
        let make = crate::engine_scripts::INTL.run(scope)?;
        let arguments = [JsValue::Object(natives), call.arg(0)];
        let made = scope.call(&make, &JsValue::Undefined, &arguments);
        made.map_err(JsThrow::from)
    });
    let load = scope.new_function("load", 1, load)?;
    let install = crate::engine_scripts::INTL_NAMES.run(scope)?;
    scope
        .call(&install, &JsValue::Undefined, &[JsValue::Object(load)])
        .map(drop)
}

type Native = fn(&dyn JsScope, HostCall) -> Result<JsValue, JsThrow>;

const NATIVES: [(&str, Native); 38] = [
    ("canonicalize", |_, call| {
        pure(|| locale::canonicalize(text(&call, 0)))
    }),
    ("supported", |scope, call| {
        let all = guarded(|| {
            tags(text(&call, 0))
                .filter(|tag| locale::is_supported(tag))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
        texts(scope, all.map_err(|_| broken())?)
    }),
    ("split", |scope, call| texts(scope, tags(text(&call, 0)))),
    ("resolve", resolve),
    ("keyword", |_, call| {
        pure(|| locale::canonicalize_keyword(text(&call, 0), text(&call, 1)))
    }),
    ("isSubtag", |_, call| {
        guarded(|| locale::is_subtag(text(&call, 0), text(&call, 1)))
            .map(JsValue::Bool)
            .map_err(|_| broken())
    }),
    ("withSubtags", |_, call| {
        let part = |at| given(&call, at);
        pure(|| locale::with_subtags(text(&call, 0), [part(1), part(2), part(3), part(4)]))
    }),
    ("withKeywords", |_, call| {
        let keywords = ["ca", "co", "fw", "hc", "kf", "kn", "nu"];
        let keywords: Vec<_> = keywords
            .iter()
            .enumerate()
            .map(|(at, key)| (*key, given(&call, at + 1)))
            .collect();
        pure(|| Some(locale::with_keywords(text(&call, 0), &keywords)))
    }),
    ("localePart", |_, call| {
        pure(|| locale::part(text(&call, 0), text(&call, 1)))
    }),
    ("localeInfo", locale_info),
    ("hourCycle", |_, call| {
        let is_short = match call.args.get(1) {
            Some(JsValue::Bool(is_short)) => Some(*is_short),
            _ => None,
        };
        pure(|| Some(locale::hour_cycle(text(&call, 0), is_short).to_owned()))
    }),
    ("maximize", |_, call| {
        pure(|| Some(locale::maximize(text(&call, 0))))
    }),
    ("minimize", |_, call| {
        pure(|| Some(locale::minimize(text(&call, 0))))
    }),
    ("supportedValues", |scope, call| {
        let values = guarded(|| locale::supported_values(text(&call, 0)));
        texts(scope, values.map_err(|_| broken())?)
    }),
    ("numeral", |_, call| {
        pure(|| number::numeral(text(&call, 0)))
    }),
    ("currency", |_, call| {
        pure(|| number::currency_code(text(&call, 0)))
    }),
    ("currencyDigits", |_, call| {
        let digits = number::currency_digits(text(&call, 0));
        Ok(JsValue::Number(f64::from(digits)))
    }),
    ("number", |scope, call| {
        let numbers = &world_state(scope)?.group.formatters.numbers;
        let answer = numbers.with(text(&call, 0), NumberFormat::new, |format| {
            format.format(text(&call, 1))
        })?;
        parts(scope, answer, &call, 2, false)
    }),
    ("numberRange", |scope, call| {
        let numbers = &world_state(scope)?.group.formatters.numbers;
        let answer = numbers.with(text(&call, 0), NumberFormat::new, |format| {
            format.format_range(text(&call, 1), text(&call, 2))
        })?;
        parts(scope, answer, &call, 3, true)
    }),
    ("plural", |scope, call| {
        plural(scope, &call, |rules| rules.select(text(&call, 1)))
    }),
    ("pluralRange", |scope, call| {
        plural(scope, &call, |rules| {
            rules.select_range(text(&call, 1), text(&call, 2))
        })
    }),
    ("pluralCategories", |scope, call| {
        let plurals = &world_state(scope)?.group.formatters.plurals;
        let names = plurals.with(text(&call, 0), PluralRules::new, PluralRules::categories)?;
        texts(scope, names)
    }),
    ("date", |scope, call| {
        let dates = &world_state(scope)?.group.formatters.dates;
        let answer = dates.with(text(&call, 0), DateFormat::new, |format| {
            let (time, offset) = moment(&call, 1);
            format.format(time, offset)
        })?;
        parts(scope, Some(answer), &call, 3, false)
    }),
    ("dateRange", |scope, call| {
        let dates = &world_state(scope)?.group.formatters.dates;
        let answer = dates.with(text(&call, 0), DateFormat::new, |format| {
            format.format_range(moment(&call, 1), moment(&call, 3))
        })?;
        parts(scope, Some(answer), &call, 5, true)
    }),
    ("dateFields", |scope, call| {
        let dates = &world_state(scope)?.group.formatters.dates;
        let fields = dates.with(text(&call, 0), DateFormat::new, DateFormat::fields)?;
        texts(scope, fields.into_iter().flat_map(<[&str; 2]>::from))
    }),
    ("timeZone", |_, call| {
        pure(|| zone::canonical_name(text(&call, 0)))
    }),
    ("systemTimeZone", |_, _| pure(|| Some(zone::system_name()))),
    ("defaultLocale", |scope, _| {
        let world = world_state(scope)?;
        Ok(JsValue::String(default_locale(&world)))
    }),
    ("compare", |scope, call| {
        let collators = &world_state(scope)?.group.formatters.collators;
        let order = collators.with(text(&call, 0), Collator::new, |collator| {
            collator.compare(text(&call, 1), text(&call, 2))
        })?;
        Ok(JsValue::Number(f64::from(order as i8)))
    }),
    ("ignoresPunctuation", |_, call| {
        guarded(|| collate::ignores_punctuation(text(&call, 0)))
            .map(JsValue::Bool)
            .map_err(|_| broken())
    }),
    ("list", |scope, call| {
        let listed = match call.args.get(1) {
            Some(JsValue::Object(listed)) => array(scope, listed)?,
            _ => Vec::new(),
        };
        let lists = &world_state(scope)?.group.formatters.lists;
        let literals = lists.with(text(&call, 0), ListFormat::new, |list| list.around(&listed))?;
        texts(scope, literals)
    }),
    ("timeUnit", |_, call| {
        pure(|| relative::unit(text(&call, 0)).map(str::to_owned))
    }),
    ("relative", |scope, call| {
        let relative_times = &world_state(scope)?.group.formatters.relative_times;
        let answer = relative_times.with(text(&call, 0), RelativeTimeFormat::new, |format| {
            format.format(text(&call, 1), text(&call, 2))
        })?;
        parts(scope, answer, &call, 3, false)
    }),
    ("segment", |scope, call| {
        let segmenters = &world_state(scope)?.group.formatters.segmenters;
        let ends = segmenters.with(text(&call, 0), Segmenter::new, |segmenter| {
            segmenter.ends(text(&call, 1))
        })?;
        // The script never asks for a text whose length is no `u32`.
        #[allow(clippy::cast_precision_loss)]
        let ends: Vec<_> = ends
            .into_iter()
            .map(|end| JsValue::Number((end.at * 2 + usize::from(end.is_word)) as f64))
            .collect();
        let ends = scope.new_array(&ends).map_err(JsThrow::from)?;
        Ok(JsValue::Object(ends))
    }),
    ("hasOwnCase", |scope, call| {
        let world = world_state(scope)?;
        let tag = first_or_default(&world, text(&call, 0));
        Ok(JsValue::Bool(case::has_own_rules(&tag)))
    }),
    ("changeCase", |scope, call| {
        let world = world_state(scope)?;
        let tag = first_or_default(&world, text(&call, 0));
        let to_capitals = matches!(call.args.get(2), Some(JsValue::Bool(true)));
        pure(|| case::change(&tag, text(&call, 1), to_capitals))
    }),
    ("isRightToLeft", |_, call| {
        guarded(|| locale::is_right_to_left(text(&call, 0)))
            .map(|known| known.map_or(JsValue::Undefined, JsValue::Bool))
            .map_err(|_| broken())
    }),
    ("isSupported", |_, call| {
        guarded(|| locale::is_supported(text(&call, 0)))
            .map(JsValue::Bool)
            .map_err(|_| broken())
    }),
];

/// The argument at `at` if it is text, and nothing if not.
fn text(call: &HostCall, at: usize) -> &str {
    given(call, at).unwrap_or_default()
}

fn given(call: &HostCall, at: usize) -> Option<&str> {
    match call.args.get(at) {
        Some(JsValue::String(text)) => Some(text),
        _ => None,
    }
}

/// The time at `at`, and behind it the offset of its zone. The script sees to it
/// that both are whole and that the time is one that a `Date` can have.
#[allow(clippy::cast_possible_truncation)]
fn moment(call: &HostCall, at: usize) -> (i64, i32) {
    let number = |at| match call.args.get(at) {
        Some(JsValue::Number(number)) => *number,
        _ => 0.0,
    };
    (number(at) as i64, number(at + 1) as i32)
}

/// The tags of a list as `intl.js` passes one, with commas in between.
fn tags(list: &str) -> impl Iterator<Item = &str> {
    list.split(',').filter(|tag| !tag.is_empty())
}

/// The answer of a function that needs nothing of the realm, `undefined` for
/// none.
fn pure(work: impl FnOnce() -> Option<String>) -> Result<JsValue, JsThrow> {
    guarded(work)
        .map(|answer| answer.map_or(JsValue::Undefined, JsValue::String))
        .map_err(|_| broken())
}

fn texts<T: Into<String>>(
    scope: &dyn JsScope,
    texts: impl IntoIterator<Item = T>,
) -> Result<JsValue, JsThrow> {
    let values: Vec<_> = texts
        .into_iter()
        .map(|text| JsValue::String(text.into()))
        .collect();
    let array = scope.new_array(&values).map_err(JsThrow::from)?;
    Ok(JsValue::Object(array))
}

/// Formatted text, or its parts if the argument at `at` asks for them.
fn parts(
    scope: &dyn JsScope,
    answer: Option<Parts>,
    call: &HostCall,
    at: usize,
    is_range: bool,
) -> Result<JsValue, JsThrow> {
    let Some(answer) = answer else {
        return Ok(JsValue::Undefined);
    };
    if !matches!(call.args.get(at), Some(JsValue::Bool(true))) {
        return Ok(JsValue::String(answer.to_string()));
    }
    let mut flat = Vec::with_capacity(answer.0.len() * 3);
    for part in answer.0 {
        flat.push(part.kind.to_owned());
        flat.push(part.text);
        if is_range {
            flat.push(part.source.name().to_owned());
        }
    }
    texts(scope, flat)
}

fn plural(
    scope: &dyn JsScope,
    call: &HostCall,
    work: impl FnOnce(&PluralRules) -> Option<&'static str>,
) -> Result<JsValue, JsThrow> {
    let plurals = &world_state(scope)?.group.formatters.plurals;
    let name = plurals.with(text(call, 0), PluralRules::new, work)?;
    Ok(name.map_or(JsValue::Undefined, |name| JsValue::String(name.to_owned())))
}

/// The locale of whoever does not ask for one: that of `navigator.language`.
fn default_locale(world: &WorldState) -> String {
    let languages = world.navigator.languages.borrow();
    let language = languages.first().map_or("", String::as_str);
    let mut known = world.group.formatters.default_locale.borrow_mut();
    match &*known {
        Some((asked, locale)) if asked == language => locale.clone(),
        _ => {
            let found = guarded(|| {
                locale::canonicalize(language)
                    .filter(|tag| locale::is_supported(tag))
                    .map(|tag| locale::resolve(&[tag.as_str()], "en-US", &[]).locale)
            });
            let locale = found.ok().flatten().unwrap_or_else(|| "en-US".to_owned());
            *known = Some((language.to_owned(), locale.clone()));
            locale
        }
    }
}

/// The first of a list of tags, or the default locale if there is none.
fn first_or_default(world: &WorldState, list: &str) -> String {
    let first = tags(list).next().map(str::to_owned);
    first.unwrap_or_else(|| default_locale(world))
}

/// The texts in an array that `intl.js` made.
fn array(scope: &dyn JsScope, array: &JsObject) -> Result<Vec<String>, JsThrow> {
    let length = scope.array_length(array).map_err(JsThrow::from)?;
    (0..length)
        .map(|at| match scope.array_get(array, at) {
            Ok(JsValue::String(text)) => Ok(text),
            Ok(_) => Ok(String::new()),
            Err(error) => Err(JsThrow::from(error)),
        })
        .collect()
}

/// `(tags, keys)`: which locale it is, the one whose data to use, and what each
/// of the keys is there.
fn resolve(scope: &dyn JsScope, call: HostCall) -> Result<JsValue, JsThrow> {
    let world = world_state(scope)?;
    let answer = guarded(|| {
        let requested: Vec<&str> = tags(text(&call, 0)).collect();
        let keys: Vec<_> = tags(text(&call, 1))
            .map(|key| match key.split_once('=') {
                Some((key, value)) => (key, Some(value)),
                None => (key, None),
            })
            .collect();
        locale::resolve(&requested, &default_locale(&world), &keys)
    });
    let answer = answer.map_err(|_| broken())?;
    let words = [answer.locale, answer.data.to_owned()];
    texts(scope, words.into_iter().chain(answer.values))
}

/// `(tag, what)`: what is customary where the locale is spoken.
fn locale_info(scope: &dyn JsScope, call: HostCall) -> Result<JsValue, JsThrow> {
    let (tag, what) = (text(&call, 0), text(&call, 1));
    if what == "week" {
        let days = guarded(|| locale::first_day_and_weekend(tag)).map_err(|_| broken())?;
        let days: Vec<_> = days
            .into_iter()
            .map(|day| JsValue::Number(f64::from(day)))
            .collect();
        let array = scope.new_array(&days).map_err(JsThrow::from)?;
        return Ok(JsValue::Object(array));
    }
    match guarded(|| locale::customary(tag, what)).map_err(|_| broken())? {
        Some(values) => texts(scope, values),
        None => Ok(JsValue::Undefined),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn made(_: &str) -> Option<usize> {
        Some(0)
    }

    /// A page may go through as many languages as it likes.
    #[test]
    fn only_the_last_used_are_kept() {
        let cache = Cache::default();
        for n in 0..KEPT * 3 {
            assert!(cache.with(&n.to_string(), made, |_| ()).is_ok());
            assert!(cache.with("often", made, |_| ()).is_ok());
        }
        let entries = cache.entries.borrow();
        assert_eq!(entries.len(), KEPT);
        assert!(entries.contains_key("often"));
        assert!(entries.contains_key(&(KEPT * 3 - 1).to_string()));
        assert!(!entries.contains_key("0"));
    }

    /// An assertion in a library is an exception of the page, and the formatter
    /// that it happened in is not asked again.
    #[test]
    fn a_panic_is_an_exception() {
        let cache = Cache::default();
        let is_broken = |result: Result<(), JsThrow>| matches!(result, Err(JsThrow::Range(_)));

        assert!(is_broken(cache.with("a", |_| panic!("made"), |(): &()| ())));
        assert!(cache.entries.borrow().is_empty());

        assert!(cache.with("a", |_| Some(()), |()| ()).is_ok());
        assert!(is_broken(cache.with("a", |_| None, |()| panic!("used"))));
        assert!(cache.entries.borrow().is_empty());
        assert!(cache.with("a", |_| Some(()), |()| ()).is_ok());
    }
}
