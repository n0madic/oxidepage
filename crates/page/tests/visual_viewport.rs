//! `window.visualViewport`, which is all of the layout viewport here.

use std::time::Duration;

use oxidepage_page::{Page, PageOptions, Viewport, load_html_page};

const SHOW: &str = "const show = v => ['offsetLeft', 'offsetTop', 'pageLeft', 'pageTop',\
    'width', 'height', 'scale'].map(k => v[k]).join();";

fn viewport(width: f32, height: f32) -> Viewport {
    Viewport {
        width,
        height,
        ..Viewport::default()
    }
}

fn load(body: &str) -> Page {
    let options = PageOptions {
        viewport: Some(viewport(400.0, 300.0)),
        ..PageOptions::default()
    };
    let html = format!("<!DOCTYPE html><body style='margin:0'><script>{SHOW}</script>{body}");
    let page = load_html_page(&html, options).unwrap();
    page.settle(Duration::from_secs(5));
    page
}

fn eval(page: &Page, expr: &str) -> String {
    page.eval_to_string(expr).expect("eval")
}

#[test]
fn it_is_where_the_document_is_scrolled_to() {
    let page = load("<div style='width:900px; height:2000px'></div>");
    assert_eq!(eval(&page, "show(visualViewport)"), "0,0,0,0,400,300,1");
    eval(&page, "scrollTo(30, 500)");
    assert_eq!(eval(&page, "show(visualViewport)"), "0,0,30,500,400,300,1");
    page.set_viewport(viewport(500.0, 200.0));
    assert_eq!(eval(&page, "show(visualViewport)"), "0,0,30,500,500,200,1");
}

#[test]
fn it_is_one_object_that_takes_listeners() {
    let page = load("");
    assert_eq!(
        eval(
            &page,
            "const v = visualViewport, seen = [];\
             v.addEventListener('resize', e => seen.push(e.target === v, e.currentTarget === v));\
             v.dispatchEvent(new Event('resize'));\
             [v === visualViewport, v instanceof EventTarget, String(v), seen].join()"
        ),
        "true,true,[object VisualViewport],true,true"
    );
    assert_eq!(
        eval(&page, "'onresize' in v"),
        "false",
        "no such event is fired"
    );
    assert_eq!(eval(&page, "visualViewport = 5; visualViewport"), "5");
}

#[test]
fn a_frame_has_its_own_which_ends_with_the_document() {
    let page = load(
        "<iframe id=f style='width:120px; height:80px; border:0'\
           srcdoc='<body style=\"margin:0;height:500px\">'></iframe>",
    );
    eval(
        &page,
        "var w = f.contentWindow, v = w.visualViewport; w.scrollTo(0, 40)",
    );
    assert_eq!(eval(&page, "show(v)"), "0,0,0,40,120,80,1");
    // Asked through the getters of another window, it is still the frame's.
    assert_eq!(
        eval(
            &page,
            "Object.getOwnPropertyDescriptor(VisualViewport.prototype, 'width').get.call(v)"
        ),
        "120"
    );
    eval(&page, "f.srcdoc = 'other'");
    page.settle(Duration::from_secs(5));
    assert_eq!(eval(&page, "show(v)"), "0,0,0,0,0,0,0");
    assert_eq!(eval(&page, "f.contentWindow.visualViewport.width"), "120");
}
