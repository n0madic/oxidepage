//! Contract tests for the QuickJS backend: every behavior the bindings and
//! event loop depend on.

use std::cell::Cell;
use std::rc::Rc;

use oxidepage_js::{
    CompiledScript, HostFn, JsEngine, JsError, JsRealm, JsThrow, JsValue, PropertyDef,
    QuickJsEngine, QuickJsRealm, RealmOptions, Rejection, ValueKind, live_runtimes,
};

fn realm() -> impl JsRealm {
    QuickJsEngine
        .new_realm(RealmOptions::default())
        .expect("realm creation")
}

/// What the realm says of its rejected promises from here on.
fn rejections_of(realm: &impl JsRealm) -> Rc<std::cell::RefCell<Vec<Rejection>>> {
    let seen: Rc<std::cell::RefCell<Vec<Rejection>>> = Rc::default();
    let sink = Rc::clone(&seen);
    realm.set_rejection_tracker(Some(Box::new(move |rejection| {
        sink.borrow_mut().push(rejection);
    })));
    seen
}

#[test]
fn eval_primitives_roundtrip() {
    let realm = realm();
    realm.with_scope(|s| {
        assert!(matches!(s.eval("1 + 2", "t").unwrap(), JsValue::Number(n) if n == 3.0));
        assert!(matches!(s.eval("'a' + 'b'", "t").unwrap(), JsValue::String(v) if v == "ab"));
        assert!(matches!(s.eval("true", "t").unwrap(), JsValue::Bool(true)));
        assert!(matches!(s.eval("null", "t").unwrap(), JsValue::Null));
        assert!(matches!(
            s.eval("undefined", "t").unwrap(),
            JsValue::Undefined
        ));
        assert!(matches!(s.eval("({})", "t").unwrap(), JsValue::Object(_)));
    });
}

#[test]
fn eval_exception_carries_message_and_value() {
    let realm = realm();
    realm.with_scope(|s| {
        let err = s.eval("throw new TypeError('boom')", "t").unwrap_err();
        let oxidepage_js::JsError::Exception {
            name,
            message,
            stack,
            value,
        } = err
        else {
            panic!("expected an exception");
        };
        assert_eq!(name.as_deref(), Some("TypeError"));
        // The message is *bare* now — the stack is data beside it, not glued on.
        assert_eq!(message, "boom");
        assert_eq!(stack.first().map(|f| f.url.as_str()), Some("t"));
        assert!(value.is_some());
        // The realm must stay usable after an exception.
        assert!(matches!(s.eval("2", "t").unwrap(), JsValue::Number(n) if n == 2.0));
    });
}

#[test]
fn host_function_is_callable_and_can_throw() {
    let realm = realm();
    realm.with_scope(|s| {
        let double: HostFn = Rc::new(|_s, call| match call.arg(0) {
            JsValue::Number(n) => Ok(JsValue::Number(n * 2.0)),
            _ => Err(JsThrow::Type("expected a number".into())),
        });
        let func = s.new_function("double", 1, double).unwrap();
        s.set(&s.global(), "double", &JsValue::Object(func)).unwrap();

        assert!(matches!(s.eval("double(21)", "t").unwrap(), JsValue::Number(n) if n == 42.0));
        let caught = s
            .eval(
                "(() => { try { double('x'); return 'no'; } catch (e) { return e instanceof TypeError ? e.message : 'wrong'; } })()",
                "t",
            )
            .unwrap();
        assert!(matches!(caught, JsValue::String(m) if m == "expected a number"));
    });
}

#[test]
fn host_object_prototype_methods_and_payload() {
    let realm = realm();
    realm.with_scope(|s| {
        let proto = s.new_object().unwrap();
        let describe: HostFn = Rc::new(|s, call| {
            let (tag, data) = s
                .host_payload(&call.this)
                .ok_or_else(|| JsThrow::Type("not a host object".into()))?;
            Ok(JsValue::String(format!("{tag}:{data}")))
        });
        let method = s.new_function("describe", 0, describe).unwrap();
        s.define_property(
            &proto,
            "describe",
            PropertyDef::Value {
                value: &JsValue::Object(method),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        )
        .unwrap();

        let host = s.new_host_object(Some(&proto), 7, 99).unwrap();
        assert_eq!(
            s.host_payload(&JsValue::Object(host.clone())),
            Some((7, 99))
        );
        s.set(&s.global(), "host", &JsValue::Object(host)).unwrap();
        let result = s.eval("host.describe()", "t").unwrap();
        assert!(matches!(result, JsValue::String(v) if v == "7:99"));
        // Methods are non-enumerable, WebIDL-style.
        let keys = s
            .eval("Object.keys(Object.getPrototypeOf(host)).length", "t")
            .unwrap();
        assert!(matches!(keys, JsValue::Number(n) if n == 0.0));
    });
}

#[test]
fn constructor_supports_new_and_instanceof() {
    let realm = realm();
    realm.with_scope(|s| {
        let proto = s.new_object().unwrap();
        let construct: HostFn = Rc::new(|s, call| {
            // `this` is the new.target; a plain call passes something else.
            if !s.is_function(&call.this) {
                return Err(JsThrow::Type("Constructor requires 'new'".into()));
            }
            Ok(JsValue::Object(s.new_host_object(None, 1, 5)?))
        });
        let ctor = s.new_constructor("Widget", 0, &proto, construct).unwrap();
        s.set(&s.global(), "Widget", &JsValue::Object(ctor)).unwrap();

        assert!(matches!(
            s.eval("new Widget() instanceof Widget", "t").unwrap(),
            JsValue::Bool(true)
        ));
        assert!(matches!(
            s.eval("Widget.prototype.constructor === Widget", "t").unwrap(),
            JsValue::Bool(true)
        ));
        let plain = s
            .eval(
                "(() => { try { Widget(); return 'no'; } catch (e) { return e instanceof TypeError; } })()",
                "t",
            )
            .unwrap();
        assert!(matches!(plain, JsValue::Bool(true)));
        // Subclassing: prototype follows new.target.
        assert!(matches!(
            s.eval(
                "class W2 extends Widget {}; new W2() instanceof W2",
                "t"
            )
            .unwrap(),
            JsValue::Bool(true)
        ));
    });
}

#[test]
fn values_persist_across_scopes() {
    let realm = realm();
    let func = realm.with_scope(|s| s.eval("(x) => x + 1", "t").unwrap());
    let result = realm.with_scope(|s| {
        s.call(&func, &JsValue::Undefined, &[JsValue::Number(41.0)])
            .unwrap()
    });
    assert!(matches!(result, JsValue::Number(n) if n == 42.0));
}

#[test]
fn a_value_may_outlive_its_realm() {
    let before = live_runtimes();
    let first = realm();
    assert_eq!(live_runtimes(), before + 1);
    let (object, function, error) = first.with_scope(|scope| {
        let host = scope.new_host_object(None, 1, 2).unwrap();
        scope
            .set(&scope.global(), "host", &JsValue::Object(host))
            .unwrap();
        (
            scope.eval("({ host, self: globalThis })", "t").unwrap(),
            scope.eval("() => host", "t").unwrap(),
            scope.eval("throw { host }", "t").unwrap_err(),
        )
    });
    drop(first);
    assert_eq!(live_runtimes(), before + 1, "the values hold it");

    // Another realm refuses them, as it did while theirs was alive.
    let second = realm();
    second.with_scope(|scope| {
        assert!(scope.call(&function, &JsValue::Undefined, &[]).is_err());
        assert!(!scope.strict_equals(&object, &function));
    });
    drop(second);

    drop(object);
    drop(function);
    assert_eq!(live_runtimes(), before + 1, "the error holds it");
    drop(error);
    assert_eq!(live_runtimes(), before);
}

#[test]
fn nested_call_from_host_callback() {
    // A host function that calls back into JS through the scope it received:
    // the reentrancy pattern event dispatch uses.
    let realm = realm();
    realm.with_scope(|s| {
        let invoke: HostFn = Rc::new(|s, call| {
            let f = call.arg(0);
            let result = s.call(&f, &JsValue::Undefined, &[JsValue::Number(10.0)])?;
            Ok(result)
        });
        let func = s.new_function("invoke", 1, invoke).unwrap();
        s.set(&s.global(), "invoke", &JsValue::Object(func))
            .unwrap();
        let result = s.eval("invoke(x => x * 3)", "t").unwrap();
        assert!(matches!(result, JsValue::Number(n) if n == 30.0));
    });
}

#[test]
fn pump_jobs_runs_promise_reactions() {
    let realm = realm();
    realm.with_scope(|s| {
        s.eval(
            "globalThis.x = 0; Promise.resolve(41).then(v => { globalThis.x = v + 1; })",
            "t",
        )
        .unwrap();
        assert!(matches!(s.eval("x", "t").unwrap(), JsValue::Number(n) if n == 0.0));
    });
    assert!(realm.has_pending_jobs());
    assert!(realm.pump_jobs().is_empty());
    assert!(!realm.has_pending_jobs());
    realm.with_scope(|s| {
        assert!(matches!(s.eval("x", "t").unwrap(), JsValue::Number(n) if n == 42.0));
    });
}

#[test]
fn unhandled_rejections_are_tracked() {
    // A throw inside a reaction produces a rejected promise, not a job
    // error; it surfaces through the rejection tracker.
    let realm = realm();
    let seen = rejections_of(&realm);
    realm.with_scope(|s| {
        s.eval(
            "globalThis.p = Promise.resolve().then(function reaction() { throw new RangeError('late') })",
            "http://x/j.js",
        )
        .unwrap();
        s.pump_jobs();
        let seen = seen.take();
        assert_eq!(seen.len(), 1, "got {seen:?}");
        let rejection = &seen[0];
        assert!(!rejection.is_handled && !rejection.stands_in);
        // The very objects, not a rendering of them.
        assert!(s.strict_equals(&rejection.promise, &s.eval("p", "t").unwrap()));
        let reason = s.describe_unseen(&rejection.reason);
        assert_eq!(reason.name(), Some("RangeError"));
        assert_eq!(reason.to_string(), "late");
        assert_eq!(
            reason.stack().first().and_then(|f| f.function.as_deref()),
            Some("reaction")
        );
        // The same promise again, once something handles it.
        s.eval("p.catch(() => {})", "t").unwrap();
    });
    let handled = seen.take();
    assert_eq!(handled.len(), 1, "got {handled:?}");
    assert!(handled[0].is_handled);
}

#[test]
fn a_rejection_names_the_script_it_happened_in() {
    let realm = realm();
    let seen = rejections_of(&realm);
    let scripts = |source: &str| {
        realm.with_scope(|s| s.eval(source, "https://a.test/x.js").map(drop).unwrap());
        realm.pump_jobs();
        let seen = seen.take();
        seen.into_iter().map(|r| r.script).collect::<Vec<_>>()
    };
    let here = Some("https://a.test/x.js".to_owned());
    assert_eq!(scripts("Promise.reject(1)"), std::slice::from_ref(&here));
    assert_eq!(
        scripts("new Promise((_, reject) => reject(1))"),
        std::slice::from_ref(&here)
    );
    assert_eq!(
        scripts("[1].forEach(() => { Promise.reject(1).catch(() => {}) })"),
        [here.clone(), here],
        "found past the engine's own functions"
    );
    // The engine rejects these by itself.
    assert_eq!(scripts("Promise.resolve().then(() => { throw 1 })"), [None]);
    assert_eq!(scripts("(async () => { await 1; throw 1 })()"), [None]);
}

/// A script whose errors the page may not see fails without telling it, by any
/// of the ways that the engine would call the page's own code on the way.
#[test]
fn a_muted_script_fails_unseen() {
    const SPY: &str = r"
        globalThis.seen = [];
        const spy = (how) => ({ configurable: true, get() { seen.push(how); return 'x'; } });
        Error.prepareStackTrace = (error) => { seen.push('hook'); return 'forged'; };
        globalThis.hook = Error.prepareStackTrace;
        for (const E of [Error, TypeError, SyntaxError, ReferenceError]) {
            Object.defineProperty(E.prototype, 'name', spy('name'));
        }
        Object.defineProperty(Error.prototype, 'message', spy('message'));
        Object.defineProperty(Error.prototype, 'stack', spy('stack'));
        Object.setPrototypeOf(Error.prototype, new Proxy({}, {
            get(target, key) { seen.push('proxy ' + String(key)); },
        }));
        Object.prototype.toString = () => { seen.push('toString'); return 'x'; };
    ";
    let realm = realm();
    realm.with_scope(|s| {
        s.eval(SPY, "page.js").unwrap();
        let seen = || match s.eval("seen.splice(0).join()", "page.js").unwrap() {
            JsValue::String(seen) => seen,
            other => panic!("{other:?}"),
        };
        // The spies do work.
        s.eval("secret_1;", "other.js").unwrap_err();
        assert_ne!(seen(), "");
        for (source, message) in [
            ("secret_1;", "secret_1 is not defined"),
            ("secret 2", "expecting"),
            ("throw new TypeError('secret 3')", "secret 3"),
            (
                "throw Object.defineProperty(new Error(), 'message', { value: 'secret 4' })",
                "secret 4",
            ),
            ("throw 'secret 5'", "secret 5"),
            ("throw { secret: 6 }", "<a thrown object>"),
            ("throw Symbol('secret 7')", "<a thrown symbol>"),
        ] {
            let error = s.eval_muted(source, "other.js").unwrap_err();
            assert_eq!(seen(), "", "{source}");
            assert!(error.message().contains(message), "{source}: {error}");
            let oxidepage_js::JsError::Exception { value, .. } = &error else {
                panic!("{error:?}")
            };
            assert!(value.is_none());
        }
        // Where it happened is for the embedder to know.
        let error = s
            .eval_muted(
                "
  secret_1;",
                "other.js",
            )
            .unwrap_err();
        assert_eq!(
            error.stack().first().map(|f| (f.url.as_str(), f.line)),
            Some(("other.js", 2))
        );
        // The page has its hook back, or the one the script brought.
        let is_true = |source| matches!(s.eval(source, "page.js"), Ok(JsValue::Bool(true)));
        assert!(is_true("Error.prepareStackTrace === hook"));
        s.eval_muted("Error.prepareStackTrace = null", "other.js")
            .unwrap();
        assert!(is_true("Error.prepareStackTrace === null"));
        assert!(matches!(s.eval_muted("1 + 1", "other.js"), Ok(JsValue::Number(n)) if n == 2.0));
    });
}

/// The interrupt that ends a muted script does not end the clean-up after it.
#[test]
fn an_interrupted_muted_script_leaves_the_page_its_hook() {
    let realm = realm();
    let stopped = Rc::new(Cell::new(false));
    let stop = Rc::clone(&stopped);
    realm.set_interrupt(Some(Box::new(move || stop.get())));
    realm.with_scope(|s| {
        s.eval("Error.prepareStackTrace = () => 'mine'", "page.js")
            .unwrap();
        stopped.set(true);
        s.eval_muted("for (;;) {}", "other.js").unwrap_err();
        stopped.set(false);
        assert!(matches!(
            s.eval("typeof Error.prepareStackTrace", "page.js"),
            Ok(JsValue::String(kind)) if kind == "function"
        ));
    });
}

/// Describing an error calls nothing that the page has put in the way of it.
/// What lies before that is still read.
#[test]
fn describing_an_error_calls_no_script() {
    const PROXY: &str = "new Proxy({}, Object.fromEntries(Reflect.ownKeys(Reflect)
        .filter((trap) => typeof trap === 'string')
        .map((trap) => [trap, (...parts) => { seen.push(trap); return Reflect[trap](...parts); }])))";
    let ways = [
        (
            "a proxy up the chain",
            format!("Object.setPrototypeOf(Error.prototype, {PROXY})"),
        ),
        (
            "a proxy next to the error",
            format!("Object.setPrototypeOf(error, {PROXY})"),
        ),
        (
            "what the descriptor of an accessor inherits",
            "Object.defineProperty(Error.prototype, 'name', { get() { seen.push('name'); } });
             Object.defineProperty(Object.prototype, 'value', { get() { seen.push('value'); } })"
                .to_owned(),
        ),
    ];
    for (way, set) in ways {
        let realm = realm();
        realm.with_scope(|s| {
            let source = format!(
                "globalThis.seen = [];
                 delete Error.prototype.name;
                 const error = new Error('kept');
                 {set};
                 error"
            );
            let error = s.eval(&source, "page.js").unwrap();
            let told = s.describe_unseen(&error);
            let seen = s.eval("seen.join()", "page.js").unwrap();
            assert!(
                matches!(&seen, JsValue::String(seen) if seen.is_empty()),
                "{way}: {seen:?}"
            );
            assert_eq!((told.name(), told.message()), (None, "kept"), "{way}");
            assert_eq!(told.stack().len(), 1, "{way}");
        });
    }
}

/// The engine itself can fail on the way, and shows the page's hook the error
/// that it makes for that. Then the page's time is what the hook may take.
#[test]
fn what_runs_while_an_error_is_described_can_be_interrupted() {
    let realm = realm();
    let stopped = Rc::new(Cell::new(false));
    let stop = Rc::clone(&stopped);
    realm.set_interrupt(Some(Box::new(move || stop.get())));
    let files = std::collections::HashMap::from([(
        "app/self.js".to_owned(),
        "import * as self from './self.js';
         globalThis.unfinished = self;
         throw 0;
         export let name = 1;"
            .to_owned(),
    )]);
    realm.set_module_loader(Rc::new(MemModules { files }));
    realm.with_scope(|s| {
        s.eval_module("import './self.js'", "app/main.js").unwrap();
        s.pump_jobs();
        let error = s
            .eval(
                "delete Error.prototype.name;
                 const error = new Error('kept');
                 Object.setPrototypeOf(Error.prototype, unfinished);
                 globalThis.hook = 'not called';
                 Error.prepareStackTrace = () => {
                     hook = 'called';
                     for (let i = 0; i < 1e6; i++) {}
                     hook = 'done';
                 };
                 error",
                "page.js",
            )
            .unwrap();
        stopped.set(true);
        let told = s.describe_unseen(&error);
        stopped.set(false);
        assert_eq!(told.message(), "kept");
        let hook = s.eval("hook", "page.js").unwrap();
        assert!(
            matches!(&hook, JsValue::String(hook) if hook == "called"),
            "{hook:?}"
        );
    });
}

/// Who may know of an error goes by where the engine saw it made. Script can
/// give all errors another `stack`, which must not stand in for that when there
/// is none, or when time is up.
#[test]
fn the_place_of_an_error_is_never_what_script_says_it_is() {
    let realm = realm();
    let stopped = Rc::new(Cell::new(false));
    let stop = Rc::clone(&stopped);
    realm.set_interrupt(Some(Box::new(move || stop.get())));
    realm.with_scope(|s| {
        s.eval(
            "Object.defineProperty(Error.prototype, 'stack', { value: 'at f (forged.js:1:1)' });
             Promise.any([]).catch((error) => { globalThis.unplaced = error; });
             globalThis.placed = new Error('kept');",
            "page.js",
        )
        .unwrap();
        s.pump_jobs();
        let unplaced = s.eval("unplaced", "page.js").unwrap();
        assert_eq!(s.describe_unseen(&unplaced).stack(), []);

        let placed = s.eval("placed", "page.js").unwrap();
        // The engine asks whether to stop at every 10000th call. A description
        // takes the same few calls each time, so a round of them asks at one step
        // of the way, and the calls before it have the next round ask at another.
        for round in 0..16 {
            for _ in 0..round {
                s.eval("0", "page.js").unwrap();
            }
            stopped.set(true);
            for _ in 0..5_000 {
                let told = s.describe_unseen(&placed);
                assert_eq!(told.stack().len(), 1);
                assert_eq!(told.stack()[0].url, "page.js");
            }
            stopped.set(false);
        }
    });
}

/// With next to no stack left the page's hook cannot be taken away. Then the
/// script does not run, or the hook would be shown what it fails with.
///
/// The hook is shown something only if the recursion ends in the right few KiB,
/// and a step of it is 10 KiB or more, depending on the platform. So the limit is
/// moved on in small steps, over more than one of the recursion's.
#[test]
fn a_muted_script_does_not_run_in_sight_of_a_hook() {
    let (ran, refused) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    for shift in 0..64 {
        let realm = QuickJsEngine
            .new_realm(RealmOptions {
                max_stack_size: Some(128 * 1024 + shift * 512),
                ..RealmOptions::default()
            })
            .unwrap();
        realm.with_scope(|s| {
            let (ran, refused) = (Rc::clone(&ran), Rc::clone(&refused));
            let run = s
                .new_function(
                    "run",
                    0,
                    Rc::new(move |scope, _| {
                        let outcome = match scope.eval_muted("'secret", "other.js") {
                            Err(JsError::Engine(why)) if why.contains("no room left") => &refused,
                            _ => &ran,
                        };
                        outcome.set(outcome.get() + 1);
                        Ok(JsValue::Undefined)
                    }),
                )
                .unwrap();
            s.set(&s.global(), "run", &JsValue::Object(run)).unwrap();
            let seen = s
                .eval(
                    "globalThis.seen = [];
                     Error.prepareStackTrace = (error, frames) => {
                         if (error instanceof SyntaxError) seen.push(error.message);
                         return '';
                     };
                     const down = () => { try { down(); } catch {} try { run(); } catch {} };
                     down();
                     seen.join()",
                    "page.js",
                )
                .unwrap();
            assert!(
                matches!(&seen, JsValue::String(seen) if seen.is_empty()),
                "{shift}: {seen:?}"
            );
        });
    }
    assert!(ran.get() > 0 && refused.get() > 0, "{ran:?} {refused:?}");
}

#[test]
fn an_object_is_recognized_without_a_scope() {
    let realm = realm();
    let (one, same, other) = realm.with_scope(|s| {
        let get = |source| match s.eval(source, "t").unwrap() {
            JsValue::Object(object) => object,
            other => panic!("{other:?}"),
        };
        (get("globalThis.one = {}"), get("one"), get("({})"))
    });
    assert!(one.is(&same) && one.is(&one.clone()));
    assert!(!one.is(&other));
}

#[test]
fn scope_level_pump_jobs() {
    let realm = realm();
    realm.with_scope(|s| {
        s.eval(
            "globalThis.y = 0; Promise.resolve(7).then(v => { globalThis.y = v; })",
            "t",
        )
        .unwrap();
        assert!(s.pump_jobs().is_empty());
        assert!(matches!(s.eval("y", "t").unwrap(), JsValue::Number(n) if n == 7.0));
    });
}

/// The bare realm has the engine's own `queueMicrotask`, whose callback throws
/// out of the job itself — unlike a promise reaction, which rejects a promise.
#[test]
fn a_job_that_throws_does_not_stop_the_ones_behind_it() {
    const SOURCE: &str = "globalThis.log = [];\
         queueMicrotask(() => { log.push(1); throw new TypeError('first'); });\
         queueMicrotask(() => { log.push(2); });\
         queueMicrotask(() => { log.push(3); throw 'second'; });\
         queueMicrotask(() => { log.push(4); });";
    let check = |errors: Vec<oxidepage_js::JsError>, s: &dyn oxidepage_js::JsScope| {
        let seen: Vec<_> = errors.iter().map(|e| (e.name(), e.to_string())).collect();
        assert_eq!(
            seen,
            [(Some("TypeError"), "first".into()), (None, "second".into())]
        );
        assert!(matches!(s.eval("log.join()", "t").unwrap(), JsValue::String(l) if l == "1,2,3,4"));
    };
    let realm = realm();
    realm.with_scope(|s| {
        s.eval(SOURCE, "t").unwrap();
        check(s.pump_jobs(), s);
        s.eval(SOURCE, "t").unwrap();
    });
    let errors = realm.pump_jobs();
    realm.with_scope(|s| check(errors, s));
}

/// Running out of the script budget is the one error a promise reaction throws
/// out of its job, because script must not be able to catch it.
#[test]
fn an_interrupted_reaction_is_reported_and_the_queue_goes_on() {
    let realm = realm();
    realm.with_scope(|s| {
        s.eval(
            "Promise.resolve().then(() => { for (;;) {} }).catch(() => { globalThis.caught = 1 });\
             Promise.resolve().then(() => { globalThis.after = 1 });",
            "t",
        )
        .unwrap();
    });
    // Only now, so that the one interrupt lands in the loop.
    let interrupted = Cell::new(false);
    realm.set_interrupt(Some(Box::new(move || !interrupted.replace(true))));
    let errors = realm.pump_jobs();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].to_string().contains("interrupted"), "{errors:?}");
    realm.with_scope(|s| {
        assert!(matches!(
            s.eval("typeof caught + after", "t").unwrap(),
            JsValue::String(v) if v == "undefined1"
        ));
    });
}

/// The engine holds on to what a job threw. Tearing the realm down has to
/// release it before the runtime goes, or QuickJS aborts the process.
#[test]
fn a_host_object_thrown_by_a_job_is_released_with_the_realm() {
    let realm = realm();
    realm.with_scope(|s| {
        let host = s.new_host_object(None, 7, 42).unwrap();
        s.set(&s.global(), "host", &JsValue::Object(host)).unwrap();
        s.eval("queueMicrotask(() => { throw host; })", "t")
            .unwrap();
        assert_eq!(s.pump_jobs().len(), 1);
    });
    drop(realm);
}

/// Whoever reads a rejection reason reports it, so the tracker must not go on
/// calling the same promise unhandled.
#[test]
fn reading_a_rejection_reason_marks_the_promise_handled() {
    let realm = realm();
    let seen = rejections_of(&realm);
    realm.with_scope(|s| {
        let promise = s.eval("Promise.reject(new Error('mine'))", "t").unwrap();
        assert_eq!(s.promise_rejection(&promise).unwrap().to_string(), "mine");
    });
    let handled: Vec<_> = seen.take().iter().map(|r| r.is_handled).collect();
    assert_eq!(handled, [false, true]);
}

#[test]
fn memory_limit_is_enforced() {
    let realm = QuickJsEngine
        .new_realm(RealmOptions {
            memory_limit: Some(2 * 1024 * 1024),
            ..RealmOptions::default()
        })
        .unwrap();
    realm.with_scope(|s| {
        let err = s.eval(
            "const chunks = []; for (;;) { chunks.push(new Array(65536).fill(1)); }",
            "t",
        );
        assert!(err.is_err(), "allocation loop must hit the memory limit");
    });
}

#[test]
fn a_script_that_does_not_parse_is_told_from_one_that_threw() {
    realm().with_scope(|s| {
        for source in ["}", "let a; let a;", "import 'x'", "\n\nf(", "'\\u{'"] {
            let error = s.eval(source, "https://x/a.js").unwrap_err();
            assert!(error.is_unparsed_script(), "{source}: {}", error.rendered());
        }
        for source in [
            "eval('}')",
            "(0, eval)('}')",
            "new Function('}')",
            "JSON.parse('}')",
            "new RegExp('(')",
            "throw new SyntaxError('x')",
            "(() => { throw new SyntaxError('x'); })()",
            "throw 1",
            "undeclared",
        ] {
            let error = s.eval(source, "https://x/a.js").unwrap_err();
            assert!(
                !error.is_unparsed_script(),
                "{source}: {}",
                error.rendered()
            );
        }
    });
}

#[test]
fn interrupt_stops_runaway_script() {
    let realm = realm();
    let calls = Rc::new(Cell::new(0u32));
    let calls_in_handler = Rc::clone(&calls);
    realm.set_interrupt(Some(Box::new(move || {
        calls_in_handler.set(calls_in_handler.get() + 1);
        calls_in_handler.get() > 8
    })));
    realm.with_scope(|s| {
        let err = s.eval("for (;;) {}", "t");
        assert!(err.is_err(), "infinite loop must be interrupted");
    });
    assert!(calls.get() > 8);
    realm.set_interrupt(None);
    // The realm stays usable after an interrupt.
    realm.with_scope(|s| {
        assert!(matches!(s.eval("1", "t").unwrap(), JsValue::Number(n) if n == 1.0));
    });
}

/// A realm's native-stack budget must be anchored where it is *entered*, not
/// where it happened to be *created*.
///
/// QuickJS snapshots the stack ceiling in `JS_NewRuntime`, and rquickjs's
/// `update_stack_top` is compiled out without the `parallel` feature — so
/// before `QuickJsRealm::anchor_stack` a realm created deep in the stack ran
/// with `max_stack_size + (creation_depth - entry_depth)`, an unbounded
/// budget. With one runtime per world (ADR-0033) worlds are routinely created
/// deep, and the overshoot is what would turn nested cross-world delivery into
/// a native stack overflow instead of a clean `RangeError`.
#[test]
fn a_realm_created_deep_in_the_stack_runs_with_its_own_budget() {
    fn recursion_depth(realm: &QuickJsRealm) -> f64 {
        realm.with_scope(|s| {
            let v = s
                .eval(
                    "globalThis.d = 0; function f() { d++; return f(); } \
                     try { f() } catch (e) {} d",
                    "probe",
                )
                .unwrap();
            s.coerce_number(&v).unwrap()
        })
    }

    // Recurse to push the stack pointer down, then build the realm there.
    #[inline(never)]
    fn create_at_depth(frames: usize) -> QuickJsRealm {
        let mut pad = [0u8; 8192];
        std::hint::black_box(&mut pad);
        if frames == 0 {
            QuickJsEngine.new_realm(RealmOptions::default()).unwrap()
        } else {
            create_at_depth(frames - 1)
        }
    }

    let shallow = recursion_depth(&QuickJsEngine.new_realm(RealmOptions::default()).unwrap());
    // ~64 * 8 KiB = 512 KiB below the shallow realm's creation point.
    let deep = recursion_depth(&create_at_depth(64));

    // Unfixed this measured 1.53x. Allow a little slack for frame-layout
    // differences between builds, but nothing like half a megabyte's worth.
    let ratio = deep / shallow;
    assert!(
        (0.9..=1.1).contains(&ratio),
        "stack budget must not track creation depth (shallow {shallow}, deep {deep}, ratio {ratio:.2})"
    );
}

#[test]
fn finalized_host_objects_are_reported() {
    let realm = realm();
    realm.with_scope(|s| {
        let host = s.new_host_object(None, 3, 12).unwrap();
        s.set(&s.global(), "keep", &JsValue::Object(host)).unwrap();
        s.set(&s.global(), "keep", &JsValue::Null).unwrap();
    });
    realm.run_gc();
    let finalized = realm.take_finalized();
    assert!(
        finalized.contains(&(3, 12)),
        "expected (3, 12) in {finalized:?}"
    );
    // Drained: a second take reports nothing.
    assert!(realm.take_finalized().is_empty());
}

/// A brand-check miss is a normal outcome — the bindings probe arbitrary
/// script values — and must leave the context clean. The engine's own check
/// throws a TypeError on a miss and reports it as a plain `false`; if that
/// exception stays pending it is picked up by the *next* thing that inspects
/// the context, surfacing as a stack-less "RustClass object expected" against
/// whichever innocent script ran afterwards.
/// Probing a value that is not a host object makes no error, so a page's own
/// `Error.prepareStackTrace` never hears of the engine's brand checks.
#[test]
fn host_payload_miss_calls_no_page_hook() {
    let r = realm();
    r.with_scope(|s| {
        let host = s.new_host_object(None, 7, 1).unwrap();
        assert_eq!(s.host_payload(&JsValue::Object(host)), Some((7, 1)));
        s.eval(
            "globalThis.calls = 0; Error.prepareStackTrace = () => { calls++; return ''; };",
            "t.js",
        )
        .unwrap();
        for source in ["({})", "[]", "(() => 0)", "new Map()", "new Proxy({}, {})"] {
            let value = s.eval(source, "t.js").unwrap();
            assert_eq!(s.host_payload(&value), None, "{source}");
        }
        assert_eq!(s.eval("calls", "t.js").unwrap().as_number(), Some(0.0));
        s.eval("new Error('x').stack", "t.js").unwrap();
        assert!(
            matches!(s.eval("calls > 0", "t.js").unwrap(), JsValue::Bool(true)),
            "the hook the test watches does work"
        );
    });
}

#[test]
fn host_payload_miss_leaves_no_pending_exception() {
    let realm = realm();
    realm.with_scope(|s| {
        let plain = s.eval("({})", "t").unwrap();
        assert_eq!(s.host_payload(&plain), None);
        // A proxy over a plain object: the unwrap loop probes both links.
        let proxied = s.eval("new Proxy({}, {})", "t").unwrap();
        assert_eq!(s.host_payload(&proxied), None);

        s.eval("Promise.resolve().then(() => { globalThis.ran = 1 })", "t")
            .unwrap();
        let errors = s.pump_jobs();
        assert!(matches!(s.eval("ran", "t").unwrap(), JsValue::Number(n) if n == 1.0));
        assert!(
            errors.is_empty(),
            "brand-check miss poisoned the context: {errors:?}"
        );
    });
}

#[test]
fn strict_equals_preserves_object_identity() {
    let realm = realm();
    realm.with_scope(|s| {
        let a = s.eval("globalThis.obj = {}; obj", "t").unwrap();
        let b = s.eval("obj", "t").unwrap();
        let c = s.eval("({})", "t").unwrap();
        assert!(s.strict_equals(&a, &b));
        assert!(!s.strict_equals(&a, &c));
        assert!(s.strict_equals(&JsValue::Number(1.0), &JsValue::Number(1.0)));
        assert!(!s.strict_equals(&JsValue::Number(1.0), &JsValue::String("1".into())));
    });
}

#[test]
fn a_new_array_calls_no_setter_of_the_page() {
    let realm = realm();
    realm.with_scope(|s| {
        s.eval(
            "globalThis.calls = 0;
             Object.defineProperty(Array.prototype, 0, { set() { calls++; }, configurable: true });",
            "t",
        )
        .unwrap();
        let array = s.new_array(&[JsValue::Number(7.0)]).unwrap();
        s.set(&s.global(), "array", &JsValue::Object(array))
            .unwrap();
        let answer = s.eval("`${calls} ${JSON.stringify(array)}`", "t").unwrap();
        assert!(matches!(answer, JsValue::String(v) if v == "0 [7]"));
    });
}

#[test]
fn arrays_and_accessors() {
    let realm = realm();
    realm.with_scope(|s| {
        let arr = s
            .new_array(&[JsValue::Number(1.0), JsValue::String("two".into())])
            .unwrap();
        assert_eq!(s.array_length(&arr).unwrap(), 2);
        assert!(matches!(s.array_get(&arr, 1).unwrap(), JsValue::String(v) if v == "two"));
        assert!(s.is_array(&JsValue::Object(arr)));

        // Accessor property via define_property.
        let obj = s.new_object().unwrap();
        let getter: HostFn = Rc::new(|_s, _c| Ok(JsValue::Number(5.0)));
        let getter = s.new_function("get x", 0, getter).unwrap();
        s.define_property(
            &obj,
            "x",
            PropertyDef::Accessor {
                getter: Some(&JsValue::Object(getter)),
                setter: None,
                enumerable: true,
                configurable: true,
            },
        )
        .unwrap();
        s.set(&s.global(), "acc", &JsValue::Object(obj)).unwrap();
        assert!(matches!(s.eval("acc.x", "t").unwrap(), JsValue::Number(n) if n == 5.0));
    });
}

#[test]
fn coercions() {
    let realm = realm();
    realm.with_scope(|s| {
        let obj = s.eval("({ toString: () => 'coerced' })", "t").unwrap();
        assert_eq!(s.coerce_string(&obj).unwrap(), "coerced");
        assert_eq!(
            s.coerce_number(&JsValue::String("41".into())).unwrap(),
            41.0
        );
        assert_eq!(s.coerce_string(&JsValue::Number(1.5)).unwrap(), "1.5");
        assert!(
            s.coerce_number(&JsValue::String("nope".into()))
                .unwrap()
                .is_nan()
        );
    });
}

// === ES modules (Phase 3) ===

struct MemModules {
    files: std::collections::HashMap<String, String>,
}

impl oxidepage_js::ModuleSource for MemModules {
    fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, String> {
        // Resolve `./name` relative to the referrer's directory; bare names
        // are returned verbatim.
        if let Some(rel) = specifier.strip_prefix("./") {
            let base = referrer.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
            Ok(format!("{base}/{rel}"))
        } else {
            Ok(specifier.to_owned())
        }
    }
    fn load(&self, url: &str) -> Result<oxidepage_js::ModuleText, String> {
        // `from => to` is a redirect.
        let found_at = match self
            .files
            .get(url)
            .and_then(|text| text.strip_prefix("=> "))
        {
            Some(target) => target,
            None => url,
        };
        self.files
            .get(found_at)
            .map(|source| oxidepage_js::ModuleText {
                source: source.clone(),
                url: found_at.to_owned(),
            })
            .ok_or_else(|| format!("module not found: {url}"))
    }
}

#[test]
fn the_imports_of_a_module_are_found_without_running_it() {
    let imports = |source: &str| {
        let limits = RealmOptions {
            memory_limit: Some(4 << 20),
            ..RealmOptions::default()
        };
        oxidepage_js::module_imports(source, limits).join(" ")
    };
    for (source, expected) in [
        ("export const a = 1", ""),
        (
            "import a, { b as c } from './a.js'; import * as d from 'd'; import './e.js';
             export * from '/f.js'; export { g } from \"https://g.test/\"; a(c, d)",
            "./a.js d ./e.js /f.js https://g.test/",
        ),
        // Only what cannot be done without.
        (
            "import('./a.js'); const s = 'import \"./b.js\"' // import './c.js'",
            "",
        ),
        ("throw 1; import './a.js'", "./a.js"),
        // Literals that the parser has the help of another part of the engine for.
        ("import './a.js'; /[/'\"]import/gu.test('')", "./a.js"),
        (
            "import './a.js'; 10n ** 2n; `${1}`; class A { #b = 1 }",
            "./a.js",
        ),
        (
            "import './a.js'; await 1; for await (const a of []);",
            "./a.js",
        ),
        ("import './a.js'; )", ""),
        ("import", ""),
        ("", ""),
        ("import './\u{1f600}.js'", "./\u{1f600}.js"),
    ] {
        assert_eq!(imports(source), expected, "{source}");
    }
    // One that is too much for the engine is nobody's downfall.
    assert_eq!(imports(&format!("import 'a'; {}", "[".repeat(1 << 20))), "");
    assert_eq!(
        imports(&format!("import 'a'; '{}'", "x".repeat(8 << 20))),
        ""
    );
}

/// `import_module` goes by the realm's own list of modules, as `import` does.
#[test]
fn a_module_is_loaded_and_evaluated_once() {
    let realm = realm();
    let file = |url: &str, text: &str| (url.to_owned(), text.to_owned());
    let files = std::collections::HashMap::from([
        file("app/a.js", "log.push('a'); export default 1"),
        file("app/uses-a.js", "import './a.js'; log.push('uses a')"),
        file("app/old.js", "=> lib/new.js"),
        file(
            "lib/new.js",
            "import './part.js'; log.push(import.meta.url)",
        ),
        file("lib/part.js", "log.push('part')"),
        file(
            "app/throws.js",
            "log.push('throws'); throw new Error('own')",
        ),
        file("app/uses-missing.js", "import './missing.js'"),
    ]);
    realm.set_module_loader(Rc::new(MemModules { files }));
    realm.with_scope(|s| {
        s.eval("globalThis.log = []", "t").unwrap();
        let import = |url: &str| {
            let promise = s.import_module(url).unwrap();
            assert!(s.pump_jobs().is_empty());
            let error = s.promise_rejection(&promise);
            let log = s.eval("log.splice(0).join()", "t").unwrap();
            let JsValue::String(log) = log else {
                panic!("{log:?}");
            };
            (log.to_string(), error.map(|error| error.to_string()))
        };
        let ran = |log: &str| (log.to_owned(), None);
        assert!(!realm.has_module("app/a.js"));
        assert_eq!(import("app/uses-a.js"), ran("a,uses a"));
        assert!(realm.has_module("app/a.js") && realm.has_module("app/uses-a.js"));
        assert_eq!(import("app/a.js"), ran(""));
        // Known by the address it was asked for with, and at home where it is.
        assert_eq!(import("app/old.js"), ran("part,lib/new.js"));
        assert_eq!(import("app/old.js"), ran(""));
        assert!(realm.has_module("app/old.js") && !realm.has_module("lib/new.js"));

        // It has run, and that is what it came to.
        let own = Some("own".to_owned());
        assert_eq!(import("app/throws.js"), ("throws".to_owned(), own.clone()));
        assert_eq!(import("app/throws.js"), (String::new(), own));
        assert!(realm.has_module("app/throws.js"));
        for url in ["app/missing.js", "app/uses-missing.js"] {
            assert!(import(url).1.is_some(), "{url}");
            assert!(!realm.has_module(url), "{url}");
        }
    });
}

/// A module that can never be declared is found out once. Every import of it
/// fails with the same exception, and one of a module that imports it with the
/// first that there is on the way from there.
#[test]
fn what_is_wrong_with_a_module_is_remembered() {
    use oxidepage_js::ModuleSource;

    /// Loads from memory, and says what it was asked for.
    struct Counted {
        files: MemModules,
        asked: Rc<std::cell::RefCell<Vec<String>>>,
    }
    impl ModuleSource for Counted {
        fn resolve(&self, referrer: &str, specifier: &str) -> Result<String, String> {
            if specifier == "bare" {
                return Err("names nothing".to_owned());
            }
            self.files.resolve(referrer, specifier)
        }
        fn load(&self, url: &str) -> Result<oxidepage_js::ModuleText, String> {
            self.asked.borrow_mut().push(url.to_owned());
            self.files.load(url)
        }
    }
    let realm = realm();
    let file = |url: &str, text: &str| (url.to_owned(), text.to_owned());
    let files = std::collections::HashMap::from([
        file("app/broken.js", ")"),
        file("app/worse.js", "%"),
        file("app/bare.js", "import 'bare'; import './broken.js'"),
        file("app/uses-broken.js", "import './broken.js'"),
        // Each finds the error of the other's first.
        file("app/one.js", "import './two.js'; import './broken.js'"),
        file("app/two.js", "import './one.js'; import './worse.js'"),
        file("app/uses-missing.js", "import './missing.js'"),
        file(
            "app/dynamic.js",
            "import('bare').catch((e) => errors.push(e))",
        ),
    ]);
    let asked = Rc::default();
    realm.set_module_loader(Rc::new(Counted {
        files: MemModules { files },
        asked: Rc::clone(&asked),
    }));
    realm.with_scope(|s| {
        // The numbers of the exceptions, in the order they were first seen in.
        s.eval(
            "globalThis.errors = []; globalThis.seen = [];
             globalThis.number = () => errors.splice(0).map((e) => {
                 if (!seen.includes(e)) seen.push(e);
                 return e.name + seen.indexOf(e);
             }).join()",
            "t",
        )
        .unwrap();
        let import = |url: &str| {
            s.eval(
                &format!("import('./{url}').catch((e) => errors.push(e)); 0"),
                "app/t.js",
            )
            .unwrap();
            assert!(s.pump_jobs().is_empty());
            let JsValue::String(errors) = s.eval("number()", "t").unwrap() else {
                panic!("no string");
            };
            (errors.to_string(), asked.take().join(" "))
        };
        let gives = |error: &str, asked: &str| (error.to_owned(), asked.to_owned());
        assert_eq!(import("broken.js"), gives("SyntaxError0", "app/broken.js"));
        assert_eq!(import("broken.js"), gives("SyntaxError0", ""));
        assert!(realm.has_module("app/broken.js"));
        for asked in ["app/uses-broken.js", ""] {
            assert_eq!(import("uses-broken.js"), gives("SyntaxError0", asked));
        }
        for asked in ["app/bare.js", ""] {
            assert_eq!(import("bare.js"), gives("TypeError1", asked));
        }
        let all = "app/one.js app/two.js app/worse.js";
        assert_eq!(import("one.js"), gives("SyntaxError2", all));
        assert_eq!(import("two.js"), gives("SyntaxError0", ""));
        assert_eq!(import("one.js"), gives("SyntaxError2", ""));

        // It may be there the next time.
        let both = "app/uses-missing.js app/missing.js";
        assert_eq!(import("uses-missing.js"), gives("TypeError3", both));
        assert_eq!(import("uses-missing.js"), gives("TypeError4", both));
        // Not the fault of the module that calls `import()`.
        assert_eq!(import("dynamic.js"), gives("TypeError5", "app/dynamic.js"));
        assert_eq!(import("dynamic.js"), gives("", ""));
    });
}

#[test]
fn the_scripts_on_the_stack_are_known_by_name() {
    let realm = realm();
    let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
    let ours = Rc::clone(&seen);
    realm.with_scope(|s| {
        let look = s
            .new_function(
                "look",
                0,
                Rc::new(move |s, _| {
                    ours.replace(s.scripts_on_stack());
                    Ok(JsValue::Undefined)
                }),
            )
            .unwrap();
        s.set(&s.global(), "look", &JsValue::Object(look)).unwrap();
        s.eval("function inner() { eval('look()') }", "inner.js")
            .unwrap();
        s.eval("[1].forEach(() => inner())", "outer.js").unwrap();
    });
    let seen = seen.take();
    let named: Vec<_> = seen.iter().filter(|name| !name.starts_with('<')).collect();
    assert_eq!(named[..2], ["inner.js", "outer.js"], "{seen:?}");
    assert!(seen[0].starts_with('<'), "{seen:?}");
}

#[test]
fn module_with_static_import_and_import_meta_url() {
    let realm = realm();
    let mut files = std::collections::HashMap::new();
    files.insert(
        "app/dep.js".to_owned(),
        "export const value = 40; export const url = import.meta.url;".to_owned(),
    );
    realm.set_module_loader(Rc::new(MemModules { files }));

    let entry = r#"
        import { value, url } from './dep.js';
        globalThis.result = value + 2;
        globalThis.nestedUrl = url;
        globalThis.metaUrl = import.meta.url;
    "#;
    realm.with_scope(|s| {
        let promise = s.eval_module(entry, "app/main.js").expect("module eval");
        // Synchronous module (no top-level await) settles immediately.
        s.pump_jobs();
        assert_eq!(
            s.promise_state(&promise),
            Some(oxidepage_js::PromiseState::Fulfilled)
        );
        assert!(matches!(s.eval("globalThis.result", "t").unwrap(), JsValue::Number(n) if n == 42.0));
        assert!(
            matches!(s.eval("globalThis.metaUrl", "t").unwrap(), JsValue::String(u) if u == "app/main.js")
        );
        // The path rquickjs is pinned for (ADR-0004).
        assert!(
            matches!(s.eval("globalThis.nestedUrl", "t").unwrap(), JsValue::String(u) if u == "app/dep.js")
        );
    });
}

#[test]
fn lone_surrogate_string_imports_lossy() {
    let realm = realm();
    realm.with_scope(|s| {
        // An unpaired surrogate imports as U+FFFD in place, not as the empty
        // string (which `unwrap_or_default()` used to yield).
        let v = s
            .eval("'abc' + String.fromCharCode(0xD800) + 'def'", "t")
            .unwrap();
        assert!(
            matches!(v, JsValue::String(ref x) if x == "abc\u{FFFD}def"),
            "got {v:?}"
        );
        // A valid surrogate pair round-trips unchanged.
        let v2 = s
            .eval("'x' + String.fromCharCode(0xD83D, 0xDE00) + 'y'", "t")
            .unwrap();
        assert!(
            matches!(v2, JsValue::String(ref x) if x == "x\u{1F600}y"),
            "got {v2:?}"
        );
    });
}

#[test]
fn exception_splits_into_name_message_and_frames() {
    let realm = realm();
    realm.with_scope(|s| {
        let err = s
            .eval(
                "function inner(){ [1].forEach(function cb(){ throw new TypeError('boom') }) }\n\
                 function outer(){ inner() }\n\
                 outer()",
                "http://x/t.js",
            )
            .unwrap_err();
        assert_eq!(err.name(), Some("TypeError"));
        assert_eq!(err.to_string(), "boom");
        let functions: Vec<_> = err
            .stack()
            .iter()
            .map(|f| f.function.as_deref().unwrap_or(""))
            .collect();
        // Innermost first, and `forEach`'s native frame is gone.
        assert_eq!(functions, ["cb", "inner", "outer", "<eval>"]);
        assert!(err.stack().iter().all(|f| f.url == "http://x/t.js"));
        assert_eq!(err.stack()[0].line, 1);
        assert!(err.stack()[0].column > 0);
        // `rendered()` puts the two halves back together.
        let rendered = err.rendered();
        assert!(
            rendered.starts_with("boom\n    at cb (http://x/t.js:1:"),
            "{rendered}"
        );
    });
}

/// Columns count from 1 on every line. The protocol layer subtracts one.
#[test]
fn a_frame_column_is_one_based_on_every_line() {
    let realm = realm();
    realm.with_scope(|s| {
        for (source, line) in [("throw new Error()", 1), ("\nthrow new Error()", 2)] {
            let err = s.eval(source, "t").unwrap_err();
            let frame = &err.stack()[0];
            // At `Error`.
            assert_eq!((frame.line, frame.column), (line, 11), "{source:?}");
        }
    });
}

#[test]
fn a_thrown_non_error_has_no_name_or_stack() {
    let realm = realm();
    realm.with_scope(|s| {
        let err = s.eval("throw 'plain'", "t").unwrap_err();
        assert_eq!(err.name(), None);
        assert_eq!(err.to_string(), "plain");
        assert!(err.stack().is_empty());
    });
}

#[test]
fn value_kind_separates_the_object_subtypes() {
    let realm = realm();
    realm.with_scope(|s| {
        let kind = |src: &str| s.value_kind(&s.eval(src, "t").unwrap());
        assert_eq!(kind("undefined"), ValueKind::Undefined);
        assert_eq!(kind("null"), ValueKind::Null);
        assert_eq!(kind("true"), ValueKind::Bool);
        assert_eq!(kind("1.5"), ValueKind::Number);
        assert_eq!(kind("'s'"), ValueKind::String);
        assert_eq!(kind("10n"), ValueKind::BigInt);
        assert_eq!(kind("Symbol('d')"), ValueKind::Symbol);
        assert_eq!(kind("(function f(){})"), ValueKind::Function);
        assert_eq!(kind("(class C {})"), ValueKind::Function);
        assert_eq!(kind("[1]"), ValueKind::Array);
        assert_eq!(kind("new TypeError('x')"), ValueKind::Error);
        assert_eq!(kind("Promise.resolve()"), ValueKind::Promise);
        assert_eq!(kind("({})"), ValueKind::Object);
        assert_eq!(kind("new Date()"), ValueKind::Object);
    });
}

#[test]
fn symbol_description_reads_what_tostring_cannot() {
    let realm = realm();
    realm.with_scope(|s| {
        let sym = s.eval("Symbol('desc')", "t").unwrap();
        // The reason this primitive exists: `ToString` on a symbol throws.
        assert!(s.coerce_string(&sym).is_err());
        assert_eq!(s.symbol_description(&sym).as_deref(), Some("desc"));
        let bare = s.eval("Symbol()", "t").unwrap();
        assert_eq!(s.symbol_description(&bare), None);
        assert_eq!(s.symbol_description(&JsValue::Number(1.0)), None);
    });
}

#[test]
fn own_enumerable_keys_are_object_keys() {
    let realm = realm();
    realm.with_scope(|s| {
        let obj = s
            .eval(
                "const o = { b: 1, a: 2, 2: 'two', 1: 'one' };\n\
                 Object.defineProperty(o, 'hidden', { value: 3, enumerable: false });\n\
                 o[Symbol('s')] = 4;\n\
                 Object.setPrototypeOf(o, { inherited: 5 });\n\
                 o",
                "t",
            )
            .unwrap();
        let JsValue::Object(obj) = obj else {
            panic!("expected an object");
        };
        // Integer-like keys ascending first, then insertion order — and
        // nothing non-enumerable, symbol-keyed or inherited.
        let (keys, total) = s.own_enumerable_keys(&obj, 100).unwrap();
        assert_eq!(keys, ["1", "2", "b", "a"]);
        assert_eq!(total, 4);
        // The limit bounds what is *materialized*, but the total is still
        // reported, so a caller can truncate honestly.
        let (keys, total) = s.own_enumerable_keys(&obj, 2).unwrap();
        assert_eq!(keys, ["1", "2"]);
        assert_eq!(total, 4);
        assert_eq!(s.own_enumerable_keys(&obj, 0).unwrap(), (Vec::new(), 4));
    });
}

#[test]
fn capture_stack_sees_the_caller_from_a_host_callback() {
    let realm = realm();
    let seen: Rc<std::cell::RefCell<Vec<String>>> = Rc::default();
    let sink = Rc::clone(&seen);
    realm.with_scope(|s| {
        // Nothing on the JS stack yet.
        assert!(s.capture_stack().is_empty());
        let probe: HostFn = Rc::new(move |scope, _call| {
            sink.borrow_mut().extend(
                scope
                    .capture_stack()
                    .into_iter()
                    .map(|f| format!("{}@{}:{}", f.function.unwrap_or_default(), f.url, f.line)),
            );
            Ok(JsValue::Undefined)
        });
        let f = s.new_function("probe", 0, probe).unwrap();
        let global = s.global();
        s.set(&global, "probe", &JsValue::Object(f)).unwrap();
        s.eval("function caller(){ probe() }\ncaller()", "http://x/p.js")
            .unwrap();
    });
    let seen = seen.borrow();
    assert_eq!(
        seen.as_slice(),
        ["caller@http://x/p.js:1", "<eval>@http://x/p.js:2"],
        "capture_stack must drop the native frame and keep the JS callers"
    );
}

#[test]
fn capture_location_is_the_innermost_frame() {
    let realm = realm();
    let seen: Rc<std::cell::RefCell<Vec<Option<oxidepage_js::StackFrame>>>> = Rc::default();
    let sink = Rc::clone(&seen);
    realm.with_scope(|s| {
        assert!(s.capture_location().is_none());
        let probe: HostFn = Rc::new(move |scope, _call| {
            sink.borrow_mut().push(scope.capture_location());
            Ok(JsValue::Undefined)
        });
        let f = s.new_function("probe", 0, probe).unwrap();
        let global = s.global();
        s.set(&global, "probe", &JsValue::Object(f)).unwrap();
        s.eval("function caller(){ probe() }\ncaller()", "http://x/p.js")
            .unwrap();
    });
    let seen = seen.borrow();
    let frame = seen[0].as_ref().expect("a frame");
    assert_eq!(frame.function.as_deref(), Some("caller"));
    assert_eq!(frame.url, "http://x/p.js");
}

#[test]
fn a_thrown_symbol_is_named_and_leaves_no_pending_exception() {
    let realm = realm();
    realm.with_scope(|s| {
        // `ToString` on a symbol throws; naming it must not leave *that*
        // exception pending for unrelated script to be blamed for.
        let err = s.eval("throw Symbol('boom')", "t").unwrap_err();
        assert_eq!(err.to_string(), "Symbol(boom)");
        assert!(matches!(s.eval("1 + 1", "t").unwrap(), JsValue::Number(n) if n == 2.0));
        let err = s.eval("throw Symbol()", "t").unwrap_err();
        assert_eq!(err.to_string(), "Symbol()");
    });
}

#[test]
fn capture_stack_leaves_no_pending_exception() {
    let realm = realm();
    realm.with_scope(|s| {
        s.eval("globalThis.x = 1", "t").unwrap();
        let _ = s.capture_stack();
        // A stack capture that left a pending exception would surface here,
        // blamed on unrelated script.
        assert!(matches!(s.eval("x + 1", "t").unwrap(), JsValue::Number(n) if n == 2.0));
    });
}

#[test]
fn buffer_bytes_reads_a_buffer_and_a_views_own_window() {
    let realm = realm();
    realm.with_scope(|s| {
        let bytes = |source: &str| s.buffer_bytes(&s.eval(source, "t").unwrap());
        assert_eq!(
            bytes("new Uint8Array([1, 2, 255]).buffer"),
            Some(vec![1, 2, 255])
        );
        assert_eq!(
            bytes("new Uint8Array([1, 2, 3, 4]).subarray(1, 3)"),
            Some(vec![2, 3])
        );
        assert_eq!(
            bytes("new Uint8Array(new Uint16Array([0x0102, 0x0304]).buffer, 0, 4)")
                .map(|b| b.len()),
            Some(4)
        );
        assert_eq!(bytes("new Uint16Array(3)"), Some(vec![0; 6]));
        assert_eq!(bytes("new ArrayBuffer(0)"), Some(Vec::new()));
        assert_eq!(bytes("new Uint8Array(0)"), Some(Vec::new()));
        for other in [
            "[1, 2]",
            "'text'",
            "({ byteLength: 4 })",
            "new DataView(new ArrayBuffer(2))",
            "new SharedArrayBuffer(4)",
            "new Uint8Array(new SharedArrayBuffer(4))",
        ] {
            assert_eq!(bytes(other), None, "{other}");
        }
    });
}

#[test]
fn buffer_bytes_of_a_detached_buffer_is_empty_and_leaves_nothing_pending() {
    let realm = realm();
    realm.with_scope(|s| {
        for source in [
            "(() => { const b = new ArrayBuffer(4); b.transfer(); return b; })()",
            "(() => { const v = new Uint8Array(4); v.buffer.transfer(); return v; })()",
            "(() => { const b = new ArrayBuffer(8, { maxByteLength: 8 }); \
               const v = new Uint8Array(b, 4); b.resize(0); return v; })()",
        ] {
            let value = s.eval(source, "t").unwrap();
            assert_eq!(s.buffer_bytes(&value), Some(Vec::new()), "{source}");
            assert!(matches!(s.eval("1 + 1", "t").unwrap(), JsValue::Number(n) if n == 2.0));
        }
    });
}

#[test]
fn class_id_sees_through_prototypes() {
    let realm = realm();
    realm.with_scope(|s| {
        let id = |source: &str| s.class_id(&s.eval(source, "t").unwrap());
        assert_eq!(id("1"), 0);
        assert_eq!(id("null"), 0);
        assert_eq!(id("new (class A {})"), id("({})"));
        assert_eq!(id("Object.create(Date.prototype)"), id("({})"));
        assert_eq!(
            id("Object.setPrototypeOf(new Map(), null)"),
            id("new Map()")
        );
        assert_ne!(id("new Map()"), id("({})"));
        assert_ne!(id("new Proxy({}, {})"), id("({})"));
        assert_ne!(id("Promise.resolve()"), id("({})"));
    });
}

#[test]
fn a_compiled_script_does_what_eval_does() {
    const SOURCE: &str = "var made = typeof this;\n(function add(a) { return a + 1; })";
    let probe = "[made, typeof add, factory(1), String(factory), \
                 (function () { return factory.call(undefined, 2); })()].join()";
    let observe = |factory: &dyn Fn(&dyn oxidepage_js::JsScope) -> JsValue| {
        let realm = realm();
        realm.with_scope(|s| {
            let factory = factory(s);
            s.set(&s.global(), "factory", &factory).unwrap();
            let JsValue::String(seen) = s.eval(probe, "t").unwrap() else {
                panic!("expected a string");
            };
            seen
        })
    };
    let script = CompiledScript::compile(SOURCE, "own.js").expect("compiles");
    let evaluated = observe(&|s| s.eval(SOURCE, "own.js").unwrap());
    assert_eq!(
        evaluated,
        "object,undefined,2,function add(a) { return a + 1; },3"
    );
    // All but the text of the function, which is nobody's business. Twice: the
    // second realm gets the same script and not what is left of it.
    let native = "object,undefined,2,function add() {\n    [native code]\n},3";
    assert_eq!(observe(&|s| s.run(&script).unwrap()), native);
    assert_eq!(observe(&|s| s.run(&script).unwrap()), native);
}

#[test]
fn a_compiled_script_runs_on_another_thread_and_keeps_its_name_in_stacks() {
    let script = CompiledScript::compile("(() => {\n    missing();\n})", "own.js").unwrap();
    std::thread::scope(|threads| {
        threads.spawn(|| {
            let realm = realm();
            realm.with_scope(|s| {
                let thrower = s.run(&script).unwrap();
                let err = s.call(&thrower, &JsValue::Undefined, &[]).unwrap_err();
                assert_eq!(err.name(), Some("ReferenceError"));
                let frame = err.stack().first().expect("a frame");
                assert_eq!((frame.url.as_str(), frame.line), ("own.js", 2));
            });
        });
    });
}

#[test]
fn a_compiled_script_that_throws_leaves_the_realm_usable() {
    let script = CompiledScript::compile("throw new RangeError('no')", "own.js").unwrap();
    let realm = realm();
    realm.with_scope(|s| {
        let err = s.run(&script).unwrap_err();
        assert_eq!((err.name(), err.message()), (Some("RangeError"), "no"));
        assert!(matches!(s.eval("2", "t").unwrap(), JsValue::Number(n) if n == 2.0));
    });
}

#[test]
fn a_script_that_does_not_parse_is_not_compiled() {
    let Err(err) = CompiledScript::compile("1;\n(", "own.js") else {
        panic!("compiled");
    };
    assert!(err.to_string().contains("own.js:2"), "{err}");
    assert!(CompiledScript::compile("'\0'", "own.js").is_err());
}

/// A memory limit is the realm's, and must not reach what every realm shares.
#[test]
fn a_realm_out_of_memory_does_not_spoil_a_compiled_script() {
    let body = "f(1, 2, 3); ".repeat(20_000);
    let script =
        CompiledScript::compile(&format!("(function (f) {{ {body} }})"), "own.js").unwrap();
    let small = QuickJsEngine
        .new_realm(RealmOptions {
            memory_limit: Some(256 * 1024),
            ..RealmOptions::default()
        })
        .expect("realm creation");
    small.with_scope(|s| assert!(s.run(&script).is_err()));
    realm().with_scope(|s| assert!(matches!(s.run(&script).unwrap(), JsValue::Object(_))));
}

#[test]
#[should_panic(expected = "from the host")]
fn a_host_panic_goes_through_a_compiled_script() {
    let script = CompiledScript::compile("host()", "own.js").unwrap();
    let realm = realm();
    realm.with_scope(|s| {
        let host: HostFn = Rc::new(|_, _| panic!("from the host"));
        let host = s.new_function("host", 0, host).unwrap();
        s.set(&s.global(), "host", &JsValue::Object(host)).unwrap();
        let _ = s.run(&script);
        panic!("the panic stayed behind in the engine");
    });
}

/// The engine's own setter never frees what it replaces. An object left in a
/// runtime that way ends the process when the runtime is freed.
#[test]
fn a_stack_trace_limit_may_be_anything() {
    let runtimes = live_runtimes();
    let realm = realm();
    realm.with_scope(|s| {
        let text = |source: &str| match s.eval(source, "t").unwrap() {
            JsValue::String(v) => v,
            other => format!("{other:?}"),
        };
        assert_eq!(
            text("typeof Error.stackTraceLimit + (Error.stackTraceLimit > 0)"),
            "numbertrue"
        );
        // It reads back as it was set, and only a number limits anything.
        assert_eq!(
            text(
                "const frames = () => (new Error('m').stack.match(/ at /g) || []).length;\
                 const deep = (n) => n ? deep(n - 1) : frames();\
                 const o = { valueOf() { throw 1; } };\
                 [4, 2, '3', o, {}, Symbol.iterator, 10n ** 40n, undefined, 3].map((limit) => {\
                   Error.stackTraceLimit = limit;\
                   return (Error.stackTraceLimit === limit) + ':' + deep(8);\
                 }).join()"
            ),
            "true:4,true:2,true:0,true:0,true:0,true:0,true:0,true:0,true:3"
        );
    });
    drop(realm);
    assert!(live_runtimes() <= runtimes);
}

/// An exception of the host's own kind is an object, and script runs while it
/// is made. By then the callback must have let go of everything.
#[test]
fn a_host_exception_is_made_after_the_callback_has_returned() {
    let realm = realm();
    realm.with_scope(|s| {
        let lock = Rc::new(std::cell::RefCell::new(0));
        let busy = Rc::clone(&lock);
        let fails: HostFn = Rc::new(move |_, _| {
            let _held = busy.borrow_mut();
            Err(JsThrow::Host {
                name: "Refusal",
                message: "no".into(),
                make: |scope, name, message| {
                    let source =
                        format!("Object.assign(new Error('{message}'), {{ name: '{name}' }})");
                    match scope.eval(&source, "make") {
                        Ok(made) => JsThrow::Value(made),
                        Err(error) => error.into(),
                    }
                },
            })
        });
        let takes: HostFn = Rc::new(move |_, _| {
            *lock.borrow_mut() += 1;
            Ok(JsValue::Number(f64::from(*lock.borrow())))
        });
        for (name, f) in [("fails", fails), ("takes", takes)] {
            let f = s.new_function(name, 0, f).unwrap();
            s.set(&s.global(), name, &JsValue::Object(f)).unwrap();
        }
        let got = s.eval(
            "let ran = 0;\
             Error.prepareStackTrace = () => { ran = takes(); return 'st'; };\
             let got; try { fails(); } catch (e) { got = e; }\
             [got.name, got.message, ran > 0, got instanceof Error].join()",
            "t",
        );
        assert!(matches!(got.unwrap(), JsValue::String(v) if v == "Refusal,no,true,true"));
    });
}

/// Two modules import each other, and one of them something that is not there.
/// Neither can be had, now or later.
#[test]
fn a_cycle_of_modules_that_does_not_load_stays_out() {
    let realm = realm();
    let file = |url: &str, text: &str| (url.to_owned(), text.to_owned());
    let files = std::collections::HashMap::from([
        file("app/a.js", "import './b.js'; import './missing.js'"),
        file("app/b.js", "import './a.js'; globalThis.ran = true"),
    ]);
    realm.set_module_loader(Rc::new(MemModules { files }));
    realm.with_scope(|s| {
        for url in ["app/a.js", "app/b.js", "app/b.js", "app/a.js"] {
            let promise = s.import_module(url).unwrap();
            assert!(s.pump_jobs().is_empty());
            let why = s.promise_rejection(&promise).map(|error| error.to_string());
            assert_eq!(
                why.as_deref(),
                Some("module not found: app/missing.js"),
                "{url}"
            );
            assert!(!realm.has_module("app/a.js") && !realm.has_module("app/b.js"));
        }
        let ran = s.eval("typeof ran", "t").unwrap();
        assert!(matches!(ran, JsValue::String(ran) if &*ran == "undefined"));
    });
}
