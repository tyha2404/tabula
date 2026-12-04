//! Import modes against real databases: skip / stop on bad rows (with row
//! numbers and reasons), conversions, and upsert by key.
//!
//! PostgreSQL / MySQL need `TABULA_TEST_PG_URL` / `TABULA_TEST_MYSQL_URL`
//! (skipped without them); SQLite always runs.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use tabula_core::{
    Column, Connection, ConnectionConfig, DriverKind, QueryEvent, Result, Row, Value,
};
use tabula_transfer::{
    Conversion, DriverSink, ErrorPolicy, ImportMode, RowSource, TransferOptions, run_transfer,
};

async fn connect(config: &ConnectionConfig) -> Arc<dyn Connection> {
    tabula_drivers::driver_for(config.kind)
        .unwrap()
        .connect(config)
        .await
        .unwrap()
}

async fn targets() -> Vec<(Arc<dyn Connection>, tempfile::TempDir)> {
    let dir = tempfile::tempdir().unwrap();
    let mut c = ConnectionConfig::new(DriverKind::Sqlite);
    c.database = Some(dir.path().join("t.db").to_string_lossy().into_owned());
    let mut out = vec![(connect(&c).await, dir)];
    for var in ["TABULA_TEST_PG_URL", "TABULA_TEST_MYSQL_URL"] {
        match std::env::var(var) {
            Ok(url) => out.push((
                connect(&ConnectionConfig::from_url(&url).unwrap()).await,
                tempfile::tempdir().unwrap(),
            )),
            Err(_) => eprintln!("{var} not set; skipping that database"),
        }
    }
    out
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

struct Rows(Vec<Row>, usize);

#[async_trait]
impl RowSource for Rows {
    async fn columns(&mut self) -> Result<Vec<Column>> {
        Ok(["id", "name", "amount", "day"]
            .iter()
            .map(|n| Column {
                name: n.to_string(),
                type_name: "text".into(),
            })
            .collect())
    }

    async fn next_batch(&mut self, max: usize) -> Result<Vec<Row>> {
        let end = (self.1 + max).min(self.0.len());
        let out = self.0[self.1..end].to_vec();
        self.1 = end;
        Ok(out)
    }
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

/// 20 rows; rows 5 (bad amount), 9 (name too long), 12 (duplicate id 3),
/// 15 (NULL name) and 18 (bad date) are bad.
fn file_rows() -> Vec<Row> {
    (1..=20)
        .map(|n| {
            let id = if n == 12 { 3 } else { n };
            vec![
                t(&id.to_string()),
                match n {
                    9 => t("much-too-long-name"),
                    15 => Value::Null,
                    _ => t(&format!("n{n}")),
                },
                t(if n == 5 { "12,5x" } else { "10.25" }),
                t(if n == 18 { "2024-02-30" } else { "2024-02-29" }),
            ]
        })
        .collect()
}

fn conversions() -> Vec<Conversion> {
    vec![
        Conversion::Integer,
        Conversion::Text,
        Conversion::Decimal,
        Conversion::Date,
    ]
}

async fn count(conn: &dyn Connection, table: &str) -> i64 {
    match &exec(conn, &format!("SELECT COUNT(*) FROM {table}")).await[0][0] {
        Value::Int(n) => *n,
        Value::Decimal(s) | Value::Text(s) => s.parse().unwrap(),
        v => panic!("{v:?}"),
    }
}

#[tokio::test]
async fn skip_stop_and_upsert() {
    for (conn, _dir) in targets().await {
        let kind = conn.kind();
        let table = "s10b_import_modes";
        exec(&*conn, &format!("DROP TABLE IF EXISTS {table}")).await;
        let date = if kind == DriverKind::Sqlite {
            "TEXT"
        } else {
            "DATE"
        };
        exec(
            &*conn,
            &format!(
                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, name VARCHAR(10) NOT NULL, \
                 amount NUMERIC(10,2), day {date})"
            ),
        )
        .await;
        if kind == DriverKind::Sqlite {
            // SQLite ignores VARCHAR lengths: enforce it like the others.
            exec(&*conn, &format!("DROP TABLE {table}")).await;
            exec(
                &*conn,
                &format!(
                    "CREATE TABLE {table} (id INTEGER PRIMARY KEY, \
                     name TEXT NOT NULL CHECK (length(name) <= 10), amount NUMERIC, day TEXT)"
                ),
            )
            .await;
        }

        // Stop: all or nothing, the first bad row named.
        let options = TransferOptions {
            batch_size: 7,
            mode: ImportMode::Append,
            allow_failed_rows: false,
        };
        let mut sink = DriverSink::new(conn.clone(), None, table)
            .with_conversions(conversions())
            .with_rows_per_statement(4);
        let err = run_transfer(&mut Rows(file_rows(), 0), &mut sink, &options)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("row 5") && err.contains("amount"),
            "{kind:?}: {err}"
        );
        assert_eq!(count(&*conn, table).await, 0, "{kind:?}");

        // Skip: the other 15 rows land; the bad ones are listed in order.
        let options = TransferOptions {
            allow_failed_rows: true,
            ..options
        };
        let mut sink = DriverSink::new(conn.clone(), None, table)
            .with_conversions(conversions())
            .with_rows_per_statement(4)
            .with_error_policy(ErrorPolicy::Skip);
        let stats = run_transfer(&mut Rows(file_rows(), 0), &mut sink, &options)
            .await
            .unwrap();
        let failed: Vec<u64> = sink.failures().iter().map(|f| f.row).collect();
        assert_eq!(
            failed,
            [5, 9, 12, 15, 18],
            "{kind:?}: {:?}",
            sink.failures()
        );
        assert_eq!((stats.rows_written, stats.rows_failed), (15, 5), "{kind:?}");
        assert_eq!(stats.rows_verified, Some(15));
        assert_eq!(count(&*conn, table).await, 15, "{kind:?}");
        let reasons: Vec<&str> = sink.failures().iter().map(|f| f.reason.as_str()).collect();
        assert!(reasons[0].contains("not a decimal"), "{reasons:?}");
        assert!(reasons[4].contains("not a date"), "{reasons:?}");
        assert_eq!(sink.failed_count(), 5);

        // Upsert by key: id 1 updated, id 100 inserted.
        let rows = vec![
            vec![t("1"), t("changed"), t("1.5"), Value::Null],
            vec![t("100"), t("new"), t("2"), t("2024-01-01")],
            vec![t("1"), t("twice"), t("3"), Value::Null],
        ];
        let options = TransferOptions {
            batch_size: 10,
            mode: ImportMode::Upsert,
            allow_failed_rows: false,
        };
        let mut sink = DriverSink::new(conn.clone(), None, table)
            .with_conversions(conversions())
            .with_key_columns(vec!["id".into()]);
        let stats = run_transfer(&mut Rows(rows, 0), &mut sink, &options)
            .await
            .unwrap();
        assert_eq!(stats.rows_written, 3, "{kind:?}");
        assert_eq!(count(&*conn, table).await, 16, "{kind:?}");
        let got = exec(&*conn, &format!("SELECT name FROM {table} WHERE id = 1")).await;
        assert_eq!(got[0][0], t("twice"), "{kind:?}");

        // Upsert without a key is refused.
        let mut sink = DriverSink::new(conn.clone(), None, table);
        assert!(
            run_transfer(&mut Rows(file_rows(), 0), &mut sink, &options)
                .await
                .is_err()
        );
        exec(&*conn, &format!("DROP TABLE {table}")).await;
    }
}
