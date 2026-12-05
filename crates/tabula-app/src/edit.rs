//! Editing result rows in place: pending changes on a result set, and the
//! UPDATE / INSERT / DELETE statements that save them.
//!
//! Changes are staged (and shown in the grid) until the user submits them.
//! Rows are found by their primary key, using the values as fetched, so an
//! edit of the key itself still targets the right row.

use std::collections::{BTreeMap, BTreeSet};

use futures::StreamExt as _;
use tabula_core::{Connection, Error, QueryEvent, Row, Value};
use tabula_sql::{Catalog, Dialect, Lookup};

/// The table a result set can be saved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditTarget {
    pub schema: Option<String>,
    pub table: String,
    /// Table column name of each result column (same order as the grid).
    pub columns: Vec<String>,
    /// Result columns that form the primary key.
    pub key: Vec<usize>,
    pub dialect: Dialect,
    /// When true, UPDATEs include original values of modified columns in WHERE.
    pub optimistic: bool,
}

/// A cell value typed by the user: `None` is SQL NULL.
pub type CellValue = Option<String>;

/// Why a result cannot be edited, or the target to save it to.
pub fn resolve_target(
    sql: &str,
    dialect: Dialect,
    columns: &[String],
    catalog: &Catalog,
    default_schema: Option<&str>,
) -> Result<EditTarget, Resolve> {
    let parts = tabula_sql::editable_source(sql, dialect).map_err(Resolve::ReadOnly)?;
    let (schema, table) = match parts.as_slice() {
        [table] => (None, table.clone()),
        [.., schema, table] => (Some(schema.clone()), table.clone()),
        [] => {
            return Err(Resolve::ReadOnly(
                "the rows do not come from a table".into(),
            ));
        }
    };
    let meta = match catalog.find_table_in(default_schema, schema.as_deref(), &table) {
        Lookup::Found(t) => t,
        Lookup::NotLoaded(schema) => return Err(Resolve::NeedSchema(schema)),
        Lookup::Unknown => {
            return Err(Resolve::ReadOnly(format!(
                "table {table} is not in the metadata"
            )));
        }
    };
    if meta.view {
        return Err(Resolve::ReadOnly(format!("{} is a view", meta.name)));
    }
    let mut seen = BTreeSet::new();
    let mut mapped = Vec::with_capacity(columns.len());
    for name in columns {
        let Some(col) = meta.columns.iter().find(|c| c.name == *name) else {
            return Err(Resolve::ReadOnly(format!(
                "column {name} is not a column of {}",
                meta.name
            )));
        };
        if !seen.insert(col.name.clone()) {
            return Err(Resolve::ReadOnly(format!("column {name} appears twice")));
        }
        mapped.push(col.name.clone());
    }
    let key_names: Vec<&str> = meta
        .columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| c.name.as_str())
        .collect();
    if key_names.is_empty() {
        return Err(Resolve::ReadOnly(format!(
            "{} has no primary key",
            meta.name
        )));
    }
    let mut key = Vec::new();
    for name in &key_names {
        match mapped.iter().position(|c| c == name) {
            Some(ix) => key.push(ix),
            None => {
                return Err(Resolve::ReadOnly(format!(
                    "the primary key column {name} is not in the result"
                )));
            }
        }
    }
    Ok(EditTarget {
        schema,
        table: meta.name.clone(),
        columns: mapped,
        key,
        dialect,
        optimistic: false,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolve {
    /// The result cannot be edited, and why.
    ReadOnly(String),
    /// The table's schema must be loaded into the metadata cache first.
    NeedSchema(String),
}

/// Staged changes of one result set. Rows are data indices (stable under
/// sorting and filtering).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingEdits {
    pub updates: BTreeMap<usize, BTreeMap<usize, CellValue>>,
    /// New rows; per column `None` = not set (database default).
    pub inserts: Vec<Vec<Option<CellValue>>>,
    pub deletes: BTreeSet<usize>,
}

impl PendingEdits {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty() && self.inserts.is_empty() && self.deletes.is_empty()
    }

    /// Number of rows that will change.
    pub fn count(&self) -> usize {
        self.updates
            .keys()
            .filter(|r| !self.deletes.contains(r))
            .count()
            + self.inserts.len()
            + self.deletes.len()
    }

    /// Stage a new value for an existing cell; going back to the original
    /// value drops the change.
    pub fn set_cell(&mut self, row: usize, col: usize, value: CellValue, original: &Value) {
        let same = match (&value, original) {
            (None, Value::Null) => true,
            (Some(text), v) if !matches!(v, Value::Null) => *text == edit_text(v),
            _ => false,
        };
        let cells = self.updates.entry(row).or_default();
        if same {
            cells.remove(&col);
        } else {
            cells.insert(col, value);
        }
        if cells.is_empty() {
            self.updates.remove(&row);
        }
    }

    pub fn cell(&self, row: usize, col: usize) -> Option<&CellValue> {
        self.updates.get(&row)?.get(&col)
    }

    pub fn add_row(&mut self, columns: usize) -> usize {
        self.inserts.push(vec![None; columns]);
        self.inserts.len() - 1
    }

    /// Mark an existing row for deletion, or unmark it.
    pub fn toggle_delete(&mut self, row: usize) {
        if !self.deletes.remove(&row) {
            self.deletes.insert(row);
        }
    }

    /// Forget every change of one existing row.
    pub fn revert_row(&mut self, row: usize) {
        self.updates.remove(&row);
        self.deletes.remove(&row);
    }
}

/// Text shown in the cell editor for a fetched value.
pub fn edit_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bytes(b) => format!(
            "\\x{}",
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        ),
        v => v.display().into_owned(),
    }
}

/// One statement to run, and what it saves.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub sql: String,
    pub kind: ChangeKind,
    /// The row as loaded (updates and deletes), for the change log.
    pub before: Option<Row>,
    /// Statement that fetches the saved row afterwards (MySQL has no
    /// RETURNING); `None` when `sql` returns it itself or for deletes.
    pub refetch: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Delete { row: usize },
    Update { row: usize },
    Insert { index: usize },
}

impl EditTarget {
    fn table_ref(&self) -> String {
        let q = |s: &str| tabula_export::quote_ident(s, self.dialect);
        match &self.schema {
            Some(schema) => format!("{}.{}", q(schema), q(&self.table)),
            None => q(&self.table),
        }
    }

    fn col(&self, ix: usize) -> String {
        tabula_export::quote_ident(&self.columns[ix], self.dialect)
    }

    fn literal(&self, value: &CellValue) -> String {
        match value {
            None => "NULL".into(),
            Some(text) => tabula_export::sql_literal(&Value::Text(text.clone()), self.dialect),
        }
    }

    /// `col = <fetched value>`, comparing JSON as JSON: a JSON column never
    /// equals a string in MySQL, and PostgreSQL's `json` has no `=`.
    fn equals(&self, ix: usize, value: &Value) -> String {
        let col = self.col(ix);
        match value {
            Value::Null => format!("{col} IS NULL"),
            Value::Json(_) => {
                let lit = tabula_export::sql_literal(value, self.dialect);
                match self.dialect {
                    Dialect::MySql => format!("{col} = CAST({lit} AS JSON)"),
                    Dialect::Postgres => format!("{col}::jsonb = {lit}::jsonb"),
                    _ => format!("{col} = {lit}"),
                }
            }
            v => format!("{col} = {}", tabula_export::sql_literal(v, self.dialect)),
        }
    }

    /// `WHERE key = <fetched value> AND ...`.
    pub(crate) fn key_filter(&self, row: &Row) -> String {
        self.key
            .iter()
            .map(|&k| self.equals(k, &row[k]))
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// WHERE for deleting a loaded row. With optimistic locking it also
    /// checks the other loaded columns, so a row someone changed since it
    /// was loaded is not deleted blindly (the DELETE then matches no row and
    /// the save stops with a conflict). Floats, binary and undecoded values
    /// are skipped: comparing them for equality is unreliable.
    pub(crate) fn delete_filter(&self, row: &Row) -> String {
        let mut filter = self.key_filter(row);
        if self.optimistic {
            for (c, v) in row.iter().enumerate().take(self.columns.len()) {
                if self.key.contains(&c)
                    || matches!(v, Value::Float(_) | Value::Bytes(_) | Value::Unsupported(_))
                {
                    continue;
                }
                filter.push_str(" AND ");
                filter.push_str(&self.equals(c, v));
            }
        }
        filter
    }

    /// Statement that turns `after` back into `before`: an UPDATE of the
    /// columns that changed, an INSERT of a deleted row, or a DELETE of an
    /// inserted one. `Ok(None)` when nothing changed.
    pub fn undo_one(
        &self,
        before: Option<&Row>,
        after: Option<&Row>,
    ) -> Result<Option<String>, String> {
        let table = self.table_ref();
        let unreadable = |row: &Row| {
            row.iter()
                .position(|v| matches!(v, Value::Unsupported(_)))
                .map(|c| {
                    format!(
                        "column {} has a type Tabula cannot read back, so its old value is unknown",
                        self.columns[c]
                    )
                })
        };
        let literal = |v: &Value| tabula_export::sql_literal(v, self.dialect);
        let key_where = |row: &Row| -> Result<String, String> {
            if self.key.is_empty() {
                return Err(format!("{table} has no primary key to find the row by"));
            }
            Ok(self.key_filter(row))
        };
        match (before, after) {
            (Some(b), Some(a)) => {
                if let Some(e) = unreadable(b) {
                    return Err(e);
                }
                let set: Vec<String> = (0..self.columns.len())
                    .filter(|&c| b.get(c) != a.get(c))
                    .map(|c| format!("{} = {}", self.col(c), literal(&b[c])))
                    .collect();
                if set.is_empty() {
                    return Ok(None);
                }
                Ok(Some(format!(
                    "UPDATE {table} SET {} WHERE {}",
                    set.join(", "),
                    key_where(a)?
                )))
            }
            (Some(b), None) => {
                if let Some(e) = unreadable(b) {
                    return Err(e);
                }
                let cols = (0..self.columns.len())
                    .map(|c| self.col(c))
                    .collect::<Vec<_>>();
                let vals = b.iter().map(literal).collect::<Vec<_>>();
                Ok(Some(format!(
                    "INSERT INTO {table} ({}) VALUES ({})",
                    cols.join(", "),
                    vals.join(", ")
                )))
            }
            (None, Some(a)) => Ok(Some(format!("DELETE FROM {table} WHERE {}", key_where(a)?))),
            (None, None) => Ok(None),
        }
    }

    /// Change-log record of rows changed in order (`before`, `after`), with
    /// the undo statements in reverse order.
    pub fn change_record(
        &self,
        database: Option<String>,
        rows: &[(Option<Row>, Option<Row>)],
    ) -> tabula_config::ChangeRecord {
        let text = |row: &Option<Row>| {
            row.as_ref().map(|r| {
                r.iter()
                    .map(|v| (!matches!(v, Value::Null)).then(|| edit_text(v)))
                    .collect()
            })
        };
        let mut undo = Vec::new();
        let mut note = None;
        for (before, after) in rows.iter().rev() {
            match self.undo_one(before.as_ref(), after.as_ref()) {
                Ok(Some(sql)) => undo.push(format!("{sql};")),
                Ok(None) => {}
                Err(e) => {
                    note = Some(format!("No undo SQL: {e}."));
                    break;
                }
            }
        }
        tabula_config::ChangeRecord {
            database,
            table: match &self.schema {
                Some(schema) => format!("{schema}.{}", self.table),
                None => self.table.clone(),
            },
            columns: self.columns.clone(),
            rows: rows
                .iter()
                .map(|(b, a)| tabula_config::RowChange {
                    before: text(b),
                    after: text(a),
                })
                .collect(),
            undo: (note.is_none() && !undo.is_empty()).then(|| undo.join("\n")),
            note,
        }
    }

    fn select_list(&self) -> String {
        (0..self.columns.len())
            .map(|c| self.col(c))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn returning(&self) -> bool {
        matches!(self.dialect, Dialect::Postgres | Dialect::Sqlite)
    }

    /// Statements saving `pending`: deletes, then updates, then inserts.
    /// `row` gives a fetched row by data index.
    pub fn changes<'a>(
        &self,
        pending: &PendingEdits,
        row: impl Fn(usize) -> &'a Row,
    ) -> Vec<Change> {
        let table = self.table_ref();
        let returning = if self.returning() {
            format!(" RETURNING {}", self.select_list())
        } else {
            String::new()
        };
        let mut out = Vec::new();
        for &r in &pending.deletes {
            out.push(Change {
                sql: format!("DELETE FROM {table} WHERE {}", self.delete_filter(row(r))),
                kind: ChangeKind::Delete { row: r },
                before: Some(row(r).clone()),
                refetch: None,
            });
        }
        for (&r, cells) in &pending.updates {
            if pending.deletes.contains(&r) || cells.is_empty() {
                continue;
            }
            let fetched = row(r);
            let set = cells
                .iter()
                .map(|(&c, v)| format!("{} = {}", self.col(c), self.literal(v)))
                .collect::<Vec<_>>()
                .join(", ");
            let refetch = (!self.returning()).then(|| {
                // Find the row again by its key as it is after the update.
                let key = self
                    .key
                    .iter()
                    .map(|&k| {
                        let value = match cells.get(&k) {
                            Some(new) => self.literal(new),
                            None => tabula_export::sql_literal(&fetched[k], self.dialect),
                        };
                        format!("{} = {value}", self.col(k))
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                format!("SELECT {} FROM {table} WHERE {key}", self.select_list())
            });
            let mut filter = self.key_filter(fetched);
            if self.optimistic {
                let extra: Vec<String> = cells
                    .keys()
                    .copied()
                    .filter(|c| !self.key.contains(c))
                    .map(|c| self.equals(c, &fetched[c]))
                    .collect();
                if !extra.is_empty() {
                    filter.push_str(" AND ");
                    filter.push_str(&extra.join(" AND "));
                }
            }
            out.push(Change {
                sql: format!("UPDATE {table} SET {set} WHERE {filter}{returning}"),
                kind: ChangeKind::Update { row: r },
                before: Some(fetched.clone()),
                refetch,
            });
        }
        for (i, values) in pending.inserts.iter().enumerate() {
            let set: Vec<(usize, &CellValue)> = values
                .iter()
                .enumerate()
                .filter_map(|(c, v)| v.as_ref().map(|v| (c, v)))
                .collect();
            let sql = if set.is_empty() {
                match self.dialect {
                    Dialect::MySql => format!("INSERT INTO {table} () VALUES (){returning}"),
                    _ => format!("INSERT INTO {table} DEFAULT VALUES{returning}"),
                }
            } else {
                let cols = set.iter().map(|(c, _)| self.col(*c)).collect::<Vec<_>>();
                let vals = set.iter().map(|(_, v)| self.literal(v)).collect::<Vec<_>>();
                format!(
                    "INSERT INTO {table} ({}) VALUES ({}){returning}",
                    cols.join(", "),
                    vals.join(", ")
                )
            };
            let refetch = (!self.returning()).then(|| {
                // Key typed by the user, or a single AUTO_INCREMENT key.
                let all_keys_set = self.key.iter().all(|k| values[*k].is_some());
                let filter = if all_keys_set {
                    self.key
                        .iter()
                        .map(|&k| {
                            let v = values[k].as_ref().expect("checked");
                            format!("{} = {}", self.col(k), self.literal(v))
                        })
                        .collect::<Vec<_>>()
                        .join(" AND ")
                } else {
                    format!("{} = LAST_INSERT_ID()", self.col(self.key[0]))
                };
                format!("SELECT {} FROM {table} WHERE {filter}", self.select_list())
            });
            out.push(Change {
                sql,
                kind: ChangeKind::Insert { index: i },
                before: None,
                refetch,
            });
        }
        out
    }
}

/// Run a statement and collect its rows and affected count.
pub async fn collect(conn: &dyn Connection, sql: &str) -> Result<(Vec<Row>, Option<u64>), Error> {
    let mut stream = conn.execute(sql, 500).await?;
    let mut rows = Vec::new();
    let mut affected = None;
    while let Some(event) = stream.next().await {
        match event? {
            QueryEvent::Rows(batch) => rows.extend(batch),
            QueryEvent::Done { rows_affected, .. } => affected = rows_affected,
            QueryEvent::Columns(_) => {}
        }
    }
    Ok((rows, affected))
}

/// Run a query and collect its column names and rows.
pub async fn collect_columns(
    conn: &dyn Connection,
    sql: &str,
) -> Result<(Vec<String>, Vec<Row>), Error> {
    let mut stream = conn.execute(sql, 500).await?;
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    while let Some(event) = stream.next().await {
        match event? {
            QueryEvent::Columns(cols) => columns = cols.into_iter().map(|c| c.name).collect(),
            QueryEvent::Rows(batch) => rows.extend(batch),
            QueryEvent::Done { .. } => {}
        }
    }
    Ok((columns, rows))
}

/// Run one statement of a save and check it hit exactly one row. Returns
/// the row as stored (for updates and inserts).
pub async fn apply_change(conn: &dyn Connection, change: &Change) -> Result<Option<Row>, Error> {
    let (rows, affected) = collect(conn, &change.sql).await?;
    let mismatch = |what: &str, n: u64| {
        Error::Conflict(if n == 0 {
            format!(
                "{what} matched no row: it was changed or deleted by someone else since it \
                 was loaded — reload the result to see the current values"
            )
        } else {
            format!(
                "{what} matched {n} rows instead of 1 (is the primary key in the metadata current?)"
            )
        })
    };
    let what = match change.kind {
        ChangeKind::Delete { .. } => {
            return match affected {
                Some(1) => Ok(None),
                n => Err(mismatch("DELETE", n.unwrap_or(0))),
            };
        }
        ChangeKind::Update { .. } => "UPDATE",
        ChangeKind::Insert { .. } => "INSERT",
    };
    let rows = match &change.refetch {
        // RETURNING gave the row.
        None => {
            if rows.len() != 1 {
                return Err(mismatch(what, rows.len() as u64));
            }
            rows
        }
        // MySQL sessions report rows matched (CLIENT_FOUND_ROWS): an UPDATE
        // must match exactly one row, then the row is read back.
        Some(refetch) => {
            let n = affected.unwrap_or(0);
            if n > 1 || (what == "UPDATE" && n == 0) {
                return Err(mismatch(what, n));
            }
            let (rows, _) = collect(conn, refetch).await?;
            if what == "UPDATE" && rows.len() != 1 {
                return Err(mismatch(what, rows.len() as u64));
            }
            rows
        }
    };
    Ok(rows.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_sql::{ColumnMeta, SchemaMeta, TableMeta};

    fn catalog() -> Catalog {
        let col = |name: &str, pk: bool| ColumnMeta {
            name: name.into(),
            type_name: "text".into(),
            nullable: !pk,
            primary_key: pk,
        };
        Catalog {
            default_schema: Some("public".into()),
            schemas: vec![SchemaMeta {
                name: "public".into(),
                tables: Some(vec![
                    TableMeta {
                        name: "users".into(),
                        view: false,
                        columns: vec![col("id", true), col("name", false), col("note", false)],
                    },
                    TableMeta {
                        name: "logs".into(),
                        view: false,
                        columns: vec![col("msg", false)],
                    },
                    TableMeta {
                        name: "v".into(),
                        view: true,
                        columns: vec![col("id", false)],
                    },
                ]),
            }],
        }
    }

    fn names(cols: &[&str]) -> Vec<String> {
        cols.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn resolves_editable_results() {
        let cat = catalog();
        let t = resolve_target(
            "SELECT * FROM users",
            Dialect::Postgres,
            &names(&["id", "name", "note"]),
            &cat,
            None,
        )
        .unwrap();
        assert_eq!((t.table.as_str(), t.key.as_slice()), ("users", &[0][..]));
        // Reordered subset that keeps the key.
        let t = resolve_target(
            "SELECT name, id FROM public.users",
            Dialect::Postgres,
            &names(&["name", "id"]),
            &cat,
            None,
        )
        .unwrap();
        assert_eq!(
            (t.schema.as_deref(), t.key.as_slice()),
            (Some("public"), &[1][..])
        );

        let read_only = |sql: &str, cols: &[&str]| match resolve_target(
            sql,
            Dialect::Postgres,
            &names(cols),
            &cat,
            None,
        ) {
            Err(Resolve::ReadOnly(reason)) => reason,
            other => panic!("{sql}: {other:?}"),
        };
        assert!(read_only("SELECT name FROM users", &["name"]).contains("primary key column id"));
        assert!(read_only("SELECT * FROM logs", &["msg"]).contains("no primary key"));
        assert!(read_only("SELECT * FROM v", &["id"]).contains("view"));
        assert!(read_only("SELECT id, upper(name) FROM users", &["id", "upper"]).contains("upper"));
        assert!(read_only("SELECT * FROM users u JOIN logs l ON true", &["id"]).contains("joins"));
        assert_eq!(
            resolve_target(
                "SELECT * FROM audit.x",
                Dialect::Postgres,
                &names(&["a"]),
                &Catalog {
                    schemas: vec![SchemaMeta {
                        name: "audit".into(),
                        tables: None
                    }],
                    ..cat.clone()
                },
                None,
            ),
            Err(Resolve::NeedSchema("audit".into()))
        );
    }

    fn target(dialect: Dialect) -> EditTarget {
        EditTarget {
            schema: None,
            table: "users".into(),
            columns: names(&["id", "name", "note"]),
            key: vec![0],
            dialect,
            optimistic: false,
        }
    }

    #[test]
    fn undo_sql_restores_old_values() {
        let t = target(Dialect::Postgres);
        let before: Row = vec![Value::Int(1), Value::Text("an".into()), Value::Null];
        let after: Row = vec![Value::Int(1), Value::Text("it's".into()), Value::Null];
        assert_eq!(
            t.undo_one(Some(&before), Some(&after)).unwrap().unwrap(),
            "UPDATE \"users\" SET \"name\" = 'an' WHERE \"id\" = 1"
        );
        assert_eq!(t.undo_one(Some(&before), Some(&before)).unwrap(), None);
        assert_eq!(
            t.undo_one(Some(&before), None).unwrap().unwrap(),
            "INSERT INTO \"users\" (\"id\", \"name\", \"note\") VALUES (1, 'an', NULL)"
        );
        assert_eq!(
            t.undo_one(None, Some(&after)).unwrap().unwrap(),
            "DELETE FROM \"users\" WHERE \"id\" = 1"
        );
        // The key itself changed: find the row by its new key.
        let moved: Row = vec![Value::Int(9), Value::Text("an".into()), Value::Null];
        assert_eq!(
            t.undo_one(Some(&before), Some(&moved)).unwrap().unwrap(),
            "UPDATE \"users\" SET \"id\" = 1 WHERE \"id\" = 9"
        );
        let unknown: Row = vec![Value::Int(1), Value::Unsupported("x".into()), Value::Null];
        assert!(t.undo_one(Some(&unknown), None).is_err());
    }

    #[test]
    fn change_record_undoes_in_reverse_order() {
        let t = target(Dialect::MySql);
        let a: Row = vec![Value::Int(1), Value::Text("a".into()), Value::Null];
        let b: Row = vec![Value::Int(1), Value::Text("b".into()), Value::Null];
        let new: Row = vec![Value::Int(2), Value::Text("n".into()), Value::Null];
        let r = t.change_record(None, &[(Some(a), Some(b)), (None, Some(new))]);
        assert_eq!(
            r.undo.as_deref(),
            Some(
                "DELETE FROM `users` WHERE `id` = 2;\nUPDATE `users` SET `name` = 'a' WHERE `id` = 1;"
            )
        );
        assert_eq!(r.rows[0].before.as_ref().unwrap()[2], None);
        assert_eq!(r.rows[1].before, None);
        assert_eq!(r.note, None);
    }

    /// Undo SQL built from values as the drivers return them must bring
    /// every column type back exactly (PostgreSQL / MySQL from the
    /// `TABULA_TEST_*_URL` variables; skipped when unset).
    #[test]
    fn undo_round_trips_on_real_databases() {
        let cases = [
            (
                "TABULA_TEST_PG_URL",
                Dialect::Postgres,
                "CREATE TABLE tabula_undo (id int PRIMARY KEY, t text, n numeric(10,2), \
                 ts timestamptz, d date, j jsonb, arr int[], b bool, by bytea, u uuid, f float8)",
                "INSERT INTO tabula_undo VALUES (1, 'it''s \\ ok', 12.50, \
                 '2026-01-02 03:04:05.678+00', '2026-01-02', '{\"a\": [1, \"x\"]}', \
                 '{1,NULL,3}', true, '\\xcafe', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 0.1)",
                "UPDATE tabula_undo SET t = 'x', n = 1, ts = now(), d = '2000-01-01', \
                 j = '{}', arr = '{}', b = false, by = '\\x00', u = gen_random_uuid(), f = 2",
            ),
            (
                "TABULA_TEST_MYSQL_URL",
                Dialect::MySql,
                "CREATE TABLE tabula_undo (id int PRIMARY KEY, t varchar(20), \
                 n decimal(10,2), ts datetime(3), d date, j json, b tinyint(1), \
                 bv varbinary(10), f double)",
                "INSERT INTO tabula_undo VALUES (1, 'it''s \\\\ ok', 12.50, \
                 '2026-01-02 03:04:05.678', '2026-01-02', '{\"a\": [1, \"x\"]}', 1, \
                 X'cafe', 0.1)",
                "UPDATE tabula_undo SET t = 'x', n = 1, ts = now(), d = '2000-01-01', \
                 j = '{}', b = 0, bv = X'00', f = 2",
            ),
        ];
        let rt = tokio::runtime::Runtime::new().unwrap();
        for (var, dialect, create, insert, update) in cases {
            let Ok(url) = std::env::var(var) else {
                eprintln!("{var} not set; skipping");
                continue;
            };
            rt.block_on(async {
                let config = tabula_core::ConnectionConfig::from_url(&url).unwrap();
                let conn = tabula_drivers::driver_for(config.kind)
                    .unwrap()
                    .connect(&config)
                    .await
                    .unwrap();
                let run = |sql: String| {
                    let conn = conn.clone();
                    async move { collect(&*conn, &sql).await.unwrap() }
                };
                let all = || {
                    let conn = conn.clone();
                    async move {
                        collect_columns(&*conn, "SELECT * FROM tabula_undo")
                            .await
                            .unwrap()
                    }
                };
                run("DROP TABLE IF EXISTS tabula_undo".into()).await;
                run(create.into()).await;
                run(insert.into()).await;
                let (columns, before) = all().await;
                let t = EditTarget {
                    schema: None,
                    table: "tabula_undo".into(),
                    columns,
                    key: vec![0],
                    dialect,
                    optimistic: false,
                };
                // UPDATE, then its undo.
                run(update.into()).await;
                let (_, after) = all().await;
                assert_ne!(before, after, "{var}");
                let undo = t
                    .undo_one(Some(&before[0]), Some(&after[0]))
                    .unwrap()
                    .unwrap();
                run(undo.clone()).await;
                assert_eq!(all().await.1, before, "{var}: {undo}");
                // DELETE, then its undo (an INSERT of every column).
                run("DELETE FROM tabula_undo".into()).await;
                let undo = t.undo_one(Some(&before[0]), None).unwrap().unwrap();
                run(undo.clone()).await;
                assert_eq!(all().await.1, before, "{var}: {undo}");
                run("DROP TABLE tabula_undo".into()).await;
            });
        }
    }

    fn rows() -> Vec<Row> {
        vec![
            vec![Value::Int(1), Value::Text("ann".into()), Value::Null],
            vec![
                Value::Int(2),
                Value::Text("bob".into()),
                Value::Text("x".into()),
            ],
        ]
    }

    #[test]
    fn pending_changes_drop_no_op_edits() {
        let rows = rows();
        let mut p = PendingEdits::default();
        p.set_cell(0, 1, Some("ann".into()), &rows[0][1]);
        p.set_cell(0, 2, None, &rows[0][2]);
        assert!(p.is_empty());
        p.set_cell(0, 1, Some("Ann".into()), &rows[0][1]);
        p.set_cell(0, 2, Some(String::new()), &rows[0][2]); // '' is not NULL
        assert_eq!(p.updates[&0].len(), 2);
        p.set_cell(0, 1, Some("ann".into()), &rows[0][1]);
        assert_eq!(p.updates[&0].len(), 1);
        p.toggle_delete(1);
        p.add_row(3);
        assert_eq!(p.count(), 3);
        p.toggle_delete(1);
        p.revert_row(0);
        assert_eq!(p.count(), 1);
    }

    #[test]
    fn statements_for_postgres() {
        let rows = rows();
        let mut p = PendingEdits::default();
        p.set_cell(0, 1, Some("O'Neil".into()), &rows[0][1]);
        p.set_cell(0, 0, Some("10".into()), &rows[0][0]); // edit the key itself
        p.set_cell(1, 2, None, &rows[1][2]);
        p.toggle_delete(1); // the update of row 1 is skipped
        let i = p.add_row(3);
        p.inserts[i][1] = Some(Some("cy".into()));
        p.add_row(3);

        let sql: Vec<String> = target(Dialect::Postgres)
            .changes(&p, |r| &rows[r])
            .into_iter()
            .map(|c| c.sql)
            .collect();
        assert_eq!(
            sql,
            [
                r#"DELETE FROM "users" WHERE "id" = 2"#,
                r#"UPDATE "users" SET "id" = '10', "name" = 'O''Neil' WHERE "id" = 1 RETURNING "id", "name", "note""#,
                r#"INSERT INTO "users" ("name") VALUES ('cy') RETURNING "id", "name", "note""#,
                r#"INSERT INTO "users" DEFAULT VALUES RETURNING "id", "name", "note""#,
            ]
        );
    }

    #[test]
    fn json_values_are_compared_as_json() {
        let mut target = EditTarget {
            schema: None,
            table: "t".into(),
            columns: vec!["id".into(), "doc".into()],
            key: vec![0],
            dialect: Dialect::MySql,
            optimistic: true,
        };
        let row = [Value::Int(1), Value::Json("{\"a\": 1}".into())];
        assert_eq!(
            target.equals(1, &row[1]),
            "`doc` = CAST('{\"a\": 1}' AS JSON)"
        );
        target.dialect = Dialect::Postgres;
        assert_eq!(
            target.equals(1, &row[1]),
            "\"doc\"::jsonb = '{\"a\": 1}'::jsonb"
        );
        assert_eq!(target.equals(0, &Value::Null), "\"id\" IS NULL");
    }

    #[test]
    fn optimistic_update_checks_loaded_values() {
        let rows = rows();
        let mut p = PendingEdits::default();
        p.set_cell(0, 1, Some("Ann".into()), &rows[0][1]);
        p.set_cell(0, 2, Some("n".into()), &rows[0][2]);
        let target = EditTarget {
            optimistic: true,
            ..target(Dialect::Postgres)
        };
        let sql: Vec<String> = target
            .changes(&p, |r| &rows[r])
            .into_iter()
            .map(|c| c.sql)
            .collect();
        assert_eq!(
            sql,
            [
                r#"UPDATE "users" SET "name" = 'Ann', "note" = 'n' WHERE "id" = 1 AND "name" = 'ann' AND "note" IS NULL RETURNING "id", "name", "note""#
            ]
        );
    }

    #[test]
    fn optimistic_delete_checks_loaded_values() {
        let rows = rows();
        let mut p = PendingEdits::default();
        p.toggle_delete(0);
        let strict = EditTarget {
            optimistic: true,
            ..target(Dialect::Postgres)
        };
        let sql: Vec<String> = strict
            .changes(&p, |r| &rows[r])
            .into_iter()
            .map(|c| c.sql)
            .collect();
        assert_eq!(
            sql,
            [r#"DELETE FROM "users" WHERE "id" = 1 AND "name" = 'ann' AND "note" IS NULL"#]
        );
        // Without optimistic locking only the key is used.
        let plain = target(Dialect::Postgres).changes(&p, |r| &rows[r]);
        assert_eq!(plain[0].sql, r#"DELETE FROM "users" WHERE "id" = 1"#);
    }

    #[test]
    fn mysql_refetches_saved_rows() {
        let rows = rows();
        let mut p = PendingEdits::default();
        p.set_cell(0, 0, Some("10".into()), &rows[0][0]);
        let i = p.add_row(3);
        p.inserts[i][1] = Some(Some("a\\b".into()));
        p.add_row(3);
        let changes = target(Dialect::MySql).changes(&p, |r| &rows[r]);
        assert_eq!(
            changes[0].sql,
            "UPDATE `users` SET `id` = '10' WHERE `id` = 1"
        );
        assert_eq!(
            changes[0].refetch.as_deref(),
            Some("SELECT `id`, `name`, `note` FROM `users` WHERE `id` = '10'")
        );
        assert_eq!(
            changes[1].sql,
            r"INSERT INTO `users` (`name`) VALUES ('a\\b')"
        );
        assert_eq!(
            changes[1].refetch.as_deref(),
            Some("SELECT `id`, `name`, `note` FROM `users` WHERE `id` = LAST_INSERT_ID()")
        );
        assert_eq!(changes[2].sql, "INSERT INTO `users` () VALUES ()");
    }
}

/// The generated statements against real databases: SQLite always,
/// PostgreSQL / MySQL when `TABULA_TEST_PG_URL` / `TABULA_TEST_MYSQL_URL`
/// are set (see `scripts/test-db.sh`).
#[cfg(test)]
mod db_tests {
    use super::*;
    use tabula_core::ConnectionConfig;

    async fn run(conn: &dyn Connection, sql: &str) -> Vec<Row> {
        collect(conn, sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .0
    }

    async fn check(conn: &dyn Connection, dialect: Dialect, create: &str) {
        run(conn, "DROP TABLE IF EXISTS tabula_edit_t").await;
        run(conn, create).await;
        run(
            conn,
            "INSERT INTO tabula_edit_t (name, note) VALUES ('ann', NULL)",
        )
        .await;
        run(
            conn,
            "INSERT INTO tabula_edit_t (name, note) VALUES ('bob', 'x')",
        )
        .await;
        let select = "SELECT id, name, note FROM tabula_edit_t ORDER BY id";
        let fetched = run(conn, select).await;
        let target = EditTarget {
            schema: None,
            table: "tabula_edit_t".into(),
            columns: vec!["id".into(), "name".into(), "note".into()],
            key: vec![0],
            dialect,
            optimistic: false,
        };
        let text = |s: &str| Value::Text(s.into());

        let mut p = PendingEdits::default();
        p.set_cell(0, 1, Some("O'Neil \\ q".into()), &fetched[0][1]);
        p.set_cell(0, 2, Some("n".into()), &fetched[0][2]);
        p.toggle_delete(1);
        let i = p.add_row(3);
        p.inserts[i][1] = Some(Some("cy".into()));
        p.add_row(3); // every column defaulted

        run(conn, "BEGIN").await;
        let mut stored = Vec::new();
        for change in target.changes(&p, |r| &fetched[r]) {
            let row = apply_change(conn, &change)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", change.sql));
            stored.push((change.kind, row));
        }
        run(conn, "COMMIT").await;

        let rows = run(conn, select).await;
        let names: Vec<(Value, Value)> =
            rows.iter().map(|r| (r[1].clone(), r[2].clone())).collect();
        assert_eq!(
            names,
            [
                (text("O'Neil \\ q"), text("n")),
                (text("cy"), text("d")),
                (Value::Null, text("d")),
            ],
            "{dialect:?}"
        );
        // The rows handed back to the grid are the stored ones.
        let back: Vec<Row> = stored.into_iter().filter_map(|(_, r)| r).collect();
        assert_eq!(back.len(), 3, "{dialect:?}");
        assert_eq!(back[0][1], rows[0][1]);
        assert_eq!(back[1][2], text("d"), "defaults come back: {dialect:?}");

        // A key that no longer exists: the UPDATE hits 0 rows and is refused.
        // (SQLite may reuse a deleted id, so use one that never existed.)
        let ghost: Row = vec![Value::Int(999), text("x"), Value::Null];
        let mut gone = PendingEdits::default();
        gone.set_cell(0, 1, Some("zz".into()), &ghost[1]);
        let change = &target.changes(&gone, |_| &ghost)[0];
        let err = apply_change(conn, change).await.unwrap_err();
        assert!(err.to_string().contains("matched no row"), "{err}");

        // Savepoint flow used inside an open transaction.
        run(conn, "BEGIN").await;
        run(conn, "SAVEPOINT tabula_edit").await;
        run(conn, "DELETE FROM tabula_edit_t").await;
        run(conn, "ROLLBACK TO SAVEPOINT tabula_edit").await;
        run(conn, "RELEASE SAVEPOINT tabula_edit").await;
        run(conn, "COMMIT").await;
        assert_eq!(run(conn, select).await.len(), 3);

        // Optimistic locking against a change made by someone else after
        // the rows were loaded.
        let strict = EditTarget {
            optimistic: true,
            ..target.clone()
        };
        let loaded = run(conn, select).await;
        let id = |r: usize| loaded[r][0].display().into_owned();
        // Someone else renames row 0 and changes the note of row 1.
        run(
            conn,
            &format!(
                "UPDATE tabula_edit_t SET name = 'other' WHERE id = {}",
                id(0)
            ),
        )
        .await;
        run(
            conn,
            &format!(
                "UPDATE tabula_edit_t SET note = 'other' WHERE id = {}",
                id(1)
            ),
        )
        .await;
        // Editing the renamed cell is refused instead of overwriting it.
        let mut edit = PendingEdits::default();
        edit.set_cell(0, 1, Some("mine".into()), &loaded[0][1]);
        let change = &strict.changes(&edit, |r| &loaded[r])[0];
        let err = apply_change(conn, change).await.unwrap_err();
        assert!(
            err.to_string().contains("someone else"),
            "{dialect:?}: {err}"
        );
        // Deleting the row whose note changed is refused too.
        let mut del = PendingEdits::default();
        del.toggle_delete(1);
        let change = &strict.changes(&del, |r| &loaded[r])[0];
        let err = apply_change(conn, change).await.unwrap_err();
        assert!(
            err.to_string().contains("someone else"),
            "{dialect:?}: {err}"
        );
        // An untouched row is deleted normally.
        let mut del = PendingEdits::default();
        del.toggle_delete(2);
        let change = &strict.changes(&del, |r| &loaded[r])[0];
        apply_change(conn, change)
            .await
            .unwrap_or_else(|e| panic!("{dialect:?}: {}: {e}", change.sql));
        let left: Vec<Value> = run(conn, select)
            .await
            .iter()
            .map(|r| r[1].clone())
            .collect();
        assert_eq!(left, [text("other"), text("cy")], "{dialect:?}");
        run(conn, "DROP TABLE tabula_edit_t").await;
    }

    async fn connect(url: &str) -> std::sync::Arc<dyn Connection> {
        let config = ConnectionConfig::from_url(url).unwrap();
        tabula_drivers::connect(&config, None).await.unwrap()
    }

    #[tokio::test]
    async fn sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("e.db").display());
        let conn = connect(&url).await;
        check(
            &*conn,
            Dialect::Sqlite,
            "CREATE TABLE tabula_edit_t (id INTEGER PRIMARY KEY, name TEXT, note TEXT DEFAULT 'd')",
        )
        .await;
    }

    #[tokio::test]
    async fn postgres() {
        let Ok(url) = std::env::var("TABULA_TEST_PG_URL") else {
            return;
        };
        let conn = connect(&url).await;
        check(
            &*conn,
            Dialect::Postgres,
            "CREATE TABLE tabula_edit_t (id serial PRIMARY KEY, name text, note text DEFAULT 'd')",
        )
        .await;
    }

    #[tokio::test]
    async fn mysql() {
        let Ok(url) = std::env::var("TABULA_TEST_MYSQL_URL") else {
            return;
        };
        let conn = connect(&url).await;
        check(
            &*conn,
            Dialect::MySql,
            "CREATE TABLE tabula_edit_t (id INT AUTO_INCREMENT PRIMARY KEY, \
             name VARCHAR(40), note VARCHAR(40) DEFAULT 'd')",
        )
        .await;
    }
}
