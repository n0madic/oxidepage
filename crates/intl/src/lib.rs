//! What the ECMAScript Internationalization API says (ADR-0062).
//!
//! Options go in and text comes out, whole or in parts. Nothing here knows of
//! JavaScript: checking the options of a caller and making objects is up to
//! `bindings`. The names and rules of languages come with ICU4X, the patterns
//! of dates and numbers from the tables in `data/`.

pub mod case;
pub mod collate;
mod data;
pub mod date;
mod decimal;
mod interval;
pub mod list;
pub mod locale;
pub mod number;
pub mod parts;
mod pattern;
pub mod plural;
pub mod relative;
pub mod segment;
pub mod zone;

/// Runs what may fail in one of the libraries underneath. A page chooses the
/// arguments, and must not end the process with them.
///
/// # Errors
///
/// If it panicked. What it worked on is not to be used again.
pub fn guarded<T>(work: impl FnOnce() -> T) -> Result<T, Panicked> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|_| Panicked)
}

/// See [`guarded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panicked;
