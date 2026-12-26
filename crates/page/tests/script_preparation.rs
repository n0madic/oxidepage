//! When a `<script>` element is a script, and which one (ADR-0058 D4): what
//! HTML calls preparing it, by the parser or in the statement that inserts it.
//! No test here needs a server, a `data:` URL is as external as any other.

use std::time::Duration;

use oxidepage_page::{Page, PageOptions, load_html_page};

const BUDGET: Duration = Duration::from_secs(5);

/// What the pages use: `say` is the address of a script that logs `what`.
const START: &str = "<!DOCTYPE html><script>
    var log = [];
    const say = (what) => `data:text/javascript,top.log.push('${what}')`;
    const script = (what = {}) => Object.assign(document.createElement('script'), what);
</script>";

fn load(html: &str) -> Page {
    let page = load_html_page(&format!("{START}{html}"), PageOptions::default()).unwrap();
    page.settle(BUDGET);
    page
}

/// What was logged since the last call.
fn log(page: &Page) -> String {
    page.settle(BUDGET);
    page.eval_to_string("log.splice(0).join(' | ')").unwrap()
}

/// What `script` logs before its last statement returns, and afterwards.
fn run(page: &Page, script: &str) -> (String, String) {
    let at_once = page
        .eval_to_string(&format!("{{ {script} }}; log.splice(0).join(' | ')"))
        .unwrap_or_else(|error| panic!("{script}\n{error}"));
    (at_once, log(page))
}

fn gives(at_once: &str, later: &str) -> (String, String) {
    (at_once.to_owned(), later.to_owned())
}

/// The parser and an insertion go by the same attributes.
#[test]
fn a_script_is_known_by_its_attributes() {
    for (attributes, runs) in [
        ("", true),
        ("type=''", true),
        ("type=' text/javascript '", true),
        ("type=module", true),
        ("language=javascript", true),
        ("type=' '", false),
        ("type='text/javascript;charset=utf-8'", false),
        ("type='text/javascript\u{a0}'", false),
        ("type=application/json", false),
        ("language=vbscript", false),
        ("nomodule", false),
        ("nomodule type=module", true),
        ("for=window event=onload", true),
        ("for=window event=onclick", false),
        ("for=document event=onload type=module", true),
    ] {
        let expected = if runs { "ran" } else { "" };
        let page = load(&format!("<script {attributes}>log.push('ran')</script>"));
        assert_eq!(log(&page), expected, "from the markup: {attributes}");

        let page = load(&format!(
            "<iframe srcdoc=\"<script {attributes}>top.log.push('ran')</script>\"></iframe>"
        ));
        assert_eq!(log(&page), expected, "in a frame: {attributes}");

        let page = load(&format!("<div id=d><b {attributes}></b></div>"));
        let (at_once, later) = run(
            &page,
            "const s = script({ text: `log.push('ran')` });
             for (const a of d.firstChild.attributes) s.setAttribute(a.name, a.value);
             d.append(s)",
        );
        assert_eq!(at_once + &later, expected, "inserted: {attributes}");
    }
}

/// The parser has passed over an element, and another type is no source.
#[test]
fn a_new_type_makes_no_script_of_an_element() {
    let html = "<script id=s type=no>top.log.push('own')</script>
        <script>s.type = ''; top.log.push('after')</script>";
    assert_eq!(log(&load(html)), "after");
    let framed = format!("<iframe srcdoc=\"{html}\"></iframe>");
    assert_eq!(log(&load(&framed)), "after", "in a frame");
}

/// What is no script yet becomes one when it is given a source, also if the
/// parser has passed over it.
#[test]
fn an_element_that_was_no_script_can_become_one() {
    for (tag, change, expected) in [
        (
            "<script id=s></script>",
            "s.text = `log.push('text')`",
            gives("text", ""),
        ),
        (
            "<script id=s></script>",
            "s.src = say('src')",
            gives("", "src"),
        ),
        (
            "<script id=s><!-- --></script>",
            "s.src = say('src')",
            gives("", ""),
        ),
        (
            "<script id=s type=no>log.push('own')</script>",
            "s.type = ''; log.push('type'); s.append('')",
            gives("type | own", ""),
        ),
        (
            "<script id=s type=no src='data:text/javascript,top.log.push(1)'></script>",
            "s.type = ''; s.src = say('other')",
            gives("", "other"),
        ),
        // Taking `src` away gives it nothing.
        (
            "<script id=s type=no src=data:,>log.push('own')</script>",
            "s.type = ''; s.removeAttribute('src')",
            gives("", ""),
        ),
        // It waits for no other one then, unlike one that the parser runs.
        (
            "<script id=s></script>",
            "log.push(s.async)",
            gives("true", ""),
        ),
    ] {
        let page = load(tag);
        assert_eq!(log(&page), "", "{tag}");
        assert_eq!(run(&page, change), expected, "{tag} {change}");
        // Once is enough.
        if expected != gives("", "") && !change.contains("s.async") {
            let again = "s.text = `log.push('again')`; s.src = say('again'); d.append(s)";
            let again = again.replace("d.", "document.body.");
            assert_eq!(run(&page, &again), gives("", ""), "{tag} {change}");
        }
    }
}

/// A copy is as far as the original was.
#[test]
fn a_copy_of_a_script_runs_if_the_original_has_not() {
    let page = load(
        "<div id=ran><script>log.push('ran')</script></div>
         <template id=t><script>log.push('template')</script></template>",
    );
    assert_eq!(log(&page), "ran");
    let nothing = gives("", "");
    assert_eq!(
        run(&page, "document.body.append(ran.cloneNode(true))"),
        nothing
    );
    assert_eq!(
        run(
            &page,
            "document.body.append(ran.firstChild.cloneNode(true))"
        ),
        nothing
    );
    let from_template = "document.body.append(document.importNode(t.content, true))";
    for _ in 0..2 {
        assert_eq!(run(&page, from_template), gives("template", ""));
    }
    assert_eq!(
        run(
            &page,
            "const s = script({ text: `log.push('new')` });
             document.body.append(s.cloneNode(true), s);
             document.body.append(s.cloneNode(true))"
        ),
        gives("new | new", "")
    );
}

/// Those that are inserted together run one after the other, each if it is
/// still in the document when its turn comes.
#[test]
fn scripts_inserted_together_take_turns() {
    let page = load("<div id=d></div>");
    let insert = |first: &str| {
        run(
            &page,
            &format!(
                "const all = document.createDocumentFragment();
                 var second = script({{ text: `log.push('second')` }});
                 all.append(script({{ text: `log.push('first'); {first}; log.push('end')` }}),
                            second, script({{ src: say('src') }}));
                 d.append(all)"
            ),
        )
    };
    assert_eq!(insert(""), gives("first | end | second", "src"));
    assert_eq!(insert("second.remove()"), gives("first | end", "src"));
    // Changed before its turn, too.
    assert_eq!(insert("second.type = 'no'"), gives("first | end", "src"));
    // One inside the other, for this statement does insert.
    assert_eq!(
        insert("d.append(script({ text: 'log.push(\"inner\")' }))"),
        gives("first | inner | end | second", "src")
    );
}

/// The element is looked at when it is inserted and not again.
#[test]
fn what_an_inserted_script_is_changed_to_makes_no_difference() {
    let page = load("<iframe id=f srcdoc='<body>'></iframe>");
    let insert = "const s = script({ src: say('own') }); document.body.append(s);";
    for change in [
        "s.src = say('other')",
        "s.type = 'no'",
        "s.type = 'module'",
        "s.removeAttribute('src'); s.text = `log.push('text')`",
        "s.noModule = true",
        "s.remove()",
    ] {
        let script = format!("{insert} {change}");
        assert_eq!(run(&page, &script), gives("", "own"), "{change}");
    }
    // The document is the one it was inserted into.
    let moved = format!("{insert} f.contentDocument.body.append(s)");
    assert_eq!(run(&page, &moved), gives("", ""));

    // The order is that of the insertions, whatever `async` says later.
    assert_eq!(
        run(
            &page,
            "const a = script({ src: say('a'), async: false });
             const b = script({ src: say('b'), async: false });
             document.body.append(a, b); a.async = true"
        ),
        gives("", "a | b")
    );
}

/// The parser has done with them, wherever they are when their turn comes.
#[test]
fn a_deferred_script_runs_after_its_element_was_taken_out() {
    let deferred = "<script defer src=\"data:text/javascript,top.log.push('deferred')\"></script>
                    <script type=module>top.log.push('module')</script>";
    let remove = "for (const s of document.querySelectorAll('[defer], [type]')) s.remove()";
    let page = load(&format!("{deferred}<script>{remove}</script>"));
    assert_eq!(log(&page), "deferred | module");
    let framed = format!("{deferred}<script>{remove}</script>").replace('"', "&quot;");
    let page = load(&format!("<iframe srcdoc=\"{framed}\"></iframe>"));
    assert_eq!(log(&page), "deferred | module");

    // One of them may take the document itself, and none is kept for that.
    let page = load("");
    let remove = "<script type=module>top.log.push('first'); frameElement.remove()</script>";
    let framed = format!("{remove}{deferred}");
    let nodes_left = || {
        page.eval(&format!(
            "{{ const f = document.createElement('iframe'); f.srcdoc = `{framed}`;
                document.body.append(f); }}; 0"
        ))
        .unwrap();
        assert_eq!(log(&page), "first");
        page.collect_garbage();
        page.settle(BUDGET);
        page.collect_garbage();
        page.dom().node_count()
    };
    let after_one = nodes_left();
    assert_eq!([nodes_left(), nodes_left()], [after_one; 2]);
}

/// The text of the element is that of its children, as `text` says it is.
#[test]
fn only_the_text_of_the_element_itself_is_run() {
    let page = load("");
    assert_eq!(
        run(
            &page,
            "const s = script(), b = document.createElement('b');
             b.textContent = `log.push('inner')`;
             s.append(b); document.body.append(s); log.push('nothing');
             s.append(`log.push('own')`)"
        ),
        gives("nothing | own", "")
    );
}
