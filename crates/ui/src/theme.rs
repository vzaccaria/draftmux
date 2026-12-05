//! The app's colours and the system state that picks them: light or dark
//! appearance, Reduce Transparency, and Reduce Motion.
//!
//! [`Theme`] is a gpui global read at render time, so any window can use it
//! with [`get`] or [`palette`]. Appearance changes call [`sync_window`], which
//! refreshes every window; editors made with [`editor`] restyle themselves.
//! The same goes for the text zoom the user sets with [`set_zoom`].
//!
//! Blurred windows keep their blur when Reduce Transparency is on: the
//! surfaces that would show it paint [`Palette::sidebar`] and
//! [`Palette::menu_tint`], which turn opaque and cover it.

use std::rc::Rc;

use crate::menu::{MenuItem, menu_panel};
use crate::system;
/// The monospaced font for code, paths and model names.
pub use editor::platform::MONO;
use editor::{ContextMenuItem, Editor, EditorStyle};
use gpui::{AnyElement, App, AppContext, Entity, Global, Hsla, IntoElement, Window, rgba};

/// How much one Zoom In or Zoom Out changes the text size.
pub const ZOOM_STEP: f32 = 0.1;
const MIN_ZOOM: f32 = 0.7;
const MAX_ZOOM: f32 = 2.;

pub struct Theme {
    pub dark: bool,
    pub reduce_transparency: bool,
    pub palette: Palette,
    /// The size of the editors', preview's and chat's text relative to the
    /// default.
    pub zoom: f32,
    /// Keeps the accessibility display options observer registered.
    _observer: system::AppearanceObserver,
}

impl Global for Theme {}

pub fn get(cx: &App) -> &Theme {
    cx.global::<Theme>()
}

pub fn palette(cx: &App) -> &Palette {
    &get(cx).palette
}

/// Reads the system appearance and accessibility settings before opening
/// windows, and starts following accessibility display option changes.
pub fn init(cx: &mut App) {
    cx.set_reduce_motion(system::reduce_motion());
    let observer = system::observe_appearance(cx);
    let (dark, reduce_transparency) = (system::system_dark(cx), system::reduce_transparency());
    cx.set_global(Theme {
        dark,
        reduce_transparency,
        palette: Palette::resolve(dark, reduce_transparency),
        zoom: 1.,
        _observer: observer,
    });
}

/// Re-reads the system appearance and accessibility display options,
/// refreshing windows if they changed.
#[cfg(target_os = "macos")]
pub fn sync(cx: &mut App) {
    update(system::system_dark(cx), cx);
}

pub fn sync_window(window: &gpui::Window, cx: &mut App) {
    update(system::window_dark(window, cx), cx);
}

fn update(dark: bool, cx: &mut App) {
    cx.set_reduce_motion(system::reduce_motion());
    let reduce_transparency = system::reduce_transparency();
    let theme = get(cx);
    if theme.dark == dark && theme.reduce_transparency == reduce_transparency {
        return;
    }
    let theme = cx.global_mut::<Theme>();
    theme.dark = dark;
    theme.reduce_transparency = reduce_transparency;
    theme.palette = Palette::resolve(dark, reduce_transparency);
    cx.refresh_windows();
}

/// Sets the text zoom, limited to the range the layout supports and rounded
/// to a step, and returns what it was set to.
pub fn set_zoom(zoom: f32, cx: &mut App) -> f32 {
    let zoom = (zoom.clamp(MIN_ZOOM, MAX_ZOOM) / ZOOM_STEP).round() * ZOOM_STEP;
    if get(cx).zoom != zoom {
        cx.global_mut::<Theme>().zoom = zoom;
        cx.refresh_windows();
    }
    zoom
}

/// `style` with its text and the space around it scaled by `zoom`.
pub fn zoom_editor(style: EditorStyle, zoom: f32) -> EditorStyle {
    EditorStyle {
        font_size: style.font_size * zoom,
        line_height: style.line_height * zoom,
        padding_x: style.padding_x * zoom,
        padding_top: style.padding_top * zoom,
        padding_bottom: style.padding_bottom * zoom,
        ..style
    }
}

/// An empty editor styled by `style` from the palette and zoomed, restyled
/// whenever the theme or zoom changes.
pub fn editor(style: fn(&Palette) -> EditorStyle, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::new("", cx);
        editor.set_style(zoom_editor(style(palette(cx)), get(cx).zoom), cx);
        editor.set_context_menu(Rc::new(context_menu));
        cx.observe_global::<Theme>(move |editor: &mut Editor, cx| {
            let style = zoom_editor(style(palette(cx)), get(cx).zoom);
            editor.set_style(style, cx);
        })
        .detach();
        editor
    })
}

/// The editor's right-click menu, drawn like the app's other menus.
fn context_menu(items: Vec<ContextMenuItem>, _: &mut Window, cx: &mut App) -> AnyElement {
    let (items, actions): (Vec<_>, Vec<_>) = items
        .into_iter()
        .enumerate()
        .map(|(ix, item)| {
            let menu_item = MenuItem {
                label: item.label,
                checked: false,
                enabled: item.enabled,
                action: item.action.is_some().then_some(ix),
                detail: None,
                heading: false,
                icon: None,
            };
            (menu_item, item.action)
        })
        .unzip();
    let actions = Rc::new(actions);
    menu_panel(
        palette(cx),
        &items,
        move |ix, window, cx| {
            window.dispatch_action(Box::new(editor::DismissMenu), cx);
            if let Some(action) = &actions[ix] {
                window.dispatch_action(action.boxed_clone(), cx);
            }
        },
        |window, cx| window.dispatch_action(Box::new(editor::DismissMenu), cx),
    )
    .into_any_element()
}

/// The app's light and dark colours.
#[derive(Clone, Copy)]
pub struct Palette {
    pub text: Hsla,
    pub muted: Hsla,
    pub faint: Hsla,
    pub hairline: Hsla,
    pub line_strong: Hsla,
    pub accent: Hsla,
    /// Fill behind accent text, such as the Sample badge.
    pub accent_soft: Hsla,
    /// Text and icons on accent fills.
    pub on_accent: Hsla,
    pub on_accent_muted: Hsla,
    pub danger: Hsla,
    pub warning: Hsla,
    /// Editor and preview panes.
    pub pane: Hsla,
    pub chat: Hsla,
    /// The toolbar above the content.
    pub toolbar: Hsla,
    /// Tint over the window blur; opaque with Reduce Transparency.
    pub sidebar: Hsla,
    pub sidebar_edge: Hsla,
    pub selected_row: Hsla,
    /// Background of ghost buttons and rows under the pointer.
    pub hover: Hsla,
    pub segment_track: Hsla,
    pub segment_on: Hsla,
    pub segment_ring: Hsla,
    pub segment_drop: Hsla,
    pub primary_top: Hsla,
    pub primary_bottom: Hsla,
    pub primary_hover_top: Hsla,
    pub primary_hover_bottom: Hsla,
    pub primary_ring: Hsla,
    pub primary_drop: Hsla,
    /// Toasts: a raised surface with a hairline edge, like a menu.
    pub toast: Hsla,
    pub toast_ring: Hsla,
    pub toast_drop: Hsla,
    /// The icon of a toast confirming that something worked.
    pub toast_done: Hsla,
    pub scrollbar_thumb: Hsla,
    pub scrollbar_thumb_active: Hsla,
    /// Bordered controls on a pane, such as Retry and the composer box.
    pub control: Hsla,
    pub control_hover: Hsla,
    /// Cards in the chat, such as the sample draft's.
    pub card: Hsla,
    pub card_ring: Hsla,
    pub card_drop: Hsla,
    pub send_disabled: Hsla,
    pub send_busy: Hsla,
    pub spinner_track: Hsla,
    pub tool_error: Hsla,
    pub tool_body: Hsla,
    pub tool_text: Hsla,
    pub added: Hsla,
    pub added_bg: Hsla,
    pub removed: Hsla,
    pub removed_bg: Hsla,
    /// Text of added and removed lines in a diff.
    pub diff_added: Hsla,
    pub diff_removed: Hsla,
    /// Menus drawn inside the window.
    pub menu: Hsla,
    /// Tint of menus in their own blurred window; opaque with Reduce
    /// Transparency.
    pub menu_tint: Hsla,
    pub menu_line: Hsla,
    pub menu_field: Hsla,
    pub editor_text: Hsla,
    pub editor_code: Hsla,
    pub selection: Hsla,
    pub inactive_selection: Hsla,
    /// Tints text the app changed for the user, fading away.
    pub change_flash: Hsla,
    /// The editor's tint on the change selected in review.
    pub change_mark: Hsla,
    /// The dots in the editor while a continuation is on its way.
    pub ghost_waiting: Hsla,
    /// The editor's tint on text that matches the find bar's.
    pub found: Hsla,
    /// The tint on the match the find bar is at.
    pub found_current: Hsla,
}

impl Palette {
    /// The palette for an appearance and Reduce Transparency setting.
    pub fn resolve(dark: bool, reduce_transparency: bool) -> Self {
        let mut palette = if dark { Self::dark() } else { Self::light() };
        if reduce_transparency {
            palette.sidebar.a = 1.;
            palette.menu_tint = palette.menu;
        }
        palette
    }

    pub fn light() -> Self {
        Self {
            text: hex(0x1d1d1fff),
            muted: hex(0x3c3c43a8),
            faint: hex(0x3c3c4373),
            hairline: hex(0x00000016),
            line_strong: hex(0x00000024),
            accent: hex(0x0a6cf5ff),
            accent_soft: hex(0xe5efffff),
            on_accent: hex(0xffffffff),
            on_accent_muted: hex(0xffffffb3),
            danger: hex(0xc9372cff),
            warning: hex(0xb25000ff),
            pane: hex(0xffffffff),
            chat: hex(0xfbfbfcff),
            toolbar: hex(0xfbfbfcff),
            sidebar: hex(0xe8e8edbd),
            sidebar_edge: hex(0x00000012),
            selected_row: hex(0x00000016),
            hover: hex(0x0000000d),
            segment_track: hex(0x7676801f),
            segment_on: hex(0xffffffff),
            segment_ring: hex(0x0000000f),
            segment_drop: hex(0x00000029),
            primary_top: hex(0x2f86ffff),
            primary_bottom: hex(0x0a6cf5ff),
            primary_hover_top: hex(0x2a80faff),
            primary_hover_bottom: hex(0x0864ebff),
            primary_ring: hex(0x003cbe73),
            primary_drop: hex(0x0032a038),
            toast: hex(0xfafafbff),
            toast_ring: hex(0x00000024),
            toast_drop: hex(0x00000029),
            toast_done: hex(0x34c759ff),
            scrollbar_thumb: hex(0x00000038),
            scrollbar_thumb_active: hex(0x0000005c),
            control: hex(0xffffffff),
            control_hover: hex(0xf4f4f7ff),
            card: hex(0xffffffff),
            card_ring: hex(0x0000001f),
            card_drop: hex(0x0000000d),
            send_disabled: hex(0xc9cfdfff),
            send_busy: hex(0x2b2b31ff),
            spinner_track: hex(0xcdd3e0ff),
            tool_error: hex(0xc9372ccc),
            tool_body: hex(0xf4f4f6ff),
            tool_text: hex(0x3a3a42ff),
            added: hex(0x1f7a42ff),
            added_bg: hex(0xe3f4e8ff),
            removed: hex(0xb0342aff),
            removed_bg: hex(0xfbe7e5ff),
            diff_added: hex(0x1c5e34ff),
            diff_removed: hex(0x8c2a22ff),
            menu: hex(0xf6f6f8ff),
            menu_tint: hex(0xf6f6f8db),
            menu_line: hex(0x00000016),
            menu_field: hex(0xffffffff),
            editor_text: hex(0x2a2a2eff),
            editor_code: hex(0xa8336aff),
            selection: hex(0xb3d4ffff),
            inactive_selection: hex(0xdcdce0ff),
            change_flash: hex(0xffcc0066),
            change_mark: hex(0x0a6cf524),
            ghost_waiting: hex(0x3c3c4373),
            found: hex(0xffd60a59),
            found_current: hex(0xff9500a6),
        }
    }

    pub fn dark() -> Self {
        Self {
            text: hex(0xececf0ff),
            muted: hex(0xebebf599),
            faint: hex(0xebebf561),
            hairline: hex(0xffffff16),
            line_strong: hex(0xffffff24),
            accent: hex(0x0a84ffff),
            accent_soft: hex(0x0a84ff2e),
            on_accent: hex(0xffffffff),
            on_accent_muted: hex(0xffffffb3),
            danger: hex(0xff6961ff),
            warning: hex(0xffb340ff),
            pane: hex(0x1f1f22ff),
            chat: hex(0x1c1c1fff),
            toolbar: hex(0x2a2a2dff),
            sidebar: hex(0x222226e6),
            sidebar_edge: hex(0x00000073),
            selected_row: hex(0xffffff1a),
            hover: hex(0xffffff12),
            segment_track: hex(0x7676803d),
            segment_on: hex(0x636366ff),
            segment_ring: hex(0x00000000),
            segment_drop: hex(0x00000059),
            primary_top: hex(0x2d93ffff),
            primary_bottom: hex(0x0a7cf5ff),
            primary_hover_top: hex(0x46a0ffff),
            primary_hover_bottom: hex(0x1f88f7ff),
            primary_ring: hex(0x00000080),
            primary_drop: hex(0x00000040),
            toast: hex(0x323236ff),
            toast_ring: hex(0xffffff1f),
            toast_drop: hex(0x00000080),
            toast_done: hex(0x30d158ff),
            scrollbar_thumb: hex(0xffffff38),
            scrollbar_thumb_active: hex(0xffffff57),
            control: hex(0x3a3a3eff),
            control_hover: hex(0x444448ff),
            card: hex(0x2a2a2eff),
            card_ring: hex(0xffffff1a),
            card_drop: hex(0x0000000d),
            send_disabled: hex(0x3a3a40ff),
            send_busy: hex(0x636366ff),
            spinner_track: hex(0x4a4a52ff),
            tool_error: hex(0xff6961cc),
            tool_body: hex(0x2a2a2eff),
            tool_text: hex(0xd0d0d6ff),
            added: hex(0x32d74bff),
            added_bg: hex(0x32d74b26),
            removed: hex(0xff6961ff),
            removed_bg: hex(0xff696126),
            diff_added: hex(0x7ee08fff),
            diff_removed: hex(0xff8a80ff),
            menu: hex(0x2c2c30ff),
            menu_tint: hex(0x2c2c30db),
            menu_line: hex(0xffffff1f),
            menu_field: hex(0x1f1f22ff),
            editor_text: hex(0xd9d9dfff),
            editor_code: hex(0xff7ab2ff),
            selection: hex(0x0a84ff66),
            inactive_selection: hex(0x3a3a3eff),
            change_flash: hex(0xffd60a40),
            change_mark: hex(0x0a84ff3d),
            ghost_waiting: hex(0xebebf599),
            found: hex(0xffd60a40),
            found_current: hex(0xff9f0a99),
        }
    }

    /// The draft editor's style: [`EditorStyle::default`]'s metrics with
    /// these colours. Other editors override the metrics.
    pub fn editor_style(&self) -> EditorStyle {
        EditorStyle {
            text: self.editor_text,
            heading: self.text,
            code: self.editor_code,
            link: self.accent,
            muted: self.muted,
            faint: self.faint,
            caret: self.accent,
            selection: self.selection,
            inactive_selection: self.inactive_selection,
            flash: self.change_flash,
            marked: self.change_mark,
            ghost_waiting: self.ghost_waiting,
            tracked: self.change_mark.opacity(0.5),
            found: self.found,
            found_current: self.found_current,
            ..EditorStyle::default()
        }
    }
}

/// A colour from `0xRRGGBBAA`.
pub fn hex(value: u32) -> Hsla {
    rgba(value).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduce_transparency_makes_translucent_surfaces_opaque() {
        for dark in [false, true] {
            let tinted = Palette::resolve(dark, false);
            assert!(tinted.sidebar.a < 1. && tinted.menu_tint.a < 1.);
            let opaque = Palette::resolve(dark, true);
            assert_eq!((opaque.sidebar.a, opaque.menu_tint.a), (1., 1.));
        }
    }
}
