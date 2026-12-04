//! S17 — Saved query bookmarks (`bookmarks.toml`).
//!
//! Robustness rules:
//! - Only `name` and `sql` are required for an entry; `id` is generated when
//!   missing and `folder` / `tags` default to empty, so hand-written entries
//!   load.
//! - A file that still cannot be parsed is never silently replaced:
//!   [`BookmarkStore::load`] copies it to `bookmarks.toml.bak` and returns
//!   the error, so the caller has no store to save over the user's file.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::StoreError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryBookmark {
    #[serde(default = "crate::new_id")]
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub sql: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkStore {
    #[serde(default)]
    pub bookmarks: Vec<QueryBookmark>,
}

impl BookmarkStore {
    pub fn default_path() -> PathBuf {
        crate::config_dir().join("bookmarks.toml")
    }

    /// Load bookmarks. A missing file is an empty store; an unreadable or
    /// unparsable file is an error (after a copy to `<file>.bak`), never an
    /// empty store that a later [`save`](Self::save) would write over it.
    pub fn load(path: &Path) -> Result<Self, StoreError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(StoreError::Read {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        toml::from_str(&text).map_err(|e| crate::store::parse_error(path, e))
    }

    /// Write atomically (temp file + rename).
    pub fn save(&self, path: &Path) -> Result<(), StoreError> {
        let text = toml::to_string_pretty(self).map_err(|e| StoreError::Parse {
            path: path.to_owned(),
            message: e.to_string(),
        })?;
        crate::store::write_atomic(path, &text)
    }

    pub fn search(&self, query: &str) -> Vec<&QueryBookmark> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return self.bookmarks.iter().collect();
        }
        self.bookmarks
            .iter()
            .filter(|b| {
                b.name.to_lowercase().contains(&q)
                    || b.sql.to_lowercase().contains(&q)
                    || b.tags.iter().any(|t| t.to_lowercase().contains(&q))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_bookmarks_by_name_tag_or_sql() {
        let store = BookmarkStore {
            bookmarks: vec![QueryBookmark {
                id: "1".into(),
                name: "Active users".into(),
                folder: Some("Analytics".into()),
                tags: vec!["users".into(), "daily".into()],
                sql: "SELECT * FROM users WHERE active = true".into(),
            }],
        };
        assert_eq!(store.search("daily").len(), 1);
        assert_eq!(store.search("orders").len(), 0);
    }

    #[test]
    fn hand_written_entry_without_optional_fields_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks.toml");
        std::fs::write(
            &path,
            "[[bookmarks]]\nid='1'\nname='keep me'\nsql='select 1'\ntags=[]\n\n\
             [[bookmarks]]\nname='handwritten'\nsql='select 2'\n",
        )
        .unwrap();
        let mut store = BookmarkStore::load(&path).unwrap();
        assert_eq!(store.bookmarks.len(), 2);
        assert_eq!(store.bookmarks[1].name, "handwritten");
        assert!(store.bookmarks[1].tags.is_empty());
        assert!(!store.bookmarks[1].id.is_empty(), "id is generated");

        store.bookmarks.push(QueryBookmark {
            id: "3".into(),
            name: "new".into(),
            folder: None,
            tags: vec![],
            sql: "x".into(),
        });
        store.save(&path).unwrap();
        let back = BookmarkStore::load(&path).unwrap();
        assert_eq!(back, store);
        let names: Vec<_> = back.bookmarks.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["keep me", "handwritten", "new"]);
    }

    #[test]
    fn damaged_file_is_an_error_and_backed_up_not_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks.toml");
        // The second entry lacks the required `sql`.
        let original = "[[bookmarks]]\nname='keep me'\nsql='select 1'\n\n\
                        [[bookmarks]]\nname='broken'\n";
        std::fs::write(&path, original).unwrap();
        let err = BookmarkStore::load(&path).unwrap_err();
        assert!(matches!(err, StoreError::Parse { .. }), "{err}");
        assert!(err.to_string().contains("bookmarks.toml.bak"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("bookmarks.toml.bak")).unwrap(),
            original
        );
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = BookmarkStore::load(&dir.path().join("none.toml")).unwrap();
        assert!(store.bookmarks.is_empty());
        assert!(!dir.path().join("none.toml.bak").exists());
    }
}
