//! Small members of `window`, `document` and elements that pages read, checked
//! against what Chrome answers to the same expressions.

use std::time::Duration;

use oxidepage_js::JsValue;
use oxidepage_page::{Page, PageOptions, load_html_page};

fn page(html: &str) -> Page {
    let page = load_html_page(html, PageOptions::default()).unwrap();
    page.settle(Duration::from_millis(500));
    page
}

fn s(page: &Page, expr: &str) -> String {
    page.eval_to_string(expr).unwrap()
}

/// The name of what `expr` throws, or what it is.
fn attempt(page: &Page, expr: &str) -> String {
    s(
        page,
        &format!("(() => {{ try {{ return String({expr}); }} catch (e) {{ return e.name; }} }})()"),
    )
}

#[test]
fn the_window_describes_its_place() {
    let page = page("<!doctype html><iframe id=f></iframe>");
    assert_eq!(
        s(
            &page,
            "[opener, crossOriginIsolated, outerWidth === innerWidth, outerHeight === innerHeight,\
              screenX, screenY, screenLeft, screenTop, JSON.stringify(status),\
              typeof focus, typeof blur].map(String).join()"
        ),
        "null,false,true,true,0,0,0,0,\"\",function,function"
    );
    // `about:blank` has an origin of its own, which has no name.
    assert_eq!(s(&page, "[origin, isSecureContext].join()"), "null,true");
    // Memory shared between threads takes an isolated page.
    assert_eq!(
        s(&page, "[typeof SharedArrayBuffer, typeof Atomics].join()"),
        "undefined,object"
    );
}

/// `[Replaceable]`: a page's own variable of the name wins, and reading it
/// back is reading the page's value.
#[test]
fn replaceable_attributes_give_way_to_the_page() {
    let page = page("<!doctype html>");
    assert_eq!(
        s(
            &page,
            "origin = 'mine'; outerWidth = 3; screenX = '4'; parent = 5; length = 6; screen = 7;\
             [origin, outerWidth, typeof screenX, parent, length, screen].join()"
        ),
        "mine,3,string,5,6,7"
    );
    assert_eq!(
        s(
            &page,
            "opener = null; const before = opener; opener = 5; status = 3;\
             [before, opener, typeof status].map(String).join()"
        ),
        "null,5,string"
    );
    // These two are not, so a page cannot talk itself into being secure.
    assert_eq!(
        s(
            &page,
            "isSecureContext = false; crossOriginIsolated = true;\
             [isSecureContext, crossOriginIsolated].join()"
        ),
        "true,false"
    );
}

#[test]
fn a_document_says_whether_it_is_seen_and_how_old_it_is() {
    let page = page("<!doctype html><iframe id=f></iframe>");
    assert_eq!(
        s(
            &page,
            "const other = document.implementation.createHTMLDocument('');\
             [document.hidden, document.visibilityState, other.hidden, other.visibilityState,\
              f.contentDocument.visibilityState, document.onvisibilitychange].map(String).join()"
        ),
        "false,visible,true,hidden,visible,null"
    );
    assert_eq!(
        s(
            &page,
            "let heard = 0; document.onvisibilitychange = () => heard++;\
             document.dispatchEvent(new Event('visibilitychange')); heard"
        ),
        "1"
    );
    // No response, no date: the time of asking.
    assert_eq!(
        s(
            &page,
            r"[/^\d\d\/\d\d\/\d{4} \d\d:\d\d:\d\d$/.test(document.lastModified),
               Math.abs(Date.parse(document.lastModified) - Date.now()) < 60000].join()"
        ),
        "true,true"
    );
}

#[test]
fn elements_are_found_by_name() {
    let page = page(
        "<!doctype html><form name=f><input name=n><img name=n></form><p name=n></p>\
         <svg name=n></svg>",
    );
    assert_eq!(
        s(
            &page,
            "const list = document.getElementsByName('n'); const before = list.length;\
             document.querySelector('p').remove();\
             [before, list.length, list[1].tagName, list.item(5), list instanceof NodeList,\
              document.getElementsByName('N').length].map(String).join()"
        ),
        "3,2,IMG,null,true,0"
    );
}

#[test]
fn draggable_and_spellcheck_have_defaults() {
    let page = page("<!doctype html><div id=d><b id=b></b></div><a id=a></a>");
    assert_eq!(
        s(
            &page,
            "const read = () => [d.draggable, new Image().draggable, a.draggable].join();\
             const first = read(); a.href = 'x'; d.draggable = true; const second = read();\
             const markup = d.getAttribute('draggable'); d.setAttribute('draggable', 'auto');\
             [first, second, markup, d.draggable].join('|')"
        ),
        "false,true,false|true,true,true|true|false"
    );
    assert_eq!(
        s(
            &page,
            "const now = () => [d.spellcheck, b.spellcheck].join(); const start = now();\
             d.spellcheck = false; const off = now(); b.setAttribute('spellcheck', '');\
             [start, off, now(), d.getAttribute('spellcheck')].join('|')"
        ),
        "true,true|false,false|false,true|false"
    );
}

/// The property keeps the nonce to itself: a selector must not read it back.
#[test]
fn a_nonce_set_by_script_stays_out_of_the_attribute() {
    let page = page("<!doctype html><script id=x nonce=abc></script>");
    assert_eq!(
        s(
            &page,
            "const now = (el) => el.nonce + '/' + el.getAttribute('nonce');\
             const seen = [now(x)]; x.nonce = 'secret'; seen.push(now(x), now(x.cloneNode()));\
             x.setAttribute('nonce', 'later'); seen.push(now(x)); x.nonce = 'again';\
             x.removeAttribute('nonce'); seen.push(now(x));\
             const g = document.createElementNS('http://www.w3.org/2000/svg', 'g');\
             g.nonce = 'n'; seen.push(now(g)); seen.join()"
        ),
        "abc/abc,secret/abc,secret/abc,later/later,/null,n/null"
    );
}

#[test]
fn option_is_a_constructor() {
    let page = page("<!doctype html>");
    assert_eq!(
        s(
            &page,
            "const o = new Option('te xt', 'v', true, true); const plain = new Option();\
             const only = new Option('a', undefined, true);\
             [o.outerHTML, o.selected, plain.outerHTML, plain.selected, only.outerHTML,\
              only.selected, o instanceof HTMLOptionElement,\
              Option.prototype === HTMLOptionElement.prototype].join('|')"
        ),
        "<option value=\"v\" selected=\"\">te xt</option>|true|<option></option>|false|\
         <option selected=\"\">a</option>|false|true|true"
    );
    assert_eq!(attempt(&page, "Option('a')"), "TypeError");
    // Constructing one does not make it dirty: the attribute goes on deciding.
    assert_eq!(
        s(
            &page,
            "const late = new Option('a', 'a'); late.defaultSelected = true;\
             const list = document.createElement('select');\
             list.append(new Option('b', 'b'), new Option('c', 'c'));\
             list.options[1].setAttribute('selected', '');\
             const off = new Option('d', 'd', true, false);\
             [late.selected, list.value, off.selected].join()"
        ),
        "true,c,false"
    );
}

#[test]
fn crypto_is_an_interface() {
    let page = page("<!doctype html>");
    assert_eq!(
        s(
            &page,
            "[crypto instanceof Crypto, String(crypto), Object.keys(crypto).length,\
              Object.keys(Crypto.prototype).join('+'), 'subtle' in crypto,\
              crypto.getRandomValues(new Uint8Array(4)).length,\
              /^[0-9a-f-]{36}$/.test(crypto.randomUUID())].join()"
        ),
        "true,[object Crypto],0,getRandomValues+randomUUID,false,4,true"
    );
    for refused in [
        "new Crypto()",
        "crypto.randomUUID.call({})",
        "crypto.getRandomValues.call({}, new Uint8Array(1))",
        "crypto.getRandomValues([])",
    ] {
        assert_eq!(attempt(&page, refused), "TypeError", "{refused}");
    }
    assert_eq!(
        attempt(&page, "crypto.getRandomValues(new Float32Array(1))"),
        "TypeMismatchError"
    );
}

/// `reportError()` is an `error` event first, and the page's error only when
/// nothing handled it.
#[test]
fn a_reported_error_goes_to_the_window_first() {
    let page = page("<!doctype html>");
    let _ = page.drain_errors();
    assert_eq!(
        s(
            &page,
            "const seen = []; window.onerror = (message, url, line, column, error) => {\
               seen.push(message, error.name); return true; };\
             reportError(new TypeError('boo')); window.onerror = null;\
             addEventListener('error', (e) => seen.push(e.type, e.message, String(e.error)));\
             reportError('text'); seen.join()"
        ),
        "Uncaught TypeError: boo,TypeError,error,Uncaught text,text"
    );
    let errors = page.drain_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].message, "text");
    assert_eq!(attempt(&page, "reportError()"), "TypeError");
}

/// `Error.prepareStackTrace` runs whenever an exception is made, those of the
/// engine included, and may use the engine as any script does.
#[test]
fn a_stack_hook_may_use_the_dom_while_a_call_fails() {
    let page = load_html_page(
        "<!DOCTYPE html><body><p id=p>text</p><div id=host></div></body>",
        PageOptions::default(),
    )
    .unwrap();
    page.eval(
        "host.attachShadow({ mode: 'open' });\
         var hooked = 0;\
         Error.prepareStackTrace = () => {\
           hooked += 1;\
           document.title = document.body.appendChild(document.createElement('i')).localName;\
           new URL('http://a.example/');\
           p.getBoundingClientRect(); getComputedStyle(p).color;\
           return 'made';\
         };\
         var root = document.documentElement, body = document.body;",
    )
    .unwrap();
    let calls = [
        ("body.appendChild(root)", "HierarchyRequestError"),
        ("body.insertBefore(root, p)", "HierarchyRequestError"),
        ("body.insertBefore(new Text(''), root)", "NotFoundError"),
        ("body.removeChild(root)", "NotFoundError"),
        ("body.replaceChild(root, p)", "HierarchyRequestError"),
        ("body.append(root)", "HierarchyRequestError"),
        ("body.prepend(root)", "HierarchyRequestError"),
        ("body.replaceChildren(root)", "HierarchyRequestError"),
        ("p.before(root)", "HierarchyRequestError"),
        ("p.after(root)", "HierarchyRequestError"),
        ("p.replaceWith(root)", "HierarchyRequestError"),
        ("root.attachShadow({ mode: 'open' })", "NotSupportedError"),
        ("host.attachShadow({ mode: 'open' })", "NotSupportedError"),
        ("AbortSignal.abort().throwIfAborted()", "AbortError"),
        ("p.insertAdjacentText('bad', 'x')", "SyntaxError"),
        ("p.insertAdjacentHTML('bad', 'x')", "SyntaxError"),
        ("p.insertAdjacentElement('bad', p)", "SyntaxError"),
        ("p.setAttribute('', 'x')", "InvalidCharacterError"),
        ("p.toggleAttribute('a b')", "InvalidCharacterError"),
        ("p.setAttributeNS('', 'a:b', '')", "NamespaceError"),
        ("p.matches('!')", "SyntaxError"),
        ("p.closest('!')", "SyntaxError"),
        ("document.querySelector('!')", "SyntaxError"),
        ("p.classList.add('')", "SyntaxError"),
        ("p.classList.toggle('a b')", "InvalidCharacterError"),
        ("p.firstChild.splitText(99)", "IndexSizeError"),
        ("p.firstChild.deleteData(99, 1)", "IndexSizeError"),
        ("document.createElement('1')", "InvalidCharacterError"),
        ("document.createEvent('nosuch')", "NotSupportedError"),
        ("document.adoptNode(document)", "NotSupportedError"),
        ("document.importNode(document)", "NotSupportedError"),
        (
            "document.dispatchEvent(document.createEvent('Event'))",
            "InvalidStateError",
        ),
        ("customElements.define('bad', class {})", "SyntaxError"),
        ("new CSSStyleSheet().insertRule('!', 0)", "SyntaxError"),
        ("new CSSStyleSheet().deleteRule(0)", "IndexSizeError"),
        (
            "history.pushState(1, '', 'http://b.example/')",
            "SecurityError",
        ),
        ("new XMLHttpRequest().send()", "InvalidStateError"),
        ("structuredClone(() => 1)", "DataCloneError"),
        (
            "getComputedStyle(p).color = 'red'",
            "NoModificationAllowedError",
        ),
    ];
    for (call, name) in calls {
        // Not caught in script: a panic that `try` swallowed would go unseen.
        let result = page.eval(&format!("hooked = 0; {call}"));
        let error = result.expect_err(call);
        assert_eq!(error.name(), Some(name), "{call}: {error}");
        assert!(
            matches!(page.eval("hooked > 0").unwrap(), JsValue::Bool(true)),
            "{call} made no exception"
        );
    }
    // Nothing that failed did half of its work.
    assert_eq!(
        s(
            &page,
            "[...body.children].slice(0, 2).map((el) => el.id).join()"
        ),
        "p,host"
    );
}
