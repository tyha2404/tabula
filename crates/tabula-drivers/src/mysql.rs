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
/// Server error codes meaning "the statement was killed".
const ER_QUERY_INTERRUPTED: u16 = 1317;
const ER_QUERY_TIMEOUT: u16 = 3024;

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
        let connection_id = conn.id();
        Ok(Arc::new(MySqlConnection {
            conn: Arc::new(Mutex::new(conn)),
            opts,
            connection_id,
        }))
    }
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
        let conn = self.conn.clone().lock_owned().await;
        let sql = sql.to_owned();
        let (mut tx, rx) = mpsc::channel(2);
        tokio::spawn(async move {
            let mut conn = conn;
            let started = Instant::now();
            if let Err(e) = stream_query(&mut conn, &sql, batch_size.max(1), &mut tx, started).await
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
        let mut conn = self.conn.lock().await;
        let rows: Vec<(String, String, String, String, String)> = conn
            .exec(
                "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY
                 FROM information_schema.COLUMNS
                 WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME, ORDINAL_POSITION",
                (schema,),
            )
            .await
            .map_err(map_error)?;
        Ok(rows
            .into_iter()
            .map(|(table, name, type_name, nullable, key)| ColumnInfo {
                table,
                name,
                type_name,
                nullable: nullable.eq_ignore_ascii_case("YES"),
                primary_key: key == "PRI",
                foreign_key: None,
            })
            .collect())
    }

    async fn list_foreign_keys(&self, schema: &str) -> Result<Vec<tabula_core::ForeignKeyInfo>> {
        let mut conn = self.conn.lock().await;
        let rows: Vec<(String, String, String, String, String, String)> = conn
            .exec(
                "SELECT constraint_name, table_name, column_name,
                        referenced_table_schema, referenced_table_name, referenced_column_name
                 FROM information_schema.key_column_usage
                 WHERE table_schema = ?
                   AND referenced_table_name IS NOT NULL
                 ORDER BY table_name, ordinal_position",
                (schema,),
            )
            .await
            .map_err(map_error)?;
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
        let rows: Vec<(String, String)> = conn
            .exec(
                "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES
                 WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME",
                (schema,),
            )
            .await
            .map_err(map_error)?;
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

async fn stream_query(
    conn: &mut Conn,
    sql: &str,
    batch_size: usize,
    tx: &mut mpsc::Sender<Result<QueryEvent>>,
    started: Instant,
) -> Result<()> {
    let mut result = conn.query_iter(sql).await.map_err(map_error)?;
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

/// Decode a text-protocol value using its column metadata.
fn decode(value: Option<mysql_async::Value>, column: &mysql_async::Column) -> Value {
    use mysql_async::Value as My;
    let bytes = match value {
        None | Some(My::NULL) => return Value::Null,
        Some(My::Bytes(b)) => b,
        // Not produced by the text protocol, but handle them anyway.
        Some(My::Int(i)) => return Value::Int(i),
        Some(My::UInt(u)) => {
            return i64::try_from(u)
                .map(Value::Int)
                .unwrap_or(Value::Decimal(u.to_string()));
        }
        Some(My::Float(f)) => return Value::Float(f.into()),
        Some(My::Double(f)) => return Value::Float(f),
        Some(other) => return Value::Text(other.as_sql(true).trim_matches('\'').to_owned()),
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
}

fn connect_error(e: mysql_async::Error) -> Error {
    match e {
        mysql_async::Error::Server(s) => Error::Connect(format!("[{}] {}", s.code, s.message)),
        other => Error::Connect(other.to_string()),
    }
}

fn map_error(e: mysql_async::Error) -> Error {
    match e {
        mysql_async::Error::Server(s)
            if s.code == ER_QUERY_INTERRUPTED || s.code == ER_QUERY_TIMEOUT =>
        {
            Error::Cancelled
        }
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
