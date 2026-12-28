# ADR-0062: `Intl` on ICU4X, with the patterns of CLDR

- Status: accepted
- Date: 2026-12-28
- Amends: ADR-0051 (D4)

## Context

QuickJS-NG has no `Intl`. A page that names it gets a `ReferenceError`, which ends
the script of many an application. Worse, `toLocaleString()`, `localeCompare()` and
their like were there and did not do what they say: `(1234567.891)
.toLocaleString('de-DE')` was `1234567.891`, and every date had the shape that the
engine writes in English, whatever locale was asked for. That is P6 upside down.

What a page expects here is not only ECMA-402. The standard leaves nearly every text
to the implementation, and all browsers have the same one underneath, ICU with the
data of CLDR. Pages compare such texts, take them apart and split them at commas. So
the measure is what ICU says, and node, which has the ICU of Chrome, says it on the
command line.

## Decision

### D1 — A crate of its own, `crates/intl`

It knows nothing of JavaScript and nothing of the DOM. Options go in as one string,
text comes out, in parts. `bindings` depends on it and nobody else does. It has no
state but the tables in the program.

### D2 — Names from ICU4X, patterns from CLDR

ICU4X 2.4, with its data compiled in, has the names of months, days, zones and
currencies, the calendars, the rules of plurals, collation, segmentation and lists.
It has formatters of dates and numbers, too, and we do not use them. They give a date
the fields that they think go together, where ECMA-402 lets a page ask for any, and
their patterns are not to be had.

So the patterns come straight from CLDR. `cargo xtask intl-data` makes four tables of
text out of a pinned release (`crates/intl/data`, 730 KiB, checked in): patterns of
dates and of their ranges, parts of the day, forms of offsets, and what ICU4X keeps
to itself or leaves out of numbers: symbols, patterns, the numerals of each script,
the digits of currencies, which hours, calendars and weeks a region has, and the
older names of keywords. CI does not regenerate them, for that would need the
network.

The release of CLDR has to be the one that the data of the `icu_*` crates was made
of. They are pinned exactly, and `VERSION` in `xtask/src/cldr.rs` goes along with
them. They go along with stylo and parley as well, which bring some of the same
crates.

### D3 — What CLDR does not say is done as ICU does it

CLDR has patterns for some sets of fields. Which one to take for others, how to
change it, when two are joined, when both ends of a range are written in full: UTS 35
gives an outline, and ICU's `DateTimePatternGenerator` and `DateIntervalFormat` are
what browsers do. Their tables and the order of their steps are written anew in Rust
(`pattern.rs`, `interval.rs`), and so are the rules for what stands around a number
(`number.rs`). These, the tables and the `icu_*` crates are under the licence of
Unicode, which asks for its text to go with every copy: `crates/intl/LICENSE-UNICODE`
and `PROVENANCE.md`.

### D4 — The script half is two scripts, and a page pays for one

`intl.js` checks options as ECMA-402 says, 1,200 lines of it. Run in every realm it
cost a tenth of the start of a window. So a realm runs `intl_names.js`, which has the
constructors, the prototypes and the names, each a shell, and takes hold of the
built-ins it will need before the page can change them. The first call of any of them
loads the rest. Nothing of the page is called on the way that the standard does not
name: the natives are on an object without a prototype, the options are read once
and in order, and state is behind private names.

### D5 — No start-up script keeps its source text

The names alone still cost 5.4 % of the start of a window. ADR-0051 D4 had left open
what this takes back: the bytecode of a start-up script is now written without the
text of its functions, all of them and not only those of `Intl`. A window starts 2 %
faster than before there was an `Intl`. A page can see it, for `String(fetch)` is
`function fetch() { [native code] }`, which is what ECMAScript asks of functions that
come with the engine. Lines and names in stack traces stay.

### D6 — A formatter is a string and a cache

The object of a page holds the options it settled on, summed up in one string. The
formatter for a string is made when it is first used and kept in the runtime, 32 of a
kind, the ones used last. No object of script owns anything of Rust, so nothing has
to be released when it is collected, and no page can hold more than the cache by
making a million objects. `toLocaleString()` in a loop finds its formatter there.

### D7 — The libraries may panic, and the page gets an exception

A page chooses the arguments, and these are not libraries that were written for
hostile ones. Every call goes through `catch_unwind`. The formatter that it happened
in is dropped, and the page sees a `RangeError`. The size of what goes in is bounded
where the cost is not in proportion: a number has 32,000 digits at the most, and a
text is taken apart in pieces, as its segments are asked for. The last few boundaries
of a piece are found again with the next, since what follows may move them.

### D8 — The locale and the time zone

The default locale is `navigator.language`, in a worker as well, and so moves with
`Emulation.setLocaleOverride`. A locale is matched by the longest prefix we have, for
`best fit` as for `lookup`.

The time zone by default is that of the system. Its name comes from the system and
its offset from `Date`, or the two would disagree wherever `Date` errs, as it does on
Windows for a date in the other half of the year. For a zone that is named the rules
are those of the bundled database, whatever the system has. This lets a page know the
name of the zone and not just its offset, as in every browser. `timezoneId` of a
driver is refused as before: `Date` cannot be moved to another zone.

### D9 — What is missing is absent, or an error

`DisplayNames` and `DurationFormat` are not installed. `NumberFormat` with `style:
'unit'` is a `RangeError`, and `supportedValuesOf('unit')` is empty: a number without
its unit would be a wrong answer nobody notices. `supportedLocalesOf` does not name a
language that a constructor would answer in English.

### D10 — `cargo xtask test262`

The part of test262 for ECMA-402 is vendored, less the tests of `Temporal`. The
expectations have two sides like those of WPT, and a job of CI holds them. The tests
run in workers, but for those that need a second realm. What they cannot say is
whether a text is the right one. That is in `crates/page/tests/intl/`: 2,000 lines of
what node answers in 48 languages, saved in the repository, so that CI needs no node.

### D11 — A build may leave it out

Not everyone who renders pages needs their languages, and twelve megabytes are a third
of the program. So `Intl` is a choice of the build, on by default:

| Feature | Without it | Smaller by |
|---|---|---|
| `intl` | no `Intl`, as if this record had not been made | 12.0 MiB |
| `intl-words` | words of six scripts are not known | 2.9 MiB |
| `intl-currency-names` | the code of a currency for its name | 1.6 MiB |

`bindings` has the features, and every crate above it passes them on, so that one can
build any of them alone. The dependencies between our crates are without default
features for the same reason: a single one with them would turn all of them on.

Without `intl` nothing pretends: `Intl` is not there, and what ECMA-262 has of its own
goes by no language, as it allows. A page can check that, and hardly any does, since
every browser has `Intl`. So a script that formats a date may stop with a
`ReferenceError`, in English like in any other language, and such a build is for pages
one knows. The README says so.

The other two break no script, but they are less honest than we like to be (P6), for a
page cannot find out that they are missing. ECMA-402 permits both, and the alternatives
are worse. A currency without a name has its code there anyway. And a
`Segmenter` cannot refuse a language, since it goes by the text and not by the locale.
What the library does without a dictionary, though, is to take a whole sentence for one
word. We end a word at each character of these scripts, which is what the rules of
UAX 29 say of ideographs when nobody knows better.

The dictionary of Chinese and Japanese (2.0 MiB) could be parted from those of
South-East Asia (1.0 MiB), but only through an interface that the library calls
unstable.

A build of the workspace has all of `Intl`, for xtask runs test262 with it. A job of CI
lints and tests two of the smaller builds, that without anything and that with `intl`
alone.

## Consequences

- The program grows by 12 MiB, from 26 to 38. Of this 3.4 MiB are names around dates,
  3.0 the dictionaries that Chinese, Japanese, Thai, Lao, Khmer and Burmese are taken
  apart with, 2.2 names of currencies and relative times, 1.1 orders of collation and
  0.7 our tables.
- Against node 26 with the same CLDR, in every language that both have: 99.0 % of
  280,000 dates are the same to the letter, 99.8 % of ranges, 98.5 % of 865,000
  numbers, and of lists, relative times and orders more than 99.9 %.
- Where they differ, it is often the published CLDR against the tables in ICU: marks
  of direction in Persian, a hyphen in Hebrew. We go by CLDR. Dates before 1582 in the
  Buddhist calendar are Gregorian here and Julian there. More than half of what differs
  in numbers is one pair of options, `style: 'percent'` with `notation: 'compact'`,
  for which ICU goes to its units of measurement.
- Words of Chinese, Japanese, Thai, Khmer and Burmese differ where the dictionaries do,
  and a mark that joins letters of Khmer (U+17D2) ends a character here and joins the
  next letter there, unless both belong to one syllable.
- 113 languages and regions of CLDR are not here, Manx, Malagasy and Swiss German among
  them, since ICU4X has no names for them. They are the ones that CLDR itself counts as
  unfinished. `crates/intl/tests/every_locale.rs` fails if one of ours gets into that
  state.
- A search by `Collator` with `usage: 'search'` uses the order for sorting that comes
  nearest. ICU4X has no data for searching.
- A subclass whose `prototype` is no object, of a constructor from another window,
  gets the prototypes of the window that the method is of. The same holds for all of
  our constructors.
- Taking a text apart into words takes 0.3 ms for 900 characters, three times what V8
  needs. Everything else costs about a microsecond a call, and ten for a new formatter.
- `icu_experimental` breaks its interface in almost every release, and a bump of
  stylo may force one of it.
