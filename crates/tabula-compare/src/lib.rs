//! Schema Compare and Data Compare engines.

use std::collections::{BTreeMap, HashMap};

use tabula_core::{Row, Value};
use tabula_meta::{SchemaObjects, Table, diff_table, generate_table_ddl};
use tabula_sql::Dialect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaChange {
    AddTable {
        name: String,
        ddl: String,
    },
    DropTable {
        name: String,
        ddl: String,
    },
    AlterTable {
        name: String,
        statements: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaDiff {
    pub changes: Vec<SchemaChange>,
}

/// Compare two [`SchemaObjects`] and produce synchronization DDL statements (`left` → `right` or `right` → `left`;
/// here `target` is transformed to match `source`).
pub fn compare_schemas(
    dialect: Dialect,
    schema: Option<&str>,
    source: &SchemaObjects,
    target: &SchemaObjects,
) -> SchemaDiff {
    let mut changes = Vec::new();
    let src_tables: HashMap<&str, &Table> =
        source.tables.iter().map(|t| (t.name.as_str(), t)).collect();
    let tgt_tables: HashMap<&str, &Table> =
        target.tables.iter().map(|t| (t.name.as_str(), t)).collect();

    for t in &source.tables {
        match tgt_tables.get(t.name.as_str()) {
            None => changes.push(SchemaChange::AddTable {
                name: t.name.clone(),
                ddl: generate_table_ddl(dialect, schema, t),
            }),
            Some(tgt) => {
                let stmts = diff_table(dialect, schema, tgt, t);
                if !stmts.is_empty() {
                    changes.push(SchemaChange::AlterTable {
                        name: t.name.clone(),
                        statements: stmts,
                    });
                }
            }
        }
    }

    for t in &target.tables {
        if !src_tables.contains_key(t.name.as_str()) {
            let qname = match schema.filter(|s| !s.is_empty()) {
                Some(s) => format!("\"{s}\".\"{}\"", t.name),
                None => format!("\"{}\"", t.name),
            };
            changes.push(SchemaChange::DropTable {
                name: t.name.clone(),
                ddl: format!("DROP TABLE {qname};"),
            });
        }
    }

    SchemaDiff { changes }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DataDiff {
    pub only_in_source: Vec<Row>,
    pub only_in_target: Vec<Row>,
    pub different: Vec<(Row, Row)>,
    pub equal_count: usize,
}

fn row_key(row: &Row, key_cols: &[usize]) -> Vec<String> {
    key_cols
        .iter()
        .map(|&i| row.get(i).map(ToString::to_string).unwrap_or_default())
        .collect()
}

/// Compare two sets of rows by primary key column indices (`key_cols`).
pub fn compare_rows(source: &[Row], target: &[Row], key_cols: &[usize]) -> DataDiff {
    let mut diff = DataDiff::default();
    let mut tgt_map: BTreeMap<Vec<String>, &Row> = BTreeMap::new();
    for r in target {
        tgt_map.insert(row_key(r, key_cols), r);
    }

    for s in source {
        let k = row_key(s, key_cols);
        match tgt_map.remove(&k) {
            None => diff.only_in_source.push(s.clone()),
            Some(t) => {
                if rows_equal(s, t) {
                    diff.equal_count += 1;
                } else {
                    diff.different.push((s.clone(), t.clone()));
                }
            }
        }
    }

    for (_, t) in tgt_map {
        diff.only_in_target.push(t.clone());
    }

    diff
}

fn rows_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x == y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_meta::Column;

    #[test]
    fn compares_schemas_and_rows() {
        let col_id = Column {
            name: "id".into(),
            type_name: "integer".into(),
            nullable: false,
            default: None,
            primary_key: true,
            auto_increment: false,
            comment: None,
        };
        let src = SchemaObjects {
            schema: "public".into(),
            tables: vec![Table {
                name: "users".into(),
                columns: vec![
                    col_id.clone(),
                    Column {
                        name: "name".into(),
                        type_name: "text".into(),
                        nullable: false,
                        default: None,
                        primary_key: false,
                        auto_increment: false,
                        comment: None,
                    },
                ],
                indexes: vec![],
                constraints: vec![],
                comment: None,
            }],
            ..Default::default()
        };
        let tgt = SchemaObjects {
            schema: "public".into(),
            tables: vec![Table {
                name: "users".into(),
                columns: vec![col_id],
                indexes: vec![],
                constraints: vec![],
                comment: None,
            }],
            ..Default::default()
        };

        let sdiff = compare_schemas(Dialect::Postgres, Some("public"), &src, &tgt);
        assert_eq!(sdiff.changes.len(), 1);
        assert!(matches!(sdiff.changes[0], SchemaChange::AlterTable { .. }));

        let r1 = vec![Value::Int(1), Value::Text("ann".into())];
        let r2_src = vec![Value::Int(2), Value::Text("bob".into())];
        let r2_tgt = vec![Value::Int(2), Value::Text("bob2".into())];
        let r3 = vec![Value::Int(3), Value::Text("cat".into())];

        let ddiff = compare_rows(&[r1.clone(), r2_src], &[r1, r2_tgt, r3], &[0]);
        assert_eq!(ddiff.equal_count, 1);
        assert_eq!(ddiff.different.len(), 1);
        assert_eq!(ddiff.only_in_target.len(), 1);
        assert!(ddiff.only_in_source.is_empty());
    }
}
