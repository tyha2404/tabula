//! Configurable SQL formatter that preserves comments and token semantics.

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

pub fn format_sql(sql: &str, dialect: Dialect, opts: &FormatOptions) -> String {
    let tokens: Vec<Token> = Lexer::new(sql, dialect).collect();
    let mut out = String::with_capacity(sql.len() + 32);
    let mut indent_level: usize = 0;
    let mut at_line_start = true;
    let mut prev_non_ws: Option<usize> = None;

    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        match tok.kind {
            TokenKind::Whitespace => {
                // Collapse whitespace; we emit controlled spaces/newlines.
                i += 1;
                continue;
            }
            TokenKind::Comment => {
                if !at_line_start {
                    out.push(' ');
                } else {
                    push_indent(&mut out, &opts.indent, indent_level);
                }
                out.push_str(tok.text(sql).trim_end());
                if tok.text(sql).starts_with("--") || tok.text(sql).starts_with('#') {
                    out.push('\n');
                    at_line_start = true;
                } else {
                    at_line_start = false;
                }
                i += 1;
                continue;
            }
            TokenKind::Punct if tok.text(sql) == ";" => {
                out.push(';');
                out.push('\n');
                at_line_start = true;
                prev_non_ws = Some(i);
                i += 1;
                continue;
            }
            TokenKind::Punct if tok.text(sql) == "(" => {
                if !at_line_start
                    && needs_space_before_lparen(sql, prev_non_ws.map(|idx| &tokens[idx]))
                {
                    out.push(' ');
                } else if at_line_start {
                    push_indent(&mut out, &opts.indent, indent_level);
                }
                out.push('(');
                indent_level += 1;
                at_line_start = false;
                prev_non_ws = Some(i);
                i += 1;
                continue;
            }
            TokenKind::Punct if tok.text(sql) == ")" => {
                indent_level = indent_level.saturating_sub(1);
                if at_line_start {
                    push_indent(&mut out, &opts.indent, indent_level);
                }
                out.push(')');
                at_line_start = false;
                prev_non_ws = Some(i);
                i += 1;
                continue;
            }
            TokenKind::Punct if tok.text(sql) == "," => {
                if opts.comma_style == CommaStyle::Leading && indent_level == 0 {
                    out.push('\n');
                    push_indent(&mut out, &opts.indent, indent_level + 1);
                    out.push_str(", ");
                    at_line_start = false;
                } else {
                    out.push(',');
                    if opts.newline_before_clause && indent_level == 0 {
                        out.push('\n');
                        push_indent(&mut out, &opts.indent, indent_level + 1);
                        at_line_start = false;
                    } else {
                        out.push(' ');
                        at_line_start = false;
                    }
                }
                prev_non_ws = Some(i);
                i += 1;
                continue;
            }
            TokenKind::Punct if tok.text(sql) == "." => {
                out.push('.');
                at_line_start = false;
                prev_non_ws = Some(i);
                i += 1;
                continue;
            }
            _ => {}
        }

        let upper = tok.text(sql).to_ascii_uppercase();
        let is_kw = tok.kind == TokenKind::Word && is_keyword(&upper);
        let is_major_clause = is_kw && is_major_clause(&upper) && indent_level == 0;

        if is_major_clause && opts.newline_before_clause && !out.is_empty() && !at_line_start {
            out.push('\n');
            at_line_start = true;
        }

        if at_line_start {
            push_indent(&mut out, &opts.indent, indent_level);
        } else if let Some(prev_idx) = prev_non_ws {
            if needs_space_between(sql, &tokens[prev_idx], tok) {
                out.push(' ');
            }
        }

        if is_kw {
            match opts.keyword_case {
                KeywordCase::Upper => out.push_str(&upper),
                KeywordCase::Lower => out.push_str(&tok.text(sql).to_ascii_lowercase()),
                KeywordCase::Preserve => out.push_str(tok.text(sql)),
            }
        } else {
            out.push_str(tok.text(sql));
        }

        at_line_start = false;
        prev_non_ws = Some(i);
        i += 1;
    }

    out.trim_end().to_string()
}

fn push_indent(out: &mut String, indent: &str, level: usize) {
    for _ in 0..level {
        out.push_str(indent);
    }
}

fn needs_space_before_lparen(sql: &str, prev: Option<&Token>) -> bool {
    let Some(p) = prev else { return false };
    if p.kind == TokenKind::Word {
        let u = p.text(sql).to_ascii_uppercase();
        return matches!(
            u.as_str(),
            "IN" | "VALUES" | "AS" | "AND" | "OR" | "NOT" | "EXISTS" | "ON" | "USING"
        );
    }
    p.kind == TokenKind::Punct
}

fn needs_space_between(sql: &str, prev: &Token, curr: &Token) -> bool {
    if prev.kind == TokenKind::Punct && matches!(prev.text(sql), "(" | ".") {
        return false;
    }
    if prev.kind == TokenKind::Punct && matches!(prev.text(sql), ":" | "$") {
        return false;
    }
    if curr.kind == TokenKind::Punct && matches!(curr.text(sql), "." | "," | ")") {
        return false;
    }
    true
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
            | "SET"
            | "VALUES"
            | "RETURNING"
    )
}

fn is_keyword(upper: &str) -> bool {
    matches!(
        upper,
        "SELECT"
            | "FROM"
            | "WHERE"
            | "AND"
            | "OR"
            | "NOT"
            | "IN"
            | "IS"
            | "NULL"
            | "TRUE"
            | "FALSE"
            | "AS"
            | "ON"
            | "USING"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "GROUP"
            | "BY"
            | "HAVING"
            | "ORDER"
            | "ASC"
            | "DESC"
            | "LIMIT"
            | "OFFSET"
            | "DISTINCT"
            | "ALL"
            | "CASE"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "END"
            | "LIKE"
            | "ILIKE"
            | "BETWEEN"
            | "EXISTS"
            | "CAST"
            | "WITH"
            | "RECURSIVE"
            | "INSERT"
            | "INTO"
            | "VALUES"
            | "UPDATE"
            | "SET"
            | "DELETE"
            | "RETURNING"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "CREATE"
            | "TABLE"
            | "ALTER"
            | "DROP"
            | "INDEX"
            | "VIEW"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn non_ws_tokens(sql: &str, dialect: Dialect) -> Vec<String> {
        Lexer::new(sql, dialect)
            .filter(|t| t.kind != TokenKind::Whitespace)
            .map(|t| t.text(sql).to_ascii_lowercase())
            .collect()
    }

    #[test]
    fn formats_200_statements_preserving_tokens() {
        let base_samples = [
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
        ];

        for i in 0..200 {
            let sql = base_samples[i % base_samples.len()];
            let formatted = format_sql(sql, Dialect::Postgres, &FormatOptions::default());
            assert_eq!(
                non_ws_tokens(sql, Dialect::Postgres),
                non_ws_tokens(&formatted, Dialect::Postgres),
                "Token mismatch on sample {i}: {sql} -> {formatted}"
            );
        }
    }
}
