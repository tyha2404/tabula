//! Minimal `ALTER TABLE` diffing between two [`Table`] definitions.

use std::collections::HashMap;

use tabula_sql::Dialect;

use crate::{Column, Table, quote_ident};

/// Generate minimal `ALTER TABLE` statements to transform `old` into `new`.
pub fn diff_table(dialect: Dialect, schema: Option<&str>, old: &Table, new: &Table) -> Vec<String> {
    let target = crate::qual_name(dialect, schema, &new.name);
    let mut stmts = Vec::new();

    if old.name != new.name {
        let old_target = crate::qual_name(dialect, schema, &old.name);
        stmts.push(format!(
            "ALTER TABLE {old_target} RENAME TO {};",
            quote_ident(dialect, &new.name)
        ));
    }

    let old_cols: HashMap<&str, &Column> =
        old.columns.iter().map(|c| (c.name.as_str(), c)).collect();
    let new_cols: HashMap<&str, &Column> =
        new.columns.iter().map(|c| (c.name.as_str(), c)).collect();

    for col in &old.columns {
        if !new_cols.contains_key(col.name.as_str()) {
            stmts.push(format!(
                "ALTER TABLE {target} DROP COLUMN {};",
                quote_ident(dialect, &col.name)
            ));
        }
    }

    for col in &new.columns {
        if !old_cols.contains_key(col.name.as_str()) {
            let mut def = format!("{} {}", quote_ident(dialect, &col.name), col.type_name);
            if !col.nullable {
                def.push_str(" NOT NULL");
            }
            if let Some(d) = &col.default {
                def.push_str(&format!(" DEFAULT {d}"));
            }
            stmts.push(format!("ALTER TABLE {target} ADD COLUMN {def};"));
        }
    }

    stmts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_added_and_dropped_columns() {
        let old = Table {
            name: "users".into(),
            columns: vec![Column {
                name: "id".into(),
                type_name: "integer".into(),
                nullable: false,
                default: None,
                primary_key: true,
                auto_increment: false,
                comment: None,
            }],
            indexes: vec![],
            constraints: vec![],
            comment: None,
        };
        let new = Table {
            name: "users".into(),
            columns: vec![Column {
                name: "email".into(),
                type_name: "text".into(),
                nullable: false,
                default: Some("''".into()),
                primary_key: false,
                auto_increment: false,
                comment: None,
            }],
            indexes: vec![],
            constraints: vec![],
            comment: None,
        };

        let stmts = diff_table(Dialect::Postgres, Some("public"), &old, &new);
        assert_eq!(stmts.len(), 2);
        assert_eq!(
            stmts[0],
            "ALTER TABLE \"public\".\"users\" DROP COLUMN \"id\";"
        );
        assert_eq!(
            stmts[1],
            "ALTER TABLE \"public\".\"users\" ADD COLUMN \"email\" text NOT NULL DEFAULT '';"
        );
    }
}
