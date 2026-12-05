//! The app's images: its icon, served beside the shared icons in
//! [`draftmux_ui::assets`].

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

pub use draftmux_ui::assets::*;

pub const APP_ICON: &str = "app-icon.png";
const APP_ICON_PNG: &[u8] = include_bytes!("../../../macos/app-icon.png");

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == APP_ICON {
            return Ok(Some(Cow::Borrowed(APP_ICON_PNG)));
        }
        draftmux_ui::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut names = draftmux_ui::assets::Assets.list(path)?;
        if APP_ICON.starts_with(path) {
            names.insert(0, SharedString::new_static(APP_ICON));
        }
        Ok(names)
    }
}
