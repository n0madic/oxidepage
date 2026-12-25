//! Structured serialization (ADR-0049): how a value leaves one realm and comes
//! back in another.
//!
//! `clone.js` does the walking — it needs getters, internal slots and
//! object identity — and hands over text plus the byte blocks and platform
//! objects the text refers to by index. This module owns that result. It holds
//! no `JsValue`, so it may outlive the realm that produced it, sit in a queue
//! or a session history, and cross to another thread.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use oxidepage_js::{HostCall, HostFn, JsError, JsObject, JsScope, JsThrow, JsValue};

use crate::cx::BindCx;
use crate::filedata::BlobData;
use crate::state::HostData;

/// Evaluated by a realm the first time it clones something.
const CLONE_JS: &str = include_str!("clone.js");

/// A value serialized in one realm, to be rebuilt in any.
///
/// Shared behind an `Arc` rather than copied: a history entry, the `popstate`
/// that announces it and every world reading either all refer to one of these,
/// and its address is what tells two equal-looking values apart.
pub struct SerializedValue {
    /// JSON. The value itself unless `extras` is present, in which case some of
    /// its nodes are the markers `clone.js` documents.
    text: String,
    extras: Option<Extras>,
}

/// What the text names by index.
struct Extras {
    /// The contents of each `ArrayBuffer`.
    buffers: Vec<Vec<u8>>,
    /// The serializable platform objects.
    hosts: Vec<SerializedHost>,
}

/// A platform object HTML calls *serializable*.
enum SerializedHost {
    Blob(BlobData),
    FileList(Vec<BlobData>),
}

/// Serialized values go to other threads; a field that could not would have to
/// be caught here rather than at some distant `spawn`.
const _: () = {
    const fn assert_send<T: Send + Sync>() {}
    assert_send::<SerializedValue>();
};

impl std::fmt::Debug for SerializedValue {
    /// Sizes only: the contents are the page's data.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerializedValue")
            .field("text_len", &self.text.len())
            .finish_non_exhaustive()
    }
}

impl SerializedValue {
    /// About how much memory this holds that nobody else does. What it shares
    /// with a blob is [`Self::shared_len`].
    #[must_use]
    pub fn byte_len(&self) -> usize {
        let extras = self.extras.as_ref().map_or(0, |extras| {
            let buffers: usize = extras.buffers.iter().map(Vec::len).sum();
            buffers + std::mem::size_of_val(&*extras.hosts)
        });
        self.text.len() + extras
    }

    /// The bytes behind this value's blobs, which are somebody else's as well
    /// for as long as one of those blobs lives there: whole buffers, because
    /// the smallest slice keeps all of its buffer.
    #[must_use]
    pub fn shared_len(&self) -> usize {
        let Some(extras) = &self.extras else {
            return 0;
        };
        let buffers: HashMap<_, _> = extras
            .hosts
            .iter()
            .flat_map(SerializedHost::blobs)
            .map(|blob| (Arc::as_ptr(&blob.bytes), blob.bytes.len()))
            .collect();
        buffers.values().sum()
    }
}

impl SerializedHost {
    fn blobs(&self) -> &[BlobData] {
        match self {
            Self::Blob(blob) => std::slice::from_ref(blob),
            Self::FileList(files) => files,
        }
    }

    /// Snapshots `value`, or `None` when it is not a serializable platform
    /// object. The bytes of a blob are immutable, so they are shared.
    fn of(cx: &BindCx<'_>, value: &JsValue) -> Option<Self> {
        if let Some(blob) = cx.as_blob(value) {
            return Some(Self::Blob((*blob).clone()));
        }
        let files = cx.this_file_list(value).ok()?;
        Some(Self::FileList(
            files.iter().map(|file| (**file).clone()).collect(),
        ))
    }

    fn to_js(&self, cx: &BindCx<'_>) -> Result<JsValue, JsThrow> {
        match self {
            Self::Blob(blob) => cx.new_blob(Rc::new(blob.clone())),
            Self::FileList(files) => {
                let files = files.iter().map(|file| Rc::new(file.clone())).collect();
                cx.new_indexed("FileList", HostData::FileList(Rc::new(files)))
            }
        }
    }
}

/// A message that is ready to go. The buffers its sender transfers are copied
/// into it and still the sender's own: a message that is turned away must not
/// have cost anything.
#[must_use = "the transferred buffers are still the sender's"]
pub(crate) struct Posted {
    value: Arc<SerializedValue>,
    /// An array of the buffers to give up. None of them can refuse to be, as
    /// long as no script has run since.
    given: JsValue,
}

impl Posted {
    pub(crate) fn value(&self) -> &Arc<SerializedValue> {
        &self.value
    }

    /// Takes the transferred buffers from the sender.
    pub(crate) fn detach(self, cx: &BindCx<'_>) -> Result<Arc<SerializedValue>, JsThrow> {
        if let JsValue::Object(_) = &self.given {
            let detach = cx.with_js(|js| js.detach.clone())?;
            cx.scope
                .call(&detach, &JsValue::Undefined, &[self.given])
                .map_err(JsThrow::from)?;
        }
        Ok(self.value)
    }
}

impl BindCx<'_> {
    /// [`Self::serialize_transfer`] for a `postMessage` whose second argument
    /// is either the transfer list or a dictionary holding it.
    pub(crate) fn serialize_posted(
        &self,
        message: &JsValue,
        transfer_or_options: &JsValue,
    ) -> Result<Posted, JsThrow> {
        let transfer = if transfer_or_options.is_undefined() {
            JsValue::Undefined
        } else {
            let transfer_of = self.with_js(|js| js.transfer_of.clone())?;
            self.scope.call(
                &transfer_of,
                &JsValue::Undefined,
                std::slice::from_ref(transfer_or_options),
            )?
        };
        self.serialize_transfer(message, &transfer)
    }

    /// Serializes a value nothing is transferred with. Throws as
    /// [`Self::serialize_transfer`] does.
    pub(crate) fn serialize(&self, value: &JsValue) -> Result<Arc<SerializedValue>, JsThrow> {
        // Nothing listed, so nothing to detach.
        self.serialize_transfer(value, &JsValue::Undefined)
            .map(|posted| posted.value)
    }

    /// Serializes `value`, whose sender gives up the buffers `transfer` lists
    /// (`undefined` for none).
    ///
    /// Throws what HTML says: a `DataCloneError` for something that cannot be
    /// cloned or transferred, a `TypeError` for a `transfer` that is not a
    /// sequence of objects, or whatever a getter of the page's own threw.
    pub(crate) fn serialize_transfer(
        &self,
        value: &JsValue,
        transfer: &JsValue,
    ) -> Result<Posted, JsThrow> {
        let serialize = self.with_js(|js| js.serialize.clone())?;
        let parts = match self
            .scope
            .call(
                &serialize,
                &JsValue::Undefined,
                &[value.clone(), transfer.clone()],
            )
            .map_err(JsThrow::from)?
        {
            JsValue::String(text) => {
                return Ok(Posted {
                    value: Arc::new(SerializedValue { text, extras: None }),
                    given: JsValue::Undefined,
                });
            }
            JsValue::Object(parts) => parts,
            _ => return Err(JsThrow::Type("serialize: unexpected result".to_owned())),
        };
        let JsValue::String(text) = self.scope.array_get(&parts, 0).map_err(JsThrow::from)? else {
            return Err(JsThrow::Type("serialize: unexpected result".to_owned()));
        };
        let extras = match self.list(&parts, 1)? {
            None => None,
            Some(buffers) => Some(Extras {
                buffers: buffers
                    .iter()
                    .map(|buffer| self.scope.buffer_bytes(buffer).unwrap_or_default())
                    .collect(),
                hosts: self
                    .list(&parts, 2)?
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|host| SerializedHost::of(self, host))
                    .collect(),
            }),
        };
        Ok(Posted {
            value: Arc::new(SerializedValue { text, extras }),
            given: self.scope.array_get(&parts, 3).map_err(JsThrow::from)?,
        })
    }

    /// Rebuilds a serialized value in this realm: a new object every time.
    pub(crate) fn deserialize(&self, value: &SerializedValue) -> Result<JsValue, JsThrow> {
        let text = JsValue::String(value.text.clone());
        let Some(extras) = &value.extras else {
            let parse = self.with_js(|js| js.json_parse.clone())?;
            return self
                .scope
                .call(&parse, &JsValue::Undefined, &[text])
                .map_err(JsThrow::from);
        };
        let buffers = extras
            .buffers
            .iter()
            .map(|bytes| self.bytes_to_array_buffer(bytes))
            .collect::<Result<Vec<_>, _>>()?;
        let hosts = extras
            .hosts
            .iter()
            .map(|host| host.to_js(self))
            .collect::<Result<Vec<_>, _>>()?;
        let buffers = self.scope.new_array(&buffers).map_err(JsThrow::from)?;
        let hosts = self.scope.new_array(&hosts).map_err(JsThrow::from)?;
        let deserialize = self.with_js(|js| js.deserialize.clone())?;
        self.scope
            .call(
                &deserialize,
                &JsValue::Undefined,
                &[text, JsValue::Object(buffers), JsValue::Object(hosts)],
            )
            .map_err(JsThrow::from)
    }

    /// The items of the array at `index` of `parts`, unless that is `null`.
    fn list(&self, parts: &JsObject, index: usize) -> Result<Option<Vec<JsValue>>, JsThrow> {
        let JsValue::Object(array) = self.scope.array_get(parts, index).map_err(JsThrow::from)?
        else {
            return Ok(None);
        };
        let len = self.scope.array_length(&array).map_err(JsThrow::from)?;
        (0..len)
            .map(|i| self.scope.array_get(&array, i).map_err(JsThrow::from))
            .collect::<Result<_, _>>()
            .map(Some)
    }
}

/// The `native` argument of `bootstrap.js`: `clone.js` itself, and what its walk
/// cannot find out in JavaScript.
pub(crate) fn bootstrap_natives(scope: &dyn JsScope) -> Result<JsValue, JsError> {
    let natives = scope.new_object()?;
    // Straight to the engine, without the bookkeeping `cx::native` does after a
    // call that may have touched the DOM: this runs once per `Map`, `Date` or
    // buffer in a value being cloned.
    let class_id: HostFn = Rc::new(|scope: &dyn JsScope, call: HostCall| {
        Ok(JsValue::Number(f64::from(scope.class_id(&call.arg(0)))))
    });
    let load_cloner: HostFn = Rc::new(|scope: &dyn JsScope, _: HostCall| {
        scope
            .eval(CLONE_JS, crate::CLONE_NAME)
            .map_err(JsThrow::from)
    });
    let functions = [
        ("loadCloner", load_cloner),
        ("classId", class_id),
        (
            "isSerializable",
            crate::cx::native(|cx, call| {
                Ok(JsValue::Bool(
                    SerializedHost::of(cx, &call.arg(0)).is_some(),
                ))
            }),
        ),
        ("cloneHosts", crate::cx::native(clone_hosts)),
    ];
    for (name, function) in functions {
        let function = scope.new_function(name, 0, function)?;
        scope.set(&natives, name, &JsValue::Object(function))?;
    }
    Ok(JsValue::Object(natives))
}

/// `(hosts) => hosts`, each replaced by a fresh object over the same data: the
/// platform-object half of a `structuredClone`, which never leaves the realm.
fn clone_hosts(cx: &BindCx<'_>, call: &HostCall) -> Result<JsValue, JsThrow> {
    let JsValue::Object(hosts) = call.arg(0) else {
        return Err(JsThrow::Type("cloneHosts: not an array".to_owned()));
    };
    let len = cx.scope.array_length(&hosts).map_err(JsThrow::from)?;
    let mut clones = Vec::with_capacity(len);
    for i in 0..len {
        let host = cx.scope.array_get(&hosts, i).map_err(JsThrow::from)?;
        let Some(snapshot) = SerializedHost::of(cx, &host) else {
            return Err(JsThrow::Type("cloneHosts: not serializable".to_owned()));
        };
        clones.push(snapshot.to_js(cx)?);
    }
    cx.scope
        .new_array(&clones)
        .map(JsValue::Object)
        .map_err(JsThrow::from)
}
