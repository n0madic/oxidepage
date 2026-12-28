//! WebIDL sources and the bindings generator (design doc §5.3).
//!
//! `xtask codegen` drives [`generate`], which parses `crates/idl/webidl/*.webidl`
//! with `weedle2` and emits `crates/bindings/src/generated.rs`: prototype
//! registration plus per-member glue functions that perform WebIDL argument
//! conversion and delegate to hand-written `imp::*` functions.
//!
//! The IDL is the checked contract: an interface, member, or type the
//! generator does not understand is a build-time error, not a silent gap.
//! Supported surface (grown deliberately, §11 "codegen scope creep" risk):
//! interfaces with inheritance, partial interfaces, mixins + `includes`,
//! constants, attributes (incl. stringifier), regular/getter operations,
//! variadic `DOMString...` and `(Node or DOMString)...`, `iterable<>`,
//! dictionaries/callbacks/unions as pass-through `any` values.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use weedle::Definition;
use weedle::argument::{Argument, ArgumentList};
use weedle::attribute::{ExtendedAttribute, ExtendedAttributeList, IdentifierOrString};
use weedle::common::Identifier;
use weedle::interface::{
    AttributeInterfaceMember, ConstMember, InterfaceMember, StringifierOrInheritOrStatic,
};
use weedle::literal::{ConstValue, DefaultValue, IntegerLit};
use weedle::mixin::MixinMember;
use weedle::types::{AttributedType, NonAnyType, ReturnType, SingleType, Type};

/// A codegen failure: always a hard error, never skipped silently.
#[derive(Debug, thiserror::Error)]
#[error("webidl codegen: {0}")]
pub struct CodegenError(String);

fn err<T>(message: impl Into<String>) -> Result<T, CodegenError> {
    Err(CodegenError(message.into()))
}

/// Interfaces backed by a DOM node (`this` unwraps to a `NodeId`).
const NODE_INTERFACES: &[&str] = &[
    "Node",
    "Element",
    "HTMLElement",
    "HTMLUnknownElement",
    "HTMLScriptElement",
    // Node-backed and named as an argument/return type: `input.form` returns an
    // `HTMLFormElement?`, `label.control` an `HTMLElement?`.
    "HTMLFormElement",
    "HTMLInputElement",
    "HTMLTextAreaElement",
    "HTMLSelectElement",
    "HTMLOptionElement",
    "HTMLOptGroupElement",
    "HTMLButtonElement",
    "HTMLLabelElement",
    "HTMLFieldSetElement",
    "Document",
    "XMLDocument",
    "DocumentType",
    "DocumentFragment",
    "ShadowRoot",
    "CharacterData",
    "Text",
    "CDATASection",
    "Comment",
    "ProcessingInstruction",
];

/// `this`-unwrap method on `BindCx` per interface.
fn this_unwrap(interface: &str) -> Result<&'static str, CodegenError> {
    Ok(match interface {
        "EventTarget" => "this_event_target",
        "Window" => "this_window",
        "Worker" => "this_worker",
        // One object is both: the realm's global.
        "WorkerGlobalScope" | "DedicatedWorkerGlobalScope" => "this_worker_scope",
        "Node" => "this_node",
        "Element" | "HTMLElement" | "HTMLUnknownElement" => "this_element",
        // Per-tag interfaces with no members yet: they are element-backed, so
        // any future member would unwrap as a plain element. `this_unwrap` is
        // required for every registered interface even when currently unused.
        "HTMLHtmlElement"
        | "HTMLHeadElement"
        | "HTMLBodyElement"
        | "HTMLTitleElement"
        | "HTMLMetaElement"
        | "HTMLBaseElement"
        | "HTMLStyleElement"
        | "HTMLTemplateElement"
        | "HTMLDivElement"
        | "HTMLSpanElement"
        | "HTMLParagraphElement"
        | "HTMLHeadingElement"
        | "HTMLPreElement"
        | "HTMLQuoteElement"
        | "HTMLBRElement"
        | "HTMLHRElement"
        | "HTMLUListElement"
        | "HTMLOListElement"
        | "HTMLLIElement"
        | "HTMLDListElement"
        | "HTMLLegendElement"
        | "HTMLTableElement"
        | "HTMLTableSectionElement"
        | "HTMLTableRowElement"
        | "HTMLTableCellElement"
        | "HTMLTableColElement"
        | "HTMLTableCaptionElement"
        | "HTMLIFrameElement"
        | "HTMLCanvasElement"
        | "HTMLPictureElement"
        | "HTMLSourceElement"
        | "HTMLMediaElement"
        | "HTMLVideoElement"
        | "HTMLAudioElement"
        | "HTMLTrackElement"
        | "HTMLObjectElement"
        | "HTMLEmbedElement"
        | "HTMLMapElement"
        | "HTMLDataListElement"
        | "HTMLOutputElement"
        | "HTMLProgressElement"
        | "HTMLMeterElement"
        | "HTMLDetailsElement"
        | "HTMLDialogElement"
        | "HTMLMenuElement"
        | "HTMLTimeElement"
        | "HTMLDataElement"
        | "HTMLModElement"
        | "HTMLSlotElement"
        // Every element in the SVG namespace is an `SVGElement`; the SVG DOM's
        // other per-element interfaces are not implemented, so they stay absent
        // rather than half-faked. `SVGAElement` is element-backed too.
        | "SVGElement"
        | "SVGAElement" => "this_element",
        "SVGAnimatedString" => "this_svg_animated_string",
        // NodeFilter is a const-only namespace; it has no instances, so its
        // unwrap is never emitted (mapped for the unconditional lookup only).
        "NodeFilter" => "this_node",
        "HTMLScriptElement" => "this_html_script_element",
        "HTMLAnchorElement" => "this_html_anchor_element",
        "HTMLAreaElement" => "this_html_area_element",
        "HTMLImageElement" => "this_html_image_element",
        "HTMLLinkElement" => "this_html_link_element",
        // The form controls all carry members whose meaning is tag-specific
        // (`value` on an `<input>` is not `value` on a `<select>`), so each one
        // brand-checks its receiver rather than accepting any element.
        "HTMLFormElement" => "this_html_form_element",
        "HTMLInputElement" => "this_html_input_element",
        "HTMLTextAreaElement" => "this_html_text_area_element",
        "HTMLSelectElement" => "this_html_select_element",
        "HTMLOptionElement" => "this_html_option_element",
        "HTMLOptGroupElement" => "this_html_opt_group_element",
        "HTMLButtonElement" => "this_html_button_element",
        "HTMLLabelElement" => "this_html_label_element",
        "HTMLFieldSetElement" => "this_html_field_set_element",
        "Document" | "XMLDocument" => "this_document",
        // Not node-backed: a slab object carrying the document it was minted
        // for, so `document.implementation` remembers its own document.
        "DOMImplementation" => "this_dom_implementation",
        // A stateless brand: `parseFromString` needs nothing but the realm.
        "DOMParser" => "this_dom_parser",
        // Likewise stateless: `serializeToString` needs only the node it is given.
        "XMLSerializer" => "this_xml_serializer",
        "DocumentType" => "this_document_type",
        "DocumentFragment" => "this_document_fragment",
        "ShadowRoot" => "this_shadow_root",
        "CharacterData" => "this_character_data",
        "Text" => "this_text",
        "CDATASection" => "this_cdata_section",
        "Comment" => "this_comment",
        "ProcessingInstruction" => "this_processing_instruction",
        // Every event interface unwraps to the same shared `EventData`; the
        // typed payload inside it is what distinguishes them, so a
        // `MouseEvent` getter on a `KeyboardEvent` receiver fails on the
        // payload shape rather than on the brand.
        "Event" | "CustomEvent" | "PopStateEvent" | "SubmitEvent" | "UIEvent" | "MouseEvent"
        | "WheelEvent" | "PointerEvent" | "KeyboardEvent" | "FocusEvent" | "InputEvent"
        | "CompositionEvent" | "ProgressEvent" | "MessageEvent" | "ErrorEvent"
        | "PromiseRejectionEvent" | "AnimationEvent" | "TransitionEvent"
        | "ToggleEvent" => "this_event",
        // Brands with no state of their own: a Location *is* the document URL,
        // and the session history lives in `FrameShared::history`.
        "Location" => "this_location",
        "History" => "this_history",
        "NodeList" => "this_node_list",
        "HTMLCollection" => "this_html_collection",
        "NamedNodeMap" => "this_named_node_map",
        "Attr" => "this_attr",
        "Navigator" => "this_navigator",
        "WorkerNavigator" => "this_worker_navigator",
        "WorkerLocation" => "this_worker_location",
        "Screen" => "this_screen",
        "VisualViewport" => "this_visual_viewport",
        "Performance" => "this_performance",
        "PerformanceTiming" => "this_performance_timing",
        "FontFaceSet" => "this_font_face_set",
        "CustomElementRegistry" => "this_custom_element_registry",
        "MediaQueryList" => "this_media_query_list",
        "WindowProxy" => "this_window_proxy",
        "Storage" => "this_storage",
        "AbortController" => "this_abort_controller",
        "AbortSignal" => "this_abort_signal",
        "ResizeObserver" => "this_resize_observer",
        "ResizeObserverEntry" => "this_resize_observer_entry",
        "IntersectionObserver" => "this_intersection_observer",
        "IntersectionObserverEntry" => "this_intersection_observer_entry",
        "PluginArray" => "this_plugin_array",
        "MimeTypeArray" => "this_mime_type_array",
        "DOMTokenList" => "this_token_list",
        "MutationObserver" => "this_observer",
        "MutationRecord" => "this_mutation_record",
        "URL" => "this_url",
        "URLSearchParams" => "this_url_search_params",
        "Headers" => "this_headers",
        "Request" => "this_request",
        "FormData" => "this_form_data",
        "Response" => "this_response",
        "XMLHttpRequest" => "this_xhr",
        // The shared base and the upload object are event-target brands: their
        // members are the seven handler properties, which need nothing but the
        // receiver's `EventTargetKey`.
        "XMLHttpRequestEventTarget" | "XMLHttpRequestUpload" => "this_xhr_event_target",
        // File API. One `BlobData` backs both interfaces (ADR-0032 D10), so
        // `this_blob` accepts a `File` too and `this_file` is the same unwrap
        // with the file-metadata half demanded — the shape
        // `this_xhr_event_target` already uses for its two receivers.
        "Blob" => "this_blob",
        "File" => "this_file",
        "FileList" => "this_file_list",
        "FileReader" => "this_file_reader",
        "CSSStyleDeclaration" => "this_style_decl",
        "StyleSheet" | "CSSStyleSheet" => "this_style_sheet",
        "StyleSheetList" => "this_style_sheet_list",
        "CSSRule" | "CSSStyleRule" | "CSSPageRule" => "this_css_rule",
        "CSSRuleList" => "this_css_rule_list",
        // The read-only base and its mutable subclass share the same backing
        // `RectData`, so they unwrap identically.
        "DOMRectReadOnly" | "DOMRect" => "this_dom_rect",
        "DOMRectList" => "this_dom_rect_list",
        // DOMStringMap (`element.dataset`) has zero members: it is a bootstrap
        // Proxy over the element wrapper, not a host object, so nothing ever
        // unwraps `this` to it. The mapping is required only for the
        // unconditional lookup above; it is never emitted.
        "DOMStringMap" => "this_element",
        other => return err(format!("no this-unwrap known for interface `{other}`")),
    })
}

/// camelCase / PascalCase → snake_case, treating caps runs as one word
/// (`createElementNS` → `create_element_ns`, `innerHTML` → `inner_html`).
fn snake(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            let prev_lower = i > 0 && chars[i - 1].is_ascii_lowercase();
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            let prev_upper = i > 0 && chars[i - 1].is_ascii_uppercase();
            if prev_lower || (prev_upper && next_lower) {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Escapes Rust keywords with a raw-identifier prefix for generated paths.
fn rust_ident(name: &str) -> String {
    const KEYWORDS: &[&str] = &[
        "type", "match", "move", "ref", "loop", "impl", "trait", "struct", "enum", "fn", "let",
        "const", "static", "use", "mod", "pub", "where", "for", "while", "if", "else", "return",
        "break", "continue", "in", "as", "dyn", "box", "unsafe", "extern", "true", "false",
        "async", "await",
    ];
    if matches!(name, "self" | "super" | "crate") {
        // The path keywords have no raw form.
        format!("{name}_")
    } else if KEYWORDS.contains(&name) {
        format!("r#{name}")
    } else {
        name.to_owned()
    }
}

/// How an argument converts at the boundary.
#[derive(Clone, Debug, PartialEq)]
enum ArgKind {
    DomString {
        nullable: bool,
    },
    /// `[LegacyNullToEmptyString] DOMString`: `null` converts to `""`, while
    /// `undefined` still converts to `"undefined"` — which is why this is not
    /// a nullable string.
    NullToEmptyString,
    Bool,
    U16,
    U32,
    I32,
    /// A `long long` argument. Present for `Blob.slice`, whose offsets index a
    /// `unsigned long long` size — narrowing them to `long` would silently
    /// mis-slice past 2 GiB instead of failing.
    I64,
    Double,
    Node {
        nullable: bool,
    },
    /// An `Element`-typed argument. Brand-checked to an actual element, so
    /// passing e.g. a `DocumentType` is a `TypeError` as WebIDL requires —
    /// `ArgKind::Node` would accept any node.
    Element,
    EventValue,
    /// any / dictionary / union / callback: passed through raw.
    Raw,
}

#[derive(Clone, Debug)]
enum ArgDefault {
    None,
    Bool(bool),
    Str(String),
    U32(u32),
}

#[derive(Clone, Debug)]
struct Arg {
    kind: ArgKind,
    optional: bool,
    default: ArgDefault,
}

#[derive(Clone, Debug)]
enum Variadic {
    None,
    Strings,
    Raw,
}

/// How a return value converts at the boundary.
#[derive(Clone, Debug)]
enum RetKind {
    Undefined,
    DomString {
        nullable: bool,
    },
    Bool,
    Number,
    Node {
        nullable: bool,
    },
    /// Collections, events, sequences, any: `imp` returns a finished JsValue.
    Raw,
}

/// Everything the generator knows about the parsed IDL universe.
struct Universe {
    /// Identifier → category for type classification.
    passthrough: Vec<String>,
    typedefs: HashMap<String, String>,
}

impl Universe {
    fn classify_arg(&self, ty: &Type<'_>) -> Result<ArgKind, CodegenError> {
        Ok(match ty {
            Type::Single(SingleType::Any(_)) => ArgKind::Raw,
            Type::Single(SingleType::NonAny(non_any)) => match non_any {
                NonAnyType::DOMString(t) => ArgKind::DomString {
                    nullable: t.q_mark.is_some(),
                },
                NonAnyType::USVString(t) => ArgKind::DomString {
                    nullable: t.q_mark.is_some(),
                },
                NonAnyType::Boolean(_) => ArgKind::Bool,
                NonAnyType::Integer(t) => match &t.type_ {
                    weedle::types::IntegerType::Short(s) if s.unsigned.is_some() => ArgKind::U16,
                    weedle::types::IntegerType::Long(l) if l.unsigned.is_some() => ArgKind::U32,
                    weedle::types::IntegerType::Long(_) => ArgKind::I32,
                    weedle::types::IntegerType::LongLong(l) if l.unsigned.is_none() => ArgKind::I64,
                    other => {
                        return err(format!("unsupported integer argument type: {other:?}"));
                    }
                },
                NonAnyType::FloatingPoint(_) => ArgKind::Double,
                NonAnyType::Identifier(id) => {
                    let name = self.resolve_typedef(id.type_.0);
                    let nullable = id.q_mark.is_some();
                    if name == "Element" && !nullable {
                        ArgKind::Element
                    } else if NODE_INTERFACES.contains(&name.as_str()) {
                        ArgKind::Node { nullable }
                    } else if name == "Event" || name == "CustomEvent" {
                        ArgKind::EventValue
                    } else if self.passthrough.contains(&name) {
                        ArgKind::Raw
                    } else if name == "double" {
                        ArgKind::Double
                    } else {
                        return err(format!("unknown identifier type in argument: `{name}`"));
                    }
                }
                other => return err(format!("unsupported argument type: {other:?}")),
            },
            Type::Union(_) => ArgKind::Raw,
        })
    }

    fn classify_return(&self, ty: &ReturnType<'_>) -> Result<RetKind, CodegenError> {
        let ty = match ty {
            ReturnType::Undefined(_) => return Ok(RetKind::Undefined),
            ReturnType::Type(t) => t,
        };
        Ok(match ty {
            Type::Single(SingleType::Any(_)) => RetKind::Raw,
            Type::Single(SingleType::NonAny(non_any)) => match non_any {
                NonAnyType::DOMString(t) => RetKind::DomString {
                    nullable: t.q_mark.is_some(),
                },
                NonAnyType::USVString(t) => RetKind::DomString {
                    nullable: t.q_mark.is_some(),
                },
                NonAnyType::Boolean(_) => RetKind::Bool,
                NonAnyType::Integer(_) => RetKind::Number,
                NonAnyType::FloatingPoint(_) => RetKind::Number,
                NonAnyType::Sequence(_) => RetKind::Raw,
                NonAnyType::Identifier(id) => {
                    let name = self.resolve_typedef(id.type_.0);
                    let nullable = id.q_mark.is_some();
                    if NODE_INTERFACES.contains(&name.as_str()) {
                        RetKind::Node { nullable }
                    } else if name == "double" {
                        RetKind::Number
                    } else if self.passthrough.contains(&name)
                        || name == "Event"
                        || name == "CustomEvent"
                        || name == "EventTarget"
                        // A `WindowProxy` is a slab object the implementation
                        // mints itself, like the passthrough interfaces: the
                        // glue hands the `JsValue` straight through, and the
                        // `?` shows in the implementation's `Option`.
                        || name == "WindowProxy"
                    {
                        RetKind::Raw
                    } else {
                        return err(format!("unknown identifier type in return: `{name}`"));
                    }
                }
                other => return err(format!("unsupported return type: {other:?}")),
            },
            Type::Union(_) => RetKind::Raw,
        })
    }

    fn resolve_typedef(&self, name: &str) -> String {
        self.typedefs
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_owned())
    }
}

/// A normalized member ready for emission.
enum Member {
    Const {
        name: String,
        value: f64,
    },
    Attribute {
        name: String,
        readonly: bool,
        stringifier: bool,
        kind: RetKind,
        setter_arg: Option<Arg>,
        /// `[CEReactions]`: the *setter* runs inside a custom element reactions
        /// stack entry. The getter never does — it enqueues nothing.
        ce_reactions: bool,
    },
    /// An `EventHandler` attribute (`onclick`). It needs no `imp` function: the
    /// accessor pair is emitted straight against the handler registry, keyed by
    /// the event type in the member's name.
    EventHandler {
        name: String,
    },
    Operation {
        name: String,
        args: Vec<Arg>,
        variadic: Variadic,
        ret: RetKind,
        /// `[CEReactions]`: the operation runs inside a custom element reactions
        /// stack entry, so the reactions it enqueues are invoked before it
        /// returns to script (ADR-0021).
        ce_reactions: bool,
    },
    Iterable,
}

/// The kinds of global object an interface or a member exists on (WebIDL's
/// exposure set).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Exposure {
    window: bool,
    worker: bool,
}

impl Exposure {
    /// What an interface without `[Exposed]` gets. The standard requires the
    /// attribute everywhere; here its absence means the common case, so a
    /// worker never gains an interface by omission.
    const WINDOW: Self = Self {
        window: true,
        worker: false,
    };

    /// Whether everything in `other` is in `self` too.
    fn covers(self, other: Self) -> bool {
        (self.window || !other.window) && (self.worker || !other.worker)
    }

    /// The `GlobalKind` a registration line is limited to, for a member of an
    /// interface exposed on `interface`; `None` when it needs no check.
    fn guard_in(self, interface: Self) -> Option<&'static str> {
        if self == interface {
            None
        } else if self.window {
            Some("Window")
        } else {
            Some("Worker")
        }
    }
}

/// A member together with where its implementation lives and where it exists.
struct ExposedMember {
    imp_module: String,
    member: Member,
    exposure: Exposure,
}

struct Interface {
    name: String,
    parent: Option<String>,
    exposure: Exposure,
    members: Vec<ExposedMember>,
    constructor: Option<Vec<Arg>>,
    has_constructor: bool,
    /// `[LegacyFactoryFunction=Image(…)]`: extra global constructors that build
    /// an instance of this interface. `(factory name, args)`.
    legacy_factories: Vec<(String, Vec<Arg>)>,
    /// The identifiers of the members declared `[Unscopable]`, own and from
    /// included mixins, in declaration order: WebIDL's `@@unscopables`.
    unscopables: Vec<String>,
}

impl Interface {
    /// Adds a member, own or from an included mixin.
    fn push_member(
        &mut self,
        imp_module: &str,
        attrs: Option<&ExtendedAttributeList<'_>>,
        identifier: Option<&str>,
        member: Member,
    ) -> Result<(), CodegenError> {
        let exposure = member_exposure(attrs, self, identifier.unwrap_or("iterable"))?;
        if let Some(id) = identifier
            && unscopable(attrs)
        {
            self.unscopables.push(id.to_owned());
        }
        self.members.push(ExposedMember {
            imp_module: imp_module.to_owned(),
            member,
            exposure,
        });
        Ok(())
    }
}

fn integer_lit_i64(lit: &IntegerLit<'_>) -> Result<i64, CodegenError> {
    match lit {
        IntegerLit::Dec(d) => {
            d.0.parse::<i64>()
                .map_err(|e| CodegenError(format!("bad integer literal: {e}")))
        }
        IntegerLit::Hex(h) => {
            i64::from_str_radix(h.0.trim_start_matches("0x").trim_start_matches("0X"), 16)
                .map_err(|e| CodegenError(format!("bad hex literal: {e}")))
        }
        // A bare `0` tokenizes as octal.
        IntegerLit::Oct(o) => {
            i64::from_str_radix(o.0, 8).map_err(|e| CodegenError(format!("bad octal literal: {e}")))
        }
    }
}

fn const_value_f64(value: &ConstValue<'_>) -> Result<f64, CodegenError> {
    match value {
        ConstValue::Integer(lit) => Ok(integer_lit_i64(lit)? as f64),
        other => err(format!("unsupported constant value: {other:?}")),
    }
}

fn convert_args(
    universe: &Universe,
    args: &ArgumentList<'_>,
    context: &str,
) -> Result<(Vec<Arg>, Variadic), CodegenError> {
    let mut out = Vec::new();
    let mut variadic = Variadic::None;
    for (i, arg) in args.list.iter().enumerate() {
        match arg {
            Argument::Single(single) => {
                if !matches!(variadic, Variadic::None) {
                    return err(format!("{context}: argument after variadic"));
                }
                let kind = universe.classify_arg(&single.type_.type_)?;
                let default = match &single.default {
                    None => ArgDefault::None,
                    Some(d) => match &d.value {
                        DefaultValue::Boolean(b) => ArgDefault::Bool(b.0),
                        DefaultValue::String(s) => ArgDefault::Str(s.0.to_owned()),
                        DefaultValue::Integer(int) => {
                            let value = integer_lit_i64(int)?;
                            let value = u32::try_from(value).map_err(|_| {
                                CodegenError(format!("{context}: integer default out of u32 range"))
                            })?;
                            ArgDefault::U32(value)
                        }
                        DefaultValue::EmptyDictionary(_) | DefaultValue::Null(_) => {
                            ArgDefault::None
                        }
                        other => {
                            return err(format!("{context}: unsupported default: {other:?}"));
                        }
                    },
                };
                out.push(Arg {
                    kind,
                    optional: single.optional.is_some(),
                    default,
                });
            }
            Argument::Variadic(var) => {
                if i != args.list.len() - 1 {
                    return err(format!("{context}: variadic must be last"));
                }
                variadic = match universe.classify_arg(&var.type_)? {
                    ArgKind::DomString { nullable: false } => Variadic::Strings,
                    ArgKind::Raw => Variadic::Raw,
                    other => {
                        return err(format!("{context}: unsupported variadic kind {other:?}"));
                    }
                };
            }
        }
    }
    Ok((out, variadic))
}

/// The type of the events that the handler attribute `name` is for. In lower
/// case all of them, except those from before the types lost their prefix.
fn handler_event_type(name: &str) -> Option<&str> {
    Some(match name.strip_prefix("on")? {
        "webkitanimationend" => "webkitAnimationEnd",
        "webkitanimationiteration" => "webkitAnimationIteration",
        "webkitanimationstart" => "webkitAnimationStart",
        "webkittransitionend" => "webkitTransitionEnd",
        event_type => event_type,
    })
}

/// Whether an attribute is declared `EventHandler` — the codegen's marker for
/// HTML's event handler IDL attributes, which are emitted without an `imp`.
fn is_event_handler(ty: &Type<'_>) -> bool {
    matches!(
        ty,
        Type::Single(SingleType::NonAny(NonAnyType::Identifier(id)))
            if id.type_.0 == "EventHandler"
    )
}

/// Extended attributes the codegen reads and acts on.
const CE_REACTIONS: &str = "CEReactions";
const LEGACY_FACTORY_FUNCTION: &str = "LegacyFactoryFunction";
/// Which globals the interface or member exists on ([`exposure`]).
const EXPOSED: &str = "Exposed";
/// Collected into the interface's `@@unscopables` object ([`unscopable`]). It
/// is observable: an event handler content attribute is compiled inside
/// `with (document) with (element)`, so without it `onclick="remove()"` would
/// call `element.remove()` instead of a global `remove`.
const UNSCOPABLE: &str = "Unscopable";

/// Extended attributes the codegen knowingly ignores, each for a reason:
///
/// - `SameObject` / `NewObject` — identity of the returned object. The `imp`
///   functions already honor these by hand (the `[SameObject]` caches, e.g.
///   [`cx::CSS_RULES_MEMBER`]), so the annotation is documentation here.
/// - `PutForwards` — the three uses are hand-implemented setters.
///
/// Anything else is a hard error: an annotation we neither honor nor recognize
/// is a silent behavior gap, and this is where it must surface (a typo'd
/// `[CEReaction]` used to compile and do nothing).
const IGNORED_EXTENDED_ATTRS: &[&str] = &["SameObject", "NewObject", "PutForwards"];

/// The type-level attribute [`setter_arg`] converts by.
const NULL_TO_EMPTY: &str = "LegacyNullToEmptyString";

/// The name of an extended attribute, whatever shape it has.
fn attribute_name<'a>(attr: &ExtendedAttribute<'a>) -> &'a str {
    match attr {
        ExtendedAttribute::NoArgs(a) => a.0.0,
        ExtendedAttribute::Ident(a) => a.lhs_identifier.0,
        ExtendedAttribute::IdentList(a) => a.identifier.0,
        ExtendedAttribute::ArgList(a) => a.identifier.0,
        ExtendedAttribute::NamedArgList(a) => a.lhs_identifier.0,
    }
}

/// Reads `[Exposed=Window]` / `[Exposed=(Window,Worker)]`, `None` when the list
/// has none. A global this engine does not have is an error rather than an
/// empty set: a misspelled one would silently hide the interface.
fn exposure(
    attrs: Option<&ExtendedAttributeList<'_>>,
    context: &str,
) -> Result<Option<Exposure>, CodegenError> {
    let mut found = None;
    for attr in attrs.iter().flat_map(|attrs| &attrs.body.list) {
        if attribute_name(attr) != EXPOSED {
            continue;
        }
        if found.is_some() {
            return err(format!("{context}: more than one [{EXPOSED}]"));
        }
        let globals: Vec<&str> = match attr {
            ExtendedAttribute::Ident(a) => match &a.rhs {
                IdentifierOrString::Identifier(id) => vec![id.0],
                IdentifierOrString::String(text) => vec![text.0],
            },
            ExtendedAttribute::IdentList(a) => a.list.body.list.iter().map(|id| id.0).collect(),
            _ => return err(format!("{context}: [{EXPOSED}] names no global")),
        };
        let mut set = Exposure {
            window: false,
            worker: false,
        };
        for global in globals {
            match global {
                "Window" => set.window = true,
                "Worker" => set.worker = true,
                other => {
                    return err(format!(
                        "{context}: [{EXPOSED}] names unknown global `{other}`"
                    ));
                }
            }
        }
        if !set.window && !set.worker {
            return err(format!("{context}: [{EXPOSED}] names no global"));
        }
        found = Some(set);
    }
    Ok(found)
}

/// Where a member exists: where its own `[Exposed]` says, or wherever its
/// interface does. It cannot exist where the interface does not.
fn member_exposure(
    attrs: Option<&ExtendedAttributeList<'_>>,
    interface: &Interface,
    member: &str,
) -> Result<Exposure, CodegenError> {
    let context = format!("{}.{member}", interface.name);
    let Some(own) = exposure(attrs, &context)? else {
        return Ok(interface.exposure);
    };
    if !interface.exposure.covers(own) {
        return err(format!(
            "{context}: [{EXPOSED}] names a global the interface does not exist on"
        ));
    }
    Ok(own)
}

/// Rejects any extended attribute on a construct whose list the codegen does
/// not read (a partial, a mixin, an `includes`), so that it cannot be a silent
/// gap: `[Exposed]` there would otherwise do nothing.
fn reject_attributes(
    attrs: Option<&ExtendedAttributeList<'_>>,
    context: &str,
) -> Result<(), CodegenError> {
    match attrs.and_then(|attrs| attrs.body.list.first()) {
        Some(attr) => err(format!(
            "{context}: unsupported extended attribute `[{}]`",
            attribute_name(attr)
        )),
        None => Ok(()),
    }
}

/// Reads a member's extended attribute list and returns whether it is
/// `[CEReactions]` — the annotation that scopes the member's glue in a custom
/// element reactions stack entry (ADR-0021).
fn ce_reactions(
    attrs: Option<&ExtendedAttributeList<'_>>,
    context: &str,
) -> Result<bool, CodegenError> {
    let Some(attrs) = attrs else {
        return Ok(false);
    };
    let mut found = false;
    for attr in &attrs.body.list {
        let name = attribute_name(attr);
        if name == CE_REACTIONS {
            found = true;
        } else if name != UNSCOPABLE && name != EXPOSED && !IGNORED_EXTENDED_ATTRS.contains(&name) {
            return err(format!("{context}: unknown extended attribute `[{name}]`"));
        }
    }
    Ok(found)
}

/// Whether a member is declared `[Unscopable]`. [`ce_reactions`] has already
/// rejected anything unknown in the same list.
fn unscopable(attrs: Option<&ExtendedAttributeList<'_>>) -> bool {
    attrs.is_some_and(|attrs| {
        attrs
            .body
            .list
            .iter()
            .any(|attr| matches!(attr, ExtendedAttribute::NoArgs(a) if a.0.0 == UNSCOPABLE))
    })
}

/// Reads an *interface*'s extended attribute list and returns its
/// `[LegacyFactoryFunction=Name(args)]` entries — WebIDL's legacy spelling of a
/// second, differently named constructor for the same interface (`Image`,
/// `Audio`, `Option`). Anything else is a hard error, for the same reason an
/// unknown member-level annotation is: it would be a silent behavior gap.
fn legacy_factories(
    universe: &Universe,
    attrs: Option<&ExtendedAttributeList<'_>>,
    interface: &str,
) -> Result<Vec<(String, Vec<Arg>)>, CodegenError> {
    let Some(attrs) = attrs else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for attr in &attrs.body.list {
        if attribute_name(attr) == EXPOSED {
            continue; // Read by `exposure`.
        }
        let ExtendedAttribute::NamedArgList(named) = attr else {
            return err(format!(
                "{interface}: unsupported interface extended attribute {attr:?}"
            ));
        };
        if named.lhs_identifier.0 != LEGACY_FACTORY_FUNCTION {
            return err(format!(
                "{interface}: unknown interface extended attribute `[{}]`",
                named.lhs_identifier.0
            ));
        }
        let factory = named.rhs_identifier.0.to_owned();
        let context = format!("{interface} legacy factory {factory}");
        let (args, variadic) = convert_args(universe, &named.args.body, &context)?;
        if !matches!(variadic, Variadic::None) {
            return err(format!("{context}: variadic constructors unsupported"));
        }
        found.push((factory, args));
    }
    Ok(found)
}

/// `[CEReactions]` on a member kind whose glue cannot host a reactions scope.
fn reject_ce_reactions(
    attrs: Option<&ExtendedAttributeList<'_>>,
    context: &str,
) -> Result<(), CodegenError> {
    if ce_reactions(attrs, context)? {
        return err(format!(
            "{context}: [CEReactions] unsupported on this member"
        ));
    }
    Ok(())
}

/// The value an attribute's setter takes, honoring the one type-level extended
/// attribute the IDL uses: `attribute [LegacyNullToEmptyString] DOMString x`.
fn setter_arg(
    universe: &Universe,
    ty: &AttributedType<'_>,
    context: &str,
) -> Result<Arg, CodegenError> {
    let mut kind = universe.classify_arg(&ty.type_)?;
    for attr in ty.attributes.iter().flat_map(|list| &list.body.list) {
        match (attr, &kind) {
            (ExtendedAttribute::NoArgs(a), ArgKind::DomString { nullable: false })
                if a.0.0 == NULL_TO_EMPTY =>
            {
                kind = ArgKind::NullToEmptyString;
            }
            _ => {
                return err(format!(
                    "{context}: unsupported extended attribute on the attribute's type"
                ));
            }
        }
    }
    Ok(Arg {
        kind,
        optional: false,
        default: ArgDefault::None,
    })
}

fn attribute_member(
    universe: &Universe,
    attr: &AttributeInterfaceMember<'_>,
    interface: &str,
) -> Result<Member, CodegenError> {
    let context = format!("{interface}.{}", attr.identifier.0);
    if is_event_handler(&attr.type_.type_) {
        // An event handler attribute's setter only stores a callback; it mutates
        // no DOM, so there is nothing to scope.
        reject_ce_reactions(attr.attributes.as_ref(), &context)?;
        return Ok(Member::EventHandler {
            name: attr.identifier.0.to_owned(),
        });
    }
    let ce = ce_reactions(attr.attributes.as_ref(), &context)?;
    let kind = universe.classify_return(&ReturnType::Type(attr.type_.type_.clone()))?;
    let readonly = attr.readonly.is_some();
    let setter_arg = if readonly {
        None
    } else {
        Some(setter_arg(universe, &attr.type_, &context)?)
    };
    Ok(Member::Attribute {
        name: attr.identifier.0.to_owned(),
        readonly,
        stringifier: matches!(
            attr.modifier,
            Some(StringifierOrInheritOrStatic::Stringifier(_))
        ),
        kind,
        setter_arg,
        ce_reactions: ce,
    })
}

fn operation_member(
    universe: &Universe,
    identifier: Option<&Identifier<'_>>,
    args: &ArgumentList<'_>,
    return_type: &ReturnType<'_>,
    attrs: Option<&ExtendedAttributeList<'_>>,
    interface: &str,
) -> Result<Member, CodegenError> {
    let Some(name) = identifier else {
        return err(format!(
            "{interface}: unnamed special operations unsupported"
        ));
    };
    let context = format!("{interface}.{}", name.0);
    let (converted, variadic) = convert_args(universe, args, &context)?;
    Ok(Member::Operation {
        name: name.0.to_owned(),
        args: converted,
        variadic,
        ret: universe.classify_return(return_type)?,
        ce_reactions: ce_reactions(attrs, &context)?,
    })
}

fn const_member(konst: &ConstMember<'_>, interface: &str) -> Result<Member, CodegenError> {
    let context = format!("{interface}.{}", konst.identifier.0);
    reject_ce_reactions(konst.attributes.as_ref(), &context)?;
    Ok(Member::Const {
        name: konst.identifier.0.to_owned(),
        value: const_value_f64(&konst.const_value)?,
    })
}

/// Parses all `.webidl` files in `idl_dir` and returns the contents of the
/// generated bindings module.
pub fn generate(idl_dir: &Path) -> Result<String, CodegenError> {
    let mut sources = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(idl_dir)
        .map_err(|e| CodegenError(format!("reading {}: {e}", idl_dir.display())))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "webidl"))
        .collect();
    entries.sort();
    if entries.is_empty() {
        return err(format!("no .webidl files in {}", idl_dir.display()));
    }
    for path in &entries {
        let text = std::fs::read_to_string(path)
            .map_err(|e| CodegenError(format!("reading {}: {e}", path.display())))?;
        sources.push((path.clone(), text));
    }
    generate_from(&sources)
}

/// [`generate`] over sources already read, each with the path to name in an
/// error.
fn generate_from(sources: &[(PathBuf, String)]) -> Result<String, CodegenError> {
    // Parse everything first.
    let mut parsed = Vec::new();
    for (path, text) in sources {
        let defs = weedle::parse(text)
            .map_err(|e| CodegenError(format!("parsing {}: {e}", path.display())))?;
        parsed.push(defs);
    }
    let definitions: Vec<&Definition<'_>> = parsed.iter().flatten().collect();

    // Universe: names of dictionaries, callbacks, and enums → pass-through;
    // typedef resolution table.
    let mut universe = Universe {
        passthrough: vec![
            "EventListener".into(),
            "NodeList".into(),
            "HTMLCollection".into(),
            "DOMTokenList".into(),
            "MutationObserver".into(),
            "MutationRecord".into(),
            "MutationCallback".into(),
            // Abort primitives: `AbortController.signal` returns an
            // `AbortSignal` as a finished JS value.
            "AbortController".into(),
            "AbortSignal".into(),
            // `Performance.timing` returns a `PerformanceTiming` JS value.
            "PerformanceTiming".into(),
            // Phase 3 interfaces passed through as raw JS values (their imp
            // functions return/receive finished `JsValue`s).
            "URL".into(),
            "URLSearchParams".into(),
            "FormData".into(),
            "Headers".into(),
            "Request".into(),
            "Response".into(),
            "XMLHttpRequest".into(),
            // `xhr.upload` returns a finished `XMLHttpRequestUpload` JsValue.
            "XMLHttpRequestUpload".into(),
            // Custom elements: the registry's imp functions receive and return
            // raw JS values (constructors, promises, options objects).
            "CustomElementRegistry".into(),
            // Phase 4 CSSOM interfaces (imp functions return finished JsValues).
            "CSSStyleDeclaration".into(),
            "StyleSheet".into(),
            "CSSStyleSheet".into(),
            "StyleSheetList".into(),
            "CSSRule".into(),
            "CSSStyleRule".into(),
            "CSSPageRule".into(),
            "CSSRuleList".into(),
            // Phase 5 geometry interfaces (imp functions return finished
            // JsValues; `DOMRect?` returns/args pass through as raw values).
            "DOMRectReadOnly".into(),
            "DOMRect".into(),
            "DOMRectList".into(),
            // `SVGAElement.href` returns a finished `SVGAnimatedString` JsValue.
            "SVGAnimatedString".into(),
            // `Document.implementation` returns a finished JsValue (a slab
            // object, not a node), so the type is passed through.
            "DOMImplementation".into(),
            // `element.dataset` returns a finished `DOMStringMap` JsValue (the
            // `datasetProxy` bootstrap wrapper), not a node or host object.
            "DOMStringMap".into(),
            // File API interfaces: slab-backed host objects whose imp
            // functions hand back finished JsValues. `Blob` and `File` are
            // both argument and return types (`slice()` returns a `Blob`,
            // `FileList.item` a `File?`, `body::extract` takes either).
            "Blob".into(),
            "File".into(),
            "FileList".into(),
            "FileReader".into(),
        ],
        typedefs: HashMap::new(),
    };
    for def in &definitions {
        match def {
            Definition::Dictionary(d) => universe.passthrough.push(d.identifier.0.to_owned()),
            Definition::Callback(c) => universe.passthrough.push(c.identifier.0.to_owned()),
            Definition::CallbackInterface(c) => {
                universe.passthrough.push(c.identifier.0.to_owned());
            }
            Definition::Enum(e) => universe.passthrough.push(e.identifier.0.to_owned()),
            Definition::Typedef(t) => {
                let target = match &t.type_.type_ {
                    Type::Single(SingleType::NonAny(NonAnyType::FloatingPoint(_))) => {
                        "double".to_owned()
                    }
                    other => return err(format!("unsupported typedef target: {other:?}")),
                };
                universe.typedefs.insert(t.identifier.0.to_owned(), target);
            }
            _ => {}
        }
    }

    // Collect mixins.
    let mut mixins: HashMap<String, Vec<&MixinMember<'_>>> = HashMap::new();
    for def in &definitions {
        if let Definition::InterfaceMixin(mixin) = def {
            let context = format!("mixin {}", mixin.identifier.0);
            reject_attributes(mixin.attributes.as_ref(), &context)?;
            mixins.insert(
                mixin.identifier.0.to_owned(),
                mixin.members.body.iter().collect(),
            );
        }
    }

    // Collect interfaces (+ partials merged in file order).
    let mut interfaces: Vec<Interface> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for def in &definitions {
        if let Definition::Interface(interface) = def {
            let name = interface.identifier.0.to_owned();
            if index.contains_key(&name) {
                return err(format!("duplicate interface `{name}`"));
            }
            index.insert(name.clone(), interfaces.len());
            let factories = legacy_factories(&universe, interface.attributes.as_ref(), &name)?;
            let exposure =
                exposure(interface.attributes.as_ref(), &name)?.unwrap_or(Exposure::WINDOW);
            interfaces.push(Interface {
                parent: interface.inheritance.map(|i| i.identifier.0.to_owned()),
                name,
                exposure,
                members: Vec::new(),
                constructor: None,
                has_constructor: false,
                legacy_factories: factories,
                unscopables: Vec::new(),
            });
        }
    }

    let imp_module_for = |interface: &str| snake(interface);

    // Interface members (own + partial).
    let process_members = |interfaces: &mut Vec<Interface>,
                           name: &str,
                           members: &[&InterfaceMember<'_>]|
     -> Result<(), CodegenError> {
        let idx = *index
            .get(name)
            .ok_or_else(|| CodegenError(format!("partial for unknown interface `{name}`")))?;
        let imp_module = imp_module_for(name);
        for member in members {
            let (attrs, id, converted) = match member {
                InterfaceMember::Const(konst) => (
                    konst.attributes.as_ref(),
                    Some(konst.identifier.0),
                    const_member(konst, name)?,
                ),
                InterfaceMember::Attribute(attr) => (
                    attr.attributes.as_ref(),
                    Some(attr.identifier.0),
                    attribute_member(&universe, attr, name)?,
                ),
                InterfaceMember::Operation(op) => {
                    if op.modifier.is_some() {
                        return err(format!("{name}: static/stringifier ops unsupported"));
                    }
                    let member = operation_member(
                        &universe,
                        op.identifier.as_ref(),
                        &op.args.body,
                        &op.return_type,
                        op.attributes.as_ref(),
                        name,
                    )?;
                    (
                        op.attributes.as_ref(),
                        op.identifier.as_ref().map(|id| id.0),
                        member,
                    )
                }
                InterfaceMember::Constructor(ctor) => {
                    let context = format!("{name} constructor");
                    reject_attributes(ctor.attributes.as_ref(), &context)?;
                    let (args, variadic) = convert_args(&universe, &ctor.args.body, &context)?;
                    if !matches!(variadic, Variadic::None) {
                        return err(format!("{context}: variadic constructors unsupported"));
                    }
                    interfaces[idx].constructor = Some(args);
                    interfaces[idx].has_constructor = true;
                    continue;
                }
                InterfaceMember::Iterable(_) => (None, None, Member::Iterable),
                other => {
                    return err(format!("{name}: unsupported member kind: {other:?}"));
                }
            };
            interfaces[idx].push_member(&imp_module, attrs, id, converted)?;
        }
        Ok(())
    };

    for def in &definitions {
        match def {
            Definition::Interface(interface) => {
                let members: Vec<&InterfaceMember<'_>> = interface.members.body.iter().collect();
                process_members(&mut interfaces, interface.identifier.0, &members)?;
            }
            Definition::PartialInterface(partial) => {
                let context = format!("partial {}", partial.identifier.0);
                reject_attributes(partial.attributes.as_ref(), &context)?;
                let members: Vec<&InterfaceMember<'_>> = partial.members.body.iter().collect();
                process_members(&mut interfaces, partial.identifier.0, &members)?;
            }
            _ => {}
        }
    }

    // `includes` statements: mixin members join the including interface but
    // keep the mixin's imp module so the implementation exists once.
    for def in &definitions {
        let Definition::IncludesStatement(includes) = def else {
            continue;
        };
        let target = includes.lhs_identifier.0;
        let mixin_name = includes.rhs_identifier.0;
        let context = format!("{target} includes {mixin_name}");
        reject_attributes(includes.attributes.as_ref(), &context)?;
        let idx = *index
            .get(target)
            .ok_or_else(|| CodegenError(format!("includes for unknown interface `{target}`")))?;
        let members = mixins
            .get(mixin_name)
            .ok_or_else(|| CodegenError(format!("unknown mixin `{mixin_name}`")))?;
        let imp_module = snake(mixin_name);
        for member in members {
            let (attrs, id) = match member {
                MixinMember::Const(konst) => (konst.attributes.as_ref(), Some(konst.identifier.0)),
                MixinMember::Attribute(attr) => (attr.attributes.as_ref(), Some(attr.identifier.0)),
                MixinMember::Operation(op) => (
                    op.attributes.as_ref(),
                    op.identifier.as_ref().map(|id| id.0),
                ),
                MixinMember::Stringifier(_) => (None, None),
            };
            let converted = match member {
                MixinMember::Const(konst) => const_member(konst, mixin_name)?,
                MixinMember::Attribute(attr) if is_event_handler(&attr.type_.type_) => {
                    let context = format!("{mixin_name}.{}", attr.identifier.0);
                    reject_ce_reactions(attr.attributes.as_ref(), &context)?;
                    Member::EventHandler {
                        name: attr.identifier.0.to_owned(),
                    }
                }
                MixinMember::Attribute(attr) => {
                    let context = format!("{mixin_name}.{}", attr.identifier.0);
                    let ce = ce_reactions(attr.attributes.as_ref(), &context)?;
                    let kind =
                        universe.classify_return(&ReturnType::Type(attr.type_.type_.clone()))?;
                    let readonly = attr.readonly.is_some();
                    let setter_arg = if readonly {
                        None
                    } else {
                        Some(setter_arg(&universe, &attr.type_, &context)?)
                    };
                    Member::Attribute {
                        name: attr.identifier.0.to_owned(),
                        readonly,
                        stringifier: attr.stringifier.is_some(),
                        kind,
                        setter_arg,
                        ce_reactions: ce,
                    }
                }
                MixinMember::Operation(op) => operation_member(
                    &universe,
                    op.identifier.as_ref(),
                    &op.args.body,
                    &op.return_type,
                    op.attributes.as_ref(),
                    mixin_name,
                )?,
                MixinMember::Stringifier(_) => {
                    return err(format!("{mixin_name}: bare stringifier unsupported"));
                }
            };
            interfaces[idx].push_member(&imp_module, attrs, id, converted)?;
        }
    }

    // Topological order: parents first (stable within levels).
    let order = topo_order(&interfaces)?;

    // === Emission ===
    let mut glue = String::new();
    let mut registration = Registration::default();
    let mut handler_types = BTreeSet::new();

    for &i in &order {
        let interface = &interfaces[i];
        let target = registration.of(interface.exposure);
        emit_interface(interface, &mut glue, target, &mut handler_types)?;
    }

    let mut out = String::new();
    out.push_str(
        "// @generated by `cargo xtask codegen` from crates/idl/webidl/*.webidl.\n\
         // DO NOT EDIT. Regenerate with `cargo xtask codegen`.\n\n\
         use oxidepage_js::{HostCall, JsThrow, JsValue};\n\n\
         use crate::cx::{BindCx, CtorSpec};\n\
         use crate::imp;\n\
         use crate::state::GlobalKind;\n\n",
    );

    // The event types that have a handler, straight from the `EventHandler`
    // attributes above. `handlers.rs` reads this to decide which `on*` *content*
    // attributes are handlers, so the IDL half and the markup half of HTML's
    // "install an event handler" are the same list by construction.
    out.push_str(
        "/// Every event type with an event handler, from the `EventHandler`\n\
         /// attributes in the IDL. Sorted, so a lookup can binary-search.\n\
         pub(crate) const EVENT_HANDLER_TYPES: &[&str] = &[\n",
    );
    for ty in &handler_types {
        let _ = writeln!(out, "    {ty:?},");
    }
    out.push_str("];\n\n");

    out.push_str(
        "/// Registers every IDL-defined interface that exists on this kind of\n\
         /// global: prototypes, methods, accessors, constants, and constructors,\n\
         /// in inheritance order.\n\
         pub(crate) fn register_interfaces(\n\
         \x20   cx: &BindCx<'_>,\n\
         \x20   global: GlobalKind,\n\
         ) -> Result<(), JsThrow> {\n\
         \x20   register_shared(cx, global)?;\n\
         \x20   match global {\n\
         \x20       GlobalKind::Window => register_window(cx),\n\
         \x20       GlobalKind::Worker => register_worker(cx),\n\
         \x20   }\n\
         }\n\n",
    );
    for (signature, body) in [
        (
            "/// `[Exposed=(Window,Worker)]`. A member that exists on one of the two\n\
             /// checks which global it is on.\n\
             fn register_shared(cx: &BindCx<'_>, global: GlobalKind)",
            &registration.shared,
        ),
        (
            "/// `[Exposed=Window]`, and every interface that does not say.\n\
             fn register_window(cx: &BindCx<'_>)",
            &registration.window,
        ),
        (
            "/// `[Exposed=Worker]`.\n\
             fn register_worker(cx: &BindCx<'_>)",
            &registration.worker,
        ),
    ] {
        let _ = writeln!(
            out,
            "{signature} -> Result<(), JsThrow> {{\n{body}    Ok(())\n}}\n"
        );
    }
    out.push_str(&glue);
    Ok(out)
}

/// The registration code, by where its interfaces exist. The shared ones run
/// first: a parent exists wherever its child does ([`topo_order`] checks), so
/// it is in the same group or in the shared one.
#[derive(Default)]
struct Registration {
    shared: String,
    window: String,
    worker: String,
}

impl Registration {
    fn of(&mut self, exposure: Exposure) -> &mut String {
        match (exposure.window, exposure.worker) {
            (true, true) => &mut self.shared,
            (_, false) => &mut self.window,
            (false, true) => &mut self.worker,
        }
    }
}

fn topo_order(interfaces: &[Interface]) -> Result<Vec<usize>, CodegenError> {
    let index: HashMap<&str, usize> = interfaces
        .iter()
        .enumerate()
        .map(|(i, iface)| (iface.name.as_str(), i))
        .collect();
    let mut order = Vec::new();
    let mut done = vec![false; interfaces.len()];
    // Quadratic in the number of interfaces; the universe is small.
    while order.len() < interfaces.len() {
        let before = order.len();
        for (i, interface) in interfaces.iter().enumerate() {
            if done[i] {
                continue;
            }
            let ready = match &interface.parent {
                None => true,
                Some(parent) => match index.get(parent.as_str()) {
                    Some(&p) if !interfaces[p].exposure.covers(interface.exposure) => {
                        return err(format!(
                            "interface `{}` exists on a global its parent `{parent}` does not",
                            interface.name
                        ));
                    }
                    Some(&p) => done[p],
                    None => {
                        return err(format!(
                            "interface `{}` inherits unknown `{parent}`",
                            interface.name
                        ));
                    }
                },
            };
            if ready {
                done[i] = true;
                order.push(i);
            }
        }
        if order.len() == before {
            return err("inheritance cycle in IDL".to_owned());
        }
    }
    Ok(order)
}

/// Emits the argument-conversion statements; returns the imp-call argument list.
fn emit_args(
    body: &mut String,
    args: &[Arg],
    variadic: &Variadic,
    context: &str,
) -> Result<Vec<String>, CodegenError> {
    let mut names = Vec::new();
    // WebIDL overload resolution: fewer arguments than the operation requires
    // is a `TypeError`, before any argument is converted. Without it a missing
    // `DOMString` reads as the string "undefined".
    let required = required_len(args);
    if required > 0 {
        let _ = writeln!(body, "    cx.require_args(call, {required}, {context:?})?;");
    }
    for (i, arg) in args.iter().enumerate() {
        let var = format!("a{i}");
        let expr = match (&arg.kind, arg.optional, &arg.default) {
            (ArgKind::DomString { nullable: false }, false, _) => {
                format!("cx.arg_dom_string(call, {i})?")
            }
            (ArgKind::NullToEmptyString, ..) => {
                format!("cx.arg_null_to_empty_string(call, {i})?")
            }
            // `USVString?` and `optional USVString? = null` read the same: a
            // missing argument is `undefined`, which `arg_nullable_dom_string`
            // maps to `None` exactly as it maps an explicit `null`.
            (ArgKind::DomString { nullable: true }, false | true, ArgDefault::None) => {
                format!("cx.arg_nullable_dom_string(call, {i})?")
            }
            (ArgKind::DomString { nullable: false }, true, ArgDefault::Str(s)) => {
                format!("cx.arg_dom_string_or(call, {i}, {s:?})?")
            }
            (ArgKind::DomString { nullable: false }, true, ArgDefault::None) => {
                format!("cx.arg_opt_dom_string(call, {i})?")
            }
            (ArgKind::Bool, false, _) => format!("cx.arg_bool(call, {i})"),
            (ArgKind::Bool, true, ArgDefault::Bool(b)) => {
                format!("cx.arg_bool_or(call, {i}, {b})")
            }
            (ArgKind::Bool, true, ArgDefault::None) => format!("cx.arg_opt_bool(call, {i})"),
            (ArgKind::U16, false, _) => format!("cx.arg_u16(call, {i})?"),
            (ArgKind::U32, false, _) => format!("cx.arg_u32(call, {i})?"),
            (ArgKind::I32, false, _) => format!("cx.arg_i32(call, {i})?"),
            (ArgKind::I64, false, _) => format!("cx.arg_i64(call, {i})?"),
            // `optional long long` with no default: a missing argument reads as
            // `None`, which is what distinguishes `slice(0)` from `slice(0, 0)`.
            (ArgKind::I64, true, ArgDefault::None) => format!("cx.arg_opt_i64(call, {i})?"),
            (ArgKind::U32, true, ArgDefault::U32(n)) => format!("cx.arg_u32_or(call, {i}, {n})?"),
            (ArgKind::U32, true, ArgDefault::None) => format!("cx.arg_opt_u32(call, {i})?"),
            // A negative default would not survive `ArgDefault::U32`; the only
            // signed default in the IDL is `optional long delta = 0`.
            (ArgKind::I32, true, ArgDefault::U32(n)) => {
                let n = i32::try_from(*n).map_err(|_| {
                    CodegenError(format!("{context}: long default out of i32 range"))
                })?;
                format!("cx.arg_i32_or(call, {i}, {n})?")
            }
            (ArgKind::Double, false, _) => format!("cx.arg_f64(call, {i})?"),
            (ArgKind::Double, true, ArgDefault::U32(n)) => {
                format!("cx.arg_f64_or(call, {i}, {n}f64)?")
            }
            (ArgKind::Node { nullable: false }, false, _) => format!("cx.arg_node(call, {i})?"),
            (ArgKind::Element, false, _) => format!("cx.arg_element(call, {i})?"),
            // `Node?` and `optional Node? = null` read the same: a missing
            // argument is `undefined`, which `arg_nullable_node` maps to `None`
            // exactly as it maps an explicit `null`.
            (ArgKind::Node { nullable: true }, false | true, ArgDefault::None) => {
                format!("cx.arg_nullable_node(call, {i})?")
            }
            (ArgKind::EventValue, false, _) => format!("cx.arg_event_value(call, {i})?"),
            (ArgKind::Raw, _, _) => format!("call.arg({i})"),
            (kind, optional, default) => {
                return err(format!(
                    "{context}: unsupported arg combination {kind:?} optional={optional} default={default:?}"
                ));
            }
        };
        let _ = writeln!(body, "    let {var} = {expr};");
        names.push(var);
    }
    match variadic {
        Variadic::None => {}
        Variadic::Strings => {
            let start = args.len();
            let _ = writeln!(
                body,
                "    let rest = cx.arg_rest_dom_strings(call, {start})?;"
            );
            names.push("rest".to_owned());
        }
        Variadic::Raw => {
            let start = args.len();
            let _ = writeln!(
                body,
                "    let rest: Vec<JsValue> = call.args.get({start}..).map(<[JsValue]>::to_vec).unwrap_or_default();"
            );
            names.push("rest".to_owned());
        }
    }
    Ok(names)
}

fn emit_return(body: &mut String, ret: &RetKind, imp_call: &str) {
    match ret {
        RetKind::Undefined => {
            let _ = writeln!(body, "    {imp_call}?;\n    Ok(JsValue::Undefined)");
        }
        RetKind::DomString { nullable: false } => {
            let _ = writeln!(body, "    Ok(JsValue::String({imp_call}?))");
        }
        RetKind::DomString { nullable: true } => {
            let _ = writeln!(
                body,
                "    Ok(match {imp_call}? {{\n        Some(s) => JsValue::String(s),\n        None => JsValue::Null,\n    }})"
            );
        }
        RetKind::Bool => {
            let _ = writeln!(body, "    Ok(JsValue::Bool({imp_call}?))");
        }
        RetKind::Number => {
            let _ = writeln!(body, "    Ok(JsValue::Number({imp_call}?))");
        }
        RetKind::Node { nullable: false } => {
            let _ = writeln!(body, "    let ret = {imp_call}?;\n    cx.node_to_js(ret)");
        }
        RetKind::Node { nullable: true } => {
            let _ = writeln!(
                body,
                "    let ret = {imp_call}?;\n    cx.opt_node_to_js(ret)"
            );
        }
        RetKind::Raw => {
            let _ = writeln!(body, "    {imp_call}");
        }
    }
}

fn required_len(args: &[Arg]) -> usize {
    args.iter().take_while(|a| !a.optional).count()
}

fn emit_interface(
    interface: &Interface,
    glue: &mut String,
    registration: &mut String,
    handler_types: &mut BTreeSet<String>,
) -> Result<(), CodegenError> {
    let name = &interface.name;
    let iface_snake = snake(name);
    let unwrap = this_unwrap(name)?;
    let proto_var = format!("proto_{iface_snake}");
    let parent = match &interface.parent {
        Some(p) => format!("Some({p:?})"),
        None => "None".to_owned(),
    };
    let _ = writeln!(
        registration,
        "    let {proto_var} = cx.begin_interface({name:?}, {parent})?;"
    );

    let mut has_iterable = false;
    for ExposedMember {
        imp_module,
        member,
        exposure,
    } in &interface.members
    {
        let guard = exposure.guard_in(interface.exposure);
        if let Some(global) = guard {
            let _ = writeln!(registration, "    if global == GlobalKind::{global} {{");
        }
        match member {
            Member::Const { name: cname, value } => {
                let _ = writeln!(
                    registration,
                    "    cx.define_constant(&{proto_var}, {cname:?}, {value}f64)?;"
                );
            }
            Member::Iterable => has_iterable = true,
            Member::EventHandler { name: attr_name } => {
                let Some(event_type) = handler_event_type(attr_name) else {
                    return err(format!(
                        "event handler attribute `{attr_name}` must be named `on<type>`"
                    ));
                };
                // The list is the `on*` *content* attributes, which only a
                // document has.
                if exposure.window {
                    handler_types.insert(event_type.to_owned());
                }

                let attr_snake = snake(attr_name);
                let getter_fn = format!("gen_{iface_snake}_get_{attr_snake}");
                let setter_fn = format!("gen_{iface_snake}_set_{attr_snake}");
                // `this` is whatever the interface's unwrap yields — a `NodeId`
                // for element/document, an `EventTargetKey` for the Window — and
                // both convert into the registry's key, so one shape serves all.
                let _ = writeln!(
                    glue,
                    "fn {getter_fn}(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {{\n\
                    \x20   let this = cx.{unwrap}(&call.this)?;\n\
                    \x20   Ok(imp::event_handler(cx, this, {event_type:?}))\n\
                     }}\n"
                );
                let _ = writeln!(
                    glue,
                    "fn {setter_fn}(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {{\n\
                    \x20   let this = cx.{unwrap}(&call.this)?;\n\
                    \x20   let value = call.arg(0);\n\
                    \x20   imp::set_event_handler(cx, this, {event_type:?}, value);\n\
                    \x20   Ok(JsValue::Undefined)\n\
                     }}\n"
                );
                let _ = writeln!(
                    registration,
                    "    cx.define_accessor(&{proto_var}, {attr_name:?}, {getter_fn}, {setter_fn})?;"
                );
            }
            Member::Attribute {
                name: attr_name,
                readonly,
                stringifier,
                kind,
                setter_arg,
                ce_reactions,
            } => {
                let attr_snake = snake(attr_name);
                let getter_fn = format!("gen_{iface_snake}_get_{attr_snake}");
                let mut body = String::new();
                let _ = writeln!(
                    body,
                    "fn {getter_fn}(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {{"
                );
                let _ = writeln!(body, "    let this = cx.{unwrap}(&call.this)?;");
                let imp_call = format!("imp::{imp_module}::{}(cx, this)", rust_ident(&attr_snake));
                emit_return(&mut body, kind, &imp_call);
                let _ = writeln!(body, "}}\n");
                glue.push_str(&body);

                if *readonly {
                    let _ = writeln!(
                        registration,
                        "    cx.define_getter(&{proto_var}, {attr_name:?}, {getter_fn})?;"
                    );
                } else {
                    let setter_fn = format!("gen_{iface_snake}_set_{attr_snake}");
                    let arg = setter_arg
                        .as_ref()
                        .expect("non-readonly attribute has a setter arg");
                    let mut body = String::new();
                    let _ = writeln!(
                        body,
                        "fn {setter_fn}(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {{"
                    );
                    let _ = writeln!(body, "    let this = cx.{unwrap}(&call.this)?;");
                    let names = emit_args(
                        &mut body,
                        std::slice::from_ref(arg),
                        &Variadic::None,
                        &format!("{name}.{attr_name} setter"),
                    )?;
                    let imp_call = format!(
                        "imp::{imp_module}::set_{attr_snake}(cx, this, {})",
                        names.join(", ")
                    );
                    emit_return(&mut body, &RetKind::Undefined, &imp_call);
                    let _ = writeln!(body, "}}\n");
                    glue.push_str(&body);
                    // Only the setter is scoped: a getter enqueues no reactions.
                    let define = if *ce_reactions {
                        "define_accessor_ce"
                    } else {
                        "define_accessor"
                    };
                    let _ = writeln!(
                        registration,
                        "    cx.{define}(&{proto_var}, {attr_name:?}, {getter_fn}, {setter_fn})?;"
                    );
                }
                if *stringifier {
                    let _ = writeln!(
                        registration,
                        "    cx.define_method(&{proto_var}, \"toString\", 0, {getter_fn})?;"
                    );
                }
            }
            Member::Operation {
                name: op_name,
                args,
                variadic,
                ret,
                ce_reactions,
            } => {
                let op_snake = snake(op_name);
                let glue_fn = format!("gen_{iface_snake}_{op_snake}");
                let mut body = String::new();
                let _ = writeln!(
                    body,
                    "fn {glue_fn}(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {{"
                );
                let _ = writeln!(body, "    let this = cx.{unwrap}(&call.this)?;");
                let names = emit_args(&mut body, args, variadic, &format!("{name}.{op_name}"))?;
                let mut call_args = vec!["cx".to_owned(), "this".to_owned()];
                call_args.extend(names);
                let imp_call = format!(
                    "imp::{imp_module}::{}({})",
                    rust_ident(&op_snake),
                    call_args.join(", ")
                );
                emit_return(&mut body, ret, &imp_call);
                let _ = writeln!(body, "}}\n");
                glue.push_str(&body);
                let define = if *ce_reactions {
                    "define_method_ce"
                } else {
                    "define_method"
                };
                let _ = writeln!(
                    registration,
                    "    cx.{define}(&{proto_var}, {op_name:?}, {}, {glue_fn})?;",
                    required_len(args)
                );
            }
        }
        if guard.is_some() {
            registration.push_str("    }\n");
        }
    }

    if has_iterable {
        let _ = writeln!(registration, "    cx.install_iterable(&{proto_var})?;");
    }

    // `@@unscopables`: only the interface's *own* `[Unscopable]` members (its
    // mixins' included). An inheriting prototype reaches its parent's through
    // the prototype chain, which is the lookup `with` performs.
    if !interface.unscopables.is_empty() {
        let _ = writeln!(
            registration,
            "    cx.set_unscopables(&{proto_var}, &{:?})?;",
            interface.unscopables
        );
    }

    // Constructor.
    if interface.has_constructor {
        let args = interface.constructor.as_ref().expect("checked");
        let ctor_fn = format!("gen_{iface_snake}_constructor");
        let mut body = String::new();
        let _ = writeln!(
            body,
            "fn {ctor_fn}(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {{"
        );
        let names = emit_args(
            &mut body,
            args,
            &Variadic::None,
            &format!("{name} constructor"),
        )?;
        let mut call_args = vec!["cx".to_owned(), "call".to_owned()];
        call_args.extend(names);
        let _ = writeln!(
            body,
            "    imp::{iface_snake}::constructor({})",
            call_args.join(", ")
        );
        let _ = writeln!(body, "}}\n");
        glue.push_str(&body);
        let _ = writeln!(
            registration,
            "    cx.finish_interface({name:?}, &{proto_var}, CtorSpec::Native {{ length: {}, construct: {ctor_fn} }})?;",
            required_len(args)
        );
    } else {
        let _ = writeln!(
            registration,
            "    cx.finish_interface({name:?}, &{proto_var}, CtorSpec::Illegal)?;"
        );
    }

    // `[LegacyFactoryFunction=…]`. Registered after `finish_interface`, which
    // is what owns `proto.constructor`: a factory shares the prototype but
    // never claims it.
    for (factory, args) in &interface.legacy_factories {
        let factory_snake = snake(factory);
        let factory_fn = format!("gen_{factory_snake}_legacy_factory");
        let mut body = String::new();
        let _ = writeln!(
            body,
            "fn {factory_fn}(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {{"
        );
        let context = format!("{name} legacy factory {factory}");
        let names = emit_args(&mut body, args, &Variadic::None, &context)?;
        let mut call_args = vec!["cx".to_owned(), "call".to_owned()];
        call_args.extend(names);
        let _ = writeln!(
            body,
            "    imp::{iface_snake}::factory_{factory_snake}({})",
            call_args.join(", ")
        );
        let _ = writeln!(body, "}}\n");
        glue.push_str(&body);
        let _ = writeln!(
            registration,
            "    cx.define_legacy_factory({factory:?}, &{proto_var}, {}, {factory_fn})?;",
            required_len(args)
        );
    }
    registration.push('\n');
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snake_case_handles_caps_runs() {
        assert_eq!(snake("appendChild"), "append_child");
        assert_eq!(snake("createElementNS"), "create_element_ns");
        assert_eq!(snake("innerHTML"), "inner_html");
        assert_eq!(snake("URL"), "url");
        assert_eq!(snake("baseURI"), "base_uri");
        assert_eq!(snake("DOMTokenList"), "dom_token_list");
        assert_eq!(snake("HTMLCollection"), "html_collection");
        assert_eq!(snake("nodeType"), "node_type");
    }

    #[test]
    fn generates_from_the_checked_in_idl() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("webidl");
        let generated = generate(&dir).expect("codegen must succeed on checked-in IDL");
        assert!(generated.contains("fn register_interfaces"));
        assert!(generated.contains("gen_node_append_child"));
        assert!(generated.contains("gen_element_get_inner_html"));
        assert!(generated.contains("gen_event_constructor"));
        assert!(generated.contains("cx.define_constant(&proto_node, \"ELEMENT_NODE\", 1f64)"));
        // Mixin members register on the including interface but delegate to
        // the mixin's imp module.
        assert!(generated.contains(
            "cx.define_method(&proto_element, \"querySelector\", 1, gen_element_query_selector)"
        ));
        assert!(generated.contains("imp::parent_node::query_selector"));
        // Geometry: optional double constructor args default to 0, the mutable
        // subclass gets accessors while the base gets getters, and both unwrap
        // through the shared `RectData`.
        assert!(generated.contains("cx.arg_f64_or(call, 0, 0f64)?"));
        assert!(generated.contains("cx.define_getter(&proto_dom_rect_read_only, \"top\""));
        assert!(generated.contains("cx.define_accessor(&proto_dom_rect, \"x\""));
        // `toJSON` is declared on the read-only base and delegates to its imp
        // module (which re-exports the shared implementation).
        assert!(generated.contains("imp::dom_rect_read_only::to_json"));
    }

    /// Generates from one inline source.
    fn generate_idl(source: &str) -> Result<String, String> {
        generate_from(&[(PathBuf::from("test.webidl"), source.to_owned())])
            .map_err(|error| error.to_string())
    }

    /// The body of one of the generated registration functions.
    fn registration<'a>(generated: &'a str, function: &str) -> &'a str {
        let start = generated
            .find(&format!("fn {function}("))
            .unwrap_or_else(|| panic!("no `{function}` in the output"));
        let body = &generated[start..];
        &body[..body.find("\n}\n").expect("a function ends")]
    }

    #[test]
    fn an_interface_is_registered_where_it_is_exposed() {
        let generated = generate_idl(
            "[Exposed=(Window,Worker)] interface EventTarget {};\n\
             [Exposed=Window] interface Screen : EventTarget {};\n\
             interface History : EventTarget {};\n\
             [Exposed=Worker] interface WorkerGlobalScope : EventTarget {};\n",
        )
        .expect("valid IDL");
        let shared = registration(&generated, "register_shared");
        assert!(shared.contains("\"EventTarget\"") && !shared.contains("\"Screen\""));
        // No attribute means `Window` only.
        let window = registration(&generated, "register_window");
        assert!(window.contains("\"Screen\"") && window.contains("\"History\""));
        assert!(!window.contains("begin_interface(\"EventTarget\""));
        let worker = registration(&generated, "register_worker");
        assert!(worker.contains("\"WorkerGlobalScope\"") && !worker.contains("\"Screen\""));
    }

    #[test]
    fn a_member_may_exist_on_fewer_globals_than_its_interface() {
        let generated = generate_idl(
            "[Exposed=(Window,Worker)] interface Performance {\n\
             \x20 double now();\n\
             \x20 [Exposed=Window] readonly attribute double timing;\n\
             };\n",
        )
        .expect("valid IDL");
        let shared = registration(&generated, "register_shared");
        let (before, after) = shared
            .split_once("if global == GlobalKind::Window {")
            .expect("the member is guarded");
        assert!(before.contains("\"now\"") && !before.contains("\"timing\""));
        assert!(after.contains("\"timing\""));
    }

    /// A mixin's members exist where the interface that includes it does.
    #[test]
    fn mixin_members_follow_the_including_interface() {
        let generated = generate_idl(
            "interface mixin Body { readonly attribute boolean bodyUsed; };\n\
             [Exposed=(Window,Worker)] interface Response {};\n\
             Response includes Body;\n",
        )
        .expect("valid IDL");
        let shared = registration(&generated, "register_shared");
        assert!(shared.contains("\"bodyUsed\"") && !shared.contains("if global =="));
    }

    /// A mistake in `[Exposed]` stops the build: the alternative is an
    /// interface that silently does not exist, or exists where it should not.
    #[test]
    fn a_wrong_exposure_is_an_error() {
        for (idl, expected) in [
            (
                "[Exposed=Wndow] interface Screen {};",
                "unknown global `Wndow`",
            ),
            (
                "[Exposed=(Window,SharedWorker)] interface Screen {};",
                "unknown global `SharedWorker`",
            ),
            ("[Exposed] interface Screen {};", "names no global"),
            (
                "[Exposed=Window, Exposed=Worker] interface Screen {};",
                "more than one [Exposed]",
            ),
            (
                "interface Screen { [Exposed=Worker] readonly attribute double width; };",
                "Screen.width: [Exposed] names a global the interface does not exist on",
            ),
            (
                "interface EventTarget {};\n\
                 [Exposed=(Window,Worker)] interface Performance : EventTarget {};",
                "exists on a global its parent `EventTarget` does not",
            ),
            (
                "interface Screen {};\n\
                 [Exposed=Window] partial interface Screen { readonly attribute double width; };",
                "partial Screen: unsupported extended attribute `[Exposed]`",
            ),
            (
                "[Exposed=Window] interface mixin Body { readonly attribute boolean bodyUsed; };",
                "mixin Body: unsupported extended attribute `[Exposed]`",
            ),
        ] {
            let error = generate_idl(idl).expect_err(idl);
            assert!(error.contains(expected), "{idl}\n  gave: {error}");
        }
    }
}
