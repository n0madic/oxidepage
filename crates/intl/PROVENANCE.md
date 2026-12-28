# What is not our own here

The code of this crate is under the licence of the project, MIT, but for the
parts named below. Those are under the licence of Unicode, whose text goes with
every copy of them: it is in [`LICENSE-UNICODE`](LICENSE-UNICODE).

## `data/*.txt`

- Source: CLDR 49.0.0, <https://github.com/unicode-org/cldr-json>, revision
  `a4b67247b446fd51b475991017a2481911210c60`.
- License: Unicode-3.0.
- Made by `cargo xtask intl-data`, which chooses, folds and merges what
  it reads; nothing in them is written by hand.

## Rules taken over from ICU

- Which pattern a date gets for the fields asked for, and how it is changed to
  have them: `src/pattern.rs`, after `DateTimePatternGenerator`.
- Ranges of dates: `src/interval.rs`, after `DateIntervalFormat`.
- What stands around the digits of a number and between the ends of a range:
  `src/number.rs`, after `number::impl`.
- Source: <https://github.com/unicode-org/icu>. License: Unicode-3.0, and for
  what is older than 2016 that of ICU 1.8.1 to 57.1.

They are written anew in Rust, but with the tables, the distances and the order
of the steps of the original, because that is what pages know from browsers.

## `icu_*` crates

- Source: <https://github.com/unicode-org/icu4x>, with the data they bring along.
  License: Unicode-3.0.
- The dictionaries that Chinese, Japanese, Thai, Lao, Khmer and Burmese texts are
  taken apart with are those of ICU, and three of them have authors of their own,
  whom `LICENSE-UNICODE` names.

The rules of time zones come with `jiff` (MIT or Unlicense), from the Time Zone
Database, which is in the public domain.
