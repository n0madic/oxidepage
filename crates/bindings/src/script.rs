//! HTML's "prepare the script element": whether a `<script>` is a script, which
//! one, and when (ADR-0058).
//!
//! It happens in the parser at the end tag, and otherwise in the very statement
//! that inserts the element or gives it a `src` or text. What follows for an
//! inline classic script is that it runs before that statement returns, and
//! loaders depend on it: one installs a `document.write` of its own, inserts
//! the script and puts the native `write` back in the next line. Anything else
//! is left to the page with all that it needs to know, since the element may be
//! changed or taken out again before the page gets to it.

use oxidepage_dom::{DomTree, NodeId};

use crate::cx::BindCx;

/// Whether `essence`, a MIME type without parameters, is a JavaScript one.
/// `type` names no other for a classic script.
#[must_use]
pub fn is_javascript_mime_type(essence: &str) -> bool {
    matches!(
        &*essence.to_ascii_lowercase(),
        "application/ecmascript"
            | "application/javascript"
            | "application/x-ecmascript"
            | "application/x-javascript"
            | "text/ecmascript"
            | "text/javascript"
            | "text/javascript1.0"
            | "text/javascript1.1"
            | "text/javascript1.2"
            | "text/javascript1.3"
            | "text/javascript1.4"
            | "text/javascript1.5"
            | "text/jscript"
            | "text/livescript"
            | "text/x-ecmascript"
            | "text/x-javascript"
    )
}

/// What a `<script>` holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScriptKind {
    Classic,
    Module,
}

impl ScriptKind {
    /// By the `type` and `language` attributes. `None` for a data block, and
    /// for what there is no support for.
    fn of(script_type: Option<&str>, language: Option<&str>) -> Option<Self> {
        let essence = match (script_type, language) {
            (Some(""), _) | (None, None | Some("")) => return Some(Self::Classic),
            // The attribute has no parameters, and no other space than this is
            // left out of account.
            (Some(script_type), _) => script_type.trim_ascii().to_owned(),
            (None, Some(language)) => format!("text/{language}"),
        };
        if is_javascript_mime_type(&essence) {
            Some(Self::Classic)
        } else if script_type.is_some() && essence.eq_ignore_ascii_case("module") {
            Some(Self::Module)
        } else {
            None
        }
    }
}

/// Where the text of a `<script>` is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PreparedSource {
    Inline(String),
    /// `src`, and the address it names, if it names one.
    External {
        src: String,
        url: Option<String>,
    },
}

/// A `<script>` that is a script, as it was when that was found out. What its
/// element is changed to afterwards makes no difference.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PreparedScript {
    pub node: NodeId,
    /// The document it is for. It runs there or nowhere.
    pub document: NodeId,
    pub kind: ScriptKind,
    pub source: PreparedSource,
    /// The base URL of the document.
    pub base: String,
    /// It waits for no other script, and none for it.
    pub is_async: bool,
    pub defer: bool,
    /// `crossorigin`, if there is one: whether it asks for credentials.
    pub crossorigin: Option<bool>,
    /// The `integrity` that the response to `src` must have (ADR-0059).
    pub integrity: String,
}

/// Prepares the `<script>` `node`. The first time that there is something to
/// run, it says so and marks the element, which is then never a script again.
///
/// An element without `src` and text is no script yet, and nor is one of a type
/// that does not run. Either can become one, by being inserted anew or by
/// getting a `src` or text, and is then treated like any other that script has
/// inserted, though a parser made it (`by_parser`).
pub fn prepare_script(dom: &mut DomTree, node: NodeId, by_parser: bool) -> Option<PreparedScript> {
    let element = dom.get(node)?.as_element()?;
    if !element.is_html_element() || &*element.name.local != "script" {
        return None;
    }
    let attr = |name: &str| {
        let mut attrs = element.attrs().iter();
        attrs
            .find(|a| a.name.ns.is_empty() && &*a.name.local == name)
            .map(|a| a.value.to_string())
    };
    let src = attr("src");
    let kind = ScriptKind::of(attr("type").as_deref(), attr("language").as_deref());
    let has_async = attr("async").is_some();
    let defer = attr("defer").is_some();
    let crossorigin = attr("crossorigin").map(|v| v.eq_ignore_ascii_case("use-credentials"));
    let integrity = attr("integrity").unwrap_or_default();
    let skipped = kind == Some(ScriptKind::Classic)
        && (attr("nomodule").is_some() || is_for_another_event(attr("for"), attr("event")));

    if dom.script_already_started(node) {
        return None;
    }
    if by_parser && !has_async {
        dom.set_script_force_async(node, true);
    }
    let text = match src {
        None => dom.child_text_content(node),
        Some(_) => String::new(),
    };
    if (src.is_none() && text.is_empty()) || !dom.is_spec_connected(node) {
        return None;
    }
    let kind = kind?;
    if by_parser {
        dom.set_script_force_async(node, false);
    }
    dom.mark_script_already_started(node);
    // Script runs in no document without a window.
    if skipped || !dom.get(node)?.is_connected() {
        return None;
    }
    let document = dom.containing_document(node)?;
    let base = dom.base_url_of(document);
    let source = match src {
        None => PreparedSource::Inline(text),
        Some(src) => {
            // An empty one would name the document.
            let url = Some(&src)
                .filter(|src| !src.trim_ascii().is_empty())
                .and_then(|src| url::Url::parse(&base).ok()?.join(src).ok())
                .map(String::from);
            PreparedSource::External { src, url }
        }
    };
    Some(PreparedScript {
        node,
        document,
        kind,
        source,
        base,
        is_async: has_async || dom.script_force_async(node),
        defer,
        crossorigin,
        integrity,
    })
}

/// Whether the attributes `for` and `event`, where there are both, name another
/// event than the window's `load`: Internet Explorer ran such a script as the
/// handler of that event, and no other browser runs it at all.
fn is_for_another_event(target: Option<String>, event: Option<String>) -> bool {
    let (Some(target), Some(event)) = (target, event) else {
        return false;
    };
    let event = event.trim_ascii();
    !(target.trim_ascii().eq_ignore_ascii_case("window")
        && ["onload", "onload()"]
            .iter()
            .any(|load| event.eq_ignore_ascii_case(load)))
}

/// Prepares every `<script>` that the DOM mutation which has just returned has
/// inserted or filled, one after the other: one that the script before it has
/// taken out is none.
///
/// An inline classic script runs here, if this realm is the one it runs in: it
/// is *page* script of the document it was put into, whichever world or window
/// inserted it (ADR-0035 D4). Not in a sandbox without `allow-scripts` either,
/// though the method that inserted it is of that frame's realm: its embedder may
/// call it, and the page says why nothing runs (ADR-0035 D11).
///
/// No microtask checkpoint runs: the JS stack is not empty.
pub(crate) fn prepare_inserted_scripts(cx: &BindCx<'_>) {
    let inserted = cx.state.dom.borrow_mut().take_script_updates();
    let frame = &cx.state.frame;
    for node in inserted {
        let prepared = prepare_script(&mut cx.state.dom.borrow_mut(), node, false);
        let left_to_do = match prepared {
            Some(PreparedScript {
                kind: ScriptKind::Classic,
                source: PreparedSource::Inline(text),
                document,
                base,
                ..
            }) if cx.state.is_main() && document == frame.document() && frame.sandbox().scripts => {
                run_inline_script(cx, node, &text, &base);
                None
            }
            other => other,
        };
        frame.global.queue_inserted_script(node, left_to_do);
    }
}

fn run_inline_script(cx: &BindCx<'_>, node: NodeId, text: &str, base: &str) {
    let frame = &cx.state.frame;
    let url = {
        let dom = cx.state.dom.borrow();
        dom.document_url_of(frame.document()).to_owned()
    };
    let previous = frame.current_script.replace(Some(node));
    let running = frame.global.enter_script(base);
    let result = cx.scope.eval(text, &url);
    drop(running);
    frame.current_script.set(previous);
    if let Err(error) = result {
        crate::errors::report_script_exception(
            cx,
            crate::console::ScriptErrorKind::Uncaught,
            &error,
            &url,
            /* muted */ false,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{ScriptKind, is_for_another_event, is_javascript_mime_type};

    #[test]
    fn a_script_is_known_by_its_type_or_language() {
        let kind = ScriptKind::of;
        let classic = Some(ScriptKind::Classic);
        for (script_type, language, expected) in [
            (None, None, classic),
            (Some(""), None, classic),
            (Some(""), Some("vbscript"), classic),
            (None, Some(""), classic),
            (None, Some("JavaScript"), classic),
            (None, Some("javascript1.5"), classic),
            (None, Some("vbscript"), None),
            (None, Some("module"), None),
            (None, Some(" javascript"), None),
            (Some("text/JavaScript"), None, classic),
            (Some("\t text/javascript \n"), None, classic),
            (Some("text/javascript"), Some("vbscript"), classic),
            (Some(" "), None, None),
            (Some("javascript"), None, None),
            (Some("text/javascript\u{a0}"), None, None),
            (Some("text/javascript\u{b}"), None, None),
            (Some("text/javascript; charset=utf-8"), None, None),
            (Some("application/json"), None, None),
            (Some("importmap"), None, None),
            (Some(" Module "), None, Some(ScriptKind::Module)),
        ] {
            assert_eq!(
                kind(script_type, language),
                expected,
                "type={script_type:?} language={language:?}"
            );
        }
        assert!(is_javascript_mime_type("application/x-javascript"));
        assert!(!is_javascript_mime_type(""));
    }

    #[test]
    fn a_script_for_an_event_runs_only_if_it_is_load() {
        for (target, event, expected) in [
            (Some("window"), Some("onload"), false),
            (Some(" WINdow\t"), Some("ONload()\n"), false),
            (Some("window"), Some("onclick"), true),
            (Some("document"), Some("onload"), true),
            (Some("window"), Some(""), true),
            (None, Some("onclick"), false),
            (Some("document"), None, false),
        ] {
            assert_eq!(
                is_for_another_event(target.map(str::to_owned), event.map(str::to_owned)),
                expected,
                "for={target:?} event={event:?}"
            );
        }
    }
}
