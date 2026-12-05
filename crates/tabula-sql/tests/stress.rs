//! Size limits the editor must stay responsive at: a large script and a
//! catalog with thousands of tables. Time bounds are loose (debug builds,
//! shared CI machines); they catch accidental quadratic work, not slowness.

use std::time::{Duration, Instant};

use tabula_sql::{
    Catalog, ColumnMeta, Dialect, SchemaMeta, TableMeta, complete, inspect, split, statement_at,
};

fn bounded<T>(what: &str, limit: Duration, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let out = f();
    let took = start.elapsed();
    eprintln!("{what}: {took:?}");
    assert!(took < limit, "{what} took {took:?} (limit {limit:?})");
    out
}

#[test]
fn large_script_splits_in_linear_time() {
    // ~10 MB, 100k statements.
    let one = "INSERT INTO events (id, payload) VALUES (1, 'some text; with a semicolon');\n";
    let sql = one.repeat(100_000);
    let statements = bounded("split 10 MB", Duration::from_secs(10), || {
        split(&sql, Dialect::Postgres)
    });
    assert_eq!(statements.len(), 100_000);
}

#[test]
fn statement_at_in_a_large_file() {
    let sql = "SELECT * FROM t WHERE a = 1;\n".repeat(50_000);
    let mid = sql.len() / 2;
    let s = bounded("statement_at 1.4 MB", Duration::from_secs(5), || {
        statement_at(&sql, mid, Dialect::MySql)
    });
    assert!(s.is_some());
}

fn big_catalog() -> Catalog {
    let schema = |name: &str| SchemaMeta {
        name: name.into(),
        tables: Some(
            (0..5_000)
                .map(|i| TableMeta {
                    name: format!("table_{i:05}"),
                    view: false,
                    columns: (0..20)
                        .map(|c| ColumnMeta {
                            name: format!("col_{c}"),
                            type_name: "int4".into(),
                            nullable: c != 0,
                            primary_key: c == 0,
                        })
                        .collect(),
                })
                .collect(),
        ),
    };
    Catalog {
        default_schema: Some("public".into()),
        schemas: vec![schema("public"), schema("archive")],
    }
}

#[test]
fn completion_with_ten_thousand_tables() {
    let catalog = big_catalog();
    let sql = "SELECT * FROM table_04";
    let c = bounded("complete table name", Duration::from_secs(2), || {
        complete(sql, sql.len(), Dialect::Postgres, &catalog)
    });
    assert!(!c.items.is_empty());
    let sql = "SELECT a. FROM archive.table_04999 a";
    let c = bounded("complete columns", Duration::from_secs(2), || {
        complete(sql, 9, Dialect::Postgres, &catalog)
    });
    assert_eq!(c.items.len(), 20);
}

#[test]
fn inspections_with_ten_thousand_tables() {
    let catalog = big_catalog();
    let sql = "SELECT col_1, nope FROM table_00001 JOIN archive.table_04000 ON true;\n".repeat(200);
    let found = bounded("inspect 200 statements", Duration::from_secs(5), || {
        inspect(&sql, Dialect::Postgres, Some(&catalog), Some("public"))
    });
    assert!(!found.is_empty());
}
