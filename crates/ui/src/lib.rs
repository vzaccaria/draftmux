//! Draftmux's GPUI building blocks, shared by its windows and by other apps
//! built on them: the theme and the system settings it follows, icons,
//! menus, tooltips, scrollbars, rubber-band scrolling, folds, and text that
//! can be selected across paragraphs.
//!
//! Hosts serve [`assets::Assets`] from their application, call
//! [`theme::init`] before opening windows, and [`menu::init`] and
//! [`selectable::init`] to bind their keys.

pub mod activity;
pub mod assets;
pub mod bounce;
pub mod file_watch;
pub mod fold;
pub mod inline_text;
pub mod menu;
pub mod scrollbar;
pub mod selectable;
#[cfg_attr(not(target_os = "macos"), path = "system_other.rs")]
pub mod system;
pub mod theme;
pub mod tooltip;

use gpui::{BoxShadow, Hsla, point, px};

/// A box shadow of `color` moved down by `y`. A zero blur with a spread draws
/// a hairline ring.
pub fn shadow(color: Hsla, y: f32, blur: f32, spread: f32) -> BoxShadow {
    BoxShadow {
        color,
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(spread),
        inset: false,
    }
}
