//! Source and sink over a [`tabula_core::Connection`].

use std::collections::VecDeque;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use tabula_core::{
    Column, Connection, DriverKind, Error, QueryEvent, QueryStream, Result, Row, Value,
};

use crate::{ImportMode, RowSink, RowSource, mismatch};

/// Rows of a query, streamed from the server in batches (never the whole
/// result in memory).
///
/// Use a different connection than the sink's: a MySQL connection is busy
/// for as long as its result streams.
pub struct DriverSource {
    conn: Arc<dyn Connection>,
    sql: String,
    params: Vec<Value>,
    fetch_size: usize,
    stream: Option<QueryStream>,
    columns: Option<Vec<Column>>,
    buffer: VecDeque<Row>,
    done: bool,
}

impl DriverSource {
    /// Rows of `sql` (bound with `params`, see
    /// [`Connection::execute_with_params`]).
    pub fn query(conn: Arc<dyn Connection>, sql: impl Into<String>, params: Vec<Value>) -> Self {
        Self {
            conn,
            sql: sql.into(),
            params,
            fetch_size: 1000,
            stream: None,
            columns: None,
            buffer: VecDeque::new(),
            done: false,
        }
    }

    /// Every row of `schema.table` (or `table` in the current schema).
    pub fn table(conn: Arc<dyn Connection>, schema: Option<&str>, table: &str) -> Self {
        let name = qualified(&*conn, schema, table);
        Self::query(conn, format!("SELECT * FROM {name}"), Vec::new())
    }

    /// Rows the driver fetches per round-trip (default 1000).
    pub fn with_fetch_size(mut self, rows: usize) -> Self {
        self.fetch_size = rows.max(1);
        self
    }

    async fn start(&mut self) -> Result<()> {
        if self.stream.is_none() && !self.done {
            self.stream = Some(
                self.conn
                    .execute_with_params(&self.sql, &self.params, self.fetch_size)
                    .await?,
            );
        }
        Ok(())
    }

    /// Read one event; `false` at the end of the result.
    async fn pump(&mut self) -> Result<bool> {
        self.start().await?;
        let Some(stream) = self.stream.as_mut() else {
            return Ok(false);
        };
        match stream.next().await {
            Some(Ok(QueryEvent::Columns(c))) => self.columns = Some(c),
            Some(Ok(QueryEvent::Rows(rows))) => self.buffer.extend(rows),
            Some(Ok(QueryEvent::Done { .. })) | None => {
                self.done = true;
                self.stream = None;
                return Ok(false);
            }
            Some(Err(e)) => {
                self.done = true;
                self.stream = None;
                return Err(e);
            }
        }
        Ok(true)
    }
}

#[async_trait]
impl RowSource for DriverSource {
    async fn columns(&mut self) -> Result<Vec<Column>> {
        while self.columns.is_none() {
            if !self.pump().await? {
                break;
            }
        }
        self.columns
            .clone()
            .ok_or_else(|| Error::Unsupported("the statement returns no rows".into()))
    }

    async fn next_batch(&mut self, max_rows: usize) -> Result<Vec<Row>> {
        let max_rows = max_rows.max(1);
        while self.buffer.len() < max_rows && !self.done {
            if !self.pump().await? {
                break;
            }
        }
        let n = self.buffer.len().min(max_rows);
        Ok(self.buffer.drain(..n).collect())
    }
}

/// Inserts rows into a table with parameterized multi-row `INSERT`s
/// ([`Connection::execute_with_params`], values are never spliced into SQL),
/// all inside one transaction: [`finish`](RowSink::finish) checks that the
/// table gained exactly the rows written before committing, and any failure
/// rolls everything back — including the `DELETE` of
/// [`ImportMode::TruncateFirst`] (a `DELETE`, not `TRUNCATE`, because MySQL's
/// `TRUNCATE` commits implicitly).
///
/// Target columns default to the source's column names.
pub struct DriverSink {
    conn: Arc<dyn Connection>,
    table: String,
    columns: Option<Vec<String>>,
    insert_prefix: String,
    rows_per_statement: usize,
    count_before: u64,
    in_transaction: bool,
}

impl DriverSink {
    pub fn new(conn: Arc<dyn Connection>, schema: Option<&str>, table: &str) -> Self {
        let table = qualified(&*conn, schema, table);
        Self {
            conn,
            table,
            columns: None,
            insert_prefix: String::new(),
            rows_per_statement: 500,
            count_before: 0,
            in_transaction: false,
        }
    }

    /// Insert into these columns instead of the source's column names.
    pub fn with_columns(mut self, columns: Vec<String>) -> Self {
        self.columns = Some(columns);
        self
    }

    /// Upper bound of rows per `INSERT` statement (default 500; lowered
    /// automatically to stay under the driver's bind parameter limit).
    pub fn with_rows_per_statement(mut self, rows: usize) -> Self {
        self.rows_per_statement = rows.max(1);
        self
    }

    async fn exec(&self, sql: &str, params: &[Value]) -> Result<(Vec<Row>, Option<u64>)> {
        let mut stream = self.conn.execute_with_params(sql, params, 1000).await?;
        let (mut rows, mut affected) = (Vec::new(), None);
        while let Some(event) = stream.next().await {
            match event? {
                QueryEvent::Rows(r) => rows.extend(r),
                QueryEvent::Done { rows_affected, .. } => affected = rows_affected,
                QueryEvent::Columns(_) => {}
            }
        }
        Ok((rows, affected))
    }

    async fn count(&self) -> Result<u64> {
        let (rows, _) = self
            .exec(&format!("SELECT COUNT(*) FROM {}", self.table), &[])
            .await?;
        match rows.first().and_then(|r| r.first()) {
            Some(Value::Int(n)) => Ok(u64::try_from(*n).unwrap_or(0)),
            Some(Value::Decimal(s) | Value::Text(s)) => s
                .parse()
                .map_err(|_| Error::Query(tabula_core::QueryError::new("bad COUNT(*)"))),
            other => Err(Error::Query(tabula_core::QueryError::new(format!(
                "unexpected COUNT(*) result {other:?}"
            )))),
        }
    }

    fn placeholder(&self, n: usize) -> String {
        match self.conn.kind() {
            DriverKind::Postgres => format!("${n}"),
            _ => "?".to_string(),
        }
    }

    fn max_params(&self) -> usize {
        match self.conn.kind() {
            DriverKind::Postgres | DriverKind::MySql => 65_535,
            DriverKind::Sqlite => 32_766,
        }
    }
}

#[async_trait]
impl RowSink for DriverSink {
    async fn begin(&mut self, columns: &[Column], mode: ImportMode) -> Result<()> {
        let names: Vec<String> = match &self.columns {
            Some(c) => c.clone(),
            None => columns.iter().map(|c| c.name.clone()).collect(),
        };
        if names.is_empty() {
            return Err(Error::Config("no columns to insert".into()));
        }
        let list: Vec<String> = names.iter().map(|c| self.conn.quote_ident(c)).collect();
        self.insert_prefix = format!("INSERT INTO {} ({}) VALUES ", self.table, list.join(", "));
        self.columns = Some(names);

        self.exec(self.conn.begin_statement(), &[]).await?;
        self.in_transaction = true;
        if mode == ImportMode::TruncateFirst {
            self.exec(&format!("DELETE FROM {}", self.table), &[])
                .await?;
        }
        self.count_before = self.count().await?;
        Ok(())
    }

    async fn write_batch(&mut self, rows: &[Row]) -> Result<u64> {
        let width = self.columns.as_ref().map_or(0, Vec::len);
        if let Some(bad) = rows.iter().find(|r| r.len() != width) {
            return Err(Error::Config(format!(
                "a row has {} values for {width} columns",
                bad.len()
            )));
        }
        let per = self
            .rows_per_statement
            .min(self.max_params() / width.max(1))
            .max(1);
        let mut written = 0;
        for chunk in rows.chunks(per) {
            let mut sql = self.insert_prefix.clone();
            let mut n = 0;
            for (i, _) in chunk.iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                sql.push('(');
                for c in 0..width {
                    if c > 0 {
                        sql.push_str(", ");
                    }
                    n += 1;
                    sql.push_str(&self.placeholder(n));
                }
                sql.push(')');
            }
            let params: Vec<Value> = chunk.iter().flatten().cloned().collect();
            let (_, affected) = self.exec(&sql, &params).await?;
            written += affected.unwrap_or(chunk.len() as u64);
        }
        Ok(written)
    }

    async fn finish(&mut self, expected_rows: u64) -> Result<Option<u64>> {
        let added = self.count().await?.saturating_sub(self.count_before);
        if added != expected_rows {
            self.abort().await;
            return Err(mismatch(format!(
                "{expected_rows} rows were written but {} gained {added}; rolled back",
                self.table
            )));
        }
        self.exec("COMMIT", &[]).await?;
        self.in_transaction = false;
        Ok(Some(added))
    }

    async fn abort(&mut self) {
        if self.in_transaction {
            self.in_transaction = false;
            if let Err(e) = self.exec("ROLLBACK", &[]).await {
                tracing::warn!("rollback of {} failed: {e}", self.table);
            }
        }
    }
}

fn qualified(conn: &dyn Connection, schema: Option<&str>, table: &str) -> String {
    match schema {
        Some(s) if !s.is_empty() => format!("{}.{}", conn.quote_ident(s), conn.quote_ident(table)),
        _ => conn.quote_ident(table),
    }
}
