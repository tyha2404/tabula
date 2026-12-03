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
