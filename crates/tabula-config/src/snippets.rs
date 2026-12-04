//! Live templates / SQL snippets stored in `snippets.toml`.
//!
//! Matching rule: triggers are compared **case-insensitively** (Unicode
//! lowercase, surrounding whitespace ignored) everywhere: a user snippet
//! `SEL` overrides the built-in `sel`, [`SnippetStore::expand`] finds it for
//! `sel`, `Sel` or `SEL`, and [`SnippetStore::completions`] matches typed
//! prefixes the same way. When the user file defines the same trigger twice,
//! the last definition wins.
//!
//! A user file that cannot be parsed is copied to `snippets.toml.bak` and
//! reported by [`SnippetStore::load`]; it is never overwritten.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::StoreError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    pub trigger: String,
    #[serde(default)]
    pub description: String,
    pub body: String,
}

impl Snippet {
    /// Whether `trigger` names this snippet (case-insensitive, trimmed).
    pub fn matches(&self, trigger: &str) -> bool {
        normalize(&self.trigger) == normalize(trigger)
    }
}

fn normalize(trigger: &str) -> String {
    trigger.trim().to_lowercase()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetStore {
    #[serde(default)]
    pub snippets: Vec<Snippet>,
}

impl SnippetStore {
    pub fn builtin_defaults() -> Self {
        Self {
            snippets: vec![
                Snippet {
                    trigger: "sel".to_string(),
                    description: "SELECT ... FROM ... WHERE".to_string(),
                    body: "SELECT ${1:*}\nFROM ${2:table}\nWHERE ${3:1 = 1};".to_string(),
                },
                Snippet {
                    trigger: "ins".to_string(),
                    description: "INSERT INTO ... VALUES".to_string(),
                    body: "INSERT INTO ${1:table} (${2:col1, col2})\nVALUES (${3:val1, val2});"
                        .to_string(),
                },
                Snippet {
                    trigger: "upd".to_string(),
                    description: "UPDATE ... SET ... WHERE".to_string(),
                    body: "UPDATE ${1:table}\nSET ${2:col} = ${3:val}\nWHERE ${4:id = 1};"
                        .to_string(),
                },
                Snippet {
                    trigger: "join".to_string(),
                    description: "INNER JOIN ... ON".to_string(),
                    body: "JOIN ${1:table} ${2:t} ON ${2:t}.${3:id} = ${4:other_id}".to_string(),
                },
            ],
        }
    }

    /// Built-in snippets overridden / extended by the user file at `path`.
    /// A missing file gives the built-ins; a damaged one is an error (after a
    /// copy to `<file>.bak`).
    pub fn load(path: &Path) -> Result<Self, StoreError> {
        let mut store = Self::builtin_defaults();
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(store),
            Err(source) => {
                return Err(StoreError::Read {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        let user: SnippetStore =
            toml::from_str(&text).map_err(|e| crate::store::parse_error(path, e))?;
        for s in user.snippets {
            store.upsert(s);
        }
        Ok(store)
    }

    /// Like [`load`](Self::load), but a damaged or unreadable user file only
    /// logs a warning and yields the built-ins (the file is kept, with a
    /// `.bak` copy).
    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_else(|e| {
            tracing::warn!("ignoring user snippets: {e}");
            Self::builtin_defaults()
        })
    }

    /// Add `snippet`, replacing any snippet with the same trigger (compared
    /// case-insensitively).
    pub fn upsert(&mut self, snippet: Snippet) {
        match self
            .snippets
            .iter_mut()
            .find(|x| x.matches(&snippet.trigger))
        {
            Some(existing) => *existing = snippet,
            None => self.snippets.push(snippet),
        }
    }

    /// Body of the snippet whose trigger is `trigger` (case-insensitive).
    pub fn expand(&self, trigger: &str) -> Option<&str> {
        self.snippets
            .iter()
            .find(|s| s.matches(trigger))
            .map(|s| s.body.as_str())
    }

    /// Snippets whose trigger starts with `prefix` (case-insensitive), in
    /// store order. An empty prefix matches every snippet.
    pub fn completions(&self, prefix: &str) -> Vec<&Snippet> {
        let prefix = normalize(prefix);
        self.snippets
            .iter()
            .filter(|s| normalize(&s.trigger).starts_with(&prefix))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &tempfile::TempDir, text: &str) -> std::path::PathBuf {
        let path = dir.path().join("snippets.toml");
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn missing_file_gives_builtins() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnippetStore::load(&dir.path().join("snippets.toml")).unwrap();
        assert_eq!(store, SnippetStore::builtin_defaults());
        assert!(store.expand("sel").unwrap().starts_with("SELECT"));
    }

    #[test]
    fn user_override_applies_regardless_of_case() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            &dir,
            "[[snippets]]\ntrigger='SEL'\ndescription='mine'\nbody='MY SELECT'\n",
        );
        let store = SnippetStore::load_or_default(&path);
        assert_eq!(store.expand("SEL"), Some("MY SELECT"));
        assert_eq!(store.expand("sel"), Some("MY SELECT"));
        assert_eq!(store.expand("Sel"), Some("MY SELECT"));
        // Replaced in place, not added next to the built-in.
        assert_eq!(
            store.snippets.len(),
            SnippetStore::builtin_defaults().snippets.len()
        );
        assert_eq!(store.snippets[0].description, "mine");
    }

    #[test]
    fn user_snippets_are_added_and_description_is_optional() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            &dir,
            "[[snippets]]\ntrigger='cnt'\nbody='SELECT COUNT(*) FROM ${1:t};'\n\n\
             [[snippets]]\ntrigger='Cnt'\nbody='second wins'\n",
        );
        let store = SnippetStore::load(&path).unwrap();
        assert_eq!(store.expand("CNT"), Some("second wins"));
        assert_eq!(
            store.snippets.len(),
            SnippetStore::builtin_defaults().snippets.len() + 1
        );
        assert_eq!(store.snippets.last().unwrap().description, "");
    }

    #[test]
    fn completions_match_prefix_case_insensitively() {
        let store = SnippetStore::builtin_defaults();
        let triggers = |p: &str| -> Vec<String> {
            store
                .completions(p)
                .iter()
                .map(|s| s.trigger.clone())
                .collect()
        };
        assert_eq!(triggers("S"), ["sel"]);
        assert_eq!(triggers("  jO"), ["join"]);
        assert_eq!(triggers("x"), Vec::<String>::new());
        assert_eq!(triggers("").len(), store.snippets.len());
        assert_eq!(store.expand("nope"), None);
    }

    #[test]
    fn damaged_file_is_reported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let original = "[[snippets]]\ntrigger='x'\n"; // no body
        let path = write(&dir, original);
        let err = SnippetStore::load(&path).unwrap_err();
        assert!(matches!(err, StoreError::Parse { .. }), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("snippets.toml.bak")).unwrap(),
            original
        );
        // The lenient loader still gives the built-ins.
        assert_eq!(
            SnippetStore::load_or_default(&path),
            SnippetStore::builtin_defaults()
        );
    }
}
