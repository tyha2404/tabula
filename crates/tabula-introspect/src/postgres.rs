//! PostgreSQL (11+) introspection through `pg_catalog`.
//!
//! Covers:
//! - tables: ordinary and partitioned tables (`relkind` `r` / `p`);
//!   partitions themselves are left out (they belong to their parent);
//! - columns: `format_type` type, NOT NULL, `pg_get_expr` default, comments;
//!   identity columns and serial columns (a `nextval` default on a sequence
//!   owned by the column) are `auto_increment`, and a serial column's
//!   `nextval(...)` default is dropped;
//! - constraints: PRIMARY KEY / UNIQUE / FOREIGN KEY with column order
//!   (`conkey` / `confkey` unnested with ordinality) and CHECK (expression
//!   from `pg_get_expr(conbin, conrelid, true)`, i.e. the pretty-printed
//!   text inside `CHECK (...)`);
//! - indexes not backing a constraint, key columns only (no `INCLUDE`);
//! - views and materialized views (`pg_get_viewdef(oid, true)`, trailing `;`
//!   removed);
//! - sequences not owned by a column (serial / identity sequences are part of
//!   their column);
//! - functions and procedures (`prokind` `f` / `p`, aggregates and window
//!   functions skipped, extension members skipped);
//! - triggers (`NOT tgisinternal`, not on partitions; `pg_get_triggerdef`).
//!
//! Limitations (the model has no place for them): generated columns are
//! reported as plain columns without a default; expression and partial
//! indexes are skipped; index method (gin, gist...), sort order, opclass and
//! collation, FK actions / deferrability, exclusion constraints and
//! `NOT VALID` are not represented. View definitions are rendered by
//! `pg_get_viewdef` relative to the session's `search_path`: objects outside
//! it are schema-qualified.

use tabula_core::{Connection, DriverKind, Result, Row};
use tabula_meta::{
    Column, Constraint, ConstraintKind, Index, Routine, RoutineKind, SchemaObjects, Sequence,
    Table, Trigger, View,
};

use crate::{boolean, find_table, finish_table, non_empty, opt_text, query, quote_literal, text};

fn lit(s: &str) -> String {
    quote_literal(DriverKind::Postgres, s)
}

/// `AND <col> = '<table>'` when a single table is requested.
fn table_filter(col: &str, table: Option<&str>) -> String {
    table
        .map(|t| format!(" AND {col} = {}", lit(t)))
        .unwrap_or_default()
}

pub(crate) async fn schema(conn: &dyn Connection, schema: &str) -> Result<SchemaObjects> {
    Ok(SchemaObjects {
        schema: schema.to_string(),
        tables: tables(conn, schema, None).await?,
        views: views(conn, schema).await?,
        sequences: sequences(conn, schema).await?,
        routines: routines(conn, schema).await?,
        triggers: triggers(conn, schema).await?,
    })
}

const TABLE_KINDS: &str = "c.relkind IN ('r', 'p') AND NOT c.relispartition";

pub(crate) async fn tables(
    conn: &dyn Connection,
    schema: &str,
    only: Option<&str>,
) -> Result<Vec<Table>> {
    let s = lit(schema);
    let filter = table_filter("c.relname", only);

    let table_rows = query(
        conn,
        &format!(
            "SELECT c.relname, obj_description(c.oid, 'pg_class')
             FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = {s} AND {TABLE_KINDS}{filter}"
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

    // Columns. `owned_seq`: a sequence depends on the column automatically
    // (serial) or internally (identity).
    let col_rows = query(
        conn,
        &format!(
            "SELECT c.relname, a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod),
                    a.attnotnull, pg_catalog.pg_get_expr(d.adbin, d.adrelid),
                    a.attidentity <> '', a.attgenerated <> '',
                    pg_catalog.col_description(c.oid, a.attnum),
                    EXISTS (SELECT 1 FROM pg_catalog.pg_depend dep
                            JOIN pg_catalog.pg_class sq ON sq.oid = dep.objid AND sq.relkind = 'S'
                            WHERE dep.classid = 'pg_catalog.pg_class'::regclass
                              AND dep.refclassid = 'pg_catalog.pg_class'::regclass
                              AND dep.refobjid = c.oid AND dep.refobjsubid = a.attnum
                              AND dep.deptype IN ('a', 'i'))
             FROM pg_catalog.pg_attribute a
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             WHERE n.nspname = {s} AND {TABLE_KINDS}{filter}
               AND a.attnum > 0 AND NOT a.attisdropped
             ORDER BY c.relname, a.attnum"
        ),
    )
    .await?;
    for r in &col_rows {
        let Some(ix) = find_table(&tables, &text(r, 0)) else {
            continue;
        };
        let identity = boolean(r, 5);
        let generated = boolean(r, 6);
        let owned_seq = boolean(r, 8);
        let mut default = opt_text(r, 4).filter(|_| !generated);
        let serial = owned_seq
            && default
                .as_deref()
                .is_some_and(|d| d.starts_with("nextval("));
        if serial {
            default = None;
        }
        tables[ix].columns.push(Column {
            name: text(r, 1),
            type_name: text(r, 2),
            nullable: !boolean(r, 3),
            default,
            primary_key: false,
            auto_increment: identity || serial,
            comment: non_empty(opt_text(r, 7)),
        });
    }

    // Constraints, one row per key column (one row for a CHECK).
    let con_rows = query(
        conn,
        &format!(
            "SELECT c.relname, con.conname, con.contype, a.attname,
                    fn.nspname, fc.relname, fa.attname,
                    pg_catalog.pg_get_expr(con.conbin, con.conrelid, true)
             FROM pg_catalog.pg_constraint con
             JOIN pg_catalog.pg_class c ON c.oid = con.conrelid
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN LATERAL unnest(
                 CASE WHEN con.contype = 'c' THEN NULL ELSE con.conkey END,
                 con.confkey) WITH ORDINALITY AS k(attnum, fattnum, ord) ON true
             LEFT JOIN pg_catalog.pg_attribute a
                    ON a.attrelid = con.conrelid AND a.attnum = k.attnum
             LEFT JOIN pg_catalog.pg_class fc ON fc.oid = con.confrelid
             LEFT JOIN pg_catalog.pg_namespace fn ON fn.oid = fc.relnamespace
             LEFT JOIN pg_catalog.pg_attribute fa
                    ON fa.attrelid = con.confrelid AND fa.attnum = k.fattnum
             WHERE n.nspname = {s} AND {TABLE_KINDS}{filter}
               AND con.contype IN ('p', 'u', 'f', 'c')
             ORDER BY c.relname, con.conname, k.ord"
        ),
    )
    .await?;
    for r in &con_rows {
        let Some(ix) = find_table(&tables, &text(r, 0)) else {
            continue;
        };
        let name = text(r, 1);
        let contype = text(r, 2);
        let column = opt_text(r, 3);
        let constraints = &mut tables[ix].constraints;
        let existing = constraints.iter_mut().rev().find(|c| c.name == name);
        if let Some(c) = existing {
            match &mut c.kind {
                ConstraintKind::PrimaryKey { columns } | ConstraintKind::Unique { columns } => {
                    columns.extend(column);
                }
                ConstraintKind::ForeignKey {
                    columns,
                    ref_columns,
                    ..
                } => {
                    columns.extend(column);
                    ref_columns.extend(opt_text(r, 6));
                }
                ConstraintKind::Check { .. } => {}
            }
            continue;
        }
        let kind = match contype.as_str() {
            "p" => ConstraintKind::PrimaryKey {
                columns: column.into_iter().collect(),
            },
            "u" => ConstraintKind::Unique {
                columns: column.into_iter().collect(),
            },
            "f" => {
                let ref_schema = text(r, 4);
                ConstraintKind::ForeignKey {
                    columns: column.into_iter().collect(),
                    ref_schema: (ref_schema != schema).then_some(ref_schema),
                    ref_table: text(r, 5),
                    ref_columns: opt_text(r, 6).into_iter().collect(),
                }
            }
            _ => ConstraintKind::Check {
                expression: text(r, 7),
            },
        };
        constraints.push(Constraint { name, kind });
    }

    // Indexes that do not back a constraint. `indnkeyatts` excludes INCLUDE
    // columns; attnum 0 is an expression.
    let idx_rows = query(
        conn,
        &format!(
            "SELECT c.relname, i.relname, ix.indisunique, a.attname,
                    ix.indexprs IS NOT NULL OR ix.indpred IS NOT NULL
             FROM pg_catalog.pg_index ix
             JOIN pg_catalog.pg_class i ON i.oid = ix.indexrelid
             JOIN pg_catalog.pg_class c ON c.oid = ix.indrelid
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             CROSS JOIN LATERAL unnest(ix.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
             LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum
             WHERE n.nspname = {s} AND {TABLE_KINDS}{filter}
               AND k.ord <= ix.indnkeyatts
               AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint con
                               WHERE con.conindid = ix.indexrelid
                                 AND con.contype IN ('p', 'u', 'x'))
             ORDER BY c.relname, i.relname, k.ord"
        ),
    )
    .await?;
    let mut skipped: Vec<(usize, String)> = Vec::new();
    for r in &idx_rows {
        let Some(ix) = find_table(&tables, &text(r, 0)) else {
            continue;
        };
        let name = text(r, 1);
        let column = opt_text(r, 3);
        let complex = boolean(r, 4) || column.is_none();
        let indexes = &mut tables[ix].indexes;
        if complex {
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
                unique: boolean(r, 2),
            }),
        }
    }

    for t in &mut tables {
        finish_table(t);
    }
    Ok(tables)
}

async fn views(conn: &dyn Connection, schema: &str) -> Result<Vec<View>> {
    let rows = query(
        conn,
        &format!(
            "SELECT c.relname, c.relkind = 'm', pg_catalog.pg_get_viewdef(c.oid, true)
             FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = {} AND c.relkind IN ('v', 'm')",
            lit(schema)
        ),
    )
    .await?;
    let mut views: Vec<View> = rows
        .iter()
        .map(|r| View {
            name: text(r, 0),
            materialized: boolean(r, 1),
            definition: clean_viewdef(&text(r, 2)),
        })
        .collect();
    views.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(views)
}

/// `pg_get_viewdef` output starts with a space and ends with `;`.
fn clean_viewdef(def: &str) -> String {
    def.trim().trim_end_matches(';').trim_end().to_string()
}

async fn sequences(conn: &dyn Connection, schema: &str) -> Result<Vec<Sequence>> {
    let rows = query(
        conn,
        &format!(
            "SELECT c.relname, pg_catalog.format_type(sq.seqtypid, NULL)
             FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_catalog.pg_sequence sq ON sq.seqrelid = c.oid
             WHERE n.nspname = {} AND c.relkind = 'S'
               AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend dep
                               WHERE dep.classid = 'pg_catalog.pg_class'::regclass
                                 AND dep.objid = c.oid
                                 AND dep.refclassid = 'pg_catalog.pg_class'::regclass
                                 AND dep.deptype IN ('a', 'i'))",
            lit(schema)
        ),
    )
    .await?;
    let mut seqs: Vec<Sequence> = rows
        .iter()
        .map(|r| Sequence {
            name: text(r, 0),
            data_type: opt_text(r, 1),
        })
        .collect();
    seqs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(seqs)
}

async fn routines(conn: &dyn Connection, schema: &str) -> Result<Vec<Routine>> {
    let rows = query(
        conn,
        &format!(
            "SELECT p.proname, p.prokind,
                    pg_catalog.pg_get_function_identity_arguments(p.oid),
                    pg_catalog.pg_get_function_result(p.oid),
                    pg_catalog.pg_get_functiondef(p.oid)
             FROM pg_catalog.pg_proc p
             JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = {} AND p.prokind IN ('f', 'p')
               AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend dep
                               WHERE dep.classid = 'pg_catalog.pg_proc'::regclass
                                 AND dep.objid = p.oid AND dep.deptype = 'e')",
            lit(schema)
        ),
    )
    .await?;
    let mut routines: Vec<Routine> = rows.iter().map(routine).collect();
    routines.sort_by(|a, b| (&a.name, &a.signature).cmp(&(&b.name, &b.signature)));
    Ok(routines)
}

fn routine(r: &Row) -> Routine {
    let name = text(r, 0);
    let kind = if text(r, 1) == "p" {
        RoutineKind::Procedure
    } else {
        RoutineKind::Function
    };
    let mut signature = format!("{name}({})", text(r, 2));
    if kind == RoutineKind::Function
        && let Some(result) = opt_text(r, 3)
    {
        signature.push_str(&format!(" RETURNS {result}"));
    }
    Routine {
        name,
        kind,
        signature,
        body: text(r, 4).trim_end().to_string(),
    }
}

async fn triggers(conn: &dyn Connection, schema: &str) -> Result<Vec<Trigger>> {
    let rows = query(
        conn,
        &format!(
            "SELECT t.tgname, c.relname, pg_catalog.pg_get_triggerdef(t.oid, true)
             FROM pg_catalog.pg_trigger t
             JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = {} AND NOT t.tgisinternal AND NOT c.relispartition",
            lit(schema)
        ),
    )
    .await?;
    let mut triggers: Vec<Trigger> = rows
        .iter()
        .map(|r| Trigger {
            name: text(r, 0),
            table: text(r, 1),
            definition: text(r, 2),
        })
        .collect();
    triggers.sort_by(|a, b| (&a.table, &a.name).cmp(&(&b.table, &b.name)));
    Ok(triggers)
}
