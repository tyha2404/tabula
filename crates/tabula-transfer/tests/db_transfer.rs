//! Copies between real databases: PostgreSQL <-> MySQL and SQLite -> PostgreSQL.
//!
//! Needs `TABULA_TEST_PG_URL` / `TABULA_TEST_MYSQL_URL`; without them the
//! tests print a notice and pass.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use tabula_core::{
    Column, Connection, ConnectionConfig, DriverKind, QueryEvent, Result, Row, Value,
};
use tabula_transfer::{
    DriverSink, DriverSource, ImportMode, RowSource, TransferOptions, run_transfer,
};

const ROWS: i64 = 1203;

async fn connect_env(var: &str) -> Option<Arc<dyn Connection>> {
    let Ok(url) = std::env::var(var) else {
        eprintln!("{var} not set; skipping integration test");
        return None;
    };
    Some(connect(&ConnectionConfig::from_url(&url).unwrap()).await)
}

async fn connect(config: &ConnectionConfig) -> Arc<dyn Connection> {
    tabula_drivers::driver_for(config.kind)
        .unwrap()
        .connect(config)
        .await
        .unwrap()
}

async fn sqlite(path: &std::path::Path) -> Arc<dyn Connection> {
    let mut c = ConnectionConfig::new(DriverKind::Sqlite);
    c.database = Some(path.to_string_lossy().into_owned());
    connect(&c).await
}

async fn exec(conn: &dyn Connection, sql: &str) -> Vec<Row> {
    let mut stream = conn.execute(sql, 1000).await.unwrap();
    let mut rows = Vec::new();
    while let Some(event) = stream.next().await {
        if let QueryEvent::Rows(r) = event.unwrap() {
            rows.extend(r);
        }
    }
    rows
}

fn create_sql(kind: DriverKind, table: &str) -> String {
    let (dec, boolean, blob, ts) = match kind {
        DriverKind::Postgres => ("NUMERIC(10,2)", "BOOLEAN", "BYTEA", "TIMESTAMP"),
        DriverKind::MySql => ("DECIMAL(10,2)", "BOOLEAN", "BLOB", "DATETIME"),
        DriverKind::Sqlite => ("NUMERIC", "BOOLEAN", "BLOB", "TEXT"),
    };
    format!(
        "CREATE TABLE {table} (id INTEGER PRIMARY KEY, name VARCHAR(50), amount {dec}, \
         flag {boolean}, data {blob}, created {ts}, note TEXT)"
    )
}

async fn recreate(conn: &dyn Connection, table: &str) {
    exec(conn, &format!("DROP TABLE IF EXISTS {table}")).await;
    exec(conn, &create_sql(conn.kind(), table)).await;
}

fn sample_rows() -> Vec<Row> {
    let mut rows = vec![
        vec![
            Value::Int(1),
            Value::Text("O'Brien \"q\" \\ é".into()),
            Value::Decimal("12.50".into()),
            Value::Bool(true),
            Value::Bytes(vec![0, 0xff, 0x5c, 0x27]),
            Value::Text("2024-02-29 12:34:56".into()),
            Value::Text("it's; DROP TABLE x; --".into()),
        ],
        vec![
            Value::Int(2),
            Value::Null,
            Value::Null,
            Value::Bool(false),
            Value::Null,
            Value::Null,
            Value::Text(String::new()),
        ],
    ];
    for i in 3..=ROWS {
        rows.push(vec![
            Value::Int(i),
            Value::Text(format!("name {i}")),
            Value::Decimal(format!("{}.{:02}", i, i % 100)),
            Value::Bool(i % 2 == 0),
            Value::Bytes(vec![(i % 256) as u8; 40]),
            Value::Text(format!("2024-01-{:02} 10:00:00", 1 + i % 28)),
            Value::Null,
        ]);
    }
    rows
}

struct VecSource(Vec<Row>, usize, Option<usize>);

#[async_trait]
impl RowSource for VecSource {
    async fn columns(&mut self) -> Result<Vec<Column>> {
        Ok(["id", "name", "amount", "flag", "data", "created", "note"]
            .iter()
            .map(|n| Column {
                name: n.to_string(),
                type_name: String::new(),
            })
            .collect())
    }

    async fn next_batch(&mut self, max: usize) -> Result<Vec<Row>> {
        // Optionally fail once `fail_after` rows were produced.
        if self.2.is_some_and(|n| self.1 >= n) {
            return Err(tabula_core::Error::Query(tabula_core::QueryError::new(
                "source failed",
            )));
        }
        let end = (self.1 + max).min(self.0.len());
        let batch = self.0[self.1..end].to_vec();
        self.1 = end;
        Ok(batch)
    }
}

/// Seed `table` through a DriverSink (itself under test).
async fn seed(conn: &Arc<dyn Connection>, table: &str) {
    recreate(&**conn, table).await;
    let stats = run_transfer(
        &mut VecSource(sample_rows(), 0, None),
        &mut DriverSink::new(conn.clone(), None, table),
        &TransferOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(stats.rows_verified, Some(ROWS as u64));
}

/// Values compared across databases (booleans as 0/1, numbers by value).
fn normalize(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Bool(b) => i64::from(*b).to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Decimal(s) => s.parse::<f64>().map(|f| f.to_string()).unwrap_or(s.clone()),
        Value::Bytes(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
        Value::Text(s) | Value::Json(s) => s.clone(),
        Value::Unsupported(t) => format!("<{t}>"),
    }
}

async fn table_rows(conn: &dyn Connection, table: &str) -> Vec<Vec<String>> {
    exec(
        conn,
        &format!("SELECT id, name, amount, flag, data, created, note FROM {table} ORDER BY id"),
    )
    .await
    .iter()
    .map(|r| r.iter().map(normalize).collect())
    .collect()
}

async fn count(conn: &dyn Connection, table: &str) -> i64 {
    match exec(conn, &format!("SELECT COUNT(*) FROM {table}")).await[0][0] {
        Value::Int(n) => n,
        ref other => panic!("{other:?}"),
    }
}

/// Copy `src_table` of `src` into a fresh `dst_table` of `dst` and compare.
async fn copy_and_compare(
    src: &Arc<dyn Connection>,
    src_table: &str,
    dst: &Arc<dyn Connection>,
    dst_table: &str,
) {
    recreate(&**dst, dst_table).await;
    let options = TransferOptions {
        batch_size: 250,
        ..TransferOptions::default()
    };
    let stats = run_transfer(
        &mut DriverSource::table(src.clone(), None, src_table).with_fetch_size(100),
        &mut DriverSink::new(dst.clone(), None, dst_table).with_rows_per_statement(64),
        &options,
    )
    .await
    .unwrap();
    assert_eq!(stats.rows_read, ROWS as u64);
    assert_eq!(stats.rows_written, ROWS as u64);
    assert_eq!(stats.rows_verified, Some(ROWS as u64));
    assert!(stats.is_complete());
    let expected = table_rows(&**src, src_table).await;
    let got = table_rows(&**dst, dst_table).await;
    assert_eq!(got.len(), expected.len());
    for (g, e) in got.iter().zip(&expected) {
        assert_eq!(g, e);
    }
}

#[tokio::test]
async fn postgres_to_mysql_and_back() {
    let (Some(pg), Some(my)) = (
        connect_env("TABULA_TEST_PG_URL").await,
        connect_env("TABULA_TEST_MYSQL_URL").await,
    ) else {
        return;
    };
    seed(&pg, "tdrv_xfer_pg_src").await;
    copy_and_compare(&pg, "tdrv_xfer_pg_src", &my, "tdrv_xfer_my_dst").await;
    // MySQL -> PostgreSQL, from the table just filled.
    copy_and_compare(&my, "tdrv_xfer_my_dst", &pg, "tdrv_xfer_pg_dst").await;

    exec(&*pg, "DROP TABLE tdrv_xfer_pg_src").await;
    exec(&*pg, "DROP TABLE tdrv_xfer_pg_dst").await;
    exec(&*my, "DROP TABLE tdrv_xfer_my_dst").await;
}

#[tokio::test]
async fn sqlite_to_postgres() {
    let Some(pg) = connect_env("TABULA_TEST_PG_URL").await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let lite = sqlite(&dir.path().join("src.db")).await;
    seed(&lite, "src").await;
    copy_and_compare(&lite, "src", &pg, "tdrv_xfer_from_sqlite").await;
    exec(&*pg, "DROP TABLE tdrv_xfer_from_sqlite").await;
}

/// Failures roll back (duplicate keys, a source error after a truncate) and
/// `TruncateFirst` replaces the rows.
#[tokio::test]
async fn failures_roll_back_and_truncate_first_replaces() {
    let (Some(pg), Some(my)) = (
        connect_env("TABULA_TEST_PG_URL").await,
        connect_env("TABULA_TEST_MYSQL_URL").await,
    ) else {
        return;
    };
    for dst in [&pg, &my] {
        let table = if dst.kind() == DriverKind::Postgres {
            "tdrv_xfer_modes_pg"
        } else {
            "tdrv_xfer_modes_my"
        };
        seed(dst, table).await;
        let options = TransferOptions {
            batch_size: 100,
            ..TransferOptions::default()
        };

        // Appending the same keys again fails and changes nothing.
        let err = run_transfer(
            &mut VecSource(sample_rows(), 0, None),
            &mut DriverSink::new(dst.clone(), None, table),
            &options,
        )
        .await
        .unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(count(&**dst, table).await, ROWS);

        // TruncateFirst whose source dies midway: the delete is undone too.
        let truncate = TransferOptions {
            mode: ImportMode::TruncateFirst,
            ..options
        };
        let fewer: Vec<Row> = sample_rows().into_iter().take(500).collect();
        assert!(
            run_transfer(
                &mut VecSource(fewer.clone(), 0, Some(200)),
                &mut DriverSink::new(dst.clone(), None, table),
                &truncate,
            )
            .await
            .is_err()
        );
        assert_eq!(count(&**dst, table).await, ROWS);

        // TruncateFirst that succeeds: exactly the new rows.
        let stats = run_transfer(
            &mut VecSource(fewer, 0, None),
            &mut DriverSink::new(dst.clone(), None, table),
            &truncate,
        )
        .await
        .unwrap();
        assert_eq!(stats.rows_verified, Some(500));
        assert_eq!(count(&**dst, table).await, 500);
        // The connection is usable (no transaction left open).
        exec(&**dst, &format!("DROP TABLE {table}")).await;
    }
}

/// A query source with bind parameters, streamed in small batches.
#[tokio::test]
async fn query_source_with_params() {
    let Some(pg) = connect_env("TABULA_TEST_PG_URL").await else {
        return;
    };
    let mut src = DriverSource::query(
        pg.clone(),
        "SELECT g, $1::text || g FROM generate_series(1, $2::int) g",
        vec![Value::Text("n".into()), Value::Int(25)],
    )
    .with_fetch_size(4);
    let cols = src.columns().await.unwrap();
    assert_eq!(cols.len(), 2);
    let mut total = 0;
    loop {
        let batch = src.next_batch(7).await.unwrap();
        if batch.is_empty() {
            break;
        }
        assert!(batch.len() <= 7);
        total += batch.len();
        assert_eq!(
            batch[0][1],
            Value::Text(format!("n{}", total - batch.len() + 1))
        );
    }
    assert_eq!(total, 25);
}
