//! Source and sink over a [`tabula_core::Connection`].

use std::collections::VecDeque;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use tabula_core::{
    Column, Connection, DriverKind, Error, QueryEvent, QueryStream, Result, Row, Value,
};

use crate::{Conversion, ErrorPolicy, ImportMode, RowError, RowSink, RowSource, mismatch};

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

/// Most row errors a [`DriverSink`] keeps (the count goes on).
pub const MAX_KEPT_ERRORS: usize = 100_000;

/// Inserts rows into a table with parameterized multi-row `INSERT`s
/// ([`Connection::execute_with_params`], values are never spliced into SQL),
/// all inside one transaction: [`finish`](RowSink::finish) checks that the
/// table gained exactly the rows written before committing, and any failure
/// rolls everything back — including the `DELETE` of
/// [`ImportMode::TruncateFirst`] (a `DELETE`, not `TRUNCATE`, because MySQL's
/// `TRUNCATE` commits implicitly).
///
/// Target columns default to the source's column names.
///
/// - [`ImportMode::Upsert`] updates rows whose [key](Self::with_key_columns)
///   exists (`ON CONFLICT (key) DO UPDATE` / `ON DUPLICATE KEY UPDATE`); the
///   table's row count cannot verify an upsert, so it is not verified.
/// - [Conversions](Self::with_conversions) run on each value first; a value
///   that does not convert fails its row.
/// - Each statement runs inside a savepoint. When one fails, its rows are
///   retried one at a time (each in its own savepoint) to find the rows the
///   database rejects: with [`ErrorPolicy::Stop`] the first one fails the
///   transfer (its row number and the database's reason in the error), with
///   [`ErrorPolicy::Skip`] each is recorded ([`failures`](Self::failures))
///   and the import goes on — the rows written so far stay in the same
///   transaction and are committed at the end.
pub struct DriverSink {
    conn: Arc<dyn Connection>,
    table: String,
    columns: Option<Vec<String>>,
    insert_prefix: String,
    upsert_suffix: String,
    rows_per_statement: usize,
    count_before: u64,
    in_transaction: bool,
    mode: ImportMode,
    key_columns: Vec<String>,
    conversions: Option<Vec<Conversion>>,
    policy: ErrorPolicy,
    failures: Vec<RowError>,
    failed: u64,
    rows_seen: u64,
}

impl DriverSink {
    pub fn new(conn: Arc<dyn Connection>, schema: Option<&str>, table: &str) -> Self {
        let table = qualified(&*conn, schema, table);
        Self {
            conn,
            table,
            columns: None,
            insert_prefix: String::new(),
            upsert_suffix: String::new(),
            rows_per_statement: 500,
            count_before: 0,
            in_transaction: false,
            mode: ImportMode::Append,
            key_columns: Vec::new(),
            conversions: None,
            policy: ErrorPolicy::Stop,
            failures: Vec::new(),
            failed: 0,
            rows_seen: 0,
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

    /// Key columns of [`ImportMode::Upsert`] (normally the primary key;
    /// they need a unique index on the target).
    pub fn with_key_columns(mut self, keys: Vec<String>) -> Self {
        self.key_columns = keys;
        self
    }

    /// One conversion per inserted column, applied before inserting.
    pub fn with_conversions(mut self, conversions: Vec<Conversion>) -> Self {
        self.conversions = Some(conversions);
        self
    }

    pub fn with_error_policy(mut self, policy: ErrorPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Rows skipped so far (at most [`MAX_KEPT_ERRORS`]), in row order.
    pub fn failures(&self) -> &[RowError] {
        &self.failures
    }

    /// How many rows were skipped (also beyond [`MAX_KEPT_ERRORS`]).
    pub fn failed_count(&self) -> u64 {
        self.failed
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

    fn width(&self) -> usize {
        self.columns.as_ref().map_or(0, Vec::len)
    }

    /// `INSERT … VALUES (…), (…)` for `rows` rows (plus the upsert clause).
    fn statement(&self, rows: usize) -> String {
        let width = self.width();
        let mut sql = self.insert_prefix.clone();
        let mut n = 0;
        for i in 0..rows {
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
        sql.push_str(&self.upsert_suffix);
        sql
    }

    fn upsert_clause(&self, names: &[String]) -> Result<String> {
        if self.key_columns.is_empty() {
            return Err(Error::Config(
                "an upsert needs key columns (the target has no primary key?)".into(),
            ));
        }
        for k in &self.key_columns {
            if !names.iter().any(|n| n == k) {
                return Err(Error::Config(format!(
                    "the upsert key column “{k}” is not among the imported columns"
                )));
            }
        }
        let q = |c: &String| self.conn.quote_ident(c);
        let others: Vec<&String> = names
            .iter()
            .filter(|n| !self.key_columns.contains(n))
            .collect();
        Ok(match self.conn.kind() {
            DriverKind::MySql => {
                let sets: Vec<String> = if others.is_empty() {
                    self.key_columns
                        .iter()
                        .map(|k| format!("{0} = {0}", q(k)))
                        .collect()
                } else {
                    others
                        .iter()
                        .map(|c| format!("{0} = VALUES({0})", q(c)))
                        .collect()
                };
                format!(" ON DUPLICATE KEY UPDATE {}", sets.join(", "))
            }
            _ => {
                let keys: Vec<String> = self.key_columns.iter().map(q).collect();
                if others.is_empty() {
                    format!(" ON CONFLICT ({}) DO NOTHING", keys.join(", "))
                } else {
                    let sets: Vec<String> = others
                        .iter()
                        .map(|c| format!("{0} = EXCLUDED.{0}", q(c)))
                        .collect();
                    format!(
                        " ON CONFLICT ({}) DO UPDATE SET {}",
                        keys.join(", "),
                        sets.join(", ")
                    )
                }
            }
        })
    }

    /// Record a rejected row; with [`ErrorPolicy::Stop`] it is the error.
    fn reject(&mut self, row: u64, reason: String) -> Result<()> {
        // One line (database errors carry DETAIL / HINT lines).
        let reason = reason
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        if self.policy == ErrorPolicy::Stop {
            return Err(Error::Config(format!("row {row}: {reason}")));
        }
        self.failed += 1;
        if self.failures.len() < MAX_KEPT_ERRORS {
            self.failures.push(RowError { row, reason });
        }
        Ok(())
    }

    /// Insert `rows` in statements of at most `rows_per_statement` rows.
    async fn insert_all(&mut self, rows: &[(u64, Row)]) -> Result<u64> {
        let per = self
            .rows_per_statement
            .min(self.max_params() / self.width().max(1))
            .max(1);
        let mut written = 0;
        for chunk in rows.chunks(per) {
            written += self.insert(chunk).await?;
        }
        Ok(written)
    }

    /// Run one INSERT for `rows`, isolated in a savepoint; on failure, retry
    /// row by row. Returns the rows written.
    async fn insert(&mut self, rows: &[(u64, Row)]) -> Result<u64> {
        let sql = self.statement(rows.len());
        let params: Vec<Value> = rows.iter().flat_map(|(_, r)| r.iter().cloned()).collect();
        self.exec("SAVEPOINT tabula_batch", &[]).await?;
        match self.exec(&sql, &params).await {
            Ok((_, affected)) => {
                self.exec("RELEASE SAVEPOINT tabula_batch", &[]).await?;
                Ok(if self.mode == ImportMode::Upsert {
                    rows.len() as u64
                } else {
                    affected.unwrap_or(rows.len() as u64)
                })
            }
            Err(Error::Cancelled) => Err(Error::Cancelled),
            Err(batch_error) => {
                self.exec("ROLLBACK TO SAVEPOINT tabula_batch", &[]).await?;
                self.exec("RELEASE SAVEPOINT tabula_batch", &[]).await?;
                if rows.len() == 1 {
                    self.reject(rows[0].0, batch_error.to_string())?;
                    return Ok(0);
                }
                let one = self.statement(1);
                let mut written = 0;
                for (n, row) in rows {
                    self.exec("SAVEPOINT tabula_row", &[]).await?;
                    match self.exec(&one, row).await {
                        Ok(_) => {
                            self.exec("RELEASE SAVEPOINT tabula_row", &[]).await?;
                            written += 1;
                        }
                        Err(Error::Cancelled) => return Err(Error::Cancelled),
                        Err(e) => {
                            self.exec("ROLLBACK TO SAVEPOINT tabula_row", &[]).await?;
                            self.exec("RELEASE SAVEPOINT tabula_row", &[]).await?;
                            self.reject(*n, e.to_string())?;
                        }
                    }
                }
                Ok(written)
            }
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
        if let Some(conv) = &self.conversions
            && conv.len() != names.len()
        {
            return Err(Error::Config(format!(
                "{} conversions for {} columns",
                conv.len(),
                names.len()
            )));
        }
        self.mode = mode;
        self.upsert_suffix = if mode == ImportMode::Upsert {
            self.upsert_clause(&names)?
        } else {
            String::new()
        };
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
        let width = self.width();
        let base = self.rows_seen;
        self.rows_seen += rows.len() as u64;
        let first_new = self.failures.len();
        let mut good: Vec<(u64, Row)> = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            let n = base + i as u64 + 1;
            if row.len() != width {
                return Err(Error::Config(format!(
                    "row {n} has {} values for {width} columns",
                    row.len()
                )));
            }
            let converted = match &self.conversions {
                None => Ok(row.clone()),
                Some(conv) => {
                    let names = self.columns.as_deref().unwrap_or_default();
                    row.iter()
                        .zip(conv)
                        .zip(names)
                        .map(|((v, c), name)| {
                            c.apply(v.clone())
                                .map_err(|e| format!("column {name}: {e}"))
                        })
                        .collect::<std::result::Result<Row, String>>()
                }
            };
            match converted {
                Ok(r) => good.push((n, r)),
                Err(reason) if self.policy == ErrorPolicy::Stop => {
                    // An earlier row the database rejects comes first.
                    self.insert_all(&good).await?;
                    return Err(self.reject(n, reason).unwrap_err());
                }
                Err(reason) => self.reject(n, reason)?,
            }
        }
        let written = self.insert_all(&good).await?;
        self.failures[first_new..].sort_by_key(|f| f.row);
        Ok(written)
    }

    async fn finish(&mut self, expected_rows: u64) -> Result<Option<u64>> {
        let after = self.count().await?;
        let added = after.saturating_sub(self.count_before);
        if self.mode == ImportMode::Upsert {
            // Updated rows add nothing: only an upper bound can be checked.
            if added > expected_rows {
                self.abort().await;
                return Err(mismatch(format!(
                    "{expected_rows} rows were upserted but {} gained {added}; rolled back",
                    self.table
                )));
            }
            self.exec("COMMIT", &[]).await?;
            self.in_transaction = false;
            return Ok(None);
        }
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
