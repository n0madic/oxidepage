//! The fetch pipeline (design doc §5.5): a hand-rolled `async fn` that
//! follows redirects, attaches/collects cookies, computes the referrer,
//! validates headers, decompresses the body, and applies the simple-request
//! CORS gate.
//!
//! Redirects re-enter the loop per hop, so the SSRF connector re-validates
//! every hop by construction (design §8) — there is no tower `Service`
//! composition to smuggle a validated connection across a redirect. Preflight
//! CORS (non-simple cross-origin requests) is deferred to Phase 10 and
//! rejected here.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use bytes::Bytes;
use http::header::{
    ACCEPT, ACCEPT_ENCODING, ACCEPT_LANGUAGE, CONTENT_ENCODING, CONTENT_LENGTH, COOKIE, LOCATION,
    ORIGIN, REFERER, SET_COOKIE, USER_AGENT, VARY,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request as HttpRequest, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use oxidepage_base::NetErrorKind;
use tokio::io::AsyncReadExt;
use url::{Origin, Url};

use crate::cache::{CachePartition, HttpCache};
use crate::chain::{LastHop, RedirectChain};
use crate::client::HttpClient;
use crate::cookies::{CookieJar, CookieSource, SameSiteContext, registrable_domain};
use crate::data;
use crate::error::{NetError, NetResult};
use crate::file;
use crate::intercept::{AuthChallenge, AuthSource};
use crate::metadata::{Destination, FetchSite, fetch_metadata};
use crate::policy::ResourcePolicy;

/// Cookie/credentials mode (Fetch `credentials`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Credentials {
    /// Never send or store cookies.
    Omit,
    /// Send/store cookies only for same-origin requests.
    #[default]
    SameOrigin,
    /// Always send/store cookies.
    Include,
}

/// Request mode (Fetch `mode`), gating cross-origin behavior.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RequestMode {
    /// Cross-origin requests fail.
    SameOrigin,
    /// CORS-checked; non-simple cross-origin requests need a preflight
    /// (rejected until Phase 10).
    #[default]
    Cors,
    /// No CORS check; cross-origin responses are opaque to script.
    NoCors,
    /// A top-level document navigation.
    Navigate,
}

/// User-agent-controlled headers applied to every HTTP request.
#[derive(Clone, Debug)]
pub struct RequestDefaults {
    user_agent: HeaderValue,
    /// Behind a lock because a driver can change it at runtime
    /// (`Emulation.setLocaleOverride`, ADR-0034 D6) while clones of this value
    /// are already in flight on the net runtime's worker threads. The
    /// `User-Agent` has no such setter — `setUserAgentOverride` is refused —
    /// so it stays a plain value.
    accept_language: Arc<Mutex<HeaderValue>>,
}

impl RequestDefaults {
    pub fn new(user_agent: &str, accept_language: &str) -> NetResult<Self> {
        if user_agent.is_empty() {
            return Err(NetError::protocol("User-Agent must not be empty"));
        }
        let user_agent = HeaderValue::from_str(user_agent)
            .map_err(|_| NetError::protocol("invalid User-Agent header value"))?;
        let accept_language = HeaderValue::from_str(accept_language)
            .map_err(|_| NetError::protocol("invalid Accept-Language header value"))?;
        Ok(Self {
            user_agent,
            accept_language: Arc::new(Mutex::new(accept_language)),
        })
    }

    /// Replaces the `Accept-Language` every later request will carry.
    ///
    /// The other half of `Page::set_languages`: `navigator.languages` and this
    /// header are one setting with two faces, and moving only one is the
    /// dishonesty `setUserAgentOverride` is refused for.
    pub fn set_accept_language(&self, value: &str) -> NetResult<()> {
        let parsed = HeaderValue::from_str(value)
            .map_err(|_| NetError::protocol("invalid Accept-Language header value"))?;
        *self
            .accept_language
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = parsed;
        Ok(())
    }
}

impl Default for RequestDefaults {
    fn default() -> Self {
        Self {
            user_agent: HeaderValue::from_static("Mozilla/5.0 (compatible) OxidePage/0.1"),
            accept_language: Arc::new(Mutex::new(HeaderValue::from_static("en-US"))),
        }
    }
}

/// What a request is *for*, in CDP's spelling (ADR-0032 D6).
///
/// Deliberately a field on [`NetRequest`] rather than something derived from the
/// constructor that built it: [`NetRequest::subresource`] serves scripts,
/// images, fonts *and* stylesheets, so the constructor cannot know. Each call
/// site names its own kind.
///
/// It matters beyond labelling. A driver's request-interception patterns filter
/// on it, and Puppeteer's `isNavigationRequest` is `requestId === loaderId &&
/// type === 'Document'` — so a document load that does not say so leaves
/// `page.goto()` resolving to `null` (ADR-0032 D6a).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ResourceType {
    /// A top-level document navigation.
    Document,
    /// A `<link rel=stylesheet>` or a CSS `@import`.
    Stylesheet,
    Image,
    Media,
    Font,
    /// A classic or module script.
    Script,
    /// `XMLHttpRequest`.
    Xhr,
    /// The `fetch()` function.
    Fetch,
    #[default]
    Other,
}

impl ResourceType {
    /// The CDP `ResourceType` name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ResourceType::Document => "Document",
            ResourceType::Stylesheet => "Stylesheet",
            ResourceType::Image => "Image",
            ResourceType::Media => "Media",
            ResourceType::Font => "Font",
            ResourceType::Script => "Script",
            ResourceType::Xhr => "XHR",
            ResourceType::Fetch => "Fetch",
            ResourceType::Other => "Other",
        }
    }

    /// Parses a CDP `ResourceType` name, case-insensitively.
    ///
    /// Used by request-interception patterns, whose `resourceType` member comes
    /// straight off an untrusted frame.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let ty = match name.to_ascii_lowercase().as_str() {
            "document" => ResourceType::Document,
            "stylesheet" => ResourceType::Stylesheet,
            "image" => ResourceType::Image,
            "media" => ResourceType::Media,
            "font" => ResourceType::Font,
            "script" => ResourceType::Script,
            "xhr" => ResourceType::Xhr,
            "fetch" => ResourceType::Fetch,
            "other" => ResourceType::Other,
            _ => return None,
        };
        Some(ty)
    }
}

/// The document a request is made for: its address, which `Referer` is computed
/// from, and its origin, which every same-origin decision rests on.
///
/// Two facts, because the second does not follow from the first: a document in
/// a sandboxed `<iframe>` has an ordinary address and an **opaque** origin
/// (ADR-0047). Whoever builds a request has to say which one it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Initiator {
    /// Empty when the document keeps its address to itself
    /// ([`Initiator::without_referrer`]).
    pub url: String,
    pub origin: Origin,
}

impl Initiator {
    /// A document whose origin is the one its URL names. A URL that names none
    /// (`data:`, `about:`, `file:`, one that does not parse) gives an opaque
    /// one, which is not the same as having no initiator.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        let url = url.into();
        let origin = Url::parse(&url).map_or_else(|_| Origin::new_opaque(), |u| u.origin());
        Self { url, origin }
    }

    /// A document that acts with an opaque origin whatever its URL names.
    #[must_use]
    pub fn opaque(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            origin: Origin::new_opaque(),
        }
    }

    /// The same document, not saying where it is: `rel=noreferrer`. It still
    /// asked, so its origin decides cookies as before.
    #[must_use]
    pub fn without_referrer(self) -> Self {
        Self {
            url: String::new(),
            ..self
        }
    }

    /// The URL to compute `Referer` from. A document with an opaque origin
    /// sends none (Referrer Policy, "determine request's referrer").
    #[must_use]
    pub fn referrer(&self) -> Option<String> {
        (self.origin.is_tuple() && !self.url.is_empty()).then(|| self.url.clone())
    }

    /// What a request for `target` says in `Referer`, which is also what the
    /// document it fetches reads as `document.referrer`: the address within the
    /// origin, the origin alone outside it.
    #[must_use]
    pub fn referrer_for(&self, target: &str) -> Option<String> {
        let source = Url::parse(&self.referrer()?).ok()?;
        compute_referrer(&source, &Url::parse(target).ok()?)
    }
}

/// An engine-neutral network request (built by the bindings without any
/// dependency on hyper/http types).
///
/// `Clone` because request interception has to keep a copy: a paused request is
/// re-issued under the same id after `continueWithAuth`, and the fetch that
/// produced the challenge consumed the original (ADR-0032 D8).
#[derive(Clone, Debug)]
pub struct NetRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub credentials: Credentials,
    pub mode: RequestMode,
    /// The referrer *source* URL (typically the document URL), or `None`.
    pub referrer: Option<String>,
    /// The initiator's origin, or `None` for a request no document made: one
    /// the embedder asked for.
    ///
    /// `None` and an *opaque* origin are opposites: nobody to protect the
    /// response from, against somebody who is same-origin with nothing. They
    /// used to share one spelling here, and a `data:` document read any
    /// response without CORS (ADR-0047).
    pub initiator_origin: Option<Origin>,
    /// Whether this replaces the document of a *top-level* browsing context.
    /// With a safe method, it is the one request from another site that `Lax`
    /// cookies go with.
    pub top_level: bool,
    /// Skip the HTTP cache for this request.
    pub bypass_cache: bool,
    /// What this request is for (ADR-0032 D6). Set by the call site; the
    /// constructors below leave it at the kind they can actually infer.
    pub resource_type: ResourceType,
    /// The browsing context that asked for this, when the caller knows
    /// (ADR-0035 D9). Carried so a network observer can name the initiating
    /// frame; `None` from a caller with no context to name, and this crate
    /// never interprets it.
    pub frame: Option<oxidepage_base::FrameId>,
    /// Credentials the **user agent** is attaching, as `(header name, value)`.
    ///
    /// Deliberately not part of [`NetRequest::headers`]: `Authorization` and
    /// every `Proxy-*` name are *forbidden request headers*, so anything in
    /// that list is stripped before it reaches the wire. That rule exists to
    /// stop **script** forging them — it must not stop the user agent from
    /// answering a challenge it was asked to answer (ADR-0032 D8).
    ///
    /// A separate, single-purpose field rather than a general "trusted headers"
    /// escape hatch: this is the one place the engine legitimately needs past
    /// the filter, and a general one would be a way to smuggle any header at
    /// all onto a cross-origin `no-cors` load.
    pub auth: Option<(String, String)>,
    /// Headers a **driver** set through `Fetch.continueRequest`, replacing the
    /// script-supplied ones.
    ///
    /// A slot of its own, beside `auth` and for the same reason: `headers` is
    /// the *script* slot and is filtered by `is_forbidden_request_header` plus
    /// the `no-cors` CORS safelist. Both of those are rules about what a *page*
    /// may set. A driver override went in there, so on a subresource — which is
    /// `RequestMode::NoCors` — every non-safelisted header was silently
    /// dropped: `request.continue({headers: {...r.headers(), 'x-trace': '1'}})`
    /// worked on documents and did nothing on `<img>`/`<script>`/`<link>`.
    ///
    /// Still validated, and still refused for the transport-critical names
    /// (`content-length`, `transfer-encoding`, …): letting a driver desync
    /// those is request smuggling, not automation.
    pub header_overrides: Option<Vec<(String, String)>>,
    /// The blob a `blob:` URL named when this request was created (ADR-0042).
    /// [`NetService`](crate::NetService) fills it in as it accepts the request;
    /// a caller sets it when that is too late.
    pub blob: Option<crate::BlobCapture>,
    /// What the response has to be, as the `integrity` attribute says it
    /// (ADR-0059). Empty for anything. [`NetService`](crate::NetService) sees to
    /// it, whoever answers; a [`FetchEngine`] used by itself does not.
    pub integrity: String,
    /// Where the request has been already, when this one goes on with a chain.
    /// [`NetService`](crate::NetService) keeps it; a new request has none.
    pub chain: RedirectChain,
}

impl Default for NetRequest {
    fn default() -> Self {
        Self {
            method: "GET".to_owned(),
            url: String::new(),
            headers: Vec::new(),
            header_overrides: None,
            blob: None,
            integrity: String::new(),
            chain: RedirectChain::default(),
            body: None,
            credentials: Credentials::default(),
            mode: RequestMode::default(),
            referrer: None,
            initiator_origin: None,
            top_level: false,
            bypass_cache: false,
            resource_type: ResourceType::Other,
            frame: None,
            auth: None,
        }
    }
}

impl NetRequest {
    /// A top-level document navigation (GET, credentialed, no referrer).
    #[must_use]
    pub fn navigation(url: impl Into<String>) -> Self {
        Self {
            method: "GET".to_owned(),
            url: url.into(),
            headers: Vec::new(),
            header_overrides: None,
            blob: None,
            integrity: String::new(),
            chain: RedirectChain::default(),
            body: None,
            credentials: Credentials::Include,
            mode: RequestMode::Navigate,
            referrer: None,
            initiator_origin: None,
            top_level: true,
            bypass_cache: false,
            resource_type: ResourceType::Document,
            frame: None,
            auth: None,
        }
    }

    /// A top-level document navigation a document asked for and/or one skipping
    /// the HTTP cache — a link click, a `location.href` write,
    /// `location.reload()`.
    ///
    /// The initiator is passed in rather than derived: it is not always the
    /// document being left, and an embedder-driven `Page::navigate` has none.
    #[must_use]
    pub fn navigation_with(
        url: impl Into<String>,
        initiator: Option<&Initiator>,
        bypass_cache: bool,
    ) -> Self {
        Self {
            referrer: initiator.and_then(Initiator::referrer),
            initiator_origin: initiator.map(|i| i.origin.clone()),
            bypass_cache,
            ..Self::navigation(url)
        }
    }

    /// A form submission navigating the page (POST, credentialed).
    ///
    /// `RequestMode::Navigate` is what makes this work cross-origin: it is
    /// exempt from the CORS checks a script `fetch` would face, and it keeps
    /// the author-chosen `Content-Type` (`application/x-www-form-urlencoded`,
    /// `multipart/form-data`, `text/plain`) — a form POST to another origin is
    /// a normal, unpreflighted thing for a browser to do.
    #[must_use]
    pub fn form_navigation(
        url: impl Into<String>,
        body: Vec<u8>,
        content_type: String,
        initiator: Option<&Initiator>,
    ) -> Self {
        Self {
            method: "POST".to_owned(),
            headers: vec![("content-type".to_owned(), content_type)],
            body: Some(body),
            referrer: initiator.and_then(Initiator::referrer),
            // A POST needs an `Origin` header, and `request_origin` derives it
            // from the initiator — so unlike a GET navigation this one names
            // the submitting document's origin on the wire, as a browser does.
            initiator_origin: initiator.map(|i| i.origin.clone()),
            ..Self::navigation(url)
        }
    }

    /// A subresource load initiated by a document (GET, credentialed).
    #[must_use]
    pub fn subresource(url: impl Into<String>, initiator: &Initiator) -> Self {
        Self {
            method: "GET".to_owned(),
            url: url.into(),
            headers: Vec::new(),
            header_overrides: None,
            blob: None,
            integrity: String::new(),
            chain: RedirectChain::default(),
            body: None,
            credentials: Credentials::Include,
            mode: RequestMode::NoCors,
            referrer: initiator.referrer(),
            initiator_origin: Some(initiator.origin.clone()),
            top_level: false,
            bypass_cache: false,
            // One constructor, four kinds of consumer: scripts, images, fonts
            // and stylesheets all build a subresource request. The caller
            // overrides this field; `Other` is the honest answer here.
            resource_type: ResourceType::Other,
            frame: None,
            auth: None,
        }
    }

    /// A nested browsing context's document (GET, credentialed).
    ///
    /// A navigation, so its response is not subject to CORS — a `no-cors`
    /// subresource's is opaque, and the frame would lose the charset its server
    /// declared. Unlike a top-level one it always has an initiator, which is
    /// what keeps `SameSite` cookies out of a cross-site frame.
    #[must_use]
    pub fn frame_navigation(url: impl Into<String>, initiator: &Initiator) -> Self {
        Self {
            mode: RequestMode::Navigate,
            resource_type: ResourceType::Document,
            ..Self::subresource(url, initiator)
        }
    }

    /// An ES module load initiated by a document (GET, CORS mode,
    /// same-origin credentials — the module fetch rules).
    #[must_use]
    pub fn module(url: impl Into<String>, initiator: &Initiator) -> Self {
        Self {
            method: "GET".to_owned(),
            url: url.into(),
            headers: Vec::new(),
            header_overrides: None,
            blob: None,
            integrity: String::new(),
            chain: RedirectChain::default(),
            body: None,
            credentials: Credentials::SameOrigin,
            mode: RequestMode::Cors,
            referrer: initiator.referrer(),
            initiator_origin: Some(initiator.origin.clone()),
            top_level: false,
            bypass_cache: false,
            resource_type: ResourceType::Script,
            frame: None,
            auth: None,
        }
    }

    /// Names what this request is for (ADR-0032 D6).
    #[must_use]
    pub fn of_type(mut self, resource_type: ResourceType) -> Self {
        self.resource_type = resource_type;
        self
    }

    /// Records which browsing context asked for this request (ADR-0035 D9).
    #[must_use]
    pub fn in_frame(mut self, frame: oxidepage_base::FrameId) -> Self {
        self.frame = Some(frame);
        self
    }
}

/// A response's visibility class (Fetch response type), deciding how much of
/// the response script may observe.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ResponseType {
    /// Same-origin (or a navigation): fully visible.
    #[default]
    Basic,
    /// Cross-origin CORS: visible, but headers are pruned to the CORS-exposed
    /// set (done here in `net`).
    Cors,
    /// Cross-origin `no-cors`: status/headers/body are hidden from script.
    Opaque,
}

/// What the server answered, kept beside a head the visibility filter changed:
/// Fetch's *internal response* of a filtered one (ADR-0046).
#[derive(Clone, Debug)]
pub struct InternalHead {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
}

/// One redirect of a chain, followed: who sent it, and the request that goes
/// out instead (ADR-0055).
///
/// For whoever drives the page and nobody else. Where another origin's redirect
/// led, and what it answered, is not for script to learn (ADR-0046).
#[derive(Clone, Debug)]
pub struct Redirect {
    /// The URL that answered with the redirect.
    pub from: String,
    /// Its head, as it was on the wire.
    pub response: InternalHead,
    pub url: String,
    pub method: String,
    /// The headers its maker gave the request, less the credentials that do not
    /// follow it to another origin.
    pub headers: Vec<(String, String)>,
    /// Unix-epoch milliseconds.
    pub timestamp: f64,
}

impl Redirect {
    /// The MIME type the redirect itself claims, empty when it names none.
    #[must_use]
    pub fn mime_type(&self) -> String {
        crate::service::mime_of(&crate::service::header_value(
            &self.response.headers,
            "content-type",
        ))
    }
}

/// The head of a completed response.
///
/// `status`, `status_text` and `headers` are what **script** may observe. The
/// engine's own readers — a loader deciding whether it got a script or an error
/// page, the network record a driver watches — use the `wire_*` accessors.
#[derive(Debug)]
pub struct ResponseHead {
    pub status: u16,
    pub status_text: String,
    pub final_url: String,
    pub headers: Vec<(String, String)>,
    /// The unfiltered head, when filtering took anything away. **Never** for
    /// script.
    pub internal: Option<Box<InternalHead>>,
    pub redirected: bool,
    /// The response's visibility class (basic / cors / opaque).
    pub response_type: ResponseType,
    /// The response's `Timing-Allow-Origin`, combined across repeats, read
    /// **before** the visibility filter: Resource Timing's check applies to
    /// the network response, and an opaque one shows script no headers at all
    /// (ADR-0044).
    pub timing_allow_origin: Option<String>,
}

impl ResponseHead {
    /// The status the server sent, whatever script is allowed to see.
    #[must_use]
    pub fn wire_status(&self) -> u16 {
        self.internal.as_ref().map_or(self.status, |i| i.status)
    }

    /// The reason phrase that goes with [`Self::wire_status`].
    #[must_use]
    pub fn wire_status_text(&self) -> &str {
        self.internal
            .as_ref()
            .map_or(&self.status_text, |i| &i.status_text)
    }

    /// The headers the server sent, whatever script is allowed to see.
    #[must_use]
    pub fn wire_headers(&self) -> &[(String, String)] {
        self.internal.as_ref().map_or(&self.headers, |i| &i.headers)
    }
}

/// [`timing_allow_origin_of`] over a `HeaderMap`, reading only that field
/// rather than copying the whole header block. A non-UTF-8 value is skipped.
fn timing_allow_origin_in(headers: &HeaderMap) -> Option<String> {
    let values: Vec<&str> = headers
        .get_all("timing-allow-origin")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// Every `Timing-Allow-Origin` field of `headers`, combined into one list the
/// way HTTP merges a repeated list header; `None` when there is none.
#[must_use]
pub fn timing_allow_origin_of(headers: &[(String, String)]) -> Option<String> {
    let values: Vec<&str> = headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("timing-allow-origin"))
        .map(|(_, v)| v.as_str())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// A fully-read response (head + decompressed body).
#[derive(Debug)]
pub struct FetchOutcome {
    pub head: ResponseHead,
    pub body: Bytes,
    /// The request that got this response, if it was redirected to it.
    pub(crate) last_hop: Option<Box<LastHop>>,
}

/// The shareable half of a [`FetchEngine`]: the connection pool and the HTTP
/// cache a whole browser has in common (design §7, ADR-0027 D7).
///
/// The budget counters are deliberately *not* here. `max_requests` and
/// `max_total_bytes` are documented per page, and a `FetchEngine` built over
/// shared parts still mints its own — sharing them would silently turn a
/// per-page bound into a browser-wide one.
pub struct SharedFetchParts {
    pub client: HttpClient,
    /// The policy `client`'s SSRF connector was built with.
    ///
    /// Carried **together with** the client rather than passed alongside it,
    /// because they must be the same policy: the connector enforces the address
    /// filter at connect time and this one is re-checked per redirect hop. A
    /// caller free to pair a `permissive_localhost` client with a strict policy
    /// could turn the private-address block into a no-op, with nothing to warn
    /// them. Only [`NetPool`](crate::NetPool) mints these, so the pairing has
    /// exactly one origin.
    pub(crate) policy: Arc<ResourcePolicy>,
    pub cache: Arc<Mutex<HttpCache>>,
    /// Isolation key for this engine's cache entries.
    pub partition: CachePartition,
}

/// The fetch engine: a client bound to a policy plus the page-shared cookie
/// jar, HTTP cache, and per-page resource budget counters. Cloneable (all
/// shared state is behind `Arc`), so `NetService` can hand a clone to each
/// spawned request and they share one cache/jar/budget.
#[derive(Clone)]
pub struct FetchEngine {
    pub client: HttpClient,
    pub policy: Arc<ResourcePolicy>,
    pub cookies: Arc<Mutex<CookieJar>>,
    cache: Arc<Mutex<HttpCache>>,
    /// Isolation key for this engine's entries in the (possibly shared) cache.
    partition: CachePartition,
    /// Cumulative request count (against [`ResourcePolicy::max_requests`]).
    request_count: Arc<AtomicU32>,
    /// Cumulative response bytes (against [`ResourcePolicy::max_total_bytes`]).
    total_bytes: Arc<AtomicU64>,
    request_defaults: RequestDefaults,
    /// `Network.setCacheDisabled`. Shared with every clone of this engine, and
    /// consulted for both halves of the cache: a disabled cache neither reads
    /// nor writes, which is what "disabled" has to mean for a driver
    /// intercepting requests — a served hit never reaches the interceptor.
    cache_disabled: Arc<AtomicBool>,
    /// The page's blob URL store (ADR-0042). Per engine, like the budget
    /// counters, because a page is the partition a blob URL resolves in.
    blob_urls: Arc<crate::BlobUrlStore>,
}

impl FetchEngine {
    pub fn new(policy: Arc<ResourcePolicy>, cookies: Arc<Mutex<CookieJar>>) -> NetResult<Self> {
        Self::new_with_defaults(policy, cookies, RequestDefaults::default())
    }

    pub fn new_with_defaults(
        policy: Arc<ResourcePolicy>,
        cookies: Arc<Mutex<CookieJar>>,
        request_defaults: RequestDefaults,
    ) -> NetResult<Self> {
        let client = HttpClient::new(Arc::clone(&policy))?;
        Ok(Self::with_shared(
            SharedFetchParts {
                client,
                policy,
                cache: Arc::new(Mutex::new(HttpCache::default())),
                partition: CachePartition::default(),
            },
            cookies,
            request_defaults,
        ))
    }

    /// Builds an engine over a connection pool and cache someone else owns.
    ///
    /// The policy travels *inside* `parts`, with the client it was used to
    /// build: the SSRF connector is baked into the client, so a pool built for
    /// one policy must never serve another (ADR-0004 D1), and making that a
    /// caller's responsibility would have been an invariant enforced only by a
    /// doc comment.
    #[must_use]
    pub fn with_shared(
        parts: SharedFetchParts,
        cookies: Arc<Mutex<CookieJar>>,
        request_defaults: RequestDefaults,
    ) -> Self {
        let SharedFetchParts {
            client,
            policy,
            cache,
            partition,
        } = parts;
        let blob_urls = Arc::new(crate::BlobUrlStore::new(policy_blob_cap(&policy)));
        Self {
            client,
            policy,
            cookies,
            cache,
            partition,
            request_count: Arc::new(AtomicU32::new(0)),
            total_bytes: Arc::new(AtomicU64::new(0)),
            request_defaults,
            cache_disabled: Arc::new(AtomicBool::new(false)),
            blob_urls,
        }
    }

    /// The page's blob URL store (ADR-0042).
    #[must_use]
    pub fn blob_urls(&self) -> &Arc<crate::BlobUrlStore> {
        &self.blob_urls
    }

    /// Turns the HTTP cache off (or back on) for this engine's requests.
    pub fn set_cache_disabled(&self, disabled: bool) {
        self.cache_disabled.store(disabled, Ordering::Relaxed);
    }

    /// The headers this engine applies to every request.
    #[must_use]
    pub fn request_defaults(&self) -> &RequestDefaults {
        &self.request_defaults
    }

    /// Charges one request against the per-page request-count budget.
    fn charge_request(&self) -> NetResult<()> {
        let n = self.request_count.fetch_add(1, Ordering::Relaxed) + 1;
        if n > self.policy.max_requests {
            return Err(NetError::blocked(format!(
                "per-page request budget exceeded ({} requests)",
                self.policy.max_requests
            )));
        }
        Ok(())
    }

    /// Charges `len` response bytes against the per-page cumulative-byte budget.
    fn charge_bytes(&self, len: u64) -> NetResult<()> {
        let total = self.total_bytes.fetch_add(len, Ordering::Relaxed) + len;
        if total > self.policy.max_total_bytes {
            return Err(NetError::new(
                NetErrorKind::Blocked,
                format!(
                    "per-page response byte budget exceeded ({} bytes)",
                    self.policy.max_total_bytes
                ),
            ));
        }
        Ok(())
    }

    /// Claims a slice of the cumulative byte budget *before* a body is streamed.
    ///
    /// Sizing the read from an unreserved `max_total_bytes - total_bytes` lets
    /// every concurrent fetch see the same headroom: with the 16-way fetch
    /// semaphore, sixteen responses each buffer up to `max_response_bytes` and
    /// the page's resident bytes overshoot the advertised budget many times over
    /// before the first `charge_bytes` lands. Reserving up front makes the
    /// budget an actual bound on bytes in flight; [`BudgetReservation`] refunds
    /// whatever the response did not use.
    fn reserve_bytes(&self, expected_len: Option<u64>) -> NetResult<BudgetReservation> {
        let budget = self.policy.max_total_bytes;
        let requested = expected_len
            .unwrap_or(self.policy.max_response_bytes)
            .min(self.policy.max_response_bytes);
        if requested == 0 {
            return Ok(BudgetReservation {
                total: Arc::clone(&self.total_bytes),
                outstanding: 0,
            });
        }
        let mut current = self.total_bytes.load(Ordering::Acquire);
        loop {
            let remaining = budget.saturating_sub(current);
            if remaining == 0 {
                return Err(NetError::new(
                    NetErrorKind::Blocked,
                    format!("per-page response byte budget exceeded ({budget} bytes)"),
                ));
            }
            let reserved = remaining.min(requested);
            match self.total_bytes.compare_exchange_weak(
                current,
                current + reserved,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(BudgetReservation {
                        total: Arc::clone(&self.total_bytes),
                        outstanding: reserved,
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Cumulative response bytes charged so far (test/introspection aid).
    #[must_use]
    pub fn total_charged_bytes(&self) -> u64 {
        self.total_bytes.load(Ordering::Relaxed)
    }

    /// Runs a request to completion, following redirects. The whole operation
    /// (DNS + connect + every redirect hop + body read/decompress) is bounded
    /// by [`ResourcePolicy::request_timeout`]; exceeding it yields
    /// [`NetErrorKind::Timeout`] instead of hanging on a slow or silent server.
    pub async fn fetch(&self, request: NetRequest) -> NetResult<FetchOutcome> {
        self.fetch_reporting(request, |_| {}).await
    }

    /// [`FetchEngine::fetch`], telling `on_redirect` of each redirect as it is
    /// followed. Told of a chain that fails later, too: that is when it matters
    /// most how far it got.
    pub async fn fetch_reporting(
        &self,
        request: NetRequest,
        on_redirect: impl FnMut(Redirect) + Send,
    ) -> NetResult<FetchOutcome> {
        let overall = self.policy.request_timeout;
        match tokio::time::timeout(overall, self.fetch_inner(request, on_redirect)).await {
            Ok(result) => result,
            Err(_elapsed) => Err(NetError::new(
                NetErrorKind::Timeout,
                format!("request exceeded the {overall:?} time budget"),
            )),
        }
    }

    async fn fetch_inner(
        &self,
        mut request: NetRequest,
        mut on_redirect: impl FnMut(Redirect) + Send,
    ) -> NetResult<FetchOutcome> {
        let now = SystemTime::now();
        let mut url = Url::parse(&request.url)
            .map_err(|e| NetError::invalid_url(format!("{}: {e}", request.url)))?;

        // `file://` is not an HTTP flow.
        if url.scheme() == "file" {
            return self.load_file(&url).await;
        }
        // Neither is `data:`: the bytes are in the URL, so there is no address
        // to vet and no policy gate that could apply. Handling it here — above
        // the scheme gate, but outside the redirect loop below, which re-checks
        // `scheme_allowed` per hop — is what keeps an `http:` → `data:`
        // redirect a network error, as Fetch requires.
        if url.scheme() == "data" {
            return data_outcome(&url, self.policy.max_response_bytes);
        }
        // `blob:` likewise (ADR-0042): the bytes are already in the page's
        // store, and answering here keeps an `http:` → `blob:` redirect a
        // network error for the same reason.
        if url.scheme() == "blob" {
            let blob = request
                .blob
                .filter(|blob| blob.is_of(&url))
                .or_else(|| self.blob_urls.capture(&request.url));
            return blob_outcome(blob, &url, &request.method, self.policy.max_response_bytes);
        }
        if !self.policy.scheme_allowed(url.scheme()) {
            return Err(NetError::blocked(format!(
                "scheme `{}` is not allowed",
                url.scheme()
            )));
        }

        let initiator = request.initiator_origin.as_ref();
        let referrer_source = request.referrer.as_deref().and_then(|r| Url::parse(r).ok());
        let mut method = Method::from_bytes(request.method.to_ascii_uppercase().as_bytes())
            .map_err(|_| NetError::invalid_url(format!("invalid method `{}`", request.method)))?;
        let mut body = request.body.clone().unwrap_or_default();
        let mut hops = 0u32;
        // A working copy of the script headers so a cross-origin redirect can
        // strip credential-bearing headers for the following hops.
        let mut headers = request.headers.clone();
        // The user agent's own credentials get the same treatment: they were
        // answered to *this* origin's challenge, and replaying them to whatever
        // a redirect points at is the leak `strip_cross_origin_credentials`
        // exists to prevent.
        let mut auth = request.auth.clone();
        let mut chain = request.chain.clone();

        // HTTP cache (RFC 9111): only a plain same-origin GET with no body is
        // cacheable, or one that takes the whole page there from its own site.
        // From another site it is not: the answer was made without the `Strict`
        // cookies, and a later visit that has them must not be served it. The
        // key/policy use the original request; a redirected
        // chain is neither looked up nor stored (its final URL would be lost on
        // a hit), and neither is a response carrying `Set-Cookie` (the cache stays out of
        // cookie correctness). Correctness never depends on it — a miss just
        // re-fetches.
        let cache_parts = (!request.bypass_cache
            && !chain.redirected
            && !self.cache_disabled.load(Ordering::Relaxed)
            && method == Method::GET
            && request.body.is_none()
            && (!is_cross_origin(initiator, &url)
                || (request.top_level && is_same_site(initiator, &url))))
        .then(|| cache_request_parts(&url))
        .transpose()?;
        if let Some(parts) = &cache_parts {
            let hit = lock_recovering(&self.cache).get(self.partition, parts, now);
            if let Some(cached) = hit {
                self.charge_bytes(cached.body.len() as u64)?;
                return Ok(cached_outcome(cached, &url));
            }
        }

        loop {
            // Per-hop request-count budget: a redirect chain of N hops consumes
            // N units (each hop is a real network request that must be vetted).
            self.charge_request()?;

            // Per-hop scheme re-validation (a redirect may change scheme).
            if !self.policy.scheme_allowed(url.scheme()) {
                return Err(NetError::blocked(format!(
                    "redirect to disallowed scheme `{}`",
                    url.scheme()
                )));
            }

            let cross_origin = chain.visit(initiator, &url);
            if cross_origin {
                match request.mode {
                    RequestMode::SameOrigin => {
                        return Err(NetError::blocked(
                            "same-origin mode: cross-origin request blocked",
                        ));
                    }
                    RequestMode::Cors if !is_simple_request(&method, &headers) => {
                        return Err(NetError::blocked(
                            "CORS preflight required (deferred to Phase 10)",
                        ));
                    }
                    _ => {}
                }
            }

            let send_cookies = match request.credentials {
                Credentials::Omit => false,
                Credentials::Include => true,
                Credentials::SameOrigin => !cross_origin,
            };

            let origin = request_origin(
                &method,
                request.mode == RequestMode::Cors && chain.cross_origin,
                initiator,
                chain.origin_opaque,
            );
            let hreq = self.build_request(
                &request,
                &method,
                &url,
                &body,
                &headers,
                // Dropped the moment a redirect crosses origin, exactly as the
                // credential-bearing script headers above are: credentials
                // answered to one origin's challenge must not follow a redirect
                // to another.
                auth.as_ref(),
                referrer_source.as_ref(),
                origin.as_deref(),
                chain.site,
                send_cookies,
                same_site_context(&method, request.top_level, initiator, &url),
                now,
            )?;

            let resp = self.client.send_once(hreq).await?;
            let (parts, incoming) = resp.into_parts();

            if send_cookies {
                let mut jar = lock_recovering(&self.cookies);
                for value in parts.headers.get_all(SET_COOKIE).iter() {
                    if let Ok(s) = value.to_str() {
                        jar.set_cookie(&url, s, CookieSource::Http, now);
                    }
                }
            }

            // Redirect handling.
            let status = parts.status;
            if is_redirect(status)
                && let Some(location) = parts.headers.get(LOCATION)
            {
                if hops >= self.policy.max_redirects {
                    return Err(NetError::new(
                        NetErrorKind::TooManyRedirects,
                        format!("exceeded {} redirects", self.policy.max_redirects),
                    ));
                }
                let location = location
                    .to_str()
                    .map_err(|_| NetError::protocol("non-ASCII Location header"))?;
                let next = url.join(location).map_err(|e| {
                    NetError::invalid_url(format!("bad redirect target `{location}`: {e}"))
                })?;
                // A cross-origin redirect must not carry the initiator's
                // credentials onward (Fetch: strip `Authorization` /
                // `Proxy-Authorization` when the origin changes).
                if chain.redirect(request.mode, &url, &next) {
                    strip_cross_origin_credentials(&mut headers);
                    if let Some(overrides) = &mut request.header_overrides {
                        strip_cross_origin_credentials(overrides);
                    }
                    auth = None;
                }
                downgrade_method(status, &mut method, &mut body);
                let from = std::mem::replace(&mut url, next);
                on_redirect(Redirect {
                    from: from.to_string(),
                    response: wire_head(&parts),
                    url: url.to_string(),
                    method: method.to_string(),
                    headers: headers.clone(),
                    timestamp: crate::service::epoch_ms(),
                });
                hops += 1;
                // Drop the redirect's body and loop (per-hop SSRF re-check).
                drop(incoming);
                continue;
            }

            // Final response. Claim the read allowance from the cumulative byte
            // budget before streaming, so concurrent fetches cannot each buffer
            // against the same headroom; the unused remainder is refunded when
            // the reservation drops (including on an error path).
            // An unencoded response with a trustworthy Content-Length needs
            // only that many bytes reserved. Encoded or lengthless responses
            // keep the conservative per-response maximum because their
            // decoded size is not known before streaming.
            let is_encoded = parts
                .headers
                .get(CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| {
                    let value = value.trim();
                    !value.is_empty() && !value.eq_ignore_ascii_case("identity")
                });
            let expected_len = (!is_encoded)
                .then(|| {
                    parts
                        .headers
                        .get(CONTENT_LENGTH)?
                        .to_str()
                        .ok()?
                        .parse::<u64>()
                        .ok()
                })
                .flatten();
            let mut reservation = self.reserve_bytes(expected_len)?;
            let read_cap = reservation.cap();
            let raw = read_body(incoming, read_cap).await?;
            let body_bytes = self.maybe_decompress(&parts.headers, raw, read_cap).await?;
            reservation.commit(body_bytes.len() as u64);

            // A redirect chain that ever crossed origin taints the whole chain,
            // so the CORS gate applies even when the final hop lands back on the
            // initiator's origin.
            let cross_origin = chain.cross_origin;
            if cross_origin && request.mode == RequestMode::Cors {
                check_cors(&parts.headers, initiator, request.credentials)?;
            }
            let response_type = match request.mode {
                _ if !cross_origin => ResponseType::Basic,
                RequestMode::NoCors => ResponseType::Opaque,
                RequestMode::Cors => ResponseType::Cors,
                // SameOrigin cross-origin errored above; a navigation response
                // is not CORS-restricted.
                RequestMode::SameOrigin | RequestMode::Navigate => ResponseType::Basic,
            };

            // Store a non-redirected same-origin GET without `Set-Cookie`. A
            // `Vary` response is skipped: the cache key omits the request
            // headers, so honoring `Vary` would risk serving the wrong variant.
            if let Some(req_parts) = &cache_parts
                && !chain.redirected
                && !parts.headers.contains_key(SET_COOKIE)
                && !parts.headers.contains_key(VARY)
                && let Some(res_parts) = decoded_response_parts(&parts)
            {
                lock_recovering(&self.cache).store(
                    self.partition,
                    req_parts,
                    &res_parts,
                    body_bytes.clone(),
                    now,
                );
            }

            // Decide what script may observe. An opaque (`no-cors`
            // cross-origin) response is blanked at the net boundary — status 0
            // and no headers, body kept for image decode — while a CORS
            // response exposes only its CORS-visible headers.
            // The unfiltered head travels beside it for the engine's own
            // readers (ADR-0046).
            let wire = wire_head(&parts);
            let (visible, internal) = match response_type {
                ResponseType::Basic => (wire, None),
                ResponseType::Cors => (
                    InternalHead {
                        headers: cors_visible_headers(&parts.headers, request.credentials),
                        ..wire.clone()
                    },
                    Some(Box::new(wire)),
                ),
                ResponseType::Opaque => (
                    InternalHead {
                        status: 0,
                        status_text: String::new(),
                        headers: Vec::new(),
                    },
                    Some(Box::new(wire)),
                ),
            };
            let head = ResponseHead {
                status: visible.status,
                status_text: visible.status_text,
                final_url: url.to_string(),
                headers: visible.headers,
                internal,
                redirected: chain.redirected,
                response_type,
                timing_allow_origin: timing_allow_origin_in(&parts.headers),
            };
            let last_hop = chain.redirected.then(|| {
                Box::new(LastHop {
                    method: method.to_string(),
                    headers,
                    header_overrides: request.header_overrides.take(),
                    body,
                    chain,
                })
            });
            return Ok(FetchOutcome {
                head,
                body: body_bytes,
                last_hop,
            });
        }
    }

    async fn load_file(&self, url: &Url) -> NetResult<FetchOutcome> {
        // A `file://` subresource is a resource the page asked for like any
        // other, so it is charged like any other: returning above the redirect
        // loop is what puts it outside the loop's `charge_request`, not a
        // decision that local bytes are free. Without this a document served
        // from disk could pull an unbounded number of unbounded local files
        // while the advertised per-page budgets read as enforced.
        self.charge_request()?;
        // `None`: a local file announces no length we would trust, so the
        // reservation is `min(remaining headroom, max_response_bytes)` and the
        // unused remainder is refunded when the reservation drops.
        let mut reservation = self.reserve_bytes(None)?;
        let cap = reservation.cap();

        // `file::load_file` does blocking `std::fs` I/O; keep it off the async
        // worker so a slow disk can't stall the runtime.
        let policy = Arc::clone(&self.policy);
        let url_owned = url.clone();
        let f = tokio::task::spawn_blocking(move || file::load_file(&policy, &url_owned, cap))
            .await
            .map_err(|e| {
                NetError::new(NetErrorKind::Io, format!("file load task failed: {e}"))
            })??;
        reservation.commit(f.bytes.len() as u64);
        let mut headers = Vec::new();
        if let Some(ct) = f.content_type {
            headers.push(("content-type".to_owned(), ct));
        }
        Ok(FetchOutcome {
            head: ResponseHead {
                status: 200,
                status_text: "OK".to_owned(),
                final_url: url.to_string(),
                headers,
                redirected: false,
                response_type: ResponseType::Basic,
                internal: None,
                timing_allow_origin: None,
            },
            body: Bytes::from(f.bytes),
            last_hop: None,
        })
    }

    /// Builds one hop of `request`. What a redirect may have changed is passed
    /// beside it.
    #[allow(clippy::too_many_arguments)]
    fn build_request(
        &self,
        request: &NetRequest,
        method: &Method,
        url: &Url,
        body: &[u8],
        user_headers: &[(String, String)],
        auth: Option<&(String, String)>,
        referrer_source: Option<&Url>,
        origin: Option<&str>,
        fetch_site: Option<FetchSite>,
        send_cookies: bool,
        same_site: SameSiteContext,
        now: SystemTime,
    ) -> NetResult<HttpRequest<Full<Bytes>>> {
        let uri: http::Uri = url
            .as_str()
            .parse()
            .map_err(|e| NetError::invalid_url(format!("{url}: {e}")))?;
        let mut builder = HttpRequest::builder().method(method.clone()).uri(uri);
        let headers = builder
            .headers_mut()
            .ok_or_else(|| NetError::invalid_url("failed to build request headers"))?;

        // In `no-cors` mode a request may carry only CORS-safelisted headers;
        // dropping the rest keeps `Authorization` and other sensitive script
        // headers off cross-origin no-cors loads (the Fetch no-cors safelist).
        let no_cors = request.mode == RequestMode::NoCors;
        match &request.header_overrides {
            // A driver's `continueRequest` headers **replace** the script ones,
            // as they do in Chrome, and skip the CORS safelist — that rule
            // governs what a page may put on a no-cors load, and this is not a
            // page. `validate_header` still runs (header injection) and the
            // transport-critical names are still refused.
            Some(overrides) => {
                for (name, value) in overrides {
                    let (name, value) = validate_header(name, value)?;
                    if is_transport_header(&name) {
                        continue;
                    }
                    headers.append(name, value);
                }
            }
            None => {
                for (name, value) in user_headers {
                    let (name, value) = validate_header(name, value)?;
                    if is_forbidden_header(&name) {
                        continue;
                    }
                    if no_cors && !is_cors_safelisted_request_header(&name, &value) {
                        continue;
                    }
                    headers.append(name, value);
                }
            }
        }
        // The user agent's own credentials, applied **after** the loop and
        // outside both filters. `Authorization` and every `Proxy-*` name are
        // forbidden *request* headers — a rule about what script may set, not
        // about what the client may send — so a challenge the driver asked us
        // to answer would otherwise be stripped and the server would
        // re-challenge forever (ADR-0032 D8).
        if let Some((name, value)) = auth {
            let (name, value) = validate_header(name, value)?;
            headers.insert(name, value);
        }
        headers.insert(
            ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, br, zstd, deflate"),
        );
        if !headers.contains_key(ACCEPT) {
            let accept = Destination::of(request).accept();
            headers.insert(ACCEPT, HeaderValue::from_static(accept));
        }
        // `Sec-*` names are forbidden to script, so only a driver's override
        // can be here already.
        for (name, value) in fetch_metadata(request, url, fetch_site) {
            headers.entry(name).or_insert(value);
        }
        // A driver override wins over the engine's own identity; script never
        // could (`user-agent` is a forbidden request header), so this is
        // unconditional in the ordinary case.
        if !headers.contains_key(USER_AGENT) {
            headers.insert(USER_AGENT, self.request_defaults.user_agent.clone());
        }
        if !headers.contains_key(ACCEPT_LANGUAGE) {
            headers.insert(
                ACCEPT_LANGUAGE,
                self.request_defaults
                    .accept_language
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            );
        }
        if !headers.contains_key(REFERER)
            && let Some(source) = referrer_source
            && let Some(referer) = compute_referrer(source, url)
            && let Ok(value) = HeaderValue::from_str(&referer)
        {
            headers.insert(REFERER, value);
        }
        // `origin` is on the forbidden-header list, so *script* can never set or
        // override it and the computed value is authoritative. A driver's
        // `continueRequest` may, for the same reason it may set `user-agent`.
        if !headers.contains_key(ORIGIN)
            && let Some(origin) = origin
            && let Ok(value) = HeaderValue::from_str(origin)
        {
            headers.insert(ORIGIN, value);
        }
        if send_cookies && !headers.contains_key(COOKIE) {
            let cookie = lock_recovering(&self.cookies).cookie_header(
                url,
                same_site,
                CookieSource::Http,
                now,
            );
            if let Some(cookie) = cookie
                && let Ok(value) = HeaderValue::from_str(&cookie)
            {
                headers.insert(COOKIE, value);
            }
        }

        let send_body = !matches!(*method, Method::GET | Method::HEAD);
        let body = if send_body {
            Full::new(Bytes::from(body.to_vec()))
        } else {
            Full::new(Bytes::new())
        };
        builder
            .body(body)
            .map_err(|e| NetError::invalid_url(format!("request build failed: {e}")))
    }

    async fn maybe_decompress(
        &self,
        headers: &HeaderMap,
        raw: Bytes,
        max: u64,
    ) -> NetResult<Bytes> {
        let encoding = headers
            .get(CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_ascii_lowercase());
        match encoding.as_deref() {
            Some(enc) if !enc.is_empty() && enc != "identity" => decompress(enc, raw, max).await,
            _ => Ok(raw),
        }
    }
}

/// Reads a body with a hard size cap (decompression/response bomb defense).
async fn read_body(body: Incoming, max: u64) -> NetResult<Bytes> {
    let limited = Limited::new(body, max as usize);
    match limited.collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(e) => Err(NetError::new(
            NetErrorKind::Decode,
            format!("response body read/limit exceeded: {e}"),
        )),
    }
}

/// A claim on the cumulative byte budget, held while a response body streams.
///
/// The full claim is charged to the counter up front. [`Self::commit`] marks how
/// much the response actually used; `Drop` refunds the rest, so an error, a
/// short body, or a cancelled read all leave the counter exact.
struct BudgetReservation {
    total: Arc<AtomicU64>,
    outstanding: u64,
}

impl BudgetReservation {
    /// The number of bytes this response may read.
    fn cap(&self) -> u64 {
        self.outstanding
    }

    /// Keeps `used` bytes charged; the remainder is refunded on drop.
    fn commit(&mut self, used: u64) {
        self.outstanding = self.outstanding.saturating_sub(used);
    }
}

impl Drop for BudgetReservation {
    fn drop(&mut self) {
        if self.outstanding > 0 {
            self.total.fetch_sub(self.outstanding, Ordering::AcqRel);
        }
    }
}

/// Decompresses a fully-buffered body, bounded by `max` (bomb defense).
async fn decompress(encoding: &str, body: Bytes, max: u64) -> NetResult<Bytes> {
    use async_compression::tokio::bufread as dec;

    let cursor = std::io::Cursor::new(body.clone());
    let mut out = Vec::new();
    let limit = max.saturating_add(1);
    let read = match encoding {
        "gzip" | "x-gzip" => {
            dec::GzipDecoder::new(cursor)
                .take(limit)
                .read_to_end(&mut out)
                .await
        }
        "br" => {
            dec::BrotliDecoder::new(cursor)
                .take(limit)
                .read_to_end(&mut out)
                .await
        }
        "zstd" => {
            dec::ZstdDecoder::new(cursor)
                .take(limit)
                .read_to_end(&mut out)
                .await
        }
        "deflate" => {
            dec::DeflateDecoder::new(cursor)
                .take(limit)
                .read_to_end(&mut out)
                .await
        }
        // An unknown or chained encoding (e.g. `gzip, br`) is a protocol error
        // — returning the still-compressed bytes as text is never correct.
        other => {
            return Err(NetError::new(
                NetErrorKind::Decode,
                format!("unsupported content-encoding `{other}`"),
            ));
        }
    };
    read.map_err(|e| NetError::new(NetErrorKind::Decode, format!("{encoding} decode: {e}")))?;
    if out.len() as u64 > max {
        return Err(NetError::new(
            NetErrorKind::Decode,
            "decompressed body exceeds size cap".to_owned(),
        ));
    }
    Ok(Bytes::from(out))
}

/// Wraps a decoded `data:` URL in the 200-response shape the rest of the stack
/// consumes, so a `data:` body is indistinguishable from a fetched one to every
/// caller — including the asynchronous ones, which keep their `NetEvent` timing.
///
/// `max_response_bytes` **is** applied, as a per-URL cap enforced before the
/// body is allocated (ADR-0038 D2). The cumulative counters — `max_requests` and
/// `max_total_bytes` — deliberately are not, and unlike `file://` that is not an
/// oversight: a `data:` body arrives *inside* the document that names it, whose
/// own bytes were already charged, and base64 expands 3 bytes to 4, so the sum
/// of every decoded `data:` body in a document is structurally under
/// `0.75 × document size`. Charging them again would double-count, and rate-
/// limiting them would drop a page's 501st inline icon — which no browser does.
fn data_outcome(url: &Url, max_bytes: u64) -> NetResult<FetchOutcome> {
    let body = data::load_data(url, max_bytes)?;
    Ok(FetchOutcome {
        head: ResponseHead {
            status: 200,
            status_text: "OK".to_owned(),
            final_url: url.to_string(),
            headers: vec![("content-type".to_owned(), body.content_type)],
            redirected: false,
            response_type: ResponseType::Basic,
            internal: None,
            timing_allow_origin: None,
        },
        body: Bytes::from(body.bytes),
        last_hop: None,
    })
}

/// The blob store's cap: the page's whole-response budget, since every entry
/// is bytes the page could otherwise have fetched once.
fn policy_blob_cap(policy: &ResourcePolicy) -> u64 {
    policy.max_total_bytes
}

/// Fetch's scheme fetch for `blob:`: `GET` of a registered URL, or a network
/// error. Any other method is a network error too, as Fetch requires.
fn blob_outcome(
    blob: Option<crate::BlobCapture>,
    url: &Url,
    method: &str,
    max_bytes: u64,
) -> NetResult<FetchOutcome> {
    if !method.eq_ignore_ascii_case("GET") {
        return Err(NetError::blocked(format!(
            "blob: URLs answer GET only, not {method}"
        )));
    }
    let Some(crate::BlobCapture {
        bytes,
        content_type,
        ..
    }) = blob
    else {
        return Err(NetError::invalid_url(format!(
            "blob: URL is not registered in this page: {url}"
        )));
    };
    if bytes.len() as u64 > max_bytes {
        return Err(NetError::blocked(format!(
            "blob: URL exceeds {max_bytes} bytes"
        )));
    }
    Ok(FetchOutcome {
        head: ResponseHead {
            status: 200,
            status_text: "OK".to_owned(),
            final_url: url.to_string(),
            headers: vec![
                ("content-type".to_owned(), content_type),
                ("content-length".to_owned(), bytes.len().to_string()),
            ],
            redirected: false,
            response_type: ResponseType::Basic,
            internal: None,
            timing_allow_origin: None,
        },
        body: bytes,
        last_hop: None,
    })
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

/// Applies the method/body downgrade rules for a redirect.
fn downgrade_method(status: StatusCode, method: &mut Method, body: &mut Vec<u8>) {
    match status {
        // 301/302: browsers downgrade POST → GET.
        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND if *method == Method::POST => {
            *method = Method::GET;
            body.clear();
        }
        // 303: any non-GET/HEAD → GET.
        StatusCode::SEE_OTHER if *method != Method::GET && *method != Method::HEAD => {
            *method = Method::GET;
            body.clear();
        }
        // 307/308 (and same-method 301/302/303): preserve method and body.
        _ => {}
    }
}

/// Origin comparison (scheme + host + port). No initiator ⇒ same-origin; an
/// opaque one is same-origin with no target.
pub(crate) fn is_cross_origin(initiator: Option<&Origin>, target: &Url) -> bool {
    initiator.is_some_and(|origin| *origin != target.origin())
}

/// Locks a mutex, recovering from poisoning.
///
/// A panic while the cookie jar or HTTP cache is held would otherwise poison the
/// lock and turn every later request on the page into a panic of its own. The
/// data behind these locks is a plain cache/jar with no cross-field invariant a
/// partial write could break, so continuing with it is strictly better than
/// bricking the page's network stack.
fn lock_recovering<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `Origin` header value for a request, or `None` when Fetch does not
/// require one.
///
/// Fetch appends `Origin` to every request whose method is not `GET`/`HEAD`, and
/// to every one with CORS tainting: a cors-mode request that is, or has been,
/// at another origin (`cors_tainted`). Omitting it (as this engine used to)
/// leaves a third-party server unable to see that a cross-origin `POST` was
/// cross-origin at all, defeating `Origin`-based CSRF checks, and breaks any
/// CORS server that requires the header. A cors-mode `GET` of the document's own
/// origin names nobody. Neither does a request with no initiator (a top-level
/// navigation).
fn request_origin(
    method: &Method,
    cors_tainted: bool,
    initiator: Option<&Origin>,
    opaque: bool,
) -> Option<String> {
    let safe = matches!(*method, Method::GET | Method::HEAD);
    if safe && !cors_tainted {
        return None;
    }
    if opaque {
        return Some("null".to_owned());
    }
    // An opaque initiator serializes to "null" already.
    initiator.map(Origin::ascii_serialization)
}

/// Which `SameSite` cookies this hop may carry. The method is the hop's own: a
/// redirect that turns a `POST` into a `GET` makes it a safe navigation.
fn same_site_context(
    method: &Method,
    top_level: bool,
    initiator: Option<&Origin>,
    target: &Url,
) -> SameSiteContext {
    if is_same_site(initiator, target) {
        SameSiteContext::SameSite
    } else if top_level && method.is_safe() {
        SameSiteContext::CrossSiteNavigation
    } else {
        SameSiteContext::CrossSite
    }
}

/// Schemeful same-site: same registrable domain and same scheme. No
/// initiator (top-level navigation) ⇒ same-site; an opaque one is same-site
/// with no target.
pub(crate) fn is_same_site(initiator: Option<&Origin>, target: &Url) -> bool {
    let (scheme, host) = match initiator {
        None => return true,
        Some(Origin::Opaque(_)) => return false,
        Some(Origin::Tuple(scheme, host, _)) => (scheme, host.to_string()),
    };
    let Some(target_host) = target.host_str() else {
        return false;
    };
    scheme == target.scheme()
        && match (registrable_domain(&host), registrable_domain(target_host)) {
            (Some(ours), Some(theirs)) => ours == theirs,
            _ => host == target_host,
        }
}

/// Whether a request is CORS-"simple" (no preflight needed).
fn is_simple_request(method: &Method, headers: &[(String, String)]) -> bool {
    if !matches!(*method, Method::GET | Method::HEAD | Method::POST) {
        return false;
    }
    headers.iter().all(|(name, value)| {
        let n = name.to_ascii_lowercase();
        match n.as_str() {
            "accept" | "accept-language" | "content-language" => true,
            "content-type" => {
                let v = value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                matches!(
                    v.as_str(),
                    "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
                )
            }
            _ => false,
        }
    })
}

/// Validates a CORS response against the initiator origin and credentials.
fn check_cors(
    headers: &HeaderMap,
    initiator: Option<&Origin>,
    creds: Credentials,
) -> NetResult<()> {
    let allow = headers
        .get("access-control-allow-origin")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| NetError::blocked("CORS: missing Access-Control-Allow-Origin"))?;
    if allow == "*" {
        if creds == Credentials::Include {
            return Err(NetError::blocked(
                "CORS: wildcard origin forbidden with credentials",
            ));
        }
        return Ok(());
    }
    let origin = initiator.map(Origin::ascii_serialization);
    if origin.as_deref() == Some(allow) {
        if creds == Credentials::Include {
            let acac = headers
                .get("access-control-allow-credentials")
                .and_then(|v| v.to_str().ok());
            if acac != Some("true") {
                return Err(NetError::blocked("CORS: credentials not allowed by server"));
            }
        }
        return Ok(());
    }
    Err(NetError::blocked(format!(
        "CORS: origin not permitted (Access-Control-Allow-Origin: {allow})"
    )))
}

/// `strict-origin-when-cross-origin` referrer, sanitized (no userinfo/
/// fragment; HTTP(S) only; no HTTPS→HTTP downgrade leak).
fn compute_referrer(source: &Url, target: &Url) -> Option<String> {
    if source.scheme() != "http" && source.scheme() != "https" {
        return None;
    }
    let mut sanitized = source.clone();
    let _ = sanitized.set_username("");
    let _ = sanitized.set_password(None);
    sanitized.set_fragment(None);

    if sanitized.origin() == target.origin() {
        return Some(sanitized.as_str().to_owned());
    }
    // Cross-origin: an HTTPS→HTTP downgrade leaks nothing.
    if source.scheme() == "https" && target.scheme() == "http" {
        return None;
    }
    let origin = sanitized.origin();
    if origin.is_tuple() {
        Some(format!("{}/", origin.ascii_serialization()))
    } else {
        None
    }
}

/// Rejects a header carrying CR/LF/NUL in the name or value (§8 hygiene).
fn validate_header(name: &str, value: &str) -> NetResult<(HeaderName, HeaderValue)> {
    let bad = |b: u8| b == b'\r' || b == b'\n' || b == 0;
    if name.bytes().any(bad) || value.bytes().any(bad) {
        return Err(NetError::blocked(format!(
            "illegal control character in header `{name}`"
        )));
    }
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| NetError::blocked(format!("invalid header name `{name}`")))?;
    let value = HeaderValue::from_str(value)
        .map_err(|_| NetError::blocked(format!("invalid value for header `{name}`")))?;
    Ok((name, value))
}

/// Whether a script-supplied request header is forbidden (Fetch §"forbidden
/// request-header name"): the client owns it, so a script copy is dropped.
fn is_forbidden_header(name: &HeaderName) -> bool {
    is_forbidden_request_header(name.as_str())
}

/// Whether a script-supplied request header is CORS-safelisted (Fetch): the
/// only headers a `no-cors` request may carry. Value constraints are applied
/// conservatively — an over-long or non-matching value drops the header rather
/// than smuggling it onto a cross-origin no-cors load.
fn is_cors_safelisted_request_header(name: &HeaderName, value: &HeaderValue) -> bool {
    // A safelisted value is at most 128 bytes (Fetch "CORS-safelisted
    // request-header").
    if value.as_bytes().len() > 128 {
        return false;
    }
    match name.as_str() {
        "accept" | "accept-language" | "content-language" => true,
        "content-type" => {
            let mime = value
                .to_str()
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            matches!(
                mime.as_str(),
                "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
            )
        }
        "range" => value.as_bytes().starts_with(b"bytes="),
        _ => false,
    }
}

/// Removes credential-bearing headers from the working set after a cross-origin
/// redirect so they are never replayed to the new origin (Fetch: strip
/// `Authorization` / `Proxy-Authorization` when the origin changes). `Cookie` is
/// one of them only among a driver's headers, script cannot name it: the next
/// origin then gets the cookies it has in the jar.
pub(crate) fn strip_cross_origin_credentials(headers: &mut Vec<(String, String)>) {
    headers.retain(|(name, _)| {
        let n = name.to_ascii_lowercase();
        n != "authorization" && n != "proxy-authorization" && n != "cookie"
    });
}

/// A response's head, unfiltered.
fn wire_head(parts: &http::response::Parts) -> InternalHead {
    InternalHead {
        status: parts.status.as_u16(),
        status_text: parts.status.canonical_reason().unwrap_or("").to_owned(),
        headers: header_pairs(&parts.headers),
    }
}

fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|v| (name.as_str().to_owned(), v.to_owned()))
        })
        .collect()
}

/// Builds the request `Parts` used as the HTTP cache key/policy input for a
/// plain GET (stable `Accept`/`Accept-Encoding`, no cookies).
fn cache_request_parts(url: &Url) -> NetResult<http::request::Parts> {
    let uri: http::Uri = url
        .as_str()
        .parse()
        .map_err(|e| NetError::invalid_url(format!("{url}: {e}")))?;
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(uri)
        .body(())
        .map_err(|e| NetError::invalid_url(format!("cache key build failed: {e}")))?;
    let headers = req.headers_mut();
    headers.insert(
        ACCEPT_ENCODING,
        HeaderValue::from_static("gzip, br, zstd, deflate"),
    );
    headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
    Ok(req.into_parts().0)
}

/// Rebuilds response `Parts` for cache storage with the body already
/// decompressed: `Content-Encoding`/`Content-Length` are dropped so a served
/// hit is self-consistent (the stored body is plaintext).
fn decoded_response_parts(parts: &http::response::Parts) -> Option<http::response::Parts> {
    let mut builder = http::Response::builder()
        .status(parts.status)
        .version(parts.version);
    for (name, value) in &parts.headers {
        let n = name.as_str();
        if n == "content-encoding" || n == "content-length" {
            continue;
        }
        builder = builder.header(name.clone(), value.clone());
    }
    Some(builder.body(()).ok()?.into_parts().0)
}

/// Reconstructs a [`FetchOutcome`] from a cache hit (served as a
/// non-redirected response at the requested URL).
fn cached_outcome(cached: crate::cache::CachedResponse, url: &Url) -> FetchOutcome {
    FetchOutcome {
        head: ResponseHead {
            status: cached.status.as_u16(),
            status_text: cached.status.canonical_reason().unwrap_or("").to_owned(),
            final_url: url.to_string(),
            headers: header_pairs(&cached.headers),
            redirected: false,
            response_type: ResponseType::Basic,
            internal: None,
            timing_allow_origin: timing_allow_origin_in(&cached.headers),
        },
        body: cached.body,
        last_hop: None,
    }
}

/// The response headers a CORS response exposes to script: the CORS-safelisted
/// set plus any named in `Access-Control-Expose-Headers` (or all non-cookie
/// headers when it is `*` and the request is not credentialed).
fn cors_visible_headers(headers: &HeaderMap, creds: Credentials) -> Vec<(String, String)> {
    const SAFELIST: &[&str] = &[
        "cache-control",
        "content-language",
        "content-length",
        "content-type",
        "expires",
        "last-modified",
        "pragma",
    ];
    let exposed: Vec<String> = headers
        .get("access-control-expose-headers")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let wildcard = creds != Credentials::Include && exposed.iter().any(|h| h == "*");
    header_pairs(headers)
        .into_iter()
        .filter(|(name, _)| {
            let n = name.to_ascii_lowercase();
            if n == "set-cookie" || n == "set-cookie2" {
                return false;
            }
            wildcard || SAFELIST.contains(&n.as_str()) || exposed.contains(&n)
        })
        .collect()
}

/// What a `Content-Disposition` header says to do with a response.
///
/// The first parser of this header in the tree — the only prior occurrence was
/// the multipart *writer*, which produces the header rather than reading it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContentDisposition {
    /// `true` iff the disposition type is `attachment`.
    pub attachment: bool,
    /// The `filename` (or `filename*`) parameter, if any, with path separators
    /// already stripped.
    pub filename: Option<String>,
}

/// Parses a `Content-Disposition` value (RFC 6266), enough for downloads.
///
/// Deliberately narrow: `filename*` is honoured only for the `UTF-8` charset,
/// which is the only one anything in the wild emits, and an unrecognised
/// charset falls back to the plain `filename` rather than guessing.
///
/// **The filename is attacker-controlled.** Every path separator — `/`, `\`
/// and the NUL a C-side path API would truncate at — is stripped here, at the
/// parse, so no caller has to remember to. A name that is empty, `.` or `..`
/// after stripping is reported as absent.
#[must_use]
pub fn parse_content_disposition(value: &str) -> ContentDisposition {
    let mut parts = split_header_parameters(value).into_iter();
    let attachment = parts
        .next()
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("attachment"));

    let mut plain = None;
    let mut extended = None;
    for part in parts {
        let Some((name, raw)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let raw = raw.trim();
        if name == "filename" {
            plain = Some(unquote_header_value(raw));
        } else if name == "filename*" {
            // `charset'language'percent-encoded-value`.
            let mut fields = raw.splitn(3, '\'');
            let charset = fields.next().unwrap_or_default();
            let _language = fields.next();
            if let Some(encoded) = fields.next()
                && charset.eq_ignore_ascii_case("utf-8")
                && let Ok(decoded) = percent_decode_utf8(encoded)
            {
                extended = Some(decoded);
            }
        }
    }
    ContentDisposition {
        attachment,
        // RFC 6266: `filename*` wins where both are present.
        filename: extended.or(plain).and_then(|name| sanitize_filename(&name)),
    }
}

/// Splits a header value on `;`, **ignoring separators inside a quoted-string**.
///
/// A naive `split(';')` cuts `filename="a;b.txt"` in half and leaves the name as
/// `"a` — quote and all, since the closing one is in the discarded piece. RFC
/// 9110's quoted-string is exactly the construct that makes a plain split wrong.
fn split_header_parameters(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (at, c) in value.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ';' if !quoted => {
                parts.push(&value[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

/// Unwraps a quoted-string, resolving its backslash escapes.
fn unquote_header_value(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) else {
        return raw.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            other => out.push(other),
        }
    }
    out
}

/// Strips every path separator from an attacker-supplied filename, and refuses
/// the names that would still traverse.
#[must_use]
pub fn sanitize_filename(name: &str) -> Option<String> {
    let cleaned: String = name
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '\0'))
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }
    Some(cleaned.to_owned())
}

fn percent_decode_utf8(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).map_err(|_| ())?;
            let byte = u8::from_str_radix(hex, 16).map_err(|_| ())?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

/// Parses a `WWW-Authenticate` / `Proxy-Authenticate` header into a challenge a
/// driver can answer (ADR-0032 D8).
///
/// **Basic only.** Digest, NTLM and Negotiate answer `None`, so the 401 goes
/// through to the page untouched rather than prompting a driver for credentials
/// this stack could not then compute — P6's rule applied to a header.
#[must_use]
pub fn parse_auth_challenge(
    headers: &[(String, String)],
    status: u16,
    url: &str,
) -> Option<AuthChallenge> {
    let (source, header) = match status {
        401 => (AuthSource::Server, "www-authenticate"),
        407 => (AuthSource::Proxy, "proxy-authenticate"),
        _ => return None,
    };
    // A server may offer several schemes, one per header or comma-separated;
    // take the first `Basic` on offer and ignore the rest.
    let value = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(header))
        .map(|(_, value)| value.as_str())
        .find(|value| {
            value
                .split(|c: char| c == ',' || c.is_whitespace())
                .any(|token| token.eq_ignore_ascii_case("Basic"))
        })?;
    let origin = Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default();
    Some(AuthChallenge {
        source,
        origin,
        scheme: String::from("Basic"),
        realm: auth_realm(value).unwrap_or_default(),
    })
}

/// The `realm` parameter of an auth challenge, quoted or bare.
fn auth_realm(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let at = lower.find("realm=")?;
    let rest = value.get(at + "realm=".len()..)?.trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        // Backslash escapes inside a quoted-string, per RFC 9110.
        let mut out = String::new();
        let mut chars = quoted.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => out.push(chars.next()?),
                other => out.push(other),
            }
        }
        return Some(out);
    }
    Some(
        rest.split(|c: char| c == ',' || c.is_whitespace())
            .next()
            .unwrap_or_default()
            .to_owned(),
    )
}

/// The `Authorization` value for HTTP Basic credentials.
#[must_use]
pub fn basic_auth_header(username: &str, password: &str) -> String {
    format!(
        "Basic {}",
        data::encode_base64(format!("{username}:{password}").as_bytes())
    )
}

/// The `charset` parameter of a `Content-Type`, if it carries one.
///
/// Shared with `XMLHttpRequest`, whose "final charset" prefers the charset of
/// an `overrideMimeType()` value over the response's own and so has to ask this
/// question about each separately — one parsing rule, two callers.
#[must_use]
pub fn charset_from_content_type(content_type: &str) -> Option<&str> {
    content_type
        .split(';')
        .find_map(|p| p.trim().strip_prefix("charset="))
        .map(|c| c.trim().trim_matches('"'))
        .filter(|c| !c.is_empty())
}

/// Decodes bytes to a string per a `Content-Type` charset (used by document
/// loads; Fetch `text()` always uses UTF-8 and does not call this).
#[must_use]
pub fn decode_charset(bytes: &[u8], content_type: Option<&str>) -> String {
    let label = content_type
        .and_then(charset_from_content_type)
        .unwrap_or("utf-8");
    decode_with_charset(bytes, label)
}

/// Decodes bytes with a named encoding, falling back to UTF-8 for an unknown
/// label — the Encoding standard's "get an encoding" plus its default.
#[must_use]
pub fn decode_with_charset(bytes: &[u8], label: &str) -> String {
    let encoding = encoding_rs::Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::UTF_8);
    let (text, _, _) = encoding.decode(bytes);
    text.into_owned()
}

/// Headers that govern the *framing* of the message rather than its content.
///
/// Refused even for a driver override: a `Content-Length` that disagrees with
/// the body, or a hand-set `Transfer-Encoding`, is request smuggling — a class
/// of bug that does not become acceptable because the person asking owns the
/// process. Everything else a driver names (`user-agent`, `referer`, `cookie`,
/// `origin`, `authorization`, `x-*`) is sent.
fn is_transport_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "content-length"
            | "expect"
            | "keep-alive"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Whether a script-supplied request header name is on Fetch's **forbidden
/// request-header** list — the names only the user agent may set.
///
/// `XMLHttpRequest.setRequestHeader` must silently ignore these, so the list
/// lives here next to the net layer that also strips them.
#[must_use]
pub fn is_forbidden_request_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if name.starts_with("proxy-") || name.starts_with("sec-") {
        return true;
    }
    matches!(
        name.as_str(),
        "accept-charset"
            | "accept-encoding"
            | "access-control-request-headers"
            | "access-control-request-method"
            | "connection"
            | "content-length"
            | "cookie"
            | "cookie2"
            | "date"
            | "dnt"
            | "expect"
            | "host"
            | "keep-alive"
            | "origin"
            | "permissions-policy"
            | "referer"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "user-agent"
            | "via"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn o(s: &str) -> Origin {
        u(s).origin()
    }

    #[test]
    fn referrer_same_origin_is_full_url() {
        let r = compute_referrer(
            &u("https://a.test/page?x=1#frag"),
            &u("https://a.test/other"),
        );
        assert_eq!(r.as_deref(), Some("https://a.test/page?x=1"));
    }

    #[test]
    fn forbidden_headers_cover_the_fetch_list() {
        let forbidden =
            |n: &str| is_forbidden_header(&HeaderName::from_bytes(n.as_bytes()).unwrap());
        // Newly-covered names and prefixes.
        assert!(forbidden("te"));
        assert!(forbidden("trailer"));
        assert!(forbidden("via"));
        assert!(forbidden("date"));
        assert!(forbidden("expect"));
        assert!(forbidden("dnt"));
        assert!(forbidden("proxy-authorization"));
        assert!(forbidden("sec-fetch-site"));
        // Still-allowed script headers.
        assert!(!forbidden("content-type"));
        assert!(!forbidden("x-custom"));
        assert!(!forbidden("authorization"));
    }

    #[test]
    fn cors_headers_pruned_to_safelist_and_exposed() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("text/plain"));
        headers.insert("x-secret", HeaderValue::from_static("hidden"));
        headers.insert("x-public", HeaderValue::from_static("shown"));
        headers.insert(
            "access-control-expose-headers",
            HeaderValue::from_static("x-public"),
        );
        let visible = cors_visible_headers(&headers, Credentials::SameOrigin);
        let names: Vec<&str> = visible.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"content-type")); // safelisted
        assert!(names.contains(&"x-public")); // explicitly exposed
        assert!(!names.contains(&"x-secret")); // pruned
    }

    #[test]
    fn referrer_cross_origin_is_origin_only() {
        let r = compute_referrer(&u("https://a.test/secret/path"), &u("https://b.test/"));
        assert_eq!(r.as_deref(), Some("https://a.test/"));
    }

    #[test]
    fn referrer_https_to_http_is_none() {
        let r = compute_referrer(&u("https://a.test/p"), &u("http://b.test/"));
        assert_eq!(r, None);
    }

    #[test]
    fn referrer_strips_userinfo() {
        let r = compute_referrer(&u("https://user:pass@a.test/p"), &u("https://a.test/q"));
        assert_eq!(r.as_deref(), Some("https://a.test/p"));
    }

    #[test]
    fn cross_origin_and_same_site() {
        assert!(!is_cross_origin(None, &u("https://a.test/")));
        assert!(is_cross_origin(
            Some(&o("https://a.test")),
            &u("https://b.test/")
        ));
        assert!(is_same_site(
            Some(&o("https://a.test")),
            &u("https://sub.a.test/")
        ));
        assert!(!is_same_site(
            Some(&o("https://a.test")),
            &u("https://b.test/")
        ));
        // A frame's document is a navigation *with* an initiator, so a
        // cross-site embedder still counts as one.
        let framed =
            NetRequest::frame_navigation("https://b.test/", &Initiator::new("https://a.test/page"));
        assert_eq!(framed.mode, RequestMode::Navigate);
        assert!(!is_same_site(
            framed.initiator_origin.as_ref(),
            &u(&framed.url)
        ));
        // Schemeful: http vs https is cross-site.
        assert!(!is_same_site(
            Some(&o("http://a.test")),
            &u("https://a.test/")
        ));
    }

    #[test]
    fn the_referrer_a_document_reads_is_the_one_that_was_sent() {
        let page = Initiator::new("https://a.test/secret/path?q#frag");
        assert_eq!(
            page.referrer_for("https://a.test/next").as_deref(),
            Some("https://a.test/secret/path?q")
        );
        assert_eq!(
            page.referrer_for("https://b.test/").as_deref(),
            Some("https://a.test/")
        );
        assert_eq!(page.referrer_for("http://b.test/"), None);
        let sandboxed = Initiator::opaque("https://a.test/page");
        assert_eq!(sandboxed.referrer_for("https://a.test/next"), None);
    }

    #[test]
    fn only_a_safe_top_level_navigation_from_another_site_is_lax() {
        let shop = u("https://shop.test/");
        let from = |url: &str| Some(Initiator::new(url));
        let own = from("https://www.shop.test/page");
        let other = from("https://other.test/");
        let opaque = from("data:text/html,x");
        let context = |request: NetRequest| {
            same_site_context(
                &request.method.parse().unwrap(),
                request.top_level,
                request.initiator_origin.as_ref(),
                &shop,
            )
        };
        let get = |i: &Option<Initiator>| {
            context(NetRequest::navigation_with(
                shop.as_str(),
                i.as_ref(),
                false,
            ))
        };
        let post = |i: &Option<Initiator>| {
            context(NetRequest::form_navigation(
                shop.as_str(),
                Vec::new(),
                String::new(),
                i.as_ref(),
            ))
        };
        for same in [&None, &own] {
            assert_eq!(get(same), SameSiteContext::SameSite);
            assert_eq!(post(same), SameSiteContext::SameSite);
        }
        for cross in [other, opaque] {
            assert_eq!(get(&cross), SameSiteContext::CrossSiteNavigation);
            assert_eq!(post(&cross), SameSiteContext::CrossSite);
            let cross = cross.unwrap();
            for embedded in [
                NetRequest::frame_navigation(shop.as_str(), &cross),
                NetRequest::subresource(shop.as_str(), &cross),
            ] {
                assert_eq!(context(embedded), SameSiteContext::CrossSite);
            }
        }
    }

    /// An opaque origin is somebody, and same-origin with nothing: not the
    /// absence of an initiator, which may read whatever it asked for.
    #[test]
    fn an_opaque_initiator_is_foreign_to_every_target() {
        let target = u("https://a.test/");
        for document in [
            Initiator::new("data:text/html,x"),
            Initiator::new("about:blank"),
            Initiator::new("file:///tmp/index.html"),
            Initiator::new("not a url"),
            // Sandboxed, at the target's own address.
            Initiator::opaque("https://a.test/page"),
        ] {
            let origin = Some(&document.origin);
            assert!(is_cross_origin(origin, &target), "{}", document.url);
            assert!(!is_same_site(origin, &target), "{}", document.url);
            assert_eq!(
                request_origin(&Method::GET, true, origin, false).as_deref(),
                Some("null")
            );
            assert_eq!(document.referrer(), None, "{}", document.url);
            for request in [
                NetRequest::subresource("https://a.test/", &document),
                NetRequest::module("https://a.test/", &document),
                NetRequest::frame_navigation("https://a.test/", &document),
                NetRequest::form_navigation(
                    "https://a.test/",
                    Vec::new(),
                    String::new(),
                    Some(&document),
                ),
            ] {
                assert_eq!(request.initiator_origin.as_ref(), origin);
                assert_eq!(request.referrer, None);
            }
        }
    }

    #[test]
    fn cors_lets_an_opaque_origin_in_by_a_wildcard_or_by_name() {
        let opaque = Origin::new_opaque();
        let check = |allow: Option<&'static str>, creds| {
            let mut headers = HeaderMap::new();
            if let Some(allow) = allow {
                headers.insert(
                    "access-control-allow-origin",
                    HeaderValue::from_static(allow),
                );
            }
            check_cors(&headers, Some(&opaque), creds).is_ok()
        };
        assert!(check(Some("*"), Credentials::SameOrigin));
        assert!(check(Some("null"), Credentials::SameOrigin));
        assert!(!check(None, Credentials::SameOrigin));
        assert!(!check(Some("https://a.test"), Credentials::SameOrigin));
        assert!(!check(Some("*"), Credentials::Include));
    }

    #[test]
    fn simple_request_detection() {
        assert!(is_simple_request(&Method::GET, &[]));
        assert!(is_simple_request(
            &Method::POST,
            &[("Content-Type".into(), "text/plain".into())]
        ));
        assert!(!is_simple_request(
            &Method::POST,
            &[("Content-Type".into(), "application/json".into())]
        ));
        assert!(!is_simple_request(&Method::PUT, &[]));
        assert!(!is_simple_request(
            &Method::GET,
            &[("X-Custom".into(), "1".into())]
        ));
    }

    #[test]
    fn header_validation_rejects_crlf() {
        assert!(validate_header("X-Test", "ok").is_ok());
        assert!(validate_header("X-Test", "bad\r\nInjected: 1").is_err());
        assert!(validate_header("X\nBad", "v").is_err());
    }

    #[test]
    fn charset_decode_utf8_default() {
        assert_eq!(decode_charset(b"h\xc3\xa9llo", None), "héllo");
        assert_eq!(
            decode_charset(&[0xe9], Some("text/html; charset=latin1")),
            "é"
        );
    }

    #[test]
    fn no_cors_safelist_drops_non_safelisted_headers() {
        let hn = |n: &str| HeaderName::from_bytes(n.as_bytes()).unwrap();
        let hv = |v: &str| HeaderValue::from_str(v).unwrap();
        // Authorization is a script header but not CORS-safelisted → dropped.
        assert!(!is_cors_safelisted_request_header(
            &hn("authorization"),
            &hv("Bearer x")
        ));
        assert!(!is_cors_safelisted_request_header(
            &hn("x-custom"),
            &hv("1")
        ));
        // Safelisted names pass; content-type only for the three simple MIMEs.
        assert!(is_cors_safelisted_request_header(&hn("accept"), &hv("*/*")));
        assert!(is_cors_safelisted_request_header(
            &hn("content-type"),
            &hv("text/plain")
        ));
        assert!(!is_cors_safelisted_request_header(
            &hn("content-type"),
            &hv("application/json")
        ));
        // Over-long values are not safelisted.
        assert!(!is_cors_safelisted_request_header(
            &hn("accept"),
            &hv(&"a".repeat(200))
        ));
    }

    #[test]
    fn content_disposition_names_the_file_it_actually_named() {
        let parsed = parse_content_disposition("attachment; filename=\"report.csv\"");
        assert!(parsed.attachment);
        assert_eq!(parsed.filename.as_deref(), Some("report.csv"));

        // A `;` inside the quoted-string is part of the name, not a separator.
        // A plain `split(';')` cuts this in half and yields `"a`.
        let parsed = parse_content_disposition("attachment; filename=\"a;b.txt\"");
        assert_eq!(parsed.filename.as_deref(), Some("a;b.txt"));

        // Backslash escapes inside the quoted-string.
        let parsed = parse_content_disposition(r#"attachment; filename="a\"b.txt""#);
        assert_eq!(parsed.filename.as_deref(), Some("a\"b.txt"));

        // `filename*` wins over `filename`, and is percent-decoded as UTF-8.
        let parsed = parse_content_disposition(
            "attachment; filename=\"fallback.txt\"; filename*=UTF-8''na%C3%AFve.txt",
        );
        assert_eq!(parsed.filename.as_deref(), Some("naïve.txt"));

        // An unknown charset falls back rather than guessing.
        let parsed = parse_content_disposition(
            "attachment; filename=\"fallback.txt\"; filename*=Shift_JIS''x.txt",
        );
        assert_eq!(parsed.filename.as_deref(), Some("fallback.txt"));

        // `inline` is not a download, whatever it names.
        assert!(!parse_content_disposition("inline; filename=\"a.txt\"").attachment);
    }

    #[test]
    fn a_download_filename_cannot_carry_a_path() {
        // Attacker-controlled, and stripped at the parse so no caller has to
        // remember to.
        for hostile in [
            "attachment; filename=\"../../etc/passwd\"",
            "attachment; filename=\"..\\\\..\\\\windows\\\\system32\"",
            "attachment; filename*=UTF-8''%2e%2e%2f%2e%2e%2fetc%2fpasswd",
        ] {
            let name = parse_content_disposition(hostile).filename.unwrap();
            assert!(
                !name.contains('/') && !name.contains('\\'),
                "`{name}` kept a separator"
            );
        }
        // Names that are nothing but traversal are reported as absent, so the
        // caller falls back to the URL rather than writing `..`.
        assert_eq!(
            parse_content_disposition("attachment; filename=\"..\"").filename,
            None
        );
        assert_eq!(
            parse_content_disposition("attachment; filename=\"/\"").filename,
            None
        );
    }

    #[test]
    fn cross_origin_redirect_strips_credentials() {
        let mut headers = vec![
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
            ("X-Keep".to_owned(), "1".to_owned()),
            ("Proxy-Authorization".to_owned(), "creds".to_owned()),
        ];
        strip_cross_origin_credentials(&mut headers);
        let names: Vec<&str> = headers.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["X-Keep"]);
    }

    fn engine(max_total_bytes: u64, max_response_bytes: u64) -> FetchEngine {
        let policy = ResourcePolicy {
            max_total_bytes,
            max_response_bytes,
            ..ResourcePolicy::default()
        };
        FetchEngine::new(Arc::new(policy), Arc::new(Mutex::new(CookieJar::new())))
            .expect("engine builds")
    }

    /// The core of the concurrency fix: a reservation removes its allowance from
    /// the shared counter immediately, so a second in-flight response sees the
    /// reduced headroom instead of the full budget. Sizing the read from an
    /// unreserved `max_total_bytes - total_bytes` let every concurrent fetch
    /// buffer against the same headroom.
    #[test]
    fn reservations_partition_the_budget() {
        let eng = engine(5000, 4000);

        let r1 = eng.reserve_bytes(None).expect("first reservation");
        assert_eq!(r1.cap(), 4000, "capped by max_response_bytes");

        let r2 = eng.reserve_bytes(None).expect("second reservation");
        assert_eq!(r2.cap(), 1000, "only the unreserved remainder is available");

        assert!(
            eng.reserve_bytes(None).is_err(),
            "a third reservation finds the budget exhausted"
        );

        drop(r2);
        assert_eq!(eng.total_charged_bytes(), 4000, "unused bytes are refunded");
        drop(r1);
        assert_eq!(eng.total_charged_bytes(), 0);
    }

    #[test]
    fn a_committed_reservation_charges_only_what_was_used() {
        let eng = engine(5000, 4000);
        {
            let mut reservation = eng.reserve_bytes(None).expect("reservation");
            assert_eq!(eng.total_charged_bytes(), 4000, "claimed up front");
            reservation.commit(1500);
        }
        assert_eq!(
            eng.total_charged_bytes(),
            1500,
            "the committed body stays charged, the rest is refunded"
        );
    }

    #[test]
    fn known_small_responses_reserve_their_declared_size() {
        let eng = engine(5000, 4000);
        let reservations: Vec<_> = (0..5)
            .map(|_| eng.reserve_bytes(Some(1000)).expect("small reservation"))
            .collect();

        assert!(
            reservations
                .iter()
                .all(|reservation| reservation.cap() == 1000)
        );
        assert_eq!(eng.total_charged_bytes(), 5000);
        assert!(eng.reserve_bytes(Some(1)).is_err());
    }

    #[test]
    fn origin_header_follows_the_fetch_rules() {
        let doc = o("https://example.com/page");

        // A GET without CORS tainting: no Origin.
        assert_eq!(request_origin(&Method::GET, false, Some(&doc), false), None);
        // Any non-GET/HEAD request names its origin.
        assert_eq!(
            request_origin(&Method::POST, false, Some(&doc), false),
            Some("https://example.com".to_owned())
        );
        // A cors-mode request at another origin names its own, even a GET.
        assert_eq!(
            request_origin(&Method::GET, true, Some(&doc), false),
            Some("https://example.com".to_owned())
        );
        // After a cross-origin redirect a cors request continues opaquely.
        assert_eq!(
            request_origin(&Method::GET, true, Some(&doc), true),
            Some("null".to_owned())
        );
        // A top-level navigation has no initiator to name.
        assert_eq!(request_origin(&Method::POST, false, None, false), None);
    }
}
