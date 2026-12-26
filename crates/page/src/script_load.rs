//! The response to the request for a script, of the page or of a worker.

use oxidepage_bindings::is_javascript_mime_type;
use oxidepage_net::{FetchOutcome, NetEvent, ResponseType};

use crate::{header_content_type, wire_head};

/// A script's response as it comes in.
#[derive(Default)]
pub(crate) struct ScriptLoad {
    /// Where the body comes from, after redirects.
    pub(crate) url: String,
    pub(crate) status: u16,
    pub(crate) content_type: Option<String>,
    pub(crate) response_type: ResponseType,
    pub(crate) body: Vec<u8>,
}

/// The text of a script, and where it was found.
pub(crate) struct Script {
    pub(crate) url: String,
    pub(crate) source: String,
}

impl From<FetchOutcome> for ScriptLoad {
    fn from(outcome: FetchOutcome) -> Self {
        Self {
            status: outcome.head.wire_status(),
            content_type: header_content_type(outcome.head.wire_headers()),
            response_type: outcome.head.response_type,
            body: outcome.body.to_vec(),
            url: outcome.head.final_url,
        }
    }
}

impl ScriptLoad {
    /// Takes in one event of the request. `Err` when it failed.
    pub(crate) fn receive(&mut self, event: NetEvent) -> Result<(), String> {
        match event {
            NetEvent::Headers {
                status,
                headers,
                internal,
                final_url,
                response_type,
                ..
            } => {
                let (status, headers) = wire_head(status, &headers, internal.as_deref());
                self.status = status;
                self.content_type = header_content_type(headers);
                self.url = final_url;
                self.response_type = response_type;
            }
            NetEvent::Chunk { data, .. } => self.body.extend_from_slice(&data),
            NetEvent::Error { error, .. } => return Err(error.to_string()),
            // The service consumes the last two itself.
            NetEvent::Done { .. } | NetEvent::Redirected { .. } | NetEvent::AuthRequired { .. } => {
            }
        }
        Ok(())
    }

    /// The classic script a worker is started with. HTML checks its type only
    /// over HTTP: elsewhere there is no server to have named it.
    pub(crate) fn into_worker_script(self) -> Result<Script, String> {
        let over_http = self.url.starts_with("http:") || self.url.starts_with("https:");
        self.checked(over_http)
    }

    /// A module, or what `importScripts` asks for. Its type has to be right
    /// wherever it comes from.
    pub(crate) fn into_script(self) -> Result<Script, String> {
        self.checked(true)
    }

    fn checked(self, check_type: bool) -> Result<Script, String> {
        if !(200..300).contains(&self.status) {
            return Err(format!("HTTP {}", self.status));
        }
        if check_type && !is_javascript(self.content_type.as_deref()) {
            return Err(format!(
                "not a JavaScript type: {}",
                self.content_type.as_deref().unwrap_or("none given")
            ));
        }
        Ok(Script {
            url: self.url,
            source: decode_utf8(&self.body),
        })
    }
}

fn is_javascript(content_type: Option<&str>) -> bool {
    let essence = content_type
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim();
    is_javascript_mime_type(essence)
}

/// Encoding's "UTF-8 decode". Modules and a worker's scripts are always UTF-8,
/// whatever their server says.
fn decode_utf8(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}
