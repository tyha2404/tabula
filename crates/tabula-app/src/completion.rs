//! Code completion for the SQL editors, backed by the metadata cache.

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::component::input::{CompletionProvider, Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    TextEdit,
};
use tabula_sql::ItemKind;

use crate::metadata::Metadata;

/// What a console completes against; the console swaps it when it
/// switches database.
pub struct CompletionTarget {
    pub metadata: Entity<Metadata>,
    /// Schema for unqualified names when it differs from the cache's
    /// default (a MySQL console using another database).
    pub default_schema: Option<String>,
}

pub struct SqlCompletion {
    target: Rc<RefCell<CompletionTarget>>,
}

impl SqlCompletion {
    pub fn new(target: Rc<RefCell<CompletionTarget>>) -> Self {
        Self { target }
    }
}

impl CompletionProvider for SqlCompletion {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let (metadata, default_schema) = {
            let target = self.target.borrow();
            (target.metadata.clone(), target.default_schema.clone())
        };
        let (catalog, dialect) = {
            let meta = metadata.read(cx);
            (meta.catalog(), meta.dialect())
        };
        let sql = text.to_string();
        let result =
            tabula_sql::complete_in(&sql, offset, dialect, &catalog, default_schema.as_deref());
        if !result.missing_schemas.is_empty() {
            // Fetch them now; the next keystroke shows their objects.
            metadata.update(cx, |m, cx| {
                for schema in &result.missing_schemas {
                    m.ensure_schema(schema, cx);
                }
            });
        }

        let range = lsp_types::Range {
            start: text.offset_to_position(result.replace.start),
            end: text.offset_to_position(result.replace.end),
        };
        let typed = sql
            .get(result.replace.clone())
            .unwrap_or_default()
            .to_string();
        let snippet_items: Vec<CompletionItem> = if typed.trim().is_empty() {
            Vec::new()
        } else {
            snippets()
                .completions(&typed)
                .into_iter()
                .map(|s| CompletionItem {
                    kind: Some(CompletionItemKind::SNIPPET),
                    detail: Some(s.description.clone()),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                        range,
                        new_text: expand_snippet(&s.body),
                    })),
                    label: s.trigger.clone(),
                    ..Default::default()
                })
                .collect()
        };
        let items = snippet_items
            .into_iter()
            .chain(result.items.into_iter().map(|item| CompletionItem {
                kind: Some(match item.kind {
                    ItemKind::Column => CompletionItemKind::FIELD,
                    ItemKind::Alias => CompletionItemKind::VARIABLE,
                    ItemKind::Table => CompletionItemKind::CLASS,
                    ItemKind::View => CompletionItemKind::INTERFACE,
                    ItemKind::Schema => CompletionItemKind::MODULE,
                    ItemKind::Function => CompletionItemKind::FUNCTION,
                    ItemKind::Keyword => CompletionItemKind::KEYWORD,
                }),
                detail: Some(item.detail),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range,
                    new_text: item.insert,
                })),
                label: item.label,
                ..Default::default()
            }))
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, cx: &mut App) -> bool {
        if !crate::settings::settings(cx).editor.auto_complete {
            return false;
        }
        let mut chars = new_text.chars();
        matches!(
            (chars.next(), chars.next()),
            (Some(c), None) if c.is_alphanumeric() || c == '_' || c == '.'
        )
    }
}

/// Built-in snippets plus the user's `snippets.toml` (read once).
fn snippets() -> &'static tabula_config::SnippetStore {
    static STORE: std::sync::OnceLock<tabula_config::SnippetStore> = std::sync::OnceLock::new();
    STORE.get_or_init(|| {
        tabula_config::SnippetStore::load_or_default(
            &tabula_config::config_dir().join("snippets.toml"),
        )
    })
}

/// Snippet body with its placeholders replaced by their default text
/// (`${1:table}` → `table`, `$0` / `$1` → nothing). The editor has no
/// tab-stop navigation, so the defaults are left to be edited.
pub fn expand_snippet(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('{') => {
                chars.next();
                let mut inner = String::new();
                let mut depth = 1;
                for c in chars.by_ref() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    inner.push(c);
                }
                if let Some((_, default)) = inner.split_once(':') {
                    out.push_str(&expand_snippet(default));
                }
            }
            Some(d) if d.is_ascii_digit() => {
                while chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                    chars.next();
                }
            }
            _ => out.push('$'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::expand_snippet;

    #[test]
    fn expands_placeholders_to_defaults() {
        assert_eq!(
            expand_snippet("SELECT ${1:*}\nFROM ${2:table}$0"),
            "SELECT *\nFROM table"
        );
        assert_eq!(expand_snippet("a $1 b ${2} c $$"), "a  b  c $$");
        assert_eq!(expand_snippet("x ${1:f(${2:y})}"), "x f(y)");
    }
}
