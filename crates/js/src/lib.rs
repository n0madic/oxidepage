//! JavaScript engine abstraction (design doc §3.3, §5.3).
//!
//! All DOM bindings target the narrow [`JsEngine`] / [`JsRealm`] / [`JsScope`]
//! traits rather than a concrete engine, keeping a V8 backend viable behind a
//! feature flag later. The traits are deliberately minimal: host functions,
//! host objects with an opaque `(tag, data)` payload, exceptions, job-queue
//! pumping, interrupts, and memory limits — everything else (prototype
//! wiring, wrapper caches, WebIDL conversions) lives on the Rust side in the
//! `bindings` crate.
//!
//! Reentrancy model: engine APIs are only usable inside a *scope* (an entered
//! realm). Host callbacks receive the active scope as `&dyn JsScope`, so
//! nested engine calls made from inside a callback reuse the active engine
//! context instead of re-entering the realm (which would deadlock or panic
//! in most engines, QuickJS included).

pub mod error;
pub mod quickjs;
pub mod value;

use std::any::Any;
use std::rc::Rc;

pub use error::{JsError, JsThrow, StackFrame, parse_first_frame, parse_stack};
pub use quickjs::{
    CompiledScript, QuickJsEngine, QuickJsRealm, live_realms, live_runtimes, module_imports,
};
pub use value::{JsObject, JsValue};

/// A neutral ES module source the engine's module loader delegates to.
///
/// Engine-agnostic: the `page` crate implements it over the net stack, so the
/// `js` crate stays free of any HTTP dependency. `resolve` and `load` run
/// synchronously on the page thread (the implementation may block on the net
/// runtime; tokio workers deliver the bytes).
pub trait ModuleSource {
    /// Resolves `specifier` relative to the URL the importing module came from
    /// (`referrer`), returning the absolute module URL that keys the module.
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, String>;
    /// Loads the text of an already-resolved module URL. Asked for only if the
    /// realm has no module under that URL.
    fn load(&self, url: &str) -> Result<ModuleText, String>;
}

/// The text of an ES module.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ModuleText {
    pub source: String,
    /// Where it was found, which a redirect makes another URL than the one it
    /// was asked for with and is known by. What the module imports is relative
    /// to this one, and `import.meta.url` answers it.
    pub url: String,
}

/// The settled state of a JS `Promise`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PromiseState {
    Pending,
    Fulfilled,
    Rejected,
}

/// What the engine says of a rejected promise ([`JsRealm::set_rejection_tracker`]).
#[derive(Debug)]
pub struct Rejection {
    pub promise: JsValue,
    /// What it was rejected with.
    pub reason: JsValue,
    /// `false` when it was rejected with nothing to handle it, `true` when a
    /// handler has come for one that this was said of.
    pub is_handled: bool,
    /// The file name of the script that did either, innermost first. `None`
    /// when none was running: an `async` function that goes on after an `await`
    /// rejects its promise by itself.
    pub script: Option<String>,
    /// Whether the realm this is about is gone, and the one being told stands
    /// in for it.
    pub stands_in: bool,
}

/// The engine-neutral shape of a value.
///
/// Richer than `typeof`, because the *subtype* is what an inspector needs: a
/// value preview (and, later, CDP's `RemoteObject.subtype`) renders an array,
/// an `Error` and a plain object completely differently, and `typeof` calls
/// all three `"object"`. [`JsValue::Object`] likewise covers functions,
/// symbols and BigInts, none of which a preview may coerce to a string
/// blindly — `ToString` on a symbol throws.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ValueKind {
    Undefined,
    Null,
    Bool,
    Number,
    BigInt,
    String,
    Symbol,
    Function,
    Array,
    Error,
    Promise,
    /// Anything else with object identity, including proxies and host objects.
    Object,
}

/// A JavaScript engine backend, producing realms.
pub trait JsEngine: 'static {
    type Realm: JsRealm;
    fn new_realm(&self, opts: RealmOptions) -> Result<Self::Realm, JsError>;
}

/// Per-realm resource limits (design doc §8 "JS containment").
#[derive(Clone, Copy, Debug, Default)]
pub struct RealmOptions {
    /// Hard cap on the realm's heap, in bytes.
    pub memory_limit: Option<usize>,
    /// Native stack limit, in bytes. The backend takes a value over 16 MiB, like
    /// `0`, as no limit at all.
    pub max_stack_size: Option<usize>,
    /// GC trigger threshold, in bytes.
    pub gc_threshold: Option<usize>,
}

/// Arguments of a host-function invocation, already converted to
/// engine-neutral values.
pub struct HostCall {
    /// The `this` value (for constructors: the `new.target` function).
    pub this: JsValue,
    pub args: Vec<JsValue>,
}

impl HostCall {
    /// The nth argument, `undefined` when absent (WebIDL semantics).
    #[must_use]
    pub fn arg(&self, index: usize) -> JsValue {
        self.args.get(index).cloned().unwrap_or(JsValue::Undefined)
    }
}

/// A host function callable from JS. Errors become JS exceptions.
pub type HostFn = Rc<dyn Fn(&dyn JsScope, HostCall) -> Result<JsValue, JsThrow>>;

/// A property definition for [`JsScope::define_property`]
/// (WebIDL-style: methods and accessors are non-enumerable by default,
/// which is why plain `set` is not enough).
pub enum PropertyDef<'a> {
    Value {
        value: &'a JsValue,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    },
    Accessor {
        /// Must be a function value if present.
        getter: Option<&'a JsValue>,
        /// Must be a function value if present.
        setter: Option<&'a JsValue>,
        enumerable: bool,
        configurable: bool,
    },
}

/// An entered realm: the only way to touch JS values.
///
/// Object-safe so host callbacks can receive `&dyn JsScope` regardless of
/// the engine backend.
pub trait JsScope {
    /// Host state installed via [`JsRealm::set_state`] (the bindings'
    /// per-page state; callbacks retrieve it from the scope instead of
    /// capturing it, which keeps JS→Rust reference cycles impossible).
    fn state(&self) -> Option<Rc<dyn Any>>;

    /// The state of the realm whose code called the host function that this
    /// scope is for: another realm's when a window uses what it got from one
    /// it shares a runtime with. Called by a built-in function (`Reflect.apply`,
    /// `f.call`) it is the realm that one is of, which script can choose. So
    /// this may decide which of two objects to answer with, and never whether
    /// to answer.
    ///
    /// The same as [`JsScope::state`] in a scope that Rust entered, and `None`
    /// when the caller's realm is gone.
    fn caller_state(&self) -> Option<Rc<dyn Any>>;

    /// Whether the realm that the host function was made in is gone, and this
    /// scope is another's that stands in for it. What the function then does to
    /// its own realm, it would do to that other one.
    fn stands_in(&self) -> bool;

    /// `value` by a reference of this realm. Every reference keeps alive the
    /// realm it was made in, so one that is kept should be of its keeper's.
    fn own(&self, value: &JsValue) -> Result<JsValue, JsError>;

    /// Whether nothing of this runtime is running but what this scope does: no
    /// script, and no other scope.
    fn is_outermost(&self) -> bool;

    fn eval(&self, source: &str, filename: &str) -> Result<JsValue, JsError>;

    /// [`JsScope::eval`] of a script whose errors the page may not see, because
    /// it is another site's and never allowed that.
    ///
    /// Whatever it fails with, before or after it begins to run, is told to
    /// nobody but the caller: `Error.prepareStackTrace`, which the engine calls
    /// with every error it makes, is out of its sight meanwhile, and neither a
    /// getter nor a proxy is asked to describe the error. The error has no
    /// `value`. If the hook cannot be taken away, the script does not run.
    fn eval_muted(&self, source: &str, filename: &str) -> Result<JsValue, JsError>;

    /// Describes what script has thrown without showing it to anything that
    /// script has defined, for a caller that has yet to decide whether script
    /// may know of it. The error has no `value`.
    ///
    /// Script can still run, and the interrupt end it: the engine may fail on
    /// the way, and calls `Error.prepareStackTrace` with the error it makes of
    /// that. What was thrown is described as far as it could be read. Its stack
    /// is the engine's own record, never a `stack` property, and empty when there
    /// is none.
    fn describe_unseen(&self, thrown: &JsValue) -> JsError;

    /// Does what [`JsScope::eval`] of the source `script` was compiled from
    /// does, without parsing it.
    fn run(&self, script: &CompiledScript) -> Result<JsValue, JsError>;

    fn global(&self) -> JsObject;
    fn new_object(&self) -> Result<JsObject, JsError>;
    fn new_object_with_proto(&self, proto: Option<&JsObject>) -> Result<JsObject, JsError>;
    fn new_array(&self, items: &[JsValue]) -> Result<JsObject, JsError>;

    /// Creates an `ArrayBuffer` holding a copy of `bytes`.
    ///
    /// Direct, because the alternative is not: building one boxed `JsValue`
    /// per byte and a JS array of that length before converting is tens of
    /// megabytes of transient allocation for a 10 MB download.
    fn new_array_buffer(&self, bytes: &[u8]) -> Result<JsObject, JsError>;

    /// A copy of the bytes behind an `ArrayBuffer`, or behind the part of one
    /// a typed array looks at; `None` for anything else, which includes a
    /// `DataView` and a `SharedArrayBuffer`.
    ///
    /// Always a copy: the engine's own storage moves or dies the moment script
    /// runs again, so a borrow of it must not leave the backend. A detached
    /// buffer has no bytes and reads as empty.
    fn buffer_bytes(&self, value: &JsValue) -> Option<Vec<u8>>;

    /// The engine's own class number of an object, `0` for a primitive.
    ///
    /// Two objects share it exactly when they are the same *kind* of object
    /// underneath (both `Map`s, both proxies, both ordinary), whatever their
    /// prototypes say. The number itself means nothing: compare it with that
    /// of an object whose kind is known.
    fn class_id(&self, value: &JsValue) -> u32;

    /// Creates a host function with the given `name` and `length`.
    fn new_function(&self, name: &str, length: u32, f: HostFn) -> Result<JsObject, JsError>;

    /// Creates a constructor function whose `prototype` property is `proto`
    /// (and `proto.constructor` points back at it). When invoked with `new`,
    /// `f` receives the `new.target` function as `this` and must return an
    /// object; its prototype is fixed up for subclassing per spec.
    fn new_constructor(
        &self,
        name: &str,
        length: u32,
        proto: &JsObject,
        f: HostFn,
    ) -> Result<JsObject, JsError>;

    /// Creates a WebIDL `[LegacyFactoryFunction]` (`Image`, `Audio`, `Option`):
    /// a second constructor for an existing interface. Identical to
    /// [`JsScope::new_constructor`] except that `proto.constructor` is left
    /// alone — it must keep naming the interface object, not the factory.
    fn new_legacy_factory(
        &self,
        name: &str,
        length: u32,
        proto: &JsObject,
        f: HostFn,
    ) -> Result<JsObject, JsError>;

    /// Creates a host object carrying an opaque `(tag, data)` payload, with
    /// the given prototype. When the object is garbage-collected the payload
    /// is reported through [`JsRealm::take_finalized`].
    fn new_host_object(
        &self,
        proto: Option<&JsObject>,
        tag: u32,
        data: u64,
    ) -> Result<JsObject, JsError>;

    /// The `(tag, data)` payload of a host object, `None` for anything else.
    fn host_payload(&self, value: &JsValue) -> Option<(u32, u64)>;

    fn get(&self, obj: &JsObject, key: &str) -> Result<JsValue, JsError>;
    fn set(&self, obj: &JsObject, key: &str, value: &JsValue) -> Result<(), JsError>;
    fn define_property(
        &self,
        obj: &JsObject,
        key: &str,
        prop: PropertyDef<'_>,
    ) -> Result<(), JsError>;
    fn set_prototype(&self, obj: &JsObject, proto: Option<&JsObject>) -> Result<(), JsError>;

    /// Calls `function` with the given `this` and arguments.
    fn call(
        &self,
        function: &JsValue,
        this: &JsValue,
        args: &[JsValue],
    ) -> Result<JsValue, JsError>;

    fn is_function(&self, value: &JsValue) -> bool;
    fn is_array(&self, value: &JsValue) -> bool;
    /// The shape of `value` (see [`ValueKind`]).
    fn value_kind(&self, value: &JsValue) -> ValueKind;
    /// JS `===` (for object identity; primitives compare structurally).
    fn strict_equals(&self, a: &JsValue, b: &JsValue) -> bool;

    /// The object's own enumerable string-keyed properties, in property-order
    /// (integer-like keys ascending, then insertion order) — the keys
    /// `Object.keys` would return.
    ///
    /// Returns at most `limit` names plus the **total** count, so a caller
    /// that shows a bounded preview can report an honest truncation without
    /// paying one allocation per key of an object with millions of them.
    fn own_enumerable_keys(
        &self,
        obj: &JsObject,
        limit: usize,
    ) -> Result<(Vec<String>, usize), JsError>;

    /// The description of a `Symbol`, or `None` for any other value.
    ///
    /// Separate from [`JsScope::coerce_string`] on purpose: `ToString` on a
    /// symbol *throws*, so an inspector has no other way to name one.
    fn symbol_description(&self, value: &JsValue) -> Option<String>;

    /// The current JS call stack, innermost first, native frames dropped.
    ///
    /// Empty when no script is on the stack. Nothing is thrown and no pending
    /// exception is disturbed — this is for the non-throwing case
    /// (`console.trace`, a console call's source location).
    fn capture_stack(&self) -> Vec<StackFrame>;

    /// The innermost script frame of the current call stack, `None` when no
    /// script is on it. Cheaper than [`JsScope::capture_stack`] when that is
    /// all the caller keeps, which is the common case.
    fn capture_location(&self) -> Option<StackFrame>;

    /// JS `ToString` coercion.
    fn coerce_string(&self, value: &JsValue) -> Result<String, JsError>;
    /// JS `ToNumber` coercion.
    fn coerce_number(&self, value: &JsValue) -> Result<f64, JsError>;

    fn array_length(&self, array: &JsObject) -> Result<usize, JsError>;
    fn array_get(&self, array: &JsObject, index: usize) -> Result<JsValue, JsError>;

    /// Drains the engine job queue from inside the scope (microtask
    /// checkpoints that run while a scope is active) and returns what the jobs
    /// threw, in order. A job that throws does not stop the ones behind it.
    ///
    /// Structured, not rendered: a job that throws is reported to the embedder
    /// exactly like an uncaught script exception, so it needs the same stack.
    fn pump_jobs(&self) -> Vec<JsError>;

    /// Declares and evaluates an ES module with the given `url` (its
    /// `import.meta.url` and the base for resolving its static imports).
    /// Static imports resolve through the loader installed via
    /// [`JsRealm::set_module_loader`]. Returns the module's evaluation
    /// promise (inspect it with [`JsScope::promise_state`]).
    ///
    /// Each call is a module of its own, as an inline one is, though `url` may
    /// be the same.
    fn eval_module(&self, source: &str, url: &str) -> Result<JsValue, JsError>;

    /// Imports the module at the absolute `url`, as `import(url)` does: the one
    /// that the realm has under that URL already, or else the one its
    /// [`ModuleSource`] gives. So it is evaluated once, whoever asks first.
    ///
    /// Everything that can go wrong with the module rejects the promise that is
    /// returned. When it is the module's own fault, or that of one it imports,
    /// every import of it is rejected with the same exception.
    fn import_module(&self, url: &str) -> Result<JsValue, JsError>;

    /// The names that the functions on the stack were run under, innermost
    /// first: [`JsScope::eval`]'s `filename`, or a module's URL. Code out of
    /// `eval` and `new Function` goes by a name in angle brackets.
    fn scripts_on_stack(&self) -> Vec<String>;

    /// The settled state of `value` if it is a Promise, otherwise `None`.
    fn promise_state(&self, value: &JsValue) -> Option<PromiseState>;

    /// The rejection reason of an already-rejected promise, rendered like an
    /// uncaught exception (message plus stack when the reason is an `Error`).
    /// `None` unless `value` is a Promise in the `Rejected` state.
    ///
    /// The caller takes the reason over, so the promise counts as handled from
    /// here on and the rejection tracker is told so.
    fn promise_rejection(&self, value: &JsValue) -> Option<JsError>;
}

/// A JS realm (global environment + heap budget + job queue).
pub trait JsRealm: 'static {
    /// Enters the realm, providing scoped access to JS values.
    ///
    /// Scopes nest, those of realms that share a runtime included. The
    /// innermost one is the only one to use while it is open.
    fn with_scope<T>(&self, f: impl FnOnce(&dyn JsScope) -> T) -> T;

    /// Installs the host state returned by [`JsScope::state`].
    fn set_state(&self, state: Rc<dyn Any>);
    fn state(&self) -> Option<Rc<dyn Any>>;

    /// Installs the ES module loader. Modules evaluated via
    /// [`JsScope::eval_module`], and their static imports, resolve and load
    /// through `source`.
    fn set_module_loader(&self, source: Rc<dyn ModuleSource>);

    /// Whether the realm has got a module from its [`ModuleSource`] under
    /// `url`, and all that it imports, or knows that it is broken and always
    /// will be. If so, [`JsScope::import_module`] asks for no text.
    fn has_module(&self, url: &str) -> bool;

    /// Drains the engine job queue, like [`JsScope::pump_jobs`].
    fn pump_jobs(&self) -> Vec<JsError>;
    fn has_pending_jobs(&self) -> bool;

    /// Runs a full garbage collection cycle. Host-object finalizations it
    /// causes become visible through [`JsRealm::take_finalized`].
    ///
    /// This is also what frees the global objects of realms that are gone, once
    /// no script refers to them. It does so only when no scope of the runtime
    /// is open and no job is pending.
    fn run_gc(&self);

    /// How many realms of this runtime have gone since [`JsRealm::run_gc`]
    /// last looked which of them script still refers to. The rest are memory
    /// that nothing gives back by itself.
    fn unexamined_realms(&self) -> usize;

    /// Takes the `(tag, data)` payloads of host objects finalized since the
    /// last call (the bindings' pin bookkeeping consumes this).
    fn take_finalized(&self) -> Vec<(u32, u64)>;

    /// Installs an interrupt callback, polled during execution; returning
    /// `true` aborts the running script.
    fn set_interrupt(&self, callback: Option<Box<dyn FnMut() -> bool>>);

    /// Installs a promise-rejection tracker, which hears of the promises made in
    /// this realm.
    ///
    /// It is called in the middle of whatever settles or handles the promise,
    /// outside of any scope, and must do no more than take note.
    fn set_rejection_tracker(&self, callback: Option<Box<dyn Fn(Rejection)>>);

    fn set_memory_limit(&self, bytes: usize);

    /// Bytes currently allocated by the engine.
    fn memory_used(&self) -> i64;
}
