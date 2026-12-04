use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tabula_core::ConnectionConfig;

const FILE_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot write {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
    #[error("{path} is not a valid Tabula file: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{path} was written by a newer Tabula (format version {version})")]
    Version { path: PathBuf, version: u32 },
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    #[serde(default)]
    connections: Vec<ConnectionConfig>,
}

/// Saved connections, persisted as `connections.toml`.
///
/// Passwords are never written here; see [`crate::SecretStore`].
#[derive(Debug, Clone)]
pub struct ConnectionStore {
    path: PathBuf,
    connections: Vec<ConnectionConfig>,
}

impl ConnectionStore {
    /// Load the store from `<config_dir>/connections.toml`.
    pub fn load_default() -> Result<Self, StoreError> {
        Self::load(crate::config_dir().join("connections.toml"))
    }

    /// Load the store from `path`; a missing file is an empty store.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let path = path.into();
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    path,
                    connections: Vec::new(),
                });
            }
            Err(source) => return Err(StoreError::Read { path, source }),
        };
        let file: File = toml::from_str(&text).map_err(|e| parse_error(&path, e))?;
        if file.version > FILE_VERSION {
            return Err(StoreError::Version {
                path,
                version: file.version,
            });
        }
        let mut connections = file.connections;
        for c in &mut connections {
            if c.id.is_empty() {
                c.id = new_id();
            }
            c.password = None;
        }
        Ok(Self { path, connections })
    }

    /// An empty store that is never written to disk (`save` is a no-op
    /// until a path is set). Used when the config file cannot be read.
    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::new(),
            connections: Vec::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Connections sorted by group, then name.
    pub fn list(&self) -> Vec<&ConnectionConfig> {
        let mut list: Vec<_> = self.connections.iter().collect();
        list.sort_by_cached_key(|c| {
            (
                c.group.clone().unwrap_or_default().to_lowercase(),
                c.display_name().to_lowercase(),
            )
        });
        list
    }

    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&ConnectionConfig> {
        self.connections.iter().find(|c| c.id == id)
    }

    /// Insert or replace a connection, assigning an id if it has none.
    /// Returns the id. The password field is dropped.
    pub fn upsert(&mut self, mut config: ConnectionConfig) -> String {
        if config.id.is_empty() {
            config.id = new_id();
        }
        config.password = None;
        let id = config.id.clone();
        match self.connections.iter_mut().find(|c| c.id == id) {
            Some(existing) => *existing = config,
            None => self.connections.push(config),
        }
        id
    }

    pub fn remove(&mut self, id: &str) -> Option<ConnectionConfig> {
        let ix = self.connections.iter().position(|c| c.id == id)?;
        Some(self.connections.remove(ix))
    }

    /// Copy a connection under a new id and "(copy)" name. Returns the new id.
    pub fn duplicate(&mut self, id: &str) -> Option<String> {
        let mut copy = self.get(id)?.clone();
        copy.id = new_id();
        copy.name = format!("{} (copy)", copy.display_name());
        Some(self.upsert(copy))
    }

    /// Write the file atomically (temp file + rename).
    pub fn save(&self) -> Result<(), StoreError> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let write_err = |source| StoreError::Write {
            path: self.path.clone(),
            source,
        };
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(write_err)?;
        }
        let file = File {
            version: FILE_VERSION,
            connections: self.connections.clone(),
        };
        let text = toml::to_string_pretty(&file).map_err(|e| StoreError::Parse {
            path: self.path.clone(),
            message: e.to_string(),
        })?;
        let tmp = self.path.with_extension("toml.tmp");
        fs::write(&tmp, text).map_err(write_err)?;
        restrict_permissions(&tmp);
        fs::rename(&tmp, &self.path).map_err(write_err)?;
        Ok(())
    }
}

/// A fresh connection id.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Copy a file that could not be parsed to `<file>.bak` (e.g.
/// `bookmarks.toml.bak`) before anything may overwrite it. The backup always
/// holds the most recent damaged content. Returns the backup path.
pub(crate) fn backup_damaged(path: &Path) -> Option<PathBuf> {
    let bak = backup_path(path);
    match fs::copy(path, &bak) {
        Ok(_) => {
            restrict_permissions(&bak);
            tracing::warn!("backed up damaged {} to {}", path.display(), bak.display());
            Some(bak)
        }
        Err(e) => {
            tracing::warn!("cannot back up {}: {e}", path.display());
            None
        }
    }
}

/// `<file>.bak` next to `path`.
pub(crate) fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".bak");
    PathBuf::from(name)
}

/// Write `text` to `path` atomically (temp file + rename), private to the user.
pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<(), StoreError> {
    let write_err = |source| StoreError::Write {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(write_err)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, text).map_err(write_err)?;
    restrict_permissions(&tmp);
    fs::rename(&tmp, path).map_err(write_err)
}

/// Parse error for `path`, after backing the file up to `<file>.bak`.
pub(crate) fn parse_error(path: &Path, message: impl std::fmt::Display) -> StoreError {
    let backup = backup_damaged(path);
    StoreError::Parse {
        path: path.to_owned(),
        message: match backup {
            Some(bak) => format!("{message} (a copy was kept in {})", bak.display()),
            None => message.to_string(),
        },
    }
}

/// The file holds host names and user names: keep it private to the user.
pub(crate) fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
            tracing::warn!("cannot restrict permissions of {}: {e}", path.display());
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use tabula_core::{DriverKind, Environment, SslMode};

    use super::*;

    fn sample() -> ConnectionConfig {
        let mut c =
            ConnectionConfig::from_url("postgres://app:secret@db.local:5433/sales?sslmode=require")
                .unwrap();
        c.name = "Sales".into();
        c.group = Some("Prod".into());
        c.environment = Environment::Production;
        c.remember_password = true;
        c.read_only = true;
        c
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::load(dir.path().join("connections.toml")).unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn round_trip_without_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/connections.toml");
        let mut store = ConnectionStore::load(&path).unwrap();
        let id = store.upsert(sample());
        store.save().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("secret"), "password leaked:\n{text}");
        assert!(text.contains("ssl_mode = \"require\""), "{text}");

        let loaded = ConnectionStore::load(&path).unwrap();
        let c = loaded.get(&id).unwrap();
        assert_eq!(c.name, "Sales");
        assert_eq!(c.port, Some(5433));
        assert_eq!(c.ssl_mode, SslMode::Require);
        assert_eq!(c.environment, Environment::Production);
        assert!(c.read_only && c.remember_password);
        assert_eq!(c.password, None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn upsert_duplicate_remove_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ConnectionStore::load(dir.path().join("c.toml")).unwrap();
        let id = store.upsert(sample());

        let mut edited = store.get(&id).unwrap().clone();
        edited.name = "Sales EU".into();
        assert_eq!(store.upsert(edited), id);
        assert_eq!(store.list().len(), 1);

        let copy = store.duplicate(&id).unwrap();
        assert_ne!(copy, id);
        assert_eq!(store.get(&copy).unwrap().name, "Sales EU (copy)");

        let mut local = ConnectionConfig::new(DriverKind::Sqlite);
        local.database = Some("/tmp/a.db".into());
        store.upsert(local);
        // No group sorts first, then the "Prod" group by name.
        let names: Vec<_> = store.list().iter().map(|c| c.display_name()).collect();
        assert_eq!(names, ["/tmp/a.db", "Sales EU", "Sales EU (copy)"]);

        assert!(store.remove(&id).is_some());
        assert!(store.get(&id).is_none());
    }

    #[test]
    fn rejects_newer_format_and_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        fs::write(&path, "version = 99\n").unwrap();
        assert!(matches!(
            ConnectionStore::load(&path),
            Err(StoreError::Version { .. })
        ));
        fs::write(&path, "not toml [").unwrap();
        assert!(matches!(
            ConnectionStore::load(&path),
            Err(StoreError::Parse { .. })
        ));
    }
}
