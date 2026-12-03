//! S18 — AI Assistant helpers: schema-only context builder (never includes row data)
//! and safety validation of generated SQL using S9 parser + analyzer.

use crate::parser::parse_statement;
use crate::{Analysis, Catalog, Dialect, analyze};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiSqlValidation {
    pub analysis: Analysis,
    pub syntax_errors: Vec<String>,
    pub is_safe_to_preview: bool,
}

/// Build a compact schema-only context string for LLM prompts (no row data).
pub fn build_schema_context(catalog: &Catalog, max_tables: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for schema in &catalog.schemas {
        for table in schema.tables.as_deref().unwrap_or(&[]) {
            if count >= max_tables {
                return out;
            }
            let cols: Vec<String> = table
                .columns
                .iter()
                .map(|c| format!("{}: {}", c.name, c.type_name))
                .collect();
            out.push_str(&format!("{}.{} ({})\n", schema.name, table.name, cols.join(", ")));
            count += 1;
        }
    }
    out
}

/// Validate AI-generated SQL using the S9 fault-tolerant parser and `analyze`.
pub fn validate_generated_sql(sql: &str, dialect: Dialect) -> AiSqlValidation {
    let parsed = parse_statement(sql, dialect);
    let analysis = analyze(sql, dialect);
    let syntax_errors: Vec<String> = parsed.errors.into_iter().map(|e| e.message).collect();
    let is_safe_to_preview = syntax_errors.is_empty() && analysis.danger.is_none();
    AiSqlValidation {
        analysis,
        syntax_errors,
        is_safe_to_preview,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ColumnMeta, SchemaMeta, TableMeta};

    #[test]
    fn validates_ai_sql_and_builds_schema_context() {
        let cat = Catalog {
            default_schema: Some("public".into()),
            schemas: vec![SchemaMeta {
                name: "public".into(),
                tables: Some(vec![TableMeta {
                    name: "users".into(),
                    view: false,
                    columns: vec![ColumnMeta {
                        name: "id".into(),
                        type_name: "int4".into(),
                        nullable: false,
                        primary_key: true,
                    }],
                }]),
            }],
        };
        let ctx = build_schema_context(&cat, 10);
        assert!(ctx.contains("public.users (id: int4)"));

        let safe = validate_generated_sql("SELECT id FROM users", Dialect::Postgres);
        assert!(safe.is_safe_to_preview);

        let dangerous = validate_generated_sql("DROP TABLE users", Dialect::Postgres);
        assert!(!dangerous.is_safe_to_preview);
    }
}
