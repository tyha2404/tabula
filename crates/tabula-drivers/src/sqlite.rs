//! SQLite driver built on `rusqlite` (bundled SQLite).
//!
//! SQLite calls block, so each statement runs on Tokio's blocking pool and
//! streams rows back through a channel.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rusqlite::types::ValueRef;
use rusqlite::{ErrorCode, InterruptHandle, OpenFlags};
use tabula_core::{
    CancelHandle, Column, ColumnInfo, Connection, ConnectionConfig, Driver, DriverKind, Error,
    QueryError, QueryEvent, QueryStream, Result, Row, TableInfo, TableKind, Value,
};
use tokio::sync::mpsc;

const FLUSH_INTERVAL: Duration = Duration::from_millis(50);

pub struct SqliteDriver;

#[async_trait]
impl Driver for SqliteDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Sqlite
    }

    async fn connect(&self, config: &ConnectionConfig) -> Result<Arc<dyn Connection>> {
        config.validate()?;
        let path = config.database.clone().unwrap_or_default();
        let read_only = config.read_only;
        let create = config
            .option("create")
            .map(|v| v != "false")
            .unwrap_or(true);

        let conn = tokio::task::spawn_blocking(move || {
            let mut flags = OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            flags |= if read_only {
                OpenFlags::SQLITE_OPEN_READ_ONLY
            } else if create {
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
            } else {
                OpenFlags::SQLITE_OPEN_READ_WRITE
            };
            let conn = rusqlite::Connection::open_with_flags(&path, flags)
                .map_err(|e| Error::Connect(format!("cannot open {path}: {e}")))?;
            conn.busy_timeout(Duration::from_secs(5))
                .map_err(map_error)?;
            Ok::<_, Error>(conn)
        })
        .await
        .map_err(|e| Error::Connect(e.to_string()))??;

        let interrupt = conn.get_interrupt_handle();
        Ok(Arc::new(SqliteConnection {
            conn: Arc::new(Mutex::new(conn)),
            interrupt: Arc::new(interrupt),
        }))
    }
}

pub struct SqliteConnection {
    conn: Arc<Mutex<rusqlite::Connection>>,
    interrupt: Arc<InterruptHandle>,
}

impl SqliteConnection {
    /// Run `f` with the connection on the blocking pool.
    async fn with_conn<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> Result<T> + Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn
                .lock()
                .map_err(|_| Error::Connect("connection poisoned".into()))?;
            f(&conn)
        })
        .await
        .map_err(|e| Error::Connect(e.to_string()))?
    }
}

#[async_trait]
impl Connection for SqliteConnection {
    fn kind(&self) -> DriverKind {
        DriverKind::Sqlite
    }

    async fn server_version(&self) -> Result<String> {
        Ok(format!("SQLite {}", rusqlite::version()))
    }

    async fn ping(&self) -> Result<()> {
        self.with_conn(|c| c.execute_batch("SELECT 1").map_err(map_error))
            .await
    }

    async fn execute(&self, sql: &str, batch_size: usize) -> Result<QueryStream> {
        self.execute_with_params(sql, &[], batch_size).await
    }

    async fn execute_with_params(
        &self,
        sql: &str,
        params: &[Value],
        batch_size: usize,
    ) -> Result<QueryStream> {
        let conn = self.conn.clone();
        let sql = sql.to_owned();
        let params = params.to_vec();
        let batch_size = batch_size.max(1);
        let (tx, rx) = mpsc::channel(2);

        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let result = match conn.lock() {
                Ok(conn) => run_statement(&conn, &sql, &params, batch_size, &tx, started),
                Err(_) => Err(Error::Connect("connection poisoned".into())),
            };
            if let Err(e) = result {
                let _ = tx.blocking_send(Err(e));
            }
        });

        Ok(Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|event| (event, rx))
        })))
    }

    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(SqliteCancel(self.interrupt.clone()))
    }

    async fn list_schemas(&self) -> Result<Vec<String>> {
        self.with_conn(|c| {
            let mut stmt = c.prepare("PRAGMA database_list").map_err(map_error)?;
            let names = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(map_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_error)?;
            Ok(names)
        })
        .await
    }

    async fn list_columns(&self, schema: &str) -> Result<Vec<ColumnInfo>> {
        let schema = schema.to_owned();
        self.with_conn(move |c| {
            let sql = format!(
                "SELECT m.name, p.name, p.type, p.\"notnull\", p.pk
                 FROM \"{0}\".sqlite_master m, pragma_table_info(m.name, ?1) p
                 WHERE m.type IN ('table', 'view') AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
                 ORDER BY m.name, p.cid",
                schema.replace('"', "\"\"")
            );
            let mut stmt = c.prepare(&sql).map_err(map_error)?;
            let columns = stmt
                .query_map([&schema], |r| {
                    Ok(ColumnInfo {
                        table: r.get(0)?,
                        name: r.get(1)?,
                        type_name: r.get(2)?,
                        nullable: r.get::<_, i64>(3)? == 0,
                        primary_key: r.get::<_, i64>(4)? > 0,
                        foreign_key: None,
                    })
                })
                .map_err(map_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_error)?;
            Ok(columns)
        })
        .await
    }

    async fn list_foreign_keys(&self, schema: &str) -> Result<Vec<tabula_core::ForeignKeyInfo>> {
        let schema = schema.to_owned();
        let schema_q = self.quote_ident(&schema);
        self.with_conn(move |c| {
            let sql = format!(
                "SELECT t.name, fk.\"id\", fk.\"from\", fk.\"table\", fk.\"to\"
                 FROM {schema_q}.pragma_table_list t
                 JOIN pragma_foreign_key_list(t.name) fk
                 WHERE t.schema = ?1 AND t.type IN ('table', 'view')
                 ORDER BY t.name, fk.\"id\", fk.\"seq\""
            );
            let mut stmt = c.prepare(&sql).map_err(map_error)?;
            let fks = stmt
                .query_map([&schema], |r| {
                    let source_table: String = r.get(0)?;
                    let fk_id: i64 = r.get(1)?;
                    let source_column: String = r.get(2)?;
                    let target_table: String = r.get(3)?;
                    let target_column: Option<String> = r.get(4)?;
                    Ok(tabula_core::ForeignKeyInfo {
                        constraint_name: format!("fk_{source_table}_{fk_id}"),
                        source_table,
                        source_column,
                        target_schema: schema.clone(),
                        target_table,
                        target_column: target_column.unwrap_or_default(),
                    })
                })
                .map_err(map_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_error)?;
            Ok(fks)
        })
        .await
    }

    async fn current_schema(&self) -> Result<Option<String>> {
        Ok(Some("main".into()))
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>> {
        let schema = schema.to_owned();
        self.with_conn(move |c| {
            let sql = format!(
                "SELECT name, type FROM \"{}\".sqlite_master
                 WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
                 ORDER BY name",
                schema.replace('"', "\"\"")
            );
            let mut stmt = c.prepare(&sql).map_err(map_error)?;
            let tables = stmt
                .query_map([], |r| {
                    let kind: String = r.get(1)?;
                    Ok(TableInfo {
                        schema: schema.clone(),
                        name: r.get(0)?,
                        kind: if kind == "view" {
                            TableKind::View
                        } else {
                            TableKind::Table
                        },
                    })
                })
                .map_err(map_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_error)?;
            Ok(tables)
        })
        .await
    }
}

fn to_rusqlite_value(v: &Value) -> rusqlite::types::Value {
    match v {
        Value::Null => rusqlite::types::Value::Null,
        Value::Bool(b) => rusqlite::types::Value::Integer(if *b { 1 } else { 0 }),
        Value::Int(i) => rusqlite::types::Value::Integer(*i),
        Value::Float(f) => rusqlite::types::Value::Real(*f),
        Value::Text(s) => rusqlite::types::Value::Text(s.clone()),
        Value::Bytes(b) => rusqlite::types::Value::Blob(b.clone()),
        other => rusqlite::types::Value::Text(other.to_string()),
    }
}

fn run_statement(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &[Value],
    batch_size: usize,
    tx: &mpsc::Sender<Result<QueryEvent>>,
    started: Instant,
) -> Result<()> {
    let mut stmt = conn.prepare(sql).map_err(map_error)?;
    let bound: Vec<rusqlite::types::Value> = params.iter().map(to_rusqlite_value).collect();
    let columns: Vec<Column> = stmt
        .columns()
        .map(|c| Column {
            name: c.name().to_owned(),
            type_name: c.decl_type().unwrap_or("").to_ascii_lowercase(),
        })
        .collect();
    let column_count = columns.len();
    if tx.blocking_send(Ok(QueryEvent::Columns(columns))).is_err() {
        return Ok(());
    }

    if column_count == 0 {
        let changed = stmt
            .execute(rusqlite::params_from_iter(bound.iter()))
            .map_err(map_error)?;
        let _ = tx.blocking_send(Ok(QueryEvent::Done {
            rows_affected: Some(changed as u64),
            elapsed: started.elapsed(),
        }));
        return Ok(());
    }

    let mut rows = stmt
        .query(rusqlite::params_from_iter(bound.iter()))
        .map_err(map_error)?;
    let mut batch: Vec<Row> = Vec::with_capacity(batch_size);
    let mut total: u64 = 0;
    let mut last_flush = Instant::now();
    while let Some(row) = rows.next().map_err(map_error)? {
        total += 1;
        batch.push(
            (0..column_count)
                .map(|i| match row.get_ref(i) {
                    Ok(v) => decode(v),
                    Err(_) => Value::Unsupported("?".into()),
                })
                .collect(),
        );
        if batch.len() >= batch_size || last_flush.elapsed() >= FLUSH_INTERVAL {
            let full = std::mem::replace(&mut batch, Vec::with_capacity(batch_size));
            if tx.blocking_send(Ok(QueryEvent::Rows(full))).is_err() {
                return Ok(());
            }
            last_flush = Instant::now();
        }
    }
    if !batch.is_empty() && tx.blocking_send(Ok(QueryEvent::Rows(batch))).is_err() {
        return Ok(());
    }
    let _ = tx.blocking_send(Ok(QueryEvent::Done {
        rows_affected: Some(total),
        elapsed: started.elapsed(),
    }));
    Ok(())
}

fn decode(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Int(i),
        ValueRef::Real(f) => Value::Float(f),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Bytes(b.to_vec()),
    }
}

struct SqliteCancel(Arc<InterruptHandle>);

#[async_trait]
impl CancelHandle for SqliteCancel {
    async fn cancel(&self) -> Result<()> {
        self.0.interrupt();
        Ok(())
    }
}

fn map_error(e: rusqlite::Error) -> Error {
    match &e {
        rusqlite::Error::SqliteFailure(err, _) if err.code == ErrorCode::OperationInterrupted => {
            Error::Cancelled
        }
        rusqlite::Error::SqliteFailure(err, msg) => Error::Query(QueryError {
            message: msg.clone().unwrap_or_else(|| err.to_string()),
            code: Some(err.extended_code.to_string()),
            position: None,
            detail: None,
            hint: None,
        }),
        rusqlite::Error::SqlInputError { msg, offset, .. } => Error::Query(QueryError {
            message: msg.clone(),
            code: None,
            position: u32::try_from(*offset).ok().map(|o| o + 1),
            detail: None,
            hint: None,
        }),
        _ => Error::Query(QueryError::new(e.to_string())),
    }
}
