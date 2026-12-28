//! QuickJS-NG backend for the [`JsEngine`] traits, via `rquickjs`.
//!
//! Realms of one runtime ([`QuickJsRealm::new_sibling`]) share a [`Heap`]: the
//! objects, the job queue, the stack budget (ADR-0054). A realm with a heap to
//! itself is the ordinary case of that.
//!
//! Lifetime rules this module upholds:
//!
//! - `rquickjs::Context::with` cannot be entered twice on one runtime (its lock
//!   is a `RefCell`). [`JsRealm::with_scope`] therefore takes the lock only for
//!   the outermost scope of a heap; the ones inside it, a sibling's included,
//!   run under the lock that is already held ([`RealmInner::enter_nested`]).
//! - Every [`Persistent`] engine reference must be dropped before the
//!   [`Runtime`], or the engine aborts the process. The field order of
//!   `RealmInner` and `Heap` guarantees that for what they hold, and what is
//!   handed out holds the runtime itself ([`Held`]).
//! - Host functions capture only `Weak` references: a JS object that owned a
//!   realm of its own runtime would keep the runtime alive forever. The same
//!   goes for anything an embedder's [`HostFn`] captures.
//! - The engine keeps pointers to a context that it does not count, so a
//!   context is freed only when none can be left ([`Gone`]).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::rc::{Rc, Weak};

use rquickjs::class::{JsClass, Readable, Trace, Tracer};
use rquickjs::context::EvalOptions;
use rquickjs::context::intrinsic::{Eval, RegExpCompiler};
use rquickjs::function::{Constructor, Rest, This};
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::object::{Filter, Property};
use rquickjs::prelude::Coerced;
use rquickjs::{
    Array, ArrayBuffer, Atom, Context, Ctx, Exception, Function, JsLifetime, Module, Object,
    Persistent, Runtime, Type, Value, qjs,
};

use crate::error::{JsError, JsThrow, StackFrame, parse_stack};
use crate::value::{JsObject, JsValue, ObjectRef};
use crate::{
    HostCall, HostFn, JsEngine, JsRealm, JsScope, ModuleSource, ModuleText, PromiseState,
    PropertyDef, RealmOptions, Rejection, ValueKind,
};

/// The QuickJS-NG engine backend.
#[derive(Default)]
pub struct QuickJsEngine;

impl JsEngine for QuickJsEngine {
    type Realm = QuickJsRealm;

    fn new_realm(&self, opts: RealmOptions) -> Result<Self::Realm, JsError> {
        QuickJsRealm::new(opts)
    }
}

thread_local! {
    static LIVE_RUNTIMES: Cell<usize> = const { Cell::new(0) };
    static LIVE_REALMS: Cell<usize> = const { Cell::new(0) };
}

/// How many engine runtimes this thread has: one for every realm that is not a
/// sibling, and one for every realm that is gone while Rust still holds a value
/// of it. For tests, which find a forgotten value with it.
#[doc(hidden)]
#[must_use]
pub fn live_runtimes() -> usize {
    LIVE_RUNTIMES.get()
}

/// How many realms this thread has, with those that are gone while script still
/// refers to them, or may. For tests, which find a window that is never freed
/// with it.
#[doc(hidden)]
#[must_use]
pub fn live_realms() -> usize {
    LIVE_REALMS.get()
}

/// A runtime, counted for [`live_runtimes`].
struct CountedRuntime(Runtime);

impl CountedRuntime {
    fn new(rt: Runtime) -> Rc<Self> {
        LIVE_RUNTIMES.set(LIVE_RUNTIMES.get() + 1);
        Rc::new(Self(rt))
    }
}

impl std::ops::Deref for CountedRuntime {
    type Target = Runtime;

    fn deref(&self) -> &Runtime {
        &self.0
    }
}

impl Drop for CountedRuntime {
    fn drop(&mut self) {
        // The thread may be on its way out, with its locals gone.
        let _ = LIVE_RUNTIMES.try_with(|live| live.set(live.get() - 1));
    }
}

/// What a [`JsObject`] is made of. It holds the runtime, so that one an
/// embedder forgot costs the memory until it is dropped, and not the process.
struct Held {
    /// Above the runtime, which it must be dropped before.
    value: Persistent<Value<'static>>,
    _rt: Rc<CountedRuntime>,
}

impl ObjectRef for Held {
    fn is(&self, other: &JsObject) -> bool {
        other
            .downcast::<Self>()
            .is_some_and(|other| self.value == other.value)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Queue of `(tag, data)` payloads of garbage-collected host objects.
type FinalizedQueue = Rc<RefCell<Vec<(u32, u64)>>>;

/// Cached JS helper functions the scope implementation leans on for
/// operations rquickjs has no direct safe API for.
struct Helpers {
    define_property: Persistent<Function<'static>>,
    strict_equals: Persistent<Function<'static>>,
    /// `(ref) => value | undefined`, for a `WeakRef`.
    deref: Persistent<Function<'static>>,
    /// `(object, key) => value`: what a data property of the object's own is set
    /// to, `null` for one with accessors and `undefined` where there is none.
    /// Calls nothing that script has defined, unless `object` is a proxy.
    own_data: Persistent<Function<'static>>,
    /// `(error) => stack`, as the engine recorded it.
    stack_of: Persistent<Function<'static>>,
    /// `() => hook`: takes away `Error.prepareStackTrace`.
    mute_traces: Persistent<Function<'static>>,
    /// `(hook) => void`: gives it back, unless there is another by now.
    unmute_traces: Persistent<Function<'static>>,
    /// The realm's own `Promise.prototype`.
    promise_prototype: Persistent<Value<'static>>,
}

/// Runs in every realm before anything else does. Returns the parts of
/// [`Helpers`] in their order, and then `root` and `ref`, the halves of
/// [`Gone`].
///
/// The engine's `FinalizationRegistry` remembers the context it was made in
/// without counting it, and queues its jobs there. Script can cut every other
/// tie between the two, so the callback the engine is given is always a
/// function of that same realm: it holds the context, and dies with it.
///
/// The engine's setter of `Error.stackTraceLimit` never frees what it replaces,
/// and an object that is left in a runtime ends the process when the runtime is
/// freed. A number is not an object, so that is all the setter is ever given.
/// Script gets what it set back from here, and like in Chrome no frames for
/// anything but a number.
///
/// `own_data` is for an error that script must not learn of: a getter would be
/// handed the error itself. The descriptor loses its prototype before it is
/// read, because an accessor's has no `value`, and script can give one to
/// `Object.prototype`.
const PRELUDE: &str = r#"(() => {
    const {
        defineProperty, getOwnPropertyDescriptor, setPrototypeOf,
    } = Object;
    const { apply, construct } = Reflect;
    const { deref } = WeakRef.prototype;
    const Native = FinalizationRegistry;
    const { prototype } = Native;
    const NotCallable = TypeError;
    const Registry = function FinalizationRegistry(cleanupCallback) {
        if (new.target === undefined) throw new NotCallable("constructor requires 'new'");
        if (typeof cleanupCallback !== "function") throw new NotCallable("not a function");
        return construct(Native, [(held) => { apply(cleanupCallback, undefined, [held]); }], new.target);
    };
    defineProperty(Registry, "prototype", { value: prototype, writable: false });
    defineProperty(prototype, "constructor", { value: Registry });
    defineProperty(globalThis, "FinalizationRegistry", { value: Registry });
    const frames = getOwnPropertyDescriptor(Error, "stackTraceLimit");
    let limit = apply(frames.get, Error, []);
    const { get, set } = getOwnPropertyDescriptor({
        get stackTraceLimit() { return limit; },
        set stackTraceLimit(value) {
            limit = value;
            apply(frames.set, Error, [typeof value === "number" ? value : 0]);
        },
    }, "stackTraceLimit");
    defineProperty(Error, "stackTraceLimit", { get, set });
    const hook = getOwnPropertyDescriptor(Error, "prepareStackTrace");
    const stack = getOwnPropertyDescriptor(Error.prototype, "stack").get;
    const root = Function.prototype;
    return [
        defineProperty,
        (a, b) => a === b,
        (ref) => apply(deref, ref, []),
        (object, key) => {
            const found = getOwnPropertyDescriptor(object, key);
            return found === undefined ? undefined : setPrototypeOf(found, null).value ?? null;
        },
        (error) => apply(stack, error, []),
        () => {
            const muted = apply(hook.get, Error, []);
            apply(hook.set, Error, [undefined]);
            return muted;
        },
        (muted) => {
            if (apply(hook.get, Error, []) === undefined) apply(hook.set, Error, [muted]);
        },
        Promise.prototype,
        root,
        setPrototypeOf(new WeakRef(root), null),
    ];
})()"#;

/// What keeps the context of a realm alive after the realm itself has gone.
///
/// Script may still hold functions of that context, so it cannot simply be
/// freed; and the engine must not be left to free it whenever it likes, because
/// a queued job names its context without counting it (`JSJobEntry::ctx`).
/// Freed under a queued job, the context is read after it is gone.
///
/// So it is held here, and let go only by [`Heap::collect`], which runs while
/// no job is queued.
struct Gone {
    /// The context's own `Function.prototype`. The two hold each other for as
    /// long as either lives, whatever script does to the object.
    _root: Persistent<Value<'static>>,
    /// A `WeakRef` to it, which itself refers to nothing. (The reference to
    /// *it* holds a context, as every one that Rust has does.)
    weak: Persistent<Value<'static>>,
    _counted: CountedRealm,
}

/// A realm's context, counted for [`live_realms`].
struct CountedRealm;

impl CountedRealm {
    fn new() -> Self {
        LIVE_REALMS.set(LIVE_REALMS.get() + 1);
        Self
    }
}

impl Drop for CountedRealm {
    fn drop(&mut self) {
        let _ = LIVE_REALMS.try_with(|live| live.set(live.get() - 1));
    }
}

/// The part of the engine that every realm of one runtime shares: the objects,
/// the job queue, the stack budget and the finalization queue.
struct Heap {
    /// The contexts of realms that are gone, which script may still refer to.
    gone: RefCell<Vec<Gone>>,
    /// How many of them no collection has looked at.
    unexamined: Cell<usize>,
    /// Set while the engine must not be interrupted, whatever the embedder's
    /// callback says.
    uninterrupted: Rc<Cell<bool>>,
    /// Below `gone`, whose references must be dropped first.
    rt: Rc<CountedRuntime>,
    fin: FinalizedQueue,
    /// The engine's class id for host objects, once a realm has made one
    /// (`0`, which names no class, until then). See `as_host_object`.
    host_class: Cell<u32>,
    /// Whether the runtime has been told of [`SourceLoader`], and of the
    /// rejection tracker. Each serves every realm, and telling it takes the
    /// lock that a running scope holds, so it is done for the first one only.
    loads_modules: Cell<bool>,
    tracks_rejections: Cell<bool>,
    /// The realms whose scopes are on the stack, innermost last.
    entered: RefCell<Vec<Rc<RealmInner>>>,
    /// Oldest first. A realm that is gone is skipped, and forgotten when the
    /// next one is made.
    realms: RefCell<Vec<Weak<RealmInner>>>,
}

impl Heap {
    /// The live realm whose context is `ctx`.
    fn realm_of(&self, ctx: &Ctx<'_>) -> Option<Rc<RealmInner>> {
        let raw = ctx.as_raw();
        self.realms
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|realm| realm.context.as_raw() == raw)
    }

    /// The live realm that `promise` was made in, by the prototype it was made
    /// with: a promise is rejected in the realm of whoever does it, which can be
    /// another. Runs no script. Not looked for where there is only one realm.
    fn realm_of_promise<'js>(
        &self,
        ctx: &Ctx<'js>,
        promise: &Value<'js>,
    ) -> Option<Rc<RealmInner>> {
        let realms: Vec<_> = {
            let realms = self.realms.borrow();
            realms.iter().filter_map(Weak::upgrade).collect()
        };
        if realms.len() < 2 {
            return None;
        }
        let own: Vec<_> = realms
            .iter()
            .filter_map(|realm| {
                let own = realm.helpers.promise_prototype.clone().restore(ctx).ok()?;
                Some((own, realm))
            })
            .collect();
        with_prototypes(promise.as_object()?.clone()).find_map(|object| {
            let (_, realm) = own.iter().find(|(own, _)| own == object.as_value())?;
            Some(Rc::clone(realm))
        })
    }

    /// The realm that stands in for one that is gone: that of the caller, or
    /// the one whose scope is running when the caller's is gone too.
    fn stand_in(&self, caller: &Ctx<'_>) -> Option<Rc<RealmInner>> {
        self.realm_of(caller)
            .or_else(|| self.entered.borrow().last().cloned())
    }

    fn enter(&self, realm: &Rc<RealmInner>) -> Entered<'_> {
        let mut entered = self.entered.borrow_mut();
        if entered.is_empty() {
            anchor_stack(&realm.context);
        }
        entered.push(Rc::clone(realm));
        Entered(self)
    }

    fn is_entered(&self) -> bool {
        !self.entered.borrow().is_empty()
    }

    /// A full garbage collection, which also frees the contexts of gone realms
    /// that nothing refers to any more, if it may.
    ///
    /// It may when no job is queued and no scope is running. `realm` is any
    /// live realm of this heap.
    fn collect(&self, realm: &Rc<RealmInner>) {
        if self.is_entered() || self.rt.is_job_pending() || self.gone.borrow().is_empty() {
            self.rt.run_gc();
            return;
        }
        let gone = self.gone.take();
        self.unexamined.set(0);
        // Read through `realm`'s context, the weak references hold none of
        // those in question. Without its root either, a context that script
        // does not refer to is garbage.
        let weak = self.read_weak(realm, |ctx, _| {
            let rehomed = gone.into_iter().map(|gone| {
                let weak = rehome(ctx, gone.weak.restore(ctx)?);
                Ok((Persistent::save(ctx, weak), gone._counted))
            });
            rehomed.collect::<rquickjs::Result<Vec<_>>>()
        });
        self.rt.run_gc();
        // The others must be held again before script gets to run.
        let kept = self.read_weak(realm, |ctx, deref| {
            let mut kept = Vec::new();
            for (weak, _counted) in weak {
                let root: Value<'_> = deref.call((weak.clone().restore(ctx)?,))?;
                if !root.is_undefined() {
                    let _root = Persistent::save(ctx, rehome(ctx, root));
                    kept.push(Gone {
                        _root,
                        weak,
                        _counted,
                    });
                }
            }
            Ok(kept)
        });
        *self.gone.borrow_mut() = kept;
    }

    /// Runs `f`, which must not call script, out of reach of the interrupt.
    fn without_interrupt<T>(&self, f: impl FnOnce() -> T) -> T {
        let outer = self.uninterrupted.replace(true);
        let result = f();
        self.uninterrupted.set(outer);
        result
    }

    /// Runs `f` with `realm`'s context and its function that reads a weak
    /// reference. That allocates nothing and runs no script, so all that could
    /// stop it is the interrupt.
    fn read_weak<T>(
        &self,
        realm: &Rc<RealmInner>,
        f: impl for<'js> FnOnce(&Ctx<'js>, Function<'js>) -> rquickjs::Result<T>,
    ) -> T {
        let read = self.without_interrupt(|| {
            let _entered = self.enter(realm);
            realm
                .context
                .with(|ctx| f(&ctx, realm.helpers.deref.clone().restore(&ctx)?))
        });
        // Going on without knowing which contexts are alive is not an option.
        read.expect("a weak reference can always be read")
    }
}

/// `object` and what it inherits from, as far as script need not be asked: a
/// proxy ends it, for both a look at one and the step past it call its handler.
fn with_prototypes<'js>(object: Object<'js>) -> impl Iterator<Item = Object<'js>> {
    /// Deeper than any class hierarchy, and an end to a chain made to have none.
    const MAX_DEPTH: usize = 100;
    let plain = |object: &Object<'js>| !object.is_proxy();
    std::iter::successors(Some(object).filter(plain), move |object| {
        object.get_prototype().filter(plain)
    })
    .take(MAX_DEPTH)
}

/// `value` as one of `ctx`, whichever realm of the runtime it came from. A
/// reference that Rust has holds the context it was made with, so one that is
/// kept should be of the realm that keeps it.
#[allow(unsafe_code)]
fn rehome<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Value<'js> {
    if value.ctx().as_raw() == ctx.as_raw() {
        return value;
    }
    // SAFETY: a value belongs to the runtime, which both contexts share.
    // `from_raw` takes over the reference made for it here.
    unsafe {
        let raw = qjs::JS_DupValue(ctx.as_raw().as_ptr(), value.as_raw());
        Value::from_raw(ctx.clone(), raw)
    }
}

/// Clears the entry even if the scope unwinds.
struct Entered<'a>(&'a Heap);

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        let left = self.0.entered.borrow_mut().pop();
        // Outside the borrow: it may be the last reference to the realm.
        drop(left);
    }
}

/// Re-anchors a runtime's native-stack budget at the current stack depth.
///
/// QuickJS records a runtime's stack ceiling **once, in `JS_NewRuntime`**, and
/// rquickjs's own `RawRuntime::update_stack_top` compiles to nothing without
/// the `parallel` feature — so `Context::with`'s call to it is a no-op for us.
/// A realm therefore measures `max_stack_size` from wherever its runtime
/// happened to be *created*, giving one created deep in the page thread's stack
/// an effective budget of `max_stack_size + (creation_depth - entry_depth)`:
/// unbounded, and anchored to the wrong frame. A world is routinely created
/// deep (inside an embedder job, or from another world's host callback), so
/// this is load-bearing rather than theoretical — measured at 1.53x the
/// intended budget for a realm created 512 KiB down.
///
/// Done where the outermost scope of a heap is entered, which makes the budget
/// exactly `max_stack_size` from there: that is what lets N nested runtimes be
/// bounded against one thread stack. The scopes inside it share the budget, a
/// sibling's too, or two realms calling each other would get a new one with
/// every call. Nothing needs restoring on exit.
#[allow(unsafe_code)]
fn anchor_stack(context: &Context) {
    // SAFETY: `get_runtime_ptr` returns the context's live runtime, which the
    // context keeps alive for the call.
    unsafe { qjs::JS_UpdateStackTop(context.get_runtime_ptr()) }
}

type RejectionTracker = Rc<dyn Fn(Rejection)>;

struct RealmInner {
    // Drop order matters: `state`, `helpers`, `kept` and `broken_modules` hold
    // `Persistent` references and must drop before `context` and `heap`.
    state: RefCell<Option<Rc<dyn Any>>>,
    helpers: Helpers,
    /// Passed on to the heap when the realm goes.
    kept: Cell<Option<Gone>>,
    modules: RefCell<Option<Rc<dyn ModuleSource>>>,
    /// Where each module that `modules` has given was found, under the URL it
    /// was asked for with, which is its name in the context.
    module_urls: RefCell<HashMap<String, String>>,
    /// Those of them that got all they import.
    whole_modules: RefCell<HashSet<String>>,
    /// Those that are being declared: one that `import` named, or script, and
    /// all that were asked for on its behalf.
    declaring: RefCell<Vec<String>>,
    /// What is wrong with those that can never be declared: they do not parse,
    /// or name an import that names nothing.
    broken_modules: RefCell<HashMap<String, Persistent<Value<'static>>>>,
    /// The texts of those that import one of these, directly or not. They are
    /// declared anew each time, because which of the errors in a graph is the
    /// one to be reported depends on the module it is entered at.
    unlinked_modules: RefCell<HashMap<String, ModuleText>>,
    rejections: RefCell<Option<RejectionTracker>>,
    context: Context,
    heap: Rc<Heap>,
}

impl Drop for RealmInner {
    fn drop(&mut self) {
        // Before the context is let go of below.
        self.heap.gone.borrow_mut().extend(self.kept.take());
        self.heap.unexamined.set(self.heap.unexamined.get() + 1);
    }
}

impl RealmInner {
    /// This realm's context, for as long as the runtime stays entered.
    ///
    /// # Safety
    ///
    /// A scope of this runtime must be on the stack for all of `'js`: that is
    /// what holds the lock the engine is used under.
    #[allow(unsafe_code)]
    unsafe fn enter_nested<'js>(&self) -> Ctx<'js> {
        assert!(self.heap.is_entered(), "the runtime is not entered");
        // SAFETY: the context is alive, as `self` owns it, and the caller
        // vouches for the lock.
        unsafe { Ctx::from_raw(self.context.as_raw()) }
    }

    /// Whether `error` is what is wrong with one of the `broken_modules`.
    fn is_known_fault<'js>(&self, ctx: &Ctx<'js>, error: &Value<'js>) -> bool {
        self.broken_modules.borrow().values().any(|known| {
            let known = known.clone().restore(ctx);
            known.is_ok_and(|known| known == *error)
        })
    }

    /// Whether a module that was not declared because of `error` does not parse.
    /// It could also be that there was no stack or memory left for it.
    fn is_syntax_error<'js>(self: &Rc<Self>, ctx: &Ctx<'js>, error: &Value<'js>) -> bool {
        let scope = QuickScope {
            ctx: ctx.clone(),
            inner: Rc::clone(self),
            caller: None,
            stands_in: false,
        };
        error
            .as_object()
            .is_some_and(|error| scope.text_of(error, "name").as_deref() == Some("SyntaxError"))
    }

    /// Has every later import of the module `name` fail with `error` itself, as
    /// HTML has it.
    fn remember_broken<'js>(&self, ctx: &Ctx<'js>, name: &str, error: &Value<'js>) {
        let error = Persistent::save(ctx, rehome(ctx, error.clone()));
        let mut broken = self.broken_modules.borrow_mut();
        broken.entry(name.to_owned()).or_insert(error);
    }

    /// Engine value → neutral value, by a reference of `ctx`.
    fn keep<'js>(&self, ctx: &Ctx<'js>, value: Value<'js>) -> JsValue {
        if value.is_undefined() {
            JsValue::Undefined
        } else if value.is_null() {
            JsValue::Null
        } else if let Some(b) = value.as_bool() {
            JsValue::Bool(b)
        } else if let Some(n) = value.as_number() {
            JsValue::Number(n)
        } else if let Some(s) = value.as_string() {
            JsValue::String(string_to_lossy(s))
        } else {
            self.keep_ref(ctx, value)
        }
    }

    /// The same for a value that is known to be no primitive.
    fn keep_ref<'js>(&self, ctx: &Ctx<'js>, value: Value<'js>) -> JsValue {
        JsValue::Object(self.hold(ctx, rehome(ctx, value)))
    }

    fn hold<'js>(&self, ctx: &Ctx<'js>, value: Value<'js>) -> JsObject {
        JsObject::new(Rc::new(Held {
            value: Persistent::save(ctx, value),
            _rt: Rc::clone(&self.heap.rt),
        }))
    }
}

/// The file name of the innermost script on the stack. `None` when none is, as
/// in a promise job that the engine runs itself.
fn running_script(ctx: &Ctx<'_>) -> Option<String> {
    scripts_on_stack(ctx).next()
}

/// The file names of the functions on the stack, innermost first.
fn scripts_on_stack(ctx: &Ctx<'_>) -> impl Iterator<Item = String> {
    /// How far to look past the engine's own functions, which have no name to
    /// give: script calls them, and they do not call each other for long.
    const MAX_LEVELS: isize = 8;
    (0..MAX_LEVELS)
        .filter_map(|level| ctx.script_or_module_name(level))
        .filter_map(|name| name.to_string().ok())
}

/// A QuickJS realm.
pub struct QuickJsRealm {
    inner: Rc<RealmInner>,
}

/// A classic script compiled to the engine's bytecode, for [`JsScope::run`] to
/// run in any realm on any thread of this process (ADR-0051).
///
/// The engine checks nothing about the bytecode it is given: running bytes that
/// it did not write itself is running native code. So a script only ever comes
/// out of [`CompiledScript::compile`], and there is no way to make one from
/// bytes or to get the bytes out.
pub struct CompiledScript {
    code: Box<[u8]>,
}

impl CompiledScript {
    /// Compiles `source` without running it.
    ///
    /// This happens in a runtime of its own, which has no memory limit. The
    /// engine does not notice when its bytecode writer runs out of memory: what
    /// it returns then has a hole in it and a checksum that matches. A realm
    /// with a limit could therefore leave broken code to every later one.
    #[allow(unsafe_code)]
    pub fn compile(source: &str, filename: &str) -> Result<Self, JsError> {
        let c_string = |text: &str| CString::new(text).map_err(|e| JsError::Engine(e.to_string()));
        let (text, name) = (c_string(source)?, c_string(filename)?);
        let realm = QuickJsRealm::new(RealmOptions::default())?;
        realm.inner.context.with(|ctx| {
            let raw = ctx.as_raw().as_ptr();
            // SAFETY: `text` and `name` end in a NUL, and `text` holds as many
            // bytes before it as it is said to. The flags are those of a sloppy
            // global script, as in `eval`, and make the call return the compiled
            // function without running it. That is an owned reference, which
            // `Value::from_raw` takes over.
            let function = unsafe {
                let flags = qjs::JS_EVAL_TYPE_GLOBAL | qjs::JS_EVAL_FLAG_COMPILE_ONLY;
                let function = qjs::JS_Eval(
                    raw,
                    text.as_ptr(),
                    text.count_bytes() as qjs::size_t,
                    name.as_ptr(),
                    flags as i32,
                );
                if qjs::JS_IsException(function) {
                    let (_, message, stack) = split_exception(&ctx.catch());
                    let at = stack.first().map_or(0, |frame| frame.line);
                    return Err(JsError::Engine(format!(
                        "cannot compile {filename}:{at}: {message}"
                    )));
                }
                Value::from_raw(ctx.clone(), function)
            };
            let mut len: qjs::size_t = 0;
            // SAFETY: `function` is alive and belongs to this context. What
            // comes back is null or `len` bytes that are ours to free.
            let code = unsafe {
                // Without the text of the functions, which is most of the bytes
                // and of the time it takes to load them. Script that prints one
                // is told `[native code]`, as of any function of a browser.
                let flags = qjs::JS_WRITE_OBJ_BYTECODE | qjs::JS_WRITE_OBJ_STRIP_SOURCE;
                let bytes = qjs::JS_WriteObject(raw, &mut len, function.as_raw(), flags as i32);
                if bytes.is_null() {
                    return Err(JsError::Engine(rquickjs::Error::Allocation.to_string()));
                }
                let code = std::slice::from_raw_parts(bytes, len as usize).into();
                qjs::js_free(raw, bytes.cast());
                code
            };
            Ok(Self { code })
        })
    }
}

fn apply_limits(rt: &Runtime, limits: RealmOptions) {
    if let Some(limit) = limits.memory_limit {
        rt.set_memory_limit(limit);
    }
    if let Some(size) = limits.max_stack_size {
        rt.set_max_stack_size(size);
    }
    if let Some(threshold) = limits.gc_threshold {
        rt.set_gc_threshold(threshold);
    }
}

impl QuickJsRealm {
    fn new(opts: RealmOptions) -> Result<Self, JsError> {
        let rt = Runtime::new().map_err(|e| JsError::Engine(e.to_string()))?;
        apply_limits(&rt, opts);
        let context = Context::full(&rt).map_err(|e| JsError::Engine(e.to_string()))?;
        let (helpers, kept) = context.with(|ctx| run_prelude(&ctx))?;
        let heap = Rc::new(Heap {
            gone: RefCell::new(Vec::new()),
            unexamined: Cell::new(0),
            uninterrupted: Rc::new(Cell::new(false)),
            rt: CountedRuntime::new(rt),
            fin: Rc::new(RefCell::new(Vec::new())),
            host_class: Cell::new(0),
            loads_modules: Cell::new(false),
            tracks_rejections: Cell::new(false),
            entered: RefCell::new(Vec::new()),
            realms: RefCell::new(Vec::new()),
        });
        Ok(Self::register(context, heap, helpers, kept))
    }

    fn register(context: Context, heap: Rc<Heap>, helpers: Helpers, kept: Gone) -> Self {
        let inner = Rc::new(RealmInner {
            state: RefCell::new(None),
            helpers,
            kept: Cell::new(Some(kept)),
            modules: RefCell::new(None),
            module_urls: RefCell::new(HashMap::new()),
            whole_modules: RefCell::new(HashSet::new()),
            declaring: RefCell::new(Vec::new()),
            broken_modules: RefCell::new(HashMap::new()),
            unlinked_modules: RefCell::new(HashMap::new()),
            rejections: RefCell::new(None),
            context,
            heap: Rc::clone(&heap),
        });
        let mut realms = heap.realms.borrow_mut();
        realms.retain(|realm| realm.strong_count() > 0);
        realms.push(Rc::downgrade(&inner));
        drop(realms);
        Self { inner }
    }

    /// Another realm on this one's runtime: a global object and intrinsics of
    /// its own, whose values this realm can use directly.
    ///
    /// The two are equals, and either may go first. They share the limits this
    /// realm was made with, the job queue and [`JsRealm::take_finalized`]. It
    /// may be called while a scope of either is running.
    ///
    /// Nothing that a value of this runtime owns — what a [`HostFn`] captures,
    /// above all — may own a realm of the same runtime, or neither is ever
    /// freed.
    #[allow(unsafe_code)]
    pub fn new_sibling(&self) -> Result<Self, JsError> {
        let heap = Rc::clone(&self.inner.heap);
        let nested = heap.is_entered();
        // The new context runs the prelude under this realm's name: until it
        // is done, the new realm does not exist.
        let _entered = heap.enter(&self.inner);
        // SAFETY: the runtime is alive, and this is the thread it lives on.
        // `Context::full` would do the same under the runtime's lock, which the
        // scope that is asking for the realm may already hold. The new context
        // has the one reference that `Context::from_raw` takes over.
        let context = unsafe {
            let raw = qjs::JS_NewContext(self.inner.context.get_runtime_ptr());
            let raw = std::ptr::NonNull::new(raw)
                .ok_or_else(|| JsError::Engine(rquickjs::Error::Allocation.to_string()))?;
            Context::from_raw(raw, heap.rt.0.clone())
        };
        let (helpers, kept) = if nested {
            // SAFETY: the context is alive, and a scope of this runtime is on
            // the stack below this call, holding the lock.
            run_prelude(&unsafe { Ctx::from_raw(context.as_raw()) })?
        } else {
            context.with(|ctx| run_prelude(&ctx))?
        };
        Ok(Self::register(context, Rc::clone(&heap), helpers, kept))
    }
}

fn run_prelude(ctx: &Ctx<'_>) -> Result<(Helpers, Gone), JsError> {
    let mut opts = EvalOptions::default();
    opts.filename = Some("<prelude>".to_owned());
    let parts = ctx
        .eval_with_options::<Array<'_>, _>(PRELUDE, opts)
        .map_err(|e| match e {
            rquickjs::Error::Exception => {
                let (_, message, _) = split_exception(&ctx.catch());
                JsError::Engine(format!("cannot set up a realm: {message}"))
            }
            e => JsError::Engine(e.to_string()),
        })?;
    let value = |index| {
        parts
            .get::<Value<'_>>(index)
            .map(|value| Persistent::save(ctx, value))
            .map_err(|e| JsError::Engine(e.to_string()))
    };
    let function = |index| {
        parts
            .get::<Function<'_>>(index)
            .map(|function| Persistent::save(ctx, function))
            .map_err(|e| JsError::Engine(e.to_string()))
    };
    Ok((
        Helpers {
            define_property: function(0)?,
            strict_equals: function(1)?,
            deref: function(2)?,
            own_data: function(3)?,
            stack_of: function(4)?,
            mute_traces: function(5)?,
            unmute_traces: function(6)?,
            promise_prototype: value(7)?,
        },
        Gone {
            _root: value(8)?,
            weak: value(9)?,
            _counted: CountedRealm::new(),
        },
    ))
}

impl JsRealm for QuickJsRealm {
    #[allow(unsafe_code)]
    fn with_scope<T>(&self, f: impl FnOnce(&dyn JsScope) -> T) -> T {
        let nested = self.inner.heap.is_entered();
        let _entered = self.inner.heap.enter(&self.inner);
        if nested {
            // SAFETY: a scope of this runtime is on the stack below this call,
            // and `f` cannot keep anything of the scope it is given.
            let ctx = unsafe { self.inner.enter_nested() };
            return f(&QuickScope {
                ctx,
                inner: Rc::clone(&self.inner),
                caller: None,
                stands_in: false,
            });
        }
        self.inner.context.with(|ctx| {
            f(&QuickScope {
                ctx,
                inner: Rc::clone(&self.inner),
                caller: None,
                stands_in: false,
            })
        })
    }

    fn set_state(&self, state: Rc<dyn Any>) {
        *self.inner.state.borrow_mut() = Some(state);
    }

    fn state(&self) -> Option<Rc<dyn Any>> {
        self.inner.state.borrow().clone()
    }

    fn set_module_loader(&self, source: Rc<dyn ModuleSource>) {
        *self.inner.modules.borrow_mut() = Some(source);
        if self.inner.heap.loads_modules.replace(true) {
            return;
        }
        let heap = Rc::downgrade(&self.inner.heap);
        self.inner
            .heap
            .rt
            .set_loader(SourceResolver(heap.clone()), SourceLoader(heap));
    }

    fn has_module(&self, url: &str) -> bool {
        self.inner.whole_modules.borrow().contains(url)
            || self.inner.broken_modules.borrow().contains_key(url)
            || self.inner.unlinked_modules.borrow().contains_key(url)
    }

    fn pump_jobs(&self) -> Vec<JsError> {
        self.with_scope(|scope| scope.pump_jobs())
    }

    fn has_pending_jobs(&self) -> bool {
        self.inner.heap.rt.is_job_pending()
    }

    fn run_gc(&self) {
        self.inner.heap.collect(&self.inner);
    }

    fn unexamined_realms(&self) -> usize {
        self.inner.heap.unexamined.get()
    }

    fn take_finalized(&self) -> Vec<(u32, u64)> {
        std::mem::take(&mut *self.inner.heap.fin.borrow_mut())
    }

    fn set_interrupt(&self, callback: Option<Box<dyn FnMut() -> bool>>) {
        let uninterrupted = Rc::clone(&self.inner.heap.uninterrupted);
        self.inner.heap.rt.set_interrupt_handler(callback.map(
            |mut callback| -> Box<dyn FnMut() -> bool> {
                Box::new(move || !uninterrupted.get() && callback())
            },
        ));
    }

    fn set_rejection_tracker(&self, callback: Option<Box<dyn Fn(Rejection)>>) {
        *self.inner.rejections.borrow_mut() = callback.map(Rc::from);
        if self.inner.heap.tracks_rejections.replace(true) {
            return;
        }
        let heap = Rc::downgrade(&self.inner.heap);
        self.inner
            .heap
            .rt
            .set_host_promise_rejection_tracker(Some(Box::new(
                move |ctx, promise, reason, is_handled| {
                    let Some(heap) = heap.upgrade() else { return };
                    let own = heap
                        .realm_of_promise(&ctx, &promise)
                        .or_else(|| heap.realm_of(&ctx));
                    let stands_in = own.is_none();
                    let Some(realm) = own.or_else(|| heap.stand_in(&ctx)) else {
                        return;
                    };
                    let Some(callback) = realm.rejections.borrow().clone() else {
                        return;
                    };
                    callback(Rejection {
                        promise: realm.keep(&ctx, promise),
                        reason: realm.keep(&ctx, reason),
                        is_handled,
                        script: running_script(&ctx),
                        stands_in,
                    });
                },
            )));
    }

    fn set_memory_limit(&self, bytes: usize) {
        self.inner.heap.rt.set_memory_limit(bytes);
    }

    fn memory_used(&self) -> i64 {
        self.inner.heap.rt.memory_usage().memory_used_size
    }
}

/// The per-instance payload of every DOM/host object exposed to JS.
///
/// One native class serves all host interfaces; per-interface behavior
/// (prototype chains, brand checks) is layered on top by the bindings via
/// the `(tag, data)` payload.
struct HostObject {
    tag: u32,
    data: u64,
    fin: FinalizedQueue,
}

impl Drop for HostObject {
    fn drop(&mut self) {
        self.fin.borrow_mut().push((self.tag, self.data));
    }
}

impl<'js> Trace<'js> for HostObject {
    fn trace<'a>(&self, _tracer: Tracer<'a, 'js>) {}
}

// SAFETY: `HostObject` owns no lifetime-bound engine references, so changing
// the realm lifetime parameter is a no-op.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for HostObject {
    type Changed<'to> = HostObject;
}

impl<'js> JsClass<'js> for HostObject {
    const NAME: &'static str = "HostObject";
    type Mutable = Readable;

    fn prototype(_ctx: &Ctx<'js>) -> rquickjs::Result<Option<Object<'js>>> {
        Ok(None)
    }

    fn constructor(_ctx: &Ctx<'js>) -> rquickjs::Result<Option<Constructor<'js>>> {
        Ok(None)
    }
}

/// An entered QuickJS realm.
pub struct QuickScope<'js> {
    ctx: Ctx<'js>,
    inner: Rc<RealmInner>,
    /// The context a host function was called from, if this scope is for one.
    caller: Option<Ctx<'js>>,
    /// Whether that function is of a realm that is gone, and not of `inner`.
    stands_in: bool,
}

/// The engine's class id of `value`, or `0` for anything but an object.
#[allow(unsafe_code)]
fn raw_class_id(value: &Value<'_>) -> u32 {
    // SAFETY: reads one field of a live value and runs no script.
    unsafe { qjs::JS_GetClassID(value.as_raw()) }
}

/// Converts a JS string to Rust, replacing every unpaired surrogate with
/// U+FFFD (the WHATWG "convert to a scalar value string" operation). QuickJS
/// keeps lone surrogates internally, so a direct UTF-8 conversion fails on
/// them — the previous `unwrap_or_default()` then dropped the *entire* string
/// rather than just the offending code unit.
#[allow(unsafe_code)]
fn string_to_lossy(s: &rquickjs::String<'_>) -> String {
    // Fast path: strings without lone surrogates convert directly.
    if let Ok(text) = s.to_string() {
        return text;
    }
    // Slow path: read the raw UTF-16 code units and decode them, mapping each
    // unpaired surrogate to U+FFFD.
    unsafe {
        let ctx = s.ctx().as_raw().as_ptr();
        let mut len: qjs::size_t = 0;
        let ptr = qjs::JS_ToCStringLenUTF16(ctx, &mut len, s.as_value().as_raw());
        if ptr.is_null() {
            return String::new();
        }
        let units = std::slice::from_raw_parts(ptr, len as usize);
        let out = char::decode_utf16(units.iter().copied())
            .map(|r| r.unwrap_or('\u{FFFD}'))
            .collect();
        qjs::JS_FreeCStringUTF16(ctx, ptr);
        out
    }
}

impl<'js> QuickScope<'js> {
    /// Engine value → neutral value. Primitives convert eagerly; everything
    /// else becomes a persistent reference.
    fn import(&self, value: Value<'js>) -> JsValue {
        self.inner.keep(&self.ctx, value)
    }

    fn import_ref(&self, value: Value<'js>) -> JsValue {
        self.inner.keep_ref(&self.ctx, value)
    }

    fn import_obj(&self, object: Object<'js>) -> JsObject {
        self.inner.hold(&self.ctx, object.into_value())
    }

    /// Neutral value → engine value.
    fn export(&self, value: &JsValue) -> rquickjs::Result<Value<'js>> {
        Ok(match value {
            JsValue::Undefined => Value::new_undefined(self.ctx.clone()),
            JsValue::Null => Value::new_null(self.ctx.clone()),
            JsValue::Bool(b) => Value::new_bool(self.ctx.clone(), *b),
            JsValue::Number(n) => Value::new_number(self.ctx.clone(), *n),
            JsValue::String(s) => rquickjs::String::from_str(self.ctx.clone(), s)?.into_value(),
            JsValue::Object(o) => self.export_obj(o)?,
        })
    }

    fn export_obj(&self, object: &JsObject) -> rquickjs::Result<Value<'js>> {
        let held = object
            .downcast::<Held>()
            .ok_or(rquickjs::Error::UnrelatedRuntime)?;
        Ok(rehome(&self.ctx, held.value.clone().restore(&self.ctx)?))
    }

    /// Like [`Self::export_obj`] but requiring an actual object.
    fn export_object(&self, object: &JsObject) -> Result<Object<'js>, JsError> {
        self.export_obj(object)
            .map_err(|e| self.error_from(e))?
            .into_object()
            .ok_or_else(|| JsError::Engine("expected an object reference".into()))
    }

    /// Brand-checks `object` against our host class, returning its payload.
    ///
    /// A miss is an ordinary answer here — the bindings probe values that come
    /// straight from script — but rquickjs's check bottoms out in
    /// `JS_GetOpaque2`, which *throws* a `TypeError` into the context on a
    /// mismatch and then reports the miss as a plain `false`. Left pending,
    /// that exception is picked up by whatever inspects the context next (a
    /// promise job in [`Self::pump_jobs`], say) and surfaces as a stack-less
    /// "RustClass object expected" blamed on unrelated script. So the check
    /// must swallow what it itself raised.
    ///
    /// And so almost every miss is answered before the check, from the class
    /// id, which throws nothing. That is not only cheaper: making an error
    /// takes a backtrace, and taking a backtrace calls the page's own
    /// `Error.prepareStackTrace` when it has set one.
    fn as_host_object(&self, object: &Object<'js>) -> Option<(u32, u64)> {
        if raw_class_id(object.as_value()) != self.inner.heap.host_class.get() {
            return None;
        }
        // Anything already pending is not ours to drop, and QuickJS would let
        // the check's throw overwrite it, so park it across the check.
        let parked = self.ctx.has_exception().then(|| self.ctx.catch());
        let payload = rquickjs::Class::<HostObject>::from_object(object).map(|class| {
            let payload = class.borrow();
            (payload.tag, payload.data)
        });
        if payload.is_none() && self.ctx.has_exception() {
            let _ = self.ctx.catch();
        }
        if let Some(exception) = parked {
            let _ = self.ctx.throw(exception);
        }
        payload
    }

    /// Converts an rquickjs error into a [`JsError`], catching the pending
    /// exception when there is one.
    fn error_from(&self, err: rquickjs::Error) -> JsError {
        if err.is_exception() || self.ctx.has_exception() {
            let caught = self.ctx.catch();
            self.exception_from(caught)
        } else if matches!(err, rquickjs::Error::UnrelatedRuntime) {
            // One runtime per world (ADR-0033), so this is always the same
            // mistake: a value minted in one world reached a scope entered on
            // another. rquickjs renders it "Restoring Persistent in an
            // unrelated runtime", which sends the reader looking for a GC bug.
            JsError::Engine("value belongs to a different JavaScript world".into())
        } else {
            JsError::Engine(err.to_string())
        }
    }

    /// Structures an already-caught exception value, keeping the value itself.
    fn exception_from(&self, caught: Value<'js>) -> JsError {
        let (name, message, stack) = split_exception(&caught);
        JsError::Exception {
            name,
            message,
            stack,
            value: Some(self.import(caught)),
        }
    }

    fn eval_script(&self, source: &str, filename: &str) -> rquickjs::Result<Value<'js>> {
        let mut opts = EvalOptions::default();
        opts.global = true;
        opts.strict = false;
        opts.promise = false;
        opts.filename = Some(filename.to_owned());
        self.ctx.eval_with_options(source, opts)
    }

    /// Calls one of the [`Helpers`]. What it throws is nobody's to know.
    fn own_helper(
        &self,
        helper: &Persistent<Function<'static>>,
        args: impl rquickjs::function::IntoArgs<'js>,
    ) -> Option<Value<'js>> {
        let helper = helper.clone().restore(&self.ctx).ok()?;
        let result = helper.call(args);
        if result.is_err() && self.ctx.has_exception() {
            let _ = self.ctx.catch();
        }
        result.ok()
    }

    /// The text that `object` has or inherits under `key`, unless that takes a
    /// call of what script has defined.
    fn text_of(&self, object: &Object<'js>, key: &str) -> Option<String> {
        for at in with_prototypes(object.clone()) {
            let found = self.own_helper(&self.inner.helpers.own_data, (at, key))?;
            if !found.is_undefined() {
                return found.as_string().map(string_to_lossy);
            }
        }
        None
    }

    /// What `thrown` is, for the embedder alone: nothing that script defined is
    /// shown it, and the value is not passed on.
    ///
    /// Within reach of the interrupt all the same, because script may run. The
    /// engine can fail on the way, for one at a module's export that has no value
    /// yet, and it calls `Error.prepareStackTrace` with the error that it makes.
    ///
    /// The stack is the one that the engine recorded, or none: who may know of
    /// the error goes by it. A property of that name is what script says, and
    /// script can say it of every error there is. Reading the engine's calls no
    /// script, so the interrupt need not reach it.
    fn describe(&self, thrown: Value<'js>) -> JsError {
        if let Some(error) = thrown.as_object().filter(|_| thrown.is_error()) {
            let helpers = &self.inner.helpers;
            let stack = self
                .inner
                .heap
                .without_interrupt(|| self.own_helper(&helpers.stack_of, (error.clone(),)))
                .and_then(|stack| stack.as_string().map(string_to_lossy));
            return JsError::Exception {
                name: self.text_of(error, "name").filter(|name| !name.is_empty()),
                message: self
                    .text_of(error, "message")
                    .unwrap_or_else(|| "<no message>".into()),
                stack: stack.map_or_else(Vec::new, |stack| parse_stack(&stack)),
                value: None,
            };
        }
        // A primitive has nothing on it for script to have changed, but for the
        // two kinds whose text comes from a method.
        let message = if thrown.is_object() || thrown.is_symbol() || thrown.is_big_int() {
            format!("<a thrown {}>", thrown.type_name())
        } else {
            render_thrown_value(&thrown)
        };
        JsError::Exception {
            name: None,
            message,
            stack: Vec::new(),
            value: None,
        }
    }

    /// Raises a host throw as a pending engine exception.
    fn throw_of(&self, throw: JsThrow) -> rquickjs::Error {
        match throw.made(self) {
            JsThrow::Type(m) | JsThrow::Host { message: m, .. } => {
                Exception::throw_type(&self.ctx, &m)
            }
            JsThrow::Range(m) => Exception::throw_range(&self.ctx, &m),
            JsThrow::Value(v) => match self.export(&v) {
                Ok(value) => self.ctx.throw(value),
                Err(e) => e,
            },
            JsThrow::Interrupt => self.throw_interrupt(),
        }
    }

    /// Raises what the engine itself raises when the interrupt callback says
    /// to stop.
    #[allow(unsafe_code)]
    fn throw_interrupt(&self) -> rquickjs::Error {
        let error = match Exception::from_message(self.ctx.clone(), "interrupted") {
            Ok(error) => error.into_value(),
            Err(e) => return e,
        };
        // SAFETY: `error` is alive and belongs to this context. The call only
        // sets a flag on it.
        unsafe { qjs::JS_SetUncatchableError(self.ctx.as_raw().as_ptr(), error.as_raw()) };
        self.ctx.throw(error)
    }

    /// Builds the host-function trampoline shared by functions and
    /// constructors.
    #[allow(unsafe_code)]
    fn make_function(&self, f: HostFn) -> Result<Function<'js>, JsError> {
        let weak: Weak<RealmInner> = Rc::downgrade(&self.inner);
        let heap = Rc::downgrade(&self.inner.heap);
        Function::new(
            self.ctx.clone(),
            move |caller: Ctx<'js>,
                  this: This<Value<'js>>,
                  args: Rest<Value<'js>>|
                  -> rquickjs::Result<Value<'js>> {
                let own = weak.upgrade();
                let stands_in = own.is_none();
                let owner = own.or_else(|| heap.upgrade().and_then(|heap| heap.stand_in(&caller)));
                let Some(inner) = owner else {
                    return Ok(Value::new_undefined(caller));
                };
                // The engine passes the context of the *caller*. What a
                // function reads and makes belongs to its own realm.
                // SAFETY: script is running, so the runtime is entered, and
                // stays so for the whole call.
                let ctx = unsafe { inner.enter_nested() };
                let _entered = inner.heap.enter(&inner);
                let scope = QuickScope {
                    ctx,
                    inner: Rc::clone(&inner),
                    caller: Some(caller),
                    stands_in,
                };
                let call = HostCall {
                    this: scope.import(this.0),
                    args: args.0.into_iter().map(|v| scope.import(v)).collect(),
                };
                match f(&scope, call) {
                    Ok(value) => scope.export(&value),
                    Err(throw) => Err(scope.throw_of(throw)),
                }
            },
        )
        .map_err(|e| self.error_from(e))
    }

    /// Builds a constructor function whose `prototype` property is `proto`.
    /// `back_ref` wires `proto.constructor` back at it, which every interface
    /// object does and a `[LegacyFactoryFunction]` must not (the prototype
    /// belongs to the interface, and there can be more than one factory).
    fn make_ctor(
        &self,
        name: &str,
        length: u32,
        proto: &JsObject,
        f: HostFn,
        back_ref: bool,
    ) -> Result<JsObject, JsError> {
        // Fix up the returned object's prototype from `new.target.prototype`
        // (subclassing per spec). No captured fallback: the interface
        // prototype must not be captured in the closure (a native reference
        // the GC cannot trace would leak the `proto ↔ constructor` cycle),
        // and `f` already creates its result with the interface prototype.
        let f: HostFn = Rc::new(move |scope, call| {
            let new_target = call.this.clone();
            let result = f(scope, call)?;
            if let (JsValue::Object(result_obj), JsValue::Object(nt)) = (&result, &new_target)
                && scope.is_function(&new_target)
                && let Ok(JsValue::Object(p)) = scope.get(nt, "prototype")
            {
                scope
                    .set_prototype(result_obj, Some(&p))
                    .map_err(JsThrow::from)?;
            }
            Ok(result)
        });
        let proto = self.export_object(proto)?;
        let func = self.make_function(f)?;
        func.set_name(name).map_err(|e| self.error_from(e))?;
        func.set_length(length as usize)
            .map_err(|e| self.error_from(e))?;
        func.set_constructor(true);
        // Wire `ctor.prototype` and `proto.constructor` per WebIDL
        // (non-enumerable, which plain `set` would get wrong).
        self.define_property(
            &self.import_obj(func.clone().into_inner()),
            "prototype",
            PropertyDef::Value {
                value: &self.import_ref(proto.clone().into_value()),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        )?;
        if back_ref {
            let ctor_value = func.clone().into_inner().into_value();
            self.define_property(
                &self.import_obj(proto),
                "constructor",
                PropertyDef::Value {
                    value: &self.import(ctor_value),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            )?;
        }
        Ok(self.import_obj(func.into_inner()))
    }

    /// The engine's backtrace text for the current stack.
    ///
    /// `JS_NewError` builds a backtrace unconditionally, so minting a
    /// throw-away `Error` is the way to read the stack without throwing.
    /// Nothing is left pending: `from_message` constructs an object, it does
    /// not raise it.
    fn backtrace(&self) -> Option<String> {
        Exception::from_message(self.ctx.clone(), "")
            .ok()
            .and_then(|exception| exception.stack())
    }
}

impl<'js> JsScope for QuickScope<'js> {
    fn state(&self) -> Option<Rc<dyn Any>> {
        self.inner.state.borrow().clone()
    }

    fn caller_state(&self) -> Option<Rc<dyn Any>> {
        match &self.caller {
            Some(ctx) if ctx.as_raw() != self.ctx.as_raw() => {
                let realm = self.inner.heap.realm_of(ctx)?;
                realm.state.borrow().clone()
            }
            _ => self.state(),
        }
    }

    fn stands_in(&self) -> bool {
        self.stands_in
    }

    fn own(&self, value: &JsValue) -> Result<JsValue, JsError> {
        let value = self.export(value).map_err(|e| self.error_from(e))?;
        Ok(self.import(value))
    }

    fn is_outermost(&self) -> bool {
        self.inner.heap.entered.borrow().len() == 1
    }

    fn eval(&self, source: &str, filename: &str) -> Result<JsValue, JsError> {
        match self.eval_script(source, filename) {
            Ok(v) => Ok(self.import(v)),
            Err(e) => Err(self.error_from(e)),
        }
    }

    fn eval_muted(&self, source: &str, filename: &str) -> Result<JsValue, JsError> {
        let helpers = &self.inner.helpers;
        // Out of reach of the interrupt, which may be what ends the script:
        // the page would be left without what it had set. Both only call
        // accessors of the engine's.
        let heap = &self.inner.heap;
        let hook = heap.without_interrupt(|| self.own_helper(&helpers.mute_traces, ()));
        // Deep in a recursion there may be no stack left to call that, and yet
        // enough for the engine to find fault with the script.
        let Some(hook) = hook else {
            return Err(JsError::Engine("no room left to run a script".into()));
        };
        let result = self.eval_script(source, filename);
        // Taken before anything else runs, or it would be raised there.
        let result = result.map_err(|error| {
            if error.is_exception() || self.ctx.has_exception() {
                self.describe(self.ctx.catch())
            } else {
                JsError::Engine(error.to_string())
            }
        });
        if !hook.is_undefined() {
            heap.without_interrupt(|| self.own_helper(&helpers.unmute_traces, (hook,)));
        }
        result.map(|value| self.import(value))
    }

    fn describe_unseen(&self, thrown: &JsValue) -> JsError {
        match self.export(thrown) {
            Ok(value) => self.describe(value),
            Err(e) => self.error_from(e),
        }
    }

    #[allow(unsafe_code)]
    fn run(&self, script: &CompiledScript) -> Result<JsValue, JsError> {
        let ctx = self.ctx.as_raw().as_ptr();
        // SAFETY: the bytecode was written by this same engine, which is the
        // only way a `CompiledScript` comes to be, and it outlives the read,
        // which copies what it needs. `JS_EvalFunction` takes over the function
        // that was read, and its result is an owned reference for
        // `Value::from_raw`.
        let result = unsafe {
            let function = qjs::JS_ReadObject(
                ctx,
                script.code.as_ptr(),
                script.code.len() as qjs::size_t,
                qjs::JS_READ_OBJ_BYTECODE as i32,
            );
            if qjs::JS_IsException(function) {
                return Err(self.error_from(rquickjs::Error::Exception));
            }
            let result = qjs::JS_EvalFunction(ctx, function);
            (!qjs::JS_IsException(result)).then(|| Value::from_raw(self.ctx.clone(), result))
        };
        match result {
            Some(value) => Ok(self.import(value)),
            None => Err(self.error_from(rquickjs::Error::Exception)),
        }
    }

    fn global(&self) -> JsObject {
        self.import_obj(self.ctx.globals())
    }

    fn new_object(&self) -> Result<JsObject, JsError> {
        Object::new(self.ctx.clone())
            .map(|o| self.import_obj(o))
            .map_err(|e| self.error_from(e))
    }

    fn new_object_with_proto(&self, proto: Option<&JsObject>) -> Result<JsObject, JsError> {
        let proto = match proto {
            Some(p) => Some(self.export_object(p)?),
            None => None,
        };
        Object::new_proto(self.ctx.clone(), proto.as_ref())
            .map(|o| self.import_obj(o))
            .map_err(|e| self.error_from(e))
    }

    fn new_array(&self, items: &[JsValue]) -> Result<JsObject, JsError> {
        let array = Array::new(self.ctx.clone()).map_err(|e| self.error_from(e))?;
        for (index, item) in (0_u32..).zip(items) {
            let value = self.export(item).map_err(|e| self.error_from(e))?;
            // Defined and not set: a page may have put a setter for an index on
            // `Array.prototype`, and nobody assigns anything here.
            let element = Property::from(value).writable().enumerable().configurable();
            array.prop(index, element).map_err(|e| self.error_from(e))?;
        }
        Ok(self.import_obj(array.into_object()))
    }

    fn new_array_buffer(&self, bytes: &[u8]) -> Result<JsObject, JsError> {
        // `new_copy` hands the slice to `JS_NewArrayBufferCopy`, so the engine
        // owns the result and nothing here has to outlive the call.
        ArrayBuffer::new_copy(self.ctx.clone(), bytes)
            .map(|buffer| self.import_obj(buffer.into_object()))
            .map_err(|e| self.error_from(e))
    }

    #[allow(unsafe_code)]
    fn buffer_bytes(&self, value: &JsValue) -> Option<Vec<u8>> {
        let value = self.export(value).ok()?;
        let ctx = self.ctx.as_raw().as_ptr();
        // SAFETY: `value` is alive for the whole block, and each raw call gets
        // it with the context it belongs to. The class checks come first, so
        // neither getter is asked about an object it would refuse. The engine
        // guarantees `size` readable bytes at the pointer `JS_GetArrayBuffer`
        // returns until script runs again; none runs before `to_vec` has copied
        // them. The view's own window is checked against that size by `get`.
        // `JS_GetTypedArrayBuffer` returns an owned reference, which
        // `Value::from_raw` takes over.
        unsafe {
            let raw = value.as_raw();
            let (buffer, window) = if qjs::JS_IsArrayBuffer(raw) {
                (value, None)
            } else if qjs::JS_GetTypedArrayType(raw) >= 0 {
                let (mut offset, mut length): (qjs::size_t, qjs::size_t) = (0, 0);
                let buffer = qjs::JS_GetTypedArrayBuffer(
                    ctx,
                    raw,
                    &mut offset,
                    &mut length,
                    std::ptr::null_mut(),
                );
                if qjs::JS_IsException(buffer) {
                    // Detached, or resized out from under the view. Taken, not
                    // left pending for unrelated script to be blamed for.
                    drop(self.ctx.catch());
                    return Some(Vec::new());
                }
                (
                    Value::from_raw(self.ctx.clone(), buffer),
                    Some((offset as usize, length as usize)),
                )
            } else {
                return None;
            };
            if !qjs::JS_IsArrayBuffer(buffer.as_raw()) {
                return None; // a view of a `SharedArrayBuffer`
            }
            let mut size: qjs::size_t = 0;
            let data = qjs::JS_GetArrayBuffer(ctx, &mut size, buffer.as_raw());
            if data.is_null() {
                drop(self.ctx.catch());
                return Some(Vec::new());
            }
            let bytes = std::slice::from_raw_parts(data, size as usize);
            Some(match window {
                None => bytes.to_vec(),
                Some((offset, length)) => bytes
                    .get(offset..offset.saturating_add(length))
                    .unwrap_or_default()
                    .to_vec(),
            })
        }
    }

    fn class_id(&self, value: &JsValue) -> u32 {
        self.export(value).map_or(0, |value| raw_class_id(&value))
    }

    fn new_function(&self, name: &str, length: u32, f: HostFn) -> Result<JsObject, JsError> {
        let func = self.make_function(f)?;
        func.set_name(name).map_err(|e| self.error_from(e))?;
        func.set_length(length as usize)
            .map_err(|e| self.error_from(e))?;
        Ok(self.import_obj(func.into_inner()))
    }

    fn new_constructor(
        &self,
        name: &str,
        length: u32,
        proto: &JsObject,
        f: HostFn,
    ) -> Result<JsObject, JsError> {
        self.make_ctor(name, length, proto, f, true)
    }

    fn new_legacy_factory(
        &self,
        name: &str,
        length: u32,
        proto: &JsObject,
        f: HostFn,
    ) -> Result<JsObject, JsError> {
        self.make_ctor(name, length, proto, f, false)
    }

    fn new_host_object(
        &self,
        proto: Option<&JsObject>,
        tag: u32,
        data: u64,
    ) -> Result<JsObject, JsError> {
        let payload = HostObject {
            tag,
            data,
            fin: Rc::clone(&self.inner.heap.fin),
        };
        let instance = match proto {
            Some(p) => {
                let proto = self.export_object(p)?;
                rquickjs::Class::instance_proto(payload, proto)
            }
            None => rquickjs::Class::instance(self.ctx.clone(), payload),
        }
        .map_err(|e| self.error_from(e))?;
        self.inner
            .heap
            .host_class
            .set(raw_class_id(instance.as_value()));
        Ok(self.import_obj(instance.into_inner()))
    }

    fn host_payload(&self, value: &JsValue) -> Option<(u32, u64)> {
        let JsValue::Object(o) = value else {
            return None;
        };
        let value = self.export_obj(o).ok()?;
        let mut object = value.into_object()?;
        // Unwrap proxy chains: the bindings wrap indexed collections in a
        // Proxy, and brand checks must see through it.
        loop {
            if let Some(payload) = self.as_host_object(&object) {
                return Some(payload);
            }
            let proxy = object.as_value().as_proxy()?.clone();
            object = proxy.target().ok()?;
        }
    }

    fn get(&self, obj: &JsObject, key: &str) -> Result<JsValue, JsError> {
        let object = self.export_object(obj)?;
        object
            .get::<_, Value<'js>>(key)
            .map(|v| self.import(v))
            .map_err(|e| self.error_from(e))
    }

    fn set(&self, obj: &JsObject, key: &str, value: &JsValue) -> Result<(), JsError> {
        let object = self.export_object(obj)?;
        let value = self.export(value).map_err(|e| self.error_from(e))?;
        object.set(key, value).map_err(|e| self.error_from(e))
    }

    fn define_property(
        &self,
        obj: &JsObject,
        key: &str,
        prop: PropertyDef<'_>,
    ) -> Result<(), JsError> {
        let descriptor = Object::new(self.ctx.clone()).map_err(|e| self.error_from(e))?;
        let fill = |k: &str, v: Value<'js>| descriptor.set(k, v);
        match prop {
            PropertyDef::Value {
                value,
                writable,
                enumerable,
                configurable,
            } => {
                fill("value", self.export(value).map_err(|e| self.error_from(e))?)
                    .and_then(|()| descriptor.set("writable", writable))
                    .and_then(|()| descriptor.set("enumerable", enumerable))
                    .and_then(|()| descriptor.set("configurable", configurable))
                    .map_err(|e| self.error_from(e))?;
            }
            PropertyDef::Accessor {
                getter,
                setter,
                enumerable,
                configurable,
            } => {
                if let Some(g) = getter {
                    fill("get", self.export(g).map_err(|e| self.error_from(e))?)
                        .map_err(|e| self.error_from(e))?;
                }
                if let Some(s) = setter {
                    fill("set", self.export(s).map_err(|e| self.error_from(e))?)
                        .map_err(|e| self.error_from(e))?;
                }
                descriptor
                    .set("enumerable", enumerable)
                    .and_then(|()| descriptor.set("configurable", configurable))
                    .map_err(|e| self.error_from(e))?;
            }
        }
        let target = self.export_object(obj)?;
        let key = rquickjs::String::from_str(self.ctx.clone(), key)
            .map_err(|e| self.error_from(e))?
            .into_value();
        let define = self.inner.helpers.define_property.clone();
        let define = define.restore(&self.ctx).map_err(|e| self.error_from(e))?;
        define
            .call::<_, Value<'js>>((target, key, descriptor))
            .map(|_| ())
            .map_err(|e| self.error_from(e))
    }

    fn set_prototype(&self, obj: &JsObject, proto: Option<&JsObject>) -> Result<(), JsError> {
        let object = self.export_object(obj)?;
        let proto = match proto {
            Some(p) => Some(self.export_object(p)?),
            None => None,
        };
        object
            .set_prototype(proto.as_ref())
            .map_err(|e| self.error_from(e))
    }

    fn call(
        &self,
        function: &JsValue,
        this: &JsValue,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let JsValue::Object(o) = function else {
            return Err(JsError::Engine("call target is not a function".into()));
        };
        let value = self.export_obj(o).map_err(|e| self.error_from(e))?;
        let Some(func) = value.as_function() else {
            return Err(JsError::Engine("call target is not a function".into()));
        };
        let mut call_args = rquickjs::function::Args::new(self.ctx.clone(), args.len());
        call_args
            .this(self.export(this).map_err(|e| self.error_from(e))?)
            .map_err(|e| self.error_from(e))?;
        for arg in args {
            call_args
                .push_arg(self.export(arg).map_err(|e| self.error_from(e))?)
                .map_err(|e| self.error_from(e))?;
        }
        func.call_arg::<Value<'js>>(call_args)
            .map(|v| self.import(v))
            .map_err(|e| self.error_from(e))
    }

    fn is_function(&self, value: &JsValue) -> bool {
        match value {
            JsValue::Object(o) => self.export_obj(o).is_ok_and(|v| v.is_function()),
            _ => false,
        }
    }

    fn is_array(&self, value: &JsValue) -> bool {
        match value {
            JsValue::Object(o) => self.export_obj(o).is_ok_and(|v| v.is_array()),
            _ => false,
        }
    }

    fn value_kind(&self, value: &JsValue) -> ValueKind {
        let object = match value {
            JsValue::Undefined => return ValueKind::Undefined,
            JsValue::Null => return ValueKind::Null,
            JsValue::Bool(_) => return ValueKind::Bool,
            JsValue::Number(_) => return ValueKind::Number,
            JsValue::String(_) => return ValueKind::String,
            JsValue::Object(o) => o,
        };
        let Ok(value) = self.export_obj(object) else {
            return ValueKind::Object;
        };
        match value.type_of() {
            Type::Uninitialized | Type::Undefined => ValueKind::Undefined,
            Type::Null => ValueKind::Null,
            Type::Bool => ValueKind::Bool,
            Type::Int | Type::Float => ValueKind::Number,
            Type::BigInt => ValueKind::BigInt,
            Type::String => ValueKind::String,
            Type::Symbol => ValueKind::Symbol,
            // A class is a function too, and reads better as one.
            Type::Function | Type::Constructor => ValueKind::Function,
            Type::Array => ValueKind::Array,
            Type::Exception => ValueKind::Error,
            Type::Promise => ValueKind::Promise,
            Type::Object | Type::Proxy | Type::Module | Type::Unknown => ValueKind::Object,
        }
    }

    fn own_enumerable_keys(
        &self,
        obj: &JsObject,
        limit: usize,
    ) -> Result<(Vec<String>, usize), JsError> {
        let object = self.export_object(obj)?;
        // `Filter::default()` is string-keyed + enumerable-only, i.e. exactly
        // `Object.keys`.
        //
        // Only the first `limit` atoms are turned into Rust strings. The rest
        // are still counted — the caller needs the true total to report an
        // honest truncation — but an object with five million keys must not
        // cost five million `String` allocations for a preview that keeps a
        // hundred of them.
        let mut keys = Vec::new();
        let mut total = 0usize;
        for key in object.own_keys::<Atom<'js>>(Filter::default()) {
            let atom = key.map_err(|e| self.error_from(e))?;
            total += 1;
            if keys.len() < limit {
                match atom.to_js_string() {
                    Ok(s) => keys.push(string_to_lossy(&s)),
                    Err(e) => return Err(self.error_from(e)),
                }
            }
        }
        Ok((keys, total))
    }

    fn symbol_description(&self, value: &JsValue) -> Option<String> {
        let JsValue::Object(o) = value else {
            return None;
        };
        let value = self.export_obj(o).ok()?;
        let symbol = value.as_symbol()?;
        // `Symbol()` has an undefined description; the empty string is a
        // *different*, real description, so only `undefined` maps to `None`.
        match symbol.description().ok()? {
            d if d.is_undefined() => None,
            d => d.as_string().map(string_to_lossy),
        }
    }

    fn capture_stack(&self) -> Vec<StackFrame> {
        self.backtrace().map_or_else(Vec::new, |s| parse_stack(&s))
    }

    fn capture_location(&self) -> Option<StackFrame> {
        // Separate from `capture_stack` because every console call takes this
        // path and keeps exactly one frame: parsing the whole backtrace to
        // drop all but the first is pure allocation.
        self.backtrace()
            .as_deref()
            .and_then(crate::error::parse_first_frame)
    }

    fn strict_equals(&self, a: &JsValue, b: &JsValue) -> bool {
        match (a, b) {
            (JsValue::Object(a), JsValue::Object(b)) => {
                let Ok(equals) = self.inner.helpers.strict_equals.clone().restore(&self.ctx) else {
                    return false;
                };
                let (Ok(a), Ok(b)) = (self.export_obj(a), self.export_obj(b)) else {
                    return false;
                };
                equals.call::<_, bool>((a, b)).unwrap_or(false)
            }
            (JsValue::Undefined, JsValue::Undefined) | (JsValue::Null, JsValue::Null) => true,
            (JsValue::Bool(a), JsValue::Bool(b)) => a == b,
            (JsValue::Number(a), JsValue::Number(b)) => a == b,
            (JsValue::String(a), JsValue::String(b)) => a == b,
            _ => false,
        }
    }

    fn coerce_string(&self, value: &JsValue) -> Result<String, JsError> {
        if let JsValue::String(s) = value {
            return Ok(s.clone());
        }
        let value = self.export(value).map_err(|e| self.error_from(e))?;
        value
            .get::<Coerced<String>>()
            .map(|c| c.0)
            .map_err(|e| self.error_from(e))
    }

    fn coerce_number(&self, value: &JsValue) -> Result<f64, JsError> {
        if let JsValue::Number(n) = value {
            return Ok(*n);
        }
        let value = self.export(value).map_err(|e| self.error_from(e))?;
        value
            .get::<Coerced<f64>>()
            .map(|c| c.0)
            .map_err(|e| self.error_from(e))
    }

    fn array_length(&self, array: &JsObject) -> Result<usize, JsError> {
        let value = self.export_obj(array).map_err(|e| self.error_from(e))?;
        match value.as_array() {
            Some(arr) => Ok(arr.len()),
            None => Err(JsError::Engine("expected an array".into())),
        }
    }

    fn array_get(&self, array: &JsObject, index: usize) -> Result<JsValue, JsError> {
        let value = self.export_obj(array).map_err(|e| self.error_from(e))?;
        let Some(arr) = value.as_array() else {
            return Err(JsError::Engine("expected an array".into()));
        };
        arr.get::<Value<'js>>(index)
            .map(|v| self.import(v))
            .map_err(|e| self.error_from(e))
    }

    fn pump_jobs(&self) -> Vec<JsError> {
        // `drain_jobs` stops at the first job that throws, so it is called until
        // the queue is empty. rquickjs keeps the last 32 of those exceptions
        // alive inside the runtime, along with whatever they reference, and
        // offers no way to release them earlier. That is rare enough to live
        // with: a throw inside a promise reaction rejects a promise instead.
        let mut errors = Vec::new();
        while let Err(failed) = self.ctx.drain_jobs() {
            errors.push(match failed.into_value(&self.ctx) {
                Ok(exception) => self.exception_from(exception),
                Err(e) => self.error_from(e),
            });
        }
        errors
    }

    fn eval_module(&self, source: &str, url: &str) -> Result<JsValue, JsError> {
        // Declare (compile), set `import.meta.url`, then evaluate. Setting
        // meta on a declared-but-not-yet-evaluated module is the path
        // that also carries `import.meta.url` into statically-imported
        // (nested) modules loaded by the loader (see ADR-0004).
        let module =
            Module::declare(self.ctx.clone(), url, source).map_err(|e| self.error_from(e))?;
        if let Ok(meta) = module.meta() {
            let _ = meta.set("url", url);
        }
        let (_evaluated, promise) = module.eval().map_err(|e| self.error_from(e))?;
        Ok(self.import(promise.into_value()))
    }

    fn import_module(&self, url: &str) -> Result<JsValue, JsError> {
        let promise = Module::import(&self.ctx, url).map_err(|e| self.error_from(e))?;
        Ok(self.import(promise.into_value()))
    }

    fn scripts_on_stack(&self) -> Vec<String> {
        scripts_on_stack(&self.ctx).collect()
    }

    fn promise_state(&self, value: &JsValue) -> Option<PromiseState> {
        let JsValue::Object(o) = value else {
            return None;
        };
        let value = self.export_obj(o).ok()?;
        let promise = value.as_promise()?;
        Some(match promise.state() {
            rquickjs::promise::PromiseState::Pending => PromiseState::Pending,
            rquickjs::promise::PromiseState::Resolved => PromiseState::Fulfilled,
            rquickjs::promise::PromiseState::Rejected => PromiseState::Rejected,
        })
    }

    fn promise_rejection(&self, value: &JsValue) -> Option<JsError> {
        let JsValue::Object(o) = value else {
            return None;
        };
        let value = self.export_obj(o).ok()?;
        let promise = value.as_promise()?;
        // On a rejected promise `result` rethrows the reason into the context
        // and reports `Error::Exception`; `error_from` then catches it.
        match promise.result::<Value<'_>>()? {
            Ok(_) => None,
            Err(e) => Some(self.error_from(e)),
        }
    }
}

/// The realm that is importing, and its module source.
fn importing(
    heap: &Weak<Heap>,
    ctx: &Ctx<'_>,
) -> rquickjs::Result<(Rc<RealmInner>, Rc<dyn ModuleSource>)> {
    heap.upgrade()
        .and_then(|heap| heap.realm_of(ctx))
        .and_then(|realm| {
            let source = realm.modules.borrow().clone()?;
            Some((realm, source))
        })
        .ok_or_else(|| Exception::throw_type(ctx, "this window is gone and loads no modules"))
}

/// Adapts a neutral [`ModuleSource`] into rquickjs's module `Resolver`.
struct SourceResolver(Weak<Heap>);

impl Resolver for SourceResolver {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let (realm, source) = importing(&self.0, ctx)?;
        // A script has no entry: it goes by the name it was run under.
        let found_at = realm.module_urls.borrow().get(base).cloned();
        source
            .resolve(found_at.as_deref().unwrap_or(base), name)
            .map_err(|e| {
                let thrown = Exception::throw_type(ctx, &e);
                // An `import` statement of it, and not an `import()` call.
                if realm.declaring.borrow().iter().any(|module| module == base) {
                    let error = ctx.catch();
                    realm.remember_broken(ctx, base, &error);
                    return ctx.throw(error);
                }
                thrown
            })
    }
}

/// Adapts a neutral [`ModuleSource`] into rquickjs's module `Loader`.
struct SourceLoader(Weak<Heap>);

impl Loader for SourceLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let (realm, source) = importing(&self.0, ctx)?;
        let broken = realm.broken_modules.borrow().get(name).cloned();
        if let Some(error) = broken {
            return Err(ctx.throw(error.restore(ctx)?));
        }
        let known = realm.unlinked_modules.borrow().get(name).cloned();
        let text = match known {
            Some(text) => text,
            None => source
                .load(name)
                .map_err(|e| Exception::throw_type(ctx, &e))?,
        };
        let ModuleText { source, url } = text.clone();
        // Before the module is declared, which loads what it imports.
        let urls = &realm.module_urls;
        urls.borrow_mut().insert(name.to_owned(), url.clone());
        let outermost = realm.declaring.borrow().is_empty();
        realm.declaring.borrow_mut().push(name.to_owned());
        let module = Module::declare(ctx.clone(), name, source).inspect_err(|_| {
            urls.borrow_mut().remove(name);
        });
        if outermost {
            // Two that import each other are declared one within the other, and
            // the inner one is not whole if the outer one fails.
            let declared = realm.declaring.take();
            if module.is_ok() {
                realm.whole_modules.borrow_mut().extend(declared);
            }
        }
        let module = module.map_err(|e| {
            let error = ctx.catch();
            if realm.is_known_fault(ctx, &error) {
                let mut unlinked = realm.unlinked_modules.borrow_mut();
                unlinked.entry(name.to_owned()).or_insert(text);
            } else if realm.is_syntax_error(ctx, &error) {
                realm.remember_broken(ctx, name, &error);
            }
            if e.is_exception() {
                ctx.throw(error)
            } else {
                e
            }
        })?;
        if let Ok(meta) = module.meta() {
            let _ = meta.set("url", url);
        }
        Ok(module)
    }
}

/// What the module `source` names in its `import` and `export … from`
/// statements, in that order and as it is written there. Nothing if `source`
/// does not parse or goes over `limits`; and an `import()` is no statement.
///
/// It is compiled for that, in a runtime of its own, and nothing of it runs. So
/// this can be called on any thread, by one that wants to have the imports ready
/// before a realm asks for them.
#[must_use]
pub fn module_imports(source: &str, limits: RealmOptions) -> Vec<String> {
    /// Notes what is asked for, and answers with a module that has nothing.
    #[derive(Clone, Default)]
    struct Noted(Rc<RefCell<Vec<String>>>);

    impl Resolver for Noted {
        fn resolve<'js>(
            &mut self,
            _ctx: &Ctx<'js>,
            _base: &str,
            name: &str,
            _attributes: Option<ImportAttributes<'js>>,
        ) -> rquickjs::Result<String> {
            self.0.borrow_mut().push(name.to_owned());
            Ok(name.to_owned())
        }
    }

    impl Loader for Noted {
        fn load<'js>(
            &mut self,
            ctx: &Ctx<'js>,
            name: &str,
            _attributes: Option<ImportAttributes<'js>>,
        ) -> rquickjs::Result<Module<'js, Declared>> {
            Module::declare(ctx.clone(), name, "")
        }
    }

    let Ok(rt) = Runtime::new() else {
        return Vec::new();
    };
    apply_limits(&rt, limits);
    let noted = Noted::default();
    rt.set_loader(noted.clone(), noted.clone());
    // The compiler comes with `eval`, all but the part that reads the literals
    // of regular expressions: without it a source that has one does not parse.
    let context = Context::builder()
        .with::<(Eval, RegExpCompiler)>()
        .build(&rt);
    let Ok(context) = context else {
        return Vec::new();
    };
    context.with(|ctx| {
        if Module::declare(ctx.clone(), "module", source).is_err() {
            ctx.catch();
        }
    });
    noted.0.take()
}

/// Splits a caught exception value into `(name, message, stack)`.
///
/// A thrown non-`Error` (`throw "boom"`, `throw {}`) has no name and no stack,
/// so it degrades to its string coercion — the same text the old single-string
/// rendering produced.
fn split_exception(caught: &Value<'_>) -> (Option<String>, String, Vec<StackFrame>) {
    let Some(exception) = caught.as_exception() else {
        return (None, render_thrown_value(caught), Vec::new());
    };
    let message = exception.message().unwrap_or_else(|| "<no message>".into());
    let stack = exception.stack().map_or_else(Vec::new, |s| parse_stack(&s));
    (exception_name(exception), message, stack)
}

/// Renders a thrown non-`Error` value (`throw "boom"`, `throw {}`).
///
/// `ToString` **throws** on a symbol, and the resulting `TypeError` would be
/// left pending on the context for whatever inspects it next to pick up and
/// blame on unrelated script (the hazard `QuickScope::as_host_object`
/// documents). So a symbol is named directly, and any other coercion failure
/// clears what it raised.
fn render_thrown_value(caught: &Value<'_>) -> String {
    if let Some(symbol) = caught.as_symbol() {
        let description = symbol
            .description()
            .ok()
            .filter(|d| !d.is_undefined())
            .and_then(|d| d.as_string().map(string_to_lossy))
            .unwrap_or_default();
        return format!("Symbol({description})");
    }
    let ctx = caught.ctx().clone();
    match caught.clone().get::<Coerced<String>>() {
        Ok(text) => text.0,
        Err(_) => {
            if ctx.has_exception() {
                let _ = ctx.catch();
            }
            "<unrenderable exception>".into()
        }
    }
}

/// The exception's `name` (`"TypeError"`), inherited from its prototype.
///
/// Reading it runs a property get, which a page can turn into a throwing
/// accessor; leaving *that* exception pending would surface later, blamed on
/// unrelated script (the hazard `QuickScope::as_host_object` documents), so it
/// is swallowed here.
fn exception_name<'js>(exception: &Exception<'js>) -> Option<String> {
    let ctx = exception.ctx().clone();
    match exception.get::<_, Option<Coerced<String>>>("name") {
        Ok(name) => name.map(|c| c.0).filter(|n| !n.is_empty()),
        Err(_) => {
            if ctx.has_exception() {
                let _ = ctx.catch();
            }
            None
        }
    }
}
