//! Subresource Integrity: whether a response is the one its request described
//! (ADR-0059).
//!
//! It is asked where a response leaves the service for whoever wanted it, and
//! the answer to "no" is a network error, so nobody gets to see a body that was
//! not the expected one. That goes for a response a driver made up as well.

use ring::digest;

use crate::data::encode_base64;
use crate::{FetchOutcome, NetError, NetResult, ResponseType};

/// The hash functions that `integrity` can name, the weakest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum HashFunction {
    Sha256,
    Sha384,
    Sha512,
}

impl HashFunction {
    /// By a name in upper or lower case. One that is passed over is not
    /// checked, and nobody would know.
    fn named(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "sha256" => Some(Self::Sha256),
            "sha384" => Some(Self::Sha384),
            "sha512" => Some(Self::Sha512),
            _ => None,
        }
    }

    fn hash(self, bytes: &[u8]) -> digest::Digest {
        let algorithm = match self {
            Self::Sha256 => &digest::SHA256,
            Self::Sha384 => &digest::SHA384,
            Self::Sha512 => &digest::SHA512,
        };
        digest::digest(algorithm, bytes)
    }
}

/// The hashes that count out of an `integrity` attribute: those of the
/// strongest function it names. A stronger one is there for whoever knows it,
/// and a weaker one for whoever does not.
///
/// What names no known function, or is no hash, is passed over: a page may be
/// ahead of the browser that shows it.
fn strongest(integrity: &str) -> Option<(HashFunction, Vec<String>)> {
    let known: Vec<(HashFunction, String)> = integrity
        .split_ascii_whitespace()
        .filter_map(|item| {
            // Options follow a `?`, and none is defined.
            let hash = item.split('?').next()?;
            let (function, value) = hash.split_once('-')?;
            Some((HashFunction::named(function)?, normal_base64(value)?))
        })
        .collect();
    let function = known.iter().map(|&(function, _)| function).max()?;
    let hashes = known.into_iter().filter(|&(of, _)| of == function);
    Some((function, hashes.map(|(_, hash)| hash).collect()))
}

/// `value` in the alphabet that [`encode_base64`] writes, without padding.
/// `None` if it is no base64.
fn normal_base64(value: &str) -> Option<String> {
    let digits = value.trim_end_matches('=');
    if digits.is_empty() || value.len() - digits.len() > 2 {
        return None;
    }
    digits
        .chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '+' | '/' => Some(c),
            '-' => Some('+'),
            '_' => Some('/'),
            _ => None,
        })
        .collect()
}

/// Passes on `outcome` if it is what `integrity` says, and a network error
/// otherwise.
pub(crate) fn verified(integrity: &str, outcome: FetchOutcome) -> NetResult<FetchOutcome> {
    let Some((function, expected)) = strongest(integrity) else {
        return Ok(outcome);
    };
    let url = &outcome.head.final_url;
    // Without looking at it: whether another origin's body has a given hash is
    // for that origin to tell, and it tells by CORS.
    if outcome.head.response_type == ResponseType::Opaque {
        return Err(NetError::blocked(format!(
            "integrity: `{url}` is from another origin, and was not asked for with CORS"
        )));
    }
    let hash = encode_base64(function.hash(&outcome.body).as_ref());
    if expected
        .iter()
        .any(|wanted| wanted == hash.trim_end_matches('='))
    {
        return Ok(outcome);
    }
    Err(NetError::blocked(format!(
        "integrity: `{url}` does not have the expected hash"
    )))
}

#[cfg(test)]
mod tests {
    use super::{HashFunction, strongest};

    /// Of `hello`.
    const SHA256: &str = "sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=";

    #[test]
    fn a_hash_is_a_known_function_and_base64() {
        for (integrity, expected) in [
            ("", None),
            ("  \t\n", None),
            ("sha256", None),
            ("sha256-", None),
            ("sha256-...", None),
            ("sha256-====", None),
            ("sha256-YWJj===", None),
            ("sha1-YWJj", None),
            ("foo666-YWJj", None),
            ("sha256-YWJj", Some((HashFunction::Sha256, vec!["YWJj"]))),
            ("SHA256-YWJj", Some((HashFunction::Sha256, vec!["YWJj"]))),
            ("sha384-YW_-", Some((HashFunction::Sha384, vec!["YW/+"]))),
            ("sha512-YQ==", Some((HashFunction::Sha512, vec!["YQ"]))),
            (
                "sha256-YWJj?type=text/css?more",
                Some((HashFunction::Sha256, vec!["YWJj"])),
            ),
        ] {
            let expected = expected.map(|(function, hashes): (_, Vec<&str>)| {
                (function, hashes.into_iter().map(str::to_owned).collect())
            });
            assert_eq!(strongest(integrity), expected, "{integrity:?}");
        }
    }

    #[test]
    fn only_the_strongest_function_counts() {
        let integrity = format!("{SHA256} sha512-YQ== foo666-YWJj\nsha384-YWJj sha512-Yg==");
        assert_eq!(
            strongest(&integrity),
            Some((HashFunction::Sha512, vec!["YQ".to_owned(), "Yg".to_owned()]))
        );
    }

    #[test]
    fn the_hashes_are_those_of_the_published_functions() {
        let hash =
            |function: HashFunction| crate::data::encode_base64(function.hash(b"hello").as_ref());
        assert_eq!(format!("sha256-{}", hash(HashFunction::Sha256)), SHA256);
        assert_eq!(
            hash(HashFunction::Sha384),
            "WeF0h3dEjGnea4ANejO7+5/xtGPkQ1TDVTvNucZm+pASWjx5+QOXvfX2oT3oKGhP"
        );
        assert_eq!(hash(HashFunction::Sha512).len(), 88);
    }
}
