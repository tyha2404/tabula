//! PostgreSQL driver built on `tokio-postgres`.

mod values;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};
use tabula_core::{
    CancelHandle, Column, ColumnInfo, Connection, ConnectionConfig, Driver, DriverKind, Error,
    QueryError, QueryEvent, QueryStream, Result, Row, SslMode, TableInfo, TableKind, Value,
};
use tokio::task::JoinHandle;
use tokio_postgres::config::SslMode as PgSslMode;
use tokio_postgres::error::{ErrorPosition, SqlState};
use tokio_postgres::types::ToSql;
use tokio_postgres::{CancelToken, Client, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

use values::{PgParam, PgValue};

/// Rows are flushed to the UI at least this often while a query streams.
const FLUSH_INTERVAL: Duration = Duration::from_millis(50);

pub struct PostgresDriver;

#[async_trait]
impl Driver for PostgresDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Postgres
    }

    async fn connect(&self, config: &ConnectionConfig) -> Result<Arc<dyn Connection>> {
        config.validate()?;
        let pg_config = to_pg_config(config)?;
        let tls = match config.ssl_mode {
            SslMode::Disable => None,
            mode => Some(MakeRustlsConnect::new(crate::tls::client_config(
                mode,
                config.ssl_root_cert.as_deref(),
            )?)),
        };

        let (client, io_task) = match &tls {
            None => {
                let (client, connection) = pg_config.connect(NoTls).await.map_err(connect_error)?;
                (client, tokio::spawn(drive(connection)))
            }
            Some(tls) => {
                let (client, connection) = pg_config
                    .connect(tls.clone())
                    .await
                    .map_err(connect_error)?;
                (client, tokio::spawn(drive(connection)))
            }
        };

        // For ending the session from another connection if a cancel does
        // not get through.
        let backend_pid = match client.query_one("SELECT pg_backend_pid()", &[]).await {
            Ok(row) => row.try_get::<_, i32>(0).ok(),
            Err(e) => {
                tracing::warn!("reading pg_backend_pid: {e}");
                None
            }
        };
        Ok(Arc::new(PostgresConnection {
            client: Arc::new(client),
            tls,
            io_task,
            pg_config,
            backend_pid,
        }))
    }
}

/// Run the socket I/O of a connection until it closes.
async fn drive<S, T>(connection: tokio_postgres::Connection<S, T>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if let Err(e) = connection.await {
        tracing::warn!("postgres connection closed: {e}");
    }
}

fn to_pg_config(config: &ConnectionConfig) -> Result<tokio_postgres::Config> {
    let mut pg = tokio_postgres::Config::new();
    pg.host(if config.host.is_empty() {
        "localhost"
    } else {
        &config.host
    });
    // Through a tunnel: connect to the local end, verify TLS against `host`.
    if let Some(addr) = config.socket_override {
        pg.hostaddr(addr.ip());
        pg.port(addr.port());
    } else if let Some(port) = config.port_or_default() {
        pg.port(port);
    }
    if let Some(user) = &config.user {
        pg.user(user);
    }
    if let Some(password) = &config.password {
        pg.password(password);
    }
    if let Some(db) = &config.database {
        pg.dbname(db);
    }
    pg.application_name(config.option("application_name").unwrap_or("Tabula"));
    let timeout = config
        .option("connect_timeout")
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    pg.connect_timeout(Duration::from_secs(timeout));
    pg.ssl_mode(match config.ssl_mode {
        SslMode::Disable => PgSslMode::Disable,
        SslMode::Prefer => PgSslMode::Prefer,
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => PgSslMode::Require,
    });
    let options = session_options(config);
    if !options.is_empty() {
        pg.options(options);
    }
    // Notice a dead peer (dropped VPN, NAT timeout) within about a minute
    // instead of the OS default of two hours.
    pg.keepalives(true);
    pg.keepalives_idle(Duration::from_secs(30));
    pg.keepalives_interval(Duration::from_secs(10));
    pg.keepalives_retries(3);
    Ok(pg)
}

/// Startup `options` (`-c name=value …`): read-only mode and the session
/// timeouts.
fn session_options(config: &ConnectionConfig) -> String {
    let mut parts = Vec::new();
    if config.read_only {
        parts.push("-c default_transaction_read_only=on".to_owned());
    }
    let t = config.session_timeouts();
    let ms = |secs: u32| u64::from(secs) * 1000;
    if let Some(s) = t.statement_secs {
        parts.push(format!("-c statement_timeout={}", ms(s)));
    }
    if let Some(s) = t.lock_secs {
        parts.push(format!("-c lock_timeout={}", ms(s)));
    }
    if let Some(s) = t.idle_in_transaction_secs {
        parts.push(format!("-c idle_in_transaction_session_timeout={}", ms(s)));
    }
    parts.join(" ")
}

pub struct PostgresConnection {
    client: Arc<Client>,
    tls: Option<MakeRustlsConnect>,
    io_task: JoinHandle<()>,
    pg_config: tokio_postgres::Config,
    backend_pid: Option<i32>,
}

impl Drop for PostgresConnection {
    fn drop(&mut self) {
        self.io_task.abort();
    }
}

#[async_trait]
impl Connection for PostgresConnection {
    fn kind(&self) -> DriverKind {
        DriverKind::Postgres
    }

    async fn server_version(&self) -> Result<String> {
        let row = self
            .client
            .query_one("SELECT current_setting('server_version')", &[])
            .await
            .map_err(map_error)?;
        let version: String = row.get(0);
        Ok(format!("PostgreSQL {version}"))
    }

    fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    async fn ping(&self) -> Result<()> {
        self.client
            .simple_query("SELECT 1")
            .await
            .map(|_| ())
            .map_err(map_error)
    }

    async fn execute(&self, sql: &str, batch_size: usize) -> Result<QueryStream> {
        self.execute_with_params(sql, &[], batch_size).await
    }

    /// `$1..$n` parameters, typed by the server from their context (add a
    /// cast such as `$1::date` where the context does not tell).
    async fn execute_with_params(
        &self,
        sql: &str,
        params: &[Value],
        batch_size: usize,
    ) -> Result<QueryStream> {
        let client = self.client.clone();
        let sql = sql.to_owned();
        let params = params.to_vec();
        let (mut tx, rx) = mpsc::channel(2);

        tokio::spawn(async move {
            let started = Instant::now();
            if let Err(e) =
                stream_query(&client, &sql, &params, batch_size.max(1), &mut tx, started).await
            {
                let _ = tx.send(Err(e)).await;
            }
        });

        Ok(rx.boxed())
    }

    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(PostgresCancel {
            token: self.client.cancel_token(),
            tls: self.tls.clone(),
            pg_config: self.pg_config.clone(),
            backend_pid: self.backend_pid,
        })
    }

    async fn list_schemas(&self) -> Result<Vec<String>> {
        let rows = self
            .client
            .query(
                "SELECT nspname FROM pg_catalog.pg_namespace
                 WHERE nspname NOT LIKE 'pg\\_toast%' AND nspname NOT LIKE 'pg\\_temp\\_%'
                 ORDER BY nspname IN ('pg_catalog', 'information_schema'), nspname",
                &[],
            )
            .await
            .map_err(map_error)?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    async fn list_columns(&self, schema: &str) -> Result<Vec<ColumnInfo>> {
        let rows = self
            .client
            .query(
                "SELECT c.relname, a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod),
                        NOT a.attnotnull,
                        COALESCE(a.attnum = ANY (i.indkey::int2[]), false)
                 FROM pg_catalog.pg_attribute a
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 LEFT JOIN pg_catalog.pg_index i ON i.indrelid = c.oid AND i.indisprimary
                 WHERE n.nspname = $1
                   AND c.relkind IN ('r', 'v', 'm', 'f', 'p')
                   AND NOT c.relispartition
                   AND a.attnum > 0 AND NOT a.attisdropped
                 ORDER BY c.relname, a.attnum",
                &[&schema],
            )
            .await
            .map_err(map_error)?;
        let columns = rows
            .iter()
            .map(|r| ColumnInfo {
                table: r.get(0),
                name: r.get(1),
                type_name: r.get(2),
                nullable: r.get(3),
                primary_key: r.get(4),
                foreign_key: None,
            })
            .collect();
        Ok(crate::with_foreign_keys(self, schema, columns).await)
    }

    async fn list_foreign_keys(&self, schema: &str) -> Result<Vec<tabula_core::ForeignKeyInfo>> {
        let rows = self
            .client
            .query(
                "SELECT c.conname,
                        src_tbl.relname,
                        src_col.attname,
                        tgt_ns.nspname,
                        tgt_tbl.relname,
                        tgt_col.attname
                 FROM pg_constraint c
                 JOIN pg_class src_tbl ON src_tbl.oid = c.conrelid
                 JOIN pg_namespace src_ns ON src_ns.oid = src_tbl.relnamespace
                 JOIN pg_class tgt_tbl ON tgt_tbl.oid = c.confrelid
                 JOIN pg_namespace tgt_ns ON tgt_ns.oid = tgt_tbl.relnamespace
                 JOIN unnest(c.conkey, c.confkey) WITH ORDINALITY AS cols(src_attnum, tgt_attnum, ord) ON true
                 JOIN pg_attribute src_col ON src_col.attrelid = c.conrelid AND src_col.attnum = cols.src_attnum
                 JOIN pg_attribute tgt_col ON tgt_col.attrelid = c.confrelid AND tgt_col.attnum = cols.tgt_attnum
                 WHERE c.contype = 'f' AND src_ns.nspname = $1
                 ORDER BY src_tbl.relname, c.conname, cols.ord",
                &[&schema],
            )
            .await
            .map_err(map_error)?;
        Ok(rows
            .iter()
            .map(|r| tabula_core::ForeignKeyInfo {
                constraint_name: r.get(0),
                source_table: r.get(1),
                source_column: r.get(2),
                target_schema: r.get(3),
                target_table: r.get(4),
                target_column: r.get(5),
            })
            .collect())
    }

    async fn list_databases(&self) -> Result<Vec<String>> {
        let rows = self
            .client
            .query(
                "SELECT datname FROM pg_catalog.pg_database
                 WHERE datallowconn AND NOT datistemplate
                   AND has_database_privilege(datname, 'CONNECT')
                 ORDER BY datname",
                &[],
            )
            .await
            .map_err(map_error)?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    async fn current_database(&self) -> Result<Option<String>> {
        let row = self
            .client
            .query_one("SELECT current_database()", &[])
            .await
            .map_err(map_error)?;
        Ok(row.get(0))
    }

    async fn current_schema(&self) -> Result<Option<String>> {
        let row = self
            .client
            .query_one("SELECT current_schema()", &[])
            .await
            .map_err(map_error)?;
        Ok(row.get(0))
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>> {
        let rows = self
            .client
            .query(
                "SELECT c.relname, c.relkind::text
                 FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = $1
                   AND c.relkind IN ('r', 'v', 'm', 'f', 'p')
                   AND NOT c.relispartition
                 ORDER BY c.relname",
                &[&schema],
            )
            .await
            .map_err(map_error)?;

        Ok(rows
            .iter()
            .map(|r| {
                let relkind: String = r.get(1);
                TableInfo {
                    schema: schema.to_owned(),
                    name: r.get(0),
                    kind: match relkind.as_str() {
                        "v" => TableKind::View,
                        "m" => TableKind::MaterializedView,
                        "f" => TableKind::ForeignTable,
                        "p" => TableKind::PartitionedTable,
                        _ => TableKind::Table,
                    },
                }
            })
            .collect())
    }
}

/// Prepare `sql`, then stream its rows through `tx` in batches.
///
/// Returns early (without error) when the receiver is dropped.
async fn stream_query(
    client: &Client,
    sql: &str,
    params: &[Value],
    batch_size: usize,
    tx: &mut mpsc::Sender<Result<QueryEvent>>,
    started: Instant,
) -> Result<()> {
    let statement = client.prepare(sql).await.map_err(map_error)?;
    let columns = statement
        .columns()
        .iter()
        .map(|c| Column {
            name: c.name().to_owned(),
            type_name: c.type_().name().to_owned(),
        })
        .collect();
    if tx.send(Ok(QueryEvent::Columns(columns))).await.is_err() {
        return Ok(());
    }

    let expected = statement.params().len();
    if params.len() != expected {
        return Err(Error::Query(QueryError::new(format!(
            "the statement expects {expected} parameter(s) but {} were given",
            params.len()
        ))));
    }
    let bound: Vec<PgParam<'_>> = params.iter().map(PgParam).collect();
    let rows = client
        .query_raw(&statement, bound.iter().map(|p| p as &dyn ToSql))
        .await
        .map_err(map_error)?;
    let mut rows = std::pin::pin!(rows);

    let mut batch: Vec<Row> = Vec::with_capacity(batch_size);
    let mut last_flush = Instant::now();
    while let Some(row) = rows.next().await {
        let row = row.map_err(map_error)?;
        batch.push(
            (0..row.len())
                .map(|i| match row.try_get::<_, PgValue>(i) {
                    Ok(v) => v.0,
                    Err(_) => {
                        tabula_core::Value::Unsupported(row.columns()[i].type_().name().into())
                    }
                })
                .collect(),
        );

        if batch.len() >= batch_size || last_flush.elapsed() >= FLUSH_INTERVAL {
            let full = std::mem::replace(&mut batch, Vec::with_capacity(batch_size));
            if tx.send(Ok(QueryEvent::Rows(full))).await.is_err() {
                return Ok(());
            }
            last_flush = Instant::now();
        }
    }
    if !batch.is_empty() && tx.send(Ok(QueryEvent::Rows(batch))).await.is_err() {
        return Ok(());
    }

    let _ = tx
        .send(Ok(QueryEvent::Done {
            rows_affected: rows.rows_affected(),
            elapsed: started.elapsed(),
        }))
        .await;
    Ok(())
}

struct PostgresCancel {
    token: CancelToken,
    tls: Option<MakeRustlsConnect>,
    pg_config: tokio_postgres::Config,
    backend_pid: Option<i32>,
}

#[async_trait]
impl CancelHandle for PostgresCancel {
    async fn cancel(&self) -> Result<()> {
        let result = match &self.tls {
            None => self.token.cancel_query(NoTls).await,
            Some(tls) => self.token.cancel_query(tls.clone()).await,
        };
        result.map_err(connect_error)
    }

    async fn terminate(&self) -> Result<()> {
        let Some(pid) = self.backend_pid else {
            return Err(Error::Unsupported(
                "the session's server process id is unknown".into(),
            ));
        };
        let mut config = self.pg_config.clone();
        config.connect_timeout(Duration::from_secs(10));
        let client = match &self.tls {
            None => {
                let (client, conn) = config.connect(NoTls).await.map_err(connect_error)?;
                tokio::spawn(drive(conn));
                client
            }
            Some(tls) => {
                let (client, conn) = config.connect(tls.clone()).await.map_err(connect_error)?;
                tokio::spawn(drive(conn));
                client
            }
        };
        client
            .execute("SELECT pg_terminate_backend($1)", &[&pid])
            .await
            .map_err(map_error)?;
        Ok(())
    }
}

fn connect_error(e: tokio_postgres::Error) -> Error {
    if e.as_db_error().is_some() {
        // e.g. bad password or unknown database: the server explained why.
        return match map_error(e) {
            Error::Query(q) => Error::Connect(q.to_string()),
            other => other,
        };
    }
    Error::Connect(error_message(&e))
}

fn map_error(e: tokio_postgres::Error) -> Error {
    let Some(db) = e.as_db_error() else {
        return if e.is_closed() {
            Error::Connect("connection closed".into())
        } else {
            Error::Query(QueryError::new(error_message(&e)))
        };
    };
    // 57014 is also what statement_timeout raises: keep that message, so
    // the user learns a limit stopped the statement, not a cancel.
    if *db.code() == SqlState::QUERY_CANCELED && !db.message().contains("timeout") {
        return Error::Cancelled;
    }
    Error::Query(QueryError {
        message: db.message().to_owned(),
        code: Some(db.code().code().to_owned()),
        position: match db.position() {
            Some(ErrorPosition::Original(p)) => Some(*p),
            _ => None,
        },
        detail: db.detail().map(str::to_owned),
        hint: db.hint().map(str::to_owned),
    })
}

/// `tokio_postgres::Error`'s Display hides the cause; include it.
fn error_message(e: &tokio_postgres::Error) -> String {
    use std::error::Error as _;
    match e.source() {
        Some(source) => format!("{e}: {source}"),
        None => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::session_options;
    use tabula_core::{ConnectionConfig, DriverKind, Environment, OPT_STATEMENT_TIMEOUT};

    #[test]
    fn session_options_carry_timeouts() {
        let mut c = ConnectionConfig::new(DriverKind::Postgres);
        assert_eq!(session_options(&c), "");
        c.read_only = true;
        c.environment = Environment::Production;
        c.options.insert(OPT_STATEMENT_TIMEOUT.into(), "30".into());
        assert_eq!(
            session_options(&c),
            "-c default_transaction_read_only=on -c statement_timeout=30000 \
             -c lock_timeout=10000 -c idle_in_transaction_session_timeout=900000"
        );
    }
}
