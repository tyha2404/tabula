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

    /// Columns of `schema` without foreign key references.
    async fn list_columns_only(&self, schema: &str) -> Result<Vec<ColumnInfo>> {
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
        let columns = self.list_columns_only(schema).await?;
        Ok(crate::with_foreign_keys(self, schema, columns).await)
    }

    /// Foreign keys of the tables in `schema` (`main`, `temp` or an attached
    /// database). SQLite does not report constraint names, so they are read
    /// from the `CREATE TABLE` text; unnamed constraints get
    /// `fk_<table>_<id>`. `REFERENCES parent` without columns targets the
    /// primary key of `parent`.
    async fn list_foreign_keys(&self, schema: &str) -> Result<Vec<tabula_core::ForeignKeyInfo>> {
        let schema = schema.to_owned();
        self.with_conn(move |c| sqlite_foreign_keys(c, &schema))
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

fn sqlite_foreign_keys(
    c: &rusqlite::Connection,
    schema: &str,
) -> Result<Vec<tabula_core::ForeignKeyInfo>> {
    struct Group {
        table: String,
        id: i64,
        target: String,
        from: Vec<String>,
        to: Vec<Option<String>>,
    }
    let mut stmt = c
        .prepare(
            "SELECT t.name, fk.\"id\", fk.\"table\", fk.\"from\", fk.\"to\"
             FROM pragma_table_list t
             JOIN pragma_foreign_key_list(t.name, t.schema) fk
             WHERE t.schema = ?1 AND t.type = 'table'
             ORDER BY t.name, fk.\"id\", fk.\"seq\"",
        )
        .map_err(map_error)?;
    let rows = stmt
        .query_map([schema], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(map_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_error)?;

    let mut groups: Vec<Group> = Vec::new();
    for (table, id, target, from, to) in rows {
        match groups.last_mut() {
            Some(g) if g.table == table && g.id == id => {
                g.from.push(from);
                g.to.push(to);
            }
            _ => groups.push(Group {
                table,
                id,
                target,
                from: vec![from],
                to: vec![to],
            }),
        }
    }

    let schema_q = format!("\"{}\"", schema.replace('"', "\"\""));
    let mut declared: std::collections::HashMap<String, Vec<DeclaredFk>> = Default::default();
    let mut out = Vec::new();
    for g in groups {
        if !declared.contains_key(&g.table) {
            let sql: Option<String> = c
                .query_row(
                    &format!(
                        "SELECT sql FROM {schema_q}.sqlite_master WHERE type = 'table' AND name = ?1"
                    ),
                    [&g.table],
                    |r| r.get(0),
                )
                .unwrap_or(None);
            declared.insert(
                g.table.clone(),
                sql.as_deref()
                    .map(declared_foreign_keys)
                    .unwrap_or_default(),
            );
        }
        let name = declared.get_mut(&g.table).and_then(|list| {
            let ix = list.iter().position(|d| {
                d.target.eq_ignore_ascii_case(&g.target)
                    && d.columns.len() == g.from.len()
                    && d.columns
                        .iter()
                        .zip(&g.from)
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
            })?;
            list.remove(ix).name
        });
        let constraint_name = name.unwrap_or_else(|| format!("fk_{}_{}", g.table, g.id));

        // `REFERENCES parent` alone: the primary key of parent, in key order.
        let implicit = if g.to.iter().any(Option::is_none) {
            let mut pk = c
                .prepare("SELECT name FROM pragma_table_info(?1, ?2) WHERE pk > 0 ORDER BY pk")
                .map_err(map_error)?;
            pk.query_map([&g.target, schema], |r| r.get::<_, String>(0))
                .map_err(map_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_error)?
        } else {
            Vec::new()
        };
        for (i, (from, to)) in g.from.into_iter().zip(g.to).enumerate() {
            out.push(tabula_core::ForeignKeyInfo {
                constraint_name: constraint_name.clone(),
                source_table: g.table.clone(),
                source_column: from,
                target_schema: schema.to_owned(),
                target_table: g.target.clone(),
                target_column: to.or_else(|| implicit.get(i).cloned()).unwrap_or_default(),
            });
        }
    }
    Ok(out)
}

/// A foreign key as written in a `CREATE TABLE` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeclaredFk {
    name: Option<String>,
    columns: Vec<String>,
    target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    /// Identifier or keyword, unquoted; `quoted` ones are never keywords.
    Word {
        text: String,
        quoted: bool,
    },
    Str,
    Punct(char),
}

fn tokenize(sql: &str) -> Vec<Tok> {
    let chars: Vec<char> = sql.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    let quoted_until = |i: &mut usize, close: char| -> String {
        let mut s = String::new();
        *i += 1;
        while *i < chars.len() {
            if chars[*i] == close {
                // A doubled closing quote is an escaped quote (not for `[`).
                if close != ']' && chars.get(*i + 1) == Some(&close) {
                    s.push(close);
                    *i += 2;
                    continue;
                }
                *i += 1;
                return s;
            }
            s.push(chars[*i]);
            *i += 1;
        }
        s
    };
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if ch == '\'' {
            quoted_until(&mut i, '\'');
            toks.push(Tok::Str);
        } else if ch == '"' || ch == '`' || ch == '[' {
            let close = if ch == '[' { ']' } else { ch };
            let text = quoted_until(&mut i, close);
            toks.push(Tok::Word { text, quoted: true });
        } else if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || matches!(chars[i], '_' | '$')) {
                i += 1;
            }
            toks.push(Tok::Word {
                text: chars[start..i].iter().collect(),
                quoted: false,
            });
        } else {
            toks.push(Tok::Punct(ch));
            i += 1;
        }
    }
    toks
}

/// Foreign keys declared in a `CREATE TABLE` statement, in order, with their
/// `CONSTRAINT` names when given (column-level and table-level).
fn declared_foreign_keys(create_sql: &str) -> Vec<DeclaredFk> {
    let toks = tokenize(create_sql);
    let is_kw = |t: Option<&Tok>, kw: &str| matches!(t, Some(Tok::Word { text, quoted: false }) if text.eq_ignore_ascii_case(kw));
    let word = |t: Option<&Tok>| match t {
        Some(Tok::Word { text, .. }) => Some(text.clone()),
        _ => None,
    };

    // Split the outer parenthesized list into items at top-level commas.
    let Some(open) = toks.iter().position(|t| *t == Tok::Punct('(')) else {
        return Vec::new();
    };
    let mut items: Vec<&[Tok]> = Vec::new();
    let (mut depth, mut start) = (0usize, open + 1);
    for (i, t) in toks.iter().enumerate().skip(open + 1) {
        match t {
            Tok::Punct('(') => depth += 1,
            Tok::Punct(')') if depth == 0 => {
                items.push(&toks[start..i]);
                break;
            }
            Tok::Punct(')') => depth -= 1,
            Tok::Punct(',') if depth == 0 => {
                items.push(&toks[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    for item in items {
        let (name, rest) = if is_kw(item.first(), "CONSTRAINT") {
            (word(item.get(1)), item.get(2..).unwrap_or_default())
        } else {
            (None, item)
        };
        if is_kw(rest.first(), "FOREIGN") && is_kw(rest.get(1), "KEY") {
            let mut columns = Vec::new();
            let mut i = 2;
            if rest.get(i) == Some(&Tok::Punct('(')) {
                i += 1;
                while let Some(t) = rest.get(i) {
                    i += 1;
                    match t {
                        Tok::Punct(')') => break,
                        Tok::Word { text, .. } => columns.push(text.clone()),
                        _ => {}
                    }
                }
            }
            if is_kw(rest.get(i), "REFERENCES")
                && let Some(target) = word(rest.get(i + 1))
            {
                out.push(DeclaredFk {
                    name,
                    columns,
                    target,
                });
            }
            continue;
        }
        if name.is_some()
            || ["PRIMARY", "UNIQUE", "CHECK"]
                .iter()
                .any(|kw| is_kw(rest.first(), kw))
        {
            continue; // other table constraint
        }
        // Column definition: `name type ... [CONSTRAINT n] REFERENCES t ...`.
        let Some(column) = word(item.first()) else {
            continue;
        };
        let mut i = 1;
        while i < item.len() {
            if is_kw(item.get(i), "CONSTRAINT") && is_kw(item.get(i + 2), "REFERENCES") {
                if let Some(target) = word(item.get(i + 3)) {
                    out.push(DeclaredFk {
                        name: word(item.get(i + 1)),
                        columns: vec![column.clone()],
                        target,
                    });
                }
                i += 4;
            } else if is_kw(item.get(i), "REFERENCES") {
                if let Some(target) = word(item.get(i + 1)) {
                    out.push(DeclaredFk {
                        name: None,
                        columns: vec![column.clone()],
                        target,
                    });
                }
                i += 2;
            } else {
                i += 1;
            }
        }
    }
    out
}

/// A bind parameter. Exact decimals and JSON are bound as text (column
/// affinity converts decimals to numbers where the column asks for it).
fn to_rusqlite_value(v: &Value) -> Result<rusqlite::types::Value> {
    use rusqlite::types::Value as Sq;
    Ok(match v {
        Value::Null => Sq::Null,
        Value::Bool(b) => Sq::Integer(i64::from(*b)),
        Value::Int(i) => Sq::Integer(*i),
        Value::Float(f) => Sq::Real(*f),
        Value::Decimal(s) | Value::Text(s) | Value::Json(s) => Sq::Text(s.clone()),
        Value::Bytes(b) => Sq::Blob(b.clone()),
        Value::Unsupported(ty) => {
            return Err(Error::Query(QueryError::new(format!(
                "cannot bind a value of unsupported type {ty}"
            ))));
        }
    })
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
    let bound = params
        .iter()
        .map(to_rusqlite_value)
        .collect::<Result<Vec<_>>>()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fk(name: Option<&str>, columns: &[&str], target: &str) -> DeclaredFk {
        DeclaredFk {
            name: name.map(str::to_owned),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            target: target.into(),
        }
    }

    #[test]
    fn parses_declared_foreign_keys() {
        let sql = r#"CREATE TABLE "child" (
            id int PRIMARY KEY, -- REFERENCES nothing ( ,
            a int CONSTRAINT col_fk REFERENCES p1,
            b int NOT NULL REFERENCES "P 1"(id) ON DELETE CASCADE,
            c text DEFAULT 'x REFERENCES y, (' CONSTRAINT nn NOT NULL,
            [d] int CHECK (d > 0),
            CONSTRAINT zz_fk FOREIGN KEY (qy, `qx`) REFERENCES p2 (y, x),
            FOREIGN KEY (qx, qy) REFERENCES p2,
            CONSTRAINT pk2 UNIQUE (a, b)
        )"#;
        assert_eq!(
            declared_foreign_keys(sql),
            [
                fk(Some("col_fk"), &["a"], "p1"),
                fk(None, &["b"], "P 1"),
                fk(Some("zz_fk"), &["qy", "qx"], "p2"),
                fk(None, &["qx", "qy"], "p2"),
            ]
        );
        assert!(declared_foreign_keys("CREATE TABLE t (id int)").is_empty());
        assert!(declared_foreign_keys("garbage").is_empty());
    }
}
