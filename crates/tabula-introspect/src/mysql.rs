//! MySQL / MariaDB introspection through `information_schema` (the schema is
//! the database).
//!
//! Covers:
//! - tables (`BASE TABLE`, MariaDB `SYSTEM VERSIONED`) with `TABLE_COMMENT`;
//! - columns: `COLUMN_TYPE` (e.g. `int unsigned`, `enum('a','b')`),
//!   nullability, defaults, `auto_increment` from `EXTRA`, `COLUMN_COMMENT`.
//!   Defaults are turned into SQL expressions: MySQL reports literal defaults
//!   unquoted (`anon`, `0.00`), so non-numeric literals are quoted;
//!   expression defaults (`EXTRA` has `DEFAULT_GENERATED`) are wrapped in
//!   parentheses except `CURRENT_TIMESTAMP[(n)]`. MariaDB (10.2.7+) already
//!   reports SQL expressions (`'anon'`, `current_timestamp()`, `NULL`);
//! - constraints from `TABLE_CONSTRAINTS` + `KEY_COLUMN_USAGE` (PRIMARY KEY,
//!   named `PRIMARY`; UNIQUE; FOREIGN KEY) and `CHECK_CONSTRAINTS` (MySQL
//!   8.0.16+ / MariaDB 10.2+; silently empty where the table is missing).
//!   Every unique key, whether declared as `UNIQUE (..)` or with
//!   `CREATE UNIQUE INDEX`, is reported as a `Unique` constraint, because
//!   MySQL does not distinguish them;
//! - indexes from `STATISTICS`: the non-unique ones, columns ordered by
//!   `SEQ_IN_INDEX`. An index MySQL created implicitly for a foreign key
//!   (same name and columns as the key) is left out, since re-creating the
//!   key re-creates it. Functional indexes and FULLTEXT / SPATIAL indexes are
//!   skipped; prefix lengths (`SUB_PART`) are dropped;
//! - views (`VIEWS.VIEW_DEFINITION`, with the redundant `` `schema`. ``
//!   qualifiers that MySQL adds removed);
//! - routines from `ROUTINES` + `PARAMETERS`; `body` is a reconstructed
//!   `CREATE FUNCTION/PROCEDURE` statement without `DEFINER` (empty when the
//!   server hides `ROUTINE_DEFINITION` from this user);
//! - triggers (`TRIGGERS`), definition reconstructed as `CREATE TRIGGER`;
//! - MariaDB sequences (`TABLE_TYPE = 'SEQUENCE'`).
//!
//! Limitations: generated columns are reported as plain columns without a
//! default; `ON UPDATE CURRENT_TIMESTAMP`, charsets / collations, table
//! options, FK actions and index prefix lengths are not represented.

use tabula_core::{Connection, DriverKind, Result, Row};
use tabula_meta::{
    Column, Constraint, ConstraintKind, Index, Routine, RoutineKind, SchemaObjects, Sequence,
    Table, Trigger, View,
};
use tabula_sql::Dialect;

use crate::{
    boolean, find_table, finish_table, int, non_empty, opt_text, query, quote_literal,
    strip_schema_qualifier, text,
};

fn lit(s: &str) -> String {
    quote_literal(DriverKind::MySql, s)
}

fn quote_ident(s: &str) -> String {
    tabula_meta::quote_ident(Dialect::MySql, s)
}

fn table_filter(col: &str, table: Option<&str>) -> String {
    table
        .map(|t| format!(" AND {col} = {}", lit(t)))
        .unwrap_or_default()
}

async fn is_mariadb(conn: &dyn Connection) -> Result<bool> {
    let rows = query(conn, "SELECT VERSION()").await?;
    Ok(rows
        .first()
        .is_some_and(|r| text(r, 0).to_ascii_lowercase().contains("mariadb")))
}

pub(crate) async fn schema(conn: &dyn Connection, schema: &str) -> Result<SchemaObjects> {
    let mariadb = is_mariadb(conn).await?;
    Ok(SchemaObjects {
        schema: schema.to_string(),
        tables: tables_impl(conn, schema, None, mariadb).await?,
        views: views(conn, schema).await?,
        sequences: if mariadb {
            sequences(conn, schema).await?
        } else {
            Vec::new()
        },
        routines: routines(conn, schema).await?,
        triggers: triggers(conn, schema).await?,
    })
}

pub(crate) async fn tables(
    conn: &dyn Connection,
    schema: &str,
    only: Option<&str>,
) -> Result<Vec<Table>> {
    let mariadb = is_mariadb(conn).await?;
    tables_impl(conn, schema, only, mariadb).await
}

async fn tables_impl(
    conn: &dyn Connection,
    schema: &str,
    only: Option<&str>,
    mariadb: bool,
) -> Result<Vec<Table>> {
    let s = lit(schema);

    let table_rows = query(
        conn,
        &format!(
            "SELECT TABLE_NAME, TABLE_COMMENT FROM information_schema.TABLES
             WHERE TABLE_SCHEMA = {s} AND TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED'){}",
            table_filter("TABLE_NAME", only)
        ),
    )
    .await?;
    let mut tables: Vec<Table> = table_rows
        .iter()
        .map(|r| Table {
            name: text(r, 0),
            columns: Vec::new(),
            indexes: Vec::new(),
            constraints: Vec::new(),
            comment: non_empty(opt_text(r, 1)),
        })
        .collect();
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    if tables.is_empty() {
        return Ok(tables);
    }

    let col_rows = query(
        conn,
        &format!(
            "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA,
                    COLUMN_COMMENT, DATA_TYPE
             FROM information_schema.COLUMNS
             WHERE TABLE_SCHEMA = {s}{}
             ORDER BY TABLE_NAME, ORDINAL_POSITION",
            table_filter("TABLE_NAME", only)
        ),
    )
    .await?;
    for r in &col_rows {
        let Some(ix) = find_table(&tables, &text(r, 0)) else {
            continue;
        };
        let extra = text(r, 5).to_ascii_lowercase();
        let generated = extra.contains("generated") && !extra.contains("default_generated");
        let default = if generated {
            None
        } else {
            column_default(opt_text(r, 4), &extra, &text(r, 7), mariadb)
        };
        tables[ix].columns.push(Column {
            name: text(r, 1),
            type_name: text(r, 2),
            nullable: text(r, 3).eq_ignore_ascii_case("YES"),
            default,
            primary_key: false,
            auto_increment: extra.contains("auto_increment"),
            comment: non_empty(opt_text(r, 6)),
        });
    }

    // Keys: one row per key column.
    let key_rows = query(
        conn,
        &format!(
            "SELECT tc.TABLE_NAME, tc.CONSTRAINT_NAME, tc.CONSTRAINT_TYPE, k.COLUMN_NAME,
                    k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME
             FROM information_schema.TABLE_CONSTRAINTS tc
             JOIN information_schema.KEY_COLUMN_USAGE k
               ON k.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA AND k.TABLE_SCHEMA = tc.TABLE_SCHEMA
              AND k.TABLE_NAME = tc.TABLE_NAME AND k.CONSTRAINT_NAME = tc.CONSTRAINT_NAME
             WHERE tc.TABLE_SCHEMA = {s}{}
               AND tc.CONSTRAINT_TYPE IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY')
             ORDER BY tc.TABLE_NAME, tc.CONSTRAINT_NAME, k.ORDINAL_POSITION",
            table_filter("tc.TABLE_NAME", only)
        ),
    )
    .await?;
    for r in &key_rows {
        let Some(ix) = find_table(&tables, &text(r, 0)) else {
            continue;
        };
        let name = text(r, 1);
        let ctype = text(r, 2);
        let is_fk = ctype == "FOREIGN KEY";
        // A unique key and a foreign key may share a name: keep their rows apart.
        if opt_text(r, 5).is_some() != is_fk {
            continue;
        }
        let Some(column) = opt_text(r, 3) else {
            continue;
        };
        let constraints = &mut tables[ix].constraints;
        let existing = constraints.iter_mut().find(|c| {
            c.name == name
                && match c.kind {
                    ConstraintKind::PrimaryKey { .. } => ctype == "PRIMARY KEY",
                    ConstraintKind::Unique { .. } => ctype == "UNIQUE",
                    ConstraintKind::ForeignKey { .. } => is_fk,
                    ConstraintKind::Check { .. } => false,
                }
        });
        match existing.map(|c| &mut c.kind) {
            Some(ConstraintKind::PrimaryKey { columns } | ConstraintKind::Unique { columns }) => {
                columns.push(column);
            }
            Some(ConstraintKind::ForeignKey {
                columns,
                ref_columns,
                ..
            }) => {
                columns.push(column);
                ref_columns.extend(opt_text(r, 6));
            }
            Some(ConstraintKind::Check { .. }) => {}
            None => {
                let kind = match ctype.as_str() {
                    "PRIMARY KEY" => ConstraintKind::PrimaryKey {
                        columns: vec![column],
                    },
                    "UNIQUE" => ConstraintKind::Unique {
                        columns: vec![column],
                    },
                    _ => {
                        let ref_schema = text(r, 4);
                        ConstraintKind::ForeignKey {
                            columns: vec![column],
                            ref_schema: (ref_schema != schema).then_some(ref_schema),
                            ref_table: text(r, 5),
                            ref_columns: opt_text(r, 6).into_iter().collect(),
                        }
                    }
                };
                constraints.push(Constraint { name, kind });
            }
        }
    }

    // CHECK constraints: MySQL 8.0.16+ / MariaDB 10.2+. MariaDB scopes check
    // names per table, so it also matches on TABLE_NAME.
    let same_table = if mariadb {
        " AND cc.TABLE_NAME = tc.TABLE_NAME"
    } else {
        ""
    };
    let check_rows = query(
        conn,
        &format!(
            "SELECT tc.TABLE_NAME, tc.CONSTRAINT_NAME, cc.CHECK_CLAUSE
             FROM information_schema.TABLE_CONSTRAINTS tc
             JOIN information_schema.CHECK_CONSTRAINTS cc
               ON cc.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA
              AND cc.CONSTRAINT_NAME = tc.CONSTRAINT_NAME{same_table}
             WHERE tc.TABLE_SCHEMA = {s} AND tc.CONSTRAINT_TYPE = 'CHECK'{}",
            table_filter("tc.TABLE_NAME", only)
        ),
    )
    .await
    .unwrap_or_default();
    for r in &check_rows {
        if let Some(ix) = find_table(&tables, &text(r, 0)) {
            tables[ix].constraints.push(Constraint {
                name: text(r, 1),
                kind: ConstraintKind::Check {
                    expression: text(r, 2),
                },
            });
        }
    }

    // Non-unique indexes (unique ones are reported as constraints above).
    let idx_rows = query(
        conn,
        &format!(
            "SELECT TABLE_NAME, INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE
             FROM information_schema.STATISTICS
             WHERE TABLE_SCHEMA = {s}{}
             ORDER BY TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX",
            table_filter("TABLE_NAME", only)
        ),
    )
    .await?;
    let mut skipped: Vec<(usize, String)> = Vec::new();
    for r in &idx_rows {
        let Some(ix) = find_table(&tables, &text(r, 0)) else {
            continue;
        };
        let name = text(r, 1);
        if name == "PRIMARY" || !boolean(r, 2) {
            continue;
        }
        let column = opt_text(r, 3);
        let index_type = text(r, 4).to_ascii_uppercase();
        let indexes = &mut tables[ix].indexes;
        if column.is_none() || index_type == "FULLTEXT" || index_type == "SPATIAL" {
            indexes.retain(|i| i.name != name);
            skipped.push((ix, name));
            continue;
        }
        if skipped.iter().any(|(t, n)| *t == ix && *n == name) {
            continue;
        }
        match indexes.iter_mut().find(|i| i.name == name) {
            Some(index) => index.columns.extend(column),
            None => indexes.push(Index {
                name,
                columns: column.into_iter().collect(),
                unique: false,
            }),
        }
    }

    for t in &mut tables {
        let constraints = &t.constraints;
        // Drop indexes implicitly created for a foreign key.
        t.indexes.retain(|i| {
            !constraints.iter().any(|c| {
                c.name == i.name
                    && matches!(&c.kind, ConstraintKind::ForeignKey { columns, .. } if *columns == i.columns)
            })
        });
        finish_table(t);
    }
    Ok(tables)
}

const NUMERIC_TYPES: &[&str] = &[
    "tinyint",
    "smallint",
    "mediumint",
    "int",
    "integer",
    "bigint",
    "decimal",
    "numeric",
    "float",
    "double",
    "real",
    "bit",
    "year",
];

/// `COLUMN_DEFAULT` as a SQL expression.
fn column_default(
    raw: Option<String>,
    extra: &str,
    data_type: &str,
    mariadb: bool,
) -> Option<String> {
    let raw = raw?;
    if mariadb {
        // MariaDB 10.2.7+ reports SQL expressions, and `NULL` for no default.
        return (!raw.eq_ignore_ascii_case("NULL")).then_some(raw);
    }
    if extra.contains("default_generated") {
        let lower = raw.to_ascii_lowercase();
        let is_now = lower == "current_timestamp"
            || (lower.starts_with("current_timestamp(") && lower.ends_with(')'));
        // MySQL backslash-escapes quotes inside expression defaults
        // (`_utf8mb4\'x\'`).
        let expr = raw.replace("\\'", "'");
        return Some(if is_now { expr } else { format!("({expr})") });
    }
    let base = data_type.to_ascii_lowercase();
    if NUMERIC_TYPES.contains(&base.as_str()) {
        Some(raw)
    } else {
        Some(quote_literal(DriverKind::MySql, &raw))
    }
}

async fn views(conn: &dyn Connection, schema: &str) -> Result<Vec<View>> {
    let rows = query(
        conn,
        &format!(
            "SELECT TABLE_NAME, VIEW_DEFINITION FROM information_schema.VIEWS
             WHERE TABLE_SCHEMA = {}",
            lit(schema)
        ),
    )
    .await?;
    let mut views: Vec<View> = rows
        .iter()
        .map(|r| View {
            name: text(r, 0),
            materialized: false,
            definition: strip_schema_qualifier(&text(r, 1), schema, Dialect::MySql),
        })
        .collect();
    views.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(views)
}

async fn sequences(conn: &dyn Connection, schema: &str) -> Result<Vec<Sequence>> {
    let rows = query(
        conn,
        &format!(
            "SELECT TABLE_NAME FROM information_schema.TABLES
             WHERE TABLE_SCHEMA = {} AND TABLE_TYPE = 'SEQUENCE'",
            lit(schema)
        ),
    )
    .await?;
    let mut seqs: Vec<Sequence> = rows
        .iter()
        .map(|r| Sequence {
            name: text(r, 0),
            data_type: None,
        })
        .collect();
    seqs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(seqs)
}

async fn routines(conn: &dyn Connection, schema: &str) -> Result<Vec<Routine>> {
    let s = lit(schema);
    let rows = query(
        conn,
        &format!(
            "SELECT ROUTINE_NAME, ROUTINE_TYPE, DTD_IDENTIFIER, ROUTINE_DEFINITION,
                    IS_DETERMINISTIC, SQL_DATA_ACCESS, ROUTINE_COMMENT, SECURITY_TYPE
             FROM information_schema.ROUTINES
             WHERE ROUTINE_SCHEMA = {s} AND ROUTINE_TYPE IN ('FUNCTION', 'PROCEDURE')"
        ),
    )
    .await?;
    let params = query(
        conn,
        &format!(
            "SELECT SPECIFIC_NAME, ROUTINE_TYPE, PARAMETER_MODE, PARAMETER_NAME, DTD_IDENTIFIER,
                    ORDINAL_POSITION
             FROM information_schema.PARAMETERS
             WHERE SPECIFIC_SCHEMA = {s} AND ORDINAL_POSITION > 0
             ORDER BY SPECIFIC_NAME, ROUTINE_TYPE, ORDINAL_POSITION"
        ),
    )
    .await?;
    let mut routines: Vec<Routine> = rows.iter().map(|r| routine(r, &params)).collect();
    routines.sort_by(|a, b| (&a.name, &a.signature).cmp(&(&b.name, &b.signature)));
    Ok(routines)
}

fn routine(r: &Row, params: &[Row]) -> Routine {
    let name = text(r, 0);
    let rtype = text(r, 1);
    let kind = if rtype.eq_ignore_ascii_case("PROCEDURE") {
        RoutineKind::Procedure
    } else {
        RoutineKind::Function
    };
    // Parameter list, with quoted names for the CREATE statement and plain
    // names for the signature.
    let mut sig_args = Vec::new();
    let mut ddl_args = Vec::new();
    let mut ps: Vec<&Row> = params
        .iter()
        .filter(|p| text(p, 0) == name && text(p, 1).eq_ignore_ascii_case(&rtype))
        .collect();
    ps.sort_by_key(|p| int(p, 5));
    for p in ps {
        let mode = opt_text(p, 2)
            .filter(|_| kind == RoutineKind::Procedure)
            .map(|m| format!("{m} "))
            .unwrap_or_default();
        let pname = text(p, 3);
        let ty = text(p, 4);
        sig_args.push(format!("{mode}{pname} {ty}"));
        ddl_args.push(format!("{mode}{} {ty}", quote_ident(&pname)));
    }
    let returns = opt_text(r, 2).filter(|_| kind == RoutineKind::Function);
    let mut signature = format!("{name}({})", sig_args.join(", "));
    if let Some(ret) = &returns {
        signature.push_str(&format!(" RETURNS {ret}"));
    }

    let body = match opt_text(r, 3) {
        Some(definition) => {
            let keyword = match kind {
                RoutineKind::Function => "FUNCTION",
                RoutineKind::Procedure => "PROCEDURE",
            };
            let mut out = format!(
                "CREATE {keyword} {}({})",
                quote_ident(&name),
                ddl_args.join(", ")
            );
            if let Some(ret) = &returns {
                out.push_str(&format!(" RETURNS {ret}"));
            }
            if let Some(comment) = non_empty(opt_text(r, 6)) {
                out.push_str(&format!("\n    COMMENT {}", lit(&comment)));
            }
            if text(r, 4).eq_ignore_ascii_case("YES") {
                out.push_str("\n    DETERMINISTIC");
            }
            let access = text(r, 5);
            if !access.is_empty() && !access.eq_ignore_ascii_case("CONTAINS SQL") {
                out.push_str(&format!("\n    {access}"));
            }
            if text(r, 7).eq_ignore_ascii_case("INVOKER") {
                out.push_str("\n    SQL SECURITY INVOKER");
            }
            out.push('\n');
            out.push_str(&definition);
            out
        }
        None => String::new(),
    };
    Routine {
        name,
        kind,
        signature,
        body,
    }
}

async fn triggers(conn: &dyn Connection, schema: &str) -> Result<Vec<Trigger>> {
    let rows = query(
        conn,
        &format!(
            "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION,
                    ACTION_STATEMENT
             FROM information_schema.TRIGGERS
             WHERE TRIGGER_SCHEMA = {}",
            lit(schema)
        ),
    )
    .await?;
    let mut triggers: Vec<Trigger> = rows
        .iter()
        .map(|r| {
            let name = text(r, 0);
            let table = text(r, 1);
            let definition = format!(
                "CREATE TRIGGER {} {} {} ON {} FOR EACH ROW\n{}",
                quote_ident(&name),
                text(r, 2),
                text(r, 3),
                quote_ident(&table),
                text(r, 4)
            );
            Trigger {
                name,
                table,
                definition,
            }
        })
        .collect();
    triggers.sort_by(|a, b| (&a.table, &a.name).cmp(&(&b.table, &b.name)));
    Ok(triggers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_defaults_become_expressions() {
        let d = |raw: Option<&str>, extra: &str, ty: &str| {
            column_default(raw.map(str::to_string), extra, ty, false)
        };
        assert_eq!(d(None, "", "varchar"), None);
        assert_eq!(d(Some("anon"), "", "varchar"), Some("'anon'".into()));
        assert_eq!(d(Some("it's"), "", "text"), Some("'it''s'".into()));
        assert_eq!(d(Some("0.00"), "", "decimal"), Some("0.00".into()));
        assert_eq!(
            d(Some("CURRENT_TIMESTAMP"), "default_generated", "timestamp"),
            Some("CURRENT_TIMESTAMP".into())
        );
        assert_eq!(
            d(Some("uuid()"), "default_generated", "char"),
            Some("(uuid())".into())
        );
        assert_eq!(
            column_default(Some("NULL".into()), "", "varchar", true),
            None
        );
        assert_eq!(
            column_default(Some("'anon'".into()), "", "varchar", true),
            Some("'anon'".into())
        );
    }
}
