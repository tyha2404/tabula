//! SQLite driver tests (no server needed, always run).

mod common;

use std::time::Duration;

use common::*;
use tabula_core::{ConnectionConfig, DriverKind, Error, QueryEvent, TableKind, Value};

fn config(path: &std::path::Path) -> ConnectionConfig {
    let mut c = ConnectionConfig::new(DriverKind::Sqlite);
    c.database = Some(path.to_string_lossy().into_owned());
    c
}

#[tokio::test]
async fn round_trip_and_types() {
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("t.db"))).await.unwrap();
    assert!(
        conn.server_version()
            .await
            .unwrap()
            .starts_with("SQLite 3.")
    );

    let events = run(
        &*conn,
        "CREATE TABLE t (id INTEGER, name TEXT, score REAL, data BLOB)",
        10,
    )
    .await
    .unwrap();
    assert_eq!(rows_affected(&events), Some(0));
    let events = run(
        &*conn,
        "INSERT INTO t VALUES (1, 'a', 1.5, x'00ff'), (2, NULL, NULL, NULL)",
        10,
    )
    .await
    .unwrap();
    assert_eq!(rows_affected(&events), Some(2));

    let events = run(&*conn, "SELECT * FROM t ORDER BY id", 10)
        .await
        .unwrap();
    let QueryEvent::Columns(cols) = &events[0] else {
        panic!("columns first")
    };
    assert_eq!(cols[2].type_name, "real");
    assert_eq!(
        rows(&events),
        vec![
            vec![
                Value::Int(1),
                Value::Text("a".into()),
                Value::Float(1.5),
                Value::Bytes(vec![0, 255])
            ],
            vec![Value::Int(2), Value::Null, Value::Null, Value::Null],
        ]
    );
}

#[tokio::test]
async fn streams_in_batches() {
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("t.db"))).await.unwrap();
    let events = run(
        &*conn,
        "WITH RECURSIVE g(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 10000) SELECT n FROM g",
        1000,
    )
    .await
    .unwrap();
    assert_eq!(batch_sizes(&events).iter().sum::<usize>(), 10_000);
    assert!(batch_sizes(&events).iter().all(|&n| n <= 1000));
    assert_eq!(rows_affected(&events), Some(10_000));
}

#[tokio::test]
async fn errors_and_lists() {
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("t.db"))).await.unwrap();
    assert!(matches!(
        run(&*conn, "SELEC 1", 10).await,
        Err(Error::Query(_))
    ));

    run(&*conn, "CREATE TABLE items (id INT)", 10)
        .await
        .unwrap();
    run(&*conn, "CREATE VIEW items_v AS SELECT * FROM items", 10)
        .await
        .unwrap();
    assert_eq!(conn.list_schemas().await.unwrap()[0], "main");
    let tables = conn.list_tables("main").await.unwrap();
    let kinds: Vec<_> = tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
    assert_eq!(
        kinds,
        vec![("items", TableKind::Table), ("items_v", TableKind::View)]
    );
}

#[tokio::test]
async fn cancel_running_query() {
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("t.db"))).await.unwrap();
    let cancel = conn.cancel_handle();
    let query = tokio::spawn({
        let conn = conn.clone();
        // Effectively endless.
        async move {
            run(
                &*conn,
                "WITH RECURSIVE g(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g) SELECT count(*) FROM g",
                10,
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    cancel.cancel().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), query)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
}

#[tokio::test]
async fn read_only_and_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let conn = connect(&config(&path)).await.unwrap();
    run(&*conn, "CREATE TABLE t (id INT)", 10).await.unwrap();
    drop(conn);

    let mut ro = config(&path);
    ro.read_only = true;
    let conn = connect(&ro).await.unwrap();
    assert!(matches!(
        run(&*conn, "INSERT INTO t VALUES (1)", 10).await,
        Err(Error::Query(_))
    ));

    let mut missing = config(&dir.path().join("nope.db"));
    missing.options.insert("create".into(), "false".into());
    assert!(matches!(connect(&missing).await, Err(Error::Connect(_))));
}

#[tokio::test]
async fn explicit_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("t.db"))).await.unwrap();
    run(&*conn, "CREATE TABLE t_tx (id INT)", 10).await.unwrap();
    check_transactions(&*conn, "t_tx").await;
}

#[tokio::test]
async fn lists_columns() {
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("c.db"))).await.unwrap();
    check_columns(&*conn, "t").await;
    assert_eq!(
        conn.current_schema().await.unwrap().as_deref(),
        Some("main")
    );
}

#[tokio::test]
async fn execute_with_params() {
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("p.db"))).await.unwrap();
    check_params(&*conn, "t").await;
}

#[tokio::test]
async fn explain_builds_a_tree() {
    use tabula_drivers::explain::{ExplainOptions, run_explain};
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("e.db"))).await.unwrap();
    run(
        &*conn,
        "CREATE TABLE t1 (id INTEGER PRIMARY KEY, g INT)",
        10,
    )
    .await
    .unwrap();
    run(
        &*conn,
        "CREATE TABLE t2 (id INTEGER PRIMARY KEY, e1 INT)",
        10,
    )
    .await
    .unwrap();
    let plan = run_explain(
        &*conn,
        "SELECT * FROM t1 WHERE g IN (SELECT e1 FROM t2 WHERE id IN (SELECT id FROM t1)) \
         UNION SELECT * FROM t2 ORDER BY 1",
        ExplainOptions::default(),
    )
    .await
    .unwrap();
    // A compound query nests its parts under the merge node.
    assert_eq!(plan.children.len(), 1, "{plan:#?}");
    assert!(plan.children[0].op.contains("UNION"), "{plan:#?}");
    assert!(plan.node_count() >= 6, "{plan:#?}");
    let rels = plan.relations();
    assert!(rels.contains(&"t1") && rels.contains(&"t2"), "{plan:#?}");
}

#[tokio::test]
async fn lists_composite_foreign_keys() {
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("fk.db"))).await.unwrap();
    check_foreign_keys(&*conn, "t").await;
}

/// Implicit `REFERENCES parent` (targets the parent's primary key), real
/// constraint names, and tables of an attached database that share a name
/// with a table of `main`.
#[tokio::test]
async fn foreign_keys_implicit_targets_names_and_schemas() {
    let dir = tempfile::tempdir().unwrap();
    let conn = connect(&config(&dir.path().join("a.db"))).await.unwrap();
    for sql in [
        "CREATE TABLE p2 (x INT, y INT, PRIMARY KEY (x, y))".to_string(),
        "CREATE TABLE p1 (id INT PRIMARY KEY)".to_string(),
        "CREATE TABLE c (id INT, a INT CONSTRAINT col_fk REFERENCES p1, qx INT, qy INT, \
         FOREIGN KEY (qx, qy) REFERENCES p2)"
            .to_string(),
        "CREATE TABLE t (id INT)".to_string(),
        format!("ATTACH '{}' AS other", dir.path().join("o.db").display()),
        "CREATE TABLE other.p (id INT PRIMARY KEY)".to_string(),
        "CREATE TABLE other.t (id INT, pid INT CONSTRAINT t_p REFERENCES p(id))".to_string(),
    ] {
        run(&*conn, &sql, 10).await.unwrap();
    }

    let mut fks = conn.list_foreign_keys("main").await.unwrap();
    fks.sort_by(|a, b| a.constraint_name.cmp(&b.constraint_name));
    let got: Vec<_> = fks
        .iter()
        .map(|f| {
            (
                f.constraint_name.as_str(),
                f.source_table.as_str(),
                f.source_column.as_str(),
                f.target_schema.as_str(),
                f.target_table.as_str(),
                f.target_column.as_str(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("col_fk", "c", "a", "main", "p1", "id"),
            ("fk_c_0", "c", "qx", "main", "p2", "x"),
            ("fk_c_0", "c", "qy", "main", "p2", "y"),
        ]
    );

    let other = conn.list_foreign_keys("other").await.unwrap();
    assert_eq!(other.len(), 1, "{other:?}");
    assert_eq!(other[0].constraint_name, "t_p");
    assert_eq!(other[0].source_table, "t");
    assert_eq!(other[0].target_schema, "other");
    assert_eq!(other[0].target_table, "p");
    assert_eq!(other[0].target_column, "id");

    let columns = conn.list_columns("other").await.unwrap();
    let pid = columns
        .iter()
        .find(|c| c.table == "t" && c.name == "pid")
        .unwrap();
    assert_eq!(
        pid.foreign_key.as_ref().map(|r| r.target_table.as_str()),
        Some("p")
    );
}
