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

#[tokio::test]
async fn execute_with_params() {
    let Some(conn) = connect().await else { return };
    check_params(&*conn, "tdrv_my").await;
}

/// Prepared statements return binary-protocol values: they must decode to
/// exactly what the text protocol gives for the same row.
#[tokio::test]
async fn binary_protocol_decodes_like_text_protocol() {
    let Some(conn) = connect().await else { return };
    let t = "tdrv_my_binary";
    run(&*conn, &format!("DROP TABLE IF EXISTS {t}"), 10)
        .await
        .unwrap();
    run(
        &*conn,
        &format!(
            "CREATE TABLE {t} (id INT PRIMARY KEY, dt DATETIME(3), d DATE, tm TIME, ts TIMESTAMP,
             f FLOAT, dbl DOUBLE, big BIGINT UNSIGNED, dec_ DECIMAL(30,4), j JSON, b VARBINARY(8),
             s VARCHAR(20), y YEAR, neg_t TIME(2), mid DATETIME)"
        ),
        10,
    )
    .await
    .unwrap();
    run(
        &*conn,
        &format!(
            "INSERT INTO {t} VALUES (1, '2024-02-29 12:34:56.789', '2024-02-29', '01:02:03',
             '2024-01-02 03:04:05', 1.1, 2.5, 18446744073709551615, 12345678901234567890.1234,
             '{{\"a\": 1}}', X'00FF', 'héllo', 2024, '-838:59:58.5', '2024-03-01 00:00:00'),
             (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"
        ),
        10,
    )
    .await
    .unwrap();
    for id in [1, 2] {
        let text = rows(
            &run(&*conn, &format!("SELECT * FROM {t} WHERE id = {id}"), 10)
                .await
                .unwrap(),
        );
        let binary = rows(
            &run_params(
                &*conn,
                &format!("SELECT * FROM {t} WHERE id = ?"),
                &[Value::Int(id)],
            )
            .await
            .unwrap(),
        );
        assert_eq!(binary, text, "row {id}");
    }
    let text = rows(
        &run(&*conn, &format!("SELECT * FROM {t} WHERE id = 1"), 10)
            .await
            .unwrap(),
    );
    assert_eq!(text[0][1], Value::Text("2024-02-29 12:34:56.789".into()));
    assert_eq!(text[0][5], Value::Float(1.1));
    assert_eq!(text[0][14], Value::Text("2024-03-01 00:00:00".into()));
    run(&*conn, &format!("DROP TABLE {t}"), 10).await.unwrap();
}

/// Prepared statements (parameters, metadata queries) are closed after use
/// instead of piling up on the server until the session ends.
#[tokio::test]
async fn prepared_statements_are_closed() {
    let Some(conn) = connect().await else { return };
    async fn counter(conn: &dyn Connection, name: &str) -> i64 {
        let r = rows(
            &run(conn, &format!("SHOW SESSION STATUS LIKE '{name}'"), 10)
                .await
                .unwrap(),
        );
        r[0][1].display().parse().unwrap()
    }
    // The server also counts automatic re-prepares in Com_stmt_prepare.
    async fn open_statements(conn: &dyn Connection) -> i64 {
        counter(conn, "Com_stmt_prepare").await
            - counter(conn, "Com_stmt_reprepare").await
            - counter(conn, "Com_stmt_close").await
    }
    let schema = conn.current_schema().await.unwrap().unwrap();
    let start = open_statements(&*conn).await;
    run_params(&*conn, "SELECT ?", &[Value::Int(1)])
        .await
        .unwrap();
    assert_eq!(open_statements(&*conn).await, start, "execute_with_params");
    assert!(
        run_params(&*conn, "SELECT ?, ?", &[Value::Int(1)])
            .await
            .is_err()
    );
    assert_eq!(open_statements(&*conn).await, start, "parameter mismatch");
    // (A failed prepare is counted too but creates nothing: no counter check.)
    assert!(
        run_params(&*conn, "SELEC ?", &[Value::Int(1)])
            .await
            .is_err()
    );
    assert_eq!(scalar(&*conn, "SELECT 1").await, Value::Int(1));
    let start = open_statements(&*conn).await;
    conn.list_tables(&schema).await.unwrap();
    assert_eq!(open_statements(&*conn).await, start, "list_tables");
    conn.list_columns(&schema).await.unwrap();
    assert_eq!(open_statements(&*conn).await, start, "list_columns");
    conn.list_foreign_keys(&schema).await.unwrap();
    assert_eq!(open_statements(&*conn).await, start, "list_foreign_keys");
}

#[tokio::test]
async fn explain_walks_the_whole_plan() {
    use tabula_drivers::explain::{ExplainOptions, run_explain};
    let Some(conn) = connect().await else { return };
    let (e1, e2) = ("tdrv_my_explain1", "tdrv_my_explain2");
    for sql in [
        format!("DROP TABLE IF EXISTS {e1}"),
        format!("DROP TABLE IF EXISTS {e2}"),
        format!("CREATE TABLE {e1} (id int PRIMARY KEY, g int)"),
        format!("CREATE TABLE {e2} (id int PRIMARY KEY, e1 int)"),
        format!("INSERT INTO {e1} VALUES (1, 1), (2, 2), (3, 3)"),
        format!("INSERT INTO {e2} VALUES (1, 1), (2, 2), (3, 3)"),
    ] {
        run(&*conn, &sql, 10).await.unwrap();
    }
    for (query, tables) in [
        (format!("SELECT * FROM {e1} ORDER BY g"), vec![e1]),
        (
            format!("SELECT g, count(*) FROM {e1} GROUP BY g ORDER BY 2"),
            vec![e1],
        ),
        (
            format!("SELECT id FROM {e1} UNION SELECT id FROM {e2}"),
            vec![e1, e2],
        ),
        (
            format!("SELECT * FROM {e1} WHERE g > (SELECT max(e1) FROM {e2})"),
            vec![e1, e2],
        ),
        (
            format!("SELECT * FROM {e1} a JOIN {e2} b ON b.e1 = a.id"),
            vec!["a", "b"],
        ),
    ] {
        let plan = run_explain(&*conn, &query, ExplainOptions::default())
            .await
            .unwrap();
        let rels = plan.relations();
        for t in tables {
            assert!(rels.contains(&t), "{query}: {plan:#?}");
        }
    }
    // Never executes, even with analyze requested.
    run_explain(
        &*conn,
        &format!("DELETE FROM {e2}"),
        ExplainOptions {
            analyze: true,
            in_transaction: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        scalar(&*conn, &format!("SELECT count(*) FROM {e2}")).await,
        Value::Int(3)
    );
    for t in [e1, e2] {
        run(&*conn, &format!("DROP TABLE {t}"), 10).await.unwrap();
    }
}

#[tokio::test]
async fn lists_composite_foreign_keys() {
    let Some(conn) = connect().await else { return };
    check_foreign_keys(&*conn, "tdrv_my").await;
}

#[tokio::test]
async fn json_filters_run_on_the_server() {
    use tabula_sql::{ColumnFilterSpec, Dialect, FilterOp, build_table_query};
    let Some(conn) = connect().await else { return };
    run(&*conn, "DROP TABLE IF EXISTS jf", 10).await.unwrap();
    run(&*conn, "CREATE TABLE jf (id int, doc json)", 10)
        .await
        .unwrap();
    run(
        &*conn,
        r#"INSERT INTO jf VALUES (1, '{"a":{"b":[1,2]},"k":"v"}'), (2, '["x", 3]')"#,
        10,
    )
    .await
    .unwrap();
    let ids = |op: FilterOp, value: &str| {
        let sql = build_table_query(
            Dialect::MySql,
            None,
            "jf",
            &[ColumnFilterSpec {
                column: "doc".into(),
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
    assert_eq!(ids(FilterOp::JsonPath, "a.b.1").await, [Value::Int(1)]);
    assert_eq!(ids(FilterOp::JsonPath, "k = v").await, [Value::Int(1)]);
    assert_eq!(ids(FilterOp::HasItem, "x").await, [Value::Int(2)]);
    assert_eq!(ids(FilterOp::HasItem, "3").await, [Value::Int(2)]);
    run(&*conn, "DROP TABLE jf", 10).await.unwrap();
}

#[tokio::test]
async fn production_sessions_get_a_lock_timeout() {
    let Ok(url) = std::env::var(URL_VAR) else {
        return;
    };
    let mut config = ConnectionConfig::from_url(&url).unwrap();
    config.environment = tabula_core::Environment::Production;
    let conn = common::connect(&config).await.unwrap();
    let events = run(
        &*conn,
        "SELECT @@SESSION.innodb_lock_wait_timeout, @@SESSION.lock_wait_timeout",
        10,
    )
    .await
    .unwrap();
    let row = &rows(&events)[0];
    assert_eq!(row[0].display(), "10");
    assert_eq!(row[1].display(), "10");
}

#[tokio::test]
async fn terminate_ends_the_session() {
    let Some(conn) = connect().await else { return };
    let cancel = conn.cancel_handle();
    let query = tokio::spawn({
        let conn = conn.clone();
        async move { run(&*conn, "SELECT SLEEP(30)", 10).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    cancel.terminate().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), query)
        .await
        .expect("query should end soon after terminate")
        .unwrap();
    assert!(result.is_err(), "{result:?}");
}

#[tokio::test]
async fn blocking_pairs_query_is_valid() {
    let Some(conn) = connect().await else { return };
    let sql = tabula_drivers::admin::blocking_pairs_sql(tabula_core::DriverKind::MySql).unwrap();
    match run(&*conn, sql, 100).await {
        Ok(_) => {}
        // Missing `sys` privileges are fine (the monitor shows no tree);
        // a syntax error is not.
        Err(e) => assert!(!e.to_string().contains("syntax"), "{e}"),
    }
}
