use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;

use crate::{ConnectionConfig, DriverKind, Result, Value};

/// Entry point of a database backend: knows how to open connections.
#[async_trait]
pub trait Driver: Send + Sync {
    fn kind(&self) -> DriverKind;

    async fn connect(&self, config: &ConnectionConfig) -> Result<Arc<dyn Connection>>;
}

/// An open session with a database server.
///
/// Methods take `&self` so a connection can be shared (`Arc`) between the
/// editor, the explorer and background tasks.
#[async_trait]
pub trait Connection: Send + Sync {
    fn kind(&self) -> DriverKind;

    /// Human-readable server version, e.g. `PostgreSQL 17.2`.
    async fn server_version(&self) -> Result<String>;

    /// Cheap round-trip to check the connection is alive.
    async fn ping(&self) -> Result<()>;

    /// Whether the connection is known to be gone (the server closed it,
    /// e.g. after `idle_in_transaction_session_timeout`, or the tunnel
    /// dropped). Passive: sends nothing, so polling it does not reset the
    /// server's idle timers the way [`Connection::ping`] would. `false` when
    /// the driver cannot tell without a round-trip.
    fn is_closed(&self) -> bool {
        false
    }

    /// Run a single statement and stream its result.
    ///
    /// The stream yields [`QueryEvent::Columns`] first, then zero or more
    /// [`QueryEvent::Rows`] batches of at most `batch_size` rows, and finally
    /// [`QueryEvent::Done`]. Dropping the stream stops fetching.
    async fn execute(&self, sql: &str, batch_size: usize) -> Result<QueryStream>;

    /// Run a single statement with positional bind parameters (`$1..$n` for
    /// PostgreSQL, `?` for MySQL and SQLite).
    async fn execute_with_params(
        &self,
        sql: &str,
        params: &[Value],
        batch_size: usize,
    ) -> Result<QueryStream> {
        if params.is_empty() {
            return self.execute(sql, batch_size).await;
        }
        Err(crate::Error::Unsupported(
            "Parameterized execution is not supported by this driver".to_string(),
        ))
    }

    /// Handle that can cancel the statement currently running on this
    /// connection, from any task.
    fn cancel_handle(&self) -> Arc<dyn CancelHandle>;

    async fn list_schemas(&self) -> Result<Vec<String>>;

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>>;

    /// Every column of every table and view in `schema`, ordered by table
    /// then position (one round-trip, for the metadata cache).
    async fn list_columns(&self, schema: &str) -> Result<Vec<ColumnInfo>>;

    /// Foreign key relationships defined on tables in `schema`.
    async fn list_foreign_keys(&self, _schema: &str) -> Result<Vec<ForeignKeyInfo>> {
        Ok(Vec::new())
    }

    /// Schema that unqualified names resolve to (`current_schema()`,
    /// `DATABASE()`, `main`).
    async fn current_schema(&self) -> Result<Option<String>>;

    /// Other databases reachable on the same server with the same
    /// credentials, each needing its own connection (PostgreSQL). Empty
    /// where databases are schemas (MySQL) or there is one file (SQLite).
    async fn list_databases(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Database this connection is using, when the backend has that notion.
    async fn current_database(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Statement that opens an explicit transaction.
    fn begin_statement(&self) -> &'static str {
        "BEGIN"
    }

    /// Quote an identifier for use in SQL text (ANSI double quotes by default).
    fn quote_ident(&self, ident: &str) -> String {
        format!("\"{}\"", ident.replace('"', "\"\""))
    }
}

#[async_trait]
pub trait CancelHandle: Send + Sync {
    /// Ask the server to stop the running statement; the session survives.
    async fn cancel(&self) -> Result<()>;

    /// End the whole server session from a second connection (for when a
    /// cancel did not get through, or the client gave up on the socket), so
    /// no orphaned query keeps running and holding locks on the server.
    async fn terminate(&self) -> Result<()> {
        Err(crate::Error::Unsupported(
            "Ending the server session is not supported by this driver".to_string(),
        ))
    }
}

pub type QueryStream = BoxStream<'static, Result<QueryEvent>>;

pub type Row = Vec<Value>;

#[derive(Debug, Clone, PartialEq)]
pub enum QueryEvent {
    Columns(Vec<Column>),
    Rows(Vec<Row>),
    Done {
        /// Rows inserted/updated/deleted, or returned for a SELECT.
        rows_affected: Option<u64>,
        elapsed: Duration,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// Database type name, e.g. `int4`, `varchar`, `timestamptz`.
    pub type_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    pub schema: String,
    pub name: String,
    pub kind: TableKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyRef {
    pub target_schema: String,
    pub target_table: String,
    pub target_column: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyInfo {
    pub constraint_name: String,
    pub source_table: String,
    pub source_column: String,
    pub target_schema: String,
    pub target_table: String,
    pub target_column: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    pub table: String,
    pub name: String,
    /// Declared type, e.g. `character varying(40)`, `int unsigned`.
    pub type_name: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub foreign_key: Option<ForeignKeyRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableKind {
    Table,
    View,
    MaterializedView,
    ForeignTable,
    PartitionedTable,
}
