//! Structured clone across realms (ADR-0049): `postMessage` between frames,
//! `history.state`, and the events that carry the result.
//!
//! What one realm does with `structuredClone` is covered by
//! `crates/bindings/tests/bindings.rs` and the WPT battery. Here the value
//! leaves its runtime, so everything has to survive being text and bytes.

use std::time::Duration;

use oxidepage_page::{Page, PageOptions, load_html_page};

const BUDGET: Duration = Duration::from_secs(5);

fn eval(page: &Page, expression: &str) -> String {
    page.eval_to_string(expression)
        .unwrap_or_else(|error| panic!("{expression}: {error}"))
}

/// A page whose frame judges every message it gets with `test(data)` and posts
/// the verdict back.
fn judged_by_a_frame(test: &str) -> Page {
    let page = load_html_page(
        "<!DOCTYPE html><body><script>\
           window.verdict = 'nothing came back';\
           addEventListener('message', (e) => { verdict = String(e.data); });\
         </script></body>",
        PageOptions::default(),
    )
    .expect("load");
    let frame = format!(
        "<script>addEventListener('message', ({{ data }}) => {{\
           let verdict; try {{ verdict = ({test})(data); }} catch (e) {{ verdict = 'threw ' + e; }}\
           parent.postMessage(String(verdict), '*');\
         }});</script>"
    );
    eval(
        &page,
        &format!(
            "const frame = document.createElement('iframe'); frame.srcdoc = {frame:?};\
             document.body.append(frame); 'ok'"
        ),
    );
    page.settle(BUDGET);
    page
}

/// Posts `value` to a frame of its own and returns what `test` said there.
fn judge(value: &str, test: &str) -> String {
    let page = judged_by_a_frame(test);
    eval(
        &page,
        &format!("frame.contentWindow.postMessage({value}, '*'); 'ok'"),
    );
    page.settle(BUDGET);
    eval(&page, "verdict")
}

#[test]
fn every_kind_of_value_crosses_realms() {
    for (value, test) in [
        ("undefined", "d => d === undefined"),
        (
            "[NaN, Infinity, -Infinity]",
            "d => Number.isNaN(d[0]) && d[1] === Infinity && d[2] === -Infinity",
        ),
        ("-0", "d => Object.is(d, -0)"),
        (
            "[12345678901234567890n, Object(5n)]",
            "d => d[0] === 12345678901234567890n && typeof d[1] === 'object' && d[1] + 0n === 5n",
        ),
        (
            "{ a: undefined, b: null }",
            "d => 'a' in d && d.a === undefined && d.b === null",
        ),
        (
            "new Map([['k', new Set([1])], [{}, 2]])",
            "d => d instanceof Map && d.get('k').has(1) && [...d.values()][1] === 2",
        ),
        (
            "[new Date(86400000), new Date(NaN)]",
            "d => d[0] instanceof Date && d[0].getTime() === 86400000 && Number.isNaN(d[1].getTime())",
        ),
        (
            "/a+\\/b/giu",
            "d => d instanceof RegExp && d.flags === 'giu' && d.test('AA/B')",
        ),
        (
            "[new Number(-0), new String('s'), new Boolean(false)]",
            "d => Object.is(d[0].valueOf(), -0) && d[1] instanceof String && d[1] == 's' && d[2].valueOf() === false",
        ),
        ("[1, , 3]", "d => d.length === 3 && !(1 in d) && d[2] === 3"),
        (
            "Object.assign([1], { extra: [2] })",
            "d => d.length === 1 && d.extra[0] === 2",
        ),
        (
            "Object.assign(new RangeError('m', { cause: [1] }), { extra: 1 })",
            "d => d instanceof RangeError && d.message === 'm' && d.cause[0] === 1 && !('extra' in d) && Object.keys(d).length === 0",
        ),
        (
            "new DOMException('m', 'AbortError')",
            "d => d instanceof DOMException && d.name === 'AbortError' && d.message === 'm' && d.code === 20",
        ),
        (
            "(() => { const a = { list: [] }; a.self = a; a.list.push(a.list, a); return a; })()",
            "d => d.self === d && d.list[0] === d.list && d.list[1] === d",
        ),
        (
            "(() => { const m = new Map(); m.set(m, m); return m; })()",
            "d => d.get(d) === d",
        ),
        // An instance of the page's own class is data: no prototype, own properties.
        (
            "new (class Point { constructor() { this.x = 1; } get y() { return 2; } })()",
            "d => d.x === 1 && !('y' in d) && Object.getPrototypeOf(d) === Object.prototype",
        ),
    ] {
        assert_eq!(judge(value, test), "true", "{value}");
    }
}

#[test]
fn text_and_keys_survive_being_spelled_as_json() {
    for (value, test) in [
        // A lone surrogate has no UTF-8 form, and the text passes through one.
        (
            "['\\ud800', '\\u0000', '\\u2028']",
            "d => d[0] === '\\ud800' && d[1] === '\\u0000' && d[2] === '\\u2028'",
        ),
        ("{ '\\ud800': 1 }", "d => d['\\ud800'] === 1"),
        (
            "JSON.parse('{\"__proto__\": {\"x\": 1}}')",
            "d => Object.hasOwn(d, '__proto__') && d.__proto__.x === 1 && d.x === undefined",
        ),
        // The serializer's own marker, used by the page as an ordinary key.
        (
            "{ $: ['undefined'], n: { $: { $: 1 } } }",
            "d => d.$[0] === 'undefined' && d.n.$.$ === 1",
        ),
        (
            "{ toJSON: 1, a: [2] }",
            "d => d.toJSON === 1 && d.a[0] === 2",
        ),
    ] {
        assert_eq!(judge(value, test), "true", "{value}");
    }
}

/// An old library giving arrays a `toJSON` of its own must not leak into what
/// the engine serializes.
#[test]
fn a_page_defined_to_json_is_not_consulted() {
    let page = judged_by_a_frame("d => Array.isArray(d.list) && d.list[1].b === undefined");
    eval(
        &page,
        "Array.prototype.toJSON = () => 'hijacked'; Object.prototype.toJSON = () => 'hijacked';\
         frame.contentWindow.postMessage({ list: [1, { b: undefined }] }, '*'); 'ok'",
    );
    page.settle(BUDGET);
    assert_eq!(eval(&page, "verdict"), "true");
}

#[test]
fn buffers_and_views_cross_realms_with_their_sharing() {
    for (value, test) in [
        (
            "new Uint8Array([1, 2, 255]).buffer",
            "d => d instanceof ArrayBuffer && new Uint8Array(d).join() === '1,2,255'",
        ),
        (
            "(() => { const b = new ArrayBuffer(8); return [new Uint8Array(b, 2, 3), new DataView(b), b]; })()",
            "d => d[0].buffer === d[2] && d[1].buffer === d[2] && d[0].byteOffset === 2 && d[0].length === 3 && d[1] instanceof DataView",
        ),
        (
            "new Float64Array([0.5, NaN])",
            "d => d instanceof Float64Array && d[0] === 0.5 && Number.isNaN(d[1])",
        ),
        (
            "new BigInt64Array([-5n])",
            "d => d instanceof BigInt64Array && d[0] === -5n",
        ),
        (
            "new Uint8Array(new ArrayBuffer(2, { maxByteLength: 4 }))",
            "d => { d.buffer.resize(4); return d.length === 4; }",
        ),
        (
            "new Uint8Array(new ArrayBuffer(4, { maxByteLength: 4 }))",
            "d => { d.buffer.resize(1); return d.length === 1 && d.buffer.maxByteLength === 4; }",
        ),
        (
            "new Uint8Array(new ArrayBuffer(4, { maxByteLength: 8 }), 0, 4)",
            "d => { d.buffer.resize(8); return d.length === 4; }",
        ),
    ] {
        assert_eq!(judge(value, test), "true", "{value}");
    }
}

/// Finding out whether a view follows its buffer's length resizes that buffer;
/// the sender must not be able to tell.
#[test]
fn cloning_a_resizable_buffer_leaves_the_original_alone() {
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    assert_eq!(
        eval(
            &page,
            "const full = new Uint32Array(new ArrayBuffer(8, { maxByteLength: 8 }));\
             full.set([1, 0xdeadbeef]);\
             const copy = structuredClone(full); copy[0] = 9;\
             [full.length, full[0], full[1] === 0xdeadbeef, full.buffer.byteLength,\
              copy[1] === 0xdeadbeef, copy.buffer.resizable].join()"
        ),
        "2,1,true,8,true,true"
    );
}

#[test]
fn a_transferred_buffer_arrives_and_is_gone_here() {
    let page = judged_by_a_frame("d => d.view.join() + '/' + (d.view.buffer === d.buffer)");
    assert_eq!(
        eval(
            &page,
            "const view = new Uint8Array([7, 8]); const { buffer } = view;\
             frame.contentWindow.postMessage({ view, buffer }, '*', [buffer]);\
             [buffer.detached, buffer.byteLength, view.length].join()"
        ),
        "true,0,0"
    );
    page.settle(BUDGET);
    assert_eq!(eval(&page, "verdict"), "7,8/true");
}

/// A value that cannot be cloned must cost the sender nothing: the buffers are
/// detached only once everything else has been serialized.
#[test]
fn a_failed_transfer_detaches_nothing() {
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    let outcome = |call: &str| {
        eval(
            &page,
            &format!(
                "(() => {{ const buffer = new ArrayBuffer(4); let name = 'ok';\
                   try {{ {call} }} catch (e) {{ name = e.name; }}\
                   return name + ' ' + buffer.byteLength; }})()"
            ),
        )
    };
    for call in [
        "postMessage({ buffer, f() {} }, '*', [buffer])",
        "postMessage(1, '*', [buffer, buffer])",
        "postMessage(1, '*', [buffer, {}])",
        // Only the last one on the list cannot be given up.
        "const spent = new ArrayBuffer(1); spent.transfer(); postMessage(1, '*', [buffer, spent])",
        "postMessage(1, '*', [buffer, new ArrayBuffer(1).transferToImmutable()])",
        "structuredClone(1, { transfer: [buffer, new ArrayBuffer(1).transferToImmutable()] })",
        // Given up by a getter in the middle of it all.
        "const spent = new ArrayBuffer(1); \
         postMessage({ get a() { spent.transfer(); return 1; } }, '*', [buffer, spent])",
        "structuredClone(() => {}, { transfer: [buffer] })",
    ] {
        assert_eq!(outcome(call), "DataCloneError 4", "{call}");
    }
    assert_eq!(outcome("postMessage(1, '*', [buffer, 5])"), "TypeError 4");
    // Transferred without being part of the value: still given away.
    assert_eq!(outcome("postMessage(1, '*', [buffer])"), "ok 0");
    // Given away already.
    assert_eq!(
        outcome("buffer.transfer(); postMessage(1, '*', [buffer])"),
        "DataCloneError 0"
    );
}

/// Depth is the page's business until JSON's own limit: a linked list is an
/// ordinary value.
#[test]
fn deeply_nested_values_can_be_cloned() {
    let page = load_html_page(
        "<!DOCTYPE html><body><script>
           const DEPTH = 1000;
           const nest = (wrap) => {
               let value = 'end';
               for (let i = 0; i < DEPTH; i++) value = wrap(value);
               return value;
           };
           const depth = (value, unwrap) => {
               let n = 0;
               while (value !== 'end') { value = unwrap(value); n++; }
               return n;
           };
           const shapes = {
               object: [(v) => ({ v, n: 1 }), (v) => v.v],
               array: [(v) => [v], (v) => v[0]],
               sparse: [(v) => { const a = []; a[3] = v; return a; }, (v) => v[3]],
               set: [(v) => new Set([v]), (v) => [...v][0]],
               mapKey: [(v) => new Map([[v, 1]]), (v) => [...v.keys()][0]],
               mapValue: [(v) => new Map([[1, v]]), (v) => v.get(1)],
               cause: [(v) => new Error('e', { cause: v }), (v) => v.cause],
           };
           const received = [];
           addEventListener('message', (e) => { received.push(e.data); });
           // How deep JSON itself goes, there and back.
           const jsonDepth = () => {
               let value = 'end', n = 0;
               try {
                   while (n < 2 * DEPTH) {
                       for (let i = 0; i < 10; i++) value = [value];
                       JSON.parse(JSON.stringify(value));
                       n += 10;
                   }
               } catch {}
               return n;
           };
         </script></body>",
        PageOptions::default(),
    )
    .expect("load");
    // As text every level is one of JSON's, or three where it takes a node. How
    // many of those the engine's JSON has stack for depends on how the engine
    // was compiled: a little over 400 unoptimized on macOS, fewer on Windows.
    // The rest is room for what is on the stack besides.
    let json_depth: usize = eval(&page, "jsonDepth()").parse().expect("a number");
    assert!(json_depth >= 100, "JSON gives up at {json_depth}");
    let plain = (json_depth * 7 / 10).min(900);
    let node = plain / 3;
    for (shape, as_text) in [
        ("object", plain),
        ("array", plain),
        ("sparse", node),
        ("set", node),
        ("mapKey", node),
        ("mapValue", node),
        ("cause", node),
    ] {
        eval(
            &page,
            &format!("var [wrap, unwrap] = shapes.{shape}; var deep = nest(wrap); 'ok'"),
        );
        assert_eq!(
            eval(&page, "depth(structuredClone(deep), unwrap)"),
            "1000",
            "structuredClone: {shape}"
        );
        eval(
            &page,
            &format!(
                "var part = deep; while (depth(part, unwrap) > {as_text}) part = unwrap(part); \
                 postMessage(part, '*'); history.replaceState(part, ''); 'ok'"
            ),
        );
        page.settle(BUDGET);
        assert_eq!(
            eval(
                &page,
                "[received.pop(), history.state].map((v) => depth(v, unwrap)).join()"
            ),
            format!("{as_text},{as_text}"),
            "postMessage and history.state: {shape}"
        );
    }
    // The page's own objects tell what the tree is spelled as when it has
    // given every array a `toJSON`.
    eval(
        &page,
        &format!(
            "Array.prototype.toJSON = () => 'wrong'; \
             [wrap, unwrap] = shapes.object; part = nest(wrap); \
             while (depth(part, unwrap) > {plain}) part = unwrap(part); \
             postMessage(part, '*'); 'ok'"
        ),
    );
    page.settle(BUDGET);
    assert_eq!(
        eval(&page, "depth(received.pop(), unwrap)"),
        plain.to_string()
    );
}

/// Walking without recursion must not show: getters run in the order HTML's
/// recursion gives them, and what one of them removes is not there.
#[test]
fn getters_run_depth_first() {
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    assert_eq!(
        eval(
            &page,
            "const order = [];\
             const spy = (name, value) => ({ get [name]() { order.push(name); return value; } });\
             const late = { gone: 1 };\
             const value = {\
               a: spy('a1', [spy('a2', 1), new Map([[spy('key', 1), spy('value', 1)]])]),\
               get b() { order.push('b'); delete late.gone; return new Set([spy('b1', 1)]); },\
               late,\
               c: new Error('e', { cause: spy('cause', 1) }),\
               d: spy('d', 1),\
             };\
             const copy = structuredClone(value);\
             order.join() + '/' + ('gone' in copy.late)"
        ),
        "a1,a2,key,value,b,b1,cause,d/false"
    );
}

/// Where an error came from is what its stack is for; the clone's own would
/// tell where it was cloned.
#[test]
fn a_cloned_error_keeps_its_stack() {
    const ERROR: &str = "(() => { function culprit() { return new TypeError('bad'); } \
                         return culprit(); })()";
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    assert_eq!(
        eval(
            &page,
            &format!(
                "const error = {ERROR}; const copy = structuredClone(error);\
                 [copy.stack === error.stack, copy.stack.includes('culprit'), copy.name,\
                  Object.keys(copy).length].join()"
            )
        ),
        "true,true,TypeError,0"
    );
    // A page may have put anything there, and the engine has to have none of
    // its own names in what comes out.
    assert_eq!(
        eval(
            &page,
            "const odd = new Error('e'); Object.defineProperty(odd, 'stack', { value: 'mine' });\
             Object.defineProperty(Error.prototype, 'stack', { get() { return 'replaced'; } });\
             [structuredClone(odd).stack,\
              structuredClone(new Error('e')).stack.includes('replaced')].join()"
        ),
        "mine,false"
    );
    assert_eq!(
        judge(
            ERROR,
            "(e) => e.stack.includes('culprit') + ' ' + /clone\\.js|bootstrap\\.js/.test(e.stack)"
        ),
        "true false"
    );
}

/// HTML serializes first and compares origins at delivery, so a message nobody
/// may read still throws for a bad value and still takes the buffer.
#[test]
fn the_target_origin_does_not_change_what_the_sender_sees() {
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    assert_eq!(
        eval(
            &page,
            "const spent = new ArrayBuffer(4); let name;\
             postMessage(spent, 'https://elsewhere.example', [spent]);\
             try { postMessage(() => {}, 'https://elsewhere.example'); } catch (e) { name = e.name; }\
             spent.detached + ' ' + name"
        ),
        "true DataCloneError"
    );
}

#[test]
fn blobs_and_files_cross_realms() {
    let page = judged_by_a_frame(
        "d => { d[1].text().then((t) => parent.postMessage(\
           [t, d[1] instanceof File, d[1].name, d[1].lastModified, d[0] instanceof File, d[0].type, d[0] === d[2]].join(),\
           '*')); return 'reading'; }",
    );
    eval(
        &page,
        "const blob = new Blob(['xhellox'], { type: 'text/plain' }).slice(1, 6, 'text/html');\
         const file = new File([blob], 'a.txt', { lastModified: 42 });\
         frame.contentWindow.postMessage([blob, file, blob], '*'); 'ok'",
    );
    page.settle(BUDGET);
    assert_eq!(
        eval(&page, "verdict"),
        "hello,true,a.txt,42,false,text/html,true"
    );
}

#[test]
fn a_getter_that_throws_reaches_the_sender_unchanged() {
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    assert_eq!(
        eval(
            &page,
            "const mine = new Error('mine'); let caught;\
             try { postMessage({ get x() { throw mine; } }, '*'); } catch (e) { caught = e; }\
             caught === mine"
        ),
        "true"
    );
}

/// Two messages of equal content are two objects, and one event always hands
/// back the same one.
#[test]
fn each_message_has_its_own_data_object() {
    let page = load_html_page(
        "<!DOCTYPE html><body><script>\
           window.events = []; addEventListener('message', (e) => events.push(e));\
           postMessage({ a: 1 }, '*'); postMessage({ a: 1 }, '*');\
         </script></body>",
        PageOptions::default(),
    )
    .expect("load");
    page.settle(BUDGET);
    assert_eq!(
        eval(
            &page,
            "events[0].data.a = 2;\
             [events.length, events[0].data === events[0].data, events[0].data.a, events[1].data.a].join()"
        ),
        "2,true,2,1"
    );
}

/// `new MessageEvent` is a constructor, not a clone: it keeps the very object,
/// and takes one that could not be cloned at all.
#[test]
fn a_constructed_event_keeps_the_value_it_was_given() {
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    assert_eq!(
        eval(
            &page,
            "const data = { f() {}, node: document.body };\
             const legacy = document.createEvent('MessageEvent');\
             legacy.initMessageEvent('message', false, false, data);\
             [new MessageEvent('message', { data }).data === data,\
              new PopStateEvent('popstate', { state: data }).state === data,\
              legacy.data === data,\
              new MessageEvent('message').data, new PopStateEvent('popstate').state].join()"
        ),
        "true,true,true,,"
    );
}

#[test]
fn history_state_is_a_structured_clone() {
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    assert_eq!(
        eval(
            &page,
            "const state = { when: new Date(5), seen: new Map([[1, 2]]) }; state.self = state;\
             history.pushState(state, '');\
             const { state: s } = history;\
             [s !== state, s === history.state, s.when.getTime(), s.seen.get(1), s.self === s].join()"
        ),
        "true,true,5,2,true"
    );
    // Equal contents, different entries: two states.
    assert_eq!(
        eval(
            &page,
            "history.pushState({ a: 1 }, ''); const first = history.state;\
             history.pushState({ a: 1 }, ''); first !== history.state"
        ),
        "true"
    );
}

/// `popstate` hands over `history.state` itself, not a second copy.
#[test]
fn popstate_carries_the_history_state_object() {
    let page =
        load_html_page("<!DOCTYPE html><body></body>", PageOptions::default()).expect("load");
    eval(
        &page,
        "history.replaceState({ at: new Date(1) }, ''); history.pushState(null, '');\
         addEventListener('popstate', (e) => { window.popped = e; window.same = e.state === history.state; });\
         history.back(); 'ok'",
    );
    page.settle(BUDGET);
    assert_eq!(
        eval(
            &page,
            "[same, popped.state.at.getTime(), popped.state === popped.state].join()"
        ),
        "true,1,true"
    );
}
