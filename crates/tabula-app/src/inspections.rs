//! Editor intelligence for the consoles: inspections shown as diagnostics
//! (underline + tooltip) and code actions (Alt+Enter / Ctrl+.) offering
//! the inspections' quick fixes and the refactorings (expand `*`, qualify
//! columns, format the statement).

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::base::input::{Diagnostic as EditorDiagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{CodeActionProvider, EditorState, RopeExt as _};
use gpui_kit::*;
use lsp_types::CodeAction;
use tabula_sql::{Catalog, Dialect, Severity};

use crate::completion::CompletionTarget;

/// What the inspections check against, read from the console's
/// completion target.
fn context(
    target: &Rc<RefCell<CompletionTarget>>,
    cx: &App,
) -> (Dialect, std::sync::Arc<Catalog>, Option<String>) {
    let target = target.borrow();
    let meta = target.metadata.read(cx);
    (
        meta.dialect(),
        meta.catalog(),
        target.default_schema.clone(),
    )
}

/// Recompute the diagnostics of `editor`.
pub fn refresh_diagnostics(
    editor: &Entity<EditorState>,
    target: &Rc<RefCell<CompletionTarget>>,
    cx: &mut App,
) {
    let (dialect, catalog, default_schema) = context(target, cx);
    editor.update(cx, |e, cx| {
        let text = e.text().clone();
        let sql = text.to_string();
        // Only check against a catalog that has loaded something.
        let catalog = (!catalog.schemas.is_empty()).then_some(&*catalog);
        let found = tabula_sql::inspect(&sql, dialect, catalog, default_schema.as_deref());
        let Some(set) = e.diagnostics_mut() else {
            return;
        };
        set.reset(&text);
        for d in found {
            let range = clamp(&d.span, sql.len());
            let start = text.offset_to_position(range.start);
            let end = text.offset_to_position(range.end);
            set.push(
                EditorDiagnostic::new(start..end, d.message)
                    .with_severity(match d.severity {
                        Severity::Error => DiagnosticSeverity::Error,
                        Severity::Warning => DiagnosticSeverity::Warning,
                        Severity::Info => DiagnosticSeverity::Info,
                    })
                    .with_code(d.code)
                    .with_source("tabula"),
            );
        }
        cx.notify();
    });
}

fn clamp(span: &Range<usize>, len: usize) -> Range<usize> {
    span.start.min(len)..span.end.min(len).max(span.start.min(len))
}

/// One edit a code action applies: replace `range` with `text`.
#[derive(serde::Serialize, serde::Deserialize)]
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

pub struct SqlCodeActions {
    target: Rc<RefCell<CompletionTarget>>,
}

impl SqlCodeActions {
    pub fn new(target: Rc<RefCell<CompletionTarget>>) -> Self {
        Self { target }
    }
}

fn action(title: impl Into<String>, start: usize, end: usize, text: String) -> CodeAction {
    CodeAction {
        title: title.into(),
        data: serde_json::to_value(Edit { start, end, text }).ok(),
        ..Default::default()
    }
}

/// The code actions available at `range` of `sql`.
pub fn actions_at(
    sql: &str,
    range: Range<usize>,
    dialect: Dialect,
    catalog: &Catalog,
    default_schema: Option<&str>,
) -> Vec<CodeAction> {
    let mut out = Vec::new();
    let cursor = range.start.min(sql.len());
    let has_catalog = !catalog.schemas.is_empty();
    // Quick fixes of the inspections touching the cursor.
    for d in tabula_sql::inspect(sql, dialect, has_catalog.then_some(catalog), default_schema) {
        if let Some(fix) = d.quick_fix
            && d.span.start <= range.end
            && range.start <= d.span.end
        {
            let span = clamp(&fix.span, sql.len());
            out.push(action(fix.title, span.start, span.end, fix.replacement));
        }
    }
    let Some(stmt) = tabula_sql::statement_at(sql, cursor, dialect) else {
        return out;
    };
    let stmt_range = stmt.range.clone();
    if has_catalog {
        if let Some(expanded) =
            tabula_sql::expand_star(sql, cursor, dialect, catalog, default_schema)
            && expanded != sql
        {
            out.push(action("Expand * into columns", 0, sql.len(), expanded));
        }
        let qualified = tabula_sql::qualify_columns(&stmt.text, dialect, catalog, default_schema);
        if qualified != stmt.text {
            out.push(action(
                "Qualify columns",
                stmt_range.start,
                stmt_range.end,
                qualified,
            ));
        }
    }
    let formatted =
        tabula_sql::format_sql(&stmt.text, dialect, &tabula_sql::FormatOptions::default());
    if formatted.trim() != stmt.text.trim() {
        out.push(action(
            "Format statement",
            stmt_range.start,
            stmt_range.end,
            formatted.trim().to_owned(),
        ));
    }
    out
}

impl CodeActionProvider for SqlCodeActions {
    fn id(&self) -> SharedString {
        "tabula-sql".into()
    }

    fn code_actions(
        &self,
        state: Entity<EditorState>,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<CodeAction>>> {
        let (dialect, catalog, default_schema) = context(&self.target, cx);
        let sql = state.read(cx).value().to_string();
        Task::ready(Ok(actions_at(
            &sql,
            range,
            dialect,
            &catalog,
            default_schema.as_deref(),
        )))
    }

    fn perform_code_action(
        &self,
        state: Entity<EditorState>,
        action: CodeAction,
        _push_to_history: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        let Some(edit) = action
            .data
            .and_then(|d| serde_json::from_value::<Edit>(d).ok())
        else {
            return Task::ready(Ok(()));
        };
        // Called while the editor is being updated: edit it right after.
        window.defer(cx, move |window, cx| {
            state.update(cx, |e, cx| {
                let len = e.value().len();
                let (start, end) = (edit.start.min(len), edit.end.min(len));
                // Select the range and replace it: one undoable edit.
                e.set_selected_range(start..end, cx);
                e.replace(edit.text, window, cx);
            });
        });
        Task::ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::{Edit, actions_at};
    use tabula_sql::{Catalog, ColumnMeta, Dialect, SchemaMeta, TableMeta};

    fn catalog() -> Catalog {
        Catalog {
            schemas: vec![SchemaMeta {
                name: "public".into(),
                tables: Some(vec![TableMeta {
                    name: "users".into(),
                    columns: vec![
                        ColumnMeta {
                            name: "id".into(),
                            type_name: "int".into(),
                            ..Default::default()
                        },
                        ColumnMeta {
                            name: "name".into(),
                            type_name: "text".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }]),
            }],
            default_schema: Some("public".into()),
        }
    }

    fn titles(sql: &str, at: usize) -> Vec<String> {
        actions_at(sql, at..at, Dialect::Postgres, &catalog(), None)
            .into_iter()
            .map(|a| a.title)
            .collect()
    }

    #[test]
    fn offers_quick_fix_and_refactors() {
        let sql = "select * from users where name = null";
        let t = titles(sql, 33);
        assert!(t.iter().any(|t| t.contains("IS NULL")), "{t:?}");
        let t = titles(sql, 7);
        assert!(t.contains(&"Expand * into columns".to_string()), "{t:?}");
        assert!(t.contains(&"Format statement".to_string()), "{t:?}");
    }

    #[test]
    fn quick_fix_replacement_is_applicable() {
        let sql = "select id from users where name != null";
        let fix = actions_at(sql, 35..35, Dialect::Postgres, &catalog(), None)
            .into_iter()
            .find(|a| a.title.contains("NULL"))
            .unwrap();
        let edit: Edit = serde_json::from_value(fix.data.unwrap()).unwrap();
        let mut out = sql.to_string();
        out.replace_range(edit.start..edit.end, &edit.text);
        assert_eq!(out, "select id from users where name IS NOT NULL");
    }
}
