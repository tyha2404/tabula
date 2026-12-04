//! The Visual Query Builder's editable state (`Design`) and its mapping to
//! and from `tabula_sql::QueryModel`. No UI here, so it is unit tested.
//!
//! Differences from the model:
//! - output columns are grid rows naming their column as text (`q.col`,
//!   `q.*`, `*` or a bare `col`);
//! - `WHERE` / `HAVING` are always a top-level group (operator + items);
//! - with `auto_group`, every visible non-aggregate row is grouped as soon as
//!   one row has an aggregate (the usual "GROUP BY what is not aggregated").

use tabula_core::ForeignKeyInfo;
use tabula_diagram::query_canvas::QueryCanvas;
use tabula_meta::{ConstraintKind, SchemaObjects};
use tabula_sql::{
    AggregateFn, ConditionNode, LogicalOp, QbColumn, QbJoin, QbRawJoin, QbTable, QueryModel,
    SortDir,
};

/// One row of the design grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridRow {
    pub column: String,
    pub alias: String,
    pub aggregate: Option<AggregateFn>,
    pub sort: Option<SortDir>,
    pub visible: bool,
    /// Explicit GROUP BY (used when `auto_group` is off).
    pub group_by: bool,
}

impl GridRow {
    pub fn new(column: impl Into<String>) -> Self {
        Self {
            column: column.into(),
            alias: String::new(),
            aggregate: None,
            sort: None,
            visible: true,
            group_by: false,
        }
    }
}

/// A condition list: items joined by one operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CondGroup {
    pub op: LogicalOp,
    pub items: Vec<ConditionNode>,
}

impl Default for CondGroup {
    fn default() -> Self {
        Self {
            op: LogicalOp::And,
            items: Vec::new(),
        }
    }
}

impl CondGroup {
    fn from_node(node: Option<&ConditionNode>) -> Self {
        match node {
            None => Self::default(),
            Some(ConditionNode::Group { op, children }) => Self {
                op: *op,
                items: children.clone(),
            },
            Some(other) => Self {
                op: LogicalOp::And,
                items: vec![other.clone()],
            },
        }
    }

    /// The model condition; incomplete predicates (no left side) and empty
    /// groups are left out.
    fn to_node(&self) -> Option<ConditionNode> {
        let items: Vec<ConditionNode> = self.items.iter().filter_map(clean).collect();
        match items.len() {
            0 => None,
            1 if !matches!(items[0], ConditionNode::Group { .. }) => items.into_iter().next(),
            _ => Some(ConditionNode::Group {
                op: self.op,
                children: items,
            }),
        }
    }
}

fn clean(node: &ConditionNode) -> Option<ConditionNode> {
    match node {
        ConditionNode::Predicate { left, op, right } => {
            let (left, op, right) = (left.trim(), op.trim(), right.trim());
            // Incomplete rows (no column, or no value for a comparison) are left out.
            if left.is_empty() || op.is_empty() || (op_takes_value(op) && right.is_empty()) {
                return None;
            }
            Some(ConditionNode::Predicate {
                left: left.into(),
                op: op.into(),
                right: if op_takes_value(op) {
                    right.into()
                } else {
                    String::new()
                },
            })
        }
        ConditionNode::Raw(s) => {
            (!s.trim().is_empty()).then(|| ConditionNode::Raw(s.trim().into()))
        }
        ConditionNode::Group { op, children } => {
            let children: Vec<ConditionNode> = children.iter().filter_map(clean).collect();
            (!children.is_empty()).then_some(ConditionNode::Group { op: *op, children })
        }
    }
}

/// Comparison operators offered in the condition editor.
pub const OPERATORS: &[&str] = &[
    "=",
    "<>",
    "<",
    "<=",
    ">",
    ">=",
    "LIKE",
    "NOT LIKE",
    "IN",
    "NOT IN",
    "IS NULL",
    "IS NOT NULL",
];

/// Whether `op` needs a right-hand value.
pub fn op_takes_value(op: &str) -> bool {
    !matches!(
        op.to_ascii_uppercase().as_str(),
        "IS NULL" | "IS NOT NULL" | "IS TRUE" | "IS FALSE"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Design {
    pub distinct: bool,
    pub limit: Option<usize>,
    pub tables: Vec<QbTable>,
    pub joins: Vec<QbJoin>,
    pub raw_joins: Vec<QbRawJoin>,
    pub rows: Vec<GridRow>,
    pub where_: CondGroup,
    pub having: CondGroup,
    pub auto_group: bool,
}

impl Default for Design {
    fn default() -> Self {
        Self {
            distinct: false,
            limit: None,
            tables: Vec::new(),
            joins: Vec::new(),
            raw_joins: Vec::new(),
            rows: Vec::new(),
            where_: CondGroup::default(),
            having: CondGroup::default(),
            auto_group: true,
        }
    }
}

/// `q.col` → (`Some(q)`, `col`); `col` / `*` → (`None`, …).
pub fn split_column(text: &str) -> (Option<String>, String) {
    let text = text.trim();
    match text.rsplit_once('.') {
        Some((q, c)) if !q.is_empty() && !c.is_empty() => (Some(q.to_string()), c.to_string()),
        _ => (None, text.to_string()),
    }
}

pub fn join_column(table: Option<&str>, column: &str) -> String {
    match table {
        Some(t) => format!("{t}.{column}"),
        None => column.to_string(),
    }
}

impl Design {
    /// Whether some visible row is aggregated.
    pub fn has_aggregates(&self) -> bool {
        self.rows
            .iter()
            .any(|r| r.visible && r.aggregate.is_some() && !r.column.trim().is_empty())
    }

    /// Whether `row` ends up in GROUP BY.
    pub fn grouped(&self, row: &GridRow) -> bool {
        if self.auto_group {
            self.has_aggregates() && row.visible && row.aggregate.is_none()
        } else {
            row.group_by
        }
    }

    pub fn to_model(&self) -> QueryModel {
        let columns = self
            .rows
            .iter()
            .filter(|r| !r.column.trim().is_empty())
            .map(|r| {
                let (table, column) = split_column(&r.column);
                let alias = r.alias.trim();
                QbColumn {
                    table,
                    column,
                    alias: (!alias.is_empty()).then(|| alias.to_string()),
                    aggregate: r.aggregate,
                    group_by: self.grouped(r)
                        && r.column.trim() != "*"
                        && !r.column.ends_with(".*"),
                    sort: r.sort,
                    visible: r.visible,
                }
            })
            .collect();
        QueryModel {
            distinct: self.distinct,
            tables: self.tables.clone(),
            joins: self.joins.clone(),
            raw_joins: self.raw_joins.clone(),
            columns,
            where_clause: self.where_.to_node(),
            having_clause: self.having.to_node(),
            limit: self.limit,
        }
    }

    pub fn from_model(model: &QueryModel) -> Self {
        let rows: Vec<GridRow> = model
            .columns
            .iter()
            .map(|c| GridRow {
                column: join_column(c.table.as_deref(), &c.column),
                alias: c.alias.clone().unwrap_or_default(),
                aggregate: c.aggregate,
                sort: c.sort,
                visible: c.visible,
                group_by: c.group_by,
            })
            .collect();
        let mut design = Self {
            distinct: model.distinct,
            limit: model.limit,
            tables: model.tables.clone(),
            joins: model.joins.clone(),
            raw_joins: model.raw_joins.clone(),
            rows,
            where_: CondGroup::from_node(model.where_clause.as_ref()),
            having: CondGroup::from_node(model.having_clause.as_ref()),
            auto_group: false,
        };
        // Automatic grouping when it reproduces the query's GROUP BY exactly.
        let explicit: Vec<bool> = design.rows.iter().map(|r| r.group_by).collect();
        design.auto_group = true;
        let auto: Vec<bool> = design.rows.iter().map(|r| design.grouped(r)).collect();
        design.auto_group = auto == explicit;
        design
    }

    /// Add `name` from `schema` (aliased when already present) and join it to
    /// the tables already in the design along their foreign keys.
    pub fn add_table(&mut self, schema: &SchemaObjects, name: &str) -> QbTable {
        let taken = |q: &str, tables: &[QbTable]| {
            tables.iter().any(|t| t.qualifier().eq_ignore_ascii_case(q))
        };
        let alias = if taken(name, &self.tables) {
            (2..)
                .map(|i| format!("{name}{i}"))
                .find(|a| !taken(a, &self.tables))
        } else {
            None
        };
        let table = QbTable {
            schema: None,
            name: name.to_string(),
            alias,
        };
        let mut canvas = QueryCanvas::default();
        canvas.model.tables = self.tables.clone();
        canvas.add_table(table.clone(), 0.0, 0.0, &foreign_keys(schema));
        self.joins.extend(canvas.model.joins);
        self.tables.push(table.clone());
        table
    }

    /// Remove table `index` with its joins and the rows / conditions naming it.
    pub fn remove_table(&mut self, index: usize) {
        if index >= self.tables.len() {
            return;
        }
        let q = self.tables.remove(index).qualifier().to_string();
        let same = |s: &str| s.eq_ignore_ascii_case(&q);
        self.joins
            .retain(|j| !same(&j.left_table) && !same(&j.right_table));
        self.raw_joins.retain(|j| !same(&j.table));
        self.rows
            .retain(|r| !split_column(&r.column).0.is_some_and(|t| same(&t)));
    }
}

/// Every foreign key of `schema`, one entry per column pair.
pub fn foreign_keys(schema: &SchemaObjects) -> Vec<ForeignKeyInfo> {
    let mut out = Vec::new();
    for t in &schema.tables {
        for c in &t.constraints {
            if let ConstraintKind::ForeignKey {
                columns,
                ref_schema,
                ref_table,
                ref_columns,
            } = &c.kind
            {
                let targets = if ref_columns.is_empty() {
                    schema
                        .tables
                        .iter()
                        .find(|p| &p.name == ref_table)
                        .map(tabula_meta::primary_key_columns)
                        .unwrap_or_default()
                } else {
                    ref_columns.clone()
                };
                for (s, d) in columns.iter().zip(&targets) {
                    out.push(ForeignKeyInfo {
                        constraint_name: c.name.clone(),
                        source_table: t.name.clone(),
                        source_column: s.clone(),
                        target_schema: ref_schema.clone().unwrap_or_else(|| schema.schema.clone()),
                        target_table: ref_table.clone(),
                        target_column: d.clone(),
                    });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_meta::{Column, Constraint, Table};
    use tabula_sql::{Dialect, JoinKind};

    fn col(name: &str, pk: bool) -> Column {
        Column {
            name: name.into(),
            type_name: "integer".into(),
            nullable: false,
            default: None,
            primary_key: pk,
            auto_increment: false,
            comment: None,
        }
    }

    fn fk(name: &str, cols: &[&str], table: &str, refs: &[&str]) -> Constraint {
        Constraint {
            name: name.into(),
            kind: ConstraintKind::ForeignKey {
                columns: cols.iter().map(|s| s.to_string()).collect(),
                ref_schema: None,
                ref_table: table.into(),
                ref_columns: refs.iter().map(|s| s.to_string()).collect(),
            },
        }
    }

    fn shop() -> SchemaObjects {
        let table = |name: &str, cols: Vec<Column>, constraints| Table {
            name: name.into(),
            columns: cols,
            indexes: vec![],
            constraints,
            comment: None,
        };
        SchemaObjects {
            schema: "public".into(),
            tables: vec![
                table(
                    "customers",
                    vec![col("id", true), col("name", false)],
                    vec![],
                ),
                table(
                    "orders",
                    vec![col("id", true), col("customer_id", false)],
                    vec![fk(
                        "orders_customer_fk",
                        &["customer_id"],
                        "customers",
                        &["id"],
                    )],
                ),
                table(
                    "order_items",
                    vec![
                        col("order_id", true),
                        col("product_id", true),
                        col("qty", false),
                    ],
                    vec![
                        fk("items_order_fk", &["order_id"], "orders", &[]),
                        fk("items_product_fk", &["product_id"], "products", &["id"]),
                    ],
                ),
                table(
                    "products",
                    vec![col("id", true), col("price", false)],
                    vec![],
                ),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn adding_tables_suggests_fk_joins() {
        let schema = shop();
        let mut d = Design::default();
        d.add_table(&schema, "customers");
        d.add_table(&schema, "orders");
        d.add_table(&schema, "order_items");
        assert_eq!(d.joins.len(), 2);
        assert_eq!(
            d.joins[0],
            QbJoin {
                kind: JoinKind::Inner,
                left_table: "customers".into(),
                left_column: "id".into(),
                right_table: "orders".into(),
                right_column: "customer_id".into(),
            }
        );
        // FK without a column list targets the parent's primary key.
        assert_eq!(d.joins[1].left_table, "orders");
        assert_eq!(d.joins[1].left_column, "id");
        assert_eq!(d.joins[1].right_column, "order_id");
        // The same table twice gets an alias.
        let again = d.add_table(&schema, "customers");
        assert_eq!(again.alias.as_deref(), Some("customers2"));
        d.remove_table(3);
        assert_eq!(d.tables.len(), 3);
        d.remove_table(0);
        assert_eq!(d.joins.len(), 1);
    }

    #[test]
    fn grid_maps_to_sql_with_automatic_group_by() {
        let schema = shop();
        let mut d = Design::default();
        d.add_table(&schema, "customers");
        d.add_table(&schema, "orders");
        d.rows.push(GridRow::new("customers.name"));
        d.rows.push(GridRow {
            alias: "n".into(),
            aggregate: Some(AggregateFn::Count),
            sort: Some(SortDir::Desc),
            ..GridRow::new("orders.id")
        });
        d.where_.items.push(ConditionNode::Predicate {
            left: "customers.name".into(),
            op: "LIKE".into(),
            right: "'A%'".into(),
        });
        // Incomplete rows are ignored.
        d.where_.items.push(ConditionNode::Predicate {
            left: " ".into(),
            op: "=".into(),
            right: "1".into(),
        });
        d.where_.items.push(ConditionNode::Predicate {
            left: "customers.id".into(),
            op: ">".into(),
            right: "".into(),
        });
        d.having.items.push(ConditionNode::Predicate {
            left: "COUNT(orders.id)".into(),
            op: ">".into(),
            right: "1".into(),
        });
        d.limit = Some(10);
        let sql = d.to_model().to_sql(Dialect::Postgres);
        assert_eq!(
            sql,
            "SELECT customers.name, COUNT(orders.id) AS n\n\
             FROM customers\n\
             INNER JOIN orders ON customers.id = orders.customer_id\n\
             WHERE customers.name LIKE 'A%'\n\
             GROUP BY customers.name\n\
             HAVING COUNT(orders.id) > 1\n\
             ORDER BY n DESC\n\
             LIMIT 10"
        );
        // Without aggregates nothing is grouped.
        d.rows[1].aggregate = None;
        assert!(!d.to_model().to_sql(Dialect::Postgres).contains("GROUP BY"));
    }

    #[test]
    fn sql_round_trips_through_the_design() {
        let sql = "SELECT DISTINCT c.name, SUM(p.price) AS total\n\
                   FROM customers c\n\
                   LEFT JOIN orders o ON c.id = o.customer_id\n\
                   WHERE (c.name = 'x' OR c.id > 3) AND o.id IS NOT NULL\n\
                   GROUP BY c.name\n\
                   LIMIT 5";
        let (model, warnings) = QueryModel::from_sql(sql, Dialect::Postgres);
        assert!(warnings.is_empty(), "{warnings:?}");
        let d = Design::from_model(&model);
        assert!(d.distinct && d.auto_group);
        assert_eq!(d.limit, Some(5));
        assert_eq!(d.rows[0].column, "c.name");
        assert_eq!(d.rows[1].alias, "total");
        assert_eq!(d.joins[0].kind, JoinKind::Left);
        assert_eq!(d.where_.op, LogicalOp::And);
        assert_eq!(d.where_.items.len(), 2);
        assert!(matches!(
            &d.where_.items[0],
            ConditionNode::Group { op: LogicalOp::Or, children } if children.len() == 2
        ));
        assert_eq!(d.to_model(), model);
        assert_eq!(
            d.to_model().to_sql(Dialect::Postgres),
            model.to_sql(Dialect::Postgres)
        );
    }

    #[test]
    fn explicit_group_by_is_kept() {
        // Grouping by a column that is not shown cannot be automatic.
        let sql = "SELECT COUNT(*) FROM orders GROUP BY orders.customer_id";
        let (model, _) = QueryModel::from_sql(sql, Dialect::Postgres);
        let d = Design::from_model(&model);
        assert!(!d.auto_group);
        assert_eq!(
            d.to_model().to_sql(Dialect::Postgres),
            model.to_sql(Dialect::Postgres)
        );
        assert!(
            d.to_model()
                .to_sql(Dialect::Postgres)
                .contains("GROUP BY orders.customer_id")
        );
    }

    #[test]
    fn single_condition_and_operators_without_value() {
        let mut g = CondGroup::default();
        g.items.push(ConditionNode::Predicate {
            left: "a".into(),
            op: "IS NULL".into(),
            right: "ignored".into(),
        });
        assert_eq!(
            g.to_node(),
            Some(ConditionNode::Predicate {
                left: "a".into(),
                op: "IS NULL".into(),
                right: String::new(),
            })
        );
        g.items.push(ConditionNode::Group {
            op: LogicalOp::Or,
            children: vec![],
        });
        // Empty sub-groups vanish.
        assert!(matches!(g.to_node(), Some(ConditionNode::Predicate { .. })));
        assert_eq!(split_column("t.c"), (Some("t".into()), "c".into()));
        assert_eq!(split_column("*"), (None, "*".into()));
        assert!(!op_takes_value("is not null"));
    }
}
