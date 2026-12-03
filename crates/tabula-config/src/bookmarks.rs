//! S17 — Saved query bookmarks and connection environment tags.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryBookmark {
    pub id: String,
    pub name: String,
    pub folder: Option<String>,
    pub tags: Vec<String>,
    pub sql: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkStore {
    #[serde(default)]
    pub bookmarks: Vec<QueryBookmark>,
}

impl BookmarkStore {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(path, text)
    }

    pub fn search(&self, query: &str) -> Vec<&QueryBookmark> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.bookmarks.iter().collect();
        }
        self.bookmarks
            .iter()
            .filter(|b| {
                b.name.to_ascii_lowercase().contains(&q)
                    || b.sql.to_ascii_lowercase().contains(&q)
                    || b.tags.iter().any(|t| t.to_ascii_lowercase().contains(&q))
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
}
