//! The `Network` domain: request milestones, response bodies, cookies.
//!
//! # `requestId` is not the engine's `RequestId`
//!
//! The engine mints `RequestId` from a **per-page** counter, so page A's
//! request 3 and page B's request 3 are different requests with the same
//! number. A driver holding one socket sees both. So the protocol id is
//! `"{targetId}.{index}v{generation}"` — scoped by the target, and carrying the
//! generation the arena uses to make a recycled slot detectable.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use oxidepage_engine::page_api::{CookieView, NetworkEvent, RequestId, ResourceType};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::base64;
use crate::error::{CommandResult, ProtocolError};
use crate::message::Request;
use crate::session::Connection;

pub fn dispatch(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    match request.method.as_str() {
        "Network.enable" => set_enabled(connection, request, true),
        "Network.disable" => set_enabled(connection, request, false),
        "Network.setExtraHTTPHeaders" => set_extra_headers(connection, request),
        "Network.setUserAgentOverride" => set_user_agent(connection, request),
        "Network.setCacheDisabled" => set_cache_disabled(connection, request),
        "Network.emulateNetworkConditions" => emulate_conditions(connection, request),
        "Network.getResponseBody" => get_response_body(connection, request),
        "Network.getAllCookies" => get_all_cookies(connection, request),
        "Network.getCookies" => get_cookies(connection, request),
        "Network.setCookie" => set_cookie(connection, request),
        "Network.setCookies" => set_cookies(connection, request),
        "Network.deleteCookies" => delete_cookies(connection, request),
        "Network.clearBrowserCookies" => clear_cookies(connection, request),
        _ => Err(ProtocolError::method_not_found(&request.method)),
    }
}

fn set_enabled(connection: &Arc<Connection>, request: &Request, enabled: bool) -> CommandResult {
    let session = connection.require_session(request)?;
    session.flags.network.store(enabled, Ordering::Relaxed);
    Ok(json!({}))
}

// === request ids ===

/// The protocol id for one of a target's requests.
pub fn request_id(target_id: &str, id: RequestId) -> String {
    format!("{target_id}.{}v{}", id.index(), id.generation())
}

/// Parses back what [`request_id`] produced, checking it names *this* target.
///
/// The document request is the one exception: its protocol id is the frame's
/// `loaderId` (ADR-0032 D6a), which carries no target prefix and no generation.
/// So a driver's `response.buffer()` after `page.goto()` arrives here with a
/// bare hex string, and the registry is what maps it back.
pub(crate) fn parse_request_id(
    connection: &Arc<Connection>,
    target_id: &str,
    encoded: &str,
) -> Result<RequestId, ProtocolError> {
    if let Some(id) = connection.registry.request_for_loader(target_id, encoded) {
        return Ok(id);
    }
    parse_encoded_request_id(target_id, encoded)
}

/// The `"{targetId}.{index}v{generation}"` half of [`parse_request_id`].
fn parse_encoded_request_id(target_id: &str, encoded: &str) -> Result<RequestId, ProtocolError> {
    let unknown = || {
        ProtocolError::server(format!(
            "No resource with given identifier found: {encoded}"
        ))
    };
    let rest = encoded
        .strip_prefix(target_id)
        .and_then(|rest| rest.strip_prefix('.'))
        .ok_or_else(unknown)?;
    let (index, generation) = rest.split_once('v').ok_or_else(unknown)?;
    let index: u32 = index.parse().map_err(|_| unknown())?;
    let generation: u32 = generation.parse().map_err(|_| unknown())?;
    let generation = std::num::NonZeroU32::new(generation).ok_or_else(unknown)?;
    Ok(RequestId::from_parts(index, generation))
}

// === events ===

/// Turns one network milestone into the protocol event for it.
///
/// `document_loader` is `Some` iff this event belongs to the top-level document
/// request, in which case it is *both* the request's protocol id and the
/// `loaderId` — the equality Puppeteer's `isNavigationRequest` tests, and the
/// whole reason `page.goto()` can resolve to a response (ADR-0032 D6a).
/// `loader_id` is the frame's current loader, for every other request.
/// `None` for a pause: it is a `Fetch` event, built by `pump::fetch_event`, and
/// answering `Network.requestWillBeSent` again for it would double-count the
/// request in a driver's bookkeeping.
pub fn network_event(
    target_id: &str,
    event: &NetworkEvent,
    loader_id: &str,
    document_loader: Option<&str>,
    // The CDP id of the frame that started the request (ADR-0035 D9). The
    // top-level frame's *is* the target id, so a request no context claimed
    // reads exactly as it did before frames existed.
    frame_id: &str,
) -> Option<crate::message::Event> {
    let id = match document_loader {
        Some(loader) => loader.to_owned(),
        None => request_id(target_id, event.request_id()),
    };
    let loader_id = document_loader.unwrap_or(loader_id);
    let event = match event {
        NetworkEvent::Requested {
            url,
            method,
            headers,
            resource_type,
            timestamp,
            ..
        } => crate::message::Event::browser(
            "Network.requestWillBeSent",
            request_json(
                &id,
                loader_id,
                frame_id,
                *resource_type,
                url,
                method,
                headers,
                *timestamp,
            ),
        ),
        // Chrome has no event for a redirect: the request is announced again
        // under its id, with the response that sent it on.
        NetworkEvent::Redirected {
            redirect,
            resource_type,
            ..
        } => {
            let mut params = request_json(
                &id,
                loader_id,
                frame_id,
                *resource_type,
                &redirect.url,
                &redirect.method,
                &redirect.headers,
                redirect.timestamp,
            );
            params["redirectHasExtraInfo"] = json!(false);
            params["redirectResponse"] = response_json(
                &redirect.from,
                redirect.response.status,
                &redirect.response.status_text,
                &redirect.response.headers,
                &redirect.mime_type(),
            );
            crate::message::Event::browser("Network.requestWillBeSent", params)
        }
        NetworkEvent::Responded {
            status,
            status_text,
            headers,
            final_url,
            mime_type,
            resource_type,
            timestamp,
            ..
        } => crate::message::Event::browser(
            "Network.responseReceived",
            json!({
                "requestId": id,
                "loaderId": loader_id,
                "timestamp": seconds(*timestamp),
                "type": resource_type.as_str(),
                "response": response_json(final_url, *status, status_text, headers, mime_type),
                "frameId": frame_id,
            }),
        ),
        NetworkEvent::Finished {
            encoded_len,
            timestamp,
            ..
        } => crate::message::Event::browser(
            "Network.loadingFinished",
            json!({
                "requestId": id,
                "timestamp": seconds(*timestamp),
                "encodedDataLength": encoded_len,
            }),
        ),
        NetworkEvent::Failed {
            error,
            resource_type,
            timestamp,
            ..
        } => crate::message::Event::browser(
            "Network.loadingFailed",
            json!({
                "requestId": id,
                "timestamp": seconds(*timestamp),
                "type": resource_type.as_str(),
                "errorText": error,
                "canceled": false,
            }),
        ),
        NetworkEvent::Paused { .. } | NetworkEvent::AuthRequired { .. } => return None,
    };
    Some(event)
}

/// The parameters of `Network.requestWillBeSent`.
#[allow(clippy::too_many_arguments)]
fn request_json(
    id: &str,
    loader_id: &str,
    frame_id: &str,
    resource_type: ResourceType,
    url: &str,
    method: &str,
    headers: &[(String, String)],
    timestamp: f64,
) -> Value {
    json!({
        "requestId": id,
        "loaderId": loader_id,
        "type": resource_type.as_str(),
        "documentURL": url,
        "request": {
            "url": url,
            "method": method,
            "headers": header_map(headers),
            "initialPriority": "Medium",
            "referrerPolicy": "strict-origin-when-cross-origin",
        },
        "timestamp": seconds(timestamp),
        "wallTime": timestamp / 1000.0,
        "initiator": { "type": "other" },
        "frameId": frame_id,
    })
}

/// A `Network.Response`.
fn response_json(
    url: &str,
    status: u16,
    status_text: &str,
    headers: &[(String, String)],
    mime_type: &str,
) -> Value {
    json!({
        "url": url,
        "status": status,
        "statusText": status_text,
        "headers": header_map(headers),
        "mimeType": mime_type,
        // No timing breakdown is recorded: the stack measures no
        // DNS/connect/TLS phases, and inventing zeros would look
        // like a page that loaded instantly.
        "connectionReused": false,
        "connectionId": 0,
        "fromDiskCache": false,
        "fromServiceWorker": false,
        "encodedDataLength": -1,
        "securityState": if url.starts_with("https:") { "secure" } else { "insecure" },
    })
}

fn seconds(epoch_ms: f64) -> f64 {
    epoch_ms / 1000.0
}

/// CDP models headers as an object, not a list. Duplicates are joined with a
/// newline, which is Chrome's own encoding for repeated headers.
pub(crate) fn header_map(headers: &[(String, String)]) -> Value {
    let mut map = serde_json::Map::new();
    for (name, value) in headers {
        match map.get_mut(name) {
            Some(Value::String(existing)) => {
                existing.push('\n');
                existing.push_str(value);
            }
            _ => {
                map.insert(name.clone(), json!(value));
            }
        }
    }
    Value::Object(map)
}

// === commands ===

/// `Network.emulateNetworkConditions` — the two members that are real
/// (ADR-0032 D9).
///
/// `offline` fails every request with `net::ERR_INTERNET_DISCONNECTED`, and
/// `latency` sleeps outside the request's own timeout budget. Bandwidth is
/// **refused by name**: approximating a throughput without a token bucket is
/// the silent half-truth P6 forbids, and a driver whose test depends on a slow
/// link would be told it got one.
fn emulate_conditions(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        offline: bool,
        #[serde(default)]
        latency: f64,
        #[serde(default = "unlimited")]
        download_throughput: f64,
        #[serde(default = "unlimited")]
        upload_throughput: f64,
        connection_type: Option<String>,
    }
    fn unlimited() -> f64 {
        -1.0
    }

    let session = connection.require_session(request)?;
    let params: Params = request.parse()?;

    // Chrome spells "no limit" as a negative number, and Puppeteer sends
    // exactly that when a caller only wants `offline` — so a negative value
    // asks for nothing and is accepted.
    for (name, value) in [
        ("downloadThroughput", params.download_throughput),
        ("uploadThroughput", params.upload_throughput),
    ] {
        if value >= 0.0 {
            return Err(ProtocolError::server(format!(
                "Network.emulateNetworkConditions: {name} is not supported — bandwidth \
                 shaping needs a token bucket the net stack does not have, and \
                 approximating it would report a throttle that is not there (ADR-0032 D9). \
                 Pass -1 for no limit."
            )));
        }
    }
    if let Some(kind) = &params.connection_type
        && kind != "none"
    {
        return Err(ProtocolError::server(format!(
            "Network.emulateNetworkConditions: connectionType `{kind}` is not supported — \
             there is no `navigator.connection` to report it on (ADR-0032 D9)"
        )));
    }
    if params.latency < 0.0 || !params.latency.is_finite() {
        return Err(ProtocolError::invalid_params(
            "Network.emulateNetworkConditions: latency must be a non-negative number of ms",
        ));
    }

    let control = session.page.intercept().ok_or_else(|| {
        ProtocolError::server("the target has no network control (its page thread is gone)")
    })?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let latency = std::time::Duration::from_millis(params.latency as u64);
    control.set_conditions(params.offline, latency);
    Ok(json!({}))
}

fn set_extra_headers(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        headers: serde_json::Map<String, Value>,
    }
    connection.require_session(request)?;
    let params: Params = request.parse()?;
    // Refused rather than accepted-and-ignored: a test that sets an auth header
    // and gets a 401 would otherwise blame the server. There is no per-page
    // header override in the net stack (`RequestDefaults` is built once, at
    // page construction), so honoring this needs engine work of its own.
    if params.headers.is_empty() {
        return Ok(json!({}));
    }
    Err(ProtocolError::server(
        "Network.setExtraHTTPHeaders is not implemented: headers cannot be overridden per page",
    ))
}

fn set_user_agent(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    connection.require_session(request)?;
    // The same command exists in `Emulation`, which is where it is implemented.
    crate::domains::emulation::set_user_agent_override(connection, request)
}

fn set_cache_disabled(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        cache_disabled: bool,
    }
    let session = connection.require_session(request)?;
    let params: Params = request.parse()?;
    // A real switch, not an accepted no-op. The cache stays shared browser-wide
    // and is not cleared; what changes is that this page stops reading from and
    // writing to it. That distinction matters most to the caller that sends
    // this: every driver turns the cache off while intercepting, and a request
    // served from cache never reaches the interceptor at all.
    session.page.set_cache_disabled(params.cache_disabled)?;
    Ok(json!({}))
}

fn get_response_body(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        request_id: String,
    }
    let session = connection.require_session(request)?;
    let params: Params = request.parse()?;
    let id = parse_request_id(connection, &session.target_id, &params.request_id)?;

    let Some((bytes, text)) = session.page.response_body(id)? else {
        return Err(ProtocolError::server(
            "No resource with given identifier found",
        ));
    };
    if text && let Ok(body) = String::from_utf8(bytes.clone()) {
        return Ok(json!({ "body": body, "base64Encoded": false }));
    }
    // Bytes, or text that turned out not to be valid UTF-8 after all: base64 is
    // always correct, where a lossy conversion silently corrupts.
    Ok(json!({ "body": base64::encode(&bytes), "base64Encoded": true }))
}

// === cookies ===

fn cookie_json(cookie: &CookieView) -> Value {
    json!({
        "name": cookie.name,
        "value": cookie.value,
        "domain": cookie.domain,
        "path": cookie.path,
        // CDP counts seconds since the epoch, and -1 means "session cookie".
        "expires": cookie.expires.map_or(-1.0, |at| {
            at.duration_since(std::time::UNIX_EPOCH)
                .map_or(-1.0, |since| since.as_secs_f64())
        }),
        "size": cookie.name.len() + cookie.value.len(),
        "httpOnly": cookie.http_only,
        "secure": cookie.secure,
        "session": cookie.expires.is_none(),
        "sameSite": cookie.same_site,
    })
}

fn get_all_cookies(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    let session = connection.require_session(request)?;
    let context = connection
        .registry
        .context_of(&session.target_id)
        .ok_or_else(|| ProtocolError::no_target(&session.target_id))?;
    let jar = context.cookies();
    let cookies = jar
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot(std::time::SystemTime::now());
    Ok(json!({ "cookies": cookies.iter().map(cookie_json).collect::<Vec<_>>() }))
}

fn get_cookies(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        #[serde(default)]
        urls: Vec<String>,
    }
    let session = connection.require_session(request)?;
    let params: Params = request.parse()?;
    let context = connection
        .registry
        .context_of(&session.target_id)
        .ok_or_else(|| ProtocolError::no_target(&session.target_id))?;

    // No `urls` means "the ones for the page's own document", which is what
    // `page.cookies()` with no arguments asks for.
    let urls = if params.urls.is_empty() {
        vec![session.page.url()?]
    } else {
        params.urls
    };

    let jar = context.cookies();
    let jar = jar.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::SystemTime::now();
    let mut out: Vec<Value> = Vec::new();
    let mut seen: Vec<(String, String, String)> = Vec::new();
    for url in &urls {
        let Ok(parsed) = url::Url::parse(url) else {
            continue;
        };
        for cookie in jar.snapshot_for(&parsed, now) {
            // Two URLs of the same site match the same cookie; reporting it
            // twice would make a driver's `cookies.length` wrong.
            let key = (
                cookie.name.clone(),
                cookie.domain.clone(),
                cookie.path.clone(),
            );
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            out.push(cookie_json(&cookie));
        }
    }
    Ok(json!({ "cookies": out }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CookieParam {
    name: String,
    value: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    secure: Option<bool>,
    #[serde(default)]
    http_only: Option<bool>,
    #[serde(default)]
    same_site: Option<String>,
    /// Seconds since the epoch.
    #[serde(default)]
    expires: Option<f64>,
}

impl CookieParam {
    /// The `Set-Cookie` header this parameter describes, plus the URL to store
    /// it against.
    fn to_set_cookie(&self) -> Result<(String, String), ProtocolError> {
        let url = match (&self.url, &self.domain) {
            (Some(url), _) => url.clone(),
            // A `domain` with no `url` still needs one to store against; a
            // secure cookie must be stored over https or the jar refuses it.
            (None, Some(domain)) => {
                let host = domain.trim_start_matches('.');
                let scheme = if self.secure.unwrap_or(false) {
                    "https"
                } else {
                    "http"
                };
                format!("{scheme}://{host}/")
            }
            (None, None) => {
                return Err(ProtocolError::invalid_params(
                    "At least one of the url or domain needs to be specified",
                ));
            }
        };

        let mut header = format!("{}={}", self.name, self.value);
        if let Some(domain) = &self.domain {
            header.push_str(&format!("; Domain={domain}"));
        }
        if let Some(path) = &self.path {
            header.push_str(&format!("; Path={path}"));
        }
        if self.secure.unwrap_or(false) {
            header.push_str("; Secure");
        }
        if self.http_only.unwrap_or(false) {
            header.push_str("; HttpOnly");
        }
        if let Some(same_site) = &self.same_site {
            header.push_str(&format!("; SameSite={same_site}"));
        }
        if let Some(expires) = self.expires
            && expires >= 0.0
        {
            header.push_str(&format!("; Max-Age={}", max_age_from(expires)));
        }
        Ok((url, header))
    }
}

/// `Max-Age` seconds from an absolute epoch-seconds expiry.
///
/// Max-Age rather than a formatted `Expires` date: the jar parses both, and a
/// relative number cannot be got wrong by a date-format mismatch.
fn max_age_from(expires_epoch_seconds: f64) -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64());
    (expires_epoch_seconds - now).max(0.0) as i64
}

fn store_cookies(
    connection: &Arc<Connection>,
    request: &Request,
    cookies: &[CookieParam],
) -> Result<usize, ProtocolError> {
    let session = connection.require_session(request)?;
    let context = connection
        .registry
        .context_of(&session.target_id)
        .ok_or_else(|| ProtocolError::no_target(&session.target_id))?;
    let jar = context.cookies();
    let mut jar = jar.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::SystemTime::now();

    let mut stored = 0;
    for cookie in cookies {
        let (url, header) = cookie.to_set_cookie()?;
        let parsed = url::Url::parse(&url)
            .map_err(|_| ProtocolError::invalid_params(format!("Invalid cookie url: {url}")))?;
        // `CookieSource::Http`, not `Script`: a driver setting a cookie is the
        // operator, and refusing it `HttpOnly` would make `setCookie` unable to
        // reproduce a session a real server had handed out.
        if jar.set_cookie(
            &parsed,
            &header,
            oxidepage_engine::page_api::CookieSource::Http,
            now,
        ) {
            stored += 1;
        }
    }
    Ok(stored)
}

fn set_cookie(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    let cookie: CookieParam = request.parse()?;
    let stored = store_cookies(connection, request, std::slice::from_ref(&cookie))?;
    Ok(json!({ "success": stored == 1 }))
}

fn set_cookies(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        cookies: Vec<CookieParam>,
    }
    let params: Params = request.parse()?;
    store_cookies(connection, request, &params.cookies)?;
    Ok(json!({}))
}

fn delete_cookies(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        name: String,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        path: Option<String>,
    }
    let session = connection.require_session(request)?;
    let params: Params = request.parse()?;
    let context = connection
        .registry
        .context_of(&session.target_id)
        .ok_or_else(|| ProtocolError::no_target(&session.target_id))?;

    // A `url` names a host; the jar matches on the canonical domain.
    let domain = params.domain.clone().or_else(|| {
        params
            .url
            .as_deref()
            .and_then(|url| url::Url::parse(url).ok())
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
    });

    let jar = context.cookies();
    jar.lock().unwrap_or_else(|e| e.into_inner()).remove(
        &params.name,
        domain.as_deref(),
        params.path.as_deref(),
    );
    Ok(json!({}))
}

fn clear_cookies(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    let session = connection.require_session(request)?;
    let context = connection
        .registry
        .context_of(&session.target_id)
        .ok_or_else(|| ProtocolError::no_target(&session.target_id))?;
    let jar = context.cookies();
    jar.lock().unwrap_or_else(|e| e.into_inner()).clear();
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(index: u32, generation: u32) -> RequestId {
        RequestId::from_parts(index, std::num::NonZeroU32::new(generation).unwrap())
    }

    #[test]
    fn a_request_id_is_scoped_to_its_target() {
        // The engine's counter is per page, so two targets both have a request
        // 3. A driver on one socket sees both, and a bare number would collide.
        let a = request_id("targetA", id(3, 1));
        let b = request_id("targetB", id(3, 1));
        assert_ne!(a, b);
        assert_eq!(a, "targetA.3v1");
    }

    #[test]
    fn a_request_id_round_trips() {
        let original = id(42, 7);
        let encoded = request_id("t1", original);
        assert_eq!(parse_encoded_request_id("t1", &encoded).unwrap(), original);
    }

    #[test]
    fn a_request_id_from_another_target_is_refused() {
        let encoded = request_id("t1", id(3, 1));
        // Silently reading t2's request 3 instead would hand a driver another
        // page's response body.
        assert!(parse_encoded_request_id("t2", &encoded).is_err());
    }

    #[test]
    fn a_malformed_request_id_is_refused() {
        for bad in ["", "t1", "t1.", "t1.x v1", "t1.3", "t1.3v", "t1.3v0"] {
            assert!(
                parse_encoded_request_id("t1", bad).is_err(),
                "{bad:?} was accepted"
            );
        }
    }

    #[test]
    fn repeated_headers_are_joined_the_way_chrome_joins_them() {
        let headers = vec![
            (String::from("set-cookie"), String::from("a=1")),
            (String::from("set-cookie"), String::from("b=2")),
            (String::from("content-type"), String::from("text/html")),
        ];
        let map = header_map(&headers);
        assert_eq!(map["set-cookie"], "a=1\nb=2");
        assert_eq!(map["content-type"], "text/html");
    }

    #[test]
    fn a_cookie_param_becomes_a_set_cookie_header() {
        let cookie = CookieParam {
            name: String::from("sid"),
            value: String::from("abc"),
            url: Some(String::from("https://example.com/app")),
            domain: None,
            path: Some(String::from("/app")),
            secure: Some(true),
            http_only: Some(true),
            same_site: Some(String::from("Lax")),
            expires: None,
        };
        let (url, header) = cookie.to_set_cookie().unwrap();
        assert_eq!(url, "https://example.com/app");
        assert_eq!(header, "sid=abc; Path=/app; Secure; HttpOnly; SameSite=Lax");
    }

    #[test]
    fn a_cookie_with_only_a_domain_gets_a_url_that_the_jar_will_accept() {
        // A `Secure` cookie stored over `http://` is refused by the jar, so the
        // synthesized URL has to match the cookie's own requirements.
        let cookie = CookieParam {
            name: String::from("s"),
            value: String::from("1"),
            url: None,
            domain: Some(String::from(".example.com")),
            path: None,
            secure: Some(true),
            http_only: None,
            same_site: None,
            expires: None,
        };
        let (url, header) = cookie.to_set_cookie().unwrap();
        assert_eq!(url, "https://example.com/");
        assert!(header.contains("Domain=.example.com"));
        assert!(header.contains("Secure"));
    }

    #[test]
    fn a_cookie_with_neither_url_nor_domain_is_refused() {
        let cookie = CookieParam {
            name: String::from("s"),
            value: String::from("1"),
            url: None,
            domain: None,
            path: None,
            secure: None,
            http_only: None,
            same_site: None,
            expires: None,
        };
        assert!(cookie.to_set_cookie().is_err());
    }
}
