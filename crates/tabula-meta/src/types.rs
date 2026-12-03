//! Cross-dialect SQL type mapping (PostgreSQL ⇄ MySQL ⇄ SQLite).

use tabula_sql::Dialect;

/// Map a column type name from `from` dialect to `to` dialect.
pub fn map_type(from: Dialect, to: Dialect, type_name: &str) -> String {
    if from == to {
        return type_name.to_string();
    }
    let lower = type_name.trim().to_ascii_lowercase();
    let base = lower.split('(').next().unwrap_or(&lower).trim();

    match to {
        Dialect::Postgres => match base {
            "tinyint" | "smallint" | "int2" => "smallint".into(),
            "int" | "integer" | "mediumint" | "int4" => "integer".into(),
            "bigint" | "int8" => "bigint".into(),
            "float" | "real" | "float4" => "real".into(),
            "double" | "double precision" | "float8" => "double precision".into(),
            "decimal" | "numeric" => "numeric".into(),
            "bit" | "bool" | "boolean" => "boolean".into(),
            "blob" | "tinyblob" | "mediumblob" | "longblob" | "bytea" | "binary" | "varbinary" => {
                "bytea".into()
            }
            "json" | "jsonb" => "jsonb".into(),
            "datetime" | "timestamp" => "timestamp".into(),
            "date" => "date".into(),
            "time" => "time".into(),
            _ => "text".into(),
        },
        Dialect::MySql => match base {
            "smallint" | "int2" => "SMALLINT".into(),
            "int" | "integer" | "int4" => "INT".into(),
            "bigint" | "int8" => "BIGINT".into(),
            "real" | "float4" => "FLOAT".into(),
            "double precision" | "float8" | "double" => "DOUBLE".into(),
            "numeric" | "decimal" => "DECIMAL(18, 4)".into(),
            "bool" | "boolean" => "TINYINT(1)".into(),
            "bytea" | "blob" => "LONGBLOB".into(),
            "json" | "jsonb" => "JSON".into(),
            "timestamp" | "timestamptz" | "datetime" => "DATETIME".into(),
            "date" => "DATE".into(),
            "time" => "TIME".into(),
            "varchar" | "character varying" => "VARCHAR(255)".into(),
            _ => "LONGTEXT".into(),
        },
        Dialect::Sqlite | Dialect::Generic => match base {
            "tinyint" | "smallint" | "int" | "integer" | "mediumint" | "bigint" | "int2"
            | "int4" | "int8" | "bool" | "boolean" => "INTEGER".into(),
            "real" | "float" | "double" | "double precision" | "float4" | "float8" | "numeric"
            | "decimal" => "REAL".into(),
            "bytea" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary" => {
                "BLOB".into()
            }
            _ => "TEXT".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_types_across_dialects() {
        assert_eq!(
            map_type(Dialect::MySql, Dialect::Postgres, "varchar(100)"),
            "text"
        );
        assert_eq!(
            map_type(Dialect::Postgres, Dialect::MySql, "boolean"),
            "TINYINT(1)"
        );
        assert_eq!(
            map_type(Dialect::Postgres, Dialect::Sqlite, "bigint"),
            "INTEGER"
        );
    }
}
