//! `innerText` / `outerText`: HTML's [rendered text collection steps][spec].
//!
//! The answer comes from the DOM and the computed styles, not from the box
//! tree: a text node's share of an inline formatting context is not recorded
//! there (parley collapses white space across node boundaries while it builds
//! the line, and an inline element has no box). So this walk runs CSS Text's
//! phase I collapsing itself, with the line's state in [`Line`].
//!
//! [spec]: https://html.spec.whatwg.org/multipage/dom.html#rendered-text-collection-steps
//!
//! **This walks the light tree on purpose.** Everything else that follows
//! boxes uses the flat tree; `innerText` is defined over a node's own child
//! nodes, so a shadow host answers with its slotted children and never with
//! what its shadow root renders.
//!
//! The walk is linear in the subtree and keeps its own stack, so it needs no
//! `budget::checkpoint`: it runs after a reflow, outside the pass that budget
//! covers.

use html5ever::ns;
use oxidepage_base::NodeId;
use oxidepage_dom::DomTree;
use style::computed_values::visibility::T as Visibility;
use style::properties::ComputedValues;
use style::values::computed::TextTransform;
use style::values::specified::box_::{DisplayInside, DisplayOutside};

use crate::text::{self, parley::WhiteSpaceCollapse};

/// The rendered text of `element`, or `None` when it is not being rendered —
/// for which `innerText` is the element's `textContent`.
///
/// Styles must be current: call it after a reflow.
#[must_use]
pub fn inner_text(dom: &DomTree, element: NodeId) -> Option<String> {
    if !is_being_rendered(dom, element) {
        return None;
    }
    // Rendered, for it could be opened at any time, but no text of it is.
    if dom.is_hidden_by_details(element) {
        return Some(String::new());
    }
    let mut walk = Walk {
        dom,
        out: Output::default(),
        line: Line::START,
        stack: Vec::new(),
    };
    // An inline element sits in the middle of someone else's line, so what
    // surrounds it decides whether its outermost spaces are rendered.
    let in_line = flow_of(dom, element) == Flow::Transparent;
    if in_line {
        walk.line.at_start = swallows_leading_space(dom, element);
    }
    walk.run(element);
    if in_line && walk.line.pending == Some(true) && content_follows(dom, element) {
        walk.out.push_char(' ');
    }
    Some(walk.out.finish())
}

/// How an element takes part in the layout of what surrounds it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Flow {
    /// Generates nothing: `display: none`, or an element HTML never renders.
    Hidden,
    /// Its children belong to the surrounding line (`inline`, `contents`).
    Transparent,
    /// A single unit on the line (`inline-block`, a replaced element, …).
    Atomic,
    /// `<br>`.
    LineBreak,
    /// Block-level, including anything out of flow.
    Block,
    /// `table-row-group` and its header/footer variants.
    RowGroup,
    Row,
    Cell,
}

fn flow_of(dom: &DomTree, node: NodeId) -> Flow {
    let Some(el) = dom.node(node).as_element() else {
        return Flow::Hidden;
    };
    let Some(style) = dom.primary_style(node) else {
        return Flow::Hidden;
    };
    let display = *style.get_display();
    if display.outside() == DisplayOutside::None && display.inside() == DisplayInside::None {
        return Flow::Hidden;
    }
    if el.is_html_element() {
        match &*el.name.local {
            // Scripting is on, so `<noscript>` represents nothing whatever its
            // `display` says.
            "noscript" => return Flow::Hidden,
            "br" => return Flow::LineBreak,
            // The rendered text collection steps give these a block box
            // regardless of `display`.
            "option" | "optgroup" => return Flow::Block,
            _ => {}
        }
    } else if el.name.ns == ns!(svg) && &*el.name.local != "svg" {
        return if is_never_rendered_svg(&el.name.local) {
            Flow::Hidden
        } else {
            Flow::Transparent
        };
    }
    match (display.outside(), display.inside()) {
        (DisplayOutside::None, _) => Flow::Transparent,
        (DisplayOutside::Inline, DisplayInside::Flow) if !is_atomic_tag(dom, node) => {
            Flow::Transparent
        }
        (DisplayOutside::Inline, _) => Flow::Atomic,
        (DisplayOutside::InternalTable, inside) => match inside {
            DisplayInside::TableRowGroup
            | DisplayInside::TableHeaderGroup
            | DisplayInside::TableFooterGroup => Flow::RowGroup,
            DisplayInside::TableRow => Flow::Row,
            DisplayInside::TableCell => Flow::Cell,
            // Columns generate no box that could hold text.
            _ => Flow::Hidden,
        },
        _ => Flow::Block,
    }
}

/// Elements that are one unit on the line even with `display: inline`.
fn is_atomic_tag(dom: &DomTree, node: NodeId) -> bool {
    let Some(el) = dom.node(node).as_element() else {
        return false;
    };
    let tag = &*el.name.local;
    hides_children(dom, node)
        || (el.is_html_element() && tag == "button")
        || (el.name.ns == ns!(svg) && tag == "svg")
}

/// Replaced elements and controls: the boxes they generate hold none of their
/// DOM children.
fn hides_children(dom: &DomTree, node: NodeId) -> bool {
    dom.node(node).as_element().is_some_and(|el| {
        el.is_html_element()
            && matches!(
                &*el.name.local,
                "audio"
                    | "canvas"
                    | "embed"
                    | "iframe"
                    | "img"
                    | "input"
                    | "meter"
                    | "object"
                    | "progress"
                    | "textarea"
                    | "video"
            )
    })
}

/// SVG elements that are only ever referenced, never painted where they are.
fn is_never_rendered_svg(tag: &str) -> bool {
    matches!(
        tag,
        "clipPath"
            | "defs"
            | "desc"
            | "filter"
            | "linearGradient"
            | "marker"
            | "mask"
            | "metadata"
            | "pattern"
            | "radialGradient"
            | "script"
            | "stop"
            | "style"
            | "symbol"
            | "title"
    )
}

/// HTML's "being rendered": `element` and everything it is inside of generate
/// boxes (`display: contents` counts).
fn is_being_rendered(dom: &DomTree, element: NodeId) -> bool {
    if !dom.node(element).is_connected() {
        return false;
    }
    let mut child_is_html = false;
    let mut node = element;
    loop {
        if let Some(el) = dom.node(node).as_element() {
            let has_boxes = dom.primary_style(node).is_some_and(|style| {
                let display = style.get_display();
                (display.outside(), display.inside()) != (DisplayOutside::None, DisplayInside::None)
            });
            if !has_boxes || (node != element && hides_children(dom, node)) {
                return false;
            }
            // HTML content renders inside SVG only through `<foreignObject>`.
            if child_is_html && el.name.ns == ns!(svg) && &*el.name.local != "foreignObject" {
                return false;
            }
            child_is_html = el.is_html_element();
        }
        match dom.flat_tree_parent(node) {
            Some(parent) => node = parent,
            // The document — or an unslotted child of a shadow host, which has
            // no place in the flat tree and so no box.
            None => return dom.node(node).as_element().is_none(),
        }
    }
}

/// What the children of an element inherit from it for this walk.
#[derive(Clone, Copy)]
struct Context {
    collapse: WhiteSpaceCollapse,
    transform: TextTransform,
    visible: bool,
    accepts: Accepts,
    /// White-space-only text between the children generates no box (table
    /// parts, flex and grid containers).
    skips_blank_text: bool,
}

/// Which children an element renders.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Accepts {
    All,
    /// `<select>`: options and option groups only.
    Options,
    /// `<optgroup>`: options only.
    GroupedOptions,
    /// A `<details>` that is closed: its summary only.
    Summary,
    /// Only children a slot of the shadow root shows.
    Slotted,
    /// Inside `<svg>` but outside `<text>`: elements, but no character data.
    Elements,
    Nothing,
}

impl Context {
    fn of(dom: &DomTree, element: NodeId, style: &ComputedValues) -> Self {
        let el = dom.node(element).as_element();
        let tag = el.map_or("", |el| &*el.name.local);
        let is_svg = el.is_some_and(|el| el.name.ns == ns!(svg));
        let is_html = el.is_some_and(|el| el.is_html_element());
        let accepts = if hides_children(dom, element) {
            Accepts::Nothing
        } else if el.is_some_and(|el| el.shadow_root().is_some()) {
            Accepts::Slotted
        } else if dom.is_slot_element(element) && !dom.assigned_slot_nodes(element).is_empty() {
            // Fallback content, displaced by what is assigned.
            Accepts::Nothing
        } else if dom.is_closed_details(element) {
            Accepts::Summary
        } else if is_html && tag == "select" {
            Accepts::Options
        } else if is_html && tag == "optgroup" {
            Accepts::GroupedOptions
        } else if is_svg && !matches!(tag, "text" | "tspan" | "textPath" | "a") {
            Accepts::Elements
        } else {
            Accepts::All
        };
        let display = style.get_display();
        Self {
            collapse: text::white_space_collapse(*style.get_white_space_collapse()),
            transform: *style.get_text_transform(),
            visible: is_visible(style),
            accepts,
            skips_blank_text: matches!(
                display.inside(),
                DisplayInside::Table
                    | DisplayInside::TableRowGroup
                    | DisplayInside::TableHeaderGroup
                    | DisplayInside::TableFooterGroup
                    | DisplayInside::TableRow
                    | DisplayInside::Flex
                    | DisplayInside::Grid
            ),
        }
    }
}

fn is_visible(style: &ComputedValues) -> bool {
    style.get_inherited_box().visibility == Visibility::Visible
}

/// Where the walk is on the current line, for white-space collapsing.
#[derive(Clone, Copy)]
struct Line {
    /// Nothing but collapsible space so far, so another one is dropped.
    at_start: bool,
    /// A collapsible space that is rendered only if something follows it on
    /// the line; the flag is whether it is visible.
    pending: Option<bool>,
}

impl Line {
    const START: Self = Self {
        at_start: true,
        pending: None,
    };
    const AFTER_CONTENT: Self = Self {
        at_start: false,
        pending: None,
    };
}

/// The result list of the spec's steps, folded as it is built: a run of
/// required line breaks collapses to its largest count, and one at either end
/// of the result is dropped.
#[derive(Default)]
struct Output {
    text: String,
    required_breaks: usize,
}

impl Output {
    fn push_char(&mut self, ch: char) {
        self.settle_breaks();
        self.text.push(ch);
    }

    fn require_breaks(&mut self, count: usize) {
        self.required_breaks = self.required_breaks.max(count);
    }

    fn settle_breaks(&mut self) {
        let count = std::mem::take(&mut self.required_breaks);
        if !self.text.is_empty() {
            self.text.extend(std::iter::repeat_n('\n', count));
        }
    }

    fn finish(self) -> String {
        self.text
    }
}

/// What closing an element adds.
#[derive(Clone, Copy)]
enum Close {
    /// Nothing: the element was transparent to its line.
    Nothing,
    /// The line around an atomic inline resumes.
    Atomic { breaks: usize },
    /// The line ends; `breaks` are required, `separator` is literal text.
    Line {
        breaks: usize,
        separator: Option<char>,
    },
}

struct Frame {
    next: Option<NodeId>,
    context: Context,
    close: Close,
}

struct Walk<'a> {
    dom: &'a DomTree,
    out: Output,
    line: Line,
    stack: Vec<Frame>,
}

impl Walk<'_> {
    /// Collects the children of `root`; what the root's own box would add
    /// around them is not part of its rendered text.
    fn run(&mut self, root: NodeId) {
        let Some(style) = self.dom.primary_style(root) else {
            return;
        };
        self.stack.push(Frame {
            next: self.dom.node(root).first_child(),
            context: Context::of(self.dom, root, &style),
            close: Close::Nothing,
        });
        while let Some(frame) = self.stack.last_mut() {
            let context = frame.context;
            match frame.next {
                Some(node) => {
                    frame.next = self.dom.node(node).next_sibling();
                    self.visit(node, context);
                }
                None => {
                    let close = frame.close;
                    self.stack.pop();
                    self.close(close);
                }
            }
        }
    }

    fn visit(&mut self, node: NodeId, context: Context) {
        let accepted = match context.accepts {
            Accepts::All => true,
            Accepts::Nothing => false,
            Accepts::Slotted => self.dom.assigned_slot(node).is_some(),
            Accepts::Summary => self.dom.details_of_summary(node).is_some(),
            Accepts::Options => self.is_html(node, &["option", "optgroup"]),
            Accepts::GroupedOptions => self.is_html(node, &["option"]),
            Accepts::Elements => self.dom.node(node).as_element().is_some(),
        };
        if !accepted {
            return;
        }
        if self.dom.node(node).is_text() {
            if let Some(content) = self.dom.node(node).character_data() {
                let blank = || content.chars().all(is_collapsible);
                if !(context.skips_blank_text && blank()) {
                    self.text(&text::transform_case(content, context.transform), context);
                }
            }
            return;
        }
        self.element(node);
    }

    fn is_html(&self, node: NodeId, tags: &[&str]) -> bool {
        self.dom
            .node(node)
            .as_element()
            .is_some_and(|el| el.is_html_element() && tags.contains(&&*el.name.local))
    }

    fn element(&mut self, node: NodeId) {
        let flow = flow_of(self.dom, node);
        let Some(style) = self.dom.primary_style(node) else {
            return;
        };
        let context = Context::of(self.dom, node, &style);
        // A hidden element still shapes the line around it; it just adds
        // nothing of its own to the result.
        let paragraph = context.visible && self.is_html(node, &["p"]);
        let block_breaks = usize::from(context.visible);
        let close = match flow {
            Flow::Hidden => return,
            Flow::LineBreak => {
                self.end_line();
                if context.visible {
                    self.out.push_char('\n');
                }
                return;
            }
            Flow::Transparent if paragraph => {
                self.end_line();
                self.out.require_breaks(2);
                Close::Line {
                    breaks: 2,
                    separator: None,
                }
            }
            Flow::Transparent => Close::Nothing,
            Flow::Atomic => {
                self.settle_space();
                let breaks = if paragraph { 2 } else { 0 };
                self.out.require_breaks(breaks);
                self.line = Line::START;
                Close::Atomic { breaks }
            }
            Flow::Block => {
                self.end_line();
                let breaks = if paragraph { 2 } else { block_breaks };
                self.out.require_breaks(breaks);
                Close::Line {
                    breaks,
                    separator: None,
                }
            }
            Flow::RowGroup => {
                self.end_line();
                Close::Line {
                    breaks: 0,
                    separator: None,
                }
            }
            Flow::Row => {
                self.end_line();
                Close::Line {
                    breaks: 0,
                    separator: (context.visible && self.has_later_row(node)).then_some('\n'),
                }
            }
            Flow::Cell => {
                self.end_line();
                Close::Line {
                    breaks: 0,
                    separator: (context.visible && self.has_later_cell(node)).then_some('\t'),
                }
            }
        };
        self.stack.push(Frame {
            next: self.dom.node(node).first_child(),
            context,
            close,
        });
    }

    fn close(&mut self, close: Close) {
        match close {
            Close::Nothing => {}
            Close::Atomic { breaks } => {
                self.out.require_breaks(breaks);
                self.line = Line::AFTER_CONTENT;
            }
            Close::Line { breaks, separator } => {
                self.end_line();
                self.out.require_breaks(breaks);
                if let Some(separator) = separator {
                    self.out.push_char(separator);
                }
            }
        }
    }

    /// A space still waiting for something to follow it hangs at the end of
    /// the line, where CSS Text removes it.
    fn end_line(&mut self) {
        self.line = Line::START;
    }

    /// Something follows on the line, so a waiting space is rendered.
    fn settle_space(&mut self) {
        if self.line.pending.take() == Some(true) {
            self.out.push_char(' ');
        }
        self.line.at_start = false;
    }

    fn text(&mut self, content: &str, context: Context) {
        let collapses = matches!(
            context.collapse,
            WhiteSpaceCollapse::Collapse | WhiteSpaceCollapse::PreserveBreaks
        );
        let preserves_breaks = context.collapse != WhiteSpaceCollapse::Collapse;
        for ch in content.chars() {
            if ch == '\n' && preserves_breaks {
                self.end_line();
                if context.visible {
                    self.out.push_char('\n');
                }
            } else if collapses && is_collapsible(ch) {
                if !self.line.at_start && self.line.pending.is_none() {
                    self.line.pending = Some(context.visible);
                }
            } else {
                self.settle_space();
                if context.visible {
                    self.out.push_char(ch);
                }
            }
        }
    }

    /// Whether another cell follows `cell` in its row.
    fn has_later_cell(&self, cell: NodeId) -> bool {
        let mut next = self.dom.node(cell).next_sibling();
        while let Some(node) = next {
            match flow_of(self.dom, node) {
                Flow::Cell => return true,
                // Cells directly in a table share an anonymous row, which a
                // real row or row group ends.
                Flow::Row | Flow::RowGroup => return false,
                _ => next = self.dom.node(node).next_sibling(),
            }
        }
        false
    }

    /// Whether another row follows `row` in its table, in tree order.
    fn has_later_row(&self, row: NodeId) -> bool {
        let mut node = row;
        loop {
            let mut next = self.dom.node(node).next_sibling();
            while let Some(sibling) = next {
                match flow_of(self.dom, sibling) {
                    Flow::Row => return true,
                    Flow::RowGroup
                        if self
                            .dom
                            .children(sibling)
                            .any(|child| flow_of(self.dom, child) == Flow::Row) =>
                    {
                        return true;
                    }
                    _ => next = self.dom.node(sibling).next_sibling(),
                }
            }
            match self.dom.node(node).parent() {
                Some(parent) if flow_of(self.dom, parent) == Flow::RowGroup => node = parent,
                _ => return false,
            }
        }
    }
}

/// CSS Text's collapsible white space. A carriage return is a space there "in
/// all respects"; the parser has already turned the ones in markup into line
/// feeds.
fn is_collapsible(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r')
}

/// Whether a collapsible space at the very start of the inline `element` is
/// dropped: it is first on its line, or it follows another one.
fn swallows_leading_space(dom: &DomTree, element: NodeId) -> bool {
    match neighbour(dom, element, Direction::Before) {
        Neighbour::Content => false,
        Neighbour::Space | Neighbour::Edge => true,
    }
}

/// Whether anything shares the line after the inline `element`, which is what
/// keeps a collapsible space at its very end.
fn content_follows(dom: &DomTree, element: NodeId) -> bool {
    neighbour(dom, element, Direction::After) == Neighbour::Content
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Before,
    After,
}

/// The nearest thing beside an inline element that decides how a collapsible
/// space at its edge is treated.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Neighbour {
    /// Something that takes up room on the line.
    Content,
    /// Collapsible white space (reported only looking back: looking ahead, it
    /// collapses into the element's own and the question is what comes next).
    Space,
    /// The line's start or end.
    Edge,
}

fn neighbour(dom: &DomTree, element: NodeId, direction: Direction) -> Neighbour {
    let sibling = |node: NodeId| match direction {
        Direction::Before => dom.node(node).prev_sibling(),
        Direction::After => dom.node(node).next_sibling(),
    };
    let nearest_child = |node: NodeId| match direction {
        Direction::Before => dom.node(node).last_child(),
        Direction::After => dom.node(node).first_child(),
    };
    let mut node = element;
    loop {
        let Some(mut beside) = sibling(node) else {
            // Out of the enclosing inline element, or at the line's edge.
            match dom.node(node).parent() {
                Some(parent) if flow_of(dom, parent) == Flow::Transparent => node = parent,
                _ => return Neighbour::Edge,
            }
            continue;
        };
        loop {
            if dom.node(beside).is_text() {
                if let Some(found) = text_edge(dom, beside, direction) {
                    return found;
                }
                break;
            }
            match flow_of(dom, beside) {
                Flow::Hidden => break,
                Flow::Atomic => return Neighbour::Content,
                Flow::Transparent => match nearest_child(beside) {
                    Some(child) => beside = child,
                    None => break,
                },
                Flow::LineBreak | Flow::Block | Flow::RowGroup | Flow::Row | Flow::Cell => {
                    return Neighbour::Edge;
                }
            }
        }
        node = beside;
    }
}

/// What the near edge of a text node says; `None` when it has nothing to say.
fn text_edge(dom: &DomTree, node: NodeId, direction: Direction) -> Option<Neighbour> {
    let content = dom.node(node).character_data()?;
    let collapse = dom
        .node(node)
        .parent()
        .and_then(|parent| dom.primary_style(parent))
        .map_or(WhiteSpaceCollapse::Collapse, |style| {
            text::white_space_collapse(*style.get_white_space_collapse())
        });
    let classify = |ch: char| match (ch, collapse) {
        ('\n', WhiteSpaceCollapse::Collapse) => Neighbour::Space,
        ('\n', _) => Neighbour::Edge,
        (ch, WhiteSpaceCollapse::Collapse | WhiteSpaceCollapse::PreserveBreaks)
            if is_collapsible(ch) =>
        {
            Neighbour::Space
        }
        _ => Neighbour::Content,
    };
    match direction {
        Direction::Before => content.chars().next_back().map(classify),
        Direction::After => content
            .chars()
            .map(classify)
            .find(|found| *found != Neighbour::Space),
    }
}
