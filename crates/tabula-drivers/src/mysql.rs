//! MySQL / MariaDB driver built on `mysql_async`.
//!
//! Queries use the text protocol, so every value arrives as bytes and is
//! decoded here according to the column type.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder, SslOpts};
use tabula_core::{
    CancelHandle, Column, ColumnInfo, Connection, ConnectionConfig, Driver, DriverKind, Error,
    QueryError, QueryEvent, QueryStream, Result, Row, SslMode, TableInfo, TableKind, Value,
};
use tokio::sync::Mutex;

const FLUSH_INTERVAL: Duration = Duration::from_millis(50);
/// `character_set` of binary columns (BLOB, BINARY, VARBINARY).
const BINARY_CHARSET: u16 = 63;
/// Server error code meaning "the statement was killed".
const ER_QUERY_INTERRUPTED: u16 = 1317;

const SYSTEM_SCHEMAS: [&str; 4] = ["information_schema", "mysql", "performance_schema", "sys"];

pub struct MySqlDriver;

#[async_trait]
impl Driver for MySqlDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::MySql
    }

    async fn connect(&self, config: &ConnectionConfig) -> Result<Arc<dyn Connection>> {
        config.validate()?;
        let timeout = Duration::from_secs(
            config
                .option("connect_timeout")
                .and_then(|s| s.parse().ok())
                .unwrap_or(10),
        );
        let (mut conn, opts) = match config.ssl_mode {
            SslMode::Prefer => {
                // MySQL clients have no "prefer": try TLS, fall back to plain.
                let tls_opts = to_opts(config, Some(ssl_opts(config)));
                match open(&tls_opts, timeout).await {
                    Ok(conn) => (conn, tls_opts),
                    Err(OpenError::MySql(mysql_async::Error::Driver(
                        mysql_async::DriverError::NoClientSslFlagFromServer,
                    ))) => {
                        let plain = to_opts(config, None);
                        (open(&plain, timeout).await?, plain)
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            SslMode::Disable => {
                let opts = to_opts(config, None);
                (open(&opts, timeout).await?, opts)
            }
            _ => {
                let opts = to_opts(config, Some(ssl_opts(config)));
                (open(&opts, timeout).await?, opts)
            }
        };

        if config.read_only {
            conn.query_drop("SET SESSION TRANSACTION READ ONLY")
                .await
                .map_err(map_error)?;
        }
        for sql in session_timeout_statements(config) {
            // MySQL and MariaDB name the statement limit differently; the
            // other one fails with "unknown variable", which is fine.
            if let Err(e) = conn.query_drop(&sql).await {
                tracing::debug!("{sql}: {e}");
            }
        }
        let connection_id = conn.id();
        Ok(Arc::new(MySqlConnection {
            conn: Arc::new(Mutex::new(conn)),
            opts,
            connection_id,
        }))
    }
}

/// `SET SESSION` statements for the connection's timeouts. The lock limit
/// covers both row locks (`innodb_lock_wait_timeout`) and metadata locks
/// (`lock_wait_timeout`, what an `ALTER TABLE` waits on). MySQL has no
/// idle-in-transaction limit; the app warns about open transactions instead.
fn session_timeout_statements(config: &ConnectionConfig) -> Vec<String> {
    let t = config.session_timeouts();
    let mut out = Vec::new();
    if let Some(s) = t.lock_secs {
        out.push(format!(
            "SET SESSION innodb_lock_wait_timeout = {s}, lock_wait_timeout = {s}"
        ));
    }
    if let Some(s) = t.statement_secs {
        // MySQL: SELECT only, in ms. MariaDB: every statement, in seconds.
        out.push(format!(
            "SET SESSION max_execution_time = {}",
            u64::from(s) * 1000
        ));
        out.push(format!("SET SESSION max_statement_time = {s}"));
    }
    out
}

fn ssl_opts(config: &ConnectionConfig) -> SslOpts {
    let mut ssl = SslOpts::default();
    if config.socket_override.is_some() {
        // Through a tunnel the socket is local; the certificate names `host`.
        ssl = ssl.with_danger_tls_hostname_override(Some(config.host.clone()));
    }
    if let Some(ca) = &config.ssl_root_cert {
        ssl = ssl.with_root_certs(vec![ca.clone().into()]);
    }
    match config.ssl_mode {
        SslMode::VerifyFull => ssl,
        SslMode::VerifyCa => ssl.with_danger_skip_domain_validation(true),
        _ => ssl.with_danger_accept_invalid_certs(true),
    }
}

enum OpenError {
    Timeout,
    MySql(mysql_async::Error),
}

impl From<OpenError> for Error {
    fn from(e: OpenError) -> Self {
        match e {
            OpenError::Timeout => Error::Connect("connection timed out".into()),
            OpenError::MySql(e) => connect_error(e),
        }
    }
}

/// `mysql_async` has no connect timeout of its own.
async fn open(opts: &Opts, timeout: Duration) -> std::result::Result<Conn, OpenError> {
    match tokio::time::timeout(timeout, Conn::new(opts.clone())).await {
        Ok(Ok(conn)) => Ok(conn),
        Ok(Err(e)) => Err(OpenError::MySql(e)),
        Err(_) => Err(OpenError::Timeout),
    }
}

fn to_opts(config: &ConnectionConfig, ssl: Option<SslOpts>) -> Opts {
    let (host, port) = match config.socket_override {
        Some(addr) => (addr.ip().to_string(), addr.port()),
        None => (
            config.host.clone(),
            config.port_or_default().unwrap_or(3306),
        ),
    };
    OptsBuilder::default()
        .ip_or_hostname(host)
        .tcp_port(port)
        .user(config.user.clone())
        .pass(config.password.clone())
        .db_name(config.database.clone())
        .prefer_socket(false)
        .stmt_cache_size(0)
        .conn_ttl(None)
        .wait_timeout(None)
        .ssl_opts(ssl)
        // Report rows *matched* by UPDATE (like JDBC), so a grid save can
        // tell "no row matched" from "the row already held these values".
        .client_found_rows(true)
        // Notice a dead peer within about a minute, not two hours.
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .into()
}

pub struct MySqlConnection {
    conn: Arc<Mutex<Conn>>,
    opts: Opts,
    connection_id: u32,
}

#[async_trait]
impl Connection for MySqlConnection {
    fn kind(&self) -> DriverKind {
        DriverKind::MySql
    }

    async fn server_version(&self) -> Result<String> {
        let mut conn = self.conn.lock().await;
        let version: Option<String> = conn
            .query_first("SELECT VERSION()")
            .await
            .map_err(map_error)?;
        let version = version.unwrap_or_default();
        Ok(if version.to_ascii_lowercase().contains("mariadb") {
            format!("MariaDB {}", version.split('-').next().unwrap_or(&version))
        } else {
            format!("MySQL {version}")
        })
    }

    async fn ping(&self) -> Result<()> {
        self.conn.lock().await.ping().await.map_err(map_error)
    }

    async fn execute(&self, sql: &str, batch_size: usize) -> Result<QueryStream> {
        self.execute_with_params(sql, &[], batch_size).await
    }

    /// `?` placeholders, bound through a server-side prepared statement
    /// (binary protocol). Without parameters the statement runs as plain
    /// text, so statements that cannot be prepared still work.
    async fn execute_with_params(
        &self,
        sql: &str,
        params: &[Value],
        batch_size: usize,
    ) -> Result<QueryStream> {
        let bound = params
            .iter()
            .map(to_mysql_value)
            .collect::<Result<Vec<_>>>()?;
        let conn = self.conn.clone().lock_owned().await;
        let sql = sql.to_owned();
        let (mut tx, rx) = mpsc::channel(2);
        tokio::spawn(async move {
            let mut conn = conn;
            let started = Instant::now();
            if let Err(e) =
                stream_query(&mut conn, &sql, bound, batch_size.max(1), &mut tx, started).await
            {
                let _ = tx.send(Err(e)).await;
            }
        });
        Ok(rx.boxed())
    }

    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(MySqlCancel {
            opts: self.opts.clone(),
            connection_id: self.connection_id,
        })
    }

    async fn list_schemas(&self) -> Result<Vec<String>> {
        let mut conn = self.conn.lock().await;
        let mut names: Vec<String> = conn
            .query("SELECT SCHEMA_NAME FROM information_schema.SCHEMATA ORDER BY SCHEMA_NAME")
            .await
            .map_err(map_error)?;
        names.sort_by_key(|n| SYSTEM_SCHEMAS.contains(&n.to_ascii_lowercase().as_str()));
        Ok(names)
    }

    async fn list_columns(&self, schema: &str) -> Result<Vec<ColumnInfo>> {
        let rows: Vec<(String, String, String, String, String)> = {
            let mut conn = self.conn.lock().await;
            exec_closing(
                &mut conn,
                "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY
                 FROM information_schema.COLUMNS
                 WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME, ORDINAL_POSITION",
                (schema,),
            )
            .await?
        };
        let columns = rows
            .into_iter()
            .map(|(table, name, type_name, nullable, key)| ColumnInfo {
                table,
                name,
                type_name,
                nullable: nullable.eq_ignore_ascii_case("YES"),
                primary_key: key == "PRI",
                foreign_key: None,
            })
            .collect();
        Ok(crate::with_foreign_keys(self, schema, columns).await)
    }

    async fn list_foreign_keys(&self, schema: &str) -> Result<Vec<tabula_core::ForeignKeyInfo>> {
        let mut conn = self.conn.lock().await;
        let rows: Vec<(String, String, String, String, String, String)> = exec_closing(
            &mut conn,
            "SELECT constraint_name, table_name, column_name,
                    referenced_table_schema, referenced_table_name, referenced_column_name
             FROM information_schema.key_column_usage
             WHERE table_schema = ?
               AND referenced_table_name IS NOT NULL
             ORDER BY table_name, constraint_name, ordinal_position",
            (schema,),
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    constraint_name,
                    source_table,
                    source_column,
                    target_schema,
                    target_table,
                    target_column,
                )| tabula_core::ForeignKeyInfo {
                    constraint_name,
                    source_table,
                    source_column,
                    target_schema,
                    target_table,
                    target_column,
                },
            )
            .collect())
    }

    async fn current_database(&self) -> Result<Option<String>> {
        self.current_schema().await
    }

    async fn current_schema(&self) -> Result<Option<String>> {
        let mut conn = self.conn.lock().await;
        let db: Option<Option<String>> = conn
            .query_first("SELECT DATABASE()")
            .await
            .map_err(map_error)?;
        Ok(db.flatten())
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>> {
        let mut conn = self.conn.lock().await;
        let rows: Vec<(String, String)> = exec_closing(
            &mut conn,
            "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES
             WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME",
            (schema,),
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|(name, kind)| TableInfo {
                schema: schema.to_owned(),
                name,
                kind: if kind.contains("VIEW") {
                    TableKind::View
                } else {
                    TableKind::Table
                },
            })
            .collect())
    }

    fn quote_ident(&self, ident: &str) -> String {
        format!("`{}`", ident.replace('`', "``"))
    }

    fn begin_statement(&self) -> &'static str {
        "START TRANSACTION"
    }
}

/// A bind parameter for the binary protocol. Exact decimals and text travel
/// as strings; the server converts them to the column type.
fn to_mysql_value(v: &Value) -> Result<mysql_async::Value> {
    use mysql_async::Value as My;
    Ok(match v {
        Value::Null => My::NULL,
        Value::Bool(b) => My::Int(i64::from(*b)),
        Value::Int(i) => My::Int(*i),
        Value::Float(f) => My::Double(*f),
        Value::Decimal(s) | Value::Text(s) | Value::Json(s) => My::Bytes(s.clone().into_bytes()),
        Value::Bytes(b) => My::Bytes(b.clone()),
        Value::Unsupported(ty) => {
            return Err(Error::Query(QueryError::new(format!(
                "cannot bind a value of unsupported type {ty}"
            ))));
        }
    })
}

async fn stream_query(
    conn: &mut Conn,
    sql: &str,
    params: Vec<mysql_async::Value>,
    batch_size: usize,
    tx: &mut mpsc::Sender<Result<QueryEvent>>,
    started: Instant,
) -> Result<()> {
    if params.is_empty() {
        let result = conn.query_iter(sql).await.map_err(map_error)?;
        return stream_result(result, batch_size, tx, started).await;
    }
    // Prepare explicitly: mysql_async drops the whole connection when it
    // detects a parameter count mismatch itself, and with the statement
    // cache disabled it never closes statements prepared from a `&str`.
    let stmt = conn.prep(sql).await.map_err(map_error)?;
    let outcome = if usize::from(stmt.num_params()) != params.len() {
        Err(Error::Query(QueryError::new(format!(
            "the statement expects {} parameter(s) but {} were given",
            stmt.num_params(),
            params.len()
        ))))
    } else {
        match conn
            .exec_iter(&stmt, mysql_async::Params::Positional(params))
            .await
        {
            Ok(result) => stream_result(result, batch_size, tx, started).await,
            Err(e) => Err(map_error(e)),
        }
    };
    if let Err(e) = conn.close(stmt).await {
        tracing::debug!("cannot close prepared statement: {e}");
    }
    outcome
}

/// Run a prepared metadata query and close the statement afterwards (the
/// statement cache is disabled, so `exec` with a `&str` would leak it on the
/// server until the session ends).
async fn exec_closing<T, P>(conn: &mut Conn, sql: &str, params: P) -> Result<Vec<T>>
where
    T: mysql_async::prelude::FromRow + Send + 'static,
    P: Into<mysql_async::Params> + Send,
{
    let stmt = conn.prep(sql).await.map_err(map_error)?;
    let rows = conn.exec(&stmt, params).await.map_err(map_error);
    if let Err(e) = conn.close(stmt).await {
        tracing::debug!("cannot close prepared statement: {e}");
    }
    rows
}

async fn stream_result<P: mysql_async::prelude::Protocol>(
    mut result: mysql_async::QueryResult<'_, '_, P>,
    batch_size: usize,
    tx: &mut mpsc::Sender<Result<QueryEvent>>,
    started: Instant,
) -> Result<()> {
    let columns: Vec<mysql_async::Column> = result.columns_ref().to_vec();
    let event = QueryEvent::Columns(
        columns
            .iter()
            .map(|c| Column {
                name: c.name_str().into_owned(),
                type_name: type_name(c),
            })
            .collect(),
    );

    let mut receiver_alive = tx.send(Ok(event)).await.is_ok();
    let mut batch: Vec<Row> = Vec::with_capacity(batch_size);
    let mut total: u64 = 0;
    let mut last_flush = Instant::now();
    while receiver_alive {
        let Some(row) = result.next().await.map_err(map_error)? else {
            break;
        };
        total += 1;
        batch.push(
            row.unwrap_raw()
                .into_iter()
                .zip(&columns)
                .map(|(v, c)| decode(v, c))
                .collect(),
        );
        if batch.len() >= batch_size || last_flush.elapsed() >= FLUSH_INTERVAL {
            let full = std::mem::replace(&mut batch, Vec::with_capacity(batch_size));
            receiver_alive = tx.send(Ok(QueryEvent::Rows(full))).await.is_ok();
            last_flush = Instant::now();
        }
    }
    // `affected_rows` is not the row count for a SELECT, so count ourselves.
    let rows_affected = if columns.is_empty() {
        result.affected_rows()
    } else {
        total
    };
    // Read any remaining rows / result sets so the connection stays usable.
    result.drop_result().await.map_err(map_error)?;

    if receiver_alive {
        if !batch.is_empty() {
            let _ = tx.send(Ok(QueryEvent::Rows(batch))).await;
        }
        let _ = tx
            .send(Ok(QueryEvent::Done {
                rows_affected: Some(rows_affected),
                elapsed: started.elapsed(),
            }))
            .await;
    }
    Ok(())
}

/// Fractional seconds as the text protocol prints them: `decimals` digits.
fn fraction(micros: u32, decimals: u8) -> String {
    let digits = usize::from(decimals.min(6));
    if digits == 0 {
        return String::new();
    }
    let mut s = format!(".{micros:06}");
    s.truncate(1 + digits);
    s
}

/// Decode a value using its column metadata. The text protocol sends every
/// value as bytes; the binary protocol (prepared statements) sends typed
/// numbers and dates, formatted here the way the text protocol would.
fn decode(value: Option<mysql_async::Value>, column: &mysql_async::Column) -> Value {
    use mysql_async::Value as My;
    let bytes = match value {
        None | Some(My::NULL) => return Value::Null,
        Some(My::Bytes(b)) => b,
        Some(My::Int(i)) => return Value::Int(i),
        Some(My::UInt(u)) => {
            return i64::try_from(u)
                .map(Value::Int)
                .unwrap_or(Value::Decimal(u.to_string()));
        }
        // Shortest decimal form of the f32, not its widened binary value
        // (`FLOAT` 1.1 is 1.1, not 1.100000023841858).
        Some(My::Float(f)) => {
            return Value::Float(f.to_string().parse().unwrap_or(f64::from(f)));
        }
        Some(My::Double(f)) => return Value::Float(f),
        Some(My::Date(y, mo, d, h, mi, s, us)) => {
            return Value::Text(match column.column_type() {
                ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE => {
                    format!("{y:04}-{mo:02}-{d:02}")
                }
                _ => format!(
                    "{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}{}",
                    fraction(us, column.decimals())
                ),
            });
        }
        Some(My::Time(negative, days, h, mi, s, us)) => {
            let hours = u64::from(days) * 24 + u64::from(h);
            return Value::Text(format!(
                "{}{hours:02}:{mi:02}:{s:02}{}",
                if negative { "-" } else { "" },
                fraction(us, column.decimals())
            ));
        }
    };

    let text = || String::from_utf8_lossy(&bytes).into_owned();
    match column.column_type() {
        ColumnType::MYSQL_TYPE_TINY
        | ColumnType::MYSQL_TYPE_SHORT
        | ColumnType::MYSQL_TYPE_LONG
        | ColumnType::MYSQL_TYPE_INT24
        | ColumnType::MYSQL_TYPE_LONGLONG
        | ColumnType::MYSQL_TYPE_YEAR => {
            let s = text();
            s.parse::<i64>()
                .map(Value::Int)
                .unwrap_or(Value::Decimal(s))
        }
        ColumnType::MYSQL_TYPE_FLOAT | ColumnType::MYSQL_TYPE_DOUBLE => {
            let s = text();
            s.parse::<f64>().map(Value::Float).unwrap_or(Value::Text(s))
        }
        ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => {
            Value::Decimal(text())
        }
        ColumnType::MYSQL_TYPE_JSON => Value::Json(text()),
        ColumnType::MYSQL_TYPE_BIT | ColumnType::MYSQL_TYPE_GEOMETRY => Value::Bytes(bytes),
        ColumnType::MYSQL_TYPE_TINY_BLOB
        | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
        | ColumnType::MYSQL_TYPE_LONG_BLOB
        | ColumnType::MYSQL_TYPE_BLOB
        | ColumnType::MYSQL_TYPE_VAR_STRING
        | ColumnType::MYSQL_TYPE_STRING
        | ColumnType::MYSQL_TYPE_VARCHAR
            if column.character_set() == BINARY_CHARSET =>
        {
            Value::Bytes(bytes)
        }
        _ => Value::Text(text()),
    }
}

/// Approximate SQL type name of a result column.
fn type_name(c: &mysql_async::Column) -> String {
    let binary = c.character_set() == BINARY_CHARSET;
    let base = match c.column_type() {
        ColumnType::MYSQL_TYPE_TINY => "tinyint",
        ColumnType::MYSQL_TYPE_SHORT => "smallint",
        ColumnType::MYSQL_TYPE_INT24 => "mediumint",
        ColumnType::MYSQL_TYPE_LONG => "int",
        ColumnType::MYSQL_TYPE_LONGLONG => "bigint",
        ColumnType::MYSQL_TYPE_FLOAT => "float",
        ColumnType::MYSQL_TYPE_DOUBLE => "double",
        ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => "decimal",
        ColumnType::MYSQL_TYPE_YEAR => "year",
        ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE => "date",
        ColumnType::MYSQL_TYPE_TIME | ColumnType::MYSQL_TYPE_TIME2 => "time",
        ColumnType::MYSQL_TYPE_DATETIME | ColumnType::MYSQL_TYPE_DATETIME2 => "datetime",
        ColumnType::MYSQL_TYPE_TIMESTAMP | ColumnType::MYSQL_TYPE_TIMESTAMP2 => "timestamp",
        ColumnType::MYSQL_TYPE_JSON => "json",
        ColumnType::MYSQL_TYPE_BIT => "bit",
        ColumnType::MYSQL_TYPE_GEOMETRY => "geometry",
        ColumnType::MYSQL_TYPE_ENUM => "enum",
        ColumnType::MYSQL_TYPE_SET => "set",
        ColumnType::MYSQL_TYPE_VAR_STRING | ColumnType::MYSQL_TYPE_VARCHAR => {
            if binary {
                "varbinary"
            } else {
                "varchar"
            }
        }
        ColumnType::MYSQL_TYPE_STRING => {
            if binary {
                "binary"
            } else {
                "char"
            }
        }
        ColumnType::MYSQL_TYPE_TINY_BLOB
        | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
        | ColumnType::MYSQL_TYPE_LONG_BLOB
        | ColumnType::MYSQL_TYPE_BLOB => {
            if binary {
                "blob"
            } else {
                "text"
            }
        }
        ColumnType::MYSQL_TYPE_NULL => "null",
        _ => "unknown",
    };
    let unsigned = c.flags().contains(ColumnFlags::UNSIGNED_FLAG)
        && matches!(
            c.column_type(),
            ColumnType::MYSQL_TYPE_TINY
                | ColumnType::MYSQL_TYPE_SHORT
                | ColumnType::MYSQL_TYPE_INT24
                | ColumnType::MYSQL_TYPE_LONG
                | ColumnType::MYSQL_TYPE_LONGLONG
        );
    if unsigned {
        format!("{base} unsigned")
    } else {
        base.to_owned()
    }
}

/// Cancels by issuing `KILL QUERY` from a second, short-lived connection.
struct MySqlCancel {
    opts: Opts,
    connection_id: u32,
}

#[async_trait]
impl CancelHandle for MySqlCancel {
    async fn cancel(&self) -> Result<()> {
        let mut conn = open(&self.opts, Duration::from_secs(10)).await?;
        conn.query_drop(format!("KILL QUERY {}", self.connection_id))
            .await
            .map_err(map_error)?;
        let _ = conn.disconnect().await;
        Ok(())
    }

    async fn terminate(&self) -> Result<()> {
        let mut conn = open(&self.opts, Duration::from_secs(10)).await?;
        conn.query_drop(format!("KILL {}", self.connection_id))
            .await
            .map_err(map_error)?;
        let _ = conn.disconnect().await;
        Ok(())
    }
}

fn connect_error(e: mysql_async::Error) -> Error {
    match e {
        mysql_async::Error::Server(s) => Error::Connect(format!("[{}] {}", s.code, s.message)),
        other => Error::Connect(other.to_string()),
    }
}

fn map_error(e: mysql_async::Error) -> Error {
    match e {
        mysql_async::Error::Server(s) if s.code == ER_QUERY_INTERRUPTED => Error::Cancelled,
        mysql_async::Error::Server(s) => Error::Query(QueryError {
            message: s.message,
            code: Some(s.code.to_string()),
            position: None,
            detail: (!s.state.is_empty()).then(|| format!("SQLSTATE {}", s.state)),
            hint: None,
        }),
        mysql_async::Error::Io(e) => Error::Connect(e.to_string()),
        other => Error::Query(QueryError::new(other.to_string())),
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::session_timeout_statements;
    use tabula_core::{ConnectionConfig, DriverKind, Environment, OPT_LOCK_TIMEOUT};

    #[test]
    fn production_gets_a_lock_timeout() {
        let mut c = ConnectionConfig::new(DriverKind::MySql);
        assert!(session_timeout_statements(&c).is_empty());
        c.environment = Environment::Production;
        assert_eq!(
            session_timeout_statements(&c),
            ["SET SESSION innodb_lock_wait_timeout = 10, lock_wait_timeout = 10"]
        );
        c.options.insert(OPT_LOCK_TIMEOUT.into(), "3".into());
        assert_eq!(
            session_timeout_statements(&c)[0],
            "SET SESSION innodb_lock_wait_timeout = 3, lock_wait_timeout = 3"
        );
    }
}
