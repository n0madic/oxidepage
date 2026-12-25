//! Phase 4 CSSOM tests (WP-H): `el.style` (inline, writable), `getComputedStyle`
//! (computed, read-only), camelCase/dashed/indexed property access, and author
//! stylesheet cascade observed through `getComputedStyle`.

use oxidepage_page::{PageOptions, Viewport, load_html_page};

/// Loads a document and evaluates `expr`, returning its string value.
fn eval(html: &str, expr: &str) -> String {
    let page = load_html_page(html, PageOptions::default()).unwrap();
    page.eval_to_string(expr).expect("eval")
}

const DIV: &str = "<!DOCTYPE html><html><body><div id=d>hi</div></body></html>";

#[test]
fn inline_set_property_is_visible_to_computed_style() {
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             d.style.setProperty('color','rgb(0, 128, 0)');\
             getComputedStyle(d).color",
        ),
        "rgb(0, 128, 0)"
    );
}

#[test]
fn camel_case_and_dashed_accessors_round_trip() {
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             d.style.backgroundColor='rgb(1, 2, 3)';\
             [d.style['background-color'], getComputedStyle(d).backgroundColor].join('|')",
        ),
        "rgb(1, 2, 3)|rgb(1, 2, 3)"
    );
}

#[test]
fn important_priority_is_reported() {
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             d.style.setProperty('color','red','important');\
             d.style.getPropertyPriority('color')",
        ),
        "important"
    );
}

#[test]
fn remove_property_returns_old_value_and_clears() {
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             d.style.color='blue';\
             const before=d.style.getPropertyValue('color');\
             const removed=d.style.removeProperty('color');\
             String(before===removed && before!=='' && d.style.getPropertyValue('color')==='')",
        ),
        "true"
    );
}

#[test]
fn css_text_setter_replaces_the_whole_block() {
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             d.style.cssText='color: red; margin-top: 5px';\
             [getComputedStyle(d).color, getComputedStyle(d).marginTop].join('|')",
        ),
        "rgb(255, 0, 0)|5px"
    );
}

#[test]
fn computed_declarations_are_read_only() {
    assert_eq!(
        eval(
            DIV,
            "try {\
               getComputedStyle(document.getElementById('d')).setProperty('color','red');\
               'no-throw'\
             } catch (e) { e.name }",
        ),
        "NoModificationAllowedError"
    );
}

#[test]
fn computed_style_exposes_indexed_longhands() {
    assert_eq!(
        eval(
            DIV,
            "const cs=getComputedStyle(document.getElementById('d'));\
             [cs.length>100, typeof cs[0]==='string' && cs[0].length>0].join('|')",
        ),
        "true|true"
    );
}

#[test]
fn author_stylesheet_cascade_is_visible_to_computed_style() {
    assert_eq!(
        eval(
            "<!DOCTYPE html><html><head><style>#d{color: rgb(9, 9, 9)}</style></head>\
             <body><div id=d>hi</div></body></html>",
            "getComputedStyle(document.getElementById('d')).color",
        ),
        "rgb(9, 9, 9)"
    );
}

// === WP-I: document.styleSheets, CSSStyleSheet, CSSRule(List), CSSStyleRule ===

const SHEET_DOC: &str = "<!DOCTYPE html><html><head><style>#d{color: rgb(9, 9, 9)}</style></head>\
     <body><div id=d>hi</div></body></html>";

#[test]
fn document_style_sheets_lists_author_sheets() {
    assert_eq!(eval(SHEET_DOC, "document.styleSheets.length"), "1");
}

#[test]
fn style_sheet_list_and_sheet_have_stable_identity() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "[document.styleSheets===document.styleSheets,\
              document.styleSheets[0]===document.styleSheets[0]].join('|')",
        ),
        "true|true"
    );
}

#[test]
fn style_rule_exposes_type_selector_and_declarations() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "const r=document.styleSheets[0].cssRules[0];\
             [r.type, r.selectorText, r.style.color].join('|')",
        ),
        "1|#d|rgb(9, 9, 9)"
    );
}

#[test]
fn insert_rule_is_visible_to_computed_style() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "const s=document.styleSheets[0];\
             s.insertRule('#d { background-color: rgb(1, 2, 3) }', s.cssRules.length);\
             getComputedStyle(document.getElementById('d')).backgroundColor",
        ),
        "rgb(1, 2, 3)"
    );
}

#[test]
fn delete_rule_reindexes_the_list() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "const s=document.styleSheets[0];\
             s.insertRule('#d{margin-top: 7px}', s.cssRules.length);\
             const grew=s.cssRules.length;\
             s.deleteRule(grew-1);\
             [grew, s.cssRules.length].join('|')",
        ),
        "2|1"
    );
}

#[test]
fn rule_style_mutation_affects_computed_style() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "const r=document.styleSheets[0].cssRules[0];\
             r.style.color='rgb(4, 5, 6)';\
             getComputedStyle(document.getElementById('d')).color",
        ),
        "rgb(4, 5, 6)"
    );
}

#[test]
fn disabling_a_sheet_removes_its_cascade() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "const s=document.styleSheets[0];\
             s.disabled=true;\
             const off=getComputedStyle(document.getElementById('d')).color;\
             s.disabled=false;\
             const on=getComputedStyle(document.getElementById('d')).color;\
             [off!=='rgb(9, 9, 9)', on==='rgb(9, 9, 9)'].join('|')",
        ),
        "true|true"
    );
}

#[test]
fn insert_rule_out_of_range_throws_index_size_error() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "try { document.styleSheets[0].insertRule('#d{}', 99); 'no-throw' }\
             catch (e) { e.name }",
        ),
        "IndexSizeError"
    );
}

#[test]
fn rule_css_text_serializes_the_rule() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "const t=document.styleSheets[0].cssRules[0].cssText;\
             String(t.includes('#d') && t.toLowerCase().includes('color'))",
        ),
        "true"
    );
}

// === Regression tests for the Phase 4 code review ===

#[test]
fn set_property_empty_value_removes_before_priority_check() {
    // CSSOM setProperty step 3 (empty value → remove) precedes step 4 (priority
    // validation): a garbage priority must not prevent the removal.
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             d.style.color='blue';\
             d.style.setProperty('color','','garbage');\
             d.style.getPropertyValue('color')",
        ),
        ""
    );
}

#[test]
fn rule_style_and_cssrules_honor_same_object() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "const s=document.styleSheets[0];\
             const same_rule=s.cssRules[0]===s.cssRules[0];\
             const r=s.cssRules[0];\
             const same_style=r.style===r.style;\
             [same_rule, same_style].join('|')",
        ),
        "true|true"
    );
}

/// Regression: `CSSRuleList.item` caches a wrapper per index, and the list is
/// `[SameObject]`. `insertRule`/`deleteRule` shift the underlying rules, so the
/// cache must be dropped — otherwise `cssRules[0]` keeps answering with the rule
/// that used to sit there while `cssRules.length` already reports the new count.
#[test]
fn rule_list_cache_is_invalidated_by_rule_mutations() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "const s=document.styleSheets[0];\
             const first=s.cssRules[0].cssText;\
             s.insertRule('#inserted { color: rgb(9, 9, 9) }', 0);\
             const after_insert=s.cssRules[0].cssText;\
             const shifted=s.cssRules[1].cssText;\
             s.deleteRule(0);\
             const after_delete=s.cssRules[0].cssText;\
             [after_insert.includes('#inserted'), shifted===first, after_delete===first].join('|')",
        ),
        "true|true|true"
    );
}

#[test]
fn rule_style_parent_rule_chain_has_identity_and_owner() {
    assert_eq!(
        eval(
            SHEET_DOC,
            "const s=document.styleSheets[0];\
             const r=s.cssRules[0];\
             const back=r.style.parentRule.parentStyleSheet;\
             [back===s, r.style.parentRule.parentStyleSheet.ownerNode===s.ownerNode].join('|')",
        ),
        "true|true"
    );
}

#[test]
fn cached_sheet_follows_style_element_reparse() {
    // Editing the <style> text replaces the underlying stylesheet (new Arc); a
    // previously-obtained CSSStyleSheet must reflect the new rules and mutate
    // the live cascade, not a detached snapshot.
    assert_eq!(
        eval(
            SHEET_DOC,
            "const s=document.styleSheets[0];\
             const d=document.getElementById('d');\
             document.querySelector('style').firstChild.data='#d{color: rgb(3, 3, 3)}';\
             getComputedStyle(d).color;\
             s.insertRule('#d{background-color: rgb(4, 4, 4)}', s.cssRules.length);\
             [s.cssRules.length, getComputedStyle(d).color, getComputedStyle(d).backgroundColor].join('|')",
        ),
        "2|rgb(3, 3, 3)|rgb(4, 4, 4)"
    );
}

#[test]
fn get_computed_style_sees_synchronously_added_style_element() {
    assert_eq!(
        eval(
            DIV,
            "const s=document.createElement('style');\
             s.textContent='#d{color: rgb(2, 4, 6)}';\
             document.head.appendChild(s);\
             getComputedStyle(document.getElementById('d')).color",
        ),
        "rgb(2, 4, 6)"
    );
}

#[test]
fn media_query_style_element_applies_conditionally() {
    // A non-matching media query keeps the sheet inert; a matching one applies.
    // Parsing the attribute as a real media list (not a textual @media wrapper)
    // is what makes both directions correct.
    let inert = eval(
        "<!DOCTYPE html><html><head><style media=\"print\">#d{color: rgb(5, 5, 5)}</style></head>\
         <body><div id=d>hi</div></body></html>",
        "getComputedStyle(document.getElementById('d')).color",
    );
    let active = eval(
        "<!DOCTYPE html><html><head><style media=\"screen\">#d{color: rgb(5, 5, 5)}</style></head>\
         <body><div id=d>hi</div></body></html>",
        "getComputedStyle(document.getElementById('d')).color",
    );
    assert_ne!(inert, "rgb(5, 5, 5)", "print media inert on screen");
    assert_eq!(active, "rgb(5, 5, 5)", "screen media active");
}

#[test]
fn computed_style_object_stays_live_across_mutations() {
    // The per-view computed cache must invalidate when the DOM changes: a held
    // getComputedStyle object reflects a later mutation.
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             const cs=getComputedStyle(d);\
             const before=cs.color;\
             d.style.color='rgb(1, 1, 1)';\
             const after=cs.color;\
             [before!==after, after].join('|')",
        ),
        "true|rgb(1, 1, 1)"
    );
}

#[test]
fn inline_style_reflects_attribute_replacement() {
    // The inline block cache is keyed by the attribute text: replacing the
    // whole `style` attribute must be seen on the next read.
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             d.style.color='blue';\
             const s=d.style;\
             const first=s.getPropertyValue('color');\
             d.setAttribute('style','color: lime');\
             [first, s.getPropertyValue('color')].join('|')",
        ),
        "blue|lime"
    );
}

#[test]
fn element_style_string_assignment_forwards_to_css_text() {
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             d.style='color: rgb(7, 7, 7)';\
             getComputedStyle(d).color",
        ),
        "rgb(7, 7, 7)"
    );
}

/// `getComputedStyle(el, null)` must behave like the one-argument form: the
/// nullable `pseudoElt` selects the element's own style rather than parsing as
/// an unsupported pseudo-element.
#[test]
fn get_computed_style_accepts_a_null_pseudo_element() {
    assert_eq!(
        eval(
            DIV,
            "const d=document.getElementById('d');\
             d.style='color: rgb(7, 7, 7)';\
             [getComputedStyle(d, null).color,\
              getComputedStyle(d, undefined).color,\
              getComputedStyle(d, '').color].join('|')",
        ),
        "rgb(7, 7, 7)|rgb(7, 7, 7)|rgb(7, 7, 7)"
    );
    assert_eq!(
        eval(
            DIV,
            "String(getComputedStyle(document.getElementById('d'), '::marker'))",
        ),
        "null"
    );
}

/// `CSS.escape` is CSSOM's "serialize an identifier", and its output is what
/// makes an arbitrary id safe to splice into a selector.
#[test]
fn css_escape_serializes_an_identifier() {
    assert_eq!(
        eval(
            DIV,
            "[CSS.escape('1a#b.c'), CSS.escape('-'), CSS.escape('-1x'),\
              CSS.escape('a\\x7fb'), CSS.escape('\\0') === '\\uFFFD',\
              CSS.escape('\\uD834') === '\\uD834', CSS.escape.length].join('|')",
        ),
        "\\31 a\\#b\\.c|\\-|-\\31 x|a\\7f b|true|true|1"
    );
    assert_eq!(
        eval(
            DIV,
            "const d = document.getElementById('d'); d.id = '1:x';\
             String(document.querySelector('#' + CSS.escape('1:x')) === d)",
        ),
        "true"
    );
}

/// `CSS.supports` in both overloads, answered by stylo's `@supports` evaluator.
#[test]
fn css_supports_both_forms() {
    assert_eq!(
        eval(
            DIV,
            "[CSS.supports('display', 'grid'), CSS.supports('DISPLAY', 'grid'),\
              CSS.supports('display', 'nope'), CSS.supports('color', 'red !important'),\
              CSS.supports('--x', '1'), CSS.supports('(display: flex)'),\
              CSS.supports('display: flex'), CSS.supports('not (display: nope)'),\
              CSS.supports('(display: flex) junk'), CSS.supports('bogus'),\
              CSS.supports.length].join()",
        ),
        "true,true,false,false,true,true,true,true,false,false,1"
    );
}

/// `CSS` is a WebIDL namespace: a non-enumerable global whose prototype is
/// `Object.prototype`, and the native helper behind `supports` is not exposed.
#[test]
fn css_namespace_shape() {
    assert_eq!(
        eval(
            DIV,
            "[Object.prototype.toString.call(CSS),\
              Object.getOwnPropertyDescriptor(window, 'CSS').enumerable,\
              Object.getPrototypeOf(CSS) === Object.prototype,\
              Object.keys(CSS).join('+'), typeof __oxide_cssSupports].join()",
        ),
        "[object CSS],false,true,escape+supports,undefined"
    );
}

/// Every argument is a `DOMString`, and WebIDL's conversion throws on a
/// Symbol where `String(symbol)` would quietly stringify it.
#[test]
fn css_arguments_reject_a_symbol() {
    assert_eq!(
        eval(
            DIV,
            "const throws = (f) => { try { f(); return 'no'; } catch (e) { return e.name; } };\
             [throws(() => CSS.escape(Symbol('a'))),\
              throws(() => CSS.supports(Symbol())),\
              throws(() => CSS.supports('color', Symbol())),\
              CSS.escape(1.5), CSS.supports('width', 0)].join()",
        ),
        "TypeError,TypeError,TypeError,\\31 \\.5,true"
    );
}

// === @page (ADR-0041) ===

const PAGE_SHEET: &str = "<!DOCTYPE html><style>\
    p { color: red }\
    @page { size: A4 landscape; margin: 1cm 2cm }\
    div { color: blue }\
    @page :first { margin-top: 3in }\
    @media all { @page { size: 100mm } }\
    @page :bogus { margin: 0 }\
    </style>";

/// `@page` rules sit in `cssRules` exactly where they were written, as
/// `CSSPageRule`s; an invalid selector drops the rule; one nested in a group
/// rule stays out of the top-level list.
#[test]
fn page_rules_appear_in_css_rules_in_source_order() {
    assert_eq!(
        eval(
            PAGE_SHEET,
            "const r = document.styleSheets[0].cssRules;\
             [r.length, ...Array.from(r, (x) => x.type + ':' + x.constructor.name)].join()",
        ),
        "5,1:CSSStyleRule,6:CSSPageRule,1:CSSStyleRule,6:CSSPageRule,4:CSSRule"
    );
    assert_eq!(
        eval(
            PAGE_SHEET,
            "const r = document.styleSheets[0].cssRules;\
             [r[1].selectorText, r[1].cssText, r[3].selectorText, r[3].cssText].join('|')",
        ),
        "|@page { size: a4 landscape; margin: 1cm 2cm; }|:first|@page :first { margin-top: 3in; }"
    );
}

/// `selectorText` reparses and serializes canonically; an invalid one is
/// ignored. `style` reads and writes both stylo's block and `size`.
#[test]
fn page_rule_selector_text_and_style() {
    assert_eq!(
        eval(
            PAGE_SHEET,
            "const rule = document.styleSheets[0].cssRules[1];\
             const out = [];\
             rule.selectorText = 'named:First'; out.push(rule.selectorText);\
             rule.selectorText = ':nope'; out.push(rule.selectorText);\
             rule.selectorText = ''; out.push(JSON.stringify(rule.selectorText));\
             const s = rule.style;\
             out.push(s === rule.style, s.getPropertyValue('size'), s.getPropertyValue('margin-left'));\
             out.push(s.length, s.item(0));\
             s.setProperty('size', 'letter', 'important');\
             out.push(s.getPropertyValue('size'), s.getPropertyPriority('size'));\
             s.setProperty('size', 'bogus');\
             out.push(s.getPropertyValue('size'));\
             out.push(s.removeProperty('size'), JSON.stringify(s.getPropertyValue('size')));\
             s.cssText = 'size: 5in 7in; margin: 0';\
             out.push(rule.cssText);\
             out.join('|')",
        ),
        "named:first|named:first|\"\"|true|a4 landscape|2cm|5|size|letter|important|letter|letter|\"\"|\
         @page { size: 5in 7in; margin: 0px; }"
    );
}

/// `insertRule` accepts `@page` (stylo's Servo build calls it a syntax error)
/// under the usual hierarchy rules, and `deleteRule` treats it like any rule.
#[test]
fn page_rules_through_insert_delete_and_replace() {
    assert_eq!(
        eval(
            "<!DOCTYPE html><style>@import url(data:text/css,a{});p{}</style>",
            "const sheet = document.styleSheets[0];\
             const name = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };\
             const out = [];\
             out.push(sheet.insertRule('@page :left { margin: 1in }', 2));\
             out.push(sheet.cssRules[2].cssText);\
             out.push(name(() => sheet.insertRule('@page {}', 0)));\
             out.push(name(() => sheet.insertRule('@page :what {}', 1)));\
             out.push(name(() => sheet.insertRule('@page {} p {}', 1)));\
             sheet.deleteRule(2); out.push(sheet.cssRules.length);\
             out.join('|')",
        ),
        "2|@page :left { margin: 1in; }|HierarchyRequestError|SyntaxError|SyntaxError|2"
    );
}

#[test]
fn style_and_link_sheet_is_the_listed_sheet() {
    let html = "<!DOCTYPE html><style id=s>p { color: red }</style>\
                <link id=l rel=stylesheet href='data:text/css,a{}'>\
                <link id=n rel=icon href='data:,x'>";
    assert_eq!(
        eval(
            html,
            "const s = document.getElementById('s');\
             const l = document.getElementById('l');\
             const before = [s.sheet === document.styleSheets[0], s.sheet === s.sheet,\
               s.sheet.ownerNode === s, l.sheet === document.styleSheets[1],\
               document.getElementById('n').sheet,\
               document.createElement('style').sheet];\
             s.remove();\
             before.concat([s.sheet]).join('|')",
        ),
        "true|true|true|true|||"
    );
}

#[test]
fn constructed_sheet_css_rules() {
    assert_eq!(
        eval(
            DIV,
            "const sheet = new CSSStyleSheet();\
             sheet.replaceSync('p { color: red } div { color: blue }');\
             const rules = sheet.cssRules;\
             const first = rules[0];\
             const out = [rules === sheet.cssRules, rules.length, first === rules[0],\
               first.selectorText, first.parentStyleSheet === sheet,\
               first.style.parentRule.parentStyleSheet === sheet];\
             sheet.insertRule('span { color: green }', 0);\
             out.push(rules.length, rules[0].selectorText);\
             sheet.deleteRule(0);\
             sheet.replaceSync('b { color: red }');\
             out.push(rules.length, rules[0].selectorText, rules[0] === first);\
             out.join('|')",
        ),
        "true|2|true|p|true|true|3|span|1|b|false"
    );
}

#[test]
fn a_constructed_sheet_rule_edit_restyles_its_adopters() {
    assert_eq!(
        eval(
            DIV,
            "const sheet = new CSSStyleSheet();\
             sheet.replaceSync('#d { color: rgb(1, 2, 3) }');\
             document.adoptedStyleSheets = [sheet];\
             const d = document.getElementById('d');\
             const before = getComputedStyle(d).color;\
             sheet.cssRules[0].style.color = 'rgb(4, 5, 6)';\
             before + '|' + getComputedStyle(d).color",
        ),
        "rgb(1, 2, 3)|rgb(4, 5, 6)"
    );
}

/// A rule points back to its constructed sheet weakly (the sheet holds its
/// rule list, which holds its rules), so dropping every reference but the
/// rule's must neither crash nor leave it without a parent.
#[test]
fn a_rule_outliving_its_constructed_sheet_wrapper() {
    let page = load_html_page(DIV, PageOptions::default()).unwrap();
    page.eval_to_string(
        "globalThis.rule = (() => {\
           const sheet = new CSSStyleSheet();\
           sheet.replaceSync('p { color: red }');\
           globalThis.weak = new WeakRef(sheet);\
           return sheet.cssRules[0];\
         })(); 'ok'",
    )
    .unwrap();
    page.collect_garbage();
    // The precondition that makes this test mean anything: the rule did not
    // keep its sheet's wrapper alive, so the fallback below really runs.
    assert_eq!(
        page.eval_to_string("String(weak.deref())").unwrap(),
        "undefined"
    );
    assert_eq!(
        page.eval_to_string(
            "const p = rule.parentStyleSheet;\
             [p === rule.parentStyleSheet, p.cssRules.length, p.cssRules[0].selectorText].join('|')",
        )
        .unwrap(),
        "true|1|p"
    );
}

/// `Object.defineProperty` on the adopted list is a write like any other: it
/// is validated, synced into the cascade, and cannot make an entry read-only.
#[test]
fn adopted_sheets_define_property_is_validated_and_synced() {
    assert_eq!(
        eval(
            DIV,
            "const sheet = new CSSStyleSheet();\
             sheet.replaceSync('#d { color: rgb(1, 2, 3) }');\
             const list = document.adoptedStyleSheets;\
             let bad = '';\
             try { Object.defineProperty(list, 0, { value: 'x' }); } catch (e) { bad = e.name; }\
             const frozen = Reflect.defineProperty(list, 0, { value: sheet, writable: false });\
             Object.defineProperty(list, 0, { value: sheet });\
             [bad, frozen, list.length,\
              getComputedStyle(document.getElementById('d')).color].join('|')",
        ),
        "TypeError|false|1|rgb(1, 2, 3)"
    );
}

#[test]
fn computed_style_of_an_element_outside_the_flat_tree_is_empty() {
    // CSSOM: no declarations unless the element is connected and in the flat
    // tree; the object is live, so it fills in on insertion and empties again
    // on removal (where the node still holds its last cascade data).
    assert_eq!(
        eval(
            DIV,
            "const e = document.createElement('div');\
             const cs = getComputedStyle(e);\
             const before = [cs.length, cs.display, cs.item(0)].join(',');\
             document.body.append(e);\
             const inserted = [cs.length > 0, cs.display].join(',');\
             e.remove();\
             const removed = [cs.length, cs.display].join(',');\
             const host = document.getElementById('d');\
             host.attachShadow({mode: 'open'});\
             const light = document.createElement('p');\
             host.append(light);\
             const unslotted = getComputedStyle(light).display;\
             [before, inserted, removed, unslotted].join('|')",
        ),
        "0,,|true,block|0,|"
    );
}

#[test]
fn legacy_property_names_have_accessors() {
    // A name alias is an attribute of its own (CSSOM: one per supported
    // property *name*), and reads and writes the property it stands for. The
    // `-moz-` ones parse but are not exposed: `'MozTransform' in style` is how
    // pages recognise Gecko.
    assert_eq!(
        eval(
            DIV,
            "const s = document.getElementById('d').style;\
             s.wordWrap = 'break-word';\
             s.webkitBorderRadius = '3px';\
             s.fontStretch = '75%';\
             [s.overflowWrap, s.borderRadius, s.fontWidth, s['font-stretch'],\
              'gridGap' in s, 'webkitTransition' in s, 'MozTransform' in s,\
              s.fontStretch === getComputedStyle(document.getElementById('d')).fontStretch\
             ].join('|')",
        ),
        "break-word|3px|75%|75%|true|true|false|true"
    );
}

#[test]
fn user_preference_media_features_answer_no_preference() {
    // An unknown media feature makes *both* polarities false, so a page that
    // animates under `(prefers-reduced-motion: no-preference)` never did.
    assert_eq!(
        eval(
            DIV,
            "['prefers-reduced-motion', 'prefers-contrast', 'prefers-reduced-transparency']\
               .map(f => [matchMedia(`(${f}: no-preference)`).matches,\
                          matchMedia(`(${f})`).matches].join())\
               .join('|')",
        ),
        "true,false|true,false|true,false"
    );
}

#[test]
fn typed_attr_follows_its_attribute() {
    assert_eq!(
        eval(
            "<!DOCTYPE html><style>#d { width: attr(data-w px, 7px) }</style>\
             <div id=d data-w=50></div>",
            "const d = document.getElementById('d');\
             const w = () => getComputedStyle(d).width;\
             const out = [w()];\
             d.setAttribute('data-w', '80'); out.push(w());\
             d.removeAttribute('data-w'); out.push(w());\
             out.join('|')",
        ),
        "50px|80px|7px"
    );
}

/// `random()` draws once per element and declaration. The draw must survive
/// everything that recomputes the style without changing it — a restyle, arena
/// growth (which moves nodes in memory) and a new viewport (which rebuilds the
/// device) — and repeat on a second load, or no render is reproducible.
#[test]
fn css_random_is_stable() {
    const HTML: &str = "<!DOCTYPE html><style>i { display: block; width: random(1px, 100000px) }\
                        </style><i id=a></i><i id=b></i>";
    const READ: &str = "getComputedStyle(a).width + '|' + getComputedStyle(b).width";
    let page = load_html_page(HTML, PageOptions::default()).unwrap();
    let first = page.eval_to_string(READ).unwrap();
    let (a, b) = first.split_once('|').expect("two widths");
    assert_ne!(a, b, "each element draws its own value");

    page.eval_to_string(
        "for (let n = 0; n < 3000; n++) document.body.append(document.createElement('b'));\
         a.style.color = 'red'; b.style.color = 'red'; ''",
    )
    .unwrap();
    assert_eq!(page.eval_to_string(READ).unwrap(), first, "after a restyle");

    page.set_viewport(Viewport {
        width: 1234.0,
        ..Viewport::default()
    });
    assert_eq!(page.eval_to_string(READ).unwrap(), first, "after a resize");

    assert_eq!(eval(HTML, READ), first, "on a second load");
}

#[test]
fn background_clip_text_is_supported_under_both_names() {
    assert_eq!(
        eval(
            "<!DOCTYPE html><style>#d { background: linear-gradient(red, blue);\
             -webkit-background-clip: text; -webkit-text-fill-color: transparent;\
             color: rgb(1, 2, 3) }</style><div id=d>x</div>",
            "const d = document.getElementById('d'), cs = getComputedStyle(d);\
             const p = document.createElement('p').style;\
             p.webkitBackgroundClip = 'text';\
             p.webkitTextFillColor = 'red';\
             [CSS.supports('background-clip', 'text'),\
              CSS.supports('(-webkit-background-clip: text)'),\
              CSS.supports('-webkit-text-fill-color', 'red'),\
              CSS.supports('background-clip', 'border-area'),\
              cs.backgroundClip, cs.webkitBackgroundClip, cs.webkitTextFillColor,\
              p.backgroundClip, p.webkitTextFillColor].join('|')",
        ),
        "true|true|true|false|text|text|rgba(0, 0, 0, 0)|text|red"
    );
    assert_eq!(
        eval(
            "<!DOCTYPE html><div id=d style='color: rgb(1, 2, 3)'>x</div>",
            "getComputedStyle(document.getElementById('d')).webkitTextFillColor",
        ),
        "rgb(1, 2, 3)",
        "currentcolor by default"
    );
}

/// `document.open()` keeps the window and replaces the tree, so script goes on
/// holding sheets, rules and declarations of the document that was.
#[test]
fn what_was_kept_of_the_cssom_survives_a_reopened_document() {
    let page = load_html_page(
        "<!DOCTYPE html><head><style>p { color: rgb(1, 0, 0) }</style></head><body><p>x</p></body>",
        PageOptions::default(),
    )
    .unwrap();
    page.eval(
        "var made = new CSSStyleSheet(); made.replaceSync('p { color: rgb(2, 0, 0) }');\
         var rule = made.cssRules[0], owned = document.styleSheets[0], theirs = owned.cssRules[0];\
         var p = document.querySelector('p'); p.style.color = 'red'; var inline = p.style;\
         document.open(); document.write('<p>y</p>'); document.close();",
    )
    .unwrap();
    page.settle(std::time::Duration::from_millis(200));
    let read = |source: &str| {
        page.eval_to_string(&format!(
            "(() => {{ try {{ return String({source}); }} catch (e) {{ return e.name; }} }})()"
        ))
        .unwrap()
    };
    assert_eq!(read("document.querySelector('p').textContent"), "y");
    for (source, expected) in [
        ("made.cssRules.length", "1"),
        ("rule.cssText", "p { color: rgb(2, 0, 0); }"),
        ("(rule.selectorText = 'b', rule.selectorText)", "b"),
        (
            "(rule.style.color = 'blue', rule.style.cssText)",
            "color: blue;",
        ),
        ("made.insertRule('i {}', 0)", "0"),
        ("made.deleteRule(0)", "undefined"),
        ("made.replaceSync('p { color: rgb(3, 0, 0) }')", "undefined"),
        // The window is the same, so the sheet is still for its document.
        (
            "(document.adoptedStyleSheets = [made],\
              getComputedStyle(document.querySelector('p')).color)",
            "rgb(3, 0, 0)",
        ),
        // These are of elements that are gone.
        ("owned.cssRules.length", "0"),
        ("theirs.cssText", "p { color: rgb(1, 0, 0); }"),
        ("(theirs.style.color = 'blue', theirs.style.color)", "blue"),
        ("(theirs.selectorText = 'b', theirs.selectorText)", "b"),
        ("inline.color", ""),
        (
            "getComputedStyle(document.querySelector('p')).color",
            "rgb(3, 0, 0)",
        ),
    ] {
        assert_eq!(read(source), expected, "{source}");
    }
}
