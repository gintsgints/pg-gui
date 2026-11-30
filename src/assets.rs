//! The app's asset source: gpui-kit's component icon bundle plus the extra
//! Lucide icons pg-gui draws itself.
//!
//! `gpui_kit_assets::Assets` embeds only the icons gpui-component's own
//! controls use; `icon_assets!` embeds just the ones listed here on top, so
//! the binary does not carry the whole catalog.

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

gpui_kit_assets::icon_assets!(
    ExtraIcons,
    [
        ArrowDownAZ,
        Columns3,
        Database,
        Eye,
        FileCode,
        KeyRound,
        Layers,
        ListOrdered,
        SquareFunction,
        Table,
        Type,
        Zap
    ]
);

/// The extra icons, falling back to the component bundle for every other
/// path.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let mut paths = gpui_kit_assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
