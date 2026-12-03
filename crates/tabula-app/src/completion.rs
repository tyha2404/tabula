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
        let items = result
            .items
            .into_iter()
            .map(|item| CompletionItem {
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
            })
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
