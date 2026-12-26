//! What a request keeps of the URLs it has been to.

use url::{Origin, Url};

use crate::fetch::{RequestMode, is_cross_origin};
use crate::metadata::FetchSite;

/// What the earlier URLs of a request decide for the ones after them. Every one
/// of these only ever grows: coming back to the initiator's origin takes
/// nothing back.
///
/// It travels with the request, because a chain can outlive one fetch. A driver
/// that answers an auth challenge, or makes a redirect up, has the request sent
/// anew from the middle of it (ADR-0055 D6).
#[derive(Clone, Debug, Default)]
pub struct RedirectChain {
    /// The request has been redirected at all.
    pub(crate) redirected: bool,
    /// Some URL was at another origin than the initiator's. The CORS gate then
    /// applies even if the last one is at the initiator's own.
    pub(crate) cross_origin: bool,
    /// Fetch §HTTP-redirect fetch: a cors-mode request that is redirected
    /// across origins continues with an opaque origin, so later hops carry
    /// `Origin: null` instead of naming the initiator.
    pub(crate) origin_opaque: bool,
    /// The farthest from the initiator that any URL was.
    pub(crate) site: Option<FetchSite>,
}

impl RedirectChain {
    /// Notes that the request goes to `url`, and returns whether that is
    /// another origin than the initiator's.
    pub(crate) fn visit(&mut self, initiator: Option<&Origin>, url: &Url) -> bool {
        let cross_origin = is_cross_origin(initiator, url);
        self.cross_origin |= cross_origin;
        self.site = self
            .site
            .max(initiator.map(|origin| FetchSite::of(origin, url)));
        cross_origin
    }

    /// Notes a redirect, and returns whether it leads to another origin: then
    /// the request may not keep its credentials.
    pub(crate) fn redirect(&mut self, mode: RequestMode, from: &Url, to: &Url) -> bool {
        self.redirected = true;
        let leaves = from.origin() != to.origin();
        self.origin_opaque |= leaves && mode == RequestMode::Cors;
        leaves
    }
}

/// The last request of a chain, less its URL, which the response names.
#[derive(Debug)]
pub(crate) struct LastHop {
    pub(crate) method: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) header_overrides: Option<Vec<(String, String)>>,
    pub(crate) body: Vec<u8>,
    pub(crate) chain: RedirectChain,
}
