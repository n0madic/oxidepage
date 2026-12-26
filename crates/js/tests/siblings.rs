//! Realms of one runtime.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use oxidepage_js::{
    HostFn, JsEngine, JsError, JsRealm, JsScope, JsThrow, JsValue, ModuleSource, ModuleText,
    QuickJsEngine, QuickJsRealm, RealmOptions,
};

fn realm(opts: RealmOptions) -> QuickJsRealm {
    QuickJsEngine.new_realm(opts).expect("realm creation")
}

fn named(realm: &QuickJsRealm, name: &'static str) {
    realm.set_state(Rc::new(name));
    realm.with_scope(|s| {
        s.eval(&format!("globalThis.me = '{name}'"), "t").unwrap();
    });
}

fn who(scope: &dyn JsScope) -> &'static str {
    let state: Rc<dyn Any> = scope.state().expect("state");
    *state.downcast::<&'static str>().expect("a name")
}

fn text(scope: &dyn JsScope, source: &str) -> String {
    match scope.eval(source, "t") {
        Ok(value) => scope.coerce_string(&value).unwrap(),
        Err(JsError::Exception { name, message, .. }) => format!("{name:?}: {message}"),
        Err(e) => format!("{e:?}"),
    }
}

fn pair() -> (QuickJsRealm, QuickJsRealm) {
    let a = realm(RealmOptions::default());
    let b = a.new_sibling().unwrap();
    named(&a, "a");
    named(&b, "b");
    (a, b)
}

/// Gives `a` the global object of `b` as `other`.
fn link(a: &QuickJsRealm, b: &QuickJsRealm) {
    let global = b.with_scope(|s| JsValue::Object(s.global()));
    a.with_scope(|s| s.set(&s.global(), "other", &global).unwrap());
}

fn def(realm: &QuickJsRealm, name: &str, f: HostFn) {
    realm.with_scope(|s| {
        let f = s.new_function(name, 0, f).unwrap();
        s.set(&s.global(), name, &JsValue::Object(f)).unwrap();
    });
}

#[test]
fn a_realm_is_made_while_another_runs() {
    let a = Rc::new(realm(RealmOptions::default()));
    named(&a, "a");
    let made: Rc<RefCell<Vec<QuickJsRealm>>> = Rc::default();
    let (host, slot) = (Rc::downgrade(&a), Rc::clone(&made));
    def(
        &a,
        "make",
        Rc::new(move |s, _| {
            let b = host.upgrade().unwrap().new_sibling().unwrap();
            named(&b, "b");
            let global = b.with_scope(|s| JsValue::Object(s.global()));
            slot.borrow_mut().push(b);
            assert_eq!(who(s), "a");
            Ok(global)
        }),
    );
    a.with_scope(|s| {
        assert_eq!(
            text(s, "const w = make(); [w.me, w.Array !== Array, w.eval('me'), new w.Function('return me')(), w.eval('[]') instanceof w.Array].join()"),
            "b,true,b,b,true"
        );
    });
    assert_eq!(made.borrow().len(), 1);
    // `make` owns this list, so a realm left in it would keep the runtime that
    // owns `make` alive for good.
    made.borrow_mut().clear();
}

#[test]
fn scopes_nest_both_ways() {
    let (a, b) = pair();
    a.with_scope(|sa| {
        sa.eval("globalThis.n = 1", "t").unwrap();
        b.with_scope(|sb| {
            assert_eq!(who(sb), "b");
            sb.eval("globalThis.n = 10", "t").unwrap();
            a.with_scope(|sa| {
                assert_eq!(who(sa), "a");
                assert_eq!(text(sa, "++n"), "2");
            });
            assert_eq!(text(sb, "++n"), "11");
        });
        assert_eq!(text(sa, "++n"), "3");
    });
}

#[test]
fn nested_scopes_share_one_stack_budget() {
    fn address() -> usize {
        let here = 0u8;
        std::ptr::from_ref(&here) as usize
    }
    // How deep the native stack gets before the engine says no, going down
    // through `hops` nested scopes that each recurse a little.
    let deepest = |nested: bool| {
        let a = Rc::new(realm(RealmOptions {
            max_stack_size: Some(256 * 1024),
            ..Default::default()
        }));
        let b = Rc::new(a.new_sibling().unwrap());
        let low = Rc::new(Cell::new(usize::MAX));
        for (me, other) in [(&a, &b), (&b, &a)] {
            let (low, other) = (Rc::clone(&low), Rc::downgrade(other));
            let f: HostFn = Rc::new(move |s, _| {
                low.set(low.get().min(address()));
                let go = |s: &dyn JsScope| s.eval("down()", "t").map(drop);
                if nested {
                    other.upgrade().unwrap().with_scope(go)
                } else {
                    go(s)
                }
                .map_err(JsThrow::from)?;
                Ok(JsValue::Undefined)
            });
            def(me, "down", f);
        }
        let start = address();
        a.with_scope(|s| {
            let error = s.eval("down()", "t").unwrap_err();
            assert!(format!("{error:?}").contains("stack"), "{error:?}");
            assert_eq!(text(s, "1 + 1"), "2", "the realm is usable afterwards");
        });
        start - low.get()
    };
    let (alone, nested) = (deepest(false), deepest(true));
    assert!(nested <= 256 * 1024 + 64 * 1024, "{nested}");
    assert!(nested * 2 > alone, "{alone} {nested}");
}

#[test]
fn a_host_function_works_in_its_own_realm() {
    let (a, b) = pair();
    def(
        &b,
        "whose",
        Rc::new(|s, _| Ok(JsValue::String(who(s).into()))),
    );
    def(
        &b,
        "make",
        Rc::new(|s, _| Ok(JsValue::Object(s.new_object().map_err(JsThrow::from)?))),
    );
    def(
        &b,
        "list",
        Rc::new(|s, _| Ok(JsValue::Object(s.new_array(&[]).map_err(JsThrow::from)?))),
    );
    def(&b, "fail", Rc::new(|_, _| Err(JsThrow::Type("no".into()))));
    def(
        &b,
        "global",
        Rc::new(|s, _| Ok(JsValue::Object(s.global()))),
    );
    link(&a, &b);
    a.with_scope(|s| {
        assert_eq!(text(s, "other.whose()"), "b");
        assert_eq!(text(s, "(0, other.whose)()"), "b");
        assert_eq!(text(s, "[1].map(other.whose).join()"), "b");
        assert_eq!(text(s, "other.global() === other"), "true");
        assert_eq!(
            text(s, "[other.make() instanceof other.Object, other.make() instanceof Object, other.list() instanceof other.Array].join()"),
            "true,false,true"
        );
        assert_eq!(
            text(s, "try { other.fail() } catch (e) { [e instanceof other.TypeError, e instanceof TypeError].join() }"),
            "true,false"
        );
        // A bound function and a proxy change nothing about whose it is.
        assert_eq!(text(s, "other.whose.bind(null)()"), "b");
        assert_eq!(text(s, "new Proxy(other.whose, {})()"), "b");
    });
}

/// `caller()` in every realm answers who called it.
#[test]
fn a_host_function_knows_which_realm_called_it() {
    let (a, b) = pair();
    let caller: HostFn = Rc::new(|s, _| {
        let state = s.caller_state().expect("the caller's state");
        let name = *state.downcast::<&'static str>().expect("a name");
        Ok(JsValue::String(format!("{} for {name}", who(s))))
    });
    def(&b, "caller", caller);
    link(&a, &b);
    b.with_scope(|s| {
        s.eval(
            "Object.defineProperty(globalThis, 'asked', { get: caller });
             globalThis.relay = () => caller();
             globalThis.log = [];",
            "t",
        )
        .unwrap();
        // Rust is no realm: it speaks for the one it is in.
        let f = s.get(&s.global(), "caller").unwrap();
        let answer = s.call(&f, &JsValue::Undefined, &[]).unwrap();
        assert_eq!(s.coerce_string(&answer).unwrap(), "b for b");
    });
    a.with_scope(|s| {
        for (source, expected) in [
            ("other.caller()", "b for a"),
            ("(0, other.caller)()", "b for a"),
            ("other.asked", "b for a"),
            ("(({ asked }) => asked)(other)", "b for a"),
            ("other.caller.bind(1)()", "b for a"),
            ("new Proxy(other, {}).asked", "b for a"),
            ("[0].map(other.caller)[0]", "b for a"),
            // Code of the realm that is asked, whoever set it going.
            ("other.relay()", "b for b"),
            ("other.eval('caller()')", "b for b"),
            // A built-in function is of the realm it was taken from.
            ("other.caller.call(1)", "b for b"),
            ("Function.prototype.call.call(other.caller, 1)", "b for a"),
            ("Reflect.apply(other.caller, 1, [])", "b for a"),
            ("other.Reflect.apply(other.caller, 1, [])", "b for b"),
            ("Reflect.get(other, 'asked')", "b for a"),
        ] {
            assert_eq!(text(s, source), expected, "{source}");
        }
        s.eval(
            "Promise.resolve().then(other.caller).then((r) => other.log.push(r));
             Promise.resolve().then(() => other.log.push(other.caller()));",
            "t",
        )
        .unwrap();
        assert!(s.pump_jobs().is_empty());
        assert_eq!(text(s, "other.log.sort().join()"), "b for a,b for a");
    });
    drop(a);
    b.with_scope(|s| assert_eq!(text(s, "caller()"), "b for b"));
}

#[test]
fn a_callback_goes_there_and_back() {
    let (a, b) = pair();
    def(
        &b,
        "each",
        Rc::new(|s, call| {
            let got = s
                .call(
                    &call.arg(0),
                    &JsValue::Undefined,
                    &[JsValue::Object(s.global())],
                )
                .map_err(JsThrow::from)?;
            assert_eq!(who(s), "b");
            Ok(got)
        }),
    );
    def(
        &a,
        "whose",
        Rc::new(|s, _| Ok(JsValue::String(who(s).into()))),
    );
    link(&a, &b);
    a.with_scope(|s| {
        assert_eq!(text(s, "other.each((w) => w.me + me + whose())"), "baa");
        assert_eq!(
            text(s, "try { other.each(() => { throw new RangeError('x') }) } catch (e) { String(e instanceof RangeError) + e.message }"),
            "truex"
        );
    });
}

#[test]
fn jobs_run_in_the_realm_that_made_them() {
    let (a, b) = pair();
    def(
        &b,
        "whose",
        Rc::new(|s, _| Ok(JsValue::String(who(s).into()))),
    );
    link(&a, &b);
    a.with_scope(|s| {
        s.eval(
            "globalThis.log = [];\
             Promise.resolve().then(() => log.push('1' + me));\
             other.eval('Promise').resolve().then(() => log.push('2' + me));\
             other.Promise.resolve().then(other.whose).then((v) => log.push('3' + v));\
             other.eval('(log) => Promise.resolve().then(() => log.push(`4${me}`))')(log);",
            "t",
        )
        .unwrap();
    });
    assert!(b.has_pending_jobs(), "one queue");
    assert!(b.pump_jobs().is_empty());
    a.with_scope(|s| assert_eq!(text(s, "log.join()"), "1a,2a,4b,3b"));
}

#[test]
fn a_rejection_is_told_to_the_realm_of_the_promise() {
    let (a, b) = pair();
    let seen: Rc<RefCell<Vec<String>>> = Rc::default();
    for (realm, name) in [(&a, "a"), (&b, "b")] {
        let seen = Rc::clone(&seen);
        realm.set_rejection_tracker(Some(Box::new(move |rejection| {
            let JsValue::String(reason) = rejection.reason else {
                panic!()
            };
            assert!(!rejection.is_handled);
            let gone = if rejection.stands_in { " gone" } else { "" };
            seen.borrow_mut().push(format!("{name}:{reason}{gone}"));
        })));
    }
    link(&a, &b);
    let run = |realm: &QuickJsRealm, source: &str| {
        realm.with_scope(|s| s.eval(source, "t").map(drop).unwrap());
        realm.pump_jobs();
        seen.take().join(",")
    };
    assert_eq!(
        run(
            &a,
            "Promise.reject('one'); other.eval(`Promise.reject('two')`)"
        ),
        "a:one,b:two"
    );
    // Whoever rejects it.
    assert_eq!(
        run(&a, "new other.Promise((_, reject) => reject('three'))"),
        "b:three"
    );
    assert_eq!(
        run(
            &a,
            "new (class extends other.Promise {})((_, reject) => reject('four'))"
        ),
        "b:four"
    );
    // A made-up prototype says nothing, and is not asked.
    assert_eq!(
        run(
            &a,
            "const p = Promise.reject('five').catch(() => { throw 'six' });
             Object.setPrototypeOf(p, new Proxy({}, {
                 getPrototypeOf() { throw new Error('asked'); },
             }))"
        ),
        "a:five,a:six"
    );
    run(
        &a,
        "globalThis.late = new other.Promise((_, reject) => { globalThis.fail = reject })",
    );
    drop(b);
    assert_eq!(
        run(&a, "other.eval(`Promise.reject('seven')`)"),
        "a:seven gone"
    );
}

struct Modules(&'static str);
impl ModuleSource for Modules {
    fn resolve(&self, _base: &str, name: &str) -> Result<String, String> {
        Ok(name.to_owned())
    }
    fn load(&self, url: &str) -> Result<ModuleText, String> {
        Ok(ModuleText {
            source: format!("export default '{}' + me", self.0),
            url: url.to_owned(),
        })
    }
}

#[test]
fn a_module_comes_from_the_realm_that_imports_it() {
    let (a, b) = pair();
    a.set_module_loader(Rc::new(Modules("A")));
    b.set_module_loader(Rc::new(Modules("B")));
    link(&a, &b);
    a.with_scope(|s| {
        s.eval(
            "globalThis.log = [];\
             import('m').then((m) => log.push(m.default), (e) => log.push(String(e)));\
             other.eval(`(log) => import('m').then((m) => log.push(m.default), (e) => log.push(String(e)))`)(log);",
            "t",
        )
        .unwrap();
    });
    a.pump_jobs();
    a.with_scope(|s| assert_eq!(text(s, "log.sort().join()"), "Aa,Bb"));
}

#[test]
fn a_realm_that_is_gone_leaves_its_script_working() {
    let (a, b) = pair();
    def(
        &b,
        "whose",
        Rc::new(|s, _| Ok(JsValue::String(who(s).into()))),
    );
    def(
        &b,
        "make",
        Rc::new(|s, _| {
            Ok(JsValue::Object(
                s.new_host_object(None, 1, 7).map_err(JsThrow::from)?,
            ))
        }),
    );
    def(
        &b,
        "fresh",
        Rc::new(|s, _| {
            let f: HostFn = Rc::new(|s, _| Ok(JsValue::String(who(s).into())));
            Ok(JsValue::Object(
                s.new_function("f", 0, f).map_err(JsThrow::from)?,
            ))
        }),
    );
    b.set_module_loader(Rc::new(Modules("B")));
    link(&a, &b);
    a.with_scope(|s| {
        s.eval(
            "globalThis.kept = { whose: other.whose, js: other.eval('(x) => [me, x, [] instanceof Array, whose()].join()'),\
               obj: other.eval('({a: [1, {b: 2}]})'), imp: other.eval(`() => import('m')`), fresh: other.fresh, make: other.make,\
               ev: other.eval };\
             other.back = kept; other.me2 = () => me;",
            "t",
        )
        .unwrap();
    });
    drop(b);
    a.run_gc();
    for _ in 0..3 {
        a.with_scope(|s| {
            assert_eq!(text(s, "kept.js(1)"), "b,1,true,a");
            assert_eq!(text(s, "kept.whose()"), "a", "nobody else is left to answer");
            assert_eq!(text(s, "JSON.stringify(kept.obj)"), "{\"a\":[1,{\"b\":2}]}");
            assert_eq!(text(s, "other.eval('me') + other.me2() + kept.ev('me')"), "bab");
            assert_eq!(text(s, "kept.fresh()()"), "a");
            assert_eq!(text(s, "typeof kept.make()"), "object");
            assert_eq!(text(s, "try { other.eval('null.x') } catch (e) { String(e instanceof other.TypeError) }"), "true");
            s.eval("globalThis.err = 0; kept.imp().then(() => { err = 'loaded' }, (e) => { err = e.message })", "t").unwrap();
        });
        a.pump_jobs();
        a.with_scope(|s| assert_eq!(text(s, "err"), "this window is gone and loads no modules"));
        a.run_gc();
    }
}

#[test]
fn the_first_realm_may_go_first() {
    let (a, b) = pair();
    link(&b, &a);
    drop(a);
    b.run_gc();
    b.with_scope(|s| {
        assert_eq!(
            text(
                s,
                "other.me + me + other.eval('[1,2].map((x) => x * 2).join()')"
            ),
            "ab2,4"
        )
    });
    let c = b.new_sibling().unwrap();
    named(&c, "c");
    link(&c, &b);
    c.with_scope(|s| assert_eq!(text(s, "other.other.me + other.me + me"), "abc"));
}

#[test]
fn cycles_between_realms_are_freed_with_them() {
    let a = realm(RealmOptions::default());
    named(&a, "a");
    let mut used = Vec::new();
    for round in 0..40 {
        let b = a.new_sibling().unwrap();
        named(&b, "b");
        def(
            &b,
            "whose",
            Rc::new(|s, _| Ok(JsValue::String(who(s).into()))),
        );
        link(&a, &b);
        link(&b, &a);
        a.with_scope(|s| {
            s.eval("other.x = [() => other, other]; globalThis.y = other.eval('() => [other, whose]'); other.p = other.Promise.resolve().then(() => other); y()", "t").unwrap();
        });
        a.pump_jobs();
        if round % 2 == 0 {
            // From inside a scope, which is where a frame is dropped when
            // script removes it.
            a.with_scope(|_| drop(b));
        } else {
            drop(b);
        }
        a.with_scope(|s| {
            s.eval("globalThis.other = globalThis.y = undefined", "t")
                .unwrap()
        });
        a.run_gc();
        used.push(a.memory_used());
    }
    assert!(used[39] < used[5] + used[5] / 10, "{used:?}");
    // And with everything still linked, in either order.
    for first in [true, false] {
        let (a, b) = pair();
        link(&a, &b);
        link(&b, &a);
        a.with_scope(|s| {
            s.eval(
                "other.x = () => other; globalThis.y = other.eval('() => other')",
                "t",
            )
            .unwrap()
        });
        if first {
            drop(a);
            drop(b);
        } else {
            drop(b);
            drop(a);
        }
    }
}

#[test]
fn values_and_host_objects_cross() {
    let (a, b) = pair();
    let object = b.with_scope(|s| s.new_host_object(None, 3, 42).unwrap());
    a.with_scope(|s| {
        assert_eq!(
            s.host_payload(&JsValue::Object(object.clone())),
            Some((3, 42))
        );
        s.set(&s.global(), "h", &JsValue::Object(object.clone()))
            .unwrap();
    });
    drop(object);
    b.run_gc();
    assert!(b.take_finalized().is_empty());
    a.with_scope(|s| s.eval("h = undefined", "t").unwrap());
    a.run_gc();
    assert_eq!(b.take_finalized(), [(3, 42)], "one queue");
}

#[test]
fn an_endless_loop_is_stopped_in_either_realm() {
    let (a, b) = pair();
    let stop = Rc::new(Cell::new(false));
    let flag = Rc::clone(&stop);
    a.set_interrupt(Some(Box::new(move || flag.get())));
    link(&a, &b);
    stop.set(true);
    a.with_scope(|s| assert!(s.eval("other.eval('for (;;) {}')", "t").is_err()));
    stop.set(false);
    a.with_scope(|s| assert_eq!(text(s, "other.eval('1 + 1')"), "2"));
}

#[test]
fn a_panic_in_a_nested_scope_leaves_both_usable() {
    let (a, b) = pair();
    let b = Rc::new(b);
    let inner = Rc::downgrade(&b);
    def(
        &a,
        "boom",
        Rc::new(move |_, _| inner.upgrade().unwrap().with_scope(|_| panic!("boom"))),
    );
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        a.with_scope(|s| s.eval("boom()", "t").map(drop))
    }));
    assert!(caught.is_err());
    a.with_scope(|s| assert_eq!(text(s, "me"), "a"));
    b.with_scope(|s| assert_eq!(text(s, "me"), "b"));
}

#[test]
fn a_full_heap_makes_no_realm_and_breaks_none() {
    let a = realm(RealmOptions {
        memory_limit: Some(2 * 1024 * 1024),
        ..Default::default()
    });
    named(&a, "a");
    let mut made = Vec::new();
    let failed = loop {
        match a.new_sibling() {
            Ok(b) => made.push(b),
            Err(e) => break e,
        }
        assert!(made.len() < 200);
    };
    println!("{} realms, then {failed:?}", made.len());
    drop(made);
    a.run_gc();
    a.with_scope(|s| assert_eq!(text(s, "me + [1,2,3].map(String)"), "a1,2,3"));
    drop(a.new_sibling().unwrap());
}

/// Runs out at every point of making a realm, a kilobyte apart.
#[test]
fn sweep_a_full_heap() {
    let base = {
        let a = realm(RealmOptions::default());
        named(&a, "a");
        a.memory_used() as usize
    };
    let (mut ok, mut no) = (0, 0);
    for extra in (0..600).map(|k| k * 1024) {
        let a = realm(RealmOptions::default());
        named(&a, "a");
        a.set_memory_limit(base + extra);
        match a.new_sibling() {
            Ok(b) => {
                ok += 1;
                b.with_scope(|s| drop(s.eval("[1].map(String)", "t")));
            }
            Err(_) => no += 1,
        }
        a.set_memory_limit(64 << 20);
        a.run_gc();
        a.with_scope(|s| assert_eq!(text(s, "me + [1,2,3].map(String)"), "a1,2,3"));
    }
    println!("made {ok}, refused {no}, base {base}");
}

/// Asks for a job in the context of `other`, leaving nothing that keeps that
/// context alive. With what the job is to log.
const JOBS_OF_A_GONE_REALM: &[(&str, &str)] = &[
    (
        "other.Promise.prototype.then.call(Promise.resolve(1), (v) => { log.push('then' + v); })",
        "then1",
    ),
    // The target goes with the registry, which then has nobody to tell.
    (
        "(() => {\
           const registry = new other.FinalizationRegistry((v) => { log.push('told' + v); });\
           other.pair = [registry, {}];\
           registry.register(other.pair[1], 1);\
         })()",
        "",
    ),
    // This one stays, and no longer inherits anything from its realm.
    (
        "globalThis.registry = new other.FinalizationRegistry((v) => { log.push('told' + v); });\
         Object.setPrototypeOf(registry, FinalizationRegistry.prototype)",
        "told2",
    ),
];

#[test]
fn a_job_outlives_the_realm_it_was_queued_in() {
    for (source, logged) in JOBS_OF_A_GONE_REALM {
        let (a, b) = pair();
        link(&a, &b);
        a.with_scope(|s| {
            s.eval("globalThis.log = []", "t").unwrap();
            s.eval(source, "t").unwrap();
            s.eval("delete globalThis.other", "t").unwrap();
        });
        drop(b);
        // The engine collects whenever it has allocated enough, jobs or not.
        a.run_gc();
        a.with_scope(|s| {
            s.eval("globalThis.registry?.register({}, 2)", "t").unwrap();
            // Whatever was freed is handed out again.
            s.eval(
                "globalThis.fill = Array.from({ length: 2000 }, (_, i) => ({ i, s: 'x'.repeat(i % 700) }))",
                "t",
            )
            .unwrap();
        });
        a.run_gc();
        for _ in 0..2 {
            assert!(a.pump_jobs().is_empty());
            a.run_gc();
        }
        a.with_scope(|s| assert_eq!(text(s, "log.join()"), *logged, "{source}"));
    }
}

#[test]
fn a_runtime_ends_with_jobs_of_a_gone_realm() {
    let (a, b) = pair();
    link(&a, &b);
    a.with_scope(|s| s.eval(JOBS_OF_A_GONE_REALM[0].0, "t").unwrap());
    drop(b);
    assert!(a.has_pending_jobs());
}

#[test]
fn an_interrupt_does_not_reach_the_collection() {
    let (a, b) = pair();
    link(&a, &b);
    drop(b);
    a.set_interrupt(Some(Box::new(|| true)));
    // The engine polls once in so many calls, so it takes a while to get there.
    for _ in 0..20_000 {
        a.run_gc();
        a.with_scope(|s| assert!(s.get(&s.global(), "other").is_ok()));
    }
    a.set_interrupt(None);
    a.with_scope(|s| assert_eq!(text(s, "other.me"), "b"));
}

#[test]
fn a_finalization_registry_looks_like_one() {
    let a = realm(RealmOptions::default());
    a.with_scope(|s| {
        assert_eq!(
            text(
                s,
                "(() => {\
                   const FR = FinalizationRegistry, seen = [];\
                   const refused = (f) => { try { f(); return 'no'; } catch (e) { return e.name; } };\
                   class Sub extends FR {}\
                   const { writable, enumerable, configurable } = Object.getOwnPropertyDescriptor(FR, 'prototype');\
                   return [FR.name, FR.length, FR.prototype.constructor === FR, new FR(() => {}) instanceof FR,\
                     Object.getPrototypeOf(new Sub(() => {})) === Sub.prototype, writable, enumerable, configurable,\
                     Object.prototype.toString.call(new FR(() => {})), refused(() => FR(() => {})),\
                     refused(() => new FR()), Object.keys(FR.prototype).length].join();\
                 })()"
            ),
            "FinalizationRegistry,1,true,true,true,false,false,false,[object FinalizationRegistry],TypeError,TypeError,0"
        );
    });
}
