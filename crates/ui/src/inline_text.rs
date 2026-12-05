//! A paragraph of inline text whose parts can differ in size and sit in
//! boxes, the way a browser lays out inline elements.
//!
//! gpui's `StyledText` shapes a paragraph at one font size and can only give
//! a run a background, so inline code can't be smaller, padded or bordered
//! like on GitHub and Slack. [`InlineText`] shapes each [`Segment`] at its own
//! size, breaks lines itself (after spaces and hyphens, around emoji, at
//! `\n`, and inside words too long for a line), puts every part of a line on
//! one baseline and draws chips around boxed segments, cut open where they
//! wrap.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, BorderStyle, Bounds, Corners, CursorStyle, DispatchPhase, Edges, Element,
    ElementId, FontStyle, FontWeight, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ShapedLine, SharedString, Size, StrikethroughStyle, TextAlign,
    TextRun, TransformationMatrix, UnderlineStyle, WhiteSpace, Window, fill, point, px, quad, size,
};

use crate::selectable::Select;

/// Inline text laid out like a browser paragraph, in the surrounding text
/// style.
pub struct InlineText {
    segments: Vec<Segment>,
    blank_line: Option<Pixels>,
    select: Option<Select>,
    marks: Option<Rc<MarkHandlers>>,
    laid: Rc<RefCell<Option<Laid>>>,
}

/// Part of a paragraph with one look. Unset fields keep the surrounding
/// text style.
#[derive(Clone, Default)]
pub struct Segment {
    pub text: SharedString,
    pub family: Option<SharedString>,
    pub weight: Option<FontWeight>,
    pub italic: bool,
    /// Font size relative to the surrounding text.
    pub scale: Option<f32>,
    pub color: Option<Hsla>,
    pub strike: bool,
    pub underline: bool,
    pub chip: Option<Chip>,
    /// Opened on click.
    pub link: Option<SharedString>,
    /// A change in a redline, which reacts to the pointer.
    pub mark: Option<SegmentMark>,
}

/// How a change in a redline is drawn behind and around its text.
#[derive(Clone)]
pub struct SegmentMark {
    pub hunk: usize,
    pub background: Option<Hsla>,
    /// An outline just outside the background's edge.
    pub ring: Option<Hsla>,
    /// An underline in this color.
    pub underline: Option<Hsla>,
    /// A bar in this color in place of the text, for where text was
    /// removed.
    pub bar: Option<Hsla>,
}

/// Called with the hunk of a clicked mark.
pub type HunkClick = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// What clicking and hovering a [`SegmentMark`] do, given its hunk.
pub struct MarkHandlers {
    pub click: HunkClick,
    /// Called on each pointer move over a mark, with the pointer's position.
    pub hover: Rc<dyn Fn(usize, Point<Pixels>)>,
    /// Told where each mark is laid out, every frame it is.
    pub placed: Rc<dyn Fn(usize, Bounds<Pixels>)>,
}

/// A box around a segment, like a CSS inline element's background, border
/// and padding. Where the segment wraps, the box is cut open.
#[derive(Clone)]
pub struct Chip {
    pub background: Hsla,
    pub border: Option<Hsla>,
    pub radius: Pixels,
    pub pad_x: Pixels,
    pub pad_top: Pixels,
    pub pad_bottom: Pixels,
    /// An icon before the text.
    pub icon: Option<Icon>,
}

impl Chip {
    /// The chip with its padding and icon scaled by `zoom`.
    pub fn zoomed(self, zoom: f32) -> Self {
        Self {
            pad_x: self.pad_x * zoom,
            pad_top: self.pad_top * zoom,
            pad_bottom: self.pad_bottom * zoom,
            icon: self.icon.map(|icon| Icon {
                size: icon.size * zoom,
                gap: icon.gap * zoom,
                ..icon
            }),
            ..self
        }
    }
}

#[derive(Clone)]
pub struct Icon {
    pub path: SharedString,
    pub size: Pixels,
    /// Space between the icon and the text.
    pub gap: Pixels,
}

impl Chip {
    fn border_width(&self) -> Pixels {
        if self.border.is_some() {
            px(1.)
        } else {
            px(0.)
        }
    }
}

impl InlineText {
    pub fn new(segments: Vec<Segment>) -> Self {
        Self {
            segments,
            blank_line: None,
            select: None,
            marks: None,
            laid: Rc::default(),
        }
    }

    /// Lets the text be selected. Its offsets are byte offsets in the
    /// segments' text joined together.
    pub fn selectable(mut self, select: Option<Select>) -> Self {
        if let Some(select) = &select
            && let Some(registry) = &select.registry
        {
            self.collect_text(registry, select.key);
        }
        self.select = select;
        self
    }

    /// Makes the segments' marks react to clicks and hovering.
    pub fn marks(mut self, marks: Option<Rc<MarkHandlers>>) -> Self {
        self.marks = marks;
        self
    }

    fn collect_text(
        &self,
        registry: &crate::selectable::TextRegistry,
        key: crate::selectable::Key,
    ) {
        registry.borrow_mut().insert(key, self.text());
    }

    fn text(&self) -> SharedString {
        match self.segments.as_slice() {
            [segment] => segment.text.clone(),
            segments => segments
                .iter()
                .map(|segment| segment.text.as_ref())
                .collect::<String>()
                .into(),
        }
    }

    /// Whether the mark on `before` goes on into `after`, the next fragment
    /// on its line, as one shape: the same mark on adjacent text of two
    /// segments, such as differently colored code.
    fn mark_continues(&self, pieces: &[Piece], before: &Frag, after: &Frag) -> bool {
        let (first, second) = (&pieces[before.piece], &pieces[after.piece]);
        let mark = |piece: &Piece| {
            self.segments[piece.segment]
                .mark
                .as_ref()
                .filter(|mark| mark.bar.is_none())
        };
        after.piece == before.piece + 1
            && second.breaks == 0
            && before.range.end == first.line.len()
            && after.range.start == 0
            && first.trail == px(0.)
            && second.lead == px(0.)
            && mark(first).zip(mark(second)).is_some_and(|(a, b)| {
                a.hunk == b.hunk && a.background == b.background && a.ring == b.ring
            })
    }

    /// Height of an empty line; by default a full line.
    pub fn blank_line(mut self, height: Option<Pixels>) -> Self {
        self.blank_line = height;
        self
    }
}

/// The segments' text between line breaks, each piece shaped at its
/// segment's size.
struct Shaped {
    pieces: Vec<Piece>,
    /// Line breaks after the last piece.
    trailing_breaks: usize,
    line_height: Pixels,
    /// Baseline offset from the top of a line, for the surrounding font.
    baseline: Pixels,
    blank_line: Pixels,
    align: TextAlign,
    /// Lines only break at `\n`.
    nowrap: bool,
}

struct Piece {
    segment: usize,
    /// Offset of the piece's text in the segments' text joined together.
    start: usize,
    line: ShapedLine,
    /// Line breaks between the previous piece and this one.
    breaks: usize,
    /// Width a chip adds before and after the text: border, padding, icon.
    lead: Pixels,
    trail: Pixels,
}

struct Laid {
    shaped: Rc<Shaped>,
    wrap: Option<Pixels>,
    lines: Vec<Line>,
}

/// Hitboxes inserted in prepaint.
pub struct Hitboxes {
    /// The whole text, when it is selectable.
    text: Option<Hitbox>,
    /// Links and their URLs.
    links: Vec<(Hitbox, SharedString)>,
    /// Marked changes and their hunks.
    marks: Vec<(Hitbox, usize)>,
    /// Where the selection's tracked ranges fall in this text, which a
    /// click opens.
    tracked: Vec<(Bounds<Pixels>, Hitbox)>,
}

impl Element for InlineText {
    type RequestLayoutState = ();
    type PrepaintState = Hitboxes;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let shaped = Rc::new(shape(&self.segments, self.blank_line, window, cx));
        let laid = self.laid.clone();
        let layout_id =
            window.request_measured_layout(Default::default(), move |known, available, _, _| {
                // Words are only cut to fit a definite width; min-content
                // keeps them whole, as browsers do.
                let (wrap, cut) = match (known.width, available.width) {
                    _ if shaped.nowrap => (None, false),
                    (Some(width), _) | (None, AvailableSpace::Definite(width)) => {
                        (Some(width), true)
                    }
                    (None, AvailableSpace::MinContent) => (Some(px(0.)), false),
                    (None, AvailableSpace::MaxContent) => (None, false),
                };
                let lines = break_lines(&shaped, wrap, cut);
                let size = size_of(&lines, &shaped);
                laid.replace(Some(Laid {
                    shaped: shaped.clone(),
                    wrap,
                    lines,
                }));
                size
            });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let mut hitboxes = Hitboxes {
            text: None,
            links: Vec::new(),
            marks: Vec::new(),
            tracked: Vec::new(),
        };
        if let Some(select) = &self.select {
            let laid = self.laid.clone();
            let hit = Rc::new(move |point| {
                laid.borrow()
                    .as_ref()
                    .map_or(0, |laid| index_at(laid, bounds, point))
            });
            let text = self.text();
            select.state.update(cx, |state, _| {
                state.register(select.key, text, bounds, hit);
            });
            hitboxes.text = Some(window.insert_hitbox(bounds, HitboxBehavior::Normal));
        }
        let mut laid = self.laid.borrow_mut();
        let Some(laid) = laid.as_mut() else {
            return hitboxes;
        };
        if !laid.shaped.nowrap && laid.wrap != Some(bounds.size.width) {
            laid.lines = break_lines(&laid.shaped, Some(bounds.size.width), true);
            laid.wrap = Some(bounds.size.width);
        }
        // Placed now rather than in paint, so what's beside the text can
        // follow them in the same frame.
        if let Some(select) = &self.select {
            let len = self.segments.iter().map(|s| s.text.len()).sum();
            let parts = select.state.read(cx).tracked_in(select.key, len);
            let mut placed = Vec::new();
            for (line, top, left) in positioned(laid, bounds).filter(|_| !parts.is_empty()) {
                for frag in &line.frags {
                    let piece = &laid.shaped.pieces[frag.piece];
                    let x = left + frag.x;
                    let at = |ix: usize| {
                        x + piece.line.x_for_index(ix - piece.start)
                            - piece.line.x_for_index(frag.range.start)
                    };
                    for (tag, part) in &parts {
                        let start = part.start.max(piece.start + frag.range.start);
                        let end = part.end.min(piece.start + frag.range.end);
                        if start < end {
                            let rect = Bounds::from_corners(
                                point(at(start), top),
                                point(at(end), top + laid.shaped.line_height),
                            );
                            placed.push((*tag, rect));
                        }
                    }
                }
            }
            // The start of the match a search is at, for scrolling to it.
            let current = select.state.read(cx).current_found_in(select.key);
            if let Some(start) = current.filter(|start| *start < len) {
                let rect = positioned(laid, bounds).find_map(|(line, top, left)| {
                    line.frags.iter().find_map(|frag| {
                        let piece = &laid.shaped.pieces[frag.piece];
                        let range = piece.start + frag.range.start..piece.start + frag.range.end;
                        range.contains(&start).then(|| {
                            let x = left + frag.x + piece.line.x_for_index(start - piece.start)
                                - piece.line.x_for_index(frag.range.start);
                            Bounds::new(point(x, top), size(px(0.), laid.shaped.line_height))
                        })
                    })
                });
                if let Some(rect) = rect {
                    select.state.update(cx, |state, _| state.placed_found(rect));
                }
            }
            if !placed.is_empty() {
                select.state.update(cx, |state, _| {
                    for (tag, rect) in &placed {
                        state.placed_tracked(*tag, *rect);
                    }
                });
                hitboxes.tracked = placed
                    .into_iter()
                    .map(|(_, rect)| (rect, window.insert_hitbox(rect, HitboxBehavior::Normal)))
                    .collect();
            }
        }
        for (line, top, left) in positioned(laid, bounds) {
            for frag in &line.frags {
                let piece = &laid.shaped.pieces[frag.piece];
                let segment = &self.segments[piece.segment];
                if let Some(handlers) = &self.marks
                    && let Some(mark) = &segment.mark
                {
                    let (lead, trail) = frag.edges(piece);
                    let width = piece.line.x_for_index(frag.range.end)
                        - piece.line.x_for_index(frag.range.start);
                    let mut bounds = Bounds::new(
                        point(left + frag.x - lead, top),
                        size(lead + width + trail, laid.shaped.line_height),
                    );
                    // A bar is too thin to aim at.
                    if mark.bar.is_some() {
                        bounds = bounds.dilate(px(3.));
                    }
                    (handlers.placed)(mark.hunk, bounds);
                    let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                    hitboxes.marks.push((hitbox, mark.hunk));
                }
                if let Some(url) = &segment.link {
                    // A chip's box, icon included, is part of the link.
                    let (lead, trail) = frag.edges(piece);
                    let width = piece.line.x_for_index(frag.range.end)
                        - piece.line.x_for_index(frag.range.start);
                    let bounds = Bounds::new(
                        point(left + frag.x - lead, top),
                        size(lead + width + trail, laid.shaped.line_height),
                    );
                    let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                    hitboxes.links.push((hitbox, url.clone()));
                }
            }
        }
        hitboxes
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        hitboxes: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let laid = self.laid.borrow();
        let Some(laid) = laid.as_ref() else { return };
        let shaped = &laid.shaped;
        if let Some(hitbox) = &hitboxes.text {
            window.set_cursor_style(CursorStyle::IBeam, hitbox);
        }
        if let Some(select) = &self.select
            && !hitboxes.tracked.is_empty()
        {
            let (tint, line) = select.state.read(cx).tracked_colors();
            for (rect, hitbox) in &hitboxes.tracked {
                window.set_cursor_style(CursorStyle::PointingHand, hitbox);
                window.paint_quad(fill(*rect, tint));
                window.paint_quad(fill(
                    Bounds::new(
                        point(rect.left(), rect.bottom() - px(1.5)),
                        size(rect.size.width, px(1.)),
                    ),
                    line,
                ));
            }
        }
        // What a search found, a flash, the marks, then the selection,
        // whose rectangles are reported.
        let selected = self.select.as_ref().map_or(Vec::new(), |select| {
            let len = self.segments.iter().map(|s| s.text.len()).sum();
            let state = select.state.read(cx);
            let mut ranges: Vec<_> = state
                .found_in(select.key, len)
                .into_iter()
                .map(|(range, color)| (range, color, false))
                .collect();
            if let Some((flashed, color)) = state.flash_in(select.key, len) {
                window.request_animation_frame();
                ranges.extend(flashed.into_iter().map(|range| (range, color, false)));
            }
            ranges.extend(
                state
                    .marks_in(select.key, len)
                    .into_iter()
                    .map(|range| (range, select.color, false)),
            );
            ranges.extend(
                state
                    .range_in(select.key, len)
                    .map(|range| (range, select.color, true)),
            );
            ranges
        });
        // Each piece's fragments come in order, so one cursor per piece
        // cuts them without reshaping.
        let mut cursors: Vec<_> = shaped.pieces.iter().map(|p| p.line.cursor()).collect();
        for (line, top, left) in positioned(laid, bounds) {
            let baseline = top + shaped.baseline;
            for (ix, frag) in line.frags.iter().enumerate() {
                let piece = &shaped.pieces[frag.piece];
                let segment = &self.segments[piece.segment];
                let part = cursors[frag.piece].take_until(frag.range.end);
                let x = left + frag.x;
                if let Some(mark) = &segment.mark {
                    let joined = |before: &Frag, after: &Frag| {
                        self.mark_continues(&shaped.pieces, before, after)
                    };
                    let opens = frag.range.start == 0
                        && !ix
                            .checked_sub(1)
                            .is_some_and(|prev| joined(&line.frags[prev], frag));
                    let closes = frag.range.end == piece.line.len()
                        && !line
                            .frags
                            .get(ix + 1)
                            .is_some_and(|next| joined(frag, next));
                    paint_mark(mark, opens, closes, piece, frag, &part, x, baseline, window);
                }
                if let Some(chip) = &segment.chip {
                    paint_chip(chip, segment, piece, frag, &part, x, baseline, window, cx);
                }
                for (selected, color, live) in &selected {
                    let start = selected.start.max(piece.start + frag.range.start);
                    let end = selected.end.min(piece.start + frag.range.end);
                    if start < end
                        && let Some(select) = &self.select
                    {
                        let at = |ix: usize| {
                            x + piece.line.x_for_index(ix - piece.start)
                                - piece.line.x_for_index(frag.range.start)
                        };
                        let rect = Bounds::from_corners(
                            point(at(start), top),
                            point(at(end), top + shaped.line_height),
                        );
                        window.paint_quad(fill(rect, *color));
                        if *live {
                            select
                                .state
                                .update(cx, |state, _| state.painted_selection(rect));
                        }
                    }
                }
                // `paint` centers the text's own ascent and descent in the
                // line; shift it so its baseline lands on the line's.
                let own = (shaped.line_height - part.ascent - part.descent) / 2. + part.ascent;
                part.paint(
                    point(x, baseline - own),
                    shaped.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                )
                .ok();
            }
        }
        for (hitbox, url) in hitboxes.links.drain(..) {
            window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
            let state = self.select.as_ref().map(|select| select.state.clone());
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                // Releasing a drag that selected text over a link doesn't
                // open it.
                let selecting = state
                    .as_ref()
                    .is_some_and(|state| state.read(cx).range().is_some());
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && hitbox.is_hovered(window)
                    && !selecting
                {
                    cx.open_url(&url);
                }
            });
        }
        let Some(handlers) = self.marks.clone() else {
            return;
        };
        for (hitbox, hunk) in hitboxes.marks.drain(..) {
            window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
            // The press doesn't reach the window around the change, which
            // treats a press elsewhere as clearing the selected change.
            window.on_mouse_event({
                let hitbox = hitbox.clone();
                move |event: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && hitbox.is_hovered(window)
                    {
                        cx.stop_propagation();
                    }
                }
            });
            window.on_mouse_event({
                let hitbox = hitbox.clone();
                let click = handlers.click.clone();
                move |event: &MouseUpEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && hitbox.is_hovered(window)
                    {
                        click(hunk, window, cx);
                    }
                }
            });
            let hover = handlers.hover.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    hover(hunk, event.position);
                }
            });
        }
    }
}

impl IntoElement for InlineText {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

/// The byte offset in the joined segments' text nearest `point`: on the line
/// it is level with, clamped to the text above and below.
fn index_at(laid: &Laid, bounds: Bounds<Pixels>, point: Point<Pixels>) -> usize {
    let shaped = &laid.shaped;
    let end = shaped
        .pieces
        .last()
        .map_or(0, |piece| piece.start + piece.line.text.len());
    if point.y < bounds.top() {
        return 0;
    }
    // A blank line gives the start of the next line with text.
    let mut blank = false;
    for (line, top, left) in positioned(laid, bounds) {
        let below = point.y >= top + line_height(line, shaped);
        let Some(first) = line.frags.first() else {
            blank |= !below;
            continue;
        };
        if blank {
            return shaped.pieces[first.piece].start + first.range.start;
        }
        if below {
            continue;
        }
        let frag = line
            .frags
            .iter()
            .rev()
            .find(|frag| point.x >= left + frag.x)
            .unwrap_or(first);
        let piece = &shaped.pieces[frag.piece];
        let x = point.x - left - frag.x + piece.line.x_for_index(frag.range.start);
        let ix = piece.line.closest_index_for_x(x);
        return piece.start + ix.clamp(frag.range.start, frag.range.end);
    }
    end
}

/// Lines with their top and left edges in window coordinates.
fn positioned(
    laid: &Laid,
    bounds: Bounds<Pixels>,
) -> impl Iterator<Item = (&Line, Pixels, Pixels)> {
    let shaped = &laid.shaped;
    let mut top = bounds.origin.y;
    laid.lines.iter().map(move |line| {
        let offset = match shaped.align {
            TextAlign::Left => px(0.),
            TextAlign::Center => ((bounds.size.width - line.width) / 2.).max(px(0.)),
            TextAlign::Right => (bounds.size.width - line.width).max(px(0.)),
        };
        let line_top = top;
        top += line_height(line, shaped);
        (line, line_top, bounds.origin.x + offset)
    })
}

fn line_height(line: &Line, shaped: &Shaped) -> Pixels {
    if line.frags.is_empty() {
        shaped.blank_line
    } else {
        shaped.line_height
    }
}

fn size_of(lines: &[Line], shaped: &Shaped) -> Size<Pixels> {
    let width = lines
        .iter()
        .map(|line| line.width)
        .fold(px(0.), Pixels::max);
    let height = lines.iter().map(|line| line_height(line, shaped)).sum();
    size(width.ceil(), height)
}

/// A mark's background and ring around one fragment of its text, as tall
/// as the text's ascent and descent, rounded where the mark `opens` and
/// `closes`.
#[allow(clippy::too_many_arguments)]
fn paint_mark(
    mark: &SegmentMark,
    opens: bool,
    closes: bool,
    piece: &Piece,
    frag: &Frag,
    part: &ShapedLine,
    x: Pixels,
    baseline: Pixels,
    window: &mut Window,
) {
    let (lead, trail) = frag.edges(piece);
    let bounds = Bounds::from_corners(
        point(x - lead, baseline - piece.line.ascent - px(1.)),
        point(
            x + part.width + trail,
            baseline + piece.line.descent + px(1.),
        ),
    );
    let corners = |radius: Pixels| Corners {
        top_left: if opens { radius } else { px(0.) },
        bottom_left: if opens { radius } else { px(0.) },
        top_right: if closes { radius } else { px(0.) },
        bottom_right: if closes { radius } else { px(0.) },
    };
    if let Some(bar) = mark.bar {
        let center = bounds.center().x;
        window.paint_quad(quad(
            Bounds::from_corners(
                point(center - px(1.), bounds.top()),
                point(center + px(1.), bounds.bottom()),
            ),
            Corners::all(px(1.)),
            bar,
            Edges::default(),
            Hsla::transparent_black(),
            BorderStyle::Solid,
        ));
    }
    if let Some(background) = mark.background {
        window.paint_quad(quad(
            bounds,
            corners(px(2.)),
            background,
            Edges::default(),
            Hsla::transparent_black(),
            BorderStyle::Solid,
        ));
    }
    if let Some(ring) = mark.ring {
        let width = px(1.5);
        let edge = |on: bool| if on { width } else { px(0.) };
        window.paint_quad(quad(
            Bounds::from_corners(
                point(bounds.left() - edge(opens), bounds.top() - width),
                point(bounds.right() + edge(closes), bounds.bottom() + width),
            ),
            corners(px(3.5)),
            Hsla::transparent_black(),
            Edges {
                top: width,
                bottom: width,
                left: edge(opens),
                right: edge(closes),
            },
            ring,
            BorderStyle::Solid,
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_chip(
    chip: &Chip,
    segment: &Segment,
    piece: &Piece,
    frag: &Frag,
    part: &ShapedLine,
    x: Pixels,
    baseline: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let border = chip.border_width();
    let opens = frag.range.start == 0;
    let closes = frag.range.end == piece.line.len();
    let (lead, trail) = frag.edges(piece);
    let left = x - lead;
    let right = x + part.width + trail;
    let top = baseline - piece.line.ascent - chip.pad_top - border;
    let bottom = baseline + piece.line.descent + chip.pad_bottom + border;
    let radius = |on: bool| if on { chip.radius } else { px(0.) };
    let edge = |on: bool| if on { border } else { px(0.) };
    window.paint_quad(quad(
        Bounds::from_corners(point(left, top), point(right, bottom)),
        Corners {
            top_left: radius(opens),
            bottom_left: radius(opens),
            top_right: radius(closes),
            bottom_right: radius(closes),
        },
        chip.background,
        Edges {
            top: border,
            bottom: border,
            left: edge(opens),
            right: edge(closes),
        },
        chip.border.unwrap_or_default(),
        BorderStyle::Solid,
    ));
    if opens && let Some(icon) = &chip.icon {
        // Centered between the text's ascent and descent.
        let middle = baseline - (piece.line.ascent - piece.line.descent) / 2.;
        let origin = point(left + border + chip.pad_x, middle - icon.size / 2.);
        let color = segment.color.unwrap_or_else(|| window.text_style().color);
        window
            .paint_svg(
                Bounds::new(origin, size(icon.size, icon.size)),
                icon.path.clone(),
                None,
                TransformationMatrix::unit(),
                color,
                cx,
            )
            .ok();
    }
}

fn shape(
    segments: &[Segment],
    blank_line: Option<Pixels>,
    window: &mut Window,
    cx: &App,
) -> Shaped {
    let style = window.text_style();
    let rem = window.rem_size();
    let font_size = style.font_size.to_pixels(rem);
    let line_height = window.pixel_snap(style.line_height.to_pixels(font_size.into(), rem));
    let base_font = style.font();
    let text_system = cx.text_system();
    let font_id = text_system.resolve_font(&base_font);
    let ascent = text_system.ascent(font_id, font_size);
    // The text system gives descent below the baseline as negative.
    let descent = -text_system.descent(font_id, font_size);
    let mut pieces = Vec::new();
    let mut breaks = 0;
    let mut offset = 0;
    for (ix, segment) in segments.iter().enumerate() {
        let mut font = base_font.clone();
        if let Some(family) = &segment.family {
            font.family = family.clone();
        }
        if let Some(weight) = segment.weight {
            font.weight = weight;
        }
        if segment.italic {
            font.style = FontStyle::Italic;
        }
        let size = font_size * segment.scale.unwrap_or(1.);
        let (lead, trail) = match &segment.chip {
            Some(chip) => {
                let edge = chip.border_width() + chip.pad_x;
                let icon = chip.icon.as_ref().map_or(px(0.), |i| i.size + i.gap);
                (edge + icon, edge)
            }
            None => (px(0.), px(0.)),
        };
        for (lx, text) in segment.text.split('\n').enumerate() {
            if lx > 0 {
                breaks += 1;
                offset += 1;
            }
            let start = offset;
            offset += text.len();
            if text.is_empty() {
                continue;
            }
            let run = TextRun {
                len: text.len(),
                font: font.clone(),
                color: segment.color.unwrap_or(style.color),
                background_color: None,
                underline: match segment.mark.as_ref().and_then(|mark| mark.underline) {
                    Some(color) => Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(color),
                        wavy: false,
                    }),
                    None => segment.underline.then_some(UnderlineStyle {
                        thickness: px(1.),
                        color: None,
                        wavy: false,
                    }),
                },
                strikethrough: segment.strike.then_some(StrikethroughStyle {
                    thickness: px(1.),
                    color: None,
                }),
            };
            let line = window
                .text_system()
                .shape_line(SharedString::new(text), size, &[run], None);
            pieces.push(Piece {
                segment: ix,
                start,
                line,
                breaks: std::mem::take(&mut breaks),
                lead,
                trail,
            });
        }
    }
    Shaped {
        pieces,
        trailing_breaks: breaks,
        line_height,
        baseline: (line_height - ascent - descent) / 2. + ascent,
        blank_line: blank_line.unwrap_or(line_height),
        align: style.text_align,
        nowrap: style.white_space == WhiteSpace::Nowrap,
    }
}

fn break_lines(shaped: &Shaped, wrap: Option<Pixels>, cut: bool) -> Vec<Line> {
    let items: Vec<Item> = shaped
        .pieces
        .iter()
        .map(|piece| Item {
            text: &piece.line.text,
            breaks: piece.breaks,
            lead: piece.lead,
            trail: piece.trail,
            x: Box::new(|ix| piece.line.x_for_index(ix)),
        })
        .collect();
    layout_lines(&items, shaped.trailing_breaks, wrap, cut)
}

/// One shaped piece as the line breaker sees it.
struct Item<'a> {
    text: &'a str,
    breaks: usize,
    lead: Pixels,
    trail: Pixels,
    /// Offset of a byte index from the start of the text.
    x: Box<dyn Fn(usize) -> Pixels + 'a>,
}

impl Item<'_> {
    fn width(&self, range: &Range<usize>) -> Pixels {
        (self.x)(range.end) - (self.x)(range.start)
    }
}

#[derive(Debug, Default)]
struct Line {
    frags: Vec<Frag>,
    /// Width without trailing spaces.
    width: Pixels,
}

#[derive(Debug)]
struct Frag {
    piece: usize,
    range: Range<usize>,
    /// Offset of the text from the line start.
    x: Pixels,
}

impl Frag {
    /// The chip edges drawn before and after this fragment: a piece's lead
    /// where it starts and its trail where it ends.
    fn edges(&self, piece: &Piece) -> (Pixels, Pixels) {
        let lead = if self.range.start == 0 {
            piece.lead
        } else {
            px(0.)
        };
        let trail = if self.range.end == piece.line.len() {
            piece.trail
        } else {
            px(0.)
        };
        (lead, trail)
    }
}

/// Item ranges with no break opportunity between them.
type Word = Vec<(usize, Range<usize>)>;

/// Breaks `items` into lines at most `wrap` wide. With `cut`, a word wider
/// than a line is cut between characters.
fn layout_lines(
    items: &[Item],
    trailing_breaks: usize,
    wrap: Option<Pixels>,
    cut: bool,
) -> Vec<Line> {
    let mut lines = vec![Line::default()];
    let mut x = px(0.);
    for word in words(items) {
        let (first, range) = &word[0];
        if range.start == 0 {
            for _ in 0..items[*first].breaks {
                lines.push(Line::default());
                x = px(0.);
            }
        }
        let (width, hang) = measure(items, &word);
        let fits = wrap.is_none_or(|wrap| x + width - hang <= wrap);
        if !fits && !lines.last().unwrap().frags.is_empty() {
            lines.push(Line::default());
            x = px(0.);
        }
        let parts = match wrap {
            Some(wrap) if cut && width - hang > wrap => cut_word(items, word, wrap),
            _ => vec![word],
        };
        for (ix, part) in parts.into_iter().enumerate() {
            if ix > 0 {
                lines.push(Line::default());
                x = px(0.);
            }
            let (_, hang) = measure(items, &part);
            let line = lines.last_mut().unwrap();
            for (piece, range) in part {
                let item = &items[piece];
                if range.start == 0 {
                    x += item.lead;
                }
                line.frags.push(Frag {
                    piece,
                    range: range.clone(),
                    x,
                });
                x += item.width(&range);
                if range.end == item.text.len() {
                    x += item.trail;
                }
            }
            line.width = x - hang;
        }
    }
    for _ in 0..trailing_breaks {
        lines.push(Line::default());
    }
    lines
}

/// A word's width with chip edges, and the width of its trailing spaces,
/// which may hang past the line end.
fn measure(items: &[Item], word: &Word) -> (Pixels, Pixels) {
    let mut width = px(0.);
    for (piece, range) in word {
        let item = &items[*piece];
        if range.start == 0 {
            width += item.lead;
        }
        width += item.width(range);
        if range.end == item.text.len() {
            width += item.trail;
        }
    }
    let hang = word.last().map_or(px(0.), |(piece, range)| {
        let item = &items[*piece];
        // Spaces inside a chip are part of its box.
        if item.trail > px(0.) && range.end == item.text.len() {
            return px(0.);
        }
        let text = &item.text[range.clone()];
        let spaces = text.len() - text.trim_end_matches(' ').len();
        item.width(&(range.end - spaces..range.end))
    });
    (width, hang)
}

/// Splits items into words, each ending at a break opportunity: after
/// spaces, after a hyphen between letters or digits, at a line break, and
/// before and after emoji.
fn words(items: &[Item]) -> Vec<Word> {
    let mut words = Vec::new();
    let mut word = Word::new();
    for (ix, item) in items.iter().enumerate() {
        let emoji = item.text.chars().next().is_some_and(is_emoji);
        if (item.breaks > 0 || emoji) && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        let mut start = 0;
        for end in break_offsets(item.text) {
            word.push((ix, start..end));
            if end < item.text.len() || item.text.ends_with(' ') || emoji {
                words.push(std::mem::take(&mut word));
            }
            start = end;
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Byte offsets in `text` after which a line may break, ending with the
/// text's length.
fn break_offsets(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut prev = None;
    let mut chars = text.char_indices().peekable();
    while let Some((ix, c)) = chars.next() {
        let next = chars.peek().map(|&(_, n)| n);
        let opportunity = match c {
            ' ' => next.is_some_and(|n| n != ' '),
            '-' => {
                prev.is_some_and(char::is_alphanumeric) && next.is_some_and(char::is_alphanumeric)
            }
            _ => false,
        };
        if opportunity {
            out.push(ix + c.len_utf8());
        }
        prev = Some(c);
    }
    out.push(text.len());
    out
}

/// Cuts a word too wide for a line into parts that fit, between
/// characters.
fn cut_word(items: &[Item], word: Word, wrap: Pixels) -> Vec<Word> {
    let mut parts = vec![Word::new()];
    let mut x = px(0.);
    for (piece, range) in word {
        let item = &items[piece];
        if range.start == 0 {
            x += item.lead;
        }
        let mut start = range.start;
        for (offset, c) in item.text[range.clone()].char_indices() {
            let at = range.start + offset;
            let end = at + c.len_utf8();
            let mut width = item.width(&(at..end));
            if end == item.text.len() {
                width += item.trail;
            }
            // Spaces hang past the line end instead of starting a line.
            if c != ' ' && x + width > wrap && x > px(0.) {
                if at > start {
                    parts.last_mut().unwrap().push((piece, start..at));
                }
                parts.push(Word::new());
                start = at;
                // A chip's lead moves with its first character.
                x = if at == 0 { item.lead } else { px(0.) };
            }
            x += width;
        }
        if start < range.end {
            parts.last_mut().unwrap().push((piece, start..range.end));
        }
    }
    parts.retain(|part| !part.is_empty());
    parts
}

/// Pictographic characters, which render as emoji and lines may break
/// around.
pub fn is_emoji(c: char) -> bool {
    matches!(
        c as u32,
        0x1F000..=0x1FAFF | 0x2300..=0x23FF | 0x2600..=0x27BF | 0x2B00..=0x2BFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext, Context, Entity, ParentElement, Render, Styled};

    struct Tracked {
        state: Entity<crate::selectable::TextSelection>,
    }

    impl Render for Tracked {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let paragraph = InlineText::new(vec![Segment {
                text: "One two three".into(),
                ..Default::default()
            }])
            .selectable(Some(crate::selectable::Select {
                state: self.state.clone(),
                key: (0, 1),
                color: Hsla::default(),
                registry: None,
            }));
            crate::selectable::area(&self.state, cx)
                .w(px(400.))
                .child(paragraph)
        }
    }

    #[gpui::test]
    fn tracked_ranges_are_placed_where_their_text_is(cx: &mut gpui::TestAppContext) {
        use crate::selectable::{Pos, TextSelection};
        let (root, cx) = cx.add_window_view(|_, cx| Tracked {
            state: cx.new(TextSelection::new),
        });
        let state = root.read_with(cx, |root, _| root.state.clone());
        let at = |offset| Pos {
            key: (0, 1),
            offset,
        };
        cx.update(|_, cx| {
            state.update(cx, |state, cx| {
                // "two", and a range in no paragraph drawn here.
                let ranges = vec![(7, at(4), at(7)), (9, at(13), at(13))];
                state.set_tracked(ranges, Hsla::default(), Hsla::default(), cx)
            })
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            let two = state.tracked_rects(7);
            assert_eq!(two.len(), 1);
            assert!(two[0].size.width > px(0.) && two[0].size.height > px(0.));
            assert!(two[0].left() > px(0.), "after \"One \"");
            assert!(state.tracked_rects(9).is_empty());
        });
        // A click on it reports it; one that selects or lands elsewhere
        // doesn't.
        let clicked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let clicked = clicked.clone();
            cx.subscribe(
                &state,
                move |_, event: &crate::selectable::TrackedClicked, _| {
                    clicked.borrow_mut().push(event.0)
                },
            )
            .detach();
        });
        let two = state.read_with(cx, |state, _| state.tracked_rects(7)[0]);
        cx.simulate_click(two.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(*clicked.borrow(), [7]);
        cx.simulate_click(
            point(two.left() - px(20.), two.center().y),
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        assert_eq!(*clicked.borrow(), [7]);
    }

    #[test]
    fn collects_offscreen_paragraph_text_without_layout() {
        let registry = crate::selectable::TextRegistry::default();
        let paragraph = InlineText::new(vec![
            Segment {
                text: "Hello ".into(),
                ..Default::default()
            },
            Segment {
                text: "世界".into(),
                ..Default::default()
            },
        ]);
        paragraph.collect_text(&registry, (0, 1));
        InlineText::new(vec![Segment {
            text: "last paragraph".into(),
            ..Default::default()
        }])
        .collect_text(&registry, (0, 200));
        assert_eq!(registry.borrow()[&(0, 1)].as_ref(), "Hello 世界");
        assert_eq!(registry.borrow()[&(0, 200)].as_ref(), "last paragraph");
        assert!(paragraph.laid.borrow().is_none());
    }

    /// Text with every byte one pixel wide.
    fn item(text: &str) -> Item<'_> {
        Item {
            text,
            breaks: 0,
            lead: px(0.),
            trail: px(0.),
            x: Box::new(|ix| px(ix as f32)),
        }
    }

    fn texts(items: &[Item], lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.frags
                    .iter()
                    .map(|f| &items[f.piece].text[f.range.clone()])
                    .collect()
            })
            .collect()
    }

    #[test]
    fn wraps_after_spaces_and_hyphens() {
        let items = [item("one two three-four five")];
        let lines = layout_lines(&items, 0, Some(px(9.)), true);
        assert_eq!(texts(&items, &lines), ["one two ", "three-", "four five"]);
        // The trailing space hangs past the line end.
        assert_eq!(lines[0].width, px(7.));
    }

    #[test]
    fn words_span_segments() {
        let items = [item("aa b"), item("cc"), item("d ee")];
        let lines = layout_lines(&items, 0, Some(px(6.)), true);
        assert_eq!(texts(&items, &lines), ["aa ", "bccd ", "ee"]);
    }

    #[test]
    fn breaks_around_emoji() {
        let items = [item("ab"), item("🎉"), item("cd")];
        let lines = layout_lines(&items, 0, Some(px(5.)), true);
        assert_eq!(texts(&items, &lines), ["ab", "🎉", "cd"]);
    }

    #[test]
    fn line_breaks_leave_empty_lines() {
        let mut second = item("b");
        second.breaks = 2;
        let items = [item("a"), second];
        let lines = layout_lines(&items, 1, Some(px(10.)), true);
        assert_eq!(texts(&items, &lines), ["a", "", "b", ""]);
    }

    #[test]
    fn cuts_overlong_words_only_to_a_definite_width() {
        let items = [item("ab abcdefgh")];
        let lines = layout_lines(&items, 0, Some(px(3.)), true);
        assert_eq!(texts(&items, &lines), ["ab ", "abc", "def", "gh"]);
        let lines = layout_lines(&items, 0, Some(px(0.)), false);
        assert_eq!(texts(&items, &lines), ["ab ", "abcdefgh"]);
        let lines = layout_lines(&items, 0, None, false);
        assert_eq!(texts(&items, &lines), ["ab abcdefgh"]);
        // A cut word's trailing space hangs.
        let items = [item("abcdef gh")];
        let lines = layout_lines(&items, 0, Some(px(3.)), true);
        assert_eq!(texts(&items, &lines), ["abc", "def ", "gh"]);
    }

    #[test]
    fn chip_edges_take_space() {
        let mut chip = item("code");
        chip.lead = px(2.);
        chip.trail = px(2.);
        let items = [item("ab "), chip];
        let lines = layout_lines(&items, 0, Some(px(9.)), true);
        assert_eq!(texts(&items, &lines), ["ab ", "code"]);
        assert_eq!(lines[1].frags[0].x, px(2.));
        assert_eq!(lines[1].width, px(8.));
        // Cut to fit, the chip's edges count on its first and last line.
        let mut chip = item("code");
        chip.lead = px(2.);
        chip.trail = px(2.);
        let items = [chip];
        let lines = layout_lines(&items, 0, Some(px(6.)), true);
        assert_eq!(texts(&items, &lines), ["cod", "e"]);
    }
}
