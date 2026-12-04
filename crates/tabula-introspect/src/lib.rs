//! Schema introspection: read the objects of one schema from a live
//! connection into the [`tabula_meta`] object model.
//!
//! Every dialect runs one catalog query per object kind for the whole
//! schema (no per-table round trips), so introspecting a large schema costs a
//! fixed handful of queries. [`introspect_table`] runs the same table queries
//! filtered to a single table.
//!
//! Conventions shared by all dialects:
//! - objects are sorted by name (byte order); columns keep their ordinal
//!   position, index / key columns keep their key order;
//! - constraints are sorted by kind (primary key, unique, foreign key, check),
//!   then name; a table with a primary key always has a `PrimaryKey`
//!   constraint, and the matching columns have `primary_key` set;
//! - a foreign key to a table in the same schema has `ref_schema: None`, so a
//!   model can be re-created in another schema;
//! - `Column::default` is a SQL expression that can be pasted after `DEFAULT`;
//! - indexes backing a primary key or unique constraint are reported only as
//!   the constraint; expression and partial indexes are skipped (the model
//!   cannot represent them);
//! - `Routine::body` and `Trigger::definition` are complete `CREATE`
//!   statements; `Routine::signature` is `name(args)` plus ` RETURNS type` for
//!   functions.
//!
//! See the dialect modules for what each backend covers and its limitations.

mod mysql;
mod postgres;
mod sqlite;

use futures::StreamExt as _;
use tabula_core::{Connection, DriverKind, QueryEvent, Row, Value};
use tabula_meta::{Constraint, ConstraintKind, SchemaObjects, Table};
use tabula_sql::{Dialect, Lexer, Token, TokenKind};

/// Read every table, view, sequence, routine and trigger of `schema`.
///
/// `schema` is a PostgreSQL schema, a MySQL database, or a SQLite database
/// name (`main`, `temp` or an attached database).
pub async fn introspect_schema(
    conn: &dyn Connection,
    schema: &str,
) -> tabula_core::Result<SchemaObjects> {
    match conn.kind() {
        DriverKind::Postgres => postgres::schema(conn, schema).await,
        DriverKind::MySql => mysql::schema(conn, schema).await,
        DriverKind::Sqlite => sqlite::schema(conn, schema).await,
    }
}

/// Cheap variant for one table (DDL viewer / designer).
pub async fn introspect_table(
    conn: &dyn Connection,
    schema: &str,
    table: &str,
) -> tabula_core::Result<Option<Table>> {
    let tables = match conn.kind() {
        DriverKind::Postgres => postgres::tables(conn, schema, Some(table)).await?,
        DriverKind::MySql => mysql::tables(conn, schema, Some(table)).await?,
        DriverKind::Sqlite => sqlite::tables(conn, schema, Some(table)).await?,
    };
    Ok(tables.into_iter().find(|t| t.name == table))
}

/// `s` as a SQL string literal for `kind`, safe to embed in query text.
///
/// - PostgreSQL: quotes are doubled; a string containing a backslash is
///   written as an `E'...'` literal with doubled backslashes, so the result
///   is correct whatever `standard_conforming_strings` is set to.
/// - MySQL: quotes are doubled and backslashes (and NUL) are escaped, as
///   MySQL treats backslash as an escape character by default. (Under
///   `NO_BACKSLASH_ESCAPES` a name containing a backslash would not match,
///   but the literal still cannot be broken out of.)
/// - SQLite: quotes are doubled.
pub fn quote_literal(kind: DriverKind, s: &str) -> String {
    let body = s.replace('\'', "''");
    match kind {
        DriverKind::Postgres if body.contains('\\') => {
            format!("E'{}'", body.replace('\\', "\\\\"))
        }
        DriverKind::MySql => format!("'{}'", body.replace('\\', "\\\\").replace('\0', "\\0")),
        _ => format!("'{body}'"),
    }
}

/// Run `sql` and collect every row.
pub(crate) async fn query(conn: &dyn Connection, sql: &str) -> tabula_core::Result<Vec<Row>> {
    let mut stream = conn.execute(sql, 1000).await?;
    let mut rows = Vec::new();
    while let Some(event) = stream.next().await {
        if let QueryEvent::Rows(batch) = event? {
            rows.extend(batch);
        }
    }
    Ok(rows)
}

/// Text of a cell; `None` for SQL NULL.
pub(crate) fn opt_text(row: &Row, ix: usize) -> Option<String> {
    match row.get(ix)? {
        Value::Null | Value::Unsupported(_) => None,
        Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        other => Some(other.display().into_owned()),
    }
}

/// Text of a cell; empty for SQL NULL.
pub(crate) fn text(row: &Row, ix: usize) -> String {
    opt_text(row, ix).unwrap_or_default()
}

pub(crate) fn int(row: &Row, ix: usize) -> i64 {
    match row.get(ix) {
        Some(Value::Int(i)) => *i,
        Some(Value::Bool(b)) => i64::from(*b),
        _ => opt_text(row, ix)
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0),
    }
}

pub(crate) fn boolean(row: &Row, ix: usize) -> bool {
    match row.get(ix) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Int(i)) => *i != 0,
        _ => matches!(
            opt_text(row, ix)
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "t" | "true" | "yes" | "y" | "1"
        ),
    }
}

/// Position of `name` in `tables`, which must be sorted by name.
pub(crate) fn find_table(tables: &[Table], name: &str) -> Option<usize> {
    tables.binary_search_by(|t| t.name.as_str().cmp(name)).ok()
}

/// Empty / NULL comment → `None`.
pub(crate) fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.is_empty())
}

/// Remove `schema.` qualifiers (quoted or bare, matched exactly) that sit in
/// front of another name: inside `schema` they are redundant, and dropping
/// them lets a definition be re-created in another schema.
pub(crate) fn strip_schema_qualifier(sql: &str, schema: &str, dialect: Dialect) -> String {
    let tokens: Vec<Token> = Lexer::new(sql, dialect).collect();
    let is_schema = |t: &Token| match t.kind {
        TokenKind::QuotedIdent => {
            let raw = t.text(sql);
            let inner = &raw[1..raw.len().saturating_sub(1).max(1)];
            let q = &raw[..1];
            inner.replace(&format!("{q}{q}"), q) == schema
        }
        TokenKind::Word => t.text(sql) == schema,
        _ => false,
    };
    let is_dot =
        |t: Option<&Token>| t.is_some_and(|t| t.kind == TokenKind::Punct && t.text(sql) == ".");
    let is_name = |t: Option<&Token>| {
        t.is_some_and(|t| matches!(t.kind, TokenKind::QuotedIdent | TokenKind::Word))
    };
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let after_dot = i > 0 && is_dot(tokens.get(i - 1));
        if !after_dot && is_schema(t) && is_dot(tokens.get(i + 1)) && is_name(tokens.get(i + 2)) {
            i += 2;
            continue;
        }
        out.push_str(t.text(sql));
        i += 1;
    }
    out
}

fn kind_rank(kind: &ConstraintKind) -> u8 {
    match kind {
        ConstraintKind::PrimaryKey { .. } => 0,
        ConstraintKind::Unique { .. } => 1,
        ConstraintKind::ForeignKey { .. } => 2,
        ConstraintKind::Check { .. } => 3,
    }
}

/// Columns (or expression) of a constraint, for a stable tie-break when
/// names are empty (SQLite).
fn kind_key(kind: &ConstraintKind) -> String {
    match kind {
        ConstraintKind::PrimaryKey { columns }
        | ConstraintKind::Unique { columns }
        | ConstraintKind::ForeignKey { columns, .. } => columns.join("\u{1}"),
        ConstraintKind::Check { expression } => expression.clone(),
    }
}

/// Canonical order of a table's parts, and `primary_key` flags derived from
/// the primary key constraint.
pub(crate) fn finish_table(table: &mut Table) {
    table.constraints.sort_by(|a: &Constraint, b: &Constraint| {
        (kind_rank(&a.kind), &a.name, kind_key(&a.kind)).cmp(&(
            kind_rank(&b.kind),
            &b.name,
            kind_key(&b.kind),
        ))
    });
    table.indexes.sort_by(|a, b| a.name.cmp(&b.name));
    let pk: Vec<String> = table
        .constraints
        .iter()
        .find_map(|c| match &c.kind {
            ConstraintKind::PrimaryKey { columns } => Some(columns.clone()),
            _ => None,
        })
        .unwrap_or_default();
    for col in &mut table.columns {
        col.primary_key = pk.contains(&col.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_are_escaped_per_dialect() {
        assert_eq!(quote_literal(DriverKind::Postgres, "plain"), "'plain'");
        assert_eq!(quote_literal(DriverKind::Postgres, "o'k"), "'o''k'");
        assert_eq!(quote_literal(DriverKind::Postgres, r"a\b'"), r"E'a\\b'''");
        assert_eq!(quote_literal(DriverKind::MySql, "o'k"), "'o''k'");
        assert_eq!(quote_literal(DriverKind::MySql, r"a\'b"), r"'a\\''b'");
        assert_eq!(quote_literal(DriverKind::MySql, "n\0ul"), r"'n\0ul'");
        assert_eq!(quote_literal(DriverKind::Sqlite, r"a\'b"), r"'a\''b'");
    }

    #[test]
    fn strips_own_schema_qualifiers() {
        let sql =
            "select `db`.`t`.`a` AS `a`,'db.x' from `db`.`t` join other.u on `db`.`t`.`a` = u.db";
        assert_eq!(
            strip_schema_qualifier(sql, "db", Dialect::MySql),
            "select `t`.`a` AS `a`,'db.x' from `t` join other.u on `t`.`a` = u.db"
        );
        assert_eq!(
            strip_schema_qualifier("SELECT s.t.a FROM \"s\".t", "s", Dialect::Postgres),
            "SELECT t.a FROM t"
        );
    }

    #[test]
    fn constraints_are_sorted_and_flag_pk_columns() {
        use tabula_meta::Column;
        let col = |n: &str| Column {
            name: n.into(),
            type_name: "int".into(),
            nullable: false,
            default: None,
            primary_key: false,
            auto_increment: false,
            comment: None,
        };
        let mut t = Table {
            name: "t".into(),
            columns: vec![col("a"), col("b")],
            indexes: vec![],
            constraints: vec![
                Constraint {
                    name: "z_check".into(),
                    kind: ConstraintKind::Check {
                        expression: "a > 0".into(),
                    },
                },
                Constraint {
                    name: "t_pkey".into(),
                    kind: ConstraintKind::PrimaryKey {
                        columns: vec!["b".into()],
                    },
                },
            ],
            comment: None,
        };
        finish_table(&mut t);
        assert_eq!(t.constraints[0].name, "t_pkey");
        assert!(!t.columns[0].primary_key && t.columns[1].primary_key);
    }
}
