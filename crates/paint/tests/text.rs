//! WP-C: inline text painting — glyph positions, color, decorations,
//! debug text, and clipping inside `overflow: hidden`.

use oxidepage_base::Rect;
use oxidepage_dom::{ParseOptions, parse_document};
use oxidepage_layout::LayoutEngine;
use oxidepage_paint::{
    Brush, Color, DisplayItem, DisplayList, PaintOptions, PlacedGlyphs, TextClip,
    build_display_list,
};
use oxidepage_style::{StyleEngine, Viewport};

/// The display list of `html`, with every `<style>` in it applied.
fn display_list(html: &str) -> DisplayList {
    let mut dom = parse_document(html, ParseOptions::default()).tree;
    let mut style = StyleEngine::new(&dom, Viewport::default());
    let style_els: Vec<_> = dom
        .inclusive_descendants(dom.document())
        .filter(|&id| {
            let el = dom.node(id).as_element();
            el.is_some_and(|el| &*el.name.local == "style")
        })
        .collect();
    for style_el in style_els {
        let sheet = style.make_stylesheet(&dom.text_content(style_el), dom.url_extra_data());
        style.add_sheet_for_node(&dom, style_el, sheet);
    }
    let mut engine = LayoutEngine::new(Viewport::default());
    engine
        .reflow(&mut dom, &mut style)
        .expect("layout completes");
    build_display_list(&dom, &engine, &PaintOptions::default())
}

fn first_glyph_run(list: &DisplayList) -> &DisplayItem {
    list.items
        .iter()
        .find(|i| matches!(i, DisplayItem::GlyphRun { .. }))
        .expect("a glyph run was painted")
}

const RED: Color = Color::rgb(255, 0, 0);

#[test]
fn ahem_glyph_positions_advance_by_em() {
    let list = display_list("<div style='font:16px Ahem'>XX</div>");
    let DisplayItem::GlyphRun { size, glyphs, .. } = first_glyph_run(&list) else {
        unreachable!()
    };
    assert_eq!(*size, 16.0);
    assert_eq!(glyphs.len(), 2, "two glyphs for \"XX\"");
    // Ahem glyphs advance one em (16px at 16px font size).
    let advance = glyphs[1].x - glyphs[0].x;
    assert!((advance - 16.0).abs() < 0.5, "advance was {advance}");
}

#[test]
fn text_color_from_span() {
    let list =
        display_list("<div style='font:16px Ahem'><span style='color:#ff0000'>XX</span></div>");
    let DisplayItem::GlyphRun { color, .. } = first_glyph_run(&list) else {
        unreachable!()
    };
    assert_eq!(*color, RED);
}

#[test]
fn debug_text_records_source() {
    let list = display_list("<div style='font:16px Ahem'>XX</div>");
    let DisplayItem::GlyphRun { debug_text, .. } = first_glyph_run(&list) else {
        unreachable!()
    };
    assert_eq!(debug_text.as_deref(), Some("XX"));
}

#[test]
fn underline_emits_decoration_fill() {
    let list = display_list(
        "<div style='font:16px Ahem'><span style='color:#ff0000;text-decoration:underline'>XX</span></div>",
    );
    // A thin red fill (the underline) distinct from any box background.
    let underline = list.items.iter().any(|i| {
        matches!(
            i,
            DisplayItem::Fill {
                brush: Brush::Solid(c),
                rect,
                ..
            } if *c == RED && rect.size.height > 0.0 && rect.size.height < 8.0
        )
    });
    assert!(underline, "underline fill present: {:?}", list.items);
}

#[test]
fn positioned_inline_text_stays_inside_intermediate_overflow_clip() {
    // A relative span's text escapes to its positioned ancestor's stacking
    // context (painted in the Positioned phase), but must remain clipped by the
    // `overflow: hidden` box sitting between them — whose main-walk clip pair is
    // already popped by the time that phase runs.
    let list = display_list(
        "<div style='position:relative'>\
           <div style='overflow:hidden;width:50px;height:16px;font:16px Ahem'>\
             <span style='position:relative'>XXXXXXXX</span>\
           </div>\
         </div>",
    );
    let glyph = list
        .items
        .iter()
        .position(|i| matches!(i, DisplayItem::GlyphRun { .. }))
        .expect("span text painted");
    // Net clip depth at the glyph run must be positive: it sits inside the
    // re-established overflow clip.
    let clip_depth: i32 = list.items[..glyph]
        .iter()
        .map(|i| match i {
            DisplayItem::PushClip { .. } => 1,
            DisplayItem::PopClip => -1,
            _ => 0,
        })
        .sum();
    assert!(
        clip_depth > 0,
        "positioned inline text must stay inside the overflow clip: {:?}",
        list.items
    );
    // And the clip closes again after the text.
    let closes = list.items[glyph..]
        .iter()
        .any(|i| matches!(i, DisplayItem::PopClip));
    assert!(closes, "overflow clip must be popped after the text");
}

#[test]
fn glyphs_clipped_inside_overflow_hidden() {
    let list =
        display_list("<div style='font:16px Ahem;overflow:hidden;width:8px;height:16px'>XX</div>");
    let push = list
        .items
        .iter()
        .position(|i| matches!(i, DisplayItem::PushClip { .. }))
        .expect("clip pushed");
    let glyph = list
        .items
        .iter()
        .position(|i| matches!(i, DisplayItem::GlyphRun { .. }))
        .expect("glyphs painted");
    let pop = list
        .items
        .iter()
        .position(|i| matches!(i, DisplayItem::PopClip))
        .expect("clip popped");
    assert!(
        push < glyph && glyph < pop,
        "glyphs must be inside the clip"
    );
}

/// The `background-clip: text` clips of a list, each with what is painted
/// through it.
fn text_clips(list: &DisplayList) -> Vec<(&TextClip, &[DisplayItem])> {
    let mut clips = Vec::new();
    for (i, item) in list.items.iter().enumerate() {
        if let DisplayItem::PushTextClip(clip) = item {
            let painted = &list.items[i + 1..];
            let end = painted
                .iter()
                .position(|item| matches!(item, DisplayItem::PopClip))
                .expect("the clip is popped");
            clips.push((&**clip, &painted[..end]));
        }
    }
    clips
}

/// 10px Ahem from the corner of the page.
const BODY: &str = "<!DOCTYPE html><body style='margin: 0; font: 10px/10px Ahem'>";

/// A background showing only through the text.
const T: &str = "background-color: #ff0000; background-clip: text; color: transparent";

#[test]
fn text_clipped_background_holds_in_flow_text_only() {
    // In: own text, a block child, an inline-block. Out: hidden text, and text
    // that is out of flow.
    let list = display_list(&format!(
        "{BODY}<div style='{T}'>X<p>XX</p><b style='display:inline-block'>XXX</b>\
         <i style='visibility:hidden'>XXXXX</i>\
         <p style='position:absolute'>XXXXXXX</p></div>"
    ));
    let clips = text_clips(&list);
    let [(clip, painted)] = clips.as_slice() else {
        panic!("one clip, got {}", clips.len());
    };
    let mut lengths: Vec<usize> = clip.runs.iter().map(|run| run.glyphs.len()).collect();
    lengths.sort_unstable();
    lengths.retain(|&n| n > 1);
    assert_eq!(lengths, [2, 3], "{clip:?}");
    assert!(
        matches!(painted, [DisplayItem::Fill { brush: Brush::Solid(c), .. }] if *c == RED),
        "{painted:?}"
    );
}

#[test]
fn a_text_clip_covers_exactly_the_painted_glyphs() {
    let list = display_list(&format!(
        "{BODY}<div style='{T}; padding: 3px 5px'>XX <b>X</b></div>"
    ));
    let painted: Vec<PlacedGlyphs> = list
        .items
        .iter()
        .filter_map(|item| match item {
            DisplayItem::GlyphRun {
                font,
                size,
                normalized_coords,
                glyphs,
                ..
            } => Some(PlacedGlyphs {
                font: *font,
                size: *size,
                normalized_coords: normalized_coords.clone(),
                glyphs: glyphs.clone(),
            }),
            _ => None,
        })
        .collect();
    assert_eq!(text_clips(&list)[0].0.runs, painted);
}

#[test]
fn background_color_takes_the_clip_of_the_bottom_layer() {
    let clipped = |clip: &str| {
        let list = display_list(&format!(
            "{BODY}<div style='background: linear-gradient(#0000ff, #0000ff) #ff0000;\
             background-image: linear-gradient(#0000ff, #0000ff), none;\
             background-clip: {clip}'>X</div>"
        ));
        text_clips(&list)
            .iter()
            .flat_map(|(_, painted)| painted.iter())
            .map(|item| {
                matches!(
                    item,
                    DisplayItem::Fill {
                        brush: Brush::Solid(_),
                        ..
                    }
                )
            })
            .collect::<Vec<bool>>()
    };
    assert_eq!(clipped("border-box, text"), [true], "only the color");
    assert_eq!(clipped("text, border-box"), [false], "only the gradient");
    assert_eq!(clipped("text"), [true, false], "both");
}

/// The outline is what a backend pays for, so layers share it; a declaration
/// that keeps them from sharing runs into the glyph cap instead.
#[test]
fn background_layers_do_not_multiply_the_text_clip() {
    const LAYERS: usize = 200;
    let text = "X".repeat(2_000);
    let clips_and_fills = |clip: &str| {
        let list = display_list(&format!(
            "{BODY}<div style='color: transparent; background-clip: {clip};\
             background-image: {}'>{text}</div>",
            ["linear-gradient(#0000ff, #ff0000)"; LAYERS].join(",")
        ));
        let clips = text_clips(&list);
        let glyphs: usize = clips.iter().map(|(clip, _)| clip.glyph_count()).sum();
        let fills = clips.iter().map(|(_, painted)| painted.len()).sum();
        (clips.len(), glyphs, fills)
    };
    assert_eq!(clips_and_fills("text"), (1, 2_000, LAYERS));
    let (clips, glyphs, fills) = clips_and_fills("text, border-box");
    assert_eq!(clips, fills, "one layer in each");
    assert!((2..LAYERS / 2).contains(&clips), "{clips} clips");
    assert!(glyphs <= 1 << 16, "{glyphs} glyphs held");
}

/// Items without a glyph to show still take a fragment in every element around
/// them, so they use the cap up as well.
#[test]
fn hidden_text_in_nested_inlines_is_bounded() {
    const DEPTH: usize = 100;
    let list = display_list(&format!(
        "{BODY}{}{}<b>X</b>{}",
        format!("<span style='{T}'>").repeat(DEPTH),
        "<b style='visibility: hidden'>X</b><br>".repeat(1_000),
        "</span>".repeat(DEPTH)
    ));
    assert!(text_clips(&list).is_empty());
    assert!(
        list.items
            .iter()
            .any(|i| matches!(i, DisplayItem::GlyphRun { .. })),
        "the text itself is painted"
    );
}

#[test]
fn a_text_clipped_background_without_text_paints_nothing() {
    let list = display_list(&format!(
        "{BODY}<div style='{T}; width: 50px; height: 50px'></div>"
    ));
    assert!(text_clips(&list).is_empty());
    assert!(
        !list
            .items
            .iter()
            .any(|i| matches!(i, DisplayItem::Fill { brush: Brush::Solid(c), .. } if *c == RED)),
        "no slab either"
    );
}

#[test]
fn an_inline_background_is_sliced_across_its_lines() {
    let list = display_list(&format!(
        "{BODY}<div style='width: 100px'>X<span style='{T}'>XX<br>XXXX</span>X</div>"
    ));
    let rects: Vec<(usize, Rect)> = text_clips(&list)
        .iter()
        .map(|(clip, painted)| match painted {
            [DisplayItem::Fill { rect, .. }] => (clip.glyph_count(), *rect),
            other => panic!("one fill per line, got {other:?}"),
        })
        .collect();
    // 20px + 40px of text joined end to end; the second line starts 20px in.
    assert_eq!(
        rects,
        [
            (2, Rect::from_xywh(10.0, 0.0, 60.0, 10.0)),
            (4, Rect::from_xywh(-20.0, 10.0, 60.0, 10.0)),
        ]
    );
}

#[test]
fn a_positioned_inline_paints_its_text_background_in_its_own_phase() {
    let list = display_list(&format!(
        "{BODY}<div style='position: relative'>\
         <p style='position: absolute; background: #0000ff'>X</p>\
         <span style='{T}; position: relative'>XX</span></div>"
    ));
    let at =
        |wanted: fn(&DisplayItem) -> bool| list.items.iter().position(wanted).expect("painted");
    let sibling = at(
        |i| matches!(i, DisplayItem::Fill { brush: Brush::Solid(c), .. } if c.b == 255 && c.r == 0),
    );
    let clip = at(|i| matches!(i, DisplayItem::PushTextClip(_)));
    assert!(
        clip > sibling,
        "above the positioned sibling, with its text"
    );
    assert_eq!(text_clips(&list).len(), 1, "and only once");
}

/// An inline's background lies above what precedes it in the line, and an inner
/// one above the outer one it starts with.
#[test]
fn inline_backgrounds_paint_in_tree_order() {
    let list = display_list(&format!(
        "{BODY}<div>X<span style='{T}'><b style='background-color: #0000ff;\
         background-clip: text'>XX</b>X</span></div>"
    ));
    let order: Vec<String> = list.items[1..]
        .iter()
        .map(|item| match item {
            DisplayItem::GlyphRun { glyphs, .. } => format!("text {}", glyphs.len()),
            DisplayItem::PushTextClip(clip) => format!("clip {}", clip.glyph_count()),
            DisplayItem::Fill { .. } => "fill".into(),
            DisplayItem::PopClip => "pop".into(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        order,
        [
            "text 1", "clip 3", "fill", "pop", "clip 2", "fill", "pop", "text 2", "text 1"
        ]
    );
}

/// An outside marker is a box of its own with the item's style, of which only
/// the inherited part is the marker's.
#[test]
fn a_list_marker_does_not_repeat_its_items_box() {
    let list = display_list(&format!(
        "{BODY}<ul><li style='background-color: #ff0000; opacity: 0.5; color: #0000ff;\
         transform: translate(5px, 7px)'>X</li></ul>"
    ));
    let count = |wanted: fn(&DisplayItem) -> bool| list.items.iter().filter(|i| wanted(i)).count();
    assert_eq!(
        count(|i| matches!(i, DisplayItem::Fill { brush: Brush::Solid(c), .. } if *c == RED)),
        1,
        "one background"
    );
    assert_eq!(
        count(|i| matches!(i, DisplayItem::PushLayer { .. })),
        1,
        "one layer"
    );
    assert_eq!(
        count(
            |i| matches!(i, DisplayItem::GlyphRun { color, .. } if *color == Color::rgb(0, 0, 255))
        ),
        2,
        "text and bullet, both in the item's color"
    );
}

/// Nesting multiplies the text the list carries by its depth. Past the cap a
/// background is dropped, the text itself is not.
#[test]
fn nested_text_clips_are_bounded() {
    const DEPTH: usize = 100;
    let text = "X".repeat(2_000);
    let list = display_list(&format!(
        "{BODY}{}{text}{}",
        format!("<div style='{T}'>").repeat(DEPTH),
        "</div>".repeat(DEPTH)
    ));
    let clips = text_clips(&list);
    let held: usize = clips.iter().map(|(clip, _)| clip.glyph_count()).sum();
    assert!(held <= 1 << 16, "{held} glyphs held");
    assert!(clips.len() > 10 && clips.len() < DEPTH, "{}", clips.len());

    // Inline nesting copies the text just the same.
    let spans = display_list(&format!(
        "{BODY}{}{text}{}",
        format!("<span style='{T}'>").repeat(DEPTH),
        "</span>".repeat(DEPTH)
    ));
    let held: usize = text_clips(&spans)
        .iter()
        .map(|(clip, _)| clip.glyph_count())
        .sum();
    assert!(held > 0 && held <= 1 << 16, "{held} glyphs held");
    assert!(
        list.items
            .iter()
            .any(|i| matches!(i, DisplayItem::GlyphRun { .. }))
    );
}

#[test]
fn text_fill_color_paints_the_glyphs_but_not_the_decoration() {
    let list = display_list(
        "<div style='font: 16px Ahem'><span style='color: #ff0000; text-decoration: underline;\
         -webkit-text-fill-color: #0000ff'>X</span></div>",
    );
    let DisplayItem::GlyphRun { color, .. } = first_glyph_run(&list) else {
        unreachable!()
    };
    assert_eq!(*color, Color::rgb(0, 0, 255));
    assert!(
        list.items
            .iter()
            .any(|i| matches!(i, DisplayItem::Fill { brush: Brush::Solid(c), .. } if *c == RED)),
        "the underline keeps `color`"
    );
}

#[test]
fn decoration_color_thickness_and_offset_are_honoured() {
    let list = display_list(
        "<!DOCTYPE html><body style='margin: 0; font: 20px/20px Ahem'>\
         <div><span style='text-underline-offset: 2px;\
         text-decoration: underline 10% #ff0000'>XX</span></div>",
    );
    let bar = list.items.iter().find_map(|item| match item {
        DisplayItem::Fill {
            rect,
            brush: Brush::Solid(c),
            ..
        } if *c == RED => Some(*rect),
        _ => None,
    });
    // The baseline is 0.8em down; 10% is of 1em.
    assert_eq!(bar, Some(Rect::from_xywh(0.0, 18.0, 40.0, 2.0)));
}

/// `visibility` is per element, not per box: an inline hides its own run and a
/// visible one shows inside a hidden box.
#[test]
fn visibility_is_resolved_per_run() {
    let texts = |html: &str| -> String {
        display_list(html)
            .items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::GlyphRun { debug_text, .. } => debug_text.clone(),
                _ => None,
            })
            .collect()
    };
    assert_eq!(texts("<p>a<i style='visibility: hidden'>b</i>c</p>"), "ac");
    assert_eq!(
        texts("<p style='visibility: hidden'>a<i style='visibility: visible'>b</i>c</p>"),
        "b"
    );
}

/// Text beside a block sibling sits in an anonymous box, which has no style of
/// its own: it inherits from the element around it.
#[test]
fn text_beside_a_block_takes_the_style_of_its_element() {
    let list = display_list(
        "<div style='font: 16px Ahem; color: #ff0000; text-decoration: underline'>X<p>XX</p></div>",
    );
    let DisplayItem::GlyphRun { color, glyphs, .. } = first_glyph_run(&list) else {
        unreachable!()
    };
    assert_eq!((glyphs.len(), *color), (1, RED));
    assert!(
        list.items
            .iter()
            .any(|i| matches!(i, DisplayItem::Fill { brush: Brush::Solid(c), .. } if *c == RED)),
        "underlined as well"
    );
}

/// The colour and glyph count of each run, in paint order.
fn runs(list: &DisplayList) -> Vec<(Color, usize)> {
    list.items
        .iter()
        .filter_map(|item| match item {
            DisplayItem::GlyphRun { color, glyphs, .. } => Some((*color, glyphs.len())),
            _ => None,
        })
        .collect()
}

const GREEN: Color = Color::rgb(0, 128, 0);
const BLACK: Color = Color::rgb(0, 0, 0);

#[test]
fn generated_text_paints_in_its_own_style() {
    // Of an inline element, and of the block holding the line.
    for owner in ["span", "div"] {
        let list = display_list(&format!(
            "<style>{owner}::before {{ content: 'XX'; color: #ff0000 }}\
             {owner}::after {{ content: 'XXX'; color: green; visibility: hidden }}</style>\
             {BODY}<div><span>X</span></div>"
        ));
        assert_eq!(runs(&list), [(RED, 2), (BLACK, 1)], "{owner}");
    }
}

#[test]
fn a_positioned_pseudo_element_paints_over_the_text_after_it() {
    let list = display_list(&format!(
        "<style>span::before {{ content: 'XX'; color: green; position: relative }}</style>\
         {BODY}<div><span style='color: #ff0000'>X</span></div>"
    ));
    assert_eq!(runs(&list), [(RED, 1), (GREEN, 2)]);
}

#[test]
fn a_pseudo_element_clips_its_own_background_to_its_text() {
    let list = display_list(&format!(
        "<style>span::after {{ content: 'XXX'; {T} }}</style>{BODY}<div><span>X</span></div>"
    ));
    let clips = text_clips(&list);
    let [(clip, _)] = clips.as_slice() else {
        panic!("one clip, got {}", clips.len());
    };
    let lengths: Vec<usize> = clip.runs.iter().map(|run| run.glyphs.len()).collect();
    assert_eq!(lengths, [3], "the generated text and nothing else");
}

/// The colours of the solid fills and the glyph runs over the canvas, in paint
/// order.
fn paint_order(list: &DisplayList) -> Vec<Color> {
    list.items
        .iter()
        .skip(1)
        .filter_map(|item| match item {
            DisplayItem::GlyphRun { color, .. }
            | DisplayItem::Fill {
                brush: Brush::Solid(color),
                ..
            } => Some(*color),
            _ => None,
        })
        .collect()
}

#[test]
fn a_box_in_the_text_stacks_by_its_z_index() {
    const BLUE: Color = Color::rgb(0, 0, 255);
    const BOX: &str = "position: absolute; left: 0; top: 0; width: 5px; height: 5px";
    // In tree order: above everything, in place, below everything.
    let list = display_list(&format!(
        "{BODY}<div><i style='{BOX}; background: blue; z-index: 2'></i>\
         <i style='{BOX}; background: green'></i>\
         X<b style='position: relative; color: #123456'>X</b>\
         <i style='{BOX}; background: red; z-index: -1'></i></div>"
    ));
    assert_eq!(
        paint_order(&list),
        [RED, BLACK, GREEN, Color::rgb(0x12, 0x34, 0x56), BLUE]
    );
}

#[test]
fn a_box_laid_out_against_an_outer_box_paints_once() {
    let list = display_list(&format!(
        "<style>a::after {{ content: ''; position: absolute; inset: 0; background: red }}</style>\
         {BODY}<div style='position: relative'><p>X<a>X</a></p></div>"
    ));
    assert_eq!(paint_order(&list), [BLACK, BLACK, RED]);
}
