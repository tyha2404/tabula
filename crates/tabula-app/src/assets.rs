//! Icons the app uses beyond gpui-kit's default component set.

use std::borrow::Cow;

use gpui_kit::{AssetSource, Result, SharedString};

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        Check, Clock, Close, Columns3, Copy, Crosshair, Funnel, Search, X, Database, Download, Eye,
        KeyRound, ListVideo, Network, PanelRight, Play, Plug, Plus, RefreshCw, Server, Settings,
        Square, Table, Trash, Undo2, Unplug, Braces, Hash, Layers, Pencil, Zap
    ]
);

/// The default component icons plus [`ExtraIcons`].
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
