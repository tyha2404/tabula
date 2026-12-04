//! Regression tests: composite FK joins, one-to-one cardinality, layered layout.

use tabula_core::ForeignKeyInfo;
use tabula_diagram::query_canvas::QueryCanvas;
use tabula_diagram::{Cardinality, Diagram, DiagramNode, auto_layout, from_schema};
use tabula_meta::{Column, Constraint, ConstraintKind, Index, SchemaObjects, Table};
use tabula_sql::{JoinKind, QbJoin, QbTable};

fn col(n: &str, pk: bool, nullable: bool) -> Column {
    Column {
        name: n.into(),
        type_name: "int".into(),
        nullable,
        default: None,
        primary_key: pk,
        auto_increment: false,
        comment: None,
    }
}

fn fk(name: &str, cols: &[&str], ref_table: &str, ref_cols: &[&str]) -> Constraint {
    Constraint {
        name: name.into(),
        kind: ConstraintKind::ForeignKey {
            columns: cols.iter().map(|c| c.to_string()).collect(),
            ref_schema: None,
            ref_table: ref_table.into(),
            ref_columns: ref_cols.iter().map(|c| c.to_string()).collect(),
        },
    }
}

fn table(name: &str, columns: Vec<Column>, constraints: Vec<Constraint>) -> Table {
    Table {
        name: name.into(),
        columns,
        indexes: vec![],
        constraints,
        comment: None,
    }
}

fn qb(name: &str) -> QbTable {
    QbTable {
        schema: None,
        name: name.into(),
        alias: None,
    }
}

// ---- Bug 11: composite FK ------------------------------------------------------------------

fn fk_row(c: &str, src: &str, s: &str, tgt: &str, t: &str) -> ForeignKeyInfo {
    ForeignKeyInfo {
        constraint_name: c.into(),
        source_table: src.into(),
        source_column: s.into(),
        target_schema: "public".into(),
        target_table: tgt.into(),
        target_column: t.into(),
    }
}

fn join(l: &str, lc: &str, r: &str, rc: &str) -> QbJoin {
    QbJoin {
        kind: JoinKind::Inner,
        left_table: l.into(),
        left_column: lc.into(),
        right_table: r.into(),
        right_column: rc.into(),
    }
}

#[test]
fn composite_fk_auto_join_pairs_every_column_by_position() {
    // Rows of two constraints interleaved; only the first constraint is used, fully.
    let fks = vec![
        fk_row("fk", "child", "pa", "parent", "a"),
        fk_row("fk2", "child", "qa", "parent", "a"),
        fk_row("fk", "child", "pb", "parent", "b"),
        fk_row("fk2", "child", "qb", "parent", "b"),
    ];
    let mut cv = QueryCanvas::default();
    cv.add_table(qb("parent"), 0.0, 0.0, &fks);
    cv.add_table(qb("child"), 0.0, 0.0, &fks);
    assert_eq!(
        cv.model.joins,
        vec![
            join("parent", "a", "child", "pa"),
            join("parent", "b", "child", "pb"),
        ]
    );

    // Reverse direction (child on canvas first).
    let mut cv = QueryCanvas::default();
    cv.add_table(qb("child"), 0.0, 0.0, &fks);
    cv.add_table(qb("parent"), 0.0, 0.0, &fks);
    assert_eq!(
        cv.model.joins,
        vec![
            join("child", "pa", "parent", "a"),
            join("child", "pb", "parent", "b"),
        ]
    );
}

#[test]
fn composite_fk_edge_pairs_columns_with_referenced_primary_key() {
    // FK written without a column list (`REFERENCES parent`): pair with parent's PK.
    let parent = table(
        "parent",
        vec![col("b", false, false), col("a", false, false)],
        vec![Constraint {
            name: "parent_pk".into(),
            kind: ConstraintKind::PrimaryKey {
                columns: vec!["a".into(), "b".into()],
            },
        }],
    );
    let child = table(
        "child",
        vec![
            col("id", true, false),
            col("pa", false, false),
            col("pb", false, false),
        ],
        vec![fk("fk", &["pa", "pb"], "parent", &[])],
    );
    let d = from_schema(&SchemaObjects {
        schema: "s".into(),
        tables: vec![parent, child],
        ..Default::default()
    });
    assert_eq!(d.edges[0].from_columns, vec!["pa", "pb"]);
    assert_eq!(d.edges[0].to_columns, vec!["a", "b"]);
}

// ---- Bug 13: one-to-one --------------------------------------------------------------------

#[test]
fn unique_or_primary_key_fk_is_one_to_one() {
    let users = table("users", vec![col("id", true, false)], vec![]);
    // FK column is the PK.
    let profile = table(
        "profile",
        vec![col("id", true, false)],
        vec![fk("fk_profile", &["id"], "users", &["id"])],
    );
    // FK column has a UNIQUE constraint (nullable: still at most one).
    let passport = table(
        "passport",
        vec![col("id", true, false), col("user_id", false, true)],
        vec![
            fk("fk_passport", &["user_id"], "users", &["id"]),
            Constraint {
                name: "uq".into(),
                kind: ConstraintKind::Unique {
                    columns: vec!["user_id".into()],
                },
            },
        ],
    );
    // FK column has a unique index.
    let mut badge = table(
        "badge",
        vec![col("id", true, false), col("user_id", false, false)],
        vec![fk("fk_badge", &["user_id"], "users", &["id"])],
    );
    badge.indexes.push(Index {
        name: "ux".into(),
        columns: vec!["user_id".into()],
        unique: true,
    });
    // Plain FK: one-to-many.
    let orders = table(
        "orders",
        vec![col("id", true, false), col("user_id", false, false)],
        vec![fk("fk_orders", &["user_id"], "users", &["id"])],
    );
    // FK is only part of a composite PK: one-to-many.
    let items = table(
        "items",
        vec![col("user_id", true, false), col("n", true, false)],
        vec![fk("fk_items", &["user_id"], "users", &["id"])],
    );
    let d = from_schema(&SchemaObjects {
        schema: "s".into(),
        tables: vec![users, profile, passport, badge, orders, items],
        ..Default::default()
    });
    let card = |name: &str| d.edges.iter().find(|e| e.name == name).unwrap().cardinality;
    assert_eq!(card("fk_profile"), Cardinality::OneToOne);
    assert_eq!(card("fk_passport"), Cardinality::OneToOne);
    assert_eq!(card("fk_badge"), Cardinality::OneToOne);
    assert_eq!(card("fk_orders"), Cardinality::OneToMany);
    assert_eq!(card("fk_items"), Cardinality::OneToMany);
}

// ---- Bug 12: layered layout ----------------------------------------------------------------

fn overlaps(a: &DiagramNode, b: &DiagramNode) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

fn assert_no_overlap(d: &Diagram) {
    for (i, a) in d.nodes.iter().enumerate() {
        for b in &d.nodes[i + 1..] {
            assert!(!overlaps(a, b), "{} overlaps {}", a.table, b.table);
        }
    }
}

fn node<'a>(d: &'a Diagram, t: &str) -> &'a DiagramNode {
    d.nodes.iter().find(|n| n.table == t).unwrap()
}

fn chain_schema(spec: &[(&str, &[&str])]) -> SchemaObjects {
    SchemaObjects {
        schema: "s".into(),
        tables: spec
            .iter()
            .map(|(n, refs)| {
                let mut cols = vec![col("id", true, false)];
                let mut cons = vec![];
                for r in refs.iter() {
                    cols.push(col(&format!("{r}_id"), false, false));
                    cons.push(fk(
                        &format!("fk_{n}_{r}"),
                        &[&format!("{r}_id")],
                        r,
                        &["id"],
                    ));
                }
                table(n, cols, cons)
            })
            .collect(),
        ..Default::default()
    }
}

#[test]
fn layout_is_layered_by_fk_depth_without_overlaps() {
    let objs = chain_schema(&[
        ("a", &["b"]),
        ("b", &["c"]),
        ("c", &[]),
        ("d", &[]),
        ("e", &["c"]),
        ("f", &["a", "c"]),
    ]);
    let d = from_schema(&objs);
    assert_no_overlap(&d);
    // Every edge points from a child in a later layer to its parent in an earlier one.
    for e in &d.edges {
        assert!(
            node(&d, &e.from_table).x > node(&d, &e.to_table).x,
            "edge {} -> {} goes backwards",
            e.from_table,
            e.to_table
        );
    }
    // Same depth → same layer.
    assert_eq!(node(&d, "b").x, node(&d, "e").x);
    assert!(node(&d, "a").x > node(&d, "b").x);
    assert!(node(&d, "f").x > node(&d, "a").x);
}

#[test]
fn layout_orders_layers_by_barycenter() {
    // p1, p2 in layer 0; c2 (-> p2) listed before c1 (-> p1). Without reordering the two
    // edges would cross.
    let objs = chain_schema(&[("p1", &[]), ("p2", &[]), ("c2", &["p2"]), ("c1", &["p1"])]);
    let d = from_schema(&objs);
    assert_no_overlap(&d);
    let (p1, p2, c1, c2) = (
        node(&d, "p1"),
        node(&d, "p2"),
        node(&d, "c1"),
        node(&d, "c2"),
    );
    assert_eq!(p1.x, p2.x);
    assert_eq!(c1.x, c2.x);
    assert_eq!(p1.y < p2.y, c1.y < c2.y, "edges cross");
}

#[test]
fn layout_handles_cycles_self_references_and_many_tables() {
    let mut spec: Vec<(String, Vec<String>)> = vec![
        ("x".into(), vec!["y".into()]),
        ("y".into(), vec!["x".into()]),
        ("s".into(), vec!["s".into()]),
    ];
    for i in 0..40 {
        spec.push((
            format!("t{i}"),
            if i > 0 {
                vec![format!("t{}", i / 2)]
            } else {
                vec![]
            },
        ));
    }
    for i in 0..10 {
        spec.push((format!("iso{i}"), vec![]));
    }
    let refs: Vec<Vec<&str>> = spec
        .iter()
        .map(|(_, r)| r.iter().map(String::as_str).collect())
        .collect();
    let spec2: Vec<(&str, &[&str])> = spec
        .iter()
        .zip(refs.iter())
        .map(|((n, _), r)| (n.as_str(), r.as_slice()))
        .collect();
    let d = from_schema(&chain_schema(&spec2));
    assert_no_overlap(&d);
    let backwards = d
        .edges
        .iter()
        .filter(|e| node(&d, &e.from_table).x <= node(&d, &e.to_table).x)
        .count();
    // Only the cycle edge and the self reference may not point "forward".
    assert!(backwards <= 2, "{backwards} edges go backwards");

    // Layout also works on an arbitrary slice with no edges.
    let mut nodes = d.nodes.clone();
    auto_layout(&mut nodes, &[]);
    assert_no_overlap(&Diagram {
        nodes,
        ..Default::default()
    });
}
