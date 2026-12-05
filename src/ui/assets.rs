use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

/// Serves gpui-component's stock art unchanged. tty7 no longer draws any icon
/// of its own, so every name resolves through the stock set.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        gpui_component_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_component_assets::Assets.list(path)
    }
}
