//! Integration tests against a real PostgreSQL server.
//!
//! Run `eval "$(scripts/test-db.sh up)"` first to set `TABULA_TEST_PG_URL`.
//! Without it, the tests print a notice and pass.

mod common;

use std::time::Duration;

use common::*;
use tabula_core::{Connection, ConnectionConfig, Error, QueryEvent, SslMode, TableKind, Value};

const URL_VAR: &str = "TABULA_TEST_PG_URL";

async fn connect() -> Option<std::sync::Arc<dyn Connection>> {
    connect_env(URL_VAR).await
}

#[tokio::test]
async fn version_and_ping() {
    let Some(conn) = connect().await else { return };
    conn.ping().await.unwrap();
    assert!(
        conn.server_version()
            .await
            .unwrap()
            .starts_with("PostgreSQL ")
    );
}

#[tokio::test]
async fn decodes_common_types() {
    let Some(conn) = connect().await else { return };
    let events = run(
        &*conn,
        "SELECT 1::int4 AS i, 2.50::numeric(5,2) AS n, 'hi'::text AS t, NULL::text AS z,
                true AS b, '{\"a\":1}'::jsonb AS j, '2024-02-29'::date AS d,
                '00000000-0000-0000-0000-000000000001'::uuid AS u, '\\xdead'::bytea AS y,
                '1 day 02:00'::interval AS iv, ARRAY[1,2] AS arr",
        100,
    )
    .await
    .unwrap();

    let QueryEvent::Columns(cols) = &events[0] else {
        panic!("columns first")
    };
    assert_eq!(cols[0].name, "i");
    assert_eq!(cols[0].type_name, "int4");

    let row = &rows(&events)[0];
    assert_eq!(row[0], Value::Int(1));
    assert_eq!(row[1], Value::Decimal("2.50".into()));
    assert_eq!(row[2], Value::Text("hi".into()));
    assert_eq!(row[3], Value::Null);
    assert_eq!(row[4], Value::Bool(true));
    assert_eq!(row[5], Value::Json("{\"a\": 1}".into()));
    assert_eq!(row[6], Value::Text("2024-02-29".into()));
    assert_eq!(
        row[7],
        Value::Text("00000000-0000-0000-0000-000000000001".into())
    );
    assert_eq!(row[8], Value::Bytes(vec![0xde, 0xad]));
    assert_eq!(row[9], Value::Text("1 day 02:00:00".into()));
    assert_eq!(row[10], Value::Unsupported("_int4".into()));

    assert!(matches!(
        events.last(),
        Some(QueryEvent::Done {
            rows_affected: Some(1),
            ..
        })
    ));
}

#[tokio::test]
async fn streams_in_batches() {
    let Some(conn) = connect().await else { return };
    let events = run(&*conn, "SELECT g FROM generate_series(1, 10000) g", 1000)
        .await
        .unwrap();
    let batches = batch_sizes(&events);
    assert_eq!(batches.iter().sum::<usize>(), 10_000);
    assert!(batches.iter().all(|&n| n <= 1000));
    assert!(matches!(
        events.last(),
        Some(QueryEvent::Done {
            rows_affected: Some(10_000),
            ..
        })
    ));
}

#[tokio::test]
async fn reports_server_errors_with_position() {
    let Some(conn) = connect().await else { return };
    let err = run(&*conn, "SELECT nope FROM pg_class", 10)
        .await
        .unwrap_err();
    let Error::Query(q) = err else {
        panic!("expected query error, got {err:?}")
    };
    assert_eq!(q.code.as_deref(), Some("42703"));
    assert_eq!(q.position, Some(8));
}

#[tokio::test]
async fn ddl_and_dml_report_rows_affected() {
    let Some(conn) = connect().await else { return };
    run(&*conn, "CREATE TEMP TABLE t_dml (id int)", 10)
        .await
        .unwrap();
    let events = run(&*conn, "INSERT INTO t_dml SELECT generate_series(1, 3)", 10)
        .await
        .unwrap();
    assert_eq!(events[0], QueryEvent::Columns(vec![]));
    assert!(matches!(
        events.last(),
        Some(QueryEvent::Done {
            rows_affected: Some(3),
            ..
        })
    ));
}

#[tokio::test]
async fn cancel_running_query() {
    let Some(conn) = connect().await else { return };
    let cancel = conn.cancel_handle();
    let query = tokio::spawn({
        let conn = conn.clone();
        async move { run(&*conn, "SELECT pg_sleep(30)", 10).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    cancel.cancel().await.unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), query)
        .await
        .expect("query should stop soon after cancel")
        .unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
}

#[tokio::test]
async fn lists_schemas_and_tables() {
    let Some(conn) = connect().await else { return };
    run(&*conn, "CREATE SCHEMA IF NOT EXISTS tabula_test", 10)
        .await
        .unwrap();
    run(
        &*conn,
        "CREATE TABLE IF NOT EXISTS tabula_test.items (id int)",
        10,
    )
    .await
    .unwrap();
    run(
        &*conn,
        "CREATE OR REPLACE VIEW tabula_test.items_v AS SELECT * FROM tabula_test.items",
        10,
    )
    .await
    .unwrap();

    let schemas = conn.list_schemas().await.unwrap();
    let pos = |name: &str| schemas.iter().position(|s| s == name).unwrap();
    // User schemas are listed before system schemas.
    assert!(pos("tabula_test") < pos("pg_catalog"));
    assert!(pos("public") < pos("information_schema"));

    let tables = conn.list_tables("tabula_test").await.unwrap();
    let kinds: Vec<_> = tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
    assert_eq!(
        kinds,
        vec![("items", TableKind::Table), ("items_v", TableKind::View)]
    );
}

fn config_with(mode: SslMode) -> Option<ConnectionConfig> {
    let url = std::env::var(URL_VAR).ok()?;
    let mut config = ConnectionConfig::from_url(&url).unwrap();
    config.ssl_mode = mode;
    Some(config)
}

#[tokio::test]
async fn tls_modes() {
    let Some(base) = config_with(SslMode::Disable) else {
        return;
    };
    let ssl_in_use = "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()";

    let plain = common::connect(&base).await.unwrap();
    assert_eq!(scalar(&*plain, ssl_in_use).await, Value::Bool(false));

    for mode in [SslMode::Prefer, SslMode::Require] {
        let conn = common::connect(&config_with(mode).unwrap()).await.unwrap();
        assert_eq!(
            scalar(&*conn, ssl_in_use).await,
            Value::Bool(true),
            "{mode}"
        );
    }

    // The test server uses a self-signed certificate: verification must fail.
    for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
        let err = common::connect(&config_with(mode).unwrap()).await.err();
        assert!(matches!(err, Some(Error::Connect(_))), "{mode}: {err:?}");
    }
}

#[tokio::test]
async fn cancel_over_tls() {
    let Some(config) = config_with(SslMode::Require) else {
        return;
    };
    let conn = common::connect(&config).await.unwrap();
    let cancel = conn.cancel_handle();
    let query = tokio::spawn({
        let conn = conn.clone();
        async move { run(&*conn, "SELECT pg_sleep(30)", 10).await }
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
async fn read_only_sessions_reject_writes() {
    let Some(mut config) = config_with(SslMode::Prefer) else {
        return;
    };
    config.read_only = true;
    let conn = common::connect(&config).await.unwrap();
    let err = run(&*conn, "CREATE TEMP TABLE ro_test (id int)", 10).await;
    // 25006: read_only_sql_transaction
    assert!(
        matches!(&err, Err(Error::Query(q)) if q.code.as_deref() == Some("25006")),
        "{err:?}"
    );
}

#[tokio::test]
async fn bad_password_is_a_connect_error() {
    let Some(mut config) = config_with(SslMode::Prefer) else {
        return;
    };
    config.password = Some("wrong".into());
    let err = common::connect(&config).await.err();
    assert!(
        matches!(&err, Some(Error::Connect(m)) if m.contains("28P01")),
        "{err:?}"
    );
}

#[tokio::test]
async fn explicit_transactions() {
    let Some(conn) = connect().await else { return };
    run(&*conn, "CREATE TEMP TABLE t_tx (id int)", 10)
        .await
        .unwrap();
    check_transactions(&*conn, "t_tx").await;
}

#[tokio::test]
async fn lists_databases() {
    let Some(conn) = connect().await else { return };
    let dbs = conn.list_databases().await.unwrap();
    assert!(dbs.contains(&"tabula".to_string()), "{dbs:?}");
    assert!(dbs.contains(&"postgres".to_string()), "{dbs:?}");
    assert!(!dbs.iter().any(|d| d.starts_with("template")), "{dbs:?}");
    assert_eq!(
        conn.current_database().await.unwrap().as_deref(),
        Some("tabula")
    );
}

#[tokio::test]
async fn lists_columns() {
    let Some(conn) = connect().await else { return };
    check_columns(&*conn, "tabula_pg").await;
    assert_eq!(
        conn.current_schema().await.unwrap().as_deref(),
        Some("public")
    );
}
