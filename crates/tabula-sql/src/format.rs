//! Configurable SQL formatter that preserves comments and token semantics.
//!
//! The formatter only ever changes the whitespace *between* tokens and the
//! case of keywords. Tokens that touch in the input (`>=`, `->>`, `::`,
//! `E'..'`, `@x`, `$1`, `:name`, ...) keep touching in the output, so
//! multi-character operators and prefixed literals are never split. Strings,
//! quoted identifiers, comments and identifiers are copied verbatim.

use crate::{Dialect, Lexer, Token, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeywordCase {
    Upper,
    Lower,
    Preserve,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommaStyle {
    Trailing,
    Leading,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatOptions {
    pub keyword_case: KeywordCase,
    pub indent: String,
    pub comma_style: CommaStyle,
    pub newline_before_clause: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            keyword_case: KeywordCase::Upper,
            indent: "  ".to_string(),
            comma_style: CommaStyle::Trailing,
            newline_before_clause: true,
        }
    }
}

/// What goes between two emitted tokens.
enum Sep {
    None,
    Space,
    /// Line break followed by this many indent units.
    Newline(usize),
}

pub fn format_sql(sql: &str, dialect: Dialect, opts: &FormatOptions) -> String {
    let tokens: Vec<Token> = Lexer::new(sql, dialect)
        .filter(|t| t.kind != TokenKind::Whitespace)
        .collect();
    let mut out = String::with_capacity(sql.len() + 32);
    let mut depth: usize = 0;
    // Last emitted token (comments included).
    let mut prev: Option<usize> = None;
    // A line comment or `;` was emitted: the next token starts a new line.
    let mut pending_newline = false;
    // Whether the current statement has emitted any code token yet.
    let mut stmt_started = false;
    let leading_commas = opts.comma_style == CommaStyle::Leading;

    for (i, tok) in tokens.iter().enumerate() {
        let text = tok.text(sql);
        let is_comment = tok.kind == TokenKind::Comment;
        let is_punct = |s: &str| tok.kind == TokenKind::Punct && text == s;
        if is_punct(")") {
            depth = depth.saturating_sub(1);
        }
        let clause = !is_comment
            && opts.newline_before_clause
            && depth == 0
            && starts_clause(sql, &tokens, i);
        // Indent of a fresh line before this token.
        let line_indent = if is_punct(")") || clause || !stmt_started {
            depth
        } else {
            depth + 1
        };

        let sep = match prev {
            None => Sep::None,
            Some(_) if pending_newline => Sep::Newline(line_indent),
            Some(p) => {
                let p_tok = &tokens[p];
                let gap = &sql[p_tok.range.end..tok.range.start];
                let p_text = p_tok.text(sql);
                let p_punct = |s: &str| p_tok.kind == TokenKind::Punct && p_text == s;
                if is_comment {
                    // Keep a comment on its own line if it was on its own line.
                    if gap.contains('\n') {
                        Sep::Newline(line_indent)
                    } else {
                        Sep::Space
                    }
                } else if p_tok.kind == TokenKind::Comment {
                    Sep::Space
                } else if is_punct(",") {
                    if leading_commas && depth == 0 {
                        Sep::Newline(depth + 1)
                    } else {
                        Sep::None
                    }
                } else if is_punct(")") || is_punct(";") || p_punct("(") {
                    Sep::None
                } else if p_punct(",") {
                    if !leading_commas && opts.newline_before_clause && depth == 0 {
                        Sep::Newline(depth + 1)
                    } else {
                        Sep::Space
                    }
                } else if clause && (!gap.is_empty() || p_punct(")")) {
                    Sep::Newline(depth)
                } else if gap.is_empty() {
                    // Touching tokens stay touching: `>=`, `::`, `E'x'`, `@v`, `$1`.
                    Sep::None
                } else {
                    Sep::Space
                }
            }
        };

        match sep {
            Sep::None => {}
            Sep::Space => out.push(' '),
            Sep::Newline(level) => {
                out.push('\n');
                for _ in 0..level {
                    out.push_str(&opts.indent);
                }
            }
        }

        if tok.kind == TokenKind::Word
            && is_keyword(text)
            && !is_identifier_position(sql, &tokens, i)
        {
            match opts.keyword_case {
                KeywordCase::Upper => out.push_str(&text.to_ascii_uppercase()),
                KeywordCase::Lower => out.push_str(&text.to_ascii_lowercase()),
                KeywordCase::Preserve => out.push_str(text),
            }
        } else {
            out.push_str(text);
        }

        pending_newline = false;
        if is_comment {
            pending_newline = text.starts_with("--") || text.starts_with('#');
        } else if is_punct(";") {
            pending_newline = true;
            stmt_started = false;
            depth = 0;
        } else {
            stmt_started = true;
            if is_punct("(") {
                depth += 1;
            }
        }
        prev = Some(i);
    }

    out
}

/// Index of the nearest non-comment token before `i`.
fn prev_code(tokens: &[Token], i: usize) -> Option<usize> {
    tokens[..i]
        .iter()
        .rposition(|t| t.kind != TokenKind::Comment)
}

/// Index of the nearest non-comment token after `i`.
fn next_code(tokens: &[Token], i: usize) -> Option<usize> {
    tokens[i + 1..]
        .iter()
        .position(|t| t.kind != TokenKind::Comment)
        .map(|j| i + 1 + j)
}

fn is_punct_at(sql: &str, tokens: &[Token], i: Option<usize>, s: &str) -> bool {
    i.is_some_and(|i| tokens[i].kind == TokenKind::Punct && tokens[i].text(sql) == s)
}

fn word_at(sql: &str, tokens: &[Token], i: Option<usize>) -> Option<String> {
    i.filter(|&i| tokens[i].kind == TokenKind::Word)
        .map(|i| tokens[i].text(sql).to_ascii_uppercase())
}

/// Whether the word at `i` is used as a name although it is spelled like a
/// keyword (`t.end`, `view.id`, `FROM view`, `AS end`), so its case is kept.
fn is_identifier_position(sql: &str, tokens: &[Token], i: usize) -> bool {
    let prev = prev_code(tokens, i);
    if is_punct_at(sql, tokens, prev, ".") || is_punct_at(sql, tokens, next_code(tokens, i), ".") {
        return true;
    }
    let upper = tokens[i].text(sql).to_ascii_uppercase();
    let always_keyword = matches!(
        upper.as_str(),
        "SELECT" | "SET" | "NULL" | "TRUE" | "FALSE" | "NOT" | "EXISTS" | "VALUES" | "WITH"
    );
    !always_keyword
        && word_at(sql, tokens, prev).is_some_and(|w| {
            matches!(
                w.as_str(),
                "FROM" | "JOIN" | "INTO" | "UPDATE" | "TABLE" | "AS"
            )
        })
}

/// Whether the keyword at `i` begins a clause that goes on a new line.
fn starts_clause(sql: &str, tokens: &[Token], i: usize) -> bool {
    let tok = &tokens[i];
    if tok.kind != TokenKind::Word || is_identifier_position(sql, tokens, i) {
        return false;
    }
    let upper = tok.text(sql).to_ascii_uppercase();
    if !is_major_clause(&upper) {
        return false;
    }
    let prev = prev_code(tokens, i);
    let prev_word = word_at(sql, tokens, prev);
    let next_is_paren = is_punct_at(sql, tokens, next_code(tokens, i), "(");
    match upper.as_str() {
        // `LEFT JOIN`: the break goes before LEFT, not before JOIN.
        "JOIN" => !prev_word.is_some_and(|w| {
            matches!(
                w.as_str(),
                "LEFT" | "RIGHT" | "FULL" | "INNER" | "CROSS" | "OUTER" | "NATURAL"
            )
        }),
        // `left(name, 3)` is a function call.
        "LEFT" | "RIGHT" => !next_is_paren,
        // `IS DISTINCT FROM`, `DELETE FROM`
        "FROM" => !matches!(prev_word.as_deref(), Some("DISTINCT" | "DELETE")),
        // MySQL `ON DUPLICATE KEY UPDATE c = VALUES(c)`.
        "VALUES" => {
            !(prev.is_some_and(|p| tokens[p].kind == TokenKind::Punct)
                && !is_punct_at(sql, tokens, prev, ")"))
        }
        _ => true,
    }
}

fn is_major_clause(upper: &str) -> bool {
    matches!(
        upper,
        "SELECT"
            | "FROM"
            | "WHERE"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "NATURAL"
            | "SET"
            | "VALUES"
            | "RETURNING"
    )
}

fn is_keyword(word: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "SELECT",
        "FROM",
        "WHERE",
        "AND",
        "OR",
        "NOT",
        "IN",
        "IS",
        "NULL",
        "TRUE",
        "FALSE",
        "AS",
        "ON",
        "USING",
        "JOIN",
        "INNER",
        "LEFT",
        "RIGHT",
        "FULL",
        "OUTER",
        "CROSS",
        "NATURAL",
        "GROUP",
        "BY",
        "HAVING",
        "ORDER",
        "ASC",
        "DESC",
        "LIMIT",
        "OFFSET",
        "DISTINCT",
        "ALL",
        "CASE",
        "WHEN",
        "THEN",
        "ELSE",
        "END",
        "LIKE",
        "ILIKE",
        "BETWEEN",
        "EXISTS",
        "CAST",
        "WITH",
        "RECURSIVE",
        "INSERT",
        "INTO",
        "VALUES",
        "UPDATE",
        "SET",
        "DELETE",
        "RETURNING",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "CREATE",
        "TABLE",
        "ALTER",
        "DROP",
        "INDEX",
        "VIEW",
    ];
    KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIALECTS: [Dialect; 4] = [
        Dialect::Generic,
        Dialect::Postgres,
        Dialect::MySql,
        Dialect::Sqlite,
    ];

    fn non_ws_tokens(sql: &str, dialect: Dialect) -> Vec<String> {
        Lexer::new(sql, dialect)
            .filter(|t| t.kind != TokenKind::Whitespace)
            .map(|t| t.text(sql).to_ascii_lowercase())
            .collect()
    }

    /// Lexical units as the database sees them: runs of touching tokens
    /// (so `>=` is one unit and `> =` two), with `( ) , ;` and comments as
    /// units of their own. Keyword case is ignored; everything else,
    /// including comment and string content, must match exactly.
    fn units(sql: &str, dialect: Dialect) -> Vec<String> {
        let mut units = Vec::new();
        let mut cur = String::new();
        for t in Lexer::new(sql, dialect) {
            let text = t.text(sql);
            match t.kind {
                TokenKind::Whitespace => {
                    units.extend((!cur.is_empty()).then(|| std::mem::take(&mut cur)))
                }
                TokenKind::Comment => {
                    units.extend((!cur.is_empty()).then(|| std::mem::take(&mut cur)));
                    units.push(text.to_string());
                }
                TokenKind::Punct if matches!(text, "(" | ")" | "," | ";") => {
                    units.extend((!cur.is_empty()).then(|| std::mem::take(&mut cur)));
                    units.push(text.to_string());
                }
                TokenKind::Word if is_keyword(text) => cur.push_str(&text.to_ascii_lowercase()),
                _ => cur.push_str(text),
            }
        }
        units.extend((!cur.is_empty()).then_some(cur));
        units
    }

    fn fmt(sql: &str, d: Dialect) -> String {
        format_sql(sql, d, &FormatOptions::default())
    }

    const CORPUS: &[&str] = &[
        "select id, name from users where active = true order by name;",
        "select u.id, count(o.id) from users u left join orders o on o.user_id = u.id group by u.id having count(o.id) > 1;",
        "insert into logs (level, message) values ('info', 'started');",
        "update users set active = false where last_login < '2024-01-01';",
        "delete from sessions where expires_at < now();",
        "with recent as (select * from orders where total > 100) select * from recent;",
        "select /* comment */ id, -- line comment\n name from users;",
        "select a + b as sum_ab, coalesce(c, 0) from t where x in (1, 2, 3);",
        "select case when x > 0 then 'pos' else 'neg' end from nums;",
        "select * from public.users where id = :id;",
        "SELECT a FROM t WHERE a <> b AND c >= d AND e != f AND g || h = 'x' AND i<=j",
        "SELECT E'a\\nb', e'it\\'s', N'x', x'ff', B'01'",
        "SELECT data->>'k', data->'k', data#>>'{a,b}', x::int, y :: text FROM t",
        "SELECT 1e-5, -1, a-1, a - -1, a*-1, 1.5, .5",
        "SELECT @x := 1, @@session.sql_mode, @`q`",
        "SELECT * FROM view WHERE a <=> b LIMIT 1, 2",
        "SELECT a FROM t # c\nWHERE b = 'x\\'y'",
        "SELECT a, -- first\n b FROM t",
        "SELECT 1 FROM t WHERE a = -1",
        "SELECT $1, $2::int, $$dollar ' \" $$, $tag$x$tag$ FROM t WHERE a = ANY($3)",
        "SELECT f(a => 1, b := 2), arr[1], arr[1:2] FROM t",
        "SELECT view.index, t.end, x AS end FROM view JOIN t ON t.left = view.id",
        "SELECT left(name, 3), right(name, 2) FROM t LEFT OUTER JOIN u USING (id) NATURAL JOIN v",
        "SELECT * FROM a CROSS JOIN b FULL JOIN c ON c.x=b.x RIGHT JOIN d ON true",
        "SELECT a IS DISTINCT FROM b, c IS NOT DISTINCT FROM NULL FROM t",
        "INSERT INTO t (a) VALUES (1) ON DUPLICATE KEY UPDATE a = VALUES(a), b=VALUES (b)",
        "INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = excluded.a RETURNING *",
        "SELECT `a`, \"b\", 'c', [d] FROM `t``x` WHERE \"q\"\"x\" = 'it''s'",
        "SELECT 'unterminated   ",
        "SELECT 1 /* unterminated   ",
        "SELECT 1 /* a /* nested */ b */ , 2",
        "SELECT a FROM t -- trailing   ",
        "SELECT\r\n a -- crlf\r\n FROM t\r\n",
        "SELECT * FROM t WHERE a IN(1,2) AND EXISTS(SELECT 1) OR NOT(a)",
        "SELECT a FROM t UNION ALL SELECT b FROM u EXCEPT SELECT c FROM v INTERSECT SELECT d FROM w",
        "CREATE TABLE t (id int primary key, name text not null default 'x'); DROP TABLE t;",
        "SELECT é.ü, 'ß' FROM \"日本\" é WHERE é.ü = 'ü'",
        "SELECT a.b.c, a . b, (a), ( b ), f( x ), f ( y ) FROM t",
        "SELECT x FROM t WHERE a !~ 'x' AND b ~* 'y' AND c && d AND e @> f AND g <@ h",
        "SELECT a,b,c FROM t;;SELECT 1",
        "  \n\t ",
        "",
        "-- only a comment",
        "/* c1 */ /* c2 */ SELECT 1",
        "SELECT 1 FROM t WHERE x = 1 -- c\n-- d\nAND y = 2",
        "select a from(select 1 as a)x where(a)=1",
        "select 'a'from t",
        "SELECT DISTINCT ON (a) a, b FROM t ORDER BY a, b DESC NULLS LAST LIMIT 10 OFFSET 5",
        "UPDATE t SET a = 1, b = 2 WHERE c = 3",
        "SELECT a FROM t FOR UPDATE",
    ];

    fn option_variants() -> Vec<FormatOptions> {
        let base = FormatOptions::default();
        vec![
            base.clone(),
            FormatOptions {
                keyword_case: KeywordCase::Lower,
                comma_style: CommaStyle::Leading,
                ..base.clone()
            },
            FormatOptions {
                keyword_case: KeywordCase::Preserve,
                indent: "\t".into(),
                newline_before_clause: false,
                ..base.clone()
            },
            FormatOptions {
                comma_style: CommaStyle::Leading,
                newline_before_clause: false,
                ..base
            },
        ]
    }

    #[test]
    fn formats_200_statements_preserving_tokens() {
        for i in 0..200 {
            let sql = CORPUS[i % 10];
            let formatted = format_sql(sql, Dialect::Postgres, &FormatOptions::default());
            assert_eq!(
                non_ws_tokens(sql, Dialect::Postgres),
                non_ws_tokens(&formatted, Dialect::Postgres),
                "Token mismatch on sample {i}: {sql} -> {formatted}"
            );
        }
    }

    /// Property: for every corpus entry, every prefix of it (half-typed SQL),
    /// every dialect and option set, formatting keeps the lexical units and
    /// is idempotent.
    #[test]
    fn format_is_token_preserving_and_idempotent() {
        let variants = option_variants();
        let mut checked = 0;
        for sql in CORPUS {
            let ends = sql.char_indices().map(|(i, _)| i).chain([sql.len()]);
            for end in ends {
                let input = &sql[..end];
                for d in DIALECTS {
                    for opts in &variants {
                        let once = format_sql(input, d, opts);
                        assert_eq!(
                            units(input, d),
                            units(&once, d),
                            "units changed ({d:?}, {opts:?}):\n{input:?}\n-> {once:?}"
                        );
                        let twice = format_sql(&once, d, opts);
                        assert_eq!(once, twice, "not idempotent ({d:?}, {opts:?}): {input:?}");
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 10_000);
    }

    #[test]
    fn regress_multi_char_operators_kept_together() {
        let pg = Dialect::Postgres;
        for (sql, needle) in [
            ("select * from t where a >= 1", "a >= 1"),
            ("select * from t where a <= 1", "a <= 1"),
            ("select * from t where a <> 1", "a <> 1"),
            ("select * from t where a != 1", "a != 1"),
            ("select data->>'k' from t", "data->>'k'"),
            ("select data->'k' from t", "data->'k'"),
            ("select x::text from t", "x::text"),
            ("select a || b from t", "a || b"),
            ("select f(a => 1)", "a => 1"),
            ("select E'a\\nb'", "E'a\\nb'"),
            ("select * from t where id = $1", "$1"),
            ("select * from t where id = :name", ":name"),
        ] {
            let out = fmt(sql, pg);
            assert!(out.contains(needle), "{sql:?} -> {out:?}");
        }
        for (sql, needle) in [
            ("select @x := 1", "@x := 1"),
            ("select @@session.sql_mode", "@@session.sql_mode"),
            ("select * from t where a <=> b", "a <=> b"),
        ] {
            let out = fmt(sql, Dialect::MySql);
            assert!(out.contains(needle), "{sql:?} -> {out:?}");
        }
    }

    #[test]
    fn regress_identifiers_keep_their_case() {
        let out = fmt(
            "select view.index, t.end from view join t on t.left = view.id",
            Dialect::Postgres,
        );
        assert!(out.contains("view.index"), "{out}");
        assert!(out.contains("t.end"), "{out}");
        assert!(out.contains("FROM view"), "{out}");
        assert!(out.contains("t.left"), "{out}");
        let out = fmt("select x as end from t", Dialect::Postgres);
        assert!(out.contains("AS end"), "{out}");
        let out = fmt(
            "select MyCol, \"Quoted\", 'Str' from MyTable",
            Dialect::Postgres,
        );
        assert_eq!(out, "SELECT MyCol,\n  \"Quoted\",\n  'Str'\nFROM MyTable");
        let out = fmt("SELECT a FROM t", Dialect::Postgres);
        let lower = format_sql(
            "SELECT A FROM T",
            Dialect::Postgres,
            &FormatOptions {
                keyword_case: KeywordCase::Lower,
                ..FormatOptions::default()
            },
        );
        assert_eq!(out, "SELECT a\nFROM t");
        assert_eq!(lower, "select A\nfrom T");
    }

    #[test]
    fn regress_unterminated_string_keeps_trailing_spaces() {
        assert_eq!(fmt("select 'abc   ", Dialect::Postgres), "SELECT 'abc   ");
        assert_eq!(
            fmt("select 1 /* note   ", Dialect::Postgres),
            "SELECT 1 /* note   "
        );
        assert_eq!(fmt("select 1 -- c  ", Dialect::Postgres), "SELECT 1 -- c  ");
    }

    #[test]
    fn regress_no_double_spaces_in_parens() {
        let out = fmt(
            "insert into s.t (a, \"b\") values (1, 2)",
            Dialect::Postgres,
        );
        assert!(!out.contains("  \""), "{out:?}");
        assert!(out.contains("(a, \"b\")"), "{out:?}");
        assert_eq!(fmt("select f( a ,b )", Dialect::Postgres), "SELECT f(a, b)");
    }

    #[test]
    fn layout() {
        assert_eq!(
            fmt(
                "select u.id, count(*) from users u left join orders o on o.uid = u.id where u.id > 1 group by u.id order by 2 desc limit 5",
                Dialect::Postgres
            ),
            "SELECT u.id,\n  count(*)\nFROM users u\nLEFT JOIN orders o ON o.uid = u.id\nWHERE u.id > 1\nGROUP BY u.id\nORDER BY 2 DESC\nLIMIT 5"
        );
        assert_eq!(
            fmt("select a, -- first\n b from t; select 2", Dialect::Postgres),
            "SELECT a, -- first\n  b\nFROM t;\nSELECT 2"
        );
        let leading = FormatOptions {
            comma_style: CommaStyle::Leading,
            ..FormatOptions::default()
        };
        assert_eq!(
            format_sql("select a, b from t", Dialect::Postgres, &leading),
            "SELECT a\n  , b\nFROM t"
        );
    }
}
