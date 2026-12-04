//! Regression tests for schema-compare ordering / quoting and typed data-compare keys.

use tabula_compare::*;
use tabula_core::Value;
use tabula_meta::{Column, Constraint, ConstraintKind, SchemaObjects, Table};
use tabula_sql::Dialect;

fn col(n: &str, pk: bool) -> Column {
    Column {
        name: n.into(),
        type_name: "integer".into(),
        nullable: !pk,
        default: None,
        primary_key: pk,
        auto_increment: false,
        comment: None,
    }
}

fn table(name: &str, refs: &[&str]) -> Table {
    Table {
        name: name.into(),
        columns: vec![col("id", true), col("ref_id", false)],
        indexes: vec![],
        constraints: refs
            .iter()
            .map(|r| Constraint {
                name: format!("fk_{name}_{r}"),
                kind: ConstraintKind::ForeignKey {
                    columns: vec!["ref_id".into()],
                    ref_schema: None,
                    ref_table: r.to_string(),
                    ref_columns: vec!["id".into()],
                },
            })
            .collect(),
        comment: None,
    }
}

fn objects(tables: Vec<Table>) -> SchemaObjects {
    SchemaObjects {
        schema: "s".into(),
        tables,
        ..Default::default()
    }
}

fn names(diff: &SchemaDiff) -> Vec<String> {
    diff.changes
        .iter()
        .map(|c| match c {
            SchemaChange::AddTable { name, .. } => format!("add {name}"),
            SchemaChange::DropTable { name, .. } => format!("drop {name}"),
            SchemaChange::AlterTable { name, .. } => format!("alter {name}"),
            SchemaChange::Object { kind, name, .. } => format!("{} {name}", kind.label()),
        })
        .collect()
}

#[test]
fn creates_parents_before_children() {
    // grandchild -> child -> parent, listed child-first.
    let src = objects(vec![
        table("grandchild", &["child"]),
        table("child", &["parent"]),
        table("parent", &[]),
        table("loner", &[]),
        table("selfref", &["selfref"]),
    ]);
    for d in [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite] {
        let diff = compare_schemas(d, None, &src, &objects(vec![]));
        let n = names(&diff);
        let pos = |t: &str| n.iter().position(|x| x == &format!("add {t}")).unwrap();
        assert!(pos("parent") < pos("child"), "{n:?}");
        assert!(pos("child") < pos("grandchild"), "{n:?}");
        assert_eq!(n.len(), 5, "{n:?}");
    }
}

#[test]
fn cyclic_foreign_keys_are_added_after_creating_tables() {
    let src = objects(vec![table("a", &["b"]), table("b", &["a"])]);
    let diff = compare_schemas(Dialect::Postgres, Some("public"), &src, &objects(vec![]));
    assert_eq!(names(&diff), vec!["add a", "add b", "alter a", "alter b"]);
    for c in &diff.changes {
        match c {
            SchemaChange::AddTable { ddl, .. } => assert!(!ddl.contains("FOREIGN KEY"), "{ddl}"),
            SchemaChange::AlterTable { name, statements } => {
                let other = if name == "a" { "b" } else { "a" };
                assert_eq!(
                    statements,
                    &vec![format!(
                        "ALTER TABLE \"public\".\"{name}\" ADD CONSTRAINT \"fk_{name}_{other}\" FOREIGN KEY (\"ref_id\") REFERENCES \"public\".\"{other}\" (\"id\");"
                    )]
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    // SQLite cannot ALTER TABLE ADD CONSTRAINT but accepts forward references.
    let diff = compare_schemas(Dialect::Sqlite, None, &src, &objects(vec![]));
    assert_eq!(names(&diff), vec!["add a", "add b"]);
}

#[test]
fn drops_children_first_with_dialect_quoting() {
    let tgt = objects(vec![table("parent", &[]), table("child", &["parent"])]);
    let diff = compare_schemas(Dialect::MySql, Some("db"), &objects(vec![]), &tgt);
    assert_eq!(
        diff.changes,
        vec![
            SchemaChange::DropTable {
                name: "child".into(),
                ddl: "DROP TABLE `db`.`child`;".into(),
            },
            SchemaChange::DropTable {
                name: "parent".into(),
                ddl: "DROP TABLE `db`.`parent`;".into(),
            },
        ]
    );

    // Cycles among dropped tables: drop the foreign keys first.
    let tgt = objects(vec![table("a", &["b"]), table("b", &["a"])]);
    let diff = compare_schemas(Dialect::MySql, None, &objects(vec![]), &tgt);
    assert_eq!(names(&diff), vec!["alter a", "alter b", "drop b", "drop a"]);
    assert_eq!(
        diff.changes[0],
        SchemaChange::AlterTable {
            name: "a".into(),
            statements: vec!["ALTER TABLE `a` DROP FOREIGN KEY `fk_a_b`;".into()],
        }
    );
}

#[test]
fn null_key_does_not_match_text_null() {
    let a = vec![vec![Value::Null, Value::Int(1)]];
    let b = vec![vec![Value::Text("NULL".into()), Value::Int(1)]];
    let d = compare_rows(&a, &b, &[0]);
    assert_eq!(d.only_in_source.len(), 1);
    assert_eq!(d.only_in_target.len(), 1);
    assert_eq!(d.equal_count, 0);
}

#[test]
fn int_key_does_not_match_text_key() {
    let d = compare_rows(
        &[vec![Value::Int(1)]],
        &[vec![Value::Text("1".into())]],
        &[0],
    );
    assert_eq!(d.only_in_source.len(), 1);
    assert_eq!(d.only_in_target.len(), 1);
    assert!(d.different.is_empty());
}

#[test]
fn long_blob_keys_are_compared_in_full() {
    let big1 = vec![0u8; 40];
    let mut big2 = big1.clone();
    big2[39] = 1;
    let d = compare_rows(
        &[vec![Value::Bytes(big1), Value::Int(1)]],
        &[vec![Value::Bytes(big2), Value::Int(1)]],
        &[0],
    );
    assert_eq!(d.equal_count, 0);
    assert_eq!(d.only_in_source.len(), 1);
    assert_eq!(d.only_in_target.len(), 1);
}

#[test]
fn duplicate_keys_are_reported() {
    let dup_t = vec![
        vec![Value::Int(1), Value::Int(1)],
        vec![Value::Int(1), Value::Int(2)],
    ];
    let src = vec![vec![Value::Int(1), Value::Int(1)]];
    let d = compare_rows(&src, &dup_t, &[0]);
    assert_eq!(d.duplicates.len(), 1);
    assert_eq!(d.duplicates[0].key, vec![Value::Int(1)]);
    assert_eq!(d.duplicates[0].source_rows, src);
    assert_eq!(d.duplicates[0].target_rows, dup_t);
    // Ambiguous rows are not silently matched or lost.
    assert_eq!(d.equal_count, 0);
    assert!(d.only_in_target.is_empty() && d.only_in_source.is_empty());
}

#[test]
fn nan_values_compare_equal() {
    let d = compare_rows(
        &[vec![Value::Int(1), Value::Float(f64::NAN)]],
        &[vec![Value::Int(1), Value::Float(f64::NAN)]],
        &[0],
    );
    assert_eq!(d.equal_count, 1);
    // NaN as a key matches NaN.
    let d = compare_rows(
        &[vec![Value::Float(f64::NAN)]],
        &[vec![Value::Float(f64::NAN)]],
        &[0],
    );
    assert_eq!(d.equal_count, 1);
}
