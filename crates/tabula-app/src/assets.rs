//! Icons the app uses beyond gpui-kit's default component set.

use std::borrow::Cow;

use gpui_kit::component::Icon;
use gpui_kit::{AssetSource, Hsla, Result, SharedString, Styled as _, rgb};
use tabula_core::DriverKind;

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        Check,
        Clock,
        Close,
        Columns3,
        Copy,
        Crosshair,
        Funnel,
        Search,
        X,
        Database,
        Download,
        Eye,
        KeyRound,
        ListVideo,
        Network,
        PanelRight,
        Play,
        Plug,
        Plus,
        RefreshCw,
        Server,
        Settings,
        Square,
        Table,
        Trash,
        Undo2,
        Unplug,
        Braces,
        Hash,
        Layers,
        Pencil,
        Zap,
        Code,
        SquareTerminal,
        ArrowUpRight,
        ChevronDown,
        ChevronRight,
        Sparkles
    ]
);

/// The default component icons plus [`ExtraIcons`].
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = driver_svg(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.extend(
            DRIVER_ICONS
                .iter()
                .map(|(p, _)| *p)
                .filter(|p| p.starts_with(path))
                .map(SharedString::from),
        );
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

/// Official monochrome database logos (Simple Icons, CC0), tinted at render time.
const DRIVER_ICONS: [(&str, &[u8]); 3] = [
    (
        "icons/db/postgres.svg",
        include_bytes!("../assets/icons/db/postgres.svg"),
    ),
    (
        "icons/db/mysql.svg",
        include_bytes!("../assets/icons/db/mysql.svg"),
    ),
    (
        "icons/db/sqlite.svg",
        include_bytes!("../assets/icons/db/sqlite.svg"),
    ),
];

fn driver_svg(path: &str) -> Option<&'static [u8]> {
    DRIVER_ICONS
        .iter()
        .find(|(p, _)| *p == path)
        .map(|(_, b)| *b)
}

fn driver_icon_path(kind: DriverKind) -> &'static str {
    match kind {
        DriverKind::Postgres => DRIVER_ICONS[0].0,
        DriverKind::MySql => DRIVER_ICONS[1].0,
        DriverKind::Sqlite => DRIVER_ICONS[2].0,
    }
}

/// The brand tint for a database family's logo.
pub fn driver_color(kind: DriverKind) -> Hsla {
    match kind {
        DriverKind::Postgres => rgb(0x4F81B8).into(),
        DriverKind::MySql => rgb(0xC26A00).into(),
        DriverKind::Sqlite => rgb(0x0F80CC).into(),
    }
}

/// The logo of a database family, in its brand colour.
pub fn driver_icon(kind: DriverKind) -> Icon {
    Icon::default()
        .path(driver_icon_path(kind))
        .text_color(driver_color(kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_driver_has_a_loadable_logo() {
        for kind in DriverKind::ALL {
            let bytes = AppAssets.load(driver_icon_path(kind)).unwrap().unwrap();
            assert!(std::str::from_utf8(&bytes).unwrap().contains("<svg"));
        }
    }
}
