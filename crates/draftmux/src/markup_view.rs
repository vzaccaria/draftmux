//! A draft's preview on its target: [`draftmux_markup_view`]'s renderer
//! with the parser and style each target uses, and review's redlines, which
//! find where a comparison's changes show in each side's preview.

use std::rc::Rc;

use draftmux_core::decorations::{Decoration, DecorationKind, Side};
use draftmux_storage::Target;
use markup::frontmatter::{FieldMap, Fields};
use markup::source_map::SourceMap;
use markup::{Block, Document};

pub use draftmux_markup_view::*;

/// Parses `text` for previewing it on `target`. With [`style`], the one
/// place a target chooses its parser and style.
pub fn preview(target: Target, text: &str) -> Document {
    let _timing = editor::timing::span("preview-parse");
    let draft = markup::frontmatter::parse(text);
    let text = draft.body;
    match target {
        Target::Github => markup::github::parse(text),
        Target::GithubFile => markup::github::parse_file(text),
        Target::Slack => markup::slack::parse(text),
        Target::Rich | Target::Letterbox => markup::rich_text::pasted(&markup::github::parse(text)),
        Target::Plain => markup::plain::parse(text),
    }
}

/// A draft parsed for previewing on a target, with where its text came
/// from.
pub struct Mapped {
    pub document: Rc<Document>,
    pub fields: Fields,
    /// The map of the blocks the preview draws: for Slack, of what Slack
    /// posts ([`markup::slack::posted_mapped`]).
    map: SourceMap,
    field_map: FieldMap,
    /// Where the body starts in the draft, after its frontmatter.
    body_offset: usize,
}

/// [`preview`], with its source maps. Mapping costs about a third more
/// than parsing, so only a review asks for it.
pub fn preview_mapped(target: Target, text: &str) -> Mapped {
    let _timing = editor::timing::span("preview-parse");
    let (draft, field_map) = markup::frontmatter::parse_mapped(text);
    let body = draft.body;
    let (document, map) = match target {
        Target::Github => markup::github::parse_mapped(body),
        Target::GithubFile => markup::github::parse_file_mapped(body),
        Target::Slack => {
            let (document, map) = markup::slack::parse_mapped(body);
            let map = markup::slack::posted_mapped(&document, &map).1;
            (document, map)
        }
        Target::Rich | Target::Letterbox => {
            let (document, map) = markup::github::parse_mapped(body);
            markup::rich_text::pasted_mapped(&document, &map)
        }
        Target::Plain => markup::plain::parse_mapped(body),
    };
    Mapped {
        document: Rc::new(document),
        fields: draft.fields,
        map,
        field_map,
        body_offset: draft.body_offset,
    }
}

/// One side of a review: the side's document, and where its changes show.
pub struct Redlined {
    /// The side's [`Mapped::document`], with an empty paragraph at the end
    /// to hold the points that have no text to stand by.
    pub document: Rc<Document>,
    pub marks: Rc<Marks>,
}

/// Finds where `side`'s decorations show in `mapped`, that side's text
/// parsed for the preview. A change in the frontmatter marks the fields it
/// touches; one in the body marks the text its source map finds there, or
/// a point where it has no text, such as a heading's level or a link's URL.
pub fn redline(mapped: &Mapped, decorations: &[Decoration], side: Side) -> Redlined {
    let offset = mapped.body_offset;
    let mut marks = Marks {
        blocks: vec![Vec::new(); mapped.map.blocks.len()],
        fields: Vec::new(),
    };
    let mut alone = Vec::new();
    for decoration in decorations
        .iter()
        .filter(|decoration| decoration.side == side)
    {
        let range = decoration.range.clone();
        let mark = Mark {
            hunk: decoration.hunk,
            // A point shows where the other side's text is.
            deleted: match decoration.kind {
                DecorationKind::Deleted => true,
                DecorationKind::Inserted => false,
                DecorationKind::Point => side == Side::After,
            },
            point: decoration.kind == DecorationKind::Point,
        };
        let fields = mapped.field_map.locate(range.clone());
        for &field in &fields {
            marks.fields.push((field, mark));
        }
        if range.end <= offset && !(range.is_empty() && range.start >= offset) {
            if fields.is_empty() {
                alone.push(Mark {
                    point: true,
                    ..mark
                });
            }
            continue;
        }
        let body = range.start.max(offset) - offset..range.end.max(offset) - offset;
        let fragments = mapped.map.locate(body);
        if fragments.is_empty() {
            alone.push(mark);
        }
        for fragment in fragments {
            let mark = Mark {
                point: mark.point || fragment.text.is_empty(),
                ..mark
            };
            marks.blocks[fragment.path[0]].push(TextMark {
                path: fragment.path,
                text: fragment.text,
                mark,
            });
        }
    }
    let document = if alone.is_empty() {
        mapped.document.clone()
    } else {
        let mut document = (*mapped.document).clone();
        let ix = document.blocks.len();
        document.blocks.push(Block::Paragraph(Vec::new()));
        marks.blocks.resize(ix, Vec::new());
        marks.blocks.push(
            alone
                .into_iter()
                .map(|mark| TextMark {
                    path: vec![ix],
                    text: 0..0,
                    mark,
                })
                .collect(),
        );
        Rc::new(document)
    };
    Redlined {
        document,
        marks: Rc::new(marks),
    }
}

/// The preview style for `target` in the light or dark appearance.
pub fn style(target: Target, dark: bool) -> MarkupStyle {
    match target {
        Target::Github | Target::GithubFile => MarkupStyle::github(dark),
        Target::Slack => MarkupStyle::slack(dark),
        Target::Rich => MarkupStyle::rich_text(dark),
        // The recipient reads the mail in the stylesheet's light colors.
        Target::Letterbox => MarkupStyle::letterbox(),
        // The system font; nothing in plain text is styled.
        Target::Plain => MarkupStyle::github(dark),
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use draftmux_core::decorations::Side;
    use draftmux_storage::Target;
    use draftmux_ui::inline_text::Segment;

    #[test]
    fn letterbox_previews_with_its_stylesheet_in_light_colors() {
        assert_eq!(Target::from_name("letterbox"), Some(Target::Letterbox));
        assert_eq!(Target::Letterbox.name(), "letterbox");
        let hex = |hex: u32| -> gpui::Hsla { gpui::rgba(hex).into() };
        let points = |pixels: gpui::Pixels| (pixels / gpui::px(1.) * 100.).round() / 100.;
        // The mail is read light even in the app's dark appearance.
        let style = super::style(Target::Letterbox, true);
        assert_eq!(style.background, hex(0xffffffff));
        assert_eq!(style.max_width, Some(gpui::px(680.)));
        assert_eq!(style.text_size, gpui::px(14.));
        assert_eq!(style.line_height, 1.5);
        assert_eq!(style.text_color, hex(0x1f2328ff));
        assert_eq!(style.link_color, hex(0x0969daff));
        let heading_sizes =
            [0, 1, 2].map(|level| points(style.text_size * style.heading_scale[level]));
        assert_eq!(heading_sizes, [22., 18., 16.]);
        assert_eq!(style.heading_line_height, 1.25);
        assert_eq!(style.quote_bar_width, gpui::px(3.));
        assert_eq!(style.quote_bar_color, hex(0xd0d7deff));
        assert_eq!(style.quote_padding, gpui::px(12.));
        assert_eq!(style.quote_text_color, hex(0x59636eff));
        assert_eq!(points(style.text_size * style.inline_code.scale), 13.);
        let chip = &style.inline_code.chip;
        assert_eq!(chip.background, hex(0xf6f8faff));
        assert_eq!(chip.radius, gpui::px(4.));
        assert_eq!(
            (chip.pad_x, chip.pad_top, chip.pad_bottom),
            (gpui::px(4.), gpui::px(1.), gpui::px(1.))
        );
        assert_eq!(style.code_text_size, gpui::px(13.));
        assert_eq!(style.code_background, hex(0xf6f8faff));
        assert_eq!(style.code_padding, (gpui::px(12.), gpui::px(8.)));
        assert_eq!(style.radius, gpui::px(6.));
        assert_eq!(style.border_color, hex(0xd0d7deff));
        assert_eq!(style.table_header_background, Some(hex(0xf6f8faff)));
        assert_eq!(style.table_cell_padding, (gpui::px(10.), gpui::px(4.)));
        assert_eq!(style.list_indent, gpui::px(24.));
        assert_eq!(style.rule_height, gpui::px(1.));
        assert_eq!(style.rule_color, hex(0xd0d7deff));
    }

    #[test]
    fn wrapped_paragraphs_look_wrapped() {
        let wrapped = "Draftmux gives the message its own window. Hand it off from\n\
                       Claude Code or pi, and an agent forked from the session writes\n\
                       the first draft.\n";
        let github = |text| super::preview(Target::Github, text);
        assert!(super::looks_wrapped(&github(wrapped)));
        let item = format!("- {}", wrapped.replace('\n', "\n  "));
        assert!(super::looks_wrapped(&github(&item)));
        // Short lines are broken on purpose, and one long break is not a
        // pattern.
        assert!(!super::looks_wrapped(&github(
            "Thanks!\nI'll fix it today.\n"
        )));
        assert!(!super::looks_wrapped(&github(
            "Draftmux gives the message its own window. Hand it off from\nhere.\n"
        )));
        assert!(!super::looks_wrapped(&super::preview(
            Target::GithubFile,
            wrapped
        )));
    }

    #[test]
    fn every_preview_format_excludes_frontmatter() {
        for target in draftmux_storage::Target::ALL {
            let source = "---\ntitle: Secret title\ncc: private@example.com\n---\nBody";
            assert_eq!(
                super::preview(*target, source),
                super::preview(*target, "Body")
            );
        }
    }

    /// The review fixtures: `<name>.before.md` and `<name>.after.md` pairs.
    fn review_fixtures() -> Vec<(String, String, String)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/review");
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                name.strip_suffix(".before.md").map(str::to_owned)
            })
            .collect();
        names.sort();
        assert!(!names.is_empty());
        names
            .into_iter()
            .map(|name| {
                let read = |side: &str| {
                    std::fs::read_to_string(dir.join(format!("{name}.{side}.md"))).unwrap()
                };
                let (before, after) = (read("before"), read("after"));
                (name, before, after)
            })
            .collect()
    }

    /// A redline style for `target` drawing `marks`, nothing kept or
    /// selected.
    fn redline_style(target: Target, marks: Rc<super::Marks>, hunks: usize) -> super::MarkupStyle {
        use super::{Redline, RedlineColors};
        use draftmux_ui::inline_text::MarkHandlers;
        let mut style = super::style(target, false);
        style.redline = Some(Rc::new(Redline {
            marks,
            selected: None,
            hovered: None,
            kept: vec![false; hunks],
            colors: RedlineColors::new(&draftmux_ui::theme::Palette::light()),
            handlers: Rc::new(MarkHandlers {
                click: Rc::new(|_, _, _| {}),
                hover: Rc::new(|_, _| {}),
                placed: Rc::new(|_, _| {}),
            }),
        }));
        style
    }

    /// Whether `segment` is a point: marked, with no tint, while nothing is
    /// kept.
    fn is_point(segment: &Segment) -> bool {
        segment
            .mark
            .as_ref()
            .is_some_and(|mark| mark.background.is_none())
    }

    /// Each side of every review fixture on every target: the side's text,
    /// what the preview shows for it, and its redline.
    fn review_sides(
        mut each: impl FnMut(&str, Target, Side, &str, &super::Mapped, &super::Redlined, usize),
    ) {
        for (name, before, after) in review_fixtures() {
            let comparison = draftmux_core::diff::compare(&before, &after);
            let decorations = draftmux_core::decorations::decorations(&comparison);
            for target in Target::ALL.iter().copied() {
                for (side, text) in [(Side::Before, &before), (Side::After, &after)] {
                    let mapped = super::preview_mapped(target, text);
                    let redlined = super::redline(&mapped, &decorations, side);
                    each(
                        &name,
                        target,
                        side,
                        text,
                        &mapped,
                        &redlined,
                        comparison.hunks.len(),
                    );
                }
            }
        }
    }

    #[test]
    fn redlines_draw_the_text_they_decorate() {
        let mut failures = Vec::new();
        review_sides(|name, target, side, text, mapped, redlined, hunks| {
            let at = format!("{name} {side:?} {target:?}");
            let plain = super::preview(target, text);
            if *mapped.document != plain {
                failures.push(format!("{at}: the mapped parse isn't the preview's"));
            }
            let style = redline_style(target, redlined.marks.clone(), hunks);
            for (ix, (_, value)) in mapped.fields.iter().enumerate() {
                let segments = super::field_segments(value, ix, style.redline.as_ref().unwrap());
                let shown: String = segments
                    .iter()
                    .filter(|segment| !is_point(segment))
                    .map(|segment| segment.text.as_ref())
                    .collect();
                if shown != *value {
                    failures.push(format!("{at}: field {ix}: {shown:?} != {value:?}"));
                }
            }
            let marked: Vec<(Vec<usize>, String)> = super::drawn(&redlined.document, &style)
                .into_iter()
                // The paragraph holding points with no text to stand by.
                .filter(|(path, _)| path[0] < plain.blocks.len())
                .map(|(path, segments)| {
                    let text = segments
                        .iter()
                        .filter(|segment| !is_point(segment))
                        .map(|segment| segment.text.as_ref())
                        .collect();
                    (path, text)
                })
                .collect();
            let unmarked: Vec<(Vec<usize>, String)> =
                super::drawn(&plain, &super::style(target, false))
                    .into_iter()
                    .map(|(path, segments)| {
                        (
                            path,
                            segments
                                .iter()
                                .map(|segment| segment.text.as_ref())
                                .collect(),
                        )
                    })
                    .collect();
            if marked != unmarked {
                failures.push(format!(
                    "{at}:\n  marked   {marked:?}\n  unmarked {unmarked:?}"
                ));
            }
        });
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn redlines_draw_every_change_on_both_sides() {
        let mut failures = Vec::new();
        let mut checked = 0;
        review_sides(|name, target, side, _, mapped, redlined, hunks| {
            let style = redline_style(target, redlined.marks.clone(), hunks);
            let mut shown = vec![false; hunks];
            for (_, segments) in super::drawn(&redlined.document, &style) {
                for mark in segments.iter().filter_map(|segment| segment.mark.as_ref()) {
                    shown[mark.hunk] = true;
                }
            }
            for (ix, (_, value)) in mapped.fields.iter().enumerate() {
                for segment in super::field_segments(value, ix, style.redline.as_ref().unwrap()) {
                    if !segment.text.is_empty()
                        && let Some(mark) = segment.mark
                    {
                        shown[mark.hunk] = true;
                    }
                }
            }
            for (hunk, shown) in shown.into_iter().enumerate() {
                checked += 1;
                if !shown {
                    failures.push(format!("{name} {side:?} {target:?}: hunk {hunk}"));
                }
            }
        });
        assert!(checked > 500, "{checked} hunks checked");
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn frontmatter_hunks_have_independent_selection_and_kept_state() {
        let before = include_str!("../fixtures/review/frontmatter-multiple.before.md");
        let after = include_str!("../fixtures/review/frontmatter-multiple.after.md");
        let comparison = draftmux_core::diff::compare(before, after);
        assert_eq!(comparison.hunks.len(), 2);
        let decorations = draftmux_core::decorations::decorations(&comparison);
        for (side, text) in [(Side::Before, before), (Side::After, after)] {
            let mapped = super::preview_mapped(Target::Github, text);
            let redlined = super::redline(&mapped, &decorations, side);
            let mut style = redline_style(Target::Github, redlined.marks, 2);
            let redline = Rc::get_mut(style.redline.as_mut().unwrap()).unwrap();
            redline.kept[0] = true;
            for selected in 0..2 {
                redline.selected = Some(selected);
                let segments = super::field_segments(&mapped.fields["subject"], 0, redline);
                assert_eq!(segments[0].text.as_ref(), mapped.fields["subject"]);
                assert!(segments[0].mark.is_none(), "no hunk owns the whole value");
                let marks: Vec<_> = segments.iter().filter_map(|s| s.mark.as_ref()).collect();
                assert_eq!(marks.iter().map(|m| m.hunk).collect::<Vec<_>>(), [0, 1]);
                for mark in marks {
                    assert_eq!(mark.ring.is_some(), mark.hunk == selected);
                    assert_eq!(mark.bar.is_some(), mark.hunk == selected);
                }
            }
        }
    }

    #[test]
    fn only_a_point_draws_a_bar() {
        use super::{Mark, Redline, RedlineColors};
        use draftmux_ui::inline_text::MarkHandlers;
        use draftmux_ui::theme::Palette;
        let redline = Redline {
            marks: Rc::default(),
            selected: Some(0),
            hovered: None,
            kept: vec![false],
            colors: RedlineColors::new(&Palette::light()),
            handlers: Rc::new(MarkHandlers {
                click: Rc::new(|_, _, _| {}),
                hover: Rc::new(|_, _| {}),
                placed: Rc::new(|_, _| {}),
            }),
        };
        let bar = |point| {
            let mut segment = Segment {
                text: super::POINT.into(),
                ..Segment::default()
            };
            let mark = Mark {
                hunk: 0,
                deleted: true,
                point,
            };
            redline.style(&mut segment, mark);
            (segment.mark.unwrap().bar.is_some(), segment.strike)
        };
        assert_eq!(bar(true), (true, false));
        assert_eq!(bar(false), (false, true));
    }

    /// `after`'s side of its comparison with `before`, as drawn on
    /// `target`: each text with its marks, `[…]` for a mark's text and `|`
    /// for a point.
    fn drawn_after(target: Target, before: &str, after: &str) -> Vec<String> {
        let comparison = draftmux_core::diff::compare(before, after);
        let decorations = draftmux_core::decorations::decorations(&comparison);
        let mapped = super::preview_mapped(target, after);
        let redlined = super::redline(&mapped, &decorations, Side::After);
        let style = redline_style(target, redlined.marks.clone(), comparison.hunks.len());
        super::drawn(&redlined.document, &style)
            .into_iter()
            .map(|(_, segments)| {
                segments
                    .iter()
                    .map(|segment| match &segment.mark {
                        None => segment.text.to_string(),
                        Some(_) if is_point(segment) => "|".to_owned(),
                        Some(_) => format!("[{}]", segment.text),
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn review_of_a_draft_with_noncharacters_shows_them_unchanged() {
        let before = "One \u{FDD0}\u{FDE0} two &#xFDD1; three\n";
        let after = "One \u{FDD0}\u{FDE0} two &#xFDD1; four\n";
        assert_eq!(
            drawn_after(Target::Github, before, after),
            ["One \u{FDD0}\u{FDE0} two \u{FDD1} [four]"]
        );
        assert_eq!(
            drawn_after(Target::Plain, before, after),
            ["One \u{FDD0}\u{FDE0} two &#xFDD1; [four]"]
        );
    }

    #[test]
    fn slack_marks_curled_quotes_by_character_and_mentions_whole() {
        assert_eq!(
            drawn_after(
                Target::Slack,
                "Say \"hi there\" to all of the team, then <@U1> once more.\n",
                "Say \"hey there\" to all of the team, then <@U2> once more.\n"
            ),
            ["Say [\u{201C}hey] there\u{201D} to all of the team, then [@Iris Lane] once more."]
        );
    }

    #[test]
    fn a_mark_leaves_the_space_after_its_words_untinted() {
        assert_eq!(
            drawn_after(Target::Github, "Run the tests.\n", "Run the full tests.\n"),
            ["Run the [full] tests."]
        );
        // A change of only whitespace keeps it.
        assert_eq!(
            drawn_after(Target::Github, "Left right.\n", "Left  right.\n"),
            ["Left|[  ]right."]
        );
    }

    #[test]
    fn slack_code_boxes_show_changes() {
        let before = "```rust\nlet a = 1;\nlet b = 2;\n```\n";
        let after = "```rust\nlet a = 1;\nlet b = 3;\n```\n";
        assert_eq!(
            drawn_after(Target::Slack, before, after),
            ["let a = 1;", "let b = [3;]"]
        );
    }

    #[test]
    fn github_code_is_highlighted_under_changes() {
        let before = "```rust\nlet a = 1;\nlet b = 2;\n```\n";
        let after = "```rust\nlet a = 1;\nlet b = 3;\n```\n";
        assert_eq!(
            drawn_after(Target::Github, before, after),
            ["let a = 1;\nlet b = [3][;]"]
        );
        let doc = super::preview_mapped(Target::Github, after).document;
        let style = super::MarkupStyle::github(false);
        let segments = &super::drawn(&doc, &style)[0].1;
        let keyword = segments
            .iter()
            .find(|segment| segment.text == "let")
            .expect("`let` is its own segment");
        assert_eq!(keyword.color, Some(style.syntax.as_ref().unwrap().keyword));
    }

    #[test]
    fn an_empty_side_shows_a_point_on_its_own() {
        assert_eq!(drawn_after(Target::Github, "Hello\n", ""), ["|"]);
    }

    #[test]
    fn a_frontmatter_change_marks_its_field() {
        let before = "---\ntitle: Old\nto: a@b.c\n---\nBody\n";
        let after = "---\ntitle: New\nto: a@b.c\n---\nBody\n";
        let comparison = draftmux_core::diff::compare(before, after);
        let decorations = draftmux_core::decorations::decorations(&comparison);
        for (side, text) in [(Side::Before, before), (Side::After, after)] {
            let mapped = super::preview_mapped(Target::Github, text);
            let redlined = super::redline(&mapped, &decorations, side);
            assert_eq!(
                redlined.marks.fields,
                [(
                    0,
                    super::Mark {
                        hunk: 0,
                        deleted: side == Side::Before,
                        point: false
                    }
                )]
            );
            assert!(redlined.marks.blocks.iter().all(Vec::is_empty));
        }
    }
}
