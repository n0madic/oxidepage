//! Answers cases read from the standard input, one a line, for comparing with
//! another implementation: `cargo run --release -p oxidepage-intl --example
//! probe < cases`. A line is the function, its options key and its arguments,
//! with tabs in between.

use std::io::{BufRead, Write};

use oxidepage_intl::case;
use oxidepage_intl::collate::Collator;
use oxidepage_intl::date::DateFormat;
use oxidepage_intl::list::ListFormat;
use oxidepage_intl::number::NumberFormat;
use oxidepage_intl::parts::Parts;
use oxidepage_intl::plural::PluralRules;
use oxidepage_intl::relative::RelativeTimeFormat;
use oxidepage_intl::segment::Segmenter;

fn main() {
    let stdin = std::io::stdin().lock();
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for line in stdin.lines().map_while(Result::ok) {
        let words: Vec<&str> = line.split('\t').collect();
        let answer = answer(&words).unwrap_or_else(|| "?".into());
        if writeln!(out, "{answer}").is_err() {
            return;
        }
    }
}

/// `kind:text` for every part, and `<` or `>` in front for the ends of a range.
fn parts(parts: Parts) -> String {
    let mut text = String::new();
    for part in parts.0 {
        text.push_str(match part.source.name() {
            "startRange" => "<",
            "endRange" => ">",
            _ => "",
        });
        text.push_str(part.kind);
        text.push(':');
        text.push_str(&part.text);
        text.push('|');
    }
    text
}

fn answer(words: &[&str]) -> Option<String> {
    let (function, key) = (*words.first()?, *words.get(1)?);
    let arg = |at: usize| words.get(at + 2).copied();
    Some(match function {
        "date" => parts(DateFormat::new(key)?.format(arg(0)?.parse().ok()?, 0)),
        "date-range" => {
            let time = |at| Some((arg(at)?.parse().ok()?, 0));
            parts(DateFormat::new(key)?.format_range(time(0)?, time(1)?))
        }
        "number" => parts(NumberFormat::new(key)?.format(arg(0)?)?),
        "number-range" => parts(NumberFormat::new(key)?.format_range(arg(0)?, arg(1)?)?),
        "plural" => PluralRules::new(key)?.select(arg(0)?)?.to_owned(),
        "plural-range" => PluralRules::new(key)?
            .select_range(arg(0)?, arg(1)?)?
            .to_owned(),
        "compare" => format!("{:?}", Collator::new(key)?.compare(arg(0)?, arg(1)?)),
        "list" => {
            let texts: Vec<_> = words[2..].iter().map(|text| (*text).to_owned()).collect();
            let literals = ListFormat::new(key)?.around(&texts);
            let mut list = String::new();
            for (at, literal) in literals.iter().enumerate() {
                if !literal.is_empty() {
                    list += &format!("literal:{literal}|");
                }
                if let Some(text) = texts.get(at) {
                    list += &format!("element:{text}|");
                }
            }
            list
        }
        "relative" => parts(RelativeTimeFormat::new(key)?.format(arg(0)?, arg(1)?)?),
        "segment" => Segmenter::new(key)?
            .ends(arg(0)?)
            .iter()
            .map(|end| format!("{}{}", end.at, if end.is_word { "w" } else { "" }))
            .collect::<Vec<_>>()
            .join(" "),
        "case" => case::change(key, arg(1)?, arg(0)? == "upper")?,
        "categories" => PluralRules::new(key)?.categories().join(","),
        _ => return None,
    })
}
