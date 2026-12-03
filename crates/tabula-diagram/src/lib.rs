//! Interactive ER Diagram model, reverse engineering from `tabula-meta`, and layout.

pub mod query_canvas;

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tabula_meta::{ConstraintKind, SchemaObjects};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cardinality {
    OneToOne,
    OneToMany,
    ZeroOrOneToMany,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagramNode {
    pub table: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub columns: Vec<DiagramColumn>,
    pub group_color: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagramColumn {
    pub name: String,
    pub type_name: String,
    pub primary_key: bool,
    pub foreign_key: bool,
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagramEdge {
    pub name: String,
    pub from_table: String,
    pub from_columns: Vec<String>,
    pub to_table: String,
    pub to_columns: Vec<String>,
    pub cardinality: Cardinality,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Diagram {
    pub schema: String,
    pub nodes: Vec<DiagramNode>,
    pub edges: Vec<DiagramEdge>,
}

/// Reverse-engineer an ER [`Diagram`] from [`SchemaObjects`] with an automatic grid/layered layout.
pub fn from_schema(objects: &SchemaObjects) -> Diagram {
    let mut nodes = Vec::with_capacity(objects.tables.len());
    let mut edges = Vec::new();

    for table in &objects.tables {
        let mut fk_cols = Vec::new();
        for c in &table.constraints {
            if let ConstraintKind::ForeignKey {
                columns,
                ref_table,
                ref_columns,
                ..
            } = &c.kind
            {
                fk_cols.extend(columns.iter().cloned());
                let any_nullable = columns.iter().any(|cn| {
                    table
                        .columns
                        .iter()
                        .find(|col| &col.name == cn)
                        .is_some_and(|col| col.nullable)
                });
                let cardinality = if any_nullable {
                    Cardinality::ZeroOrOneToMany
                } else {
                    Cardinality::OneToMany
                };
                edges.push(DiagramEdge {
                    name: c.name.clone(),
                    from_table: table.name.clone(),
                    from_columns: columns.clone(),
                    to_table: ref_table.clone(),
                    to_columns: ref_columns.clone(),
                    cardinality,
                });
            }
        }

        let columns: Vec<DiagramColumn> = table
            .columns
            .iter()
            .map(|c| DiagramColumn {
                name: c.name.clone(),
                type_name: c.type_name.clone(),
                primary_key: c.primary_key,
                foreign_key: fk_cols.contains(&c.name),
                nullable: c.nullable,
            })
            .collect();

        let height = 36.0 + (columns.len() as f32) * 22.0;
        nodes.push(DiagramNode {
            table: table.name.clone(),
            x: 0.0,
            y: 0.0,
            width: 240.0,
            height,
            columns,
            group_color: None,
        });
    }

    auto_layout(&mut nodes, &edges);

    Diagram {
        schema: objects.schema.clone(),
        nodes,
        edges,
    }
}

/// Simple layered/grid auto-layout: referenced parent tables are placed in earlier columns.
pub fn auto_layout(nodes: &mut [DiagramNode], edges: &[DiagramEdge]) {
    let mut in_degree: HashMap<&str, usize> = nodes.iter().map(|n| (n.table.as_str(), 0)).collect();
    for e in edges {
        if e.from_table != e.to_table
            && let Some(deg) = in_degree.get_mut(e.from_table.as_str())
        {
            *deg += 1;
        }
    }

    let mut order: Vec<usize> = (0..nodes.len()).collect();
    order.sort_by_key(|&i| in_degree.get(nodes[i].table.as_str()).copied().unwrap_or(0));

    let cols = 3usize;
    let x_gap = 290.0f32;
    let y_gap = 40.0f32;
    let mut col_y = vec![24.0f32; cols];

    for (pos, idx) in order.into_iter().enumerate() {
        let col = pos % cols;
        nodes[idx].x = 24.0 + (col as f32) * x_gap;
        nodes[idx].y = col_y[col];
        col_y[col] += nodes[idx].height + y_gap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_meta::{Column, Constraint, Table};

    #[test]
    fn reverse_engineers_tables_and_edges() {
        let objects = SchemaObjects {
            schema: "public".into(),
            tables: vec![
                Table {
                    name: "users".into(),
                    columns: vec![Column {
                        name: "id".into(),
                        type_name: "integer".into(),
                        nullable: false,
                        default: None,
                        primary_key: true,
                        auto_increment: true,
                        comment: None,
                    }],
                    indexes: vec![],
                    constraints: vec![],
                    comment: None,
                },
                Table {
                    name: "orders".into(),
                    columns: vec![
                        Column {
                            name: "id".into(),
                            type_name: "integer".into(),
                            nullable: false,
                            default: None,
                            primary_key: true,
                            auto_increment: true,
                            comment: None,
                        },
                        Column {
                            name: "user_id".into(),
                            type_name: "integer".into(),
                            nullable: false,
                            default: None,
                            primary_key: false,
                            auto_increment: false,
                            comment: None,
                        },
                    ],
                    indexes: vec![],
                    constraints: vec![Constraint {
                        name: "fk_orders_user".into(),
                        kind: ConstraintKind::ForeignKey {
                            columns: vec!["user_id".into()],
                            ref_schema: Some("public".into()),
                            ref_table: "users".into(),
                            ref_columns: vec!["id".into()],
                        },
                    }],
                    comment: None,
                },
            ],
            ..Default::default()
        };

        let diagram = from_schema(&objects);
        assert_eq!(diagram.nodes.len(), 2);
        assert_eq!(diagram.edges.len(), 1);
        assert_eq!(diagram.edges[0].from_table, "orders");
        assert_eq!(diagram.edges[0].to_table, "users");
        assert_eq!(diagram.edges[0].cardinality, Cardinality::OneToMany);
    }
}
