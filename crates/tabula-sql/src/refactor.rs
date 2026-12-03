//! SQL navigation (go-to-definition, find references) and refactoring
//! (rename alias/CTE, expand `*`, qualify columns).

use std::ops::Range;

use crate::parser::parse_statement;
use crate::{Catalog, Dialect, quote_if_needed, statement_at};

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

pub fn resolve_target_at(sql: &str, offset: usize, dialect: Dialect) -> Option<NavigationTarget> {
    let stmt = statement_at(sql, offset, dialect)?;
    let base = stmt.range.start;
    let rel = offset.saturating_sub(base);
    let parsed = parse_statement(&stmt.text, dialect);

    for tref in &parsed.table_refs {
        if let Some(alias_span) = &tref.alias_span {
            if alias_span.start <= rel && rel <= alias_span.end {
                let alias_name = tref.alias.as_ref()?.clone();
                let mut refs = Vec::new();
                for cref in &parsed.column_refs {
                    if let (Some(q), Some(qs)) = (&cref.qualifier, &cref.qualifier_span) {
                        if q.eq_ignore_ascii_case(&alias_name) {
                            refs.push((base + qs.start)..(base + qs.end));
                        }
                    }
                }
                return Some(NavigationTarget::Alias {
                    name: alias_name,
                    definition_span: (base + alias_span.start)..(base + alias_span.end),
                    reference_spans: refs,
                });
            }
        }
        if tref.table_span.start <= rel && rel <= tref.table_span.end {
            return Some(NavigationTarget::Table {
                schema: tref.schema.clone(),
                table: tref.table.clone(),
            });
        }
    }

    for cref in &parsed.column_refs {
        if let Some(qs) = &cref.qualifier_span {
            if qs.start <= rel && rel <= qs.end {
                let q = cref.qualifier.as_ref()?.clone();
                if let Some(tref) = parsed.table_refs.iter().find(|t| {
                    t.alias
                        .as_deref()
                        .unwrap_or(&t.table)
                        .eq_ignore_ascii_case(&q)
                }) {
                    if let Some(alias_span) = &tref.alias_span {
                        let mut refs = Vec::new();
                        for c2 in &parsed.column_refs {
                            if let (Some(q2), Some(qs2)) = (&c2.qualifier, &c2.qualifier_span) {
                                if q2.eq_ignore_ascii_case(&q) {
                                    refs.push((base + qs2.start)..(base + qs2.end));
                                }
                            }
                        }
                        return Some(NavigationTarget::Alias {
                            name: q,
                            definition_span: (base + alias_span.start)..(base + alias_span.end),
                            reference_spans: refs,
                        });
                    }
                }
            }
        }
        if cref.column_span.start <= rel && rel <= cref.column_span.end {
            return Some(NavigationTarget::Column {
                qualifier: cref.qualifier.clone(),
                column: cref.column.clone(),
            });
        }
    }

    None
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
    let mut target_name: Option<String> = None;

    for cte in &parsed.ctes {
        if cte.name_span.start <= rel && rel <= cte.name_span.end {
            target_name = Some(cte.name.clone());
            spans_to_replace.push((base + cte.name_span.start)..(base + cte.name_span.end));
            break;
        }
    }

    if target_name.is_none() {
        if let Some(NavigationTarget::Alias {
            definition_span,
            reference_spans,
            ..
        }) = resolve_target_at(sql, offset, dialect)
        {
            spans_to_replace.push(definition_span);
            spans_to_replace.extend(reference_spans);
        }
    } else if let Some(ref cte_name) = target_name {
        for tref in &parsed.table_refs {
            if tref.is_cte && tref.table.eq_ignore_ascii_case(cte_name) {
                spans_to_replace.push((base + tref.table_span.start)..(base + tref.table_span.end));
            }
        }
    }

    if spans_to_replace.is_empty() {
        return None;
    }

    spans_to_replace.sort_by(|a, b| b.start.cmp(&a.start));
    spans_to_replace.dedup();
    let mut out = sql.to_string();
    for span in spans_to_replace {
        out.replace_range(span, new_name);
    }
    Some(out)
}

/// Expand `*` or `alias.*` at `offset` into an explicit column list using `catalog`.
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
        .find(|c| c.is_star && c.span.start <= rel && rel <= c.span.end)?;

    let mut expanded_cols: Vec<String> = Vec::new();
    for tref in &parsed.table_refs {
        if let Some(q) = &star.qualifier {
            let effective = tref.alias.as_deref().unwrap_or(&tref.table);
            if !effective.eq_ignore_ascii_case(q) {
                continue;
            }
        }
        let schema = tref.schema.as_deref().or(default_schema);
        let table_meta = if let Some(s) = schema {
            catalog
                .schemas
                .iter()
                .find(|sc| sc.name.eq_ignore_ascii_case(s))
                .and_then(|sc| {
                    sc.tables
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .find(|t| t.name.eq_ignore_ascii_case(&tref.table))
                })
        } else {
            catalog
                .schemas
                .iter()
                .flat_map(|sc| sc.tables.as_deref().unwrap_or(&[]).iter())
                .find(|t| t.name.eq_ignore_ascii_case(&tref.table))
        };
        if let Some(tm) = table_meta {
            let prefix = star
                .qualifier
                .as_deref()
                .or(tref.alias.as_deref())
                .filter(|_| parsed.table_refs.len() > 1 || star.qualifier.is_some());
            for col in &tm.columns {
                let qcol = quote_if_needed(&col.name, dialect);
                if let Some(p) = prefix {
                    expanded_cols.push(format!("{p}.{qcol}"));
                } else {
                    expanded_cols.push(qcol);
                }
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
    let parsed = parse_statement(sql, dialect);
    let mut replacements: Vec<(Range<usize>, String)> = Vec::new();

    for cref in &parsed.column_refs {
        if cref.is_star || cref.qualifier.is_some() {
            continue;
        }
        let mut matching_qualifiers: Vec<String> = Vec::new();
        for tref in &parsed.table_refs {
            let schema = tref.schema.as_deref().or(default_schema);
            let table_meta = if let Some(s) = schema {
                catalog
                    .schemas
                    .iter()
                    .find(|sc| sc.name.eq_ignore_ascii_case(s))
                    .and_then(|sc| {
                        sc.tables
                            .as_deref()
                            .unwrap_or(&[])
                            .iter()
                            .find(|t| t.name.eq_ignore_ascii_case(&tref.table))
                    })
            } else {
                catalog
                    .schemas
                    .iter()
                    .flat_map(|sc| sc.tables.as_deref().unwrap_or(&[]).iter())
                    .find(|t| t.name.eq_ignore_ascii_case(&tref.table))
            };
            if let Some(tm) = table_meta {
                if tm
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(&cref.column))
                {
                    let q = tref.alias.as_deref().unwrap_or(&tref.table).to_string();
                    matching_qualifiers.push(q);
                }
            }
        }
        if matching_qualifiers.len() == 1 {
            replacements.push((
                cref.column_span.clone(),
                format!("{}.{}", matching_qualifiers[0], cref.column),
            ));
        }
    }

    replacements.sort_by(|a, b| b.0.start.cmp(&a.0.start));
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
}
