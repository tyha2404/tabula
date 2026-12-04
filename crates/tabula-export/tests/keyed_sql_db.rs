//! The SQL UPDATE / upsert exports run unchanged on real databases.
//!
//! PostgreSQL and MySQL need `TABULA_TEST_PG_URL` / `TABULA_TEST_MYSQL_URL`
//! (`eval "$(scripts/test-db.sh up)"`); without them those tests pass with a
//! notice. SQLite always runs.

use std::sync::Arc;

use futures::StreamExt;
use tabula_core::{Column, Connection, ConnectionConfig, DriverKind, QueryEvent, Row, Value};
use tabula_export::{Format, Options, to_string};
use tabula_sql::Dialect;

const TABLE: &str = "tabula_export_keyed";

async fn connect(config: &ConnectionConfig) -> Arc<dyn Connection> {
    tabula_drivers::driver_for(config.kind)
        .expect("driver compiled in")
        .connect(config)
        .await
        .expect("connect to test database")
}

async fn connect_env(var: &str) -> Option<Arc<dyn Connection>> {
    let Ok(url) = std::env::var(var) else {
        eprintln!("{var} not set; skipping integration test");
        return None;
    };
    Some(connect(&ConnectionConfig::from_url(&url).expect("valid URL")).await)
}

async fn run(conn: &dyn Connection, sql: &str) -> Vec<Row> {
    let mut stream = conn
        .execute(sql, 100)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows = Vec::new();
    while let Some(event) = stream.next().await {
        if let QueryEvent::Rows(r) = event.unwrap_or_else(|e| panic!("{sql}: {e}")) {
            rows.extend(r);
        }
    }
    rows
}

fn columns() -> Vec<Column> {
    ["id", "name", "data", "amount"]
        .iter()
        .map(|n| Column {
            name: n.to_string(),
            type_name: String::new(),
        })
        .collect()
}

fn options(dialect: Dialect) -> Options {
    Options {
        table: TABLE.into(),
        dialect,
        key_columns: vec!["id".into()],
        ..Options::default()
    }
}

/// Insert, upsert (one update + one insert), then UPDATE, and check the
/// table holds exactly what was exported. `amount_text` renders the numeric
/// column as text with two decimals.
async fn check(conn: &dyn Connection, dialect: Dialect, create: &str, amount_text: &str) {
    run(conn, &format!("DROP TABLE IF EXISTS {TABLE}")).await;
    run(conn, create).await;
    let cols = columns();
    let opts = options(dialect);

    let initial = vec![vec![
        Value::Int(1),
        Value::Text("old".into()),
        Value::Bytes(vec![0]),
        Value::Decimal("1.00".into()),
    ]];
    run(conn, &to_string(Format::SqlInsert, &cols, &initial, &opts)).await;

    let upsert = vec![
        vec![
            Value::Int(1),
            Value::Text("it's \\ new".into()),
            Value::Bytes(vec![0xde, 0xad]),
            Value::Decimal("2.50".into()),
        ],
        vec![
            Value::Int(2),
            Value::Null,
            Value::Null,
            Value::Decimal("3.00".into()),
        ],
    ];
    let sql = to_string(Format::SqlUpsert, &cols, &upsert, &opts);
    assert!(!sql.starts_with("--"), "{sql}");
    run(conn, &sql).await;

    let update = vec![vec![
        Value::Int(2),
        Value::Text("upd".into()),
        Value::Bytes(vec![1, 2]),
        Value::Decimal("4.00".into()),
    ]];
    let sql = to_string(Format::SqlUpdate, &cols, &update, &opts);
    run(conn, &sql).await;

    let got = run(
        conn,
        &format!("SELECT id, name, data, {amount_text} FROM {TABLE} ORDER BY id"),
    )
    .await;
    assert_eq!(
        got,
        vec![
            vec![
                Value::Int(1),
                Value::Text("it's \\ new".into()),
                Value::Bytes(vec![0xde, 0xad]),
                Value::Text("2.50".into()),
            ],
            vec![
                Value::Int(2),
                Value::Text("upd".into()),
                Value::Bytes(vec![1, 2]),
                Value::Text("4.00".into()),
            ],
        ]
    );
    run(conn, &format!("DROP TABLE {TABLE}")).await;
}

#[tokio::test]
async fn keyed_sql_runs_on_postgres() {
    let Some(conn) = connect_env("TABULA_TEST_PG_URL").await else {
        return;
    };
    check(
        &*conn,
        Dialect::Postgres,
        &format!(
            "CREATE TABLE {TABLE} (id int PRIMARY KEY, name text, data bytea, amount numeric(10,2))"
        ),
        "amount::text",
    )
    .await;
}

#[tokio::test]
async fn keyed_sql_runs_on_mysql() {
    let Some(conn) = connect_env("TABULA_TEST_MYSQL_URL").await else {
        return;
    };
    check(
        &*conn,
        Dialect::MySql,
        &format!(
            "CREATE TABLE {TABLE} (id INT PRIMARY KEY, name VARCHAR(50), data VARBINARY(50), amount DECIMAL(10,2))"
        ),
        "CAST(amount AS CHAR)",
    )
    .await;
}

#[tokio::test]
async fn keyed_sql_runs_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = ConnectionConfig::new(DriverKind::Sqlite);
    config.database = Some(dir.path().join("t.db").to_string_lossy().into_owned());
    let conn = connect(&config).await;
    check(
        &*conn,
        Dialect::Sqlite,
        &format!(
            "CREATE TABLE {TABLE} (id INTEGER PRIMARY KEY, name TEXT, data BLOB, amount NUMERIC)"
        ),
        "printf('%.2f', amount)",
    )
    .await;
}
