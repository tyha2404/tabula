//! Query rewriting for server-side filtering, sorting, and pagination.

use crate::{Dialect, Lexer, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    pub column: String,
    pub direction: SortDirection,
}

/// A column filter operator. Mirrors the result grid's column filters: the
/// twelve condition operators plus a value list (the grid's checklist filter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterOp {
    /// Case-insensitive substring match (`ILIKE` on PostgreSQL).
    Contains,
    NotContains,
    Equals,
    NotEquals,
    StartsWith,
    EndsWith,
    /// `>`
    Gt,
    /// `>=`
    Gte,
    /// `<`
    Lt,
    /// `<=`
    Lte,
    IsNull,
    IsNotNull,
    /// JSON document has the path in `value` (`a.b.0`), or, written
    /// `a.b = x`, the path holds `x` (compared as text).
    JsonPath,
    /// Array (PostgreSQL array or JSON array) has an element equal to
    /// `value`.
    HasItem,
    /// Keep rows whose value is one of these; `None` stands for NULL, so the
    /// grid's checklist filter maps to `(col IS NULL OR col IN (...))`.
    /// `ColumnFilterSpec::value` is ignored. An empty list matches no rows.
    In(Vec<Option<String>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnFilterSpec {
    pub column: String,
    pub op: FilterOp,
    /// Comparison value (ignored by `IsNull`, `IsNotNull` and `In`).
    pub value: String,
}

fn quote_ident(dialect: Dialect, ident: &str) -> String {
    match dialect {
        Dialect::MySql => format!("`{}`", ident.replace('`', "``")),
        Dialect::Generic | Dialect::Postgres | Dialect::Sqlite => {
            format!("\"{}\"", ident.replace('"', "\"\""))
        }
    }
}

/// A string literal that is safe to splice into SQL for `dialect`.
///
/// - MySQL interprets backslash escapes inside strings by default, so doubling
///   quotes is not enough (`\'` would end the literal early). Backslashes, NUL,
///   CR/LF and Ctrl-Z are escaped as well. Quotes are doubled (never `\'`), so
///   the literal also stays a single literal under `NO_BACKSLASH_ESCAPES`.
/// - PostgreSQL: with `standard_conforming_strings` on (the default) only
///   quotes need doubling. A value containing a backslash is emitted as an
///   `E'...'` string with backslashes doubled, which reads the same whatever
///   that setting is.
/// - SQLite and generic SQL have no backslash escapes.
fn quote_literal(dialect: Dialect, value: &str) -> String {
    match dialect {
        Dialect::MySql => {
            let mut out = String::with_capacity(value.len() + 2);
            out.push('\'');
            for c in value.chars() {
                match c {
                    '\'' => out.push_str("''"),
                    '\\' => out.push_str("\\\\"),
                    '\0' => out.push_str("\\0"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\u{1a}' => out.push_str("\\Z"),
                    c => out.push(c),
                }
            }
            out.push('\'');
            out
        }
        Dialect::Postgres if value.contains('\\') => {
            format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
        }
        Dialect::Postgres | Dialect::Sqlite | Dialect::Generic => {
            format!("'{}'", value.replace('\'', "''"))
        }
    }
}

/// Escape character for `LIKE` patterns. `!` works in `ESCAPE '!'` on every
/// dialect (a backslash does not: `ESCAPE '\'` is a syntax error on MySQL).
const LIKE_ESCAPE: char = '!';

fn like_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '%' | '_' | LIKE_ESCAPE) {
            out.push(LIKE_ESCAPE);
        }
        out.push(c);
    }
    out
}

fn like_expr(dialect: Dialect, col_sql: &str, pattern: &str, negated: bool) -> String {
    let not = if negated { "NOT " } else { "" };
    // Text matching has to work on any column type: PostgreSQL has no LIKE for
    // integers, dates, ... so cast. MySQL and SQLite convert implicitly.
    let (target, op) = match dialect {
        Dialect::Postgres => (format!("CAST({col_sql} AS TEXT)"), "ILIKE"),
        _ => (col_sql.to_string(), "LIKE"),
    };
    format!(
        "{target} {not}{op} {} ESCAPE '{LIKE_ESCAPE}'",
        quote_literal(dialect, pattern)
    )
}

/// `value` (trimmed) if it is a plain decimal number, so it is safe to splice
/// as a numeric literal.
fn numeric_literal(value: &str) -> Option<&str> {
    let v = value.trim();
    let body = v.strip_prefix(['-', '+']).unwrap_or(v);
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let ok = (!int.is_empty() || !frac.is_empty())
        && digits(int)
        && digits(frac)
        && exponent.is_none_or(|e| {
            let e = e.strip_prefix(['-', '+']).unwrap_or(e);
            !e.is_empty() && digits(e)
        });
    ok.then_some(v)
}

/// SQLite compares values by storage class: an INTEGER is always less than
/// any TEXT, and the expression columns of a subquery have no affinity that
/// would convert a quoted literal. So when the value looks numeric, compare
/// numerically against stored numbers and textually against everything else.
fn sqlite_typed(col: &str, numeric: String, text: String) -> String {
    format!("CASE WHEN typeof({col}) IN ('integer', 'real') THEN {numeric} ELSE {text} END")
}

fn compare(dialect: Dialect, col: &str, op: &str, value: &str) -> String {
    let text = format!("{col} {op} {}", quote_literal(dialect, value));
    match numeric_literal(value) {
        Some(n) if dialect == Dialect::Sqlite => sqlite_typed(col, format!("{col} {op} {n}"), text),
        _ => text,
    }
}

fn in_list(dialect: Dialect, col: &str, values: &[&str]) -> String {
    let join =
        |f: &dyn Fn(&str) -> String| values.iter().map(|v| f(v)).collect::<Vec<_>>().join(", ");
    let text = format!("{col} IN ({})", join(&|v| quote_literal(dialect, v)));
    let numbers: Option<Vec<&str>> = values.iter().map(|v| numeric_literal(v)).collect();
    match numbers {
        Some(numbers) if dialect == Dialect::Sqlite => {
            sqlite_typed(col, format!("{col} IN ({})", numbers.join(", ")), text)
        }
        _ => text,
    }
}

/// `a.b.0 = x` → (`["a","b","0"]`, `Some("x")`); `a.b` → (path, `None`).
/// A leading `$` / `$.` and surrounding spaces are ignored.
pub fn split_json_filter(value: &str) -> (Vec<String>, Option<String>) {
    let (path, wanted) = match value.split_once('=') {
        Some((p, v)) => (p, Some(v.trim().trim_matches('"').to_owned())),
        None => (value, None),
    };
    let path = path.trim().trim_start_matches('$').trim_start_matches('.');
    let segments = path
        .split('.')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    (segments, wanted)
}

fn json_path_sql(dialect: Dialect, col: &str, value: &str) -> String {
    let (path, wanted) = split_json_filter(value);
    let extracted = match dialect {
        Dialect::Postgres | Dialect::Generic => {
            let items: Vec<String> = path
                .iter()
                .map(|p| format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\"")))
                .collect();
            format!(
                "(CAST({col} AS jsonb) #>> {})",
                quote_literal(dialect, &format!("{{{}}}", items.join(",")))
            )
        }
        Dialect::MySql | Dialect::Sqlite => {
            let mut jp = String::from("$");
            for p in &path {
                if p.chars().all(|c| c.is_ascii_digit()) {
                    jp.push_str(&format!("[{p}]"));
                } else {
                    jp.push_str(&format!(".\"{}\"", p.replace('"', "\\\"")));
                }
            }
            let lit = quote_literal(dialect, &jp);
            if dialect == Dialect::MySql {
                format!("JSON_UNQUOTE(JSON_EXTRACT({col}, {lit}))")
            } else {
                format!("json_extract({col}, {lit})")
            }
        }
    };
    match wanted {
        Some(w) => format!("{extracted} = {}", quote_literal(dialect, &w)),
        None => format!("{extracted} IS NOT NULL"),
    }
}

fn has_item_sql(dialect: Dialect, col: &str, value: &str) -> String {
    let lit = quote_literal(dialect, value.trim());
    match dialect {
        // Arrays of any element type compare as text; JSON arrays by element.
        Dialect::Postgres | Dialect::Generic => format!(
            "(CASE WHEN pg_typeof({col})::text LIKE '%[]' \
             THEN {lit} = ANY(CAST(CAST({col} AS text) AS text[])) \
             ELSE jsonb_typeof(CAST(CAST({col} AS text) AS jsonb)) = 'array' AND EXISTS \
             (SELECT 1 FROM jsonb_array_elements_text(CAST(CAST({col} AS text) AS jsonb)) e \
             WHERE e = {lit}) END)"
        ),
        // A string element, or a number / literal typed as JSON.
        Dialect::MySql => format!(
            "(JSON_CONTAINS({col}, JSON_QUOTE({lit})) OR \
             JSON_CONTAINS({col}, IF(JSON_VALID({lit}), {lit}, JSON_QUOTE({lit}))))"
        ),
        Dialect::Sqlite => {
            format!("EXISTS (SELECT 1 FROM json_each({col}) WHERE CAST(value AS TEXT) = {lit})")
        }
    }
}

fn filter_to_sql(dialect: Dialect, filter: &ColumnFilterSpec) -> String {
    let col = quote_ident(dialect, &filter.column);
    let v = filter.value.as_str();
    let like = |pattern: String, negated: bool| like_expr(dialect, &col, &pattern, negated);
    match &filter.op {
        FilterOp::IsNull => format!("{col} IS NULL"),
        FilterOp::IsNotNull => format!("{col} IS NOT NULL"),
        FilterOp::Equals => compare(dialect, &col, "=", v),
        FilterOp::NotEquals => compare(dialect, &col, "<>", v),
        FilterOp::Gt => compare(dialect, &col, ">", v),
        FilterOp::Gte => compare(dialect, &col, ">=", v),
        FilterOp::Lt => compare(dialect, &col, "<", v),
        FilterOp::Lte => compare(dialect, &col, "<=", v),
        FilterOp::Contains => like(format!("%{}%", like_escape(v)), false),
        FilterOp::NotContains => like(format!("%{}%", like_escape(v)), true),
        FilterOp::StartsWith => like(format!("{}%", like_escape(v)), false),
        FilterOp::EndsWith => like(format!("%{}", like_escape(v)), false),
        FilterOp::JsonPath => json_path_sql(dialect, &col, v),
        FilterOp::HasItem => has_item_sql(dialect, &col, v),
        FilterOp::In(values) => {
            let present: Vec<&str> = values.iter().flatten().map(String::as_str).collect();
            let has_null = values.iter().any(Option::is_none);
            match (present.is_empty(), has_null) {
                (true, false) => "1 = 0".to_string(),
                (true, true) => format!("{col} IS NULL"),
                (false, false) => in_list(dialect, &col, &present),
                (false, true) => {
                    format!("({col} IS NULL OR {})", in_list(dialect, &col, &present))
                }
            }
        }
    }
}

fn where_clause(dialect: Dialect, filters: &[ColumnFilterSpec]) -> String {
    if filters.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = filters.iter().map(|f| filter_to_sql(dialect, f)).collect();
        format!(" WHERE {}", parts.join(" AND "))
    }
}

fn order_clause(dialect: Dialect, sort: Option<&SortSpec>) -> String {
    match sort {
        Some(s) => {
            let dir = match s.direction {
                SortDirection::Asc => "ASC",
                SortDirection::Desc => "DESC",
            };
            format!(" ORDER BY {} {dir}", quote_ident(dialect, &s.column))
        }
        None => String::new(),
    }
}

fn limit_offset_clause(dialect: Dialect, limit: Option<usize>, offset: Option<usize>) -> String {
    let mut out = String::new();
    let offset = offset.filter(|&o| o > 0);
    match (limit, dialect) {
        (Some(lim), _) => out.push_str(&format!(" LIMIT {lim}")),
        // MySQL and SQLite only accept OFFSET after a LIMIT.
        (None, Dialect::MySql) if offset.is_some() => out.push_str(" LIMIT 18446744073709551615"),
        (None, Dialect::Sqlite) if offset.is_some() => out.push_str(" LIMIT -1"),
        _ => {}
    }
    if let Some(off) = offset {
        out.push_str(&format!(" OFFSET {off}"));
    }
    out
}

/// `base_sql` ready to be wrapped in a subquery: trailing semicolons removed
/// (also when a comment follows them), on lines of its own so that a trailing
/// `-- comment` cannot swallow the closing parenthesis.
fn subquery_body(dialect: Dialect, base_sql: &str) -> String {
    let is_semicolon = |t: &crate::Token| t.kind == TokenKind::Punct && t.text(base_sql) == ";";
    let tokens: Vec<_> = Lexer::new(base_sql, dialect).collect();
    let last_significant = tokens
        .iter()
        .rposition(|t| !t.is_trivia() && !is_semicolon(t));
    let mut out = String::with_capacity(base_sql.len() + 2);
    for (i, t) in tokens.iter().enumerate() {
        let trailing = last_significant.is_none_or(|last| i > last);
        if !(trailing && is_semicolon(t)) {
            out.push_str(t.text(base_sql));
        }
    }
    format!("\n{}\n", out.trim())
}

/// Wrap an arbitrary `SELECT` query with server-side `WHERE`, `ORDER BY`, `LIMIT`, and `OFFSET`.
pub fn rewrite_query(
    dialect: Dialect,
    base_sql: &str,
    filters: &[ColumnFilterSpec],
    sort: Option<&SortSpec>,
    limit: Option<usize>,
    offset: Option<usize>,
) -> String {
    format!(
        "SELECT * FROM ({}) _tabula_q{}{}{}",
        subquery_body(dialect, base_sql),
        where_clause(dialect, filters),
        order_clause(dialect, sort),
        limit_offset_clause(dialect, limit, offset)
    )
}

/// One page of `base_sql` by keyset ("seek") pagination: ordered by the
/// key columns and starting after the key of the previous page's last row.
/// Unlike `OFFSET`, the server does not read and throw away every row of the
/// earlier pages, so a deep page costs as much as the first one.
///
/// `after` holds the previous page's last key, one value per key column, as
/// text literals (the server converts them to the column types); `None`
/// fetches the first page.
pub fn rewrite_query_keyset(
    dialect: Dialect,
    base_sql: &str,
    filters: &[ColumnFilterSpec],
    key_columns: &[String],
    after: Option<&[String]>,
    limit: usize,
) -> String {
    let keys: Vec<String> = key_columns
        .iter()
        .map(|c| quote_ident(dialect, c))
        .collect();
    let mut conditions: Vec<String> = filters.iter().map(|f| filter_to_sql(dialect, f)).collect();
    if let Some(after) = after {
        let values: Vec<String> = after.iter().map(|v| quote_literal(dialect, v)).collect();
        conditions.push(if keys.len() == 1 {
            format!("{} > {}", keys[0], values[0])
        } else {
            format!("({}) > ({})", keys.join(", "), values.join(", "))
        });
    }
    let where_sql = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };
    format!(
        "SELECT * FROM ({}) _tabula_q{where_sql} ORDER BY {} LIMIT {limit}",
        subquery_body(dialect, base_sql),
        keys.join(", "),
    )
}

/// Build a direct `SELECT * FROM schema.table` query with server-side `WHERE`, `ORDER BY`, `LIMIT`, and `OFFSET`.
pub fn build_table_query(
    dialect: Dialect,
    schema: Option<&str>,
    table: &str,
    filters: &[ColumnFilterSpec],
    sort: Option<&SortSpec>,
    limit: Option<usize>,
    offset: Option<usize>,
) -> String {
    let target = match schema.filter(|s| !s.is_empty()) {
        Some(s) => format!(
            "{}.{}",
            quote_ident(dialect, s),
            quote_ident(dialect, table)
        ),
        None => quote_ident(dialect, table),
    };
    format!(
        "SELECT * FROM {target}{}{}{}",
        where_clause(dialect, filters),
        order_clause(dialect, sort),
        limit_offset_clause(dialect, limit, offset)
    )
}

/// The query of a table's data view: `SELECT *` with the condition and order
/// the user typed in the view's toolbar. A leading `WHERE` / `ORDER BY`
/// keyword and a trailing `;` are tolerated.
pub fn table_view_query(
    dialect: Dialect,
    schema: Option<&str>,
    table: &str,
    condition: &str,
    order: &str,
    limit: Option<usize>,
) -> String {
    let mut sql = build_table_query(dialect, schema, table, &[], None, None, None);
    let condition = strip_keyword(condition, &["where"]);
    if !condition.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(condition);
    }
    let order = strip_keyword(order, &["order", "by"]);
    if !order.is_empty() {
        sql.push_str(" ORDER BY ");
        sql.push_str(order);
    }
    sql.push_str(&limit_offset_clause(dialect, limit, None));
    sql
}

/// `text` trimmed, without a trailing `;` and without the leading `words`
/// (matched case-insensitively, in order).
fn strip_keyword<'a>(text: &'a str, words: &[&str]) -> &'a str {
    let mut rest = text.trim().trim_end_matches(';').trim();
    for word in words {
        let head = rest.get(..word.len());
        let boundary = rest[word.len().min(rest.len())..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace);
        if head.is_some_and(|h| h.eq_ignore_ascii_case(word)) && boundary {
            rest = rest[word.len()..].trim_start();
        } else {
            break;
        }
    }
    rest
}

/// Build a `SELECT count(*)` query for an arbitrary base query with filters applied.
pub fn build_count_query(dialect: Dialect, base_sql: &str, filters: &[ColumnFilterSpec]) -> String {
    format!(
        "SELECT count(*) FROM ({}) _tabula_c{}",
        subquery_body(dialect, base_sql),
        where_clause(dialect, filters)
    )
}

#[cfg(test)]
mod table_view_tests {
    use super::*;

    #[test]
    fn data_view_query_takes_typed_condition_and_order() {
        let q = |c: &str, o: &str| {
            table_view_query(Dialect::Postgres, Some("public"), "orders", c, o, Some(500))
        };
        assert_eq!(q("", ""), r#"SELECT * FROM "public"."orders" LIMIT 500"#);
        assert_eq!(
            q("WHERE total > 10;", "order by id DESC"),
            r#"SELECT * FROM "public"."orders" WHERE total > 10 ORDER BY id DESC LIMIT 500"#
        );
        // A column that merely starts with the keyword is kept.
        assert_eq!(
            q("whereabouts = 1", "orderly"),
            r#"SELECT * FROM "public"."orders" WHERE whereabouts = 1 ORDER BY orderly LIMIT 500"#
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyset_first_and_next_page() {
        let first = rewrite_query_keyset(
            Dialect::Postgres,
            "SELECT * FROM orders;",
            &[],
            &["id".into()],
            None,
            500,
        );
        assert_eq!(
            first,
            "SELECT * FROM (\nSELECT * FROM orders\n) _tabula_q ORDER BY \"id\" LIMIT 500"
        );
        let next = rewrite_query_keyset(
            Dialect::MySql,
            "SELECT * FROM t",
            &[ColumnFilterSpec {
                column: "kind".into(),
                op: FilterOp::Equals,
                value: "a".into(),
            }],
            &["a".into(), "b".into()],
            Some(&["1".into(), "it's".into()]),
            100,
        );
        assert!(
            next.ends_with(
                "WHERE `kind` = 'a' AND (`a`, `b`) > ('1', 'it''s') ORDER BY `a`, `b` LIMIT 100"
            ) || next.ends_with(
                "WHERE `kind` = 'a' AND (`a`, `b`) > ('1', 'it\\'s') ORDER BY `a`, `b` LIMIT 100"
            ),
            "{next}"
        );
    }

    const ALL: [Dialect; 4] = [
        Dialect::Generic,
        Dialect::Postgres,
        Dialect::MySql,
        Dialect::Sqlite,
    ];

    fn f(column: &str, op: FilterOp, value: &str) -> ColumnFilterSpec {
        ColumnFilterSpec {
            column: column.into(),
            op,
            value: value.into(),
        }
    }

    /// The lexer of the same dialect must see exactly one string token
    /// holding the literal, i.e. the value cannot break out of it.
    fn assert_single_literal(dialect: Dialect, value: &str) {
        let lit = quote_literal(dialect, value);
        let toks: Vec<_> = Lexer::new(&lit, dialect).collect();
        let strings: Vec<_> = toks
            .iter()
            .filter(|t| t.kind == TokenKind::String)
            .collect();
        assert_eq!(strings.len(), 1, "{dialect:?} {value:?} -> {lit}");
        assert_eq!(
            strings[0].range.end,
            lit.len(),
            "{dialect:?} {value:?} -> {lit}"
        );
        // Only an `E` prefix may precede the string.
        assert!(
            toks.iter()
                .all(|t| t.kind == TokenKind::String || t.text(&lit) == "E"),
            "{dialect:?} {value:?} -> {lit}"
        );
    }

    #[test]
    fn rewrites_for_all_dialects() {
        let filters = vec![
            f("price", FilterOp::Gt, "100"),
            f("name", FilterOp::Contains, "pro"),
        ];
        let sort = SortSpec {
            column: "price".into(),
            direction: SortDirection::Desc,
        };

        let pg = build_table_query(
            Dialect::Postgres,
            Some("public"),
            "items",
            &filters,
            Some(&sort),
            Some(500),
            Some(1000),
        );
        assert_eq!(
            pg,
            "SELECT * FROM \"public\".\"items\" WHERE \"price\" > '100' AND CAST(\"name\" AS TEXT) ILIKE '%pro%' ESCAPE '!' ORDER BY \"price\" DESC LIMIT 500 OFFSET 1000"
        );

        let my = build_table_query(
            Dialect::MySql,
            Some("shop"),
            "items",
            &filters,
            Some(&sort),
            Some(500),
            None,
        );
        assert_eq!(
            my,
            "SELECT * FROM `shop`.`items` WHERE `price` > '100' AND `name` LIKE '%pro%' ESCAPE '!' ORDER BY `price` DESC LIMIT 500"
        );

        let sq = rewrite_query(
            Dialect::Sqlite,
            "SELECT * FROM items;",
            &filters[..1],
            None,
            Some(50),
            Some(0),
        );
        assert_eq!(
            sq,
            "SELECT * FROM (\nSELECT * FROM items\n) _tabula_q WHERE CASE WHEN typeof(\"price\") IN ('integer', 'real') THEN \"price\" > 100 ELSE \"price\" > '100' END LIMIT 50"
        );
    }

    #[test]
    fn regress_mysql_backslash_injection() {
        let inj = f("name", FilterOp::Equals, "\\' OR 1=1 -- ");
        let sql = rewrite_query(
            Dialect::MySql,
            "SELECT * FROM t",
            std::slice::from_ref(&inj),
            None,
            None,
            None,
        );
        assert!(sql.contains("`name` = '\\\\'' OR 1=1 -- '"), "{sql}");
        let count = build_count_query(Dialect::MySql, "SELECT * FROM t", &[inj]);
        assert!(count.contains("`name` = '\\\\'' OR 1=1 -- '"), "{count}");
    }

    #[test]
    fn injection_payloads_stay_inside_one_literal() {
        let payloads = [
            "\\' OR 1=1 -- ",
            "' OR '1'='1",
            "\\\\' OR 1=1 #",
            "x\\",
            "\\",
            "''\\''",
            "a\0b' OR 1=1 -- ",
            "\u{1a}' --",
            "line\nbreak\r'",
            "$$ OR 1=1 $$",
            "é' OR 'ü",
        ];
        for d in ALL {
            for p in payloads {
                assert_single_literal(d, p);
                // And the whole filtered query lexes with exactly one string
                // after the operator.
                let sql = rewrite_query(
                    d,
                    "SELECT 1",
                    &[f("c", FilterOp::Equals, p)],
                    None,
                    None,
                    None,
                );
                let strings = Lexer::new(&sql, d)
                    .filter(|t| t.kind == TokenKind::String)
                    .count();
                let comments = Lexer::new(&sql, d)
                    .filter(|t| t.kind == TokenKind::Comment)
                    .count();
                assert_eq!((strings, comments), (1, 0), "{d:?} {p:?}: {sql}");
            }
        }
        // PostgreSQL: a backslash makes it an E'' string, readable regardless of
        // standard_conforming_strings.
        assert_eq!(quote_literal(Dialect::Postgres, "a\\'b"), "E'a\\\\''b'");
        assert_eq!(quote_literal(Dialect::Postgres, "it's"), "'it''s'");
        assert_eq!(quote_literal(Dialect::Sqlite, "a\\'b"), "'a\\''b'");
        assert_eq!(quote_literal(Dialect::MySql, "a\0\\'b"), "'a\\0\\\\''b'");
    }

    #[test]
    fn regress_like_escape_valid_everywhere() {
        let c = f("name", FilterOp::Contains, "a%b_c!d");
        let sql = rewrite_query(Dialect::MySql, "SELECT * FROM t", &[c], None, None, None);
        assert!(sql.contains("LIKE '%a!%b!_c!!d%' ESCAPE '!'"), "{sql}");
        for d in ALL {
            let sql = rewrite_query(
                d,
                "SELECT 1",
                &[f("n", FilterOp::Contains, "\\")],
                None,
                None,
                None,
            );
            assert!(!sql.contains("ESCAPE '\\'"), "{sql}");
        }
    }

    #[test]
    fn regress_pg_ilike_casts_to_text() {
        let c = f("id", FilterOp::Contains, "1");
        let sql = rewrite_query(Dialect::Postgres, "SELECT * FROM t", &[c], None, None, None);
        assert!(sql.contains("CAST(\"id\" AS TEXT) ILIKE '%1%'"), "{sql}");
    }

    #[test]
    fn regress_trailing_comment_and_semicolon() {
        for base in [
            "SELECT * FROM t -- all rows",
            "SELECT * FROM t; -- c",
            "SELECT * FROM t ;; ",
            "SELECT * FROM t; /* x */ ;",
        ] {
            let sql = rewrite_query(Dialect::Postgres, base, &[], None, Some(10), None);
            let close = sql.find(") _tabula_q").expect(&sql);
            let line_start = sql[..close].rfind('\n').map_or(0, |i| i + 1);
            assert!(!sql[line_start..close].contains("--"), "{sql}");
            assert!(!sql.contains(';'), "{sql}");
        }
        // A semicolon inside a string or a comment stays.
        let sql = rewrite_query(Dialect::Postgres, "SELECT ';' -- x;", &[], None, None, None);
        assert_eq!(sql, "SELECT * FROM (\nSELECT ';' -- x;\n) _tabula_q");
        let sql = build_count_query(Dialect::MySql, "SELECT 1 # note", &[]);
        assert_eq!(sql, "SELECT count(*) FROM (\nSELECT 1 # note\n) _tabula_c");
    }

    #[test]
    fn regress_offset_without_limit() {
        let my = rewrite_query(Dialect::MySql, "SELECT 1", &[], None, None, Some(5));
        assert!(my.ends_with("LIMIT 18446744073709551615 OFFSET 5"), "{my}");
        let sq = rewrite_query(Dialect::Sqlite, "SELECT 1", &[], None, None, Some(5));
        assert!(sq.ends_with("LIMIT -1 OFFSET 5"), "{sq}");
        let pg = rewrite_query(Dialect::Postgres, "SELECT 1", &[], None, None, Some(5));
        assert!(pg.ends_with(") _tabula_q OFFSET 5"), "{pg}");
        let my = rewrite_query(Dialect::MySql, "SELECT 1", &[], None, Some(3), Some(5));
        assert!(my.ends_with(") _tabula_q LIMIT 3 OFFSET 5"), "{my}");
    }

    #[test]
    fn regress_sqlite_numeric_comparison() {
        let gt = f("price", FilterOp::Gt, "100");
        let sql = rewrite_query(
            Dialect::Sqlite,
            "SELECT 150 AS price",
            &[gt],
            None,
            None,
            None,
        );
        assert!(sql.contains("\"price\" > 100"), "{sql}");
        // Non-numeric values stay plain quoted comparisons.
        let sql = rewrite_query(
            Dialect::Sqlite,
            "SELECT 1",
            &[f("c", FilterOp::Gt, "1; DROP")],
            None,
            None,
            None,
        );
        assert!(sql.ends_with("WHERE \"c\" > '1; DROP'"), "{sql}");
        assert_eq!(numeric_literal(" -1.5e3 "), Some("-1.5e3"));
        for bad in ["", "-", ".", "1e", "0x10", "inf", "NaN", "1 2", "1;", "١"] {
            assert_eq!(numeric_literal(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn all_grid_operators() {
        let d = Dialect::Postgres;
        let cases = [
            (
                FilterOp::Contains,
                "CAST(\"c\" AS TEXT) ILIKE '%v%' ESCAPE '!'",
            ),
            (
                FilterOp::NotContains,
                "CAST(\"c\" AS TEXT) NOT ILIKE '%v%' ESCAPE '!'",
            ),
            (
                FilterOp::StartsWith,
                "CAST(\"c\" AS TEXT) ILIKE 'v%' ESCAPE '!'",
            ),
            (
                FilterOp::EndsWith,
                "CAST(\"c\" AS TEXT) ILIKE '%v' ESCAPE '!'",
            ),
            (FilterOp::Equals, "\"c\" = 'v'"),
            (FilterOp::NotEquals, "\"c\" <> 'v'"),
            (FilterOp::Gt, "\"c\" > 'v'"),
            (FilterOp::Gte, "\"c\" >= 'v'"),
            (FilterOp::Lt, "\"c\" < 'v'"),
            (FilterOp::Lte, "\"c\" <= 'v'"),
            (FilterOp::IsNull, "\"c\" IS NULL"),
            (FilterOp::IsNotNull, "\"c\" IS NOT NULL"),
        ];
        for (op, expected) in cases {
            assert_eq!(filter_to_sql(d, &f("c", op, "v")), expected);
        }
        let my = filter_to_sql(Dialect::MySql, &f("c", FilterOp::NotContains, "v"));
        assert_eq!(my, "`c` NOT LIKE '%v%' ESCAPE '!'");
    }

    #[test]
    fn value_list_filters_with_null() {
        let d = Dialect::Postgres;
        let list = |v: &[Option<&str>]| {
            filter_to_sql(
                d,
                &f(
                    "c",
                    FilterOp::In(v.iter().map(|x| x.map(String::from)).collect()),
                    "",
                ),
            )
        };
        assert_eq!(list(&[]), "1 = 0");
        assert_eq!(list(&[None]), "\"c\" IS NULL");
        assert_eq!(list(&[Some("a"), Some("b'")]), "\"c\" IN ('a', 'b''')");
        assert_eq!(
            list(&[Some("a"), None]),
            "(\"c\" IS NULL OR \"c\" IN ('a'))"
        );
        // Combined with another filter the OR stays grouped.
        let sql = where_clause(
            d,
            &[
                f("c", FilterOp::In(vec![None, Some("x".into())]), ""),
                f("d", FilterOp::IsNotNull, ""),
            ],
        );
        assert_eq!(
            sql,
            " WHERE (\"c\" IS NULL OR \"c\" IN ('x')) AND \"d\" IS NOT NULL"
        );
        let sq = filter_to_sql(
            Dialect::Sqlite,
            &f(
                "c",
                FilterOp::In(vec![Some("1".into()), Some("2.5".into())]),
                "",
            ),
        );
        assert_eq!(
            sq,
            "CASE WHEN typeof(\"c\") IN ('integer', 'real') THEN \"c\" IN (1, 2.5) ELSE \"c\" IN ('1', '2.5') END"
        );
    }

    #[test]
    fn json_filters_reach_the_server() {
        use super::split_json_filter;
        assert_eq!(
            split_json_filter("$.stats.likes = 3"),
            (vec!["stats".into(), "likes".into()], Some("3".into()))
        );
        assert_eq!(split_json_filter(" a "), (vec!["a".into()], None));
        let path = |d, v: &str| {
            super::filter_to_sql(
                d,
                &ColumnFilterSpec {
                    column: "meta".into(),
                    op: FilterOp::JsonPath,
                    value: v.into(),
                },
            )
        };
        assert_eq!(
            path(Dialect::Postgres, "stats.views = 12"),
            r#"(CAST("meta" AS jsonb) #>> '{"stats","views"}') = '12'"#
        );
        assert_eq!(
            path(Dialect::MySql, "sizes.0"),
            r#"JSON_UNQUOTE(JSON_EXTRACT(`meta`, '$."sizes"[0]')) IS NOT NULL"#
        );
        assert_eq!(
            path(Dialect::Sqlite, "a"),
            r#"json_extract("meta", '$."a"') IS NOT NULL"#
        );
        let item = super::filter_to_sql(
            Dialect::Sqlite,
            &ColumnFilterSpec {
                column: "tags".into(),
                op: FilterOp::HasItem,
                value: "x".into(),
            },
        );
        assert_eq!(
            item,
            r#"EXISTS (SELECT 1 FROM json_each("tags") WHERE CAST(value AS TEXT) = 'x')"#
        );
    }
}
