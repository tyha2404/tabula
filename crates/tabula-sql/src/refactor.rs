//! SQL navigation (go-to-definition, find references) and refactoring
//! (rename alias/CTE, expand `*`, qualify columns).

use std::ops::Range;

use crate::inspect::{ColumnMatch, Resolved, is_select_alias_ref, match_column, resolve_tables};
use crate::parser::{CteDef, ParsedStatement, TableRef, TableRefKind, parse_statement};
use crate::{Catalog, Dialect, quote_if_needed, split, statement_at};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavigationTarget {
    Table {
        schema: Option<String>,
        table: String,
    },
    Column {
        qualifier: Option<String>,
        column: String,
    },
    Alias {
        name: String,
        definition_span: Range<usize>,
        reference_spans: Vec<Range<usize>>,
    },
}

fn contains(span: &Range<usize>, rel: usize) -> bool {
    span.start <= rel && rel <= span.end
}

/// Spans (relative to the statement) of qualifiers that resolve to `tref`.
fn qualifier_refs(parsed: &ParsedStatement, tref: &TableRef) -> Vec<Range<usize>> {
    parsed
        .column_refs
        .iter()
        .filter_map(|c| {
            let (q, qs) = (c.qualifier.as_ref()?, c.qualifier_span.as_ref()?);
            let target = parsed.resolve_qualifier(c.scope, q)?;
            std::ptr::eq(target, tref).then(|| qs.clone())
        })
        .collect()
}

fn alias_target(
    parsed: &ParsedStatement,
    tref: &TableRef,
    base: usize,
) -> Option<NavigationTarget> {
    let alias_span = tref.alias_span.as_ref()?;
    Some(NavigationTarget::Alias {
        name: tref.alias.clone()?,
        definition_span: (base + alias_span.start)..(base + alias_span.end),
        reference_spans: qualifier_refs(parsed, tref)
            .into_iter()
            .map(|s| (base + s.start)..(base + s.end))
            .collect(),
    })
}

pub fn resolve_target_at(sql: &str, offset: usize, dialect: Dialect) -> Option<NavigationTarget> {
    let stmt = statement_at(sql, offset, dialect)?;
    let base = stmt.range.start;
    let rel = offset.saturating_sub(base);
    let parsed = parse_statement(&stmt.text, dialect);

    for tref in &parsed.table_refs {
        if let Some(alias_span) = &tref.alias_span
            && contains(alias_span, rel)
        {
            return alias_target(&parsed, tref, base);
        }
        if contains(&tref.table_span, rel) {
            return Some(NavigationTarget::Table {
                schema: tref.schema.clone(),
                table: tref.table.clone(),
            });
        }
    }

    for cref in &parsed.column_refs {
        if let (Some(q), Some(qs)) = (&cref.qualifier, &cref.qualifier_span)
            && contains(qs, rel)
            && let Some(tref) = parsed.resolve_qualifier(cref.scope, q)
            && tref.alias_span.is_some()
        {
            return alias_target(&parsed, tref, base);
        }
        if contains(&cref.column_span, rel) {
            return Some(NavigationTarget::Column {
                qualifier: cref.qualifier.clone(),
                column: cref.column.clone(),
            });
        }
    }

    None
}

/// The CTE whose name (or a reference to it) is at `rel`.
fn cte_at(parsed: &ParsedStatement, rel: usize) -> Option<&CteDef> {
    if let Some(cte) = parsed.ctes.iter().find(|c| contains(&c.name_span, rel)) {
        return Some(cte);
    }
    parsed
        .table_refs
        .iter()
        .filter(|t| t.kind == TableRefKind::Cte && contains(&t.table_span, rel))
        .find_map(|t| parsed.cte_for(t))
}

/// Rename the alias or CTE at `offset` to `new_name` across the statement.
pub fn rename_alias_or_cte(
    sql: &str,
    offset: usize,
    new_name: &str,
    dialect: Dialect,
) -> Option<String> {
    let stmt = statement_at(sql, offset, dialect)?;
    let base = stmt.range.start;
    let rel = offset.saturating_sub(base);
    let parsed = parse_statement(&stmt.text, dialect);

    let mut spans_to_replace: Vec<Range<usize>> = Vec::new();

    if let Some(cte) = cte_at(&parsed, rel) {
        spans_to_replace.push(cte.name_span.clone());
        for tref in &parsed.table_refs {
            let is_this_cte = parsed
                .cte_for(tref)
                .is_some_and(|c| c.name_span == cte.name_span);
            if !is_this_cte {
                continue;
            }
            spans_to_replace.push(tref.table_span.clone());
            // `cte.col` qualifiers, unless the reference has its own alias.
            if tref.alias.is_none() {
                spans_to_replace.extend(qualifier_refs(&parsed, tref));
            }
        }
        for span in &mut spans_to_replace {
            *span = (base + span.start)..(base + span.end);
        }
    } else if let Some(NavigationTarget::Alias {
        definition_span,
        reference_spans,
        ..
    }) = resolve_target_at(sql, offset, dialect)
    {
        spans_to_replace.push(definition_span);
        spans_to_replace.extend(reference_spans);
    }

    if spans_to_replace.is_empty() {
        return None;
    }

    spans_to_replace.sort_by_key(|s| std::cmp::Reverse(s.start));
    spans_to_replace.dedup();
    let mut out = sql.to_string();
    for span in spans_to_replace {
        out.replace_range(span, new_name);
    }
    Some(out)
}

/// Text to qualify a column of `tref` with: its alias or table name as written.
fn qualifier_text<'a>(text: &'a str, tref: &TableRef) -> Option<&'a str> {
    let span = tref.exposed_span();
    let q = text.get(span.clone())?;
    (!q.is_empty() && !tref.exposed_name().is_empty()).then_some(q)
}

/// Expand `*` or `alias.*` at `offset` into an explicit column list using `catalog`.
///
/// Returns `None` when there is no star at `offset` or when some table it
/// covers has columns that cannot be determined.
pub fn expand_star(
    sql: &str,
    offset: usize,
    dialect: Dialect,
    catalog: &Catalog,
    default_schema: Option<&str>,
) -> Option<String> {
    let stmt = statement_at(sql, offset, dialect)?;
    let base = stmt.range.start;
    let rel = offset.saturating_sub(base);
    let parsed = parse_statement(&stmt.text, dialect);

    let star = parsed
        .column_refs
        .iter()
        .find(|c| c.is_star && contains(&c.span, rel))?;

    let resolved = resolve_tables(&parsed, catalog, default_schema);
    let in_scope: Vec<usize> = (0..parsed.table_refs.len())
        .filter(|&ix| parsed.table_refs[ix].scope == star.scope)
        .collect();
    let targets: Vec<usize> = match &star.qualifier {
        Some(q) => {
            let tref = parsed.resolve_qualifier(star.scope, q)?;
            vec![
                parsed
                    .table_refs
                    .iter()
                    .position(|t| std::ptr::eq(t, tref))?,
            ]
        }
        None => in_scope.clone(),
    };
    if targets.is_empty() {
        return None;
    }
    let qualify = star.qualifier.is_some() || in_scope.len() > 1;

    let mut expanded_cols: Vec<String> = Vec::new();
    for ix in targets {
        let tref = &parsed.table_refs[ix];
        let Resolved::Columns(cols) = &resolved[ix] else {
            return None;
        };
        let prefix = if !qualify {
            None
        } else if let Some(qs) = &star.qualifier_span {
            Some(stmt.text.get(qs.clone())?)
        } else {
            Some(qualifier_text(&stmt.text, tref)?)
        };
        for col in cols {
            let qcol = quote_if_needed(col, dialect);
            match prefix {
                Some(p) => expanded_cols.push(format!("{p}.{qcol}")),
                None => expanded_cols.push(qcol),
            }
        }
    }

    if expanded_cols.is_empty() {
        return None;
    }

    let mut out = sql.to_string();
    let abs_span = (base + star.span.start)..(base + star.span.end);
    out.replace_range(abs_span, &expanded_cols.join(", "));
    Some(out)
}

/// Qualify unqualified columns in `sql` when they uniquely resolve to a table in `catalog`.
pub fn qualify_columns(
    sql: &str,
    dialect: Dialect,
    catalog: &Catalog,
    default_schema: Option<&str>,
) -> String {
    let mut replacements: Vec<(Range<usize>, String)> = Vec::new();

    for stmt in split(sql, dialect) {
        let base = stmt.range.start;
        let parsed = parse_statement(&stmt.text, dialect);
        let resolved = resolve_tables(&parsed, catalog, default_schema);
        for cref in &parsed.column_refs {
            // SET targets cannot be qualified (`SET t.x = 1` is invalid in PostgreSQL).
            if cref.is_star || cref.qualifier.is_some() || cref.is_assignment_target {
                continue;
            }
            if is_select_alias_ref(&parsed, cref) {
                continue;
            }
            let ColumnMatch::One(tref) = match_column(&parsed, &resolved, cref.scope, &cref.column)
            else {
                continue;
            };
            let (Some(q), Some(col)) = (
                qualifier_text(&stmt.text, tref),
                stmt.text.get(cref.column_span.clone()),
            ) else {
                continue;
            };
            replacements.push((
                (base + cref.column_span.start)..(base + cref.column_span.end),
                format!("{q}.{col}"),
            ));
        }
    }

    replacements.sort_by_key(|r| std::cmp::Reverse(r.0.start));
    let mut out = sql.to_string();
    for (span, rep) in replacements {
        out.replace_range(span, &rep);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ColumnMeta, SchemaMeta, TableMeta};

    fn cat() -> Catalog {
        Catalog {
            default_schema: None,
            schemas: vec![SchemaMeta {
                name: "public".to_string(),
                tables: Some(vec![TableMeta {
                    name: "users".to_string(),
                    view: false,
                    columns: vec![
                        ColumnMeta {
                            name: "id".to_string(),
                            type_name: "int".to_string(),
                            nullable: false,
                            primary_key: true,
                        },
                        ColumnMeta {
                            name: "name".to_string(),
                            type_name: "text".to_string(),
                            nullable: true,
                            primary_key: false,
                        },
                    ],
                }]),
            }],
        }
    }

    #[test]
    fn renames_alias_and_expands_star() {
        let sql = "SELECT u.id FROM users u WHERE u.name = 'a'";
        let renamed =
            rename_alias_or_cte(sql, sql.find("u ").unwrap(), "usr", Dialect::Postgres).unwrap();
        assert_eq!(renamed, "SELECT usr.id FROM users usr WHERE usr.name = 'a'");

        let star_sql = "SELECT * FROM users";
        let expanded = expand_star(
            star_sql,
            star_sql.find('*').unwrap(),
            Dialect::Postgres,
            &cat(),
            Some("public"),
        )
        .unwrap();
        assert_eq!(expanded, "SELECT id, name FROM users");
    }

    #[test]
    fn qualifies_unambiguous_columns() {
        let sql = "SELECT id, name FROM users u";
        let qualified = qualify_columns(sql, Dialect::Postgres, &cat(), Some("public"));
        assert_eq!(qualified, "SELECT u.id, u.name FROM users u");
    }

    fn cat2() -> Catalog {
        let col = |n: &str| ColumnMeta {
            name: n.to_string(),
            type_name: "int".to_string(),
            nullable: true,
            primary_key: false,
        };
        Catalog {
            default_schema: None,
            schemas: vec![SchemaMeta {
                name: "public".to_string(),
                tables: Some(vec![
                    TableMeta {
                        name: "users".to_string(),
                        view: false,
                        columns: vec![col("id"), col("name"), col("User Name")],
                    },
                    TableMeta {
                        name: "orders".to_string(),
                        view: false,
                        columns: vec![col("id"), col("user_id")],
                    },
                ]),
            }],
        }
    }

    #[test]
    fn renames_cte_everywhere() {
        let sql =
            "WITH a AS (SELECT 1 AS id), b AS (SELECT * FROM a) SELECT a.id FROM a JOIN b ON true";
        let want = "WITH zz AS (SELECT 1 AS id), b AS (SELECT * FROM zz) SELECT zz.id FROM zz JOIN b ON true";
        assert_eq!(
            rename_alias_or_cte(sql, 5, "zz", Dialect::Postgres).unwrap(),
            want
        );
        // Starting from a reference works too.
        let at = sql.rfind("FROM a").unwrap() + 5;
        assert_eq!(
            rename_alias_or_cte(sql, at, "zz", Dialect::Postgres).unwrap(),
            want
        );
    }

    #[test]
    fn renames_alias_in_correlated_subquery() {
        let sql =
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)";
        let at = sql.find("users u").unwrap() + 6;
        assert_eq!(
            rename_alias_or_cte(sql, at, "x", Dialect::Postgres).unwrap(),
            "SELECT x.id FROM users x WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = x.id)"
        );
    }

    #[test]
    fn expand_star_scoping_and_qualification() {
        let c = cat2();
        let ex = |sql: &str, at: usize| expand_star(sql, at, Dialect::Postgres, &c, Some("public"));
        let s = "SELECT * FROM users, orders";
        assert_eq!(
            ex(s, 7).unwrap(),
            "SELECT users.id, users.name, users.\"User Name\", orders.id, orders.user_id FROM users, orders"
        );
        let s = "SELECT * FROM users WHERE id IN (SELECT user_id FROM orders)";
        assert_eq!(
            ex(s, 7).unwrap(),
            "SELECT id, name, \"User Name\" FROM users WHERE id IN (SELECT user_id FROM orders)"
        );
        let s = "WITH c AS (SELECT 1 AS x) SELECT * FROM c JOIN users u ON true";
        assert_eq!(
            ex(s, s.find('*').unwrap()).unwrap(),
            "WITH c AS (SELECT 1 AS x) SELECT c.x, u.id, u.name, u.\"User Name\" FROM c JOIN users u ON true"
        );
        assert_eq!(ex("SELECT 2 * 3 FROM users", 9), None);
        assert_eq!(ex("SELECT count(*) FROM users", 13), None);
        let s = "SELECT o.* FROM users u JOIN orders o ON o.user_id = u.id";
        assert_eq!(
            ex(s, 8).unwrap(),
            "SELECT o.id, o.user_id FROM users u JOIN orders o ON o.user_id = u.id"
        );
    }

    #[test]
    fn qualify_quotes_names_and_skips_set_targets() {
        let c = cat2();
        let q = |sql: &str| qualify_columns(sql, Dialect::Postgres, &c, Some("public"));
        assert_eq!(
            q("SELECT \"User Name\" FROM users u"),
            "SELECT u.\"User Name\" FROM users u"
        );
        assert_eq!(
            q("UPDATE users SET name = 'x' WHERE id = 1"),
            "UPDATE users SET name = 'x' WHERE users.id = 1"
        );
        assert_eq!(
            q("SELECT id AS total FROM users u ORDER BY total"),
            "SELECT u.id AS total FROM users u ORDER BY total"
        );
        assert_eq!(
            q("SELECT name FROM users WHERE id IN (SELECT user_id FROM orders)"),
            "SELECT users.name FROM users WHERE users.id IN (SELECT orders.user_id FROM orders)"
        );
    }
}
