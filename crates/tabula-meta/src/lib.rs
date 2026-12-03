//! Database object model, disk-cache serialization, and dialect-aware DDL generation.

mod diff;
mod types;

pub use diff::diff_table;
pub use types::map_type;

use serde::{Deserialize, Serialize};
use tabula_sql::Dialect;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaObjects {
    pub schema: String,
    pub tables: Vec<Table>,
    pub views: Vec<View>,
    pub sequences: Vec<Sequence>,
    pub routines: Vec<Routine>,
    pub triggers: Vec<Trigger>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
    pub indexes: Vec<Index>,
    pub constraints: Vec<Constraint>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary_key: bool,
    pub auto_increment: bool,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConstraintKind {
    PrimaryKey {
        columns: Vec<String>,
    },
    Unique {
        columns: Vec<String>,
    },
    ForeignKey {
        columns: Vec<String>,
        ref_schema: Option<String>,
        ref_table: String,
        ref_columns: Vec<String>,
    },
    Check {
        expression: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Constraint {
    pub name: String,
    pub kind: ConstraintKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    pub name: String,
    pub materialized: bool,
    pub definition: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sequence {
    pub name: String,
    pub data_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoutineKind {
    Function,
    Procedure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Routine {
    pub name: String,
    pub kind: RoutineKind,
    pub signature: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    pub name: String,
    pub table: String,
    pub definition: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmlTemplates {
    pub select: String,
    pub insert: String,
    pub update: String,
    pub delete: String,
}

fn quote_ident(dialect: Dialect, ident: &str) -> String {
    match dialect {
        Dialect::MySql => format!("`{}`", ident.replace('`', "``")),
        Dialect::Generic | Dialect::Postgres | Dialect::Sqlite => {
            format!("\"{}\"", ident.replace('"', "\"\""))
        }
    }
}

fn qual_name(dialect: Dialect, schema: Option<&str>, name: &str) -> String {
    match schema.filter(|s| !s.is_empty()) {
        Some(s) => format!("{}.{}", quote_ident(dialect, s), quote_ident(dialect, name)),
        None => quote_ident(dialect, name),
    }
}

/// Generate a `CREATE TABLE` statement (and `CREATE INDEX` statements) for `table`.
pub fn generate_table_ddl(dialect: Dialect, schema: Option<&str>, table: &Table) -> String {
    let target = qual_name(dialect, schema, &table.name);
    let mut lines = Vec::new();

    for col in &table.columns {
        let mut def = format!("    {} {}", quote_ident(dialect, &col.name), col.type_name);
        if !col.nullable {
            def.push_str(" NOT NULL");
        }
        if let Some(d) = &col.default {
            def.push_str(&format!(" DEFAULT {d}"));
        }
        if col.auto_increment && dialect == Dialect::MySql {
            def.push_str(" AUTO_INCREMENT");
        }
        lines.push(def);
    }

    let pk_cols: Vec<String> = table
        .columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| quote_ident(dialect, &c.name))
        .collect();
    if !pk_cols.is_empty()
        && !table
            .constraints
            .iter()
            .any(|c| matches!(c.kind, ConstraintKind::PrimaryKey { .. }))
    {
        lines.push(format!("    PRIMARY KEY ({})", pk_cols.join(", ")));
    }

    for c in &table.constraints {
        let cname = quote_ident(dialect, &c.name);
        let clause = match &c.kind {
            ConstraintKind::PrimaryKey { columns } => {
                let cols: Vec<String> = columns.iter().map(|n| quote_ident(dialect, n)).collect();
                format!("    CONSTRAINT {cname} PRIMARY KEY ({})", cols.join(", "))
            }
            ConstraintKind::Unique { columns } => {
                let cols: Vec<String> = columns.iter().map(|n| quote_ident(dialect, n)).collect();
                format!("    CONSTRAINT {cname} UNIQUE ({})", cols.join(", "))
            }
            ConstraintKind::ForeignKey {
                columns,
                ref_schema,
                ref_table,
                ref_columns,
            } => {
                let cols: Vec<String> = columns.iter().map(|n| quote_ident(dialect, n)).collect();
                let rcols: Vec<String> = ref_columns
                    .iter()
                    .map(|n| quote_ident(dialect, n))
                    .collect();
                let rtarget = qual_name(dialect, ref_schema.as_deref(), ref_table);
                format!(
                    "    CONSTRAINT {cname} FOREIGN KEY ({}) REFERENCES {rtarget} ({})",
                    cols.join(", "),
                    rcols.join(", ")
                )
            }
            ConstraintKind::Check { expression } => {
                format!("    CONSTRAINT {cname} CHECK ({expression})")
            }
        };
        lines.push(clause);
    }

    let mut out = format!("CREATE TABLE {target} (\n{}\n);", lines.join(",\n"));

    for idx in &table.indexes {
        let uniq = if idx.unique { "UNIQUE " } else { "" };
        let cols: Vec<String> = idx
            .columns
            .iter()
            .map(|c| quote_ident(dialect, c))
            .collect();
        out.push_str(&format!(
            "\nCREATE {uniq}INDEX {} ON {target} ({});",
            quote_ident(dialect, &idx.name),
            cols.join(", ")
        ));
    }

    out
}

/// Generate a `CREATE VIEW` or `CREATE MATERIALIZED VIEW` statement.
pub fn generate_view_ddl(dialect: Dialect, schema: Option<&str>, view: &View) -> String {
    let target = qual_name(dialect, schema, &view.name);
    let mat = if view.materialized {
        "MATERIALIZED "
    } else {
        ""
    };
    format!("CREATE {mat}VIEW {target} AS\n{};", view.definition.trim())
}

/// Generate template `SELECT`, `INSERT`, `UPDATE`, `DELETE` statements for `table`.
pub fn generate_dml_templates(
    dialect: Dialect,
    schema: Option<&str>,
    table: &Table,
) -> DmlTemplates {
    let target = qual_name(dialect, schema, &table.name);
    let cols: Vec<String> = table
        .columns
        .iter()
        .map(|c| quote_ident(dialect, &c.name))
        .collect();
    let col_list = cols.join(", ");
    let placeholders = vec!["?"; cols.len()].join(", ");

    let set_list: Vec<String> = table
        .columns
        .iter()
        .filter(|c| !c.primary_key)
        .map(|c| format!("{} = ?", quote_ident(dialect, &c.name)))
        .collect();
    let pk_where: Vec<String> = table
        .columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| format!("{} = ?", quote_ident(dialect, &c.name)))
        .collect();
    let where_clause = if pk_where.is_empty() {
        "1 = 1".to_string()
    } else {
        pk_where.join(" AND ")
    };

    DmlTemplates {
        select: format!("SELECT {col_list} FROM {target};"),
        insert: format!("INSERT INTO {target} ({col_list}) VALUES ({placeholders});"),
        update: format!(
            "UPDATE {target} SET {} WHERE {where_clause};",
            set_list.join(", ")
        ),
        delete: format!("DELETE FROM {target} WHERE {where_clause};"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_table_ddl_and_dml_for_dialects() {
        let tbl = Table {
            name: "orders".into(),
            columns: vec![
                Column {
                    name: "id".into(),
                    type_name: "integer".into(),
                    nullable: false,
                    default: None,
                    primary_key: true,
                    auto_increment: true,
                    comment: None,
                },
                Column {
                    name: "total".into(),
                    type_name: "numeric".into(),
                    nullable: false,
                    default: Some("0".into()),
                    primary_key: false,
                    auto_increment: false,
                    comment: None,
                },
            ],
            indexes: vec![Index {
                name: "idx_orders_total".into(),
                columns: vec!["total".into()],
                unique: false,
            }],
            constraints: vec![],
            comment: None,
        };

        let pg = generate_table_ddl(Dialect::Postgres, Some("public"), &tbl);
        assert!(pg.contains("CREATE TABLE \"public\".\"orders\""));
        assert!(pg.contains("PRIMARY KEY (\"id\")"));
        assert!(pg.contains("CREATE INDEX \"idx_orders_total\""));

        let my = generate_table_ddl(Dialect::MySql, Some("shop"), &tbl);
        assert!(my.contains("CREATE TABLE `shop`.`orders`"));
        assert!(my.contains("AUTO_INCREMENT"));

        let dml = generate_dml_templates(Dialect::Sqlite, None, &tbl);
        assert_eq!(dml.select, "SELECT \"id\", \"total\" FROM \"orders\";");
        assert_eq!(
            dml.update,
            "UPDATE \"orders\" SET \"total\" = ? WHERE \"id\" = ?;"
        );
    }
}
