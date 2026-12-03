//! Helpers shared by the driver integration tests.
#![allow(dead_code)]

use std::sync::Arc;

use futures::StreamExt;
use tabula_core::{Connection, ConnectionConfig, Error, QueryEvent, Value};

/// Connect using the URL in `env_var`, or return `None` (test skipped).
pub async fn connect_env(env_var: &str) -> Option<Arc<dyn Connection>> {
    let Ok(url) = std::env::var(env_var) else {
        eprintln!("{env_var} not set; skipping integration test");
        return None;
    };
    Some(connect_url(&url).await.expect("connect to test database"))
}

pub async fn connect_url(url: &str) -> Result<Arc<dyn Connection>, Error> {
    connect(&ConnectionConfig::from_url(url).expect("valid URL")).await
}

pub async fn connect(config: &ConnectionConfig) -> Result<Arc<dyn Connection>, Error> {
    let driver = tabula_drivers::driver_for(config.kind).expect("driver compiled in");
    driver.connect(config).await
}

/// Run a statement and collect every event.
pub async fn run(conn: &dyn Connection, sql: &str, batch: usize) -> Result<Vec<QueryEvent>, Error> {
    let mut stream = conn.execute(sql, batch).await?;
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event?);
    }
    Ok(events)
}

pub fn rows(events: &[QueryEvent]) -> Vec<Vec<Value>> {
    events
        .iter()
        .filter_map(|e| match e {
            QueryEvent::Rows(r) => Some(r.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

pub fn batch_sizes(events: &[QueryEvent]) -> Vec<usize> {
    events
        .iter()
        .filter_map(|e| match e {
            QueryEvent::Rows(r) => Some(r.len()),
            _ => None,
        })
        .collect()
}

pub fn rows_affected(events: &[QueryEvent]) -> Option<u64> {
    match events.last() {
        Some(QueryEvent::Done { rows_affected, .. }) => *rows_affected,
        other => panic!("expected Done last, got {other:?}"),
    }
}

/// Single scalar from the first row.
pub async fn scalar(conn: &dyn Connection, sql: &str) -> Value {
    rows(&run(conn, sql, 10).await.unwrap())[0][0].clone()
}

/// Changes made inside an explicit transaction disappear on ROLLBACK and
/// persist on COMMIT; the table must exist with one integer column.
pub async fn check_transactions(conn: &dyn Connection, table: &str) {
    let count = format!("SELECT COUNT(*) FROM {table}");
    let before = scalar(conn, &count).await;

    run(conn, conn.begin_statement(), 10).await.unwrap();
    run(conn, &format!("INSERT INTO {table} VALUES (42)"), 10)
        .await
        .unwrap();
    run(conn, "ROLLBACK", 10).await.unwrap();
    assert_eq!(
        scalar(conn, &count).await,
        before,
        "rollback must undo the insert"
    );

    run(conn, conn.begin_statement(), 10).await.unwrap();
    run(conn, &format!("INSERT INTO {table} VALUES (43)"), 10)
        .await
        .unwrap();
    run(conn, "COMMIT", 10).await.unwrap();
    assert_ne!(
        scalar(conn, &count).await,
        before,
        "commit must keep the insert"
    );
}

/// `list_columns` / `current_schema`: types, nullability, primary keys, views.
pub async fn check_columns(conn: &dyn Connection, prefix: &str) {
    let table = format!("{prefix}_cols");
    let view = format!("{prefix}_cols_v");
    run(conn, &format!("DROP VIEW IF EXISTS {view}"), 10)
        .await
        .unwrap();
    run(conn, &format!("DROP TABLE IF EXISTS {table}"), 10)
        .await
        .unwrap();
    run(
        conn,
        &format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, name VARCHAR(40) NOT NULL, note TEXT)"
        ),
        10,
    )
    .await
    .unwrap();
    run(
        conn,
        &format!("CREATE VIEW {view} AS SELECT id, name FROM {table}"),
        10,
    )
    .await
    .unwrap();

    let schema = conn
        .current_schema()
        .await
        .unwrap()
        .expect("a current schema");
    let columns = conn.list_columns(&schema).await.unwrap();
    let of = |t: &str| -> Vec<(String, String, bool, bool)> {
        columns
            .iter()
            .filter(|c| c.table == t)
            .map(|c| {
                (
                    c.name.clone(),
                    c.type_name.to_lowercase(),
                    c.nullable,
                    c.primary_key,
                )
            })
            .collect()
    };
    let cols = of(&table);
    let names: Vec<&str> = cols.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(names, ["id", "name", "note"], "{cols:?}");
    assert!(
        cols[0].3 && !cols[1].3 && !cols[2].3,
        "primary key: {cols:?}"
    );
    assert!(!cols[1].2 && cols[2].2, "nullability: {cols:?}");
    assert!(cols[1].1.contains("40"), "type with length: {cols:?}");
    let view_cols: Vec<String> = of(&view).into_iter().map(|c| c.0).collect();
    assert_eq!(view_cols, ["id", "name"]);

    run(conn, &format!("DROP VIEW {view}"), 10).await.unwrap();
    run(conn, &format!("DROP TABLE {table}"), 10).await.unwrap();
}
