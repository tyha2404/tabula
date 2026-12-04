//! SQL inspections returning diagnostics with spans and optional quick fixes.

use std::collections::HashSet;
use std::ops::Range;

use crate::parser::{ParsedStatement, TableRef, TableRefKind, parse_statement};
use crate::{Catalog, Dialect, Lexer, TableMeta, Token, TokenKind, split};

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

/// How a table reference resolved against the catalog.
pub(crate) enum Resolved {
    /// Columns are known.
    Columns(Vec<String>),
    /// The table is not in the catalog (an unknown-table diagnostic applies).
    Unknown,
    /// Columns cannot be determined (table function, `SELECT *` CTE, unloaded schema...).
    Opaque,
}

/// Resolve every table reference of `parsed`, indexed like `parsed.table_refs`.
pub(crate) fn resolve_tables(
    parsed: &ParsedStatement,
    cat: &Catalog,
    default_schema: Option<&str>,
) -> Vec<Resolved> {
    let default_schema = default_schema.or(cat.default_schema.as_deref());
    parsed
        .table_refs
        .iter()
        .map(|tref| match tref.kind {
            TableRefKind::Table => {
                let schema = tref.schema.as_deref().or(default_schema);
                if let Some(tm) = find_table_in_catalog(cat, schema, &tref.table) {
                    Resolved::Columns(tm.columns.iter().map(|c| c.name.clone()).collect())
                } else {
                    match schema {
                        // A schema we know nothing about, or one not loaded yet.
                        Some(s) => match cat
                            .schemas
                            .iter()
                            .find(|sc| sc.name.eq_ignore_ascii_case(s))
                        {
                            Some(sc) if sc.tables.is_some() => Resolved::Unknown,
                            _ => Resolved::Opaque,
                        },
                        None => Resolved::Unknown,
                    }
                }
            }
            TableRefKind::Cte | TableRefKind::Derived(_) => match parsed.source_columns(tref) {
                Some(cols) => Resolved::Columns(cols),
                None => Resolved::Opaque,
            },
            TableRefKind::Function => Resolved::Opaque,
        })
        .collect()
}

/// Outcome of resolving an unqualified column name.
pub(crate) enum ColumnMatch<'a> {
    /// Exactly one table in the nearest scope has it.
    One(&'a TableRef),
    Ambiguous,
    /// No visible table has it, and every visible table is known.
    NotFound,
    /// Cannot tell (some visible table has unknown columns, or there are none).
    Unknown,
}

/// Resolve an unqualified column seen from `scope`: the nearest scope with a
/// table that has the column wins (correlated subqueries see outer tables).
pub(crate) fn match_column<'a>(
    parsed: &'a ParsedStatement,
    resolved: &[Resolved],
    scope: usize,
    column: &str,
) -> ColumnMatch<'a> {
    let mut saw_table = false;
    for s in parsed.scope_chain(scope) {
        let mut matches = Vec::new();
        for (ix, tref) in parsed.table_refs.iter().enumerate() {
            if tref.scope != s {
                continue;
            }
            saw_table = true;
            match &resolved[ix] {
                Resolved::Columns(cols) => {
                    if cols.iter().any(|c| c.eq_ignore_ascii_case(column)) {
                        matches.push(tref);
                    }
                }
                Resolved::Unknown | Resolved::Opaque => return ColumnMatch::Unknown,
            }
        }
        match matches.len() {
            0 => continue,
            1 => return ColumnMatch::One(matches[0]),
            _ => return ColumnMatch::Ambiguous,
        }
    }
    if saw_table {
        ColumnMatch::NotFound
    } else {
        ColumnMatch::Unknown
    }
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
        let at = |span: &Range<usize>| (base + span.start)..(base + span.end);

        for err in &parsed.errors {
            diagnostics.push(Diagnostic {
                span: at(&err.span),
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

        if parsed.is_insert_select
            && let Some(star) = parsed.column_refs.iter().find(|c| c.is_star)
        {
            diagnostics.push(Diagnostic {
                span: at(&star.span),
                severity: Severity::Warning,
                message: "Avoid SELECT * in INSERT ... SELECT".to_string(),
                code: "insert-select-star",
                quick_fix: None,
            });
        }

        // Check `= NULL` / `!= NULL` / `<> NULL`
        inspect_null_comparisons(&stmt.text, dialect, base, &mut diagnostics);

        // Duplicate aliases (per query block)
        let mut seen_aliases: HashSet<(usize, String)> = HashSet::new();
        for tref in &parsed.table_refs {
            let effective = tref.exposed_name().to_ascii_lowercase();
            if effective.is_empty() {
                continue;
            }
            if !seen_aliases.insert((tref.scope, effective.clone())) {
                diagnostics.push(Diagnostic {
                    span: at(tref.exposed_span()),
                    severity: Severity::Warning,
                    message: format!("Duplicate table alias '{effective}'"),
                    code: "duplicate-alias",
                    quick_fix: None,
                });
            }
        }

        // Metadata-aware checks: unknown table, unknown column, ambiguous column
        let Some(cat) = catalog.filter(|c| !c.schemas.is_empty()) else {
            continue;
        };
        let resolved = resolve_tables(&parsed, cat, default_schema);
        for (tref, res) in parsed.table_refs.iter().zip(&resolved) {
            if matches!(res, Resolved::Unknown) {
                diagnostics.push(Diagnostic {
                    span: at(&tref.table_span),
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
                let Some(tref) = parsed.resolve_qualifier(cref.scope, qual) else {
                    continue;
                };
                let ix = parsed
                    .table_refs
                    .iter()
                    .position(|t| std::ptr::eq(t, tref))
                    .unwrap_or(usize::MAX);
                if let Some(Resolved::Columns(cols)) = resolved.get(ix)
                    && !cols.iter().any(|c| c.eq_ignore_ascii_case(&cref.column))
                {
                    diagnostics.push(Diagnostic {
                        span: at(&cref.column_span),
                        severity: Severity::Error,
                        message: format!("Unknown column '{}.{}'", qual, cref.column),
                        code: "unknown-column",
                        quick_fix: None,
                    });
                }
                continue;
            }
            if is_select_alias_ref(&parsed, cref) {
                continue;
            }
            match match_column(&parsed, &resolved, cref.scope, &cref.column) {
                ColumnMatch::NotFound => diagnostics.push(Diagnostic {
                    span: at(&cref.column_span),
                    severity: Severity::Error,
                    message: format!("Unknown column '{}'", cref.column),
                    code: "unknown-column",
                    quick_fix: None,
                }),
                ColumnMatch::Ambiguous => diagnostics.push(Diagnostic {
                    span: at(&cref.column_span),
                    severity: Severity::Warning,
                    message: format!("Ambiguous column '{}'", cref.column),
                    code: "ambiguous-column",
                    quick_fix: None,
                }),
                ColumnMatch::One(_) | ColumnMatch::Unknown => {}
            }
        }
    }
    diagnostics
}

/// An unqualified reference outside the select list to one of its scope's
/// select-list aliases (`SELECT x AS total ... ORDER BY total`).
pub(crate) fn is_select_alias_ref(parsed: &ParsedStatement, cref: &crate::ColumnRef) -> bool {
    cref.qualifier.is_none()
        && !cref.in_select_list
        && !cref.is_assignment_target
        && parsed.scopes.get(cref.scope).is_some_and(|s| {
            s.column_aliases
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&cref.column))
        })
}

pub(crate) fn find_table_in_catalog<'a>(
    cat: &'a Catalog,
    schema: Option<&str>,
    table: &str,
) -> Option<&'a TableMeta> {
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
    let text = |i: usize| tokens[i].text(sql);
    let glued = |a: usize, b: usize| tokens[a].range.end == tokens[b].range.start;

    // Track `SET a = ..., b = ...` so assignments are not mistaken for comparisons.
    let mut depth = 0usize;
    let mut set_depth: Option<usize> = None;
    let mut assignment_start = false;
    let mut assignments: HashSet<usize> = HashSet::new();
    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind == TokenKind::Punct {
            match text(i) {
                "(" => depth += 1,
                ")" => {
                    depth = depth.saturating_sub(1);
                    if set_depth.is_some_and(|d| depth < d) {
                        set_depth = None;
                    }
                }
                "," if set_depth == Some(depth) => assignment_start = true,
                "=" if set_depth == Some(depth) && assignment_start => {
                    assignments.insert(i);
                    assignment_start = false;
                }
                _ => {}
            }
            continue;
        }
        if tok.kind == TokenKind::Word {
            let w = text(i).to_ascii_uppercase();
            let prev = (i > 0).then(|| text(i - 1).to_ascii_uppercase());
            match w.as_str() {
                "SET" => {
                    set_depth = Some(depth);
                    assignment_start = true;
                    continue;
                }
                // MySQL `ON DUPLICATE KEY UPDATE a = 1`
                "UPDATE" if prev.as_deref() == Some("KEY") => {
                    set_depth = Some(depth);
                    assignment_start = true;
                    continue;
                }
                "WHERE" | "FROM" | "RETURNING" | "LIMIT" | "ORDER" | "SELECT" | "VALUES"
                    if set_depth == Some(depth) =>
                {
                    set_depth = None;
                }
                _ => {}
            }
        }
    }

    for i in 1..tokens.len() {
        if !(tokens[i].kind == TokenKind::Word && text(i).eq_ignore_ascii_case("NULL")) {
            continue;
        }
        let op_end = i - 1;
        if tokens[op_end].kind != TokenKind::Punct {
            continue;
        }
        // Gather the operator characters glued together before NULL.
        let mut op_start = op_end;
        while op_start > 0
            && tokens[op_start - 1].kind == TokenKind::Punct
            && glued(op_start - 1, op_start)
            && matches!(text(op_start - 1), "!" | "<" | ">" | "=" | ":")
        {
            op_start -= 1;
        }
        let op: String = (op_start..=op_end).map(text).collect();
        let (replacement, msg) = match op.as_str() {
            "=" | "==" => {
                if assignments.contains(&op_end) {
                    continue;
                }
                ("IS NULL", "Use 'IS NULL' instead of '= NULL'")
            }
            "!=" => ("IS NOT NULL", "Use 'IS NOT NULL' instead of '!= NULL'"),
            "<>" => ("IS NOT NULL", "Use 'IS NOT NULL' instead of '<> NULL'"),
            _ => continue,
        };
        let span = (base + tokens[op_start].range.start)..(base + tokens[i].range.end);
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

    fn codes(sql: &str, d: Dialect, cat: Option<&Catalog>) -> Vec<(&'static str, String)> {
        inspect(sql, d, cat, Some("public"))
            .into_iter()
            .map(|x| (x.code, sql[x.span].to_string()))
            .collect()
    }

    fn apply_null_fix(sql: &str) -> String {
        let diags = inspect(sql, Dialect::Postgres, None, None);
        let fix = diags
            .iter()
            .find(|d| d.code == "null-comparison")
            .and_then(|d| d.quick_fix.clone())
            .expect("null-comparison fix");
        let mut out = sql.to_string();
        out.replace_range(fix.span, &fix.replacement);
        out
    }

    #[test]
    fn null_comparison_fixes_multi_char_operators() {
        assert_eq!(
            apply_null_fix("SELECT * FROM users WHERE name != NULL"),
            "SELECT * FROM users WHERE name IS NOT NULL"
        );
        assert_eq!(
            apply_null_fix("SELECT * FROM users WHERE name <> NULL"),
            "SELECT * FROM users WHERE name IS NOT NULL"
        );
        assert_eq!(
            apply_null_fix("SELECT * FROM users WHERE name = NULL"),
            "SELECT * FROM users WHERE name IS NULL"
        );
        // `>=`, `<=` and MySQL `<=>` are not rewritten.
        for sql in [
            "SELECT 1 WHERE a >= NULL",
            "SELECT 1 WHERE a <= NULL",
            "SELECT 1 WHERE a <=> NULL",
        ] {
            assert!(
                inspect(sql, Dialect::MySql, None, None)
                    .iter()
                    .all(|d| d.code != "null-comparison"),
                "{sql}"
            );
        }
    }

    #[test]
    fn set_assignments_are_not_null_comparisons() {
        let n = |sql: &str, d: Dialect| {
            inspect(sql, d, None, None)
                .iter()
                .filter(|x| x.code == "null-comparison")
                .count()
        };
        assert_eq!(
            n(
                "UPDATE users SET name = NULL WHERE id = 1",
                Dialect::Postgres
            ),
            0
        );
        assert_eq!(
            n("UPDATE users SET id = 1, name = NULL", Dialect::Postgres),
            0
        );
        assert_eq!(
            n(
                "UPDATE users SET name = NULL WHERE name = NULL",
                Dialect::Postgres
            ),
            1
        );
        assert_eq!(
            n(
                "UPDATE users SET name = (SELECT 1 WHERE x = NULL)",
                Dialect::Postgres
            ),
            1
        );
        assert_eq!(
            n(
                "INSERT INTO users (id) VALUES (1) ON DUPLICATE KEY UPDATE name = NULL",
                Dialect::MySql
            ),
            0
        );
        assert_eq!(n("SET @x = NULL", Dialect::MySql), 0);
    }

    #[test]
    fn no_false_positives_around_subqueries() {
        let cat = sample_catalog();
        for sql in [
            "SELECT * FROM users",
            "SELECT count(*) FROM users",
            "SELECT * FROM users WHERE id IN (SELECT user_id FROM orders) AND name = 'x'",
            "SELECT (SELECT max(id) FROM orders) AS m FROM users",
            "SELECT * FROM users WHERE id IN (SELECT id FROM users)",
            "SELECT id AS x FROM users ORDER BY x",
            "SELECT count(*) total FROM users",
            "SELECT id FROM users WHERE id = 1 AND name::text = 'a'",
            "SELECT * FROM users FOR UPDATE",
            "CREATE TABLE z (b int REFERENCES users ON DELETE CASCADE)",
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)",
            "SELECT id FROM users UNION SELECT id FROM users",
            "SELECT extract(year FROM id) FROM users",
            "INSERT INTO users (id, name) SELECT id, name FROM users ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name",
        ] {
            let d = codes(sql, Dialect::Postgres, Some(&cat));
            assert!(d.is_empty(), "{sql}: {d:?}");
        }
        let d = codes(
            "INSERT INTO users (id) VALUES (1) ON DUPLICATE KEY UPDATE id = 2",
            Dialect::MySql,
            Some(&cat),
        );
        assert!(d.is_empty(), "{d:?}");
        // Real problems inside subqueries are still found.
        let d = codes(
            "SELECT * FROM users WHERE id IN (SELECT nope FROM orders)",
            Dialect::Postgres,
            Some(&cat),
        );
        assert_eq!(d, vec![("unknown-column", "nope".to_string())]);
    }

    #[test]
    fn cte_columns_are_known() {
        let cat = sample_catalog();
        let d = codes(
            "WITH c AS (SELECT 1 AS x) SELECT x FROM c JOIN users ON true",
            Dialect::Postgres,
            Some(&cat),
        );
        assert!(d.is_empty(), "{d:?}");
        let d = codes(
            "WITH c (a, b) AS (SELECT 1, 2) SELECT c.a, b FROM c",
            Dialect::Postgres,
            Some(&cat),
        );
        assert!(d.is_empty(), "{d:?}");
        let d = codes(
            "WITH c AS (SELECT id FROM users) SELECT c.id, c.nope FROM c",
            Dialect::Postgres,
            Some(&cat),
        );
        assert_eq!(d, vec![("unknown-column", "nope".to_string())]);
    }

    #[test]
    fn catalog_default_schema_is_used() {
        let col = |n: &str| ColumnMeta {
            name: n.to_string(),
            type_name: "int".to_string(),
            nullable: true,
            primary_key: false,
        };
        let cat = Catalog {
            default_schema: Some("app".to_string()),
            schemas: vec![
                SchemaMeta {
                    name: "audit".to_string(),
                    tables: Some(vec![TableMeta {
                        name: "users".to_string(),
                        view: false,
                        columns: vec![col("id")],
                    }]),
                },
                SchemaMeta {
                    name: "app".to_string(),
                    tables: Some(vec![TableMeta {
                        name: "users".to_string(),
                        view: false,
                        columns: vec![col("id"), col("email")],
                    }]),
                },
            ],
        };
        let d = inspect(
            "SELECT email FROM users",
            Dialect::Postgres,
            Some(&cat),
            None,
        );
        assert!(d.is_empty(), "{d:?}");
        let d = inspect(
            "SELECT email FROM audit.users",
            Dialect::Postgres,
            Some(&cat),
            None,
        );
        assert!(d.iter().any(|x| x.code == "unknown-column"), "{d:?}");
    }
}
