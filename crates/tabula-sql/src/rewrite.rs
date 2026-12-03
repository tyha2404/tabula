//! Query rewriting for server-side filtering, sorting, and pagination.

use crate::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    pub column: String,
    pub direction: SortDirection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterOp {
    Contains,
    NotContains,
    Equals,
    NotEquals,
    StartsWith,
    EndsWith,
    Gt,
    Gte,
    Lt,
    Lte,
    IsNull,
    IsNotNull,
    In(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnFilterSpec {
    pub column: String,
    pub op: FilterOp,
    pub value: String,
}

fn quote_ident(dialect: Dialect, ident: &str) -> String {
    match dialect {
        Dialect::MySql => format!("`{}`", ident.replace('`', "``")),
        Dialect::Generic | Dialect::Postgres | Dialect::Sqlite => {
            format!("\"{}\"", ident.replace('"', "\"\""))
        }
    }
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn like_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn like_expr(dialect: Dialect, col_sql: &str, pattern: &str, negated: bool) -> String {
    let op = match (dialect, negated) {
        (Dialect::Postgres, false) => "ILIKE",
        (Dialect::Postgres, true) => "NOT ILIKE",
        (_, false) => "LIKE",
        (_, true) => "NOT LIKE",
    };
    format!("{col_sql} {op} {} ESCAPE '\\'", quote_literal(pattern))
}

fn filter_to_sql(dialect: Dialect, filter: &ColumnFilterSpec) -> String {
    let col = quote_ident(dialect, &filter.column);
    match &filter.op {
        FilterOp::IsNull => format!("{col} IS NULL"),
        FilterOp::IsNotNull => format!("{col} IS NOT NULL"),
        FilterOp::Equals => format!("{col} = {}", quote_literal(&filter.value)),
        FilterOp::NotEquals => format!("{col} <> {}", quote_literal(&filter.value)),
        FilterOp::Gt => format!("{col} > {}", quote_literal(&filter.value)),
        FilterOp::Gte => format!("{col} >= {}", quote_literal(&filter.value)),
        FilterOp::Lt => format!("{col} < {}", quote_literal(&filter.value)),
        FilterOp::Lte => format!("{col} <= {}", quote_literal(&filter.value)),
        FilterOp::Contains => {
            let pat = format!("%{}%", like_escape(&filter.value));
            like_expr(dialect, &col, &pat, false)
        }
        FilterOp::NotContains => {
            let pat = format!("%{}%", like_escape(&filter.value));
            like_expr(dialect, &col, &pat, true)
        }
        FilterOp::StartsWith => {
            let pat = format!("{}%", like_escape(&filter.value));
            like_expr(dialect, &col, &pat, false)
        }
        FilterOp::EndsWith => {
            let pat = format!("%{}", like_escape(&filter.value));
            like_expr(dialect, &col, &pat, false)
        }
        FilterOp::In(values) => {
            if values.is_empty() {
                "1 = 0".to_string()
            } else {
                let list = values
                    .iter()
                    .map(|v| quote_literal(v))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{col} IN ({list})")
            }
        }
    }
}

fn where_clause(dialect: Dialect, filters: &[ColumnFilterSpec]) -> String {
    if filters.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = filters.iter().map(|f| filter_to_sql(dialect, f)).collect();
        format!(" WHERE {}", parts.join(" AND "))
    }
}

fn order_clause(dialect: Dialect, sort: Option<&SortSpec>) -> String {
    match sort {
        Some(s) => {
            let dir = match s.direction {
                SortDirection::Asc => "ASC",
                SortDirection::Desc => "DESC",
            };
            format!(" ORDER BY {} {dir}", quote_ident(dialect, &s.column))
        }
        None => String::new(),
    }
}

fn limit_offset_clause(limit: Option<usize>, offset: Option<usize>) -> String {
    let mut out = String::new();
    if let Some(lim) = limit {
        out.push_str(&format!(" LIMIT {lim}"));
    }
    if let Some(off) = offset.filter(|&o| o > 0) {
        out.push_str(&format!(" OFFSET {off}"));
    }
    out
}

/// Wrap an arbitrary `SELECT` query with server-side `WHERE`, `ORDER BY`, `LIMIT`, and `OFFSET`.
pub fn rewrite_query(
    dialect: Dialect,
    base_sql: &str,
    filters: &[ColumnFilterSpec],
    sort: Option<&SortSpec>,
    limit: Option<usize>,
    offset: Option<usize>,
) -> String {
    let trimmed = base_sql.trim().trim_end_matches(';').trim();
    format!(
        "SELECT * FROM ({trimmed}) _tabula_q{}{}{}",
        where_clause(dialect, filters),
        order_clause(dialect, sort),
        limit_offset_clause(limit, offset)
    )
}

/// Build a direct `SELECT * FROM schema.table` query with server-side `WHERE`, `ORDER BY`, `LIMIT`, and `OFFSET`.
pub fn build_table_query(
    dialect: Dialect,
    schema: Option<&str>,
    table: &str,
    filters: &[ColumnFilterSpec],
    sort: Option<&SortSpec>,
    limit: Option<usize>,
    offset: Option<usize>,
) -> String {
    let target = match schema.filter(|s| !s.is_empty()) {
        Some(s) => format!(
            "{}.{}",
            quote_ident(dialect, s),
            quote_ident(dialect, table)
        ),
        None => quote_ident(dialect, table),
    };
    format!(
        "SELECT * FROM {target}{}{}{}",
        where_clause(dialect, filters),
        order_clause(dialect, sort),
        limit_offset_clause(limit, offset)
    )
}

/// Build a `SELECT count(*)` query for an arbitrary base query with filters applied.
pub fn build_count_query(dialect: Dialect, base_sql: &str, filters: &[ColumnFilterSpec]) -> String {
    let trimmed = base_sql.trim().trim_end_matches(';').trim();
    format!(
        "SELECT count(*) FROM ({trimmed}) _tabula_c{}",
        where_clause(dialect, filters)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_for_all_dialects() {
        let filters = vec![
            ColumnFilterSpec {
                column: "price".into(),
                op: FilterOp::Gt,
                value: "100".into(),
            },
            ColumnFilterSpec {
                column: "name".into(),
                op: FilterOp::Contains,
                value: "pro".into(),
            },
        ];
        let sort = SortSpec {
            column: "price".into(),
            direction: SortDirection::Desc,
        };

        let pg = build_table_query(
            Dialect::Postgres,
            Some("public"),
            "items",
            &filters,
            Some(&sort),
            Some(500),
            Some(1000),
        );
        assert_eq!(
            pg,
            "SELECT * FROM \"public\".\"items\" WHERE \"price\" > '100' AND \"name\" ILIKE '%pro%' ESCAPE '\\' ORDER BY \"price\" DESC LIMIT 500 OFFSET 1000"
        );

        let my = build_table_query(
            Dialect::MySql,
            Some("shop"),
            "items",
            &filters,
            Some(&sort),
            Some(500),
            None,
        );
        assert_eq!(
            my,
            "SELECT * FROM `shop`.`items` WHERE `price` > '100' AND `name` LIKE '%pro%' ESCAPE '\\' ORDER BY `price` DESC LIMIT 500"
        );

        let sq = rewrite_query(
            Dialect::Sqlite,
            "SELECT * FROM items;",
            &filters[..1],
            None,
            Some(50),
            Some(0),
        );
        assert_eq!(
            sq,
            "SELECT * FROM (SELECT * FROM items) _tabula_q WHERE \"price\" > '100' LIMIT 50"
        );
    }
}
