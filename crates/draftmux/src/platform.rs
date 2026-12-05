use gpui::App;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, msg_send};
use objc2_app_kit::NSApplication;
use objc2_foundation::{NSBundle, NSString};

pub use draftmux_ui::system::reduce_motion;

/// The label of a button that reveals a path in the file manager.
pub const REVEAL_LABEL: &str = "Show in Finder";

/// Whether this app is the active one. Focus moving between its own
/// windows, such as into a popup panel, leaves it active.
pub fn app_active(_cx: &mut App) -> bool {
    MainThreadMarker::new().is_some_and(|mtm| NSApplication::sharedApplication(mtm).isActive())
}

/// Whether LaunchServices started this process as its app (Finder, the
/// Dock, `open -a`). LaunchServices sets `__CFBundleIdentifier` to the
/// launched app's identifier; a shell passes on its terminal's.
pub fn launched_as_app() -> bool {
    let Some(launched) = std::env::var_os("__CFBundleIdentifier") else {
        return false;
    };
    NSBundle::mainBundle()
        .bundleIdentifier()
        .is_some_and(|own| launched.to_str() == Some(&own.to_string()))
}

use objc2_app_kit::{
    NSPasteboard, NSPasteboardTypeHTML, NSPasteboardTypeRTF, NSPasteboardTypeString,
};
use objc2_foundation::NSData;

use crate::copy::Flavours;
pub fn write_flavours(flavours: &Flavours, _: &mut App) -> bool {
    write_pasteboard(&NSPasteboard::generalPasteboard(), flavours);
    true
}
fn write_pasteboard(pasteboard: &NSPasteboard, flavours: &Flavours) {
    pasteboard.clearContents();
    let html = NSString::from_str(&flavours.html);
    let rtf = NSData::with_bytes(flavours.rtf.as_bytes());
    let plain = NSString::from_str(&flavours.plain);
    // SAFETY: AppKit's pasteboard type constants are immutable statics.
    unsafe {
        pasteboard.setString_forType(&html, NSPasteboardTypeHTML);
        pasteboard.setData_forType(Some(&rtf), NSPasteboardTypeRTF);
        pasteboard.setString_forType(&plain, NSPasteboardTypeString);
    }
    if let Some(chromium) = &flavours.chromium {
        let kind = NSString::from_str("org.chromium.web-custom-data");
        pasteboard.setData_forType(Some(&NSData::with_bytes(chromium)), &kind);
    }
}

pub fn window_options(options: gpui::WindowOptions) -> gpui::WindowOptions {
    options
}
pub fn toolbar_items(_: &draftmux_ui::theme::Palette) -> Option<gpui::AnyElement> {
    None
}
pub fn menu_color(palette: &draftmux_ui::theme::Palette) -> gpui::Hsla {
    palette.menu_tint
}
/// The corner radius the window server gives pop-up windows on macOS 26.
pub const POPUP_RADIUS: f32 = 14.;

pub fn popup_background() -> gpui::WindowBackgroundAppearance {
    gpui::WindowBackgroundAppearance::Blurred
}

/// Keeps `window` drawn as an inactive window while it has the keyboard. The
/// window server gives a key window a deeper shadow, too heavy for a small
/// pop-up with a text field; this keeps the inactive window's lighter one.
///
/// AppKit has no public switch for it, so `window`'s class gets overrides of
/// the private methods that report an active appearance. gpui shares that
/// class among its panels, which in draftmux are only pop-ups.
pub fn keep_inactive_appearance(window: &gpui::Window) {
    use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    extern "C-unwind" fn inactive(_: &AnyObject, _: Sel) -> Bool {
        Bool::NO
    }

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: gpui's AppKit handle points at the window's live content view
    // and this runs on the main thread that owns it. `inactive` matches the
    // `-(BOOL)` signature of the methods it overrides, and adding a method
    // the class already has leaves it unchanged.
    unsafe {
        let view = handle.ns_view.as_ptr().cast::<AnyObject>();
        let ns_window: *mut AnyObject = msg_send![view, window];
        if ns_window.is_null() {
            return;
        }
        // `class`, unlike the runtime's, sees through a KVO subclass.
        let class: *const AnyClass = msg_send![ns_window, class];
        let imp: Imp = std::mem::transmute(inactive as extern "C-unwind" fn(_, _) -> _);
        for sel in [
            objc2::sel!(_hasActiveAppearance),
            objc2::sel!(_hasActiveAppearanceIgnoringKeyFocus),
            objc2::sel!(_hasKeyAppearance),
        ] {
            objc2::ffi::class_addMethod(class.cast_mut(), sel, imp, c"B@:".as_ptr());
        }
        let _: () = msg_send![ns_window, invalidateShadow];
    }
}

/// A pop-up's AppKit window, kept to move it with [`move_popup`].
pub struct NativeWindow(Retained<objc2::runtime::AnyObject>);

/// Sets up `window` as a pop-up that grows from its top edge, or else its
/// bottom, and returns it for [`move_popup`].
///
/// It opens and closes without AppKit's fade, and if it shows a frame while
/// it resizes, the frame stays pinned to that edge at its own size instead
/// of stretching to the new one.
pub fn prepare_popup(window: &gpui::Window, keep_top: bool) -> Option<NativeWindow> {
    use objc2::runtime::AnyObject;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: gpui's AppKit handle points at the window's live content view,
    // and this runs on the main thread that owns it. Retaining the window
    // keeps it valid to message after it closes.
    unsafe {
        let view = handle.ns_view.as_ptr().cast::<AnyObject>();
        let ns_window: *mut AnyObject = msg_send![view, window];
        let ns_window = Retained::retain(ns_window)?;
        // NSWindowAnimationBehaviorNone.
        let _: () = msg_send![&*ns_window, setAnimationBehavior: 2isize];
        let window = NativeWindow(ns_window);
        window.keep_edge(keep_top);
        Some(window)
    }
}

impl NativeWindow {
    /// Pins a frame shown at another size to the window's top edge, or else
    /// its bottom.
    fn keep_edge(&self, keep_top: bool) {
        use objc2::runtime::AnyObject;

        // The names of `kCAGravityTopLeft` and `kCAGravityBottomLeft`; the
        // view's layer isn't flipped, so they name the edges as seen.
        let gravity = NSString::from_str(if keep_top { "topLeft" } else { "bottomLeft" });
        // SAFETY: the retained window is valid to message on the main
        // thread, and its content view's backing layer is gpui's Metal layer.
        unsafe {
            let view: *mut AnyObject = msg_send![&*self.0, contentView];
            if view.is_null() {
                return;
            }
            let layer: *mut AnyObject = msg_send![view, layer];
            if !layer.is_null() {
                let _: () = msg_send![layer, setContentsGravity: &*gravity];
            }
        }
    }
}

/// Moves a pop-up at once from `from` to `to`, in gpui's screen
/// coordinates, and draws it at its new size before the move shows. A
/// frame shown at another size stays pinned to its top edge if `keep_top`,
/// or else its bottom.
///
/// gpui resizes a window later and draws it at the new size after that, so
/// for a frame it would show its old contents in the new size. Call this
/// outside gpui's updates: drawing the window needs the app.
pub fn move_popup(
    window: &NativeWindow,
    from: gpui::Bounds<gpui::Pixels>,
    to: gpui::Bounds<gpui::Pixels>,
    keep_top: bool,
) {
    use objc2::runtime::Bool;
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    window.keep_edge(keep_top);
    let f = |pixels: gpui::Pixels| f64::from(pixels.as_f32());
    // SAFETY: the retained window is valid to message on the main thread.
    unsafe {
        let frame: NSRect = msg_send![&*window.0, frame];
        // AppKit's frame origin is its bottom left, and its y axis points up.
        let origin = NSPoint::new(
            frame.origin.x + f(to.left() - from.left()),
            frame.origin.y - f(to.bottom() - from.bottom()),
        );
        let frame = NSRect::new(origin, NSSize::new(f(to.size.width), f(to.size.height)));
        let _: () = msg_send![&*window.0, setFrame: frame, display: Bool::YES];
    }
}

pub fn frame(
    content: gpui::AnyElement,
    _: &mut gpui::Window,
    _: &mut App,
    _: Box<dyn gpui::Action>,
    _: &'static str,
) -> gpui::AnyElement {
    content
}

#[cfg(test)]
mod tests {
    use objc2_app_kit::{
        NSPasteboard, NSPasteboardTypeHTML, NSPasteboardTypeRTF, NSPasteboardTypeString,
    };
    use objc2_foundation::NSString;

    use super::write_pasteboard;
    use crate::copy::slack_flavours;

    #[test]
    fn slack_flavours_round_trip() {
        // A private named pasteboard, so the test never touches the user's.
        let name = NSString::from_str(&format!("draftmux.test.{}", std::process::id()));
        let pasteboard = NSPasteboard::pasteboardWithName(&name);
        let doc = markup::slack::parse("**Hi** `code` :tada:\n- one\n- two\n");
        let flavours = slack_flavours(&doc);
        write_pasteboard(&pasteboard, &flavours);
        // SAFETY: AppKit's pasteboard type constants are immutable statics.
        let (html, rtf, plain) = unsafe {
            (
                pasteboard.stringForType(NSPasteboardTypeHTML),
                pasteboard.dataForType(NSPasteboardTypeRTF),
                pasteboard.stringForType(NSPasteboardTypeString),
            )
        };
        // SAFETY: `releaseGlobally` takes no arguments and returns nothing.
        let () = unsafe { objc2::msg_send![&*pasteboard, releaseGlobally] };
        assert_eq!(html.unwrap().to_string(), flavours.html);
        assert_eq!(rtf.unwrap().to_vec(), flavours.rtf.into_bytes());
        assert_eq!(plain.unwrap().to_string(), flavours.plain);
        assert_eq!(flavours.plain, "Hi code 🎉\n• one\n• two");
    }
}
