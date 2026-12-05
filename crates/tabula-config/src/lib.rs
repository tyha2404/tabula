//! Persistent application state: saved connections (TOML file), their
//! passwords (OS keychain), console tabs, query history and settings.

mod bookmarks;
mod consoles;
mod history;
mod secrets;
mod settings;
mod snippets;
mod store;

pub use bookmarks::{BookmarkStore, QueryBookmark};
pub use consoles::{SavedConsole, SavedConsoles};
pub use history::{CellText, ChangeRecord, History, HistoryEntry, RowChange};
pub use secrets::{KeyringSecrets, MemorySecrets, SecretStore};
pub use settings::{
    AiProviderChoice, AiSettings, Appearance, EditorSettings, HistorySettings, QuerySettings,
    Settings, SshSettings, ThemeChoice, WindowState,
};
pub use snippets::{Snippet, SnippetStore};
pub use store::{ConnectionStore, StoreError, new_id};

use std::path::PathBuf;

/// Keychain key of a connection's SSH password or key passphrase (the
/// database password is stored under the connection id itself).
pub fn ssh_secret_key(connection_id: &str) -> String {
    format!("{connection_id}#ssh")
}

/// Directory holding Tabula's configuration files.
///
/// `TABULA_CONFIG_DIR` overrides the platform default
/// (`~/.config/tabula` on Linux, `~/Library/Application Support/tabula` on macOS,
/// `%APPDATA%\tabula` on Windows).
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TABULA_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tabula")
}
