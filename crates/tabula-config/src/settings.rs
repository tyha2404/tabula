//! Application settings (`settings.toml`). Every field has a default, so an
//! old or partial file keeps working and unknown keys are ignored.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::StoreError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    /// Follow the desktop's light / dark preference.
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    pub const ALL: [ThemeChoice; 3] = [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark];
}

impl std::fmt::Display for ThemeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ThemeChoice::System => "System",
            ThemeChoice::Light => "Light",
            ThemeChoice::Dark => "Dark",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub theme: ThemeChoice,
    /// Base UI font size in pixels.
    pub ui_font_size: f32,
    /// SQL editor and grid font size in pixels.
    pub editor_font_size: f32,
    /// Monospace font family; empty means the platform default.
    pub editor_font_family: String,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::System,
            ui_font_size: 14.0,
            editor_font_size: 13.0,
            editor_font_family: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorSettings {
    pub line_numbers: bool,
    pub soft_wrap: bool,
    /// Show completions while typing (Ctrl+Space works either way).
    pub auto_complete: bool,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            line_numbers: true,
            soft_wrap: false,
            auto_complete: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuerySettings {
    /// Rows fetched when a table is opened from the explorer.
    pub open_table_limit: u32,
    /// Ask before UPDATE/DELETE without WHERE, DROP, TRUNCATE...
    pub confirm_dangerous: bool,
    /// Ask before any write on a Production connection.
    pub confirm_production_writes: bool,
    /// New consoles start in manual-transaction mode.
    pub manual_transactions: bool,
    /// Saving an edited row also checks the edited columns still hold the
    /// values that were loaded (optimistic locking).
    pub detect_concurrent_changes: bool,
    /// Open tables as a console (SQL editor above the grid) instead of the
    /// data view.
    pub open_tables_as_console: bool,
    /// Rows a query result keeps in memory; the rest are skipped (use
    /// Export to get every row). `0` = no limit.
    pub max_result_rows: u32,
    /// Warn when a transaction has been open this many minutes (it may be
    /// holding locks). `0` = never.
    pub transaction_warn_minutes: u32,
    /// Count every matching row (`COUNT(*)`) when paging on the server.
    /// Off: the count runs only when asked, since on a large table it scans
    /// the whole table.
    pub auto_count_rows: bool,
}

impl Default for QuerySettings {
    fn default() -> Self {
        Self {
            open_table_limit: 500,
            confirm_dangerous: true,
            confirm_production_writes: true,
            manual_transactions: false,
            detect_concurrent_changes: true,
            open_tables_as_console: false,
            max_result_rows: 100_000,
            transaction_warn_minutes: 5,
            auto_count_rows: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistorySettings {
    /// Record executed statements.
    pub enabled: bool,
}

impl Default for HistorySettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshSettings {
    /// Trust (and remember) the key of an SSH host seen for the first time.
    /// When off, only hosts already in a known_hosts file are accepted.
    pub trust_new_hosts: bool,
}

impl Default for SshSettings {
    fn default() -> Self {
        Self {
            trust_new_hosts: true,
        }
    }
}

/// Supported AI API providers (stored in `settings.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiProviderChoice {
    #[default]
    Anthropic,
    Google,
    Openai,
    Local,
}

impl AiProviderChoice {
    pub const ALL: [AiProviderChoice; 4] = [
        AiProviderChoice::Anthropic,
        AiProviderChoice::Google,
        AiProviderChoice::Openai,
        AiProviderChoice::Local,
    ];
}

/// AI assistant. Off until the user turns it on; the API key lives in the
/// keychain, never here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    pub enabled: bool,
    pub provider: AiProviderChoice,
    pub model: String,
    /// `low` | `medium` | `high`.
    pub effort: String,
    /// Optional custom base URL (empty uses the provider's default endpoint).
    pub base_url: String,
    /// Allow requests while connected to a Production connection.
    pub allow_production: bool,
    /// Send table and column names as context (never row data).
    pub send_schema: bool,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: AiProviderChoice::Anthropic,
            model: "claude-opus-5-5".into(),
            effort: "medium".into(),
            base_url: String::new(),
            allow_production: false,
            send_schema: true,
        }
    }
}

/// Main window size, restored on the next start.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    pub editor: EditorSettings,
    pub query: QuerySettings,
    pub history: HistorySettings,
    pub ssh: SshSettings,
    pub ai: AiSettings,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowState>,
}

impl Settings {
    pub fn default_path() -> PathBuf {
        crate::config_dir().join("settings.toml")
    }

    /// Load settings; a missing file gives the defaults, a damaged one too
    /// (with the reason, so the app can tell the user). A damaged file is
    /// first copied to `settings.toml.bak`, since the next save replaces it.
    pub fn load(path: &Path) -> (Self, Option<String>) {
        match fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<Self>(&text) {
                Ok(settings) => (settings.sanitized(), None),
                Err(e) => {
                    let message = match crate::store::backup_damaged(path) {
                        Some(bak) => format!(
                            "{}: {e} (a copy was kept in {})",
                            path.display(),
                            bak.display()
                        ),
                        None => format!("{}: {e}", path.display()),
                    };
                    tracing::warn!("ignoring {message}");
                    (Self::default(), Some(message))
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (Self::default(), None),
            Err(e) => (Self::default(), Some(format!("{}: {e}", path.display()))),
        }
    }

    /// Clamp values to something usable (a hand-edited file may hold anything).
    pub fn sanitized(mut self) -> Self {
        let a = &mut self.appearance;
        a.ui_font_size = clamp_or(a.ui_font_size, 10.0, 24.0, 14.0);
        a.editor_font_size = clamp_or(a.editor_font_size, 8.0, 32.0, 13.0);
        a.editor_font_family = a.editor_font_family.trim().to_owned();
        self.query.open_table_limit = self.query.open_table_limit.clamp(1, 1_000_000);
        if self.query.max_result_rows != 0 {
            self.query.max_result_rows = self.query.max_result_rows.clamp(1_000, 10_000_000);
        }
        self.query.transaction_warn_minutes = self.query.transaction_warn_minutes.min(24 * 60);
        let ai = &mut self.ai;
        ai.model = ai.model.trim().to_owned();
        ai.base_url = ai.base_url.trim().to_owned();
        if ai.model.is_empty() && ai.provider == AiProviderChoice::Anthropic {
            ai.model = AiSettings::default().model;
        }
        if !matches!(
            ai.effort.as_str(),
            "low" | "medium" | "high" | "xhigh" | "max"
        ) {
            ai.effort = AiSettings::default().effort;
        }
        if let Some(w) = &mut self.window {
            w.width = clamp_or(w.width, 640.0, 10_000.0, 1280.0);
            w.height = clamp_or(w.height, 400.0, 10_000.0, 800.0);
        }
        self
    }

    /// Write atomically (temp file + rename).
    pub fn save(&self, path: &Path) -> Result<(), StoreError> {
        let write_err = |source| StoreError::Write {
            path: path.to_owned(),
            source,
        };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(write_err)?;
        }
        let text = toml::to_string_pretty(self).map_err(|e| StoreError::Parse {
            path: path.to_owned(),
            message: e.to_string(),
        })?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, text).map_err(write_err)?;
        crate::store::restrict_permissions(&tmp);
        fs::rename(&tmp, path).map_err(write_err)
    }
}

fn clamp_or(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_partial_and_damaged_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        assert_eq!(Settings::load(&path), (Settings::default(), None));

        // A partial file keeps the other defaults; unknown keys are ignored.
        fs::write(
            &path,
            "[appearance]\ntheme = \"dark\"\neditor_font_size = 99\n[future]\nx = 1\n",
        )
        .unwrap();
        let (s, err) = Settings::load(&path);
        assert!(err.is_none());
        assert_eq!(s.appearance.theme, ThemeChoice::Dark);
        assert_eq!(s.appearance.editor_font_size, 32.0); // clamped
        assert_eq!(s.query, QuerySettings::default());

        fs::write(&path, "appearance = 5").unwrap();
        let (s, err) = Settings::load(&path);
        assert_eq!(s, Settings::default());
        assert!(err.unwrap().contains("settings.toml.bak"));
        // The damaged file survives the next save in the backup.
        s.save(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("settings.toml.bak")).unwrap(),
            "appearance = 5"
        );
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let mut s = Settings::default();
        s.appearance.theme = ThemeChoice::Light;
        s.appearance.editor_font_family = "JetBrains Mono".into();
        s.query.open_table_limit = 1000;
        s.editor.soft_wrap = true;
        s.ssh.trust_new_hosts = false;
        s.window = Some(WindowState {
            width: 1400.0,
            height: 900.0,
            maximized: true,
        });
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), (s, None));
    }
}
