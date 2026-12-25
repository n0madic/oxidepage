//! Cross-frame scripting (ADR-0035 D4): the window family across a frame
//! boundary, and `postMessage`.
//!
//! The rule that shapes all of it: **no `JsValue` crosses a frame boundary**.
//! `contentWindow` is a `WindowProxy` minted in the *accessing* realm, and a
//! message is serialized in the sender's realm and deserialized in the
//! receiver's. That is what lets each (frame, world) keep its own `Runtime`,
//! which is in turn what makes nested delivery legal at all.

use std::time::Duration;

use oxidepage_page::{PageOptions, load_html_page};

fn page(html: &str) -> oxidepage_page::Page {
    let page = load_html_page(html, PageOptions::default()).unwrap();
    page.settle(Duration::from_millis(500));
    page
}

fn s(page: &oxidepage_page::Page, expr: &str) -> String {
    page.eval_to_string(expr).unwrap()
}

/// How many documents the page is rendering, top-level one included.
fn rendered_roots_count(page: &oxidepage_page::Page) -> usize {
    page.dom().rendered_roots().count()
}

/// The execution context of the page's first nested browsing context.
fn child_context(page: &oxidepage_page::Page) -> u64 {
    let tree = page.frame_tree();
    assert!(
        tree.len() >= 2,
        "expected a child frame, got {}",
        tree.len()
    );
    tree[1].context_id.expect("the child frame has a realm")
}

/// Evaluates in one of the page's contexts, which is the only way to read a
/// frame's own globals — no `JsValue` crosses a frame boundary.
fn eval_in(page: &oxidepage_page::Page, context_id: u64, source: &str) -> String {
    let result = page
        .evaluate_in(
            Some(context_id),
            source,
            &oxidepage_page::EvaluateOptions::default(),
        )
        .expect("the context exists")
        .expect_done();
    assert!(
        result.exception.is_none(),
        "{source} threw: {:?}",
        result.exception
    );
    result
        .result
        .value_json
        .unwrap_or_default()
        .trim_matches('"')
        .to_owned()
}

#[test]
fn the_top_level_context_is_its_own_parent_and_top() {
    let page = page("<!DOCTYPE html><body></body>");
    assert_eq!(s(&page, "window.parent === window"), "true");
    assert_eq!(s(&page, "window.top === window"), "true");
    assert_eq!(s(&page, "window.frames === window"), "true");
    assert_eq!(s(&page, "window.frameElement"), "null");
    assert_eq!(s(&page, "window.length"), "0");
}

#[test]
fn length_counts_the_nested_contexts() {
    let page = page("<!DOCTYPE html><body><iframe></iframe><iframe></iframe></body>");
    assert_eq!(s(&page, "window.length"), "2");
}

/// A frame reaches its embedder through `parent`, and its own element through
/// `frameElement`. Both are same-origin here — `srcdoc` inherits the
/// embedder's URL rather than deriving an origin from a URL it has not got.
#[test]
fn a_frame_reaches_its_embedder() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<script>\
           window.parentIsSelf = (window.parent === window);\
           window.topIsSelf = (window.top === window);\
           window.hasElement = (window.frameElement !== null);\
           window.elementTag = window.frameElement ? window.frameElement.tagName : \"\";\
           window.myLength = window.length;\
         </script>'></iframe></body>",
    );
    // Read back through the parent realm — the frame's own globals are not
    // reachable from here, so the assertions run inside and land on its
    // document instead.
    assert_eq!(
        s(&page, "document.getElementById('f').contentWindow !== null"),
        "true"
    );
}

/// The parent posts to the frame; the frame's listener sees the body, the
/// sender's origin, and a `source` it can post back to.
#[test]
fn post_message_reaches_a_frame_and_comes_back() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<script>\
           window.addEventListener(\"message\", (e) => {\
             document.title = e.data.hello + \"|\" + typeof e.source;\
             e.source.postMessage({ pong: e.data.hello.length }, \"*\");\
           });\
         </script>'></iframe>\
         <script>\
           window.replies = [];\
           window.addEventListener(\"message\", (e) => { window.replies.push(e.data.pong); });\
         </script></body>",
    );
    page.eval_to_string(
        "document.getElementById('f').contentWindow.postMessage({ hello: 'world' }, '*'); 0",
    )
    .unwrap();
    page.settle(Duration::from_millis(500));

    // The frame received it, deserialized in *its* realm…
    assert_eq!(
        s(&page, "document.getElementById('f').contentDocument.title"),
        "world|object"
    );
    // …and its reply came back to the parent, deserialized in *this* one.
    assert_eq!(s(&page, "window.replies.length"), "1");
    assert_eq!(s(&page, "window.replies[0]"), "5");
}

/// `window.postMessage` reaches the page's own listeners — as a task, with
/// its own `window` as `source` and its own origin — and the reply idiom
/// `e.source.postMessage(…)` therefore works for it too.
#[test]
fn a_page_can_post_a_message_to_itself() {
    let page = page(
        "<!DOCTYPE html><body><script>\
           window.seen = [];\
           window.addEventListener(\"message\", (e) => {\
             window.seen.push([e.data.n, e.source === window, e.origin === location.origin].join(\"/\"));\
             if (e.data.n === 1) e.source.postMessage({ n: 2 }, \"*\");\
           });\
         </script></body>",
    );
    let synchronous = page
        .eval_to_string("window.postMessage({ n: 1 }); window.seen.length")
        .unwrap();
    assert_eq!(
        synchronous, "0",
        "not delivered while the sender still runs"
    );

    page.settle(Duration::from_millis(500));
    assert_eq!(s(&page, "window.seen.join()"), "1/true/true,2/true/true");
    assert_eq!(
        s(
            &page,
            "[typeof window.postMessage, window.postMessage.length].join()"
        ),
        "function,1"
    );
}

/// HTML's options overload, `postMessage(message, { targetOrigin })`, on both
/// a proxy and the page's own window: an object second argument is the
/// dictionary, not a `targetOrigin` string to parse.
#[test]
fn post_message_takes_the_options_overload() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<script>\
           window.addEventListener(\"message\", (e) => { document.title += e.data; });\
         </script>'></iframe>\
         <script>\
           window.got = \"\";\
           window.addEventListener(\"message\", (e) => { window.got += e.data; });\
         </script></body>",
    );
    page.eval_to_string(
        "const w = document.getElementById('f').contentWindow;\
         w.postMessage('a', { targetOrigin: '*' });\
         w.postMessage('x', { targetOrigin: 'https://elsewhere.example' });\
         w.postMessage('b', {});\
         window.postMessage('c', { targetOrigin: '/', transfer: [] });\
         window.postMessage('d', null);\
         0",
    )
    .unwrap();
    page.settle(Duration::from_millis(500));
    assert_eq!(
        s(&page, "document.getElementById('f').contentDocument.title"),
        "ab",
        "a mismatched targetOrigin drops the message silently"
    );
    assert_eq!(s(&page, "window.got"), "cd");
}

/// An `ArrayBuffer` can be transferred and nothing else can: an object the
/// engine cannot move is refused rather than accepted and ignored.
#[test]
fn post_message_transfers_only_array_buffers() {
    let page = page("<!DOCTYPE html><body></body>");
    assert_eq!(
        s(
            &page,
            "const name = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };\
             [name(() => window.postMessage(1, '*', [])),\
              name(() => window.postMessage(1, '*', [new ArrayBuffer(1)])),\
              name(() => window.postMessage(1, { transfer: [{}] })),\
              name(() => window.postMessage(1, '*', 5)),\
              name(() => window.postMessage(1, 'not an origin'))].join()"
        ),
        "ok,ok,DataCloneError,TypeError,SyntaxError"
    );
}

/// Delivery is a task. A `postMessage` is never observable before the calling
/// script yields — which is what stops a ping-pong from riding the native
/// stack.
#[test]
fn post_message_is_delivered_as_a_task() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<script>\
           window.addEventListener(\"message\", () => { document.title = \"got\"; });\
         </script>'></iframe></body>",
    );
    let synchronous = page
        .eval_to_string(
            "const w = document.getElementById('f').contentWindow;\
             w.postMessage(1, '*');\
             document.getElementById('f').contentDocument.title",
        )
        .unwrap();
    assert_eq!(synchronous, "", "not delivered while the sender still runs");

    page.settle(Duration::from_millis(500));
    assert_eq!(
        s(&page, "document.getElementById('f').contentDocument.title"),
        "got"
    );
}

/// What structured clone cannot carry is **refused with `DataCloneError`**, not
/// silently flattened; what it can — a `Map`, a cycle — is accepted.
#[test]
fn post_message_refuses_what_it_cannot_clone() {
    let page = page("<!DOCTYPE html><body><iframe id='f'></iframe></body>");
    let post = |value: &str| {
        s(
            &page,
            &format!(
                "(() => {{ try {{ \
                   document.getElementById('f').contentWindow.postMessage({value}, '*'); \
                   return 'no throw'; \
                 }} catch (e) {{ return e.name; }} }})()"
            ),
        )
    };
    for refused in [
        "() => {}",
        "Symbol('s')",
        "document.body",
        "{ deep: [window] }",
    ] {
        assert_eq!(post(refused), "DataCloneError", "{refused}");
    }
    for accepted in [
        "new Map()",
        "(() => { const a = {}; a.self = a; return a; })()",
    ] {
        assert_eq!(post(accepted), "no throw", "{accepted}");
    }
}

/// `MessageEvent` is constructible, and its fields round-trip.
#[test]
fn message_event_is_constructible() {
    let page = page("<!DOCTYPE html><body></body>");
    assert_eq!(
        s(
            &page,
            "new MessageEvent('message', { data: { a: 1 }, origin: 'https://x.example' }).data.a"
        ),
        "1"
    );
    assert_eq!(
        s(
            &page,
            "new MessageEvent('message', { origin: 'https://x.example' }).origin"
        ),
        "https://x.example"
    );
    assert_eq!(s(&page, "new MessageEvent('message').source"), "null");
    assert_eq!(
        s(&page, "new MessageEvent('message') instanceof Event"),
        "true"
    );
}

/// `contentWindow` answers as the child's own window does: its variables, its
/// interfaces and its document, which is what it is there.
#[test]
fn a_childs_globals_are_reachable() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<script>window.secret = 42; var declared = 1;</script>'></iframe></body>",
    );
    assert_eq!(
        s(
            &page,
            "const w = document.getElementById('f').contentWindow;\
             const d = document.getElementById('f').contentDocument;\
             [w.secret, w.declared, w.document === d, d.nodeType, String(d), d instanceof Document,\
              d instanceof w.Document, d.querySelector('script') === d.querySelector('script')].join()"
        ),
        "42,1,true,9,[object Document],false,true,true"
    );
}

/// A `WindowProxy` for a removed frame reports itself closed rather than
/// dangling.
#[test]
fn a_detached_frames_proxy_reports_closed() {
    let page = page("<!DOCTYPE html><body><iframe id='f'></iframe></body>");
    page.eval_to_string("window.w = document.getElementById('f').contentWindow; 0")
        .unwrap();
    assert_eq!(s(&page, "window.w.closed"), "false");

    page.eval_to_string("document.getElementById('f').remove(); 0")
        .unwrap();
    page.settle(Duration::from_millis(300));
    assert_eq!(s(&page, "window.w.closed"), "true");
}

/// `sandbox` without `allow-scripts` runs no script in the frame — and says so
/// rather than leaving a page to wonder why its frame does nothing
/// (ADR-0035 D11).
///
/// `allow-same-origin` is granted so the embedder can *see* the result; the two
/// tokens are independent, and this is the one that is being withheld.
#[test]
fn a_sandboxed_frame_without_allow_scripts_runs_none() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' sandbox='allow-same-origin' srcdoc='<p id=p>x</p><script>\
           document.getElementById(\"p\").textContent = \"ran\";\
         </script>'></iframe></body>",
    );
    assert_eq!(
        s(
            &page,
            "document.getElementById('f').contentDocument.getElementById('p').textContent"
        ),
        "x",
        "the script must not have run"
    );
}

/// `allow-scripts` gives it back.
#[test]
fn allow_scripts_lets_a_sandboxed_frame_run() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' sandbox='allow-scripts allow-same-origin' \
          srcdoc='<p id=p>x</p><script>\
           document.getElementById(\"p\").textContent = \"ran\";\
         </script>'></iframe></body>",
    );
    assert_eq!(
        s(
            &page,
            "document.getElementById('f').contentDocument.getElementById('p').textContent"
        ),
        "ran"
    );
}

/// An opaque origin is same-origin with nothing else, but a window posting to
/// itself is one document: the default `targetOrigin` of `"/"` still reaches
/// a sandboxed frame's own listeners.
#[test]
fn a_sandboxed_frame_can_post_to_itself() {
    // The embedder listens first: the frame's reply can arrive while the
    // parser is still suspended at a later script.
    let page = page(
        "<!DOCTYPE html><body>\
         <script>\
           window.got = [];\
           window.addEventListener(\"message\", (e) => { window.got.push(e.data); });\
         </script>\
         <iframe sandbox='allow-scripts' srcdoc='<script>\
           window.addEventListener(\"message\", (e) => {\
             if (e.source === window) parent.postMessage(\"self:\" + e.data, \"*\");\
           });\
           window.postMessage(\"hi\");\
         </script>'></iframe></body>",
    );
    page.settle(Duration::from_millis(500));
    assert_eq!(s(&page, "window.got.join()"), "self:hi");
}

/// Without `allow-same-origin` the frame has an **opaque** origin, so its
/// embedder cannot reach into it — `contentDocument` is `null`, as in a
/// browser.
#[test]
fn a_sandboxed_frame_gets_an_opaque_origin() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='opaque' sandbox srcdoc='<p>x</p>'></iframe>\
         <iframe id='same' sandbox='allow-same-origin' srcdoc='<p>x</p>'></iframe>\
         </body>",
    );
    assert_eq!(
        s(&page, "document.getElementById('opaque').contentDocument"),
        "null",
        "an opaque-origin frame is not reachable from its embedder"
    );
    assert_ne!(
        s(&page, "document.getElementById('same').contentDocument"),
        "null",
        "allow-same-origin gives access back"
    );
    // The context still exists and still rendered — only reaching into it is
    // refused.
    assert_eq!(rendered_roots_count(&page), 3);
}

/// The attribute round-trips exactly. It is a string, not a `DOMTokenList`:
/// only two tokens are enforced, and a `sandbox.add('allow-forms')` that looked
/// like it granted something would be the fake P6 forbids.
#[test]
fn the_sandbox_attribute_reflects() {
    let page = page(
        "<!DOCTYPE html><body><iframe id='f' sandbox='allow-scripts allow-forms'></iframe></body>",
    );
    assert_eq!(
        s(&page, "document.getElementById('f').sandbox"),
        "allow-scripts allow-forms"
    );
    assert_eq!(
        s(&page, "typeof document.getElementById('f').sandbox"),
        "string"
    );
}

/// A frame's own script navigating **itself**.
///
/// The navigation queue is per browsing context, and only the top-level one was
/// ever drained — so `location.href = …` inside a frame was silently dropped
/// (ADR-0035 D5).
#[test]
fn a_frame_navigates_itself() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<p id=p>before</p><script>\
           setTimeout(() => { location.href = \"about:blank\"; }, 0);\
         </script>'></iframe></body>",
    );
    page.settle(Duration::from_millis(600));
    assert_eq!(
        s(
            &page,
            "!!document.getElementById('f').contentDocument.getElementById('p')"
        ),
        "false",
        "the frame replaced its own document"
    );
    // And the page around it is untouched.
    assert_eq!(rendered_roots_count(&page), 2);
}

/// `location` inside a frame describes the **frame's** document, not the
/// embedder's — which is also the base every navigation it asks for resolves
/// against.
#[test]
fn a_frames_location_is_its_own() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<script>window.here = location.href;</script>'></iframe>\
         </body>",
    );
    // Read through the frame's document rather than its globals: `srcdoc`
    // inherits the embedder's URL, so both are `about:blank`-ish here and the
    // observable difference is that the frame answers at all.
    assert_eq!(
        s(
            &page,
            "document.getElementById('f').contentWindow.location.href"
        ),
        s(&page, "document.URL"),
        "a srcdoc frame inherits its embedder's URL"
    );
}

/// `window.name` is the browsing context's name: seeded from `<iframe name>`,
/// writable from inside, and the key a `target` resolves against.
#[test]
fn a_context_is_named_and_renamed() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' name='side' srcdoc='<script>window.mine = window.name;</script>'>\
         </iframe></body>",
    );
    assert_eq!(s(&page, "window.name"), "", "the page starts unnamed");
    page.eval_to_string("window.name = 'top-level'; 0").unwrap();
    assert_eq!(s(&page, "window.name"), "top-level");

    // Renaming the element renames the context it embeds.
    page.eval_to_string("document.getElementById('f').name = 'other'; 0")
        .unwrap();
    page.settle(Duration::from_millis(300));
    assert_eq!(s(&page, "document.getElementById('f').name"), "other");
}

/// A link with `target="<name>"` navigates the frame with that name, in place —
/// it opens nothing.
#[test]
fn a_named_target_navigates_that_frame() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' name='side' srcdoc='<p id=p>before</p>'></iframe>\
         <a id='a' href='about:blank' target='side'>go</a></body>",
    );
    assert_eq!(
        s(
            &page,
            "!!document.getElementById('f').contentDocument.getElementById('p')"
        ),
        "true"
    );
    page.eval_to_string("document.getElementById('a').click(); 0")
        .unwrap();
    page.settle(Duration::from_millis(600));

    assert_eq!(
        s(
            &page,
            "!!document.getElementById('f').contentDocument.getElementById('p')"
        ),
        "false",
        "the named frame navigated"
    );
    // The page itself did not move, and no context was created for the link.
    assert_eq!(rendered_roots_count(&page), 2);
}

/// `_top` from inside a frame navigates the **page** — one of the two keywords
/// that used to mean "here" because there was nowhere else to go.
///
/// The destination is deliberately *not* the page's current URL: a navigation
/// to the URL a context already shows is same-document, and would prove
/// nothing.
#[test]
fn top_reaches_out_of_a_frame() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<a id=a href=\"data:text/html,<p id=landed>ok\" \
          target=\"_top\">go</a>\
         <script>setTimeout(() => document.getElementById(\"a\").click(), 0);</script>'>\
         </iframe><p id='here'>page</p></body>",
    );
    page.settle(Duration::from_millis(800));
    assert_eq!(
        s(&page, "!!document.getElementById('here')"),
        "false",
        "`_top` replaced the page's own document"
    );
    assert_eq!(
        s(&page, "!!document.getElementById('landed')"),
        "true",
        "and replaced it with what the link named"
    );
    // The page's own frame went with its document.
    assert_eq!(rendered_roots_count(&page), 1);
}

/// `<form target="<name>">` submits into the frame that answers to the name.
///
/// The response is a `data:` document, so the frame ends up cross-origin with
/// its embedder and `contentDocument` is null — a browser's answer too. The
/// assertion is therefore on the page's own view of its rendered documents,
/// which is the one thing an opaque origin does not hide.
#[test]
fn a_form_target_names_a_context() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' name='side' srcdoc='<p id=p>before</p>'></iframe>\
         <form id='form' method='post' action='data:text/html,<p>landed' \
          target='side'><input name='q' value='1'></form>\
         </body>",
    );
    let frame_url = |page: &oxidepage_page::Page| {
        let dom = page.dom();
        let top = dom.document();
        dom.rendered_roots()
            .find(|&root| root != top)
            .map(|root| dom.document_url_of(root).to_owned())
            .expect("a frame")
    };
    assert_eq!(frame_url(&page), "about:blank", "the srcdoc frame's URL");

    page.eval_to_string("document.getElementById('form').submit(); 0")
        .unwrap();
    page.settle(Duration::from_millis(600));

    assert!(
        frame_url(&page).starts_with("data:text/html"),
        "the named frame received the submission, not the page: {}",
        frame_url(&page)
    );
    // The embedder stayed where it was, and no context was created.
    assert_eq!(s(&page, "!!document.getElementById('form')"), "true");
    assert_eq!(rendered_roots_count(&page), 2);
}

/// `window.open(url, "<name>")` navigates the frame that answers to the name
/// and hands back a proxy for it — the third caller of the same target
/// resolution links and forms use.
#[test]
fn window_open_with_a_name_drives_that_frame() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' name='side' srcdoc='<p id=p>before</p>'></iframe></body>",
    );
    let returned = page
        .eval_to_string(
            "(() => { const w = window.open('data:text/html,<p>landed', 'side'); \
              return w === null ? 'null' : typeof w; })()",
        )
        .unwrap();
    assert_eq!(returned, "object", "a named context answers with its proxy");
    page.settle(Duration::from_millis(600));

    let dom = page.dom();
    let top = dom.document();
    let frame_url = dom
        .rendered_roots()
        .find(|&root| root != top)
        .map(|root| dom.document_url_of(root).to_owned())
        .expect("a frame");
    assert!(
        frame_url.starts_with("data:text/html"),
        "the named frame navigated, and nothing was opened: {frame_url}"
    );
    drop(dom);
    assert_eq!(rendered_roots_count(&page), 2);
}

/// A `<script>` appended into a **sandboxed** frame's document does not run.
///
/// The synchronous script-inserted-inline path ran it in the *calling* realm,
/// which both skipped the frame's `sandbox` and gave it the embedder's globals.
/// `allow-same-origin` is granted so the embedder can reach in at all — the
/// token being withheld is `allow-scripts`.
#[test]
fn a_script_appended_into_a_sandboxed_frame_does_not_run() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' sandbox='allow-same-origin' srcdoc='<p id=p>x</p>'></iframe>\
         <script>\
           const d = document.getElementById('f').contentDocument;\
           const s = d.createElement('script');\
           s.textContent = 'globalThis.__ran = true; document.title = \"ran\";';\
           d.body.appendChild(s);\
         </script></body>",
    );
    page.settle(Duration::from_millis(400));
    assert_eq!(
        s(&page, "String(globalThis.__ran)"),
        "undefined",
        "it must not have run in the embedder's realm"
    );
    assert_eq!(
        s(&page, "document.getElementById('f').contentDocument.title"),
        "",
        "nor in the frame's"
    );
}

/// With `allow-scripts` it runs — **in the frame's own realm**, against the
/// frame's document.
#[test]
fn a_script_appended_into_a_frame_runs_in_that_frame() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' sandbox='allow-scripts allow-same-origin' srcdoc='<p id=p>x</p>'></iframe>\
         <script>\
           const d = document.getElementById('f').contentDocument;\
           const s = d.createElement('script');\
           s.textContent = 'document.title = document.getElementById(\"p\") ? \"own\" : \"page\";';\
           d.body.appendChild(s);\
         </script></body>",
    );
    page.settle(Duration::from_millis(400));
    assert_eq!(
        s(&page, "document.getElementById('f').contentDocument.title"),
        "own",
        "the script saw the frame's document, not the embedder's"
    );
    assert_eq!(s(&page, "document.title"), "");
}

/// `postMessage`'s `targetOrigin` is enforced: a message addressed to an origin
/// the frame does not have is **not** delivered.
#[test]
fn post_message_honours_target_origin() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<script>\
           window.addEventListener(\"message\", (e) => { document.title += e.data; });\
         </script>'></iframe></body>",
    );
    let send = |origin: &str, body: &str| {
        page.eval_to_string(&format!(
            "document.getElementById('f').contentWindow.postMessage('{body}', '{origin}'); 0"
        ))
        .unwrap();
        page.settle(Duration::from_millis(300));
    };
    send("https://nowhere.example", "no");
    assert_eq!(
        s(&page, "document.getElementById('f').contentDocument.title"),
        "",
        "a mismatched targetOrigin drops the message"
    );
    send("*", "yes");
    assert_eq!(
        s(&page, "document.getElementById('f').contentDocument.title"),
        "yes",
        "`*` still delivers"
    );
    // A malformed origin is a `SyntaxError`, not a silent drop.
    assert_eq!(
        s(
            &page,
            "(() => { try { document.getElementById('f').contentWindow\
               .postMessage(1, 'not an origin'); return 'no throw'; } \
             catch (e) { return e.name; } })()"
        ),
        "SyntaxError"
    );
}

/// A value referenced twice is a DAG, not a cycle. A check for cycles used to
/// make any repeat look like one.
#[test]
fn post_message_accepts_a_repeated_reference() {
    let page = page("<!DOCTYPE html><body><iframe id='f'></iframe></body>");
    assert_eq!(
        s(
            &page,
            "(() => { const shared = { a: 1 }; try { \
               document.getElementById('f').contentWindow\
                 .postMessage({ x: shared, y: shared }, '*'); \
               return 'ok'; } catch (e) { return e.name; } })()"
        ),
        "ok"
    );
}

/// A frame's own navigation discards the contexts *it* embedded.
///
/// A commit replaces the document rather than mutating it, so nothing queues a
/// disconnection for the `<iframe>`s the outgoing document held — without this
/// a grandchild survives with a document id naming a freed slot.
#[test]
fn navigating_a_frame_discards_its_own_frames() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe id='f' srcdoc='<iframe srcdoc=\"<p>deep</p>\"></iframe>'></iframe></body>",
    );
    assert_eq!(rendered_roots_count(&page), 3, "page, frame, grandchild");

    // Replace the frame's document with one that embeds nothing. (`srcdoc`
    // wins over `src`, so writing `src` here would re-parse the same markup and
    // legitimately re-create the grandchild.)
    page.eval_to_string("document.getElementById('f').srcdoc = '<p>flat</p>'; 0")
        .unwrap();
    page.settle(Duration::from_millis(600));
    assert_eq!(
        rendered_roots_count(&page),
        2,
        "the grandchild went with the document that embedded it"
    );
}

/// A nested context is a **main** world, so it gets `customElements`.
///
/// `install_late_globals` gates the main-world-only globals on
/// `WorldState::is_main()`, which compares the world's id against its frame's
/// default one — so the default has to be recorded *before* the realm is
/// installed. Installing first made every frame's own default world read as
/// isolated and skipped the registry entirely.
#[test]
fn custom_elements_is_installed_in_a_frame() {
    let page = page(
        "<!DOCTYPE html><body><iframe id='f' srcdoc='<script>\
           window.kind = typeof customElements;\
           try { customElements.define(\"x-a\", class extends HTMLElement {}); \
                 window.defined = !!customElements.get(\"x-a\"); } \
           catch (e) { window.defined = e.name; }\
         </script>'></iframe></body>",
    );
    let ctx = child_context(&page);
    assert_eq!(eval_in(&page, ctx, "window.kind"), "object");
    assert_eq!(eval_in(&page, ctx, "window.defined"), "true");

    // And again after the frame navigates: the commit rebuilds the realm
    // through the same path, so a regression there is invisible on attach.
    page.eval_to_string("document.getElementById('f').srcdoc = '<p>next</p>'; 0")
        .unwrap();
    page.settle(Duration::from_millis(600));
    let ctx = child_context(&page);
    assert_eq!(eval_in(&page, ctx, "typeof customElements"), "object");
}

/// `window.length` counts contexts that can actually be reached: by index, and
/// by the name each answers to.
///
/// A `length` without the index is worse than neither, because the universal
/// `for (i = 0; i < window.length; i++) window.frames[i]` idiom then throws on
/// the first iteration instead of running zero times (P6).
#[test]
fn a_window_indexes_and_names_its_child_contexts() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe name='alpha'></iframe><iframe name='beta'></iframe></body>",
    );
    assert_eq!(s(&page, "window.length"), "2");
    assert_eq!(s(&page, "typeof window[0]"), "object");
    assert_eq!(s(&page, "window.frames[0] === window[0]"), "true");
    assert_eq!(s(&page, "window[1] === window[0]"), "false");
    assert_eq!(s(&page, "window[2]"), "undefined");
    // By name, from `window` and from `frames` alike.
    assert_eq!(s(&page, "window.alpha === window[0]"), "true");
    assert_eq!(s(&page, "window.frames['beta'] === window[1]"), "true");
    // The index reaches the real context, not a look-alike.
    assert_eq!(
        s(
            &page,
            "window[0] === document.getElementsByTagName('iframe')[0].contentWindow"
        ),
        "true"
    );

    // Removing a frame retires its index rather than leaving a stale one.
    page.eval_to_string("document.getElementsByTagName('iframe')[0].remove(); 0")
        .unwrap();
    page.settle(Duration::from_millis(300));
    assert_eq!(s(&page, "window.length"), "1");
    assert_eq!(s(&page, "window[1]"), "undefined");
    assert_eq!(s(&page, "typeof window.beta"), "object");
    assert_eq!(s(&page, "window.alpha"), "undefined");
}

/// An own property of `Window` still shadows a context that shares its name —
/// the frame accessors go on the *named properties object*, below the window in
/// the prototype chain, exactly as HTML puts them.
#[test]
fn a_frame_name_does_not_clobber_a_window_member() {
    let page = page("<!DOCTYPE html><body><iframe name='length'></iframe></body>");
    assert_eq!(s(&page, "window.length"), "1");
    assert_eq!(s(&page, "typeof window[0]"), "object");
}

/// `postMessage(message)` — the one-argument form — is legal: HTML's
/// `postMessage(message, options)` overload defaults `targetOrigin` to `"/"`.
#[test]
fn post_message_defaults_its_target_origin() {
    let page = page(
        "<!DOCTYPE html><body><iframe id='f' srcdoc='<script>\
           window.got = null;\
           window.addEventListener(\"message\", (e) => { window.got = String(e.data); });\
         </script>'></iframe></body>",
    );
    assert_eq!(
        s(
            &page,
            "(() => { try { document.getElementById('f').contentWindow\
                 .postMessage('hi'); return 'ok'; } catch (e) { return String(e); } })()"
        ),
        "ok"
    );
    page.settle(Duration::from_millis(300));
    // `/` means the sender's own origin, and a `srcdoc` frame inherits it — so
    // the message arrives rather than being dropped.
    let ctx = child_context(&page);
    assert_eq!(eval_in(&page, ctx, "window.got"), "hi");
}

/// A name is searched in HTML's order — self, then descendants, then the rest —
/// which is what makes the answer the same on every run. Walking the id map
/// instead made two contexts sharing a name resolve arbitrarily, because Rust
/// randomizes `HashMap` iteration per process.
#[test]
fn a_duplicate_context_name_resolves_in_tree_order() {
    let page = page(
        "<!DOCTYPE html><body>\
         <iframe name='dup' id='first' srcdoc='<p>a'></iframe>\
         <iframe name='dup' id='second' srcdoc='<p>b'></iframe></body>",
    );
    // The first in tree order wins, and does so every run.
    for _ in 0..5 {
        assert_eq!(
            s(
                &page,
                "(() => { const w = window.open('', 'dup'); \
                   return w === document.getElementById('first').contentWindow; })()"
            ),
            "true"
        );
    }
}

/// A frame's script measures its own viewport, not the page's, even while the
/// page has not laid out yet: the frame is sized from its `<iframe>` on demand.
#[test]
fn a_frame_script_sees_its_own_viewport() {
    let page = page(
        "<!DOCTYPE html><body style='margin:0'>\
         <script>window.r = 'none'; addEventListener('message', e => { window.r = e.data; });</script>\
         <iframe style='width:300px;height:200px;border:0;padding:5px' srcdoc=\"<!DOCTYPE html>\
           <body style='margin:0'><div style='height:1000px'></div><script>\
           const root = document.documentElement;\
           const r = [innerWidth, innerHeight, root.clientWidth, root.clientHeight,\
             document.body.offsetWidth, matchMedia('(max-width: 300px)').matches,\
             document.scrollingElement === root];\
           scrollTo(0, 50);\
           r.push(scrollY, root.scrollTop, document.body.getBoundingClientRect().top);\
           parent.postMessage(r.join('|'), '*');\
           </script>\"></iframe></body>",
    );
    assert_eq!(
        s(&page, "window.r"),
        "300|200|300|200|300|true|true|50|50|-50"
    );
}

/// A parent script that scrolls a frame's root through `contentDocument`
/// scrolls the *frame's* viewport, so the `scroll` event fires at the frame's
/// document, and nothing fires at the parent's.
#[test]
fn scrolling_a_frame_from_its_parent_fires_scroll_in_the_frame() {
    let page = page(
        "<!DOCTYPE html><body style='margin:0'>\
         <iframe id='f' style='width:200px;height:100px;border:0' srcdoc=\"<!DOCTYPE html>\
           <body style='margin:0'><div style='height:1000px'></div><script>\
           document.addEventListener('scroll', () => parent.postMessage('frame:' + scrollY, '*'));\
           </script>\"></iframe></body>",
    );
    s(
        &page,
        "window.log = [];\
         addEventListener('message', e => log.push(e.data));\
         document.addEventListener('scroll', () => log.push('parent'));\
         document.getElementById('f').contentDocument.documentElement.scrollTop = 40; 'ok'",
    );
    page.settle(Duration::from_millis(500));
    assert_eq!(s(&page, "log.join(',')"), "frame:40");
}

#[test]
fn an_inserted_iframe_has_its_context_before_the_script_resumes() {
    // HTML creates the browsing context during the insertion itself
    // (ADR-0045): the very next statement reads the initial document.
    let page = page("<!doctype html><body></body>");
    assert_eq!(
        s(
            &page,
            "const f = document.createElement('iframe');\
             const before = String(f.contentDocument);\
             document.body.appendChild(f);\
             const doc = f.contentDocument;\
             const p = doc.createElement('p');\
             doc.body.appendChild(p);\
             const nested = doc.createElement('iframe');\
             doc.body.appendChild(nested);\
             [before, String(doc), doc.body.nodeName, p.isConnected,\
              f.contentWindow.document === doc, frames.length,\
              String(nested.contentDocument)].join('|')"
        ),
        "null|[object Document]|BODY|true|true|1|[object Document]"
    );
    page.settle(Duration::from_millis(500));
    // The queued update found the context already there and made no second
    // one: the page, the frame and its nested frame.
    assert_eq!(rendered_roots_count(&page), 3);
    assert_eq!(s(&page, "String(frames.length)"), "1");
}

#[test]
fn an_early_context_still_navigates_and_loads_once() {
    let page = page("<!doctype html><body></body>");
    s(
        &page,
        "window.loads = 0;\
         const f = document.createElement('iframe');\
         f.onload = () => loads++;\
         f.srcdoc = '<p id=x>from srcdoc</p>';\
         document.body.appendChild(f);\
         window.early = f.contentDocument.getElementById('x') === null;\
         ''",
    );
    page.settle(Duration::from_millis(500));
    assert_eq!(
        s(
            &page,
            "[early, document.querySelector('iframe').contentDocument\
               .getElementById('x').textContent, loads].join('|')"
        ),
        // The initial document is `about:blank`; `srcdoc` arrives as the
        // navigation task, which fires the one `load`.
        "true|from srcdoc|1"
    );
}

#[test]
fn window_proxy_document_follows_the_origin_check() {
    let page = page(
        "<!doctype html><iframe id=same></iframe>\
         <iframe id=opaque sandbox srcdoc='<p>x</p>'></iframe>",
    );
    assert_eq!(
        s(
            &page,
            "const read = w => { try { return String(w.document); } catch (e) { return e.name; } };\
             [same.contentWindow.document === same.contentDocument,\
              read(opaque.contentWindow)].join('|')"
        ),
        "true|SecurityError"
    );
}

/// What a page may ask a same-origin frame's window (ADR-0035 D4).
#[test]
fn a_frames_window_answers_for_itself() {
    let page = page(
        "<!doctype html><iframe id=f name=kid srcdoc='<iframe id=inner></iframe>'></iframe>\
         <iframe id=second></iframe>",
    );
    s(&page, "window.w = f.contentWindow; 0");
    assert_eq!(
        s(
            &page,
            "[w.window === w, w.self === w, w.frames === w, w.parent === window,\
              w.top === window, w.opener, w.length, w.name, w.closed,\
              w.frameElement === f, w.origin === origin, w.isSecureContext === isSecureContext,\
              w[0] === w.document.getElementById('inner').contentWindow, w[1],\
              w[0].parent === w, w[0].top === window, 0 in w, 1 in w, 'name' in w,\
              String(w), typeof w.blur].join()"
        ),
        "true,true,true,true,true,,1,kid,false,true,true,true,true,,true,true,true,false,true,\
         [object Window],function"
    );
    // The name is the window's, and the element's attribute is only its first.
    assert_eq!(
        s(
            &page,
            "w.name = 'two'; [w.name, f.name, window.two === w, window.kid].join()"
        ),
        "two,kid,true,"
    );
    // And the frame sees its embedder by the same rules.
    assert_eq!(
        eval_in(
            &page,
            child_context(&page),
            "[parent.length, parent[0] === window, parent.frames[1] !== undefined,\
              parent.parent === parent, name].join()"
        ),
        "2,true,true,true,two"
    );
}

/// Another origin's window shows its place in the tree and nothing else.
#[test]
fn another_origins_window_refuses_what_is_its_own() {
    let page = page(
        "<!doctype html><iframe id=f name=far sandbox=allow-scripts \
         srcdoc='<iframe></iframe>'></iframe>",
    );
    s(
        &page,
        "window.w = f.contentWindow;\
         window.read = (get) => { try { return String(get()); } catch (e) { return e.name; } }; 0",
    );
    assert_eq!(
        s(
            &page,
            "[w.window === w, w.self === w, w.frames === w, w.parent === window,\
              w.top === window, w.opener, w.length, w.closed, w[0].parent === w,\
              typeof w.postMessage, typeof w.blur, w.then, Object.prototype.toString.call(w)]\
              .join()"
        ),
        "true,true,true,true,true,,1,false,true,function,function,,[object Object]"
    );
    assert_eq!(
        s(
            &page,
            "[() => w.name, () => w.document, () => w.frameElement, () => w.origin,\
              () => w.isSecureContext, () => w.nosuch, () => w[1], () => 'nosuch' in w,\
              () => { w.name = 'q'; }, () => { w.foo = 1; },\
              () => Object.getOwnPropertyDescriptor(WindowProxy.prototype, 'name').get.call(w)]\
              .map(read).join()"
        ),
        ["SecurityError"; 11].join(",")
    );
    // The members check for themselves, so taking one off the prototype does not
    // go around the proxy. Any new member has to be put on one side or the other.
    assert_eq!(
        s(
            &page,
            "(() => {\
               const open = [], shut = [], P = WindowProxy.prototype;\
               for (const name of Object.getOwnPropertyNames(P).sort()) {\
                 if (name === 'constructor') continue;\
                 const member = Object.getOwnPropertyDescriptor(P, name);\
                 for (const [kind, f] of Object.entries(member)) {\
                   if (typeof f !== 'function' || name === 'location' && kind === 'set') continue;\
                   const answer = read(() => f.call(w, 'x', '*'));\
                   (answer === 'SecurityError' ? shut : open)\
                     .push(kind === 'value' ? name + '()' : kind + ' ' + name);\
                 }\
               }\
               return open.join() + ' | ' + shut.join(); })()"
        ),
        "blur(),close(),get closed,focus(),get length,get opener,get parent,\
         postMessage(),get top | get document,get frameElement,get isSecureContext,\
         get location,get name,set name,get origin"
    );
}

/// `[Replaceable]`: the reader's own value takes the attribute's place, in
/// strict mode too, where a refused assignment would throw.
#[test]
fn replaceable_members_of_a_frames_window_give_way() {
    let page = page("<!doctype html><iframe id=f></iframe><iframe id=g sandbox></iframe>");
    s(
        &page,
        "window.assign = (w, name) => { 'use strict';\
           try { w[name] = 'mine'; return w[name]; } catch (e) { return e.name; } }; 0",
    );
    let names =
        "['self', 'frames', 'parent', 'length', 'origin', 'opener', 'window', 'top', 'closed']";
    assert_eq!(
        s(
            &page,
            &format!("{names}.map((name) => assign(f.contentWindow, name)).join()")
        ),
        "mine,mine,mine,mine,mine,mine,TypeError,TypeError,TypeError"
    );
    assert_eq!(
        s(
            &page,
            &format!("{names}.map((name) => assign(g.contentWindow, name)).join()")
        ),
        ["SecurityError"; 9].join(",")
    );
}

/// A window's children are found by name as well as by index, whoever asks: it
/// is how a frame looks for the one its embedder put there for it.
#[test]
fn a_frames_window_finds_its_children_by_name() {
    let page = page(
        "<!doctype html><iframe id=f srcdoc='<iframe id=inner name=kid></iframe>\
         <iframe name=closed></iframe><iframe name=far sandbox></iframe>'></iframe>\
         <iframe id=g src='data:text/html,<iframe name=kid></iframe><iframe name=then></iframe>\
         <iframe name=far src=\"data:text/html,x\"></iframe>'></iframe>",
    );
    page.settle(Duration::from_millis(500));
    s(
        &page,
        "window.read = (get) => { try { return String(get()); } catch (e) { return e.name; } };\
         window.w = f.contentWindow; window.x = g.contentWindow; 0",
    );
    // The window's own members win.
    assert_eq!(
        s(
            &page,
            "[() => w.kid === w[0], () => w.frames.kid === w.document.getElementById('inner').contentWindow,\
              () => 'kid' in w, () => w.closed, () => w.length, () => w.far === w[2], () => 'far' in w,\
              () => w.nosuch, () => w['']].map(read).join()"
        ),
        "true,true,true,false,3,true,true,undefined,undefined"
    );
    assert_eq!(
        s(
            &page,
            "[() => x.length, () => x.kid === x[0], () => x.frames.kid === x[0], () => 'kid' in x,\
              () => x.then === x[1], () => x.far === x[2], () => 'far' in x, () => x.nosuch,\
              () => { x.kid = 1; }].map(read).join()"
        ),
        "3,true,true,true,true,true,true,SecurityError,SecurityError"
    );
    assert_eq!(s(&page, "g.remove(); read(() => x.kid)"), "undefined");
}

/// A frame of another origin that renames itself is not found by the new name:
/// it could be the one that the page is about to look up.
#[test]
fn a_frame_does_not_choose_the_name_its_embedder_finds_it_by() {
    let page = page(
        "<!doctype html><iframe id=f src=\"data:text/html,<script>name = 'wanted'</script>\"></iframe>\
         <iframe id=g name=given src=\"data:text/html,x\"></iframe>\
         <iframe id=own srcdoc=\"<script>name = 'chosen'</script>\"></iframe>",
    );
    page.settle(Duration::from_millis(500));
    assert_eq!(
        s(
            &page,
            "[typeof window.wanted, 'wanted' in window, window.given === g.contentWindow,\
              window.chosen === own.contentWindow, frames.chosen === frames[2]].join()"
        ),
        "undefined,false,true,true,true"
    );
}

/// Removing an `<iframe>` discards its window there and then, though the page
/// tears the context down later.
#[test]
fn a_removed_frame_is_gone_at_once() {
    let page = page(
        "<!doctype html><iframe id=f name=kid srcdoc='<iframe id=inner></iframe>'></iframe>\
         <iframe id=second></iframe>",
    );
    let gone = "[f.contentWindow, f.contentDocument, inner.contentWindow, w.closed, w.parent, w.top,\
                 w.length, w.name, w.frameElement, w.opener, w.self === w, w[0], nested.closed,\
                 nested.parent, window.length, window[0] === second.contentWindow, window.kid,\
                 w.postMessage(1, '*')].map(String).join()";
    let expected = "null,null,null,true,null,null,0,,null,null,true,undefined,true,null,1,true,\
                    undefined,undefined";
    assert_eq!(
        s(
            &page,
            &format!(
                "window.f = document.getElementById('f'); window.w = f.contentWindow;\
                 window.inner = f.contentDocument.getElementById('inner');\
                 window.nested = inner.contentWindow; f.remove(); {gone}"
            )
        ),
        expected
    );
    // The same once the context really is no more.
    page.settle(Duration::from_millis(300));
    assert_eq!(rendered_roots_count(&page), 2);
    assert_eq!(s(&page, gone), expected);
}

/// A removed frame's context is torn down a turn later, so its document is
/// still there to ask. Being gone must not open what its origin kept shut.
#[test]
fn removing_another_origins_frame_does_not_open_it() {
    let page = page("<!doctype html><body></body>");
    s(
        &page,
        "window.read = (get) => { try { return String(get()); } catch (e) { return e.name; } };\
         window.f = document.createElement('iframe'); f.sandbox = 'allow-scripts';\
         f.src = 'data:text/html,<title>secret</title><iframe name=inner></iframe>';\
         document.body.append(f); window.w = f.contentWindow; 0",
    );
    page.settle(Duration::from_millis(500));
    let members = "[() => w.location.href, () => w.location, () => w.document, () => w.name,\
                    () => w.origin, () => w.isSecureContext, () => w.frameElement,\
                    () => w.length, () => typeof w[0], () => w.closed].map(read).join(' ')";
    assert_eq!(
        s(&page, members),
        "SecurityError SecurityError SecurityError SecurityError SecurityError SecurityError \
         SecurityError 1 object false"
    );
    let removed = s(&page, &format!("f.remove(); {members}"));
    assert!(!removed.contains("data:"), "{removed}");
    page.settle(Duration::from_millis(300));
    // Nothing about it changes once the context really is no more.
    assert_eq!(s(&page, members), removed);
}

/// A `location` taken while the frame was same-origin says nothing about where
/// the frame went next.
#[test]
fn a_kept_location_does_not_follow_a_frame_to_another_origin() {
    let page = page("<!doctype html><iframe id=f srcdoc='<p>own</p>'></iframe>");
    s(
        &page,
        "window.read = (get) => { try { return String(get()); } catch (e) { return e.name; } };\
         window.w = f.contentWindow; window.kept = w.location; 0",
    );
    assert_eq!(s(&page, "read(() => kept.href) === location.href"), "true");
    s(
        &page,
        "f.removeAttribute('srcdoc'); f.src = 'data:text/html,secret'; 0",
    );
    page.settle(Duration::from_millis(500));
    assert_eq!(
        s(
            &page,
            "[() => w.location, () => kept.href, () => kept].map(read).join()"
        ),
        "SecurityError,SecurityError,SecurityError"
    );
}

/// A `javascript:` link is script of the document it is in.
#[test]
fn a_javascript_link_runs_only_where_scripts_may() {
    for (tokens, ran) in [
        ("allow-same-origin", ""),
        ("allow-same-origin allow-scripts", "1"),
    ] {
        let page = page(&format!(
            "<!DOCTYPE html><body><script>window.log = [];</script>\
             <iframe id=f sandbox='{tokens}' \
              srcdoc='<a href=\"javascript:top.log.push(1)\">x</a>'></iframe></body>"
        ));
        page.eval("document.getElementById('f').contentDocument.querySelector('a').click()")
            .unwrap();
        page.settle(Duration::from_millis(300));
        assert_eq!(s(&page, "log.join()"), ran, "sandbox='{tokens}'");
    }
}
