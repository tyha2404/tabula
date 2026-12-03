//! SQL inspections returning diagnostics with spans and optional quick fixes.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::parser::parse_statement;
use crate::{Catalog, Dialect, Lexer, Token, TokenKind, split};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickFix {
    pub title: String,
    pub span: Range<usize>,
    pub replacement: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub span: Range<usize>,
    pub severity: Severity,
    pub message: String,
    pub code: &'static str,
    pub quick_fix: Option<QuickFix>,
}

pub fn inspect(
    sql: &str,
    dialect: Dialect,
    catalog: Option<&Catalog>,
    default_schema: Option<&str>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for stmt in split(sql, dialect) {
        let base = stmt.range.start;
        let parsed = parse_statement(&stmt.text, dialect);

        for err in &parsed.errors {
            diagnostics.push(Diagnostic {
                span: (base + err.span.start)..(base + err.span.end),
                severity: Severity::Error,
                message: err.message.clone(),
                code: "syntax-error",
                quick_fix: None,
            });
        }

        if parsed.is_update_or_delete && !parsed.has_where {
            diagnostics.push(Diagnostic {
                span: stmt.range.clone(),
                severity: Severity::Warning,
                message: "UPDATE/DELETE without WHERE clause affects all rows".to_string(),
                code: "missing-where",
                quick_fix: None,
            });
        }

        if parsed.is_insert_select && parsed.column_refs.iter().any(|c| c.is_star) {
            if let Some(star) = parsed.column_refs.iter().find(|c| c.is_star) {
                diagnostics.push(Diagnostic {
                    span: (base + star.span.start)..(base + star.span.end),
                    severity: Severity::Warning,
                    message: "Avoid SELECT * in INSERT ... SELECT".to_string(),
                    code: "insert-select-star",
                    quick_fix: None,
                });
            }
        }

        // Check `= NULL` / `!= NULL` / `<> NULL`
        inspect_null_comparisons(&stmt.text, dialect, base, &mut diagnostics);

        // Duplicate aliases
        let mut seen_aliases: HashSet<String> = HashSet::new();
        for tref in &parsed.table_refs {
            let effective = tref
                .alias
                .as_deref()
                .unwrap_or(&tref.table)
                .to_ascii_lowercase();
            let span = tref.alias_span.as_ref().unwrap_or(&tref.table_span);
            if !seen_aliases.insert(effective.clone()) {
                diagnostics.push(Diagnostic {
                    span: (base + span.start)..(base + span.end),
                    severity: Severity::Warning,
                    message: format!("Duplicate table alias '{effective}'"),
                    code: "duplicate-alias",
                    quick_fix: None,
                });
            }
        }

        // Metadata-aware checks: unknown table, unknown column, ambiguous column
        if let Some(cat) = catalog {
            if !cat.schemas.is_empty() {
                let mut resolved_tables: HashMap<String, Vec<String>> = HashMap::new();
                for tref in &parsed.table_refs {
                    if tref.is_cte {
                        continue;
                    }
                    let schema_name = tref.schema.as_deref().or(default_schema);
                    if let Some(table_meta) = find_table_in_catalog(cat, schema_name, &tref.table) {
                        let key = tref
                            .alias
                            .as_deref()
                            .unwrap_or(&tref.table)
                            .to_ascii_lowercase();
                        let cols = table_meta.columns.iter().map(|c| c.name.clone()).collect();
                        resolved_tables.insert(key, cols);
                    } else if schema_name.is_none_or(|s| {
                        cat.schemas.iter().any(|sc| sc.name.eq_ignore_ascii_case(s))
                    }) {
                        diagnostics.push(Diagnostic {
                            span: (base + tref.table_span.start)..(base + tref.table_span.end),
                            severity: Severity::Error,
                            message: format!("Unknown table '{}'", tref.table),
                            code: "unknown-table",
                            quick_fix: None,
                        });
                    }
                }

                for cref in &parsed.column_refs {
                    if cref.is_star {
                        continue;
                    }
                    if let Some(qual) = &cref.qualifier {
                        let key = qual.to_ascii_lowercase();
                        if let Some(cols) = resolved_tables.get(&key) {
                            if !cols.iter().any(|c| c.eq_ignore_ascii_case(&cref.column)) {
                                diagnostics.push(Diagnostic {
                                    span: (base + cref.column_span.start)
                                        ..(base + cref.column_span.end),
                                    severity: Severity::Error,
                                    message: format!("Unknown column '{}.{}'", qual, cref.column),
                                    code: "unknown-column",
                                    quick_fix: None,
                                });
                            }
                        }
                    } else if !resolved_tables.is_empty() {
                        let matches: usize = resolved_tables
                            .values()
                            .filter(|cols| {
                                cols.iter().any(|c| c.eq_ignore_ascii_case(&cref.column))
                            })
                            .count();
                        if matches == 0 {
                            diagnostics.push(Diagnostic {
                                span: (base + cref.column_span.start)
                                    ..(base + cref.column_span.end),
                                severity: Severity::Error,
                                message: format!("Unknown column '{}'", cref.column),
                                code: "unknown-column",
                                quick_fix: None,
                            });
                        } else if matches > 1 {
                            diagnostics.push(Diagnostic {
                                span: (base + cref.column_span.start)
                                    ..(base + cref.column_span.end),
                                severity: Severity::Warning,
                                message: format!("Ambiguous column '{}'", cref.column),
                                code: "ambiguous-column",
                                quick_fix: None,
                            });
                        }
                    }
                }
            }
        }
    }
    diagnostics
}

fn find_table_in_catalog<'a>(
    cat: &'a Catalog,
    schema: Option<&str>,
    table: &str,
) -> Option<&'a crate::TableMeta> {
    if let Some(s) = schema {
        cat.schemas
            .iter()
            .find(|sc| sc.name.eq_ignore_ascii_case(s))
            .and_then(|sc| {
                sc.tables
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .find(|t| t.name.eq_ignore_ascii_case(table))
            })
    } else {
        cat.schemas
            .iter()
            .flat_map(|sc| sc.tables.as_deref().unwrap_or(&[]).iter())
            .find(|t| t.name.eq_ignore_ascii_case(table))
    }
}

fn inspect_null_comparisons(
    sql: &str,
    dialect: Dialect,
    base: usize,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let tokens: Vec<Token> = Lexer::new(sql, dialect)
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .collect();

    for w in tokens.windows(2) {
        if w[0].kind == TokenKind::Punct
            && w[1].kind == TokenKind::Word
            && w[1].text(sql).eq_ignore_ascii_case("NULL")
        {
            let (replacement, msg) = match w[0].text(sql) {
                "=" => ("IS NULL", "Use 'IS NULL' instead of '= NULL'"),
                "!=" | "<>" => ("IS NOT NULL", "Use 'IS NOT NULL' instead of '!= NULL'"),
                _ => continue,
            };
            let span = (base + w[0].range.start)..(base + w[1].range.end);
            diagnostics.push(Diagnostic {
                span: span.clone(),
                severity: Severity::Warning,
                message: msg.to_string(),
                code: "null-comparison",
                quick_fix: Some(QuickFix {
                    title: format!("Replace with {replacement}"),
                    span,
                    replacement: replacement.to_string(),
                }),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ColumnMeta, SchemaMeta, TableMeta};

    fn sample_catalog() -> Catalog {
        Catalog {
            default_schema: None,
            schemas: vec![SchemaMeta {
                name: "public".to_string(),
                tables: Some(vec![
                    TableMeta {
                        name: "users".to_string(),
                        view: false,
                        columns: vec![
                            ColumnMeta {
                                name: "id".to_string(),
                                type_name: "int".to_string(),
                                nullable: false,
                                primary_key: false,
                            },
                            ColumnMeta {
                                name: "name".to_string(),
                                type_name: "text".to_string(),
                                nullable: true,
                                primary_key: false,
                            },
                        ],
                    },
                    TableMeta {
                        name: "orders".to_string(),
                        view: false,
                        columns: vec![
                            ColumnMeta {
                                name: "id".to_string(),
                                type_name: "int".to_string(),
                                nullable: false,
                                primary_key: false,
                            },
                            ColumnMeta {
                                name: "user_id".to_string(),
                                type_name: "int".to_string(),
                                nullable: false,
                                primary_key: false,
                            },
                        ],
                    },
                ]),
            }],
        }
    }

    #[test]
    fn detects_unknown_column_and_table() {
        let cat = sample_catalog();
        let diags = inspect(
            "SELECT nope FROM users",
            Dialect::Postgres,
            Some(&cat),
            Some("public"),
        );
        assert!(
            diags
                .iter()
                .any(|d| d.code == "unknown-column" && d.message.contains("nope"))
        );

        let diags2 = inspect(
            "SELECT id FROM ghost",
            Dialect::Postgres,
            Some(&cat),
            Some("public"),
        );
        assert!(
            diags2
                .iter()
                .any(|d| d.code == "unknown-table" && d.message.contains("ghost"))
        );
    }

    #[test]
    fn detects_null_comparison_and_missing_where() {
        let diags = inspect(
            "DELETE FROM users; SELECT * FROM users WHERE name = NULL",
            Dialect::Postgres,
            None,
            None,
        );
        assert!(diags.iter().any(|d| d.code == "missing-where"));
        let null_diag = diags.iter().find(|d| d.code == "null-comparison").unwrap();
        assert_eq!(null_diag.quick_fix.as_ref().unwrap().replacement, "IS NULL");
    }
}
