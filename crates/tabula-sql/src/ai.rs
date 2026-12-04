//! S18 — AI Assistant helpers: schema-only context builder (never includes row data)
//! and safety validation of generated SQL using S9 parser + analyzer.

use crate::parser::{ParsedStatement, parse_statement};
use crate::{Analysis, Catalog, Dialect, Lexer, StatementKind, Token, TokenKind, analyze, split};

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
            out.push_str(&format!(
                "{}.{} ({})\n",
                schema.name,
                table.name,
                cols.join(", ")
            ));
            count += 1;
        }
    }
    out
}

/// Validate AI-generated SQL using the S9 fault-tolerant parser and `analyze`.
///
/// The script is split into statements and every one of them is checked: it is
/// safe to preview only if each statement parses cleanly and is a read-only
/// query. Anything else (DML, DDL, data-modifying CTEs, `SELECT ... INTO`,
/// procedure calls, statements that cannot be classified, an empty script)
/// makes the whole script unsafe. `analysis` describes the first unsafe
/// statement, or the first statement when all are safe.
pub fn validate_generated_sql(sql: &str, dialect: Dialect) -> AiSqlValidation {
    let statements = split(sql, dialect);
    let mut syntax_errors = Vec::new();
    let mut first: Option<Analysis> = None;
    let mut first_unsafe: Option<Analysis> = None;
    for stmt in &statements {
        let parsed = parse_statement(&stmt.text, dialect);
        let analysis = analyze(&stmt.text, dialect);
        let read_only = is_read_only(&stmt.text, dialect, &parsed, &analysis);
        syntax_errors.extend(parsed.errors.into_iter().map(|e| e.message));
        if !read_only && first_unsafe.is_none() {
            first_unsafe = Some(analysis.clone());
        }
        first.get_or_insert(analysis);
    }
    let all_read_only = first_unsafe.is_none() && !statements.is_empty();
    let analysis = first_unsafe
        .or(first)
        .unwrap_or_else(|| analyze(sql, dialect));
    let is_safe_to_preview = syntax_errors.is_empty() && all_read_only;
    AiSqlValidation {
        analysis,
        syntax_errors,
        is_safe_to_preview,
    }
}

/// Whether one statement only reads data.
fn is_read_only(
    sql: &str,
    dialect: Dialect,
    parsed: &ParsedStatement,
    analysis: &Analysis,
) -> bool {
    if analysis.kind != StatementKind::Query || analysis.modifies || analysis.danger.is_some() {
        return false;
    }
    // Every query block (CTE bodies, subqueries) must be a read as well:
    // `WITH x AS (DELETE ... RETURNING *) SELECT ...` modifies data.
    let writes = ["INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "UPSERT"];
    if parsed
        .scopes
        .iter()
        .any(|s| writes.contains(&s.keyword.as_str()))
    {
        return false;
    }
    let tokens: Vec<Token> = Lexer::new(sql, dialect)
        .filter(|t| !t.is_trivia())
        .collect();
    let word = |i: usize| {
        tokens
            .get(i)
            .filter(|t| t.kind == TokenKind::Word)
            .map(|t| t.text(sql).to_ascii_uppercase())
            .unwrap_or_default()
    };
    // A statement keyword right after `(` that the parser did not open a block for.
    for i in 1..tokens.len() {
        if tokens[i - 1].kind == TokenKind::Punct
            && tokens[i - 1].text(sql) == "("
            && writes.contains(&word(i).as_str())
        {
            return false;
        }
    }
    match analysis.keyword.as_str() {
        // SELECT ... INTO creates a table / writes a file or variables.
        "SELECT" => !(0..tokens.len()).any(|i| word(i) == "INTO"),
        // EXPLAIN ANALYZE runs the statement: it must be read-only itself.
        "EXPLAIN" => {
            let inner = (1..tokens.len()).find(|&i| {
                matches!(
                    word(i).as_str(),
                    "SELECT"
                        | "WITH"
                        | "VALUES"
                        | "TABLE"
                        | "INSERT"
                        | "UPDATE"
                        | "DELETE"
                        | "MERGE"
                )
            });
            match inner {
                Some(i) => {
                    let rest = &sql[tokens[i].range.start..];
                    let inner_parsed = parse_statement(rest, dialect);
                    let inner_analysis = analyze(rest, dialect);
                    is_read_only(rest, dialect, &inner_parsed, &inner_analysis)
                }
                None => true,
            }
        }
        _ => true,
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

    #[test]
    fn every_statement_must_be_read_only() {
        let safe = |sql: &str| validate_generated_sql(sql, Dialect::Postgres).is_safe_to_preview;
        assert!(!safe("SELECT 1; DELETE FROM users"));
        assert!(!safe("SELECT id FROM users; DROP TABLE users"));
        assert!(!safe("SELECT 1; UPDATE users SET id = 1 WHERE id = 2"));
        assert!(!safe("INSERT INTO users VALUES (1)"));
        assert!(!safe(
            "WITH x AS (DELETE FROM users RETURNING *) SELECT * FROM x"
        ));
        assert!(!safe("CALL do_things()"));
        assert!(!safe(""));
        assert!(!safe("SELECT * INTO backup FROM users"));
        assert!(!safe("EXPLAIN ANALYZE DELETE FROM users WHERE id = 1"));
        assert!(safe("EXPLAIN ANALYZE SELECT * FROM users"));
        assert!(safe("SELECT 1; SELECT id FROM users;"));
        assert!(safe("WITH c AS (SELECT id FROM users) SELECT * FROM c"));
        let v = validate_generated_sql("SELECT 1; DELETE FROM users", Dialect::Postgres);
        assert_eq!(v.analysis.keyword, "DELETE");
    }
}
