//! The `Browser` domain: identity, shutdown, download policy, windows.

use std::sync::Arc;

use oxidepage_engine::PageHandle;
use oxidepage_engine::page_api::{DownloadBehavior, NavigatorProfile, Viewport};
use serde::Deserialize;

use crate::error::{CommandResult, ProtocolError};
use crate::message::Request;
use crate::session::Connection;
use crate::window;

/// The protocol revision this server is written against.
///
/// Both drivers read it and neither gates on it, but reporting a version we do
/// not implement would be a lie in the one field whose whole job is to say what
/// we implement. `1.3` is the stable protocol both Puppeteer and Playwright
/// target.
const PROTOCOL_VERSION: &str = "1.3";

pub fn dispatch(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    match request.method.as_str() {
        "Browser.getVersion" => get_version(),
        "Browser.close" => close(connection),
        "Browser.setDownloadBehavior" => set_download_behavior(connection, request),
        "Browser.getWindowForTarget" => get_window_for_target(connection, request),
        "Browser.getWindowBounds" => get_window_bounds(connection, request),
        "Browser.setWindowBounds" => set_window_bounds(connection, request),
        _ => Err(ProtocolError::method_not_found(&request.method)),
    }
}

fn get_version() -> CommandResult {
    let navigator = NavigatorProfile::default();
    Ok(serde_json::json!({
        "protocolVersion": PROTOCOL_VERSION,
        "product": concat!("OxidePage/", env!("CARGO_PKG_VERSION")),
        "revision": env!("CARGO_PKG_VERSION"),
        "userAgent": navigator.user_agent,
        // QuickJS-NG, reported honestly rather than as a V8 version. A driver
        // that branches on this would otherwise take a V8-specific path through
        // an engine that is not V8.
        "jsVersion": "QuickJS-NG",
    }))
}

/// `Browser.getWindowForTarget`: of the target named, or of the session's own.
///
/// Playwright sends it for every page of a context with a viewport, which is
/// what `browser.newContext()` makes unless told otherwise.
fn get_window_for_target(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        target_id: Option<String>,
    }
    let params: Params = request.parse()?;
    let target_id = match params.target_id {
        Some(target_id) => target_id,
        None => connection.require_session(request)?.target_id.clone(),
    };
    let window = connection.registry.window(&target_id);
    let window = window.ok_or_else(|| ProtocolError::no_target(&target_id))?;
    Ok(serde_json::json!({
        "windowId": window.id,
        "bounds": bounds_of(connection, &target_id)?,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowBounds {
    left: Option<i32>,
    top: Option<i32>,
    width: Option<u32>,
    height: Option<u32>,
    window_state: Option<String>,
}

fn get_window_bounds(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        window_id: u32,
    }
    let params: Params = request.parse()?;
    let target_id = target_of_window(connection, params.window_id)?;
    Ok(serde_json::json!({ "bounds": bounds_of(connection, &target_id)? }))
}

/// `Browser.setWindowBounds`, of which only the size means anything: without a
/// screen a window can be neither moved nor maximized.
fn set_window_bounds(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        window_id: u32,
        bounds: WindowBounds,
    }
    let Params { window_id, bounds } = request.parse()?;
    let target_id = target_of_window(connection, window_id)?;
    if bounds.window_state.is_some_and(|state| state != "normal") {
        return Err(ProtocolError::server(
            "Browser.setWindowBounds: there is no screen, so a window has no state but `normal`",
        ));
    }
    if [bounds.left, bounds.top]
        .into_iter()
        .flatten()
        .any(|at| at != 0)
    {
        return Err(ProtocolError::server(
            "Browser.setWindowBounds: there is no screen to move a window on",
        ));
    }
    if [bounds.width, bounds.height].contains(&Some(0)) {
        return Err(ProtocolError::invalid_params(
            "Browser.setWindowBounds: a window has a width and a height",
        ));
    }
    let page = page_of(connection, &target_id)?;
    let size = window::size(&connection.registry, &target_id, &page)?;
    let size = Viewport {
        width: bounds.width.map_or(size.width, |width| width as f32),
        height: bounds.height.map_or(size.height, |height| height as f32),
        dpr: size.dpr,
    };
    window::resize(&connection.registry, &target_id, &page, size)?;
    Ok(serde_json::json!({}))
}

fn target_of_window(connection: &Connection, window_id: u32) -> Result<String, ProtocolError> {
    let target = connection.registry.target_of_window(window_id);
    target.ok_or_else(|| ProtocolError::server("Browser window not found"))
}

fn page_of(connection: &Connection, target_id: &str) -> Result<PageHandle, ProtocolError> {
    let page = connection.registry.page(target_id);
    page.ok_or_else(|| ProtocolError::no_target(target_id))
}

fn bounds_of(connection: &Connection, target_id: &str) -> CommandResult {
    let page = page_of(connection, target_id)?;
    let size = window::size(&connection.registry, target_id, &page)?;
    Ok(serde_json::json!({
        "left": 0,
        "top": 0,
        "width": size.width.round() as u32,
        "height": size.height.round() as u32,
        "windowState": "normal",
    }))
}

fn close(connection: &Arc<Connection>) -> CommandResult {
    connection.registry.browser().close();
    // The endpoint exists to serve this browser, so closing it ends the server
    // too. Without this, `oxidepage serve` would keep a port open onto a browser
    // with no pages and no way to make one.
    //
    // Armed, not fired. Signalling here would race the reply: this handler
    // *returns* the result, and only then does the lane queue it to the writer
    // — so stopping the accept loop now can tear the runtime down with the
    // response still unsent. Puppeteer waits for that reply before disposing
    // its transport, which would turn every clean shutdown into a protocol
    // error. The lane fires the signal after the send instead.
    connection.arm_shutdown();
    Ok(serde_json::json!({}))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetDownloadBehaviorParams {
    behavior: String,
    download_path: Option<String>,
    browser_context_id: Option<String>,
}

/// `Browser.setDownloadBehavior` (ADR-0032 D13).
///
/// Applied to every target of the connection, or to one browsing context when
/// `browserContextId` names one. Per *target*, not per session, because a
/// download is a property of the page rather than of who is watching it.
fn set_download_behavior(connection: &Arc<Connection>, request: &Request) -> CommandResult {
    let params: SetDownloadBehaviorParams = request.parse()?;
    let behavior = match params.behavior.as_str() {
        // `default` for a headless browser with no download directory *is*
        // deny, and saying so is what stops an attachment being parsed as HTML.
        "deny" | "default" => DownloadBehavior::Deny,
        "allow" | "allowAndName" => {
            let Some(path) = params.download_path.as_deref().filter(|p| !p.is_empty()) else {
                return Err(ProtocolError::invalid_params(
                    "setDownloadBehavior('allow') requires a downloadPath: with nowhere to \
                     write, `allow` and `deny` would behave identically",
                ));
            };
            DownloadBehavior::Allow(validated_download_path(path)?)
        }
        other => {
            return Err(ProtocolError::invalid_params(format!(
                "Unknown download behavior: {other}"
            )));
        }
    };

    // Set on the *context*, not on the current target list. A driver commonly
    // sends this before it has created a page, and applying it only to the
    // pages that happen to exist would make that call a silent no-op — the very
    // failure the previous refusal existed to prevent.
    let path = match behavior {
        DownloadBehavior::Deny => None,
        DownloadBehavior::Allow(path) => Some(path),
    };
    let contexts =
        match params.browser_context_id.as_deref() {
            Some(id) => vec![connection.registry.context(id).ok_or_else(|| {
                ProtocolError::server(format!("No browser context with id {id}"))
            })?],
            None => connection.registry.all_contexts(),
        };
    for context in contexts {
        // A page that is alive but busy never received the new behaviour, and
        // reporting success there would tell a driver its `deny` took effect on
        // a page still writing downloads. A page that has *gone* is not an
        // error — `set_download_path` already distinguishes the two.
        context.set_download_path(path.clone()).map_err(|error| {
            ProtocolError::server(format!(
                "the download behavior could not be applied to every page: {error}"
            ))
        })?;
    }
    Ok(serde_json::json!({}))
}

/// Turns a driver-supplied download path into one it is safe to write under.
///
/// The path comes off an untrusted frame, so it is resolved to an absolute,
/// symlink-free directory *here* — creating it if need be — rather than being
/// joined with a filename later and hoping. A relative path is accepted (it is
/// resolved against the server's working directory, as Chrome does) but a
/// traversing one is refused outright: `../../etc` names a real directory, and
/// "it resolved fine" is not the question.
fn validated_download_path(path: &str) -> Result<std::path::PathBuf, ProtocolError> {
    let candidate = std::path::Path::new(path);
    if candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(ProtocolError::invalid_params(format!(
            "setDownloadBehavior: downloadPath `{path}` traverses upward; pass an absolute path"
        )));
    }
    std::fs::create_dir_all(candidate).map_err(|e| {
        ProtocolError::server(format!(
            "setDownloadBehavior: cannot use `{path}` as a download directory: {e}"
        ))
    })?;
    candidate.canonicalize().map_err(|e| {
        ProtocolError::server(format!("setDownloadBehavior: cannot resolve `{path}`: {e}"))
    })
}
