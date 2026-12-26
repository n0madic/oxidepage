//! What a request says about itself (ADR-0055): the `Accept` value of its
//! destination and the `Sec-Fetch-*` headers of Fetch Metadata.
//!
//! Servers act on both. One picks the representation by `Accept`, and one
//! refuses or trims an answer by who asks for it and what for.
//!
//! Everything here is derived from what the request *is*, so a header cannot
//! say more than the loader does: a font is fetched without CORS by this
//! engine, and its `Sec-Fetch-Mode` says `no-cors`.

use http::{HeaderName, HeaderValue};
use url::{Host, Origin, Url};

use crate::fetch::{NetRequest, RequestMode, ResourceType, is_cross_origin, is_same_site};

const SEC_FETCH_DEST: HeaderName = HeaderName::from_static("sec-fetch-dest");
const SEC_FETCH_MODE: HeaderName = HeaderName::from_static("sec-fetch-mode");
const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");
const SEC_FETCH_USER: HeaderName = HeaderName::from_static("sec-fetch-user");

/// Fetch's request *destination*, for the ones this engine has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Destination {
    Document,
    Iframe,
    Style,
    Image,
    Video,
    Font,
    Script,
    Worker,
    /// `fetch()`, `XMLHttpRequest`, `sendBeacon()`: the empty string in Fetch,
    /// `empty` on the wire.
    Empty,
}

impl Destination {
    pub(crate) fn of(request: &NetRequest) -> Self {
        match request.resource_type {
            ResourceType::Document if request.top_level => Self::Document,
            ResourceType::Document => Self::Iframe,
            ResourceType::Stylesheet => Self::Style,
            ResourceType::Image => Self::Image,
            ResourceType::Media => Self::Video,
            ResourceType::Font => Self::Font,
            // The script a worker starts with is the one script that has to
            // come from the worker's own origin.
            ResourceType::Script if request.mode == RequestMode::SameOrigin => Self::Worker,
            ResourceType::Script => Self::Script,
            ResourceType::Xhr | ResourceType::Fetch | ResourceType::Other => Self::Empty,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Iframe => "iframe",
            Self::Style => "style",
            Self::Image => "image",
            Self::Video => "video",
            Self::Font => "font",
            Self::Script => "script",
            Self::Worker => "worker",
            Self::Empty => "empty",
        }
    }

    /// The `Accept` value of a request whose maker named none, as the Fetch
    /// Standard gives it. A browser's own longer list names formats this engine
    /// cannot decode, and a server that negotiates would send them.
    pub(crate) fn accept(self) -> &'static str {
        match self {
            Self::Document | Self::Iframe => {
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
            }
            Self::Image => "image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5",
            Self::Style => "text/css,*/*;q=0.1",
            Self::Video | Self::Font | Self::Script | Self::Worker | Self::Empty => "*/*",
        }
    }
}

/// How far a request has gone from its initiator, over **every** URL it has
/// been to: one that left the site and was sent back is still `cross-site`.
///
/// Ordered from the nearest to the farthest, so a chain keeps the largest.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum FetchSite {
    SameOrigin,
    SameSite,
    CrossSite,
}

impl FetchSite {
    pub(crate) fn of(initiator: &Origin, url: &Url) -> Self {
        if !is_cross_origin(Some(initiator), url) {
            Self::SameOrigin
        } else if is_same_site(Some(initiator), url) {
            Self::SameSite
        } else {
            Self::CrossSite
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::SameOrigin => "same-origin",
            Self::SameSite => "same-site",
            Self::CrossSite => "cross-site",
        }
    }
}

/// The `Sec-Fetch-*` headers for `request` on its way to `url`.
///
/// `site` is `None` for a request nobody's document made: a navigation the
/// embedder or the driver asked for, which is what a typed address is.
///
/// Empty for a `url` that is not potentially trustworthy. There the network
/// could forge them, and the specification keeps them off.
pub(crate) fn fetch_metadata(
    request: &NetRequest,
    url: &Url,
    site: Option<FetchSite>,
) -> Vec<(HeaderName, HeaderValue)> {
    if !is_potentially_trustworthy(url) {
        return Vec::new();
    }
    let mode = match request.mode {
        RequestMode::SameOrigin => "same-origin",
        RequestMode::Cors => "cors",
        RequestMode::NoCors => "no-cors",
        RequestMode::Navigate => "navigate",
    };
    let mut headers = vec![
        (
            SEC_FETCH_SITE,
            HeaderValue::from_static(site.map_or("none", FetchSite::as_str)),
        ),
        (SEC_FETCH_MODE, HeaderValue::from_static(mode)),
        (
            SEC_FETCH_DEST,
            HeaderValue::from_static(Destination::of(request).as_str()),
        ),
    ];
    // "The user did it". Known for certain only of a navigation no document
    // made; the engine does not track user activation, so a link that was
    // clicked is not claimed to be one.
    if request.mode == RequestMode::Navigate && site.is_none() {
        headers.push((SEC_FETCH_USER, HeaderValue::from_static("?1")));
    }
    headers
}

/// Secure Contexts' "is `url` potentially trustworthy?". A `blob:` URL is what
/// its creator's origin is.
#[must_use]
pub fn is_potentially_trustworthy(url: &Url) -> bool {
    match url.scheme() {
        "about" => matches!(url.path(), "blank" | "srcdoc"),
        "data" | "https" | "wss" | "file" => true,
        "blob" => match url.origin() {
            origin @ Origin::Tuple(..) => Url::parse(&origin.ascii_serialization())
                .is_ok_and(|creator| is_potentially_trustworthy(&creator)),
            Origin::Opaque(_) => false,
        },
        _ => match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain(name)) => {
                let name = name.strip_suffix('.').unwrap_or(name);
                name == "localhost" || name.ends_with(".localhost")
            }
            None => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::Initiator;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn names(headers: &[(HeaderName, HeaderValue)]) -> Vec<String> {
        headers
            .iter()
            .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap()))
            .collect()
    }

    #[test]
    fn the_site_is_the_farthest_the_chain_has_been() {
        let page = u("https://www.a.test/").origin();
        let of = |url: &str| FetchSite::of(&page, &u(url));
        assert_eq!(of("https://www.a.test/x"), FetchSite::SameOrigin);
        assert_eq!(of("https://img.a.test/x"), FetchSite::SameSite);
        // Another scheme is another site.
        assert_eq!(of("http://www.a.test/x"), FetchSite::CrossSite);
        assert_eq!(of("https://b.test/x"), FetchSite::CrossSite);
        assert_eq!(
            of("https://b.test/x").max(of("https://www.a.test/x")),
            FetchSite::CrossSite
        );
        // An opaque origin is nobody's.
        let opaque = Origin::new_opaque();
        assert_eq!(
            FetchSite::of(&opaque, &u("https://a.test/")),
            FetchSite::CrossSite
        );
    }

    #[test]
    fn only_a_trustworthy_url_is_told() {
        let request = NetRequest::navigation("http://a.test/");
        assert!(fetch_metadata(&request, &u("http://a.test/"), None).is_empty());
        for url in ["https://a.test/", "http://127.0.0.1/", "http://localhost/"] {
            assert_eq!(
                names(&fetch_metadata(&request, &u(url), None)),
                [
                    "sec-fetch-site: none",
                    "sec-fetch-mode: navigate",
                    "sec-fetch-dest: document",
                    "sec-fetch-user: ?1",
                ],
                "{url}"
            );
        }
    }

    #[test]
    fn a_navigation_a_document_made_claims_no_user() {
        let page = Initiator::new("https://a.test/".to_owned());
        let request = NetRequest::frame_navigation("https://a.test/f".to_owned(), &page);
        assert_eq!(
            names(&fetch_metadata(
                &request,
                &u("https://a.test/f"),
                Some(FetchSite::SameOrigin)
            )),
            [
                "sec-fetch-site: same-origin",
                "sec-fetch-mode: navigate",
                "sec-fetch-dest: iframe",
            ]
        );
    }

    #[test]
    fn what_is_potentially_trustworthy() {
        for (url, expected) in [
            ("https://a.test/", true),
            ("http://a.test/", false),
            ("http://127.8.9.1/", true),
            ("http://[::1]/", true),
            ("http://10.0.0.1/", false),
            ("http://x.localhost./", true),
            ("http://notlocalhost/", false),
            ("about:blank", true),
            ("about:config", false),
            ("data:,x", true),
            ("blob:https://a.test/id", true),
            ("blob:http://a.test/id", false),
            ("blob:null/id", false),
        ] {
            assert_eq!(is_potentially_trustworthy(&u(url)), expected, "{url}");
        }
    }
}
