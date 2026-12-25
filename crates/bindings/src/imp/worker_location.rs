//! `WorkerLocation`: the address of a worker's script.
//!
//! The worker's document URL, so every getter is `Location`'s; what is missing
//! is everything that navigates.

pub(crate) use super::location::{
    hash, host, hostname, href, origin, pathname, port, protocol, search,
};
