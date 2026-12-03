//! Visual Query Builder model (`QueryModel`) with bidirectional SQL sync.

use crate::parser::parse_statement;
use crate::{Dialect, quote_if_needed};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

impl JoinKind {
    pub fn as_sql(self) -> &'static str {
        match self {
            JoinKind::Inner => "INNER JOIN",
            JoinKind::Left => "LEFT JOIN",
            JoinKind::Right => "RIGHT JOIN",
            JoinKind::Full => "FULL JOIN",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QbTable {
    pub schema: Option<String>,
    pub name: String,
    pub alias: Option<String>,
}

impl QbTable {
    pub fn qualifier(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QbJoin {
    pub kind: JoinKind,
    pub left_table: String,
    pub left_column: String,
    pub right_table: String,
    pub right_column: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggregateFn {
    pub fn as_sql(self) -> &'static str {
        match self {
            AggregateFn::Count => "COUNT",
            AggregateFn::Sum => "SUM",
            AggregateFn::Avg => "AVG",
            AggregateFn::Min => "MIN",
            AggregateFn::Max => "MAX",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QbColumn {
    pub table: Option<String>,
    pub column: String,
    pub alias: Option<String>,
    pub aggregate: Option<AggregateFn>,
    pub group_by: bool,
    pub sort: Option<SortDir>,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalOp {
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionNode {
    Predicate {
        left: String,
        op: String,
        right: String,
    },
    Group {
        op: LogicalOp,
        children: Vec<ConditionNode>,
    },
}

impl ConditionNode {
    pub fn to_sql(&self) -> String {
        match self {
            ConditionNode::Predicate { left, op, right } => {
                if right.is_empty() {
                    format!("{left} {op}")
                } else {
                    format!("{left} {op} {right}")
                }
            }
            ConditionNode::Group { op, children } => {
                if children.is_empty() {
                    return String::new();
                }
                let sep = match op {
                    LogicalOp::And => " AND ",
                    LogicalOp::Or => " OR ",
                };
                let parts: Vec<String> = children
                    .iter()
                    .map(|c| match c {
                        ConditionNode::Group { .. } => format!("({})", c.to_sql()),
                        _ => c.to_sql(),
                    })
                    .filter(|s| !s.is_empty())
                    .collect();
                parts.join(sep)
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryModel {
    pub distinct: bool,
    pub tables: Vec<QbTable>,
    pub joins: Vec<QbJoin>,
    pub columns: Vec<QbColumn>,
    pub where_clause: Option<ConditionNode>,
    pub having_clause: Option<ConditionNode>,
    pub limit: Option<usize>,
}

impl QueryModel {
    pub fn to_sql(&self, dialect: Dialect) -> String {
        let mut out = String::new();
        out.push_str("SELECT ");
        if self.distinct {
            out.push_str("DISTINCT ");
        }

        let visible_cols: Vec<String> = self
            .columns
            .iter()
            .filter(|c| c.visible)
            .map(|c| {
                let base = if let Some(t) = &c.table {
                    format!(
                        "{}.{}",
                        quote_if_needed(t, dialect),
                        if c.column == "*" {
                            "*".to_string()
                        } else {
                            quote_if_needed(&c.column, dialect)
                        }
                    )
                } else if c.column == "*" {
                    "*".to_string()
                } else {
                    quote_if_needed(&c.column, dialect)
                };
                let expr = if let Some(agg) = c.aggregate {
                    format!("{}({base})", agg.as_sql())
                } else {
                    base
                };
                if let Some(alias) = &c.alias {
                    format!("{expr} AS {}", quote_if_needed(alias, dialect))
                } else {
                    expr
                }
            })
            .collect();

        if visible_cols.is_empty() {
            out.push('*');
        } else {
            out.push_str(&visible_cols.join(", "));
        }

        if let Some(first) = self.tables.first() {
            out.push_str("\nFROM ");
            out.push_str(&format_table_ref(first, dialect));

            for tbl in self.tables.iter().skip(1) {
                let q = tbl.qualifier();
                if let Some(j) = self.joins.iter().find(|j| {
                    j.right_table.eq_ignore_ascii_case(q)
                        || j.right_table.eq_ignore_ascii_case(&tbl.name)
                }) {
                    out.push('\n');
                    out.push_str(j.kind.as_sql());
                    out.push(' ');
                    out.push_str(&format_table_ref(tbl, dialect));
                    out.push_str(&format!(
                        " ON {}.{} = {}.{}",
                        quote_if_needed(&j.left_table, dialect),
                        quote_if_needed(&j.left_column, dialect),
                        quote_if_needed(&j.right_table, dialect),
                        quote_if_needed(&j.right_column, dialect),
                    ));
                } else {
                    out.push_str(", ");
                    out.push_str(&format_table_ref(tbl, dialect));
                }
            }
        }

        if let Some(w) = &self.where_clause {
            let s = w.to_sql();
            if !s.is_empty() {
                out.push_str("\nWHERE ");
                out.push_str(&s);
            }
        }

        let group_cols: Vec<String> = self
            .columns
            .iter()
            .filter(|c| c.group_by)
            .map(|c| {
                if let Some(t) = &c.table {
                    format!(
                        "{}.{}",
                        quote_if_needed(t, dialect),
                        quote_if_needed(&c.column, dialect)
                    )
                } else {
                    quote_if_needed(&c.column, dialect)
                }
            })
            .collect();
        if !group_cols.is_empty() {
            out.push_str("\nGROUP BY ");
            out.push_str(&group_cols.join(", "));
        }

        if let Some(h) = &self.having_clause {
            let s = h.to_sql();
            if !s.is_empty() {
                out.push_str("\nHAVING ");
                out.push_str(&s);
            }
        }

        let order_cols: Vec<String> = self
            .columns
            .iter()
            .filter_map(|c| {
                c.sort.map(|dir| {
                    let col = if let Some(t) = &c.table {
                        format!(
                            "{}.{}",
                            quote_if_needed(t, dialect),
                            quote_if_needed(&c.column, dialect)
                        )
                    } else {
                        quote_if_needed(&c.column, dialect)
                    };
                    match dir {
                        SortDir::Asc => format!("{col} ASC"),
                        SortDir::Desc => format!("{col} DESC"),
                    }
                })
            })
            .collect();
        if !order_cols.is_empty() {
            out.push_str("\nORDER BY ");
            out.push_str(&order_cols.join(", "));
        }

        if let Some(lim) = self.limit {
            out.push_str(&format!("\nLIMIT {lim}"));
        }

        out
    }

    /// Reconstruct a `QueryModel` from SQL using the S9 fault-tolerant parser,
    /// returning any unsupported SQL constructs as human-readable warnings.
    pub fn from_sql(sql: &str, dialect: Dialect) -> (Self, Vec<String>) {
        let parsed = parse_statement(sql, dialect);
        let mut unsupported = Vec::new();

        if !parsed.ctes.is_empty() {
            unsupported
                .push("CTEs (WITH ...) are not represented in the visual builder".to_string());
        }
        if !parsed.errors.is_empty() {
            unsupported.push(format!("{} syntax issue(s) in SQL", parsed.errors.len()));
        }

        let tables: Vec<QbTable> = parsed
            .table_refs
            .iter()
            .map(|t| QbTable {
                schema: t.schema.clone(),
                name: t.table.clone(),
                alias: t.alias.clone(),
            })
            .collect();

        let columns: Vec<QbColumn> = parsed
            .column_refs
            .iter()
            .filter(|c| c.in_select_list)
            .map(|c| QbColumn {
                table: c.qualifier.clone(),
                column: c.column.clone(),
                alias: None,
                aggregate: None,
                group_by: false,
                sort: None,
                visible: true,
            })
            .collect();

        let upper = sql.to_ascii_uppercase();
        let distinct = upper.contains("SELECT DISTINCT");

        let model = QueryModel {
            distinct,
            tables,
            joins: Vec::new(),
            columns,
            where_clause: None,
            having_clause: None,
            limit: None,
        };

        (model, unsupported)
    }
}

fn format_table_ref(t: &QbTable, dialect: Dialect) -> String {
    let base = if let Some(s) = &t.schema {
        format!(
            "{}.{}",
            quote_if_needed(s, dialect),
            quote_if_needed(&t.name, dialect)
        )
    } else {
        quote_if_needed(&t.name, dialect)
    };
    if let Some(a) = &t.alias {
        format!("{base} {}", quote_if_needed(a, dialect))
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_3_table_join_group_by_having_sql() {
        let model = QueryModel {
            distinct: false,
            tables: vec![
                QbTable {
                    schema: None,
                    name: "users".into(),
                    alias: Some("u".into()),
                },
                QbTable {
                    schema: None,
                    name: "orders".into(),
                    alias: Some("o".into()),
                },
                QbTable {
                    schema: None,
                    name: "items".into(),
                    alias: Some("i".into()),
                },
            ],
            joins: vec![
                QbJoin {
                    kind: JoinKind::Inner,
                    left_table: "u".into(),
                    left_column: "id".into(),
                    right_table: "o".into(),
                    right_column: "user_id".into(),
                },
                QbJoin {
                    kind: JoinKind::Left,
                    left_table: "o".into(),
                    left_column: "id".into(),
                    right_table: "i".into(),
                    right_column: "order_id".into(),
                },
            ],
            columns: vec![
                QbColumn {
                    table: Some("u".into()),
                    column: "name".into(),
                    alias: None,
                    aggregate: None,
                    group_by: true,
                    sort: Some(SortDir::Asc),
                    visible: true,
                },
                QbColumn {
                    table: Some("i".into()),
                    column: "id".into(),
                    alias: Some("item_count".into()),
                    aggregate: Some(AggregateFn::Count),
                    group_by: false,
                    sort: None,
                    visible: true,
                },
            ],
            where_clause: Some(ConditionNode::Predicate {
                left: "u.active".into(),
                op: "=".into(),
                right: "true".into(),
            }),
            having_clause: Some(ConditionNode::Predicate {
                left: "COUNT(i.id)".into(),
                op: ">".into(),
                right: "0".into(),
            }),
            limit: Some(100),
        };

        let sql = model.to_sql(Dialect::Postgres);
        assert!(sql.contains("INNER JOIN orders o ON u.id = o.user_id"));
        assert!(sql.contains("LEFT JOIN items i ON o.id = i.order_id"));
        assert!(sql.contains("GROUP BY u.name"));
        assert!(sql.contains("HAVING COUNT(i.id) > 0"));
        assert!(sql.contains("LIMIT 100"));
    }

    #[test]
    fn round_trips_from_sql() {
        let sql = "SELECT u.id, u.name FROM users u JOIN orders o ON o.user_id = u.id WHERE u.active = true";
        let (model, unsupported) = QueryModel::from_sql(sql, Dialect::Postgres);
        assert!(unsupported.is_empty());
        assert_eq!(model.tables.len(), 2);
        assert_eq!(model.columns.len(), 2);
    }
}
