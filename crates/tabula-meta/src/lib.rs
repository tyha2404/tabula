//! Database object model, disk-cache serialization, and dialect-aware DDL generation.

mod ddl;
mod diff;
mod types;

pub use ddl::{
    generate_add_constraint_ddl, generate_dml_templates, generate_drop_constraint_ddl,
    generate_drop_table_ddl, generate_table_ddl, generate_view_ddl, primary_key_columns, qual_name,
    quote_ident,
};
pub use diff::diff_table;
pub use types::map_type;

use serde::{Deserialize, Serialize};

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

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_sql::Dialect;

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
