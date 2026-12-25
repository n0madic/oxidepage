//! The origin a document acts with (ADR-0047).
//!
//! A document is given its origin when it is loaded and keeps it. It cannot be
//! worked out from the address afterwards: `srcdoc` and `about:blank` documents
//! have their creator's, a sandboxed one has one of its own at an ordinary
//! address, and two loads of one `data:` URL have nothing in common.

use url::{Origin, Url};

/// Who a document is, as far as access between documents goes: two are
/// same-origin iff these are equal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentOrigin {
    /// Any `file:` document. A deliberate difference from HTML, where each has
    /// an opaque origin: a page opened from disk could not reach the frames
    /// lying next to it (ADR-0022 §4). Towards the network it is opaque.
    Local,
    /// A scheme, host and port, or an opaque origin. The latter equals only
    /// itself and its copies, which is how a document inherits one.
    Url(Origin),
}

impl DocumentOrigin {
    /// The origin of a document fetched from `url`. One whose URL names no
    /// origin gets a new opaque one each time.
    ///
    /// A `blob:` URL has the origin of the page that minted it (ADR-0042).
    #[must_use]
    pub fn of_url(url: &str) -> Self {
        let Ok(url) = Url::parse(url) else {
            return Self::opaque();
        };
        let minted_by = (url.scheme() == "blob")
            .then(|| Url::parse(url.path()).ok())
            .flatten();
        if minted_by.as_ref().unwrap_or(&url).scheme() == "file" {
            return Self::Local;
        }
        Self::Url(url.origin())
    }

    /// An origin nothing else has.
    #[must_use]
    pub fn opaque() -> Self {
        Self::Url(Origin::new_opaque())
    }

    /// The origin the document's requests are made with.
    #[must_use]
    pub fn for_requests(&self) -> Origin {
        match self {
            Self::Local => Origin::new_opaque(),
            Self::Url(origin) => origin.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DocumentOrigin;

    fn same(a: &str, b: &str) -> bool {
        DocumentOrigin::of_url(a) == DocumentOrigin::of_url(b)
    }

    #[test]
    fn a_url_with_a_host_names_its_origin() {
        assert!(same("https://a.test/x?y#z", "https://a.test:443/other"));
        assert!(!same("https://a.test/", "http://a.test/"));
        assert!(!same("https://a.test/", "https://b.test/"));
        assert!(!same("https://a.test/", "https://a.test:8443/"));
        assert!(same("blob:https://a.test/uuid", "https://a.test/"));
        assert!(!same("blob:https://a.test/uuid", "https://b.test/"));
    }

    #[test]
    fn a_url_without_one_names_none() {
        for url in [
            "data:text/html,x",
            "about:blank",
            "blob:null/uuid",
            "not a url",
        ] {
            assert!(!same(url, url), "{url}");
        }
        let origin = DocumentOrigin::of_url("data:text/html,x");
        assert_eq!(origin, origin.clone(), "but it can be handed on");
    }

    #[test]
    fn local_documents_are_one_origin_to_each_other_only() {
        assert!(same("file:///a/index.html", "file:///b.html"));
        assert!(same("blob:file:///uuid", "file:///a/index.html"));
        assert!(!same("file:///a/index.html", "about:blank"));
        let local = DocumentOrigin::of_url("file:///a/index.html");
        assert!(!local.for_requests().is_tuple());
    }
}
