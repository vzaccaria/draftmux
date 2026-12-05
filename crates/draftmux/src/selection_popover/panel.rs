//! The popup panel the popover shows in: where it goes, opening, resizing,
//! moving and closing it to match the popover after each frame of the main
//! window, the content's measured size, options staged until the panel is
//! their size, focus between it and the main window, and hiding it while
//! the app is inactive.

use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, App, Bounds, Context, Entity, Focusable, Pixels, Size, Subscription, Window,
    WindowBounds, WindowHandle, WindowKind, WindowOptions, canvas, div, point,
    popup::{
        PopupAnchor, PopupConstraintAdjustment, PopupGravity, PopupNotSupportedError, PopupOptions,
    },
    prelude::*,
    px,
};

use super::state::Mode;
use super::{PADDING, RESULTS_WIDTH, SelectionPopover, view};
use crate::app_settings::AppSettings;
use draftmux_ui::theme;

/// Between the selection and the popover.
const GAP: Pixels = px(6.);
/// Between the popover and the edges of the editor pane.
const MARGIN: Pixels = px(8.);
/// How long staged options wait for the panel to take their size before
/// they show anyway.
const STAGE_TIMEOUT: Duration = Duration::from_millis(250);

pub(super) struct Panel {
    handle: WindowHandle<PopoverPanel>,
    bounds: Bounds<Pixels>,
    /// The edge a resize keeps in place.
    pinned: Edge,
    /// The edge that faces the selection.
    side: Edge,
    /// The window, where the platform resizes it in place of gpui.
    native: Option<Rc<crate::platform::NativeWindow>>,
    /// Hides the popover when the panel, key after a click on it, loses
    /// focus to another app.
    _activation: Subscription,
}

/// A horizontal edge of the panel.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Edge {
    Top,
    Bottom,
}

impl Edge {
    /// The left corner of `bounds` on this edge.
    fn corner(self, bounds: Bounds<Pixels>) -> gpui::Point<Pixels> {
        match self {
            Edge::Top => bounds.origin,
            Edge::Bottom => bounds.bottom_left(),
        }
    }
}

impl SelectionPopover {
    pub(super) fn close_panel(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.panel.take() {
            // Deferred, since the panel's own events close it, and a window
            // can't be updated while it handles one.
            cx.defer(move |cx| {
                panel
                    .handle
                    .update(cx, |_, window, _| window.remove_window())
                    .ok();
            });
        }
    }

    /// A window lost focus: hide the popover if the focus left the app.
    /// Clicking the panel moves focus from the main window to the panel and
    /// back without the app losing it; checking either window's focus while
    /// that settles would catch both inactive and hide the popover under
    /// the click.
    ///
    /// Only the panel closes. The popover stays open, with its options or
    /// running call, until the user picks an option or dismisses it.
    pub(super) fn hide_unless_app_active(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            this.update(cx, |this, cx| {
                if !crate::platform::app_active(cx) {
                    this.hide(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Closes the panel and keeps it closed until [`Self::unhide`].
    fn hide(&mut self, cx: &mut Context<Self>) {
        if self.state.open().is_some() && !self.hidden {
            self.hidden = true;
            // Closed now: a main window covered by another app may not draw
            // to reconcile until it's shown again.
            self.close_panel(cx);
        }
    }

    /// The main window is active again: show the hidden popover.
    pub(super) fn unhide(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.hidden) {
            self.schedule_reconcile(cx);
        }
    }

    /// The state changed: redraw and place the panel to match.
    pub(super) fn changed(&mut self, cx: &mut Context<Self>) {
        self.content_size = None;
        self.redraw(cx);
        self.schedule_reconcile(cx);
    }

    /// Repaints the panel without changing its size.
    pub(super) fn redraw(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        if let Some(panel) = &self.panel {
            panel
                .handle
                .update(cx, |_, window, _| window.refresh())
                .ok();
        }
    }

    /// Makes the panel key with the comment field focused, if it's shown.
    /// The main window keeps the editor focused, so the selection stays
    /// painted.
    pub(super) fn focus_comment(&self, cx: &mut Context<Self>) {
        let (Some(panel), Some(comment)) = (&self.panel, self.comment_field()) else {
            return;
        };
        let (handle, focus) = (panel.handle, comment.focus_handle(cx));
        cx.defer(move |cx| {
            handle
                .update(cx, |_, window, cx| {
                    window.activate_window();
                    window.focus(&focus, cx);
                })
                .ok();
        });
    }

    pub(super) fn focus_main(&self, cx: &mut Context<Self>) {
        let main = self.main;
        cx.defer(move |cx| {
            main.update(cx, |_, window, _| window.activate_window())
                .ok();
        });
    }

    pub(super) fn schedule_reconcile(&mut self, cx: &mut Context<Self>) {
        if self.reconcile_scheduled
            || (self.state.open().is_none() && self.panel.is_none() && !self.opening)
        {
            return;
        }
        self.reconcile_scheduled = true;
        // The editor pane's wrapper reconciles after the main window's next
        // draw, when the editor's layout and the selection's bounds are
        // current (see `wrap`).
        let main = self.main;
        cx.defer(move |cx| {
            main.update(cx, |_, window, _| window.refresh()).ok();
        });
    }

    /// Opens, resizes, reopens or closes the panel to show the current state
    /// above the selection.
    pub(super) fn reconcile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reconcile_scheduled = false;
        // Wait for the content's size rather than show a guess and correct
        // it, which reopens the panel wherever it moves.
        if self.opening || (self.state.open().is_some() && self.content_size.is_none()) {
            return;
        }
        let target = self.placement(window, cx);
        match (&mut self.panel, target) {
            (None, None) => {}
            (Some(panel), Some((bounds, _))) if panel.bounds == bounds => {}
            // Where the platform moves the panel, it goes anywhere in
            // place: reopening it would show both panels for a moment,
            // since gpui closes a window later.
            (Some(panel), Some((bounds, side))) if panel.native.is_some() => {
                let from = std::mem::replace(&mut panel.bounds, bounds);
                panel.side = side;
                panel.pinned = side;
                let native = panel.native.clone().expect("checked above");
                let handle = panel.handle;
                // Drawing the panel at its new size needs the app, so the
                // move waits for this update to end.
                cx.spawn(async move |this, cx| {
                    let current = this
                        .read_with(cx, |this, _| {
                            this.panel
                                .as_ref()
                                .is_some_and(|panel| panel.handle == handle)
                        })
                        .unwrap_or(false);
                    if current {
                        crate::platform::move_popup(&native, from, bounds, side == Edge::Top);
                    }
                })
                .detach();
            }
            (Some(panel), Some((bounds, _)))
                if panel.pinned.corner(panel.bounds) == panel.pinned.corner(bounds) =>
            {
                panel.bounds = bounds;
                panel
                    .handle
                    .update(cx, |_, window, _| window.resize(bounds.size))
                    .ok();
            }
            (_, target) => {
                self.close_panel(cx);
                if let Some((bounds, side)) = target {
                    self.open_panel(bounds, side, window, cx);
                }
            }
        }
    }

    /// Where the panel goes, in screen coordinates (see [`place`]). `None`
    /// when the popover is hidden or the selection is scrolled away.
    fn placement(&self, window: &Window, cx: &App) -> Option<(Bounds<Pixels>, Edge)> {
        if self.hidden {
            return None;
        }
        let open = self.state.open()?;
        let reopened = open.passage.filter(|_| open.reopened);
        let (pane, rows) = if self.in_preview(cx) {
            let preview = self.preview.read(cx);
            let rows = match reopened {
                Some(id) => preview.tracked_rects(id.into()),
                None => preview.selection_rects().to_vec(),
            };
            (self.preview_pane.get()?, rows)
        } else if let Some(id) = reopened {
            (self.pane.get()?, self.editor.read(cx).tracked_bounds(id))
        } else if open.range.is_empty() {
            let caret = self.editor.read(cx).caret_bounds();
            (self.pane.get()?, caret.into_iter().collect())
        } else {
            (self.pane.get()?, self.editor.read(cx).selection_bounds())
        };
        let side = self.panel.as_ref().map(|panel| panel.side);
        let (bounds, side) = place(
            &rows,
            pane,
            self.content_size?,
            self.options_height(cx),
            side,
        )?;
        let origin = window.bounds().origin + bounds.origin;
        Some((Bounds::new(origin.map(|v| v.round()), bounds.size), side))
    }

    /// While options are coming in or shown, the height the list is
    /// expected to reach: each of the options the actions ask for about as
    /// long as the selection.
    fn options_height(&self, cx: &App) -> Option<Pixels> {
        let open = self.state.open()?;
        if !matches!(open.mode, Mode::Running { .. } | Mode::Results(_)) {
            return None;
        }
        let count = AppSettings::global(cx)
            .read(cx)
            .settings
            .alternatives()
            .max(1);
        let chars = open
            .text
            .get(open.range.clone())
            .map_or(0, |text| text.chars().count());
        // A row's text is the list's width less the padding, the number
        // and the gaps, at about this many points per character.
        let width = RESULTS_WIDTH - PADDING * 2. - px(8.) * 3. - px(10.);
        let per_line = (width.as_f32() / 6.5).floor().max(1.) as usize;
        let lines = chars.div_ceil(per_line).clamp(1, 8);
        let row = px(7.) * 2. + px(19.) * lines as f32;
        let rows = row * count as f32 + px(2.) * (count - 1) as f32;
        // The footer and the panel's padding.
        Some(rows + px(32.) + PADDING * 2.)
    }

    /// Opens the panel at `bounds`, pinned at the `side` edge where the
    /// platform can anchor it there.
    fn open_panel(
        &mut self,
        bounds: Bounds<Pixels>,
        side: Edge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let display_id = window.display(cx).map(|display| display.id());
        let options = move |kind| WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            focus: false,
            show: true,
            kind,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            display_id,
            window_background: crate::platform::popup_background(),
            ..Default::default()
        };
        // Growing away from the selection from the corner on the `side`
        // edge, so a resize keeps that edge in place.
        let anchored = WindowKind::AnchoredPopup(PopupOptions {
            parent: window.window_handle(),
            anchor_rect: Bounds::new(
                side.corner(bounds) - window.bounds().origin,
                gpui::size(px(1.), px(1.)),
            ),
            anchor: PopupAnchor::TopLeft,
            gravity: match side {
                Edge::Top => PopupGravity::BottomRight,
                Edge::Bottom => PopupGravity::TopRight,
            },
            constraint_adjustment: PopupConstraintAdjustment::SLIDE_X
                | PopupConstraintAdjustment::SLIDE_Y,
            offset: point(px(0.), px(0.)),
            grab: false,
        });
        self.opening = true;
        let popover = cx.entity();
        // The panel renders this entity as it opens, so it opens after the
        // current update.
        cx.defer(move |cx| {
            let mut activation = None;
            let mut native = None;
            let mut open = |kind, cx: &mut App| {
                cx.open_window(options(kind), |window, cx| {
                    // The comment field makes the panel key.
                    crate::platform::keep_inactive_appearance(window);
                    // The panel grows away from the selection.
                    native = crate::platform::prepare_popup(window, side == Edge::Top);
                    activation = Some(popover.update(cx, |_, cx| {
                        cx.observe_window_activation(window, |this, window, cx| {
                            if !window.is_window_active() {
                                this.hide_unless_app_active(cx);
                            }
                        })
                    }));
                    cx.new(|_| PopoverPanel {
                        popover: popover.clone(),
                    })
                })
            };
            let opened = match open(anchored, cx) {
                // gpui resizes a `PopUp` keeping its bottom edge; the
                // platform's resize keeps either.
                Err(err) if err.is::<PopupNotSupportedError>() => {
                    open(WindowKind::PopUp, cx).map(|handle| {
                        let pinned = if native.is_some() { side } else { Edge::Bottom };
                        (handle, pinned)
                    })
                }
                opened => opened.map(|handle| (handle, side)),
            };
            popover.update(cx, |this, cx| {
                this.opening = false;
                match opened {
                    Ok((handle, pinned)) => {
                        this.panel = Some(Panel {
                            handle,
                            bounds,
                            pinned,
                            side,
                            native: native.map(Rc::new),
                            _activation: activation.expect("set when the window opens"),
                        });
                        // Dismissed or hidden while it opened.
                        if this.state.open().is_none() || this.hidden {
                            return this.close_panel(cx);
                        }
                        // Reopened elsewhere while the comment field shows.
                        this.focus_comment(cx);
                        // The state may have changed while it opened.
                        this.schedule_reconcile(cx);
                    }
                    Err(err) => {
                        eprintln!("draftmux: couldn't open the selection popover: {err:#}");
                        let outcome = this.state.close();
                        this.carry_out(outcome, cx);
                    }
                }
            });
        });
    }

    /// Options were staged for the panel's size, the results when `done`:
    /// the panel measures them, and if it never takes their size they show
    /// after [`STAGE_TIMEOUT`].
    pub(super) fn staged(&mut self, done: bool, cx: &mut Context<Self>) {
        self.staged_size = None;
        self.redraw(cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(STAGE_TIMEOUT).await;
            this.update(cx, |this, cx| {
                if this
                    .state
                    .staged()
                    .is_some_and(|staged| staged.done == done)
                {
                    this.unstage(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// The staged options' measured size, while there are any.
    fn staged_size(&self) -> Option<Size<Pixels>> {
        self.state.staged().and(self.staged_size)
    }

    /// Shows the staged options; the panel has their size, or stopped
    /// waiting for it.
    fn unstage(&mut self, cx: &mut Context<Self>) {
        let size = self.staged_size();
        let Some(outcome) = self.state.unstage() else {
            return;
        };
        self.carry_out(outcome, cx);
        // The panel is already their size; skip measuring them again.
        if size.is_some() && self.content_size.is_none() {
            self.content_size = size;
        }
    }

    /// Called by the panel with the staged options' size. The panel takes
    /// it, and shows them in its first frame at that size.
    fn measured_staged(&mut self, measured: Size<Pixels>, cx: &mut Context<Self>) {
        let measured = measured.map(|v| v.ceil());
        if self.state.staged().is_none() || self.staged_size == Some(measured) {
            return;
        }
        self.staged_size = Some(measured);
        if self.content_size == Some(measured) {
            // Drawing them needs no resize.
            let this = cx.entity();
            cx.defer(move |cx| this.update(cx, |this, cx| this.unstage(cx)));
        } else {
            self.content_size = Some(measured);
            self.schedule_reconcile(cx);
        }
    }

    /// Called by the panel before it draws, at `size`: the staged options
    /// show once it is their size.
    fn panel_sized(&mut self, size: Size<Pixels>, cx: &mut Context<Self>) {
        if self.staged_size() == Some(size.map(|v| v.ceil())) {
            self.unstage(cx);
        }
    }

    /// The staged options laid out as they will show, for measuring.
    fn staged_content(&self, cx: &App) -> Option<AnyElement> {
        let open = self.state.open()?;
        let staged = open.staged.as_ref()?;
        let Mode::Running { label, .. } = &open.mode else {
            return None;
        };
        Some(view::previews(label, &staged.options, self.target(), cx))
    }

    /// Called by the panel after layout with the content's natural size.
    fn measured(&mut self, measured: Size<Pixels>, cx: &mut Context<Self>) {
        // The staged options' size is the one the panel is taking.
        if self.staged_size().is_some() {
            return;
        }
        let measured = measured.map(|v| v.ceil());
        if self.content_size != Some(measured) {
            self.content_size = Some(measured);
            self.schedule_reconcile(cx);
        }
    }
}

/// Where a panel of `size` goes beside `rows`, the selection's rows in
/// `pane`, both relative to the main window: above the first row in view,
/// or below the last when there's no room above, with the edge that faces
/// the selection. `options` is the height options are expected to reach
/// while they come in or show, and `side` the edge the panel faces now, if
/// it's open. `None` when no row is in view.
fn place(
    rows: &[Bounds<Pixels>],
    pane: Bounds<Pixels>,
    size: Size<Pixels>,
    options: Option<Pixels>,
    side: Option<Edge>,
) -> Option<(Bounds<Pixels>, Edge)> {
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| row.bottom() > pane.top() && row.top() < pane.bottom())
        .collect();
    let (first, last) = (rows.first()?, rows.last()?);

    // The options grow as they come in, so their side is chosen for the
    // height they're expected to reach, and once below the selection they
    // stay there rather than jump back.
    let needed = options.map_or(size.height, |options| options.max(size.height));
    // The comment field, already above, may grow past the pane's top up to
    // the window's, so typing a newline in it doesn't flip it.
    let top = if options.is_none() && side == Some(Edge::Bottom) {
        px(0.)
    } else {
        pane.top()
    };
    let stays_below = options.is_some() && side == Some(Edge::Top);
    let (y, side) = if !stays_below && first.top() - GAP - needed >= top + MARGIN {
        (first.top() - GAP - size.height, Edge::Bottom)
    } else {
        (last.bottom() + GAP, Edge::Top)
    };
    let max_x = (pane.right() - size.width - MARGIN).max(pane.left() + MARGIN);
    let x = (first.left() - px(6.)).clamp(pane.left() + MARGIN, max_x);
    Some((Bounds::new(point(x, y), size), side))
}

/// The root view of the popup panel; renders [`SelectionPopover`]'s state.
pub(super) struct PopoverPanel {
    popover: Entity<SelectionPopover>,
}

impl Render for PopoverPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let popover = self.popover.clone();
        let size = window.viewport_size();
        popover.update(cx, |popover, cx| popover.panel_sized(size, cx));
        let content = popover.read(cx).content(&popover, cx);
        if popover.read(cx).fade_in().is_some() {
            window.request_animation_frame();
        }
        let staged = popover.read(cx).staged_content(cx).map(|staged| {
            let mut copy = measured(staged, {
                let popover = popover.clone();
                move |size, cx| popover.update(cx, |this, cx| this.measured_staged(size, cx))
            });
            copy.style().visibility = Some(gpui::Visibility::Hidden);
            copy
        });
        let palette = theme::palette(cx);
        let (background, text) = (crate::platform::menu_color(palette), palette.text);
        div()
            .size_full()
            .bg(background)
            .text_color(text)
            .text_size(px(13.))
            .font_family(editor::platform::ui_font())
            // A click makes the panel key; give the keyboard back to the
            // editor, unless the comment field has it.
            .on_mouse_up(gpui::MouseButton::Left, {
                let popover = popover.clone();
                move |_, _, cx| {
                    popover.update(cx, |this, cx| {
                        if !this.state.commenting() {
                            this.focus_main(cx);
                        }
                    })
                }
            })
            .child(measured_content(popover, content))
            .children(staged)
    }
}

/// `content` laid out at its natural size, then measured to size the
/// panel.
pub(super) fn measured_content(
    popover: Entity<SelectionPopover>,
    content: AnyElement,
) -> gpui::Div {
    measured(content, move |size, cx| {
        popover.update(cx, |this, cx| this.measured(size, cx))
    })
}

/// `content` laid out at its natural size, which goes to `report`.
fn measured(content: AnyElement, report: impl Fn(Size<Pixels>, &mut App) + 'static) -> gpui::Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .p(PADDING)
        .child(content)
        .child(
            canvas(
                move |bounds, _, cx| report(bounds.size, cx),
                |_, _, _, _| {},
            )
            .absolute()
            .size_full(),
        )
}

#[cfg(test)]
mod tests {
    use gpui::{Bounds, point, px, size};

    use super::{Edge, place};

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<gpui::Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    const PANE: (f32, f32, f32, f32) = (0., 40., 600., 400.);

    fn pane() -> Bounds<gpui::Pixels> {
        let (x, y, w, h) = PANE;
        rect(x, y, w, h)
    }

    #[test]
    fn the_panel_goes_above_the_selection_or_below_without_room() {
        let size = size(px(200.), px(30.));
        let rows = [rect(100., 200., 300., 20.), rect(20., 220., 300., 20.)];
        let (bounds, side) = place(&rows, pane(), size, None, None).unwrap();
        assert_eq!(side, Edge::Bottom);
        assert_eq!(bounds.origin, point(px(94.), px(200. - 6. - 30.)));
        // Near the pane's top, below its last row.
        let rows = [rect(100., 60., 300., 20.), rect(20., 80., 300., 20.)];
        let (bounds, side) = place(&rows, pane(), size, None, None).unwrap();
        assert_eq!(side, Edge::Top);
        assert_eq!(bounds.origin.y, px(106.));
        // Rows out of the pane don't count; none in view, no panel.
        let rows = [rect(100., 10., 300., 20.), rect(100., 200., 300., 20.)];
        let (bounds, _) = place(&rows, pane(), size, None, None).unwrap();
        assert_eq!(bounds.origin.y, px(164.));
        assert!(place(&rows[..1], pane(), size, None, None).is_none());
    }

    #[test]
    fn options_choose_their_side_for_their_expected_height_and_stay_below() {
        let size = size(px(200.), px(30.));
        let rows = [rect(100., 150., 300., 20.)];
        // Room for the spinner but not for the options to come.
        let (_, side) = place(&rows, pane(), size, Some(px(200.)), None).unwrap();
        assert_eq!(side, Edge::Top);
        let (_, side) = place(&rows, pane(), size, Some(px(50.)), None).unwrap();
        assert_eq!(side, Edge::Bottom);
        // Once below, they stay there.
        let (_, side) = place(&rows, pane(), size, Some(px(50.)), Some(Edge::Top)).unwrap();
        assert_eq!(side, Edge::Top);
    }

    #[test]
    fn the_comment_field_grows_above_the_pane_and_the_panel_stays_in_it() {
        let size = size(px(200.), px(60.));
        let rows = [rect(560., 100., 30., 20.)];
        // Already above, it may reach up to the window's top.
        let (bounds, side) = place(&rows, pane(), size, None, Some(Edge::Bottom)).unwrap();
        assert_eq!(side, Edge::Bottom);
        assert_eq!(bounds.origin.y, px(34.));
        // Kept inside the pane horizontally.
        assert_eq!(bounds.origin.x, px(600. - 200. - 8.));
        let (_, side) = place(&rows, pane(), size, None, None).unwrap();
        assert_eq!(side, Edge::Top);
    }
}
