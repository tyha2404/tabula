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

/// A foreign key, for the AI schema context (`schema.table.column` →
/// `target_schema.target_table.target_column`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiForeignKey {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub target_schema: String,
    pub target_table: String,
    pub target_column: String,
}

/// The schema description sent with a question, and how much of the
/// database it covers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SchemaContext {
    pub text: String,
    pub tables_sent: usize,
    pub tables_total: usize,
}

/// Lowercase words of `text` (letters, digits, `_`), plus the parts of
/// `snake_case` words.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
    {
        let word = word.to_lowercase();
        if word.contains('_') {
            out.extend(word.split('_').filter(|p| p.len() > 1).map(str::to_owned));
        }
        out.push(word);
    }
    out
}

/// Same word, ignoring a plural `s` / `es`.
fn same_word(a: &str, b: &str) -> bool {
    let stem = |w: &str| -> String {
        if let Some(s) = w.strip_suffix("ies") {
            format!("{s}y")
        } else if let Some(s) = w
            .strip_suffix("es")
            .filter(|s| s.ends_with(['s', 'x', 'h']))
        {
            s.to_owned()
        } else {
            w.strip_suffix('s').unwrap_or(w).to_owned()
        }
    };
    a == b || (a.len() > 2 && b.len() > 2 && stem(a) == stem(b))
}

/// Describe the tables of `schemas` (every loaded schema when empty) for an
/// LLM prompt: columns with types, primary keys and foreign keys. Never row
/// data.
///
/// When the database has more than `max_tables` tables, the ones whose
/// names or columns appear in `hints` (the question and the recent
/// conversation) come first, then their foreign-key neighbours; the rest
/// fill the remaining room in catalog order.
pub fn build_focused_schema_context(
    catalog: &Catalog,
    schemas: &[&str],
    foreign_keys: &[AiForeignKey],
    hints: &str,
    max_tables: usize,
) -> SchemaContext {
    let tables: Vec<(&str, &crate::TableMeta)> = catalog
        .schemas
        .iter()
        .filter(|s| schemas.is_empty() || schemas.contains(&s.name.as_str()))
        .flat_map(|s| s.tables.iter().flatten().map(move |t| (s.name.as_str(), t)))
        .collect();
    let total = tables.len();
    let chosen: Vec<usize> = if total <= max_tables {
        (0..total).collect()
    } else {
        let hint_words = words(hints);
        let mentions = |w: &str| hint_words.iter().any(|h| same_word(h, w));
        let mut scores: Vec<i64> = tables
            .iter()
            .map(|(_, t)| {
                let name = t.name.to_lowercase();
                let mut score = 0;
                if mentions(&name) {
                    score += 10;
                }
                score += 4 * words(&name)
                    .iter()
                    .filter(|p| **p != name && mentions(p))
                    .count() as i64;
                score += t
                    .columns
                    .iter()
                    .filter(|c| mentions(&c.name.to_lowercase()))
                    .count()
                    .min(5) as i64;
                score
            })
            .collect();
        // One hop along foreign keys from every relevant table.
        let index = |schema: &str, table: &str| {
            tables
                .iter()
                .position(|(s, t)| *s == schema && t.name == table)
        };
        let base = scores.clone();
        for fk in foreign_keys {
            let (Some(a), Some(b)) = (
                index(&fk.schema, &fk.table),
                index(&fk.target_schema, &fk.target_table),
            ) else {
                continue;
            };
            if base[a] > 0 {
                scores[b] += 3;
            }
            if base[b] > 0 {
                scores[a] += 3;
            }
        }
        let mut order: Vec<usize> = (0..total).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(scores[i]));
        order.truncate(max_tables);
        order.sort_unstable();
        order
    };

    let mut text = String::new();
    for &i in &chosen {
        let (schema, table) = tables[i];
        let cols: Vec<String> = table
            .columns
            .iter()
            .map(|c| {
                let mut col = format!("{} {}", c.name, c.type_name);
                if c.primary_key {
                    col.push_str(" PK");
                }
                if let Some(fk) = foreign_keys
                    .iter()
                    .find(|fk| fk.schema == schema && fk.table == table.name && fk.column == c.name)
                {
                    col.push_str(&format!(
                        " → {}.{}.{}",
                        fk.target_schema, fk.target_table, fk.target_column
                    ));
                }
                col
            })
            .collect();
        text.push_str(&format!(
            "{schema}.{}{} ({})\n",
            table.name,
            if table.view { " [view]" } else { "" },
            cols.join(", ")
        ));
    }
    if chosen.len() < total {
        text.push_str(&format!(
            "({} more tables not shown; ask the user for their names if needed)\n",
            total - chosen.len()
        ));
    }
    SchemaContext {
        text,
        tables_sent: chosen.len(),
        tables_total: total,
    }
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

    fn table(name: &str, cols: &[&str]) -> TableMeta {
        TableMeta {
            name: name.into(),
            view: false,
            columns: cols
                .iter()
                .map(|c| ColumnMeta {
                    name: (*c).into(),
                    type_name: "int".into(),
                    nullable: true,
                    primary_key: *c == "id",
                })
                .collect(),
        }
    }

    fn shop() -> Catalog {
        Catalog {
            default_schema: Some("public".into()),
            schemas: vec![
                SchemaMeta {
                    name: "public".into(),
                    tables: Some(vec![
                        table("audit_log", &["id", "at"]),
                        table("customers", &["id", "name"]),
                        table("orders", &["id", "customer_id", "total"]),
                        table("settings", &["id", "key"]),
                        table("sessions", &["id", "token"]),
                    ]),
                },
                SchemaMeta {
                    name: "billing".into(),
                    tables: Some(vec![table("invoices", &["id", "order_id"])]),
                },
                SchemaMeta {
                    name: "not_loaded".into(),
                    tables: None,
                },
            ],
        }
    }

    fn fk(table: &str, column: &str, target: &str) -> AiForeignKey {
        AiForeignKey {
            schema: "public".into(),
            table: table.into(),
            column: column.into(),
            target_schema: "public".into(),
            target_table: target.into(),
            target_column: "id".into(),
        }
    }

    #[test]
    fn focused_context_sends_everything_when_it_fits() {
        let fks = [fk("orders", "customer_id", "customers")];
        let ctx = build_focused_schema_context(&shop(), &[], &fks, "", 50);
        assert_eq!((ctx.tables_sent, ctx.tables_total), (6, 6));
        assert!(ctx.text.contains(
            "public.orders (id int PK, customer_id int → public.customers.id, total int)"
        ));
        assert!(ctx.text.contains("billing.invoices"));
        assert!(!ctx.text.contains("more tables"));
    }

    #[test]
    fn focused_context_is_limited_to_the_schemas_in_scope() {
        let ctx = build_focused_schema_context(&shop(), &["billing"], &[], "", 50);
        assert_eq!((ctx.tables_sent, ctx.tables_total), (1, 1));
        assert!(ctx.text.starts_with("billing.invoices"));
    }

    #[test]
    fn focused_context_prefers_mentioned_tables_and_their_neighbours() {
        let fks = [fk("orders", "customer_id", "customers")];
        // "order" (singular) still matches `orders`; `customers` comes in
        // through the foreign key.
        let ctx =
            build_focused_schema_context(&shop(), &["public"], &fks, "total of each order", 2);
        assert_eq!((ctx.tables_sent, ctx.tables_total), (2, 5));
        assert!(ctx.text.contains("public.orders"));
        assert!(ctx.text.contains("public.customers"));
        assert!(!ctx.text.contains("audit_log"));
        assert!(ctx.text.contains("3 more tables not shown"));
    }

    #[test]
    fn plural_forms_match() {
        assert!(same_word("category", "categories"));
        assert!(same_word("box", "boxes"));
        assert!(same_word("order", "orders"));
        assert!(!same_word("id", "is"));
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
