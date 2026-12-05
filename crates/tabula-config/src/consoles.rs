//! Console tabs (title + SQL text) restored on the next start.

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::StoreError;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedConsole {
    pub title: String,
    pub text: String,
    /// Database the console worked in, when not the connection's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// `schema.table` the console was opened for from the explorer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// Condition and order typed in a table's data view.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filter: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub order: String,
    /// `ConnectionConfig::identity` of the connection a data view was opened
    /// on: it reloads by itself only on that connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedConsoles {
    #[serde(default)]
    pub active: usize,
    #[serde(default)]
    pub consoles: Vec<SavedConsole>,
}

impl SavedConsoles {
    pub fn default_path() -> PathBuf {
        crate::config_dir().join("consoles.toml")
    }

    /// Load saved consoles; a missing or unreadable file yields none (the
    /// app must start even if this file is damaged). A damaged file is first
    /// copied to `consoles.toml.bak`, since the next save replaces it.
    pub fn load(path: &std::path::Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!("ignoring {}: {e}", path.display());
                crate::store::backup_damaged(path);
                Self::default()
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                tracing::warn!("cannot read {}: {e}", path.display());
                Self::default()
            }
        }
    }

    /// Write atomically (temp file + rename).
    pub fn save(&self, path: &std::path::Path) -> Result<(), StoreError> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_without_a_connection_still_load() {
        let text = "active = 0\n[[consoles]]\ntitle = \"t\"\ntext = \"\"\ntable = \"main.x\"\n";
        let saved: SavedConsoles = toml::from_str(text).unwrap();
        assert_eq!(saved.consoles[0].connection, None);
    }

    #[test]
    fn round_trip_and_damaged_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("consoles.toml");
        assert_eq!(SavedConsoles::load(&path), SavedConsoles::default());

        let saved = SavedConsoles {
            active: 1,
            consoles: vec![
                SavedConsole {
                    title: "Console 1".into(),
                    text: "SELECT 1;\n-- \"quoted\" ''' \n".into(),
                    database: Some("analytics".into()),
                    table: Some("public.orders".into()),
                    filter: "total > 10".into(),
                    order: "id DESC".into(),
                    connection: Some("conn-1".into()),
                },
                SavedConsole {
                    title: "Report".into(),
                    text: String::new(),
                    database: None,
                    table: None,
                    filter: String::new(),
                    order: String::new(),
                    connection: None,
                },
            ],
        };
        saved.save(&path).unwrap();
        assert_eq!(SavedConsoles::load(&path), saved);

        fs::write(&path, "consoles = 3").unwrap();
        assert_eq!(SavedConsoles::load(&path), SavedConsoles::default());
        SavedConsoles::default().save(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("consoles.toml.bak")).unwrap(),
            "consoles = 3"
        );
    }
}
