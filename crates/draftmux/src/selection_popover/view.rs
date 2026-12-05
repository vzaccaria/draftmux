//! How the popover looks: the key contexts and actions around the panes,
//! and the panel's content for each mode.

use gpui::{
    Animation, AnimationExt, AnyElement, App, Div, ElementId, Entity, Hsla, SharedString, Stateful,
    canvas, div, ease_out_quint, font, prelude::*, px,
};

use super::badges::badges;
use super::panel::measured_content;
use super::state::Mode;
use super::*;
use crate::assets::{COMMENT_ICON, SEND_ICON};
use crate::markup_view::{self, MarkupStyle};
use draftmux_storage::Target;
use draftmux_ui::theme::{self, Palette};
use editor::EditorStyle;

/// How long a newly highlighted item takes to fade in.
const HIGHLIGHT_FADE: Duration = Duration::from_millis(120);
/// How long the running, results and error states take to fade in.
const MODE_FADE: Duration = Duration::from_millis(160);
const COMMENT_WIDTH: Pixels = px(340.);
/// Highlighted items follow the panel's rounded corners: concentric with
/// them, inset by the padding.
const ITEM_RADIUS: Pixels = px(crate::platform::POPUP_RADIUS - 5.);

impl SelectionPopover {
    pub(super) fn wrap_pane(
        this: &Entity<Self>,
        child: impl IntoElement,
        pane: Rc<Cell<Option<Bounds<Pixels>>>>,
        preview: bool,
        cx: &App,
    ) -> AnyElement {
        let popover = this.read(cx);
        let mut context = match popover.state.open() {
            Some(open) if open.mode.options().is_some() => {
                Some(format!("{POPOVER_CONTEXT} {RESULTS_CONTEXT}"))
            }
            Some(_) => Some(POPOVER_CONTEXT.to_string()),
            None => None,
        };
        if popover
            .state
            .open()
            .is_some_and(|open| open.passage.is_some())
        {
            context = context.map(|context| format!("{context} {REQUEST_CONTEXT}"));
        }
        if popover.state.has_requests() {
            context = Some(match context {
                Some(context) => format!("{REQUESTS_CONTEXT} {context}"),
                None => REQUESTS_CONTEXT.to_string(),
            });
        }
        if !preview {
            context = Some(match context {
                Some(context) => format!("{DRAFT_EDITOR_CONTEXT} {context}"),
                None => DRAFT_EDITOR_CONTEXT.to_string(),
            });
        }
        let entity = this.clone();
        div()
            .size_full()
            .relative()
            .map(|div| match &context {
                Some(context) => div.key_context(context.as_str()),
                None => div,
            })
            .on_action({
                let this = this.clone();
                move |_: &Dismiss, _, cx| this.update(cx, |this, cx| this.dismiss(cx))
            })
            .on_action({
                let this = this.clone();
                move |_: &Next, _, cx| this.update(cx, |this, cx| this.move_highlight(1, cx))
            })
            .on_action({
                let this = this.clone();
                move |_: &Previous, _, cx| this.update(cx, |this, cx| this.move_highlight(-1, cx))
            })
            .on_action({
                let this = this.clone();
                move |_: &Confirm, _, cx| this.update(cx, |this, cx| this.confirm(cx))
            })
            .on_action({
                let this = this.clone();
                move |pick: &Pick, _, cx| this.update(cx, |this, cx| this.apply(pick.0, cx))
            })
            .on_action({
                let this = this.clone();
                move |_: &ContinueSentence, _, cx| {
                    this.update(cx, |this, cx| this.continue_sentence(cx))
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &ContinueOptions, _, cx| {
                    this.update(cx, |this, cx| this.continue_options(cx))
                }
            })
            .on_action({
                let this = this.clone();
                move |_: &NextRequest, _, cx| this.update(cx, |this, cx| this.cycle(true, cx))
            })
            .on_action({
                let this = this.clone();
                move |_: &PreviousRequest, _, cx| this.update(cx, |this, cx| this.cycle(false, cx))
            })
            .on_action({
                let this = this.clone();
                move |_: &Discard, _, cx| this.update(cx, |this, cx| this.discard(cx))
            })
            .on_action({
                let this = this.clone();
                move |_: &Keep, _, cx| this.update(cx, |this, cx| this.keep(cx))
            })
            .child(child)
            // After the text, so they're placed with its current layout.
            .child(badges(this, preview, cx))
            // Before the panel opens, a hidden copy of its content in the
            // pane measures it, so the panel opens at its final size.
            .when(
                popover.state.open().is_some()
                    && popover.panel.is_none()
                    && popover.content_size.is_none()
                    && popover.in_preview(cx) == preview,
                |pane| {
                    // Style the measured element itself: an auto-sized wrapper
                    // with only an absolute child has no intrinsic width.
                    let mut copy = measured_content(this.clone(), popover.content(this, cx))
                        .text_size(px(13.))
                        .font_family(editor::platform::ui_font());
                    copy.style().visibility = Some(gpui::Visibility::Hidden);
                    pane.child(copy)
                },
            )
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        pane.set(Some(bounds));
                        let popover = entity.read(cx);
                        let follow =
                            preview && popover.state.open().is_some() && popover.in_preview(cx);
                        if popover.reconcile_scheduled || follow {
                            let this = entity.clone();
                            window.defer(cx, move |window, cx| {
                                this.update(cx, |this, cx| this.reconcile(window, cx))
                            });
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .into_any_element()
    }

    pub(super) fn content(&self, this: &Entity<Self>, cx: &App) -> AnyElement {
        let Some(open) = self.state.open() else {
            return div().into_any_element();
        };
        let palette = *theme::palette(cx);
        let (target, dark) = (self.target(), theme::get(cx).dark);
        let item = |index: usize| {
            div()
                .id(("item", index))
                .active(|style| style.opacity(0.8))
                .rounded(ITEM_RADIUS)
                .on_mouse_move({
                    let this = this.clone();
                    move |_, _, cx| this.update(cx, |this, cx| this.set_highlight(index, cx))
                })
        };
        // The highlight fades in when it lands on an item and drops off when
        // it leaves, so sweeping across items doesn't leave a trail. The text
        // fades with it, since white text shows before the accent does.
        let highlight = |index: usize, item: Stateful<Div>| -> AnyElement {
            if open.highlighted != Some(index) {
                return item.into_any_element();
            }
            item.with_animation(
                ("item-highlight", index),
                Animation::new(HIGHLIGHT_FADE).with_easing(ease_out_quint()),
                move |item, delta| {
                    item.bg(palette.accent.opacity(delta)).text_color(mix(
                        palette.text,
                        palette.on_accent,
                        delta,
                    ))
                },
            )
            .into_any_element()
        };
        let comment_item = |index: usize| {
            let item = item(index)
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.))
                .px(px(9.))
                .py(px(5.))
                .whitespace_nowrap()
                .child(tinted(
                    gpui::svg().path(COMMENT_ICON).size(px(13.)),
                    ("comment-icon-highlight", index),
                    open.highlighted == Some(index),
                    (palette.text, palette.on_accent),
                ))
                .child("Comment")
                .on_click({
                    let this = this.clone();
                    move |_, _, cx| this.update(cx, |this, cx| this.start_comment(cx))
                });
            highlight(index, item)
        };
        let divider = || {
            div()
                .flex_none()
                .w(px(1.))
                .h(px(16.))
                .mx(px(3.))
                .bg(palette.menu_line)
        };
        let content = match &open.mode {
            Mode::Actions(actions) => div()
                .flex()
                .items_center()
                .gap(px(2.))
                .flex_nowrap()
                .children(
                    std::iter::once(("Alternatives", Some("✦")))
                        .chain(actions.iter().map(|action| (action.name.as_str(), None)))
                        .enumerate()
                        .map(|(index, (label, icon))| {
                            let item =
                                item(index)
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .px(px(9.))
                                    .py(px(5.))
                                    .whitespace_nowrap()
                                    .children(icon.map(|icon| {
                                        div().text_size(px(11.)).child(icon.to_string())
                                    }))
                                    .child(div().max_w(px(140.)).truncate().child(label.to_owned()))
                                    .on_click({
                                        let this = this.clone();
                                        move |_, _, cx| {
                                            this.update(cx, |this, cx| this.pick_action(index, cx))
                                        }
                                    });
                            highlight(index, item)
                        }),
                )
                .child(divider())
                .child(comment_item(actions.len() + 1))
                // Until the user has added a selection, nothing else shows
                // that they can.
                .when(self.show_add_hint, |actions| {
                    actions.child(
                        div()
                            .flex_none()
                            .pl(px(4.))
                            .pr(px(7.))
                            .text_size(px(11.))
                            .text_color(palette.faint)
                            .whitespace_nowrap()
                            .child(editor::by_platform!("⌘-drag to add", "Ctrl-drag to add")),
                    )
                })
                .into_any_element(),
            Mode::Several(count) => div()
                .flex()
                .items_center()
                .gap(px(2.))
                .flex_nowrap()
                .whitespace_nowrap()
                .child(
                    div()
                        .px(px(9.))
                        .py(px(5.))
                        .text_color(palette.muted)
                        .child(format!("{count} selections")),
                )
                .child(divider())
                .child(comment_item(0))
                .into_any_element(),
            Mode::Comment => {
                // The field comes with the mode; until it has, nothing shows.
                let Some(field) = self.comment_field() else {
                    return div().into_any_element();
                };
                let empty = field.read(cx).text().trim().is_empty();
                let agent = self.agent();
                let placeholder: SharedString = match self.editor.read(cx).selected_ranges().len() {
                    1 => format!("Tell {agent} what to change here…").into(),
                    n => format!("Tell {agent} what to do with these {n} selections…").into(),
                };
                let send = format!("{} send to {agent}", editor::by_platform!("↵", "Enter"));
                let focus = field.focus_handle(cx);
                div()
                    .w(COMMENT_WIDTH - PADDING * 2.)
                    .flex()
                    .flex_col()
                    .key_context(COMMENT_CONTEXT)
                    .on_action({
                        let this = this.clone();
                        move |_: &Confirm, _, cx| this.update(cx, |this, cx| this.send_comment(cx))
                    })
                    .on_action({
                        let this = this.clone();
                        move |_: &Back, _, cx| this.update(cx, |this, cx| this.back(cx))
                    })
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .gap(px(6.))
                            .p(px(4.))
                            .pl(px(9.))
                            .rounded(ITEM_RADIUS)
                            .bg(palette.menu_field)
                            .border_1()
                            .border_color(palette.hairline)
                            // The field is as wide as its text; a press beside
                            // it still focuses it.
                            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                                window.focus(&focus, cx)
                            })
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_w_0()
                                    .child(field.clone())
                                    .when(empty, |input| {
                                        input.child(
                                            div()
                                                .absolute()
                                                .top(px(2.))
                                                .left_0()
                                                .text_color(palette.faint)
                                                .whitespace_nowrap()
                                                .child(placeholder),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .id("send-comment")
                                    .size(px(22.))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(6.))
                                    .bg(if empty {
                                        palette.send_disabled
                                    } else {
                                        palette.accent
                                    })
                                    .when(!empty, |button| {
                                        button.active(|style| style.opacity(0.8)).on_click({
                                            let this = this.clone();
                                            move |_, _, cx| {
                                                this.update(cx, |this, cx| this.send_comment(cx))
                                            }
                                        })
                                    })
                                    .child(
                                        gpui::svg()
                                            .path(SEND_ICON)
                                            .size(px(12.))
                                            .text_color(palette.on_accent),
                                    ),
                            ),
                    )
                    // The field's edge sets the hints apart, so they need no
                    // rule.
                    .child(
                        hints(
                            &[
                                &send,
                                editor::by_platform!("⇧↵ newline", "Shift+Enter newline"),
                                "esc back",
                            ],
                            &palette,
                        )
                        .mt(px(6.))
                        .pb(px(3.)),
                    )
                    .into_any_element()
            }
            // Previews take the rows the options will, and apply like them;
            // finishing brings in the keys and the full text color.
            Mode::Running {
                label,
                previews: options,
                ..
            } if !options.is_empty() => div()
                .w(RESULTS_WIDTH - PADDING * 2.)
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(options.iter().enumerate().map(|(index, option)| {
                    let number = tinted(
                        option_number(index),
                        ("number-highlight", index),
                        open.highlighted == Some(index),
                        (palette.faint, palette.on_accent_muted),
                    );
                    let marks = if open.highlighted == Some(index) {
                        palette.on_accent
                    } else {
                        palette.muted
                    };
                    let text = option_text(target, option, index, marks, dark);
                    let item = option_row(item(index), number, text)
                        .text_color(palette.muted)
                        .on_click({
                            let this = this.clone();
                            move |_, _, cx| this.update(cx, |this, cx| this.apply(index, cx))
                        });
                    highlight(index, item)
                }))
                .child(running_footer(label, &palette))
                .into_any_element(),
            Mode::Running { label, .. } => div()
                .px(px(10.))
                .py(px(8.))
                .flex()
                .items_center()
                .gap(px(8.))
                .text_color(palette.muted)
                .whitespace_nowrap()
                .child(draftmux_ui::activity::spinner(&palette).size(px(13.)))
                .child(label.clone())
                .into_any_element(),
            Mode::Results(options) => {
                let keys = format!(
                    "1–{} or {} apply",
                    options.len(),
                    editor::by_platform!("↵", "Enter")
                );
                div()
                    .w(RESULTS_WIDTH - PADDING * 2.)
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(options.iter().enumerate().map(|(index, option)| {
                        let number = tinted(
                            option_number(index),
                            ("number-highlight", index),
                            open.highlighted == Some(index),
                            (palette.faint, palette.on_accent_muted),
                        );
                        let marks = if open.highlighted == Some(index) {
                            palette.on_accent
                        } else {
                            palette.text
                        };
                        let text = option_text(target, option, index, marks, dark);
                        let item = option_row(item(index), number, text).on_click({
                            let this = this.clone();
                            move |_, _, cx| this.update(cx, |this, cx| this.apply(index, cx))
                        });
                        highlight(index, item)
                    }))
                    .child(if persistent_bubbles(cx) {
                        footer(
                            &[keys.as_str(), "↑↓ move", "esc later", DISCARD_HINT],
                            &palette,
                        )
                    } else {
                        footer(&[keys.as_str(), "↑↓ move", "⇥ keep", "esc close"], &palette)
                    })
                    .into_any_element()
            }
            Mode::Error(message) => div()
                .max_w(RESULTS_WIDTH - PADDING * 2.)
                .px(px(10.))
                .py(px(8.))
                .text_color(palette.muted)
                .child(message.clone())
                .into_any_element(),
        };
        match self.fade_in() {
            Some(opacity) => div().opacity(opacity).child(content).into_any_element(),
            None => content,
        }
    }

    /// How far the current state has faded in, while it is fading. The
    /// time is kept here rather than in the panel's element state, so a
    /// panel reopened elsewhere goes on from where the last one was.
    pub(super) fn fade_in(&self) -> Option<f32> {
        let since = self.faded?;
        let delta = since.elapsed().as_secs_f32() / MODE_FADE.as_secs_f32();
        (delta < 1.).then(|| ease_out_quint()(delta))
    }
}

/// `options` that aren't final yet, laid out as the running state shows
/// them, with `label` and a spinner below, for measuring.
pub(super) fn previews(label: &str, options: &[String], target: Target, cx: &App) -> AnyElement {
    let palette = theme::palette(cx);
    let dark = theme::get(cx).dark;
    div()
        .w(RESULTS_WIDTH - PADDING * 2.)
        .flex()
        .flex_col()
        .gap(px(2.))
        .children(options.iter().enumerate().map(|(index, option)| {
            let number = option_number(index).text_color(palette.faint);
            let text = option_text(target, option, index, palette.muted, dark);
            option_row(div().id(("preview", index)), number, text).text_color(palette.muted)
        }))
        .child(running_footer(label, palette))
        .into_any_element()
}

/// Below previews: the spinner with what is running, and the keys.
fn running_footer(label: &str, palette: &Palette) -> gpui::Div {
    rule(
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(8.))
            .text_size(px(11.))
            .text_color(palette.faint)
            .whitespace_nowrap()
            .child(draftmux_ui::activity::spinner(palette))
            .child(label.to_owned())
            .child(div().ml(px(4.)).child("esc later"))
            .child(DISCARD_HINT),
        palette,
    )
}

/// A row of the options, numbered.
fn option_row(row: Stateful<Div>, number: impl IntoElement, text: AnyElement) -> Stateful<Div> {
    row.flex()
        .gap(px(8.))
        .px(px(8.))
        .py(px(7.))
        .line_height(px(19.))
        .child(number)
        .child(div().flex_1().min_w_0().child(text))
}

/// An option formatted as the draft's target shows it, in the row's text
/// color: lines wrapped in the source flow as one paragraph, and bullets
/// and links take `marks`.
fn option_text(target: Target, option: &str, index: usize, marks: Hsla, dark: bool) -> AnyElement {
    let document = option_document(target, option);
    markup_view::render_in_parent_color(&document, &option_style(marks, dark), ("text", index))
}

/// An option parsed in the draft's format. Markdown joins the lines of a
/// paragraph, which an option keeps from a hard-wrapped selection.
fn option_document(target: Target, option: &str) -> markup::Document {
    let option = option.trim();
    match target {
        Target::Github | Target::GithubFile | Target::Rich | Target::Letterbox => {
            markup::github::parse_file(option)
        }
        Target::Slack => markup::slack::parse(option),
        Target::Plain => markup::plain::parse(option),
    }
}

/// Markdown at the popover's text size and line height, its blocks spaced
/// for a row.
fn option_style(marks: Hsla, dark: bool) -> MarkupStyle {
    let mut style = MarkupStyle::github(dark);
    style.text_size = px(13.);
    style.line_height = 19. / 13.;
    style.text_color = marks;
    style.link_color = marks;
    style.link_underline = true;
    style.heading_scale = [1.; 6];
    style.heading_rule_max_level = 0;
    style.heading_gap = px(6.);
    style.block_gap = px(6.);
    style.text_gap = px(6.);
    style.list_indent = px(18.);
    style.bullet.left = px(6.);
    style.bullet.top = px(7.);
    style.code_padding = (px(6.), px(6.));
    style
}

fn option_number(index: usize) -> Div {
    div()
        .w(px(10.))
        .flex_none()
        .text_size(px(11.))
        .child((index + 1).to_string())
}

/// `element` in the first of `colors`, or fading to the second with an
/// item's highlight while it's `highlighted`.
fn tinted<E: Styled + IntoElement + 'static>(
    element: E,
    id: impl Into<ElementId>,
    highlighted: bool,
    (from, to): (Hsla, Hsla),
) -> AnyElement {
    if !highlighted {
        return element.text_color(from).into_any_element();
    }
    element
        .with_animation(
            id,
            Animation::new(HIGHLIGHT_FADE).with_easing(ease_out_quint()),
            move |element, delta| element.text_color(mix(from, to, delta)),
        )
        .into_any_element()
}

/// `from` moved `t` of the way to `to`, alpha included.
fn mix(from: Hsla, to: Hsla, t: f32) -> Hsla {
    let (a, b) = (from.to_rgb(), to.to_rgb());
    let lerp = |x: f32, y: f32| x + (y - x) * t;
    gpui::Rgba {
        r: lerp(a.r, b.r),
        g: lerp(a.g, b.g),
        b: lerp(a.b, b.b),
        a: lerp(a.a, b.a),
    }
    .into()
}

const DISCARD_HINT: &str = editor::by_platform!("⌘⌫ discard", "Ctrl+⌫ discard");

fn footer(keys: &[&str], palette: &Palette) -> gpui::Div {
    rule(hints(keys, palette), palette)
}

/// `row` under a rule, as the popover's last line.
fn rule(row: gpui::Div, palette: &Palette) -> gpui::Div {
    row.mt(px(4.))
        .pt(px(6.))
        .pb(px(3.))
        .border_t_1()
        .border_color(palette.menu_line)
}

fn hints(keys: &[&str], palette: &Palette) -> gpui::Div {
    div()
        .flex()
        .gap(px(10.))
        .px(px(8.))
        .text_size(px(11.))
        .text_color(palette.faint)
        .whitespace_nowrap()
        .children(keys.iter().map(|hint| hint.to_string()))
}

/// The comment field: the UI font at the popover's size, as tall as its
/// text.
pub(super) fn comment_style(palette: &Palette) -> EditorStyle {
    EditorStyle {
        font: font(editor::platform::ui_font()),
        font_size: px(13.),
        line_height: px(19.),
        padding_x: px(0.),
        padding_top: px(2.),
        padding_bottom: px(1.),
        text: palette.text,
        heading: palette.text,
        fit_content: true,
        ..palette.editor_style()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn options_show_formatted_with_wrapped_lines_joined() {
        let document = super::option_document(
            draftmux_storage::Target::Github,
            "The editor keeps **its colors**\n  while the agent edits.\n",
        );
        let [markup::Block::Paragraph(spans)] = document.blocks.as_slice() else {
            panic!("expected one paragraph: {document:?}");
        };
        let text: String = spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(text, "The editor keeps its colors while the agent edits.");
        assert!(
            spans
                .iter()
                .any(|span| span.style.strong && span.text == "its colors")
        );
    }
}
