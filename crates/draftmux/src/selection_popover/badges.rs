//! The badges of parked requests in the left margin of the editor's and
//! the preview's panes: a spinner while a request's call runs, a dot once
//! its options wait, "!" when it failed. They fade in when a request parks
//! and out where they were when it leaves.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use editor::{Editor, TrackedId};
use gpui::{
    Animation, AnimationExt, AnyElement, App, Bounds, Div, ElementId, Entity, Focusable, Pixels,
    Window, div, ease_out_quint, point, prelude::*, px,
};

use super::SelectionPopover;
use super::state::Mode;
use draftmux_ui::selectable::TextSelection;
use draftmux_ui::theme::{self, Palette};

/// A request's badge in the editor's left margin.
pub(super) const BADGE_SIZE: Pixels = px(16.);
pub(super) const BADGE_INSET: Pixels = px(4.);
/// How long a badge takes to fade in when its request parks, and out when
/// it leaves.
const BADGE_FADE: Duration = Duration::from_millis(150);

/// How a request's badge shows its call.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Status {
    Running,
    Ready,
    Failed,
}

impl Status {
    fn of(mode: &Mode) -> Self {
        match mode {
            Mode::Running { .. } => Self::Running,
            Mode::Error(_) => Self::Failed,
            _ => Self::Ready,
        }
    }
}

/// The badges of the parked requests that show in the editor's pane, or
/// with `preview` the preview's, in its left margin beside each passage's
/// first row that another badge hasn't taken. The request the popover shows
/// has none: the popover tells how it's doing. A click reopens a request's
/// options.
pub(super) fn badges(this: &Entity<SelectionPopover>, preview: bool, cx: &App) -> Badges {
    let popover = this.read(cx);
    let palette = *theme::palette(cx);
    // Badges whose request left since they were drawn fade out where they
    // were.
    let fading = {
        let mut trail = popover.trail.borrow_mut();
        let now = Instant::now();
        let parked: Vec<_> = popover
            .state
            .parked()
            .iter()
            .filter_map(|open| open.passage)
            .collect();
        let gone: Vec<_> = trail
            .placed
            .keys()
            .filter(|id| !parked.contains(id))
            .copied()
            .collect();
        for id in gone {
            if let Some((origin, pane, status)) = trail.placed.remove(&id) {
                trail.leaving.push((origin, pane, status, now));
            }
        }
        trail
            .leaving
            .retain(|(.., started)| now.duration_since(*started) < BADGE_FADE);
        trail
            .leaving
            .iter()
            .filter(|(_, pane, ..)| *pane == preview)
            .map(|&(origin, _, status, started)| {
                let delta = now.duration_since(started).as_secs_f32() / BADGE_FADE.as_secs_f32();
                let badge = badge_frame()
                    .opacity(1. - ease_out_quint()(delta.min(1.)))
                    .child(badge_status(status, &palette));
                (origin, badge.into_any_element())
            })
            .collect()
    };
    let panes = popover.panes_shown.get();
    let items = popover
        .state
        .parked()
        .iter()
        .enumerate()
        .filter(|(_, open)| open.shows_in_preview(panes) == preview)
        .filter_map(|(index, open)| {
            let id = open.passage?;
            let status = Status::of(&open.mode);
            let badge = badge_frame()
                .id(("request-badge", index))
                .occlude()
                .hover(|style| style.bg(palette.hover))
                .child(badge_status(status, &palette))
                .on_mouse_down(gpui::MouseButton::Left, {
                    let this = this.clone();
                    // The pane takes the keys, as a click in it would, so
                    // the popover's keys reach the options.
                    let pane = if preview {
                        popover.preview.focus_handle(cx)
                    } else {
                        popover.editor.focus_handle(cx)
                    };
                    move |_, window, cx| {
                        cx.stop_propagation();
                        window.focus(&pane, cx);
                        this.update(cx, |this, cx| this.engage(id, cx));
                    }
                })
                // Keyed by the request, so it fades in once when it parks.
                .with_animation(
                    ("request-badge-in", u64::from(id)),
                    Animation::new(BADGE_FADE).with_easing(ease_out_quint()),
                    |badge, delta| badge.opacity(delta),
                );
            Some((id, status, badge.into_any_element()))
        })
        .collect();
    let text = if preview {
        Passages::Preview(popover.preview.clone())
    } else {
        Passages::Editor(popover.editor.clone())
    };
    Badges {
        text,
        preview,
        trail: popover.trail.clone(),
        items,
        fading,
        shown: Vec::new(),
    }
}

/// The box a badge's status sits in.
fn badge_frame() -> Div {
    div()
        .size(BADGE_SIZE)
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.))
}

/// A spinner while the call runs, a dot once the options wait, "!" when it
/// failed.
fn badge_status(status: Status, palette: &Palette) -> AnyElement {
    match status {
        Status::Running => draftmux_ui::activity::spinner(palette).into_any_element(),
        Status::Ready => div()
            .size(px(6.))
            .rounded_full()
            .bg(palette.accent)
            .into_any_element(),
        Status::Failed => div()
            .text_size(px(11.))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(palette.tool_error)
            .child("!")
            .into_any_element(),
    }
}

/// Where the badges were last drawn, and those fading out.
#[derive(Default)]
pub(super) struct BadgeTrail {
    /// Each drawn badge's origin, whether in the preview, and its status.
    pub(super) placed: HashMap<TrackedId, (gpui::Point<Pixels>, bool, Status)>,
    /// Badges whose request is gone, where they were, from when.
    pub(super) leaving: Vec<(gpui::Point<Pixels>, bool, Status, Instant)>,
}

/// What lays out the passages that badges go beside.
enum Passages {
    Editor(Entity<Editor>),
    Preview(Entity<TextSelection>),
}

impl Passages {
    /// Window-space rows of the passage `id`, as laid out this frame.
    fn rows(&self, id: TrackedId, cx: &App) -> Vec<Bounds<Pixels>> {
        match self {
            Self::Editor(editor) => editor.read(cx).tracked_bounds(id),
            Self::Preview(preview) => preview.read(cx).tracked_rects(id.into()),
        }
    }
}

/// Elements placed beside tracked passages in the left margin of the pane
/// it fills, the editor's or the preview's. Each badge is laid out and
/// placed in prepaint, after the text before it was laid out, and hidden
/// while its row isn't all in view.
pub(super) struct Badges {
    text: Passages,
    /// In the preview's pane rather than the editor's.
    preview: bool,
    trail: Rc<RefCell<BadgeTrail>>,
    items: Vec<(TrackedId, Status, AnyElement)>,
    /// Badges fading out, at their window-space origins.
    fading: Vec<(gpui::Point<Pixels>, AnyElement)>,
    /// Which of `items` were placed.
    shown: Vec<bool>,
}

impl IntoElement for Badges {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl Element for Badges {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (gpui::LayoutId, ()) {
        let style = gpui::Style {
            position: gpui::Position::Absolute,
            inset: gpui::Edges {
                top: px(0.).into(),
                left: px(0.).into(),
                ..Default::default()
            },
            size: gpui::Size {
                width: gpui::relative(1.).into(),
                height: gpui::relative(1.).into(),
            },
            ..Default::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let bounds = Some(bounds);
        let rows: Vec<_> = self
            .items
            .iter()
            .map(|(id, ..)| self.text.rows(*id, cx))
            .collect();
        let mut taken: Vec<Pixels> = Vec::new();
        self.shown = Vec::new();
        let mut trail = self.trail.borrow_mut();
        for ((id, status, badge), rows) in self.items.iter_mut().zip(rows) {
            let row = rows
                .iter()
                .find(|row| !taken.contains(&row.top()))
                .or(rows.first());
            let place = row.zip(bounds).filter(|(row, bounds)| {
                row.top() >= bounds.top() && row.bottom() <= bounds.bottom()
            });
            self.shown.push(place.is_some());
            let Some((row, bounds)) = place else {
                // Out of view, it leaves without a trace.
                trail.placed.remove(id);
                continue;
            };
            taken.push(row.top());
            badge.layout_as_root(gpui::AvailableSpace::min_size(), window, cx);
            let origin = point(
                bounds.left() + BADGE_INSET,
                row.top() + (row.size.height - BADGE_SIZE) / 2.,
            );
            let origin = origin.map(|v| v.round());
            badge.prepaint_at(origin, window, cx);
            trail.placed.insert(*id, (origin, self.preview, *status));
        }
        for (origin, badge) in &mut self.fading {
            badge.layout_as_root(gpui::AvailableSpace::min_size(), window, cx);
            badge.prepaint_at(*origin, window, cx);
        }
        if !self.fading.is_empty() {
            window.request_animation_frame();
        }
    }

    fn paint(
        &mut self,
        _: Option<&gpui::GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        for ((.., badge), shown) in self.items.iter_mut().zip(&self.shown) {
            if *shown {
                badge.paint(window, cx);
            }
        }
        for (_, badge) in &mut self.fading {
            badge.paint(window, cx);
        }
    }
}
