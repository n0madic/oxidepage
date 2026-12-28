//! CSS animations and transitions on a page that lives (ADR-0061): what script
//! and pictures see of them, when their events come, and what they cost a page
//! that has nothing else to do. The values at given moments are tested in
//! `crates/style/tests/animations.rs`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxidepage_page::{Page, PageOptions, RasterOptions, ResourcePolicy, Viewport, load_html_page};

const LONG: Duration = Duration::from_secs(10);

/// A page that has `style` and `body`, and `log`, to which every event of an
/// animation or a transition that reaches the window is added.
fn page(style: &str, body: &str) -> Page {
    let html = format!(
        "<!DOCTYPE html><style>{style}</style><body style='margin:0'>\
         <script>\
           window.log = [];\
           const note = e => log.push(`${{e.type}} ${{e.target.id}}${{e.pseudoElement}} \
             ${{e.animationName ?? e.propertyName}} ${{+e.elapsedTime.toFixed(3)}}`);\
           for (const n of ['start', 'iteration', 'end', 'cancel']) \
             addEventListener('animation' + n, note);\
           for (const n of ['run', 'start', 'end', 'cancel']) \
             addEventListener('transition' + n, note);\
           const now = (el, name) => getComputedStyle(el)[name];\
         </script>{body}</body>"
    );
    let options = PageOptions {
        viewport: Some(Viewport {
            width: 200.0,
            height: 100.0,
            dpr: 1.0,
        }),
        ..PageOptions::default()
    };
    load_html_page(&html, options).unwrap()
}

fn s(page: &Page, expr: &str) -> String {
    page.eval_to_string(expr).unwrap()
}

const FADE: &str = "@keyframes fade { from { opacity: 0 } to { opacity: 1 } }";

#[test]
fn a_transition_arrives() {
    let page = page(
        "#t { opacity: 0; width: 50px; height: 10px; visibility: hidden; transition: all .05s }\
         #t.on { opacity: 1; width: 150px; visibility: visible }",
        "<div id=t></div>",
    );
    s(
        &page,
        "t.offsetWidth; t.className = 'on'; now(t, 'opacity')",
    );
    page.settle(LONG);
    let look = "[now(t, 'opacity'), t.offsetWidth, now(t, 'visibility')].join()";
    assert_eq!(s(&page, look), "1,150,visible");
    assert_eq!(
        s(
            &page,
            "log.filter(l => l.startsWith('transitionend')).sort().join()"
        ),
        "transitionend t opacity 0.05,transitionend t visibility 0.05,transitionend t width 0.05"
    );
}

#[test]
fn what_fades_in_is_in_the_picture() {
    let css = format!(
        "{FADE} div {{ width: 20px; height: 20px; background: rgb(0, 0, 255) }}\
         #a {{ animation: fade .05s }} #b {{ opacity: 0; animation: fade .05s forwards }}\
         #c {{ opacity: 0; transition: opacity .05s }} #c.on {{ opacity: 1 }}"
    );
    let page = page(
        &css,
        "<div id=a></div><div id=b></div><div id=c></div>\
         <script>c.offsetWidth; c.className = 'on'</script>",
    );
    page.settle(LONG);
    let image = page.render_pixels(&RasterOptions::default());
    for y in [10, 30, 50] {
        assert_eq!(image.pixel(10, y), [0, 0, 255, 255], "at {y}");
    }
}

/// The picture is of the moment it is taken at, though the page slept.
#[test]
fn a_picture_shows_an_animation_where_it_is() {
    let page = page(
        "@keyframes go { to { transform: translateX(100px) } }\
         #t { width: 20px; height: 20px; background: red; animation: go 1s steps(1) 1s forwards }",
        "<div id=t></div>",
    );
    let at = |x| {
        let image = page.render_pixels(&RasterOptions::default());
        image.pixel(x, 10) == [255, 0, 0, 255]
    };
    assert!(at(10));
    std::thread::sleep(Duration::from_millis(2100));
    assert!(at(110));
    assert_eq!(s(&page, "t.getBoundingClientRect().x"), "100");
}

#[test]
fn nothing_moves_while_a_task_runs() {
    let page = page(
        "@keyframes grow { to { width: 200px } } #t { width: 0; animation: grow 1s linear }",
        "<div id=t></div>",
    );
    let look = "const width = () => t.getBoundingClientRect().width, before = width();\
         for (const end = performance.now() + 60; performance.now() < end;);\
         String(before === width() && parseFloat(now(t, 'width')) === before)";
    assert_eq!(s(&page, look), "true");
}

#[test]
fn settling_waits_for_an_end_and_not_for_ever() {
    let css =
        format!("{FADE} .once {{ animation: fade .2s }} .on {{ animation: fade 1s infinite }}");
    let ends = page(&css, "<div id=t class=once></div>");
    ends.settle(LONG);
    assert_eq!(
        s(&ends, "log.join()"),
        "animationstart t fade 0,animationend t fade 0.2"
    );
    let endless = page(&css, "<div id=t class=on></div>");
    let started = Instant::now();
    endless.settle(LONG);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(s(&endless, "log.join()"), "animationstart t fade 0");
}

/// The usual way not to depend on the event is a timer a little longer than the
/// transition. The event has to win.
#[test]
fn an_end_comes_before_a_timer_that_is_due_later() {
    let page = page(
        "#t { opacity: 0; transition: opacity .05s } #t.on { opacity: 1 }",
        "<div id=t></div><script>\
           t.offsetWidth; t.className = 'on'; t.offsetWidth;\
           t.addEventListener('transitionend', () => log.push('end'));\
           setTimeout(() => log.push('timer'), 70);\
           for (const end = performance.now() + 200; performance.now() < end;);\
         </script>",
    );
    page.settle(LONG);
    assert_eq!(
        s(
            &page,
            "log.filter(l => l === 'end' || l === 'timer').join()"
        ),
        "end,timer"
    );
}

#[test]
fn a_chain_of_transitions_runs_to_its_end() {
    let page = page(
        "#t { width: 0; transition: width .01s }",
        "<div id=t></div><script>\
           t.offsetWidth; let n = 0;\
           const next = () => { if (n < 5) t.style.width = ++n * 10 + 'px' };\
           t.addEventListener('transitionend', next); next();\
         </script>",
    );
    page.settle(LONG);
    assert_eq!(s(&page, "n + ' ' + t.offsetWidth"), "5 50");
}

#[test]
fn the_events_say_what_they_are() {
    let css = format!(
        "{FADE} #t {{ width: 0; transition: width .01s }}\
         #p.on::before {{ content: 'x'; animation: fade .01s }}"
    );
    let page = page(
        &css,
        "<div id=o><div id=t></div></div><div id=p></div><script>\
           const seen = [];\
           const say = e => { seen.push([e.constructor.name, e.type, e.isTrusted, e.bubbles,\
             e.cancelable, e instanceof Event].join()) };\
           o.ontransitionend = say; p.onanimationend = say;\
           t.offsetWidth; t.style.width = '9px'; p.className = 'on';\
         </script>",
    );
    page.settle(LONG);
    assert_eq!(
        s(&page, "seen.sort().join(' ')"),
        "AnimationEvent,animationend,true,true,false,true \
         TransitionEvent,transitionend,true,true,true,true"
    );
    assert_eq!(
        s(&page, "log.filter(l => l.includes(' p')).join()"),
        "animationstart p::before fade 0,animationend p::before fade 0.01"
    );
}

/// Pages that were written for the first implementations listen for these. They
/// are heard only where nothing listens for the event by its own name.
#[test]
fn the_names_with_a_prefix_still_work() {
    let css = format!("{FADE} .on {{ animation: fade .01s }}");
    let page = page(
        &css,
        "<script>const heard = [], hear = e => heard.push(e.currentTarget.id + ' ' + e.type);</script>\
         <div id=a></div><div id=b onwebkitanimationend='hear(event)'></div>\
         <script>\
           a.addEventListener('webkitAnimationEnd', hear);\
           a.addEventListener('animationstart', hear);\
           a.addEventListener('webkitAnimationStart', hear);\
           a.className = b.className = 'on';\
         </script>",
    );
    page.settle(LONG);
    assert_eq!(
        s(&page, "heard.sort().join()"),
        "a animationstart,a webkitAnimationEnd,b webkitAnimationEnd"
    );
    // One that script makes has the name it was given.
    s(
        &page,
        "a.dispatchEvent(new AnimationEvent('animationend')); 0",
    );
    assert_eq!(s(&page, "heard.length"), "3");
}

#[test]
fn a_listener_may_take_everything_away() {
    let css = format!("{FADE} div {{ animation: fade .02s }}");
    let page = page(
        &css,
        "<div id=a></div><div id=b></div><iframe id=f srcdoc=\"<style>\
         @keyframes g { to { opacity: 0 } } p { animation: g .02s }</style><p></p>\"></iframe>\
         <script>addEventListener('animationend', () => { document.body.replaceChildren() })\
         </script>",
    );
    page.settle(LONG);
    assert_eq!(s(&page, "document.body.childNodes.length"), "0");
    assert_eq!(
        s(
            &page,
            "log.filter(l => l.startsWith('animationend')).length"
        ),
        "1"
    );
}

#[test]
fn an_animation_in_a_frame_is_heard_there() {
    let page = page(
        "",
        "<iframe id=f srcdoc=\"<style>@keyframes g { to { width: 90px } }\
         p { width: 9px; animation: g .02s forwards }</style><p id=p></p><script>\
         addEventListener('animationend', e => parent.log.push(e.target.id + ' ' + \
         e.target.offsetWidth))</script>\"></iframe>",
    );
    page.settle(LONG);
    assert_eq!(s(&page, "log.join()"), "p 90");
}

#[test]
fn the_next_document_hears_nothing_of_the_last() {
    let css = format!("{FADE} div {{ animation: fade .05s }}");
    let page = page(&css, "<div id=t></div>");
    page.load_html(
        "<!DOCTYPE html><script>window.heard = 0; \
         addEventListener('animationend', () => heard++)</script>",
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    page.settle(LONG);
    assert_eq!(s(&page, "heard"), "0");
}

/// An icon whose color is animated has a new image for each color that is looked
/// at. None of them may stay, and none may be missing.
#[test]
fn an_icon_can_change_its_color() {
    let page = page(
        "svg { display: block; width: 20px; height: 20px; color: rgb(255, 0, 0);\
           transition: color .1s } svg.on { color: rgb(0, 0, 255) }",
        "<svg id=t viewBox='0 0 1 1'><rect width=1 height=1 fill=currentColor /></svg>",
    );
    let color = || {
        let image = page.render_pixels(&RasterOptions::default());
        image.pixel(10, 10)
    };
    assert_eq!(color(), [255, 0, 0, 255]);
    s(
        &page,
        "t.getBoundingClientRect(); t.setAttribute('class', 'on'); 0",
    );
    let until = Instant::now() + Duration::from_millis(80);
    while Instant::now() < until {
        let [red, green, blue, alpha] = color();
        assert!(red.abs_diff(255 - blue) <= 1 && green == 0 && alpha == 255);
        page.settle(Duration::from_millis(5));
    }
    page.settle(LONG);
    assert_eq!(color(), [0, 0, 255, 255]);
    // And back to one that it had before.
    s(
        &page,
        "t.style.transition = 'none'; t.setAttribute('class', ''); 0",
    );
    page.settle(LONG);
    assert_eq!(color(), [255, 0, 0, 255]);
}

/// The loop turns between the element and the script after it.
#[test]
fn a_script_after_the_markup_hears_the_start() {
    let html = format!(
        "<!DOCTYPE html><style>{FADE} #t {{ animation: fade .02s }}</style><div id=t></div>\
         <script>log = []; t.offsetWidth</script>\
         <script>const until = performance.now() + 40; while (performance.now() < until);</script>\
         <script>\
           for (const type of ['animationstart', 'animationend']) \
             t.addEventListener(type, e => log.push(type + document.readyState));\
         </script><p>"
    );
    let page = load_html_page(&html, PageOptions::default()).unwrap();
    page.settle(LONG);
    let log = s(
        &page,
        "log.map(entry => entry.replace(/loading/, '!')).join()",
    );
    assert!(log.starts_with("animationstart"), "{log}");
    assert_eq!(s(&page, "log.length"), "2");
    assert!(!log.contains('!'), "{log}");
}

/// The two that pages have most: one that has ended stays so when a style sheet
/// comes in, and `transition: all` next to an animation does nothing.
#[test]
fn an_animation_runs_once() {
    let page = page(
        &format!(
            "{FADE} div {{ opacity: .5; transition: all .05s; animation: fade .05s }}\
             #u {{ animation-fill-mode: both }}"
        ),
        "<div id=t></div><div id=u></div>",
    );
    page.settle(LONG);
    s(
        &page,
        "document.head.append(Object.assign(document.createElement('style'), \
           { textContent: '#t { color: red }' })); t.offsetWidth",
    );
    page.settle(LONG);
    assert_eq!(
        s(&page, "[now(t, 'opacity'), now(u, 'opacity')].join()"),
        "0.5,1"
    );
    assert_eq!(
        s(
            &page,
            "log.filter(entry => !entry.includes(' color ')).sort().join()"
        ),
        "animationend t fade 0.05,animationend u fade 0.05,\
         animationstart t fade 0,animationstart u fade 0"
    );
}

/// Serves `/held.css`, which has `css`, once it has been asked for `/go`.
fn serve_held(status: &'static str, css: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (go, going): (Sender<()>, Receiver<()>) = channel();
    // For the request that asks for the sheet. Its connection need not be the first.
    let going = Arc::new(Mutex::new(Some(going)));
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(sock) = sock else { return };
            let (go, going) = (go.clone(), Arc::clone(&going));
            std::thread::spawn(move || answer(sock, status, css, &go, &going));
        }
    });
    port
}

fn answer(
    mut sock: TcpStream,
    status: &str,
    css: &str,
    go: &Sender<()>,
    going: &Mutex<Option<Receiver<()>>>,
) {
    let mut head = Vec::new();
    let mut part = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match sock.read(&mut part) {
            Ok(n) if n > 0 => head.extend_from_slice(&part[..n]),
            _ => return,
        }
    }
    let (status, body) = if head.starts_with(b"GET /held.css") {
        let going = going.lock().unwrap().take();
        let going = going.expect("the sheet was asked for twice");
        going.recv_timeout(LONG).expect("nobody let it go");
        (status, css)
    } else {
        let _ = go.send(());
        ("200 OK", "")
    };
    let _ = write!(
        sock,
        "HTTP/1.1 {status}\r\nContent-Type: text/css\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

/// `body` after a link to `/held.css`, loaded and at rest. The sheet comes only
/// after the page has had time to do what it does meanwhile: `turned()` lets it go.
fn page_with_a_held_sheet(port: u16, link: &str, before: &str, body: &str) -> Page {
    let page = Page::new(PageOptions {
        url: Some(format!("http://127.0.0.1:{port}/index.html")),
        policy: Some(ResourcePolicy::permissive_localhost()),
        ..PageOptions::default()
    })
    .unwrap();
    page.load_html(&format!(
        "<!DOCTYPE html><script>\
           const log = [], turned = () => {{ fetch('/go') }};\
           for (const n of ['run', 'end', 'cancel']) \
             addEventListener('transition' + n, e => log.push(e.type));\
           addEventListener('load', () => log.push(getComputedStyle(t).opacity));\
         </script>{before}{link}<body>{body}"
    ))
    .unwrap();
    page.settle(LONG);
    page
}

/// A document is not rendered before its style sheets are there, or what they say
/// would be a change to what was seen without them.
#[test]
fn a_late_sheet_is_no_change() {
    let link = "<link rel=stylesheet href=/held.css>";
    let later = "<script>setTimeout(turned, 40)</script>";
    let bodies = [
        "<div id=t></div>",
        // Those that the page looks at the styles for by itself.
        "<div id=t></div><svg width=9 height=9><rect width=5 height=5 /></svg>",
        "<div id=t></div><img src='data:,' loading=lazy>",
    ];
    let observer = "<script>\
        new ResizeObserver(() => {}).observe(document.documentElement);\
        new IntersectionObserver(() => {}).observe(document.documentElement);\
        </script>";
    for body in bodies {
        for before in [later.to_owned(), format!("{later}{observer}")] {
            let port = serve_held("200 OK", "#t { opacity: 0; transition: opacity .05s }");
            let page = page_with_a_held_sheet(port, link, &before, body);
            assert_eq!(s(&page, "log.join()"), "0", "{before}{body}");
        }
    }
}

/// One that is not for the screen holds up nothing: it is let go only by an
/// observer, which there is no word from before the page is laid out.
#[test]
fn a_sheet_for_print_is_not_waited_for() {
    let port = serve_held("200 OK", "#t { opacity: 0 }");
    let page = page_with_a_held_sheet(
        port,
        "<link rel=stylesheet href=/held.css media=print>",
        "<script>new ResizeObserver(turned).observe(document.documentElement)</script>",
        "<div id=t></div>",
    );
    assert_eq!(s(&page, "log.join()"), "1");
}

/// What was put off is done, though the sheet that it was put off for never came.
#[test]
fn a_page_whose_sheet_is_missing_is_rendered() {
    let port = serve_held("404 Not Found", "#t { opacity: 0 }");
    let page = page_with_a_held_sheet(
        port,
        "<link rel=stylesheet href=/held.css>",
        "<script>setTimeout(turned, 40)</script>",
        "<div id=t></div><svg id=i width=9 height=9 style='display:block'></svg>",
    );
    assert_eq!(s(&page, "log.join()"), "1");
    let look = "[i.getBoundingClientRect().width, i.getBoundingClientRect().height].join()";
    assert_eq!(s(&page, look), "9,9");
}

/// The handler listens for the event by its own name, while the event is on its way
/// down as well.
#[test]
fn a_handler_is_found_before_the_old_name() {
    let css = format!("{FADE} .on {{ animation: fade .01s }}");
    let page = page(
        &css,
        "<script>const heard = [];</script><div id=o><b id=t>x</b></div>\
         <div id=u onanimationend='heard.push(1)'><b id=v>x</b></div><script>\
           o.addEventListener('webkitAnimationEnd', () => heard.push('old'), true);\
           u.addEventListener('webkitAnimationEnd', () => heard.push('old'), true);\
           o.onanimationend = () => heard.push('handler');\
           t.className = v.className = 'on';\
         </script>",
    );
    page.settle(LONG);
    assert_eq!(s(&page, "heard.join()"), "handler,1");
}

/// Another slot in the place of the last, before anything looked, takes nothing away.
#[test]
fn what_changes_its_slot_goes_on() {
    let css = format!("{FADE} b {{ animation: fade .05s }}");
    let page = page(
        &css,
        "<div id=h><b id=t>x</b></div><script>\
           const root = h.attachShadow({mode: 'open'});\
           root.innerHTML = '<slot></slot>'; now(t, 'opacity');\
           root.innerHTML = '<p><slot></slot></p>'; now(t, 'opacity');\
         </script>",
    );
    page.settle(LONG);
    assert_eq!(
        s(&page, "log.join()"),
        "animationstart t fade 0,animationend t fade 0.05"
    );
}

/// What a slot shows while nothing is assigned to it.
#[test]
fn what_a_slot_shows_instead_stops_when_something_comes() {
    let css = format!("{FADE} b {{ animation: fade .05s }}");
    let page = page(
        "",
        &format!(
            "<div id=h></div><script>\
               const root = h.attachShadow({{mode: 'open'}}), heard = [];\
               root.innerHTML = '<style>{css}</style><slot><b>x</b></slot>';\
               const b = root.querySelector('b');\
               for (const n of ['start', 'end', 'cancel'])\
                 b.addEventListener('animation' + n, e => heard.push(n));\
               now(b, 'opacity'); h.append('text'); now(h, 'opacity');\
             </script>"
        ),
    );
    page.settle(LONG);
    assert_eq!(s(&page, "heard.join()"), "start,cancel");
    s(&page, "h.firstChild.remove(); 0");
    page.settle(LONG);
    assert_eq!(s(&page, "heard.join()"), "start,cancel,start,end");
}

/// It is not rendered any more then, and starts over when it is again.
#[test]
fn what_leaves_its_slot_stops() {
    // It must not end before it is taken out, however slow the machine is.
    let css = format!("{FADE} b {{ animation: fade 100s }}");
    let page = page(
        &css,
        "<div id=h><b id=t slot=a>x</b><i id=u slot=a><b id=v>y</b></i></div><script>\
           h.attachShadow({mode: 'open'}).innerHTML = '<slot name=a></slot>';\
         </script>",
    );
    s(&page, "now(t, 'opacity')");
    std::thread::sleep(Duration::from_millis(40));
    page.settle(Duration::from_millis(1));
    let slot = |name: &str| {
        let set =
            format!("for (const e of [t, u]) e.setAttribute('slot', '{name}'); now(h, 'opacity')");
        s(&page, &set)
    };
    slot("z");
    page.settle(LONG);
    let cancels = "animationcancel t fade,animationcancel v fade";
    let types = "log.splice(0).map(e => e.replace(/ [\\d.]+$/, '')).join()";
    assert_eq!(
        s(&page, types),
        format!("animationstart t fade,animationstart v fade,{cancels}")
    );
    s(
        &page,
        "t.style.animationDuration = v.style.animationDuration = '.2s'",
    );
    slot("a");
    page.settle(LONG);
    assert_eq!(
        s(&page, types),
        "animationstart t fade,animationstart v fade,animationend t fade,animationend v fade"
    );
}

/// Elements that are taken out while they are animated, with nothing to look at them
/// but the events of the others.
#[test]
fn what_is_animated_may_be_taken_out_at_any_time() {
    let css = format!(
        "{FADE} @keyframes half {{ to {{ opacity: .5 }} }}\
         p {{ animation: fade .02s 20 }} #t {{ animation: fade .3s, half .3s }}"
    );
    let page = page(
        &css,
        "<div id=t></div><div id=h></div><script>\
           const some = '<p></p>'.repeat(5); let rounds = 0;\
           addEventListener('animationiteration', () => {\
             if (++rounds < 12) h.innerHTML = some;\
           });\
           h.innerHTML = some;\
         </script>",
    );
    page.settle(LONG);
    assert_eq!(s(&page, "rounds > 11 && now(t, 'opacity')"), "1");
}
