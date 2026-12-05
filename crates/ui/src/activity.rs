//! Signs that something is under way: a spinner, and the brightness wave
//! that crosses a waiting label.

use std::time::Duration;

use gpui::{Animation, AnimationExt, Transformation, div, percentage, prelude::*, px, svg};

use crate::assets::{SPINNER_ARC_ICON, SPINNER_TRACK_ICON};
use crate::theme::Palette;

/// How long the brightness wave takes to cross a waiting label.
pub const WAVE_PERIOD: f32 = 1.8;
/// How far behind its predecessor each letter of the label brightens.
pub const WAVE_STAGGER: f32 = 0.045;

/// The wave's brightness at `time` seconds: rises over the first 15% of
/// each period, settles by 40%, then rests.
pub fn wave(time: f32) -> f32 {
    let p = time.rem_euclid(WAVE_PERIOD) / WAVE_PERIOD;
    let rise = if p < 0.15 {
        p / 0.15
    } else if p < 0.4 {
        1. - (p - 0.15) / 0.25
    } else {
        0.
    };
    rise * rise * (3. - 2. * rise)
}

/// A grey ring with a turning accent arc, 11px unless resized with `.size`.
pub fn spinner(palette: &Palette) -> gpui::Div {
    div()
        .size(px(11.))
        .relative()
        .child(
            svg()
                .absolute()
                .size_full()
                .path(SPINNER_TRACK_ICON)
                .text_color(palette.spinner_track),
        )
        .child(
            svg()
                .absolute()
                .size_full()
                .path(SPINNER_ARC_ICON)
                .text_color(palette.accent)
                .with_animation(
                    "spin",
                    Animation::new(Duration::from_millis(700)).repeat(),
                    |svg, delta| svg.with_transformation(Transformation::rotate(percentage(delta))),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shimmer_can_reach_full_contrast_in_both_themes() {
        for dark in [false, true] {
            let palette = Palette::resolve(dark, false);
            let base = palette.chat.blend(palette.muted);
            assert_eq!(base.a, 1.);
            assert_eq!(base.blend(palette.text.opacity(wave(0.))), base);
            assert_eq!(base.blend(palette.text.opacity(1.)), palette.text);
            assert_ne!(base, palette.text);
        }
    }

    #[test]
    fn activity_labels_rest_at_the_reduced_motion_phase() {
        for text in ["Starting pi…", "Thinking…"] {
            for (ix, _) in text.chars().enumerate() {
                assert_eq!(wave(-(ix as f32) * WAVE_STAGGER), 0.);
            }
        }
    }

    #[test]
    fn wave_is_bounded_and_continuous_at_the_loop() {
        for step in -1800..3600 {
            assert!((0.0..=1.0).contains(&wave(step as f32 / 1000.)));
        }
        assert!((wave(WAVE_PERIOD - 0.0001) - wave(0.0001)).abs() < 0.001);
    }

    #[test]
    fn wave_rises_settles_and_rests_each_period() {
        assert_eq!(wave(0.), 0.);
        assert!((wave(0.15 * WAVE_PERIOD) - 1.).abs() < 1e-4);
        assert_eq!(wave(0.5 * WAVE_PERIOD), 0.);
        // Letters behind the first wrap into the previous period.
        assert!((wave(-0.85 * WAVE_PERIOD) - 1.).abs() < 1e-4);
    }
}
