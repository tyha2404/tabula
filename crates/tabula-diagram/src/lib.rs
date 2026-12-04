//! Interactive ER Diagram model, reverse engineering from `tabula-meta`, and layout.

pub mod persist;
pub mod query_canvas;
pub mod render;

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use tabula_meta::{ConstraintKind, SchemaObjects, Table, primary_key_columns};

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

/// Reverse-engineer an ER [`Diagram`] from [`SchemaObjects`] with an automatic layered layout.
///
/// Each foreign key becomes one edge from the referencing (child) table to the referenced
/// (parent) table; `from_columns[i]` pairs with `to_columns[i]`. A foreign key declared
/// without a column list references the parent's primary key, in key order.
///
/// Cardinality: `OneToOne` when the foreign-key columns are exactly the child's primary
/// key or a unique constraint / unique index; otherwise `ZeroOrOneToMany` when any FK
/// column is nullable and `OneToMany` when none is.
pub fn from_schema(objects: &SchemaObjects) -> Diagram {
    let mut nodes = Vec::with_capacity(objects.tables.len());
    let mut edges = Vec::new();
    let tables: HashMap<&str, &Table> = objects
        .tables
        .iter()
        .map(|t| (t.name.as_str(), t))
        .collect();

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
                let to_columns = if ref_columns.is_empty() {
                    tables
                        .get(ref_table.as_str())
                        .map(|t| primary_key_columns(t))
                        .unwrap_or_default()
                } else {
                    ref_columns.clone()
                };
                let any_nullable = columns.iter().any(|cn| {
                    table
                        .columns
                        .iter()
                        .find(|col| &col.name == cn)
                        .is_some_and(|col| col.nullable)
                });
                let cardinality = if is_unique_column_set(table, columns) {
                    Cardinality::OneToOne
                } else if any_nullable {
                    Cardinality::ZeroOrOneToMany
                } else {
                    Cardinality::OneToMany
                };
                edges.push(DiagramEdge {
                    name: c.name.clone(),
                    from_table: table.name.clone(),
                    from_columns: columns.clone(),
                    to_table: ref_table.clone(),
                    to_columns,
                    cardinality,
                });
            }
        }

        let pk = primary_key_columns(table);
        let columns: Vec<DiagramColumn> = table
            .columns
            .iter()
            .map(|c| DiagramColumn {
                name: c.name.clone(),
                type_name: c.type_name.clone(),
                primary_key: c.primary_key || pk.contains(&c.name),
                foreign_key: fk_cols.contains(&c.name),
                nullable: c.nullable,
            })
            .collect();

        let height = render::node_height(columns.len());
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

/// Whether `name` matches the table filter `filter`: a list of patterns
/// separated by commas or whitespace, where `*` matches any run of
/// characters (case-insensitive). An empty filter matches every table.
pub fn table_matches(filter: &str, name: &str) -> bool {
    let mut patterns = filter
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .peekable();
    if patterns.peek().is_none() {
        return true;
    }
    let name = name.to_lowercase();
    patterns.any(|p| glob_match(&p.to_lowercase(), &name))
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || !text[first.len()..].ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// `objects` reduced to the tables matching `filter` (see [`table_matches`]).
pub fn filter_tables(objects: &SchemaObjects, filter: &str) -> SchemaObjects {
    SchemaObjects {
        schema: objects.schema.clone(),
        tables: objects
            .tables
            .iter()
            .filter(|t| table_matches(filter, &t.name))
            .cloned()
            .collect(),
        ..SchemaObjects::default()
    }
}

/// Whether `columns` (as a set) is the primary key, a unique constraint or a unique index
/// of `table`, i.e. each value combination occurs at most once.
fn is_unique_column_set(table: &Table, columns: &[String]) -> bool {
    if columns.is_empty() {
        return false;
    }
    let wanted: HashSet<&str> = columns.iter().map(String::as_str).collect();
    let same = |cols: &[String]| {
        cols.len() == wanted.len() && cols.iter().all(|c| wanted.contains(c.as_str()))
    };
    same(&primary_key_columns(table))
        || table.constraints.iter().any(|c| match &c.kind {
            ConstraintKind::Unique { columns } | ConstraintKind::PrimaryKey { columns } => {
                same(columns)
            }
            _ => false,
        })
        || table.indexes.iter().any(|i| i.unique && same(&i.columns))
}

const MARGIN: f32 = 24.0;
const LAYER_GAP: f32 = 80.0;
const NODE_GAP: f32 = 40.0;
const SWEEPS: usize = 8;
/// Layers up to this tall are never wrapped into several columns.
const MIN_COLUMN_HEIGHT: f32 = 900.0;

/// Layered (Sugiyama-style) auto-layout.
///
/// 1. Cycles are broken by ignoring DFS back edges; self references are ignored.
/// 2. Each table is ranked by its foreign-key depth: tables referencing nothing are in
///    layer 0 (left), a child is one layer right of its deepest parent. Edges therefore
///    point right-to-left (child → parent).
/// 3. Within each layer, tables are ordered by the barycenter of their neighbours in the
///    adjacent layers (alternating down / up sweeps) to reduce edge crossings.
/// 4. Layers are placed left to right and stacked vertically with fixed gaps, so boxes
///    never overlap; a layer much taller than the layout is wide wraps into several
///    adjacent columns. Tables without any relationship are placed in a grid to the right.
pub fn auto_layout(nodes: &mut [DiagramNode], edges: &[DiagramEdge]) {
    let n = nodes.len();
    if n == 0 {
        return;
    }
    let index: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, nd)| (nd.table.as_str(), i))
        .collect();

    // child -> parents (deduplicated, no self loops).
    let mut parents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for e in edges {
        if let (Some(&c), Some(&p)) = (
            index.get(e.from_table.as_str()),
            index.get(e.to_table.as_str()),
        ) && c != p
            && !parents[c].contains(&p)
        {
            parents[c].push(p);
        }
    }
    let parents = break_cycles(&parents);
    let mut neighbours: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (c, ps) in parents.iter().enumerate() {
        for &p in ps {
            neighbours[c].push(p);
            neighbours[p].push(c);
        }
    }

    // Ranks (longest path from a root), memoised.
    let mut rank: Vec<Option<usize>> = vec![None; n];
    for i in 0..n {
        compute_rank(i, &parents, &mut rank);
    }
    let rank: Vec<usize> = rank.into_iter().map(|r| r.unwrap_or(0)).collect();

    let (connected, isolated): (Vec<usize>, Vec<usize>) =
        (0..n).partition(|&i| !neighbours[i].is_empty());

    let layer_count = connected.iter().map(|&i| rank[i] + 1).max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); layer_count];
    for &i in &connected {
        layers[rank[i]].push(i);
    }

    order_by_barycenter(&mut layers, &neighbours, &rank);

    // Coordinates. A layer taller than the target height is wrapped into
    // several adjacent columns (in order), so wide fan-outs (one parent with
    // a hundred children) keep a sensible aspect ratio.
    let area: f32 = connected
        .iter()
        .map(|&i| (nodes[i].width + NODE_GAP) * (nodes[i].height + NODE_GAP))
        .sum();
    let max_height = (area * 0.75).sqrt().max(MIN_COLUMN_HEIGHT);
    let mut columns: Vec<Vec<usize>> = Vec::new();
    for layer in &layers {
        let mut current: Vec<usize> = Vec::new();
        let mut height = 0.0f32;
        for &i in layer {
            if !current.is_empty() && height + NODE_GAP + nodes[i].height > max_height {
                columns.push(std::mem::take(&mut current));
            }
            height = if current.is_empty() {
                nodes[i].height
            } else {
                height + NODE_GAP + nodes[i].height
            };
            current.push(i);
        }
        if !current.is_empty() {
            columns.push(current);
        }
    }
    let column_heights: Vec<f32> = columns
        .iter()
        .map(|l| {
            l.iter().map(|&i| nodes[i].height).sum::<f32>()
                + NODE_GAP * l.len().saturating_sub(1) as f32
        })
        .collect();
    let tallest = column_heights.iter().copied().fold(0.0f32, f32::max);
    let mut x = MARGIN;
    for (column, h) in columns.iter().zip(&column_heights) {
        let mut y = MARGIN + (tallest - h) / 2.0;
        let mut width = 0.0f32;
        for &i in column {
            nodes[i].x = x;
            nodes[i].y = y;
            y += nodes[i].height + NODE_GAP;
            width = width.max(nodes[i].width);
        }
        x += width + LAYER_GAP;
    }

    // Unrelated tables: a roughly square grid right of the layered part.
    if !isolated.is_empty() {
        let cols = (isolated.len() as f32).sqrt().ceil() as usize;
        let col_width = isolated
            .iter()
            .map(|&i| nodes[i].width)
            .fold(0.0f32, f32::max);
        let mut y = MARGIN;
        for row in isolated.chunks(cols) {
            let row_height = row.iter().map(|&i| nodes[i].height).fold(0.0f32, f32::max);
            for (c, &i) in row.iter().enumerate() {
                nodes[i].x = x + c as f32 * (col_width + NODE_GAP);
                nodes[i].y = y;
            }
            y += row_height + NODE_GAP;
        }
    }
}

/// Remove DFS back edges from the child → parents graph so it becomes acyclic.
fn break_cycles(parents: &[Vec<usize>]) -> Vec<Vec<usize>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        New,
        Active,
        Done,
    }
    let n = parents.len();
    let mut mark = vec![Mark::New; n];
    let mut kept: Vec<Vec<usize>> = vec![Vec::new(); n];
    for start in 0..n {
        if mark[start] != Mark::New {
            continue;
        }
        // Iterative DFS: (node, next parent position).
        let mut stack = vec![(start, 0usize)];
        mark[start] = Mark::Active;
        while let Some(top) = stack.last_mut() {
            let (v, pos) = *top;
            if let Some(&p) = parents[v].get(pos) {
                top.1 += 1;
                match mark[p] {
                    Mark::Active => {} // back edge: drop it
                    Mark::Done => kept[v].push(p),
                    Mark::New => {
                        kept[v].push(p);
                        mark[p] = Mark::Active;
                        stack.push((p, 0));
                    }
                }
            } else {
                mark[v] = Mark::Done;
                stack.pop();
            }
        }
    }
    kept
}

fn compute_rank(start: usize, parents: &[Vec<usize>], rank: &mut [Option<usize>]) {
    // Iterative post-order over the (acyclic) parent graph.
    let mut stack = vec![start];
    while let Some(&v) = stack.last() {
        if rank[v].is_some() {
            stack.pop();
            continue;
        }
        let pending: Vec<usize> = parents[v]
            .iter()
            .copied()
            .filter(|&p| rank[p].is_none())
            .collect();
        if pending.is_empty() {
            rank[v] = Some(
                parents[v]
                    .iter()
                    .map(|&p| rank[p].unwrap_or(0) + 1)
                    .max()
                    .unwrap_or(0),
            );
            stack.pop();
        } else {
            stack.extend(pending);
        }
    }
}

/// Reorder nodes inside each layer by the mean relative position of their neighbours in
/// the layers already processed by the sweep (down: earlier layers, up: later layers).
fn order_by_barycenter(layers: &mut [Vec<usize>], neighbours: &[Vec<usize>], rank: &[usize]) {
    let n = neighbours.len();
    let mut pos = vec![0.0f32; n];
    let refresh = |layers: &[Vec<usize>], pos: &mut [f32]| {
        for layer in layers {
            let len = layer.len().max(1) as f32;
            for (k, &i) in layer.iter().enumerate() {
                pos[i] = (k as f32 + 0.5) / len;
            }
        }
    };
    refresh(layers, &mut pos);

    for sweep in 0..SWEEPS {
        let down = sweep % 2 == 0;
        let order: Vec<usize> = if down {
            (1..layers.len()).collect()
        } else {
            (0..layers.len().saturating_sub(1)).rev().collect()
        };
        for r in order {
            let mut keyed: Vec<(f32, usize, usize)> = layers[r]
                .iter()
                .enumerate()
                .map(|(k, &i)| {
                    let adj: Vec<f32> = neighbours[i]
                        .iter()
                        .filter(|&&j| if down { rank[j] < r } else { rank[j] > r })
                        .map(|&j| pos[j])
                        .collect();
                    let bary = if adj.is_empty() {
                        pos[i]
                    } else {
                        adj.iter().sum::<f32>() / adj.len() as f32
                    };
                    (bary, k, i)
                })
                .collect();
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            layers[r] = keyed.into_iter().map(|(_, _, i)| i).collect();
            let len = layers[r].len().max(1) as f32;
            for (k, &i) in layers[r].iter().enumerate() {
                pos[i] = (k as f32 + 0.5) / len;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_meta::{Column, Constraint, Table};

    #[test]
    fn wraps_tall_layers_into_columns() {
        // One parent with 120 children: the children layer wraps.
        let node = |name: String| DiagramNode {
            table: name,
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: render::node_height(4),
            columns: vec![],
            group_color: None,
        };
        let mut nodes = vec![node("root".into())];
        let mut edges = Vec::new();
        for i in 0..120 {
            nodes.push(node(format!("c{i}")));
            edges.push(DiagramEdge {
                name: format!("fk{i}"),
                from_table: format!("c{i}"),
                from_columns: vec![],
                to_table: "root".into(),
                to_columns: vec![],
                cardinality: Cardinality::OneToMany,
            });
        }
        auto_layout(&mut nodes, &edges);
        let (x0, y0, x1, y1) = nodes
            .iter()
            .fold((f32::MAX, f32::MAX, 0.0f32, 0.0f32), |b, n| {
                (
                    b.0.min(n.x),
                    b.1.min(n.y),
                    b.2.max(n.x + n.width),
                    b.3.max(n.y + n.height),
                )
            });
        let (w, h) = (x1 - x0, y1 - y0);
        assert!(h < 3.0 * w, "layout is {w} x {h}");
        // Children stay right of their parent.
        assert!(nodes[1..].iter().all(|n| n.x > nodes[0].x));
        for (i, a) in nodes.iter().enumerate() {
            for b in &nodes[i + 1..] {
                let apart = a.x + a.width <= b.x
                    || b.x + b.width <= a.x
                    || a.y + a.height <= b.y
                    || b.y + b.height <= a.y;
                assert!(apart, "{} overlaps {}", a.table, b.table);
            }
        }
    }

    #[test]
    fn filters_tables_by_glob_list() {
        assert!(table_matches("", "anything"));
        assert!(table_matches("s11_*", "S11_orders"));
        assert!(!table_matches("s11_*", "orders"));
        assert!(table_matches("users, *_items", "order_items"));
        assert!(table_matches("a*b*c", "axxbyyc"));
        assert!(!table_matches("a*b*c", "axxc"));
        assert!(table_matches("orders", "orders"));
        assert!(!table_matches("orders", "orders2"));
    }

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
