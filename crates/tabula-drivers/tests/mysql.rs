//! Integration tests against a real MySQL server.
//!
//! Run `eval "$(scripts/test-db.sh up)"` first to set `TABULA_TEST_MYSQL_URL`.
//! Without it, the tests print a notice and pass.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use tabula_core::{Connection, ConnectionConfig, Error, QueryEvent, SslMode, TableKind, Value};

const URL_VAR: &str = "TABULA_TEST_MYSQL_URL";

async fn connect() -> Option<Arc<dyn Connection>> {
    connect_env(URL_VAR).await
}

#[tokio::test]
async fn version_and_ping() {
    let Some(conn) = connect().await else { return };
    conn.ping().await.unwrap();
    let version = conn.server_version().await.unwrap();
    assert!(
        version.starts_with("MySQL ") || version.starts_with("MariaDB "),
        "{version}"
    );
}

#[tokio::test]
async fn decodes_common_types() {
    let Some(conn) = connect().await else { return };
    let events = run(
        &*conn,
        "SELECT CAST(1 AS SIGNED) AS i, CAST(2.50 AS DECIMAL(5,2)) AS n, 'hi' AS t, NULL AS z,
                CAST(1.5 AS DOUBLE) AS f, JSON_OBJECT('a', 1) AS j, DATE '2024-02-29' AS d,
                X'DEAD' AS y, CAST(18446744073709551615 AS UNSIGNED) AS big",
        100,
    )
    .await
    .unwrap();

    let QueryEvent::Columns(cols) = &events[0] else {
        panic!("columns first")
    };
    assert_eq!(cols[0].name, "i");
    assert_eq!(cols[0].type_name, "bigint");
    assert_eq!(cols[8].type_name, "bigint unsigned");

    let row = &rows(&events)[0];
    assert_eq!(row[0], Value::Int(1));
    assert_eq!(row[1], Value::Decimal("2.50".into()));
    assert_eq!(row[2], Value::Text("hi".into()));
    assert_eq!(row[3], Value::Null);
    assert_eq!(row[4], Value::Float(1.5));
    assert_eq!(row[5], Value::Json("{\"a\": 1}".into()));
    assert_eq!(row[6], Value::Text("2024-02-29".into()));
    assert_eq!(row[7], Value::Bytes(vec![0xde, 0xad]));
    assert_eq!(row[8], Value::Decimal("18446744073709551615".into()));
    assert_eq!(rows_affected(&events), Some(1));
}

#[tokio::test]
async fn streams_in_batches() {
    let Some(conn) = connect().await else { return };
    let events = run(
        &*conn,
        // cte_max_recursion_depth defaults to 1000, so multiply 1000 x 5.
        "WITH RECURSIVE g(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 1000)
         SELECT g.n FROM g CROSS JOIN (SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3
                                       UNION ALL SELECT 4 UNION ALL SELECT 5) five",
        1000,
    )
    .await
    .unwrap();
    let batches = batch_sizes(&events);
    assert_eq!(batches.iter().sum::<usize>(), 5000);
    assert!(batches.iter().all(|&n| n <= 1000));
    assert_eq!(rows_affected(&events), Some(5000));
}

#[tokio::test]
async fn ddl_and_dml_report_rows_affected() {
    let Some(conn) = connect().await else { return };
    run(&*conn, "CREATE TEMPORARY TABLE t_dml (id INT)", 10)
        .await
        .unwrap();
    let events = run(&*conn, "INSERT INTO t_dml VALUES (1), (2), (3)", 10)
        .await
        .unwrap();
    assert_eq!(events[0], QueryEvent::Columns(vec![]));
    assert_eq!(rows_affected(&events), Some(3));
    // The connection is still usable afterwards.
    assert_eq!(
        scalar(&*conn, "SELECT COUNT(*) FROM t_dml").await,
        Value::Int(3)
    );
}

#[tokio::test]
async fn reports_server_errors() {
    let Some(conn) = connect().await else { return };
    let err = run(&*conn, "SELECT nope FROM information_schema.TABLES", 10)
        .await
        .unwrap_err();
    let Error::Query(q) = err else {
        panic!("expected query error, got {err:?}")
    };
    assert_eq!(q.code.as_deref(), Some("1054")); // ER_BAD_FIELD_ERROR
}

#[tokio::test]
async fn cancel_running_query() {
    let Some(conn) = connect().await else { return };
    let cancel = conn.cancel_handle();
    let query = tokio::spawn({
        let conn = conn.clone();
        async move { run(&*conn, "SELECT SLEEP(30)", 10).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    cancel.cancel().await.unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), query)
        .await
        .expect("query should stop soon after cancel")
        .unwrap();
    // SLEEP() returns 1 when interrupted instead of raising an error.
    match result {
        Err(Error::Cancelled) => {}
        Ok(events) => assert_eq!(rows(&events)[0][0], Value::Int(1)),
        Err(e) => panic!("unexpected error: {e:?}"),
    }
    conn.ping().await.unwrap();
}

#[tokio::test]
async fn lists_schemas_and_tables() {
    let Some(conn) = connect().await else { return };
    run(&*conn, "CREATE TABLE IF NOT EXISTS items (id INT)", 10)
        .await
        .unwrap();
    run(
        &*conn,
        "CREATE OR REPLACE VIEW items_v AS SELECT * FROM items",
        10,
    )
    .await
    .unwrap();

    let schemas = conn.list_schemas().await.unwrap();
    let pos = |name: &str| schemas.iter().position(|s| s == name).unwrap();
    assert!(pos("tabula") < pos("information_schema"));

    let tables = conn.list_tables("tabula").await.unwrap();
    let kinds: Vec<_> = tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
    assert!(kinds.contains(&("items", TableKind::Table)), "{kinds:?}");
    assert!(kinds.contains(&("items_v", TableKind::View)), "{kinds:?}");
    assert_eq!(conn.quote_ident("a`b"), "`a``b`");
}

#[tokio::test]
async fn tls_and_read_only() {
    let Ok(url) = std::env::var(URL_VAR) else {
        return;
    };
    let tls_in_use = "SELECT VARIABLE_VALUE FROM performance_schema.session_status \
                      WHERE VARIABLE_NAME = 'Ssl_cipher'";

    let mut config = ConnectionConfig::from_url(&url).unwrap();
    config.ssl_mode = SslMode::Require;
    let conn = common::connect(&config).await.unwrap();
    let cipher = scalar(&*conn, tls_in_use).await;
    assert!(
        matches!(&cipher, Value::Text(c) if !c.is_empty()),
        "{cipher:?}"
    );

    config.ssl_mode = SslMode::Disable;
    config.read_only = true;
    let conn = common::connect(&config).await.unwrap();
    assert_eq!(scalar(&*conn, tls_in_use).await, Value::Text(String::new()));
    let err = run(&*conn, "CREATE TABLE ro_test (id INT)", 10).await;
    assert!(
        matches!(&err, Err(Error::Query(q)) if q.code.as_deref() == Some("1792")),
        "{err:?}"
    );
}

#[tokio::test]
async fn explicit_transactions() {
    let Some(conn) = connect().await else { return };
    // Temporary tables are not transactional in MySQL's sense; use InnoDB.
    run(
        &*conn,
        "CREATE TABLE IF NOT EXISTS t_tx (id INT) ENGINE=InnoDB",
        10,
    )
    .await
    .unwrap();
    assert_eq!(conn.begin_statement(), "START TRANSACTION");
    check_transactions(&*conn, "t_tx").await;
}

#[tokio::test]
async fn lists_columns() {
    let Some(conn) = connect().await else { return };
    check_columns(&*conn, "tabula_my").await;
}
