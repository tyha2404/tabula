//! Live templates / SQL snippets stored in `snippets.toml`.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    pub trigger: String,
    pub description: String,
    pub body: String,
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

    pub fn load_or_default(path: &Path) -> Self {
        let mut store = Self::builtin_defaults();
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(user) = toml::from_str::<SnippetStore>(&text) {
                for s in user.snippets {
                    if let Some(existing) =
                        store.snippets.iter_mut().find(|x| x.trigger == s.trigger)
                    {
                        *existing = s;
                    } else {
                        store.snippets.push(s);
                    }
                }
            }
        }
        store
    }

    pub fn expand(&self, trigger: &str) -> Option<&str> {
        self.snippets
            .iter()
            .find(|s| s.trigger.eq_ignore_ascii_case(trigger))
            .map(|s| s.body.as_str())
    }
}
