//! Fault-tolerant SQL parser producing a simplified AST with byte spans.
//!
//! Designed for editor features: formatter, inspections, navigation, refactor,
//! parameter extraction, and completion. Never panics on incomplete SQL.

use std::ops::Range;

use crate::{Dialect, Lexer, Token, TokenKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClauseKind {
    With,
    Select,
    From,
    Join,
    Where,
    GroupBy,
    Having,
    OrderBy,
    Limit,
    Insert,
    Into,
    Values,
    Update,
    Set,
    Delete,
    Returning,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clause {
    pub kind: ClauseKind,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CteDef {
    pub name: String,
    pub name_span: Range<usize>,
    pub columns: Vec<String>,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub schema: Option<String>,
    pub schema_span: Option<Range<usize>>,
    pub table: String,
    pub table_span: Range<usize>,
    pub alias: Option<String>,
    pub alias_span: Option<Range<usize>>,
    pub is_cte: bool,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRef {
    pub qualifier: Option<String>,
    pub qualifier_span: Option<Range<usize>>,
    pub column: String,
    pub column_span: Range<usize>,
    pub is_star: bool,
    pub in_select_list: bool,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    Colon,    // :name
    Dollar,   // $1
    Question, // ?
    Braced,   // ${var}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamRef {
    pub name: String,
    pub kind: ParamKind,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub message: String,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStatement {
    pub span: Range<usize>,
    pub ctes: Vec<CteDef>,
    pub clauses: Vec<Clause>,
    pub table_refs: Vec<TableRef>,
    pub column_refs: Vec<ColumnRef>,
    pub params: Vec<ParamRef>,
    pub errors: Vec<SyntaxError>,
    pub has_where: bool,
    pub is_update_or_delete: bool,
    pub is_insert_select: bool,
}

pub fn parse_statement(sql: &str, dialect: Dialect) -> ParsedStatement {
    let tokens: Vec<Token> = Lexer::new(sql, dialect)
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .collect();

    let mut stmt = ParsedStatement {
        span: 0..sql.len(),
        ctes: Vec::new(),
        clauses: Vec::new(),
        table_refs: Vec::new(),
        column_refs: Vec::new(),
        params: extract_params_from_tokens(&tokens, sql),
        errors: Vec::new(),
        has_where: false,
        is_update_or_delete: false,
        is_insert_select: false,
    };

    if tokens.is_empty() {
        return stmt;
    }

    // Check balanced parentheses
    let mut paren_stack: Vec<Range<usize>> = Vec::new();
    for tok in &tokens {
        match (tok.kind, tok.text(sql)) {
            (TokenKind::Punct, "(") => paren_stack.push(tok.range.clone()),
            (TokenKind::Punct, ")") => {
                if paren_stack.pop().is_none() {
                    stmt.errors.push(SyntaxError {
                        message: "Unmatched closing parenthesis ')'".to_string(),
                        span: tok.range.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    for unclosed in paren_stack {
        stmt.errors.push(SyntaxError {
            message: "Unclosed parenthesis '('".to_string(),
            span: unclosed,
        });
    }

    // Walk top-level tokens to extract clauses, CTEs, table_refs, column_refs
    let mut i = 0;
    let mut current_clause = ClauseKind::Other;
    let mut seen_insert = false;
    let mut seen_select = false;

    while i < tokens.len() {
        let tok = &tokens[i];
        let upper = tok.text(sql).to_ascii_uppercase();

        if tok.kind == TokenKind::Word {
            match upper.as_str() {
                "WITH" => {
                    current_clause = ClauseKind::With;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::With,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    // Parse CTEs: name [(cols)] AS (...)
                    if i < tokens.len() && tokens[i].text(sql).eq_ignore_ascii_case("RECURSIVE") {
                        i += 1;
                    }
                    while i < tokens.len() {
                        if !is_ident_token(&tokens[i]) {
                            break;
                        }
                        let cte_name = unquote_ident(tokens[i].text(sql));
                        let cte_name_span = tokens[i].range.clone();
                        let cte_start = cte_name_span.start;
                        i += 1;
                        let mut cte_cols = Vec::new();
                        if i < tokens.len() && tokens[i].kind == TokenKind::Punct {
                            i += 1;
                            while i < tokens.len() && tokens[i].kind != TokenKind::Punct {
                                if is_ident_token(&tokens[i]) {
                                    cte_cols.push(unquote_ident(tokens[i].text(sql)));
                                }
                                i += 1;
                            }
                            if i < tokens.len() && tokens[i].kind == TokenKind::Punct {
                                i += 1;
                            }
                        }
                        if i < tokens.len() && tokens[i].text(sql).eq_ignore_ascii_case("AS") {
                            i += 1;
                        }
                        let mut cte_end = cte_name_span.end;
                        if i < tokens.len() && tokens[i].kind == TokenKind::Punct {
                            let mut depth = 1;
                            i += 1;
                            while i < tokens.len() && depth > 0 {
                                match (tokens[i].kind, tokens[i].text(sql)) {
                                    (TokenKind::Punct, "(") => depth += 1,
                                    (TokenKind::Punct, ")") => depth -= 1,
                                    _ => {}
                                }
                                cte_end = tokens[i].range.end;
                                i += 1;
                            }
                        }
                        stmt.ctes.push(CteDef {
                            name: cte_name,
                            name_span: cte_name_span,
                            columns: cte_cols,
                            span: cte_start..cte_end,
                        });
                        if i < tokens.len() && tokens[i].kind == TokenKind::Punct {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    continue;
                }
                "SELECT" => {
                    seen_select = true;
                    if seen_insert {
                        stmt.is_insert_select = true;
                    }
                    current_clause = ClauseKind::Select;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Select,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    continue;
                }
                "FROM" => {
                    current_clause = ClauseKind::From;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::From,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    i = parse_table_refs(sql, &tokens, i, &stmt.ctes, &mut stmt.table_refs);
                    continue;
                }
                "JOIN" => {
                    current_clause = ClauseKind::Join;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Join,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    i = parse_table_refs(sql, &tokens, i, &stmt.ctes, &mut stmt.table_refs);
                    continue;
                }
                "WHERE" => {
                    stmt.has_where = true;
                    current_clause = ClauseKind::Where;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Where,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    continue;
                }
                "GROUP"
                    if i + 1 < tokens.len()
                        && tokens[i + 1].text(sql).eq_ignore_ascii_case("BY") =>
                {
                    current_clause = ClauseKind::GroupBy;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::GroupBy,
                        span: tok.range.start..tokens[i + 1].range.end,
                    });
                    i += 2;
                    continue;
                }
                "HAVING" => {
                    current_clause = ClauseKind::Having;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Having,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    continue;
                }
                "ORDER"
                    if i + 1 < tokens.len()
                        && tokens[i + 1].text(sql).eq_ignore_ascii_case("BY") =>
                {
                    current_clause = ClauseKind::OrderBy;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::OrderBy,
                        span: tok.range.start..tokens[i + 1].range.end,
                    });
                    i += 2;
                    continue;
                }
                "LIMIT" => {
                    current_clause = ClauseKind::Limit;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Limit,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    continue;
                }
                "INSERT" => {
                    seen_insert = true;
                    current_clause = ClauseKind::Insert;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Insert,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    if i < tokens.len() && tokens[i].text(sql).eq_ignore_ascii_case("INTO") {
                        i += 1;
                        i = parse_table_refs(sql, &tokens, i, &stmt.ctes, &mut stmt.table_refs);
                    }
                    continue;
                }
                "UPDATE" => {
                    stmt.is_update_or_delete = true;
                    current_clause = ClauseKind::Update;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Update,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    i = parse_table_refs(sql, &tokens, i, &stmt.ctes, &mut stmt.table_refs);
                    continue;
                }
                "SET" => {
                    current_clause = ClauseKind::Set;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Set,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    continue;
                }
                "DELETE" => {
                    stmt.is_update_or_delete = true;
                    current_clause = ClauseKind::Delete;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Delete,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    if i < tokens.len() && tokens[i].text(sql).eq_ignore_ascii_case("FROM") {
                        i += 1;
                        i = parse_table_refs(sql, &tokens, i, &stmt.ctes, &mut stmt.table_refs);
                    }
                    continue;
                }
                "RETURNING" => {
                    current_clause = ClauseKind::Returning;
                    stmt.clauses.push(Clause {
                        kind: ClauseKind::Returning,
                        span: tok.range.clone(),
                    });
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }

        // Collect column references in SELECT, WHERE, HAVING, ORDER BY, GROUP BY, SET, JOIN ON
        if matches!(
            current_clause,
            ClauseKind::Select
                | ClauseKind::Where
                | ClauseKind::Having
                | ClauseKind::OrderBy
                | ClauseKind::GroupBy
                | ClauseKind::Set
                | ClauseKind::Join
                | ClauseKind::Returning
        ) {
            if tok.kind == TokenKind::Punct && tok.text(sql) == "*" {
                stmt.column_refs.push(ColumnRef {
                    qualifier: None,
                    qualifier_span: None,
                    column: "*".to_string(),
                    column_span: tok.range.clone(),
                    is_star: true,
                    in_select_list: current_clause == ClauseKind::Select,
                    span: tok.range.clone(),
                });
                i += 1;
                continue;
            }
            if is_ident_token(tok) && !is_sql_keyword(&upper) {
                // Check if function call: ident(...)
                if i + 1 < tokens.len()
                    && tokens[i + 1].kind == TokenKind::Punct
                    && tokens[i + 1].text(sql) == "("
                {
                    i += 1;
                    continue;
                }
                // Check qualifier.column or qualifier.*
                if i + 2 < tokens.len()
                    && tokens[i + 1].kind == TokenKind::Punct
                    && tokens[i + 1].text(sql) == "."
                {
                    let qual = unquote_ident(tok.text(sql));
                    let qual_span = tok.range.clone();
                    let col_tok = &tokens[i + 2];
                    if col_tok.kind == TokenKind::Punct && col_tok.text(sql) == "*" {
                        stmt.column_refs.push(ColumnRef {
                            qualifier: Some(qual),
                            qualifier_span: Some(qual_span.clone()),
                            column: "*".to_string(),
                            column_span: col_tok.range.clone(),
                            is_star: true,
                            in_select_list: current_clause == ClauseKind::Select,
                            span: qual_span.start..col_tok.range.end,
                        });
                        i += 3;
                        continue;
                    } else if is_ident_token(col_tok) {
                        let col = unquote_ident(col_tok.text(sql));
                        stmt.column_refs.push(ColumnRef {
                            qualifier: Some(qual),
                            qualifier_span: Some(qual_span.clone()),
                            column: col,
                            column_span: col_tok.range.clone(),
                            is_star: false,
                            in_select_list: current_clause == ClauseKind::Select,
                            span: qual_span.start..col_tok.range.end,
                        });
                        i += 3;
                        continue;
                    }
                }
                // Skip alias after AS
                if i > 0 && tokens[i - 1].text(sql).eq_ignore_ascii_case("AS") {
                    i += 1;
                    continue;
                }
                stmt.column_refs.push(ColumnRef {
                    qualifier: None,
                    qualifier_span: None,
                    column: unquote_ident(tok.text(sql)),
                    column_span: tok.range.clone(),
                    is_star: false,
                    in_select_list: current_clause == ClauseKind::Select,
                    span: tok.range.clone(),
                });
            }
        }

        i += 1;
    }

    if seen_select && stmt.clauses.iter().any(|c| c.kind == ClauseKind::Select) {
        // Check trailing comma before FROM
        for w in tokens.windows(2) {
            if w[0].kind == TokenKind::Punct && w[1].text(sql).eq_ignore_ascii_case("FROM") {
                stmt.errors.push(SyntaxError {
                    message: "Unexpected trailing comma before FROM".to_string(),
                    span: w[0].range.clone(),
                });
            }
        }
    }

    stmt
}

fn parse_table_refs(
    sql: &str,
    tokens: &[Token],
    mut i: usize,
    ctes: &[CteDef],
    out: &mut Vec<TableRef>,
) -> usize {
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.kind == TokenKind::Word && is_clause_keyword(&tok.text(sql).to_ascii_uppercase()) {
            break;
        }
        if tok.kind == TokenKind::Punct {
            // Subquery in FROM: skip balanced parens, check optional alias
            let start = tok.range.start;
            let mut depth = 1;
            i += 1;
            while i < tokens.len() && depth > 0 {
                match (tokens[i].kind, tokens[i].text(sql)) {
                    (TokenKind::Punct, "(") => depth += 1,
                    (TokenKind::Punct, ")") => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if i < tokens.len() && tokens[i].text(sql).eq_ignore_ascii_case("AS") {
                i += 1;
            }
            if i < tokens.len()
                && is_ident_token(&tokens[i])
                && !is_clause_keyword(&tokens[i].text(sql).to_ascii_uppercase())
            {
                let alias = unquote_ident(tokens[i].text(sql));
                let alias_span = tokens[i].range.clone();
                out.push(TableRef {
                    schema: None,
                    schema_span: None,
                    table: alias.clone(),
                    table_span: alias_span.clone(),
                    alias: Some(alias),
                    alias_span: Some(alias_span.clone()),
                    is_cte: true,
                    span: start..alias_span.end,
                });
                i += 1;
            }
            if i < tokens.len() && tokens[i].kind == TokenKind::Punct {
                i += 1;
                continue;
            }
            break;
        }
        if !is_ident_token(tok) {
            break;
        }

        let start = tok.range.start;
        let mut schema = None;
        let mut schema_span = None;
        let table;
        let table_span;

        if i + 2 < tokens.len()
            && tokens[i + 1].kind == TokenKind::Punct
            && tokens[i + 1].text(sql) == "."
            && is_ident_token(&tokens[i + 2])
        {
            schema = Some(unquote_ident(tok.text(sql)));
            schema_span = Some(tok.range.clone());
            table = unquote_ident(tokens[i + 2].text(sql));
            table_span = tokens[i + 2].range.clone();
            i += 3;
        } else {
            table = unquote_ident(tok.text(sql));
            table_span = tok.range.clone();
            i += 1;
        }

        let mut alias = None;
        let mut alias_span = None;
        let mut end = table_span.end;

        if i < tokens.len() && tokens[i].text(sql).eq_ignore_ascii_case("AS") {
            i += 1;
            if i < tokens.len() && is_ident_token(&tokens[i]) {
                alias = Some(unquote_ident(tokens[i].text(sql)));
                alias_span = Some(tokens[i].range.clone());
                end = tokens[i].range.end;
                i += 1;
            }
        } else if i < tokens.len()
            && is_ident_token(&tokens[i])
            && !is_clause_keyword(&tokens[i].text(sql).to_ascii_uppercase())
            && !matches!(
                tokens[i].text(sql).to_ascii_uppercase().as_str(),
                "ON" | "USING" | "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL" | "SET"
            )
        {
            alias = Some(unquote_ident(tokens[i].text(sql)));
            alias_span = Some(tokens[i].range.clone());
            end = tokens[i].range.end;
            i += 1;
        }

        let is_cte = schema.is_none() && ctes.iter().any(|c| c.name.eq_ignore_ascii_case(&table));

        out.push(TableRef {
            schema,
            schema_span,
            table,
            table_span,
            alias,
            alias_span,
            is_cte,
            span: start..end,
        });

        if i < tokens.len() && tokens[i].kind == TokenKind::Punct {
            i += 1;
        } else {
            break;
        }
    }
    i
}

pub fn extract_params(sql: &str, dialect: Dialect) -> Vec<ParamRef> {
    let tokens: Vec<Token> = Lexer::new(sql, dialect)
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .collect();
    extract_params_from_tokens(&tokens, sql)
}

fn extract_params_from_tokens(tokens: &[Token], sql: &str) -> Vec<ParamRef> {
    let mut params = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        match tok.kind {
            TokenKind::Punct if tok.text(sql) == "?" => {
                params.push(ParamRef {
                    name: format!("?{}", params.len() + 1),
                    kind: ParamKind::Question,
                    span: tok.range.clone(),
                });
            }
            TokenKind::Punct if tok.text(sql) == ":" => {
                if i + 1 < tokens.len()
                    && tokens[i + 1].range.start == tok.range.end
                    && is_ident_token(&tokens[i + 1])
                {
                    let name = tokens[i + 1].text(sql).to_string();
                    params.push(ParamRef {
                        name,
                        kind: ParamKind::Colon,
                        span: tok.range.start..tokens[i + 1].range.end,
                    });
                    i += 2;
                    continue;
                }
            }
            TokenKind::Punct if tok.text(sql) == "$" => {
                if i + 1 < tokens.len() && tokens[i + 1].range.start == tok.range.end {
                    let next = &tokens[i + 1];
                    if next.kind == TokenKind::Word {
                        params.push(ParamRef {
                            name: format!("${}", next.text(sql)),
                            kind: ParamKind::Dollar,
                            span: tok.range.start..next.range.end,
                        });
                        i += 2;
                        continue;
                    } else if next.kind == TokenKind::Punct && next.text(sql) == "{" {
                        // ${var}
                        if i + 3 < tokens.len()
                            && tokens[i + 3].kind == TokenKind::Punct
                            && tokens[i + 3].text(sql) == "}"
                        {
                            let var_name = tokens[i + 2].text(sql).to_string();
                            params.push(ParamRef {
                                name: var_name,
                                kind: ParamKind::Braced,
                                span: tok.range.start..tokens[i + 3].range.end,
                            });
                            i += 4;
                            continue;
                        }
                    }
                }
            }
            TokenKind::Word
                if tok.text(sql).starts_with('$')
                    && tok.text(sql)[1..].chars().all(|c| c.is_ascii_digit()) =>
            {
                params.push(ParamRef {
                    name: tok.text(sql).to_string(),
                    kind: ParamKind::Dollar,
                    span: tok.range.clone(),
                });
            }
            _ => {}
        }
        i += 1;
    }
    let _ = sql;
    params
}

/// Rewrite SQL with bind placeholders for the target dialect and return ordered parameter names.
pub fn rewrite_params_for_dialect(sql: &str, dialect: Dialect) -> (String, Vec<String>) {
    let params = extract_params(sql, dialect);
    if params.is_empty() {
        return (sql.to_string(), Vec::new());
    }
    let mut out = String::with_capacity(sql.len());
    let mut ordered_names = Vec::new();
    let mut last = 0;
    for (idx, p) in params.iter().enumerate() {
        out.push_str(&sql[last..p.span.start]);
        match dialect {
            Dialect::Postgres => {
                out.push_str(&format!("${}", idx + 1));
            }
            Dialect::MySql | Dialect::Sqlite | Dialect::Generic => {
                out.push('?');
            }
        }
        ordered_names.push(p.name.clone());
        last = p.span.end;
    }
    out.push_str(&sql[last..]);
    (out, ordered_names)
}

fn is_ident_token(tok: &Token) -> bool {
    matches!(tok.kind, TokenKind::Word | TokenKind::QuotedIdent)
}

fn unquote_ident(s: &str) -> String {
    if (s.starts_with('"') && s.ends_with('"'))
        || (s.starts_with('`') && s.ends_with('`'))
        || (s.starts_with('[') && s.ends_with(']'))
    {
        s[1..s.len().saturating_sub(1)].to_string()
    } else {
        s.to_string()
    }
}

fn is_clause_keyword(upper: &str) -> bool {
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
            | "ON"
            | "USING"
            | "SET"
            | "VALUES"
            | "RETURNING"
    )
}

fn is_sql_keyword(upper: &str) -> bool {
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
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_select_with_cte_and_joins() {
        let sql = "WITH active AS (SELECT id FROM users) SELECT a.id, u.name FROM active a JOIN users u ON u.id = a.id WHERE u.active = true";
        let parsed = parse_statement(sql, Dialect::Postgres);
        assert_eq!(parsed.ctes.len(), 1);
        assert_eq!(parsed.ctes[0].name, "active");
        assert_eq!(parsed.table_refs.len(), 2);
        assert!(parsed.table_refs[0].is_cte);
        assert!(!parsed.table_refs[1].is_cte);
        assert!(parsed.has_where);
        assert!(parsed.errors.is_empty());
    }

    #[test]
    fn extracts_and_rewrites_params() {
        let sql = "SELECT * FROM users WHERE id = :id AND org = ${org_id} AND role = ?";
        let params = extract_params(sql, Dialect::Postgres);
        assert_eq!(params.len(), 3);
        assert_eq!(params[0].name, "id");
        assert_eq!(params[1].name, "org_id");
        assert_eq!(params[2].name, "?3");

        let (pg_sql, names) = rewrite_params_for_dialect(sql, Dialect::Postgres);
        assert_eq!(
            pg_sql,
            "SELECT * FROM users WHERE id = $1 AND org = $2 AND role = $3"
        );
        assert_eq!(names, vec!["id", "org_id", "?3"]);

        let (my_sql, _) = rewrite_params_for_dialect(sql, Dialect::MySql);
        assert_eq!(
            my_sql,
            "SELECT * FROM users WHERE id = ? AND org = ? AND role = ?"
        );
    }
}
