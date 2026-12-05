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
    assert_eq!(row[10], Value::Text("{1,2}".into()));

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

#[tokio::test]
async fn execute_with_params() {
    let Some(conn) = connect().await else { return };
    check_params(&*conn, "tdrv_pg").await;
}

#[tokio::test]
async fn params_take_the_type_the_server_infers() {
    let Some(conn) = connect().await else { return };
    let got = rows(
        &run_params(
            &*conn,
            "SELECT $1::date + 1, $2::interval, $3::jsonb -> 'a', $4::uuid, $5::numeric * 2,
                    $6::int4[], $7::bytea, $8::timestamptz < now()",
            &[
                Value::Text("2024-02-28".into()),
                Value::Text("1 day 02:00".into()),
                Value::Json("{\"a\": [1, 2]}".into()),
                Value::Text("00000000-0000-0000-0000-000000000001".into()),
                Value::Decimal("12345678901234567890.25".into()),
                Value::Text("{1,2,3}".into()),
                Value::Bytes(vec![0xde, 0xad, 0x5c]),
                Value::Text("2001-02-03 04:05:06+00".into()),
            ],
        )
        .await
        .unwrap(),
    );
    let row = &got[0];
    assert_eq!(row[0], Value::Text("2024-02-29".into()));
    assert_eq!(row[1], Value::Text("1 day 02:00:00".into()));
    assert_eq!(row[2], Value::Json("[1, 2]".into()));
    assert_eq!(
        row[3],
        Value::Text("00000000-0000-0000-0000-000000000001".into())
    );
    assert_eq!(row[4], Value::Decimal("24691357802469135780.50".into()));
    assert_eq!(row[5], Value::Text("{1,2,3}".into()));
    assert_eq!(row[6], Value::Bytes(vec![0xde, 0xad, 0x5c]));
    assert_eq!(row[7], Value::Bool(true));

    // Out of range for int2 / not a number: server errors, never truncation.
    assert!(
        run_params(&*conn, "SELECT $1::int2", &[Value::Int(100_000)])
            .await
            .is_err()
    );
    assert!(
        run_params(&*conn, "SELECT $1::int4", &[Value::Text("1; DROP".into())])
            .await
            .is_err()
    );
    assert_eq!(scalar(&*conn, "SELECT 1").await, Value::Int(1));
}

#[tokio::test]
async fn lists_composite_foreign_keys() {
    let Some(conn) = connect().await else { return };
    check_foreign_keys(&*conn, "tdrv_pg").await;
}

#[tokio::test]
async fn explain_plans_and_analyze_never_writes() {
    use tabula_drivers::explain::{ExplainOptions, explain_sql, run_explain};
    let Some(conn) = connect().await else { return };
    let (e1, e2) = ("tdrv_pg_explain1", "tdrv_pg_explain2");
    run(&*conn, &format!("DROP TABLE IF EXISTS {e1}, {e2}"), 10)
        .await
        .unwrap();
    for sql in [
        format!("CREATE TABLE {e1} (id int PRIMARY KEY, g int)"),
        format!("CREATE TABLE {e2} (id int PRIMARY KEY, e1 int)"),
        format!("INSERT INTO {e1} SELECT i, i % 10 FROM generate_series(1, 1000) i"),
        format!("INSERT INTO {e2} SELECT i, i FROM generate_series(1, 1000) i"),
    ] {
        run(&*conn, &sql, 10).await.unwrap();
    }
    let query = format!(
        "SELECT g, count(*) FROM {e1} a JOIN {e2} b ON b.e1 = a.id \
         WHERE a.id IN (SELECT e1 FROM {e2} WHERE id < 50) GROUP BY g ORDER BY 2"
    );
    for analyze in [false, true] {
        let plan = run_explain(
            &*conn,
            &query,
            ExplainOptions {
                analyze,
                in_transaction: false,
            },
        )
        .await
        .unwrap();
        let rels = plan.relations();
        assert!(rels.contains(&e1) && rels.contains(&e2), "{plan:#?}");
        assert_eq!(plan.time_ms.is_some(), analyze);
    }

    let count = format!("SELECT count(*) FROM {e2}");
    let delete = format!("DELETE FROM {e2} WHERE id < 10");
    assert!(explain_sql(&delete, conn.kind(), true).is_err());
    let plan = run_explain(
        &*conn,
        &delete,
        ExplainOptions {
            analyze: true,
            in_transaction: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(plan.op, "ModifyTable");
    assert_eq!(scalar(&*conn, &count).await, Value::Int(1000));

    // Inside the caller's transaction: only the explained statement is undone.
    run(&*conn, "BEGIN", 10).await.unwrap();
    run(&*conn, &format!("INSERT INTO {e2} VALUES (5000, 1)"), 10)
        .await
        .unwrap();
    run_explain(
        &*conn,
        &delete,
        ExplainOptions {
            analyze: true,
            in_transaction: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(scalar(&*conn, &count).await, Value::Int(1001));
    // A failing statement inside the transaction leaves it usable.
    assert!(
        run_explain(
            &*conn,
            "DELETE FROM no_such_table_tdrv",
            ExplainOptions {
                analyze: true,
                in_transaction: true,
            },
        )
        .await
        .is_err()
    );
    assert_eq!(scalar(&*conn, &count).await, Value::Int(1001));
    run(&*conn, "ROLLBACK", 10).await.unwrap();
    assert_eq!(scalar(&*conn, &count).await, Value::Int(1000));

    run(&*conn, &format!("DROP TABLE {e1}, {e2}"), 10)
        .await
        .unwrap();
}

#[tokio::test]
async fn arrays_decode_to_literals_that_bind_back() {
    let Some(conn) = connect().await else { return };
    let got = rows(
        &run(
            &*conn,
            r#"SELECT ARRAY['a b', NULL, 'x"y', 'null']::text[],
                      '{{1,2},{3,4}}'::int4[],
                      '{}'::text[],
                      ARRAY['{"k":1}'::jsonb]"#,
            100,
        )
        .await
        .unwrap(),
    );
    let row = &got[0];
    assert_eq!(row[0], Value::Text(r#"{"a b",NULL,"x\"y","null"}"#.into()));
    assert_eq!(row[1], Value::Text("{{1,2},{3,4}}".into()));
    assert_eq!(row[2], Value::Text("{}".into()));
    assert_eq!(row[3], Value::Text(r#"{"{\"k\": 1}"}"#.into()));

    // The literal reads back as the same array.
    let back = rows(
        &run_params(
            &*conn,
            r#"SELECT $1::text[] = ARRAY['a b', NULL, 'x"y', 'null']::text[] IS NOT FALSE,
                      $2::int4[] = '{{1,2},{3,4}}'::int4[]"#,
            &[row[0].clone(), row[1].clone()],
        )
        .await
        .unwrap(),
    );
    assert_eq!(back[0], vec![Value::Bool(true), Value::Bool(true)]);
}

#[tokio::test]
async fn json_and_array_filters_run_on_the_server() {
    use tabula_sql::{ColumnFilterSpec, Dialect, FilterOp, build_table_query};
    let Some(conn) = connect().await else { return };
    run(
        &*conn,
        "CREATE TEMP TABLE jf (id int, doc jsonb, j json, tags text[], nums int[])",
        10,
    )
    .await
    .unwrap();
    run(
        &*conn,
        r#"INSERT INTO jf VALUES
             (1, '{"a":{"b":[1,2]},"k":"v"}', '[1,"x"]', '{red,"dark blue"}', '{{1,2},{3,4}}'),
             (2, '{"k":"w"}', '{"z":1}', '{}', '{5}')"#,
        10,
    )
    .await
    .unwrap();
    let ids = |column: &str, op: FilterOp, value: &str| {
        let sql = build_table_query(
            Dialect::Postgres,
            None,
            "jf",
            &[ColumnFilterSpec {
                column: column.into(),
                op,
                value: value.into(),
            }],
            None,
            None,
            None,
        );
        let conn = conn.clone();
        async move {
            rows(&run(&*conn, &sql, 10).await.unwrap())
                .into_iter()
                .map(|r| r[0].clone())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        ids("doc", FilterOp::JsonPath, "a.b.1").await,
        [Value::Int(1)]
    );
    assert_eq!(
        ids("doc", FilterOp::JsonPath, "k = w").await,
        [Value::Int(2)]
    );
    assert_eq!(ids("j", FilterOp::JsonPath, "z").await, [Value::Int(2)]);
    assert_eq!(
        ids("tags", FilterOp::HasItem, "dark blue").await,
        [Value::Int(1)]
    );
    assert_eq!(ids("nums", FilterOp::HasItem, "4").await, [Value::Int(1)]);
    assert_eq!(ids("j", FilterOp::HasItem, "x").await, [Value::Int(1)]);
}

fn production_config() -> Option<ConnectionConfig> {
    let url = std::env::var(URL_VAR).ok()?;
    let mut config = ConnectionConfig::from_url(&url).unwrap();
    config.environment = tabula_core::Environment::Production;
    Some(config)
}

#[tokio::test]
async fn production_sessions_get_lock_and_idle_timeouts() {
    let Some(config) = production_config() else {
        return;
    };
    let conn = common::connect(&config).await.unwrap();
    let show = |name: &'static str| {
        let conn = conn.clone();
        async move {
            let events = run(&*conn, &format!("SHOW {name}"), 10).await.unwrap();
            rows(&events)[0][0].display().into_owned()
        }
    };
    assert_eq!(show("lock_timeout").await, "10s");
    assert_eq!(show("idle_in_transaction_session_timeout").await, "15min");
    assert_eq!(show("statement_timeout").await, "0");
}

#[tokio::test]
async fn statement_timeout_is_reported_as_an_error_not_a_cancel() {
    let Some(mut config) = config_with(SslMode::Disable) else {
        return;
    };
    config
        .options
        .insert(tabula_core::OPT_STATEMENT_TIMEOUT.into(), "1".into());
    let conn = common::connect(&config).await.unwrap();
    let result = run(&*conn, "SELECT pg_sleep(5)", 10).await;
    match result {
        Err(Error::Query(q)) => assert!(q.message.contains("timeout"), "{q:?}"),
        other => panic!("expected a timeout error, got {other:?}"),
    }
}

#[tokio::test]
async fn terminate_ends_the_session_and_its_query() {
    let Some(conn) = connect().await else { return };
    let cancel = conn.cancel_handle();
    let query = tokio::spawn({
        let conn = conn.clone();
        async move { run(&*conn, "SELECT pg_sleep(30)", 10).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    cancel.terminate().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), query)
        .await
        .expect("query should end soon after terminate")
        .unwrap();
    assert!(result.is_err(), "{result:?}");
    assert!(conn.ping().await.is_err(), "the session should be gone");
}

#[tokio::test]
async fn blocking_pairs_show_who_waits_for_whom() {
    let Some(holder) = connect().await else {
        return;
    };
    let waiter = connect().await.unwrap();
    run(
        &*holder,
        "CREATE TABLE IF NOT EXISTS tabula_lock_probe (id int)",
        10,
    )
    .await
    .unwrap();
    let pid = |c: std::sync::Arc<dyn Connection>| async move {
        let events = run(&*c, "SELECT pg_backend_pid()::text", 10).await.unwrap();
        rows(&events)[0][0].display().into_owned()
    };
    let (holder_pid, waiter_pid) = (pid(holder.clone()).await, pid(waiter.clone()).await);
    run(&*holder, "BEGIN", 10).await.unwrap();
    run(&*holder, "LOCK TABLE tabula_lock_probe", 10)
        .await
        .unwrap();
    let waiting = tokio::spawn({
        let waiter = waiter.clone();
        async move { run(&*waiter, "SELECT * FROM tabula_lock_probe", 10).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;

    let observer = connect().await.unwrap();
    let sql = tabula_drivers::admin::blocking_pairs_sql(tabula_core::DriverKind::Postgres).unwrap();
    let pairs: Vec<(String, String)> = rows(&run(&*observer, sql, 100).await.unwrap())
        .into_iter()
        .map(|r| (r[0].display().into_owned(), r[1].display().into_owned()))
        .collect();
    assert!(
        pairs.contains(&(waiter_pid, holder_pid)),
        "{pairs:?} should show the waiter blocked by the holder"
    );
    run(&*holder, "ROLLBACK", 10).await.unwrap();
    waiting.await.unwrap().unwrap();
}

#[tokio::test]
async fn idle_transaction_kill_is_seen_without_a_round_trip() {
    let Some(mut config) = config_with(SslMode::Disable) else {
        return;
    };
    config.options.insert(
        tabula_core::OPT_IDLE_IN_TRANSACTION_TIMEOUT.into(),
        "1".into(),
    );
    let conn = common::connect(&config).await.unwrap();
    run(&*conn, "BEGIN", 10).await.unwrap();
    assert!(!conn.is_closed());
    // The server ends the session after 1 s idle in the transaction; the
    // client notices from the closed socket alone (is_closed sends nothing).
    let mut closed = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if conn.is_closed() {
            closed = true;
            break;
        }
    }
    assert!(closed, "the killed session was not noticed");
}
